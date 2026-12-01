use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    Config, Home, Tool,
    config::{is_loopback, private_dir, read_json, write_json},
    hooks::Frontend,
};

pub const HOOK_LIMIT: u64 = 4 * 1024 * 1024;
pub(crate) const BODY_LIMIT: usize = 128 * 1024;
const ACTIVITY_LIMIT: usize = 60;

#[derive(Deserialize)]
struct Hook {
    hook_event_name: String,
    cwd: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    last_assistant_message: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Event {
    schema_version: u32,
    id: Uuid,
    tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frontend: Option<Frontend>,
    kind: String,
    device_name: String,
    occurred_at_ms: i64,
    project: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    message: Option<String>,
    message_truncated: bool,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    relay: String,
    event: Event,
}

#[derive(Serialize, Deserialize)]
struct CaptureRecord {
    id: Uuid,
    occurred_at_ms: i64,
    queued: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    Acknowledged,
    Rejected,
}

#[derive(Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub id: Uuid,
    pub tool: String,
    pub frontend: Option<Frontend>,
    pub occurred_at_ms: i64,
    pub state: DeliveryState,
    pub acknowledged_at_ms: Option<i64>,
    pub error: Option<String>,
}

impl DeliveryRecord {
    fn queued(event: Event) -> Self {
        Self {
            id: event.id,
            tool: event.tool,
            frontend: event.frontend,
            occurred_at_ms: event.occurred_at_ms,
            state: DeliveryState::Queued,
            acknowledged_at_ms: None,
            error: None,
        }
    }
}

pub fn activity(home: &Home) -> Result<Vec<DeliveryRecord>> {
    let mut records = std::collections::HashMap::new();
    for (folder, state) in [
        (home.queue_path(), DeliveryState::Queued),
        (home.0.join("rejected"), DeliveryState::Rejected),
    ] {
        for path in files(&folder)?.into_iter().rev().take(ACTIVITY_LIMIT) {
            if let Ok(Some(pending)) = read_json::<Pending>(&path) {
                let mut record = DeliveryRecord::queued(pending.event);
                record.state = state;
                records.insert(record.id, record);
            }
        }
    }
    for path in files(&home.0.join("activity"))
        .unwrap_or_default()
        .into_iter()
        .rev()
        .take(ACTIVITY_LIMIT)
    {
        if let Ok(Some(record)) = read_json::<DeliveryRecord>(&path) {
            records.insert(record.id, record);
        }
    }
    let mut records: Vec<_> = records.into_values().collect();
    records.sort_unstable_by_key(|record| std::cmp::Reverse((record.occurred_at_ms, record.id)));
    records.truncate(ACTIVITY_LIMIT);
    Ok(records)
}

pub fn capture(
    home: &Home,
    tool: Tool,
    frontend: Option<Frontend>,
    input: impl Read,
) -> Result<Option<Uuid>> {
    capture_with_identity(home, tool, frontend, input, None)
}

pub(crate) fn capture_with_identity(
    home: &Home,
    tool: Tool,
    frontend: Option<Frontend>,
    input: impl Read,
    identity: Option<(Uuid, i64)>,
) -> Result<Option<Uuid>> {
    let Some(config) = Config::load(home)? else {
        return Ok(None);
    };
    let mut json = Vec::new();
    input.take(HOOK_LIMIT + 1).read_to_end(&mut json)?;
    if json.len() as u64 > HOOK_LIMIT {
        bail!("hook payload exceeded local input limit");
    }
    let json = json.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&json);
    let hook: Hook = serde_json::from_slice(json).context("invalid Stop hook payload")?;
    if hook.hook_event_name != "Stop" {
        return Ok(None);
    }
    let body = hook
        .last_assistant_message
        .filter(|text| config.include_message && !text.trim().is_empty());
    let truncated = body.as_ref().is_some_and(|body| body.len() > BODY_LIMIT);
    let codex_key = if identity.is_none() && matches!(tool, Tool::Codex) {
        codex_stop_key(hook.session_id.as_deref(), hook.turn_id.as_deref())
    } else {
        None
    };
    let (id, occurred_at_ms) =
        identity.unwrap_or_else(|| (codex_key.unwrap_or_else(Uuid::new_v4), now()));
    let event = Event {
        schema_version: 1,
        id,
        tool: tool.key().into(),
        frontend,
        kind: "turn.completed".into(),
        device_name: config.device_name,
        occurred_at_ms,
        project: hook
            .cwd
            .as_deref()
            .and_then(project_name)
            .map(|part| limit(part.into(), 512)),
        session_id: hook.session_id.map(|value| limit(value, 512)),
        turn_id: hook.turn_id.map(|value| limit(value, 512)),
        message: body.map(|text| limit(text, BODY_LIMIT)),
        message_truncated: truncated,
    };
    let id = match codex_key {
        Some(key) => enqueue_once(home, config.relay, event, key, "codex-stops")?,
        None if matches!(tool, Tool::OpenCode) && identity.is_some() => {
            enqueue_once(home, config.relay, event, id, "opencode-completions")?
        }
        None => enqueue(home, config.relay, event)?,
    };
    Ok(Some(id))
}

