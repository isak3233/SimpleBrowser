#[path = "../src/chrome.rs"]
mod chrome;

use std::cell::{Cell, RefCell};
use std::env;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::BufWriter;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::platform::{PointerEventButton, WindowEvent as SlintWindowEvent};
use slint::winit_030::winit::dpi::{PhysicalPosition, PhysicalSize};
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{
    BackendSelector, Color, ComponentHandle, Image, LogicalPosition, Model, ModelRc, Rgba8Pixel,
    SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel,
};
use windows::Win32::Foundation::{FILETIME, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

slint::include_modules!();

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: *mut c_void, hdc_blt: *mut c_void, n_flags: u32) -> i32;
}

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewPage {
    Channel,
    Home,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeState {
    Loaded,
    Loading,
    Empty,
    Error,
}

struct Config {
    renderer: String,
    window_pos: (i32, i32),
    window_size: (u32, u32),
    page: PreviewPage,
    home_view: TwitchView,
    status: TwitchStatus,
    theater: bool,
    show_control_bar: bool,
    quality_open: bool,
    chat_visible: bool,
    chat_initial: usize,
    chat_cap: usize,
    chat_rate: f64,
    home_state: HomeState,
    home_query: String,
    logged_in: bool,
    login_state: TwitchLoginState,
    reply_active: bool,
    emote_picker_open: bool,
    chat_modes: String,
    sidebar_collapsed: bool,
    empty_shell: bool,
    hover_pos: Option<(f32, f32)>,
    screenshot: Option<PathBuf>,
    capture_suite: Option<PathBuf>,
    screenshot_delay: f64,
    warmup_secs: f64,
    exit_after_secs: Option<f64>,
    scroll_up_after: Option<f64>,
    scroll_notches: i32,
    click_jump_after: Option<f64>,
    seq_prefix: bool,
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn parse_pair<T: std::str::FromStr>(raw: &str) -> Option<(T, T)> {
    let (a, b) = raw.split_once(',')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

fn parse_page(s: &str) -> Option<PreviewPage> {
    match s.trim().to_ascii_lowercase().as_str() {
        "channel" | "twitch-channel" => Some(PreviewPage::Channel),
        "home" | "twitch-home" => Some(PreviewPage::Home),
        _ => None,
    }
}

fn parse_view(s: &str) -> Option<TwitchView> {
    match s.trim().to_ascii_lowercase().as_str() {
        "home" => Some(TwitchView::Home),
        "following" => Some(TwitchView::Following),
        "categories" | "browse" => Some(TwitchView::Categories),
        "channels" | "all" => Some(TwitchView::Channels),
        "category" => Some(TwitchView::Category),
        "search" => Some(TwitchView::Search),
        _ => None,
    }
}

fn parse_login_state(s: &str) -> Option<TwitchLoginState> {
    match s.trim().to_ascii_lowercase().as_str() {
        "logged-out" | "none" => Some(TwitchLoginState::LoggedOut),
        "requesting" => Some(TwitchLoginState::Requesting),
        "waiting" => Some(TwitchLoginState::Waiting),
        "error" => Some(TwitchLoginState::Error),
        "logged-in" => Some(TwitchLoginState::LoggedIn),
        _ => None,
    }
}

fn parse_status(s: &str) -> Option<TwitchStatus> {
    match s.trim().to_ascii_lowercase().as_str() {
        "live" => Some(TwitchStatus::Live),
        "offline" => Some(TwitchStatus::Offline),
        "loading" => Some(TwitchStatus::Loading),
        "error" => Some(TwitchStatus::Error),
        _ => None,
    }
}

fn parse_home_state(s: &str) -> Option<HomeState> {
    match s.trim().to_ascii_lowercase().as_str() {
        "loaded" | "live" => Some(HomeState::Loaded),
        "loading" => Some(HomeState::Loading),
        "empty" => Some(HomeState::Empty),
        "error" => Some(HomeState::Error),
        _ => None,
    }
}

impl Config {
    fn parse() -> Self {
        let mut cfg = Self {
            renderer: env::var("SIMPLEBROWSER_RENDERER")
                .ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| matches!(v.as_str(), "skia" | "software"))
                .unwrap_or_else(|| "software".to_string()),
            window_pos: env::var("SIMPLEBROWSER_WINDOW_POS")
                .ok()
                .and_then(|v| parse_pair::<i32>(&v))
                .unwrap_or((2560, 139)),
            window_size: env::var("SIMPLEBROWSER_WINDOW_SIZE")
                .ok()
                .and_then(|v| parse_pair::<u32>(&v))
                .unwrap_or((1600, 1000)),
            page: env::var("TWITCH_PREVIEW_PAGE")
                .ok()
                .and_then(|v| parse_page(&v))
                .unwrap_or(PreviewPage::Channel),
            home_view: env::var("TWITCH_PREVIEW_VIEW")
                .ok()
                .and_then(|v| parse_view(&v))
                .unwrap_or(TwitchView::Home),
            status: env::var("TWITCH_PREVIEW_STATUS")
                .ok()
                .and_then(|v| parse_status(&v))
                .unwrap_or(TwitchStatus::Live),
            theater: env_flag("TWITCH_PREVIEW_THEATER"),
            show_control_bar: env_flag("TWITCH_PREVIEW_CONTROL_BAR"),
            quality_open: env_flag("TWITCH_PREVIEW_QUALITY_OPEN"),
            chat_visible: !env_flag("TWITCH_PREVIEW_CHAT_HIDDEN"),
            chat_initial: env::var("TWITCH_PREVIEW_CHAT_INITIAL")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(150),
            chat_cap: env::var("TWITCH_PREVIEW_CHAT_CAP")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(150),
            chat_rate: env::var("TWITCH_PREVIEW_CHAT_RATE")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0),
            home_state: env::var("TWITCH_PREVIEW_HOME_STATE")
                .ok()
                .and_then(|v| parse_home_state(&v))
                .unwrap_or(HomeState::Loaded),
            home_query: env::var("TWITCH_PREVIEW_HOME_QUERY").unwrap_or_default(),
            logged_in: !env_flag("TWITCH_PREVIEW_LOGGED_OUT"),
            login_state: env::var("TWITCH_PREVIEW_LOGIN_STATE")
                .ok()
                .and_then(|v| parse_login_state(&v))
                .unwrap_or(TwitchLoginState::LoggedOut),
            reply_active: env_flag("TWITCH_PREVIEW_REPLY"),
            emote_picker_open: env_flag("TWITCH_PREVIEW_EMOTE_PICKER"),
            chat_modes: env::var("TWITCH_PREVIEW_CHAT_MODES").unwrap_or_default(),
            sidebar_collapsed: env_flag("TWITCH_PREVIEW_SIDEBAR_COLLAPSED"),
            empty_shell: env_flag("TWITCH_PREVIEW_EMPTY_SHELL"),
            hover_pos: None,
            screenshot: env::var("TWITCH_PREVIEW_SCREENSHOT")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from),
            capture_suite: None,
            screenshot_delay: env::var("TWITCH_PREVIEW_SCREENSHOT_DELAY")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.7),
            warmup_secs: env::var("TWITCH_PREVIEW_WARMUP")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(1.5),
            exit_after_secs: env::var("TWITCH_PREVIEW_EXIT_AFTER")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0),
            scroll_up_after: env::var("TWITCH_PREVIEW_SCROLL_UP_AFTER")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0),
            scroll_notches: env::var("TWITCH_PREVIEW_SCROLL_NOTCHES")
                .ok()
                .and_then(|v| v.trim().parse::<i32>().ok())
                .unwrap_or(6),
            click_jump_after: env::var("TWITCH_PREVIEW_CLICK_JUMP_AFTER")
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0),
            seq_prefix: env_flag("TWITCH_PREVIEW_SEQ_PREFIX"),
        };

        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--renderer" => {
                    if let Some(v) = args.next()
                        && matches!(v.as_str(), "software" | "skia")
                    {
                        cfg.renderer = v;
                    }
                }
                "--pos" => {
                    if let Some(v) = args.next()
                        && let Some(p) = parse_pair::<i32>(&v)
                    {
                        cfg.window_pos = p;
                    }
                }
                "--size" => {
                    if let Some(v) = args.next()
                        && let Some(s) = parse_pair::<u32>(&v)
                    {
                        cfg.window_size = s;
                    }
                }
                "--page" => {
                    if let Some(v) = args.next()
                        && let Some(p) = parse_page(&v)
                    {
                        cfg.page = p;
                    }
                }
                "--view" => {
                    if let Some(v) = args.next()
                        && let Some(vw) = parse_view(&v)
                    {
                        cfg.home_view = vw;
                    }
                }
                "--status" => {
                    if let Some(v) = args.next()
                        && let Some(st) = parse_status(&v)
                    {
                        cfg.status = st;
                    }
                }
                "--login-state" => {
                    if let Some(v) = args.next()
                        && let Some(ls) = parse_login_state(&v)
                    {
                        cfg.login_state = ls;
                    }
                }
                "--logged-out" => cfg.logged_in = false,
                "--logged-in" => cfg.logged_in = true,
                "--reply" => cfg.reply_active = true,
                "--emote-picker" => cfg.emote_picker_open = true,
                "--chat-modes" => {
                    if let Some(v) = args.next() {
                        cfg.chat_modes = v;
                    }
                }
                "--sidebar-collapsed" => cfg.sidebar_collapsed = true,
                "--empty-shell" => cfg.empty_shell = true,
                "--control-bar" => cfg.show_control_bar = true,
                "--theater" => cfg.theater = true,
                "--quality-open" => cfg.quality_open = true,
                "--chat-hidden" => cfg.chat_visible = false,
                "--hover" => {
                    if let Some(v) = args.next()
                        && let Some(p) = parse_pair::<f32>(&v)
                    {
                        cfg.hover_pos = Some(p);
                    }
                }
                "--chat-initial" => {
                    if let Some(v) = args.next()
                        && let Ok(n) = v.parse()
                    {
                        cfg.chat_initial = n;
                    }
                }
                "--chat-cap" => {
                    if let Some(v) = args.next()
                        && let Ok(n) = v.parse()
                    {
                        cfg.chat_cap = n;
                    }
                }
                "--chat-rate" => {
                    if let Some(v) = args.next()
                        && let Ok(r) = v.parse::<f64>()
                        && r.is_finite()
                        && r >= 0.0
                    {
                        cfg.chat_rate = r;
                    }
                }
                "--home-state" => {
                    if let Some(v) = args.next()
                        && let Some(hs) = parse_home_state(&v)
                    {
                        cfg.home_state = hs;
                    }
                }
                "--home-query" => {
                    if let Some(v) = args.next() {
                        cfg.home_query = v;
                    }
                }
                "--screenshot" => {
                    if let Some(v) = args.next() {
                        cfg.screenshot = Some(PathBuf::from(v));
                    }
                }
                "--capture-suite" => {
                    if let Some(v) = args.next() {
                        cfg.capture_suite = Some(PathBuf::from(v));
                    }
                }
                "--screenshot-delay" => {
                    if let Some(v) = args.next()
                        && let Ok(s) = v.parse::<f64>()
                        && s.is_finite()
                        && s > 0.0
                    {
                        cfg.screenshot_delay = s;
                    }
                }
                "--warmup" => {
                    if let Some(v) = args.next()
                        && let Ok(s) = v.parse::<f64>()
                        && s.is_finite()
                        && s >= 0.0
                    {
                        cfg.warmup_secs = s;
                    }
                }
                "--exit-after" => {
                    if let Some(v) = args.next()
                        && let Ok(s) = v.parse::<f64>()
                        && s.is_finite()
                        && s > 0.0
                    {
                        cfg.exit_after_secs = Some(s);
                    }
                }
                "--scroll-up-after" => {
                    if let Some(v) = args.next()
                        && let Ok(s) = v.parse::<f64>()
                        && s.is_finite()
                        && s > 0.0
                    {
                        cfg.scroll_up_after = Some(s);
                    }
                }
                "--scroll-notches" => {
                    if let Some(v) = args.next()
                        && let Ok(n) = v.parse::<i32>()
                    {
                        cfg.scroll_notches = n;
                    }
                }
                "--click-jump-after" => {
                    if let Some(v) = args.next()
                        && let Ok(s) = v.parse::<f64>()
                        && s.is_finite()
                        && s > 0.0
                    {
                        cfg.click_jump_after = Some(s);
                    }
                }
                "--seq-prefix" => cfg.seq_prefix = true,
                _ => {}
            }
        }

        cfg
    }
}

