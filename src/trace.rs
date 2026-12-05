use std::{
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use uuid::Uuid;

use crate::{
    Home, Tool,
    capture_catalog::{Key, Source, hook_action},
    capture_policy::Policy,
    codex_passive, codex_rollout,
    config::{atomic_write, private_dir},
    hooks::Frontend,
    queue, trace_details, trace_query,
};

mod hook_handoff;

#[derive(Deserialize)]
struct CodexHook<'a> {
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
    transcript_path: Option<String>,
    #[serde(borrow)]
    prompt: Option<&'a RawValue>,
    #[serde(borrow)]
    tool_input: Option<&'a RawValue>,
    #[serde(borrow)]
    tool_response: Option<&'a RawValue>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend_basis: Option<String>,
    pub observed_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collected_at_ms: Option<i64>,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    pub call_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_metric: Option<crate::trace_metrics::ModelMetric>,
}

pub(crate) fn store_path(home: &Home) -> PathBuf {
    home.0.join("trace-v1").join("events.sqlite3")
}

pub(crate) fn prepare(home: &Home) -> Result<()> {
    let path = store_path(home);
    private_dir(path.parent().context("trace store needs a parent")?)?;
    let db = Connection::open(path)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    ensure_schema(&db)
}

const INITIAL_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS events (
    seq INTEGER PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_session ON events(session_id, seq);
CREATE TABLE IF NOT EXISTS confirmed_turn_outbox (
    event_id TEXT PRIMARY KEY REFERENCES events(id)
);";

pub(crate) const SCHEMA_VERSION: u32 = 9;

pub(crate) fn ensure_schema(db: &Connection) -> Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    let transaction =
        rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let version: u32 = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 1 {
        transaction.execute_batch(INITIAL_SCHEMA)?;
    }
    if version < 2 {
        codex_rollout::prepare(&transaction)?;
    }
    if version < 3 {
        trace_query::prepare(&transaction)?;
    }
    if version < 4 {
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS codex_terminal_sources (
                event_id TEXT NOT NULL REFERENCES events(id),
                source TEXT NOT NULL,
                PRIMARY KEY(event_id, source)
            ) WITHOUT ROWID;
            INSERT OR IGNORE INTO codex_terminal_sources
                SELECT id, json_extract(payload, '$.source') FROM events
                WHERE kind IN ('turn.completed', 'turn.failed', 'turn.cancelled')
                  AND json_extract(payload, '$.source') IN ('codex-app-server', 'codex-rollout');",
        )?;
        trace_query::install_revision_triggers(&transaction)?;
    }
    if version < 5 {
        codex_passive::prepare(&transaction)?;
    }
    if version < 6 {
        crate::opencode::prepare(&transaction)?;
    }
    if version < 7 {
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS silent_turn_outbox (
                event_id TEXT PRIMARY KEY REFERENCES events(id)
            );",
        )?;
    }
    if version < 8 {
        crate::trace_retention::prepare(&transaction)?;
    }
    if version < 9 {
        transaction.execute_batch(
            "CREATE TABLE codex_execution_evidence (
                event_id TEXT NOT NULL REFERENCES events(id) ON DELETE CASCADE,
                kind TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY (event_id, kind, value)
            ) WITHOUT ROWID;
            INSERT INTO codex_execution_evidence
                SELECT id, 'bound_client', client_id FROM events
                WHERE json_extract(payload, '$.source') = 'codex-app-server'
                  AND kind IN ('turn.completed', 'turn.failed', 'turn.cancelled')
                  AND client_id IN ('codex-cli', 'codex-desktop');
            CREATE TRIGGER trace_codex_execution_insert AFTER INSERT ON codex_execution_evidence BEGIN
                UPDATE trace_sessions SET revision = revision + 1 WHERE (client_id, session_id) =
                    (SELECT client_id, session_id FROM events WHERE id = new.event_id);
            END;",
        )?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    transaction.commit()?;
    Ok(())
}