fn codex_stop_key(session: Option<&str>, turn: Option<&str>) -> Option<Uuid> {
    let session = session.filter(|id| !id.trim().is_empty())?;
    let turn = turn.filter(|id| !id.trim().is_empty())?;
    let identity = serde_json::json!(["ainotify:codex-stop", session, turn]).to_string();
    Some(Uuid::new_v5(&Uuid::NAMESPACE_OID, identity.as_bytes()))
}

fn import_queued_codex_stops(home: &Home, directory: &Path) -> Result<()> {
    let marker = directory.join("imported");
    if marker.try_exists()? {
        return Ok(());
    }
    for path in files(&home.queue_path())? {
        let Ok(Some(Pending { event, .. })) = read_json::<Pending>(&path) else {
            continue;
        };
        if event.tool != Tool::Codex.key() {
            continue;
        }
        if let Some(key) = codex_stop_key(event.session_id.as_deref(), event.turn_id.as_deref()) {
            let path = directory.join(format!("{key}.json"));
            if !path.try_exists()? {
                write_json(
                    &path,
                    &CaptureRecord {
                        id: event.id,
                        occurred_at_ms: event.occurred_at_ms,
                        queued: true,
                    },
                )?;
            }
        }
    }
    crate::config::atomic_write(&marker, b"")
}

fn enqueue_once(
    home: &Home,
    relay: String,
    mut event: Event,
    key: Uuid,
    scope: &str,
) -> Result<Uuid> {
    let directory = home.0.join(scope);
    private_dir(&directory)?;
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("capture.lock"))?;
    lease.lock().context("lock completion capture")?;
    if scope == "codex-stops" {
        import_queued_codex_stops(home, &directory)?;
    }
    let path = directory.join(format!("{key}.json"));
    let mut stop = match read_json::<CaptureRecord>(&path)? {
        Some(stop) => stop,
        None => {
            let stop = CaptureRecord {
                id: key,
                occurred_at_ms: event.occurred_at_ms,
                queued: false,
            };
            write_json(&path, &stop)?;
            stop
        }
    };
    if !stop.queued {
        event.id = stop.id;
        event.occurred_at_ms = stop.occurred_at_ms;
        // A retry after writing the spool can finish the reservation without replacing the reply.
        if !pending_path(home, &event).try_exists()? {
            enqueue(home, relay, event)?;
        }
        stop.queued = true;
        write_json(&path, &stop)?;
    }
    Ok(stop.id)
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum JobOutcome {
    Success,
    Failure,
}