// ============================================================================
// Process Memory & CPU measurement (Win32)
// ============================================================================

#[derive(Clone, Copy, Debug, Default)]
struct ProcMetrics {
    pws_bytes: u64,
    commit_bytes: u64,
    cpu_100ns: u64,
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn sample_own_metrics() -> ProcMetrics {
    let handle = unsafe { GetCurrentProcess() };
    let mut pws_bytes = 0u64;
    let mut commit_bytes = 0u64;

    let mut ex2 = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        ..Default::default()
    };
    let ptr_ex2 = (&mut ex2 as *mut PROCESS_MEMORY_COUNTERS_EX2).cast::<PROCESS_MEMORY_COUNTERS>();
    if unsafe { GetProcessMemoryInfo(handle, ptr_ex2, ex2.cb) }.is_ok() {
        pws_bytes = ex2.PrivateWorkingSetSize as u64;
        commit_bytes = ex2.PrivateUsage as u64;
    } else {
        let mut ex = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let ptr_ex = (&mut ex as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>();
        if unsafe { GetProcessMemoryInfo(handle, ptr_ex, ex.cb) }.is_ok() {
            commit_bytes = ex.PrivateUsage as u64;
        }
    }

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let cpu_100ns =
        if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) }
            .is_ok()
        {
            filetime_to_u64(kernel).saturating_add(filetime_to_u64(user))
        } else {
            0
        };

    ProcMetrics {
        pws_bytes,
        commit_bytes,
        cpu_100ns,
    }
}

fn format_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

// ============================================================================
// Screenshot capture via Slint take_snapshot() -> PNG
// ============================================================================

fn write_rgba_png(out_path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }

    let file = File::create(out_path).map_err(|e| format!("create png failed: {e}"))?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("png header failed: {e}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| format!("png write failed: {e}"))?;
    Ok(())
}

fn capture_window_png(
    ui: &MainWindow,
    hwnd_raw: isize,
    out_path: &Path,
) -> Result<(u32, u32), String> {
    if let Ok(buf) = ui.window().take_snapshot() {
        let w = buf.width();
        let h = buf.height();
        if w > 0 && h > 0 {
            write_rgba_png(out_path, w, h, buf.as_bytes())?;
            return Ok((w, h));
        }
    }

    if hwnd_raw == 0 {
        return Err("null HWND".into());
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) }.map_err(|e| format!("GetClientRect failed: {e}"))?;
    let width = (rc.right - rc.left).max(1) as u32;
    let height = (rc.bottom - rc.top).max(1) as u32;

    let win_dc = unsafe { GetDC(Some(hwnd)) };
    if win_dc.is_invalid() {
        return Err("GetDC(hwnd) failed".into());
    }
    let mem_dc = unsafe { CreateCompatibleDC(Some(win_dc)) };
    if mem_dc.is_invalid() {
        unsafe {
            let _ = ReleaseDC(Some(hwnd), win_dc);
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
                let _ = ReleaseDC(Some(hwnd), win_dc);
            }
            return Err("CreateDIBSection failed".into());
        }
    };

    let old_obj = unsafe { SelectObject(mem_dc, hbm.into()) };
    let blt_ok = unsafe {
        BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            Some(win_dc),
            0,
            0,
            SRCCOPY,
        )
    }
    .is_ok();
    let ok = if blt_ok {
        true
    } else {
        unsafe { PrintWindow(hwnd.0, mem_dc.0, PW_RENDERFULLCONTENT) != 0 }
    };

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
        let _ = ReleaseDC(Some(hwnd), win_dc);
    }

    if !ok {
        return Err("BitBlt and PrintWindow both failed".into());
    }

    write_rgba_png(out_path, width, height, &rgba)?;
    Ok((width, height))
}

fn dispatch_scroll_at_logical(ui: &MainWindow, x: f32, y: f32, notches: i32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(SlintWindowEvent::PointerMoved { position: pos });
    let step = if notches > 0 { 60.0 } else { -60.0 };
    for _ in 0..notches.unsigned_abs() {
        ui.window()
            .dispatch_event(SlintWindowEvent::PointerScrolled {
                position: pos,
                delta_x: 0.0,
                delta_y: step,
            });
    }
}

fn dispatch_click_at_logical(ui: &MainWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(SlintWindowEvent::PointerMoved { position: pos });
    ui.window()
        .dispatch_event(SlintWindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
    ui.window()
        .dispatch_event(SlintWindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
}

// ============================================================================
// Procedural Image Generators (avatars, badges, emotes, thumbnails, box art)
// ============================================================================

type Rgb = (u8, u8, u8);
type MockUser<'a> = (&'a str, &'a str, Rgb, &'a [usize]);

fn make_badge_icon(bg: Rgb, fg: Rgb, shape: u8) -> Image {
    let w = 18u32;
    let h = 18u32;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let px = buf.make_mut_slice();
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) as usize;
            let fx = x as f32 - 8.5;
            let fy = y as f32 - 8.5;
            let qx = fx.abs() - 5.0;
            let qy = fy.abs() - 5.0;
            let sdf = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt()
                + qx.max(qy).min(0.0)
                - 3.2;
            if sdf > 0.6 {
                px[idx] = Rgba8Pixel::new(0, 0, 0, 0);
                continue;
            }
            let alpha = ((0.6 - sdf) / 1.2 * 255.0).clamp(0.0, 255.0) as u8;
            let is_fg = match shape {
                0 => (fx * fx + fy * fy).sqrt() < 4.0,
                1 => (fx.abs() - fy.abs()).abs() < 1.6 && fx.abs() < 5.0,
                2 => fx.abs() + fy.abs() < 5.0,
                3 => fx.abs() < 2.2 || fy.abs() < 2.2,
                _ => fy > -1.0 && fy < 2.5 && fx.abs() < 4.5,
            };
            let (r, g, b) = if is_fg { fg } else { bg };
            px[idx] = Rgba8Pixel::new(r, g, b, alpha);
        }
    }
    Image::from_rgba8(buf)
}

fn make_emote_image(w: u32, h: u32, base: Rgb, accent: Rgb, style: u8) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let px = buf.make_mut_slice();
    let cx = (w as f32 - 1.0) * 0.5;
    let cy = (h as f32 - 1.0) * 0.5;
    let rx = cx - 1.2;
    let ry = cy - 1.2;

    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) as usize;
            let nx = (x as f32 - cx) / rx;
            let ny = (y as f32 - cy) / ry;
            let d = (nx * nx + ny * ny).sqrt();
            if d > 1.05 {
                px[idx] = Rgba8Pixel::new(0, 0, 0, 0);
                continue;
            }
            let alpha = ((1.05 - d) / 0.12 * 255.0).clamp(0.0, 255.0) as u8;
            let shade = (1.0 - ny * 0.18).clamp(0.75, 1.15);
            let mut r = (f32::from(base.0) * shade).clamp(0.0, 255.0) as u8;
            let mut g = (f32::from(base.1) * shade).clamp(0.0, 255.0) as u8;
            let mut b = (f32::from(base.2) * shade).clamp(0.0, 255.0) as u8;

            let left_eye = ((nx + 0.34).powi(2) + (ny + 0.22).powi(2)).sqrt() < 0.16;
            let right_eye = ((nx - 0.34).powi(2) + (ny + 0.22).powi(2)).sqrt() < 0.16;
            let mouth = match style % 4 {
                0 => {
                    ny > 0.12
                        && ny < 0.55
                        && nx.abs() < 0.48
                        && (nx * nx * 0.9 + (ny - 0.12).powi(2)) < 0.22
                }
                1 => (nx * nx * 2.2 + (ny - 0.28).powi(2) * 3.0) < 0.18,
                2 => ny > 0.25 && ny < 0.42 && nx.abs() < 0.6,
                _ => {
                    ((nx.abs() - 0.22).powi(2) + (ny + 0.15).powi(2)) < 0.12
                        || (ny > 0.0 && ny < 0.45 && nx.abs() < 0.38 - ny * 0.7)
                }
            };

            if d > 0.88 {
                r = accent.0;
                g = accent.1;
                b = accent.2;
            } else if left_eye || right_eye {
                r = 24;
                g = 25;
                b = 30;
            } else if mouth {
                r = accent.0;
                g = accent.1;
                b = accent.2;
            }

            px[idx] = Rgba8Pixel::new(r, g, b, alpha);
        }
    }
    Image::from_rgba8(buf)
}

