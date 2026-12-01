use std::{ptr::null_mut, sync::OnceLock};

use tauri::{Emitter, WebviewWindow, WindowEvent};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::PtInRect,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
                TrackMouseEvent,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const SNAP_CLASS: PCWSTR = w!("AINotifySnapButton");
// Match .window-action width and the fixed .titlebar height in app.css.
const BUTTON_WIDTH: i32 = 46;
const TITLEBAR_HEIGHT: i32 = 42;
const RESIZE_MARGIN: i32 = 7;

struct SnapButton {
    window: WebviewWindow,
    hovered: bool,
}

impl SnapButton {
    fn set_hovered(&mut self, value: bool) {
        if self.hovered != value {
            self.hovered = value;
            let _ = self.window.emit("ainotify:caption-hover", value);
        }
    }
}

pub fn enable_snap_hover(window: &WebviewWindow) -> tauri::Result<()> {
    let parent = window.hwnd()?.0 as usize;
    let titlebar = window.clone();
    window.with_webview(move |_| {
        // WebView2 occupies the client window. Put a non-painting native child over
        // the maximize button so the shell receives HTMAXBUTTON at that location.
        let child = unsafe { create_snap_button(parent as HWND, titlebar.clone()) };
        if child.is_null() {
            return; // The HTML button still handles mouse and keyboard input.
        }
        let child = child as usize;
        titlebar.on_window_event(move |event| {
            if matches!(
                event,
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
            ) {
                unsafe { position_snap_button(parent as HWND, child as HWND) };
            }
        });
    })
}

unsafe fn create_snap_button(parent: HWND, window: WebviewWindow) -> HWND {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        if !*REGISTERED.get_or_init(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(snap_button_proc),
                hInstance: module,
                lpszClassName: SNAP_CLASS,
                ..Default::default()
            }) != 0
        }) {
            return null_mut();
        }
        let child = CreateWindowExW(
            WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            SNAP_CLASS,
            std::ptr::null(),
            WS_CHILD,
            0,
            0,
            0,
            0,
            parent,
            null_mut(),
            module,
            std::ptr::null(),
        );
        if !child.is_null() {
            let state = Box::new(SnapButton {
                window,
                hovered: false,
            });
            SetWindowLongPtrW(child, GWLP_USERDATA, Box::into_raw(state) as isize);
            position_snap_button(parent, child);
        }
        child
    }
}

unsafe fn position_snap_button(parent: HWND, child: HWND) {
    unsafe {
        let mut rect = RECT::default();
        if GetClientRect(parent, &mut rect) == 0 || IsIconic(parent) != 0 {
            return;
        }
        let dpi = GetDpiForWindow(parent).max(96) as i32;
        let pixels = |dip| (dip * dpi + 48) / 96;
        let top = if IsZoomed(parent) == 0 {
            pixels(RESIZE_MARGIN)
        } else {
            0
        };
        let left = rect.right - pixels(2 * BUTTON_WIDTH);
        SetWindowPos(
            child,
            HWND_TOP,
            left,
            top,
            pixels(BUTTON_WIDTH),
            pixels(TITLEBAR_HEIGHT) - top,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

unsafe extern "system" fn snap_button_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SnapButton;
        match msg {
            WM_NCHITTEST => return HTMAXBUTTON as LRESULT,
            WM_NCMOUSEMOVE if !state.is_null() && !(*state).hovered => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut track) != 0 {
                    (*state).set_hovered(true);
                }
            }
            WM_NCMOUSELEAVE if !state.is_null() => (*state).set_hovered(false),
            WM_NCLBUTTONDOWN => {
                SetCapture(hwnd);
                return 0;
            }
            WM_LBUTTONUP => {
                let mut cursor = POINT::default();
                let mut rect = RECT::default();
                let inside = GetCursorPos(&mut cursor) != 0
                    && GetWindowRect(hwnd, &mut rect) != 0
                    && PtInRect(&rect, cursor) != 0;
                ReleaseCapture();
                if inside {
                    let parent = GetParent(hwnd);
                    let action = if IsZoomed(parent) == 0 {
                        SC_MAXIMIZE
                    } else {
                        SC_RESTORE
                    };
                    PostMessageW(parent, WM_SYSCOMMAND, action as WPARAM, 0);
                }
                return 0;
            }
            WM_NCDESTROY if !state.is_null() => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state));
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}
