use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Home, atomic_write, private_dir};

#[derive(Clone, Copy, ValueEnum)]
pub enum Tool {
    Codex,
    ClaudeCode,
    CursorIde,
    GrokBuild,
    #[value(alias = "agy")]
    AgyCli,
    CopilotCli,
    #[value(name = "opencode")]
    OpenCode,
}

impl Tool {
    pub const ALL: [Tool; 7] = [
        Tool::Codex,
        Tool::ClaudeCode,
        Tool::CursorIde,
        Tool::GrokBuild,
        Tool::AgyCli,
        Tool::CopilotCli,
        Tool::OpenCode,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Tool::Codex => "codex",
            Tool::ClaudeCode => "claude-code",
            Tool::CursorIde => "cursor-ide",
            Tool::GrokBuild => "grok-build",
            Tool::AgyCli => "agy-cli",
            Tool::CopilotCli => "copilot-cli",
            Tool::OpenCode => "opencode",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::Codex => "Codex",
            Tool::ClaudeCode => "Claude Code",
            Tool::CursorIde => "Grok Build (Cursor-compatible)",
            Tool::GrokBuild => "Grok Build Terminal",
            Tool::AgyCli => "Antigravity CLI (agy)",
            Tool::CopilotCli => "GitHub Copilot CLI",
            Tool::OpenCode => "OpenCode",
        }
    }

    pub fn settings(self, home: Option<&Path>) -> Result<PathBuf> {
        let (env_key, default_dir, filename) = match self {
            Tool::Codex => ("CODEX_HOME", ".codex", "hooks.json"),
            Tool::ClaudeCode => ("CLAUDE_CONFIG_DIR", ".claude", "settings.json"),
            Tool::CursorIde => return crate::cursor::settings(home),
            Tool::GrokBuild => {
                let dir = home.map(Path::to_owned).or_else(|| {
                    env::var_os("GROK_HOME").map(|value| PathBuf::from(value).join("hooks"))
                });
                let dir = match dir {
                    Some(dir) => dir,
                    None => user_home()?.join(".grok/hooks"),
                };
                return Ok(dir.join("ainotify.json"));
            }
            Tool::AgyCli => return crate::agy::settings(home),
            Tool::CopilotCli => return crate::copilot::settings(home),
            Tool::OpenCode => return crate::opencode::settings(home),
        };
        let dir = if let Some(home) = home {
            home.to_path_buf()
        } else if let Some(value) = env::var_os(env_key) {
            PathBuf::from(value)
        } else {
            let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            PathBuf::from(env::var_os(key).context("cannot locate user home")?).join(default_dir)
        };
        Ok(dir.join(filename))
    }
}

pub(crate) fn user_home() -> Result<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    Ok(PathBuf::from(
        env::var_os(key).context("cannot locate user home")?,
    ))
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Frontend {
    id: String,
    label: String,
}

impl Frontend {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub fn new(id: String, label: String) -> Result<Self> {
        let label = label.trim().to_owned();
        if id.is_empty()
            || id.len() > 64
            || !id.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.".contains(&byte)
            })
            || label.is_empty()
            || label.len() > 128
            || label.chars().any(char::is_control)
        {
            bail!("use a lowercase frontend ID and a display label of at most 128 bytes");
        }
        Ok(Self { id, label })
    }

    pub(crate) fn argument(&self) -> Result<String> {
        Ok(format!(
            "--frontend={} ",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        ))
    }

    pub fn from_hook_arg(value: Option<&str>) -> Result<Option<Self>> {
        if let Some(value) = value {
            let source: Self = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(value)?)?;
            return Self::new(source.id, source.label).map(Some);
        }
        let Some(id) = env::var_os("AINOTIFY_FRONTEND_ID") else {
            return Ok(None);
        };
        let id = id
            .into_string()
            .map_err(|_| anyhow::anyhow!("frontend ID must be Unicode"))?;
        let label = env::var("AINOTIFY_FRONTEND_LABEL").unwrap_or_else(|_| id.clone());
        Self::new(id, label).map(Some)
    }
}

pub enum Action {
    Install(Option<Frontend>),
    Remove,
    Status,
}

pub(crate) fn lock_codex_hooks(path: &Path) -> Result<fs::File> {
    let parent = path
        .parent()
        .context("Codex hook configuration has no parent directory")?;
    private_dir(parent)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join("ainotify-hooks.lock"))?;
    lock.try_lock()
        .context("another AINotify process is editing Codex hooks")?;
    Ok(lock)
}

