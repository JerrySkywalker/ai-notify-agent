# AINotify Desktop

The cross-platform desktop preview is in this directory. The Rust collector manages the Hook commands, disk queue, credentials and Relay transport. The Svelte interface handles activity, Hook management, connection settings and appearance. The tray builds its menu in Rust and creates a WebView when you open a window. Closing the settings window leaves the sender available in the tray.

## Run locally

Install Node 22.12+ and the [Tauri platform prerequisites](https://v2.tauri.app/start/prerequisites/), including Rust. From this directory run:

```sh
npm ci
npm run dev
```

Vite serves sample data at http://127.0.0.1:1420. Use it for layout, translations and theme work. For live settings and the tray, start the native application with `npm run native:dev`. The launcher stages the collector for the current host architecture. Start a built desktop executable with `--show` to open its settings immediately. It uses the same `AINOTIFY_HOME` as the CLI and the original Windows client. Use an isolated state directory when trying a preview alongside an installed client.

On Windows and macOS, the left-click tray action opens the compact status window. The Linux native tray menu offers the same actions and opens the main window. The available tools are Codex and Claude Code. A configuration status confirms that a managed Hook entry exists. Tools manage their own approval.

## Local CI

```sh
npm run ci
npm run ci -- --native
npm run ci -- --bundle
```

The commands check the frontend and optionally build Rust or package the current OS. The bundle target is NSIS on Windows, DMG on macOS and Debian on Linux. The Rust cache and portable binaries live in `../build/tauri-local-ci`. The local runner copies installers to `../build/tauri-acceptance/installers`. Receipts are written to `../build/tauri-acceptance` with the initial, sampled peak and final logical size of the build directory. The sample excludes Cargo's global registry and toolchains. Keep the development cache through normal iterations. Store deliverables separately before clearing the CI cache.

On interactive Windows, run the smoke test with the native release executable next to its collector:

```powershell
node scripts/windows-smoke.mjs ../build/tauri-local-ci/release/ainotify-desktop.exe ../../ai-notify-relay/target/release/ai-notify-relay.exe
```

The test uses a private application profile and a loopback-only test Relay. It validates the installed command with a fixture Stop event through the same local queue and real Relay, and records the UI result. Sign and notarize macOS bundles for release distribution.
