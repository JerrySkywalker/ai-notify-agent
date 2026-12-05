use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use ai_notify_agent::{
    Config, Home, Tool, capture_policy, codex_lifecycle, codex_passive, config,
    hooks::{self, Action},
    queue, trace_details, trace_query,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tauri::State;

pub struct Collector {
    pub home: Home,
    pub binary: PathBuf,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Appearance {
    pub language: usize,
    pub theme: usize,
    pub accent: usize,
}

impl Appearance {
    pub fn load(home: &Home) -> Result<Self> {
        let value: Self = config::read_desktop_appearance(home)?.unwrap_or_default();
        Ok(Self {
            language: value.language.min(2),
            theme: value.theme.min(3),
            accent: value.accent.min(2),
        })
    }

    pub fn chinese(self) -> bool {
        self.language == 2
            || (self.language == 0
                && sys_locale::get_locale().is_some_and(|locale| {
                    locale
                        .split(['-', '_'])
                        .next()
                        .is_some_and(|lang| lang.eq_ignore_ascii_case("zh"))
                }))
    }
}

#[derive(Serialize)]
pub struct Connection {
    device_name: String,
    relay: String,
    include_message: bool,
    summary_only: bool,
}

impl From<Config> for Connection {
    fn from(config: Config) -> Self {
        Self {
            device_name: config.device_name,
            relay: config.relay,
            include_message: config.include_message,
            summary_only: config.summary_only,
        }
    }
}

#[derive(Deserialize)]
pub struct ConnectionInput {
    device_name: String,
    relay: String,
    include_message: bool,
    #[serde(default)]
    summary_only: bool,
    token: String,
}

#[derive(Serialize)]
pub struct Snapshot {
    connection: Option<Connection>,
    status: queue::Status,
    activity: Vec<queue::DeliveryRecord>,
    capture_error: bool,
    appearance: Appearance,
}

#[derive(Serialize)]
pub struct HookStatus {
    tool: &'static str,
    path: Option<PathBuf>,
    installed: Option<bool>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookAction {
    Install,
    Remove,
}

#[derive(Serialize)]
pub struct ConnectionCheck {
    device_id: String,
    checked_at_ms: u64,
}

type Reply<T> = std::result::Result<T, String>;

#[tauri::command]
pub async fn codex_passive_status(collector: State<'_, Collector>) -> Reply<codex_passive::Status> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || codex_passive::status(&home))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn codex_passive_set(
    collector: State<'_, Collector>,
    enabled: bool,
) -> Reply<codex_passive::Status> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || {
            if enabled {
                codex_passive::enable(&home, None)
            } else {
                codex_passive::disable(&home)
            }
        })
        .await
        .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn codex_shared_hooks(
    collector: State<'_, Collector>,
    operation: codex_lifecycle::Operation,
    session_logs: Option<bool>,
) -> Reply<codex_lifecycle::SharedProfile> {
    let home = collector.home.clone();
    let binary = collector.binary.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || {
            codex_lifecycle::user_shared_profile(&home, &binary, operation, session_logs)
        })
        .await
        .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_clients(collector: State<'_, Collector>) -> Reply<Vec<trace_query::Client>> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || trace_query::clients(&home))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_sessions(
    collector: State<'_, Collector>,
    scope: trace_query::Scope,
    search: String,
) -> Reply<trace_query::Sessions> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || trace_query::sessions(&home, &scope, &search))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_window(
    collector: State<'_, Collector>,
    query: trace_query::WindowRequest,
) -> Reply<trace_query::Window> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || trace_query::window(&home, &query))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_turn_anchor(
    collector: State<'_, Collector>,
    scope: trace_query::Scope,
    turn: Option<String>,
    delivery_id: Option<String>,
) -> Reply<Option<i64>> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || {
            trace_query::turn_anchor(&home, &scope, turn.as_deref(), delivery_id.as_deref())
        })
        .await
        .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_local_detail(
    collector: State<'_, Collector>,
    id: String,
) -> Reply<Option<trace_details::Preview>> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || trace_details::read(&home, &id))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_detail_preferences(
    collector: State<'_, Collector>,
    preferences: Option<trace_details::Preferences>,
) -> Reply<trace_details::Preferences> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || match preferences {
            Some(prefs) => trace_details::save(&home, prefs),
            None => trace_details::preferences(&home),
        })
        .await
        .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn trace_clear_details(collector: State<'_, Collector>) -> Reply<usize> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || trace_details::clear(&home))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn capture_configuration(
    collector: State<'_, Collector>,
) -> Reply<capture_policy::Configuration> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || capture_policy::configuration(&home))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn capture_preview(
    collector: State<'_, Collector>,
    edit: capture_policy::Edit,
) -> Reply<Vec<capture_policy::Change>> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || capture_policy::preview(&home, edit))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn capture_apply(
    collector: State<'_, Collector>,
    edit: capture_policy::Edit,
) -> Reply<capture_policy::State> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || capture_policy::apply(&home, edit))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn capture_rollback(
    collector: State<'_, Collector>,
    revision: u32,
) -> Reply<capture_policy::State> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || capture_policy::rollback(&home, revision))
            .await
            .map_err(|error| error.to_string())?,
    )
}

