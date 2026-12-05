#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod commands;
#[cfg(target_os = "windows")]
mod window_chrome;

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::Duration,
};

use ai_notify_agent::{Config, Home, queue};
use anyhow::{Context, Result};
use commands::{Appearance, Collector};
use tauri::{
    AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder,
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
};
#[cfg(not(windows))]
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

#[cfg(windows)]
mod autostart_windows;

fn agent_binary() -> Result<PathBuf> {
    let name = if cfg!(windows) {
        "ai-notify-agent.exe"
    } else {
        "ai-notify-agent"
    };
    let current = std::env::current_exe()?;
    let adjacent = current.with_file_name(name);
    if adjacent.is_file() {
        return Ok(adjacent);
    }
    // During development the bundle's external binary lives in the generated staging directory.
    if cfg!(debug_assertions) {
        let staged =
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("binaries")
                .join(if cfg!(windows) {
                    format!("ai-notify-agent-{}.exe", env!("AINOTIFY_BUILD_TARGET"))
                } else {
                    format!("ai-notify-agent-{}", env!("AINOTIFY_BUILD_TARGET"))
                });
        if staged.is_file() {
            return Ok(staged);
        }
    }
    Ok(adjacent)
}

#[derive(Default)]
struct Navigation(Mutex<Option<String>>);

fn show_main(app: &AppHandle, page: Option<&str>) -> tauri::Result<()> {
    if let Some(tray) = app.get_webview_window("tray") {
        let _ = tray.destroy();
    }
    if let Some(page) = page {
        *app.state::<Navigation>().0.lock().unwrap() = Some(page.into());
    }
    let window = if let Some(window) = app.get_webview_window("main") {
        window.emit("ainotify:navigate", ())?;
        window
    } else {
        let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
            .title(&app.package_info().name)
            .decorations(!cfg!(target_os = "windows"))
            .inner_size(1070.0, 700.0)
            .min_inner_size(460.0, 400.0)
            .center()
            .build()?;
        #[cfg(target_os = "windows")]
        window_chrome::enable_snap_hover(&window)?;
        window
    };
    window.show()?;
    window.set_focus()
}

#[tauri::command]
async fn take_navigation(app: AppHandle) -> Option<String> {
    app.state::<Navigation>().0.lock().unwrap().take()
}

