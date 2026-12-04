use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;
use rusqlite::{Connection, TransactionBehavior};

use crate::{Home, config, queue};

use super::{TraceEvent, insert};

const SLOTS: usize = 2048;
const MAX_BYTES: usize = 16 * 1024;
const BATCH_SIZE: usize = 256;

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

pub(super) fn publish(home: &Home, event: &TraceEvent) -> Result<bool> {
    let bytes = serde_json::to_vec(event)?;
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
        let Ok(mut event) = serde_json::from_slice::<TraceEvent>(&input) else {
            continue;
        };
        if input.len() > MAX_BYTES
            || event.source.as_deref() != Some("codex-hook")
            || !matches!(event.kind.as_str(), "tool.started" | "tool.result_observed")
        {
            continue;
        }
        event.collected_at_ms = Some(queue::now());
        entries.push((path, event));
        if entries.len() == BATCH_SIZE {
            break;
        }
    }
    if entries.is_empty() {
        return Ok(0);
    }
    let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (_, event) in &entries {
        insert(&transaction, event)?;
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
