mod records;

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use uuid::Uuid;

use crate::trace_details;
use crate::{Home, Tool, capture_policy::Policy, codex_rollout, queue, trace};
use records::{Batch, StreamState};

const CHUNK_BYTES: usize = 256 * 1024;
const FILES_PER_TICK: usize = 8;
const DAYS_PER_TICK: usize = 8;
const RECENT_DAYS_PER_TICK: usize = 2;
const DISCOVERY_INTERVAL_MS: i64 = 3_000;

pub(crate) fn prepare(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS codex_passive (
            slot INTEGER PRIMARY KEY CHECK(slot = 1),
            root TEXT NOT NULL,
            enabled_at INTEGER NOT NULL,
            enrollment TEXT NOT NULL,
            previous_day TEXT,
            last_discovered_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS codex_passive_files (
            path TEXT PRIMARY KEY,
            session TEXT NOT NULL,
            length INTEGER NOT NULL,
            modified_at INTEGER NOT NULL,
            offset INTEGER NOT NULL DEFAULT 0,
            stream_state TEXT NOT NULL DEFAULT '{}',
            checked_at INTEGER NOT NULL DEFAULT 0,
            ready INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX IF NOT EXISTS codex_passive_ready ON codex_passive_files (ready, checked_at, path);",
    )?;
    Ok(())
}

#[derive(Serialize)]
pub struct Status {
    pub directory: Option<PathBuf>,
    pub enabled_at_ms: Option<i64>,
    pub tracked_files: u64,
    pub suggested_directory: PathBuf,
}

struct Enrollment {
    root: PathBuf,
    enabled_at: i64,
    id: String,
    previous_day: Option<String>,
    last_discovered_at: i64,
}

fn enrollment(db: &Connection) -> Result<Option<Enrollment>> {
    db.query_row(
        "SELECT root, enabled_at, enrollment, previous_day, last_discovered_at FROM codex_passive WHERE slot = 1",
        [],
        |row| Ok(Enrollment {
            root: PathBuf::from(row.get::<_, String>(0)?),
            enabled_at: row.get(1)?, id: row.get(2)?,
            previous_day: row.get(3)?, last_discovered_at: row.get(4)?,
        }),
    ).optional().map_err(Into::into)
}

fn default_directory() -> Result<PathBuf> {
    let hooks = Tool::Codex.settings(None)?;
    Ok(hooks
        .parent()
        .context("Codex user directory is unavailable")?
        .join("sessions"))
}

pub fn status(home: &Home) -> Result<Status> {
    let mut result = Status {
        directory: None,
        enabled_at_ms: None,
        tracked_files: 0,
        suggested_directory: default_directory()?,
    };
    let path = trace::store_path(home);
    if !path.try_exists()? {
        return Ok(result);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version >= 5
        && let Some(scope) = enrollment(&db)?
    {
        result.directory = Some(scope.root);
        result.enabled_at_ms = Some(scope.enabled_at);
        result.tracked_files =
            db.query_row("SELECT count(*) FROM codex_passive_files", [], |row| {
                row.get(0)
            })?;
    }
    Ok(result)
}

pub fn enable(home: &Home, directory: Option<&Path>) -> Result<Status> {
    let directory = match directory {
        Some(directory) => directory.to_owned(),
        None => default_directory()?,
    }
    .canonicalize()
    .context("could not resolve the Codex sessions directory")?;
    ensure!(
        directory.is_dir(),
        "Codex sessions must be an existing directory"
    );
    let root = directory
        .to_str()
        .context("Codex sessions directory must be Unicode")?;
    trace::prepare(home)?;
    let mut db = trace::writable(home)?;
    db.busy_timeout(std::time::Duration::from_millis(500))?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !enrollment(&tx)?.is_some_and(|current| current.root == directory) {
        tx.execute("DELETE FROM codex_passive_files", [])?;
        tx.execute(
            "INSERT OR REPLACE INTO codex_passive (slot, root, enabled_at, enrollment) VALUES(1, ?1, ?2, ?3)",
            params![root, queue::now(), Uuid::new_v4().to_string()],
        )?;
    }
    tx.commit()?;
    status(home)
}

pub fn disable(home: &Home) -> Result<Status> {
    if trace::store_path(home).try_exists()? {
        let mut db = trace::writable(home)?;
        db.busy_timeout(std::time::Duration::from_millis(500))?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM codex_passive", [])?;
        tx.execute("DELETE FROM codex_passive_files", [])?;
        tx.commit()?;
    }
    status(home)
}

fn dated_children(parent: &Path, digits: usize, min: u32, max: u32) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            (name.len() == digits
                && name.bytes().all(|byte| byte.is_ascii_digit())
                && name
                    .parse::<u32>()
                    .is_ok_and(|value| (min..=max).contains(&value)))
            .then(|| entry.path())
        })
        .collect()
}

fn dated_directories(root: &Path) -> Vec<PathBuf> {
    let mut days: Vec<_> = dated_children(root, 4, 1970, 9999)
        .into_iter()
        .flat_map(|year| dated_children(&year, 2, 1, 12))
        .flat_map(|month| dated_children(&month, 2, 1, 31))
        .collect();
    days.sort_unstable_by(|a, b| b.cmp(a));
    days
}

