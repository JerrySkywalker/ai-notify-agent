# AINotify Agent

Rust collector for Codex and Claude Code. A main Stop event is recorded locally and posted to your relay. A running sender retries delivery after network interruptions.

## Windows

Build with `cargo build --locked --release --bins`. Keep `ai-notify-desktop.exe` beside `ai-notify-agent.exe`. Open the desktop executable, then use **AINotify Settings** from the tray. Enter your device name, relay URL and writer token. Choose whether to include the last assistant reply. Save and install the Hooks you want.

Closing Settings hides the window and leaves the sender running. **Exit** stops sending. The next launch resumes pending messages. Writer credentials saved by the Windows app are protected with user-scoped DPAPI.

## Linux or headless Windows

Use a writer token from the relay. Pass it over standard input:

```sh
printf '%s' "$AINOTIFY_WRITER_TOKEN" | ai-notify-agent configure \
  --name "Build server" --relay "https://relay.example" --include-message
ai-notify-agent hooks install codex
ai-notify-agent hooks install claude-code
ai-notify-agent run
```

Use `hooks status` or `hooks remove` followed by the tool name for each integration. Codex may ask you to review and trust the new Hook. Use `--tool-home` for a specific configuration directory. Use `doctor` for connection and queue status and `test` to enqueue a test event.

Each installation has a user-local settings and spool directory, configurable with `--home` or `AINOTIFY_HOME`. Queue files contain the final reply when forwarding is enabled. Events queued for an old relay stay bound to that destination. Use HTTPS except when testing a loopback relay.

Run `scripts/local-ci.ps1` for the Windows build, lint and unit tests. The family runner checks the actual installed Hook command wrappers and the desktop tray/settings interaction.

Hook registration and event mapping draw on Peon Ping. The tray uses the same native Rust approach as RunnerMesh.