fn make_avatar_image(seed: usize) -> Image {
    let palettes: [(Rgb, Rgb); 10] = [
        ((145, 71, 255), (58, 30, 118)),
        ((235, 84, 52), (104, 34, 62)),
        ((46, 168, 134), (20, 68, 86)),
        ((72, 132, 240), (38, 46, 118)),
        ((226, 168, 48), (118, 56, 28)),
        ((216, 72, 166), (82, 32, 98)),
        ((64, 186, 212), (24, 64, 102)),
        ((122, 204, 82), (34, 88, 46)),
        ((240, 120, 62), (96, 38, 34)),
        ((164, 112, 255), (46, 52, 108)),
    ];
    let (primary, secondary) = palettes[seed % palettes.len()];
    let size = 64u32;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
    let px = buf.make_mut_slice();
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 / (size as f32);
            let fy = y as f32 / (size as f32);
            let t = (fx * 0.6 + fy * 0.4).clamp(0.0, 1.0);
            let mut r = (f32::from(primary.0) * (1.0 - t) + f32::from(secondary.0) * t) as u8;
            let mut g = (f32::from(primary.1) * (1.0 - t) + f32::from(secondary.1) * t) as u8;
            let mut b = (f32::from(primary.2) * (1.0 - t) + f32::from(secondary.2) * t) as u8;

            let dx = fx - 0.5;
            let dy = fy - 0.42;
            let head = (dx * dx + dy * dy).sqrt() < 0.19;
            let body = (dx * dx * 1.35 + (fy - 0.88).powi(2) * 2.4) < 0.15;
            if head || body {
                r = r.saturating_add(72);
                g = g.saturating_add(72);
                b = b.saturating_add(72);
            }
            px[(y * size + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buf)
}

fn make_thumbnail(seed: usize) -> Image {
    let w = 320u32;
    let h = 180u32;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let px = buf.make_mut_slice();

    let palettes: [(Rgb, Rgb, Rgb); 8] = [
        ((24, 34, 62), (62, 118, 178), (169, 112, 255)),
        ((38, 22, 54), (128, 62, 168), (242, 180, 65)),
        ((18, 46, 42), (42, 146, 122), (245, 118, 86)),
        ((52, 26, 26), (176, 68, 52), (255, 206, 86)),
        ((22, 32, 46), (82, 108, 148), (118, 214, 152)),
        ((46, 36, 20), (168, 122, 48), (102, 182, 255)),
        ((28, 26, 58), (94, 86, 184), (255, 110, 166)),
        ((20, 42, 56), (52, 134, 176), (255, 146, 72)),
    ];
    let (c0, c1, acc) = palettes[seed % palettes.len()];

    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let wave = ((fx * 6.0 + seed as f32 * 0.9).sin() * 0.08 + fy).clamp(0.0, 1.0);
            let mut r = (f32::from(c0.0) * (1.0 - wave) + f32::from(c1.0) * wave) as u8;
            let mut g = (f32::from(c0.1) * (1.0 - wave) + f32::from(c1.1) * wave) as u8;
            let mut b = (f32::from(c0.2) * (1.0 - wave) + f32::from(c1.2) * wave) as u8;

            let cx = 0.25 + ((seed * 37) % 50) as f32 / 100.0;
            let cy = 0.35 + ((seed * 23) % 30) as f32 / 100.0;
            let dist = ((fx - cx) * 1.77).hypot(fy - cy);
            if dist < 0.24 {
                let blend = (1.0 - dist / 0.24) * 0.55;
                r = (f32::from(r) * (1.0 - blend) + f32::from(acc.0) * blend) as u8;
                g = (f32::from(g) * (1.0 - blend) + f32::from(acc.1) * blend) as u8;
                b = (f32::from(b) * (1.0 - blend) + f32::from(acc.2) * blend) as u8;
            }

            // Faux mini-cam box in bottom-right corner
            if x > w - 76 && x < w - 12 && y > h - 54 && y < h - 10 {
                let border = x <= w - 74 || x >= w - 14 || y <= h - 52 || y >= h - 12;
                if border {
                    r = acc.0;
                    g = acc.1;
                    b = acc.2;
                } else {
                    r = (r / 2).saturating_add(16);
                    g = (g / 2).saturating_add(18);
                    b = (b / 2).saturating_add(24);
                }
            }

            if fy > 0.72 {
                let dim = 1.0 - ((fy - 0.72) / 0.28) * 0.45;
                r = (f32::from(r) * dim) as u8;
                g = (f32::from(g) * dim) as u8;
                b = (f32::from(b) * dim) as u8;
            }

            px[(y * w + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buf)
}

fn make_box_art(seed: usize) -> Image {
    let w = 180u32;
    let h = 240u32;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let px = buf.make_mut_slice();

    let palettes: [(Rgb, Rgb, Rgb); 10] = [
        ((36, 20, 68), (112, 54, 188), (242, 198, 92)),
        ((20, 40, 64), (56, 128, 188), (255, 134, 64)),
        ((52, 24, 28), (168, 58, 48), (255, 212, 102)),
        ((18, 48, 38), (52, 152, 112), (176, 232, 120)),
        ((42, 32, 18), (162, 114, 46), (255, 224, 132)),
        ((24, 24, 52), (82, 74, 178), (244, 104, 172)),
        ((18, 42, 54), (44, 140, 176), (116, 236, 222)),
        ((48, 22, 46), (164, 52, 136), (255, 172, 92)),
        ((26, 36, 26), (86, 134, 68), (232, 214, 112)),
        ((32, 26, 38), (104, 82, 142), (169, 112, 255)),
    ];
    let (c0, c1, acc) = palettes[seed % palettes.len()];

    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let diag = (fx * 0.45 + fy * 0.75).clamp(0.0, 1.0);
            let mut r = (f32::from(c0.0) * (1.0 - diag) + f32::from(c1.0) * diag) as u8;
            let mut g = (f32::from(c0.1) * (1.0 - diag) + f32::from(c1.1) * diag) as u8;
            let mut b = (f32::from(c0.2) * (1.0 - diag) + f32::from(c1.2) * diag) as u8;

            // Bold cover-art emblem
            let dx = fx - 0.5;
            let dy = fy - 0.42;
            let ring = (dx * dx + dy * dy * 1.4).sqrt();
            if (0.20..0.28).contains(&ring) || (dx.abs() + dy.abs() < 0.16 && seed.is_multiple_of(2)) {
                r = ((u16::from(r) + u16::from(acc.0) * 2) / 3) as u8;
                g = ((u16::from(g) + u16::from(acc.1) * 2) / 3) as u8;
                b = ((u16::from(b) + u16::from(acc.2) * 2) / 3) as u8;
            }

            // Diagonal light slash
            let slash = (fx - fy * 0.7 + (seed as f32 * 0.13) % 0.4 - 0.2).abs();
            if slash < 0.04 {
                r = r.saturating_add(36);
                g = g.saturating_add(36);
                b = b.saturating_add(36);
            }

            // Bottom title band shading
            if fy > 0.76 {
                let dim = 1.0 - ((fy - 0.76) / 0.24) * 0.55;
                r = (f32::from(r) * dim) as u8;
                g = (f32::from(g) * dim) as u8;
                b = (f32::from(b) * dim) as u8;
            }

            px[(y * w + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buf)
}

// ============================================================================
// Fake Chat, Emotes, Sidebar, Categories & Stream Data
// ============================================================================

struct EmoteSet {
    badges: Vec<(Image, &'static str)>,
    kekw: Image,
    kekw_hi: Image,
    pog: Image,
    pog_hi: Image,
    wide: Image,
    wide_hi: Image,
    heart: Image,
    heart_hi: Image,
    picker_items: Vec<EmoteItem>,
}

impl EmoteSet {
    fn new() -> Self {
        let badges = vec![
            (make_badge_icon((226, 40, 40), (255, 255, 255), 0), "Sändare"),
            (make_badge_icon((42, 168, 72), (255, 255, 255), 1), "Moderator"),
            (make_badge_icon((212, 58, 178), (255, 255, 255), 2), "VIP"),
            (make_badge_icon((145, 71, 255), (255, 232, 130), 3), "Prenumerant (12 månader)"),
            (make_badge_icon((56, 146, 235), (255, 255, 255), 4), "Prime Gaming"),
        ];
        let kekw = make_emote_image(28, 28, (245, 206, 66), (210, 74, 42), 0);
        let kekw_hi = make_emote_image(84, 84, (245, 206, 66), (210, 74, 42), 0);
        let pog = make_emote_image(28, 28, (112, 208, 118), (44, 118, 56), 1);
        let pog_hi = make_emote_image(84, 84, (112, 208, 118), (44, 118, 56), 1);
        let wide = make_emote_image(56, 28, (96, 178, 245), (34, 78, 162), 2);
        let wide_hi = make_emote_image(168, 84, (96, 178, 245), (34, 78, 162), 2);
        let heart = make_emote_image(28, 28, (238, 72, 108), (255, 198, 210), 3);
        let heart_hi = make_emote_image(84, 84, (238, 72, 108), (255, 198, 210), 3);

        let names = [
            "KEKW", "PogChamp", "LUL", "Kappa", "nordicHype", "nordicGG", "nordicLove",
            "nordicFika", "PepeHands", "Sadge", "FeelsGoodMan", "monkaS", "catJAM", "EZ",
            "Clap", "5Head", "NODDERS", "COPIUM", "GIGACHAD", "peepoHappy", "peepoClap",
            "AYAYA", "OMEGALUL", "POGGERS", "HeyGuys", "NotLikeThis", "BibleThump", "WutFace",
            "DansGame", "ResidentSleeper", "VoHiYo", "Jebaited", "4Head", "Kreygasm", "TriHard",
            "cmonBruh", "peepoSad", "HYPERS", "modCheck", "Bedge",
        ];
        let base_colors: [(Rgb, Rgb); 8] = [
            ((245, 206, 66), (210, 74, 42)),
            ((112, 208, 118), (44, 118, 56)),
            ((96, 178, 245), (34, 78, 162)),
            ((238, 72, 108), (255, 198, 210)),
            ((176, 118, 255), (82, 36, 164)),
            ((255, 152, 74), (168, 62, 24)),
            ((94, 218, 206), (26, 106, 112)),
            ((242, 134, 204), (144, 40, 104)),
        ];
        let picker_items: Vec<EmoteItem> = names
            .iter()
            .enumerate()
            .map(|(i, &name)| {
                let (c0, c1) = base_colors[i % base_colors.len()];
                EmoteItem {
                    name: name.into(),
                    image: make_emote_image(28, 28, c0, c1, i as u8),
                    has_image: true,
                    owner: "Preview".into(),
                    source: "Twitch".into(),
                    locked: false,
                }
            })
            .collect();

        Self {
            badges,
            kekw,
            kekw_hi,
            pog,
            pog_hi,
            wide,
            wide_hi,
            heart,
            heart_hi,
            picker_items,
        }
    }
}

fn text_tok(s: &str) -> ChatToken {
    ChatToken {
        kind: ChatTokenKind::Text,
        text: s.into(),
        image: Image::default(),
        width: 0.0,
        height: 0.0,
        url: "".into(),
        source: "".into(),
    }
}

fn mention_tok(s: &str) -> ChatToken {
    ChatToken {
        kind: ChatTokenKind::Mention,
        text: s.into(),
        image: Image::default(),
        width: 0.0,
        height: 0.0,
        url: "".into(),
        source: "".into(),
    }
}

fn link_tok(url: &str) -> ChatToken {
    ChatToken {
        kind: ChatTokenKind::Link,
        text: url.into(),
        image: Image::default(),
        width: 0.0,
        height: 0.0,
        url: url.into(),
        source: "".into(),
    }
}

fn emote_tok(name: &str, source: &str, url: &str, img: &Image, w: f32, h: f32) -> ChatToken {
    ChatToken {
        kind: ChatTokenKind::Image,
        text: name.into(),
        image: img.clone(),
        width: w,
        height: h,
        url: url.into(),
        source: source.into(),
    }
}

fn words_to_tokens(s: &str) -> Vec<ChatToken> {
    s.split_whitespace().map(text_tok).collect()
}

fn build_chat_line(seq: usize, emotes: &EmoteSet, seq_prefix: bool) -> ChatLine {
    let users: [MockUser<'_>; 10] = [
        ("nordicgamer", "NordicGamer", (255, 127, 80), &[1, 3]),
        ("kaffelasse", "KaffeLasse", (94, 214, 152), &[3]),
        ("svenskspeedrun", "SvenskSpeedrun", (130, 178, 255), &[2, 3, 4]),
        ("pixelmaja", "PixelMaja", (245, 130, 214), &[]),
        ("fjordviking_se", "FjordViking_SE", (255, 208, 92), &[3]),
        ("bytebyggare", "ByteByggare", (112, 224, 232), &[1]),
        ("langtanvandarnamn", "LångtAnvändarnamnSomTestarEllips", (255, 148, 128), &[0, 3]),
        ("chattbot9000", "ChattBot9000", (174, 146, 255), &[4]),
        ("snostormen", "SnöStormen", (142, 230, 120), &[2]),
        ("hjalmarcs", "HjalmarCS", (255, 178, 102), &[]),
    ];

    let (login, name, rgb, badge_idxs) = users[seq % users.len()];
    let name_color = Color::from_rgb_u8(rgb.0, rgb.1, rgb.2);
    let badges: Vec<ChatBadge> = badge_idxs
        .iter()
        .map(|&i| ChatBadge {
            image: emotes.badges[i].0.clone(),
            title: emotes.badges[i].1.into(),
        })
        .collect();
    let id = SharedString::from(format!("msg-{seq}"));

    let pattern = seq % 12;
    let mut is_action = false;
    let mut is_system = false;
    let mut is_notice = false;
    let mut is_highlight = false;
    let mut system_text = SharedString::default();
    let mut reply_to = SharedString::default();
    let mut deleted = false;

    let mut tokens: Vec<ChatToken> = match pattern {
        0 => {
            let mut t = words_to_tokens(
                "Vilken otrolig runda nyss! Det där skottet genom röken var helt sjukt",
            );
            t.push(emote_tok("PogChamp", "Twitch", "preview://pog", &emotes.pog, 28.0, 28.0));
            t.push(emote_tok("KEKW", "7TV", "preview://kekw", &emotes.kekw, 28.0, 28.0));
            t
        }
        1 => {
            let mut t =
                words_to_tokens("Håller helt med om det där, man ser knappt fienden förrän");
            t.push(emote_tok("widepeepoHappy", "BetterTTV", "preview://wide", &emotes.wide, 56.0, 28.0));
            t.extend(words_to_tokens("och sen smäller det direkt från mid!"));
            t
        }
        2 => {
            reply_to = "NordicGamer".into();
            let mut t = vec![mention_tok("@NordicGamer")];
            t.extend(words_to_tokens(
                "Ja exakt, ping ligger stabilt på 14 ms idag och bildkvaliteten ser superfin ut",
            ));
            t.push(emote_tok("nordicLove", "FrankerFaceZ", "preview://heart", &emotes.heart, 28.0, 28.0));
            t
        }
        3 => {
            let mut t = words_to_tokens("Kolla klippet här:");
            t.push(link_tok(
                "https://www.example.invalid/klipp/superlangt_segment_utan_mellanslag_1234567890",
            ));
            t.push(text_tok("sjukt!"));
            t
        }
        4 => {
            is_system = true;
            system_text = format!("{name} prenumererade i 14 månader i rad!").into();
            let mut t = words_to_tokens("Tack för världens bästa sändningar varje fredag!");
            t.push(emote_tok("nordicLove", "FrankerFaceZ", "preview://heart", &emotes.heart, 28.0, 28.0));
            t
        }
        5 => {
            is_action = true;
            let mut t =
                words_to_tokens("hämtar nybryggt kaffe och hejar på laget i förlängningen");
            t.push(emote_tok("PogChamp", "Twitch", "preview://pog", &emotes.pog, 28.0, 28.0));
            t
        }
        6 => {
            deleted = true;
            Vec::new()
        }
        7 => {
            is_highlight = true;
            let mut t = words_to_tokens("Snyggt jobbat 🔥🎉❤️ åäö ÅÄÖ det går som tåget 🚀");
            t.push(emote_tok("KEKW", "7TV", "preview://kekw", &emotes.kekw, 28.0, 28.0));
            t
        }
        8 => {
            is_notice = true;
            system_text = "Långsam chatt är nu aktiverad (30 s).".into();
            return ChatLine {
                id,
                name: SharedString::default(),
                name_color,
                badges: ModelRc::default(),
                tokens: ModelRc::default(),
                is_action: false,
                is_system: false,
                is_notice,
                system_text,
                reply_to: SharedString::default(),
                deleted: false,
                login: SharedString::default(),
                is_highlight: false,
                is_announcement: false,
                announcement_color: Color::default(),
                announcement_color_end: Color::default(),
                can_reply: false,
                ..Default::default()
            };
        }
        9 => {
            system_text = "SvenskSpeedrun raidar med 420 tittare!".into();
            return ChatLine {
                id,
                name: SharedString::default(),
                name_color,
                badges: ModelRc::default(),
                tokens: ModelRc::default(),
                is_action: false,
                is_system: true,
                is_notice: false,
                system_text,
                reply_to: SharedString::default(),
                deleted: false,
                login: SharedString::default(),
                is_highlight: false,
                is_announcement: false,
                announcement_color: Color::default(),
                announcement_color_end: Color::default(),
                can_reply: false,
                ..Default::default()
            };
        }
        10 => vec![
            emote_tok("PogChamp", "Twitch", "preview://pog", &emotes.pog, 28.0, 28.0),
            emote_tok("widepeepoHappy", "BetterTTV", "preview://wide", &emotes.wide, 56.0, 28.0),
            emote_tok("KEKW", "7TV", "preview://kekw", &emotes.kekw, 28.0, 28.0),
            emote_tok("nordicLove", "FrankerFaceZ", "preview://heart", &emotes.heart, 28.0, 28.0),
        ],
        _ => {
            let mut t = words_to_tokens("Hej");
            t.push(mention_tok("@KaffeLasse"));
            t.extend(words_to_tokens("vilken karta blir det efter den här?"));
            t
        }
    };

    if seq_prefix && !deleted {
        tokens.insert(0, text_tok(&format!("#{seq}")));
    }

    let can_reply = !is_system && !is_notice && !deleted;
    ChatLine {
        id,
        name: name.into(),
        name_color,
        badges: ModelRc::new(VecModel::from(badges)),
        tokens: ModelRc::new(VecModel::from(tokens)),
        is_action,
        is_system,
        is_notice,
        system_text,
        reply_to,
        deleted,
        login: login.into(),
        is_highlight,
        is_announcement: false,
        announcement_color: Color::default(),
        announcement_color_end: Color::default(),
        can_reply,
        ..Default::default()
    }
}

fn tag_model(tags: &[&str]) -> ModelRc<SharedString> {
    let v: Vec<SharedString> = tags.iter().map(|s| SharedString::from(*s)).collect();
    ModelRc::new(VecModel::from(v))
}

fn build_mock_streams() -> Vec<StreamCardInfo> {
    type StreamEntry<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str, bool, &'a [&'a str]);
    let entries: [StreamEntry<'_>; 16] = [
        (
            "nordicarena",
            "NordicArena",
            "SM-final i Counter-Strike 2 — Karta 3 avgör allt! (!schema)",
            "Counter-Strike 2",
            "24,8 tn",
            true,
            &["Svenska", "E-sport", "FPS"],
        ),
        (
            "svenskspeedrun",
            "SvenskSpeedrun",
            "Any% världsrekordförsök utan glitchar — dag 19",
            "Zelda: Tears of the Kingdom",
            "11,4 tn",
            true,
            &["Svenska", "Speedrun"],
        ),
        (
            "kodstugan",
            "KodStugan",
            "Bygger en blixtsnabb webbläsare i Rust & Slint från grunden",
            "Programvaruutveckling",
            "4,4 tn",
            true,
            &["Rust", "Svenska", "Utveckling"],
        ),
        (
            "pixelmaja",
            "PixelMaja",
            "Lugn fredagskväll med indie-spel och fika",
            "Hades II",
            "3,2 tn",
            true,
            &["Svenska", "Indie", "Lugnt"],
        ),
        (
            "fjordracing",
            "FjordRacing",
            "24-timmars endurance på Spa — regn väntas om 20 min",
            "iRacing",
            "8,9 tn",
            true,
            &["Racing", "Simulator"],
        ),
        (
            "kaffelasse",
            "KaffeLasse",
            "Snackar teknik, kaffe och nyheter med chatten",
            "Bara chatta",
            "1,9 tn",
            true,
            &["Svenska", "IRL"],
        ),
        (
            "strategisverige",
            "StrategiSverige",
            "Stormaktskampanj i Europa — fredagskväll med tittarna",
            "Europa Universalis IV",
            "2,6 tn",
            true,
            &["Strategi", "Svenska"],
        ),
        (
            "vinterbygge",
            "VinterBygge",
            "Storstadsbygge utan moddar — trafiklösning i centrum",
            "Cities: Skylines II",
            "1,5 tn",
            true,
            &["Stadsbygge", "Svenska"],
        ),
        (
            "synthlabbet",
            "SynthLabbet",
            "Live analog synth-jam & ljuddesign (inga förinspelade slingor)",
            "Musik",
            "980",
            true,
            &["Musik", "Synth", "Live"],
        ),
        (
            "dota_norden",
            "DotaNorden",
            "Kval till höstturneringen — semifinal Bäst av 3",
            "Dota 2",
            "15,2 tn",
            true,
            &["MOBA", "Turnering"],
        ),
        (
            "schackklubben",
            "SchackKlubben",
            "Blixtschack 3+0 mot tittare hela kvällen",
            "Schack",
            "2,1 tn",
            true,
            &["Schack", "Svenska"],
        ),
        (
            "rymdresan",
            "RymdResan",
            "Bygger rymdstation runt Jool — kommer raketen hålla?",
            "Kerbal Space Program",
            "1,3 tn",
            false,
            &["Rymd", "Svenska"],
        ),
        (
            "valheim_laget",
            "ValheimLaget",
            "Hardcore-runda i Ashlands utan portaler",
            "Valheim",
            "3,5 tn",
            true,
            &["Co-op", "Svenska"],
        ),
        (
            "matlagning_live",
            "MatlagningLive",
            "Hemgjord ramen från scratch — buljongen har kokat i 12 timmar",
            "Mat & dryck",
            "2,9 tn",
            true,
            &["Matlagning", "IRL"],
        ),
        (
            "factorio_fabriken",
            "FactorioFabriken",
            "10 000 vetenskap per minut — tåglogistik och UPS-optimering",
            "Factorio",
            "2,5 tn",
            true,
            &["Automatisering", "Svenska"],
        ),
        (
            "elden_utmaning",
            "EldenUtmaning",
            "Nivå 1 alla bossar utan att ta skada — försök 142",
            "Elden Ring",
            "6,7 tn",
            true,
            &["Utmaning", "RPG"],
        ),
    ];

    let mut infos = Vec::with_capacity(entries.len());
    for (idx, (login, name, title, game, viewers, has_thumb, tags)) in entries.iter().enumerate() {
        infos.push(StreamCardInfo {
            login: (*login).into(),
            name: (*name).into(),
            title: (*title).into(),
            game: (*game).into(),
            viewers: (*viewers).into(),
            live: true,
            thumbnail: if *has_thumb {
                make_thumbnail(idx)
            } else {
                Image::default()
            },
            has_thumbnail: *has_thumb,
            avatar: make_avatar_image(idx),
            has_avatar: true,
            tags: tag_model(tags),
            partner: idx % 2 == 0,
            uptime: "2:14:08".into(),
        });
    }
    infos
}

fn build_mock_categories() -> Vec<CategoryInfo> {
    let entries: [(&str, &str, &str, &[&str]); 14] = [
        ("just-chatting", "Bara chatta", "412,5 tn", &["IRL"]),
        ("counter-strike", "Counter-Strike 2", "128,4 tn", &["FPS", "Skjutare"]),
        ("world-of-warcraft", "World of Warcraft", "74,2 tn", &["Rollspel", "MMO"]),
        ("league-of-legends", "League of Legends", "92,1 tn", &["MOBA", "Strategi"]),
        ("path-of-exile-2", "Path of Exile 2", "81,9 tn", &["Rollspel", "Action"]),
        ("dota-2", "Dota 2", "54,3 tn", &["MOBA", "E-sport"]),
        ("minecraft", "Minecraft", "48,7 tn", &["Sandlåda", "Överlevnad"]),
        ("valorant", "VALORANT", "43,1 tn", &["FPS", "Skjutare"]),
        ("grand-theft-auto-v", "Grand Theft Auto V", "42,1 tn", &["Action", "Rollspel"]),
        ("software-and-game-development", "Programvaruutveckling", "14,6 tn", &["Kreativt", "Kod"]),
        ("chess", "Schack", "18,2 tn", &["Strategi", "Brädspel"]),
        ("hades-ii", "Hades II", "12,9 tn", &["Roguelike", "Indie"]),
        ("music", "Musik", "22,4 tn", &["Kreativt", "Live"]),
        ("factorio", "Factorio", "9,8 tn", &["Strategi", "Simulering"]),
    ];

    entries
        .iter()
        .enumerate()
        .map(|(i, (slug, name, viewers, tags))| CategoryInfo {
            slug: (*slug).into(),
            name: (*name).into(),
            viewers: (*viewers).into(),
            tags: tag_model(tags),
            art: make_box_art(i),
            has_art: true,
        })
        .collect()
}

fn build_sidebar_channels() -> (Vec<SidebarChannel>, Vec<SidebarChannel>) {
    let followed_entries: [(&str, &str, &str, &str, bool); 6] = [
        ("nordicarena", "NordicArena", "Counter-Strike 2", "24,8 tn", true),
        ("kodstugan", "KodStugan", "Programvaruutveckling", "4,4 tn", true),
        ("svenskspeedrun", "SvenskSpeedrun", "Zelda: TotK", "11,4 tn", true),
        ("pixelmaja", "PixelMaja", "Hades II", "3,2 tn", true),
        ("kaffelasse", "KaffeLasse", "Bara chatta", "1,9 tn", true),
        ("retroarkaden", "RetroArkaden", "", "", false),
    ];
    let offline_names = ["Bergakungen", "Dalaspelar", "Granskogen", "Norrsken", "Skargarden"];
    let rec_entries: [(&str, &str, &str, &str, bool); 10] = [
        ("dota_norden", "DotaNorden", "Dota 2", "15,2 tn", true),
        ("fjordracing", "FjordRacing", "iRacing", "8,9 tn", true),
        ("elden_utmaning", "EldenUtmaning", "Elden Ring", "6,7 tn", true),
        ("valheim_laget", "ValheimLaget", "Valheim", "3,5 tn", true),
        ("matlagning_live", "MatlagningLive", "Mat & dryck", "2,9 tn", true),
        ("strategisverige", "StrategiSverige", "Europa Universalis IV", "2,6 tn", true),
        ("factorio_fabriken", "FactorioFabriken", "Factorio", "2,5 tn", true),
        ("schackklubben", "SchackKlubben", "Schack", "2,1 tn", true),
        ("vinterbygge", "VinterBygge", "Cities: Skylines II", "1,5 tn", true),
        ("synthlabbet", "SynthLabbet", "Musik", "980", true),
    ];

    let followed = followed_entries
        .iter()
        .enumerate()
        .map(|(i, (login, name, game, viewers, live))| SidebarChannel {
            login: (*login).into(),
            name: (*name).into(),
            title: "".into(),
            game: (*game).into(),
            viewers: (*viewers).into(),
            live: *live,
            avatar: make_avatar_image(i),
            has_avatar: true,
            has_hype_train: i == 0,
            shared_count: if i == 1 { 1 } else { 0 },
        })
        .chain(offline_names.iter().enumerate().map(|(i, name)| SidebarChannel {
            login: name.to_lowercase().into(),
            name: (*name).into(),
            avatar: make_avatar_image(i + 2),
            has_avatar: true,
            ..Default::default()
        }))
        .collect();

    let recommended = rec_entries
        .iter()
        .enumerate()
        .map(|(i, (login, name, game, viewers, live))| SidebarChannel {
            login: (*login).into(),
            name: (*name).into(),
            title: "".into(),
            game: (*game).into(),
            viewers: (*viewers).into(),
            live: *live,
            avatar: make_avatar_image(i + 4),
            has_avatar: true,
            has_hype_train: false,
            shared_count: 0,
        })
        .collect();

    (followed, recommended)
}

fn build_qualities() -> Vec<QualityOption> {
    vec![
        QualityOption {
            id: "1080p60".into(),
            name: "1080p60 (källa)".into(),
        },
        QualityOption {
            id: "720p60".into(),
            name: "720p60".into(),
        },
        QualityOption {
            id: "480p".into(),
            name: "480p".into(),
        },
        QualityOption {
            id: "360p".into(),
            name: "360p".into(),
        },
        QualityOption {
            id: "audio_only".into(),
            name: "Endast ljud".into(),
        },
    ]
}

fn sync_chrome_rects(ui: &MainWindow, hwnd: isize) {
    let scale = ui.window().scale_factor().max(0.5);
    let to_px = |logical: f32| (logical * scale).round() as i32;

    let strip_h = to_px(ui.get_tab_strip_height());
    let tabs_l = to_px(ui.get_tabs_area_left());
    let tabs_r = to_px(ui.get_tabs_area_right());
    let win_l = to_px(ui.get_window_buttons_left());
    let win_r = to_px(ui.get_window_buttons_right());
    let max_l = to_px(ui.get_max_button_left());
    let max_r = to_px(ui.get_max_button_right());

    let interactive = [(tabs_l, 0, tabs_r, strip_h), (win_l, 0, win_r, strip_h)];
    chrome::set_interactive_rects(hwnd, strip_h, &interactive);
    chrome::set_max_button_rect(hwnd, Some((max_l, 0, max_r, strip_h)));
}

struct PreviewAssets {
    emotes: EmoteSet,
    channel_avatar: Image,
    user_avatar: Image,
    streams: Vec<StreamCardInfo>,
    categories: Vec<CategoryInfo>,
    followed: Vec<SidebarChannel>,
    recommended: Vec<SidebarChannel>,
}

fn apply_login_panel(ui: &MainWindow, state: TwitchLoginState) {
    let login = ui.global::<TwitchLogin>();
    login.set_state(state);
    match state {
        TwitchLoginState::LoggedOut => {
            login.set_message("".into());
        }
        TwitchLoginState::Requesting => {
            login.set_message("Öppnar Twitch-inloggningen…".into());
        }
        TwitchLoginState::Waiting => {
            login.set_message("Slutför inloggningen i Twitch-fliken. Väntar på session…".into());
        }
        TwitchLoginState::Error => {
            login.set_message(
                "Koden hann löpa ut innan inloggningen bekräftades. Försök igen.".into(),
            );
        }
        TwitchLoginState::LoggedIn => {
            login.set_message("Dina följda kanaler, chatt och emotes är nu klara att användas.".into());
        }
    }
}

fn apply_shell(
    ui: &MainWindow,
    assets: &PreviewAssets,
    logged_in: bool,
    sidebar_collapsed: bool,
    empty_shell: bool,
) {
    let shell = ui.global::<TwitchShell>();
    shell.set_sidebar_collapsed(sidebar_collapsed);
    if empty_shell {
        shell.set_followed(ModelRc::default());
        shell.set_recommended(ModelRc::default());
    } else {
        shell.set_followed(ModelRc::new(VecModel::from(assets.followed.clone())));
        shell.set_recommended(ModelRc::new(VecModel::from(assets.recommended.clone())));
    }
    // The Following page's offline channels; the live fake data has one in its list too.
    let offline: Vec<SidebarChannel> = assets
        .followed
        .iter()
        .filter(|c| logged_in && !empty_shell && !c.live)
        .cloned()
        .collect();
    shell.set_followed_total(if empty_shell { 0 } else { 40 });
    let home = ui.global::<TwitchHome>();
    home.set_offline_more(!offline.is_empty());
    home.set_offline(ModelRc::new(VecModel::from(offline)));
    if logged_in {
        shell.set_user_name("SvenskTittare".into());
        shell.set_user_avatar(assets.user_avatar.clone());
        shell.set_has_user_avatar(true);
    } else {
        shell.set_user_name("".into());
        shell.set_user_avatar(Image::default());
        shell.set_has_user_avatar(false);
    }
}

fn populate_channel(
    ui: &MainWindow,
    cfg: &Config,
    assets: &PreviewAssets,
    chat_model: &Rc<VecModel<ChatLine>>,
) {
    let ch = ui.global::<TwitchChannel>();
    ch.set_status(cfg.status);
    ch.set_login("nordicarena".into());
    ch.set_name("NordicArena".into());
    ch.set_avatar(assets.channel_avatar.clone());
    ch.set_has_avatar(true);
    ch.set_partner(true);
    ch.set_followers("148,2 tn".into());
    ch.set_description(
        "Sveriges ledande sändning för Counter-Strike 2, e-sport och kvällsturneringar. Nya sändningar varje onsdag till söndag kl. 18:00 CET. Välkommen in i chatten!".into(),
    );
    ch.set_tags(tag_model(&["Svenska", "E-sport", "Counter-Strike", "DropsAktiverat"]));
    ch.set_following(cfg.logged_in);
    ch.set_following_known(cfg.logged_in);
    ch.set_show_control_bar(cfg.show_control_bar);
    ch.set_qualities(ModelRc::new(VecModel::from(build_qualities())));
    ch.set_quality_id("1080p60".into());
    ch.set_paused(false);
    ch.set_volume(0.75);
    ch.set_muted(true);
    ch.set_chat_visible(cfg.chat_visible);
    ch.set_theater(cfg.theater);
    ch.set_quality_menu_open(cfg.quality_open);
    ch.set_chat(chat_model.clone().into());
    ch.set_chat_modes(cfg.chat_modes.as_str().into());
    ch.set_chat_can_send(cfg.logged_in);
    ch.set_chat_sending(false);
    ch.set_chat_error("".into());
    ch.set_emotes(ModelRc::new(VecModel::from(
        assets.emotes.picker_items.clone(),
    )));
    ch.set_emote_picker_open(cfg.emote_picker_open);
    if cfg.reply_active {
        ch.set_reply_name("NordicGamer".into());
        ch.set_reply_text(
            "Vilken otrolig runda nyss! Det där skottet genom röken var helt sjukt".into(),
        );
        ch.set_chat_input("Helt sinnessjukt skott!".into());
    } else {
        ch.set_reply_name("".into());
        ch.set_reply_text("".into());
        ch.set_chat_input("".into());
    }

    match cfg.status {
        TwitchStatus::Live => {
            ch.set_title(
                "SM-final i Counter-Strike 2 — Karta 3 avgör allt! Svensk kommentering live från arenan".into(),
            );
            ch.set_game("Counter-Strike 2".into());
            ch.set_viewers("24 810".into());
            ch.set_uptime("4:23:18".into());
            ch.set_message("".into());
            ch.set_chat_status("Ansluten".into());
        }
        TwitchStatus::Offline => {
            ch.set_title("Senaste sändning: Fredagsfinaler och tittarmatcher".into());
            ch.set_game("Counter-Strike 2".into());
            ch.set_viewers("".into());
            ch.set_uptime("".into());
            ch.set_message("Nästa sändning börjar i kväll kl. 19:00. Chatten är öppen.".into());
            ch.set_chat_status("Ansluten (offline-chatt)".into());
        }
        TwitchStatus::Loading => {
            ch.set_title("".into());
            ch.set_game("".into());
            ch.set_viewers("".into());
            ch.set_uptime("".into());
            ch.set_message("Hämtar sändning för NordicArena…".into());
            ch.set_chat_status("Ansluter…".into());
        }
        TwitchStatus::Error => {
            ch.set_title("".into());
            ch.set_game("".into());
            ch.set_viewers("".into());
            ch.set_uptime("".into());
            ch.set_message(
                "Kunde inte hämta videoströmmen (nätverksfel). Kontrollera anslutningen eller öppna kanalen som webbsida.".into(),
            );
            ch.set_chat_status("Frånkopplad".into());
        }
    }
}

fn populate_home(
    ui: &MainWindow,
    view: TwitchView,
    state: HomeState,
    query: &str,
    assets: &PreviewAssets,
    logged_in: bool,
    empty_shell: bool,
) {
    let home = ui.global::<TwitchHome>();
    home.set_view(view);
    ui.global::<TwitchShell>().set_query(query.into());

    if !empty_shell && !assets.streams.is_empty() {
        home.set_featured(assets.streams[0].clone());
        home.set_has_featured(true);
        home.set_categories(ModelRc::new(VecModel::from(assets.categories.clone())));
        home.set_category(assets.categories[1].clone());
    } else {
        home.set_has_featured(false);
        home.set_categories(ModelRc::default());
    }

    match state {
        HomeState::Loaded => {
            home.set_loading(false);
            home.set_message("".into());
            match view {
                TwitchView::Following => {
                    if logged_in {
                        home.set_streams(ModelRc::new(VecModel::from(
                            assets.streams[..6].to_vec(),
                        )));
                    } else {
                        home.set_streams(ModelRc::default());
                    }
                }
                TwitchView::Search => {
                    let needle = query.trim().to_ascii_lowercase();
                    let filtered: Vec<StreamCardInfo> = assets
                        .streams
                        .iter()
                        .filter(|s| {
                            needle.is_empty()
                                || s.name.to_ascii_lowercase().contains(&needle)
                                || s.title.to_ascii_lowercase().contains(&needle)
                                || s.game.to_ascii_lowercase().contains(&needle)
                        })
                        .cloned()
                        .collect();
                    home.set_streams(ModelRc::new(VecModel::from(filtered)));
                }
                TwitchView::Home => {
                    home.set_streams(ModelRc::new(VecModel::from(
                        assets.streams[..4].to_vec(),
                    )));
                }
                _ => {
                    home.set_streams(ModelRc::new(VecModel::from(assets.streams.clone())));
                }
            }
        }
        HomeState::Loading => {
            home.set_loading(true);
            home.set_message("Hämtar direktsändningar…".into());
            home.set_has_featured(false);
            home.set_streams(ModelRc::default());
            home.set_categories(ModelRc::default());
        }
        HomeState::Empty => {
            home.set_loading(false);
            home.set_message("".into());
            home.set_has_featured(false);
            home.set_streams(ModelRc::default());
            home.set_categories(ModelRc::default());
        }
        HomeState::Error => {
            home.set_loading(false);
            home.set_message("Kunde inte nå Twitch-API:et (tidsgräns överskriden).".into());
            home.set_has_featured(false);
            home.set_streams(ModelRc::default());
            home.set_categories(ModelRc::default());
        }
    }
}

fn main() {
    let cfg = Config::parse();
    let init_pos = cfg.window_pos;
    let init_size = cfg.window_size;

    let selector = BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name(cfg.renderer.clone())
        .with_winit_window_attributes_hook(move |attrs| {
            attrs
                .with_position(PhysicalPosition::new(init_pos.0, init_pos.1))
                .with_inner_size(PhysicalSize::new(init_size.0, init_size.1))
                .with_active(false)
        });

    if let Err(err) = selector.select() {
        eprintln!(
            "Failed to initialize Slint backend ({}): {err}",
            cfg.renderer
        );
        return;
    }

    let ui = MainWindow::new().expect("Failed to create MainWindow");

    let streams = build_mock_streams();
    let (followed, recommended) = build_sidebar_channels();
    let assets = Rc::new(PreviewAssets {
        emotes: EmoteSet::new(),
        channel_avatar: make_avatar_image(0),
        user_avatar: make_avatar_image(7),
        streams,
        categories: build_mock_categories(),
        followed,
        recommended,
    });

    let seq_prefix = cfg.seq_prefix;
    let mut initial_lines = Vec::with_capacity(cfg.chat_initial);
    for i in 0..cfg.chat_initial {
        initial_lines.push(build_chat_line(i, &assets.emotes, seq_prefix));
    }
    let chat_model = Rc::new(VecModel::from(initial_lines));
    let next_seq = Rc::new(Cell::new(cfg.chat_initial));
    let chat_rev = Rc::new(Cell::new(1i32));

    let tabs = vec![
        TabInfo {
            id: 1,
            title: "NordicArena – Twitch".into(),
            favicon: assets.channel_avatar.clone(),
            has_favicon: true,
            loading: cfg.page == PreviewPage::Channel && cfg.status == TwitchStatus::Loading,
            audible: cfg.page == PreviewPage::Channel && cfg.status == TwitchStatus::Live,
            muted: false,
            native: true,
        },
        TabInfo {
            id: 2,
            title: "Twitch".into(),
            favicon: Image::default(),
            has_favicon: false,
            loading: cfg.page == PreviewPage::Home && cfg.home_state == HomeState::Loading,
            audible: false,
            muted: false,
            native: true,
        },
    ];
    ui.set_tabs(ModelRc::new(VecModel::from(tabs)));
    ui.set_secure(true);
    ui.set_can_go_back(true);
    ui.set_can_go_forward(false);
    ui.set_fullscreen(cfg.theater);

    match cfg.page {
        PreviewPage::Channel => {
            ui.set_active_tab_id(1);
            ui.set_page_kind(PageKind::TwitchChannel);
            ui.set_address_text("https://www.twitch.tv/nordicarena".into());
        }
        PreviewPage::Home => {
            ui.set_active_tab_id(2);
            ui.set_page_kind(PageKind::TwitchHome);
            ui.set_address_text("https://www.twitch.tv/".into());
        }
    }

    apply_shell(
        &ui,
        &assets,
        cfg.logged_in,
        cfg.sidebar_collapsed,
        cfg.empty_shell,
    );
    apply_login_panel(&ui, cfg.login_state);
    populate_channel(&ui, &cfg, &assets, &chat_model);
    populate_home(
        &ui,
        cfg.home_view,
        cfg.home_state,
        &cfg.home_query,
        &assets,
        cfg.logged_in,
        cfg.empty_shell,
    );
    ui.global::<TwitchChannel>().set_chat_revision(chat_rev.get());

    let init_mem = sample_own_metrics();
    ui.set_ram_text(format!("{:.0} MB", format_mb(init_mem.pws_bytes)).into());
    ui.set_ram_details(
        format!(
            "App: {:.1} MB | Commit: {:.1} MB | WebView2: 0 proc",
            format_mb(init_mem.pws_bytes),
            format_mb(init_mem.commit_bytes)
        )
        .into(),
    );

    // Wire TwitchShell callbacks
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_open_home(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                ui.set_active_tab_id(2);
                ui.set_page_kind(PageKind::TwitchHome);
                ui.set_address_text("https://www.twitch.tv/".into());
                populate_home(&ui, TwitchView::Home, HomeState::Loaded, "", &assets, logged, false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_open_following(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                ui.set_active_tab_id(2);
                ui.set_page_kind(PageKind::TwitchHome);
                ui.set_address_text("https://www.twitch.tv/directory/following".into());
                populate_home(
                    &ui,
                    TwitchView::Following,
                    HomeState::Loaded,
                    "",
                    &assets,
                    logged,
                    false,
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_open_browse(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                ui.set_active_tab_id(2);
                ui.set_page_kind(PageKind::TwitchHome);
                ui.set_address_text("https://www.twitch.tv/directory".into());
                populate_home(
                    &ui,
                    TwitchView::Categories,
                    HomeState::Loaded,
                    "",
                    &assets,
                    logged,
                    false,
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_open_all_channels(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                ui.set_active_tab_id(2);
                ui.set_page_kind(PageKind::TwitchHome);
                ui.set_address_text("https://www.twitch.tv/directory/all".into());
                populate_home(
                    &ui,
                    TwitchView::Channels,
                    HomeState::Loaded,
                    "",
                    &assets,
                    logged,
                    false,
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_open_category(move |slug| {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                ui.set_active_tab_id(2);
                ui.set_page_kind(PageKind::TwitchHome);
                ui.set_address_text(format!("https://www.twitch.tv/directory/category/{slug}").into());
                if let Some(cat) = assets.categories.iter().find(|c| c.slug == slug) {
                    ui.global::<TwitchHome>().set_category(cat.clone());
                }
                populate_home(
                    &ui,
                    TwitchView::Category,
                    HomeState::Loaded,
                    "",
                    &assets,
                    logged,
                    false,
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_search(move |q| {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                ui.set_active_tab_id(2);
                ui.set_page_kind(PageKind::TwitchHome);
                ui.set_address_text(format!("https://www.twitch.tv/search?term={q}").into());
                populate_home(
                    &ui,
                    TwitchView::Search,
                    HomeState::Loaded,
                    q.as_str(),
                    &assets,
                    logged,
                    false,
                );
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchShell>().on_open_channel(move |login| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_tab_id(1);
                ui.set_page_kind(PageKind::TwitchChannel);
                ui.set_address_text(format!("https://www.twitch.tv/{login}").into());
                ui.global::<TwitchChannel>().set_login(login.clone());
                ui.global::<TwitchChannel>().set_name(login);
                ui.global::<TwitchChannel>().set_status(TwitchStatus::Live);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchShell>().on_login(move || {
            if let Some(ui) = ui_weak.upgrade() {
                apply_login_panel(&ui, TwitchLoginState::Waiting);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchShell>().on_logout(move || {
            if let Some(ui) = ui_weak.upgrade() {
                apply_shell(&ui, &assets, false, false, false);
                ui.global::<TwitchChannel>().set_chat_can_send(false);
                ui.global::<TwitchChannel>().set_following(false);
                ui.global::<TwitchChannel>().set_following_known(false);
            }
        });
    }

    // Wire TwitchLogin callbacks
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchLogin>().on_cancel(move || {
            if let Some(ui) = ui_weak.upgrade() {
                apply_login_panel(&ui, TwitchLoginState::LoggedOut);
            }
        });
    }
    ui.global::<TwitchLogin>().on_open_verification(|| {
        println!("[cb] login open_verification");
    });

    // Wire TwitchChannel callbacks
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_select_quality(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<TwitchChannel>().set_quality_id(id);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_toggle_pause(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                ch.set_paused(!ch.get_paused());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_set_volume(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                ch.set_volume(v.clamp(0.0, 1.0));
                if v > 0.01 && ch.get_muted() {
                    ch.set_muted(false);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_toggle_mute(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                ch.set_muted(!ch.get_muted());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_toggle_fullscreen(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let next = !ui.get_fullscreen();
                ui.set_fullscreen(next);
                ui.global::<TwitchChannel>().set_theater(next);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_retry(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<TwitchChannel>().set_status(TwitchStatus::Live);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let chat_model = Rc::clone(&chat_model);
        let chat_rev = Rc::clone(&chat_rev);
        ui.global::<TwitchChannel>().on_send_chat(move |txt| {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                let reply_to = ch.get_reply_name();
                chat_model.push(ChatLine {
                    id: format!("self-{}", chat_model.row_count()).into(),
                    name: "SvenskTittare".into(),
                    name_color: Color::from_rgb_u8(191, 148, 255),
                    badges: ModelRc::default(),
                    tokens: ModelRc::new(VecModel::from(words_to_tokens(txt.as_str()))),
                    is_action: false,
                    is_system: false,
                    is_notice: false,
                    system_text: "".into(),
                    reply_to,
                    deleted: false,
                    login: "svensktittare".into(),
                    is_highlight: false,
                    is_announcement: false,
                    announcement_color: Color::default(),
                    announcement_color_end: Color::default(),
                    can_reply: true,
                    ..Default::default()
                });
                ch.set_chat_input("".into());
                ch.set_reply_name("".into());
                ch.set_reply_text("".into());
                let rev = chat_rev.get().wrapping_add(1);
                chat_rev.set(rev);
                ch.set_chat_revision(rev);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let chat_model = Rc::clone(&chat_model);
        ui.global::<TwitchChannel>().on_begin_reply(move |msg_id| {
            if let Some(ui) = ui_weak.upgrade() {
                for i in 0..chat_model.row_count() {
                    if let Some(row) = chat_model.row_data(i)
                        && row.id == msg_id
                    {
                        let ch = ui.global::<TwitchChannel>();
                        ch.set_reply_name(row.name);
                        ch.set_reply_text("Svarar på meddelandet i livechatten".into());
                        break;
                    }
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_cancel_reply(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                ch.set_reply_name("".into());
                ch.set_reply_text("".into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchChannel>().on_emote_search(move |q| {
            if let Some(ui) = ui_weak.upgrade() {
                let needle = q.trim().to_ascii_lowercase();
                let filtered: Vec<EmoteItem> = assets
                    .emotes
                    .picker_items
                    .iter()
                    .filter(|e| needle.is_empty() || e.name.to_ascii_lowercase().contains(&needle))
                    .cloned()
                    .collect();
                ui.global::<TwitchChannel>()
                    .set_emotes(ModelRc::new(VecModel::from(filtered)));
            }
        });
    }
    ui.global::<TwitchChannel>().on_emotes_visible(|first, last| {
        println!("[cb] emotes_visible({first}, {last})");
    });
    ui.global::<TwitchChannel>().on_open_as_web(|| {
        println!("[cb] open_as_web (channel)");
    });
    ui.global::<TwitchChannel>().on_open_game(|| {
        println!("[cb] open_game");
    });
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchChannel>().on_request_emote_preview(move |url| {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                let (img, w, h) = match url.as_str() {
                    "preview://kekw" => (assets.emotes.kekw_hi.clone(), 84.0, 84.0),
                    "preview://pog" => (assets.emotes.pog_hi.clone(), 84.0, 84.0),
                    "preview://wide" => (assets.emotes.wide_hi.clone(), 168.0, 84.0),
                    "preview://heart" => (assets.emotes.heart_hi.clone(), 84.0, 84.0),
                    _ => return,
                };
                ch.set_emote_preview_image(img);
                ch.set_emote_preview_width(w);
                ch.set_emote_preview_height(h);
                ch.set_emote_preview_url(url);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.global::<TwitchChannel>().on_layout_changed(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let ch = ui.global::<TwitchChannel>();
                println!(
                    "[layout] video_rect=({:.0},{:.0},{:.0}x{:.0})",
                    ch.get_video_x(),
                    ch.get_video_y(),
                    ch.get_video_width(),
                    ch.get_video_height()
                );
            }
        });
    }

    // Wire TwitchHome callbacks
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchHome>().on_refresh(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let logged = !ui.global::<TwitchShell>().get_user_name().is_empty();
                let view = ui.global::<TwitchHome>().get_view();
                populate_home(&ui, view, HomeState::Loaded, "", &assets, logged, false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let assets = Rc::clone(&assets);
        ui.global::<TwitchHome>().on_load_more(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let home = ui.global::<TwitchHome>();
                home.set_streams(ModelRc::new(VecModel::from(assets.streams.clone())));
            }
        });
    }

    // Tab switching & window controls
    {
        let ui_weak = ui.as_weak();
        ui.on_activate_tab(move |id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_tab_id(id);
                if id == 1 {
                    ui.set_page_kind(PageKind::TwitchChannel);
                    ui.set_address_text("https://www.twitch.tv/nordicarena".into());
                } else {
                    ui.set_page_kind(PageKind::TwitchHome);
                    ui.set_address_text("https://www.twitch.tv/".into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_window_close(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.hide();
            }
        });
    }

    let hwnd_cell: Rc<Cell<Option<isize>>> = Rc::new(Cell::new(None));

    {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.window().on_winit_window_event(move |_winit_win, event| {
            if matches!(
                event,
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
            ) && let Some(hwnd) = hwnd_cell.get()
                && let Some(ui) = ui_weak.upgrade()
            {
                ui.set_window_maximized(chrome::is_maximized(hwnd));
                sync_chrome_rects(&ui, hwnd);
            }
            EventResult::Propagate
        });
    }

    {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        let init_pos = cfg.window_pos;
        let init_size = cfg.window_size;
        slint::spawn_local(async move {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(winit_win) = ui.window().winit_window().await else {
                return;
            };
            let _ = winit_win.request_inner_size(PhysicalSize::new(init_size.0, init_size.1));
            winit_win.set_outer_position(PhysicalPosition::new(init_pos.0, init_pos.1));

            let hwnd = match winit_win.window_handle() {
                Ok(h) => match h.as_raw() {
                    RawWindowHandle::Win32(w) => w.hwnd.get(),
                    _ => return,
                },
                Err(_) => return,
            };
            drop(winit_win);

            hwnd_cell.set(Some(hwnd));
            if let Err(err) = chrome::install(hwnd) {
                eprintln!("chrome::install failed: {err}");
            }

            let ui_for_max = ui.as_weak();
            chrome::set_max_button_state_callback(hwnd, move |hovered, pressed| {
                let ui_weak = ui_for_max.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_max_button_hovered(hovered);
                        ui.set_max_button_pressed(pressed);
                    }
                });
            });

            ui.set_window_maximized(chrome::is_maximized(hwnd));
            sync_chrome_rects(&ui, hwnd);
        })
        .expect("spawn_local failed");
    }

    {
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.on_window_minimize(move || {
            if let Some(hwnd) = hwnd_cell.get() {
                chrome::minimize(hwnd);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        ui.on_window_toggle_maximize(move || {
            if let Some(hwnd) = hwnd_cell.get() {
                chrome::toggle_maximize(hwnd);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_window_maximized(chrome::is_maximized(hwnd));
                }
            }
        });
    }

    // Batch screenshot suite runner (--capture-suite <dir>): steps through every page & state cleanly.
    let suite_timer = Timer::default();
    if let Some(suite_dir) = cfg.capture_suite.clone() {
        let ui_weak = ui.as_weak();
        let hwnd_cell = Rc::clone(&hwnd_cell);
        let assets = Rc::clone(&assets);
        let step = Rc::new(Cell::new(0usize));
        let wait_shot = Rc::new(Cell::new(false));
        let pending_file: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

        suite_timer.start(TimerMode::Repeated, Duration::from_millis(320), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if wait_shot.get() {
                wait_shot.set(false);
                if let Some(fname) = pending_file.borrow_mut().take() {
                    let out = suite_dir.join(&fname);
                    let hwnd = hwnd_cell.get().unwrap_or(0);
                    match capture_window_png(&ui, hwnd, &out) {
                        Ok((w, h)) => println!("[suite] saved {} ({w}x{h})", out.display()),
                        Err(e) => eprintln!("[suite] FAILED {}: {e}", out.display()),
                    }
                }
                return;
            }

            let cur = step.get();
            step.set(cur + 1);
            let ch = ui.global::<TwitchChannel>();

            // Reset pointer away from cards before each state
            ui.window().dispatch_event(SlintWindowEvent::PointerExited);

            let fname: Option<&str> = match cur {
                0 => {
                    // Home wide (logged in)
                    ui.set_active_tab_id(2);
                    ui.set_page_kind(PageKind::TwitchHome);
                    ui.set_address_text("https://www.twitch.tv/".into());
                    apply_shell(&ui, &assets, true, false, false);
                    apply_login_panel(&ui, TwitchLoginState::LoggedOut);
                    populate_home(&ui, TwitchView::Home, HomeState::Loaded, "", &assets, true, false);
                    Some("01-home-wide.png")
                }
                1 => {
                    // Home logged out
                    apply_shell(&ui, &assets, false, false, false);
                    populate_home(&ui, TwitchView::Home, HomeState::Loaded, "", &assets, false, false);
                    Some("02-home-logged-out.png")
                }
                2 => {
                    // Browse: Categories
                    ui.set_address_text("https://www.twitch.tv/directory".into());
                    apply_shell(&ui, &assets, true, false, false);
                    populate_home(&ui, TwitchView::Categories, HomeState::Loaded, "", &assets, true, false);
                    Some("03-categories-wide.png")
                }
                3 => {
                    // Browse: All live channels + hover on first card to show purple hover lift
                    ui.set_address_text("https://www.twitch.tv/directory/all".into());
                    populate_home(&ui, TwitchView::Channels, HomeState::Loaded, "", &assets, true, false);
                    ui.window().dispatch_event(SlintWindowEvent::PointerMoved {
                        position: LogicalPosition::new(360.0, 340.0),
                    });
                    Some("04-channels-wide.png")
                }
                4 => {
                    // Category page (Counter-Strike 2)
                    ui.set_address_text("https://www.twitch.tv/directory/category/counter-strike".into());
                    populate_home(&ui, TwitchView::Category, HomeState::Loaded, "", &assets, true, false);
                    Some("05-category-wide.png")
                }
                5 => {
                    // Following (logged in)
                    ui.set_address_text("https://www.twitch.tv/directory/following".into());
                    apply_shell(&ui, &assets, true, false, false);
                    populate_home(&ui, TwitchView::Following, HomeState::Loaded, "", &assets, true, false);
                    Some("06-following-wide.png")
                }
                6 => {
                    // Following (logged out)
                    apply_shell(&ui, &assets, false, false, false);
                    populate_home(&ui, TwitchView::Following, HomeState::Loaded, "", &assets, false, false);
                    Some("07-following-logged-out.png")
                }
                7 => {
                    // Search
                    ui.set_address_text("https://www.twitch.tv/search?term=Counter-Strike".into());
                    apply_shell(&ui, &assets, true, false, false);
                    populate_home(
                        &ui,
                        TwitchView::Search,
                        HomeState::Loaded,
                        "Counter-Strike",
                        &assets,
                        true,
                        false,
                    );
                    Some("08-search-wide.png")
                }
                8 => {
                    // Channel live with chat (logged in)
                    ui.set_active_tab_id(1);
                    ui.set_page_kind(PageKind::TwitchChannel);
                    ui.set_address_text("https://www.twitch.tv/nordicarena".into());
                    ui.global::<TwitchShell>().set_query("".into());
                    apply_shell(&ui, &assets, true, false, false);
                    apply_login_panel(&ui, TwitchLoginState::LoggedOut);
                    ch.set_status(TwitchStatus::Live);
                    ch.set_chat_can_send(true);
                    ch.set_following(true);
                    ch.set_following_known(true);
                    ch.set_reply_name("".into());
                    ch.set_reply_text("".into());
                    ch.set_chat_input("".into());
                    ch.set_emote_picker_open(false);
                    ch.set_chat_visible(true);
                    Some("09-channel-live-wide.png")
                }
                9 => {
                    // Channel with reply banner + emote picker open
                    ch.set_reply_name("NordicGamer".into());
                    ch.set_reply_text(
                        "Vilken otrolig runda nyss! Det där skottet genom röken var helt sjukt".into(),
                    );
                    ch.set_chat_input("Helt otroligt spelat!".into());
                    ch.set_emote_picker_open(true);
                    Some("10-channel-reply-emote-wide.png")
                }
                10 => {
                    // Channel logged out
                    apply_shell(&ui, &assets, false, false, false);
                    ch.set_chat_can_send(false);
                    ch.set_following(false);
                    ch.set_following_known(false);
                    ch.set_reply_name("".into());
                    ch.set_reply_text("".into());
                    ch.set_chat_input("".into());
                    ch.set_emote_picker_open(false);
                    Some("11-channel-logged-out-wide.png")
                }
                11 => {
                    // Login panel: waiting
                    ui.set_active_tab_id(2);
                    ui.set_page_kind(PageKind::TwitchHome);
                    ui.set_address_text("https://www.twitch.tv/".into());
                    populate_home(&ui, TwitchView::Home, HomeState::Loaded, "", &assets, false, false);
                    apply_login_panel(&ui, TwitchLoginState::Waiting);
                    Some("14-login-waiting.png")
                }
                12 => {
                    apply_login_panel(&ui, TwitchLoginState::Requesting);
                    Some("15-login-requesting.png")
                }
                13 => {
                    apply_login_panel(&ui, TwitchLoginState::Waiting);
                    Some("16-login-waiting.png")
                }
                14 => {
                    apply_login_panel(&ui, TwitchLoginState::Error);
                    Some("17-login-error.png")
                }
                15 => {
                    apply_shell(&ui, &assets, true, false, false);
                    apply_login_panel(&ui, TwitchLoginState::LoggedIn);
                    Some("18-login-logged-in.png")
                }
                _ => {
                    let _ = ui.hide();
                    let _ = slint::quit_event_loop();
                    None
                }
            };

            if let Some(f) = fname {
                *pending_file.borrow_mut() = Some(f.to_string());
                wait_shot.set(true);
            }
        });
    }

    // Chat message generator timer (batched at 8 Hz)
    let chat_timer = Timer::default();
    let messages_added = Rc::new(Cell::new(0usize));
    if cfg.chat_rate > 0.0 {
        let ui_weak = ui.as_weak();
        let chat_model = Rc::clone(&chat_model);
        let assets = Rc::clone(&assets);
        let next_seq = Rc::clone(&next_seq);
        let chat_rev = Rc::clone(&chat_rev);
        let messages_added = Rc::clone(&messages_added);
        let cap = cfg.chat_cap.max(1);
        let rate = cfg.chat_rate;
        let accum = Cell::new(0.0f64);
        let tick_secs = 0.125f64;

        chat_timer.start(TimerMode::Repeated, Duration::from_millis(125), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let next_acc = accum.get() + rate * tick_secs;
            let count = next_acc.floor() as usize;
            accum.set(next_acc - count as f64);
            if count == 0 {
                return;
            }

            let ch = ui.global::<TwitchChannel>();
            let at_bottom = ch.get_chat_at_bottom();
            let effective_cap = if at_bottom { cap } else { (cap * 2).max(300) };

            for _ in 0..count {
                let seq = next_seq.get();
                next_seq.set(seq + 1);
                chat_model.push(build_chat_line(seq, &assets.emotes, seq_prefix));
                messages_added.set(messages_added.get() + 1);
            }

            while chat_model.row_count() > effective_cap {
                chat_model.remove(0);
            }

            let rev = chat_rev.get().wrapping_add(1);
            chat_rev.set(rev);
            ch.set_chat_revision(rev);
        });
    }

    // Optional hover injection before screenshot
    let hover_timer = Timer::default();
    if let Some((hx, hy)) = cfg.hover_pos {
        let ui_weak = ui.as_weak();
        hover_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64((cfg.screenshot_delay * 0.5).max(0.15)),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.window().dispatch_event(SlintWindowEvent::PointerMoved {
                        position: LogicalPosition::new(hx, hy),
                    });
                }
            },
        );
    }

    // Optional programmatic scroll-up on chat area
    let scroll_timer = Timer::default();
    if let Some(delay) = cfg.scroll_up_after {
        let ui_weak = ui.as_weak();
        let notches = cfg.scroll_notches;
        scroll_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64(delay),
            move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let scale = ui.window().scale_factor().max(0.5);
                let sz = ui.window().size();
                let logical_w = sz.width as f32 / scale;
                let logical_h = sz.height as f32 / scale;
                let (lx, ly) = if logical_w >= 800.0 {
                    (logical_w - 160.0, logical_h * 0.5)
                } else {
                    (logical_w * 0.5, logical_h - 140.0)
                };
                let before = ui.global::<TwitchChannel>().get_chat_at_bottom();
                dispatch_scroll_at_logical(&ui, lx, ly, notches);
                let after = ui.global::<TwitchChannel>().get_chat_at_bottom();
                println!(
                    "[scroll-test] dispatched wheel notches={notches} at logical=({lx:.0},{ly:.0}), chat_at_bottom: {before} -> {after}"
                );
            },
        );
    }

    // Optional programmatic click on paused chat jump-to-bottom pill
    let jump_timer = Timer::default();
    if let Some(delay) = cfg.click_jump_after {
        let ui_weak = ui.as_weak();
        jump_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64(delay),
            move || {
                let Some(ui) = ui_weak.upgrade() else {
                    return;
                };
                let scale = ui.window().scale_factor().max(0.5);
                let sz = ui.window().size();
                let logical_w = sz.width as f32 / scale;
                let logical_h = sz.height as f32 / scale;
                let (lx, ly) = if logical_w >= 800.0 {
                    let chat_w = if logical_w < 940.0 { 310.0 } else { 340.0 };
                    (logical_w - chat_w * 0.5, logical_h - 115.0)
                } else {
                    (logical_w * 0.5, logical_h - 115.0)
                };
                let before = ui.global::<TwitchChannel>().get_chat_at_bottom();
                dispatch_click_at_logical(&ui, lx, ly);
                let after = ui.global::<TwitchChannel>().get_chat_at_bottom();
                println!(
                    "[jump-test] dispatched click at logical=({lx:.0},{ly:.0}), chat_at_bottom: {before} -> {after}"
                );
            },
        );
    }

    // Warmup measurement marker
    let baseline: Rc<RefCell<Option<(Instant, ProcMetrics)>>> = Rc::new(RefCell::new(None));
    let warmup_timer = Timer::default();
    {
        let baseline = Rc::clone(&baseline);
        let ui_weak = ui.as_weak();
        let chat_model = Rc::clone(&chat_model);
        warmup_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64(cfg.warmup_secs.max(0.05)),
            move || {
                let m = sample_own_metrics();
                *baseline.borrow_mut() = Some((Instant::now(), m));
                let at_bottom = ui_weak
                    .upgrade()
                    .map(|u| u.global::<TwitchChannel>().get_chat_at_bottom())
                    .unwrap_or(false);
                println!(
                    "[warmup] pws={:.2} MB ({} KiB) | commit={:.2} MB | chat_rows={} | chat_at_bottom={}",
                    format_mb(m.pws_bytes),
                    m.pws_bytes / 1024,
                    format_mb(m.commit_bytes),
                    chat_model.row_count(),
                    at_bottom
                );
            },
        );
    }

    // Optional single screenshot timer
    let shot_timer = Timer::default();
    if let Some(shot_path) = cfg.screenshot.clone() {
        let hwnd_cell = Rc::clone(&hwnd_cell);
        let ui_weak = ui.as_weak();
        shot_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64(cfg.screenshot_delay),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let ch = ui.global::<TwitchChannel>();
                    println!(
                        "[shot-pre] chat_at_bottom={} video_rect=({:.0},{:.0},{:.0}x{:.0})",
                        ch.get_chat_at_bottom(),
                        ch.get_video_x(),
                        ch.get_video_y(),
                        ch.get_video_width(),
                        ch.get_video_height()
                    );
                    let hwnd = hwnd_cell.get().unwrap_or(0);
                    match capture_window_png(&ui, hwnd, &shot_path) {
                        Ok((w, h)) => {
                            println!("[screenshot] saved {} ({w}x{h})", shot_path.display());
                        }
                        Err(e) => eprintln!("[screenshot] FAILED: {e}"),
                    }
                }
            },
        );
    }

    // Optional auto-exit timer
    let exit_timer = Timer::default();
    if let Some(secs) = cfg.exit_after_secs {
        let ui_weak = ui.as_weak();
        exit_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs_f64(secs),
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    let _ = ui.hide();
                }
                let _ = slint::quit_event_loop();
            },
        );
    }

    let _ = ui.run();

    suite_timer.stop();
    chat_timer.stop();
    hover_timer.stop();
    scroll_timer.stop();
    jump_timer.stop();
    warmup_timer.stop();
    shot_timer.stop();
    exit_timer.stop();

    let end_m = sample_own_metrics();
    let ch = ui.global::<TwitchChannel>();
    if let Some((t0, m0)) = *baseline.borrow() {
        let wall_s = t0.elapsed().as_secs_f64().max(0.001);
        let cpu_s = end_m.cpu_100ns.saturating_sub(m0.cpu_100ns) as f64 / 10_000_000.0;
        let cpu_pct_1core = (cpu_s / wall_s) * 100.0;
        println!(
            "[summary] pws={:.2} MB ({} KiB) | commit={:.2} MB | wall={:.2}s | cpu={:.3}s ({:.2}% of 1 core) | msgs_added={} | chat_rows={} | chat_at_bottom={}",
            format_mb(end_m.pws_bytes),
            end_m.pws_bytes / 1024,
            format_mb(end_m.commit_bytes),
            wall_s,
            cpu_s,
            cpu_pct_1core,
            messages_added.get(),
            chat_model.row_count(),
            ch.get_chat_at_bottom(),
        );
    } else {
        println!(
            "[summary] pws={:.2} MB ({} KiB) | commit={:.2} MB | cpu_total={:.3}s | msgs_added={} | chat_rows={} | chat_at_bottom={}",
            format_mb(end_m.pws_bytes),
            end_m.pws_bytes / 1024,
            format_mb(end_m.commit_bytes),
            end_m.cpu_100ns as f64 / 10_000_000.0,
            messages_added.get(),
            chat_model.row_count(),
            ch.get_chat_at_bottom(),
        );
    }
}
