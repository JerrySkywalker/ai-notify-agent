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
const MAX_BYTES: usize = 16 * 1024;
const BATCH_SIZE: usize = 256;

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
    matches!(frontend.id(), "codex-cli" | "codex-desktop")
}

pub(super) fn supported_kind(kind: &str) -> bool {
    matches!(
        kind,
        "tool.started" | "tool.result_observed" | "turn.stop_observed" | "turn.interrupt_observed"
    )
}

pub(super) fn rollout_root(home: &Home, frontend: &Frontend) -> Result<Option<PathBuf>> {
    let db = Connection::open_with_flags(
        store_path(home),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(8))?;
    codex_rollout::root(&db, frontend.id())
}

pub(super) fn directory(home: &Home) -> PathBuf {
    home.0.join("trace-v1").join("codex-tool-handoff")
}

fn lease(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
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
    let bytes = serde_json::to_vec(&Handoff {
        event,
        skip_trace: !capture,
        rollout,
    })?;
    if bytes.len() > MAX_BYTES {
        return Ok(false);
    }
    let directory = directory(home);
    config::private_dir(&directory)?;
    let first = (event.id.as_u128() % SLOTS as u128) as usize;
    for offset in 0..8 {
        let slot = (first + offset) % SLOTS;
        let record = directory.join(format!("{slot:04}.json"));
        if record.try_exists()? {
            continue;
        }
        let Some(_lease) = lease(&directory.join(format!("{slot:04}.lock")))? else {
            continue;
        };
        if !record.try_exists()? {
            // The lease makes the staging name safe to reuse after an interrupted writer.
            let staging = directory.join(format!("{slot:04}.pending"));
            let mut file = File::create(&staging)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(staging, record)?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn drain(home: &Home, db: &mut Connection) -> Result<usize> {
    let directory = directory(home);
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
        let mut input = Vec::new();
        File::open(&path)?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut input)?;
        let Ok(mut handoff) = serde_json::from_slice::<Handoff<TraceEvent, String>>(&input) else {
            continue;
        };
        if input.len() > MAX_BYTES
            || handoff.event.source.as_deref() != Some("codex-hook")
            || !handoff
                .event
                .frontend
                .as_ref()
                .is_some_and(supported_frontend)
            || !supported_kind(&handoff.event.kind)
        {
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
