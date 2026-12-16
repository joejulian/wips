use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};

pub(crate) const PANE_ENVIRONMENT: [&str; 8] = [
    "WIPS_SESSION_ID",
    "WIPS_EXECUTABLE",
    "WIPS_STATE_DIR",
    "WIPS_CONFIG",
    "WIPS_TMUX_SOCKET",
    "WIPS_TMUX_SESSION",
    "TMUX",
    "TMUX_PANE",
];

#[derive(Default)]
pub(crate) struct LaunchOverrides {
    params: BTreeMap<String, Value>,
    config: Map<String, Value>,
    additional_dirs: Vec<String>,
    environment: BTreeMap<String, String>,
}

impl LaunchOverrides {
    pub(crate) fn bind_environment(&mut self, environment: BTreeMap<String, String>) {
        self.environment = environment;
    }

    pub(crate) fn apply_environment(&self, message: &mut Value) {
        if self.environment.is_empty()
            || message["params"]["ephemeral"] == true
            || !matches!(
                message["method"].as_str(),
                Some("thread/start" | "thread/resume" | "thread/fork")
            )
        {
            return;
        }
        if !message["params"].is_null() && !message["params"].is_object() {
            return;
        }
        for key in ["config", "shell_environment_policy", "set"] {
            let target = match key {
                "config" => &mut message["params"]["config"],
                "shell_environment_policy" => {
                    &mut message["params"]["config"]["shell_environment_policy"]
                }
                _ => &mut message["params"]["config"]["shell_environment_policy"]["set"],
            };
            if target.is_null() {
                *target = json!({});
            }
            if !target.is_object() {
                return;
            }
        }
        if let (Some(policy), Some(defaults)) = (
            message["params"]["config"]["shell_environment_policy"].as_object_mut(),
            self.config
                .get("shell_environment_policy")
                .and_then(Value::as_object),
        ) {
            merge(policy, defaults, false);
        }
        if let Some(values) =
            message["params"]["config"]["shell_environment_policy"]["set"].as_object_mut()
        {
            for (key, value) in &self.environment {
                values.insert(key.clone(), json!(value));
            }
        }
    }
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
                    result.add_config(&format!("{key}={}", flag == "--enable"))?;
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
                    let path = std::path::PathBuf::from(value(&mut args)?);
                    let path = if path.is_absolute() {
                        path
                    } else {
                        std::env::current_dir()?.join(path)
                    };
                    result
                        .additional_dirs
                        .push(path.to_string_lossy().into_owned());
                }
                "--profile" | "-p" => {
                    result.add_profile(&value(&mut args)?)?;
                }
                "--dangerously-bypass-hook-trust" => {
                    result
                        .config
                        .insert("bypass_hook_trust".to_owned(), json!(true));
                }
                _ if flag.starts_with("-c") && flag.len() > 2 => result.add_config(&arg[2..])?,
                _ => result.add_attached(arg)?,
            }
        }
        Ok(result)
    }

    fn add_attached(&mut self, argument: &str) -> Result<()> {
        for (flag, field) in [("-m", "model"), ("-s", "sandbox"), ("-a", "approvalPolicy")] {
            if let Some(value) = argument
                .strip_prefix(flag)
                .filter(|value| !value.is_empty())
            {
                self.params.insert(field.to_owned(), json!(value));
                return Ok(());
            }
        }
        if let Some(name) = argument
            .strip_prefix("-p")
            .filter(|value| !value.is_empty())
        {
            self.add_profile(name)?;
        }
        Ok(())
    }

    fn add_profile(&mut self, name: &str) -> Result<()> {
        ensure!(
            !name.contains(['/', '\\']) && name != "." && name != "..",
            "invalid Codex profile name"
        );
        let home = std::env::var_os("CODEX_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|p| std::path::PathBuf::from(p).join(".codex"))
            })
            .context("resolve Codex home for launch profile")?;
        let text = std::fs::read_to_string(home.join(format!("{name}.config.toml")))
            .context("read Codex launch profile")?;
        let table: toml::Table = toml::from_str(&text).context("parse Codex launch profile")?;
        if let Value::Object(profile) = serde_json::to_value(table)? {
            merge(&mut self.config, &profile, false);
        }
        Ok(())
    }

    fn add_config(&mut self, assignment: &str) -> Result<()> {
        let (key, text) = assignment
            .split_once('=')
            .context("Codex -c requires key=value")?;
        let table = toml::from_str::<toml::Table>(assignment)
            .or_else(|_| {
                toml::from_str(&format!(
                    "{}={}",
                    key.trim(),
                    toml::Value::String(text.to_owned())
                ))
            })
            .context("parse Codex configuration override")?;
        if let Value::Object(config) = serde_json::to_value(table)? {
            merge(&mut self.config, &config, true);
        }
        Ok(())
    }

    pub(crate) fn apply(&self, message: &mut Value, cwd: &std::path::Path) {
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
        if params.get("cwd").is_none_or(Value::is_null) {
            params.insert("cwd".to_owned(), json!(cwd));
        }
        for (key, value) in &self.params {
            if params.get(key).is_none_or(Value::is_null) {
                params.insert(key.clone(), value.clone());
            }
        }
        if !self.config.is_empty() || !self.additional_dirs.is_empty() {
            let config = params.entry("config").or_insert_with(|| json!({}));
            if config.is_null() {
                *config = json!({});
            }
            if let Some(config) = config.as_object_mut() {
                merge(config, &self.config, false);
                if !self.additional_dirs.is_empty() {
                    let workspace = config
                        .entry("sandbox_workspace_write")
                        .or_insert_with(|| json!({}));
                    if let Some(workspace) = workspace.as_object_mut() {
                        let roots = workspace
                            .entry("writable_roots")
                            .or_insert_with(|| json!([]));
                        if let Some(roots) = roots.as_array_mut() {
                            append_roots(roots, &self.additional_dirs);
                        }
                    }
                }
            }
        }
        if !self.additional_dirs.is_empty() {
            let primary = params["cwd"].clone();
            let roots = params
                .entry("runtimeWorkspaceRoots")
                .or_insert_with(|| json!([]));
            if roots.is_null() {
                *roots = json!([]);
            }
            if let Some(roots) = roots.as_array_mut() {
                if !roots.contains(&primary) {
                    roots.push(primary);
                }
                append_roots(roots, &self.additional_dirs);
            }
        }
    }
}

