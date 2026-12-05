use anyhow::Result;
use rusqlite::{Connection, Statement};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use uuid::Uuid;

use crate::{
    capture_catalog::{Key, Source},
    capture_policy::Policy,
    codex_lifecycle::CodexFrontend,
    codex_rollout,
    hooks::Frontend,
    queue,
    trace::{self, TerminalObservation, TerminalSource, TraceEvent, field},
    trace_details::{Content, Entry, Preview},
    trace_metrics::{MetricScope, ModelMetric},
};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct StreamState {
    pub frontend: Option<CodexFrontend>,
    active_turn: Option<String>,
    discarding_line: bool,
}

pub(super) struct Batch {
    pub state: StreamState,
    pub offset: u64,
    pub more: bool,
    bytes: Vec<u8>,
    first_byte: u64,
}

impl Batch {
    pub(super) fn decode(
        mut state: StreamState,
        offset: u64,
        mut bytes: Vec<u8>,
        len: u64,
        limit: usize,
    ) -> Self {
        let full = bytes.len() >= limit;
        let (first, consumed) = match bytes.iter().rposition(|byte| *byte == b'\n') {
            Some(last) => {
                let first = if state.discarding_line {
                    bytes
                        .iter()
                        .position(|byte| *byte == b'\n')
                        .map_or(0, |index| index + 1)
                } else {
                    0
                };
                state.discarding_line = false;
                (first, last + 1)
            }
            None if full || state.discarding_line => {
                state.discarding_line = true;
                (bytes.len(), bytes.len())
            }
            None => (0, 0),
        };
        let offset_after = offset + consumed as u64;
        bytes.truncate(consumed);
        if first > 0 {
            bytes.drain(..first);
        }
        Self {
            state,
            offset: offset_after,
            more: full && offset_after < len,
            bytes,
            first_byte: offset + first as u64,
        }
    }
}

#[derive(Deserialize)]
struct Line<'a> {
    timestamp: String,
    ordinal: Option<u64>,
    #[serde(rename = "type")]
    event: String,
    #[serde(borrow)]
    payload: Payload<'a>,
}

#[derive(Deserialize)]
struct Payload<'a> {
    #[serde(rename = "type")]
    event: Option<String>,
    turn_id: Option<String>,
    model: Option<String>,
    name: Option<String>,
    call_id: Option<String>,
    #[serde(borrow)]
    item: Option<Item<'a>>,
    error: Option<serde::de::IgnoredAny>,
    info: Option<Value>,
    duration_ms: Option<u64>,
    time_to_first_token_ms: Option<u64>,
    #[serde(borrow)]
    turn_attribution: Option<&'a RawValue>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    output: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Item<'a> {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

struct Context<'a> {
    db: &'a Connection,
    policy: &'a Policy,
    frontend: &'a Frontend,
    session: &'a str,
    since: i64,
}

pub(super) fn collect(
    db: &Connection,
    policy: &Policy,
    session: &str,
    since: i64,
    batch: &mut Batch,
) -> Result<Vec<Entry>> {
    let frontend = batch
        .state
        .frontend
        .unwrap_or(CodexFrontend::Shared)
        .identity()?;
    let context = Context {
        db,
        policy,
        frontend: &frontend,
        session,
        since,
    };
    let mut stamp = db.prepare_cached(codex_rollout::TIMESTAMP_SQL)?;
    let mut offset = batch.first_byte;
    let mut details = Vec::new();
    for bytes in batch.bytes.split_inclusive(|byte| *byte == b'\n') {
        if let Ok(line) = serde_json::from_slice::<Line<'_>>(bytes)
            && let Some(entry) = observe(&context, &mut stamp, &mut batch.state, line, offset)?
        {
            details.push(entry);
        }
        offset += bytes.len() as u64;
    }
    Ok(details)
}

struct Marker<'a> {
    kind: &'static str,
    native: &'a str,
    turn: Option<&'a str>,
    related_id: Option<&'a str>,
    tool: Option<String>,
    model: Option<String>,
    model_metric: Option<ModelMetric>,
}

