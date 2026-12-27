#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adblock;
mod address;
mod app;
mod chrome;
mod downloads;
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

use std::cell::Cell;
use std::env;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
use slint::winit_030::winit::keyboard::{Key, ModifiersState, NamedKey};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{BackendSelector, ComponentHandle, Timer, TimerMode};

use crate::adblock::adblock_env_override;
use crate::app::{AppConfig, AppController, AppEvent, UiCommand};
use crate::player::parse_mpv_opts;
use crate::script::{ScriptCommand, parse_script};
use crate::shortcuts::{ShortcutAction, match_winit_shortcut};
use crate::single_instance::{
    AcquireOutcome, DispatchResult, IPC_UI_DISPATCH_TIMEOUT, IpcGate, IpcRequest, LaunchTicket,
};
use crate::twitch::TwitchEvent;

static IPC_GATE: IpcGate = IpcGate::new();
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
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
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
        MONITORINFO, MonitorFromWindow, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumChildWindows, GWL_STYLE, GetClassNameW, GetClientRect,
        GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, ICON_BIG, ICON_SMALL, IMAGE_ICON,
        IsIconic, IsWindowVisible, LR_DEFAULTSIZE, LR_SHARED, LoadImageW, PostMessageW, SW_HIDE,
        SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
        SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, WINDOWPLACEMENT, WM_CLOSE, WM_MOUSEWHEEL,
        WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PARENTNOTIFY, WM_RBUTTONDOWN,
        WM_RBUTTONUP, WM_SETICON, WM_XBUTTONDOWN, WM_XBUTTONUP, WS_CLIPCHILDREN, WS_MAXIMIZE,
        WS_OVERLAPPEDWINDOW,
    };
    use windows_core::PCWSTR;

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

    /// Captures the composited window image from the desktop DC at the window's screen rect
    /// (captures both Slint UI and hardware D3D11 mpv child windows without stealing focus).
    pub fn capture_window_screenshot(hwnd: isize, out_path: &Path) -> Result<(), String> {
        let h = HWND(hwnd as *mut c_void);
        let mut rect = RECT::default();
        let got_dwm = unsafe {
            DwmGetWindowAttribute(
                h,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast::<c_void>(),
                size_of::<RECT>() as u32,
            )
        }
        .is_ok();
        if !got_dwm {
            unsafe { GetWindowRect(h, &mut rect) }
                .map_err(|e| format!("GetWindowRect failed: {e}"))?;
        }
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
        let ok = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                width as i32,
                height as i32,
                Some(screen_dc),
                rect.left,
                rect.top,
                SRCCOPY,
            )
        }
        .is_ok();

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
            return Err("BitBlt failed".into());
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
                }
            } else if let Some(prev) = saved.take() {
                let style_unmax = prev.style & !(WS_MAXIMIZE.0 as isize);

                if no_activate {
                    // Restore saved normal rect without stealing focus, then re-apply maximized or normal rect.
                    let _ = SetWindowLongPtrW(h, GWL_STYLE, style_unmax);
                    let mut wp = prev.placement;
                    wp.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                    let _ = SetWindowPlacement(h, &wp);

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
                } else if prev.was_maximized {
                    let _ = SetWindowLongPtrW(h, GWL_STYLE, style_unmax);
                    let mut wp = prev.placement;
                    wp.showCmd = SW_SHOWMAXIMIZED.0 as u32;
                    let _ = SetWindowPlacement(h, &wp);
                    let _ = SetWindowPos(
                        h,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                    );
                } else {
                    let _ = SetWindowLongPtrW(h, GWL_STYLE, prev.style);
                    let _ = SetWindowPlacement(h, &prev.placement);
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
                }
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
                let hwnd = MAIN_HWND.load(Ordering::Acquire);
                if hwnd != 0 {
                    window_ops::bring_to_front(hwnd, NO_ACTIVATE_MODE.load(Ordering::Acquire));
                } else {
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
        MAIN_HWND.store(0, Ordering::Release);
        IPC_GATE.mark_closing();
    }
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

    let init_pos = cfg.window_pos;
    let init_size = cfg.window_size;
    let no_activate = cfg.no_activate;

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
        attrs = attrs.with_transparent(false);
        if let Some((x, y)) = init_pos {
            attrs = attrs.with_position(PhysicalPosition::new(x, y));
        }
        if let Some((w, h)) = init_size {
            attrs = attrs.with_inner_size(PhysicalSize::new(w, h));
        } else {
            attrs = attrs.with_inner_size(LogicalSize::new(1440.0_f64, 900.0_f64));
        }
        if no_activate {
            attrs = attrs.with_active(false);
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

    let ui = MainWindow::new().expect("Failed to create MainWindow");
    if read_only {
        ui.set_storage_error(slint::SharedString::from(READ_ONLY_NOTICE));
    }

    let controller = AppController::new(
        ui.as_weak(),
        AppConfig {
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
        },
    );
    controller.start_adblock_background_updater();

    // Sync initial NewTab + RAM state immediately (0 WebView2 processes at startup).
    controller.sync_ui(true);
    let initial_snapshot = memory::sample();
    controller.apply_ram_snapshot(&initial_snapshot);
    memory::log_ram_line(&initial_snapshot.format_log_line(0));

    // Gate window closing with an in-page confirmation bar if downloads are actively running.
    {
        let controller = Rc::clone(&controller);
        ui.window().on_close_requested(move || {
            if controller.handle_window_close_request() {
                controller.begin_exit();
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        });
    }

    // Winit window events: resize, DPI, move, and Slint-side keyboard shortcuts.
    {
        let controller = Rc::clone(&controller);
        let ui_weak = ui.as_weak();
        let modifiers = Cell::new(ModifiersState::empty());
        let last_cursor = Cell::new(None::<(f64, f64)>);
        ui.window().on_winit_window_event(move |_winit_win, event| {
            match event {
                WindowEvent::CloseRequested => {
                    if !controller.should_block_close_for_downloads() {
                        controller.begin_exit();
                    }
                }
                WindowEvent::Resized(_) => {
                    controller.hide_popup();
                    controller.relayout(true, None);
                    controller.update_maximized_property();
                    controller.schedule_chrome_rects_refresh(None);
                }
                WindowEvent::Moved(_) => {
                    controller.hide_popup();
                    controller.notify_window_moved();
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
                }
                WindowEvent::MouseInput {
                    state,
                    button: button @ (MouseButton::Back | MouseButton::Forward),
                    ..
                } => {
                    if *state == ElementState::Pressed {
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
                    controller.on_main_window_mouse_press(last_cursor.get());
                    controller.focus_host();
                }
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed =>
                {
                    if controller.handle_context_key(&event.logical_key) {
                        return EventResult::PreventDefault;
                    }
                    if matches!(event.logical_key, Key::Named(NamedKey::Escape))
                        && modifiers.get().is_empty()
                    {
                        if controller.is_fullscreen() {
                            controller.enqueue(AppEvent::Shortcut(ShortcutAction::ExitFullscreen));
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
                            controller.enqueue(AppEvent::Twitch(TwitchEvent::ToggleTheater));
                            return EventResult::PreventDefault;
                        }
                    }
                    // Twitch channel single-key controls: F (fullscreen) and M (mute) when address bar is unfocused.
                    if modifiers.get().is_empty()
                        && controller.is_active_twitch_channel()
                        && !ui_weak.upgrade().is_some_and(|u| {
                            u.get_address_focused()
                                || u.global::<TwitchShell>().get_text_focused()
                        })
                        && let Key::Character(ref ch) = event.logical_key
                    {
                        if ch.eq_ignore_ascii_case("f") {
                            controller.enqueue(AppEvent::Twitch(TwitchEvent::ToggleFullscreen));
                            return EventResult::PreventDefault;
                        }
                        if ch.eq_ignore_ascii_case("m") {
                            controller.enqueue(AppEvent::Twitch(TwitchEvent::ToggleMute));
                            return EventResult::PreventDefault;
                        }
                    }
                    if let Some(action) = match_winit_shortcut(&event.logical_key, modifiers.get())
                    {
                        controller.enqueue(AppEvent::Shortcut(action));
                        return EventResult::PreventDefault;
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    // Wire Slint contract callbacks -> reentrancy-safe AppController queue.
    {
        let c = Rc::clone(&controller);
        ui.on_new_tab(move || c.enqueue(AppEvent::Ui(UiCommand::NewTab)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_close_tab(move |id| c.enqueue(AppEvent::Ui(UiCommand::CloseTab(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_tab_context_menu(move |id| c.enqueue(AppEvent::Ui(UiCommand::TabMenu(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_activate_tab(move |id| c.enqueue(AppEvent::Ui(UiCommand::ActivateTab(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_toggle_tab_mute(move |id| c.enqueue(AppEvent::Ui(UiCommand::ToggleTabMute(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_move_tab(move |id, new_idx| {
            let idx = new_idx.max(0) as usize;
            c.enqueue(AppEvent::Ui(UiCommand::MoveTab(id, idx)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_navigate(move |raw| c.enqueue(AppEvent::Ui(UiCommand::Navigate(raw.to_string()))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_cancelled(move || c.enqueue(AppEvent::Ui(UiCommand::AddressCancelled)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_go_back(move || c.enqueue(AppEvent::Ui(UiCommand::GoBack)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_go_forward(move || c.enqueue(AppEvent::Ui(UiCommand::GoForward)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_reload(move || c.enqueue(AppEvent::Ui(UiCommand::Reload)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_stop_loading(move || c.enqueue(AppEvent::Ui(UiCommand::StopLoading)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_toggle_adblock_site(move || c.enqueue(AppEvent::Ui(UiCommand::ToggleAdblockSite)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_edited(move |txt| {
            c.enqueue(AppEvent::Ui(UiCommand::AddressEdited(txt.to_string())));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_focus_changed(move |focused| {
            c.enqueue(AppEvent::Ui(UiCommand::AddressFocusChanged(focused)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_key_down(move || c.enqueue(AppEvent::Ui(UiCommand::AddressKeyDown)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_key_up(move || c.enqueue(AppEvent::Ui(UiCommand::AddressKeyUp)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_shift_delete(move || {
            c.enqueue(AppEvent::Ui(UiCommand::AddressShiftDelete));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_address_dismiss_suggestions(move || {
            c.enqueue(AppEvent::Ui(UiCommand::AddressDismissSuggestions));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_toggle_bookmark(move || c.enqueue(AppEvent::Ui(UiCommand::ToggleBookmark)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_toggle_menu(move || c.enqueue(AppEvent::Ui(UiCommand::ToggleMenu)));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_open_url(move |u| c.enqueue(AppEvent::Ui(UiCommand::OpenUrl(u.to_string()))));
    }
    controller.wire_native_links(ui.global::<NativeLinks>());
    {
        let c = Rc::clone(&controller);
        ui.on_open_bookmarks_page(move || {
            c.enqueue(AppEvent::Ui(UiCommand::OpenBookmarksPage));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_history_search_changed(move |q| {
            c.enqueue(AppEvent::Ui(UiCommand::HistorySearchChanged(q.to_string())));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_history_delete_url(move |u| {
            c.enqueue(AppEvent::Ui(UiCommand::HistoryDeleteUrl(u.to_string())));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_history_clear(move |r| c.enqueue(AppEvent::Ui(UiCommand::HistoryClear(r))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_bookmarks_search_changed(move |q| {
            c.enqueue(AppEvent::Ui(UiCommand::BookmarksSearchChanged(
                q.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_bookmark_rename(move |id, title| {
            c.enqueue(AppEvent::Ui(UiCommand::BookmarkRename(
                id,
                title.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_bookmark_delete(move |id| {
            c.enqueue(AppEvent::Ui(UiCommand::BookmarkDelete(id)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_bookmark_move_up(move |id| {
            c.enqueue(AppEvent::Ui(UiCommand::BookmarkMoveUp(id)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_bookmark_move_down(move |id| {
            c.enqueue(AppEvent::Ui(UiCommand::BookmarkMoveDown(id)));
        });
    }
    // Downloads & Settings callbacks
    {
        let c = Rc::clone(&controller);
        ui.on_downloads_search_changed(move |q| {
            c.enqueue(AppEvent::Ui(UiCommand::DownloadsSearchChanged(
                q.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_download_pause(move |id| c.enqueue(AppEvent::Ui(UiCommand::DownloadPause(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_download_resume(move |id| c.enqueue(AppEvent::Ui(UiCommand::DownloadResume(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_download_cancel(move |id| c.enqueue(AppEvent::Ui(UiCommand::DownloadCancel(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_download_open(move |id| c.enqueue(AppEvent::Ui(UiCommand::DownloadOpen(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_download_show_in_folder(move |id| {
            c.enqueue(AppEvent::Ui(UiCommand::DownloadShowInFolder(id)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_download_remove(move |id| c.enqueue(AppEvent::Ui(UiCommand::DownloadRemove(id))));
    }
    {
        let c = Rc::clone(&controller);
        ui.on_downloads_clear_finished(move || {
            c.enqueue(AppEvent::Ui(UiCommand::DownloadsClearFinished));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_downloads_open_folder(move || {
            c.enqueue(AppEvent::Ui(UiCommand::DownloadsOpenFolder));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_confirm_close_with_downloads(move || {
            c.enqueue(AppEvent::Ui(UiCommand::ConfirmCloseWithDownloads));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_cancel_close_with_downloads(move || {
            c.enqueue(AppEvent::Ui(UiCommand::CancelCloseWithDownloads));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_search_engine(move |e| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetSearchEngine(
                e.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_custom_search_url(move |u| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetCustomSearchUrl(
                u.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_startup_mode(move |m| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetStartupMode(
                m.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_startup_url(move |u| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetStartupUrl(
                u.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_new_tab_mode(move |m| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetNewTabMode(
                m.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_new_tab_url(move |u| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetNewTabUrl(
                u.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_adblock_enabled(move |v| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetAdblockEnabled(v)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_remove_adblock_site(move |s| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsRemoveAdblockSite(
                s.to_string(),
            )));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_bookmark_bar_visible(move |v| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetBookmarkBarVisible(v)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_pick_download_dir(move || {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsPickDownloadDir));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_reset_download_dir(move || {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsResetDownloadDir));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_ask_where_to_save(move |v| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetAskWhereToSave(v)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_twitch_auto_claim(move |v| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetTwitchAutoClaim(v)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_twitch_block_ads(move |v| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetTwitchBlockAds(v)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_suspend_minutes(move |m| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetSuspendMinutes(m)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_set_default_zoom(move |z| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsSetDefaultZoom(z)));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_clear_browsing_data(move |hist, cookies, cache, range| {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsClearBrowsingData {
                history: hist,
                cookies,
                cache,
                range,
            }));
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_settings_open_data_dir(move || {
            c.enqueue(AppEvent::Ui(UiCommand::SettingsOpenDataDir));
        });
    }

    // Wire native Twitch global callbacks -> AppController event queue.
    {
        let c = Rc::clone(&controller);
        twitch::wire_ui(&ui, Rc::new(move |ev| c.enqueue(AppEvent::Twitch(ev))));
    }

    // Window chrome callbacks routed through `window_ops`.
    {
        let c = Rc::clone(&controller);
        ui.on_window_minimize(move || {
            if let Some(hwnd) = c.parent_hwnd() {
                window_ops::minimize(hwnd);
            }
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_window_toggle_maximize(move || {
            if let Some(hwnd) = c.parent_hwnd() {
                window_ops::toggle_maximize(hwnd);
                c.update_maximized_property();
                c.schedule_chrome_rects_refresh(None);
            }
        });
    }
    {
        let c = Rc::clone(&controller);
        ui.on_window_close(move || {
            if let Some(hwnd) = c.parent_hwnd() {
                window_ops::close(hwnd);
            }
        });
    }

    // Obtain Win32 HWND once winit creates the window inside ui.run().
    {
        let ui_weak = ui.as_weak();
        let controller = Rc::clone(&controller);
        let window_pos = cfg.window_pos;
        let window_size = cfg.window_size;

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

            MAIN_HWND.store(hwnd, Ordering::Release);
            window_ops::install_chrome(hwnd);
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
            controller.set_parent_hwnd(hwnd);
            if PENDING_RAISE.swap(false, Ordering::AcqRel) {
                window_ops::bring_to_front(hwnd, NO_ACTIVATE_MODE.load(Ordering::Acquire));
            }
        })
        .expect("Failed to spawn Slint startup task");
    }

    // 1-second periodic timer: RAM sampling, hidden-tab suspend check, mpv diagnostics.
    let periodic_timer = Timer::default();
    {
        let controller = Rc::clone(&controller);
        let tick = Cell::new(0u64);
        periodic_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let next = tick.get() + 1;
            tick.set(next);
            controller.on_periodic_tick(next);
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

    let _ = ui.run();

    MAIN_HWND.store(0, Ordering::Release);
    IPC_GATE.mark_closing();
    periodic_timer.stop();
    let clean_shutdown = controller.shutdown();
    if let Some(mut guard) = instance_guard.take() {
        guard.stop();
    }
    controller.install_ready_update();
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
