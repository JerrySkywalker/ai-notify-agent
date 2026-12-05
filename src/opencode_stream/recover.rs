use std::{
    fs::{File, OpenOptions},
    io::Read,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use url::Url;
use uuid::Uuid;

use super::{Api, Observation, record};
use crate::{
    Home,
    config::{private_dir, read_json, write_json},
    hooks::Frontend,
    queue,
};

const SNAPSHOT: &str = "opencode-snapshot-v2";
const PAGE_SIZE: &str = "32";
const MAX_PAGES: usize = 8;
const MAX_BODY: u64 = 16 * 1024 * 1024;
const OVERLAP_MS: i64 = 5_000;

#[derive(Clone, Deserialize, Serialize)]
struct Checkpoint {
    enrolled_at: i64,
    since: i64,
}

pub(super) struct Recovery {
    checkpoint: Checkpoint,
    path: PathBuf,
    _lease: File,
    base: Url,
    http: ureq::Agent,
    next_attempt: Instant,
    next_write: Instant,
    dirty: bool,
}

impl Recovery {
    pub(super) fn open(
        home: &Home,
        endpoint: &Url,
        frontend: &Frontend,
        resume: bool,
    ) -> Result<Self> {
        let root = home.0.join("trace-v1").join("opencode-watch");
        private_dir(&root)?;
        let key = serde_json::to_vec(&(endpoint.as_str(), frontend.id()))?;
        let scope = Uuid::new_v5(&Uuid::NAMESPACE_URL, &key);
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(format!("{scope}.lock")))?;
        lease
            .try_lock()
            .context("another OpenCode watcher is using this collector and endpoint")?;
        let path = root.join(format!("{scope}.json"));
        let now = queue::now();
        let checkpoint = if resume {
            let state: Checkpoint = read_json(&path)?.context(
                "no previous OpenCode capture checkpoint for this endpoint and frontend",
            )?;
            ensure!(
                state.enrolled_at > 0 && state.enrolled_at <= state.since && state.since <= now,
                "invalid OpenCode recovery checkpoint"
            );
            state
        } else {
            let state = Checkpoint {
                enrolled_at: now,
                since: now,
            };
            write_json(&path, &state)?;
            state
        };
        let http = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_global(Some(Duration::from_secs(4)))
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Self {
            checkpoint,
            path,
            _lease: lease,
            base: endpoint.join("/")?,
            http,
            next_attempt: Instant::now(),
            next_write: Instant::now(),
            dirty: false,
        })
    }

    pub(super) fn retry_due(&self) -> bool {
        Instant::now() >= self.next_attempt
    }

    pub(super) fn observe(&mut self, observed_at: i64) {
        if observed_at <= queue::now() {
            self.advance(observed_at);
        }
        if self.dirty && Instant::now() >= self.next_write && self.flush().is_err() {
            self.next_write = Instant::now() + Duration::from_secs(5);
            eprintln!("OpenCode terminal recovery checkpoint could not be saved");
        }
    }

    fn advance(&mut self, boundary: i64) {
        let next = boundary.saturating_sub(OVERLAP_MS);
        if next > self.checkpoint.since {
            self.checkpoint.since = next;
            self.dirty = true;
        }
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        if self.dirty {
            write_json(&self.path, &self.checkpoint)?;
            self.dirty = false;
            self.next_write = Instant::now() + Duration::from_secs(2);
        }
        Ok(())
    }

    pub(super) fn refresh(
        &mut self,
        home: &Home,
        db: &mut Connection,
        frontend: &Frontend,
        auth: Option<&str>,
    ) -> bool {
        let boundary = queue::now();
        let result = self
            .scan_sessions(home, db, frontend, auth)
            .and_then(|count| {
                self.advance(boundary);
                self.flush()?;
                Ok(count)
            });
        self.next_attempt = Instant::now() + Duration::from_secs(10);
        match result {
            Ok(count) => {
                if count > 0 {
                    eprintln!("OpenCode terminal recovery checked {count} updated sessions");
                }
                true
            }
            Err(error) => {
                eprintln!("OpenCode terminal recovery remains pending: {error:#}");
                false
            }
        }
    }

    pub(super) fn after_live_success(
        &self,
        home: &Home,
        db: &mut Connection,
        frontend: &Frontend,
        auth: Option<&str>,
        session: &str,
        occurred_at: i64,
    ) -> bool {
        if occurred_at < self.checkpoint.enrolled_at || session.is_empty() || session.len() > 512 {
            return true;
        }
        let scope = Scan {
            session,
            since: occurred_at,
        };
        for delay in [0, 120, 320] {
            thread::sleep(Duration::from_millis(delay));
            match self.scan_messages(home, db, frontend, auth, &scope) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(error) => return error.is::<MissingSession>(),
            }
        }
        false
    }

    fn scan_sessions(
        &self,
        home: &Home,
        db: &mut Connection,
        frontend: &Frontend,
        auth: Option<&str>,
    ) -> Result<usize> {
        let mut cursor = None;
        let mut inspected = 0;
        let mut partial = false;
        for _ in 0..MAX_PAGES {
            let mut url = self.base.join("api/session")?;
            url.query_pairs_mut()
                .append_pair("limit", PAGE_SIZE)
                .append_pair("order", "desc");
            if let Some(next) = cursor.as_deref() {
                url.query_pairs_mut().append_pair("cursor", next);
            }
            let page = self.get::<Page<Session>>(url, auth)?;
            if page.data.is_empty() {
                return scan_result(partial, inspected);
            }
            let mut fresh = false;
            for session in page.data {
                let last = session.time.updated.max(session.time.idle);
                if last.is_none_or(|time| time < self.checkpoint.since) {
                    continue;
                }
                fresh = true;
                if session.id.is_empty() || session.id.len() > 512 {
                    continue;
                }
                let scope = Scan {
                    session: &session.id,
                    since: self.checkpoint.since,
                };
                match self.scan_messages(home, db, frontend, auth, &scope) {
                    Ok(_) => inspected += 1,
                    Err(error) if error.is::<MissingSession>() => {}
                    Err(_) => partial = true,
                }
            }
            if !fresh {
                return scan_result(partial, inspected);
            }
            let Some(next) = next_page(page.cursor, cursor.as_deref())? else {
                return scan_result(partial, inspected);
            };
            cursor = Some(next);
        }
        anyhow::bail!("the session scan reached its page limit")
    }

    fn scan_messages(
        &self,
        home: &Home,
        db: &mut Connection,
        frontend: &Frontend,
        auth: Option<&str>,
        scope: &Scan<'_>,
    ) -> Result<bool> {
        let session = scope.session;
        let mut cursor = None;
        let mut closed: Option<Segment> = None;
        let mut found = false;
        for _ in 0..MAX_PAGES {
            let mut url = self.base.join("api/session/")?;
            url.path_segments_mut()
                .expect("validated HTTP endpoint")
                .pop_if_empty()
                .push(session)
                .push("message");
            url.query_pairs_mut().append_pair("limit", PAGE_SIZE);
            if let Some(next) = cursor.as_deref() {
                url.query_pairs_mut().append_pair("cursor", next);
            }
            let page = self.get::<Page<Message>>(url, auth)?;
            if page.data.is_empty() {
                if let Some(segment) = closed {
                    found |=
                        segment.record(home, db, frontend, session, self.checkpoint.enrolled_at)?;
                }
                return Ok(found);
            }
            for message in page.data {
                let Some(created) = message.time.created else {
                    continue;
                };
                match message.kind.as_str() {
                    "idle" => {
                        if let Some(previous) = closed.take() {
                            found |= previous.record(
                                home,
                                db,
                                frontend,
                                session,
                                self.checkpoint.enrolled_at,
                            )?;
                        }
                        if created < scope.since {
                            return Ok(found);
                        }
                        closed = Segment::new(message.id, created, message.outcome.as_deref());
                    }
                    "assistant" | "user" => {
                        if let Some(segment) = &mut closed {
                            segment.observe(message, created);
                        }
                    }
                    _ => {}
                }
            }
            let Some(next) = next_page(page.cursor, cursor.as_deref())? else {
                if let Some(segment) = closed {
                    found |=
                        segment.record(home, db, frontend, session, self.checkpoint.enrolled_at)?;
                }
                return Ok(found);
            };
            cursor = Some(next);
        }
        anyhow::bail!("the message scan did not reach the previous execution boundary")
    }

    fn get<T: DeserializeOwned>(&self, url: Url, auth: Option<&str>) -> Result<T> {
        let mut request = self
            .http
            .get(url.as_str())
            .header("Accept", "application/json");
        if let Some(auth) = auth {
            request = request.header("Authorization", auth);
        }
        let mut response = request
            .call()
            .map_err(|_| anyhow::anyhow!("the snapshot API is unavailable"))?;
        if response.status() == 404 && url.path().ends_with("/message") {
            return Err(MissingSession.into());
        }
        ensure!(
            response.status() == 200,
            "the snapshot API returned HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut body)
            .context("could not read the snapshot")?;
        ensure!(
            body.len() as u64 <= MAX_BODY,
            "the snapshot exceeded its size limit"
        );
        serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("the snapshot format was unexpected"))
    }
}