fn merge(target: &mut Map<String, Value>, incoming: &Map<String, Value>, overwrite: bool) {
    for (key, value) in incoming {
        match (target.get_mut(key), value.as_object()) {
            (Some(Value::Object(current)), Some(next)) => merge(current, next, overwrite),
            (Some(current), _) if overwrite => *current = value.clone(),
            (None, _) => {
                target.insert(key.clone(), value.clone());
            }
            _ => {}
        }
    }
}

fn append_roots(roots: &mut Vec<Value>, directories: &[String]) {
    for directory in directories {
        let root = json!(directory);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
}

pub(crate) fn client_args(arguments: &[String]) -> Vec<std::ffi::OsString> {
    let mut result = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let flag = argument.split('=').next().unwrap_or(argument);
        if matches!(
            flag,
            "--sandbox" | "-s" | "--ask-for-approval" | "-a" | "--add-dir"
        ) {
            if !argument.contains('=') {
                arguments.next();
            }
            continue;
        }
        if matches!(
            flag,
            "--approve-for-me" | "--dangerously-bypass-approvals-and-sandbox"
        ) || ["-s", "-a"]
            .iter()
            .any(|prefix| argument.starts_with(prefix) && argument.len() > 2)
        {
            continue;
        }
        if argument == "-c" || argument == "--config" {
            if let Some(value) = arguments.next() {
                if !permission_config(value) {
                    result.extend([argument.into(), value.into()]);
                }
            }
            continue;
        }
        let config = argument
            .strip_prefix("--config=")
            .or_else(|| argument.strip_prefix("-c="))
            .or_else(|| argument.strip_prefix("-c"));
        if config.is_some_and(permission_config) {
            continue;
        }
        result.push(argument.into());
    }
    result
}

