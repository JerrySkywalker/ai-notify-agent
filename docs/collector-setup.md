# AINotify Agent

Run the commands in this guide from the repository root.

Rust collector for Codex, Claude Code, Cursor IDE and GitHub Copilot CLI. A main completion event is recorded locally and posted to your relay. A running sender retries delivery after network interruptions.

## Windows

Build with `cargo build --locked --release --bins`. Keep `ai-notify-desktop.exe` beside `ai-notify-agent.exe`. Open the desktop executable, then use **AINotify Settings** from the tray. Enter your device name, relay URL and writer token. Choose event metadata, a 240-character summary, or the last assistant reply. Save and install the Hooks you want.

Closing Settings hides the window and leaves the sender running. **Exit** stops sending. The next launch resumes pending messages. Writer credentials saved by the Windows app are protected with user-scoped DPAPI.

### Autostart and Maintenance (Windows)

- **Autostart on Login**: Place a shortcut to `ai-notify-desktop.exe` in `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup`, or add a string value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
- **Data storage**: Configuration, encryption keys, and offline spool queues are stored in `%LOCALAPPDATA%\AINotify` (or specified via `--home` / `AINOTIFY_HOME`).
- **In-place Upgrade**: Replace `ai-notify-agent.exe` and `ai-notify-desktop.exe` with new binaries. Existing configuration, hooks, and pending spool queues are preserved.
- **Uninstallation and Cleanup**:
  1. Remove hooks: `ai-notify-agent hooks remove codex` and `ai-notify-agent hooks remove claude-code`.
  2. Exit the desktop tray process.
  3. Remove `%LOCALAPPDATA%\AINotify` to purge saved credentials and queued payloads.

## Linux or headless Windows

Use a writer token from the relay. Pass it over standard input:

```sh
printf '%s' "$AINOTIFY_WRITER_TOKEN" | ai-notify-agent configure \
  --name "Build server" --relay "https://relay.example" --include-message
ai-notify-agent hooks install codex
ai-notify-agent hooks install claude-code
ai-notify-agent run
```

### Systemd User Service (Linux)

To run the agent as a background daemon on Linux:

1. Install the binary and user unit:
   ```sh
   ./scripts/install-systemd.sh
   ```
2. Start and check status:
   ```sh
   systemctl --user start ai-notify-agent
   systemctl --user status ai-notify-agent
   ```
3. Logs can be inspected via `journalctl --user -u ai-notify-agent -f`.
4. Upgrades: Replace `~/.local/bin/ai-notify-agent` and restart: `systemctl --user restart ai-notify-agent`.
5. Uninstallation: Run `systemctl --user disable --now ai-notify-agent`, remove `~/.config/systemd/user/ai-notify-agent.service`, and remove `~/.config/ainotify`.

Use `hooks status` or `hooks remove` followed by the tool name for each integration. Codex may ask you to review and trust the new Hook. Use `--tool-home` for a specific configuration directory. Use `doctor` for connection and queue status and `test` to enqueue a test event.

Each installation has a user-local settings and spool directory, configurable with `--home` or `AINOTIFY_HOME`. Queue files store the content allowed by the selected forwarding mode. Events queued for an old relay stay bound to that destination. Use HTTPS except when testing a loopback relay.

Set `AINOTIFY_MAX_SPOOL_BYTES` to cap pending plus rejected event payloads for processes that capture hooks. A capture that would exceed the cap returns an error and keeps existing events. Run `ai-notify-agent queue` for counts and byte totals. Use `retry-rejected <event-id>` to requeue a failed event to its original Relay or `discard-rejected <event-id> --confirm` to remove it explicitly.

A single event rejected for exceeding the Relay payload limit moves to the rejected queue while later events continue sending. The original event ID stays available for a retry after the Relay policy changes.

Use `configure --summary-only` to send the 240-character preview from a CLI-managed collector. The Tauri desktop Connection page also creates one-time phone invitations with the Relay's enrollment administrator token.

Run `scripts/local-ci.ps1` for the Windows build, lint and unit tests. The family runner checks the actual installed Hook command wrappers and the desktop tray/settings interaction.

Hook registration and event mapping draw on Peon Ping. The tray uses the same native Rust approach as RunnerMesh.

## Label AI frontends

Set a stable frontend ID and a display label if you want to separate desktop, CLI or IDE events from the same AI tool on the phone.

    ai-notify-agent hooks install codex --tool-home path/to/config --frontend-id codex-desktop --frontend-label "Codex Desktop"

