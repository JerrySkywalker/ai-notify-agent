use rusqlite::{Connection, TransactionBehavior, params};

pub(crate) const MAX_PAGES: i64 = 16_384;
const LIVE_PAGE_LIMIT: i64 = MAX_PAGES * 3 / 4;
const ROWS_PER_BATCH: i64 = 256;
const BATCHES_PER_PASS: usize = 4;

pub(crate) fn prepare(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS trace_retention_age ON events(seen_at);
         CREATE TABLE IF NOT EXISTS trace_retention (
            slot INTEGER PRIMARY KEY CHECK (slot = 1),
            through_at INTEGER NOT NULL,
            removed INTEGER NOT NULL
         );",
    )
}

pub(crate) fn maintain(db: &mut Connection) -> rusqlite::Result<()> {
    for _ in 0..BATCHES_PER_PASS {
        let pages: i64 = db.pragma_query_value(None, "page_count", |row| row.get(0))?;
        let free: i64 = db.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        if pages - free <= LIVE_PAGE_LIMIT || trim_batch(db, ROWS_PER_BATCH)? == 0 {
            break;
        }
    }
    Ok(())
}

fn trim_batch(db: &mut Connection, limit: i64) -> rusqlite::Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS trace_prune_batch (
           seq INTEGER PRIMARY KEY, id TEXT, client_id TEXT, session_id TEXT, seen_at INTEGER
         );
         DELETE FROM trace_prune_batch;",
    )?;
    let removed = tx.execute(
        "INSERT INTO trace_prune_batch
         SELECT seq, id, client_id, session_id, seen_at FROM events
         WHERE seen_at IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM confirmed_turn_outbox WHERE event_id = events.id)
           AND NOT EXISTS (SELECT 1 FROM silent_turn_outbox WHERE event_id = events.id)
         ORDER BY seen_at, seq LIMIT ?1",
        [limit],
    )?;
    if removed == 0 {
        tx.commit()?;
        return Ok(0);
    }
    tx.execute_batch(
        "DELETE FROM codex_terminal_sources
          WHERE event_id IN (SELECT id FROM trace_prune_batch);
         DELETE FROM opencode_terminal_sources
          WHERE event_id IN (SELECT id FROM trace_prune_batch);
         DELETE FROM events WHERE seq IN (SELECT seq FROM trace_prune_batch);
         DELETE FROM trace_sessions
          WHERE (client_id, session_id) IN (SELECT client_id, session_id FROM trace_prune_batch)
            AND NOT EXISTS (SELECT 1 FROM events
                            WHERE events.client_id = trace_sessions.client_id
                              AND events.session_id = trace_sessions.session_id);
         UPDATE trace_sessions
         SET first_at = (SELECT min(seen_at) FROM events
                         WHERE events.client_id = trace_sessions.client_id
                           AND events.session_id = trace_sessions.session_id),
             last_at = (SELECT max(seen_at) FROM events
                        WHERE events.client_id = trace_sessions.client_id
                          AND events.session_id = trace_sessions.session_id),
             revision = revision + 1
         WHERE (client_id, session_id) IN (SELECT client_id, session_id FROM trace_prune_batch);",
    )?;
    tx.execute(
        "INSERT INTO trace_retention(slot, through_at, removed)
         SELECT 1, max(seen_at), ?1 FROM trace_prune_batch WHERE 1
         ON CONFLICT(slot) DO UPDATE SET
             through_at = max(trace_retention.through_at, excluded.through_at),
             removed = trace_retention.removed + excluded.removed",
        params![removed],
    )?;
    tx.commit()?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{self, TraceEvent};
    use uuid::Uuid;

    fn event(session: &str, at: i64) -> TraceEvent {
        serde_json::from_value(serde_json::json!({
            "schema_version": 1, "id": Uuid::new_v4(), "tool": "codex",
            "kind": "turn.completed", "native_event": "task_complete",
            "session_id": session, "observed_at_ms": at
        }))
        .unwrap()
    }

    #[test]
    fn retention_rebuilds_session_bounds_and_protects_both_outboxes() {
        let mut db = Connection::open_in_memory().unwrap();
        trace::ensure_schema(&db).unwrap();
        let loud = event("pending", 10);
        let quiet = event("pending", 20);
        let archived = event("old-session", 30);
        let old = event("open-session", 40);
        let recent = event("open-session", 149);
        for entry in [&loud, &quiet, &archived, &old, &recent] {
            trace::insert(&db, entry).unwrap();
        }
        db.execute(
            "INSERT INTO confirmed_turn_outbox VALUES (?1)",
            [loud.id.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO silent_turn_outbox VALUES (?1)",
            [quiet.id.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO codex_terminal_sources VALUES (?1, 'codex-rollout')",
            [archived.id.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO opencode_terminal_sources VALUES (?1, 'acp-v1', NULL)",
            [old.id.to_string()],
        )
        .unwrap();

        assert_eq!(trim_batch(&mut db, 2).unwrap(), 2);
        let totals: (i64, i64, i64, i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM events), (SELECT count(*) FROM confirmed_turn_outbox),
                    (SELECT count(*) FROM silent_turn_outbox), (SELECT count(*) FROM codex_terminal_sources),
                    (SELECT count(*) FROM opencode_terminal_sources)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).unwrap();
        assert_eq!(totals, (3, 1, 1, 0, 0));
        let sessions: (i64, i64, i64) = db
            .query_row(
                "SELECT (SELECT count(*) FROM trace_sessions), first_at, last_at
             FROM trace_sessions WHERE session_id = 'open-session'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(sessions, (2, 149, 149));
        assert!(!trace::insert(&db, &old).unwrap());
        assert!(trace::insert(&db, &event("open-session", 41)).unwrap());
    }
}
