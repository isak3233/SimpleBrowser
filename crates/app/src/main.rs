#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adblock;
mod adblock_scriptlets;
mod address;
mod app;
mod chrome;
mod drag_preview;
mod downloads;
mod extensions;
mod memory;
mod player;
mod player_overlay;
mod popup;
mod router;
mod script;
mod settings;
mod shortcuts;
mod single_instance;
mod store;
mod tab_drag;
mod tabs;
mod twitch;
mod twitch_account;
mod twitch_hover;
mod twitch_integrity;
mod twitch_login;
mod twitch_util;
mod twitch_vault;
mod update;
mod web;
mod window_place;

use std::cell::Cell;
use std::env;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::winit::keyboard::{Key, ModifiersState, NamedKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{BackendSelector, ComponentHandle, Timer, TimerMode};

use crate::adblock::adblock_env_override;
use crate::app::{AppConfig, SharedApp, UiCommand};
use crate::player::parse_mpv_opts;
use crate::script::{ScriptCommand, parse_script};
use crate::shortcuts::{ShortcutAction, match_winit_shortcut};
use crate::single_instance::{
    AcquireOutcome, DispatchResult, IPC_UI_DISPATCH_TIMEOUT, IpcGate, IpcRequest, LaunchTicket,
};
use crate::twitch::TwitchEvent;

static IPC_GATE: IpcGate = IpcGate::new();
static PENDING_RAISE: AtomicBool = AtomicBool::new(false);
static NO_ACTIVATE_MODE: AtomicBool = AtomicBool::new(false);

const READ_ONLY_NOTICE: &str =
    "En annan SimpleBrowser svarar inte. Historik och bokmärken sparas inte i det här fönstret.";

slint::include_modules!();

/// Single place for all native window / chrome operations.
pub mod window_ops {
    use std::ffi::c_void;
    use std::fs::{self, File};
    use std::io::BufWriter;
    use std::mem::size_of;
    use std::path::Path;

    use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetMonitorInfoW, HDC,
        HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ReleaseDC,
        SelectObject,
    };
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumChildWindows, GWL_STYLE, GetClassNameW, GetClientRect,
        GetForegroundWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, ICON_BIG, ICON_SMALL, IMAGE_ICON,
        IsIconic, IsWindowVisible, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, PostMessageW, SW_HIDE,
        SW_RESTORE, SW_SHOWMAXIMIZED, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
        SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, WINDOWPLACEMENT, WM_CLOSE, WM_MOUSEWHEEL,
        WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PARENTNOTIFY, WM_RBUTTONDOWN,
        WM_RBUTTONUP, WM_SETICON, WM_XBUTTONDOWN, WM_XBUTTONUP, WPF_RESTORETOMAXIMIZED,
        WS_CLIPCHILDREN, WS_MAXIMIZE, WS_OVERLAPPEDWINDOW,
    };
    use windows_core::PCWSTR;

    pub const NEW_WINDOW_CASCADE_PX: i32 = 32;
    pub const MIN_WINDOW_WIDTH_LOGICAL: f64 = 500.0;
    pub const MIN_WINDOW_HEIGHT_LOGICAL: f64 = 360.0;

    /// Pure calculation for placing a new window opened from a source window:
    /// same client size, shifted `offset` px right and down, kept strictly inside `work_area`
    /// (`left, top, right, bottom`).
    pub fn compute_cascaded_window_rect(
        source_outer: (i32, i32, i32, i32),
        source_client: (i32, i32),
        work_area: (i32, i32, i32, i32),
        offset: i32,
    ) -> ((i32, i32), (u32, u32)) {
        let (src_l, src_t, src_r, src_b) = source_outer;
        let (work_l, work_t, work_r, work_b) = work_area;
        let work_w = (work_r - work_l).max(1);
        let work_h = (work_b - work_t).max(1);

        let src_outer_w = (src_r - src_l).max(1);
        let src_outer_h = (src_b - src_t).max(1);
        let src_client_w = source_client.0.max(1);
        let src_client_h = source_client.1.max(1);
        let extra_w = (src_outer_w - src_client_w).max(0);
        let extra_h = (src_outer_h - src_client_h).max(0);

        let target_client_w = src_client_w.min((work_w - extra_w).max(1));
        let target_client_h = src_client_h.min((work_h - extra_h).max(1));
        let target_outer_w = target_client_w + extra_w;
        let target_outer_h = target_client_h + extra_h;

        let max_x = (work_r - target_outer_w).max(work_l);
        let max_y = (work_b - target_outer_h).max(work_t);
        let x = (src_l + offset).clamp(work_l, max_x);
        let y = (src_t + offset).clamp(work_t, max_y);

        ((x, y), (target_client_w as u32, target_client_h as u32))
    }

    /// Queries the source window's rect, client size, and monitor work area to compute the
    /// cascaded `(outer_pos, inner_size)` for a new window on the same monitor.
    pub fn cascaded_placement_from_hwnd(hwnd: isize) -> Option<((i32, i32), (u32, u32))> {
        if hwnd == 0 {
            return None;
        }
        let h = HWND(hwnd as *mut c_void);
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(h, &mut rect) }.is_err() {
            return None;
        }
        let client = client_size(hwnd);
        if client.0 <= 0 || client.1 <= 0 {
            return None;
        }
        let monitor = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
            return None;
        }
        let work = (
            mi.rcWork.left,
            mi.rcWork.top,
            mi.rcWork.right,
            mi.rcWork.bottom,
        );
        let source_outer = if is_maximized(hwnd) {
            work
        } else {
            (rect.left, rect.top, rect.right, rect.bottom)
        };
        Some(compute_cascaded_window_rect(
            source_outer,
            client,
            work,
            NEW_WINDOW_CASCADE_PX,
        ))
    }

    #[derive(Debug, Clone, Copy)]
    pub struct SavedWindowPlacement {
        style: isize,
        rect: RECT,
        placement: WINDOWPLACEMENT,
        was_maximized: bool,
    }

    pub fn install_chrome(hwnd: isize) {
        if let Err(err) = crate::chrome::install(hwnd) {
            eprintln!("chrome::install misslyckades: {err}");
        }
        ensure_parent_clip_children(hwnd);
        apply_embedded_window_icon(hwnd);
    }

    fn apply_embedded_window_icon(hwnd: isize) {
        let hwnd = HWND(hwnd as *mut c_void);
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return;
            };
            let res_id = PCWSTR(std::ptr::without_provenance::<u16>(1));
            if let Ok(big) = LoadImageW(
                Some(module.into()),
                res_id,
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTSIZE | LR_SHARED,
            ) {
                let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(big.0 as isize)));
            }
            if let Ok(small) = LoadImageW(
                Some(module.into()),
                res_id,
                IMAGE_ICON,
                16,
                16,
                LR_SHARED,
            ) {
                let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(small.0 as isize)));
            }
        }
    }

    pub fn ensure_parent_clip_children(hwnd: isize) {
        let hwnd = HWND(hwnd as *mut c_void);
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let clip_flag = WS_CLIPCHILDREN.0 as isize;
            if (style & clip_flag) == 0 {
                let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, style | clip_flag);
            }
        }
    }

    pub fn client_size(hwnd: isize) -> (i32, i32) {
        let mut rect = RECT::default();
        let _ = unsafe { GetClientRect(HWND(hwnd as *mut c_void), &mut rect) };
        (
            (rect.right - rect.left).max(0),
            (rect.bottom - rect.top).max(0),
        )
    }

    /// The work areas of the monitors there are.
    pub fn work_areas() -> Vec<crate::tab_drag::Rect> {
        unsafe extern "system" fn add(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            data: LPARAM,
        ) -> windows_core::BOOL {
            // SAFETY: `data` is the vector on the caller's stack during the enumeration.
            let areas = unsafe { &mut *(data.0 as *mut Vec<crate::tab_drag::Rect>) };
            if let Some(info) = monitor_info(monitor) {
                areas.push(crate::tab_drag::Rect {
                    left: info.rcWork.left,
                    top: info.rcWork.top,
                    right: info.rcWork.right,
                    bottom: info.rcWork.bottom,
                });
            }
            true.into()
        }
        let mut areas: Vec<crate::tab_drag::Rect> = Vec::new();
        // SAFETY: the callback only runs during the call.
        let _ = unsafe {
            EnumDisplayMonitors(None, None, Some(add), LPARAM((&raw mut areas) as isize))
        };
        areas
    }

    fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: valid out pointer of the stated length.
        unsafe { GetMonitorInfoW(monitor, &mut info) }
            .as_bool()
            .then_some(info)
    }

    fn place_of(hwnd: isize, outer: RECT) -> crate::store::WindowPlace {
        let (frame_x, frame_y) = crate::chrome::frame_metrics_of(hwnd);
        crate::store::WindowPlace {
            x: outer.left,
            y: outer.top,
            width: (outer.right - outer.left - 2 * frame_x).max(1) as u32,
            height: (outer.bottom - outer.top - frame_y).max(1) as u32,
        }
    }

    /// `rcNormalPosition` is relative to the work area, not to the screen.
    fn normal_place(hwnd: isize, placement: &WINDOWPLACEMENT) -> crate::store::WindowPlace {
        // SAFETY: a plain query.
        let monitor =
            unsafe { MonitorFromWindow(HWND(hwnd as *mut c_void), MONITOR_DEFAULTTONEAREST) };
        let (dx, dy) = monitor_info(monitor).map_or((0, 0), |m| {
            (
                m.rcWork.left - m.rcMonitor.left,
                m.rcWork.top - m.rcMonitor.top,
            )
        });
        let r = placement.rcNormalPosition;
        place_of(
            hwnd,
            RECT {
                left: r.left + dx,
                top: r.top + dy,
                right: r.right + dx,
                bottom: r.bottom + dy,
            },
        )
    }

    /// Where the window is when not maximized or minimized, and whether it is maximized (or
    /// goes back to that from the taskbar).
    pub fn window_place(hwnd: isize) -> Option<(crate::store::WindowPlace, bool)> {
        let h = HWND(hwnd as *mut c_void);
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: valid out pointer of the stated length.
        unsafe { GetWindowPlacement(h, &mut placement) }.ok()?;
        let minimized = is_minimized(hwnd);
        let maximized = is_maximized(hwnd)
            || (minimized && (placement.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0);
        if minimized || maximized {
            return Some((normal_place(hwnd, &placement), maximized));
        }
        let mut rect = RECT::default();
        // SAFETY: valid out pointer.
        unsafe { GetWindowRect(h, &mut rect) }.ok()?;
        Some((place_of(hwnd, rect), false))
    }

    /// The same for a window in fullscreen, from what was kept when it entered it.
    pub fn place_before_fullscreen(
        hwnd: isize,
        saved: &SavedWindowPlacement,
    ) -> Option<(crate::store::WindowPlace, bool)> {
        let place = if saved.was_maximized {
            normal_place(hwnd, &saved.placement)
        } else {
            place_of(hwnd, saved.rect)
        };
        Some((place, saved.was_maximized))
    }

    /// Moves a window to a saved place without activating it.
    pub fn set_place(hwnd: isize, place: crate::store::WindowPlace) {
        let h = HWND(hwnd as *mut c_void);
        // Twice: arriving on a monitor with another scale resizes the window.
        for _ in 0..2 {
            let (frame_x, frame_y) = crate::chrome::frame_metrics_of(hwnd);
            // SAFETY: a window of our own.
            unsafe {
                let _ = SetWindowPos(
                    h,
                    None,
                    place.x,
                    place.y,
                    place.width as i32 + 2 * frame_x,
                    place.height as i32 + frame_y,
                    SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    /// Puts a window right behind another without activating either.
    pub fn place_behind(hwnd: isize, front: isize) {
        // SAFETY: windows of our own.
        unsafe {
            let _ = SetWindowPos(
                HWND(hwnd as *mut c_void),
                Some(HWND(front as *mut c_void)),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn is_foreground(hwnd: isize) -> bool {
        // SAFETY: a plain query.
        unsafe { GetForegroundWindow().0 as isize == hwnd }
    }

    /// Hides a window from the screen without it being hidden to itself.
    pub fn set_cloaked(hwnd: isize, cloaked: bool) {
        let value = i32::from(cloaked);
        // SAFETY: the attribute is a BOOL of the size given.
        unsafe {
            let _ = DwmSetWindowAttribute(
                HWND(hwnd as *mut c_void),
                DWMWA_CLOAK,
                (&raw const value).cast(),
                size_of::<i32>() as u32,
            );
        }
    }

    /// The client size the window has, or goes back to if it is maximized.
    pub fn restored_client_size(hwnd: isize) -> (i32, i32) {
        if !is_maximized(hwnd) {
            return client_size(hwnd);
        }
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: valid out pointer of the stated length.
        if unsafe { GetWindowPlacement(HWND(hwnd as *mut c_void), &mut placement) }.is_err() {
            return client_size(hwnd);
        }
        let (frame_x, frame_y) = crate::chrome::frame_metrics_of(hwnd);
        let r = placement.rcNormalPosition;
        (
            (r.right - r.left - 2 * frame_x).max(1),
            (r.bottom - r.top - frame_y).max(1),
        )
    }

    pub fn minimize(hwnd: isize) {
        crate::chrome::minimize(hwnd);
    }

    pub fn toggle_maximize(hwnd: isize) {
        crate::chrome::toggle_maximize(hwnd);
    }

    pub fn is_maximized(hwnd: isize) -> bool {
        crate::chrome::is_maximized(hwnd)
    }

    pub fn is_minimized(hwnd: isize) -> bool {
        crate::chrome::is_minimized(hwnd)
    }

    pub fn set_interactive_rects(hwnd: isize, strip_height: i32, rects: &[(i32, i32, i32, i32)]) {
        crate::chrome::set_interactive_rects(hwnd, strip_height, rects);
    }

    pub fn set_max_button_rect(hwnd: isize, rect: Option<(i32, i32, i32, i32)>) {
        crate::chrome::set_max_button_rect(hwnd, rect);
    }

    pub fn set_max_button_state_callback(
        hwnd: isize,
        cb: impl Fn(bool, bool) + Send + Sync + 'static,
    ) {
        crate::chrome::set_max_button_state_callback(hwnd, cb);
    }

    pub fn close(hwnd: isize) {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Posts a mouse move and left click to one of our own windows (test scripts). Negative
    /// coordinates count from the right and bottom edges.
    pub fn post_click(hwnd: isize, x: i32, y: i32) {
        let (width, height) = client_size(hwnd);
        let x = if x < 0 { width + x } else { x };
        let y = if y < 0 { height + y } else { y };
        let at = LPARAM(((y as isize) << 16) | (x as isize & 0xFFFF));
        let hwnd = Some(HWND(hwnd as *mut c_void));
        unsafe {
            let _ = PostMessageW(hwnd, WM_MOUSEMOVE, WPARAM(0), at);
            let _ = PostMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(1), at);
            let _ = PostMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), at);
        }
    }

    /// Posts one button click to the main window, the popup or a child window (test scripts).
    /// `web` also sends the `WM_PARENTNOTIFY` that Windows sends for real input, which posted
    /// messages do not produce.
    pub fn post_mouse(
        main: isize,
        popup: Option<isize>,
        target: &str,
        button: &str,
        x: i32,
        y: i32,
    ) {
        let main_hwnd = HWND(main as *mut c_void);
        let hwnd = match target {
            "popup" => popup.map(|p| HWND(p as *mut c_void)),
            "video" => visible_child(main_hwnd, "SimpleBrowserMpvHost"),
            "web" => visible_child(main_hwnd, "Chrome_RenderWidgetHostHWND"),
            _ => Some(main_hwnd),
        };
        let Some(hwnd) = hwnd else {
            eprintln!("script: no {target} window for mouse");
            return;
        };
        let at = LPARAM(((y as isize) << 16) | (x as isize & 0xFFFF));
        if button.starts_with("wheel") {
            // Wheel messages carry screen coordinates and the delta in the high word.
            let mut point = POINT { x, y };
            let delta: i16 = if button == "wheel-up" { 120 } else { -120 };
            unsafe {
                let _ = ClientToScreen(hwnd, &mut point);
                let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), at);
                let _ = PostMessageW(
                    Some(hwnd),
                    WM_MOUSEWHEEL,
                    WPARAM((usize::from(delta as u16)) << 16),
                    LPARAM(((point.y as isize) << 16) | (point.x as isize & 0xFFFF)),
                );
            }
            return;
        }
        // Message pair and wParam of the press and the release.
        let (down, up, down_w, up_w): (u32, u32, usize, usize) = match button {
            "right" => (WM_RBUTTONDOWN, WM_RBUTTONUP, 2, 0),
            "back" => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0001_0020, 0x0001_0000),
            "forward" => (WM_XBUTTONDOWN, WM_XBUTTONUP, 0x0002_0040, 0x0002_0000),
            _ => (WM_LBUTTONDOWN, WM_LBUTTONUP, 1, 0),
        };
        unsafe {
            if target == "web" && down == WM_XBUTTONDOWN {
                SendMessageW(
                    main_hwnd,
                    WM_PARENTNOTIFY,
                    Some(WPARAM(down_w & 0xFFFF_0000 | down as usize)),
                    Some(at),
                );
            }
            let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), at);
            let _ = PostMessageW(Some(hwnd), down, WPARAM(down_w), at);
            let _ = PostMessageW(Some(hwnd), up, WPARAM(up_w), at);
        }
    }

    /// The first visible descendant of the window with this class.
    fn visible_child(parent: HWND, class: &str) -> Option<HWND> {
        struct Search<'a> {
            class: &'a str,
            found: Option<HWND>,
        }
        unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows_core::BOOL {
            // SAFETY: `data` is the `Search` on the caller's stack during `EnumChildWindows`.
            let search = unsafe { &mut *(data.0 as *mut Search) };
            let mut name = [0u16; 64];
            let len = unsafe { GetClassNameW(hwnd, &mut name) } as usize;
            if String::from_utf16_lossy(&name[..len]) == search.class
                && unsafe { IsWindowVisible(hwnd) }.as_bool()
            {
                search.found = Some(hwnd);
                return false.into();
            }
            true.into()
        }
        let mut search = Search { class, found: None };
        let data = LPARAM((&raw mut search) as isize);
        unsafe {
            let _ = EnumChildWindows(Some(parent), Some(visit), data);
        }
        search.found
    }

    /// Posts a press of Escape, F, M, Up, Down or Enter to our own window (test scripts).
    pub fn post_key(hwnd: isize, key: char) {
        // Virtual key and scan code.
        let (vk, scan): (usize, isize) = match key {
            'f' => (0x46, 0x21),
            'm' => (0x4D, 0x32),
            '\u{2191}' => (0x26, 0x148),
            '\u{2193}' => (0x28, 0x150),
            '\r' => (0x0D, 0x1C),
            _ => (0x1B, 0x01),
        };
        // No key-up: it would come between the key-down and the character winit expects after it.
        let down = 1 | (scan << 16);
        let hwnd = Some(HWND(hwnd as *mut c_void));
        unsafe {
            let _ = PostMessageW(hwnd, WM_KEYDOWN, WPARAM(vk), LPARAM(down));
        }
    }

    pub fn hide(hwnd: isize) {
        unsafe {
            let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_HIDE);
        }
    }

    pub fn focus_host(hwnd: isize, no_activate: bool) {
        if no_activate {
            return;
        }
        let h = HWND(hwnd as *mut c_void);
        unsafe {
            if GetFocus() != h {
                let _ = SetFocus(Some(h));
            }
        }
    }

    pub fn bring_to_front(hwnd: isize, no_activate: bool) {
        if no_activate || hwnd == 0 {
            return;
        }
        let h = HWND(hwnd as *mut c_void);
        unsafe {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            let _ = BringWindowToTop(h);
            let _ = SetForegroundWindow(h);
        }
    }

    pub fn resize_window(hwnd: isize, width: i32, height: i32, no_activate: bool) {
        let h = HWND(hwnd as *mut c_void);
        let flags = SWP_NOMOVE
            | SWP_NOZORDER
            | SWP_NOOWNERZORDER
            | if no_activate {
                SWP_NOACTIVATE
            } else {
                Default::default()
            };
        unsafe {
            let _ = SetWindowPos(h, None, 0, 0, width.max(500), height.max(360), flags);
        }
    }

    /// Has the window draw itself, D3D11 video and web page children included: whatever covers
    /// it on the screen is not in the picture.
    pub fn capture_window_screenshot(hwnd: isize, out_path: &Path) -> Result<(), String> {
        let h = HWND(hwnd as *mut c_void);
        let mut rect = RECT::default();
        unsafe { GetWindowRect(h, &mut rect) }.map_err(|e| format!("GetWindowRect failed: {e}"))?;
        let width = (rect.right - rect.left).max(1) as u32;
        let height = (rect.bottom - rect.top).max(1) as u32;

        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return Err("GetDC(None) failed".into());
        }
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if mem_dc.is_invalid() {
            unsafe {
                let _ = ReleaseDC(None, screen_dc);
            }
            return Err("CreateCompatibleDC failed".into());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let hbm = match unsafe {
            CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        } {
            Ok(b) if !b.is_invalid() && !bits_ptr.is_null() => b,
            _ => {
                unsafe {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                }
                return Err("CreateDIBSection failed".into());
            }
        };

        let old_obj = unsafe { SelectObject(mem_dc, hbm.into()) };
        // PW_RENDERFULLCONTENT: without it DirectComposition content comes out black.
        crate::chrome::set_printing(true);
        let ok = unsafe { PrintWindow(h, mem_dc, PRINT_WINDOW_FLAGS(2)) }.as_bool();
        crate::chrome::set_printing(false);

        let pixel_count = (width as usize) * (height as usize);
        let mut rgba = vec![0u8; pixel_count * 4];
        if ok {
            let src = unsafe { std::slice::from_raw_parts(bits_ptr.cast::<u8>(), pixel_count * 4) };
            for i in 0..pixel_count {
                let off = i * 4;
                rgba[off] = src[off + 2];
                rgba[off + 1] = src[off + 1];
                rgba[off + 2] = src[off];
                rgba[off + 3] = 255;
            }
        }

        unsafe {
            let _ = SelectObject(mem_dc, old_obj);
            let _ = DeleteObject(hbm.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }

        if !ok {
            return Err("PrintWindow failed".into());
        }

        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
        }
        let file = File::create(out_path).map_err(|e| format!("create png failed: {e}"))?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png header failed: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("png write failed: {e}"))?;
        Ok(())
    }

    fn set_dwm_transitions_disabled(h: HWND, disabled: bool) {
        let val = i32::from(disabled);
        unsafe {
            let _ = DwmSetWindowAttribute(
                h,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                (&raw const val).cast(),
                size_of::<i32>() as u32,
            );
        }
    }

    pub fn set_fullscreen(
        hwnd: isize,
        fullscreen: bool,
        saved: &mut Option<SavedWindowPlacement>,
        no_activate: bool,
    ) {
        let h = HWND(hwnd as *mut c_void);
        let base_flags = SWP_NOOWNERZORDER
            | SWP_FRAMECHANGED
            | SWP_NOZORDER
            | if no_activate {
                SWP_NOACTIVATE
            } else {
                Default::default()
            };

        unsafe {
            if fullscreen {
                if saved.is_some() {
                    return;
                }
                let style = GetWindowLongPtrW(h, GWL_STYLE);
                let mut rect = RECT::default();
                let _ = GetWindowRect(h, &mut rect);
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                let _ = GetWindowPlacement(h, &mut placement);
                let was_maximized = crate::chrome::is_maximized(hwnd);
                *saved = Some(SavedWindowPlacement {
                    style,
                    rect,
                    placement,
                    was_maximized,
                });

                let monitor = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                    set_dwm_transitions_disabled(h, true);
                    let new_style = (style & !((WS_OVERLAPPEDWINDOW | WS_MAXIMIZE).0 as isize))
                        | (WS_CLIPCHILDREN.0 as isize);
                    let _ = SetWindowLongPtrW(h, GWL_STYLE, new_style);
                    let r = mi.rcMonitor;
                    let _ = SetWindowPos(
                        h,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        base_flags,
                    );
                    set_dwm_transitions_disabled(h, false);
                }
            } else if let Some(prev) = saved.take() {
                // Suppress DWM zoom/resize animations and restore WS_MAXIMIZE + maximized rect
                // directly so Windows never flashes the smaller normal rect in between.
                set_dwm_transitions_disabled(h, true);
                let _ = SetWindowLongPtrW(h, GWL_STYLE, prev.style);
                let r = prev.rect;
                let _ = SetWindowPos(
                    h,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    base_flags,
                );
                if prev.was_maximized {
                    // Window already has WS_MAXIMIZE and sits at prev.rect, so updating placement
                    // preserves rcNormalPosition for a later Restore without shrinking first.
                    let mut wp = prev.placement;
                    wp.showCmd = SW_SHOWMAXIMIZED.0 as u32;
                    let _ = SetWindowPlacement(h, &wp);
                }
                set_dwm_transitions_disabled(h, false);
            }
        }
    }
}

