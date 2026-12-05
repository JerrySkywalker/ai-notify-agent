use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    Config, Home, Tool,
    capture_catalog::Source,
    capture_policy::{Delivery, Policy},
    config::{is_loopback, private_dir, read_json, write_json},
    hooks::Frontend,
    trace::{self, TraceEvent},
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    silent: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    silent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_capture: Option<bool>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub occurred_at_ms: i64,
    pub state: DeliveryState,
    pub acknowledged_at_ms: Option<i64>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub silent: bool,
}

impl DeliveryRecord {
    fn queued(event: Event) -> Self {
        Self {
            id: event.id,
            tool: event.tool,
            frontend: event.frontend,
            session_id: event.session_id,
            turn_id: event.turn_id,
            occurred_at_ms: event.occurred_at_ms,
            state: DeliveryState::Queued,
            acknowledged_at_ms: None,
            error: None,
            silent: event.silent,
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
    let hook: Hook = read_hook_input(input).context("invalid Stop hook payload")?;
    if hook.hook_event_name != "Stop" {
        return Ok(None);
    }
    let body = hook
        .last_assistant_message
        .filter(|text| config.include_message && !text.trim().is_empty());
    let (message, message_truncated) = forwarded_body(body, config.summary_only);
    let codex_key = if identity.is_none() && matches!(tool, Tool::Codex) {
        codex_stop_key(hook.session_id.as_deref(), hook.turn_id.as_deref())
    } else {
        None
    };
    let (id, occurred_at_ms) =
        identity.unwrap_or_else(|| (codex_key.unwrap_or_else(Uuid::new_v4), now()));
    let silent = if let Some(frontend) = &frontend {
        let client = match tool {
            Tool::GrokBuild => crate::grok::policy_client_id(frontend.id()),
            Tool::CursorIde => crate::cursor::policy_client_id(frontend.id()),
            _ => frontend.id(),
        };
        crate::capture_policy::Policy::load(home)?.silent_completion(client)
    } else {
        false
    };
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
        message,
        message_truncated,
        silent,
    };
    let id = match codex_key {
        Some(key) => enqueue_once(home, config.relay, event, key, "codex-stops")?,
        None if matches!(tool, Tool::OpenCode) && identity.is_some() => {
            enqueue_once(home, config.relay, event, id, "opencode-completions")?
        }
        None if matches!(
            tool,
            Tool::AgyCli | Tool::GrokBuild | Tool::CopilotCli | Tool::CursorIde
        ) && identity.is_some() =>
        {
            enqueue_once(home, config.relay, event, id, "terminal-completions")?
        }
        None => enqueue(home, config.relay, event)?,
    };
    Ok(Some(id))
}

pub(crate) struct ProviderCompletion<'a> {
    pub tool: Tool,
    pub frontend: Frontend,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub cwd: Option<&'a str>,
    pub id: Uuid,
    pub occurred_at_ms: i64,
}

