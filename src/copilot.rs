use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Home, Tool,
    config::{atomic_write, read_json},
    hooks::{Action, Frontend},
    queue,
};

const OWNED: &str = "--managed-ainotify-hook";

pub fn settings(root: Option<&Path>) -> Result<PathBuf> {
    let directory = match root {
        Some(root) => root.to_path_buf(),
        None => std::env::current_dir()?.join(".github").join("hooks"),
    };
    Ok(directory.join("ainotify-copilot.json"))
}

fn is_owned(value: &Value) -> bool {
    let Some(args) = value
        .pointer("/hooks/agentStop/0/args")
        .and_then(Value::as_array)
    else {
        return false;
    };
    value.as_object().is_some_and(|root| root.len() == 2)
        && value["version"] == json!(1)
        && value["hooks"]
            .as_object()
            .is_some_and(|hooks| hooks.len() == 1)
        && value["hooks"]["agentStop"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1)
        && value["hooks"]["agentStop"][0]
            .as_object()
            .is_some_and(|entry| entry.len() == 4)
        && args.first().is_some_and(|value| value == "--home")
        && args
            .get(2..5)
            .is_some_and(|value| value == [json!("hook"), json!("copilot-cli"), json!(OWNED)])
}

pub fn update(path: &Path, home: &Home, binary: &Path, action: Action) -> Result<bool> {
    let existing = read_json::<Value>(path)?;
    let installed = existing.as_ref().is_some_and(is_owned);
    if matches!(action, Action::Status) {
        return Ok(installed);
    }
    if existing.is_some() && !installed {
        bail!("the Copilot Hook file contains settings that AINotify does not own");
    }
    match action {
        Action::Install(frontend) => {
            let mut args = vec![
                "--home".into(),
                home.0
                    .to_str()
                    .context("collector path must be Unicode")?
                    .into(),
                "hook".into(),
                "copilot-cli".into(),
                OWNED.into(),
            ];
            if let Some(frontend) = frontend {
                args.push(frontend.argument()?.trim().to_owned());
            }
            let hook = json!({
                "version": 1,
                "hooks": {"agentStop": [{
                    "type": "command", "exec": binary, "args": args, "timeoutSec": 10
                }]}
            });
            let mut bytes = serde_json::to_vec_pretty(&hook)?;
            bytes.push(b'\n');
            atomic_write(path, &bytes)?;
            Ok(true)
        }
        Action::Remove if installed => {
            fs::remove_file(path)?;
            Ok(false)
        }
        _ => Ok(false),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentStop {
    session_id: String,
    timestamp: i64,
    cwd: Option<String>,
    stop_reason: String,
    #[serde(default, rename = "stop_hook_active")]
    stop_hook_active: bool,
}

pub fn capture(home: &Home, frontend: Option<Frontend>, input: impl Read) -> Result<()> {
    let mut bytes = Vec::new();
    input.take(queue::HOOK_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > queue::HOOK_LIMIT {
        bail!("Copilot hook payload exceeded local input limit");
    }
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let stop: AgentStop =
        serde_json::from_slice(bytes).context("invalid Copilot agentStop payload")?;
    if stop.stop_reason != "end_turn"
        || stop.stop_hook_active
        || stop.session_id.is_empty()
        || stop.timestamp <= 0
    {
        return Ok(());
    }
    // For identical callbacks, keep the same spool path and Relay deduplication ID.
    let identity = format!(
        "ainotify:copilot-cli:{}:{}",
        stop.session_id, stop.timestamp
    );
    let id = Uuid::new_v5(&Uuid::NAMESPACE_OID, identity.as_bytes());
    let payload = serde_json::to_vec(&json!({
        "hook_event_name": "Stop",
        "cwd": stop.cwd,
        "session_id": stop.session_id,
    }))?;
    let frontend = match frontend {
        Some(frontend) => frontend,
        None => Frontend::new("copilot-cli".into(), "GitHub Copilot CLI".into())?,
    };
    queue::capture_with_identity(
        home,
        Tool::CopilotCli,
        Some(frontend),
        payload.as_slice(),
        Some((id, stop.timestamp)),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn manages_only_its_own_project_hook_file() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().join("state"));
        let path = settings(Some(temp.path())).unwrap();
        let binary = temp.path().join("agent");
        let other_path = temp.path().join("another-hook.json");
        let other = br#"{"version":1,"hooks":{"agentStop":[]}}"#;
        fs::write(&other_path, other).unwrap();
        let action = Action::Install(Some(
            Frontend::new("copilot-cli".into(), "GitHub Copilot CLI".into()).unwrap(),
        ));
        assert!(update(&path, &home, &binary, action).unwrap());
        assert!(update(&path, &home, &binary, Action::Status).unwrap());
        assert!(!update(&path, &home, &binary, Action::Remove).unwrap());
        assert!(!path.exists());
        assert_eq!(fs::read(&other_path).unwrap(), other);
        fs::write(&path, other).unwrap();
        assert!(update(&path, &home, &binary, Action::Install(None)).is_err());
        assert_eq!(fs::read(&path).unwrap(), other);
    }

    #[test]
    fn repeat_stop_queues_one_completion_without_reading_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().join("state"));
        Config::new(
            "fixture",
            "http://127.0.0.1:9",
            "01234567890123456789012345",
            true,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        let mut fixture = json!({
            "sessionId": "session",
            "timestamp": 1_795_000_000_000_i64,
            "cwd": "/work/project",
            "transcriptPath": "private-session-path-must-not-be-used",
            "stopReason": "end_turn",
            "stop_hook_active": true,
        });
        let run = |fixture: &Value| {
            capture(&home, None, serde_json::to_vec(fixture).unwrap().as_slice()).unwrap()
        };
        run(&fixture);
        assert!(!home.queue_path().exists());
        fixture["stop_hook_active"] = json!(false);
        run(&fixture);
        run(&fixture);
        let files: Vec<_> = fs::read_dir(home.queue_path()).unwrap().collect();
        assert_eq!(files.len(), 1);
        let pending = fs::read_to_string(files[0].as_ref().unwrap().path()).unwrap();
        assert!(!pending.contains("private-session-path"));
        let pending: Value = serde_json::from_str(&pending).unwrap();
        assert_eq!(pending["event"]["frontend"]["id"], "copilot-cli");
        assert!(pending["event"]["message"].is_null());
    }
}
