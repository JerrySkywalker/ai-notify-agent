mod recover;

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use url::{Host, Url};
use uuid::Uuid;

use crate::{
    Home, Tool,
    capture_catalog::{Key, Source},
    capture_policy::Policy,
    hooks::Frontend,
    opencode, queue,
    trace::{self, TraceEvent},
    trace_details::{self, Content, Entry, Preview},
    trace_metrics::{MetricScope, ModelMetric},
};

const MAX_FRAME: usize = 256 * 1024;
const MAX_ACTIVE_SESSIONS: usize = 512;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Api {
    V1,
    V2,
}

impl Api {
    fn path(self) -> &'static str {
        match self {
            Self::V1 => "/event",
            Self::V2 => "/api/event",
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::V1 => "opencode-sse-v1",
            Self::V2 => "opencode-sse-v2",
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Client {
    Cli,
    Desktop,
}

impl Client {
    fn frontend(self) -> Result<Frontend> {
        let (id, label) = match self {
            Self::Cli => ("opencode-cli", "OpenCode CLI"),
            Self::Desktop => ("opencode-desktop", "OpenCode Desktop"),
        };
        Frontend::new(id.to_owned(), label.to_owned())
    }
}

fn stream_url(endpoint: &str, api: Api) -> Result<Url> {
    let base = Url::parse(endpoint).context("invalid OpenCode endpoint")?;
    let loopback = match base.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    ensure!(
        loopback
            && base.scheme() == "http"
            && base.port().is_some()
            && base.path() == "/"
            && base.query().is_none()
            && base.fragment().is_none()
            && base.username().is_empty()
            && base.password().is_none(),
        "use an HTTP loopback IP origin with an explicit port and no credentials"
    );
    Ok(base.join(api.path())?)
}

struct Observation<'a> {
    kind: &'static str,
    session: &'a str,
    turn: Option<&'a str>,
    identity: &'a str,
    time: Option<i64>,
    model: Option<&'a str>,
    tool: Option<&'a str>,
    call: Option<&'a str>,
    distinct: bool,
    source: Option<&'static str>,
    detail: Option<Content<'a>>,
    model_metric: Option<ModelMetric>,
}

impl<'a> Observation<'a> {
    fn new(kind: &'static str, session: &'a str, identity: &'a str) -> Self {
        Self {
            kind,
            session,
            turn: None,
            identity,
            time: None,
            model: None,
            tool: None,
            call: None,
            distinct: false,
            source: None,
            detail: None,
            model_metric: None,
        }
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

fn v1<'a>(native: &str, props: &'a Value) -> Option<Observation<'a>> {
    let session = props.get("sessionID")?.as_str()?;
    match native {
        "session.created" => {
            let mut item = Observation::new("session.started", session, session);
            item.time = props.pointer("/info/time/created").and_then(Value::as_i64);
            Some(item)
        }
        "session.error" => {
            props.get("error").filter(|error| !error.is_null())?;
            let mut item = Observation::new("session.error_observed", session, session);
            item.distinct = true;
            Some(item)
        }
        "message.updated" => {
            let info = props.get("info")?;
            let id = info.get("id")?.as_str()?;
            let role = info.get("role")?.as_str()?;
            let created = info.pointer("/time/created").and_then(Value::as_i64);
            let completed = info.pointer("/time/completed").and_then(Value::as_i64);
            let (kind, time) = match (role, completed) {
                ("user", _) => ("turn.input_observed", created),
                ("assistant", Some(time))
                    if info.get("error").is_some_and(|error| !error.is_null()) =>
                {
                    let kind = if info.pointer("/error/name").and_then(Value::as_str)
                        == Some("MessageAbortedError")
                    {
                        "turn.cancelled"
                    } else {
                        "turn.failed"
                    };
                    (kind, Some(time))
                }
                ("assistant", Some(time))
                    if info.get("finish").and_then(Value::as_str) == Some("stop") =>
                {
                    ("turn.completed", Some(time))
                }
                ("assistant", None) => ("model.configured", created),
                _ => return None,
            };
            let mut item = Observation::new(kind, session, id);
            item.turn = Some(id);
            item.time = time;
            item.model = info.get("modelID").and_then(Value::as_str);
            Some(item)
        }
        "message.part.updated" => {
            let part = props.get("part")?;
            if part["type"] == "step-finish" {
                let usage = ModelMetric::opencode_step(&part["tokens"])?;
                let mut item =
                    Observation::new("model.usage_reported", session, part["id"].as_str()?);
                item.turn = Some(part["messageID"].as_str()?);
                item.time = props.get("time").and_then(Value::as_i64);
                item.model_metric = Some(usage);
                return Some(item);
            }
            if part.get("type")?.as_str()? != "tool" {
                return None;
            }
            let kind = match part.pointer("/state/status")?.as_str()? {
                "running" => "tool.started",
                "completed" => "tool.completed",
                "error" => "tool.failed",
                _ => return None,
            };
            let id = part.get("id")?.as_str()?;
            let mut item = Observation::new(kind, session, id);
            item.turn = part.get("messageID").and_then(Value::as_str);
            item.tool = part.get("tool").and_then(Value::as_str);
            item.call = part.get("callID").and_then(Value::as_str);
            item.time = props.get("time").and_then(Value::as_i64);
            item.detail = Some(Content::Json(match kind {
                "tool.started" => &part["state"]["input"],
                "tool.completed" => &part["state"]["output"],
                _ => &part["state"]["error"],
            }));
            Some(item)
        }
        _ => None,
    }
}

#[derive(Default)]
struct Execution {
    final_message: Option<String>,
    step: Option<ModelStep>,
}

struct ModelStep {
    message: String,
    started_at: i64,
}

fn v2(
    home: &Home,
    db: &mut Connection,
    frontend: &Frontend,
    active: &mut HashMap<String, Execution>,
    native: &str,
    event: &Value,
) -> Result<()> {
    let data = &event["data"];
    let Some((session, id)) = data["sessionID"].as_str().zip(event["id"].as_str()) else {
        return Ok(());
    };
    if session.len() > 512 || id.len() > 512 {
        return Ok(());
    }
    let message = data["assistantMessageID"]
        .as_str()
        .filter(|id| id.len() <= 512);
    let mut model_metric = None;
    let kind = match native {
        "session.created" => "session.started",
        "session.inbox.enqueued" if data["item"]["type"].as_str() == Some("user") => {
            "turn.input_observed"
        }
        "session.execution.started" => {
            if active.len() >= MAX_ACTIVE_SESSIONS {
                active.clear();
            }
            active.insert(session.to_owned(), Execution::default());
            "turn.started"
        }
        "session.step.started" => {
            if let Some(execution) = active.get_mut(session) {
                execution.final_message = None;
                execution.step = message
                    .zip(data["started"].as_i64().filter(|at| *at > 0))
                    .map(|(message, started_at)| ModelStep {
                        message: message.into(),
                        started_at,
                    });
            }
            "model.configured"
        }
        "session.step.first-token" => {
            let Some(execution) = active.get_mut(session) else {
                return Ok(());
            };
            let Some(step) = execution
                .step
                .as_ref()
                .filter(|step| message == Some(step.message.as_str()))
            else {
                return Ok(());
            };
            let Some(elapsed_ms) = event["created"]
                .as_i64()
                .and_then(|at| at.checked_sub(step.started_at))
                .and_then(|elapsed| u64::try_from(elapsed).ok())
            else {
                return Ok(());
            };
            execution.step = None;
            model_metric = Some(ModelMetric::FirstToken {
                scope: MetricScope::ModelStep,
                elapsed_ms,
            });
            "model.first_token_observed"
        }
        "session.tool.input.started" => "tool.call_observed",
        "session.tool.called" => "tool.started",
        "session.tool.failed" => "tool.failed",
        "session.tool.success" => "tool.completed",
        "session.text.ended" => "model.output_observed",
        "session.step.ended" => {
            if let Some(execution) = active.get_mut(session) {
                execution.step = None;
                execution.final_message = message
                    .filter(|_| data["finish"] == "stop")
                    .map(str::to_owned);
            }
            let Some(usage) = ModelMetric::opencode_step(&data["tokens"]) else {
                return Ok(());
            };
            model_metric = Some(usage);
            "model.usage_reported"
        }
        "session.execution.succeeded" => {
            let finished = active
                .remove(session)
                .and_then(|execution| execution.final_message);
            let Some(finished) = finished.as_deref() else {
                return Ok(());
            };
            let mut item = Observation::new("turn.completed", session, id);
            item.turn = Some(finished);
            item.time = event["created"].as_i64();
            return record(home, db, Api::V2, frontend, native, item);
        }
        "session.execution.failed" | "session.execution.interrupted" => {
            active.remove(session);
            if native == "session.execution.failed" {
                "turn.failed"
            } else {
                "turn.cancelled"
            }
        }
        _ => return Ok(()),
    };
    let mut item = Observation::new(kind, session, id);
    item.turn = message.or_else(|| data["inboxID"].as_str());
    item.time = event["created"].as_i64();
    item.model = data.pointer("/model/id").and_then(Value::as_str);
    item.model_metric = model_metric;
    if native.starts_with("session.tool.") {
        item.call = data["id"].as_str();
        item.tool = data["name"].as_str();
    }
    item.detail = match native {
        "session.inbox.enqueued" => Some(Content::Json(&data["item"]["payload"]["text"])),
        "session.tool.called" => Some(Content::Json(&data["input"])),
        "session.tool.failed" => Some(Content::Json(&data["error"]["message"])),
        "session.tool.success" => Some(Content::TextBlocks(&data["content"])),
        "session.text.ended" => Some(Content::Json(&data["text"])),
        _ => None,
    };
    record(home, db, Api::V2, frontend, native, item)
}

fn stable_event_id(api: Api, session: &str, identity: &str, action: &str) -> Uuid {
    let key = json!([api.source(), session, identity, action]).to_string();
    Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())
}