pub(crate) fn field(value: Option<String>, max: usize) -> Option<String> {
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
    let input = queue::read_hook_bytes(input)?;
    let hook: CodexHook<'_> =
        serde_json::from_slice(queue::hook_json(&input)).context("invalid Codex trace payload")?;
    ensure!(
        hook.hook_event_name == expected,
        "unexpected Codex trace event"
    );
    let kind =
        hook_action(expected, hook.source.as_deref()).context("unregistered Codex trace event")?;
    let policy = Policy::load(home)?;
    let binding = frontend
        .as_ref()
        .map(Frontend::id)
        .unwrap_or("codex")
        .to_owned();
    if policy.codex_hook_group_paused(&binding) {
        return Ok(());
    }
    let session_id = field(Some(hook.session_id), 512).context("missing Codex session identity")?;
    // Keep local retries shorter than the native background timeout on every platform.
    let deadline = Instant::now() + Duration::from_millis(950);
    let mut existing_connection = None;
    let (frontend, basis) = if frontend.is_some() && binding == "codex" {
        let db = retry_hook_write(deadline, || open_writable(home, Duration::from_millis(100)))?;
        let attributed = hook
            .transcript_path
            .as_deref()
            .filter(|path| path.len() <= 4096)
            .and_then(|path| codex_rollout::shared_origin(&db, Path::new(path), &session_id));
        existing_connection = Some(db);
        let basis = if attributed.is_some() {
            "session_origin"
        } else {
            "shared_unresolved"
        };
        (attributed.or(frontend), Some(basis.to_owned()))
    } else {
        let basis = frontend.as_ref().map(|_| "explicit_binding".to_owned());
        (frontend, basis)
    };
    let client = frontend.as_ref().map(Frontend::id).unwrap_or("codex");
    let decision = policy.decision(client, Source::Hook, kind);
    let capture = decision.capture;
    let detail = if decision.details {
        match expected {
            "UserPromptSubmit" => hook.prompt,
            "PreToolUse" => hook.tool_input,
            "PostToolUse" => hook.tool_response,
            _ => None,
        }
        .and_then(trace_details::Preview::from_json)
        .map(|preview| (client.to_owned(), preview))
    } else {
        None
    };
    let reconcile = matches!(kind, "turn.stop_observed" | "turn.interrupt_observed")
        && frontend.is_some()
        && hook.transcript_path.is_some()
        && codex_rollout::allows(&policy, client);
    if !capture && !reconcile {
        return Ok(());
    }
    let event = TraceEvent {
        schema_version: 1,
        id: Uuid::new_v4(),
        tool: "codex".to_owned(),
        frontend,
        kind: kind.to_owned(),
        native_event: hook.hook_event_name,
        source: Some("codex-hook".to_owned()),
        frontend_basis: basis,
        observed_at_ms: queue::now(),
        collected_at_ms: None,
        session_id,
        turn_id: field(hook.turn_id, 512),
        model: field(hook.model, 128),
        tool_name: field(hook.tool_name, 128),
        call_id: field(hook.call_id.or(hook.tool_use_id), 512),
        agent_id: field(hook.agent_id, 512),
        agent_type: field(hook.agent_type, 128),
        status: field(hook.status.or(hook.source).or(hook.trigger), 64),
        model_metric: None,
    };
    if !decision.details
        && hook_handoff::supported_kind(kind)
        && let Some(frontend) = event.frontend.as_ref().filter(|frontend| {
            hook_handoff::supported_frontend(frontend) && frontend.id() == binding
        })
    {
        let rollout = if reconcile {
            hook.transcript_path
                .as_deref()
                .zip(hook_handoff::rollout_root(home, frontend).ok().flatten())
                .filter(|(path, root)| {
                    codex_rollout::handoff_path_in_scope(root, Path::new(path), &event.session_id)
                })
                .map(|(path, _)| Some(path))
        } else {
            Some(None)
        };
        if let Some(rollout) = rollout
            && hook_handoff::publish(home, &event, capture, rollout).unwrap_or(false)
        {
            return Ok(());
        }
    }
    let mut db = match existing_connection {
        Some(db) => db,
        None => retry_hook_write(deadline, || open_writable(home, Duration::from_millis(100)))?,
    };
    let inserted = retry_hook_write(deadline, || {
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = capture && insert(&transaction, &event)?;
        if reconcile {
            codex_rollout::schedule(&transaction, &binding, &event, hook.transcript_path.clone())?;
        }
        transaction.commit()?;
        Ok(inserted)
    })?;
    // Metadata and terminal reconciliation are already durable if optional detail storage fails.
    if inserted && let Some((client, preview)) = detail {
        let entry = trace_details::Entry {
            id: event.id,
            key: Key {
                client,
                source: Source::Hook,
                action: kind.into(),
            },
            observed_at: event.observed_at_ms,
            preview,
        };
        if trace_details::write(home, &[entry]).is_err() {
            eprintln!("AINotify trace: local detail could not be saved");
        }
    }
    Ok(())
}

