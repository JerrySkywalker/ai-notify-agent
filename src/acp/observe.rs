use std::collections::HashMap;

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Number, Value, json};
use uuid::Uuid;

use super::Direction;
use crate::{
    Home, Tool,
    capture_catalog::{Key, Source},
    capture_policy::Policy,
    hooks::Frontend,
    opencode, queue,
    trace::{self, TraceEvent},
    trace_details::{self, Content, Entry, Preview},
    trace_metrics::ModelMetric,
};

const SOURCE: &str = "acp-v1";
const MAX_TRACKED: usize = 128;

#[derive(Eq, Hash, PartialEq)]
enum RpcId {
    Text(String),
    Number(Number),
}

impl RpcId {
    fn of(message: &Value) -> Option<Self> {
        let id = message.get("id")?;
        if let Value::Number(number) = id {
            return Some(Self::Number(number.clone()));
        }
        field(id, 128).map(Self::Text)
    }
}

enum Pending {
    Initialize,
    Open {
        native: &'static str,
        session: Option<String>,
    },
    Prompt(String),
    Close(String),
}

struct Permission {
    session: String,
    turn: String,
    call: Option<String>,
    choices: HashMap<String, &'static str>,
}

#[derive(Default)]
struct Session {
    model: Option<String>,
    running: Option<Turn>,
}

struct Turn {
    id: String,
    final_message: Option<String>,
    output_seen: bool,
    output: Option<OutputPreview>,
}

struct OutputPreview {
    id: Uuid,
    observed_at: i64,
    preview: Preview,
}

struct Activity<'a> {
    kind: &'static str,
    native: &'static str,
    turn: Option<&'a str>,
    status: Option<&'a str>,
    model: Option<&'a str>,
    tool: Option<String>,
    call: Option<String>,
    subagent: Option<String>,
    identity: Option<String>,
    local_turn: Option<&'a str>,
    detail: Option<Content<'a>>,
    model_metric: Option<ModelMetric>,
}

impl<'a> Activity<'a> {
    fn new(kind: &'static str, native: &'static str) -> Self {
        Self {
            kind,
            native,
            turn: None,
            status: None,
            model: None,
            tool: None,
            call: None,
            subagent: None,
            identity: None,
            local_turn: None,
            detail: None,
            model_metric: None,
        }
    }
}

pub(super) struct Observer {
    home: Home,
    frontend: Frontend,
    tool: Tool,
    state: State,
}

#[derive(Default)]
struct State {
    negotiated: bool,
    requests: HashMap<RpcId, Pending>,
    permissions: HashMap<RpcId, Permission>,
    sessions: HashMap<String, Session>,
}

impl Observer {
    pub(super) fn new(home: Home, frontend: Frontend, tool: Tool) -> Self {
        Self {
            home,
            frontend,
            tool,
            state: State::default(),
        }
    }

    pub(super) fn gap(&mut self) {
        self.state.requests.clear();
        self.state.permissions.clear();
        for session in self.state.sessions.values_mut() {
            session.running = None;
        }
    }

    pub(super) fn ingest(
        &mut self,
        db: &mut Connection,
        direction: Direction,
        message: &Value,
        at: i64,
    ) -> Result<()> {
        if message["jsonrpc"] != "2.0" {
            return Ok(());
        }
        let sink = Sink {
            home: &self.home,
            db,
            frontend: &self.frontend,
            tool: self.tool,
            at,
        };
        let id = RpcId::of(message);
        let method = message["method"].as_str();
        match (direction, method, id) {
            (Direction::ToAgent, Some(method), id) => {
                self.state.request(sink, method, id, &message["params"])
            }
            (Direction::ToClient, None, Some(id)) => self.state.response(sink, id, message),
            (Direction::ToClient, Some("session/update"), None) => {
                self.state.update(sink, &message["params"])
            }
            (Direction::ToClient, Some("session/request_permission"), Some(id)) => {
                self.state.permission(sink, id, &message["params"])
            }
            (Direction::ToAgent, None, Some(id)) => self.state.permission_result(sink, id, message),
            _ => Ok(()),
        }
    }
}