fn session_id(filename: &str) -> Option<&str> {
    let suffix = filename.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let separator = suffix.len().checked_sub(37)?;
    let id = suffix.get(separator..)?.strip_prefix('-')?;
    Uuid::parse_str(id).ok().map(|_| id)
}

struct Candidate {
    file: String,
    id: String,
    length: u64,
    modified_at: i64,
}

fn sessions_in(directory: &Path, scope: &Enrollment) -> Vec<Candidate> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let session = session_id(&name)?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let meta = entry.metadata().ok()?;
            let changed = i64::try_from(
                meta.modified()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_millis(),
            )
            .ok()?;
            (changed >= scope.enabled_at).then(|| Candidate {
                file: entry.path().to_string_lossy().into_owned(),
                id: session.to_owned(),
                length: meta.len(),
                modified_at: changed,
            })
        })
        .collect()
}

fn discover(db: &mut Connection, scope: &Enrollment, now: i64) -> Result<()> {
    if now - scope.last_discovered_at < DISCOVERY_INTERVAL_MS {
        return Ok(());
    }
    let days = dated_directories(&scope.root);
    let (recent, historical) = days.split_at(days.len().min(RECENT_DAYS_PER_TICK));
    let start = scope
        .previous_day
        .as_ref()
        .and_then(|cursor| {
            historical
                .iter()
                .position(|day| day.to_string_lossy().as_ref() < cursor.as_str())
        })
        .unwrap_or(0);
    let older: Vec<_> = historical.iter().skip(start).take(DAYS_PER_TICK).collect();
    let candidates: Vec<_> = recent
        .iter()
        .chain(older.iter().copied())
        .flat_map(|day| sessions_in(day, scope))
        .collect();
    let last = older.last().map(|day| day.to_string_lossy().into_owned());

    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !still_enrolled(&tx, scope)? {
        return Ok(());
    }
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO codex_passive_files (path, session, length, modified_at) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(path) DO UPDATE SET
                 length = excluded.length, modified_at = excluded.modified_at, ready = 1
             WHERE length <> excluded.length OR modified_at <> excluded.modified_at",
        )?;
        for row in candidates {
            insert.execute(params![row.file, row.id, row.length, row.modified_at])?;
        }
    }
    tx.execute(
        "UPDATE codex_passive SET previous_day = ?1, last_discovered_at = ?2 WHERE slot = 1",
        params![last, now],
    )?;
    tx.commit()?;
    Ok(())
}

struct Cursor {
    path: String,
    session: String,
    offset: u64,
    state: StreamState,
}

