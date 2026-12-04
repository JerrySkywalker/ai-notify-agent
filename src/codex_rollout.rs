use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::value::RawValue;
use uuid::Uuid;

use crate::{
    capture_catalog::Source,
    capture_policy::Policy,
    codex_lifecycle::CodexFrontend,
    hooks::Frontend,
    queue,
    trace::{self, TerminalObservation, TerminalSource, TraceEvent},
};

const TAIL_BYTES: u64 = 512 * 1024;
const SESSION_HEADER_BYTES: u64 = 64 * 1024;
const CANDIDATE_TTL_MS: i64 = 120_000;
pub(crate) const TIMESTAMP_SQL: &str =
    "SELECT CAST(round(unixepoch(?1, 'subsec') * 1000) AS INTEGER)";

pub(crate) fn prepare(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS codex_rollout_roots (
            frontend_id TEXT PRIMARY KEY,
            root TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS codex_rollout_candidates (
            frontend_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            source TEXT NOT NULL,
            path TEXT NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            checked_at_ms INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(frontend_id, session_id, turn_id)
        );",
    )?;
    Ok(())
}

pub(crate) fn set_root(db: &Connection, frontend_id: &str, root: &Path) -> Result<()> {
    let canonical = root
        .canonicalize()
        .context("could not resolve the configured Codex rollout root")?;
    ensure!(
        canonical.is_dir(),
        "Codex rollout root must be an existing directory"
    );
    let text = canonical
        .to_str()
        .context("Codex rollout root must be Unicode")?;
    db.execute(
        "INSERT INTO codex_rollout_roots (frontend_id, root) VALUES (?1, ?2)
         ON CONFLICT(frontend_id) DO UPDATE SET root = excluded.root",
        params![frontend_id, text],
    )?;
    Ok(())
}

pub(crate) fn clear_root(db: &mut Connection, frontend_id: &str) -> Result<()> {
    let transaction = db.transaction()?;
    transaction.execute(
        "DELETE FROM codex_rollout_candidates WHERE frontend_id = ?1",
        [frontend_id],
    )?;
    transaction.execute(
        "DELETE FROM codex_rollout_roots WHERE frontend_id = ?1",
        [frontend_id],
    )?;
    transaction.commit()?;
    Ok(())
}

pub(crate) fn schedule(
    db: &Connection,
    binding: &str,
    event: &TraceEvent,
    transcript: Option<String>,
) -> Result<()> {
    let (Some(frontend), Some(turn), Some(path)) = (&event.frontend, &event.turn_id, transcript)
    else {
        return Ok(());
    };
    if path.len() > 4096 || !candidate_name(Path::new(&path), &event.session_id) {
        return Ok(());
    }
    // The Collector may first admit a durable Hook event after an offline period.
    // Start its confirmation window now while preserving the event's original timestamp.
    let expires_at_ms = queue::now() + CANDIDATE_TTL_MS;
    db.execute(
        "INSERT INTO codex_rollout_candidates (frontend_id, session_id, turn_id, source, path, expires_at_ms)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE EXISTS (SELECT 1 FROM codex_rollout_roots WHERE frontend_id = ?1)
         ON CONFLICT(frontend_id, session_id, turn_id) DO NOTHING",
        params![binding, event.session_id, turn, serde_json::to_string(frontend)?, path, expires_at_ms],
    )?;
    Ok(())
}

fn candidate_name(path: &Path, session: &str) -> bool {
    Uuid::parse_str(session).is_ok()
        && path.is_absolute()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("rollout-") && name.ends_with(&format!("-{session}.jsonl"))
            })
}

pub(crate) fn handoff_path_in_scope(root: &Path, path: &Path, session: &str) -> bool {
    if !candidate_name(path, session)
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return false;
    }
    // The Collector resolves and checks the actual file after the Hook returns.
    #[cfg(windows)]
    {
        fn local_path(path: &Path) -> Option<String> {
            let raw = path.to_str()?;
            let raw = raw.strip_prefix(r"\\?\").unwrap_or(raw);
            (raw.as_bytes().get(1) == Some(&b':'))
                .then(|| raw.replace('\\', "/").to_ascii_lowercase())
        }
        local_path(path)
            .zip(local_path(root))
            .is_some_and(|(path, root)| {
                path.strip_prefix(root.trim_end_matches('/'))
                    .is_some_and(|tail| tail.starts_with('/'))
            })
    }
    #[cfg(not(windows))]
    path.starts_with(root)
}