impl State {
    fn request(
        &mut self,
        mut sink: Sink<'_>,
        method: &str,
        id: Option<RpcId>,
        params: &Value,
    ) -> Result<()> {
        if method == "initialize" {
            if let Some(id) = id {
                *self = Self::default();
                self.requests.insert(id, Pending::Initialize);
            }
            return Ok(());
        }
        if !self.negotiated {
            return Ok(());
        }
        let session = field(&params["sessionId"], 512);
        if method == "session/cancel" && id.is_none() {
            if let Some((session, turn)) = session.as_deref().and_then(|key| {
                self.sessions
                    .get(key)?
                    .running
                    .as_ref()
                    .map(|turn| (key, turn))
            }) {
                let mut activity = Activity::new("turn.cancel_requested", "session/cancel");
                activity.turn = Some(&turn.id);
                sink.record(session, activity)?;
            }
            return Ok(());
        }
        let Some(id) = id else { return Ok(()) };
        if self.requests.len() >= MAX_TRACKED || self.requests.contains_key(&id) {
            return Ok(());
        }
        let pending = match method {
            "session/new" => Pending::Open {
                native: "session/new",
                session: None,
            },
            "session/load" => Pending::Open {
                native: "session/load",
                session,
            },
            "session/resume" => Pending::Open {
                native: "session/resume",
                session,
            },
            "session/fork" => Pending::Open {
                native: "session/fork",
                session: None,
            },
            "session/close" => {
                let Some(session) = session else {
                    return Ok(());
                };
                Pending::Close(session)
            }
            "session/prompt" => {
                let Some(session) = session else {
                    return Ok(());
                };
                let Some(state) = self.sessions.get_mut(&session) else {
                    return Ok(());
                };
                if state.running.is_some() {
                    return Ok(());
                }
                let turn = Turn {
                    id: Uuid::new_v4().to_string(),
                    final_message: None,
                    output_seen: false,
                    output: None,
                };
                let mut activity = Activity::new("turn.input", "session/prompt");
                activity.turn = Some(&turn.id);
                activity.model = state.model.as_deref();
                activity.detail = Some(Content::TextBlocks(&params["prompt"]));
                sink.record(&session, activity)?;
                state.running = Some(turn);
                Pending::Prompt(session)
            }
            _ => return Ok(()),
        };
        self.requests.insert(id, pending);
        Ok(())
    }

