use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Home, Tool,
    capture_catalog::CODEX_HOOKS,
    capture_policy::{self, Policy},
    config::atomic_write,
    hooks::{self, Action, Frontend, command_with_event, lock_codex_hooks, owns_trace},
    trace,
};

// Windows includes the native shell and nested PowerShell cold start in this background budget.
const BACKGROUND_TIMEOUT_SECS: u64 = if cfg!(windows) { 8 } else { 2 };

#[derive(Clone, Copy, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Preview,
    Install,
    Pause,
    Resume,
    Remove,
    Status,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum CodexFrontend {
    Shared,
    Desktop,
    Cli,
}

impl CodexFrontend {
    pub fn identity(self) -> Result<Frontend> {
        let (id, label) = match self {
            Self::Shared => ("codex", "Codex"),
            Self::Desktop => ("codex-desktop", "Codex Desktop"),
            Self::Cli => ("codex-cli", "Codex CLI"),
        };
        Frontend::new(id.to_owned(), label.to_owned())
    }
}

#[derive(Serialize)]
pub struct Binding {
    pub event: &'static str,
    pub title: String,
    pub installed: bool,
    pub background: bool,
    pub paused: bool,
    pub matches_profile: bool,
}

#[derive(Serialize)]
pub struct SharedProfile {
    pub path: PathBuf,
    pub default_session_directory: PathBuf,
    pub default_session_directory_exists: bool,
    pub opted_in_session_directory: Option<PathBuf>,
    pub legacy_completion_hook: bool,
    pub bindings: Vec<Binding>,
}

pub fn user_shared_profile(
    home: &Home,
    binary: &Path,
    operation: Operation,
    session_logs: Option<bool>,
) -> Result<SharedProfile> {
    ensure!(
        session_logs.is_none() || matches!(operation, Operation::Install),
        "session log configuration requires installing or updating the shared profile"
    );
    let path = Tool::Codex.settings(None)?;
    let directory = path
        .parent()
        .context("Codex hooks.json has no parent directory")?
        .join("sessions");
    let frontend = CodexFrontend::Shared.identity()?;
    let existing = trace::read_codex_rollout_root(home, &frontend)?;
    let requested_root = if session_logs == Some(true) {
        let root = existing.clone().unwrap_or_else(|| directory.clone());
        ensure!(
            root.is_dir(),
            "the Codex session directory must exist before enabling session metadata"
        );
        Some(root)
    } else {
        None
    };
    let bindings = update(&path, home, binary, CodexFrontend::Shared, operation)?;
    let opted_in_session_directory = if let Some(root) = requested_root {
        trace::set_codex_rollout_root(home, &frontend, &root)?;
        trace::read_codex_rollout_root(home, &frontend)?
    } else if session_logs == Some(false) || matches!(operation, Operation::Remove) {
        trace::clear_codex_rollout_root(home, &frontend)?;
        None
    } else {
        existing
    };
    let legacy_completion_hook = hooks::update(Tool::Codex, &path, home, binary, Action::Status)?;
    Ok(SharedProfile {
        path,
        default_session_directory_exists: directory.is_dir(),
        default_session_directory: directory,
        opted_in_session_directory,
        legacy_completion_hook,
        bindings,
    })
}

