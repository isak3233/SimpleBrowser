use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, GetMonitorInfoW, HDC, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetWindowLongPtrW, GetWindowRect, HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, IsIconic, IsZoomed, NCCALCSIZE_PARAMS, SM_CXFRAME, SM_CXPADDEDBORDER,
    SM_CYFRAME, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_ACTIVATE,
    WM_CAPTURECHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_MOUSEMOVE, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
    WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WS_CAPTION, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};

const SUBCLASS_ID: usize = 0x5342_4348; // "SBCH"
/// Window backdrop `#1e1f22` in Win32 BGR COLORREF format to eliminate white flash during resize.
const BG_COLORREF: COLORREF = COLORREF(0x0022_1F1E);

/// Set while a window is asked to draw itself for a test screenshot: erasing then would wipe
/// what is on the screen, and only what changes afterwards would be painted again.
static PRINTING: AtomicBool = AtomicBool::new(false);

#[allow(dead_code)] // not used by the UI examples
pub fn set_printing(printing: bool) {
    PRINTING.store(printing, Ordering::Relaxed);
}

type MaxButtonCallback = Arc<dyn Fn(bool, bool) + Send + Sync + 'static>;

#[derive(Default)]
struct ChromeState {
    strip_height: i32,
    interactive_rects: Vec<(i32, i32, i32, i32)>,
    max_button_rect: Option<(i32, i32, i32, i32)>,
    max_button_hovered: bool,
    max_button_pressed: bool,
    max_button_callback: Option<MaxButtonCallback>,
    borderless_fullscreen: bool,
}

fn registry() -> &'static Mutex<HashMap<isize, Arc<Mutex<ChromeState>>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<isize, Arc<Mutex<ChromeState>>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn state_for(hwnd: isize) -> Option<Arc<Mutex<ChromeState>>> {
    registry()
        .lock()
        .ok()
        .and_then(|map| map.get(&hwnd).cloned())
}