pub(crate) fn retry_hook_write<T>(
    deadline: Instant,
    mut write: impl FnMut() -> Result<T>,
) -> Result<T> {
    loop {
        let result = write();
        let contention = matches!(
            result.as_ref().err().and_then(|error| error.downcast_ref::<rusqlite::Error>()),
            Some(rusqlite::Error::SqliteFailure(code, _))
                if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        );
        if !contention || Instant::now() >= deadline {
            return result;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

pub(crate) fn writable(home: &Home) -> Result<Connection> {
    open_writable(home, Duration::from_millis(15))
}

fn open_writable(home: &Home, busy_timeout: Duration) -> Result<Connection> {
    let db = Connection::open_with_flags(store_path(home), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(busy_timeout)?;
    ensure_schema(&db)?;
    // Migrate existing stores before applying the current write limit.
    db.pragma_update(None, "max_page_count", crate::trace_retention::MAX_PAGES)?;
    Ok(db)
}

pub(crate) fn insert(db: &Connection, event: &TraceEvent) -> Result<bool> {
    db.execute(
        "INSERT INTO events (id, session_id, payload)
         SELECT ?1, ?2, ?3
         WHERE NOT EXISTS (SELECT 1 FROM trace_retention WHERE slot = 1 AND through_at >= ?4)
         ON CONFLICT(id) DO NOTHING",
        params![
            event.id.to_string(),
            event.session_id,
            serde_json::to_string(&event)?,
            event.observed_at_ms
        ],
    )
    .map(|affected| affected == 1)
    .map_err(Into::into)
}

pub(crate) fn codex_frontend_basis(source: &str, client: &str) -> Option<&'static str> {
    match (source, client) {
        ("codex-rollout" | "codex-app-server", "codex") => Some("shared_unresolved"),
        ("codex-rollout", "codex-cli" | "codex-desktop") => Some("session_origin"),
        ("codex-app-server", "codex-cli" | "codex-desktop") => Some("explicit_binding"),
        _ => None,
    }
}

pub(crate) fn record_codex_execution(
    db: &Connection,
    event_id: &str,
    kind: &str,
    value: &str,
) -> Result<()> {
    db.execute(
        "INSERT INTO codex_execution_evidence (event_id, kind, value)
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM events WHERE id = ?1)
         ON CONFLICT(event_id, kind, value) DO NOTHING",
        params![event_id, kind, value],
    )?;
    Ok(())
}

pub fn record_codex_terminal(home: &Home, frontend: Frontend, input: impl Read) -> Result<()> {
    let notification: CodexNotification =
        queue::read_hook_input(input).context("invalid Codex app-server notification")?;
    ensure!(
        notification.method == "turn/completed",
        "expected turn/completed"
    );
    let turn = notification.params.turn;
    let status = if turn.status == "completed" && turn.error.is_some() {
        "failed"
    } else {
        &turn.status
    };
    let session = field(Some(notification.params.thread_id), 512).context("missing thread ID")?;
    let turn_id = field(Some(turn.id), 512).context("missing turn ID")?;
    prepare(home)?;
    let mut db = writable(home)?;
    let transaction = db.transaction()?;
    store_terminal(
        &transaction,
        &Policy::load(home)?,
        TerminalObservation {
            frontend,
            session: &session,
            turn_id: &turn_id,
            status,
            source: TerminalSource::AppServer,
            native: &notification.method,
            source_at_ms: None,
        },
    )?;
    transaction.commit()?;
    Ok(())
}

pub(crate) enum TerminalSource {
    AppServer,
    Rollout,
}

pub(crate) struct TerminalObservation<'a> {
    pub frontend: Frontend,
    pub session: &'a str,
    pub turn_id: &'a str,
    pub status: &'a str,
    pub source: TerminalSource,
    pub native: &'a str,
    pub source_at_ms: Option<i64>,
}

pub(crate) fn store_terminal(
    db: &Connection,
    policy: &Policy,
    observation: TerminalObservation<'_>,
) -> Result<()> {
    let TerminalObservation {
        frontend,
        session,
        turn_id,
        status,
        source,
        native,
        source_at_ms,
    } = observation;
    let (mode, source) = match source {
        TerminalSource::AppServer => (Source::AppServer, "codex-app-server"),
        TerminalSource::Rollout => (Source::Rollout, "codex-rollout"),
    };
    let kind = match status {
        "completed" => "turn.completed",
        "failed" => "turn.failed",
        "interrupted" => "turn.cancelled",
        _ => anyhow::bail!("unknown Codex terminal status"),
    };
    let decision = policy.decision(frontend.id(), mode, kind);
    let delivery = policy.delivery(frontend.id(), decision);
    if !decision.capture {
        return Ok(());
    }
    let basis = codex_frontend_basis(source, frontend.id());
    let bound_client = (basis == Some("explicit_binding")).then(|| frontend.id().to_owned());
    let key = serde_json::to_vec(&("ainotify:codex-terminal", session, turn_id))?;
    let event = TraceEvent {
        schema_version: 1,
        id: Uuid::new_v5(&Uuid::NAMESPACE_URL, &key),
        tool: "codex".into(),
        frontend: Some(frontend),
        kind: kind.to_owned(),
        native_event: native.to_owned(),
        source: Some(source.to_owned()),
        frontend_basis: basis.map(str::to_owned),
        observed_at_ms: source_at_ms.unwrap_or_else(queue::now),
        collected_at_ms: source_at_ms.map(|_| queue::now()),
        session_id: session.to_owned(),
        turn_id: Some(turn_id.to_owned()),
        model: None,
        tool_name: None,
        call_id: None,
        agent_id: None,
        agent_type: None,
        status: Some(status.to_owned()),
        model_metric: None,
    };
    insert(db, &event)?;
    let id = event.id.to_string();
    let new_source = db.execute(
        "INSERT INTO codex_terminal_sources (event_id, source)
         SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM events WHERE id = ?1)
         ON CONFLICT(event_id, source) DO NOTHING",
        params![id, source],
    )? == 1;
    if let Some(client) = bound_client {
        record_codex_execution(db, &id, "bound_client", &client)?;
    }
    if new_source && let Some(delivery) = delivery {
        enqueue_terminal(db, &id, delivery)?;
    }
    Ok(())
}

