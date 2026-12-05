use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::{Home, codex_rollout, config, hooks::Frontend, queue};

use super::{TraceEvent, insert, store_path};

const SLOTS: usize = 2048;
const SLOT_PROBES: usize = 16;
const MAX_BYTES: usize = 16 * 1024;
const BATCH_SIZE: usize = 256;
const FRONTENDS: [&str; 2] = ["codex-cli", "codex-desktop"];

#[derive(Deserialize, Serialize)]
struct Handoff<Event, Rollout> {
    #[serde(flatten)]
    event: Event,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    skip_trace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollout: Option<Rollout>,
}

pub(super) fn supported_frontend(frontend: &Frontend) -> bool {
    FRONTENDS.contains(&frontend.id())
}

pub(super) fn supported_kind(kind: &str) -> bool {
    matches!(
        kind,
        "tool.started" | "tool.result_observed" | "turn.stop_observed" | "turn.interrupt_observed"
    )
}

pub(super) fn rollout_root(home: &Home, frontend: &Frontend) -> Result<Option<PathBuf>> {
    if let Ok(read) = File::open(root_file(home, frontend.id())) {
        let mut bytes = Vec::new();
        if read
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
            && bytes.len() <= MAX_BYTES
            && let Ok(root) = serde_json::from_slice(&bytes)
        {
            return Ok(root);
        }
    }
    let db = Connection::open_with_flags(
        store_path(home),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(8))?;
    codex_rollout::root(&db, frontend.id())
}

fn root_file(home: &Home, id: &str) -> PathBuf {
    home.0
        .join("trace-v1")
        .join(format!("{id}-rollout-root.json"))
}

fn root_lock_path(home: &Home, id: &str) -> PathBuf {
    root_file(home, id).with_extension("lock")
}