pub fn complete_job(
    home: &Home,
    producer: String,
    job_id: String,
    outcome: JobOutcome,
    body: String,
) -> Result<Uuid> {
    let config = Config::load(home)?.context("AINotify is not configured")?;
    if job_id.is_empty() || job_id.len() > 512 || job_id.chars().any(char::is_control) {
        bail!("use a job ID of 1 to 512 bytes without control characters");
    }
    let label = match outcome {
        JobOutcome::Success => "Background job completed",
        JobOutcome::Failure => "Background job failed",
    };
    let namespace = serde_json::json!(["ainotify:background-job", producer, job_id]);
    let id = Uuid::new_v5(&Uuid::NAMESPACE_OID, namespace.to_string().as_bytes());
    let frontend = Frontend::new(producer, label.into())?;
    let body = (config.include_message && !body.trim().is_empty()).then_some(body);
    let event = Event {
        schema_version: 1,
        id,
        tool: "background-job".into(),
        frontend: Some(frontend),
        kind: "turn.completed".into(),
        device_name: config.device_name,
        occurred_at_ms: now(),
        project: None,
        session_id: Some(job_id),
        turn_id: None,
        message_truncated: body.as_ref().is_some_and(|text| text.len() > BODY_LIMIT),
        message: body.map(|body| limit(body, BODY_LIMIT)),
    };
    enqueue_once(home, config.relay, event, id, "background-completions")
}

pub fn test_event(home: &Home, message: String) -> Result<Uuid> {
    let config = Config::load(home)?.context("configure the relay first")?;
    let truncated = message.len() > BODY_LIMIT;
    enqueue(
        home,
        config.relay,
        Event {
            schema_version: 1,
            id: Uuid::new_v4(),
            tool: "manual".into(),
            frontend: None,
            kind: "test".into(),
            device_name: config.device_name,
            occurred_at_ms: now(),
            project: None,
            session_id: None,
            turn_id: None,
            message: Some(limit(message, BODY_LIMIT)),
            message_truncated: truncated,
        },
    )
}

fn pending_path(home: &Home, event: &Event) -> PathBuf {
    home.queue_path()
        .join(format!("{:016}-{}.json", event.occurred_at_ms, event.id))
}

fn enqueue(home: &Home, relay: String, event: Event) -> Result<Uuid> {
    let path = pending_path(home, &event);
    let id = event.id;
    write_json(&path, &Pending { relay, event })?;
    Ok(id)
}

fn project_name(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
}

pub(crate) fn limit(mut text: String, max: usize) -> String {
    if text.len() > max {
        let boundary = (max.saturating_sub(3)..=max)
            .rev()
            .find(|index| text.is_char_boundary(*index))
            .unwrap_or(0);
        text.truncate(boundary);
    }
    text
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Default, Deserialize, Serialize)]
pub struct Status {
    pub pending: usize,
    pub rejected: usize,
    pub last_sent_ms: Option<i64>,
    pub last_error: Option<String>,
}

pub fn status(home: &Home) -> Result<Status> {
    let mut status: Status = read_json(&home.status_path())?.unwrap_or_default();
    status.pending = files(&home.queue_path())?.len();
    status.rejected = files(&home.0.join("rejected"))?.len();
    Ok(status)
}

pub fn capture_error(home: &Home) {
    let _ = private_dir(&home.0);
    let _ = fs::write(
        home.0.join("hook-error.txt"),
        "Could not queue the Stop event. Run doctor to check the local settings and queue.\n",
    );
}

fn files(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err.into()),
    };
    let mut files = vec![];
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "json")
        {
            files.push(entry.path());
        }
    }
    files.sort_unstable();
    Ok(files)
}

pub struct Worker {
    home: Home,
    _lease: File,
}

impl Worker {
    pub fn acquire(home: Home) -> Result<Self> {
        private_dir(&home.0)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(home.0.join("sender.lock"))?;
        lock.try_lock()
            .context("a sender is already running for this data directory")?;
        Ok(Self { home, _lease: lock })
    }