struct Scan<'a> {
    session: &'a str,
    since: i64,
}

fn scan_result(partial: bool, count: usize) -> Result<usize> {
    ensure!(!partial, "one or more session snapshots were unavailable");
    Ok(count)
}

#[derive(Debug)]
struct MissingSession;

impl std::fmt::Display for MissingSession {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format.write_str("the session no longer exists")
    }
}

impl std::error::Error for MissingSession {}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    cursor: Option<Cursor>,
}

#[derive(Deserialize)]
struct Cursor {
    next: Option<String>,
}

fn next_page(cursor: Option<Cursor>, previous: Option<&str>) -> Result<Option<String>> {
    let next = cursor
        .and_then(|cursor| cursor.next)
        .filter(|next| !next.is_empty());
    ensure!(
        next.as_deref()
            .is_none_or(|next| next.len() <= 4096 && Some(next) != previous),
        "the snapshot cursor did not advance"
    );
    Ok(next)
}

#[derive(Deserialize)]
struct Session {
    id: String,
    time: Time,
}

#[derive(Default, Deserialize)]
struct Time {
    created: Option<i64>,
    updated: Option<i64>,
    idle: Option<i64>,
    completed: Option<i64>,
}

#[derive(Deserialize)]
struct Message {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    time: Time,
    outcome: Option<String>,
    finish: Option<String>,
    error: Option<serde::de::IgnoredAny>,
    model: Option<serde_json::Value>,
}

