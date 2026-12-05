use std::{
    ffi::OsString,
    io::{self, Read},
    path::PathBuf,
};

use ai_notify_agent::{
    Config, Home, Tool, acp, agy_stream,
    codex_lifecycle::{self, CodexFrontend, Operation},
    codex_passive,
    hooks::{self, Action, Frontend},
    opencode_stream, queue, trace,
};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "AINotify completion event collector")]
struct Cli {
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Configure {
        #[arg(long)]
        name: String,
        #[arg(long)]
        relay: String,
        #[arg(long)]
        include_message: bool,
        #[arg(long)]
        summary_only: bool,
    },
    Doctor,
    /// Inspect the local pending and rejected spool
    Queue,
    /// Retry a rejected event for the configured Relay
    RetryRejected {
        id: uuid::Uuid,
    },
    /// Delete a rejected event by its ID
    DiscardRejected {
        id: uuid::Uuid,
        #[arg(long, required = true)]
        confirm: bool,
    },
    Run {
        #[arg(long)]
        once: bool,
    },
    Test {
        #[arg(long, default_value = "AINotify test message")]
        message: String,
    },
    /// Record a terminal background job outcome using a stable producer and job ID.
    CompleteJob {
        #[arg(long)]
        producer: String,
        #[arg(long)]
        job_id: String,
        #[arg(long, value_enum)]
        outcome: queue::JobOutcome,
        #[arg(long)]
        message_stdin: bool,
    },
    Hooks {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Read metadata from the local execution trace.
    Trace {
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Record a turn/completed notification from a connected Codex app-server on stdin.
    TraceIngestCodex {
        #[arg(long, value_enum)]
        frontend: CodexFrontend,
    },
    /// Observe metadata from Codex sessions independently of native hooks.
    WatchCodex {
        #[command(subcommand)]
        action: CodexWatchAction,
    },
    /// Subscribe to the official event stream of an explicit local OpenCode server.
    WatchOpencode {
        #[arg(long, value_enum)]
        api: opencode_stream::Api,
        #[arg(long, value_enum)]
        frontend: opencode_stream::Client,
        #[arg(long)]
        endpoint: String,
        #[arg(long, default_value = "opencode")]
        username: String,
        /// Read the optional HTTP Basic password from stdin to EOF.
        #[arg(long)]
        password_stdin: bool,
        /// Recover from the previous v2 capture checkpoint for this endpoint.
        #[arg(long)]
        resume: bool,
    },
    /// Forward an explicit ACP v1 stdio connection and observe metadata.
    ObserveAcp {
        #[arg(long, value_enum)]
        frontend: acp::Client,
        /// The agent executable and its arguments after --.
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<OsString>,
    },
    /// Observe the official Antigravity headless NDJSON stream.
    ObserveAgy {
        /// The agy executable and its stream-json arguments after --.
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<OsString>,
    },
    #[command(hide = true)]
    Hook {
        #[arg(value_enum)]
        tool: Tool,
        #[arg(long, hide = true)]
        managed_ainotify_hook: bool,
        #[arg(long, hide = true)]
        managed_ainotify_trace: bool,
        #[arg(long, hide = true)]
        frontend: Option<String>,
        #[arg(long, hide = true)]
        event: Option<String>,
    },
}

#[derive(Subcommand)]
enum CodexWatchAction {
    Enable {
        #[arg(long)]
        sessions_dir: Option<PathBuf>,
    },
    Disable,
    Status,
}

#[derive(Subcommand)]
enum HookAction {
    /// Manage the separate asynchronous Codex lifecycle observers.
    CodexLifecycle {
        #[arg(value_enum)]
        operation: Operation,
        #[arg(long)]
        tool_home: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "shared")]
        frontend: CodexFrontend,
        /// Opt in to terminal metadata from exact hook-referenced files beneath this directory.
        #[arg(long)]
        rollout_root: Option<PathBuf>,
    },
    Install {
        tool: Tool,
        #[arg(long)]
        tool_home: Option<PathBuf>,
        #[arg(long, requires = "frontend_label")]
        frontend_id: Option<String>,
        #[arg(long, requires = "frontend_id")]
        frontend_label: Option<String>,
    },
    Remove {
        tool: Tool,
        #[arg(long)]
        tool_home: Option<PathBuf>,
    },
    Status {
        tool: Tool,
        #[arg(long)]
        tool_home: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let args = Cli::parse();
    let home = match args.home {
        Some(path) => Home(std::path::absolute(path)?),
        None => Home::discover()?,
    };
    match args.command {
        Command::Trace { session, limit } => {
            if trace::flush_codex_tool_handoff(&home).is_err() {
                eprintln!("AINotify trace: local Codex tool handoff will retry");
            }
            if trace::flush_cursor_input_handoff(&home).is_err() {
                eprintln!("AINotify trace: local compatibility input handoff will retry");
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&trace::recent(&home, session.as_deref(), limit)?)?
            );
        }
        Command::TraceIngestCodex { frontend } => {
            trace::record_codex_terminal(&home, frontend.identity()?, io::stdin().lock())?;
        }
        Command::WatchCodex { action } => {
            let status = match action {
                CodexWatchAction::Enable { sessions_dir } => {
                    codex_passive::enable(&home, sessions_dir.as_deref())
                }
                CodexWatchAction::Disable => codex_passive::disable(&home),
                CodexWatchAction::Status => codex_passive::status(&home),
            }?;
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
        Command::WatchOpencode {
            api,
            frontend,
            endpoint,
            username,
            password_stdin,
            resume,
        } => {
            let mut password = String::new();
            if password_stdin {
                io::stdin().take(4097).read_to_string(&mut password)?;
                anyhow::ensure!(
                    password.len() <= 4096,
                    "OpenCode password exceeded the input limit"
                );
            }
            opencode_stream::watch(
                &home,
                api,
                frontend,
                &endpoint,
                &username,
                password_stdin.then(|| password.trim_end_matches(['\r', '\n'])),
                resume,
            )?;
        }
        Command::ObserveAcp { frontend, command } => {
            let code = acp::run(home, frontend, command)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::ObserveAgy { command } => {
            let code = agy_stream::run(home, command)?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::Queue => println!("{}", serde_json::to_string_pretty(&queue::status(&home)?)?),
        Command::RetryRejected { id } => queue::resolve_rejected(&home, id, true)?,
        Command::DiscardRejected { id, confirm } => {
            anyhow::ensure!(confirm, "confirm the discard");
            queue::resolve_rejected(&home, id, false)?;
        }
        Command::Configure {
            name,
            relay,
            include_message,
            summary_only,
        } => {
            let mut token = String::new();
            io::stdin().take(1025).read_to_string(&mut token)?;
            let mut config =
                Config::new(&name, &relay, token.trim(), include_message || summary_only)?;
            config.summary_only = summary_only;
            config.save(&home)?;
            println!("Settings saved");
        }
        Command::Doctor => {
            let state = queue::status(&home)?;
            println!("{} queued, {} rejected", state.pending, state.rejected);
            if let Some(error) = state.last_error {
                println!("Last sender error: {error}");
            }
            if home.0.join("hook-error.txt").is_file() {
                println!("A Stop hook reported a local queue error");
            }
            for tool in Tool::ALL {
                let installed = hooks::update(
                    tool,
                    &tool.settings(None)?,
                    &home,
                    &std::env::current_exe()?,
                    Action::Status,
                )?;
                println!(
                    "{} Hook: {}",
                    tool.label(),
                    if installed { "installed" } else { "available" }
                );
            }
            let config = Config::load(&home)?.context("AINotify is not configured")?;
            println!("Relay writer: {}", queue::check_connection(&config)?);
        }
        Command::Run { once } => {
            let worker = queue::Worker::acquire(home.clone())?;
            if once {
                let sent = worker.once()?;
                let state = queue::status(&home)?;
                println!("Sent {sent}, pending {}", state.pending);
                if state.pending > 0 {
                    bail!(
                        "{}",
                        state.last_error.unwrap_or_else(|| "pending events".into())
                    );
                }
            } else {
                worker.run();
            }
        }
        Command::Test { message } => println!("{}", queue::test_event(&home, message)?),
        Command::CompleteJob {
            producer,
            job_id,
            outcome,
            message_stdin,
        } => {
            let mut body = String::new();
            if message_stdin {
                io::stdin()
                    .take(queue::HOOK_LIMIT + 1)
                    .read_to_string(&mut body)?;
                if body.len() as u64 > queue::HOOK_LIMIT {
                    bail!("job details exceed local input limit");
                }
            }
            println!(
                "{}",
                queue::complete_job(&home, producer, job_id, outcome, body)?
            );
        }
        Command::Hooks { action } => {
            let (tool, tool_home, action) = match action {
                HookAction::CodexLifecycle {
                    operation,
                    tool_home,
                    frontend,
                    rollout_root,
                } => {
                    if let Some(root) = &rollout_root {
                        anyhow::ensure!(
                            matches!(operation, Operation::Install),
                            "--rollout-root requires install"
                        );
                        anyhow::ensure!(
                            root.is_dir(),
                            "Codex rollout root must be an existing directory"
                        );
                    }
                    let path = Tool::Codex.settings(tool_home.as_deref())?;
                    let result = codex_lifecycle::update(
                        &path,
                        &home,
                        &std::env::current_exe()?,
                        frontend,
                        operation,
                    )?;
                    if let Some(root) = rollout_root {
                        trace::set_codex_rollout_root(&home, &frontend.identity()?, &root)?;
                    }
                    if matches!(operation, Operation::Remove) {
                        trace::clear_codex_rollout_root(&home, &frontend.identity()?)?;
                    }
                    println!("{}", serde_json::to_string_pretty(&result)?);
                    return Ok(());
                }
                HookAction::Install {
                    tool,
                    tool_home,
                    frontend_id,
                    frontend_label,
                } => {
                    let source = frontend_id
                        .zip(frontend_label)
                        .map(|(id, label)| Frontend::new(id, label))
                        .transpose()?;
                    (tool, tool_home, Action::Install(source))
                }
                HookAction::Remove { tool, tool_home } => (tool, tool_home, Action::Remove),
                HookAction::Status { tool, tool_home } => (tool, tool_home, Action::Status),
            };
            let path = tool.settings(tool_home.as_deref())?;
            let installed = hooks::update(tool, &path, &home, &std::env::current_exe()?, action)?;
            println!(
                "{} Hook: {}",
                tool.label(),
                if installed { "installed" } else { "absent" }
            );
        }
        Command::Hook {
            tool,
            frontend,
            event,
            managed_ainotify_trace,
            ..
        } => {
            // A notification must not block the coding tool when local capture fails.
            if matches!(tool, Tool::Codex) && managed_ainotify_trace {
                let result = Frontend::from_hook_arg(frontend.as_deref()).and_then(|source| {
                    let event = event
                        .as_deref()
                        .context("Codex trace hook requires --event")?;
                    trace::capture_codex(&home, source, event, io::stdin().lock())
                });
                if let Err(error) = result {
                    trace::note_capture_error(&home, &error);
                }
                println!("{{}}");
                return Ok(());
            }
            let result = Frontend::from_hook_arg(frontend.as_deref()).and_then(|source| {
                let input = io::stdin().lock();
                if matches!(tool, Tool::CursorIde) {
                    let event = event.as_deref().context("Cursor hook requires --event")?;
                    ai_notify_agent::cursor::capture(&home, source, event, input)
                } else if matches!(tool, Tool::CopilotCli) {
                    ai_notify_agent::copilot::capture(&home, source, input)
                } else if matches!(tool, Tool::OpenCode) {
                    ai_notify_agent::opencode::capture(&home, source, input)
                } else if matches!(tool, Tool::AgyCli) {
                    let event = event
                        .as_deref()
                        .context("Antigravity hook requires --event")?;
                    ai_notify_agent::agy::capture(&home, source, event, input)
                } else if matches!(tool, Tool::GrokBuild) {
                    ai_notify_agent::grok::capture(&home, source, input)
                } else {
                    queue::capture(&home, tool, source, input).map(|_| ())
                }
            });
            if result.is_err() {
                queue::capture_error(&home);
            }
            if matches!(tool, Tool::CursorIde)
                && event.as_deref() == Some(ai_notify_agent::cursor::PROMPT_EVENT)
            {
                println!(r#"{{"continue":true}}"#);
            } else if matches!(
                tool,
                Tool::Codex | Tool::CursorIde | Tool::CopilotCli | Tool::GrokBuild
            ) {
                println!("{{}}");
            } else if matches!(tool, Tool::AgyCli) {
                if event.as_deref() == Some("stop") {
                    println!(r#"{{"decision":"allow"}}"#);
                } else {
                    println!("{{}}");
                }
            }
        }
    }
    Ok(())
}