/// Extends the client area into the title bar, keeps native resize borders, shadow, Snap and maximize.
/// The empty part of the tab strip drags the window.
pub fn install(hwnd: isize) -> Result<(), String> {
    if hwnd == 0 {
        return Err("chrome::install called with null HWND".to_string());
    }
    let win = HWND(hwnd as *mut c_void);

    // Ensure standard frame styles needed for native resize, shadow, Snap, and rounded corners.
    unsafe {
        let style = GetWindowLongPtrW(win, GWL_STYLE);
        let required =
            (WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU).0 as isize;
        if (style & required) != required {
            let _ = SetWindowLongPtrW(win, GWL_STYLE, style | required);
        }

        // Enable Windows 11 dark title bar / frame border.
        let dark_mode: i32 = 1;
        let _ = DwmSetWindowAttribute(
            win,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_mode).cast(),
            size_of::<i32>() as u32,
        );

        // Request native Windows 11 rounded corners.
        let corner_pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            win,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner_pref).cast(),
            size_of::<i32>() as u32,
        );

        // Extend 1 px at top so DWM keeps the native drop shadow with custom WM_NCCALCSIZE.
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(win, &margins);
    }

    let mut installed = false;
    if let Ok(mut map) = registry().lock()
        && let std::collections::hash_map::Entry::Vacant(entry) = map.entry(hwnd)
    {
        entry.insert(Arc::new(Mutex::new(ChromeState::default())));
        installed = true;
    }

    // Capture the desired client size BEFORE removing the top caption via WM_NCCALCSIZE,
    // so removing the caption does not expand the client height (e.g. 950x1000 -> 950x1031).
    let mut pre_client = RECT::default();
    let preserve_client = !is_maximized(hwnd)
        && !is_minimized(hwnd)
        && unsafe { GetClientRect(win, &mut pre_client) }.is_ok()
        && pre_client.right > pre_client.left
        && pre_client.bottom > pre_client.top;

    if installed {
        let ok = unsafe { SetWindowSubclass(win, Some(subclass_proc), SUBCLASS_ID, 0) };
        if !ok.as_bool() {
            if let Ok(mut map) = registry().lock() {
                map.remove(&hwnd);
            }
            return Err("SetWindowSubclass failed".to_string());
        }
    }

    // Recompute non-client frame immediately without activating or stealing focus,
    // adjusting the outer window size so the client area stays at its requested dimensions.
    unsafe {
        if preserve_client {
            let (frame_x, frame_y) = frame_metrics(win);
            let outer_w = (pre_client.right - pre_client.left) + 2 * frame_x;
            let outer_h = (pre_client.bottom - pre_client.top) + frame_y;
            let _ = SetWindowPos(
                win,
                None,
                0,
                0,
                outer_w,
                outer_h,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        } else {
            let _ = SetWindowPos(
                win,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    Ok(())
}

pub fn minimize(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_MINIMIZE);
    }
}

pub fn toggle_maximize(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let win = HWND(hwnd as *mut c_void);
    let cmd = if is_maximized(hwnd) {
        SW_RESTORE
    } else {
        SW_MAXIMIZE
    };
    unsafe {
        let _ = ShowWindow(win, cmd);
    }
}

pub fn is_maximized(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { IsZoomed(HWND(hwnd as *mut c_void)).as_bool() }
}

#[allow(dead_code)]
pub fn is_minimized(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    unsafe { IsIconic(HWND(hwnd as *mut c_void)).as_bool() }
}

/// Client-area rectangles (physical px) in the strip that must receive clicks (tabs, buttons).
/// Each tuple is `(left, top, right, bottom)`.
pub fn set_interactive_rects(hwnd: isize, strip_height: i32, rects: &[(i32, i32, i32, i32)]) {
    if let Some(state) = state_for(hwnd)
        && let Ok(mut guard) = state.lock()
    {
        guard.strip_height = strip_height.max(0);
        guard.interactive_rects.clear();
        guard.interactive_rects.extend_from_slice(rects);
    }
}

/// Optional client-area rectangle (physical px) for the maximize/restore button.
/// When set, `WM_NCHITTEST` returns `HTMAXBUTTON` so Windows 11 displays the native Snap Layouts flyout,
/// and the subclass handles hover/click for that button.
pub fn set_max_button_rect(hwnd: isize, rect: Option<(i32, i32, i32, i32)>) {
    if let Some(state) = state_for(hwnd)
        && let Ok(mut guard) = state.lock()
    {
        guard.max_button_rect = rect;
    }
}

fn apply_dwm_frame_chrome(win: HWND, enabled: bool) {
    let corner_pref = if enabled {
        DWMWCP_ROUND
    } else {
        DWMWCP_DONOTROUND
    };
    let margins = MARGINS {
        cxLeftWidth: 0,
        cxRightWidth: 0,
        cyTopHeight: i32::from(enabled),
        cyBottomHeight: 0,
    };
    unsafe {
        let _ = DwmSetWindowAttribute(
            win,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner_pref).cast(),
            size_of::<i32>() as u32,
        );
        let _ = DwmExtendFrameIntoClientArea(win, &margins);
    }
}

/// Registers a callback invoked with `(hovered, pressed)` whenever non-client mouse events
/// change the visual state of the maximize button while `HTMAXBUTTON` is active.
pub fn set_max_button_state_callback(
    hwnd: isize,
    cb: impl Fn(bool, bool) + Send + Sync + 'static,
) {
    if let Some(state) = state_for(hwnd)
        && let Ok(mut guard) = state.lock()
    {
        guard.max_button_callback = Some(Arc::new(cb));
    }
}

/// Height of the top resize edge over a tab or button of a window not at the top of the screen.
const TOP_EDGE_OVER_BUTTONS: i32 = 2;

/// What `WM_NCHITTEST` decides on, for a point the default handling calls client area.
/// Everything is in physical px of the client area.
struct HitInput<'a> {
    pt: (i32, i32),
    client_width: i32,
    frame: (i32, i32),
    maximized: bool,
    /// The top edge is at the top of the monitor's work area (maximized or snapped).
    at_work_top: bool,
    strip_height: i32,
    interactive: &'a [(i32, i32, i32, i32)],
    max_button: Option<(i32, i32, i32, i32)>,
}

