use std::{
    cell::RefCell,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use clap::Parser;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, UpdateWindow},
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::{BST_CHECKED, BST_UNCHECKED},
        WindowsAndMessaging::*,
    },
};

use ai_notify_agent::{
    Config, Home, Tool,
    hooks::{self, Action},
    queue,
};

const SAVE: usize = 100;
const CHECK: usize = 101;
const SAMPLE: usize = 102;
const CODEX: usize = 103;
const CLAUDE: usize = 104;
const SHOW: usize = 105;

#[derive(Parser)]
struct Options {
    #[arg(long)]
    home: Option<PathBuf>,
    #[arg(long)]
    show_settings: bool,
}

struct Controls {
    home: Home,
    binary: PathBuf,
    name: HWND,
    relay: HWND,
    token: HWND,
    include: HWND,
    feedback: HWND,
    status: HWND,
    codex: HWND,
    claude: HWND,
    checks: Sender<String>,
}

thread_local! {
    static CONTROLS: RefCell<Option<Controls>> = const { RefCell::new(None) };
}

pub fn run() -> Result<()> {
    let options = Options::parse();
    let home = match options.home {
        Some(path) => Home(std::path::absolute(path)?),
        None => Home::discover()?,
    };
    let binary = std::env::current_exe()?.with_file_name("ai-notify-agent.exe");
    let worker = queue::Worker::acquire(home.clone())?;
    let (checks, results) = mpsc::channel();
    let (window, controls) = create_window(home.clone(), binary, checks)?;
    controls.refresh_hooks();
    controls.refresh_status();
    CONTROLS.with(|slot| slot.replace(Some(controls)));

    let menu = Menu::new();
    let settings = MenuItem::new("Open settings", true, None);
    let sample = MenuItem::new("Send test message", true, None);
    let exit = MenuItem::new("Exit", true, None);
    menu.append_items(&[&settings, &sample, &PredefinedMenuItem::separator(), &exit])?;
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("AINotify")
        .with_icon(icon()?)
        .build()?;

    let running = Arc::new(AtomicBool::new(true));
    let sender_running = Arc::clone(&running);
    let sender = thread::spawn(move || {
        while sender_running.load(Ordering::Acquire) {
            let _ = worker.once();
            thread::park_timeout(Duration::from_secs(2));
        }
    });
    if options.show_settings || Config::load(&home)?.is_none() {
        show(window);
    }
    let mut updated = Instant::now();
    'events: loop {
        // PeekMessageW services the native tray and settings on the same thread.
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if message.message == WM_QUIT {
                    break 'events;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == exit.id() {
                break 'events;
            }
            if event.id == settings.id() {
                show(window);
            }
            if event.id == sample.id() {
                with_controls(|controls| controls.sample());
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                show(window);
            }
        }
        while let Ok(result) = results.try_recv() {
            with_controls(|controls| set_text(controls.feedback, &result));
        }
        if updated.elapsed() >= Duration::from_millis(700) {
            with_controls(Controls::refresh_status);
            updated = Instant::now();
        }
        thread::sleep(Duration::from_millis(25));
    }
    running.store(false, Ordering::Release);
    sender.thread().unpark();
    let _ = sender.join();
    Ok(())
}

impl Controls {
    fn save(&self) -> Result<()> {
        let name = get_text(self.name);
        let relay = get_text(self.relay);
        let token = get_text(self.token);
        let token = if token.trim().is_empty() {
            Config::load(&self.home)?
                .context("Enter the relay writer token.")?
                .token()?
        } else {
            token.trim().into()
        };
        let include =
            unsafe { SendMessageW(self.include, BM_GETCHECK, 0, 0) == BST_CHECKED as isize };
        Config::new(&name, &relay, &token, include)?.save(&self.home)?;
        set_text(self.token, "");
        set_text(self.feedback, "Settings saved.");
        Ok(())
    }

    fn check(&self) -> Result<()> {
        let config = Config::load(&self.home)?.context("Save relay settings first.")?;
        let checks = self.checks.clone();
        set_text(self.feedback, "Testing relay connection…");
        thread::spawn(move || {
            let message = match queue::check_connection(&config) {
                Ok(device) => format!("Relay connected. Writer: {device}"),
                Err(error) => error.to_string(),
            };
            let _ = checks.send(message);
        });
        Ok(())
    }

    fn sample(&self) {
        let result = queue::test_event(&self.home, "AINotify desktop test message".into());
        self.report(result.map(|_| "Test message queued."));
    }