    pub fn once(&self) -> Result<usize> {
        let mut status = status(&self.home)?;
        let Some(config) = Config::load(&self.home)? else {
            return Ok(0);
        };
        let token = config.token()?;
        let http = client(&config.relay);
        let mut sent = 0;
        let mut failure = None;
        for path in files(&self.home.queue_path())? {
            let Some(pending) = read_json::<Pending>(&path).unwrap_or(None) else {
                self.reject(&path)?;
                failure = Some("invalid local event moved to rejected".to_owned());
                continue;
            };
            if pending.relay != config.relay {
                failure = Some("events for a previous relay remain queued".to_owned());
                continue;
            }
            if sent >= 32 {
                break;
            }
            let request = http
                .post(format!("{}/v1/events", config.relay))
                .header("Authorization", format!("Bearer {token}"))
                .send_json(&pending.event);
            match request {
                Ok(response) if matches!(response.status().as_u16(), 200 | 201) => {
                    let confirmed = now();
                    let mut record = DeliveryRecord::queued(pending.event);
                    record.state = DeliveryState::Acknowledged;
                    record.acknowledged_at_ms = Some(confirmed);
                    // Local history is optional when the queue has already received a Relay response.
                    if let Err(error) = self.record_delivery(&path, &record) {
                        eprintln!("AINotify activity: {error:#}");
                    }
                    fs::remove_file(path)?;
                    sent += 1;
                    status.last_sent_ms = Some(confirmed);
                }
                Err(ureq::Error::StatusCode(code @ (400 | 409 | 413 | 415 | 422))) => {
                    let error = format!("relay rejected an event (HTTP {code})");
                    let mut record = DeliveryRecord::queued(pending.event);
                    record.state = DeliveryState::Rejected;
                    record.error = Some(error.clone());
                    // Local history is optional when the queue has already received a Relay response.
                    if let Err(error) = self.record_delivery(&path, &record) {
                        eprintln!("AINotify activity: {error:#}");
                    }
                    self.reject(&path)?;
                    failure = Some(error);
                }
                Err(ureq::Error::StatusCode(code)) => {
                    failure = Some(format!("relay returned HTTP {code}; events remain queued"));
                    break;
                }
                _ => {
                    failure = Some("relay not reachable; events remain queued".to_owned());
                    break;
                }
            }
        }
        if sent > 0 || failure.is_some() {
            status.last_error = failure;
            write_json(&self.home.status_path(), &status)?;
        }
        Ok(sent)
    }

    pub fn run(self) -> ! {
        loop {
            if let Err(error) = self.once() {
                eprintln!("AINotify sender: {error}");
            }
            thread::sleep(Duration::from_secs(3));
        }
    }

    fn reject(&self, path: &Path) -> Result<()> {
        let folder = self.home.0.join("rejected");
        private_dir(&folder)?;
        fs::rename(
            path,
            folder.join(path.file_name().context("missing queue filename")?),
        )?;
        Ok(())
    }
    fn record_delivery(&self, path: &Path, record: &DeliveryRecord) -> Result<()> {
        let folder = self.home.0.join("activity");
        write_json(
            &folder.join(path.file_name().context("missing queue filename")?),
            record,
        )?;
        let saved = files(&folder)?;
        let excess = saved.len().saturating_sub(ACTIVITY_LIMIT);
        for expired in saved.into_iter().take(excess) {
            let _ = fs::remove_file(expired);
        }
        Ok(())
    }
}

pub fn check_connection(config: &Config) -> Result<String> {
    #[derive(Deserialize)]
    struct Identity {
        device_id: String,
    }
    let mut result = client(&config.relay)
        .get(format!("{}/v1/writer/status", config.relay))
        .header("Authorization", format!("Bearer {}", config.token()?))
        .call()
        .context("cannot connect to the relay with this writer token")?;
    if result.status().as_u16() != 200 {
        bail!("unexpected relay response");
    }
    Ok(result.body_mut().read_json::<Identity>()?.device_id)
}