#[tauri::command]
async fn open_page(app: AppHandle, page: String) -> Result<(), String> {
    if !matches!(
        page.as_str(),
        "activity" | "trace" | "sources" | "hooks" | "connection" | "appearance"
    ) {
        return Err("unknown settings page".into());
    }
    tauri::async_runtime::spawn_blocking(move || show_main(&app, Some(&page)))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn open_trace(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let window = if let Some(window) = app.get_webview_window("trace") {
            window
        } else {
            let window = WebviewWindowBuilder::new(
                &app,
                "trace",
                WebviewUrl::App("index.html?trace".into()),
            )
            .title("AINotify Trace")
            .decorations(!cfg!(target_os = "windows"))
            .inner_size(1010.0, 640.0)
            .min_inner_size(460.0, 400.0)
            .center()
            .build()?;
            #[cfg(target_os = "windows")]
            window_chrome::enable_snap_hover(&window)?;
            window
        };
        window.show()?;
        window.set_focus()
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn exit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
fn close_tray(app: AppHandle) -> Result<(), String> {
    if let Some(popup) = app.get_webview_window("tray") {
        popup.destroy().map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn autostart_status(app: AppHandle) -> Result<bool, String> {
    #[cfg(windows)]
    let launcher =
        autostart_windows::launcher(&app.package_info().name).map_err(|error| error.to_string())?;
    #[cfg(not(windows))]
    let launcher = app.autolaunch();
    launcher.is_enabled().map_err(|error| error.to_string())
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    #[cfg(windows)]
    let launcher =
        autostart_windows::launcher(&app.package_info().name).map_err(|error| error.to_string())?;
    #[cfg(not(windows))]
    let launcher = app.autolaunch();
    if enabled {
        launcher.enable().map_err(|error| error.to_string())?;
    } else {
        launcher.disable().map_err(|error| error.to_string())?;
    }
    launcher.is_enabled().map_err(|error| error.to_string())
}

#[cfg(not(target_os = "linux"))]
fn show_tray(app: &AppHandle, rect: tauri::Rect) -> tauri::Result<()> {
    use tauri::{PhysicalPosition, Position};
    if let Some(window) = app.get_webview_window("tray") {
        return window.destroy();
    }
    let point = rect.position.to_physical::<f64>(1.0);
    let window = WebviewWindowBuilder::new(app, "tray", WebviewUrl::App("index.html?tray".into()))
        .title("AINotify status")
        .inner_size(334.0, 262.0)
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .build()?;
    if let Some(monitor) = window
        .monitor_from_point(point.x, point.y)?
        .or(window.primary_monitor()?)
    {
        let scale = monitor.scale_factor();
        let anchor = match rect.position {
            Position::Physical(pos) => pos,
            Position::Logical(pos) => pos.to_physical(scale),
        };
        let icon = rect.size.to_physical::<u32>(scale);
        let width = (334.0 * scale).round() as i32;
        let height = (262.0 * scale).round() as i32;
        let gap = (8.0 * scale).round() as i32;
        let work = monitor.work_area();
        let right = work.position.x + work.size.width as i32;
        let bottom = work.position.y + work.size.height as i32;
        let x = (anchor.x + icon.width as i32 / 2 - width / 2)
            .clamp(work.position.x, (right - width).max(work.position.x));
        let below = anchor.y + icon.height as i32 + gap;
        let y = if below + height <= bottom {
            below
        } else {
            anchor.y - height - gap
        }
        .clamp(work.position.y, (bottom - height).max(work.position.y));
        window.set_position(PhysicalPosition::new(x, y))?;
    }
    window.show()?;
    window.set_focus()
}

fn tray_status(home: &Home, chinese: bool) -> String {
    match queue::status(home) {
        Ok(status) if chinese => format!("{} 条待发送", status.pending),
        Ok(status) => format!("{} queued", status.pending),
        Err(_) if chinese => "队列状态不可用".into(),
        Err(_) => "Queue unavailable".into(),
    }
}

fn create_tray(app: &AppHandle, home: Home) -> Result<()> {
    let initial = Appearance::load(&home)?.chinese();
    let status = MenuItem::with_id(
        app,
        "status",
        tray_status(&home, initial),
        false,
        None::<&str>,
    )?;
    let activity = MenuItem::with_id(app, "activity", "Activity", true, None::<&str>)?;
    let hooks = MenuItem::with_id(app, "hooks", "Manage hooks", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "connection", "Settings", true, None::<&str>)?;
    let sample = MenuItem::with_id(app, "test", "Send test message", true, None::<&str>)?;
    let exit = MenuItem::with_id(app, "exit", "Quit AINotify", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&status, &activity, &hooks, &settings, &sample, &exit],
    )?;
    let icon = app
        .default_window_icon()
        .context("missing application icon")?
        .clone();
    let builder = TrayIconBuilder::with_id("ainotify")
        .icon(icon)
        .icon_as_template(cfg!(target_os = "macos"))
        .tooltip("AINotify")
        .menu(&menu)
        .on_menu_event(|app, event| {
            let app = app.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let result = match event.id().as_ref() {
                    "exit" => {
                        app.exit(0);
                        Ok(())
                    }
                    "test" => {
                        let result = commands::sample(&app.state::<Collector>());
                        show_main(
                            &app,
                            Some(if result.is_ok() {
                                "activity"
                            } else {
                                "connection"
                            }),
                        )
                        .map_err(anyhow::Error::from)
                        .and(result.map(|_| ()))
                    }
                    "activity" | "hooks" | "connection" => {
                        show_main(&app, Some(event.id().as_ref())).map_err(anyhow::Error::from)
                    }
                    _ => Ok(()),
                };
                if let Err(error) = result {
                    eprintln!("AINotify tray: {error:#}");
                }
            });
        });
    #[cfg(not(target_os = "linux"))]
    let builder = builder
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
            if let TrayIconEvent::Click {
                rect,
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle().clone();
                // Creating a WebView2 window inside a synchronous tray callback can deadlock.
                tauri::async_runtime::spawn_blocking(move || {
                    if let Err(error) = show_tray(&app, rect) {
                        eprintln!("AINotify tray window: {error}");
                    }
                });
            }
        });
    builder.build(app)?;
    let update_labels = move |chinese| {
        for (item, en, zh) in [
            (&activity, "Activity", "查看活动"),
            (&hooks, "Manage hooks", "管理 Hooks"),
            (&settings, "Settings", "打开设置"),
            (&sample, "Send test message", "发送测试消息"),
            (&exit, "Quit AINotify", "退出 AINotify"),
        ] {
            let _ = item.set_text(if chinese { zh } else { en });
        }
    };
    update_labels(initial);
    thread::spawn(move || {
        let mut previous = initial;
        let mut label = tray_status(&home, previous);
        loop {
            let chinese = Appearance::load(&home).map_or(previous, Appearance::chinese);
            if chinese != previous {
                update_labels(chinese);
                previous = chinese;
            }
            let next = tray_status(&home, chinese);
            if next != label {
                let _ = status.set_text(&next);
                label = next;
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
    Ok(())
}

fn run() -> Result<()> {
    let context = tauri::generate_context!();
    let mut home = Home::discover()?;
    if context.config().identifier == "com.ainotify.desktop.dev"
        && std::env::var_os("AINOTIFY_HOME").is_none()
    {
        home.0.set_file_name("AINotify Dev");
    }
    let args: Vec<_> = std::env::args().collect();
    let minimized = args.iter().any(|arg| arg == "--minimized");
    let show =
        !minimized && (args.iter().any(|arg| arg == "--show") || Config::load(&home)?.is_none());
    let collector = Collector {
        home: home.clone(),
        binary: agent_binary()?,
    };
    let builder = tauri::Builder::default();
    #[cfg(not(windows))]
    let builder = builder.plugin(tauri_plugin_autostart::init(
        MacosLauncher::LaunchAgent,
        Some(vec!["--minimized"]),
    ));
    let app = builder
        .manage(collector)
        .manage(Navigation::default())
        .invoke_handler(tauri::generate_handler![
            commands::snapshot,
            commands::trace_clients,
            commands::trace_sessions,
            commands::trace_window,
            commands::trace_local_detail,
            commands::trace_detail_preferences,
            commands::trace_clear_details,
            commands::trace_turn_anchor,
            commands::codex_shared_hooks,
            commands::codex_passive_status,
            commands::codex_passive_set,
            commands::capture_configuration,
            commands::capture_preview,
            commands::capture_apply,
            commands::capture_rollback,
            commands::hook_status,
            commands::change_hook,
            commands::save_connection,
            commands::check_connection,
            commands::create_phone_invitation,
            commands::manage_relay,
            commands::save_appearance,
            commands::send_test,
            take_navigation,
            open_page,
            open_trace,
            exit_app,
            close_tray,
            autostart_status,
            set_autostart
        ])
        .setup(move |app| {
            #[cfg(windows)]
            if let Err(error) =
                autostart_windows::repair_owned_registration(&app.package_info().name)
            {
                eprintln!("Could not repair the AINotify startup command: {error}");
            }
            create_tray(app.handle(), home.clone())?;
            if show {
                show_main(app.handle(), None)?;
            }
            thread::spawn(move || {
                loop {
                    if let Ok(worker) = queue::Worker::acquire(home.clone()) {
                        worker.run();
                    }
                    thread::sleep(Duration::from_secs(3));
                }
            });
            Ok(())
        })
        .build(context)?;
    app.run(|_, event| {
        if let RunEvent::ExitRequested {
            code: None, api, ..
        } = event
        {
            api.prevent_exit();
        }
    });
    Ok(())
}

fn main() -> Result<()> {
    run()
}