    fn response(&mut self, mut sink: Sink<'_>, id: RpcId, message: &Value) -> Result<()> {
        if message.get("result").is_none() && message.get("error").is_none() {
            return Ok(());
        }
        let Some(pending) = self.requests.remove(&id) else {
            return Ok(());
        };
        let result = &message["result"];
        let error = &message["error"];
        match pending {
            Pending::Initialize => {
                self.negotiated = error.is_null()
                    && result["protocolVersion"] == 1
                    && (!matches!(sink.tool, Tool::OpenCode)
                        || result.pointer("/agentInfo/name").and_then(Value::as_str)
                            == Some("OpenCode"));
            }
            Pending::Open { native, session } if error.is_null() && result.is_object() => {
                let Some(session) = field(&result["sessionId"], 512).or(session) else {
                    return Ok(());
                };
                if self.sessions.len() >= MAX_TRACKED && !self.sessions.contains_key(&session) {
                    return Ok(());
                }
                let state = self.sessions.entry(session.clone()).or_default();
                state.model = model(result).or_else(|| state.model.take());
                let kind = if matches!(native, "session/new" | "session/fork") {
                    "session.started"
                } else {
                    "session.resumed"
                };
                sink.record(&session, Activity::new(kind, native))?;
                if let Some(model) = &state.model {
                    let mut activity = Activity::new("model.configured", native);
                    activity.model = Some(model);
                    sink.record(&session, activity)?;
                }
            }
            Pending::Close(session) if error.is_null() && message.get("result").is_some() => {
                self.sessions.remove(&session);
            }
            Pending::Prompt(session) => {
                let Some(state) = self.sessions.get_mut(&session) else {
                    return Ok(());
                };
                let Some(turn) = state.running.take() else {
                    return Ok(());
                };
                self.permissions
                    .retain(|_, permission| permission.turn != turn.id);
                if let Some(output) = turn.output.filter(|output| output.preview.has_text()) {
                    sink.save_detail(
                        output.id,
                        output.observed_at,
                        "model.output_observed",
                        output.preview,
                    );
                }
                let (kind, status) = match result["stopReason"].as_str() {
                    _ if !error.is_null() => ("turn.failed", "failed"),
                    Some("end_turn") => ("turn.completed", "completed"),
                    Some("cancelled") => ("turn.cancelled", "cancelled"),
                    Some("refusal") => ("turn.refused", "refusal"),
                    Some(reason @ ("max_tokens" | "max_turn_requests")) => ("turn.limited", reason),
                    _ => return Ok(()),
                };
                let mut activity = Activity::new(kind, "session/prompt");
                activity.status = Some(status);
                activity.model = state.model.as_deref();
                activity.turn = Some(&turn.id);
                if kind == "turn.completed"
                    && matches!(sink.tool, Tool::OpenCode)
                    && opencode_id(&session, "ses_")
                    && let Some(message) = turn.final_message.as_deref()
                {
                    activity.local_turn = Some(&turn.id);
                    activity.turn = Some(message);
                    activity.identity = Some(message.to_owned());
                }
                sink.record(&session, activity)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self, mut sink: Sink<'_>, params: &Value) -> Result<()> {
        let Some(session) = field(&params["sessionId"], 512) else {
            return Ok(());
        };
        let Some(state) = self.sessions.get_mut(&session) else {
            return Ok(());
        };
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str();
        if kind == Some("usage_update") {
            if let Some((used_tokens, capacity_tokens)) =
                update["used"].as_u64().zip(update["size"].as_u64())
                && capacity_tokens > 0
            {
                let mut activity =
                    Activity::new("model.context_reported", "session/update · usage_update");
                activity.turn = state.running.as_ref().map(|turn| turn.id.as_str());
                activity.model = state.model.as_deref();
                activity.model_metric = Some(ModelMetric::ContextWindow {
                    used_tokens,
                    capacity_tokens,
                });
                sink.record(&session, activity)?;
            }
            return Ok(());
        }
        if kind == Some("config_option_update") {
            if let Some(model) = model(update) {
                let mut activity =
                    Activity::new("model.configured", "session/update · config_option_update");
                activity.model = Some(&model);
                activity.turn = state.running.as_ref().map(|turn| turn.id.as_str());
                sink.record(&session, activity)?;
                state.model = Some(model);
            }
            return Ok(());
        }
        let Some(turn) = state.running.as_mut() else {
            return Ok(());
        };
        let child = if matches!(sink.tool, Tool::OpenCode) {
            update.pointer("/_meta/opencode~1child-session")
        } else {
            None
        };
        let mut activity = match kind {
            Some("agent_message_chunk") if child.is_none() => {
                turn.final_message =
                    field(&update["messageId"], 512).filter(|id| opencode_id(id, "msg_"));
                if !turn.output_seen {
                    turn.output_seen = true;
                    let mut activity = Activity::new(
                        "model.output_observed",
                        "session/update · agent_message_chunk",
                    );
                    activity.turn = Some(&turn.id);
                    activity.model = state.model.as_deref();
                    if let Some(id) = sink.record(&session, activity)? {
                        turn.output = Some(OutputPreview {
                            id,
                            observed_at: sink.at,
                            preview: Preview::default(),
                        });
                    }
                }
                if let Some(output) = &mut turn.output
                    && update["content"]["type"] == "text"
                    && let Some(text) = update["content"]["text"].as_str()
                {
                    output.preview.append(text);
                }
                return Ok(());
            }
            Some(kind @ ("tool_call" | "tool_call_update")) => {
                let Some(call) = field(&update["toolCallId"], 512) else {
                    return Ok(());
                };
                let status = update["status"]
                    .as_str()
                    .or((kind == "tool_call").then_some("pending"));
                let action = match status {
                    Some("pending") => "tool.call_observed",
                    Some("in_progress") => "tool.started",
                    Some("completed") => "tool.completed",
                    Some("failed") => "tool.failed",
                    _ => return Ok(()),
                };
                if child.is_none() && matches!(status, Some("pending" | "in_progress")) {
                    turn.final_message = None;
                }
                let native = if kind == "tool_call" {
                    "session/update · tool_call"
                } else {
                    "session/update · tool_call_update"
                };
                let mut activity = Activity::new(action, native);
                activity.status = status;
                activity.tool = identifier(&update["name"]).or_else(|| identifier(&update["kind"]));
                activity.subagent = child.and_then(|meta| field(&meta["id"], 512));
                activity.call = Some(call);
                activity.detail = Some(match status {
                    Some("pending" | "in_progress") => Content::Json(&update["rawInput"]),
                    _ if !update["rawOutput"].is_null() => Content::Json(&update["rawOutput"]),
                    _ => Content::ToolBlocks(&update["content"]),
                });
                activity
            }
            _ => return Ok(()),
        };
        activity.turn = Some(&turn.id);
        activity.model = state.model.as_deref();
        sink.record(&session, activity).map(|_| ())
    }

    fn permission(&mut self, mut sink: Sink<'_>, id: RpcId, params: &Value) -> Result<()> {
        let Some(session) = field(&params["sessionId"], 512) else {
            return Ok(());
        };
        let Some(turn) = self
            .sessions
            .get(&session)
            .and_then(|state| state.running.as_ref())
        else {
            return Ok(());
        };
        if self.permissions.len() >= MAX_TRACKED || self.permissions.contains_key(&id) {
            return Ok(());
        }
        let mut activity = Activity::new("permission.requested", "session/request_permission");
        let call = field(&params["toolCall"]["toolCallId"], 512);
        activity.turn = Some(&turn.id);
        activity.call = call.clone();
        sink.record(&session, activity)?;
        let choices = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .take(32)
            .filter_map(|option| {
                let id = field(&option["optionId"], 128)?;
                let kind = match option["kind"].as_str()? {
                    "allow_once" => "allow_once",
                    "allow_always" => "allow_always",
                    "reject_once" => "reject_once",
                    "reject_always" => "reject_always",
                    _ => return None,
                };
                Some((id, kind))
            })
            .collect();
        self.permissions.insert(
            id,
            Permission {
                session,
                turn: turn.id.clone(),
                call,
                choices,
            },
        );
        Ok(())
    }

    fn permission_result(&mut self, mut sink: Sink<'_>, id: RpcId, message: &Value) -> Result<()> {
        let Some(permission) = self.permissions.remove(&id) else {
            return Ok(());
        };
        let status = match message
            .pointer("/result/outcome/outcome")
            .and_then(Value::as_str)
        {
            Some("selected") => message
                .pointer("/result/outcome/optionId")
                .and_then(Value::as_str)
                .and_then(|id| permission.choices.get(id).copied())
                .unwrap_or("selected"),
            Some("cancelled") => "cancelled",
            _ if !message["error"].is_null() => "failed",
            _ => return Ok(()),
        };
        let mut activity = Activity::new("permission.responded", "session/request_permission");
        activity.turn = Some(&permission.turn);
        activity.call = permission.call;
        activity.status = Some(status);
        sink.record(&permission.session, activity).map(|_| ())
    }
}

fn field(data: &Value, limit: usize) -> Option<String> {
    trace::field(data.as_str().map(str::to_owned), limit)
}

fn identifier(data: &Value) -> Option<String> {
    field(data, 128).filter(|text| {
        text.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:/-".contains(&byte))
    })
}

fn model(value: &Value) -> Option<String> {
    value["configOptions"]
        .as_array()
        .and_then(|options| {
            options
                .iter()
                .find(|option| option["category"] == "model" || option["id"] == "model")
        })
        .and_then(|option| identifier(&option["currentValue"]))
        .or_else(|| value.pointer("/models/currentModelId").and_then(identifier))
}

fn opencode_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

struct Sink<'a> {
    home: &'a Home,
    db: &'a mut Connection,
    frontend: &'a Frontend,
    tool: Tool,
    at: i64,
}

impl Sink<'_> {
    fn save_detail(&self, id: Uuid, observed_at: i64, action: &str, preview: Preview) {
        let entry = Entry {
            id,
            key: Key {
                client: self.frontend.id().into(),
                source: Source::Acp,
                action: action.into(),
            },
            observed_at,
            preview,
        };
        if trace_details::write(self.home, &[entry]).is_err() {
            eprintln!("AINotify trace: local ACP detail could not be saved");
        }
    }

