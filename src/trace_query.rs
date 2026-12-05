use std::{collections::HashMap, time::Duration};

use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    Home, Tool, queue,
    trace::{self, TraceEvent},
};

const SESSION_PAGE: i64 = 60;
const EVENT_PAGE: i64 = 160;

pub(crate) fn prepare(db: &Connection) -> Result<()> {
    db.execute_batch(
        "ALTER TABLE events ADD COLUMN client_id TEXT GENERATED ALWAYS AS (
            coalesce(json_extract(payload, '$.frontend.id'), json_extract(payload, '$.tool'))
        ) VIRTUAL;
        ALTER TABLE events ADD COLUMN seen_at INTEGER GENERATED ALWAYS AS (
            json_extract(payload, '$.observed_at_ms')
        ) VIRTUAL;
        ALTER TABLE events ADD COLUMN kind TEXT GENERATED ALWAYS AS (
            json_extract(payload, '$.kind')
        ) VIRTUAL;
        CREATE INDEX trace_time ON events (client_id, session_id, seen_at DESC, seq DESC);
        CREATE INDEX trace_kind ON events (client_id, session_id, kind, seen_at DESC, seq DESC);
        CREATE TABLE trace_sessions (
            client_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            label TEXT NOT NULL,
            first_at INTEGER NOT NULL,
            last_at INTEGER NOT NULL,
            revision INTEGER NOT NULL,
            PRIMARY KEY(client_id, session_id)
        ) WITHOUT ROWID;
        CREATE INDEX trace_session_recency ON trace_sessions (client_id, last_at DESC, session_id);
        INSERT INTO trace_sessions
          SELECT client_id, session_id,
            coalesce(json_extract(payload, '$.frontend.label'), json_extract(payload, '$.tool')),
            min(seen_at), max(seen_at), max(seq)
          FROM events GROUP BY client_id, session_id;",
    )?;
    Ok(())
}

pub(crate) fn install_revision_triggers(db: &Connection) -> Result<()> {
    db.execute_batch(
        "DROP TRIGGER IF EXISTS trace_session_insert;
        CREATE TRIGGER trace_session_insert AFTER INSERT ON events BEGIN
          INSERT INTO trace_sessions VALUES(
            new.client_id, new.session_id,
            coalesce(json_extract(new.payload, '$.frontend.label'), json_extract(new.payload, '$.tool')),
            new.seen_at, new.seen_at, new.seq)
          ON CONFLICT(client_id, session_id) DO UPDATE SET
            label = excluded.label,
            first_at = min(trace_sessions.first_at, excluded.first_at),
            last_at = max(trace_sessions.last_at, excluded.last_at),
            revision = trace_sessions.revision + 1;
        END;
        CREATE TRIGGER trace_confirmation_insert AFTER INSERT ON codex_terminal_sources BEGIN
            UPDATE trace_sessions SET revision = revision + 1 WHERE (client_id, session_id) =
                (SELECT client_id, session_id FROM events WHERE id = new.event_id);
        END;",
    )?;
    Ok(())
}

