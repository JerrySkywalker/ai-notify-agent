use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    capture_catalog::Source,
    capture_policy::Policy,
    hooks::Frontend,
    queue,
    trace::{self, TerminalObservation, TerminalSource, TraceEvent},
};

const TAIL_BYTES: u64 = 512 * 1024;
const CANDIDATE_TTL_MS: i64 = 120_000;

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
    db.execute(
        "INSERT INTO codex_rollout_candidates (frontend_id, session_id, turn_id, source, path, expires_at_ms)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6
         WHERE EXISTS (SELECT 1 FROM codex_rollout_roots WHERE frontend_id = ?1)
         ON CONFLICT(frontend_id, session_id, turn_id) DO NOTHING",
        params![frontend.id(), event.session_id, turn, serde_json::to_string(frontend)?, path, event.observed_at_ms + CANDIDATE_TTL_MS],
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

#[derive(Deserialize)]
struct RolloutLine<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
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

fn read_terminal(
    root: &Path,
    path: &Path,
    session: &str,
    turn: &str,
) -> Result<Option<(&'static str, &'static str)>> {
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
    let mut file = File::open(resolved)?;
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
        match line.payload.kind {
            "task_complete" | "turn_complete" => {
                return Ok(Some((
                    "task_complete",
                    if line.payload.error.is_some() {
                        "failed"
                    } else {
                        "completed"
                    },
                )));
            }
            "turn_aborted" => {
                return Ok(Some((
                    "turn_aborted",
                    if line.payload.error.is_some() {
                        "failed"
                    } else {
                        "interrupted"
                    },
                )));
            }
            _ => {}
        }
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
}

pub(crate) fn allows(policy: &Policy, frontend: &str) -> bool {
    ["turn.completed", "turn.failed", "turn.cancelled"]
        .into_iter()
        .any(|action| policy.decision(frontend, Source::Rollout, action).capture)
}

pub(crate) fn resolve(db: &mut Connection, policy: &Policy) -> Result<()> {
    let now = queue::now();
    db.execute(
        "DELETE FROM codex_rollout_candidates WHERE expires_at_ms <= ?1",
        [now],
    )?;
    let candidates = {
        let mut statement = db.prepare(
            "SELECT candidate.frontend_id, session_id, turn_id, source, path, root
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
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for candidate in candidates {
        let identity = params![candidate.frontend_id, candidate.session, candidate.turn];
        if !allows(policy, &candidate.frontend_id) {
            db.execute(
                "DELETE FROM codex_rollout_candidates WHERE frontend_id = ?1 AND session_id = ?2 AND turn_id = ?3",
                identity,
            )?;
            continue;
        }
        let Some((native, status)) = read_terminal(
            &candidate.root,
            &candidate.path,
            &candidate.session,
            &candidate.turn,
        )
        .ok()
        .flatten() else {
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
            continue;
        };
        let transaction = db.transaction()?;
        let allowed: Option<String> = transaction
            .query_row(
                "SELECT root FROM codex_rollout_roots WHERE frontend_id = ?1",
                [&candidate.frontend_id],
                |row| row.get(0),
            )
            .optional()?;
        if allowed
            .as_ref()
            .is_some_and(|root| Path::new(root) == candidate.root)
        {
            let frontend: Frontend = serde_json::from_str(&candidate.source)?;
            trace::store_terminal(
                &transaction,
                policy,
                TerminalObservation {
                    frontend,
                    session: &candidate.session,
                    turn_id: &candidate.turn,
                    status,
                    source: TerminalSource::Rollout,
                    native,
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
            Some(("task_complete", "failed"))
        );
        let outside = temp.path().join(format!("rollout-fixture-{session}.jsonl"));
        fs::copy(&path, &outside).unwrap();
        assert_eq!(
            read_terminal(&root.canonicalize().unwrap(), &outside, session, "one").unwrap(),
            None
        );
    }
}