fn attach_v1_input(home: &Home, db: &Connection, frontend: &Frontend, props: &Value) -> Result<()> {
    let part = &props["part"];
    if part["type"] != "text" || part["synthetic"] == true || part["ignored"] == true {
        return Ok(());
    }
    let Some((session, message)) = props["sessionID"].as_str().zip(part["messageID"].as_str())
    else {
        return Ok(());
    };
    if part["sessionID"] != session || session.len() > 512 || message.len() > 512 {
        return Ok(());
    }
    let action = "turn.input_observed";
    let key = Key {
        client: frontend.id().into(),
        source: Source::OpencodeStream,
        action: action.into(),
    };
    let Some(since) = Policy::load(home)?.details_since(&key) else {
        return Ok(());
    };
    let id = stable_event_id(Api::V1, session, message, action);
    // A text part carries no role. Attach it only to an already recorded user message.
    let at: Option<i64> = db
        .query_row(
            "SELECT seen_at FROM events WHERE id = ?1 AND client_id = ?2",
            params![id.to_string(), frontend.id()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(observed_at) = at.filter(|at| *at > since)
        && let Some(preview) = part["text"].as_str().and_then(Preview::from_text)
    {
        save_detail(
            home,
            Entry {
                id,
                key,
                observed_at,
                preview,
            },
        );
    }
    Ok(())
}

fn save_detail(home: &Home, entry: Entry) {
    if trace_details::write(home, &[entry]).is_err() {
        eprintln!("AINotify trace: local OpenCode event detail could not be saved");
    }
}

fn record(
    home: &Home,
    db: &mut Connection,
    api: Api,
    frontend: &Frontend,
    native: &str,
    item: Observation<'_>,
) -> Result<()> {
    let policy = Policy::load(home)?;
    let decision = policy.decision(frontend.id(), Source::OpencodeStream, item.kind);
    if !decision.capture {
        return Ok(());
    }
    let Some(session_id) = trace::field(Some(item.session.to_owned()), 512) else {
        return Ok(());
    };
    let turn_id = trace::field(item.turn.map(str::to_owned), 512);
    let complete = item.kind == "turn.completed";
    let id = if complete {
        let Some(turn) = turn_id.as_deref() else {
            return Ok(());
        };
        opencode::completion_id(&session_id, turn)
    } else if item.distinct {
        Uuid::new_v4()
    } else {
        stable_event_id(api, &session_id, item.identity, item.kind)
    };
    let now = queue::now();
    let event = TraceEvent {
        schema_version: 1,
        id,
        tool: Tool::OpenCode.key().to_owned(),
        frontend: Some(frontend.clone()),
        kind: item.kind.to_owned(),
        native_event: native.to_owned(),
        source: Some(item.source.unwrap_or_else(|| api.source()).to_owned()),
        frontend_basis: Some("explicit_binding".to_owned()),
        observed_at_ms: item.time.filter(|time| *time > 0).unwrap_or(now),
        collected_at_ms: Some(now),
        session_id,
        turn_id,
        model: trace::field(item.model.map(str::to_owned), 128),
        tool_name: trace::field(item.tool.map(str::to_owned), 128),
        call_id: trace::field(item.call.map(str::to_owned), 512),
        agent_id: None,
        agent_type: None,
        status: match item.kind {
            "turn.completed" | "tool.completed" => Some("completed".to_owned()),
            "turn.failed" | "tool.failed" => Some("failed".to_owned()),
            "turn.cancelled" => Some("cancelled".to_owned()),
            _ => None,
        },
        model_metric: item.model_metric,
    };
    if complete {
        return opencode::confirm(db, &event, policy.delivery(frontend.id(), decision), None);
    }
    if trace::insert(db, &event)?
        && decision.details
        && let Some(preview) = item.detail.and_then(Content::preview)
    {
        save_detail(
            home,
            Entry {
                id: event.id,
                key: Key {
                    client: frontend.id().into(),
                    source: Source::OpencodeStream,
                    action: item.kind.into(),
                },
                observed_at: event.observed_at_ms,
                preview,
            },
        );
    }
    Ok(())
}

fn frames(reader: impl Read, mut on_event: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut frame = Vec::new();
    let mut oversized = false;
    let mut discard_line = false;
    loop {
        line.clear();
        let read = (&mut reader)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if !line.ends_with(b"\n") {
            oversized = true;
            discard_line = true;
            continue;
        }
        if discard_line {
            discard_line = false;
            continue;
        }
        let line = line.strip_suffix(b"\n").unwrap();
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            if !frame.is_empty() && !oversized {
                on_event(&frame)?;
            }
            oversized = false;
            frame.clear();
        } else if let Some(data) = line.strip_prefix(b"data:") {
            if frame.len() + data.len() >= MAX_FRAME {
                oversized = true;
            }
            if !oversized {
                frame.extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
                frame.push(b'\n');
            }
        }
    }
}

pub fn watch(
    home: &Home,
    api: Api,
    client: Client,
    endpoint: &str,
    username: &str,
    password: Option<&str>,
    resume: bool,
) -> Result<()> {
    let url = stream_url(endpoint, api)?;
    ensure!(
        !username.is_empty() && !username.contains(':') && !username.chars().any(char::is_control),
        "invalid OpenCode Basic username"
    );
    let authorization = password
        .filter(|secret| !secret.is_empty())
        .map(|secret| format!("Basic {}", STANDARD.encode(format!("{username}:{secret}"))));
    trace::prepare(home)?;
    let mut db = trace::writable(home)?;
    db.busy_timeout(Duration::from_secs(2))?;
    let frontend = client.frontend()?;
    ensure!(
        !resume || matches!(api, Api::V2),
        "OpenCode recovery resume requires v2"
    );
    let mut recovery = match api {
        Api::V2 => Some(recover::Recovery::open(home, &url, &frontend, resume)?),
        Api::V1 => None,
    };
    let http: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(4)))
        .timeout_recv_response(Some(Duration::from_secs(6)))
        .http_status_as_error(false)
        .build()
        .into();
    let mut recovery_pending = recovery.is_some();
    loop {
        let mut request = http.get(url.as_str()).header("Accept", "text/event-stream");
        if let Some(value) = &authorization {
            request = request.header("Authorization", value);
        }
        match request.call() {
            Ok(response)
                if response.status().is_server_error()
                    || matches!(response.status().as_u16(), 408 | 429) =>
            {
                eprintln!(
                    "OpenCode event stream temporarily unavailable (HTTP {})",
                    response.status()
                );
            }
            Ok(mut response) => {
                ensure!(
                    response.status() == 200
                        && response.headers().get("content-type").and_then(|value| value.to_str().ok())
                            .is_some_and(|mime| mime.split(';').next() == Some("text/event-stream")),
                    "OpenCode did not accept the event subscription (HTTP {})",
                    response.status()
                );
                if let Some(recovery) = &mut recovery {
                    recovery_pending =
                        !recovery.refresh(home, &mut db, &frontend, authorization.as_deref());
                }
                eprintln!("OpenCode event stream connected");
                let mut active: HashMap<String, Execution> = HashMap::new();
                let read = frames(response.body_mut().as_reader(), |data| {
                    let Ok(event) = serde_json::from_slice::<Value>(data) else {
                        return Ok(());
                    };
                    let Some(native) = text(&event, "type") else {
                        return Ok(());
                    };
                    match api {
                        Api::V1 => {
                            if let Some(item) = v1(&native, &event["properties"]) {
                                record(home, &mut db, api, &frontend, &native, item)?;
                            } else if native == "message.part.updated" {
                                attach_v1_input(home, &db, &frontend, &event["properties"])?;
                            }
                        }
                        Api::V2 => {
                            let recovery_target = (native == "session.execution.succeeded")
                                .then(|| {
                                    let session = event.pointer("/data/sessionID")?.as_str()?;
                                    let at = event["created"].as_i64()?;
                                    active
                                        .get(session)
                                        .is_none_or(|turn| turn.final_message.is_none())
                                        .then_some((session, at))
                                })
                                .flatten();
                            v2(home, &mut db, &frontend, &mut active, &native, &event)?;
                            if let Some(recovery) = &mut recovery {
                                if let Some((session, at)) = recovery_target
                                    && !recovery.after_live_success(
                                        home,
                                        &mut db,
                                        &frontend,
                                        authorization.as_deref(),
                                        session,
                                        at,
                                    )
                                {
                                    recovery_pending = true;
                                }
                                if recovery_pending && recovery.retry_due() {
                                    recovery_pending = !recovery.refresh(
                                        home,
                                        &mut db,
                                        &frontend,
                                        authorization.as_deref(),
                                    );
                                }
                                if !recovery_pending && let Some(at) = event["created"].as_i64() {
                                    recovery.observe(at);
                                }
                            }
                        }
                    }
                    Ok(())
                });
                if let Err(error) = read
                    && !error.is::<std::io::Error>()
                {
                    return Err(error);
                }
            }
            Err(_) => eprintln!("OpenCode event stream unavailable"),
        }
        if let Some(recovery) = &mut recovery {
            recovery.flush()?;
            eprintln!("OpenCode event stream reconnecting; terminal recovery will retry");
        } else {
            eprintln!("OpenCode event stream reconnecting; events during the gap may be missing");
        }
        thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_explicit_loopback_origins() {
        for endpoint in [
            "http://localhost:3400",
            "http://192.0.2.1:3400",
            "http://127.0.0.1:3400/api",
            "http://127.0.0.1:3400/?secret=fixture",
            "http://opencode:fixture@127.0.0.1:3400",
        ] {
            assert!(stream_url(endpoint, Api::V1).is_err());
        }
        assert_eq!(
            stream_url("http://127.0.0.1:3400", Api::V1).unwrap().path(),
            "/event"
        );
        assert_eq!(
            stream_url("http://[::1]:3400", Api::V2).unwrap().path(),
            "/api/event"
        );
    }

    #[test]
    fn drops_oversized_and_incomplete_sse_frames() {
        let mut wire = b"data: ".to_vec();
        wire.extend(std::iter::repeat_n(b'x', MAX_FRAME - 5));
        wire.extend(
            b"\ndata: old tail\n\n: heartbeat\r\ndata: {\r\ndata: }\r\n\r\ndata: incomplete\n",
        );
        let mut received = Vec::new();
        frames(&wire[..], |data| {
            received.push(data.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(received, [b"{\n}\n".to_vec()]);
    }

    #[test]
    fn v2_requires_a_stop_step_inside_the_observed_execution() {
        let directory = tempfile::tempdir().unwrap();
        let home = Home(directory.path().to_owned());
        trace::prepare(&home).unwrap();
        let mut db = trace::writable(&home).unwrap();
        let frontend = Client::Desktop.frontend().unwrap();
        let mut active = HashMap::new();
        let mut ingest = |native: &str, id: &str, finish: &str| {
            v2(&home, &mut db, &frontend, &mut active, native, &json!({
                "id": id, "created": 1,
                "data": { "sessionID": "session", "assistantMessageID": "message", "finish": finish },
            })).unwrap();
        };
        ingest("session.step.ended", "no-start", "stop");
        ingest("session.execution.succeeded", "no-start-success", "");
        ingest("session.execution.started", "start-1", "");
        ingest("session.step.ended", "stop-1", "stop");
        ingest("session.execution.interrupted", "interrupt", "");
        ingest("session.execution.succeeded", "after-interrupt", "");
        ingest("session.execution.started", "start-2", "");
        ingest("session.step.ended", "stop-2", "stop");
        ingest("session.step.started", "next-step", "");
        ingest("session.step.ended", "tool-2", "tool-calls");
        ingest("session.execution.succeeded", "after-tool", "");
        ingest("session.tool.success", "tool-ok", "");
        ingest("session.execution.started", "start-3", "");
        ingest("session.step.ended", "stop-3", "stop");
        ingest("session.execution.succeeded", "success-3", "");
        ingest("session.execution.succeeded", "duplicate-3", "");
        let rows = trace::recent(&home, None, 100).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|item| item.kind == "turn.completed")
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|item| item.kind == "turn.cancelled")
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|item| item.kind == "tool.completed")
                .count(),
            1
        );
        let outbox: u32 = db
            .query_row("SELECT count(*) FROM confirmed_turn_outbox", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(outbox, 1);
    }

    #[test]
    fn time_to_first_token_needs_a_matching_live_step() {
        let directory = tempfile::tempdir().unwrap();
        let home = Home(directory.path().to_owned());
        trace::prepare(&home).unwrap();
        let mut db = trace::writable(&home).unwrap();
        let frontend = Client::Desktop.frontend().unwrap();
        let mut active = HashMap::new();
        let mut ingest = |native: &str,
                          id: &str,
                          message: &str,
                          created: i64,
                          started: Option<i64>| {
            v2(&home, &mut db, &frontend, &mut active, native, &json!({
                "id": id, "created": created,
                "data": { "sessionID": "shared", "assistantMessageID": message, "started": started },
            })).unwrap();
        };
        ingest("session.step.first-token", "missing-start", "one", 36, None);
        ingest("session.execution.started", "execution", "", 40, None);
        ingest("session.step.started", "step", "one", 42, Some(41));
        ingest("session.step.first-token", "wrong-message", "two", 49, None);
        ingest("session.step.first-token", "wrong-order", "one", 39, None);
        ingest("session.step.first-token", "matched", "one", 55, None);
        ingest(
            "session.step.first-token",
            "same-step-repeated",
            "one",
            60,
            None,
        );
        ingest("session.step.started", "step-no-time", "two", 70, None);
        ingest(
            "session.step.first-token",
            "no-reported-start",
            "two",
            74,
            None,
        );
        let rows = trace::recent(&home, None, 50).unwrap();
        let metrics = rows
            .iter()
            .filter_map(|event| event.model_metric.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(
            metrics,
            [&ModelMetric::FirstToken {
                scope: MetricScope::ModelStep,
                elapsed_ms: 14
            }]
        );
    }

    #[test]
    fn v1_distinguishes_tool_steps_and_cancelled_messages_from_a_completion() {
        let mut props = json!({
            "sessionID": "s",
            "info": {"id":"m","role":"assistant","time":{"created":1},"finish":"stop"}
        });
        assert_eq!(
            v1("message.updated", &props).unwrap().kind,
            "model.configured"
        );
        props["info"]["time"]["completed"] = json!(2);
        assert_eq!(
            v1("message.updated", &props).unwrap().kind,
            "turn.completed"
        );
        props["info"]["finish"] = json!("tool-calls");
        assert!(v1("message.updated", &props).is_none());
        props["info"]["error"] = json!({"name":"MessageAbortedError"});
        assert_eq!(
            v1("message.updated", &props).unwrap().kind,
            "turn.cancelled"
        );
        let tool =
            json!({"sessionID":"s","part":{"type":"tool","id":"p","state":{"status":"error"}}});
        assert_eq!(
            v1("message.part.updated", &tool).unwrap().kind,
            "tool.failed"
        );
    }
}