fn observe(
    context: &Context<'_>,
    stamp: &mut Statement<'_>,
    stream: &mut StreamState,
    line: Line<'_>,
    offset: u64,
) -> Result<Option<Entry>> {
    let Line {
        timestamp,
        ordinal,
        event,
        payload,
    } = line;
    let native = payload.event.as_deref().unwrap_or(&event);
    let at: Option<i64> = stamp.query_row([&timestamp], |row| row.get(0))?;
    let Some(at) = at else { return Ok(None) };
    let event_turn = field(payload.turn_id, 512);
    if event == "event_msg" && matches!(native, "task_started" | "turn_started") {
        stream.active_turn.clone_from(&event_turn);
    }
    if event == "turn_context"
        && let Some(turn) = &event_turn
    {
        stream.active_turn = Some(turn.clone());
    }
    let status = match (event.as_str(), native) {
        ("event_msg", "task_complete" | "turn_complete") => Some(if payload.error.is_some() {
            "failed"
        } else {
            "completed"
        }),
        ("event_msg", "turn_aborted") => Some(if payload.error.is_some() {
            "failed"
        } else {
            "interrupted"
        }),
        _ => None,
    };
    if let Some(status) = status {
        if let Some(turn) = event_turn.as_deref() {
            if stream.active_turn.as_deref() == Some(turn) {
                stream.active_turn = None;
            }
            if at >= context.since {
                trace::store_terminal(
                    context.db,
                    context.policy,
                    TerminalObservation {
                        frontend: context.frontend.clone(),
                        session: context.session,
                        turn_id: turn,
                        status,
                        source: TerminalSource::Rollout,
                        native,
                        source_at_ms: Some(at),
                    },
                )?;
                if let Some(elapsed_ms) = payload.time_to_first_token_ms
                    && payload
                        .duration_ms
                        .is_none_or(|duration| elapsed_ms <= duration)
                    && context
                        .policy
                        .decision(
                            context.frontend.id(),
                            Source::Rollout,
                            "model.first_token_observed",
                        )
                        .capture
                {
                    store(
                        context,
                        at,
                        0,
                        Marker {
                            kind: "model.first_token_observed",
                            native,
                            turn: Some(turn),
                            related_id: None,
                            tool: None,
                            model: None,
                            model_metric: Some(ModelMetric::FirstToken {
                                scope: MetricScope::Turn,
                                elapsed_ms,
                            }),
                        },
                    )?;
                }
            }
        }
        return Ok(None);
    }
    if at < context.since {
        return Ok(None);
    }
    let turn = event_turn.as_deref().or(stream.active_turn.as_deref());
    let name = field(payload.name, 128);
    let model = field(payload.model, 128);
    let call_id = field(payload.call_id, 512);
    let item = payload.item;
    let item_id = field(item.as_ref().and_then(|item| item.id.clone()), 512);
    let mut model_metric = None;
    let (kind, related_id, marker_key) = match (event.as_str(), native) {
        ("session_meta", _) => ("session.discovered", None, 0),
        ("event_msg", "task_started" | "turn_started") if event_turn.is_some() => {
            ("turn.started", None, 0)
        }
        ("event_msg", "user_message") => ("turn.input_observed", None, ordinal.unwrap_or(offset)),
        ("event_msg", "item_completed")
            if item.as_ref().is_some_and(|item| {
                matches!(item.kind.as_str(), "user_message" | "UserMessage")
            }) =>
        {
            (
                "turn.input_observed",
                item_id.as_deref(),
                if item_id.is_some() {
                    0
                } else {
                    ordinal.unwrap_or(offset)
                },
            )
        }
        ("turn_context", _) if model.is_some() && event_turn.is_some() => {
            ("model.configured", model.as_deref(), 0)
        }
        ("event_msg", "token_count") if turn.is_some() => {
            let Some(usage) = payload.info.as_ref().and_then(ModelMetric::codex_usage) else {
                return Ok(None);
            };
            model_metric = Some(usage);
            ("model.usage_reported", None, ordinal.unwrap_or(offset))
        }
        ("response_item", "function_call" | "custom_tool_call") if call_id.is_some() => {
            ("tool.call_observed", call_id.as_deref(), 0)
        }
        ("response_item", "function_call_output" | "custom_tool_call_output")
            if call_id.is_some() =>
        {
            ("tool.output_observed", call_id.as_deref(), 0)
        }
        _ => return Ok(None),
    };
    let decision = context
        .policy
        .decision(context.frontend.id(), Source::Rollout, kind);
    if !decision.capture {
        return Ok(None);
    }
    let marker = Marker {
        kind,
        native,
        turn,
        related_id,
        tool: name,
        model: if kind == "model.configured" {
            model.clone()
        } else {
            None
        },
        model_metric,
    };
    let Some(id) = store(context, at, marker_key, marker)? else {
        return Ok(None);
    };
    if kind == "turn.started"
        && let Some(attribution) = payload
            .turn_attribution
            .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        && attribution["turn_id"].as_str() == event_turn.as_deref()
        && attribution["turn_trigger"] == "exec"
    {
        // The caller supplies this trigger. Keep it as native evidence rather than a client binding.
        trace::record_codex_execution(context.db, &id.to_string(), "turn_trigger", "exec")?;
    }
    if !decision.details {
        return Ok(None);
    }
    let preview = match (event.as_str(), native) {
        ("event_msg", "user_message") => payload.message.and_then(Preview::from_json),
        ("event_msg", "item_completed") => item
            .and_then(|item| item.content)
            .and_then(|content| serde_json::from_str::<Value>(content.get()).ok())
            .and_then(|content| Content::TextBlocks(&content).preview()),
        ("response_item", "function_call") => payload.arguments.and_then(Preview::from_json),
        ("response_item", "custom_tool_call") => payload.input.and_then(Preview::from_json),
        ("response_item", "function_call_output" | "custom_tool_call_output") => {
            payload.output.and_then(Preview::from_json)
        }
        _ => None,
    };
    Ok(preview.map(|preview| Entry {
        id,
        key: Key {
            client: context.frontend.id().into(),
            source: Source::Rollout,
            action: kind.into(),
        },
        observed_at: at,
        preview,
    }))
}