struct LaunchConfig {
    window_pos: Option<(i32, i32)>,
    window_size: Option<(u32, u32)>,
    muted: bool,
    no_activate: bool,
    no_restore: bool,
    adblock_env_override: Option<bool>,
    renderer: String,
    suspend_env_override: Option<Duration>,
    mpv_opts: Vec<(String, String)>,
    initial_urls: Vec<String>,
    script: Option<Vec<ScriptCommand>>,
    script_log: Option<PathBuf>,
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn parse_pair<T: std::str::FromStr>(raw: &str) -> Option<(T, T)> {
    let (a, b) = raw.split_once(',')?;
    let a = a.trim().parse().ok()?;
    let b = b.trim().parse().ok()?;
    Some((a, b))
}

impl LaunchConfig {
    fn from_env() -> Self {
        let window_pos = env::var("SIMPLEBROWSER_WINDOW_POS")
            .ok()
            .and_then(|v| parse_pair::<i32>(&v));
        let window_size = env::var("SIMPLEBROWSER_WINDOW_SIZE")
            .ok()
            .and_then(|v| parse_pair::<u32>(&v));
        let muted = env_flag("SIMPLEBROWSER_MUTE");
        let no_activate = env_flag("SIMPLEBROWSER_NO_ACTIVATE");
        let no_restore = env_flag("SIMPLEBROWSER_NO_RESTORE");
        let adblock_env_override = adblock_env_override();

        let renderer = match env::var("SIMPLEBROWSER_RENDERER")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("skia") => "skia".to_string(),
            Some("software") | None => "software".to_string(),
            Some(other) => {
                eprintln!("Okänd SIMPLEBROWSER_RENDERER='{other}', använder software");
                "software".to_string()
            }
        };