#[tauri::command]
pub async fn create_phone_invitation(
    collector: State<'_, Collector>,
    relay: String,
    admin: String,
    inbox: bool,
) -> Reply<queue::EnrollmentInvitation> {
    let home = collector.home.clone();
    reply(
        tauri::async_runtime::spawn_blocking(move || {
            let config = Config::load(&home)?.context("save the Relay connection first")?;
            anyhow::ensure!(config.relay == relay, "the saved Relay address changed");
            queue::create_phone_invitation(&config, admin.trim(), inbox)
        })
        .await
        .context("could not start the Relay request")
        .and_then(|result| result),
    )
}

fn reply<T>(result: Result<T>) -> Reply<T> {
    result.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn manage_relay(
    collector: State<'_, Collector>,
    relay: String,
    admin: String,
    action: queue::RelayManagement,
) -> std::result::Result<queue::RelayManagementPayload, RelayManagementError> {
    let home = collector.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let config = Config::load(&home)?.context("save the Relay connection first")?;
        anyhow::ensure!(config.relay == relay, "the saved Relay address changed");
        queue::manage_relay(&config, admin.trim(), action)
    })
    .await
    .context("could not start the Relay request")
    .and_then(|result| result)
    .map_err(|error| RelayManagementError {
        status: error
            .downcast_ref::<queue::RelayManagementHttpError>()
            .map(|error| error.0),
        message: format!("{error:#}"),
    })
}

#[derive(Serialize)]
pub struct RelayManagementError {
    status: Option<u16>,
    message: String,
}

#[tauri::command]
pub fn snapshot(collector: State<'_, Collector>) -> Reply<Snapshot> {
    let home = &collector.home;
    reply((|| {
        Ok(Snapshot {
            connection: Config::load(home)?.map(Connection::from),
            status: queue::status(home)?,
            activity: queue::activity(home)?,
            capture_error: home.0.join("hook-error.txt").is_file(),
            appearance: Appearance::load(home)?,
        })
    })())
}

const DESKTOP_HOOKS: [Tool; 5] = [
    Tool::Codex,
    Tool::CursorIde,
    Tool::GrokBuild,
    Tool::AgyCli,
    Tool::OpenCode,
];

#[tauri::command]
pub fn hook_status(collector: State<'_, Collector>) -> Vec<HookStatus> {
    DESKTOP_HOOKS
        .into_iter()
        .map(|tool| {
            let mut row = HookStatus {
                tool: tool.key(),
                path: None,
                installed: None,
                error: None,
            };
            match tool.settings(None) {
                Ok(path) => {
                    let result = hooks::update(
                        tool,
                        &path,
                        &collector.home,
                        &collector.binary,
                        Action::Status,
                    );
                    row.path = Some(path);
                    match result {
                        Ok(installed) => row.installed = Some(installed),
                        Err(error) => row.error = Some(format!("{error:#}")),
                    }
                }
                Err(error) => row.error = Some(format!("{error:#}")),
            }
            row
        })
        .collect()
}

#[tauri::command]
pub fn change_hook(collector: State<'_, Collector>, key: String, action: HookAction) -> Reply<()> {
    reply((|| {
        let tool = DESKTOP_HOOKS
            .into_iter()
            .find(|tool| tool.key() == key)
            .context("unknown AI integration")?;
        let action = match action {
            HookAction::Install => {
                anyhow::ensure!(
                    collector.binary.is_file(),
                    "the ai-notify-agent executable is missing from the installation"
                );
                Action::Install(None)
            }
            HookAction::Remove => Action::Remove,
        };
        hooks::update(
            tool,
            &tool.settings(None)?,
            &collector.home,
            &collector.binary,
            action,
        )?;
        Ok(())
    })())
}

#[tauri::command]
pub fn save_connection(
    collector: State<'_, Collector>,
    input: ConnectionInput,
) -> Reply<Connection> {
    reply((|| {
        let existing;
        let token = if input.token.trim().is_empty() {
            existing = Config::load(&collector.home)?
                .context("enter a relay writer token")?
                .token()?;
            &existing
        } else {
            input.token.trim()
        };
        let mut config = Config::new(
            &input.device_name,
            &input.relay,
            token,
            input.include_message,
        )?;
        config.summary_only = input.include_message && input.summary_only;
        config.save(&collector.home)?;
        Ok(Connection::from(config))
    })())
}

#[tauri::command]
pub async fn check_connection(collector: State<'_, Collector>) -> Reply<ConnectionCheck> {
    let home = collector.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        reply((|| {
            let config = Config::load(&home)?.context("save the connection first")?;
            let device_id = queue::check_connection(&config)?;
            let checked_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?;
            Ok(ConnectionCheck {
                device_id,
                checked_at_ms,
            })
        })())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn save_appearance(collector: State<'_, Collector>, appearance: Appearance) -> Reply<()> {
    reply(config::write_desktop_appearance(
        &collector.home,
        &appearance,
    ))
}

pub fn sample(collector: &Collector) -> Result<String> {
    let message = if Appearance::load(&collector.home)?.chinese() {
        "AINotify 桌面测试消息"
    } else {
        "AINotify desktop test message"
    };
    Ok(queue::test_event(&collector.home, message.into())?.to_string())
}

#[tauri::command]
pub fn send_test(collector: State<'_, Collector>) -> Reply<String> {
    reply(sample(&collector))
}