If several frontends share the same Hook config, install without a fixed frontend and set AINOTIFY_FRONTEND_ID and AINOTIFY_FRONTEND_LABEL separately in each frontend's launch environment. The Hook must inherit those variables. A label bound at install time takes precedence over the launch environment. Use the same ID for that frontend across devices, even when renaming its label. Hooks without a label continue to collect events under the tool's unspecified frontend.
## Project hooks for Cursor and Copilot

Use a project directory and point `--tool-home` at its hook directory. Use the CLI binary that should stay in place when the collector is upgraded.

```powershell
ai-notify-agent hooks install cursor-ide --tool-home .cursor
ai-notify-agent hooks install copilot-cli --tool-home .github/hooks
```

Use the same tool and hook directory with `hooks status` or `hooks remove`. For Copilot CLI, review the project through the CLI's own folder trust flow. The collector emits a completion event from `agentStop`. The event carries the source and session identity. It leaves the reply and transcript on the workstation.

Cursor IDE uses `afterAgentResponse` and `stop` to forward the last reply when message forwarding is enabled. It correlates conversation and generation IDs before enqueuing.

## Observe an OpenCode event stream

Start an OpenCode service for the workspace you want to observe. Bind it to a loopback IP and connect the OpenCode client to that same service. Start the watcher in a separate terminal with the same AINotify home as the sender.

```sh
ai-notify-agent watch-opencode --api v1 --frontend cli --endpoint http://127.0.0.1:4096
ai-notify-agent watch-opencode --api v2 --frontend desktop --endpoint http://127.0.0.1:4096 --password-stdin
```

Choose the API version of the service and the frontend using it. For an authenticated service, pass its HTTP Basic password over standard input. Use `--username` for an OpenCode v1 service configured with a different Basic username. The watcher uses an explicitly selected connection, so label a service as a single frontend only when it is dedicated to that frontend.

While the watcher is connected, AINotify records session, model and tool metadata. Trace records exclude prompts, tool arguments, tool output and responses. Capture and delivery rules are configured per frontend and event in the desktop workbench. Run the AINotify sender to deliver confirmed completions. Stop the watcher with Ctrl+C.

Both versions reconnect to the live event stream after a transport interruption. With OpenCode v2, the watcher also scans recent session messages for confirmed terminal outcomes during the gap, starting at the original observation boundary. A success must have a matching completed assistant message. Recovered failures and cancellations remain local. Intermediate tool and model events can still have gaps. The v1 watcher resumes live observation only.

Run the v2 watcher again with `--resume` and the same AINotify home, frontend and endpoint to recover eligible turns after a watcher restart. Launching without `--resume` starts a new observation window. Resume requires the same OpenCode service at that endpoint and works with a bounded scan of recent session and message pages.

## Observe an ACP session

In your ACP client, set the agent command to the installed AINotify Agent and pass the OpenCode executable and its ordinary ACP arguments after `--`. For example, the full command for the standalone OpenCode runtime is:

```sh
ai-notify-agent observe-acp --frontend opencode-cli -- opencode acp
```

Use `opencode-desktop` only for a connection that uses the bundled Desktop runtime. The ACP client controls prompts, permissions and cancellation. AINotify forwards the protocol and saves event metadata on a separate worker. The desktop workbench lists these events under **Standard ACP v1**. Source rules apply to explicitly configured ACP connections.

A successful prompt can notify when OpenCode supplies the native assistant message ID used by the plugin and event stream. A success without that identifier stays in the local trace. Prompts, reply text, tool arguments and results are excluded from the trace. If a frame exceeds the observation limit or the recorder falls behind, protocol forwarding continues and the tracker discards incomplete in-flight observations.

The same wrapper accepts ACP-capable releases of Antigravity and Copilot:

```sh
ai-notify-agent observe-acp --frontend agy-cli -- agy acp
ai-notify-agent observe-acp --frontend copilot-cli -- copilot --acp
```

These ACP sources record metadata locally while the native Hook and ACP completion identities are being qualified together.

## Observe Antigravity headless output

```sh
ai-notify-agent observe-agy -- agy --output-format stream-json -p "Read the project README"
```

The wrapper preserves output bytes and the agent's exit status. It reads metadata from `init`, `step_update` and `result` while the child is running. It works with single prompts and with `--input-format stream-json`. The desktop workbench exposes the resulting events under the Antigravity stream source. This source records local traces. The existing Antigravity completion Hook handles delivery.
