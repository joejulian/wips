use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use crate::model::MessageRole;
use crate::store::Store;
use crate::tmux::Tmux;

enum Request {
    Select(u64),
    History(String),
}

pub(crate) struct Events {
    session_id: String,
    thread_id: Option<String>,
    cwd: PathBuf,
    pending: HashMap<String, Request>,
    sequence: u64,
    selected: u64,
    title_changed: bool,
}

impl Events {
    pub(crate) fn new(session_id: String, thread_id: Option<String>, cwd: PathBuf) -> Self {
        Self {
            session_id,
            thread_id,
            cwd,
            pending: HashMap::new(),
            sequence: 0,
            selected: 0,
            title_changed: false,
        }
    }

    pub(crate) fn request(&mut self, message: &Value) -> Result<()> {
        let Some(id) = message.get("id") else {
            return Ok(());
        };
        let params = &message["params"];
        let request = match message["method"].as_str() {
            Some("thread/start" | "thread/resume" | "thread/fork")
                if params["ephemeral"] != true =>
            {
                self.sequence += 1;
                Request::Select(self.sequence)
            }
            Some("thread/read" | "thread/turns/list" | "thread/items/list") => {
                let Some(thread_id) = params["threadId"].as_str() else {
                    return Ok(());
                };
                Request::History(thread_id.to_owned())
            }
            _ => return Ok(()),
        };
        ensure!(
            self.pending.len() < 1024,
            "too many pending Codex history requests"
        );
        self.pending.insert(id.to_string(), request);
        Ok(())
    }

