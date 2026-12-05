//! Cursor IDE Hook adapter.
//!
//! Uses `afterAgentResponse` to cache the latest assistant text, then confirms
//! completion on a successful `stop` event. Failed and interrupted turns
//! are recorded locally without creating a notification.

use std::{
    env,
    fs::{self, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Config, Home, Tool,
    capture_catalog::Source,
    capture_policy::Policy,
    config::{atomic_write, private_dir, read_json, write_json},
    hooks::{Action, Frontend},
    queue,
    trace::{self, TraceEvent},
};

const OWNER: &str = "--managed-ainotify-hook";
pub const PROMPT_EVENT: &str = "before-submit-prompt";
const HANDLERS: [(&str, &str); 3] = [
    ("beforeSubmitPrompt", PROMPT_EVENT),
    ("afterAgentResponse", "after-agent-response"),
    ("stop", "stop"),
];
const TURNS: &str = "cursor-turns";
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub(crate) const TRACE_SOURCE: &str = "cursor-compat-hook";

#[derive(Deserialize)]
struct BeforeSubmitPrompt {
    hook_event_name: String,
    conversation_id: Option<String>,
    generation_id: Option<String>,
}

pub(crate) fn policy_client_id(frontend_id: &str) -> &str {
    match frontend_id {
        "grok-build-desktop" | "cursor-ide" => "grok-desktop",
        other => other,
    }
}

#[derive(Deserialize)]
struct AfterAgentResponse {
    hook_event_name: String,
    text: Option<String>,
    conversation_id: Option<String>,
    generation_id: Option<String>,
}

#[derive(Deserialize)]
struct Stop {
    hook_event_name: String,
    status: Option<String>,
    conversation_id: Option<String>,
    generation_id: Option<String>,
}

#[derive(serde::Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Turn {
    Candidate {
        text: String,
    },
    Publishing {
        id: Uuid,
        occurred_at_ms: i64,
        text: Option<String>,
    },
    Finished,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signal {
    Input,
    Response,
    Completed,
    Failed,
    Aborted,
    StopObserved,
}

impl Signal {
    fn kind(self) -> &'static str {
        match self {
            Self::Input => "turn.input",
            Self::Response => "model.output_observed",
            Self::Completed => "turn.completed",
            Self::Failed => "turn.failed",
            Self::Aborted => "turn.cancelled",
            Self::StopObserved => "turn.stop_observed",
        }
    }

    fn native(self) -> &'static str {
        match self {
            Self::Input => "beforeSubmitPrompt",
            Self::Response => "afterAgentResponse",
            _ => "stop",
        }
    }

    fn status(self) -> Option<&'static str> {
        match self {
            Self::Completed => Some("completed"),
            Self::Failed => Some("error"),
            Self::Aborted => Some("aborted"),
            _ => None,
        }
    }
}

pub fn settings(home: Option<&Path>) -> Result<PathBuf> {
    let dir = if let Some(home) = home {
        home.to_path_buf()
    } else if let Some(value) = env::var_os("CURSOR_HOOKS_HOME") {
        PathBuf::from(value)
    } else {
        let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        PathBuf::from(env::var_os(key).context("cannot locate user home")?).join(".cursor")
    };
    Ok(dir.join("hooks.json"))
}

