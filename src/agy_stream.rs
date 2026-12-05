use std::{ffi::OsString, sync::mpsc, time::Duration};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Home, Tool,
    acp::{self, Direction, Record},
    capture_catalog::Source,
    capture_policy::Policy,
    hooks::Frontend,
    queue,
    trace::{self, TraceEvent},
};

const STREAM: &str = "agy-stream-json";

pub fn run(home: Home, command: Vec<OsString>) -> Result<i32> {
    acp::run_observed("Antigravity stream-json", command, false, move |rx| {
        observe(home, rx)
    })
}

fn observe(home: Home, rx: mpsc::Receiver<Record>) -> Result<()> {
    trace::prepare(&home)?;
    let db = trace::writable(&home)?;
    db.busy_timeout(Duration::from_millis(750))?;
    let mut observer = Observer::new(home)?;
    let mut generation = 0;
    while let Ok(Record::Frame(frame)) = rx.recv() {
        if frame.generation != generation {
            generation = frame.generation;
            observer.turn = None;
            eprintln!("AINotify Antigravity observation skipped data. The stream continues.");
        }
        if matches!(frame.direction, Direction::ToClient)
            && let Ok(value) = serde_json::from_slice::<Value>(&frame.bytes)
        {
            observer.ingest(&db, &value, frame.at_ms)?;
        }
    }
    Ok(())
}

struct Observer {
    home: Home,
    frontend: Frontend,
    session: Option<String>,
    model: Option<String>,
    turn: Option<String>,
    last_input: Option<u64>,
    last_result: Option<u64>,
}

impl Observer {
    fn new(home: Home) -> Result<Self> {
        Ok(Self {
            home,
            frontend: Frontend::new("agy-cli".to_owned(), "Antigravity CLI".to_owned())?,
            session: None,
            model: None,
            turn: None,
            last_input: None,
            last_result: None,
        })
    }

    fn ingest(&mut self, db: &Connection, value: &Value, at: i64) -> Result<()> {
        match value["event"].as_str() {
            Some("init") => {
                let Some(session) = field(&value["conversation_id"], 512) else {
                    return Ok(());
                };
                if self.session.as_deref() != Some(&session) {
                    self.session = Some(session);
                    self.model = field(&value["init"]["model"], 128);
                    self.last_input = None;
                    self.last_result = None;
                    self.turn = None;
                    self.record(db, at, Activity::new("session.discovered", "init"))?;
                    if self.model.is_some() {
                        self.record(db, at, Activity::new("model.configured", "init"))?;
                    }
                }
            }
            Some("step_update") => self.step(db, &value["step_update"], at)?,
            Some("result") => self.result(db, &value["result"], at)?,
            _ => {}
        }
        Ok(())
    }

    fn step(&mut self, db: &Connection, payload: &Value, at: i64) -> Result<()> {
        let (Some(session), Some(index)) =
            (self.session.as_deref(), payload["step_index"].as_u64())
        else {
            return Ok(());
        };
        if payload["conversation_id"].as_str() != Some(session) {
            return Ok(());
        }
        let state = payload["state"].as_str();
        let step = payload["step_type"].as_str();
        if step == Some("user_input") && state == Some("DONE") {
            if self.last_input.is_some_and(|last| index <= last) {
                return Ok(());
            }
            let key = json!([STREAM, "turn", session, index]).to_string();
            self.turn = Some(Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()).to_string());
            self.last_input = Some(index);
            return self.record(db, at, Activity::new("turn.input", "step_update"));
        }
        if self.turn.is_none() {
            return Ok(());
        }
        let mut activity = match (step, state) {
            (Some("agent_response"), Some("ACTIVE" | "DONE")) => {
                Activity::new("model.output_observed", "step_update")
            }
            (Some("tool"), Some(state @ ("ACTIVE" | "DONE"))) => {
                let action = if state == "ACTIVE" {
                    "tool.started"
                } else if payload
                    .pointer("/tool_info/error")
                    .is_some_and(|error| !error.is_null())
                {
                    "tool.failed"
                } else {
                    "tool.completed"
                };
                let mut activity = Activity::new(action, "step_update");
                activity.tool = field(&payload["tool_name"], 128)
                    .or_else(|| field(&payload["tool_info"]["name"], 128));
                activity.call = Some(index.to_string());
                activity.status = Some(match action {
                    "tool.started" => "in_progress",
                    "tool.failed" => "failed",
                    _ => "completed",
                });
                activity
            }
            _ => return Ok(()),
        };
        activity.step = Some(index);
        self.record(db, at, activity)
    }

    fn result(&mut self, db: &Connection, payload: &Value, at: i64) -> Result<()> {
        if self
            .session
            .as_deref()
            .is_none_or(|session| payload["conversation_id"].as_str() != Some(session))
        {
            return Ok(());
        }
        if self.turn.is_none() {
            return Ok(());
        }
        let (kind, status) = match payload["status"].as_str() {
            Some("SUCCESS") => ("turn.completed", "completed"),
            Some("ERROR") => ("turn.failed", "failed"),
            Some("INVALID") => ("turn.failed", "invalid"),
            Some("CANCELED" | "INTERRUPTED") => ("turn.cancelled", "cancelled"),
            Some("WAITING") => ("turn.waiting", "waiting"),
            _ => return Ok(()),
        };
        let ordinal = payload["num_turns"].as_u64().filter(|value| *value != 0);
        if ordinal
            .zip(self.last_result)
            .is_some_and(|(next, previous)| next <= previous)
        {
            return Ok(());
        }
        let mut activity = Activity::new(kind, "result");
        activity.status = Some(status);
        self.record(db, at, activity)?;
        if kind != "turn.waiting" {
            self.turn = None;
            self.last_result = ordinal.or(self.last_result);
        }
        Ok(())
    }

    fn record(&self, db: &Connection, at: i64, activity: Activity) -> Result<()> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        if !Policy::load(&self.home)?
            .decision(self.frontend.id(), Source::AgyStream, activity.kind)
            .capture
        {
            return Ok(());
        }
        let key = json!([STREAM, session, self.turn, activity.kind, activity.step]).to_string();
        trace::insert(
            db,
            &TraceEvent {
                schema_version: 1,
                id: Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()),
                tool: Tool::AgyCli.key().to_owned(),
                frontend: Some(self.frontend.clone()),
                kind: activity.kind.to_owned(),
                native_event: activity.native.to_owned(),
                source: Some(STREAM.to_owned()),
                frontend_basis: Some("explicit_binding".to_owned()),
                observed_at_ms: at,
                collected_at_ms: Some(queue::now()),
                session_id: session.clone(),
                turn_id: self.turn.clone(),
                model: self.model.clone(),
                tool_name: activity.tool,
                call_id: activity.call,
                agent_id: None,
                agent_type: None,
                status: activity.status.map(str::to_owned),
                model_metric: None,
            },
        )?;
        Ok(())
    }
}