    fn record(&mut self, session: &str, activity: Activity<'_>) -> Result<Option<Uuid>> {
        let policy = Policy::load(self.home)?;
        let decision = policy.decision(self.frontend.id(), Source::Acp, activity.kind);
        if !decision.capture {
            return Ok(None);
        }
        let id = if let Some(message) = &activity.identity {
            opencode::completion_id(session, message)
        } else if activity.kind.starts_with("tool.") {
            let key = json!([
                SOURCE,
                self.tool.key(),
                session,
                activity.turn,
                activity.call,
                activity.kind
            ])
            .to_string();
            Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())
        } else {
            Uuid::new_v4()
        };
        let event = TraceEvent {
            schema_version: 1,
            id,
            tool: self.tool.key().to_owned(),
            frontend: Some(self.frontend.clone()),
            kind: activity.kind.to_owned(),
            native_event: activity.native.to_owned(),
            source: Some(SOURCE.to_owned()),
            frontend_basis: Some("explicit_binding".to_owned()),
            observed_at_ms: self.at,
            collected_at_ms: Some(queue::now()),
            session_id: session.to_owned(),
            turn_id: activity.turn.map(str::to_owned),
            model: activity.model.map(str::to_owned),
            tool_name: activity.tool,
            call_id: activity.call,
            agent_id: activity.subagent,
            agent_type: None,
            status: activity.status.map(str::to_owned),
            model_metric: activity.model_metric,
        };
        if activity.identity.is_some() {
            opencode::confirm(
                self.db,
                &event,
                policy.delivery(self.frontend.id(), decision),
                activity.local_turn,
            )?;
        } else if trace::insert(self.db, &event)? && decision.details {
            if let Some(preview) = activity.detail.and_then(Content::preview) {
                self.save_detail(id, self.at, activity.kind, preview);
            }
            return Ok(Some(id));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_query::WindowRequest;

    #[test]
    fn records_only_correlated_terminals_and_pairs_approval_with_its_host() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        trace::prepare(&home).unwrap();
        let mut db = trace::writable(&home).unwrap();
        let mut observer = Observer::new(
            home.clone(),
            Frontend::new("opencode-cli".to_owned(), "OpenCode CLI".to_owned()).unwrap(),
            Tool::OpenCode,
        );
        use Direction::*;
        let script = [
            (ToAgent, json!({"id":1,"method":"initialize"})),
            (
                ToClient,
                json!({"id":1,"result":{"agentInfo":{"name":"OpenCode"},"protocolVersion":1}}),
            ),
            (ToAgent, json!({"id":"1","method":"session/new"})),
            (ToClient, json!({"id":"1","result":{"sessionId":"ses_abc"}})),
            (
                ToAgent,
                json!({"id":2,"method":"session/prompt","params":{"sessionId":"ses_abc","prompt":"secret prompt"}}),
            ),
            (
                ToClient,
                json!({"id":2,"method":"session/request_permission","params":{
                    "sessionId":"ses_abc","toolCall":{"toolCallId":"c","title":"secret args"}
                }}),
            ),
            (
                ToAgent,
                json!({"id":2,"result":{"outcome":{"outcome":"selected","optionId":"private"}}}),
            ),
            (
                ToClient,
                json!({"method":"session/update","params":{"sessionId":"ses_abc","update":{
                    "sessionUpdate":"agent_message_chunk","messageId":"msg_answer","content":"secret reply"
                }}}),
            ),
            (
                ToClient,
                json!({"method":"session/update","params":{"sessionId":"ses_abc","update":{
                    "_meta":{"opencode/child-session":{"id":"ses_child"}},
                    "sessionUpdate":"agent_message_chunk","messageId":"msg_child","content":"secret child reply"
                }}}),
            ),
            (ToClient, json!({"id":2,"result":{"stopReason":"end_turn"}})),
            (ToClient, json!({"id":2,"result":{"stopReason":"end_turn"}})),
            (
                ToAgent,
                json!({"id":3,"method":"session/prompt","params":{"sessionId":"ses_abc"}}),
            ),
            (ToClient, json!({"id":3,"result":{"stopReason":"end_turn"}})),
        ];
        for (n, (direction, mut frame)) in script.into_iter().enumerate() {
            frame["jsonrpc"] = json!("2.0");
            observer
                .ingest(&mut db, direction, &frame, n as i64 + 100)
                .unwrap();
        }
        let rows = trace::recent(&home, None, 100).unwrap();
        assert!(
            rows.iter().any(
                |row| row.kind == "permission.responded" && row.call_id.as_deref() == Some("c")
            )
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.kind == "turn.completed")
                .count(),
            2
        );
        assert!(!serde_json::to_string(&rows).unwrap().contains("secret"));
        let canonical = opencode::completion_id("ses_abc", "msg_answer").to_string();
        let outbox: String = db
            .query_row("SELECT event_id FROM confirmed_turn_outbox", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(outbox, canonical);
        let mut terminal = rows
            .into_iter()
            .find(|row| row.id.to_string() == canonical)
            .unwrap();
        terminal.source = Some("opencode-sse-v1".to_owned());
        opencode::confirm(
            &mut db,
            &terminal,
            Some(crate::capture_policy::Delivery::Notify),
            None,
        )
        .unwrap();
        let query: WindowRequest = serde_json::from_value(json!({
            "scope":{"client_id":"opencode-cli","session_id":"ses_abc"},"minutes":5
        }))
        .unwrap();
        let merged =
            serde_json::to_value(crate::trace_query::window(&home, &query).unwrap()).unwrap();
        let row = merged["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == canonical)
            .unwrap();
        assert_eq!(row["started_at"], 104);
        assert_eq!(
            row["confirmation_sources"],
            json!(["acp-v1", "opencode-sse-v1"])
        );
    }
}