    fn hook(&self, tool: Tool) -> Result<()> {
        if !self.binary.is_file() {
            anyhow::bail!("Keep ai-notify-agent.exe next to the desktop app.");
        }
        let settings = tool.settings(None)?;
        let installed = hooks::update(tool, &settings, &self.home, &self.binary, Action::Status)?;
        let action = if installed {
            Action::Remove
        } else {
            Action::Install(None)
        };
        hooks::update(tool, &settings, &self.home, &self.binary, action)?;
        self.refresh_hooks();
        set_text(
            self.feedback,
            if installed {
                "AINotify Hook removed."
            } else {
                "Hook installed. Approve it in Codex Settings → Hooks if prompted."
            },
        );
        Ok(())
    }

    fn refresh_hooks(&self) {
        for (tool, button) in [(Tool::Codex, self.codex), (Tool::ClaudeCode, self.claude)] {
            let installed = tool.settings(None).and_then(|path| {
                hooks::update(tool, &path, &self.home, &self.binary, Action::Status)
            });
            let action = match installed {
                Ok(true) => "Remove",
                Ok(false) => "Install",
                Err(_) => "Check",
            };
            set_text(button, &format!("{action} {} Hook", tool.label()));
        }
    }

    fn refresh_status(&self) {
        match queue::status(&self.home) {
            Ok(status) => {
                let sent = if status.last_sent_ms.is_some() {
                    "A message has been sent."
                } else {
                    "Waiting for first send."
                };
                let line = status.last_error.as_deref().unwrap_or(sent);
                set_text(
                    self.status,
                    &format!(
                        "{} queued · {} rejected\r\n{line}",
                        status.pending, status.rejected
                    ),
                );
            }
            Err(_) => set_text(self.status, "Cannot read local queue status."),
        }
    }

    fn report(&self, result: Result<&str>) {
        let text = match result {
            Ok(message) => message.into(),
            Err(err) => err.to_string(),
        };
        set_text(self.feedback, &text);
    }
}

fn with_controls(action: impl FnOnce(&Controls)) {
    CONTROLS.with(|slot| {
        if let Some(controls) = slot.borrow().as_ref() {
            action(controls);
        }
    });
}

fn create_window(home: Home, binary: PathBuf, checks: Sender<String>) -> Result<(HWND, Controls)> {
    let class = wide("AINotifySettingsWindow");
    let title = wide("AINotify Settings");
    let instance = unsafe { GetModuleHandleW(null()) };
    let definition = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class.as_ptr(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: (COLOR_WINDOW + 1) as _,
        ..WNDCLASSW::default()
    };
    let window = unsafe {
        if RegisterClassW(&definition) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            558,
            480,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    };
    if window.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut builder = WindowBuilder(window);
    builder.label("Relay connection", 20, 17, 475, 21)?;
    builder.label("Device name", 20, 52, 120, 22)?;
    let name = builder.edit(ES_AUTOHSCROLL as u32, 152, 49, 365, 201)?;
    builder.label("Relay address", 20, 87, 120, 22)?;
    let relay = builder.edit(ES_AUTOHSCROLL as u32, 152, 84, 365, 202)?;
    builder.label("Writer token", 20, 122, 120, 22)?;
    let token = builder.edit((ES_AUTOHSCROLL | ES_PASSWORD) as u32, 152, 119, 365, 203)?;
    builder.label(
        "Leave the token blank to keep the saved one.",
        152,
        148,
        365,
        20,
    )?;
    let include = builder.control(
        "BUTTON",
        "Include the final AI reply",
        BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
        [20, 176, 465, 24],
        0,
    )?;
    builder.button("Save settings", 20, 216, 130, SAVE)?;
    builder.button("Test connection", 162, 216, 135, CHECK)?;
    builder.button("Send test message", 309, 216, 180, SAMPLE)?;
    builder.label("AI tool hooks", 20, 268, 465, 20)?;
    let codex = builder.button("Install Codex Hook", 20, 293, 219, CODEX)?;
    let claude = builder.button("Install Claude Code Hook", 254, 293, 240, CLAUDE)?;
    let status = builder.label("", 20, 342, 494, 45)?;
    let feedback = builder.label("", 20, 393, 494, 25)?;

    if let Some(config) = Config::load(&home)? {
        set_text(name, &config.device_name);
        set_text(relay, &config.relay);
        if config.include_message {
            unsafe {
                SendMessageW(include, BM_SETCHECK, BST_CHECKED as usize, 0);
            }
        }
    } else {
        set_text(relay, "http://127.0.0.1:8787");
        unsafe {
            SendMessageW(include, BM_SETCHECK, BST_UNCHECKED as usize, 0);
        }
    }
    Ok((
        window,
        Controls {
            home,
            binary,
            name,
            relay,
            token,
            include,
            feedback,
            status,
            codex,
            claude,
            checks,
        },
    ))
}