    pub(crate) fn response(&mut self, store: &Store, message: &Value) -> Result<()> {
        if message.get("method").is_some() {
            return self.notification(store, message);
        }
        let Some(id) = message.get("id") else {
            return Ok(());
        };
        let Some(request) = self.pending.remove(&id.to_string()) else {
            return Ok(());
        };
        let Some(result) = message.get("result") else {
            return Ok(());
        };
        match request {
            Request::Select(sequence) if sequence >= self.selected => {
                let thread = &result["thread"];
                let id = thread["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .context("Codex thread response has no conversation ID")?;
                let cwd = thread["cwd"].as_str().map_or(self.cwd.as_path(), Path::new);
                let path = thread["path"].as_str().map(Path::new);
                store.register_provider_session(&self.session_id, id, path, cwd)?;
                self.cwd = cwd.to_path_buf();
                self.thread_id = Some(id.to_owned());
                self.selected = sequence;
                self.history(store, thread)?;
                if let Some(page) = result.get("initialTurnsPage") {
                    self.history(store, page)?;
                }
            }
            Request::History(thread_id) if self.thread_id.as_deref() == Some(&thread_id) => {
                self.history(store, result)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub(crate) fn has_selected(&self) -> bool {
        self.selected != 0
    }

    pub(crate) fn reconnect(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn refresh_title(&mut self, store: &Store, tmux: &Tmux) -> Result<()> {
        if std::mem::take(&mut self.title_changed) {
            if let Some(session) = store.get_session(&self.session_id)? {
                if let Some(pane) = session.tmux_pane_id {
                    tmux.set_pane_title(&pane, &crate::hook::safe_title(&session.title))?;
                }
            }
        }
        Ok(())
    }

    fn notification(&mut self, store: &Store, message: &Value) -> Result<()> {
        let params = &message["params"];
        if self.thread_id.as_deref() != params["threadId"].as_str() {
            return Ok(());
        }
        match message["method"].as_str() {
            Some("item/completed") => self.item(store, &params["item"], false),
            Some("turn/completed") => self.history(store, &params["turn"]),
            Some("thread/settings/updated") => {
                if let Some(cwd) = params["threadSettings"]["cwd"].as_str() {
                    store.register_provider_session(
                        &self.session_id,
                        self.thread_id
                            .as_deref()
                            .context("Codex settings event has no selected thread")?,
                        None,
                        Path::new(cwd),
                    )?;
                    self.cwd = PathBuf::from(cwd);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn history(&mut self, store: &Store, value: &Value) -> Result<()> {
        // The client hydrates both legacy turns and paginated item entries.
        if let Some(values) = value.as_array() {
            for value in values {
                self.history(store, value)?;
            }
        } else if let Some(object) = value.as_object() {
            if object.contains_key("type") {
                self.item(store, value, true)?;
            } else {
                for key in ["thread", "turns", "items", "data", "item"] {
                    if let Some(value) = object.get(key) {
                        self.history(store, value)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn item(&mut self, store: &Store, item: &Value, historical: bool) -> Result<()> {
        let Some(thread_id) = &self.thread_id else {
            return Ok(());
        };
        let Some(id) = item["id"].as_str() else {
            return Ok(());
        };
        let (role, content) = match item["type"].as_str() {
            Some("userMessage") => {
                let text = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "text")
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                (MessageRole::User, text)
            }
            Some("agentMessage") if item["phase"].is_null() || item["phase"] == "final_answer" => {
                let Some(text) = item["text"].as_str() else {
                    return Ok(());
                };
                (MessageRole::Assistant, text.to_owned())
            }
            _ => return Ok(()),
        };
        if !content.trim().is_empty() {
            let message_id = format!("codex:{thread_id}:{id}");
            if historical {
                store.index_history_message_with_id(
                    &self.session_id,
                    &message_id,
                    role,
                    &content,
                )?;
            } else {
                store.index_message_with_id(&self.session_id, &message_id, role, &content)?;
                self.title_changed |= role == MessageRole::User;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::json;

    use super::Events;
    use crate::model::{MessageRole, NewSession};
    use crate::store::Store;

    fn store() -> Result<(tempfile::TempDir, Store)> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("state.sqlite"))?;
        store.create_or_update_tab("tab", 0, "Example")?;
        for id in ["pane-a", "pane-b"] {
            store.create_session(&NewSession {
                id: id.to_owned(),
                tab_id: "tab".to_owned(),
                position: 0,
                agent: "codex".to_owned(),
                agent_session_id: None,
                cwd: directory.path().to_path_buf(),
                title: "Example".to_owned(),
                provider_ready: false,
            })?;
        }
        Ok((directory, store))
    }

    #[test]
    fn responses_bind_exact_requests_and_replayed_items_keep_native_identity() -> Result<()> {
        let (directory, store) = store()?;
        let mut a = Events::new("pane-a".to_owned(), None, directory.path().to_path_buf());
        let mut b = Events::new("pane-b".to_owned(), None, directory.path().to_path_buf());
        for events in [&mut a, &mut b] {
            events.request(&json!({"id":1,"method":"thread/start","params":{}}))?;
        }
        a.response(
            &store,
            &json!({"id":1,"result":{"thread":{"id":"thread-a"}}}),
        )?;
        b.response(
            &store,
            &json!({"id":1,"result":{"thread":{"id":"thread-b"}}}),
        )?;
        let item = json!({"id":"message-1","type":"userMessage","content":[{"type":"text","text":"repeat prompt"}]});
        let event = json!({"method":"item/completed","params":{"threadId":"thread-a","item":item}});
        a.response(&store, &event)?;
        a.response(&store, &event)?;
        b.response(&store, &event)?;
        a.request(
            &json!({"id":"history","method":"thread/items/list","params":{"threadId":"thread-a"}}),
        )?;
        a.response(
            &store,
            &json!({"id":"history","result":{"data":[{"item":item}]}}),
        )?;
        a.response(&store, &json!({"method":"item/completed","params":{"threadId":"thread-a","item":{
            "id":"message-2","type":"userMessage","content":[{"type":"text","text":"repeat prompt"}]
        }}}))?;
        let hits = store.search("repeat prompt", false, 10)?;
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.session_id == "pane-a"));
        assert_eq!(
            store
                .get_session("pane-a")?
                .unwrap()
                .agent_session_id
                .as_deref(),
            Some("thread-a")
        );
        assert_eq!(
            store
                .get_session("pane-b")?
                .unwrap()
                .agent_session_id
                .as_deref(),
            Some("thread-b")
        );
        Ok(())
    }

    #[test]
    fn reconnect_replays_final_answers_and_filters_background_threads() -> Result<()> {
        let (directory, store) = store()?;
        let mut events = Events::new(
            "pane-a".to_owned(),
            Some("thread-a".to_owned()),
            directory.path().to_path_buf(),
        );
        events
            .request(&json!({"id":1,"method":"thread/resume","params":{"threadId":"thread-a"}}))?;
        events.response(&store, &json!({"id":1,"result":{"thread":{"id":"thread-a"},"initialTurnsPage":{"data":[{
            "items":[{"type":"agentMessage","id":"answer","text":"durable answer","phase":"final_answer"}]
        }]}}}))?;
        for thread in ["thread-a", "child-thread"] {
            events.response(&store, &json!({"method":"item/completed","params":{"threadId":thread,"item":{
                "type":"agentMessage","id":"answer","text":"durable answer","phase":"final_answer"
            }}}))?;
        }
        events.response(&store, &json!({"method":"item/completed","params":{"threadId":"thread-a","item":{
            "type":"agentMessage","id":"comment","text":"progress narration","phase":"commentary"
        }}}))?;
        events.request(
            &json!({"id":2,"method":"thread/read","params":{"threadId":"preview-thread"}}),
        )?;
        events.response(
            &store,
            &json!({"id":2,"result":{"thread":{"id":"preview-thread","turns":[{
                "items":[{"type":"agentMessage","id":"preview","text":"preview answer"}]
            }]}}}),
        )?;
        events.request(&json!({"id":3,"method":"thread/start","params":{"ephemeral":true}}))?;
        events.response(
            &store,
            &json!({"id":3,"result":{"thread":{"id":"temporary-thread"}}}),
        )?;
        assert_eq!(events.thread_id.as_deref(), Some("thread-a"));
        assert_eq!(store.search("progress narration", false, 10)?.len(), 0);
        assert_eq!(store.search("preview answer", false, 10)?.len(), 0);
        let hits = store.search("durable answer", false, 10)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].role, MessageRole::Assistant);
        Ok(())
    }

    #[test]
    fn failed_and_out_of_order_selections_preserve_the_active_conversation() -> Result<()> {
        let (directory, store) = store()?;
        let mut events = Events::new("pane-a".to_owned(), None, directory.path().to_path_buf());
        for id in 1..=3 {
            events.request(
                &json!({"id":id,"method":"thread/resume","params":{"threadId":"example"}}),
            )?;
        }
        events.response(&store, &json!({"id":2,"result":{"thread":{"id":"newer"}}}))?;
        events.response(&store, &json!({"id":1,"result":{"thread":{"id":"older"}}}))?;
        events.response(
            &store,
            &json!({"id":3,"error":{"code":-32000,"message":"unavailable"}}),
        )?;
        assert_eq!(events.thread_id.as_deref(), Some("newer"));
        assert_eq!(events.pending.len(), 0);
        assert!(store.get_session("pane-a")?.unwrap().provider_ready);
        Ok(())
    }

    #[test]
    fn history_replay_preserves_the_current_prompt_title() -> Result<()> {
        let (directory, store) = store()?;
        let mut events = Events::new(
            "pane-a".to_owned(),
            Some("thread-a".to_owned()),
            directory.path().to_path_buf(),
        );
        events.response(&store, &json!({"method":"item/completed","params":{"threadId":"thread-a","item":{
            "id":"latest","type":"userMessage","content":[{"type":"text","text":"Current task title"}]
        }}}))?;
        events.request(
            &json!({"id":1,"method":"thread/turns/list","params":{"threadId":"thread-a"}}),
        )?;
        events.response(&store, &json!({"id":1,"result":{"data":[{"items":[{
            "id":"older","type":"userMessage","content":[{"type":"text","text":"Earlier task title"}]
        }]}]}}))?;
        assert_eq!(
            store.get_session("pane-a")?.unwrap().title,
            "Current task title"
        );
        assert_eq!(store.search("Earlier task title", false, 10)?.len(), 1);
        Ok(())
    }

    #[test]
    fn reconnect_keeps_selected_settings_and_discards_old_rpc_ids() -> Result<()> {
        let (directory, store) = store()?;
        let mut events = Events::new("pane-a".to_owned(), None, directory.path().to_path_buf());
        events.request(&json!({"id":1,"method":"thread/start","params":{}}))?;
        events.response(
            &store,
            &json!({"id":1,"result":{"thread":{"id":"thread-a"}}}),
        )?;
        let changed = directory.path().join("changed");
        events.response(
            &store,
            &json!({"method":"thread/settings/updated","params":{
                "threadId":"thread-a","threadSettings":{"cwd":changed}
            }}),
        )?;
        events.request(
            &json!({"id":2,"method":"thread/resume","params":{"threadId":"other-thread"}}),
        )?;
        events.reconnect();
        events.response(
            &store,
            &json!({"id":2,"result":{"thread":{"id":"other-thread"}}}),
        )?;
        assert!(events.has_selected());
        assert_eq!(events.cwd(), changed);
        let session = store.get_session("pane-a")?.unwrap();
        assert_eq!(session.cwd, changed);
        assert_eq!(session.agent_session_id.as_deref(), Some("thread-a"));
        Ok(())
    }
}