fn permission_config(assignment: &str) -> bool {
    let key = assignment.split('=').next().unwrap_or(assignment).trim();
    let root = key
        .split('.')
        .next()
        .unwrap_or(key)
        .trim_matches(['\'', '"']);
    matches!(
        root,
        "approval_policy"
            | "approvals_reviewer"
            | "default_permissions"
            | "sandbox_mode"
            | "sandbox_workspace_write"
            | "permissions"
            | "network"
    )
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use serde_json::json;

    use super::{LaunchOverrides, client_args};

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
        overrides.apply(&mut request, std::path::Path::new("/workspace"));
        assert_eq!(request["params"]["model"], "example-model");
        assert_eq!(request["params"]["sandbox"], "workspace-write");
        assert_eq!(
            request["params"]["config"]["model_reasoning_effort"],
            "high"
        );
        assert_eq!(
            request["params"]["config"]["features"]["example_feature"],
            true
        );
        assert_eq!(request["params"]["config"]["web_search"], "live");
        let mut resume = json!({"id":2,"method":"thread/resume","params":{"model":"changed-model","config":{"model_reasoning_effort":"low"}}});
        overrides.apply(&mut resume, std::path::Path::new("/workspace"));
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

    #[test]
    fn nested_config_and_workspace_roots_preserve_client_choices() -> Result<()> {
        let args = [
            "-c",
            "features={alpha=true,beta=true}",
            "--disable",
            "alpha",
            "--add-dir=/workspace/extra",
        ]
        .map(str::to_owned);
        let overrides = LaunchOverrides::parse(&args)?;
        let mut request = json!({"id":1,"method":"thread/resume","params":{
            "cwd":"/workspace/selected","config":{"features":{"beta":false}},
            "runtimeWorkspaceRoots":["/workspace/selected"]
        }});
        overrides.apply(&mut request, std::path::Path::new("/workspace/default"));
        assert_eq!(
            request["params"]["config"]["features"],
            json!({"alpha":false,"beta":false})
        );
        assert_eq!(
            request["params"]["runtimeWorkspaceRoots"],
            json!(["/workspace/selected", "/workspace/extra"])
        );
        assert_eq!(
            request["params"]["config"]["sandbox_workspace_write"]["writable_roots"],
            json!(["/workspace/extra"])
        );
        Ok(())
    }

    #[test]
    fn remote_resume_receives_permissions_through_the_backend() -> Result<()> {
        let args = [
            "--sandbox",
            "read-only",
            "-a=never",
            "--model",
            "example-model",
            "-c",
            "model_reasoning_effort=\"low\"",
            "--config=network.enabled=false",
        ]
        .map(str::to_owned);
        assert_eq!(
            client_args(&args),
            [
                "--model",
                "example-model",
                "-c",
                "model_reasoning_effort=\"low\""
            ]
            .map(std::ffi::OsString::from)
        );
        let overrides = LaunchOverrides::parse(&args)?;
        let mut request = json!({"id":1,"method":"thread/resume","params":{"threadId":"example"}});
        overrides.apply(&mut request, std::path::Path::new("/workspace"));
        assert_eq!(request["params"]["sandbox"], "read-only");
        assert_eq!(request["params"]["approvalPolicy"], "never");
        assert_eq!(request["params"]["config"]["network"]["enabled"], false);
        Ok(())
    }

    #[test]
    fn pane_environment_is_thread_scoped_and_reapplied_on_reconnect() {
        let mut overrides = LaunchOverrides::default();
        overrides.bind_environment(std::collections::BTreeMap::from([
            ("WIPS_SESSION_ID".to_owned(), "fixture-wip".to_owned()),
            ("TMUX_PANE".to_owned(), "%9".to_owned()),
        ]));
        let mut request = json!({"method":"thread/resume","params":{"config":{
            "shell_environment_policy":{"inherit":"none","set":{"EXAMPLE":"configured","TMUX_PANE":"stale"}}
        }}});
        overrides.apply_environment(&mut request);
        let policy = &request["params"]["config"]["shell_environment_policy"];
        assert_eq!(policy["inherit"], "none");
        assert_eq!(policy["set"]["EXAMPLE"], "configured");
        assert_eq!(policy["set"]["TMUX_PANE"], "%9");
        assert_eq!(policy["set"]["WIPS_SESSION_ID"], "fixture-wip");
        let mut reconnect = json!({"method":"thread/resume","params":{"threadId":"example"}});
        overrides.apply_environment(&mut reconnect);
        assert_eq!(
            reconnect["params"]["config"]["shell_environment_policy"]["set"]["TMUX_PANE"],
            "%9"
        );
    }
}