pub(crate) fn enqueue_terminal(
    db: &Connection,
    id: &str,
    delivery: crate::capture_policy::Delivery,
) -> Result<()> {
    // Earlier Agents may read the same database after a local rollback.
    let sql = match delivery {
        crate::capture_policy::Delivery::Notify => {
            "INSERT OR IGNORE INTO confirmed_turn_outbox(event_id)
             SELECT id FROM events WHERE id = ?1 AND kind = 'turn.completed'
             AND NOT EXISTS (SELECT 1 FROM silent_turn_outbox WHERE event_id = ?1)"
        }
        crate::capture_policy::Delivery::Silent => {
            "INSERT OR IGNORE INTO silent_turn_outbox(event_id)
             SELECT id FROM events WHERE id = ?1 AND kind = 'turn.completed'
             AND NOT EXISTS (SELECT 1 FROM confirmed_turn_outbox WHERE event_id = ?1)"
        }
    };
    db.execute(sql, [id])?;
    Ok(())
}

pub fn set_codex_rollout_root(home: &Home, frontend: &Frontend, root: &Path) -> Result<()> {
    prepare(home)?;
    change_codex_rollout_root(home, frontend, |db| {
        codex_rollout::set_root(db, frontend.id(), root)
    })
}

pub fn read_codex_rollout_root(home: &Home, frontend: &Frontend) -> Result<Option<PathBuf>> {
    let path = store_path(home);
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < 2 {
        return Ok(None);
    }
    codex_rollout::root(&db, frontend.id())
}
pub fn clear_codex_rollout_root(home: &Home, frontend: &Frontend) -> Result<()> {
    if store_path(home).is_file() {
        change_codex_rollout_root(home, frontend, |db| {
            codex_rollout::clear_root(db, frontend.id())
        })?;
    }
    Ok(())
}

fn change_codex_rollout_root(
    home: &Home,
    frontend: &Frontend,
    change: impl FnOnce(&mut Connection) -> Result<()>,
) -> Result<()> {
    let mut db = writable(home)?;
    if !hook_handoff::supported_frontend(frontend) {
        return change(&mut db);
    }
    let guard = hook_handoff::lock_root_configuration(home, frontend.id()).ok();
    if guard.is_some() && hook_handoff::invalidate_root(home, frontend.id()).is_err() {
        eprintln!("AINotify trace: could not invalidate the local rollout root cache");
    }
    change(&mut db)?;
    if guard.is_some() && hook_handoff::remember_root(home, frontend.id(), &db).is_err() {
        eprintln!("AINotify trace: using the rollout root from the local database");
    }
    Ok(())
}

pub(crate) fn queue_confirmed_turns(home: &Home) -> Result<()> {
    if !store_path(home).is_file() {
        if !hook_handoff::directory(home).is_dir() && !hook_handoff::cursor_directory(home).is_dir()
        {
            return Ok(());
        }
        prepare(home)?;
    }
    let mut db = writable(home)?;
    if hook_handoff::remember_missing_roots(home, &db).is_err() {
        eprintln!("AINotify trace: rollout root cache will retry");
    }
    if let Err(error) = crate::trace_retention::maintain(&mut db) {
        eprintln!("AINotify trace: local retention will retry: {error}");
    }
    if hook_handoff::drain(home, &mut db).is_err() {
        eprintln!("AINotify trace: local Codex tool handoff will retry");
    }
    if hook_handoff::drain_cursor_input(home, &mut db).is_err() {
        eprintln!("AINotify trace: local compatibility input handoff will retry");
    }
    if Policy::load(home)
        .and_then(|policy| {
            if codex_passive::tick(home, &mut db, &policy).is_err() {
                eprintln!("AINotify trace: passive session discovery will retry on the next tick");
            }
            codex_rollout::resolve(&mut db, &policy)
        })
        .is_err()
    {
        eprintln!("AINotify trace: local Codex terminal observations remain pending");
    }
    let events = {
        let mut stmt = db.prepare(
            "SELECT e.payload, queued.silent FROM events e JOIN (
                SELECT event_id, 0 AS silent FROM confirmed_turn_outbox
                UNION ALL
                SELECT event_id, 1 AS silent FROM silent_turn_outbox
             ) queued ON queued.event_id = e.id ORDER BY e.seq LIMIT 32",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (payload, silent) in events {
        let event: TraceEvent = serde_json::from_str(&payload)?;
        let turn = event
            .turn_id
            .context("confirmed trace event has no turn ID")?;
        let tool = match event.tool.as_str() {
            "codex" => Tool::Codex,
            "opencode" => Tool::OpenCode,
            _ => anyhow::bail!("unsupported confirmed trace tool"),
        };
        if !queue::queue_confirmed_turn(
            home,
            tool,
            event.frontend,
            event.session_id,
            turn,
            event.observed_at_ms,
            silent,
        )? {
            break;
        }
        let discard = if silent {
            "DELETE FROM silent_turn_outbox WHERE event_id = ?1"
        } else {
            "DELETE FROM confirmed_turn_outbox WHERE event_id = ?1"
        };
        db.execute(discard, [event.id.to_string()])?;
    }
    Ok(())
}

