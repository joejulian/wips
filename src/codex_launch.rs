use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct LaunchOverrides {
    params: BTreeMap<String, Value>,
    config: BTreeMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::json;

    use super::LaunchOverrides;

    #[test]
    fn preset_choices_reach_shared_threads_and_keep_explicit_client_changes() -> Result<()> {
        let args = [
            "--sandbox",
            "workspace-write",
            "--model=example-model",
            "-c",
            "model_reasoning_effort=\"high\"",
            "--enable",
            "example_feature",
            "--search",
        ]
        .map(str::to_owned);
        let overrides = LaunchOverrides::parse(&args)?;
        let mut request = json!({"id":1,"method":"thread/start","params":{}});
        overrides.apply(&mut request);
        assert_eq!(request["params"]["model"], "example-model");
        assert_eq!(request["params"]["sandbox"], "workspace-write");
        assert_eq!(
            request["params"]["config"]["model_reasoning_effort"],
            "high"
        );
        assert_eq!(
            request["params"]["config"]["features.example_feature"],
            true
        );
        assert_eq!(request["params"]["config"]["web_search"], "live");
        let mut resume = json!({"id":2,"method":"thread/resume","params":{"model":"changed-model","config":{"model_reasoning_effort":"low"}}});
        overrides.apply(&mut resume);
        assert_eq!(resume["params"]["model"], "changed-model");
        assert_eq!(resume["params"]["config"]["model_reasoning_effort"], "low");
        assert_eq!(resume["params"]["sandbox"], "workspace-write");
        Ok(())
    }

    #[test]
    fn malformed_options_fail_before_backend_startup() {
        for args in [vec!["--model"], vec!["-c", "invalid"], vec!["--sandbox"]] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(LaunchOverrides::parse(&args).is_err());
        }
    }
}

impl LaunchOverrides {
    pub(crate) fn parse(args: &[String]) -> Result<Self> {
        let mut result = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let value = |args: &mut std::slice::Iter<'_, String>| -> Result<String> {
                inline
                    .map(str::to_owned)
                    .or_else(|| args.next().cloned())
                    .with_context(|| format!("Codex launch option {flag} requires a value"))
            };
            match flag {
                "-c" | "--config" => result.add_config(&value(&mut args)?)?,
                "--enable" | "--disable" => {
                    let key = format!("features.{}", value(&mut args)?);
                    result.config.insert(key, json!(flag == "--enable"));
                }
                "--search" => {
                    result.config.insert("web_search".to_owned(), json!("live"));
                }
                "-m" | "--model" => {
                    result
                        .params
                        .insert("model".to_owned(), json!(value(&mut args)?));
                }
                "-s" | "--sandbox" => {
                    result
                        .params
                        .insert("sandbox".to_owned(), json!(value(&mut args)?));
                }
                "-a" | "--ask-for-approval" => {
                    result
                        .params
                        .insert("approvalPolicy".to_owned(), json!(value(&mut args)?));
                }
                "--approve-for-me" => {
                    result
                        .params
                        .insert("sandbox".to_owned(), json!("workspace-write"));
                    result
                        .params
                        .insert("approvalsReviewer".to_owned(), json!("guardian"));
                }
                "--dangerously-bypass-approvals-and-sandbox" => {
                    result
                        .params
                        .insert("sandbox".to_owned(), json!("danger-full-access"));
                    result
                        .params
                        .insert("approvalPolicy".to_owned(), json!("never"));
                }
                "--add-dir" => {
                    anyhow::bail!(
                        "Codex --add-dir requires server workspace configuration; use a Codex permissions profile"
                    );
                }
                "--profile" | "-p" => {
                    let name = value(&mut args)?;
                    ensure!(
                        !name.contains(['/', '\\']) && name != "." && name != "..",
                        "invalid Codex profile name"
                    );
                    let home = std::env::var_os("CODEX_HOME")
                        .map(std::path::PathBuf::from)
                        .or_else(|| {
                            std::env::var_os("HOME")
                                .map(|p| std::path::PathBuf::from(p).join(".codex"))
                        })
                        .context("resolve Codex home for launch profile")?;
                    let text = std::fs::read_to_string(home.join(format!("{name}.config.toml")))
                        .context("read Codex launch profile")?;
                    let table: toml::Table =
                        toml::from_str(&text).context("parse Codex launch profile")?;
                    for (key, value) in table {
                        result
                            .config
                            .entry(key)
                            .or_insert(serde_json::to_value(value)?);
                    }
                }
                _ if flag.starts_with("-c") && flag.len() > 2 => result.add_config(&arg[2..])?,
                _ => {}
            }
        }
        Ok(result)
    }

    fn add_config(&mut self, assignment: &str) -> Result<()> {
        let (key, text) = assignment
            .split_once('=')
            .context("Codex -c requires key=value")?;
        let value = text
            .parse::<toml::Value>()
            .map_or_else(|_| json!(text), |value| json!(value));
        self.config.insert(key.trim().to_owned(), value);
        Ok(())
    }

    pub(crate) fn apply(&self, message: &mut Value) {
        if !matches!(
            message["method"].as_str(),
            Some("thread/start" | "thread/resume" | "thread/fork")
        ) {
            return;
        }
        if message["params"]["ephemeral"] == true {
            return;
        }
        if message["params"].is_null() {
            message["params"] = json!({});
        }
        let Some(params) = message["params"].as_object_mut() else {
            return;
        };
        for (key, value) in &self.params {
            if params.get(key).is_none_or(Value::is_null) {
                params.insert(key.clone(), value.clone());
            }
        }
        if !self.config.is_empty() {
            let config = params.entry("config").or_insert_with(|| json!({}));
            if config.is_null() {
                *config = json!({});
            }
            if let Some(config) = config.as_object_mut() {
                for (key, value) in &self.config {
                    config.entry(key).or_insert_with(|| value.clone());
                }
            }
        }
    }
}
