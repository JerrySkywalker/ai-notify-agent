use std::{
    io::Read,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Home, Tool,
    capture_catalog::Source,
    capture_policy::Policy,
    hooks::Frontend,
    queue,
    trace::{self, TraceEvent},
};

pub(crate) const CLIENT_ID: &str = "grok-terminal";
pub(crate) const TRACE_SOURCE: &str = "grok-native-hook";
const DEFAULT_FRONTEND_ID: &str = "grok-build-terminal";

pub(crate) fn policy_client_id(frontend_id: &str) -> &str {
    if frontend_id == DEFAULT_FRONTEND_ID {
        CLIENT_ID
    } else {
        frontend_id
    }
}

pub(crate) struct GrokHook {
    pub native: &'static str,
    payload_name: &'static str,
    pub action: &'static str,
    pub zh: &'static str,
    pub en: &'static str,
}

pub(crate) const HOOKS: &[GrokHook] = &[
    GrokHook {
        native: "SessionStart",
        payload_name: "session_start",
        action: "session.started",
        zh: "会话开始",
        en: "Session started",
    },
    GrokHook {
        native: "UserPromptSubmit",
        payload_name: "user_prompt_submit",
        action: "turn.input",
        zh: "提交输入",
        en: "Prompt submitted",
    },
    GrokHook {
        native: "PreToolUse",
        payload_name: "pre_tool_use",
        action: "tool.started",
        zh: "开始调用工具",
        en: "Tool started",
    },
    GrokHook {
        native: "PostToolUse",
        payload_name: "post_tool_use",
        action: "tool.completed",
        zh: "工具完成",
        en: "Tool completed",
    },
    GrokHook {
        native: "Stop",
        payload_name: "stop",
        action: "turn.completed",
        zh: "轮次完成",
        en: "Turn completed",
    },
    GrokHook {
        native: "StopFailure",
        payload_name: "stop_failure",
        action: "turn.failed",
        zh: "轮次失败",
        en: "Turn failed",
    },
    GrokHook {
        native: "SessionEnd",
        payload_name: "session_end",
        action: "session.ended",
        zh: "会话结束",
        en: "Session ended",
    },
];

fn text<'a>(payload: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    payload
        .get(camel)
        .and_then(Value::as_str)
        .or_else(|| payload.get(snake).and_then(Value::as_str))
}

fn field(payload: &Value, camel: &str, snake: &str, limit: usize) -> Option<String> {
    trace::field(text(payload, camel, snake).map(str::to_owned), limit)
}