pub fn update(path: &Path, home: &Home, binary: &Path, action: Action) -> Result<bool> {
    let root = match fs::read(path) {
        Ok(bytes) => {
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
            serde_json::from_slice::<Value>(bytes).context("Cursor hooks.json is not valid JSON")?
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            json!({"version": 1, "hooks": {}})
        }
        Err(err) => return Err(err.into()),
    };
    let mut updated = root.clone();
    let hooks = updated
        .as_object_mut()
        .context("Cursor hooks.json must be an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Cursor hooks must be an object")?;

    let mut found = Vec::new();
    for (event, flag) in HANDLERS {
        let entries = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .context("Cursor hook lists must be arrays")?;
        let before = entries.len();
        entries.retain(|entry| {
            !entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| owned(command, flag))
        });
        if entries.len() != before {
            found.push(event);
        }
        if entries.is_empty() {
            hooks.remove(event);
        }
    }

    if matches!(action, Action::Status) {
        // Older installations still deliver notifications and can be updated in place.
        return Ok(found.contains(&"afterAgentResponse") && found.contains(&"stop"));
    }
    if matches!(action, Action::Remove) {
        if !found.is_empty() {
            write_hooks(path, &updated)?;
        }
        return Ok(false);
    }
    if let Action::Install(frontend) = action {
        for (event, flag) in HANDLERS {
            let command = command(home, binary, flag, frontend.as_ref())?;
            let handler = if flag == PROMPT_EVENT {
                json!({"command": command, "timeout": 2})
            } else {
                json!({"command": command})
            };
            hooks
                .entry(event)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .unwrap()
                .push(handler);
        }
        if updated.get("version").is_none() {
            updated
                .as_object_mut()
                .unwrap()
                .insert("version".into(), json!(1));
        }
        write_hooks(path, &updated)?;
        return Ok(true);
    }
    Ok(false)
}

fn write_hooks(path: &Path, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}

fn owned(command: &str, event: &str) -> bool {
    #[cfg(windows)]
    {
        use base64::{Engine, engine::general_purpose::STANDARD};
        if let Some(encoded) =
            command.strip_prefix("powershell.exe -NoProfile -NonInteractive -EncodedCommand ")
            && let Ok(bytes) = STANDARD.decode(encoded)
        {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|word| u16::from_le_bytes([word[0], word[1]]))
                .collect();
            let script = String::from_utf16_lossy(&units);
            return script.contains(OWNER) && script.contains(event);
        }
    }
    command.contains(OWNER) && command.contains(event)
}

#[cfg(windows)]
fn command(home: &Home, binary: &Path, event: &str, frontend: Option<&Frontend>) -> Result<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let source = frontend
        .map(Frontend::argument)
        .transpose()?
        .unwrap_or_default();
    fn quote(path: &Path) -> Result<String> {
        let path = path.to_str().context("hook path must be Unicode")?;
        if path.contains(['\r', '\n']) {
            bail!("hook path must stay on one line");
        }
        Ok(format!("'{}'", path.replace('\'', "''")))
    }
    let script = format!(
        "[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false); \
        $OutputEncoding = [System.Text.UTF8Encoding]::new($false); \
        [Console]::In.ReadToEnd() | & {} --home {} hook cursor-ide --event={} {source}{}; exit $LASTEXITCODE",
        quote(binary)?,
        quote(&home.0)?,
        event,
        OWNER,
    );
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Ok(format!(
        "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
        STANDARD.encode(bytes)
    ))
}

#[cfg(not(windows))]
fn command(home: &Home, binary: &Path, event: &str, frontend: Option<&Frontend>) -> Result<String> {
    let source = frontend
        .map(Frontend::argument)
        .transpose()?
        .unwrap_or_default();
    fn quote(path: &Path) -> Result<String> {
        let value = path.to_str().context("hook path must be Unicode")?;
        if value.contains(['\r', '\n']) {
            bail!("hook path must stay on one line");
        }
        Ok(format!("'{}'", value.replace('\'', "'\\''")))
    }
    Ok(format!(
        "{} --home {} hook cursor-ide --event={} {source}{}",
        quote(binary)?,
        quote(&home.0)?,
        event,
        OWNER
    ))
}

fn key(value: Option<&str>, field: &str) -> Result<String> {
    use std::fmt::Write as _;
    let value = value
        .filter(|value| !value.is_empty() && value.len() <= 120)
        .with_context(|| format!("invalid Cursor {field}"))?;
    // Hex paths preserve case distinctions on case-insensitive file systems.
    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value.bytes() {
        write!(&mut encoded, "{byte:02x}").expect("writing to a String");
    }
    Ok(encoded)
}

