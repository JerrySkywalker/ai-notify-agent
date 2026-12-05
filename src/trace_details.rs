use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use uuid::Uuid;

use crate::{Home, capture_catalog::Key, capture_policy::Policy, config::private_dir, queue};

const MAX_PREVIEW_BYTES: usize = 4_096;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Preferences {
    pub days: u16,
    pub entries: u16,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            days: 7,
            entries: 256,
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Preview {
    text: String,
    truncated: bool,
}

impl Preview {
    pub(crate) fn from_text(text: &str) -> Option<Self> {
        if text.trim().is_empty() {
            return None;
        }
        let mut preview = Self::default();
        preview.append(text);
        Some(preview)
    }

    pub(crate) fn append(&mut self, text: &str) {
        if self.truncated {
            return;
        }
        let mut end = (MAX_PREVIEW_BYTES - self.text.len()).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&text[..end]);
        self.truncated = end < text.len();
    }

    pub(crate) fn has_text(&self) -> bool {
        !self.text.trim().is_empty()
    }

    pub(crate) fn from_json(value: &RawValue) -> Option<Self> {
        let raw = value.get();
        if raw.starts_with('"') {
            return Self::from_text(&serde_json::from_str::<String>(raw).ok()?);
        }
        (raw != "null").then(|| Self::from_text(raw)).flatten()
    }
}

pub(crate) enum Content<'a> {
    Json(&'a Value),
    TextBlocks(&'a Value),
    ToolBlocks(&'a Value),
}

impl Content<'_> {
    pub(crate) fn preview(self) -> Option<Preview> {
        let (value, nested) = match self {
            Self::Json(Value::Null) => return None,
            Self::Json(Value::String(text)) => return Preview::from_text(text),
            Self::Json(value) => return Preview::from_text(&value.to_string()),
            Self::TextBlocks(value) => (value, false),
            Self::ToolBlocks(value) => (value, true),
        };
        let mut preview = Preview::default();
        for block in value.as_array()? {
            let block = if nested {
                if block["type"] != "content" {
                    continue;
                }
                &block["content"]
            } else {
                block
            };
            if block["type"] == "text"
                && let Some(text) = block["text"].as_str()
            {
                if preview.has_text() {
                    preview.append("\n");
                }
                preview.append(text);
            }
        }
        preview.has_text().then_some(preview)
    }
}

pub(crate) struct Entry {
    pub id: Uuid,
    pub key: Key,
    pub observed_at: i64,
    pub preview: Preview,
}

fn path(home: &Home) -> PathBuf {
    home.0.join("trace-v1").join("local-details.sqlite3")
}

fn writable(home: &Home) -> Result<Connection> {
    let path = path(home);
    private_dir(path.parent().context("local detail store needs a parent")?)?;
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_millis(15))?;
    db.pragma_update(None, "secure_delete", "ON")?;
    if db.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))? == 0 {
        db.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS detail_preferences (
                 slot INTEGER PRIMARY KEY CHECK (slot = 1),
                 days INTEGER NOT NULL,
                 entries INTEGER NOT NULL,
                 cleared_through INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS details (
                 event_id TEXT PRIMARY KEY,
                 capture_key TEXT NOT NULL,
                 observed_at INTEGER NOT NULL,
                 saved_at INTEGER NOT NULL,
                 text TEXT NOT NULL,
                 truncated INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS details_age ON details(saved_at, event_id);
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    Ok(db)
}

fn read_preferences(db: &Connection) -> Result<(Preferences, i64)> {
    let saved = db
        .query_row(
            "SELECT days, entries, cleared_through FROM detail_preferences WHERE slot = 1",
            [],
            |row| {
                Ok((
                    Preferences {
                        days: row.get(0)?,
                        entries: row.get(1)?,
                    },
                    row.get(2)?,
                ))
            },
        )
        .optional()?;
    Ok(saved.unwrap_or_default())
}

fn set_preferences(db: &Connection, prefs: &Preferences, cleared_through: i64) -> Result<()> {
    db.execute(
        "INSERT INTO detail_preferences VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(slot) DO UPDATE SET days = excluded.days,
           entries = excluded.entries, cleared_through = excluded.cleared_through",
        params![prefs.days, prefs.entries, cleared_through],
    )?;
    Ok(())
}

fn prune(db: &Connection, prefs: &Preferences, now: i64) -> Result<()> {
    db.execute(
        "DELETE FROM details WHERE saved_at <= ?1",
        [now - i64::from(prefs.days) * DAY_MS],
    )?;
    db.execute(
        "DELETE FROM details WHERE event_id IN (
           SELECT event_id FROM details ORDER BY observed_at DESC, rowid DESC LIMIT -1 OFFSET ?1
         )",
        [prefs.entries],
    )?;
    Ok(())
}

pub(crate) fn write(home: &Home, records: &[Entry]) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut db = writable(home)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (prefs, cleared) = read_preferences(&tx)?;
    let policy = Policy::load(home)?;
    let now = queue::now();
    for record in records {
        let key = &record.key;
        let observed_at = record.observed_at.min(now);
        if observed_at > cleared
            && policy
                .details_since(key)
                .is_some_and(|since| observed_at > since)
        {
            tx.execute(
                "INSERT INTO details VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(event_id) DO NOTHING",
                params![
                    record.id.to_string(),
                    serde_json::to_string(key)?,
                    observed_at,
                    now,
                    record.preview.text,
                    record.preview.truncated
                ],
            )?;
        }
    }
    prune(&tx, &prefs, now)?;
    tx.commit()?;
    Ok(())
}