fn hit_test(input: &HitInput) -> u32 {
    let (x, y) = input.pt;
    let (frame_x, frame_y) = input.frame;
    let max_button = input.max_button.is_some_and(|r| point_in_rect(input.pt, r));
    let in_strip = y >= 0 && y < input.strip_height;
    let interactive =
        max_button || (in_strip && input.interactive.iter().any(|&r| point_in_rect(input.pt, r)));

    // Top resize edge and corners. Tabs and buttons take nearly all of it, and all of it where
    // the pointer stops at the edge of the screen.
    let top_resize = match (input.maximized, interactive) {
        (true, _) => 0,
        (false, false) => frame_y.clamp(4, 10),
        (false, true) if input.at_work_top => 0,
        (false, true) => TOP_EDGE_OVER_BUTTONS,
    };
    if y >= 0 && y < top_resize {
        return if x < frame_x {
            HTTOPLEFT
        } else if x >= input.client_width - frame_x {
            HTTOPRIGHT
        } else {
            HTTOP
        };
    }

    if max_button {
        HTMAXBUTTON
    } else if in_strip && !interactive {
        HTCAPTION
    } else {
        HTCLIENT
    }
}

fn point_in_rect((x, y): (i32, i32), r: (i32, i32, i32, i32)) -> bool {
    x >= r.0 && x < r.2 && y >= r.1 && y < r.3
}

fn at_work_area_top(hwnd: HWND) -> bool {
    let mut window = RECT::default();
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries with valid out pointers.
    unsafe {
        GetWindowRect(hwnd, &mut window).is_ok()
            && GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
            && window.top <= monitor.rcWork.top
    }
}

fn get_x_lparam(lparam: LPARAM) -> i32 {
    (lparam.0 & 0xFFFF) as i16 as i32
}

fn get_y_lparam(lparam: LPARAM) -> i32 {
    ((lparam.0 >> 16) & 0xFFFF) as i16 as i32
}

#[allow(dead_code)] // not used by the UI examples
pub fn frame_metrics_of(hwnd: isize) -> (i32, i32) {
    frame_metrics(HWND(hwnd as *mut c_void))
}

fn frame_metrics(hwnd: HWND) -> (i32, i32) {
    frame_metrics_for_dpi(unsafe { GetDpiForWindow(hwnd) }.max(96))
}

/// Width of the sides and height of the bottom of the resize frame.
pub fn frame_metrics_for_dpi(dpi: u32) -> (i32, i32) {
    let padded = unsafe { GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi) };
    let frame_x = unsafe { GetSystemMetricsForDpi(SM_CXFRAME, dpi) } + padded;
    let frame_y = unsafe { GetSystemMetricsForDpi(SM_CYFRAME, dpi) } + padded;
    (frame_x.max(1), frame_y.max(1))
}

fn update_max_button_state(hwnd: isize, hovered: bool, pressed: bool) {
    let callback = if let Some(state) = state_for(hwnd) {
        if let Ok(mut guard) = state.lock() {
            if guard.max_button_hovered == hovered && guard.max_button_pressed == pressed {
                return;
            }
            guard.max_button_hovered = hovered;
            guard.max_button_pressed = pressed;
            guard.max_button_callback.clone()
        } else {
            None
        }
    } else {
        None
    };

    if let Some(cb) = callback {
        cb(hovered, pressed);
    }
}

fn track_nonclient_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_NONCLIENT | TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