fn prune(root: &Path) -> Result<()> {
    let marker = root.join("sweep");
    if fs::metadata(&marker)
        .and_then(|entry| entry.modified())
        .ok()
        .and_then(|written| written.elapsed().ok())
        .is_some_and(|age| age < SWEEP_INTERVAL)
    {
        return Ok(());
    }
    for folder in fs::read_dir(root)? {
        let folder = folder?;
        if !folder.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(folder.path())? {
            let entry = entry?;
            if !entry.file_type()?.is_file()
                || entry.path().extension().is_none_or(|ext| ext != "json")
            {
                continue;
            }
            if entry
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|age| age > RETENTION)
            {
                fs::remove_file(entry.path())?;
            }
        }
        // A nonempty conversation stays in place.
        let _ = fs::remove_dir(folder.path());
    }
    atomic_write(&marker, b"")
}

pub fn capture(
    home: &Home,
    frontend: Option<Frontend>,
    event: &str,
    mut input: impl Read,
) -> Result<()> {
    let mut json = Vec::new();
    input
        .by_ref()
        .take(queue::HOOK_LIMIT + 1)
        .read_to_end(&mut json)?;
    if json.len() as u64 > queue::HOOK_LIMIT {
        bail!("hook payload exceeded local input limit");
    }
    let json = json.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&json);
    let Some(config) = Config::load(home)? else {
        return Ok(());
    };
    let (conversation, generation, signal, text) = match event {
        PROMPT_EVENT => {
            let payload: BeforeSubmitPrompt =
                serde_json::from_slice(json).context("invalid beforeSubmitPrompt payload")?;
            if payload.hook_event_name != "beforeSubmitPrompt" {
                return Ok(());
            }
            (
                payload.conversation_id,
                payload.generation_id,
                Signal::Input,
                None,
            )
        }
        "after-agent-response" => {
            let payload: AfterAgentResponse =
                serde_json::from_slice(json).context("invalid afterAgentResponse payload")?;
            if payload.hook_event_name != "afterAgentResponse" {
                return Ok(());
            }
            let text = payload
                .text
                .filter(|text| config.include_message && !text.trim().is_empty())
                .map(|text| queue::limit(text, queue::BODY_LIMIT + 4));
            (
                payload.conversation_id,
                payload.generation_id,
                Signal::Response,
                text,
            )
        }
        "stop" => {
            let payload: Stop = serde_json::from_slice(json).context("invalid stop payload")?;
            if payload.hook_event_name != "stop" {
                return Ok(());
            }
            let signal = match payload.status.as_deref() {
                Some("completed") => Signal::Completed,
                Some("aborted") => Signal::Aborted,
                Some("error") => Signal::Failed,
                _ => Signal::StopObserved,
            };
            (payload.conversation_id, payload.generation_id, signal, None)
        }
        _ => bail!("unknown Cursor hook event {event}"),
    };

    let folder = key(conversation.as_deref(), "conversation_id")?;
    let generation_file = key(generation.as_deref(), "generation_id")? + ".json";
    let session = conversation.context("missing Cursor conversation_id")?;
    let generation = generation.context("missing Cursor generation_id")?;
    let frontend_basis = frontend.as_ref().map(|_| "explicit_binding".to_owned());
    let frontend = match frontend {
        Some(frontend) => frontend,
        None => Frontend::new("cursor-ide".into(), "Grok Build".into())?,
    };
    let client = policy_client_id(frontend.id());
    let decision = Policy::load(home)?.decision(client, Source::Hook, signal.kind());
    let notify =
        decision.notify || decision.silent || !matches!(client, "grok-desktop" | "cursor-cli");
    let identity = serde_json::to_vec(&json!([
        TRACE_SOURCE,
        frontend.id(),
        session,
        generation,
        signal.kind()
    ]))?;
    let trace_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, &identity);
    let now = queue::now();
    let record = |id, at| {
        if !decision.capture {
            return Ok(());
        }
        let entry = TraceEvent {
            schema_version: 1,
            id,
            tool: Tool::CursorIde.key().to_owned(),
            frontend: Some(frontend.clone()),
            kind: signal.kind().to_owned(),
            native_event: signal.native().to_owned(),
            source: Some(TRACE_SOURCE.to_owned()),
            frontend_basis: frontend_basis.clone(),
            observed_at_ms: at,
            collected_at_ms: (signal != Signal::Input).then_some(now),
            session_id: session.clone(),
            turn_id: Some(generation.clone()),
            model: None,
            tool_name: None,
            call_id: None,
            agent_id: None,
            agent_type: None,
            status: signal.status().map(str::to_owned),
            model_metric: None,
        };
        if signal == Signal::Input {
            return trace::handoff_cursor_input(home, &entry);
        }
        trace::retry_hook_write(Instant::now() + Duration::from_millis(600), || {
            if !trace::store_path(home).is_file() {
                trace::prepare(home)?;
            }
            let db = trace::writable(home)?;
            trace::insert(&db, &entry).map(|_| ())
        })
    };
    if signal == Signal::Input || (signal == Signal::Response && text.is_none()) {
        return record(trace_id, now);
    }
    let root = home.0.join(TURNS);
    private_dir(&root)?;
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("turns.lock"))?;
    lease.lock().context("lock Cursor turn state")?;
    let _ = prune(&root);
    let path = root.join(folder).join(generation_file);
    let existing = read_json::<Turn>(&path)?;
    match signal {
        Signal::Input => unreachable!("input is handed off before opening turn state"),
        Signal::Response => {
            if matches!(existing, None | Some(Turn::Candidate { .. })) {
                record(trace_id, now)?;
                if let Some(text) = text {
                    write_json(&path, &Turn::Candidate { text })?;
                }
            }
        }
        Signal::StopObserved => {
            if matches!(existing, None | Some(Turn::Candidate { .. })) {
                record(trace_id, now)?;
            }
        }
        Signal::Failed | Signal::Aborted => {
            // A late response for an aborted turn cannot become a new candidate.
            if matches!(existing, None | Some(Turn::Candidate { .. })) {
                record(trace_id, now)?;
                write_json(&path, &Turn::Finished)?;
            }
        }
        Signal::Completed => {
            if !decision.capture {
                if matches!(existing, None | Some(Turn::Candidate { .. })) {
                    write_json(&path, &Turn::Finished)?;
                }
                return Ok(());
            }
            let (id, occurred_at_ms, text) = match existing {
                Some(Turn::Finished) => return Ok(()),
                Some(Turn::Publishing {
                    id,
                    occurred_at_ms,
                    text,
                }) => (id, occurred_at_ms, text),
                candidate => {
                    let text = match candidate {
                        Some(Turn::Candidate { text }) if config.include_message => Some(text),
                        _ => None,
                    };
                    let id = Uuid::new_v4();
                    let occurred_at_ms = queue::now();
                    // Record the same UUID and spool filename before attempting to enqueue.
                    write_json(
                        &path,
                        &Turn::Publishing {
                            id,
                            occurred_at_ms,
                            text: text.clone(),
                        },
                    )?;
                    (id, occurred_at_ms, text)
                }
            };
            record(id, occurred_at_ms)?;
            if !notify {
                return write_json(&path, &Turn::Finished);
            }
            let payload = serde_json::to_vec(&json!({
                "hook_event_name": "Stop",
                "session_id": session,
                "turn_id": generation,
                "last_assistant_message": text.filter(|_| config.include_message),
                "cwd": env::current_dir().ok().map(|path| path.to_string_lossy().into_owned()),
            }))?;
            if queue::capture_with_identity(
                home,
                Tool::CursorIde,
                Some(frontend.clone()),
                payload.as_slice(),
                Some((id, occurred_at_ms)),
            )?
            .is_some()
            {
                write_json(&path, &Turn::Finished)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn run_event(
        home: &Home,
        event: &str,
        conversation: &str,
        generation: &str,
        data: Value,
    ) -> Result<()> {
        let mut payload = data;
        payload["hook_event_name"] = json!(if event == "stop" {
            "stop"
        } else {
            "afterAgentResponse"
        });
        payload["conversation_id"] = json!(conversation);
        payload["generation_id"] = json!(generation);
        capture(home, None, event, serde_json::to_vec(&payload)?.as_slice())
    }

    fn configured(path: &Path, include_message: bool) -> Home {
        let home = Home(path.to_owned());
        Config::new(
            "Cursor test",
            "http://127.0.0.1:8787",
            "sample-local-writer-token-value",
            include_message,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        home
    }

    fn events(home: &Home) -> Vec<Value> {
        fs::read_dir(home.queue_path())
            .unwrap()
            .map(|file| {
                read_json::<Value>(&file.unwrap().path()).unwrap().unwrap()["event"].clone()
            })
            .collect()
    }

    #[test]
    fn interleaved_turns_preserve_bodies_and_duplicate_stops_stay_local() {
        let temp = tempdir().unwrap();
        let home = configured(temp.path(), true);
        for (conversation, generation, text) in [
            ("A", "first", "甲第一轮"),
            ("a", "first", "乙独立会话"),
            ("A", "second", "甲第二轮"),
        ] {
            run_event(
                &home,
                "after-agent-response",
                conversation,
                generation,
                json!({"text":text}),
            )
            .unwrap();
        }
        run_event(&home, "stop", "A", "second", json!({"status":"aborted"})).unwrap();
        // Concurrent callbacks for one turn must enqueue exactly once.
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    run_event(&home, "stop", "A", "first", json!({"status":"completed"})).unwrap();
                });
            }
        });
        run_event(&home, "stop", "a", "first", json!({"status":"completed"})).unwrap();
        run_event(&home, "stop", "A", "second", json!({"status":"completed"})).unwrap();
        let events = events(&home);
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .any(|event| event["session_id"] == "A" && event["message"] == "甲第一轮")
        );
        assert!(
            events
                .iter()
                .any(|event| event["session_id"] == "a" && event["message"] == "乙独立会话")
        );
        for entry in fs::read_dir(home.queue_path()).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        run_event(&home, "stop", "A", "first", json!({"status":"completed"})).unwrap();
        assert_eq!(queue::status(&home).unwrap().pending, 0);
    }

    #[test]
    fn failed_enqueue_reuses_the_prepared_event_identity() {
        let temp = tempdir().unwrap();
        let home = configured(temp.path(), true);
        run_event(
            &home,
            "after-agent-response",
            "session",
            "generation",
            json!({"text":"可重试正文"}),
        )
        .unwrap();
        fs::write(home.queue_path(), b"queue path temporarily obstructed").unwrap();
        assert!(
            run_event(
                &home,
                "stop",
                "session",
                "generation",
                json!({"status":"completed"})
            )
            .is_err()
        );
        let path = home
            .0
            .join(TURNS)
            .join(key(Some("session"), "conversation").unwrap())
            .join(key(Some("generation"), "generation").unwrap() + ".json");
        let Some(Turn::Publishing { id, .. }) = read_json::<Turn>(&path).unwrap() else {
            panic!("expected reserved identity")
        };
        fs::remove_file(home.queue_path()).unwrap();
        run_event(
            &home,
            "stop",
            "session",
            "generation",
            json!({"status":"completed"}),
        )
        .unwrap();
        let event = &events(&home)[0];
        assert_eq!(event["id"], id.to_string());
        assert_eq!(event["message"], "可重试正文");
    }

    #[cfg(windows)]
    #[test]
    fn long_windows_turn_paths_publish_the_exact_reply_once() {
        let temp = tempdir().unwrap();
        let home = configured(&temp.path().join("deep-collector".repeat(8)), true);
        let conversation = "77b4ef49-ea53-4afc-a69b-036122ebc19c";
        let generation = "42c65370-9a6b-48b6-8a9d-c3a498c081b7";
        let turn = home
            .0
            .join(TURNS)
            .join(key(Some(conversation), "conversation").unwrap())
            .join(key(Some(generation), "generation").unwrap() + ".json");
        assert!(turn.as_os_str().len() > 260);
        run_event(
            &home,
            "after-agent-response",
            conversation,
            generation,
            json!({"text":"真实长路径中文正文"}),
        )
        .unwrap();
        for _ in 0..2 {
            run_event(
                &home,
                "stop",
                conversation,
                generation,
                json!({"status":"completed"}),
            )
            .unwrap();
        }
        let queued = events(&home);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["message"], "真实长路径中文正文");
        assert!(matches!(
            read_json::<Turn>(&turn).unwrap(),
            Some(Turn::Finished)
        ));
    }

    #[test]
    fn forwarding_off_does_not_store_candidate_text() {
        let temp = tempdir().unwrap();
        let home = configured(temp.path(), false);
        run_event(
            &home,
            "after-agent-response",
            "session",
            "generation",
            json!({"text":"private fixture"}),
        )
        .unwrap();
        assert!(!home.0.join(TURNS).exists());
        run_event(
            &home,
            "stop",
            "session",
            "generation",
            json!({"status":"completed"}),
        )
        .unwrap();
        assert!(events(&home)[0]["message"].is_null());
    }

    #[test]
    fn prompt_handoff_deduplicates_without_storing_prompt_or_delivering() {
        let temp = tempdir().unwrap();
        let home = configured(temp.path(), true);
        let binding =
            Frontend::new("grok-build-desktop".into(), "Grok Build Desktop".into()).unwrap();
        let input = br#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"session","generation_id":"turn","prompt":"private prompt"}"#;
        for _ in 0..2 {
            capture(&home, Some(binding.clone()), PROMPT_EVENT, input.as_slice()).unwrap();
        }
        let staged = home.0.join("trace-v1/cursor-input-handoff");
        for file in fs::read_dir(staged).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "json") {
                assert!(!fs::read_to_string(path).unwrap().contains("private prompt"));
            }
        }
        assert_eq!(queue::status(&home).unwrap().pending, 0);
        assert_eq!(trace::flush_codex_tool_handoff(&home).unwrap(), 0);
        assert_eq!(trace::flush_cursor_input_handoff(&home).unwrap(), 2);
        assert_eq!(trace::flush_cursor_input_handoff(&home).unwrap(), 0);
        let rows = trace::recent(&home, Some("session"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "turn.input");
        assert_eq!(rows[0].native_event, "beforeSubmitPrompt");
        assert_eq!(rows[0].frontend.as_ref().unwrap().id(), binding.id());
        assert_eq!(rows[0].turn_id.as_deref(), Some("turn"));
        assert!(rows[0].collected_at_ms.is_some());
    }

    #[test]
    fn disabled_prompt_capture_preserves_terminal_delivery() {
        let temp = tempdir().unwrap();
        let home = configured(temp.path(), false);
        let binding = Frontend::new("cursor-cli".into(), "Cursor CLI".into()).unwrap();
        let edit = serde_json::from_value(json!({
            "revision": 0,
            "rules": [{
                "key": {"client": "cursor-cli", "source": "hook", "action": "turn.input"},
                "decision": {"capture": false, "notify": false}
            }]
        }))
        .unwrap();
        crate::capture_policy::apply(&home, edit).unwrap();
        let input = br#"{"hook_event_name":"beforeSubmitPrompt","conversation_id":"session","generation_id":"turn"}"#;
        let completed = br#"{"hook_event_name":"stop","conversation_id":"session","generation_id":"turn","status":"completed"}"#;
        capture(&home, Some(binding.clone()), PROMPT_EVENT, input.as_slice()).unwrap();
        capture(&home, Some(binding), "stop", completed.as_slice()).unwrap();
        assert_eq!(trace::flush_cursor_input_handoff(&home).unwrap(), 0);
        let rows = trace::recent(&home, Some("session"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "turn.completed");
        assert_eq!(queue::status(&home).unwrap().pending, 1);
    }

    #[test]
    fn compatibility_callbacks_link_trace_to_the_scoped_receipt() {
        for (frontend, client, silent) in [
            ("grok-build-desktop", "grok-desktop", true),
            ("cursor-cli", "cursor-cli", false),
        ] {
            let temp = tempdir().unwrap();
            let home = configured(temp.path(), false);
            let edit = serde_json::from_value(json!({
                "revision": 0,
                "rules": [{
                    "key": {"client": client, "source": "hook", "action": "turn.completed"},
                    "decision": {"capture": true, "notify": false, "silent": silent}
                }]
            }))
            .unwrap();
            crate::capture_policy::apply(&home, edit).unwrap();
            let binding = Frontend::new(frontend.into(), "Compatibility pilot".into()).unwrap();
            let emit = |name: &str, event: &str, turn: &str, status: Option<&str>| {
                let raw = serde_json::to_vec(&json!({
                    "hook_event_name": event, "text": "private fixture reply",
                    "conversation_id": "session", "generation_id": turn, "status": status
                }))
                .unwrap();
                capture(&home, Some(binding.clone()), name, raw.as_slice()).unwrap();
            };
            emit("after-agent-response", "afterAgentResponse", "ok", None);
            emit("stop", "stop", "ok", None);
            emit("stop", "stop", "ok", Some("completed"));
            emit("stop", "stop", "ok", Some("completed"));
            emit("stop", "stop", "failed", Some("error"));
            emit("stop", "stop", "aborted", Some("aborted"));
            emit("stop", "stop", "aborted", Some("completed"));
            let rows = trace::recent(&home, Some("session"), 30).unwrap();
            assert_eq!(rows.len(), 5);
            assert!(
                rows.iter()
                    .all(|row| row.frontend.as_ref().unwrap().id() == frontend)
            );
            assert!(
                !serde_json::to_string(&rows)
                    .unwrap()
                    .contains("private fixture")
            );
            let completed = rows
                .iter()
                .find(|row| row.kind == "turn.completed")
                .unwrap();
            assert_eq!(completed.turn_id.as_deref(), Some("ok"));
            assert!(rows.iter().any(|row| row.kind == "turn.failed"));
            assert!(rows.iter().any(|row| row.kind == "turn.cancelled"));
            assert!(rows.iter().any(|row| row.kind == "turn.stop_observed"));
            if silent {
                let pending = events(&home);
                assert_eq!(pending.len(), 1);
                assert_eq!(pending[0]["id"], completed.id.to_string());
                assert_eq!(pending[0]["silent"], true);
                assert!(pending[0]["message"].is_null());
            } else {
                assert_eq!(queue::status(&home).unwrap().pending, 0);
            }
        }
    }

    #[test]
    fn install_remove_preserves_unrelated_hooks() {
        let temp = tempdir().unwrap();
        let home = Home(temp.path().join("ainotify"));
        fs::create_dir_all(&home.0).unwrap();
        let path = temp.path().join(".cursor").join("hooks.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"version":1,"hooks":{"stop":[{"command":"other"}],"beforeSubmitPrompt":[{"command":"user-prompt-policy"}]}}"#,
        )
        .unwrap();
        let binary = temp.path().join("ai-notify-agent");
        let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        old["hooks"]["stop"]
            .as_array_mut()
            .unwrap()
            .push(json!({"command": command(&home, &binary, "stop", None).unwrap()}));
        old["hooks"]["afterAgentResponse"] = json!([
            {"command": command(&home, &binary, "after-agent-response", None).unwrap()},
        ]);
        write_hooks(&path, &old).unwrap();
        assert!(update(&path, &home, &binary, Action::Status).unwrap());
        assert!(update(&path, &home, &binary, Action::Install(None)).unwrap());
        let changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(changed["hooks"]["stop"].as_array().unwrap().len(), 2);
        assert_eq!(changed["hooks"]["beforeSubmitPrompt"][1]["timeout"], 2);
        assert_eq!(
            changed["hooks"]["afterAgentResponse"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(!update(&path, &home, &binary, Action::Remove).unwrap());
        let restored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(restored["hooks"]["stop"].as_array().unwrap().len(), 1);
        assert_eq!(
            restored["hooks"]["beforeSubmitPrompt"],
            json!([{"command":"user-prompt-policy"}])
        );
        assert!(restored["hooks"].get("afterAgentResponse").is_none());
    }
}
