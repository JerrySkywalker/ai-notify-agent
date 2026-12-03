use std::io::Read;

use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{Home, Tool, hooks::Frontend, queue};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stop {
    hook_event_name: String,
    reason: Option<String>,
    session_id: Option<String>,
    prompt_id: Option<String>,
    subagent_type: Option<String>,
    cwd: Option<String>,
    last_assistant_message: Option<String>,
}

pub fn capture(home: &Home, frontend: Option<Frontend>, input: impl Read) -> Result<()> {
    let stop: Stop = queue::read_hook_input(input)?;
    if stop.hook_event_name != "stop"
        || stop.reason.as_deref() != Some("end_turn")
        || stop.subagent_type.is_some()
    {
        return Ok(());
    }
    let (Some(session), Some(prompt)) = (stop.session_id, stop.prompt_id) else {
        return Ok(());
    };
    if session.trim().is_empty() || prompt.trim().is_empty() {
        return Ok(());
    }
    let identity = serde_json::to_vec(&json!(["grok-build", session, prompt]))?;
    let id = Uuid::new_v5(&Uuid::NAMESPACE_OID, &identity);
    let payload = serde_json::to_vec(&json!({
        "hook_event_name": "Stop", "session_id": session, "turn_id": prompt,
        "cwd": stop.cwd, "last_assistant_message": stop.last_assistant_message,
    }))?;
    let frontend = frontend.or(Some(Frontend::new(
        "grok-build-terminal".into(),
        "Grok Build Terminal".into(),
    )?));
    queue::capture_with_identity(
        home,
        Tool::GrokBuild,
        frontend,
        payload.as_slice(),
        Some((id, queue::now())),
    )?;
    Ok(())
}