struct Segment {
    id: String,
    idle_at: i64,
    kind: &'static str,
    first_user: Option<i64>,
    last_user: Option<i64>,
    last_assistant: Option<Message>,
}

impl Segment {
    fn new(id: String, idle_at: i64, outcome: Option<&str>) -> Option<Self> {
        let kind = match outcome? {
            "succeeded" => "turn.completed",
            "failed" => "turn.failed",
            "interrupted" => "turn.cancelled",
            _ => return None,
        };
        Some(Self {
            id,
            idle_at,
            kind,
            first_user: None,
            last_user: None,
            last_assistant: None,
        })
    }

    fn observe(&mut self, message: Message, created: i64) {
        if message.kind == "user" {
            self.last_user.get_or_insert(created);
            self.first_user = Some(created);
        } else if self.last_assistant.is_none() {
            self.last_assistant = Some(message);
        }
    }

    fn record(
        &self,
        home: &Home,
        db: &mut Connection,
        frontend: &Frontend,
        session: &str,
        enrolled_at: i64,
    ) -> Result<bool> {
        let Some(first) = self
            .first_user
            .filter(|time| *time >= enrolled_at && *time <= self.idle_at)
        else {
            return Ok(false);
        };
        let mut event = Observation::new(self.kind, session, &self.id);
        event.time = Some(self.idle_at);
        event.source = Some(SNAPSHOT);
        if self.kind == "turn.completed" {
            let Some(assistant) = self.last_assistant.as_ref().filter(|assistant| {
                assistant.finish.as_deref() == Some("stop")
                    && assistant.error.is_none()
                    && assistant
                        .time
                        .created
                        .zip(self.last_user)
                        .is_some_and(|(created, user)| created >= user)
                    && assistant
                        .time
                        .completed
                        .zip(assistant.time.created)
                        .is_some_and(|(completed, created)| {
                            created <= completed && completed <= self.idle_at
                        })
            }) else {
                return Ok(false);
            };
            event.turn = Some(&assistant.id);
            event.model = assistant
                .model
                .as_ref()
                .and_then(|model| model["id"].as_str());
        } else {
            let live: bool = db.query_row(
                "SELECT EXISTS (SELECT 1 FROM events WHERE client_id = ?1 AND session_id = ?2 AND kind = ?3
                 AND seen_at BETWEEN ?4 AND ?5 AND json_extract(payload, '$.source') = 'opencode-sse-v2')",
                params![frontend.id(), session, self.kind, first, self.idle_at],
                |row| row.get(0),
            )?;
            if live {
                return Ok(false);
            }
        }
        record(
            home,
            db,
            Api::V2,
            frontend,
            "GET /api/session/{sessionID}/message · idle",
            event,
        )?;
        Ok(self.kind == "turn.completed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace;
    use serde_json::json;

    fn message(kind: &str, id: &str, created: i64, completed: i64) -> Message {
        serde_json::from_value(json!({
            "id": id,
            "type": kind,
            "time":{"created":created,"completed":completed},
            "finish":"stop",
        }))
        .unwrap()
    }

    #[test]
    fn a_success_needs_the_last_answer_and_a_user_input_inside_the_enrollment() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        trace::prepare(&home).unwrap();
        let mut db = trace::writable(&home).unwrap();
        let frontend = super::super::Client::Desktop.frontend().unwrap();
        let session = "ses_fixture";
        let mut old = Segment::new("idle_old".to_owned(), 60, Some("succeeded")).unwrap();
        old.observe(message("assistant", "msg_old", 25, 45), 25);
        old.observe(message("user", "user_old", 10, 10), 10);
        old.record(&home, &mut db, &frontend, session, 20).unwrap();
        let mut wrong = Segment::new("idle_wrong".to_owned(), 90, Some("succeeded")).unwrap();
        wrong.observe(message("user", "user_new", 80, 80), 80);
        wrong.observe(message("assistant", "msg_stale", 65, 70), 65);
        wrong
            .record(&home, &mut db, &frontend, session, 20)
            .unwrap();
        let mut current = Segment::new("idle_current".to_owned(), 150, Some("succeeded")).unwrap();
        current.observe(message("assistant", "msg_current", 112, 143), 112);
        current.observe(message("user", "user_current", 100, 100), 100);
        current
            .record(&home, &mut db, &frontend, session, 20)
            .unwrap();
        current
            .record(&home, &mut db, &frontend, session, 20)
            .unwrap();
        let rows = trace::recent(&home, Some(session), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].id,
            crate::opencode::completion_id(session, "msg_current")
        );
        assert_eq!(rows[0].source.as_deref(), Some(SNAPSHOT));
        assert_eq!(rows[0].observed_at_ms, 150);
    }

    #[test]
    fn only_explicit_resume_reuses_a_checkpoint_and_the_endpoint_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        let url = Url::parse("http://127.0.0.1:4100/api/event").unwrap();
        let frontend = super::super::Client::Desktop.frontend().unwrap();
        let mut recovery = Recovery::open(&home, &url, &frontend, false).unwrap();
        assert!(Recovery::open(&home, &url, &frontend, true).is_err());
        recovery.checkpoint.enrolled_at -= 50;
        recovery.checkpoint.since -= 25;
        recovery.dirty = true;
        recovery.flush().unwrap();
        let previous = recovery.checkpoint.since;
        drop(recovery);
        let resumed = Recovery::open(&home, &url, &frontend, true).unwrap();
        assert_eq!(resumed.checkpoint.since, previous);
        drop(resumed);
        let fresh = Recovery::open(&home, &url, &frontend, false).unwrap();
        assert!(fresh.checkpoint.enrolled_at > previous);
    }
}