pub fn update(tool: Tool, path: &Path, home: &Home, binary: &Path, action: Action) -> Result<bool> {
    if matches!(tool, Tool::OpenCode) {
        return crate::opencode::update(path, home, binary, action);
    }
    if matches!(tool, Tool::CopilotCli) {
        return crate::copilot::update(path, home, binary, action);
    }
    if matches!(tool, Tool::CursorIde) {
        return crate::cursor::update(path, home, binary, action);
    }
    if matches!(tool, Tool::AgyCli) {
        return crate::agy::update(path, home, binary, action);
    }
    let _lock = if matches!(tool, Tool::Codex)
        && (matches!(action, Action::Install(_))
            || matches!(action, Action::Remove) && path.try_exists()?)
    {
        Some(lock_codex_hooks(path)?)
    } else {
        None
    };
    let root = match fs::read(path) {
        Ok(bytes) => {
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
            serde_json::from_slice::<Value>(bytes)
                .context("tool hook configuration is not valid JSON")?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(err.into()),
    };
    let mut updated = root.clone();
    let root_object = updated
        .as_object_mut()
        .context("tool settings must be a JSON object")?;
    if !matches!(action, Action::Install(_)) && root_object.get("hooks").is_none() {
        return Ok(false);
    }
    let hooks = root_object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("tool hooks must be a JSON object")?;
    let handler = if let Action::Install(frontend) = &action {
        let command = command(tool, home, binary, frontend.as_ref())?;
        let mut handler = json!({"type": "command", "command": command});
        if matches!(tool, Tool::Codex) {
            handler["statusMessage"] = json!("AI Notify — Turn complete");
        }
        if matches!(tool, Tool::GrokBuild) {
            handler["timeout"] = json!(3);
        }
        Some(handler)
    } else {
        None
    };
    let events = if matches!(tool, Tool::GrokBuild) {
        crate::grok::HOOKS.iter().map(|hook| hook.native).collect()
    } else {
        vec!["Stop"]
    };
    let mut found = false;
    for event in events {
        if handler.is_none() && !hooks.contains_key(event) {
            continue;
        }
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .with_context(|| format!("{event} hooks must be a JSON array"))?;
        let mut replacement = handler.clone();
        let mut found_event = false;
        for entry in entries.iter_mut() {
            if let Some(commands) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
                let before = commands.len();
                commands.retain_mut(|command| {
                    let is_managed = command
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(owned);
                    if !is_managed {
                        return true;
                    }
                    found_event = true;
                    if let Some(handler) = replacement.take() {
                        *command = handler;
                        return true;
                    }
                    false
                });
                if before > 0 && commands.is_empty() {
                    *entry = Value::Null;
                }
            }
        }
        entries.retain(|entry| !entry.is_null());
        if let Some(handler) = replacement {
            entries.push(json!({"hooks": [handler]}));
        }
        if found_event && matches!(action, Action::Remove) && entries.is_empty() {
            hooks.remove(event);
        }
        found |= found_event;
    }
    if matches!(action, Action::Status) {
        return Ok(found);
    }
    if matches!(action, Action::Remove) && !found {
        return Ok(false);
    }
    if updated != root {
        let mut bytes = serde_json::to_vec_pretty(&updated)?;
        bytes.push(b'\n');
        atomic_write(path, &bytes)?;
    }
    Ok(matches!(action, Action::Install(_)))
}

const OWNER: &str = "--managed-ainotify-hook";
const TRACE_OWNER: &str = "--managed-ainotify-trace";

fn command_owner(tool: Tool, event: Option<&str>) -> &'static str {
    if matches!(tool, Tool::Codex) && event.is_some() {
        TRACE_OWNER
    } else {
        OWNER
    }
}

#[cfg(windows)]
pub(crate) fn command_with_event(
    tool: Tool,
    home: &Home,
    binary: &Path,
    frontend: Option<&Frontend>,
    event: Option<&str>,
) -> Result<String> {
    let owner = command_owner(tool, event);
    let source = frontend
        .map(Frontend::argument)
        .transpose()?
        .unwrap_or_default();
    use base64::{Engine, engine::general_purpose::STANDARD};

    fn quote(path: &Path) -> Result<String> {
        let path = path.to_str().context("hook path must be Unicode")?;
        if path.contains(['\r', '\n']) {
            bail!("hook path must stay on one line");
        }
        Ok(format!("'{}'", path.replace('\'', "''")))
    }

    let event = event
        .map(|event| format!("--event={event} "))
        .unwrap_or_default();
    let script = format!(
        "[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); \
        $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
        [Console]::In.ReadToEnd() | & {} --home {} hook {} {event}{source}{}; exit $LASTEXITCODE",
        quote(binary)?,
        quote(&home.0)?,
        tool.key(),
        owner,
    );
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Ok(format!(
        "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
        STANDARD.encode(bytes)
    ))
}