fn connection(home: &Home) -> Result<Option<Connection>> {
    let path = trace::store_path(home);
    if !path.is_file() {
        return Ok(None);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    let db = Connection::open_with_flags(&path, flags)?;
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version < trace::SCHEMA_VERSION {
        let migration = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        migration.busy_timeout(Duration::from_millis(500))?;
        trace::ensure_schema(&migration)?;
    }
    Ok(Some(db))
}

#[derive(Serialize)]
pub struct Client {
    pub id: String,
    pub label: String,
}

pub fn clients(home: &Home) -> Result<Vec<Client>> {
    let Some(db) = connection(home)? else {
        return Ok(Vec::new());
    };
    let mut statement = db.prepare(
        "SELECT client_id, label, max(last_at) AS newest
         FROM trace_sessions GROUP BY client_id ORDER BY newest DESC, client_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Client {
            id: row.get(0)?,
            label: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[derive(Clone, Serialize)]
pub struct Session {
    pub id: String,
    pub first_at: i64,
    pub last_at: i64,
}

#[derive(Clone, Deserialize)]
pub struct Scope {
    pub client_id: String,
    pub session_id: String,
}

#[derive(Default, Serialize)]
pub struct Sessions {
    pub rows: Vec<Session>,
    pub more: bool,
}

pub fn sessions(home: &Home, scope: &Scope, search: &str) -> Result<Sessions> {
    let Some(db) = connection(home)? else {
        return Ok(Sessions::default());
    };
    ensure!(search.len() <= 512, "session search is too long");
    let read = |row: &rusqlite::Row<'_>| {
        Ok(Session {
            id: row.get(0)?,
            first_at: row.get(1)?,
            last_at: row.get(2)?,
        })
    };
    let mut statement = db.prepare(
        "SELECT session_id, first_at, last_at FROM trace_sessions
         WHERE client_id = ?1 AND instr(lower(session_id), lower(?2)) > 0
         ORDER BY last_at DESC, session_id LIMIT ?3",
    )?;
    let rows = statement.query_map(params![scope.client_id, search, SESSION_PAGE + 1], read)?;
    let mut rows: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
    let more = rows.len() as i64 > SESSION_PAGE;
    if more {
        rows.pop();
    }
    if !scope.session_id.is_empty() && rows.iter().all(|row| row.id != scope.session_id) {
        let pinned = db
            .query_row(
                "SELECT session_id, first_at, last_at FROM trace_sessions
             WHERE client_id = ?1 AND session_id = ?2",
                params![scope.client_id, scope.session_id],
                read,
            )
            .optional()?;
        rows.extend(pinned);
    }
    Ok(Sessions { rows, more })
}

pub fn turn_anchor(
    home: &Home,
    scope: &Scope,
    turn: Option<&str>,
    delivery_id: Option<&str>,
) -> Result<Option<i64>> {
    let Some(db) = connection(home)? else {
        return Ok(None);
    };
    let at = db
        .query_row(
            "SELECT seen_at FROM events
         WHERE client_id = ?1 AND session_id = ?2 AND json_extract(payload, '$.turn_id') = ?3
           AND kind IN ('turn.completed', 'turn.failed', 'turn.cancelled', 'turn.input')
         ORDER BY (kind = 'turn.input'), seen_at DESC, seq DESC LIMIT 1",
            params![scope.client_id, scope.session_id, turn],
            |row| row.get(0),
        )
        .optional()?;
    if at.is_some() {
        return Ok(at);
    }
    let tool = match scope.client_id.as_str() {
        client if client == Tool::AgyCli.key() && turn.is_some() => Tool::AgyCli,
        client if client == Tool::CopilotCli.key() && turn.is_none() => Tool::CopilotCli,
        _ => return Ok(None),
    };
    let Some(id) = delivery_id.and_then(|value| Uuid::parse_str(value).ok()) else {
        return Ok(None);
    };
    let Some(delivery) = queue::activity(home)?.into_iter().find(|record| {
        record.id == id
            && record.tool == tool.key()
            && record
                .frontend
                .as_ref()
                .map_or(record.tool.as_str(), crate::hooks::Frontend::id)
                == scope.client_id
            && record.session_id.as_deref() == Some(scope.session_id.as_str())
            && record.turn_id.as_deref() == turn
    }) else {
        return Ok(None);
    };
    hook_delivery_anchor(&db, scope, tool, delivery.occurred_at_ms)
}

fn hook_delivery_anchor(
    db: &Connection,
    scope: &Scope,
    tool: Tool,
    stop_at: i64,
) -> Result<Option<i64>> {
    // These runtimes emit the native Stop during the prompt's input-to-result interval.
    // Require one complete interval from a supported observer in the same session.
    let mut statement = db.prepare(
        "SELECT
            min(CASE WHEN kind = 'turn.input' THEN seen_at END) AS started_at,
            max(CASE WHEN kind != 'turn.input' THEN seen_at END) AS ended_at,
            count(CASE WHEN kind = 'turn.input' THEN 1 END) AS inputs,
            count(CASE WHEN kind != 'turn.input' THEN 1 END) AS terminals,
            count(CASE WHEN kind = 'turn.completed' THEN 1 END) AS completions
         FROM events
         WHERE client_id = ?1 AND session_id = ?2
           AND json_extract(payload, '$.tool') = ?4
           AND (json_extract(payload, '$.source') = 'acp-v1'
                OR (?4 = 'agy-cli' AND json_extract(payload, '$.source') = 'agy-stream-json'))
           AND json_extract(payload, '$.turn_id') IS NOT NULL
           AND kind IN ('turn.input', 'turn.completed', 'turn.failed', 'turn.cancelled',
                        'turn.refused', 'turn.limited')
         GROUP BY json_extract(payload, '$.source'), json_extract(payload, '$.turn_id')
         HAVING started_at <= ?3 AND ended_at >= ?3
         LIMIT 2",
    )?;
    let mut rows = statement.query(params![
        scope.client_id,
        scope.session_id,
        stop_at,
        tool.key()
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let end: i64 = row.get(1)?;
    let input_count: i64 = row.get(2)?;
    let terminal_count: i64 = row.get(3)?;
    let completion_count: i64 = row.get(4)?;
    Ok(
        (input_count == 1
            && terminal_count == 1
            && completion_count == 1
            && rows.next()?.is_none())
        .then_some(end),
    )
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Cursor {
    at: i64,
    seq: i64,
}

#[derive(Deserialize)]
pub struct WindowRequest {
    scope: Scope,
    minutes: u32,
    end: Option<i64>,
    group: Option<String>,
    older: Option<Cursor>,
    known_revision: Option<i64>,
}

#[derive(Serialize)]
pub struct Entry {
    #[serde(flatten)]
    event: TraceEvent,
    started_at: Option<i64>,
    confirmation_sources: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    execution_client_bindings: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    codex_exec_trigger: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    supports_local_details: bool,
}

#[derive(Default, Serialize)]
pub struct Window {
    pub start: i64,
    pub end: i64,
    pub previous: Option<i64>,
    pub next: Option<i64>,
    pub revision: i64,
    pub rows: Vec<Entry>,
    pub older: Option<Cursor>,
    pub unchanged: bool,
}

pub fn window(home: &Home, query: &WindowRequest) -> Result<Window> {
    ensure!(
        matches!(query.minutes, 5 | 15 | 30 | 60),
        "unsupported trace window"
    );
    let Some(mut db) = connection(home)? else {
        return Ok(Window::default());
    };
    let db = db.transaction()?;
    let bounds = db
        .query_row(
            "SELECT first_at, last_at, revision FROM trace_sessions
         WHERE client_id = ?1 AND session_id = ?2",
            params![query.scope.client_id, query.scope.session_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((first, latest, revision)) = bounds else {
        return Ok(Window::default());
    };
    if query.end.is_none() && query.older.is_none() && query.known_revision == Some(revision) {
        return Ok(Window {
            unchanged: true,
            revision,
            ..Window::default()
        });
    }
    let period = i64::from(query.minutes) * 60_000;
    let end = query
        .end
        .unwrap_or(latest)
        .clamp(first, latest.saturating_add(period - 1));
    let start = end - period;
    let previous = if first <= start {
        let event: i64 = db.query_row(
            "SELECT max(seen_at) FROM events
             WHERE client_id = ?1 AND session_id = ?2 AND seen_at <= ?3",
            params![query.scope.client_id, query.scope.session_id, start],
            |row| row.get(0),
        )?;
        let windows = (end - event) / period;
        Some(end - windows * period)
    } else {
        None
    };
    let next = if end < latest {
        let next_event: i64 = db.query_row(
            "SELECT min(seen_at) FROM events
             WHERE client_id = ?1 AND session_id = ?2 AND seen_at > ?3",
            params![query.scope.client_id, query.scope.session_id, end],
            |row| row.get(0),
        )?;
        let windows = (next_event - end - 1) / period + 1;
        Some(end + windows * period)
    } else {
        None
    };
    let mut statement = db.prepare(
        "SELECT seq, seen_at, payload FROM events
         WHERE client_id = ?1 AND session_id = ?2 AND seen_at > ?3 AND seen_at <= ?4
           AND (?5 IS NULL OR kind >= ?5 || '.' AND kind < ?5 || '/')
           AND (seen_at, seq) < (?6, ?7)
         ORDER BY seen_at DESC, seq DESC LIMIT ?8",
    )?;
    let group = query.group.as_deref().filter(|value| !value.is_empty());
    let cursor = query.older.clone().unwrap_or(Cursor {
        at: i64::MAX,
        seq: i64::MAX,
    });
    let raw = statement.query_map(
        params![
            query.scope.client_id,
            query.scope.session_id,
            start,
            end,
            group,
            cursor.at,
            cursor.seq,
            EVENT_PAGE + 1,
        ],
        |row| {
            Ok((
                Cursor {
                    seq: row.get(0)?,
                    at: row.get(1)?,
                },
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut rows = Vec::new();
    let mut evidence = db.prepare(
        "SELECT 'source' AS kind, source AS value FROM codex_terminal_sources WHERE event_id = ?1
         UNION ALL SELECT 'source', source FROM opencode_terminal_sources WHERE event_id = ?1
         UNION ALL SELECT kind, value FROM codex_execution_evidence WHERE event_id = ?1
         ORDER BY kind, value",
    )?;
    let mut older = None;
    let mut has_older = false;
    for (index, row) in raw.enumerate() {
        let (cursor, value) = row?;
        if index == EVENT_PAGE as usize {
            has_older = true;
            break;
        }
        let mut event: TraceEvent = serde_json::from_str(&value)?;
        let mut confirmation_sources = Vec::new();
        let mut execution_client_bindings = Vec::new();
        let mut codex_exec_trigger = false;
        if matches!(
            event.kind.as_str(),
            "turn.completed" | "turn.failed" | "turn.cancelled"
        ) || (event.tool == "codex" && event.kind == "turn.started")
        {
            let records = evidence.query_map([event.id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for record in records {
                let (kind, value) = record?;
                match kind.as_str() {
                    "source" => confirmation_sources.push(value),
                    "bound_client" => execution_client_bindings.push(value),
                    "turn_trigger" if value == "exec" => codex_exec_trigger = true,
                    _ => {}
                }
            }
        }
        let client = event
            .frontend
            .as_ref()
            .map_or(event.tool.as_str(), crate::hooks::Frontend::id);
        if event.frontend_basis.is_none() {
            event.frontend_basis =
                trace::codex_frontend_basis(event.source.as_deref().unwrap_or_default(), client)
                    .map(str::to_owned);
        }
        let supports_local_details = crate::capture_catalog::event_details_available(
            client,
            event.source.as_deref().unwrap_or_default(),
            &event.kind,
        );
        rows.push(Entry {
            event,
            started_at: None,
            confirmation_sources,
            execution_client_bindings,
            codex_exec_trigger,
            supports_local_details,
        });
        older = Some(cursor);
    }
    if !has_older {
        older = None;
    }
    resolve_span_starts(&db, &query.scope, &mut rows)?;
    Ok(Window {
        start,
        end,
        previous,
        next,
        revision,
        rows,
        older,
        unchanged: false,
    })
}

type SpanKey = (String, String, String);

fn span_key(db: &Connection, event: &TraceEvent) -> Result<Option<SpanKey>> {
    let grok_call = event.source.as_deref() == Some(crate::grok::TRACE_SOURCE)
        && event.kind == "tool.completed";
    let Some(turn) = event.turn_id.as_deref().or_else(|| grok_call.then_some("")) else {
        return Ok(None);
    };
    let acp_turn: Option<String> = if event.tool == "opencode" && event.kind == "turn.completed" {
        db.prepare_cached(
            "SELECT local_turn_id FROM opencode_terminal_sources
             WHERE event_id = ?1 AND source = 'acp-v1' AND local_turn_id IS NOT NULL",
        )?
        .query_row([event.id.to_string()], |row| row.get(0))
        .optional()?
    } else {
        None
    };
    let turn = acp_turn.as_deref().unwrap_or(turn);
    let (kind, identifier) = match event.kind.as_str() {
        "turn.completed" | "turn.failed" | "turn.cancelled" | "turn.limited" | "turn.refused" => {
            ("turn.input", "")
        }
        "tool.result_observed" | "tool.completed" | "tool.failed" => {
            let Some(call) = event.call_id.as_deref() else {
                return Ok(None);
            };
            ("tool.started", call)
        }
        "subagent.completed" => {
            let Some(agent) = event.agent_id.as_deref() else {
                return Ok(None);
            };
            ("subagent.started", agent)
        }
        _ => return Ok(None),
    };
    Ok(Some((
        kind.to_owned(),
        turn.to_owned(),
        identifier.to_owned(),
    )))
}

fn resolve_span_starts(db: &Connection, scope: &Scope, entries: &mut [Entry]) -> Result<()> {
    let keys = entries
        .iter()
        .map(|entry| span_key(db, &entry.event))
        .collect::<Result<Vec<_>>>()?;
    let requested = keys.iter().flatten().collect::<Vec<_>>();
    if requested.is_empty() {
        return Ok(());
    }
    let latest = entries.iter().map(|entry| entry.event.observed_at_ms).max();
    let mut statement = db.prepare(
        "SELECT kind, CASE WHEN kind = 'tool.started'
                       AND json_extract(payload, '$.source') = 'grok-native-hook'
                     THEN coalesce(json_extract(payload, '$.turn_id'), '')
                     ELSE json_extract(payload, '$.turn_id') END AS turn,
                CASE kind
                    WHEN 'tool.started' THEN json_extract(payload, '$.call_id')
                    WHEN 'subagent.started' THEN json_extract(payload, '$.agent_id')
                    ELSE '' END AS identifier,
                seen_at
         FROM events
         WHERE client_id = ?1 AND session_id = ?2 AND seen_at <= ?3
           AND kind IN ('turn.input', 'tool.started', 'subagent.started')
           AND (kind, turn, identifier) IN (
               SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]'),
                      json_extract(value, '$[2]') FROM json_each(?4)
           )",
    )?;
    let candidates = statement.query_map(
        params![
            scope.client_id,
            scope.session_id,
            latest,
            serde_json::to_string(&requested)?
        ],
        |row| {
            let key: SpanKey = (row.get(0)?, row.get(1)?, row.get(2)?);
            Ok((key, row.get::<_, i64>(3)?))
        },
    )?;
    // Two starts before an endpoint are ambiguous. Keep only the two earliest per identity.
    let mut starts = HashMap::<SpanKey, [Option<i64>; 2]>::new();
    for candidate in candidates {
        let (key, at) = candidate?;
        let [first, second] = starts.entry(key).or_default();
        if first.is_none_or(|previous| at < previous) {
            *second = *first;
            *first = Some(at);
        } else if second.is_none_or(|previous| at < previous) {
            *second = Some(at);
        }
    }
    for (entry, key) in entries.iter_mut().zip(keys) {
        if let Some([first, second]) = key.as_ref().and_then(|key| starts.get(key)) {
            let end = entry.event.observed_at_ms;
            entry.started_at = first.filter(|at| *at <= end && second.is_none_or(|at| at > end));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(
        db: &Connection,
        client: &str,
        session: &str,
        at: i64,
        kind: &str,
        call: Option<&str>,
    ) {
        let id = Uuid::new_v4().to_string();
        let payload = json!({
            "schema_version": 1, "id": id, "tool": "codex", "frontend": {"id": client, "label": client},
            "kind": kind, "native_event": "fixture", "observed_at_ms": at, "session_id": session,
            "turn_id": "one", "call_id": call,
        });
        db.execute(
            "INSERT INTO events (id, session_id, payload) VALUES (?1, ?2, ?3)",
            params![id, session, payload.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn a_late_bound_codex_client_enriches_the_original_terminal() {
        use crate::{
            capture_policy::Policy, codex_lifecycle::CodexFrontend, trace::TerminalSource,
        };

        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        trace::prepare(&home).unwrap();
        let db = trace::writable(&home).unwrap();
        let at = crate::queue::now();
        trace::store_terminal(
            &db,
            &Policy::load(&home).unwrap(),
            trace::TerminalObservation {
                frontend: CodexFrontend::Cli.identity().unwrap(),
                session: "resumed-session",
                turn_id: "resumed-turn",
                status: "completed",
                source: TerminalSource::Rollout,
                native: "task_complete",
                source_at_ms: Some(at),
            },
        )
        .unwrap();
        let mut request = WindowRequest {
            scope: Scope {
                client_id: "codex-cli".into(),
                session_id: "resumed-session".into(),
            },
            minutes: 15,
            end: None,
            group: None,
            older: None,
            known_revision: None,
        };
        let before = window(&home, &request).unwrap();
        let original = &before.rows[0];
        assert_eq!(
            original.event.frontend_basis.as_deref(),
            Some("session_origin")
        );
        assert!(original.execution_client_bindings.is_empty());
        request.known_revision = Some(before.revision);
        let payload = br#"{"method":"turn/completed","params":{"threadId":"resumed-session","turn":{"id":"resumed-turn","status":"completed"}}}"#;
        let ingest = |client: CodexFrontend| {
            trace::record_codex_terminal(&home, client.identity().unwrap(), &payload[..]).unwrap()
        };
        ingest(CodexFrontend::Desktop);
        let after = window(&home, &request).unwrap();
        assert_eq!(after.rows.len(), 1);
        assert_eq!(after.rows[0].event.id, original.event.id);
        assert_eq!(
            after.rows[0].event.frontend_basis,
            original.event.frontend_basis
        );
        assert_eq!(after.rows[0].execution_client_bindings, ["codex-desktop"]);
        assert_eq!(
            after.rows[0].confirmation_sources,
            ["codex-app-server", "codex-rollout"]
        );
        request.known_revision = Some(after.revision);
        ingest(CodexFrontend::Desktop);
        assert!(window(&home, &request).unwrap().unchanged);
        ingest(CodexFrontend::Cli);
        let conflict = window(&home, &request).unwrap();
        assert_eq!(
            conflict.rows[0].execution_client_bindings,
            ["codex-cli", "codex-desktop"]
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM confirmed_turn_outbox", [], |row| row
                .get::<_, u32>(
                0
            ))
            .unwrap(),
            1
        );
    }

    #[test]
    fn agy_delivery_anchors_only_to_a_unique_successful_span_in_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        trace::prepare(&home).unwrap();
        let db = trace::writable(&home).unwrap();
        let scope = Scope {
            client_id: "agy-cli".into(),
            session_id: "expected-session".into(),
        };
        let event = |session: &str, source: &str, turn: &str, kind: &str, at: i64| {
            let id = Uuid::new_v4().to_string();
            let payload = json!({
                "schema_version": 1, "id": id, "tool": "agy-cli",
                "frontend": {"id": "agy-cli", "label": "Antigravity CLI"},
                "kind": kind, "source": source, "native_event": "fixture", "observed_at_ms": at,
                "session_id": session, "turn_id": turn,
            });
            db.execute(
                "INSERT INTO events (id, session_id, payload) VALUES (?1, ?2, ?3)",
                params![id, session, payload.to_string()],
            )
            .unwrap();
        };
        let register_delivery = |at| {
            let id = Uuid::new_v4().to_string();
            crate::config::write_json(
                &home.0.join("activity").join(format!("{at:016}-{id}.json")),
                &json!({
                    "id": id, "tool": "agy-cli", "frontend": {"id": "agy-cli", "label": "Antigravity CLI"},
                    "session_id": scope.session_id, "turn_id": "hook-turn", "occurred_at_ms": at,
                    "state": "acknowledged", "acknowledged_at_ms": 900, "error": null,
                }),
            )
            .unwrap();
            id
        };
        let anchor =
            |delivery: &str| turn_anchor(&home, &scope, Some("hook-turn"), Some(delivery)).unwrap();
        let session = scope.session_id.as_str();
        event(session, "agy-stream-json", "first", "turn.input", 100);
        event(session, "agy-stream-json", "first", "turn.completed", 300);
        event(session, "acp-v1", "second", "turn.input", 400);
        event(session, "acp-v1", "second", "turn.completed", 600);
        event(session, "acp-v1", "failed", "turn.input", 700);
        event(session, "acp-v1", "failed", "turn.failed", 800);
        event("another-session", "acp-v1", "other", "turn.input", 100);
        event("another-session", "acp-v1", "other", "turn.completed", 300);

        let headless = register_delivery(290);
        let acp = register_delivery(570);
        assert_eq!(anchor(&headless), Some(300));
        assert_eq!(anchor(&acp), Some(600));
        assert_eq!(anchor(&register_delivery(350)), None);
        assert_eq!(anchor(&register_delivery(790)), None);
        assert_eq!(anchor(&Uuid::new_v4().to_string()), None);
        assert_eq!(
            turn_anchor(&home, &scope, Some("foreign-turn"), Some(&headless)).unwrap(),
            None
        );
        assert_eq!(
            turn_anchor(
                &home,
                &Scope {
                    client_id: "agy-cli".into(),
                    session_id: "another-session".into(),
                },
                Some("hook-turn"),
                Some(&headless),
            )
            .unwrap(),
            None
        );

        // An overlapping observed turn makes the association ambiguous, even if it failed.
        event(session, "acp-v1", "overlap", "turn.input", 280);
        event(session, "acp-v1", "overlap", "turn.failed", 310);
        assert_eq!(anchor(&headless), None);
        assert_eq!(anchor(&acp), Some(600));
        // A native ID match stays authoritative.
        event(session, "acp-v1", "hook-turn", "turn.completed", 900);
        assert_eq!(anchor(&headless), Some(900));
    }

    #[test]
    fn copilot_accepts_only_a_verified_delivery_inside_an_acp_turn() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        trace::prepare(&home).unwrap();
        let db = trace::writable(&home).unwrap();
        let scope = Scope {
            client_id: "copilot-cli".into(),
            session_id: "session".into(),
        };
        let record = |turn: &str, at: i64, kind: &str, source: &str| {
            let id = Uuid::new_v4().to_string();
            let payload = json!({
                "schema_version": 1, "id": id, "tool": scope.client_id,
                "kind": kind, "source": source, "native_event": "fixture", "observed_at_ms": at,
                "session_id": scope.session_id, "turn_id": turn,
            });
            db.execute(
                "INSERT INTO events (id, session_id, payload) VALUES (?1, ?2, ?3)",
                params![id, scope.session_id, payload.to_string()],
            )
            .unwrap();
        };
        let receipt = |session: &str, at: i64| {
            let id = Uuid::new_v4().to_string();
            crate::config::write_json(
                &home.0.join("activity").join(format!("{at:016}-{id}.json")),
                &json!({
                    "id": id, "tool": scope.client_id, "session_id": session,
                    "occurred_at_ms": at, "state": "acknowledged", "acknowledged_at_ms": 1000,
                }),
            )
            .unwrap();
            id
        };
        record("first", 100, "turn.input", "acp-v1");
        record("first", 200, "turn.completed", "acp-v1");
        record("second", 300, "turn.input", "acp-v1");
        record("second", 400, "turn.completed", "acp-v1");
        record("foreign-protocol", 500, "turn.input", "agy-stream-json");
        record("foreign-protocol", 600, "turn.completed", "agy-stream-json");
        let first = receipt("session", 180);
        let second = receipt("session", 370);
        let anchor = |id: &str| turn_anchor(&home, &scope, None, Some(id)).unwrap();
        assert_eq!(anchor(&first), Some(200));
        assert_eq!(anchor(&second), Some(400));
        assert_eq!(anchor(&receipt("session", 260)), None);
        assert_eq!(anchor(&receipt("session", 540)), None);
        assert_eq!(anchor(&receipt("another-session", 180)), None);
        record("overlap", 160, "turn.input", "acp-v1");
        record("overlap", 190, "turn.cancelled", "acp-v1");
        assert_eq!(anchor(&first), None);
        assert_eq!(anchor(&second), Some(400));
    }

    #[test]
    fn queries_old_sessions_by_client_and_pages_equal_times_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        trace::prepare(&home).unwrap();
        let mut db = Connection::open(trace::store_path(&home)).unwrap();
        let tx = db.transaction().unwrap();
        event(&tx, "codex-cli", "old-session", 1_000, "turn.input", None);
        event(
            &tx,
            "codex-cli",
            "old-session",
            3_590_000,
            "tool.started",
            Some("exact"),
        );
        event(
            &tx,
            "codex-cli",
            "old-session",
            3_600_000,
            "tool.result_observed",
            Some("exact"),
        );
        event(
            &tx,
            "codex-cli",
            "old-session",
            3_600_000,
            "tool.result_observed",
            Some("unmatched"),
        );
        for _ in 0..170 {
            event(
                &tx,
                "codex-cli",
                "old-session",
                3_600_000,
                "turn.completed",
                None,
            );
        }
        for index in 0..600 {
            event(
                &tx,
                "codex-desktop",
                "old-session",
                3_800_000 + index,
                "turn.input",
                None,
            );
        }
        for index in 0..70 {
            event(
                &tx,
                "codex-cli",
                &format!("new-{index}"),
                4_000_000 + index,
                "turn.input",
                None,
            );
        }
        tx.commit().unwrap();
        assert_eq!(clients(&home).unwrap().len(), 2);
        let scope = Scope {
            client_id: "codex-cli".into(),
            session_id: "old-session".into(),
        };
        let unfiltered = sessions(&home, &scope, "").unwrap();
        assert!(unfiltered.more);
        assert_eq!(unfiltered.rows.last().unwrap().id, "old-session");
        let matches = sessions(&home, &scope, "OLD-").unwrap();
        assert_eq!(matches.rows.len(), 1);
        let mut query = WindowRequest {
            scope,
            minutes: 15,
            end: None,
            group: None,
            older: None,
            known_revision: None,
        };
        let first = window(&home, &query).unwrap();
        assert_eq!(
            turn_anchor(&home, &query.scope, Some("one"), None).unwrap(),
            Some(3_600_000)
        );
        assert_eq!(
            turn_anchor(&home, &query.scope, Some("different"), None).unwrap(),
            None
        );
        assert_eq!(first.end, 3_600_000);
        assert_eq!(first.rows.len(), 160);
        assert_eq!(first.previous, Some(900_000));
        query.older = first.older;
        let next = window(&home, &query).unwrap();
        assert_eq!(next.rows.len(), 13);
        assert!(next.older.is_none());
        assert!(next.rows.iter().all(|row| {
            first
                .rows
                .iter()
                .all(|prior| prior.event.id != row.event.id)
        }));
        query.older = None;
        query.known_revision = Some(first.revision);
        assert!(window(&home, &query).unwrap().unchanged);
        query.known_revision = None;
        query.group = Some("tool".into());
        let tools = window(&home, &query).unwrap();
        assert_eq!(tools.rows.len(), 3);
        assert!(
            tools
                .rows
                .iter()
                .any(|row| row.started_at == Some(3_590_000))
        );
        assert!(tools.rows.iter().any(
            |row| row.event.call_id.as_deref() == Some("unmatched") && row.started_at.is_none()
        ));
        query.group = None;
        query.end = first.previous;
        let history = window(&home, &query).unwrap();
        assert_eq!(history.rows[0].event.kind, "turn.input");
        assert_eq!(history.next, Some(3_600_000));
    }
}