fn field(value: &Value, limit: usize) -> Option<String> {
    trace::field(value.as_str().map(str::to_owned), limit)
}

struct Activity {
    kind: &'static str,
    native: &'static str,
    step: Option<u64>,
    tool: Option<String>,
    call: Option<String>,
    status: Option<&'static str>,
}

impl Activity {
    fn new(kind: &'static str, native: &'static str) -> Self {
        Self {
            kind,
            native,
            step: None,
            tool: None,
            call: None,
            status: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_confirmed_headless_results_from_tools_and_incomplete_turns() {
        let temporary = tempfile::tempdir().unwrap();
        let home = Home(temporary.path().to_owned());
        trace::prepare(&home).unwrap();
        let db = trace::writable(&home).unwrap();
        let mut observer = Observer::new(home.clone()).unwrap();
        let mut at = 0;
        let mut ingest = |message: Value| {
            at += 1;
            observer.ingest(&db, &message, at).unwrap();
        };
        let result = |session: &str, status: &str| json!({"event":"result","result":{"conversation_id":session,"status":status,"response":"private response"}});
        let input = |index: u32| {
            json!({"event":"step_update","step_update":{"conversation_id":"session","step_type":"user_input",
                "step_index":index,"state":"DONE","text_delta":"private prompt"}})
        };
        ingest(
            json!({"event":"init","conversation_id":"session","init":{"model":"fixture-model","cwd":"private cwd"}}),
        );
        ingest(result("session", "SUCCESS"));
        ingest(input(1));
        for state in ["ACTIVE", "DONE"] {
            ingest(
                json!({"event":"step_update","step_update":{"conversation_id":"session","step_type":"tool",
                "step_index":2,"state":state,"tool_name":"read_file","tool_info":{"error":{"message":"private error"},
                "parameters":{"path":"private path"}}}}),
            );
        }
        ingest(result("unrelated", "SUCCESS"));
        ingest(result("session", "SUCCESS"));
        ingest(result("session", "SUCCESS"));
        ingest(input(1));
        ingest(input(4));
        ingest(result("session", "ERROR"));
        ingest(input(5));
        ingest(result("session", "CANCELED"));
        ingest(input(6));
        assert!(observer.turn.is_some());
        let rows = trace::recent(&home, None, 100).unwrap();
        for kind in [
            "turn.completed",
            "turn.failed",
            "turn.cancelled",
            "tool.started",
            "tool.failed",
        ] {
            assert_eq!(rows.iter().filter(|row| row.kind == kind).count(), 1);
        }
        assert!(
            rows.iter()
                .all(|row| row.session_id == "session" && row.source.as_deref() == Some(STREAM))
        );
        assert!(!serde_json::to_string(&rows).unwrap().contains("private"));
        let outbox: u32 = db
            .query_row("SELECT count(*) FROM confirmed_turn_outbox", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(outbox, 0);
    }
}