#[cfg(not(windows))]
pub(crate) fn command_with_event(
    tool: Tool,
    home: &Home,
    binary: &Path,
    frontend: Option<&Frontend>,
    event: Option<&str>,
) -> Result<String> {
    let owner = command_owner(tool, event);
    let source = frontend
        .map(Frontend::argument)
        .transpose()?
        .unwrap_or_default();
    fn quote(path: &Path) -> Result<String> {
        let value = path.to_str().context("hook path must be Unicode")?;
        if value.contains(['\r', '\n']) {
            bail!("hook path must stay on one line");
        }
        Ok(format!("'{}'", value.replace('\'', "'\\''")))
    }
    let event = event
        .map(|event| format!("--event={event} "))
        .unwrap_or_default();
    Ok(format!(
        "{} --home {} hook {} {event}{source}{}",
        quote(binary)?,
        quote(&home.0)?,
        tool.key(),
        owner
    ))
}

fn command(tool: Tool, home: &Home, binary: &Path, frontend: Option<&Frontend>) -> Result<String> {
    command_with_event(tool, home, binary, frontend, None)
}

pub(crate) fn owned(command: &str) -> bool {
    owns(command, OWNER)
}

pub(crate) fn owns_trace(command: &str) -> bool {
    owns(command, TRACE_OWNER)
}

fn owns(command: &str, marker: &str) -> bool {
    #[cfg(windows)]
    {
        use base64::{Engine, engine::general_purpose::STANDARD};
        if let Some(encoded) =
            command.strip_prefix("powershell.exe -NoProfile -NonInteractive -EncodedCommand ")
            && let Ok(bytes) = STANDARD.decode(encoded)
        {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|word| u16::from_le_bytes([word[0], word[1]]))
                .collect();
            return String::from_utf16_lossy(&units)
                .ends_with(&format!(" {marker}; exit $LASTEXITCODE"));
        }
    }
    command.ends_with(&format!(" {marker}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_upgrades_the_stop_hook_into_a_managed_group() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        let path = temp.path().join("ainotify.json");
        let binary = temp.path().join("ai-notify-agent");
        let previous_command = command(Tool::GrokBuild, &home, &binary, None).unwrap();
        let unrelated = json!({"type":"command", "command":"user-owned"});
        fs::write(
            &path,
            json!({"hooks":{"Stop":[{"hooks":[{"type":"command", "command":previous_command}, unrelated]}]}}).to_string(),
        )
        .unwrap();
        assert!(update(Tool::GrokBuild, &path, &home, &binary, Action::Status).unwrap());
        for _ in 0..2 {
            update(
                Tool::GrokBuild,
                &path,
                &home,
                &binary,
                Action::Install(None),
            )
            .unwrap();
        }
        let installed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            installed["hooks"].as_object().unwrap().len(),
            crate::grok::HOOKS.len()
        );
        for event in crate::grok::HOOKS {
            let group = &installed["hooks"][event.native];
            assert_eq!(group.as_array().unwrap().len(), 1);
            assert_eq!(group[0]["hooks"][0]["timeout"], 3);
            assert!(group[0]["hooks"][0].get("failClosed").is_none());
        }
        assert_eq!(installed["hooks"]["Stop"][0]["hooks"][1], unrelated);
        update(Tool::GrokBuild, &path, &home, &binary, Action::Remove).unwrap();
        let removed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(removed, json!({"hooks":{"Stop":[{"hooks":[unrelated]}]}}));
    }

    #[test]
    fn installation_and_removal_preserve_other_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        let path = temp.path().join("custom settings").join("settings.json");
        let binary = temp.path().join("tool path").join("agent");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = json!({
            "unrelated": true,
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "other"}]}]}
        });
        fs::write(&path, original.to_string()).unwrap();
        for _ in 0..2 {
            assert!(
                update(
                    Tool::ClaudeCode,
                    &path,
                    &home,
                    &binary,
                    Action::Install(None)
                )
                .unwrap()
            );
        }
        assert!(update(Tool::ClaudeCode, &path, &home, &binary, Action::Status).unwrap());
        let changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(changed["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert!(!update(Tool::ClaudeCode, &path, &home, &binary, Action::Remove).unwrap());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            original
        );
    }

    #[test]
    fn codex_upgrade_names_the_legacy_hook_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        let path = temp.path().join("hooks.json");
        let binary = temp.path().join("ai-notify-agent");
        let installed = command(Tool::Codex, &home, &binary, None).unwrap();
        let unrelated = json!({"hooks": [{"type": "command", "command": "user-owned", "statusMessage": "User hook"}]});
        let original = json!({
            "description": "My hooks",
            "hooks": {"Stop": [
                {"hooks": [{"type": "command", "command": installed}]},
                unrelated
            ]}
        });
        fs::write(&path, original.to_string()).unwrap();

        update(Tool::Codex, &path, &home, &binary, Action::Install(None)).unwrap();
        let expected: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(expected["description"], original["description"]);
        assert_eq!(expected["hooks"]["Stop"][1], unrelated);
        let managed = &expected["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(managed["statusMessage"], "AI Notify — Turn complete");
        assert_eq!(managed["command"], installed);
        assert!(managed.get("name").is_none());

        let once = fs::read(&path).unwrap();
        update(Tool::Codex, &path, &home, &binary, Action::Install(None)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), once);
    }
}