pub fn capture(home: &Home, frontend: Option<Frontend>, input: impl Read) -> Result<()> {
    let payload: Value = queue::read_hook_input(input)?;
    let Some(native) = text(&payload, "hookEventName", "hook_event_name") else {
        return Ok(());
    };
    let Some(hook) = HOOKS
        .iter()
        .find(|event| event.payload_name == native || event.native == native)
    else {
        return Ok(());
    };
    if payload
        .get("subagentType")
        .is_some_and(|value| !value.is_null())
        || payload
            .get("subagent_type")
            .is_some_and(|value| !value.is_null())
    {
        return Ok(());
    }
    let Some(session_id) = field(&payload, "sessionId", "session_id", 512) else {
        return Ok(());
    };
    let turn_id = field(&payload, "promptId", "prompt_id", 512);
    let completed = hook.action == "turn.completed";
    if completed
        && (payload.get("reason").and_then(Value::as_str) != Some("end_turn") || turn_id.is_none())
    {
        return Ok(());
    }
    let frontend = match frontend {
        Some(frontend) => frontend,
        None => Frontend::new(DEFAULT_FRONTEND_ID.into(), "Grok Build Terminal".into())?,
    };
    let decision = if policy_client_id(frontend.id()) == CLIENT_ID {
        Some(Policy::load(home)?.decision(CLIENT_ID, Source::Hook, hook.action))
    } else {
        None
    };
    if decision.is_some_and(|rule| !rule.capture) {
        return Ok(());
    }
    let call_id = field(&payload, "toolUseId", "tool_use_id", 512);
    let id = if completed {
        let identity = serde_json::to_vec(&json!(["grok-build", session_id, turn_id]))?;
        Uuid::new_v5(&Uuid::NAMESPACE_OID, &identity)
    } else if let Some(identity) = call_id.as_ref().or(turn_id.as_ref()) {
        let key = serde_json::to_vec(&json!([TRACE_SOURCE, session_id, hook.action, identity]))?;
        Uuid::new_v5(&Uuid::NAMESPACE_OID, &key)
    } else {
        Uuid::new_v4()
    };
    let now = queue::now();
    if completed && decision.is_none_or(|rule| rule.notify || rule.silent) {
        let body = serde_json::to_vec(&json!({
            "hook_event_name": "Stop", "session_id": &session_id, "turn_id": &turn_id,
            "cwd": payload.get("cwd").and_then(Value::as_str),
            "last_assistant_message": text(&payload, "lastAssistantMessage", "last_assistant_message"),
        }))?;
        queue::capture_with_identity(
            home,
            Tool::GrokBuild,
            Some(frontend.clone()),
            body.as_slice(),
            Some((id, now)),
        )?;
    }

    let event = TraceEvent {
        schema_version: 1,
        id,
        tool: Tool::GrokBuild.key().to_owned(),
        frontend: Some(frontend),
        kind: hook.action.to_owned(),
        native_event: hook.native.to_owned(),
        source: Some(TRACE_SOURCE.to_owned()),
        frontend_basis: Some("explicit_binding".to_owned()),
        observed_at_ms: now,
        collected_at_ms: Some(now),
        session_id,
        turn_id,
        model: None,
        tool_name: field(&payload, "toolName", "tool_name", 128),
        call_id,
        agent_id: None,
        agent_type: None,
        model_metric: None,
        status: match hook.action {
            "turn.completed" | "tool.completed" => Some("completed".to_owned()),
            "turn.failed" => Some("failed".to_owned()),
            _ => None,
        },
    };
    trace::retry_hook_write(Instant::now() + Duration::from_millis(600), || {
        if !trace::store_path(home).is_file() {
            trace::prepare(home)?;
        }
        let db = trace::writable(home)?;
        trace::insert(&db, &event).map(|_| ())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, capture_policy};

    #[test]
    fn original_grok_identity_uses_the_configured_delivery_rule() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().to_owned());
        Config::new(
            "PC",
            "http://127.0.0.1:8787",
            "fixture-local-writer-token",
            false,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        let edit = serde_json::from_value(json!({
            "revision": 0,
            "rules": [{
                "key": {"client": CLIENT_ID, "source": "hook", "action": "turn.completed"},
                "decision": {"capture": true, "notify": false, "silent": true}
            }]
        }))
        .unwrap();
        capture_policy::apply(&home, edit).unwrap();

        let custom = Frontend::new(DEFAULT_FRONTEND_ID.into(), "My Grok terminal".into()).unwrap();
        for (turn, frontend) in [("default", None), ("custom", Some(custom))] {
            let payload = json!({
                "hookEventName": "stop", "reason": "end_turn", "sessionId": "session", "promptId": turn
            });
            capture(&home, frontend, payload.to_string().as_bytes()).unwrap();
        }

        let records = queue::activity(&home).unwrap();
        assert_eq!(records.len(), 2);
        for record in records {
            assert!(record.silent);
            let frontend = record.frontend.unwrap();
            assert_eq!(frontend.id(), DEFAULT_FRONTEND_ID);
            let expected = if record.turn_id.as_deref() == Some("custom") {
                "My Grok terminal"
            } else {
                "Grok Build Terminal"
            };
            assert_eq!(serde_json::to_value(frontend).unwrap()["label"], expected);
        }
    }
}