struct WindowBuilder(HWND);

impl WindowBuilder {
    fn label(&mut self, text: &str, x: i32, y: i32, w: i32, h: i32) -> Result<HWND> {
        self.control("STATIC", text, 0, [x, y, w, h], 0)
    }

    fn edit(&mut self, style: u32, x: i32, y: i32, w: i32, id: usize) -> Result<HWND> {
        self.control(
            "EDIT",
            "",
            style | WS_BORDER | WS_TABSTOP,
            [x, y, w, 25],
            id,
        )
    }

    fn button(&mut self, text: &str, x: i32, y: i32, w: i32, id: usize) -> Result<HWND> {
        self.control(
            "BUTTON",
            text,
            BS_PUSHBUTTON as u32 | WS_TABSTOP,
            [x, y, w, 29],
            id,
        )
    }

    fn control(
        &mut self,
        kind: &str,
        text: &str,
        style: u32,
        [x, y, w, h]: [i32; 4],
        id: usize,
    ) -> Result<HWND> {
        let kind = wide(kind);
        let text = wide(text);
        // The Win32 API copies both strings before returning.
        unsafe {
            let control = CreateWindowExW(
                0,
                kind.as_ptr(),
                text.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                self.0,
                id as HMENU,
                GetModuleHandleW(null()),
                null(),
            );
            if control.is_null() {
                return Err(std::io::Error::last_os_error().into());
            }
            SendMessageW(
                control,
                WM_SETFONT,
                GetStockObject(DEFAULT_GUI_FONT) as WPARAM,
                1,
            );
            Ok(control)
        }
    }
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_CLOSE {
        unsafe {
            ShowWindow(window, SW_HIDE);
        }
        return 0;
    }
    if message == WM_COMMAND && ((w >> 16) & 0xffff) == 0 {
        let action = w & 0xffff;
        if action == SHOW {
            show(window);
            return 0;
        }
        if matches!(action, SAVE | CHECK | SAMPLE | CODEX | CLAUDE) {
            with_controls(|controls| {
                let result = match action {
                    SAVE => controls.save(),
                    CHECK => controls.check(),
                    SAMPLE => {
                        controls.sample();
                        return;
                    }
                    CODEX => controls.hook(Tool::Codex),
                    CLAUDE => controls.hook(Tool::ClaudeCode),
                    _ => unreachable!(),
                };
                if let Err(error) = result {
                    set_text(controls.feedback, &error.to_string());
                }
            });
            return 0;
        }
    }
    unsafe { DefWindowProcW(window, message, w, l) }
}

fn icon() -> Result<Icon> {
    let mut pixels = Vec::with_capacity(16 * 16 * 4);
    for y in 0..16_i32 {
        for x in 0..16_i32 {
            let in_circle = (x - 7).pow(2) + (y - 7).pow(2) < 56;
            let check = (3..=7).contains(&x) && (y - (x + 4)).abs() <= 1
                || (7..=12).contains(&x) && (y - (18 - x)).abs() <= 1;
            pixels.extend_from_slice(if !in_circle {
                &[0, 0, 0, 0]
            } else if check {
                &[245, 255, 250, 255]
            } else {
                &[23, 112, 97, 255]
            });
        }
    }
    Ok(Icon::from_rgba(pixels, 16, 16)?)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

fn get_text(window: HWND) -> String {
    unsafe {
        let length = GetWindowTextLengthW(window).max(0);
        let mut buffer = vec![0; length as usize + 1];
        let read = GetWindowTextW(window, buffer.as_mut_ptr(), length + 1).max(0);
        String::from_utf16_lossy(&buffer[..read as usize])
    }
}

fn set_text(window: HWND, text: &str) {
    unsafe {
        SetWindowTextW(window, wide(text).as_ptr());
    }
}

fn show(window: HWND) {
    unsafe {
        ShowWindow(window, SW_RESTORE);
        SetForegroundWindow(window);
        UpdateWindow(window);
    }
}

pub fn error_message(text: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide("AINotify").as_ptr(),
            MB_ICONERROR,
        );
    }
}