static END_SESSION: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Called when Windows ends the session (log-off, shutdown), which closes no window first.
#[allow(dead_code)] // not used by the UI examples
pub fn set_end_session_callback(callback: fn()) {
    let _ = END_SESSION.set(callback);
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid_subclass: usize,
    _dw_ref_data: usize,
) -> LRESULT {
    let hwnd_raw = hwnd.0 as isize;

    match msg {
        WM_ENDSESSION if wparam.0 != 0 => {
            if let Some(callback) = END_SESSION.get() {
                callback();
            }
        }

        WM_NCCALCSIZE if wparam.0 != 0 => {
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
            let has_thickframe = (style & (WS_THICKFRAME.0 as isize)) != 0;
            let is_borderless = !has_thickframe;
            let dwm_changed = state_for(hwnd_raw)
                .and_then(|s| {
                    s.lock().ok().map(|mut g| {
                        let changed = g.borderless_fullscreen != is_borderless;
                        g.borderless_fullscreen = is_borderless;
                        changed
                    })
                })
                .unwrap_or(false);
            if dwm_changed {
                apply_dwm_frame_chrome(hwnd, has_thickframe);
            }

            if !has_thickframe {
                // Fullscreen / borderless window: client area must match the full window rect.
                return LRESULT(0);
            }

            let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
            let (frame_x, frame_y) = frame_metrics(hwnd);
            let maximized = unsafe { IsZoomed(hwnd).as_bool() };

            // Keep left, right, and bottom native resize borders; remove only the top caption.
            // When maximized, inset all four edges so content stays strictly inside the monitor work area.
            params.rgrc[0].left += frame_x;
            params.rgrc[0].right -= frame_x;
            params.rgrc[0].bottom -= frame_y;
            if maximized {
                params.rgrc[0].top += frame_y;
            }
            return LRESULT(0);
        }

        WM_NCHITTEST => {
            let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) };
            let has_thickframe = (style & (WS_THICKFRAME.0 as isize)) != 0;
            if !has_thickframe {
                // No drag, resize, or caption hit-testing in fullscreen.
                return LRESULT(HTCLIENT as isize);
            }

            // Let Windows handle native left/right/bottom resize edges first.
            let default_hit = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if default_hit.0 != HTCLIENT as isize {
                return default_hit;
            }

            let mut pt = POINT {
                x: get_x_lparam(lparam),
                y: get_y_lparam(lparam),
            };
            if !unsafe { ScreenToClient(hwnd, &mut pt).as_bool() } {
                return LRESULT(HTCLIENT as isize);
            }

            let mut client = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut client) };
            let (frame_x, frame_y) = frame_metrics(hwnd);
            let maximized = unsafe { IsZoomed(hwnd).as_bool() };
            let mut input = HitInput {
                pt: (pt.x, pt.y),
                client_width: client.right,
                frame: (frame_x, frame_y),
                maximized,
                at_work_top: maximized || at_work_area_top(hwnd),
                strip_height: 0,
                interactive: &[],
                max_button: None,
            };

            let state = state_for(hwnd_raw);
            let guard = state.as_ref().and_then(|state| state.lock().ok());
            if let Some(guard) = &guard {
                input.strip_height = guard.strip_height;
                input.interactive = &guard.interactive_rects;
                input.max_button = guard.max_button_rect;
            }

            return LRESULT(hit_test(&input) as isize);
        }

        WM_NCMOUSEMOVE => {
            if wparam.0 == HTMAXBUTTON as usize {
                track_nonclient_leave(hwnd);
                let pressed = state_for(hwnd_raw)
                    .and_then(|s| s.lock().ok().map(|g| g.max_button_pressed))
                    .unwrap_or(false);
                update_max_button_state(hwnd_raw, true, pressed);
            } else {
                update_max_button_state(hwnd_raw, false, false);
            }
        }

        WM_NCMOUSELEAVE | WM_MOUSEMOVE | WM_CAPTURECHANGED => {
            update_max_button_state(hwnd_raw, false, false);
        }

        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == 0 {
                update_max_button_state(hwnd_raw, false, false);
            }
        }

        WM_NCLBUTTONDOWN if wparam.0 == HTMAXBUTTON as usize => {
            // Suppress classic Win32 caption button painting and track press ourselves.
            update_max_button_state(hwnd_raw, true, true);
            return LRESULT(0);
        }

        WM_NCLBUTTONUP if wparam.0 == HTMAXBUTTON as usize => {
            let was_pressed = state_for(hwnd_raw)
                .and_then(|s| s.lock().ok().map(|g| g.max_button_pressed))
                .unwrap_or(false);
            update_max_button_state(hwnd_raw, false, false);
            if was_pressed {
                toggle_maximize(hwnd_raw);
            }
            return LRESULT(0);
        }

        WM_ERASEBKGND => {
            if PRINTING.load(Ordering::Relaxed) {
                return LRESULT(1);
            }
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rect = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
                let brush = unsafe { CreateSolidBrush(BG_COLORREF) };
                if !brush.is_invalid() {
                    let _ = unsafe { FillRect(hdc, &rect, brush) };
                    let _ = unsafe { DeleteObject(brush.into()) };
                    return LRESULT(1);
                }
            }
        }

        WM_NCDESTROY => {
            if let Ok(mut map) = registry().lock() {
                map.remove(&hwnd_raw);
            }
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) };
        }

        _ => {}
    }

    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1200 logical px wide strip as `app.rs` reports it: tabs and "+" from 8 to 500, the
    /// window buttons (46 px each) at the right.
    fn hit(dpi: i32, maximized: bool, at_work_top: bool, x: i32, y: i32) -> u32 {
        let px = |logical: i32| logical * dpi / 100;
        let interactive = [
            (px(8), 0, px(500), px(40)),
            (px(1062), 0, px(1200), px(40)),
        ];
        hit_test(&HitInput {
            pt: (x, y),
            client_width: px(1200),
            frame: (px(8), px(8)),
            maximized,
            at_work_top,
            strip_height: px(40),
            interactive: &interactive,
            max_button: Some((px(1108), 0, px(1154), px(40))),
        })
    }

    const DPIS: [i32; 3] = [100, 150, 200];

    #[test]
    fn maximized_and_snapped_tabs_and_buttons_reach_the_screen_edge() {
        for dpi in DPIS {
            let px = |logical: i32| logical * dpi / 100;
            for (maximized, at_top) in [(true, true), (false, true)] {
                let at = |x, y| hit(dpi, maximized, at_top, x, y);
                assert_eq!(at(px(100), 0), HTCLIENT, "tab, {dpi} %");
                assert_eq!(at(px(480), 0), HTCLIENT, "new tab button, {dpi} %");
                assert_eq!(at(px(1080), 0), HTCLIENT, "minimize, {dpi} %");
                assert_eq!(at(px(1130), 0), HTMAXBUTTON, "maximize, {dpi} %");
                assert_eq!(at(px(1200) - 1, 0), HTCLIENT, "close, {dpi} %");
            }
        }
    }

    #[test]
    fn restored_window_keeps_a_thin_edge_over_tabs_and_buttons() {
        for dpi in DPIS {
            let px = |logical: i32| logical * dpi / 100;
            let at = |x, y| hit(dpi, false, false, x, y);
            for y in [0, 1] {
                assert_eq!(at(px(100), y), HTTOP);
                assert_eq!(at(px(1130), y), HTTOP);
                assert_eq!(at(px(1200) - 1, y), HTTOPRIGHT);
            }
            assert_eq!(at(px(100), 2), HTCLIENT, "tab, {dpi} %");
            assert_eq!(at(px(1130), 2), HTMAXBUTTON, "maximize, {dpi} %");
            assert_eq!(at(px(1200) - 1, 2), HTCLIENT, "close, {dpi} %");
        }
    }

    #[test]
    fn empty_strip_drags_and_resizes_as_before() {
        for dpi in DPIS {
            let px = |logical: i32| logical * dpi / 100;
            let edge = px(8).clamp(4, 10);
            for at_top in [false, true] {
                let at = |x, y| hit(dpi, false, at_top, x, y);
                assert_eq!(at(px(700), edge - 1), HTTOP);
                assert_eq!(at(px(700), edge), HTCAPTION);
                assert_eq!(at(px(700), px(40) - 1), HTCAPTION);
                assert_eq!(at(0, 0), HTTOPLEFT);
                assert_eq!(at(0, edge - 1), HTTOPLEFT);
                assert_eq!(at(0, edge), HTCAPTION);
            }
            assert_eq!(hit(dpi, true, true, px(700), 0), HTCAPTION);
            assert_eq!(hit(dpi, true, true, 0, 0), HTCAPTION);
            assert_eq!(hit(dpi, false, false, px(700), px(40)), HTCLIENT);
        }
    }

    #[test]
    fn without_a_strip_only_the_top_edge_is_special() {
        let input = HitInput {
            pt: (100, 20),
            client_width: 800,
            frame: (8, 8),
            maximized: false,
            at_work_top: false,
            strip_height: 0,
            interactive: &[],
            max_button: None,
        };
        assert_eq!(hit_test(&input), HTCLIENT);
        assert_eq!(hit_test(&HitInput { pt: (100, 3), ..input }), HTTOP);
    }
}