pub(crate) fn scoped_file(root: &Path, path: &Path, session: &str) -> Result<Option<File>> {
    if !candidate_name(path, session) {
        return Ok(None);
    }
    let resolved = path.canonicalize()?;
    if !resolved.starts_with(root)
        || !candidate_name(&resolved, session)
        || !fs::metadata(&resolved)?.is_file()
    {
        return Ok(None);
    }
    Ok(Some(File::open(resolved)?))
}

#[derive(Deserialize)]
struct SessionHeader<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    payload: SessionMetadata<'a>,
}

#[derive(Deserialize)]
struct SessionMetadata<'a> {
    id: Option<&'a str>,
    session_id: Option<&'a str>,
    originator: Option<&'a str>,
    source: Option<serde_json::Value>,
}

pub(crate) fn session_origin(
    root: &Path,
    path: &Path,
    session: &str,
) -> Result<Option<CodexFrontend>> {
    let Some(file) = scoped_file(root, path, session)? else {
        return Ok(None);
    };
    let mut line = Vec::new();
    BufReader::new(file.take(SESSION_HEADER_BYTES)).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Ok(None);
    }
    let Ok(SessionHeader {
        kind: "session_meta",
        payload: header,
    }) = serde_json::from_slice(&line)
    else {
        return Ok(None);
    };
    if header.session_id.or(header.id) != Some(session) || header.id.is_some_and(|id| id != session)
    {
        return Ok(None);
    }
    let source = header.source.as_ref().and_then(serde_json::Value::as_str);
    let frontend = match (header.originator, source) {
        (Some("codex-tui" | "codex_cli_rs" | "codex_exec"), Some("cli" | "exec")) => {
            CodexFrontend::Cli
        }
        (Some("Codex Desktop"), Some("vscode" | "unknown") | None) => CodexFrontend::Desktop,
        _ => CodexFrontend::Shared,
    };
    Ok(Some(frontend))
}

fn read_origin(root: &Path, path: &Path, session: &str) -> Result<Option<CodexFrontend>> {
    Ok(session_origin(root, path, session)?.filter(|value| *value != CodexFrontend::Shared))
}

pub(crate) fn root(db: &Connection, binding: &str) -> Result<Option<PathBuf>> {
    db.query_row(
        "SELECT root FROM codex_rollout_roots WHERE frontend_id = ?1",
        [binding],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map(|value| value.map(PathBuf::from))
    .map_err(Into::into)
}

pub(crate) fn shared_origin(db: &Connection, transcript: &Path, session: &str) -> Option<Frontend> {
    let root = root(db, "codex").ok().flatten()?;
    read_origin(&root, transcript, session)
        .ok()
        .flatten()?
        .identity()
        .ok()
}

#[derive(Deserialize)]
struct RolloutLine<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    timestamp: Option<&'a RawValue>,
    #[serde(borrow)]
    payload: RolloutPayload<'a>,
}

#[derive(Deserialize)]
struct RolloutPayload<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    turn_id: Option<&'a str>,
    error: Option<serde::de::IgnoredAny>,
}

#[cfg_attr(test, derive(Debug, PartialEq))]
struct RolloutTerminal {
    native: &'static str,
    status: &'static str,
    timestamp: Option<String>,
}

fn read_terminal(
    root: &Path,
    path: &Path,
    session: &str,
    turn: &str,
) -> Result<Option<RolloutTerminal>> {
    let Some(mut file) = scoped_file(root, path, session)? else {
        return Ok(None);
    };
    let size = file.metadata()?.len();
    let offset = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(offset))?;
    let mut tail = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut tail)?;
    let Some(last_line_end) = tail.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(None);
    };
    let mut first = 0;
    if offset > 0 {
        first = tail
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(last_line_end)
            + 1;
    }
    if first > last_line_end {
        return Ok(None);
    }
    for line in tail[first..last_line_end].rsplit(|byte| *byte == b'\n') {
        let Ok(line) = serde_json::from_slice::<RolloutLine>(line) else {
            continue;
        };
        if line.kind != "event_msg" || line.payload.turn_id != Some(turn) {
            continue;
        }
        let (native, success_status) = match line.payload.kind {
            "task_complete" | "turn_complete" => ("task_complete", "completed"),
            "turn_aborted" => ("turn_aborted", "interrupted"),
            _ => continue,
        };
        let status = if line.payload.error.is_some() {
            "failed"
        } else {
            success_status
        };
        let timestamp = line
            .timestamp
            .and_then(|value| serde_json::from_str(value.get()).ok());
        return Ok(Some(RolloutTerminal {
            native,
            status,
            timestamp,
        }));
    }
    Ok(None)
}

