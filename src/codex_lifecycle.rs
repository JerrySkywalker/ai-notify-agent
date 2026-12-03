use std::{fs, path::Path};

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Home, Tool,
    config::atomic_write,
    hooks::{Frontend, command_with_event, owns_trace},
    trace,
};

const EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "Session start"),
    ("UserPromptSubmit", "Prompt submitted"),
    ("PreModelRequest", "Model request"),
    ("PostModelRequest", "Model result"),
    ("PreToolUse", "Tool start"),
    ("PostToolUse", "Tool result"),
    ("PermissionRequest", "Permission requested"),
    ("PreCompact", "Context compaction start"),
    ("PostCompact", "Context compaction result"),
    ("SubagentStart", "Subagent start"),
    ("SubagentStop", "Subagent stop"),
    ("Interrupt", "Interrupt observed"),
    ("Stop", "Stop observed"),
];

#[derive(Clone, Copy, ValueEnum)]
pub enum Operation {
    Preview,
    Install,
    Remove,
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum CodexFrontend {
    Desktop,
    Cli,
}

impl CodexFrontend {
    pub fn identity(self) -> Result<Frontend> {
        let (id, label) = match self {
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
}

pub fn update(
    path: &Path,
    home: &Home,
    binary: &Path,
    frontend: CodexFrontend,
    operation: Operation,
) -> Result<Vec<Binding>> {
    let editing = matches!(operation, Operation::Install | Operation::Remove);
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
    let mut result = Vec::with_capacity(EVENTS.len());
    let mut found_managed = false;
    for &(name, label) in EVENTS {
        let title = format!("AI Notify — {label}");
        let mut replacement = if matches!(operation, Operation::Install) {
            Some(json!({
                "type": "command",
                "command": command_with_event(Tool::Codex, home, binary, Some(&frontend), Some(name))?,
                "statusMessage": title,
                "async": true,
                "timeout": 2
            }))
        } else {
            None
        };
        let mut installed = false;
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
            background: true,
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
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(run(Operation::Preview).len(), EVENTS.len());
        assert!(!home.0.exists());
        run(Operation::Install);
        let bytes = fs::read(&path).unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let stop = &doc["hooks"]["Stop"][1]["hooks"][0];
        assert_eq!(stop["async"], true);
        assert_eq!(stop["statusMessage"], "AI Notify — Stop observed");
        assert_eq!(doc["hooks"]["SessionEnd"], original["hooks"]["SessionEnd"]);
        assert!(
            run(Operation::Status)
                .iter()
                .all(|binding| binding.installed)
        );
        run(Operation::Install);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        run(Operation::Remove);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            original
        );
    }
}