pub(super) fn lock_root_configuration(home: &Home, id: &str) -> Result<File> {
    let lock = lock_file(&root_lock_path(home, id))?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn invalidate_root(home: &Home, id: &str) -> Result<()> {
    match fs::remove_file(root_file(home, id)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn remember_root(home: &Home, id: &str, db: &Connection) -> Result<()> {
    let root = codex_rollout::root(db, id)?;
    config::atomic_write(&root_file(home, id), &serde_json::to_vec(&root)?)
}

pub(super) fn remember_missing_roots(home: &Home, db: &Connection) -> Result<()> {
    for id in FRONTENDS {
        let cache = root_file(home, id);
        if !cache.try_exists()?
            && let Some(_guard) = lease(&root_lock_path(home, id))?
            && !cache.try_exists()?
        {
            remember_root(home, id, db)?;
        }
    }
    Ok(())
}

pub(super) fn directory(home: &Home) -> PathBuf {
    home.0.join("trace-v1").join("codex-tool-handoff")
}

pub(super) fn cursor_directory(home: &Home) -> PathBuf {
    home.0.join("trace-v1").join("cursor-input-handoff")
}

fn lock_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?)
}

fn lease(path: &Path) -> Result<Option<File>> {
    let file = lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn publish(
    home: &Home,
    event: &TraceEvent,
    capture: bool,
    rollout: Option<&str>,
) -> Result<bool> {
    publish_in(&directory(home), event, capture, rollout)
}

pub(super) fn publish_cursor_input(home: &Home, event: &TraceEvent) -> Result<bool> {
    publish_in(&cursor_directory(home), event, true, None)
}

fn publish_in(
    directory: &Path,
    event: &TraceEvent,
    capture: bool,
    rollout: Option<&str>,
) -> Result<bool> {
    let bytes = serde_json::to_vec(&Handoff {
        event,
        skip_trace: !capture,
        rollout,
    })?;
    if bytes.len() > MAX_BYTES {
        return Ok(false);
    }
    config::private_dir(directory)?;
    let identity = event.id.as_u128();
    let first = (identity % SLOTS as u128) as usize;
    // An odd step visits distinct slots even after wrapping the power-of-two ring.
    let step = (((identity >> 64) % SLOTS as u128) as usize) | 1;
    for offset in 0..SLOT_PROBES {
        let slot = (first + offset * step) % SLOTS;
        let record = directory.join(format!("{slot:04}.json"));
        let Some(_lease) = lease(&record.with_extension("lock"))? else {
            continue;
        };
        let mut file = match File::create_new(&record) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        // Readers take the same lease before opening this record. Release it after the sync.
        file.write_all(&bytes)?;
        file.sync_all()?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn drain(home: &Home, db: &mut Connection) -> Result<usize> {
    drain_directory(&directory(home), db, |event| {
        event.source.as_deref() == Some("codex-hook")
            && event.frontend.as_ref().is_some_and(supported_frontend)
            && supported_kind(&event.kind)
    })
}

pub(super) fn drain_cursor_input(home: &Home, db: &mut Connection) -> Result<usize> {
    drain_directory(&cursor_directory(home), db, |event| {
        event.source.as_deref() == Some(crate::cursor::TRACE_SOURCE)
            && event.tool == "cursor-ide"
            && event.kind == "turn.input"
            && event.native_event == "beforeSubmitPrompt"
    })
}

fn drain_directory(
    directory: &Path,
    db: &mut Connection,
    accepts: impl Fn(&TraceEvent) -> bool,
) -> Result<usize> {
    if !directory.is_dir() {
        return Ok(0);
    }
    let Some(_lease) = lease(&directory.join("drain.lock"))? else {
        return Ok(0);
    };
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let Some(slot) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if path.extension().is_none_or(|extension| extension != "json")
            || slot.len() != 4
            || slot.parse::<usize>().ok().is_none_or(|slot| slot >= SLOTS)
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let Some(_slot_lease) = lease(&path.with_extension("lock"))? else {
            continue;
        };
        let mut input = Vec::new();
        File::open(&path)?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut input)?;
        if input.len() > MAX_BYTES {
            continue;
        }
        let mut handoff = match serde_json::from_slice::<Handoff<TraceEvent, String>>(&input) {
            Ok(handoff) => handoff,
            Err(error) if error.is_eof() => {
                // An interrupted publisher can leave an incomplete record in an otherwise free slot.
                fs::remove_file(&path)?;
                continue;
            }
            Err(_) => continue,
        };
        if !accepts(&handoff.event) {
            continue;
        }
        handoff.event.collected_at_ms = Some(queue::now());
        entries.push((path, handoff));
        if entries.len() == BATCH_SIZE {
            break;
        }
    }
    if entries.is_empty() {
        return Ok(0);
    }
    let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (_, handoff) in &entries {
        let event = &handoff.event;
        if !handoff.skip_trace {
            insert(&transaction, event)?;
        }
        if let Some(path) = &handoff.rollout
            && matches!(
                event.kind.as_str(),
                "turn.stop_observed" | "turn.interrupt_observed"
            )
            && let Some(frontend) = &event.frontend
            && let Some(root) = codex_rollout::root(&transaction, frontend.id())?
            && codex_rollout::handoff_path_in_scope(&root, Path::new(path), &event.session_id)
        {
            codex_rollout::schedule(&transaction, frontend.id(), event, Some(path.clone()))?;
        }
    }
    transaction.commit()?;
    for (path, _) in &entries {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(entries.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_neighbors_do_not_force_a_database_write() {
        let fixture = tempfile::tempdir().unwrap();
        let home = Home(fixture.path().to_owned());
        let dir = directory(&home);
        config::private_dir(&dir).unwrap();
        for slot in 0..8 {
            fs::write(dir.join(format!("{slot:04}.json")), b"occupied").unwrap();
        }
        let event: TraceEvent = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "id": uuid::Uuid::from_u128(17_u128 << 64),
            "tool": "codex",
            "frontend": {"id": "codex-cli", "label": "Codex CLI"},
            "kind": "tool.started",
            "native_event": "PreToolUse",
            "source": "codex-hook",
            "observed_at_ms": 1,
            "session_id": "fixture",
        }))
        .unwrap();

        assert!(publish(&home, &event, true, None).unwrap());
        assert!(dir.join("0017.json").is_file());
        for slot in 0..8 {
            assert_eq!(
                fs::read(dir.join(format!("{slot:04}.json"))).unwrap(),
                b"occupied"
            );
        }
    }

    #[test]
    fn drain_skips_live_slots_and_reclaims_incomplete_records() {
        let fixture = tempfile::tempdir().unwrap();
        let home = Home(fixture.path().to_owned());
        let frontend = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        let hook = br#"{"hook_event_name":"PreToolUse","session_id":"fixture","tool_name":"Read"}"#;
        crate::trace::capture_codex(&home, Some(frontend), "PreToolUse", hook.as_slice()).unwrap();
        let dir = directory(&home);
        let ready = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .unwrap();
        let partial = dir.join(if ready.ends_with("0000.json") {
            "0001.json"
        } else {
            "0000.json"
        });
        let ready_publisher = lease(&ready.with_extension("lock")).unwrap().unwrap();
        let interrupted_publisher = lease(&partial.with_extension("lock")).unwrap().unwrap();
        fs::write(&partial, br#"{"schema_version":"#).unwrap();

        assert_eq!(crate::trace::flush_codex_tool_handoff(&home).unwrap(), 0);
        assert!(ready.is_file() && partial.is_file());
        drop(ready_publisher);
        drop(interrupted_publisher);
        assert_eq!(crate::trace::flush_codex_tool_handoff(&home).unwrap(), 1);
        assert!(!ready.exists() && !partial.exists());
        assert_eq!(crate::trace::flush_codex_tool_handoff(&home).unwrap(), 0);
        assert_eq!(
            crate::trace::recent(&home, Some("fixture"), 10)
                .unwrap()
                .len(),
            1
        );
    }
}