pub(crate) fn capture_provider_completion(
    home: &Home,
    completion: ProviderCompletion<'_>,
) -> Result<()> {
    let ProviderCompletion {
        tool,
        frontend,
        session_id,
        turn_id,
        cwd,
        id,
        occurred_at_ms,
    } = completion;
    let (native_event, source) = match tool {
        Tool::AgyCli => ("Stop", "agy-native-hook"),
        Tool::CopilotCli => ("agentStop", "copilot-native-hook"),
        _ => bail!("unsupported provider completion callback"),
    };
    let policy = Policy::load(home)?;
    let client = tool.key();
    let decision = policy.decision(client, Source::Hook, "turn.completed");
    let delivery = decision
        .capture
        .then(|| policy.delivery(client, decision))
        .flatten();
    let config = Config::load(home)?;
    let session_id = limit(session_id, 512);

    let relay = config
        .as_ref()
        .filter(|_| delivery.is_some())
        .map(|config| config.relay.clone());
    let event = Event {
        schema_version: 1,
        id,
        tool: client.into(),
        frontend: Some(frontend.clone()),
        kind: "turn.completed".into(),
        device_name: config.map(|config| config.device_name).unwrap_or_default(),
        occurred_at_ms,
        project: cwd
            .and_then(project_name)
            .map(|name| limit(name.into(), 512)),
        session_id: Some(session_id.clone()),
        turn_id: turn_id.clone(),
        message: None,
        message_truncated: false,
        silent: delivery == Some(Delivery::Silent),
    };
    let record = reserve_and_enqueue(
        home,
        relay,
        event,
        id,
        "terminal-completions",
        Some(decision.capture),
    )?;
    if !decision.capture || record.provider_capture == Some(false) {
        return Ok(());
    }

    // The hook and ACP identify turns differently. Keep the observation distinct from an ACP terminal.
    let event = TraceEvent {
        schema_version: 1,
        id,
        tool: client.into(),
        frontend: Some(frontend),
        kind: "turn.completion_hook_observed".into(),
        native_event: native_event.into(),
        source: Some(source.into()),
        frontend_basis: Some("explicit_binding".into()),
        observed_at_ms: record.occurred_at_ms,
        collected_at_ms: Some(now()),
        session_id,
        turn_id,
        model: None,
        tool_name: None,
        call_id: None,
        agent_id: None,
        agent_type: None,
        status: None,
        model_metric: None,
    };
    trace::retry_hook_write(Instant::now() + Duration::from_millis(150), || {
        if !trace::store_path(home).is_file() {
            trace::prepare(home)?;
        }
        trace::insert(&trace::writable(home)?, &event).map(|_| ())
    })
}

pub(crate) fn queue_confirmed_turn(
    home: &Home,
    tool: Tool,
    frontend: Option<Frontend>,
    session: String,
    turn: String,
    occurred_at_ms: i64,
    silent: bool,
) -> Result<bool> {
    let Some(config) = Config::load(home)? else {
        return Ok(false);
    };
    let (id, namespace) = match tool {
        Tool::Codex => (
            codex_stop_key(Some(&session), Some(&turn))
                .context("confirmed Codex turn has no identity")?,
            "codex-stops",
        ),
        Tool::OpenCode => (
            crate::opencode::completion_id(&session, &turn),
            "opencode-completions",
        ),
        _ => anyhow::bail!("unsupported confirmed trace tool"),
    };
    let event = Event {
        schema_version: 1,
        id,
        tool: tool.key().into(),
        frontend,
        kind: "turn.completed".into(),
        device_name: config.device_name,
        occurred_at_ms,
        project: None,
        session_id: Some(session),
        turn_id: Some(turn),
        message: None,
        message_truncated: false,
        silent,
    };
    enqueue_once(home, config.relay, event, id, namespace)?;
    Ok(true)
}

pub(crate) fn read_hook_input<T: serde::de::DeserializeOwned>(input: impl Read) -> Result<T> {
    let bytes = read_hook_bytes(input)?;
    Ok(serde_json::from_slice(hook_json(&bytes))?)
}

pub(crate) fn read_hook_bytes(input: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(HOOK_LIMIT + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= HOOK_LIMIT,
        "hook payload exceeded local input limit"
    );
    Ok(bytes)
}

pub(crate) fn hook_json(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes)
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
                        silent: Some(event.silent),
                        provider_capture: None,
                    },
                )?;
            }
        }
    }
    crate::config::atomic_write(&marker, b"")
}

fn enqueue_once(home: &Home, relay: String, event: Event, key: Uuid, scope: &str) -> Result<Uuid> {
    Ok(reserve_and_enqueue(home, Some(relay), event, key, scope, None)?.id)
}

