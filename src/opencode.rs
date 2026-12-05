use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    Home, Tool,
    capture_catalog::Source,
    capture_policy::Policy,
    config::atomic_write,
    hooks::{Action, Frontend},
    queue,
    trace::{self, TraceEvent},
};

const MANAGED: &str = "// Managed by AINotify OpenCode v2 integration\n";
const PLUGIN_SOURCE: &str = "opencode-plugin-v2";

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
              AND json_extract(payload, '$.source') IN ('opencode-sse-v1', 'opencode-sse-v2', 'opencode-plugin-v2');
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
    enrich_plugin_terminal(&transaction, event, &id)?;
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

fn enrich_plugin_terminal(tx: &Transaction<'_>, event: &TraceEvent, id: &str) -> Result<()> {
    let Some(frontend) = &event.frontend else {
        return Ok(());
    };
    let Some(source) = event
        .source
        .as_deref()
        .filter(|source| source.starts_with("opencode-sse-"))
    else {
        return Ok(());
    };
    let previous: Option<String> = tx
        .query_row(
            "SELECT client_id FROM events WHERE id = ?1 AND json_extract(payload, '$.source') = ?2
             AND client_id IN ('opencode', ?3)",
            params![id, PLUGIN_SOURCE, frontend.id()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(previous) = previous else {
        return Ok(());
    };
    tx.execute(
        "UPDATE events SET payload = json_set(payload,
            '$.frontend', json(?2), '$.frontend_basis', 'explicit_binding',
            '$.source', ?3, '$.native_event', ?4, '$.model', ?5) WHERE id = ?1",
        params![
            id,
            serde_json::to_string(frontend)?,
            source,
            event.native_event,
            event.model
        ],
    )?;
    if previous != frontend.id() {
        tx.execute(
            "INSERT INTO trace_sessions(client_id, session_id, label, first_at, last_at, revision)
             SELECT client_id, session_id, json_extract(payload, '$.frontend.label'), seen_at, seen_at, seq
             FROM events WHERE id = ?1
             ON CONFLICT(client_id, session_id) DO UPDATE SET
               first_at = min(trace_sessions.first_at, excluded.first_at),
               last_at = max(trace_sessions.last_at, excluded.last_at),
               revision = trace_sessions.revision + 1",
            [id],
        )?;
        tx.execute(
            "DELETE FROM trace_sessions WHERE client_id = ?1 AND session_id = ?2
             AND NOT EXISTS (SELECT 1 FROM events WHERE client_id = ?1 AND session_id = ?2)",
            params![previous, event.session_id],
        )?;
        tx.execute(
            "UPDATE trace_sessions SET
                 first_at = (SELECT min(seen_at) FROM events WHERE client_id = ?1 AND session_id = ?2),
                 last_at = (SELECT max(seen_at) FROM events WHERE client_id = ?1 AND session_id = ?2),
                 revision = revision + 1
             WHERE client_id = ?1 AND session_id = ?2",
            params![previous, event.session_id],
        )?;
    }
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
    let frontend = frontend.unwrap_or(Frontend::new("opencode".into(), "OpenCode".into())?);
    let client = match frontend.id() {
        "opencode-cli" | "opencode-desktop" => frontend.id(),
        _ => "opencode",
    };
    let decision = Policy::load(home)?.decision(client, Source::Plugin, "turn.completed");
    if !decision.capture {
        return Ok(());
    }
    if decision.notify || decision.silent {
        let payload = serde_json::to_vec(&json!({
            "hook_event_name": "Stop",
            "session_id": &completion.session_id,
            "turn_id": &completion.message_id,
            "cwd": &completion.cwd,
            "last_assistant_message": &completion.message,
        }))?;
        queue::capture_with_identity(
            home,
            Tool::OpenCode,
            Some(frontend.clone()),
            &payload[..],
            Some((id, completion.occurred_at_ms)),
        )?;
    }
    if let (Some(session_id), Some(turn_id)) = (
        trace::field(Some(completion.session_id), 512),
        trace::field(Some(completion.message_id), 512),
    ) {
        if !trace::store_path(home).is_file() {
            trace::prepare(home)?;
        }
        let mut db = trace::writable(home)?;
        confirm(
            &mut db,
            &TraceEvent {
                schema_version: 1,
                id,
                tool: Tool::OpenCode.key().to_owned(),
                frontend_basis: Some(
                    if client == "opencode" {
                        "shared_unresolved"
                    } else {
                        "explicit_binding"
                    }
                    .to_owned(),
                ),
                frontend: Some(frontend),
                kind: "turn.completed".to_owned(),
                native_event: "session.execution.succeeded".to_owned(),
                source: Some(PLUGIN_SOURCE.to_owned()),
                observed_at_ms: completion.occurred_at_ms,
                collected_at_ms: Some(queue::now()),
                session_id,
                turn_id: Some(turn_id),
                model: None,
                tool_name: None,
                call_id: None,
                agent_id: None,
                agent_type: None,
                status: Some("completed".to_owned()),
                model_metric: None,
            },
            None,
            None,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_only_rule_keeps_trace_and_stream_joins_it_under_the_bound_client() {
        let directory = tempfile::tempdir().unwrap();
        let home = Home(directory.path().to_owned());
        crate::Config::new(
            "test",
            "http://127.0.0.1:59003",
            "only-a-test-writer-token-0000",
            true,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        crate::capture_policy::apply(
            &home,
            serde_json::from_value(json!({"revision":0,"rules":[{
                "key":{"client":"opencode","source":"plugin","action":"turn.completed"},
                "decision":{"capture":true,"notify":false}
            }]}))
            .unwrap(),
        )
        .unwrap();
        let payload = br#"{"session_id":"ses_a","message_id":"msg_b","occurred_at_ms":10,"cwd":"fixture","message":"private fixture reply"}"#;
        capture(&home, None, payload.as_slice()).unwrap();
        assert!(!home.queue_path().exists());
        let mut rows = trace::recent(&home, Some("ses_a"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        let mut terminal = rows.pop().unwrap();
        assert_eq!(terminal.id, completion_id("ses_a", "msg_b"));
        assert_eq!(terminal.source.as_deref(), Some(PLUGIN_SOURCE));
        assert_eq!(terminal.frontend.as_ref().unwrap().id(), "opencode");
        assert!(
            !serde_json::to_string(&terminal)
                .unwrap()
                .contains("private fixture reply")
        );

        terminal.frontend =
            Some(Frontend::new("opencode-desktop".into(), "OpenCode Desktop".into()).unwrap());
        terminal.source = Some("opencode-sse-v2".into());
        terminal.native_event = "session.execution.succeeded".into();
        terminal.model = Some("fixture/demo".into());
        let mut db = trace::writable(&home).unwrap();
        confirm(&mut db, &terminal, None, None).unwrap();
        confirm(&mut db, &terminal, None, None).unwrap();
        let rows = trace::recent(&home, Some("ses_a"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].frontend.as_ref().unwrap().id(), "opencode-desktop");
        assert_eq!(rows[0].model.as_deref(), Some("fixture/demo"));
        let mut bindings = db
            .prepare("SELECT client_id FROM trace_sessions ORDER BY client_id")
            .unwrap();
        let clients = bindings
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(clients, ["opencode-desktop"]);
        let mut confirmations = db
            .prepare("SELECT source FROM opencode_terminal_sources ORDER BY source")
            .unwrap();
        let sources = confirmations
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(sources, [PLUGIN_SOURCE, "opencode-sse-v2"]);
    }
}
