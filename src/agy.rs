use std::{
    fs::OpenOptions,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Home, Tool,
    config::{atomic_write, private_dir, read_json, write_json},
    hooks::{Action, Frontend, command_with_event, owned, user_home},
    queue,
};

const GROUP: &str = "ainotify-agy-completion";
const EVENTS: [(&str, &str); 2] = [("PreInvocation", "pre-invocation"), ("Stop", "stop")];

pub fn settings(home: Option<&Path>) -> Result<PathBuf> {
    Ok(match home {
        Some(path) => path.to_owned(),
        None => user_home()?.join(".gemini/config"),
    }
    .join("hooks.json"))
}

fn group_is_owned(group: &Value) -> bool {
    group.as_object().is_some_and(|settings| {
        settings
            .keys()
            .all(|key| matches!(key.as_str(), "PreInvocation" | "Stop" | "enabled"))
            && EVENTS.iter().all(|(event, _)| {
                group[event].as_array().is_some_and(|entries| {
                    entries.len() == 1
                        && entries[0]["command"].as_str().is_some_and(owned)
                        && entries[0].as_object().is_some_and(|handler| {
                            handler
                                .keys()
                                .all(|key| matches!(key.as_str(), "type" | "command" | "timeout"))
                        })
                })
            })
    })
}

pub fn update(path: &Path, home: &Home, binary: &Path, action: Action) -> Result<bool> {
    let mut root = read_json::<Value>(path)?.unwrap_or_else(|| json!({}));
    let settings = root
        .as_object_mut()
        .context("Antigravity hooks.json must be a JSON object")?;
    let existing = settings.get(GROUP);
    if existing.is_some_and(|value| !group_is_owned(value)) {
        bail!("the Antigravity hook group contains settings that AINotify does not own");
    }
    let enabled = existing.is_some_and(|value| value["enabled"].as_bool() != Some(false));
    let installing = matches!(&action, Action::Install(_));
    match action {
        Action::Status => return Ok(enabled),
        Action::Remove if existing.is_none() => return Ok(false),
        Action::Remove => {
            settings.remove(GROUP);
        }
        Action::Install(frontend) => {
            let mut group = serde_json::Map::new();
            for (name, flag) in EVENTS {
                let command =
                    command_with_event(Tool::AgyCli, home, binary, frontend.as_ref(), Some(flag))?;
                group.insert(
                    name.into(),
                    json!([{"type":"command","command":command,"timeout":5}]),
                );
            }
            settings.insert(GROUP.into(), Value::Object(group));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&root)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)?;
    Ok(installing)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    hook_event_name: Option<String>,
    conversation_id: String,
    invocation_num: Option<u64>,
    initial_num_steps: Option<u64>,
    fully_idle: Option<bool>,
    termination_reason: Option<String>,
    error: Option<String>,
    cwd: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Turn {
    start_steps: u64,
    id: Uuid,
    publish_at: Option<i64>,
    finished: bool,
}

pub fn capture(
    home: &Home,
    frontend: Option<Frontend>,
    event: &str,
    input: impl Read,
) -> Result<()> {
    let payload: Event = queue::read_hook_input(input)?;
    let expected = match event {
        "pre-invocation" => "PreInvocation",
        "stop" => "Stop",
        _ => bail!("unknown Antigravity hook event"),
    };
    let conversation = &payload.conversation_id;
    if payload
        .hook_event_name
        .as_deref()
        .is_some_and(|name| name != expected)
        || conversation.trim().is_empty()
        || conversation.len() > 512
    {
        return Ok(());
    }
    if event == "pre-invocation"
        && (payload.invocation_num != Some(0) || payload.initial_num_steps.is_none())
    {
        return Ok(());
    }
    if event == "stop" && payload.fully_idle != Some(true) {
        return Ok(());
    }
    let root = home.0.join("agy-turns");
    private_dir(&root)?;
    let key = Uuid::new_v5(&Uuid::NAMESPACE_OID, conversation.as_bytes());
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("turns.lock"))?;
    lock.lock()?;
    let path = root.join(format!("{key}.json"));
    let current = read_json::<Turn>(&path)?;
    if event == "pre-invocation" {
        let start_steps = payload
            .initial_num_steps
            .expect("first invocation supplies a step count");
        if current.is_none_or(|turn| turn.start_steps != start_steps) {
            write_json(
                &path,
                &Turn {
                    start_steps,
                    id: Uuid::new_v4(),
                    publish_at: None,
                    finished: false,
                },
            )?;
        }
        return Ok(());
    }
    let Some(mut turn) = current else {
        return Ok(());
    };
    if turn.finished {
        return Ok(());
    }
    if payload.termination_reason.as_deref() == Some("NO_TOOL_CALL")
        && payload.error.as_deref().is_none_or(str::is_empty)
    {
        let occurred_at_ms = *turn.publish_at.get_or_insert_with(queue::now);
        write_json(&path, &turn)?;
        let frontend = match frontend {
            Some(frontend) => frontend,
            None => Frontend::new("agy-cli".into(), "Antigravity CLI".into())?,
        };
        queue::capture_provider_completion(
            home,
            queue::ProviderCompletion {
                tool: Tool::AgyCli,
                frontend,
                session_id: payload.conversation_id,
                turn_id: Some(turn.id.to_string()),
                cwd: payload.cwd.as_deref(),
                id: turn.id,
                occurred_at_ms,
            },
        )?;
    }
    turn.finished = true;
    write_json(&path, &turn)
}