pub fn flush_codex_tool_handoff(home: &Home) -> Result<usize> {
    if !hook_handoff::directory(home).is_dir() {
        return Ok(0);
    }
    if !store_path(home).is_file() {
        prepare(home)?;
    }
    hook_handoff::drain(home, &mut writable(home)?)
}

pub(crate) fn handoff_cursor_input(home: &Home, event: &TraceEvent) -> Result<()> {
    anyhow::ensure!(
        hook_handoff::publish_cursor_input(home, event)?,
        "local compatibility input handoff is full"
    );
    Ok(())
}

pub fn flush_cursor_input_handoff(home: &Home) -> Result<usize> {
    if !hook_handoff::cursor_directory(home).is_dir() {
        return Ok(0);
    }
    if !store_path(home).is_file() {
        prepare(home)?;
    }
    hook_handoff::drain_cursor_input(home, &mut writable(home)?)
}

pub fn recent(home: &Home, session: Option<&str>, limit: u32) -> Result<Vec<TraceEvent>> {
    ensure!((1..=500).contains(&limit), "trace limit must be 1–500");
    let path = store_path(home);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = if session.is_some() {
        db.prepare("SELECT payload FROM events WHERE session_id = ?2 ORDER BY seen_at DESC, seq DESC LIMIT ?1")?
    } else {
        db.prepare("SELECT payload FROM events ORDER BY seen_at DESC, seq DESC LIMIT ?1")?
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

pub fn note_capture_error(home: &Home, error: &anyhow::Error) {
    let reason = if let Some(rusqlite::Error::SqliteFailure(code, _)) =
        error.downcast_ref::<rusqlite::Error>()
    {
        format!("sqlite {}", code.extended_code)
    } else {
        "capture failed".into()
    };
    let _ = atomic_write(
        &home.0.join("trace-v1").join("capture-error.txt"),
        format!("{}\n{reason}", queue::now()).as_bytes(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_hooks_use_only_scoped_session_metadata_and_keep_unknown_attribution() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("collector"));
        let allowed = dir.path().join("sessions");
        std::fs::create_dir(&allowed).unwrap();
        prepare(&home).unwrap();
        let shared = crate::codex_lifecycle::CodexFrontend::Shared
            .identity()
            .unwrap();
        let fixture = |root: &Path, originator: &str, source: &str| {
            let key = Uuid::new_v4().to_string();
            let path = root.join(format!("rollout-fixture-{key}.jsonl"));
            let meta = serde_json::json!({
                "type": "session_meta", "payload": {"id": key, "session_id": key, "originator": originator, "source": source, "cwd":"unrelated-metadata"}
            });
            let line = serde_json::json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"one"}});
            std::fs::write(&path, format!("{meta}\n{line}\n")).unwrap();
            (key, path)
        };
        let submit = |fixture: &(String, PathBuf), event| {
            let input = serde_json::json!({
                "hook_event_name": event, "session_id": fixture.0, "turn_id": "one", "transcript_path": fixture.1,
            });
            capture_codex(
                &home,
                Some(shared.clone()),
                event,
                input.to_string().as_bytes(),
            )
            .unwrap();
        };
        let cli = fixture(&allowed, "codex_exec", "exec");
        let desktop = fixture(&allowed, "Codex Desktop", "vscode");
        let other = fixture(&allowed, "other-host", "cli");
        let outside = fixture(dir.path(), "Codex Desktop", "vscode");
        let label = |entry: &(String, PathBuf)| {
            let mut events = recent(&home, Some(&entry.0), 20).unwrap();
            let event = events.pop().unwrap();
            (
                event.frontend.unwrap().id().to_owned(),
                event.frontend_basis.unwrap(),
            )
        };
        submit(&cli, "UserPromptSubmit");
        assert_eq!(label(&cli), ("codex".into(), "shared_unresolved".into()));
        set_codex_rollout_root(&home, &shared, &allowed).unwrap();
        submit(&desktop, "UserPromptSubmit");
        assert_eq!(
            label(&desktop),
            ("codex-desktop".into(), "session_origin".into())
        );
        submit(&other, "UserPromptSubmit");
        submit(&outside, "Stop");
        assert_eq!(label(&other), ("codex".into(), "shared_unresolved".into()));
        assert_eq!(
            label(&outside),
            ("codex".into(), "shared_unresolved".into())
        );
        submit(&cli, "Stop");
        queue_confirmed_turns(&home).unwrap();
        let rows = recent(&home, Some(&cli.0), 20).unwrap();
        assert_eq!(rows[0].kind, "turn.completed");
        assert_eq!(rows[0].frontend.as_ref().unwrap().id(), "codex-cli");
        assert_eq!(rows[1].frontend_basis.as_deref(), Some("session_origin"));
        assert!(
            recent(&home, Some(&outside.0), 20)
                .unwrap()
                .iter()
                .all(|row| row.kind != "turn.completed")
        );
        assert!(
            !serde_json::to_string(&rows)
                .unwrap()
                .contains("unrelated-metadata")
        );
        clear_codex_rollout_root(&home, &shared).unwrap();
        let later = fixture(&allowed, "Codex Desktop", "vscode");
        submit(&later, "Stop");
        queue_confirmed_turns(&home).unwrap();
        assert_eq!(label(&later), ("codex".into(), "shared_unresolved".into()));
        assert_eq!(recent(&home, Some(&later.0), 20).unwrap().len(), 1);
    }

    #[test]
    fn applies_source_and_action_rules_and_keeps_hybrid_terminal_delivery_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let cli = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        let desktop = Frontend::new("codex-desktop".into(), "Codex Desktop".into()).unwrap();
        prepare(&home).unwrap();
        let edit = serde_json::from_value(serde_json::json!({"revision": 0, "rules": [
            {"key":{"client":"codex-cli","source":"hook","action":"tool.started"}, "decision":{"capture":false,"notify":false}},
            {"key":{"client":"codex-cli","source":"app_server","action":"turn.completed"}, "decision":{"capture":true,"notify":false}}
        ]})).unwrap();
        crate::capture_policy::apply(&home, edit).unwrap();
        let hook = br#"{"hook_event_name":"PreToolUse","session_id":"session","turn_id":"t0","tool_name":"Read"}"#;
        capture_codex(&home, Some(cli.clone()), "PreToolUse", hook.as_slice()).unwrap();
        assert!(recent(&home, None, 10).unwrap().is_empty());
        capture_codex(&home, Some(desktop), "PreToolUse", hook.as_slice()).unwrap();
        assert_eq!(flush_codex_tool_handoff(&home).unwrap(), 1);
        let terminal = br#"{"method":"turn/completed","params":{"threadId":"session","turn":{"id":"t0","status":"completed"}}}"#;
        record_codex_terminal(&home, cli.clone(), terminal.as_slice()).unwrap();
        let mut db = writable(&home).unwrap();
        let count = |table: &str| {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count("events"), 2);
        assert_eq!(count("confirmed_turn_outbox"), 0);
        let policy = Policy::load(&home).unwrap();
        let tx = db.transaction().unwrap();
        for _ in 0..2 {
            store_terminal(
                &tx,
                &policy,
                TerminalObservation {
                    frontend: cli.clone(),
                    session: "session",
                    turn_id: "t0",
                    status: "completed",
                    source: TerminalSource::Rollout,
                    native: "task_complete",
                    source_at_ms: None,
                },
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let count = |table: &str| {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count("events"), 2);
        assert_eq!(count("codex_terminal_sources"), 2);
        assert_eq!(count("confirmed_turn_outbox"), 1);
        crate::capture_policy::rollback(&home, 1).unwrap();
        capture_codex(&home, Some(cli.clone()), "PreToolUse", hook.as_slice()).unwrap();
        assert_eq!(flush_codex_tool_handoff(&home).unwrap(), 1);
        record_codex_terminal(&home, cli, terminal.as_slice()).unwrap();
        assert_eq!(count("events"), 3);
        assert_eq!(count("confirmed_turn_outbox"), 1);
    }

    #[test]
    fn metadata_handoff_survives_a_contended_database_and_drains_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let cli = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        prepare(&home).unwrap();
        let mut db = writable(&home).unwrap();
        let held = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let input = br#"{"hook_event_name":"PreToolUse","session_id":"session","turn_id":"turn","tool_name":"Read","tool_input":{"path":"test-private-path"}}"#;
        capture_codex(&home, Some(cli), "PreToolUse", input.as_slice()).unwrap();
        assert!(flush_codex_tool_handoff(&home).is_err());
        assert!(recent(&home, None, 10).unwrap().is_empty());
        held.rollback().unwrap();
        assert_eq!(flush_codex_tool_handoff(&home).unwrap(), 1);
        assert_eq!(flush_codex_tool_handoff(&home).unwrap(), 0);
        let events = recent(&home, Some("session"), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "tool.started");
        assert!(events[0].collected_at_ms.is_some());
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains("test-private-path")
        );
    }

    #[test]
    fn collector_drains_metadata_when_the_handoff_precedes_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let desktop = Frontend::new("codex-desktop".into(), "Codex Desktop".into()).unwrap();
        let input = br#"{"hook_event_name":"PostToolUse","session_id":"session","turn_id":"turn","tool_name":"Read"}"#;
        capture_codex(&home, Some(desktop), "PostToolUse", input.as_slice()).unwrap();
        assert!(!store_path(&home).exists());
        queue_confirmed_turns(&home).unwrap();
        let events = recent(&home, Some("session"), 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "tool.result_observed");
    }

    #[test]
    fn a_quiet_completion_rule_applies_regardless_of_confirmation_order() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let cli = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        prepare(&home).unwrap();
        let edit = serde_json::from_value(serde_json::json!({
            "revision": 0,
            "rules": [{
                "key": {"client":"codex-cli","source":"rollout","action":"turn.completed"},
                "decision": {"capture":true,"notify":false,"silent":true}
            }]
        }))
        .unwrap();
        crate::capture_policy::apply(&home, edit).unwrap();
        let policy = Policy::load(&home).unwrap();
        let db = writable(&home).unwrap();
        for source in [TerminalSource::AppServer, TerminalSource::Rollout] {
            store_terminal(
                &db,
                &policy,
                TerminalObservation {
                    frontend: cli.clone(),
                    session: "quiet-session",
                    turn_id: "quiet-turn",
                    status: "completed",
                    source,
                    native: "complete",
                    source_at_ms: None,
                },
            )
            .unwrap();
        }
        let counts: (i64, i64, i64) = db
            .query_row(
                "SELECT (SELECT count(*) FROM codex_terminal_sources),
                    (SELECT count(*) FROM confirmed_turn_outbox),
                    (SELECT count(*) FROM silent_turn_outbox)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (2, 0, 1));
    }

    #[test]
    fn migrates_the_locked_v1_store_without_discarding_events_or_the_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let frontend = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        {
            let path = store_path(&home);
            private_dir(path.parent().unwrap()).unwrap();
            let db = Connection::open(path).unwrap();
            db.execute_batch(INITIAL_SCHEMA).unwrap();
            db.pragma_update(None, "user_version", 1).unwrap();
            let id = Uuid::new_v4();
            let body = serde_json::json!({
                "schema_version": 1, "id": id, "session_id": "existing", "turn_id": "prior",
                "kind": "turn.completed", "tool": "codex", "frontend": frontend,
                "observed_at_ms": 1, "source": "codex-app-server", "native_event": "turn/completed"
            });
            db.execute(
                "INSERT INTO events (id, session_id, payload) VALUES (?1, 'existing', ?2)",
                params![id.to_string(), body.to_string()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO confirmed_turn_outbox (event_id) VALUES (?1)",
                [id.to_string()],
            )
            .unwrap();
        }

        set_codex_rollout_root(&home, &frontend, dir.path()).unwrap();
        let db = writable(&home).unwrap();
        let schema: u32 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let outstanding: u32 = db
            .query_row("SELECT COUNT(*) FROM confirmed_turn_outbox", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(schema, SCHEMA_VERSION);
        assert_eq!(outstanding, 1);
        assert_eq!(
            recent(&home, Some("existing"), 1).unwrap()[0]
                .turn_id
                .as_deref(),
            Some("prior")
        );
    }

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

    #[test]
    fn a_staged_stop_can_confirm_after_the_collector_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("collector"));
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let session = Uuid::new_v4().to_string();
        let rollout = sessions.join(format!("rollout-fixture-{session}.jsonl"));
        let frontend = Frontend::new("codex-desktop".into(), "Codex Desktop".into()).unwrap();
        crate::Config::new(
            "fixture",
            "http://127.0.0.1:5555",
            "fixture-writer-token-0000",
            false,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        set_codex_rollout_root(&home, &frontend, &sessions).unwrap();
        let hook = serde_json::to_vec(&serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": session,
            "turn_id": "offline",
            "transcript_path": rollout
        }))
        .unwrap();
        capture_codex(&home, Some(frontend), "Stop", hook.as_slice()).unwrap();

        // Persist a Stop from five minutes before the Collector next drains the spool.
        let staged = std::fs::read_dir(hook_handoff::directory(&home))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let mut event: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&staged).unwrap()).unwrap();
        let observed_at = queue::now() - 300_000;
        event["observed_at_ms"] = observed_at.into();
        std::fs::write(&staged, serde_json::to_vec(&event).unwrap()).unwrap();
        std::fs::write(
            &rollout,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"offline\"}}\n",
        )
        .unwrap();

        queue_confirmed_turns(&home).unwrap();
        queue_confirmed_turns(&home).unwrap();
        let events = recent(&home, Some(&session), 10).unwrap();
        let stop = events
            .iter()
            .find(|row| row.kind == "turn.stop_observed")
            .unwrap();
        assert_eq!(stop.observed_at_ms, observed_at);
        assert_eq!(
            events
                .iter()
                .filter(|row| row.kind == "turn.completed")
                .count(),
            1
        );
        assert_eq!(std::fs::read_dir(home.queue_path()).unwrap().count(), 1);
    }

    #[test]
    fn collector_rechecks_expired_candidates_and_discards_unconfirmed_ones() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("collector"));
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let session = Uuid::new_v4().to_string();
        let rollout = sessions.join(format!("rollout-fixture-{session}.jsonl"));
        let frontend = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        crate::Config::new(
            "fixture",
            "http://127.0.0.1:5555",
            "fixture-writer-token-0000",
            false,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        set_codex_rollout_root(&home, &frontend, &sessions).unwrap();
        std::fs::write(&rollout, "").unwrap();
        for turn in ["confirmed-before-restart", "missing-after-restart"] {
            let hook = serde_json::to_vec(&serde_json::json!({
                "hook_event_name": "Stop",
                "session_id": session,
                "turn_id": turn,
                "transcript_path": rollout
            }))
            .unwrap();
            capture_codex(&home, Some(frontend.clone()), "Stop", hook.as_slice()).unwrap();
        }
        queue_confirmed_turns(&home).unwrap();
        assert!(!home.queue_path().is_dir());

        let db = writable(&home).unwrap();
        let expired = db
            .execute(
                "UPDATE codex_rollout_candidates SET expires_at_ms = ?1 WHERE checked_at_ms > 0",
                [queue::now() - 1],
            )
            .unwrap();
        assert_eq!(expired, 2, "both candidates were inspected before downtime");
        let terminal_at_ms = queue::now() - 300_000;
        let terminal_timestamp: String = db
            .query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch')",
                [terminal_at_ms],
                |row| row.get(0),
            )
            .unwrap();
        drop(db);
        std::fs::write(
            &rollout,
            serde_json::json!({
                "timestamp": terminal_timestamp,
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "confirmed-before-restart"}
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        queue_confirmed_turns(&home).unwrap();
        let events = recent(&home, Some(&session), 10).unwrap();
        let confirmed: Vec<_> = events
            .iter()
            .filter(|row| row.kind == "turn.completed")
            .collect();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(
            confirmed[0].turn_id.as_deref(),
            Some("confirmed-before-restart")
        );
        assert_eq!(confirmed[0].observed_at_ms, terminal_at_ms);
        assert!(
            confirmed[0]
                .collected_at_ms
                .is_some_and(|at| at > terminal_at_ms)
        );
        let remaining: i64 = writable(&home)
            .unwrap()
            .query_row("SELECT count(*) FROM codex_rollout_candidates", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);

        std::fs::write(
            &rollout,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"missing-after-restart\"}}\n",
        )
        .unwrap();
        queue_confirmed_turns(&home).unwrap();
        assert_eq!(std::fs::read_dir(home.queue_path()).unwrap().count(), 1);
    }

    #[test]
    fn scopes_rollout_reconciliation_and_waits_for_a_terminal_record() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("collector"));
        let sessions = dir.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        let session = Uuid::new_v4().to_string();
        let path = sessions.join(format!("rollout-fixture-{session}.jsonl"));
        let frontend = Frontend::new("codex-desktop".into(), "Codex Desktop".into()).unwrap();
        crate::Config::new(
            "fixture",
            "http://127.0.0.1:5555",
            "fixture-writer-token-0000",
            false,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        prepare(&home).unwrap();
        let hook = serde_json::to_vec(&serde_json::json!({
            "hook_event_name": "Stop", "session_id": session, "turn_id": "one", "transcript_path": path
        })).unwrap();
        std::fs::write(&path, "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"other\"}}\n").unwrap();
        capture_codex(&home, Some(frontend.clone()), "Stop", hook.as_slice()).unwrap();
        queue_confirmed_turns(&home).unwrap();
        assert!(!home.queue_path().is_dir());
        set_codex_rollout_root(&home, &frontend, &sessions).unwrap();
        let mut db = writable(&home).unwrap();
        let held = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        capture_codex(&home, Some(frontend.clone()), "Stop", hook.as_slice()).unwrap();
        let candidate_count: usize = held
            .query_row("SELECT COUNT(*) FROM codex_rollout_candidates", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(candidate_count, 0);
        held.rollback().unwrap();
        queue_confirmed_turns(&home).unwrap();
        assert!(!home.queue_path().is_dir());

        std::fs::write(&path, "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"one\",\"last_agent_message\":\"omit-text\"}}\n").unwrap();
        queue_confirmed_turns(&home).unwrap();
        queue_confirmed_turns(&home).unwrap();
        assert_eq!(std::fs::read_dir(home.queue_path()).unwrap().count(), 1);
        let rows = recent(&home, Some(&session), 10).unwrap();
        assert_eq!(rows[0].kind, "turn.completed");
        assert_eq!(rows[0].source.as_deref(), Some("codex-rollout"));
        assert_eq!(
            rows.iter()
                .filter(|row| row.kind == "turn.completed")
                .count(),
            1
        );
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains("omit-text"));
        assert!(!serialized.contains("rollout-fixture-"));

        let revoked = serde_json::to_vec(&serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": session,
            "turn_id": "revoked",
            "transcript_path": path
        }))
        .unwrap();
        capture_codex(&home, Some(frontend.clone()), "Stop", revoked.as_slice()).unwrap();
        clear_codex_rollout_root(&home, &frontend).unwrap();
        assert!(
            hook_handoff::rollout_root(&home, &frontend)
                .unwrap()
                .is_none()
        );
        std::fs::write(
            &path,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"revoked\"}}\n",
        )
        .unwrap();
        queue_confirmed_turns(&home).unwrap();
        assert_eq!(std::fs::read_dir(home.queue_path()).unwrap().count(), 1);
        assert!(
            !recent(&home, Some(&session), 10)
                .unwrap()
                .iter()
                .any(
                    |row| row.kind == "turn.completed" && row.turn_id.as_deref() == Some("revoked")
                )
        );
    }
}
