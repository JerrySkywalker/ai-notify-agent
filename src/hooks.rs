use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Home, atomic_write};

#[derive(Clone, Copy, ValueEnum)]
pub enum Tool {
    Codex,
    ClaudeCode,
    CursorIde,
    CopilotCli,
    #[value(name = "opencode")]
    OpenCode,
}

impl Tool {
    pub const ALL: [Tool; 5] = [
        Tool::Codex,
        Tool::ClaudeCode,
        Tool::CursorIde,
        Tool::CopilotCli,
        Tool::OpenCode,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Tool::Codex => "codex",
            Tool::ClaudeCode => "claude-code",
            Tool::CursorIde => "cursor-ide",
            Tool::CopilotCli => "copilot-cli",
            Tool::OpenCode => "opencode",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::Codex => "Codex",
            Tool::ClaudeCode => "Claude Code",
            Tool::CursorIde => "Cursor IDE",
            Tool::CopilotCli => "GitHub Copilot CLI",
            Tool::OpenCode => "OpenCode",
        }
    }

    pub fn settings(self, home: Option<&Path>) -> Result<PathBuf> {
        let (env_key, default_dir, filename) = match self {
            Tool::Codex => ("CODEX_HOME", ".codex", "hooks.json"),
            Tool::ClaudeCode => ("CLAUDE_CONFIG_DIR", ".claude", "settings.json"),
            Tool::CursorIde => return crate::cursor::settings(home),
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

#[derive(Clone, Deserialize, Serialize)]
pub struct Frontend {
    id: String,
    label: String,
}

impl Frontend {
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
    if !matches!(action, Action::Install(_)) && hooks.get("Stop").is_none() {
        return Ok(false);
    }
    let stops = hooks
        .entry("Stop")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("Stop hooks must be a JSON array")?;
    let mut found = false;
    for entry in stops.iter_mut() {
        if let Some(commands) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            let before = commands.len();
            commands.retain(|command| {
                !command
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(owned)
            });
            if commands.len() != before {
                found = true;
                if commands.is_empty() {
                    *entry = Value::Null;
                }
            }
        }
    }
    stops.retain(|entry| !entry.is_null());
    if matches!(action, Action::Status) {
        return Ok(found);
    }
    if matches!(action, Action::Remove) && !found {
        return Ok(false);
    }
    if let Action::Install(frontend) = &action {
        let command = command(tool, home, binary, frontend.as_ref())?;
        stops.push(json!({"hooks": [{"type": "command", "command": command}]}));
    }
    if found && matches!(action, Action::Remove) && stops.is_empty() {
        hooks.remove("Stop");
    }
    if updated != root {
        let mut bytes = serde_json::to_vec_pretty(&updated)?;
        bytes.push(b'\n');
        atomic_write(path, &bytes)?;
    }
    Ok(matches!(action, Action::Install(_)))
}

const OWNER: &str = "--managed-ainotify-hook";

#[cfg(windows)]
fn command(tool: Tool, home: &Home, binary: &Path, frontend: Option<&Frontend>) -> Result<String> {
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

    let script = format!(
        "[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); \
        $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
        [Console]::In.ReadToEnd() | & {} --home {} hook {} {source}{}; exit $LASTEXITCODE",
        quote(binary)?,
        quote(&home.0)?,
        tool.key(),
        OWNER,
    );
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Ok(format!(
        "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
        STANDARD.encode(bytes)
    ))
}

#[cfg(not(windows))]
fn command(tool: Tool, home: &Home, binary: &Path, frontend: Option<&Frontend>) -> Result<String> {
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
    Ok(format!(
        "{} --home {} hook {} {source}{}",
        quote(binary)?,
        quote(&home.0)?,
        tool.key(),
        OWNER
    ))
}

fn owned(command: &str) -> bool {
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
                .ends_with(&format!(" {OWNER}; exit $LASTEXITCODE"));
        }
    }
    command.ends_with(&format!(" {OWNER}"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