fn store(context: &Context<'_>, at: i64, key: u64, marker: Marker<'_>) -> Result<Option<Uuid>> {
    let marker_key = serde_json::to_vec(&(
        "ainotify:codex-passive",
        context.session,
        marker.turn,
        marker.kind,
        marker.related_id,
        key,
    ))?;
    let basis = if context.frontend.id() == "codex" {
        "shared_unresolved"
    } else {
        "session_origin"
    };
    let id = Uuid::new_v5(&Uuid::NAMESPACE_URL, &marker_key);
    let inserted = trace::insert(
        context.db,
        &TraceEvent {
            schema_version: 1,
            id,
            tool: "codex".into(),
            frontend: Some(context.frontend.clone()),
            kind: marker.kind.into(),
            native_event: marker.native.into(),
            source: Some("codex-rollout".into()),
            frontend_basis: Some(basis.into()),
            observed_at_ms: at,
            collected_at_ms: Some(queue::now()),
            session_id: context.session.into(),
            turn_id: marker.turn.map(str::to_owned),
            model: marker.model,
            tool_name: marker.tool,
            call_id: if marker.kind.starts_with("tool.") {
                marker.related_id.map(str::to_owned)
            } else {
                None
            },
            agent_id: None,
            agent_type: None,
            status: None,
            model_metric: marker.model_metric,
        },
    )?;
    Ok(inserted.then_some(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Home, capture_policy};
    use serde_json::json;

    #[test]
    fn captures_only_text_from_structured_user_message_when_opted_in() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        trace::prepare(&home).unwrap();
        let db = trace::writable(&home).unwrap();
        let mut log = json!({
            "timestamp": "2026-06-20T11:00:01Z",
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "turn_id": "turn",
                "item": {
                    "type": "UserMessage",
                    "id": "item",
                    "content": [
                        {"type": "text", "text": "first part", "text_elements": ["annotation"]},
                        {"type": "image", "url": "private-image"},
                        {"type": "text", "text": "second part"}
                    ]
                }
            }
        })
        .to_string();
        log.push('\n');
        let collect_log = |session| {
            let len = log.len();
            let state = StreamState {
                frontend: Some(CodexFrontend::Cli),
                ..StreamState::default()
            };
            collect(
                &db,
                &Policy::load(&home).unwrap(),
                session,
                0,
                &mut Batch::decode(state, 0, log.as_bytes().to_vec(), len as u64, len + 1),
            )
            .unwrap()
        };

        assert!(collect_log("disabled").is_empty());
        let key = Key {
            client: "codex-cli".into(),
            source: Source::Rollout,
            action: "turn.input_observed".into(),
        };
        capture_policy::apply(
            &home,
            serde_json::from_value(json!({
                "revision": 0,
                "rules": [{"key": key, "decision": {"capture": true, "notify": false, "details": true}}]
            }))
            .unwrap(),
        )
        .unwrap();
        let entries = collect_log("enabled");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, key);
        assert_eq!(
            serde_json::to_value(&entries[0].preview).unwrap(),
            json!({"text": "first part\nsecond part", "truncated": false})
        );
        let rows = trace::recent(&home, Some("enabled"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, entries[0].id);
        assert!(!serde_json::to_string(&rows).unwrap().contains("first part"));
    }

    #[test]
    fn discards_overlong_lines_but_holds_short_incomplete_lines() {
        let short = Batch::decode(StreamState::default(), 0, b"partial".to_vec(), 7, 8);
        assert_eq!(short.offset, 0);
        assert!(!short.more);
        let first = Batch::decode(StreamState::default(), 0, b"oversize".to_vec(), 16, 8);
        assert!(first.state.discarding_line && first.more);
        assert_eq!(first.offset, 8);
        let second = Batch::decode(first.state, first.offset, b"x\n{}\n!!".to_vec(), 15, 8);
        assert!(!second.state.discarding_line);
        assert_eq!(second.offset, 13);
        assert_eq!(second.bytes, b"{}\n");
        assert_eq!(second.first_byte, 10);
    }
}
