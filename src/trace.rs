use std::{io::Read, path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    Home,
    config::{atomic_write, private_dir},
    hooks::Frontend,
    queue,
};

#[derive(Deserialize)]
struct CodexHook {
    hook_event_name: String,
    session_id: String,
    turn_id: Option<String>,
    model: Option<String>,
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    call_id: Option<String>,
    agent_id: Option<String>,
    agent_type: Option<String>,
    source: Option<String>,
    trigger: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct CodexNotification {
    method: String,
    params: CodexTurnParams,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexTurnParams {
    thread_id: String,
    turn: CodexTurn,
}

#[derive(Deserialize)]
struct CodexTurn {
    id: String,
    status: String,
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Serialize, Deserialize)]
pub struct TraceEvent {
    pub schema_version: u8,
    pub id: Uuid,
    pub tool: String,
    pub frontend: Option<Frontend>,
    pub kind: String,
    pub native_event: String,
    #[serde(default)]
    pub source: Option<String>,
    pub observed_at_ms: i64,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    pub call_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub status: Option<String>,
}

fn store_path(home: &Home) -> PathBuf {
    home.0.join("trace-v1").join("events.sqlite3")
}

pub(crate) fn prepare(home: &Home) -> Result<()> {
    let path = store_path(home);
    private_dir(path.parent().context("trace store needs a parent")?)?;
    let db = Connection::open(path)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS events (
            seq INTEGER PRIMARY KEY,
            id TEXT NOT NULL UNIQUE,
            session_id TEXT NOT NULL,
            payload TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS events_session ON events(session_id, seq);
        CREATE TABLE IF NOT EXISTS confirmed_turn_outbox (
            event_id TEXT PRIMARY KEY REFERENCES events(id)
        );",
    )?;
    Ok(())
}

fn field(value: Option<String>, max: usize) -> Option<String> {
    value.filter(|text| {
        !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
    })
}

pub fn capture_codex(
    home: &Home,
    frontend: Option<Frontend>,
    expected: &str,
    input: impl Read,
) -> Result<()> {
    let hook: CodexHook = queue::read_hook_input(input).context("invalid Codex trace payload")?;
    ensure!(
        hook.hook_event_name == expected,
        "unexpected Codex trace event"
    );
    let kind = match expected {
        "SessionStart" if hook.source.as_deref() == Some("resume") => "session.resumed",
        "SessionStart" => "session.started",
        "UserPromptSubmit" => "turn.input",
        "PreModelRequest" => "model.requested",
        "PostModelRequest" => "model.responded",
        "PreToolUse" => "tool.started",
        "PostToolUse" => "tool.result_observed",
        "PermissionRequest" => "permission.requested",
        "PreCompact" => "context.compacting",
        "PostCompact" => "context.compacted",
        "SubagentStart" => "subagent.started",
        "SubagentStop" => "subagent.completed",
        "Stop" => "turn.stop_observed",
        "Interrupt" => "turn.interrupt_observed",
        _ => anyhow::bail!("unregistered Codex trace event"),
    };
    let event = TraceEvent {
        schema_version: 1,
        id: Uuid::new_v4(),
        tool: "codex".to_owned(),
        frontend,
        kind: kind.to_owned(),
        native_event: hook.hook_event_name,
        source: Some("codex-hook".to_owned()),
        observed_at_ms: queue::now(),
        session_id: field(Some(hook.session_id), 512).context("missing Codex session identity")?,
        turn_id: field(hook.turn_id, 512),
        model: field(hook.model, 128),
        tool_name: field(hook.tool_name, 128),
        call_id: field(hook.call_id.or(hook.tool_use_id), 512),
        agent_id: field(hook.agent_id, 512),
        agent_type: field(hook.agent_type, 128),
        status: field(hook.status.or(hook.source).or(hook.trigger), 64),
    };
    insert(&writable(home)?, &event)?;
    Ok(())
}

fn writable(home: &Home) -> Result<Connection> {
    let db = Connection::open_with_flags(store_path(home), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(15))?;
    // Bound the data file independently of the sender's queue quota.
    db.pragma_update(None, "max_page_count", 16384)?;
    Ok(db)
}

fn insert(db: &Connection, event: &TraceEvent) -> Result<bool> {
    db.execute(
        "INSERT INTO events (id, session_id, payload) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO NOTHING",
        params![
            event.id.to_string(),
            event.session_id,
            serde_json::to_string(&event)?
        ],
    )
    .map(|affected| affected == 1)
    .map_err(Into::into)
}

pub fn record_codex_terminal(home: &Home, frontend: Frontend, input: impl Read) -> Result<()> {
    let notification: CodexNotification =
        queue::read_hook_input(input).context("invalid Codex app-server notification")?;
    ensure!(
        notification.method == "turn/completed",
        "expected turn/completed"
    );
    let turn = notification.params.turn;
    let kind = match turn.status.as_str() {
        "completed" if turn.error.is_none() => "turn.completed",
        "failed" | "completed" => "turn.failed",
        "interrupted" => "turn.cancelled",
        _ => anyhow::bail!("unknown Codex terminal status"),
    };
    let session = field(Some(notification.params.thread_id), 512).context("missing thread ID")?;
    let turn_id = field(Some(turn.id), 512).context("missing turn ID")?;
    let key = serde_json::to_vec(&("ainotify:codex-terminal", &session, &turn_id))?;
    let event = TraceEvent {
        schema_version: 1,
        id: Uuid::new_v5(&Uuid::NAMESPACE_URL, &key),
        tool: "codex".into(),
        frontend: Some(frontend),
        kind: kind.to_owned(),
        native_event: notification.method,
        source: Some("codex-app-server".to_owned()),
        observed_at_ms: queue::now(),
        session_id: session,
        turn_id: Some(turn_id),
        model: None,
        tool_name: None,
        call_id: None,
        agent_id: None,
        agent_type: None,
        status: Some(turn.status),
    };
    prepare(home)?;
    let mut db = writable(home)?;
    let transaction = db.transaction()?;
    if insert(&transaction, &event)? && event.kind == "turn.completed" {
        transaction.execute(
            "INSERT INTO confirmed_turn_outbox (event_id) VALUES (?1)",
            [event.id.to_string()],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

pub(crate) fn queue_confirmed_turns(home: &Home) -> Result<()> {
    if !store_path(home).is_file() {
        return Ok(());
    }
    let db = writable(home)?;
    let events = {
        let mut stmt = db.prepare(
            "SELECT events.payload FROM confirmed_turn_outbox
             JOIN events ON events.id = confirmed_turn_outbox.event_id
             ORDER BY events.seq LIMIT 32",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for payload in events {
        let event: TraceEvent = serde_json::from_str(&payload)?;
        let turn = event
            .turn_id
            .context("confirmed trace event has no turn ID")?;
        if !queue::queue_confirmed_codex_turn(
            home,
            event.frontend,
            event.session_id,
            turn,
            event.observed_at_ms,
        )? {
            break;
        }
        db.execute(
            "DELETE FROM confirmed_turn_outbox WHERE event_id = ?1",
            [event.id.to_string()],
        )?;
    }
    Ok(())
}

pub fn recent(home: &Home, session: Option<&str>, limit: u32) -> Result<Vec<TraceEvent>> {
    ensure!((1..=500).contains(&limit), "trace limit must be 1–500");
    let path = store_path(home);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = if session.is_some() {
        db.prepare("SELECT payload FROM events WHERE session_id = ?2 ORDER BY seq DESC LIMIT ?1")?
    } else {
        db.prepare("SELECT payload FROM events ORDER BY seq DESC LIMIT ?1")?
    };
    let mut rows = if let Some(session) = session {
        statement.query(params![limit, session])?
    } else {
        statement.query(params![limit])?
    };
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let value: String = row.get(0)?;
        result.push(serde_json::from_str(&value)?);
    }
    Ok(result)
}

pub fn note_capture_error(home: &Home) {
    let _ = atomic_write(
        &home.0.join("trace-v1").join("capture-error.txt"),
        queue::now().to_string().as_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_only_allowed_fields_and_keeps_stop_as_an_observation() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        prepare(&home).unwrap();
        let input = br#"{"hook_event_name":"Stop","session_id":"s1","turn_id":"t1","cwd":"sensitive-path","last_assistant_message":"sensitive-reply","transcript_path":"sensitive-log"}"#;
        capture_codex(&home, None, "Stop", input.as_slice()).unwrap();
        let records = recent(&home, Some("s1"), 10).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "turn.stop_observed");
        assert_eq!(records[0].turn_id.as_deref(), Some("t1"));
        assert!(
            !serde_json::to_string(&records)
                .unwrap()
                .contains("sensitive-")
        );
        assert!(recent(&home, Some("other"), 10).unwrap().is_empty());
        assert!(capture_codex(&home, None, "PreToolUse", input.as_slice()).is_err());
    }

    #[test]
    fn sends_a_durable_completion_only_after_a_confirmed_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let submission = |payload: &str| {
            record_codex_terminal(
                &home,
                Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap(),
                payload.as_bytes(),
            )
            .unwrap()
        };
        let success = r#"{"method":"turn/completed","params":{"threadId":"session","turn":{"id":"turn","status":"completed","error":null,"items":["discarded"]}}}"#;
        submission(success);
        submission(success);
        submission(
            r#"{"method":"turn/completed","params":{"threadId":"session","turn":{"id":"another","status":"failed","error":{"message":"discarded"}}}}"#,
        );
        queue_confirmed_turns(&home).unwrap();
        assert!(!home.queue_path().exists());
        crate::Config::new(
            "fixture",
            "http://127.0.0.1:5555",
            "fixture-writer-token-0000",
            false,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        queue_confirmed_turns(&home).unwrap();
        queue_confirmed_turns(&home).unwrap();
        submission(success);
        queue_confirmed_turns(&home).unwrap();
        assert_eq!(std::fs::read_dir(home.queue_path()).unwrap().count(), 1);
        let rows = recent(&home, Some("session"), 20).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "turn.failed");
        assert!(!serde_json::to_string(&rows).unwrap().contains("discarded"));
    }
}
