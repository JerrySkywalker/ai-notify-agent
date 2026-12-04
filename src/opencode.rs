use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    Home, Tool,
    config::atomic_write,
    hooks::{Action, Frontend},
    queue,
    trace::{self, TraceEvent},
};

const MANAGED: &str = "// Managed by AINotify OpenCode v2 integration\n";

pub fn settings(root: Option<&Path>) -> Result<PathBuf> {
    let config = if let Some(root) = root {
        root.to_owned()
    } else if let Some(root) = env::var_os("OPENCODE_CONFIG_DIR") {
        PathBuf::from(root)
    } else if let Some(root) = env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(root).join("opencode")
    } else {
        let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        PathBuf::from(env::var_os(key).context("cannot locate user home")?)
            .join(".config")
            .join("opencode")
    };
    Ok(config.join("plugins").join("ainotify.js"))
}

pub fn update(path: &Path, home: &Home, binary: &Path, action: Action) -> Result<bool> {
    let installed = match fs::read(path) {
        Ok(bytes) if bytes.starts_with(MANAGED.as_bytes()) => true,
        Ok(_) => bail!("the OpenCode plugin file contains content that AINotify does not own"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    match action {
        Action::Status => Ok(installed),
        Action::Remove => {
            if installed {
                fs::remove_file(path)?;
            }
            Ok(false)
        }
        Action::Install(frontend) => {
            let mut arguments = vec![
                "--home".to_owned(),
                home.0
                    .to_str()
                    .context("collector path must be Unicode")?
                    .to_owned(),
                "hook".to_owned(),
                "opencode".to_owned(),
            ];
            if let Some(frontend) = frontend {
                arguments.push(frontend.argument()?.trim().to_owned());
            }
            let binary = binary
                .to_str()
                .context("collector binary path must be Unicode")?;
            let config = json!({"binary": binary, "arguments": arguments});
            let plugin = include_str!("opencode-plugin.js")
                .replace("/* AINOTIFY_CONFIG */ null", &config.to_string());
            atomic_write(path, format!("{MANAGED}{plugin}").as_bytes())?;
            Ok(true)
        }
    }
}

#[derive(Deserialize)]
struct Completion {
    session_id: String,
    message_id: String,
    occurred_at_ms: i64,
    cwd: String,
    message: String,
}

pub(crate) fn completion_id(session: &str, message: &str) -> Uuid {
    let identity = json!(["ainotify:opencode", session, message]).to_string();
    Uuid::new_v5(&Uuid::NAMESPACE_OID, identity.as_bytes())
}

pub(crate) fn prepare(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS opencode_terminal_sources (
            event_id TEXT NOT NULL REFERENCES events(id),
            source TEXT NOT NULL,
            local_turn_id TEXT,
            PRIMARY KEY(event_id, source)
        ) WITHOUT ROWID;
        INSERT OR IGNORE INTO opencode_terminal_sources (event_id, source)
            SELECT id, json_extract(payload, '$.source') FROM events
            WHERE kind = 'turn.completed'
              AND json_extract(payload, '$.source') IN ('opencode-sse-v1', 'opencode-sse-v2');
        CREATE TRIGGER IF NOT EXISTS trace_opencode_confirmation_insert
        AFTER INSERT ON opencode_terminal_sources BEGIN
          UPDATE trace_sessions SET revision = revision + 1 WHERE (client_id, session_id) =
            (SELECT client_id, session_id FROM events WHERE id = new.event_id);
        END;",
    )?;
    Ok(())
}

pub(crate) fn confirm(
    db: &mut Connection,
    event: &TraceEvent,
    delivery: Option<crate::capture_policy::Delivery>,
    local_turn: Option<&str>,
) -> Result<()> {
    let transaction = db.transaction()?;
    trace::insert(&transaction, event)?;
    let id = event.id.to_string();
    let changed = transaction.execute(
        "INSERT OR IGNORE INTO opencode_terminal_sources(event_id, source, local_turn_id)
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM events WHERE id = ?1)",
        params![id, event.source, local_turn],
    )?;
    if changed != 0
        && let Some(delivery) = delivery
    {
        trace::enqueue_terminal(&transaction, &id, delivery)?;
    }
    transaction.commit()?;
    Ok(())
}

pub fn capture(home: &Home, frontend: Option<Frontend>, input: impl Read) -> Result<()> {
    let mut bytes = Vec::new();
    input.take(queue::HOOK_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > queue::HOOK_LIMIT {
        bail!("OpenCode completion exceeds local input limit");
    }
    let completion: Completion =
        serde_json::from_slice(&bytes).context("invalid OpenCode completion")?;
    if completion.session_id.is_empty()
        || completion.message_id.is_empty()
        || completion.occurred_at_ms <= 0
    {
        return Ok(());
    }
    let id = completion_id(&completion.session_id, &completion.message_id);
    let payload = serde_json::to_vec(&json!({
        "hook_event_name": "Stop",
        "session_id": completion.session_id,
        "turn_id": completion.message_id,
        "cwd": completion.cwd,
        "last_assistant_message": completion.message,
    }))?;
    queue::capture_with_identity(
        home,
        Tool::OpenCode,
        frontend,
        &payload[..],
        Some((id, completion.occurred_at_ms)),
    )?;
    Ok(())
}