pub fn update(
    path: &Path,
    home: &Home,
    binary: &Path,
    frontend: CodexFrontend,
    operation: Operation,
) -> Result<Vec<Binding>> {
    let editing = matches!(operation, Operation::Install | Operation::Remove);
    let _lock = if matches!(operation, Operation::Install) || editing && path.try_exists()? {
        Some(lock_codex_hooks(path)?)
    } else {
        None
    };
    let mut doc = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Value>(
            bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes),
        )
        .context("Codex hook configuration is not valid JSON")?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err.into()),
    };
    let original = doc.clone();
    let root = doc
        .as_object_mut()
        .context("Codex settings must be an object")?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Codex hooks must be an object")?;
    let frontend = frontend.identity()?;
    if matches!(operation, Operation::Install) {
        trace::prepare(home)?;
    }
    let mut result = Vec::with_capacity(CODEX_HOOKS.len());
    let mut found_managed = false;
    for hook in CODEX_HOOKS {
        let name = hook.native;
        let title = format!("AI Notify — {}", hook.title);
        let command = command_with_event(Tool::Codex, home, binary, Some(&frontend), Some(name))?;
        let mut replacement = if matches!(operation, Operation::Install) {
            Some(json!({
                "type": "command",
                "command": command,
                "statusMessage": title,
                "async": true,
                "timeout": BACKGROUND_TIMEOUT_SECS
            }))
        } else {
            None
        };
        let mut installed = false;
        let mut background = false;
        let mut matches_profile = false;
        if let Some(entry) = hooks.get_mut(name) {
            let groups = entry
                .as_array_mut()
                .with_context(|| format!("{name} hooks must be an array"))?;
            groups.retain_mut(|group| {
                let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                    return true;
                };
                let before = handlers.len();
                handlers.retain_mut(|handler| {
                    let is_ours = handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(owns_trace);
                    if !is_ours {
                        return true;
                    }
                    installed = true;
                    let asynchronous = handler.get("async").and_then(Value::as_bool) == Some(true);
                    background |= asynchronous;
                    matches_profile |= asynchronous
                        && handler.get("command").and_then(Value::as_str) == Some(command.as_str())
                        && handler
                            .get("timeout")
                            .and_then(Value::as_u64)
                            .is_none_or(|timeout| timeout >= BACKGROUND_TIMEOUT_SECS);
                    if let Some(new_handler) = replacement.take() {
                        *handler = new_handler;
                        return true;
                    }
                    !editing
                });
                before == 0 || !handlers.is_empty()
            });
            if groups.is_empty() && installed && matches!(operation, Operation::Remove) {
                hooks.remove(name);
            }
        }
        if let Some(handler) = replacement {
            hooks
                .entry(name)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .with_context(|| format!("{name} hooks must be an array"))?
                .push(json!({ "hooks": [handler] }));
        }
        found_managed |= installed;
        result.push(Binding {
            event: name,
            title,
            installed: match operation {
                Operation::Install => true,
                Operation::Remove => false,
                _ => installed,
            },
            background: match operation {
                Operation::Preview | Operation::Install => true,
                Operation::Remove => false,
                Operation::Status | Operation::Pause | Operation::Resume => background,
            },
            paused: false,
            matches_profile: match operation {
                Operation::Install => true,
                Operation::Remove => false,
                _ => matches_profile,
            },
        });
    }
    if doc != original
        && (matches!(operation, Operation::Install)
            || (matches!(operation, Operation::Remove) && found_managed))
    {
        let mut bytes = serde_json::to_vec_pretty(&doc)?;
        bytes.push(b'\n');
        atomic_write(path, &bytes)?;
    }
    let paused = match operation {
        Operation::Pause | Operation::Resume => {
            let paused = matches!(operation, Operation::Pause);
            capture_policy::set_codex_hook_group_paused(home, frontend.id(), paused)?;
            paused
        }
        Operation::Remove => false,
        _ => Policy::load(home)?.codex_hook_group_paused(frontend.id()),
    };
    for binding in &mut result {
        binding.paused = binding.installed && paused;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_installed_hook_group_without_changing_the_hook_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("hooks.json");
        let binary = temp.path().join("agent.exe");
        let home = Home(temp.path().join("agent-data"));
        let update_shared =
            |operation| update(&path, &home, &binary, CodexFrontend::Shared, operation).unwrap();
        let read_config = || fs::read(&path).unwrap();
        assert!(
            update_shared(Operation::Install)
                .iter()
                .all(|binding| !binding.paused)
        );
        let installed = read_config();

        assert!(
            update_shared(Operation::Pause)
                .iter()
                .all(|binding| binding.paused)
        );
        assert!(
            update_shared(Operation::Status)
                .iter()
                .all(|binding| binding.paused)
        );
        assert_eq!(read_config(), installed);
        let payload = br#"{"hook_event_name":"UserPromptSubmit","session_id":"fixture-session","turn_id":"fixture-turn"}"#;
        let record = |frontend: CodexFrontend| {
            trace::capture_codex(
                &home,
                Some(frontend.identity().unwrap()),
                "UserPromptSubmit",
                payload.as_slice(),
            )
            .unwrap()
        };
        record(CodexFrontend::Shared);
        assert!(
            trace::recent(&home, Some("fixture-session"), 10)
                .unwrap()
                .is_empty()
        );
        record(CodexFrontend::Cli);
        assert_eq!(
            trace::recent(&home, Some("fixture-session"), 10)
                .unwrap()
                .len(),
            1
        );

        assert!(
            update_shared(Operation::Resume)
                .iter()
                .all(|binding| !binding.paused)
        );
        assert_eq!(read_config(), installed);
        record(CodexFrontend::Shared);
        assert_eq!(
            trace::recent(&home, Some("fixture-session"), 10)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn installs_async_handlers_idempotently_and_preserves_unrelated_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("hooks.json");
        let binary = temp.path().join("agent.exe");
        let home = Home(temp.path().join("agent-data"));
        let original = json!({
            "description": "kept",
            "hooks": {"Stop": [{"hooks": [{"type":"command", "command":"custom"}]}],
                      "SessionEnd": [{"hooks": [{"type":"command", "command":"custom-end"}]}]}
        });
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let run = |op| update(&path, &home, &binary, CodexFrontend::Cli, op).unwrap();
        assert_eq!(run(Operation::Preview).len(), CODEX_HOOKS.len());
        assert!(!home.0.exists());
        run(Operation::Install);
        let bytes = fs::read(&path).unwrap();
        let mut doc: Value = serde_json::from_slice(&bytes).unwrap();
        let stop = &doc["hooks"]["Stop"][1]["hooks"][0];
        assert_eq!(stop["async"], true);
        assert_eq!(stop["timeout"], BACKGROUND_TIMEOUT_SECS);
        assert_eq!(stop["statusMessage"], "AI Notify — Stop observed");
        assert_eq!(doc["hooks"]["SessionEnd"], original["hooks"]["SessionEnd"]);
        assert!(
            run(Operation::Status)
                .iter()
                .all(|binding| binding.installed)
        );
        run(Operation::Install);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        if cfg!(windows) {
            doc["hooks"]["Stop"][1]["hooks"][0]["timeout"] = json!(2);
            let previous = serde_json::to_vec(&doc).unwrap();
            fs::write(&path, &previous).unwrap();
            let status = run(Operation::Status);
            let stop = status
                .iter()
                .find(|binding| binding.event == "Stop")
                .unwrap();
            assert!(stop.installed && stop.background && !stop.matches_profile);
            assert_eq!(fs::read(&path).unwrap(), previous);
            run(Operation::Install);
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        run(Operation::Remove);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            original
        );
    }

    #[test]
    fn shared_rollout_upgrade_is_idempotent_and_leaves_the_legacy_stop_handler() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("hooks.json");
        let binary = temp.path().join("agent.exe");
        let home = Home(temp.path().join("agent-data"));
        hooks::update(Tool::Codex, &path, &home, &binary, Action::Install(None)).unwrap();
        let legacy: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        update(
            &path,
            &home,
            &binary,
            CodexFrontend::Cli,
            Operation::Install,
        )
        .unwrap();
        let status = update(
            &path,
            &home,
            &binary,
            CodexFrontend::Shared,
            Operation::Status,
        )
        .unwrap();
        assert!(
            status
                .iter()
                .all(|row| row.installed && !row.matches_profile)
        );
        let initial = fs::read(&path).unwrap();
        update(
            &path,
            &home,
            &binary,
            CodexFrontend::Shared,
            Operation::Preview,
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), initial);
        update(
            &path,
            &home,
            &binary,
            CodexFrontend::Shared,
            Operation::Install,
        )
        .unwrap();
        let shared = fs::read(&path).unwrap();
        update(
            &path,
            &home,
            &binary,
            CodexFrontend::Shared,
            Operation::Install,
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), shared);
        let status = update(
            &path,
            &home,
            &binary,
            CodexFrontend::Shared,
            Operation::Status,
        )
        .unwrap();
        assert!(
            status
                .iter()
                .all(|row| row.background && row.matches_profile)
        );
        update(
            &path,
            &home,
            &binary,
            CodexFrontend::Shared,
            Operation::Remove,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            legacy
        );
    }
}