fn open_existing(home: &Home) -> Result<Option<Connection>> {
    let path = path(home);
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(25))?;
    Ok(Some(db))
}

pub fn read(home: &Home, id: &str) -> Result<Option<Preview>> {
    let id = Uuid::parse_str(id).context("invalid trace event identity")?;
    let Some(db) = open_existing(home)? else {
        return Ok(None);
    };
    let (prefs, _) = read_preferences(&db)?;
    let entry: Option<(String, i64, Preview)> = db
        .query_row(
            "SELECT capture_key, observed_at, text, truncated FROM details WHERE event_id = ?1 AND saved_at > ?2",
            params![id.to_string(), queue::now() - i64::from(prefs.days) * DAY_MS],
            |row| Ok((row.get(0)?, row.get(1)?, Preview { text: row.get(2)?, truncated: row.get(3)? })),
        )
        .optional()?;
    let Some((key, observed_at, preview)) = entry else {
        return Ok(None);
    };
    let key: Key = serde_json::from_str(&key)?;
    let allowed = Policy::load(home)?
        .details_since(&key)
        .is_some_and(|since| observed_at > since);
    Ok(allowed.then_some(preview))
}

pub fn preferences(home: &Home) -> Result<Preferences> {
    Ok(match open_existing(home)? {
        Some(db) => read_preferences(&db)?.0,
        None => Preferences::default(),
    })
}

pub fn save(home: &Home, prefs: Preferences) -> Result<Preferences> {
    ensure!(
        (1..=30).contains(&prefs.days),
        "local detail retention must be 1–30 days"
    );
    ensure!(
        (1..=1024).contains(&prefs.entries),
        "local detail limit must be 1–1024 entries"
    );
    let mut db = writable(home)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (_, cleared) = read_preferences(&tx)?;
    set_preferences(&tx, &prefs, cleared)?;
    prune(&tx, &prefs, queue::now())?;
    tx.commit()?;
    Ok(prefs)
}

pub fn clear(home: &Home) -> Result<usize> {
    let mut db = writable(home)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (prefs, cleared) = read_preferences(&tx)?;
    set_preferences(&tx, &prefs, queue::now().max(cleared))?;
    let deleted = tx.execute("DELETE FROM details", [])?;
    tx.commit()?;
    Ok(deleted)
}

pub(crate) fn expire(home: &Home) -> Result<()> {
    let Some(db) = open_existing(home)? else {
        return Ok(());
    };
    let (prefs, _) = read_preferences(&db)?;
    let now = queue::now();
    let expired: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM details WHERE saved_at <= ?1)",
        [now - i64::from(prefs.days) * DAY_MS],
        |row| row.get(0),
    )?;
    if expired {
        let mut db = writable(home)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (prefs, _) = read_preferences(&tx)?;
        prune(&tx, &prefs, now)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capture_catalog::Source, capture_policy};
    use serde_json::json;

    #[test]
    fn consent_time_caps_expiry_and_clear_are_enforced() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        let key = Key {
            client: "codex-cli".into(),
            source: Source::Rollout,
            action: "turn.input_observed".into(),
        };
        let apply = |revision, rules| {
            capture_policy::apply(
                &home,
                serde_json::from_value(json!({ "revision": revision, "rules": rules })).unwrap(),
            )
            .unwrap();
        };
        let allowed =
            json!([{"key": key, "decision": {"capture": true, "notify": false, "details": true}}]);
        assert_eq!(preferences(&home).unwrap(), Preferences::default());
        assert!(!path(&home).exists());
        let before_consent = queue::now() - 1000;
        apply(0, allowed.clone());
        let since = Policy::load(&home).unwrap().details_since(&key).unwrap();
        while queue::now() <= since {
            std::thread::sleep(Duration::from_millis(2));
        }
        let make = |observed_at| Entry {
            id: Uuid::new_v4(),
            key: key.clone(),
            observed_at,
            preview: Preview::from_text(&"汉".repeat(1500)).unwrap(),
        };
        let backfill = make(before_consent);
        let first = make(queue::now());
        let second = make(queue::now());
        write(&home, &[backfill, first, second]).unwrap();
        let db = open_existing(&home).unwrap().unwrap();
        let count = |db: &Connection| {
            db.query_row("SELECT count(*) FROM details", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        assert_eq!(count(&db), 2);
        drop(db);
        save(
            &home,
            Preferences {
                days: 1,
                entries: 1,
            },
        )
        .unwrap();
        let db = writable(&home).unwrap();
        let (id, text): (String, String) = db
            .query_row("SELECT event_id, text FROM details", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(text.len(), 4095);
        assert!(read(&home, &id).unwrap().unwrap().truncated);
        db.execute("UPDATE details SET saved_at = ?1", [queue::now() - DAY_MS])
            .unwrap();
        assert!(read(&home, &id).unwrap().is_none());
        drop(db);
        expire(&home).unwrap();
        assert_eq!(count(&writable(&home).unwrap()), 0);

        let late = make(queue::now());
        write(&home, std::slice::from_ref(&late)).unwrap();
        assert!(read(&home, &late.id.to_string()).unwrap().is_some());
        apply(1, json!([]));
        assert!(read(&home, &late.id.to_string()).unwrap().is_none());
        apply(2, allowed);
        assert!(read(&home, &late.id.to_string()).unwrap().is_none());
        assert_eq!(clear(&home).unwrap(), 1);
        write(&home, &[late]).unwrap();
        assert_eq!(count(&writable(&home).unwrap()), 0);
    }
}