struct Candidate {
    frontend_id: String,
    session: String,
    turn: String,
    source: String,
    path: PathBuf,
    root: PathBuf,
    expires_at_ms: i64,
}

pub(crate) fn allows(policy: &Policy, frontend: &str) -> bool {
    ["turn.completed", "turn.failed", "turn.cancelled"]
        .into_iter()
        .any(|action| policy.decision(frontend, Source::Rollout, action).capture)
}

pub(crate) fn resolve(db: &mut Connection, policy: &Policy) -> Result<()> {
    let now = queue::now();
    let candidates = {
        let mut statement = db.prepare(
            "SELECT candidate.frontend_id, session_id, turn_id, source, path, root, expires_at_ms
             FROM codex_rollout_candidates candidate
             JOIN codex_rollout_roots USING (frontend_id)
             ORDER BY checked_at_ms, expires_at_ms LIMIT 16",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Candidate {
                frontend_id: row.get(0)?,
                session: row.get(1)?,
                turn: row.get(2)?,
                source: row.get(3)?,
                path: PathBuf::from(row.get::<_, String>(4)?),
                root: PathBuf::from(row.get::<_, String>(5)?),
                expires_at_ms: row.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for candidate in candidates {
        let identity = params![candidate.frontend_id, candidate.session, candidate.turn];
        let mut frontend: Frontend = serde_json::from_str(&candidate.source)?;
        if frontend.id() == "codex"
            && let Some(attributed) =
                read_origin(&candidate.root, &candidate.path, &candidate.session)
                    .ok()
                    .flatten()
        {
            frontend = attributed.identity()?;
        }
        let allowed = allows(policy, frontend.id());
        // An exact terminal line may have appeared while the Collector was stopped.
        // Check the authorized rollout once before retiring an expired candidate.
        let terminal = if allowed {
            read_terminal(
                &candidate.root,
                &candidate.path,
                &candidate.session,
                &candidate.turn,
            )
            .ok()
            .flatten()
        } else {
            None
        };
        let Some(terminal) = terminal else {
            if allowed && candidate.expires_at_ms > now {
                db.execute(
                    "UPDATE codex_rollout_candidates SET checked_at_ms = ?4
                     WHERE frontend_id = ?1 AND session_id = ?2 AND turn_id = ?3",
                    params![
                        candidate.frontend_id,
                        candidate.session,
                        candidate.turn,
                        now
                    ],
                )?;
            } else {
                db.execute(
                    "DELETE FROM codex_rollout_candidates WHERE frontend_id = ?1 AND session_id = ?2 AND turn_id = ?3",
                    identity,
                )?;
            }
            continue;
        };
        let transaction = db.transaction()?;
        if root(&transaction, &candidate.frontend_id)?.as_ref() == Some(&candidate.root) {
            let source_at_ms = if let Some(timestamp) = terminal.timestamp {
                transaction.query_row(TIMESTAMP_SQL, [timestamp], |row| row.get(0))?
            } else {
                None
            };
            trace::store_terminal(
                &transaction,
                policy,
                TerminalObservation {
                    frontend,
                    session: &candidate.session,
                    turn_id: &candidate.turn,
                    status: terminal.status,
                    source: TerminalSource::Rollout,
                    native: terminal.native,
                    source_at_ms,
                },
            )?;
        }
        transaction.execute(
            "DELETE FROM codex_rollout_candidates WHERE frontend_id = ?1 AND session_id = ?2 AND turn_id = ?3",
            identity,
        )?;
        transaction.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_only_matching_complete_lines_inside_the_opted_in_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        fs::create_dir(&root).unwrap();
        let session = "4f6bb765-6948-4ff8-ba08-4bad021d7b39";
        let path = root.join(format!("rollout-fixture-{session}.jsonl"));
        fs::write(&path, concat!(
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"one\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"two\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"one\",\"error\":{\"ignored\":\"fixture\"}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"one\"}}"
        )).unwrap();
        assert_eq!(
            read_terminal(&root.canonicalize().unwrap(), &path, session, "one").unwrap(),
            Some(RolloutTerminal {
                native: "task_complete",
                status: "failed",
                timestamp: None,
            })
        );
        let outside = temp.path().join(format!("rollout-fixture-{session}.jsonl"));
        fs::copy(&path, &outside).unwrap();
        assert_eq!(
            read_terminal(&root.canonicalize().unwrap(), &outside, session, "one").unwrap(),
            None
        );
    }
}