fn reserve_and_enqueue(
    home: &Home,
    relay: Option<String>,
    mut event: Event,
    key: Uuid,
    scope: &str,
    provider_capture: Option<bool>,
) -> Result<CaptureRecord> {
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
                queued: relay.is_none(),
                silent: Some(event.silent),
                provider_capture,
            };
            write_json(&path, &stop)?;
            stop
        }
    };
    if !stop.queued {
        event.id = stop.id;
        event.occurred_at_ms = stop.occurred_at_ms;
        // A locally handled callback is also settled, so replaying it cannot deliver later.
        if let Some(relay) = relay {
            event.silent = stop.silent.unwrap_or(event.silent);
            let pending = pending_path(home, &event);
            let old_mode_exists = stop.silent.is_none()
                && pending
                    .with_extension(if event.silent { "json" } else { "silent" })
                    .try_exists()?;
            // A retry can finish the reservation without replacing an already persisted event.
            if !pending.try_exists()? && !old_mode_exists {
                enqueue(home, relay, event)?;
            }
        }
        stop.queued = true;
        write_json(&path, &stop)?;
    }
    Ok(stop)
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
    let (message, message_truncated) = forwarded_body(body, config.summary_only);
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
        message_truncated,
        message,
        silent: false,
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
            silent: false,
        },
    )
}

fn pending_path(home: &Home, event: &Event) -> PathBuf {
    // Earlier Agents scan only .json during a rollback.
    let extension = if event.silent { "silent" } else { "json" };
    home.queue_path().join(format!(
        "{:016}-{}.{extension}",
        event.occurred_at_ms, event.id
    ))
}

fn enqueue(home: &Home, relay: String, event: Event) -> Result<Uuid> {
    let path = pending_path(home, &event);
    let id = event.id;
    let pending = Pending { relay, event };
    if let Some(limit) = spool_limit()? {
        let _lease = spool_lease(home)?;
        let bytes = serde_json::to_vec_pretty(&pending)?;
        if usage(&files(&home.queue_path())?)?
            + usage(&files(&home.0.join("rejected"))?)?
            + bytes.len() as u64
            > limit
        {
            bail!("local spool is full; queued and rejected events were kept");
        }
        crate::config::atomic_write(&path, &bytes)?;
    } else {
        write_json(&path, &pending)?;
    }
    Ok(id)
}

fn spool_limit() -> Result<Option<u64>> {
    let Some(raw) = std::env::var_os("AINOTIFY_MAX_SPOOL_BYTES") else {
        return Ok(None);
    };
    let value = raw
        .to_str()
        .unwrap_or("")
        .parse::<u64>()
        .context("invalid AINOTIFY_MAX_SPOOL_BYTES")?;
    anyhow::ensure!(
        value >= 4096,
        "AINOTIFY_MAX_SPOOL_BYTES must be at least 4096"
    );
    Ok(Some(value))
}

fn spool_lease(home: &Home) -> Result<File> {
    private_dir(&home.0)?;
    let lease = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.0.join("spool.lock"))?;
    lease.lock()?;
    Ok(lease)
}