fn client(relay: &str) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .max_redirects(0);
    if url::Url::parse(relay).is_ok_and(|url| is_loopback(&url)) {
        builder = builder.proxy(None);
    }
    builder.build().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_replays_are_deduplicated_before_and_after_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().into());
        Config::new(
            "PC",
            "http://127.0.0.1:8787",
            "fixture-local-writer-token",
            true,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        let mut payload = serde_json::json!({
            "hook_event_name": "Stop", "session_id": "session", "turn_id": "turn",
            "last_assistant_message": "相同正文"
        });
        let raw = payload.to_string();
        let ids = std::thread::scope(|scope| {
            (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        capture(&home, Tool::Codex, None, raw.as_bytes())
                            .unwrap()
                            .unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(ids.iter().all(|id| *id == ids[0]));
        let queued = files(&home.queue_path()).unwrap();
        assert_eq!(queued.len(), 1);
        let event = read_json::<Pending>(&queued[0]).unwrap().unwrap().event;
        assert_eq!(event.message.as_deref(), Some("相同正文"));
        fs::remove_file(&queued[0]).unwrap();
        let tagged = Frontend::new("codex-cli".into(), "Codex CLI".into()).unwrap();
        assert_eq!(
            capture(&home, Tool::Codex, Some(tagged), raw.as_bytes()).unwrap(),
            Some(ids[0])
        );
        assert!(files(&home.queue_path()).unwrap().is_empty());

        payload["turn_id"] = serde_json::json!("another-turn");
        let next = capture(&home, Tool::Codex, None, payload.to_string().as_bytes()).unwrap();
        assert_ne!(next, Some(ids[0]));
        payload["session_id"] = serde_json::json!("another-session");
        let other = capture(&home, Tool::Codex, None, payload.to_string().as_bytes()).unwrap();
        assert_ne!(other, next);
        assert_eq!(files(&home.queue_path()).unwrap().len(), 2);

        // An older callback without a turn ID might represent a distinct turn.
        payload["turn_id"] = serde_json::Value::Null;
        let older = payload.to_string();
        let first = capture(&home, Tool::Codex, None, older.as_bytes()).unwrap();
        assert_ne!(
            capture(&home, Tool::Codex, None, older.as_bytes()).unwrap(),
            first
        );
    }

    #[test]
    fn codex_imports_the_original_identity_of_queued_legacy_events() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().into());
        Config::new(
            "PC",
            "http://127.0.0.1:8787",
            "fixture-local-writer-token",
            true,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        let payload =
            br#"{"hook_event_name":"Stop","session_id":"old-session","turn_id":"old-turn"}"#;
        let old = Uuid::new_v4();
        capture_with_identity(&home, Tool::Codex, None, &payload[..], Some((old, 100))).unwrap();
        assert_eq!(
            capture(&home, Tool::Codex, None, &payload[..]).unwrap(),
            Some(old)
        );
        let queued = files(&home.queue_path()).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(
            read_json::<Pending>(&queued[0]).unwrap().unwrap().event.id,
            old
        );
    }

    #[test]
    fn stop_capture_preserves_the_reply_and_excludes_subagents() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home(temp.path().into());
        Config::new(
            "PC",
            "http://127.0.0.1:8787",
            "sample-local-writer-token-value",
            true,
        )
        .unwrap()
        .save(&home)
        .unwrap();
        let message = "UTF-8 最后消息\n".repeat(36);
        let payload = serde_json::json!({
            "hook_event_name": "Stop",
            "cwd": "C:\\Dev\\项目",
            "session_id": "session-1",
            "turn_id": "turn-2",
            "last_assistant_message": message,
            "prompt": "ignored",
        });
        capture(&home, Tool::Codex, None, payload.to_string().as_bytes())
            .unwrap()
            .unwrap();
        let queued = files(&home.queue_path()).unwrap();
        let stored = read_json::<Pending>(&queued[0]).unwrap().unwrap().event;
        assert_eq!(stored.project.as_deref(), Some("项目"));
        assert_eq!(stored.message.as_deref(), Some(message.as_str()));
        assert!(!fs::read_to_string(&queued[0]).unwrap().contains("prompt"));
        let records = activity(&home).unwrap();
        assert_eq!(records[0].id, stored.id);
        assert!(
            !serde_json::to_string(&records)
                .unwrap()
                .contains("最后消息")
        );
        let subagent = br#"{"hook_event_name":"SubagentStop"}"#;
        assert!(
            capture(&home, Tool::ClaudeCode, None, &subagent[..])
                .unwrap()
                .is_none()
        );
    }
}