fn next_files(db: &Connection) -> Result<Vec<Cursor>> {
    let mut stmt = db.prepare(
        "SELECT path, session, offset, stream_state FROM codex_passive_files
         WHERE ready = 1 ORDER BY checked_at, path LIMIT ?1",
    )?;
    let rows = stmt.query_map([FILES_PER_TICK as u32], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, u64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    rows.map(|row| {
        let (path, session, offset, state) = row?;
        Ok(Cursor {
            path,
            session,
            offset,
            state: serde_json::from_str(&state)?,
        })
    })
    .collect()
}

fn still_enrolled(db: &Connection, scope: &Enrollment) -> Result<bool> {
    Ok(enrollment(db)?.is_some_and(|latest| latest.id == scope.id))
}

fn read_batch(scope: &Enrollment, cursor: &Cursor) -> Result<Option<Batch>> {
    let path = Path::new(&cursor.path);
    let Some(mut file) = codex_rollout::scoped_file(&scope.root, path, &cursor.session)? else {
        return Ok(None);
    };
    let len = file.metadata()?.len();
    let (offset, mut state) = if len < cursor.offset {
        (0, StreamState::default())
    } else {
        (cursor.offset, cursor.state.clone())
    };
    if state.frontend.is_none() {
        let Some(frontend) = codex_rollout::session_origin(&scope.root, path, &cursor.session)?
        else {
            return Ok(None);
        };
        state.frontend = Some(frontend);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(CHUNK_BYTES as u64).read_to_end(&mut bytes)?;
    Ok(Some(Batch::decode(state, offset, bytes, len, CHUNK_BYTES)))
}

fn collect_file(
    home: &Home,
    db: &mut Connection,
    policy: &Policy,
    scope: &Enrollment,
    cursor: &Cursor,
    now: i64,
) -> Result<()> {
    let batch = read_batch(scope, cursor).ok().flatten();
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !still_enrolled(&tx, scope)? {
        return Ok(());
    }
    let details = match batch {
        Some(mut batch) => {
            let details =
                records::collect(&tx, policy, &cursor.session, scope.enabled_at, &mut batch)?;
            tx.execute(
                "UPDATE codex_passive_files SET offset = ?2, stream_state = ?3, ready = ?4, checked_at = ?5 WHERE path = ?1",
                params![cursor.path, batch.offset, serde_json::to_string(&batch.state)?, batch.more, now],
            )?;
            details
        }
        None => {
            tx.execute(
                "UPDATE codex_passive_files SET ready = 0, checked_at = ?2 WHERE path = ?1",
                params![cursor.path, now],
            )?;
            Vec::new()
        }
    };
    tx.commit()?;
    if trace_details::write(home, &details).is_err() {
        eprintln!("AINotify trace: local transcript details could not be saved");
    }
    Ok(())
}

pub(crate) fn tick(home: &Home, db: &mut Connection, policy: &Policy) -> Result<()> {
    let Some(scope) = enrollment(db)? else {
        return Ok(());
    };
    let now = queue::now();
    discover(db, &scope, now)?;
    for cursor in next_files(db)? {
        collect_file(home, db, policy, &scope, &cursor, now)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn line(at: &str, kind: &str, body: serde_json::Value) -> String {
        format!(
            "{}\n",
            json!({"timestamp": at, "type": kind, "payload": body})
        )
    }

    #[test]
    fn observes_only_opted_in_new_records_and_resumes_a_partial_terminal_across_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().join("collector"));
        let root = temp.path().join("sessions");
        let day = root.join("2026/06/20");
        fs::create_dir_all(&day).unwrap();
        let session = Uuid::new_v4().to_string();
        let file = day.join(format!("rollout-test-{session}.jsonl"));
        let header = line(
            "2026-06-20T10:30:00Z",
            "session_meta",
            json!({
                "id": session, "originator": "codex_exec", "source": "exec", "cwd": "sensitive-directory",
            }),
        );
        let earlier = line(
            "2026-06-20T10:30:00Z",
            "event_msg",
            json!({"type":"task_complete","turn_id":"older"}),
        );
        let beginning = line(
            "2026-06-20T11:00:00Z",
            "event_msg",
            json!({"type":"task_started","turn_id":"new"}),
        );
        let input = line(
            "2026-06-20T11:00:01Z",
            "event_msg",
            json!({"type":"user_message","message":"sensitive-words"}),
        );
        let end = line(
            "2026-06-20T11:00:02Z",
            "event_msg",
            json!({"type":"task_complete","turn_id":"new"}),
        );
        fs::write(
            &file,
            format!("{header}{earlier}{beginning}{input}{}", end.trim_end()),
        )
        .unwrap();
        trace::prepare(&home).unwrap();
        let mut db = trace::writable(&home).unwrap();
        let rules = Policy::load(&home).unwrap();
        tick(&home, &mut db, &rules).unwrap();
        assert!(trace::recent(&home, None, 10).unwrap().is_empty());
        enable(&home, Some(&root)).unwrap();
        db.execute(
            "UPDATE codex_passive SET enabled_at = unixepoch('2026-06-20T10:40:00Z')*1000",
            [],
        )
        .unwrap();
        tick(&home, &mut db, &rules).unwrap();
        let rows = trace::recent(&home, Some(&session), 10).unwrap();
        assert_eq!(
            rows.iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["turn.input_observed", "turn.started"]
        );
        assert!(
            rows.iter()
                .all(|event| event.turn_id.as_deref() == Some("new")
                    && event.frontend.as_ref().unwrap().id() == "codex-cli")
        );
        assert!(!serde_json::to_string(&rows).unwrap().contains("sensitive-"));
        drop(db);

        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        let mut db = trace::writable(&home).unwrap();
        db.execute("UPDATE codex_passive SET last_discovered_at = 0", [])
            .unwrap();
        tick(&home, &mut db, &rules).unwrap();
        let recorded = trace::recent(&home, Some(&session), 10).unwrap();
        assert_eq!(recorded[0].kind, "turn.completed");
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].collected_at_ms.is_some());
        assert_eq!(
            db.query_row("SELECT count(*) FROM confirmed_turn_outbox", [], |row| row
                .get::<_, u64>(
                0
            ))
            .unwrap(),
            1
        );

        let api = json!({"method":"turn/completed","params":{"threadId":session,"turn":{"id":"new","status":"completed"}}});
        trace::record_codex_terminal(
            &home,
            crate::codex_lifecycle::CodexFrontend::Cli
                .identity()
                .unwrap(),
            api.to_string().as_bytes(),
        )
        .unwrap();
        assert_eq!(trace::recent(&home, Some(&session), 10).unwrap().len(), 3);
        assert_eq!(
            db.query_row("SELECT count(*) FROM confirmed_turn_outbox", [], |row| row
                .get::<_, u64>(
                0
            ))
            .unwrap(),
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM codex_terminal_sources", [], |row| row
                .get::<_, u64>(0))
                .unwrap(),
            2
        );
        disable(&home).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(
                line(
                    "2026-06-20T12:00:00Z",
                    "event_msg",
                    json!({"type":"task_complete","turn_id":"later"}),
                )
                .as_bytes(),
            )
            .unwrap();
        tick(&home, &mut db, &rules).unwrap();
        assert_eq!(trace::recent(&home, Some(&session), 10).unwrap().len(), 3);
    }
}