        let suspend_env_override = env::var("SIMPLEBROWSER_SUSPEND_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|&s| s.is_finite() && s >= 0.0)
            .map(Duration::from_secs_f64);

        let mpv_opts = env::var("SIMPLEBROWSER_MPV_OPTS")
            .ok()
            .map(|v| parse_mpv_opts(&v))
            .unwrap_or_default();

        let script = env::var("SIMPLEBROWSER_SCRIPT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .and_then(|raw| match parse_script(&raw) {
                Ok(cmds) => Some(cmds),
                Err(err) => {
                    eprintln!("Failed to parse SIMPLEBROWSER_SCRIPT: {err}");
                    None
                }
            });

        let script_log = env::var("SIMPLEBROWSER_SCRIPT_LOG")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let initial_urls: Vec<String> = env::args()
            .skip(1)
            .filter(|a| !a.starts_with('-') && !a.trim().is_empty())
            .collect();

        Self {
            window_pos,
            window_size,
            muted,
            no_activate,
            no_restore,
            adblock_env_override,
            renderer,
            suspend_env_override,
            mpv_opts,
            initial_urls,
            script,
            script_log,
        }
    }
}

fn post_ipc_ticket_to_ui(ticket: Arc<LaunchTicket>) -> bool {
    slint::invoke_from_event_loop(move || {
        let Some(request) = ticket.try_claim_by_ui() else {
            return;
        };
        match request {
            IpcRequest::Launch(launch) => {
                if !app::dispatch_forwarded_launch_on_ui(launch) {
                    ticket.cancel_closing();
                    return;
                }
                // `dispatch_forwarded_launch_on_ui` enqueues on `AppController` (drained on a
                // 0 ms timer). Acknowledge only after that drain tick so a closing UI loop that
                // exits before draining still reports `Closing` to the client.
                Timer::single_shot(Duration::ZERO, move || {
                    if app::is_exiting_on_ui() {
                        ticket.cancel_closing();
                    } else {
                        ticket.finish_ui();
                    }
                });
            }
            IpcRequest::RaiseOnly => {
                if !app::raise_last_active_window_on_ui(NO_ACTIVATE_MODE.load(Ordering::Acquire)) {
                    PENDING_RAISE.store(true, Ordering::Release);
                }
                ticket.finish_ui();
            }
            IpcRequest::Probe => {
                ticket.finish_ui();
            }
        }
    })
    .is_ok()
}