fn usage(paths: &[PathBuf]) -> Result<u64> {
    paths
        .iter()
        .try_fold(0_u64, |count, path| match fs::metadata(path) {
            Ok(file) => Ok(count.saturating_add(file.len())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(count),
            Err(err) => Err(err.into()),
        })
}

pub fn resolve_rejected(home: &Home, id: Uuid, retry: bool) -> Result<()> {
    let _lease = spool_lease(home)?;
    let suffix = format!("-{id}");
    let path = files(&home.0.join("rejected"))?
        .into_iter()
        .find(|file| {
            file.file_stem()
                .and_then(|v| v.to_str())
                .is_some_and(|v| v.ends_with(&suffix))
        })
        .context("no rejected event with that ID")?;
    if retry {
        let pending = read_json::<Pending>(&path)?.context("invalid rejected event")?;
        let configured = Config::load(home)?.context("configure a Relay first")?;
        anyhow::ensure!(
            pending.relay == configured.relay,
            "event belongs to a different Relay"
        );
        private_dir(&home.queue_path())?;
        fs::hard_link(&path, pending_path(home, &pending.event))
            .context("restore rejected event to spool")?;
    }
    fs::remove_file(path)?;
    Ok(())
}

fn project_name(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
}

fn forwarded_body(body: Option<String>, summary_only: bool) -> (Option<String>, bool) {
    let Some(mut body) = body else {
        return (None, false);
    };
    if summary_only {
        let mut preview = body
            .split_whitespace()
            .flat_map(|word| word.chars().chain([' ']));
        let mut summary: String = preview.by_ref().take(240).collect();
        let truncated = preview.any(|character| !character.is_whitespace());
        summary.truncate(summary.trim_end().len());
        return (Some(summary), truncated);
    }
    let truncated = body.len() > BODY_LIMIT;
    if truncated {
        body = limit(body, BODY_LIMIT);
    }
    (Some(body), truncated)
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
#[serde(default)]
pub struct Status {
    pub pending: usize,
    pub rejected: usize,
    pub last_sent_ms: Option<i64>,
    pub last_error: Option<String>,
    pub pending_bytes: u64,
    pub rejected_bytes: u64,
    pub limit_bytes: Option<u64>,
}

pub fn status(home: &Home) -> Result<Status> {
    let mut status: Status = read_json(&home.status_path())?.unwrap_or_default();
    let pending = files(&home.queue_path())?;
    let rejected = files(&home.0.join("rejected"))?;
    status.pending = pending.len();
    status.rejected = rejected.len();
    status.pending_bytes = usage(&pending)?;
    status.rejected_bytes = usage(&rejected)?;
    status.limit_bytes = spool_limit()?;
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
        if entry.file_type()?.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "json" || ext == "silent")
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
        if crate::trace_details::expire(&self.home).is_err() {
            eprintln!("AINotify trace: local detail expiry will retry");
        }
        if crate::trace::queue_confirmed_turns(&self.home).is_err() {
            eprintln!("AINotify trace: confirmed turns remain pending");
        }
        let mut status = status(&self.home)?;
        let Some(config) = Config::load(&self.home)? else {
            return Ok(0);
        };
        let token = config.token()?;
        let http = client(&config.relay);
        let mut sent = 0;
        let mut failure = None;
        let mut silent_unsupported = false;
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
            if silent_unsupported && pending.event.silent {
                continue;
            }
            let endpoint = if pending.event.silent {
                "v1/events/silent"
            } else {
                "v1/events"
            };
            let mut response = match http
                .post(format!("{}/{endpoint}", config.relay))
                .config()
                .http_status_as_error(false)
                .build()
                .header("Authorization", format!("Bearer {token}"))
                .send_json(&pending.event)
            {
                Ok(response) => response,
                Err(_) => {
                    failure = Some("relay not reachable; events remain queued".to_owned());
                    break;
                }
            };
            let code = response.status().as_u16();
            // Older Relays used 507 for this individual event limit. Other 507s can recover.
            let legacy_payload_budget = code == 507
                && response
                    .body_mut()
                    .with_config()
                    .limit(1024)
                    .read_json::<serde_json::Value>()
                    .is_ok_and(|body| body["error"] == "event exceeds stored payload budget");
            match code {
                200 | 201 => {
                    if pending.event.silent
                        && !response
                            .body_mut()
                            .with_config()
                            .limit(1024)
                            .read_json::<serde_json::Value>()
                            .is_ok_and(|body| body["id"] == pending.event.id.to_string())
                    {
                        failure = Some(
                            "relay did not acknowledge the silent event; it remains queued"
                                .to_owned(),
                        );
                        continue;
                    }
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
                code if legacy_payload_budget || matches!(code, 400 | 409 | 413 | 415 | 422) => {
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
                404 | 405 | 501 if pending.event.silent => {
                    failure = Some(
                        "relay does not support silent sync; silent events remain queued"
                            .to_owned(),
                    );
                    silent_unsupported = true;
                }
                _ => {
                    failure = Some(format!("relay returned HTTP {code}; events remain queued"));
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

#[derive(Deserialize, Serialize)]
pub struct EnrollmentInvitation {
    pub code: String,
    pub expires_at_ms: i64,
}

pub fn create_phone_invitation(
    config: &Config,
    admin: &str,
    inbox: bool,
) -> Result<EnrollmentInvitation> {
    if !(24..=512).contains(&admin.len()) || !admin.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("enter a valid Relay enrollment administrator token");
    }
    let mut response = client(&config.relay)
        .post(format!("{}/v1/enrollment/invitations", config.relay))
        .header("Authorization", format!("Bearer {admin}"))
        .send_json(serde_json::json!({"role": if inbox { "inbox" } else { "reader" }}))
        .map_err(|error| match error {
            ureq::Error::StatusCode(status) => {
                anyhow::anyhow!("Relay enrollment failed (HTTP {status})")
            }
            _ => anyhow::anyhow!("Relay enrollment endpoint is unreachable"),
        })?;
    let invitation = response
        .body_mut()
        .with_config()
        .limit(4096)
        .read_json::<EnrollmentInvitation>()?;
    if invitation.code.len() != 64 || !invitation.code.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("Relay returned an invalid invitation");
    }
    Ok(invitation)
}

pub type RelayManagementPayload = serde_json::Value;

#[derive(Debug)]
pub struct RelayManagementHttpError(pub u16);

impl std::fmt::Display for RelayManagementHttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Relay management HTTP {}", self.0)
    }
}

impl std::error::Error for RelayManagementHttpError {}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum RelayManagement {
    Read,
    Preview { payload: RelayManagementPayload },
    Save { payload: RelayManagementPayload },
    Devices,
    Revoke { id: Uuid },
}

pub fn manage_relay(
    config: &Config,
    admin: &str,
    action: RelayManagement,
) -> Result<RelayManagementPayload> {
    if !(24..=512).contains(&admin.len()) || !admin.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("enter a valid Relay management token");
    }
    let url = format!("{}/v1/admin", config.relay);
    let authorization = format!("Bearer {admin}");
    let agent = client(&config.relay);
    let response = match action {
        RelayManagement::Read => agent
            .get(format!("{url}/settings"))
            .header("Authorization", &authorization)
            .call(),
        RelayManagement::Preview { payload } => agent
            .post(format!("{url}/settings/preview"))
            .header("Authorization", &authorization)
            .send_json(payload),
        RelayManagement::Save { payload } => agent
            .put(format!("{url}/settings"))
            .header("Authorization", &authorization)
            .send_json(payload),
        RelayManagement::Devices => agent
            .get(format!("{url}/devices"))
            .header("Authorization", &authorization)
            .call(),
        RelayManagement::Revoke { id } => agent
            .post(format!("{url}/devices/{id}/revoke"))
            .header("Authorization", &authorization)
            .send_empty(),
    };
    let mut response = response.map_err(|error| match error {
        ureq::Error::StatusCode(status) => RelayManagementHttpError(status).into(),
        _ => anyhow::anyhow!("Relay management endpoint is unreachable"),
    })?;
    Ok(response
        .body_mut()
        .with_config()
        .limit(128 * 1024)
        .read_json()?)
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
    fn provider_native_hooks_obey_delivery_mode_and_keep_settled_replays_local() {
        use serde_json::json;

        for tool in [Tool::AgyCli, Tool::CopilotCli] {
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
            let configure = |revision, capture, notify, silent| {
                let edit = serde_json::from_value(json!({
                    "revision": revision,
                    "rules": [{
                        "key": {"client": tool.key(), "source": "hook", "action": "turn.completed"},
                        "decision": {"capture": capture, "notify": notify, "silent": silent, "details": false}
                    }]
                }))
                .unwrap();
                crate::capture_policy::apply(&home, edit).unwrap();
            };
            let timestamp = now();
            let emit = |session| match tool {
                Tool::AgyCli => {
                    let start = json!({
                        "hookEventName": "PreInvocation", "conversationId": session,
                        "invocationNum": 0, "initialNumSteps": 7
                    });
                    let stop = json!({
                        "hookEventName": "Stop", "conversationId": session,
                        "fullyIdle": true, "terminationReason": "NO_TOOL_CALL"
                    });
                    crate::agy::capture(
                        &home,
                        None,
                        "pre-invocation",
                        start.to_string().as_bytes(),
                    )
                    .unwrap();
                    crate::agy::capture(&home, None, "stop", stop.to_string().as_bytes()).unwrap();
                }
                Tool::CopilotCli => {
                    let stop = json!({
                        "sessionId": session, "timestamp": timestamp,
                        "stopReason": "end_turn", "stop_hook_active": false
                    });
                    crate::copilot::capture(&home, None, stop.to_string().as_bytes()).unwrap();
                }
                _ => unreachable!(),
            };

            emit("default-notify");
            configure(0, true, false, false);
            emit("local-only");
            configure(1, true, false, true);
            emit("silent");
            configure(2, false, false, false);
            emit("capture-off");
            configure(3, true, true, false);
            emit("default-notify");
            emit("local-only");
            emit("silent");
            emit("capture-off");

            let queued = files(&home.queue_path()).unwrap();
            assert_eq!(queued.len(), 2);
            let events: Vec<_> = queued
                .iter()
                .map(|file| read_json::<Pending>(file).unwrap().unwrap().event)
                .collect();
            assert!(events.iter().any(|event| event.session_id.as_deref()
                == Some("default-notify")
                && !event.silent));
            assert!(
                events
                    .iter()
                    .any(|event| event.session_id.as_deref() == Some("silent") && event.silent)
            );
            assert!(events.iter().all(|event| event.message.is_none()));
            let local = trace::recent(&home, None, 20).unwrap();
            assert_eq!(local.len(), 3);
            assert!(
                local
                    .iter()
                    .all(|entry| entry.kind == "turn.completion_hook_observed")
            );
            assert!(local.iter().any(|entry| entry.session_id == "local-only"));
            assert!(!local.iter().any(|entry| entry.session_id == "capture-off"));
        }
    }

    #[test]
    fn silent_completion_retry_preserves_the_original_spool_mode() {
        use serde_json::json;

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
        let edit = serde_json::from_value(json!({
            "revision": 0,
            "rules": [{
                "key": {"client":"copilot-cli", "source":"hook", "action":"turn.completed"},
                "decision":{"capture":true,"notify":false,"silent":true,"details":false}
            }]
        }))
        .unwrap();
        crate::capture_policy::apply(&home, edit).unwrap();
        let callback = json!({
            "sessionId":"interrupted-reservation","timestamp":now(),"stopReason":"end_turn"
        })
        .to_string();
        crate::copilot::capture(&home, None, callback.as_bytes()).unwrap();
        let ledger = files(&home.0.join("terminal-completions")).unwrap();
        let receipt = ledger
            .iter()
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        let mut state = read_json::<CaptureRecord>(receipt).unwrap().unwrap();
        assert_eq!(state.silent, Some(true));
        state.queued = false;
        write_json(receipt, &state).unwrap();

        let default = serde_json::from_value(json!({"revision":1,"rules":[]})).unwrap();
        crate::capture_policy::apply(&home, default).unwrap();
        crate::copilot::capture(&home, None, callback.as_bytes()).unwrap();
        let queued = files(&home.queue_path()).unwrap();
        assert_eq!(queued.len(), 1);
        assert!(queued[0].extension().is_some_and(|ext| ext == "silent"));
    }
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
            "cwd": "C:\\Example\\项目",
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