fn dispatch_forwarded_launch_from_ipc(request: IpcRequest) -> DispatchResult {
    IPC_GATE.dispatch(request, IPC_UI_DISPATCH_TIMEOUT, post_ipc_ticket_to_ui)
}

struct IpcClosingGuard;
impl Drop for IpcClosingGuard {
    fn drop(&mut self) {
        IPC_GATE.mark_closing();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MainWindowPlacement {
    pub pos: Option<(i32, i32)>,
    pub size: Option<(u32, u32)>,
    pub no_activate: bool,
    /// Kept invisible until the tab it was opened for has moved in.
    pub cloaked: bool,
}

thread_local! {
    static PENDING_MAIN_WINDOW: Cell<Option<MainWindowPlacement>> = const { Cell::new(None) };
}

struct PendingMainWindowGuard;

impl PendingMainWindowGuard {
    fn enter(params: MainWindowPlacement) -> Self {
        PENDING_MAIN_WINDOW.with(|c| c.set(Some(params)));
        Self
    }
}

impl Drop for PendingMainWindowGuard {
    fn drop(&mut self) {
        let _ = PENDING_MAIN_WINDOW.try_with(|c| c.set(None));
    }
}

fn finish_window_hwnd_setup(
    ui: &MainWindow,
    controller: &Rc<crate::app::AppController>,
    hwnd: isize,
    is_initial: bool,
) {
    window_ops::install_chrome(hwnd);
    chrome::set_end_session_callback(app::end_session_on_ui);
    let ui_for_max = ui.as_weak();
    window_ops::set_max_button_state_callback(hwnd, move |hovered, pressed| {
        let ui_weak = ui_for_max.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_max_button_hovered(hovered);
                ui.set_max_button_pressed(pressed);
            }
        });
    });
    controller.set_parent_hwnd(hwnd, is_initial);
    if PENDING_RAISE.swap(false, Ordering::AcqRel) {
        window_ops::bring_to_front(hwnd, NO_ACTIVATE_MODE.load(Ordering::Acquire));
    }
}

/// The size of a window nobody has asked a size for. Slint opens it at its smallest size
/// whatever the window attributes say. A restored window gets its saved place afterwards.
fn apply_default_size(window: &slint::winit_030::winit::window::Window, center: bool) {
    let scale = window.scale_factor();
    let (mut w, mut h) = ((1440.0 * scale) as u32, (900.0 * scale) as u32);
    if let Some(monitor) = window.current_monitor() {
        let (at, size) = (monitor.position(), monitor.size());
        w = w.min(size.width * 9 / 10);
        h = h.min(size.height * 17 / 20);
        if center {
            window.set_outer_position(PhysicalPosition::new(
                at.x + (size.width - w) as i32 / 2,
                at.y + (size.height - h) as i32 * 2 / 5,
            ));
        }
    }
    let _ = window.request_inner_size(PhysicalSize::new(w, h));
}

/// Creates, wires, shows, and configures a browser `MainWindow` (initial or secondary).
pub fn open_browser_window(
    shared: &Rc<SharedApp>,
    placement: MainWindowPlacement,
    is_initial: bool,
) -> Rc<crate::app::AppController> {
    let _guard = PendingMainWindowGuard::enter(placement);
    let ui = MainWindow::new().expect("Failed to create MainWindow");
    if shared.is_read_only() {
        ui.set_storage_error(slint::SharedString::from(READ_ONLY_NOTICE));
    }

    let controller = shared.create_window(ui.clone_strong());
    let ctrl_weak = Rc::downgrade(&controller);

    // Sync initial NewTab + RAM state immediately (0 WebView2 processes at startup).
    controller.sync_ui(true);
    let initial_snapshot = memory::sample();
    shared.apply_ram_snapshot(&initial_snapshot);
    if is_initial {
        memory::log_ram_line(&initial_snapshot.format_log_line(0));
    }

    // Gate window closing with an in-page confirmation bar only when closing the last window
    // while downloads are actively running.
    {
        let ctrl_weak = ctrl_weak.clone();
        ui.window().on_close_requested(move || {
            let Some(controller) = ctrl_weak.upgrade() else {
                return slint::CloseRequestResponse::HideWindow;
            };
            if controller.handle_window_close_request() {
                controller.close_window();
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        });
    }

    // Winit window events: resize, DPI, move, focus, and Slint-side keyboard shortcuts.
    {
        let ctrl_weak = ctrl_weak.clone();
        let ui_weak = ui.as_weak();
        let modifiers = Cell::new(ModifiersState::empty());
        let last_cursor = Cell::new(None::<(f64, f64)>);
        let swallow_right = Cell::new(false);
        ui.window().on_winit_window_event(move |_winit_win, event| {
            let Some(controller) = ctrl_weak.upgrade() else {
                return EventResult::Propagate;
            };
            match event {
                WindowEvent::Focused(true) => {
                    controller.mark_active();
                }
                WindowEvent::Resized(_) => {
                    controller.hide_popup();
                    controller.relayout(true, None);
                    controller.update_maximized_property();
                    controller.schedule_chrome_rects_refresh(None);
                    controller.note_layout_change();
                }
                WindowEvent::Moved(_) => {
                    controller.hide_popup();
                    controller.notify_window_moved();
                    controller.note_layout_change();
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    controller.hide_popup();
                    controller.relayout(true, Some(*scale_factor));
                    controller.schedule_chrome_rects_refresh(Some(*scale_factor));
                }
                WindowEvent::ModifiersChanged(new_mods) => {
                    modifiers.set(new_mods.state());
                }
                WindowEvent::CursorMoved { position, .. } => {
                    last_cursor.set(Some((position.x, position.y)));
                    controller.on_pointer_moved(position.x, position.y);
                }
                WindowEvent::MouseInput {
                    state: ElementState::Released,
                    button: MouseButton::Left,
                    ..
                } => {
                    controller.on_pointer_released();
                }
                // The right button calls a tab drag off and opens no menu.
                WindowEvent::MouseInput {
                    state,
                    button: MouseButton::Right,
                    ..
                } => {
                    let swallow = match state {
                        ElementState::Pressed => {
                            let called_off = controller.cancel_tab_drag();
                            swallow_right.set(called_off);
                            called_off
                        }
                        ElementState::Released => swallow_right.replace(false),
                    };
                    if swallow {
                        return EventResult::PreventDefault;
                    }
                    if *state == ElementState::Pressed {
                        controller.mark_active();
                        controller.on_main_window_mouse_press(last_cursor.get());
                        controller.focus_host();
                    }
                }
                WindowEvent::MouseInput {
                    state,
                    button: button @ (MouseButton::Back | MouseButton::Forward),
                    ..
                } => {
                    if *state == ElementState::Pressed {
                        controller.mark_active();
                        controller.mouse_navigate(if *button == MouseButton::Back {
                            ShortcutAction::GoBack
                        } else {
                            ShortcutAction::GoForward
                        });
                    }
                    return EventResult::PreventDefault;
                }
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    ..
                } => {
                    controller.mark_active();
                    controller.on_main_window_mouse_press(last_cursor.get());
                    controller.focus_host();
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed =>
                {
                    if matches!(event.logical_key, Key::Named(NamedKey::Escape))
                        && controller.cancel_tab_drag()
                    {
                        return EventResult::PreventDefault;
                    }
                    if controller.handle_context_key(&event.logical_key) {
                        return EventResult::PreventDefault;
                    }
                    if matches!(event.logical_key, Key::Named(NamedKey::Escape))
                        && modifiers.get().is_empty()
                    {
                        if controller.is_fullscreen() {
                            controller.enqueue_shortcut(ShortcutAction::ExitFullscreen);
                            return EventResult::PreventDefault;
                        }
                        if controller.is_menu_open() {
                            controller.hide_popup();
                            return EventResult::PreventDefault;
                        }
                        if controller.is_twitch_theater()
                            && !ui_weak.upgrade().is_some_and(|u| {
                                u.get_address_focused()
                                    || u.global::<TwitchShell>().get_text_focused()
                            })
                        {
                            controller.enqueue_twitch(TwitchEvent::ToggleTheater);
                            return EventResult::PreventDefault;
                        }
                    }
                    // Twitch channel single-key controls: F (fullscreen), M (mute), Space (play/pause),
                    // and Alt+T (theater) when address bar and Twitch inputs are unfocused.
                    if controller.is_active_twitch_channel()
                        && !ui_weak.upgrade().is_some_and(|u| {
                            u.get_address_focused()
                                || u.global::<TwitchShell>().get_text_focused()
                        })
                    {
                        if modifiers.get().is_empty() {
                            if matches!(event.logical_key, Key::Named(NamedKey::Space)) {
                                controller.enqueue_twitch(TwitchEvent::TogglePause);
                                return EventResult::PreventDefault;
                            }
                            if let Key::Character(ref ch) = event.logical_key {
                                if ch.eq_ignore_ascii_case("f") {
                                    controller.enqueue_twitch(TwitchEvent::ToggleFullscreen);
                                    return EventResult::PreventDefault;
                                }
                                if ch.eq_ignore_ascii_case("m") {
                                    controller.enqueue_twitch(TwitchEvent::ToggleMute);
                                    return EventResult::PreventDefault;
                                }
                            }
                        } else if modifiers.get() == ModifiersState::ALT
                            && let Key::Character(ref ch) = event.logical_key
                        {
                            if ch.eq_ignore_ascii_case("t") {
                                controller.enqueue_twitch(TwitchEvent::ToggleTheater);
                                return EventResult::PreventDefault;
                            }
                            if ch.eq_ignore_ascii_case("x") {
                                controller.enqueue_twitch(TwitchEvent::CreateClip);
                                return EventResult::PreventDefault;
                            }
                        }
                    }
                    if let Some(action) = match_winit_shortcut(&event.logical_key, modifiers.get())
                    {
                        controller.enqueue_shortcut(action);
                        return EventResult::PreventDefault;
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    // Wire Slint contract callbacks -> reentrancy-safe SharedApp queue (holding only Weak).
    macro_rules! on_ui {
        ($cb:ident ( $($arg:ident),* ) => $cmd:expr) => {{
            let c = ctrl_weak.clone();
            ui.$cb(move |$($arg),*| {
                if let Some(ctrl) = c.upgrade() {
                    ctrl.enqueue_ui($cmd);
                }
            });
        }};
    }
    on_ui!(on_new_tab() => UiCommand::NewTab);
    on_ui!(on_close_tab(id) => UiCommand::CloseTab(id));
    on_ui!(on_tab_context_menu(id) => UiCommand::TabMenu(id));
    on_ui!(on_activate_tab(id) => UiCommand::ActivateTab(id));
    on_ui!(on_toggle_tab_mute(id) => UiCommand::ToggleTabMute(id));
    on_ui!(on_move_tab(id, new_idx) => UiCommand::MoveTab(id, new_idx.max(0) as usize));
    {
        // Not through the queue: the drag has to exist before the pointer moves again.
        let c = ctrl_weak.clone();
        ui.on_tab_pressed(move |id| {
            if let Some(ctrl) = c.upgrade() {
                ctrl.on_tab_pressed(id);
            }
        });
    }
    on_ui!(on_navigate(raw) => UiCommand::Navigate(raw.to_string()));
    on_ui!(on_address_cancelled() => UiCommand::AddressCancelled);
    on_ui!(on_go_back() => UiCommand::GoBack);
    on_ui!(on_go_forward() => UiCommand::GoForward);
    on_ui!(on_reload() => UiCommand::Reload);
    on_ui!(on_stop_loading() => UiCommand::StopLoading);
    on_ui!(on_toggle_adblock_site() => UiCommand::ToggleAdblockSite);
    on_ui!(on_address_edited(txt) => UiCommand::AddressEdited(txt.to_string()));
    on_ui!(on_address_focus_changed(focused) => UiCommand::AddressFocusChanged(focused));
    on_ui!(on_address_key_down() => UiCommand::AddressKeyDown);
    on_ui!(on_address_key_up() => UiCommand::AddressKeyUp);
    on_ui!(on_address_shift_delete() => UiCommand::AddressShiftDelete);
    on_ui!(on_address_dismiss_suggestions() => UiCommand::AddressDismissSuggestions);
    on_ui!(on_address_accept_inline() => UiCommand::AddressAcceptInline);
    on_ui!(on_address_clear_inline() => UiCommand::AddressClearInline);
    on_ui!(on_toggle_bookmark() => UiCommand::ToggleBookmark);
    on_ui!(on_toggle_menu() => UiCommand::ToggleMenu);
    on_ui!(on_open_url(u) => UiCommand::OpenUrl(u.to_string()));
    controller.wire_native_links(ui.global::<NativeLinks>());
    on_ui!(on_open_bookmarks_page() => UiCommand::OpenBookmarksPage);
    on_ui!(on_history_search_changed(q) => UiCommand::HistorySearchChanged(q.to_string()));
    on_ui!(on_history_delete_url(u) => UiCommand::HistoryDeleteUrl(u.to_string()));
    on_ui!(on_history_clear(r) => UiCommand::HistoryClear(r));
    on_ui!(on_bookmarks_search_changed(q) => UiCommand::BookmarksSearchChanged(q.to_string()));
    on_ui!(on_bookmark_rename(id, title) => UiCommand::BookmarkRename(id, title.to_string()));
    on_ui!(on_bookmark_delete(id) => UiCommand::BookmarkDelete(id));
    on_ui!(on_bookmark_move_up(id) => UiCommand::BookmarkMoveUp(id));
    on_ui!(on_bookmark_move_down(id) => UiCommand::BookmarkMoveDown(id));
    // Downloads & Settings callbacks
    on_ui!(on_downloads_search_changed(q) => UiCommand::DownloadsSearchChanged(q.to_string()));
    on_ui!(on_download_pause(id) => UiCommand::DownloadPause(id));
    on_ui!(on_download_resume(id) => UiCommand::DownloadResume(id));
    on_ui!(on_download_cancel(id) => UiCommand::DownloadCancel(id));
    on_ui!(on_download_open(id) => UiCommand::DownloadOpen(id));
    on_ui!(on_download_show_in_folder(id) => UiCommand::DownloadShowInFolder(id));
    on_ui!(on_download_remove(id) => UiCommand::DownloadRemove(id));
    on_ui!(on_downloads_clear_finished() => UiCommand::DownloadsClearFinished);
    on_ui!(on_downloads_open_folder() => UiCommand::DownloadsOpenFolder);
    on_ui!(on_extension_toolbar_clicked(id, x, y) => UiCommand::ExtensionToolbarClicked(id.to_string(), x, y));
    on_ui!(on_extensions_set_enabled(v) => UiCommand::ExtensionsSetEnabled(v));
    on_ui!(on_extensions_pick_and_add() => UiCommand::ExtensionsPickAndAdd);
    on_ui!(on_extensions_refresh() => UiCommand::ExtensionsRefresh);
    on_ui!(on_extension_toggle_enabled(id, v) => UiCommand::ExtensionToggleEnabled(id.to_string(), v));
    on_ui!(on_extension_toggle_pinned(id, v) => UiCommand::ExtensionTogglePinned(id.to_string(), v));
    on_ui!(on_extension_remove(id) => UiCommand::ExtensionRemove(id.to_string()));
    on_ui!(on_extension_open_popup(id) => UiCommand::ExtensionOpenPopup(id.to_string()));
    on_ui!(on_extension_open_options(id) => UiCommand::ExtensionOpenOptions(id.to_string()));
    on_ui!(on_confirm_close_with_downloads() => UiCommand::ConfirmCloseWithDownloads);
    on_ui!(on_cancel_close_with_downloads() => UiCommand::CancelCloseWithDownloads);
    on_ui!(on_settings_set_search_engine(e) => UiCommand::SettingsSetSearchEngine(e.to_string()));
    on_ui!(on_settings_set_custom_search_url(u) => UiCommand::SettingsSetCustomSearchUrl(u.to_string()));
    on_ui!(on_settings_set_startup_mode(m) => UiCommand::SettingsSetStartupMode(m.to_string()));
    on_ui!(on_settings_set_startup_url(u) => UiCommand::SettingsSetStartupUrl(u.to_string()));
    on_ui!(on_settings_set_new_tab_mode(m) => UiCommand::SettingsSetNewTabMode(m.to_string()));
    on_ui!(on_settings_set_new_tab_url(u) => UiCommand::SettingsSetNewTabUrl(u.to_string()));
    on_ui!(on_settings_set_adblock_enabled(v) => UiCommand::SettingsSetAdblockEnabled(v));
    on_ui!(on_settings_remove_adblock_site(s) => UiCommand::SettingsRemoveAdblockSite(s.to_string()));
    on_ui!(on_settings_set_bookmark_bar_visible(v) => UiCommand::SettingsSetBookmarkBarVisible(v));
    on_ui!(on_settings_set_light_theme(v) => UiCommand::SettingsSetLightTheme(v));
    on_ui!(on_settings_pick_download_dir() => UiCommand::SettingsPickDownloadDir);
    on_ui!(on_settings_reset_download_dir() => UiCommand::SettingsResetDownloadDir);
    on_ui!(on_settings_set_ask_where_to_save(v) => UiCommand::SettingsSetAskWhereToSave(v));
    on_ui!(on_settings_set_twitch_auto_claim(v) => UiCommand::SettingsSetTwitchAutoClaim(v));
    on_ui!(on_settings_set_twitch_block_ads(v) => UiCommand::SettingsSetTwitchBlockAds(v));
    on_ui!(on_settings_set_twitch_hidden_video_minutes(m) => UiCommand::SettingsSetTwitchHiddenVideoMinutes(m));
    on_ui!(on_settings_set_suspend_minutes(m) => UiCommand::SettingsSetSuspendMinutes(m));
    on_ui!(on_settings_set_default_zoom(z) => UiCommand::SettingsSetDefaultZoom(z));
    on_ui!(on_settings_clear_browsing_data(hist, cookies, cache, range) => UiCommand::SettingsClearBrowsingData {
        history: hist,
        cookies,
        cache,
        range,
    });
    on_ui!(on_settings_open_data_dir() => UiCommand::SettingsOpenDataDir);

    // Wire native Twitch global callbacks -> SharedApp event queue.
    {
        let c = ctrl_weak.clone();
        twitch::wire_ui(
            &ui,
            Rc::new(move |ev| {
                if let Some(ctrl) = c.upgrade() {
                    ctrl.enqueue_twitch(ev);
                }
            }),
        );
    }

    // Window chrome callbacks routed through `window_ops`.
    {
        let c = ctrl_weak.clone();
        ui.on_window_minimize(move || {
            if let Some(ctrl) = c.upgrade()
                && let Some(hwnd) = ctrl.parent_hwnd()
            {
                window_ops::minimize(hwnd);
            }
        });
    }
    {
        let c = ctrl_weak.clone();
        ui.on_window_toggle_maximize(move || {
            if let Some(ctrl) = c.upgrade()
                && let Some(hwnd) = ctrl.parent_hwnd()
            {
                window_ops::toggle_maximize(hwnd);
                ctrl.update_maximized_property();
                ctrl.schedule_chrome_rects_refresh(None);
            }
        });
    }
    {
        let c = ctrl_weak.clone();
        ui.on_window_close(move || {
            if let Some(ctrl) = c.upgrade()
                && let Some(hwnd) = ctrl.parent_hwnd()
            {
                window_ops::close(hwnd);
            }
        });
    }

    if let Err(err) = ui.show() {
        eprintln!("Failed to show MainWindow: {err}");
        return controller;
    }

    // Extract Win32 HWND synchronously if winit already created the window (true for windows
    // opened while the event loop is running); otherwise await creation asynchronously.
    let sync_hwnd = ui
        .window()
        .with_winit_window(|winit_win| {
            if let Some((x, y)) = placement.pos {
                winit_win.set_outer_position(PhysicalPosition::new(x, y));
            }
            if let Some((w, h)) = placement.size {
                let _ = winit_win.request_inner_size(PhysicalSize::new(w, h));
            } else {
                apply_default_size(winit_win, placement.pos.is_none());
            }
            match winit_win.window_handle() {
                Ok(handle) => match handle.as_raw() {
                    RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                    _ => None,
                },
                Err(_) => None,
            }
        })
        .flatten();

    drop(_guard);

    let cloaked = placement.cloaked;
    if let Some(hwnd) = sync_hwnd {
        if cloaked {
            window_ops::set_cloaked(hwnd, true);
        }
        finish_window_hwnd_setup(&ui, &controller, hwnd, is_initial);
    } else {
        let ui_weak = ui.as_weak();
        let ctrl_weak = ctrl_weak.clone();
        let window_pos = placement.pos;
        let window_size = placement.size;

        slint::spawn_local(async move {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let winit_win = match ui.window().winit_window().await {
                Ok(win) => win,
                Err(err) => {
                    eprintln!("Failed to obtain winit window: {err}");
                    return;
                }
            };

            if let Some((x, y)) = window_pos {
                winit_win.set_outer_position(PhysicalPosition::new(x, y));
            }
            if let Some((w, h)) = window_size {
                let _ = winit_win.request_inner_size(PhysicalSize::new(w, h));
            } else {
                apply_default_size(&winit_win, window_pos.is_none());
            }

            let hwnd = match winit_win.window_handle() {
                Ok(handle) => match handle.as_raw() {
                    RawWindowHandle::Win32(win32) => win32.hwnd.get(),
                    other => {
                        eprintln!("Expected Win32 HWND, got {other:?}");
                        return;
                    }
                },
                Err(err) => {
                    eprintln!("winit window has no raw handle: {err}");
                    return;
                }
            };

            drop(winit_win);
            if cloaked {
                window_ops::set_cloaked(hwnd, true);
            }

            if let Some(controller) = ctrl_weak.upgrade() {
                finish_window_hwnd_setup(&ui, &controller, hwnd, is_initial);
            }
        })
        .expect("Failed to spawn Slint window setup task");
    }

    // Registry in SharedApp is the sole strong owner of AppController once callers drop this.
    controller
}

fn main() {
    let cfg = LaunchConfig::from_env();
    NO_ACTIVATE_MODE.store(cfg.no_activate, Ordering::Release);
    let data_dir = memory::app_data_dir();

    // Enforce single instance per canonical data folder BEFORE initializing Slint/WebView2.
    let (mut instance_guard, read_only) = match single_instance::acquire_or_forward(
        &data_dir,
        &cfg.initial_urls,
        dispatch_forwarded_launch_from_ipc,
    ) {
        AcquireOutcome::Primary(guard) => (Some(guard), false),
        AcquireOutcome::Forwarded => return,
        AcquireOutcome::TimedOut { message } => {
            eprintln!("{message}");
            memory::log_ram_line(&format!("[single_instance] {message}"));
            (None, true)
        }
    };
    let _ipc_closing_guard = IpcClosingGuard;

    if read_only {
        store::set_process_read_only(true);
    } else {
        memory::reset_ram_log();
    }

    let initial_placement = MainWindowPlacement {
        pos: cfg.window_pos,
        size: cfg.window_size,
        no_activate: cfg.no_activate,
        cloaked: false,
    };

    let mut selector = BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(cfg.renderer.clone());

    selector = selector.with_winit_window_attributes_hook(move |mut attrs| {
        if crate::popup::is_popup_window(&attrs) {
            return crate::popup::apply_popup_window_attributes(attrs);
        }
        if crate::twitch_hover::is_hover_window(&attrs) {
            return crate::twitch_hover::apply_hover_window_attributes(attrs);
        }
        // Slint asks for a transparent window, where everything painted with GDI (the area of a
        // starting video) is see-through down to the windows behind the browser.
        attrs = attrs
            .with_transparent(false)
            .with_min_inner_size(LogicalSize::new(
                window_ops::MIN_WINDOW_WIDTH_LOGICAL,
                window_ops::MIN_WINDOW_HEIGHT_LOGICAL,
            ));
        if let Some(params) = PENDING_MAIN_WINDOW.with(|c| c.get()) {
            if let Some((x, y)) = params.pos {
                attrs = attrs.with_position(PhysicalPosition::new(x, y));
            }
            if let Some((w, h)) = params.size {
                attrs = attrs.with_inner_size(PhysicalSize::new(w, h));
            } else {
                attrs = attrs.with_inner_size(LogicalSize::new(1440.0_f64, 900.0_f64));
            }
            if params.no_activate {
                attrs = attrs.with_active(false);
            }
        }
        attrs
    });

    if let Err(err) = selector.select() {
        eprintln!(
            "Failed to initialize Slint winit+{} backend: {err}",
            cfg.renderer
        );
        return;
    }

    let shared = SharedApp::new(AppConfig {
        window_pos: cfg.window_pos,
        window_size: cfg.window_size,
        muted: cfg.muted,
        no_activate: cfg.no_activate,
        no_restore: cfg.no_restore,
        read_only,
        adblock_env_override: cfg.adblock_env_override,
        suspend_env_override: cfg.suspend_env_override,
        mpv_opts: cfg.mpv_opts,
        initial_urls: cfg.initial_urls,
        script: cfg.script,
        script_log: cfg.script_log,
    });
    shared.start_adblock_background_updater();

    // The first window of a restored session is created where it was.
    let initial_placement = shared.plan_startup_restore().unwrap_or(initial_placement);
    open_browser_window(&shared, initial_placement, true);

    // 1-second periodic timer: RAM sampling, hidden-tab suspend check, mpv diagnostics.
    let periodic_timer = Timer::default();
    {
        let shared_weak = Rc::downgrade(&shared);
        let tick = Cell::new(0u64);
        periodic_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let next = tick.get() + 1;
            tick.set(next);
            if let Some(shared) = shared_weak.upgrade() {
                shared.on_periodic_tick(next);
            }
        });
    }

    // SIMPLEBROWSER_STALL_LOG=1: report whenever the UI thread was busy for more than 50 ms.
    let stall_timer = Timer::default();
    if env_flag("SIMPLEBROWSER_STALL_LOG") {
        let started = Instant::now();
        let last = Cell::new(started);
        stall_timer.start(TimerMode::Repeated, Duration::from_millis(10), move || {
            let now = Instant::now();
            let gap = now.duration_since(last.replace(now));
            if gap > Duration::from_millis(60) {
                memory::log_ram_line(&format!(
                    "[ui] stalled {} ms at {:.1} s",
                    gap.as_millis(),
                    now.duration_since(started).as_secs_f32()
                ));
            }
        });
    }

    // Atomically mark the UI event loop live for incoming IPC forwards and dispatch early arrivals.
    IPC_GATE.mark_running(post_ipc_ticket_to_ui);

    let _ = slint::run_event_loop();

    IPC_GATE.mark_closing();
    periodic_timer.stop();
    let clean_shutdown = shared.shutdown();
    if let Some(mut guard) = instance_guard.take() {
        guard.stop();
    }
    shared.install_ready_update();
    if !clean_shutdown {
        // An mpv core is still busy. Ending the process now is safe: everything else is closed
        // and saved, and unwinding would destroy the window under mpv's video thread.
        memory::log_ram_line("[mpv] teardown unfinished at exit, ending the process");
        // SAFETY: terminates the current process.
        unsafe {
            let _ = TerminateProcess(GetCurrentProcess(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::window_ops::{NEW_WINDOW_CASCADE_PX, compute_cascaded_window_rect};

    #[test]
    fn cascaded_window_shifts_32_px_and_keeps_same_client_size() {
        let work = (2560, 139, 4480, 1171);
        let src_outer = (2660, 239, 4276, 1147); // client 1600x900 + frame 16x8
        let (pos, size) =
            compute_cascaded_window_rect(src_outer, (1600, 900), work, NEW_WINDOW_CASCADE_PX);
        assert_eq!(size, (1600, 900));
        assert_eq!(pos.0, 2692);
        // 239 + 32 = 271; 271 + 908 = 1179 > 1171, so y clamps to 1171 - 908 = 263
        assert_eq!(pos.1, 263);
        assert!(pos.0 >= work.0 && pos.0 + size.0 as i32 + 16 <= work.2);
        assert!(pos.1 >= work.1 && pos.1 + size.1 as i32 + 8 <= work.3);
    }

    #[test]
    fn cascaded_window_stays_strictly_inside_secondary_monitor_work_area() {
        let work = (2560, 139, 4480, 1219);
        // Near right/bottom corner of DISPLAY1
        let src_outer = (3460, 500, 4476, 1208); // client 1000x700 + frame 16x8
        let (pos, size) =
            compute_cascaded_window_rect(src_outer, (1000, 700), work, NEW_WINDOW_CASCADE_PX);
        assert_eq!(size, (1000, 700));
        assert_eq!(pos, (3464, 511));
        assert!(pos.0 >= work.0);
        assert!(pos.1 >= work.1);
        assert!(pos.0 + 1016 <= work.2);
        assert!(pos.1 + 708 <= work.3);
    }

    #[test]
    fn cascaded_window_clamps_oversized_source_to_work_area() {
        let work = (-1920, 0, 0, 1040);
        let src_outer = (-1920, 0, 100, 1100);
        let (pos, size) =
            compute_cascaded_window_rect(src_outer, (2000, 1090), work, NEW_WINDOW_CASCADE_PX);
        assert_eq!(pos, (-1920, 0));
        assert!(size.0 as i32 <= 1920);
        assert!(size.1 as i32 <= 1040);
    }

    #[test]
    fn fullscreen_restore_never_flashes_small_intermediate_size() {
        use std::ffi::c_void;
        use std::mem::size_of;
        use std::sync::{Mutex, OnceLock};
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowPlacement, GetWindowRect,
            RegisterClassW, SW_MAXIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE, ShowWindow,
            WINDOWPLACEMENT, WINDOWPOS, WM_SIZE, WM_WINDOWPOSCHANGED, WNDCLASSW,
            WS_OVERLAPPEDWINDOW,
        };
        use windows_core::{PCWSTR, w};

        static SIZES: OnceLock<Mutex<Vec<(u32, i32, i32)>>> = OnceLock::new();
        let log = SIZES.get_or_init(|| Mutex::new(Vec::new()));

        unsafe extern "system" fn recorder(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            _id: usize,
            _data: usize,
        ) -> LRESULT {
            if msg == WM_SIZE {
                let w = (lparam.0 & 0xFFFF) as i16 as i32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if let Some(m) = SIZES.get() {
                    m.lock().unwrap().push((WM_SIZE, w, h));
                }
            } else if msg == WM_WINDOWPOSCHANGED && lparam.0 != 0 {
                let wp = unsafe { &*(lparam.0 as *const WINDOWPOS) };
                if let Some(m) = SIZES.get() {
                    m.lock().unwrap().push((WM_WINDOWPOSCHANGED, wp.cx, wp.cy));
                }
            }
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let class_name: PCWSTR = w!("SBFullscreenTestClass");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            for no_activate in [false, true] {
                let hwnd = CreateWindowExW(
                    Default::default(),
                    class_name,
                    w!("test"),
                    WS_OVERLAPPEDWINDOW,
                    120,
                    100,
                    700,
                    500,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap();
                let raw = hwnd.0 as isize;
                crate::window_ops::set_cloaked(raw, true);
                crate::chrome::install(raw).unwrap();
                let _ = SetWindowSubclass(hwnd, Some(recorder), 0x5445_5354, 0);

                // Maximized window path:
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                let mut max_rect = RECT::default();
                GetWindowRect(hwnd, &mut max_rect).unwrap();
                let mut pre_wp = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                GetWindowPlacement(hwnd, &mut pre_wp).unwrap();
                let max_w = max_rect.right - max_rect.left;
                let max_h = max_rect.bottom - max_rect.top;
                assert!(crate::chrome::is_maximized(raw));
                assert!(max_w > 800 && max_h > 600);

                let mut saved = None;
                crate::window_ops::set_fullscreen(raw, true, &mut saved, no_activate);
                assert!(saved.is_some());

                log.lock().unwrap().clear();
                crate::window_ops::set_fullscreen(raw, false, &mut saved, no_activate);
                let recorded = log.lock().unwrap().clone();
                assert!(saved.is_none());

                for (msg, w, h) in recorded {
                    if w > 0 && h > 0 {
                        assert!(
                            w >= max_w - 32 && h >= max_h - 32,
                            "no_activate={no_activate}: unexpected intermediate size {w}x{h} (msg={msg:#x}) vs maximized {max_w}x{max_h}"
                        );
                    }
                }

                assert!(
                    crate::chrome::is_maximized(raw),
                    "no_activate={no_activate}: window must remain maximized"
                );
                let mut after_rect = RECT::default();
                GetWindowRect(hwnd, &mut after_rect).unwrap();
                assert_eq!(after_rect, max_rect, "no_activate={no_activate}: rect mismatch");

                let mut after_wp = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                GetWindowPlacement(hwnd, &mut after_wp).unwrap();
                assert_eq!(
                    after_wp.rcNormalPosition, pre_wp.rcNormalPosition,
                    "no_activate={no_activate}: normal position must be preserved"
                );

                // Clicking Restore afterwards must bring back the original normal size.
                let _ = ShowWindow(hwnd, SW_RESTORE);
                assert!(!crate::chrome::is_maximized(raw));
                let mut restored_rect = RECT::default();
                GetWindowRect(hwnd, &mut restored_rect).unwrap();
                let rw = restored_rect.right - restored_rect.left;
                let rh = restored_rect.bottom - restored_rect.top;
                assert!(
                    (rw - 700).abs() <= 40 && (rh - 500).abs() <= 40,
                    "no_activate={no_activate}: restored rect {rw}x{rh} should match ~700x500"
                );

                // Normal (non-maximized) window path:
                let mut normal_rect = RECT::default();
                GetWindowRect(hwnd, &mut normal_rect).unwrap();
                let mut saved_normal = None;
                crate::window_ops::set_fullscreen(raw, true, &mut saved_normal, no_activate);
                crate::window_ops::set_fullscreen(raw, false, &mut saved_normal, no_activate);
                assert!(!crate::chrome::is_maximized(raw));
                let mut normal_after = RECT::default();
                GetWindowRect(hwnd, &mut normal_after).unwrap();
                assert_eq!(
                    normal_after, normal_rect,
                    "no_activate={no_activate}: normal rect must return exactly"
                );

                let _ = RemoveWindowSubclass(hwnd, Some(recorder), 0x5445_5354);
                let _ = DestroyWindow(HWND(raw as *mut c_void));
            }
        }
    }
}
