//! Borderless non-activating owned hover card for Twitch sidebar channels.
//!
//! Because mpv renders inside a native child HWND that covers Slint's drawing area,
//! the sidebar hover card must be its own top-level owned Win32 window so it appears
//! above the live video. Created lazily on first hover after a ~300 ms delay, destroyed
//! after a few idle seconds hidden, never steals focus, click-through, and follows the
//! owner window.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::rc::{Rc, Weak};
use std::time::Duration;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::dpi::{PhysicalPosition, PhysicalSize};
use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
use slint::winit_030::winit::window::WindowAttributes;
use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateSolidBrush, DeleteObject, FillRect, GetMonitorInfoW, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GWL_STYLE, GWLP_HWNDPARENT, GetClientRect, GetWindowLongPtrW, GetWindowRect,
    HTTRANSPARENT, HWND_TOP, IsIconic, IsWindow, MA_NOACTIVATE, SW_HIDE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, WA_INACTIVE, WM_ACTIVATE, WM_DPICHANGED, WM_ERASEBKGND,
    WM_MOUSEACTIVATE, WM_MOVE, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST, WM_SIZE,
    WM_WINDOWPOSCHANGED, WS_CAPTION, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
    WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

use crate::HoverCardWindow;

pub const HOVER_WINDOW_TITLE: &str = "SimpleBrowserTwitchHover";

const SHOW_DELAY: Duration = Duration::from_millis(300);
const IDLE_DESTROY_DELAY: Duration = Duration::from_secs(5);
const REMEASURE_DELAY: Duration = Duration::from_millis(30);
const CARD_WIDTH_LOGICAL: f32 = 208.0;
const CARD_MIN_HEIGHT_LOGICAL: f32 = 38.0;
const CARD_MAX_HEIGHT_LOGICAL: f32 = 160.0;
const CARD_GAP_X_LOGICAL: f32 = 6.0;
const MONITOR_EDGE_MARGIN_LOGICAL: f32 = 4.0;

const HOVER_SUBCLASS_ID: usize = 0x5342_5443; // "SBTC"
const OWNER_SUBCLASS_ID: usize = 0x5342_5448; // "SBTH"

/// `#18181b` in Win32 BGR COLORREF format.
const BG_SURFACE_COLORREF: COLORREF = COLORREF(0x001B_1818);
/// `#2f2f35` in Win32 BGR COLORREF format for Win11 DWM border.
const DWM_BORDER_COLORREF: u32 = 0x0035_2F2F;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverCardData {
    pub name: String,
    pub game: String,
    pub title: String,
    pub viewers: String,
    pub live: bool,
    pub collapsed: bool,
}

impl HoverCardData {
    /// Expanded rows with no live stream title have nothing to show in the hover card.
    pub fn has_content(&self) -> bool {
        if self.collapsed {
            !self.name.is_empty()
        } else {
            self.live && !self.title.trim().is_empty()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoverAnchor {
    pub sidebar_right: f32,
    pub row_y: f32,
    pub row_height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoverRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy)]
struct PendingCreate {
    rect: HoverRect,
    owner_hwnd: isize,
}

thread_local! {
    static PENDING_CREATE: Cell<Option<PendingCreate>> = const { Cell::new(None) };
    static OWNER_HOVERS: RefCell<HashMap<isize, Weak<RefCell<HoverInner>>>> =
        RefCell::new(HashMap::new());
}

struct PendingGuard;

impl PendingGuard {
    fn enter(params: PendingCreate) -> Self {
        PENDING_CREATE.with(|c| c.set(Some(params)));
        Self
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let _ = PENDING_CREATE.try_with(|c| c.set(None));
    }
}

/// Returns `true` when winit is creating the sidebar hover card window.
pub fn is_hover_window(attrs: &WindowAttributes) -> bool {
    attrs.title == HOVER_WINDOW_TITLE || PENDING_CREATE.with(|c| c.get().is_some())
}

/// Applies borderless, non-activating, owned tool-window attributes during creation.
pub fn apply_hover_window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    let params = PENDING_CREATE.with(|c| c.get());
    let mut attrs = attrs
        .with_decorations(false)
        .with_resizable(false)
        .with_active(false)
        .with_skip_taskbar(true);
    if let Some(params) = params {
        attrs = attrs
            .with_position(PhysicalPosition::new(params.rect.x, params.rect.y))
            .with_inner_size(PhysicalSize::new(
                params.rect.width.max(1) as u32,
                params.rect.height.max(1) as u32,
            ));
        if params.owner_hwnd != 0 {
            attrs = attrs.with_owner_window(params.owner_hwnd);
        }
    }
    attrs
}

/// Pure positioning calculation for placing the hover card to the right of a sidebar row.
pub fn compute_hover_rect(
    owner_client_origin: (i32, i32),
    dpi: u32,
    anchor: HoverAnchor,
    logical_height: f32,
    work_area: (i32, i32, i32, i32),
) -> HoverRect {
    let scale = (dpi.max(96) as f32) / 96.0;
    let to_px = |v: f32| (v * scale).round() as i32;

    let (work_left, work_top, work_right, work_bottom) = work_area;
    let edge = to_px(MONITOR_EDGE_MARGIN_LOGICAL).max(0);
    let avail_w = (work_right - work_left - 2 * edge).max(80);
    let avail_h = (work_bottom - work_top - 2 * edge).max(32);

    let width = to_px(CARD_WIDTH_LOGICAL).clamp(80, avail_w);
    let height = to_px(logical_height.clamp(CARD_MIN_HEIGHT_LOGICAL, CARD_MAX_HEIGHT_LOGICAL))
        .clamp(32, avail_h);

    let pref_x = owner_client_origin.0 + to_px(anchor.sidebar_right + CARD_GAP_X_LOGICAL);
    let pref_y = owner_client_origin.1 + to_px(anchor.row_y);

    let max_x = (work_right - edge - width).max(work_left + edge);
    let max_y = (work_bottom - edge - height).max(work_top + edge);

    HoverRect {
        x: pref_x.clamp(work_left + edge, max_x),
        y: pref_y.clamp(work_top + edge, max_y),
        width,
        height,
    }
}

struct HoverInner {
    owner_hwnd: isize,
    owner_subclassed: bool,
    window: Option<HoverCardWindow>,
    hover_hwnd: Option<isize>,
    visible: bool,
    closing: bool,
    pending_key: Option<(i32, i32)>,
    pending_anchor: Option<HoverAnchor>,
    pending_data: Option<HoverCardData>,
    active_anchor: Option<HoverAnchor>,
    logical_height: f32,
    last_rect: Option<HoverRect>,
    show_timer: Timer,
    idle_timer: Timer,
}

impl HoverInner {
    fn new() -> Self {
        Self {
            owner_hwnd: 0,
            owner_subclassed: false,
            window: None,
            hover_hwnd: None,
            visible: false,
            closing: false,
            pending_key: None,
            pending_anchor: None,
            pending_data: None,
            active_anchor: None,
            logical_height: 58.0,
            last_rect: None,
            show_timer: Timer::default(),
            idle_timer: Timer::default(),
        }
    }
}

/// Manages a lazily-created, auto-destroyed sidebar hover card window.
#[derive(Clone)]
pub struct HoverCardController {
    inner: Rc<RefCell<HoverInner>>,
}

impl Default for HoverCardController {
    fn default() -> Self {
        Self::new()
    }
}

impl HoverCardController {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(HoverInner::new())),
        }
    }

    pub fn set_owner_hwnd(&self, owner_hwnd: isize) {
        if owner_hwnd == 0 {
            return;
        }
        let prev = {
            let mut inner = self.inner.borrow_mut();
            if inner.owner_hwnd == owner_hwnd && inner.owner_subclassed {
                return;
            }
            let p = inner.owner_hwnd;
            inner.owner_hwnd = owner_hwnd;
            p
        };

        if prev != 0 && prev != owner_hwnd {
            uninstall_owner_subclass(prev);
        }

        OWNER_HOVERS.with(|map| {
            map.borrow_mut()
                .insert(owner_hwnd, Rc::downgrade(&self.inner));
        });

        let ok = unsafe {
            SetWindowSubclass(
                HWND(owner_hwnd as *mut c_void),
                Some(owner_subclass_proc),
                OWNER_SUBCLASS_ID,
                0,
            )
            .as_bool()
        };
        self.inner.borrow_mut().owner_subclassed = ok;

        if let Some(hover_hwnd) = self.inner.borrow().hover_hwnd {
            unsafe {
                let _ = SetWindowLongPtrW(
                    HWND(hover_hwnd as *mut c_void),
                    GWLP_HWNDPARENT,
                    owner_hwnd,
                );
            }
        }
    }

    /// Schedules showing the hover card for `(section, index)` after ~300 ms, or updates
    /// immediately if the card is already visible.
    pub fn hover(&self, key: (i32, i32), anchor: HoverAnchor, data: HoverCardData) {
        if !data.has_content() {
            self.hide();
            return;
        }
        let already_visible = {
            let mut inner = self.inner.borrow_mut();
            if inner.closing || inner.owner_hwnd == 0 {
                return;
            }
            inner.idle_timer.stop();
            inner.pending_key = Some(key);
            inner.pending_anchor = Some(anchor);
            inner.pending_data = Some(data);
            inner.visible
        };

        if already_visible {
            self.show_pending();
            return;
        }

        let weak = Rc::downgrade(&self.inner);
        self.inner
            .borrow()
            .show_timer
            .start(TimerMode::SingleShot, SHOW_DELAY, move || {
                if let Some(inner_rc) = weak.upgrade() {
                    HoverCardController { inner: inner_rc }.show_pending();
                }
            });
    }

    /// Clears hover only if `key` is still the active/pending row (avoids race when moving
    /// directly from row A to row B).
    pub fn unhover(&self, key: (i32, i32)) {
        let matches = self.inner.borrow().pending_key == Some(key);
        if matches {
            self.hide();
        }
    }

    /// Hides the hover card immediately and schedules idle destruction after a few seconds.
    pub fn hide(&self) {
        let (hover_hwnd, closing, has_window) = {
            let mut inner = self.inner.borrow_mut();
            inner.show_timer.stop();
            inner.pending_key = None;
            inner.pending_anchor = None;
            inner.pending_data = None;
            inner.visible = false;
            (inner.hover_hwnd, inner.closing, inner.window.is_some())
        };

        if let Some(hwnd) = hover_hwnd {
            unsafe {
                let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_HIDE);
            }
        }

        if !closing && has_window {
            let weak = Rc::downgrade(&self.inner);
            self.inner
                .borrow()
                .idle_timer
                .start(TimerMode::SingleShot, IDLE_DESTROY_DELAY, move || {
                    if let Some(inner_rc) = weak.upgrade() {
                        destroy_hover_inner(&inner_rc);
                    }
                });
        }
    }

    pub fn is_visible(&self) -> bool {
        self.inner.borrow().visible
    }

    pub fn is_window_alive(&self) -> bool {
        self.inner.borrow().window.is_some()
    }

    pub fn close_for_exit(&self) {
        self.inner.borrow_mut().closing = true;
        self.hide();
        self.inner.borrow().idle_timer.stop();
        destroy_hover_inner(&self.inner);
    }

    pub fn reposition(&self) {
        let (visible, closing, owner_hwnd, anchor, logical_height) = {
            let inner = self.inner.borrow();
            (
                inner.visible,
                inner.closing,
                inner.owner_hwnd,
                inner.active_anchor,
                inner.logical_height,
            )
        };
        if !visible || closing || owner_hwnd == 0 {
            return;
        }
        if unsafe { IsIconic(HWND(owner_hwnd as *mut c_void)).as_bool() } {
            self.hide();
            return;
        }
        let Some(anchor) = anchor else {
            return;
        };
        let Some(rect) = self.compute_current_rect(anchor, logical_height) else {
            return;
        };

        let hover_hwnd = {
            let mut inner = self.inner.borrow_mut();
            if !inner.visible {
                return;
            }
            inner.last_rect = Some(rect);
            if let Some(win) = inner.window.as_ref() {
                win.window().set_size(slint::PhysicalSize::new(
                    rect.width.max(1) as u32,
                    rect.height.max(1) as u32,
                ));
            }
            inner.hover_hwnd
        };

        if let Some(hwnd) = hover_hwnd {
            unsafe {
                let _ = SetWindowPos(
                    HWND(hwnd as *mut c_void),
                    Some(HWND_TOP),
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    SWP_NOACTIVATE,
                );
            }
        }
    }

    fn show_pending(&self) {
        let (anchor, data) = {
            let inner = self.inner.borrow();
            if inner.closing {
                return;
            }
            match (inner.pending_anchor, inner.pending_data.clone()) {
                (Some(a), Some(d)) if d.has_content() => (a, d),
                _ => return,
            }
        };

        let initial_h = estimate_logical_height(&data);
        let Some(initial_rect) = self.compute_current_rect(anchor, initial_h) else {
            return;
        };

        self.ensure_window(initial_rect);

        let measured_h = {
            let mut inner = self.inner.borrow_mut();
            inner.idle_timer.stop();
            inner.active_anchor = Some(anchor);
            if let Some(win) = inner.window.as_ref() {
                win.set_collapsed(data.collapsed);
                win.set_channel_name(SharedString::from(data.name.as_str()));
                win.set_channel_game(SharedString::from(data.game.as_str()));
                win.set_stream_title(SharedString::from(data.title.as_str()));
                win.set_viewers_text(SharedString::from(data.viewers.as_str()));
                win.set_live(data.live);
                let h = win.get_card_height();
                if h.is_finite() && h >= CARD_MIN_HEIGHT_LOGICAL {
                    h.clamp(CARD_MIN_HEIGHT_LOGICAL, CARD_MAX_HEIGHT_LOGICAL)
                } else {
                    initial_h
                }
            } else {
                return;
            }
        };

        let Some(rect) = self.compute_current_rect(anchor, measured_h) else {
            return;
        };

        let hover_hwnd = {
            let mut inner = self.inner.borrow_mut();
            inner.logical_height = measured_h;
            inner.last_rect = Some(rect);
            inner.visible = true;
            if let Some(win) = inner.window.as_ref() {
                win.window().set_size(slint::PhysicalSize::new(
                    rect.width.max(1) as u32,
                    rect.height.max(1) as u32,
                ));
            }
            inner.hover_hwnd
        };

        if let Some(hwnd) = hover_hwnd {
            unsafe {
                let _ = SetWindowPos(
                    HWND(hwnd as *mut c_void),
                    Some(HWND_TOP),
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }

        // The text is laid out with the first frame; only then is its real height known.
        let weak = Rc::downgrade(&self.inner);
        Timer::single_shot(REMEASURE_DELAY, move || {
            if let Some(inner) = weak.upgrade() {
                HoverCardController { inner }.remeasure();
            }
        });
    }

    fn remeasure(&self) {
        {
            let mut inner = self.inner.borrow_mut();
            let Some(h) = inner.window.as_ref().map(|win| win.get_card_height()) else {
                return;
            };
            let h = h.clamp(CARD_MIN_HEIGHT_LOGICAL, CARD_MAX_HEIGHT_LOGICAL);
            if !inner.visible || !h.is_finite() || (h - inner.logical_height).abs() < 0.5 {
                return;
            }
            inner.logical_height = h;
        }
        self.reposition();
    }

    fn compute_current_rect(&self, anchor: HoverAnchor, logical_height: f32) -> Option<HoverRect> {
        let owner_hwnd = self.inner.borrow().owner_hwnd;
        if owner_hwnd == 0 {
            return None;
        }
        let owner = HWND(owner_hwnd as *mut c_void);
        if unsafe { !IsWindow(Some(owner)).as_bool() || IsIconic(owner).as_bool() } {
            return None;
        }

        let mut origin = POINT { x: 0, y: 0 };
        if !unsafe { ClientToScreen(owner, &mut origin).as_bool() } {
            return None;
        }

        let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
        let work_area = monitor_work_area(owner, origin, dpi, anchor);
        Some(compute_hover_rect(
            (origin.x, origin.y),
            dpi,
            anchor,
            logical_height,
            work_area,
        ))
    }

    fn ensure_window(&self, initial_rect: HoverRect) {
        if self.inner.borrow().closing || self.inner.borrow().window.is_some() {
            return;
        }

        let owner_hwnd = self.inner.borrow().owner_hwnd;
        let _guard = PendingGuard::enter(PendingCreate {
            rect: initial_rect,
            owner_hwnd,
        });

        let win = match HoverCardWindow::new() {
            Ok(w) => w,
            Err(err) => {
                eprintln!("HoverCardWindow::new failed: {err}");
                return;
            }
        };
        if let Err(err) = win.show() {
            eprintln!("HoverCardWindow::show failed: {err}");
            return;
        }

        let sync_hwnd = win.window().with_winit_window(extract_hwnd).flatten();
        let win_weak = win.as_weak();

        {
            let mut inner = self.inner.borrow_mut();
            inner.window = Some(win);
            inner.hover_hwnd = sync_hwnd;
        }
        drop(_guard);

        if let Some(hover_hwnd) = sync_hwnd {
            apply_hover_win32_style(hover_hwnd, owner_hwnd, initial_rect, false);
        } else {
            let weak = Rc::downgrade(&self.inner);
            let _ = slint::spawn_local(async move {
                let Some(win) = win_weak.upgrade() else {
                    return;
                };
                let Ok(winit_win) = win.window().winit_window().await else {
                    return;
                };
                let Some(hover_hwnd) = extract_hwnd(&winit_win) else {
                    return;
                };
                drop(winit_win);
                let Some(inner_rc) = weak.upgrade() else {
                    return;
                };
                if inner_rc.borrow().closing {
                    let _ = win.hide();
                    destroy_hover_inner(&inner_rc);
                    return;
                }
                let (owner, rect, visible) = {
                    let mut inner = inner_rc.borrow_mut();
                    inner.hover_hwnd = Some(hover_hwnd);
                    (
                        inner.owner_hwnd,
                        inner.last_rect.unwrap_or(initial_rect),
                        inner.visible,
                    )
                };
                apply_hover_win32_style(hover_hwnd, owner, rect, visible);
                if !visible {
                    unsafe {
                        let _ = ShowWindow(HWND(hover_hwnd as *mut c_void), SW_HIDE);
                    }
                }
            });
        }
    }
}

impl Drop for HoverInner {
    fn drop(&mut self) {
        self.show_timer.stop();
        self.idle_timer.stop();
        if self.owner_hwnd != 0 {
            uninstall_owner_subclass(self.owner_hwnd);
        }
        if let Some(win) = self.window.take() {
            let _ = win.hide();
        }
    }
}

/// Title length in Latin letter widths; Chinese, Japanese, Korean and emoji take two.
fn title_columns(title: &str) -> usize {
    title
        .chars()
        .map(|c| if c as u32 >= 0x1100 { 2 } else { 1 })
        .sum()
}

fn estimate_logical_height(data: &HoverCardData) -> f32 {
    if data.collapsed {
        if data.live { 96.0 } else { 58.0 }
    } else if title_columns(&data.title) > 26 {
        58.0
    } else {
        40.0
    }
}

fn destroy_hover_inner(inner_rc: &Rc<RefCell<HoverInner>>) {
    let win_to_drop = {
        let mut inner = inner_rc.borrow_mut();
        if inner.visible {
            return;
        }
        inner.hover_hwnd = None;
        inner.last_rect = None;
        inner.window.take()
    };
    if let Some(win) = win_to_drop {
        PENDING_CREATE.with(|c| c.set(None));
        let _ = win.hide();
        drop(win);
    }
}

fn extract_hwnd(w: &slint::winit_030::winit::window::Window) -> Option<isize> {
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

fn monitor_work_area(
    owner: HWND,
    origin: POINT,
    dpi: u32,
    anchor: HoverAnchor,
) -> (i32, i32, i32, i32) {
    let scale = (dpi.max(96) as f32) / 96.0;
    let pt = POINT {
        x: origin.x + (anchor.sidebar_right * scale).round() as i32,
        y: origin.y + (anchor.row_y * scale).round() as i32,
    };
    let monitor = unsafe {
        let m = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if m.is_invalid() {
            MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST)
        } else {
            m
        }
    };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut mi).as_bool() } {
        let r = mi.rcWork;
        (r.left, r.top, r.right, r.bottom)
    } else {
        (0, 0, 1920, 1040)
    }
}

fn apply_hover_win32_style(hover_hwnd: isize, owner_hwnd: isize, rect: HoverRect, show_now: bool) {
    let win = HWND(hover_hwnd as *mut c_void);
    unsafe {
        if owner_hwnd != 0 {
            let _ = SetWindowLongPtrW(win, GWLP_HWNDPARENT, owner_hwnd);
        }

        let style = GetWindowLongPtrW(win, GWL_STYLE);
        let remove = (WS_CAPTION | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU).0 as isize;
        let add = (WS_POPUP | WS_THICKFRAME | WS_CLIPSIBLINGS | WS_CLIPCHILDREN).0 as isize;
        let _ = SetWindowLongPtrW(win, GWL_STYLE, (style & !remove) | add);

        let ex_style = GetWindowLongPtrW(win, GWL_EXSTYLE);
        let new_ex = (ex_style & !(WS_EX_APPWINDOW.0 as isize))
            | ((WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT).0 as isize);
        let _ = SetWindowLongPtrW(win, GWL_EXSTYLE, new_ex);

        let dark_mode: i32 = 1;
        let _ = DwmSetWindowAttribute(
            win,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark_mode).cast(),
            size_of::<i32>() as u32,
        );
        let corner_pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            win,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner_pref).cast(),
            size_of::<i32>() as u32,
        );
        let border_color = DWM_BORDER_COLORREF;
        let _ = DwmSetWindowAttribute(
            win,
            DWMWA_BORDER_COLOR,
            (&raw const border_color).cast(),
            size_of::<u32>() as u32,
        );
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(win, &margins);

        let _ = SetWindowSubclass(win, Some(hover_subclass_proc), HOVER_SUBCLASS_ID, 0);

        let mut flags = SWP_NOACTIVATE | SWP_FRAMECHANGED;
        if show_now {
            flags |= SWP_SHOWWINDOW;
        }
        let _ = SetWindowPos(
            win,
            Some(HWND_TOP),
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            flags,
        );
        if !show_now {
            let _ = ShowWindow(win, SW_HIDE);
        }
    }
}

fn uninstall_owner_subclass(owner_hwnd: isize) {
    // Can run while the thread's data is torn down at exit, when the map may already be gone.
    let _ = OWNER_HOVERS.try_with(|map| {
        if let Ok(mut map) = map.try_borrow_mut() {
            map.remove(&owner_hwnd);
        }
    });
    if owner_hwnd != 0 {
        let win = HWND(owner_hwnd as *mut c_void);
        if unsafe { IsWindow(Some(win)).as_bool() } {
            unsafe {
                let _ = RemoveWindowSubclass(win, Some(owner_subclass_proc), OWNER_SUBCLASS_ID);
            }
        }
    }
}

unsafe extern "system" fn hover_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_NCCALCSIZE => LRESULT(0),
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
                unsafe {
                    let brush = CreateSolidBrush(BG_SURFACE_COLORREF);
                    let _ = FillRect(hdc, &rc, brush);
                    let _ = DeleteObject(brush.into());
                }
            }
            LRESULT(1)
        }
        WM_NCDESTROY => {
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(hover_subclass_proc), HOVER_SUBCLASS_ID);
                DefSubclassProc(hwnd, msg, wparam, lparam)
            }
        }
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn owner_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    let ctrl = OWNER_HOVERS
        .try_with(|map| {
            map.try_borrow()
                .ok()?
                .get(&(hwnd.0 as isize))
                .and_then(Weak::upgrade)
        })
        .ok()
        .flatten();

    match msg {
        WM_MOVE | WM_WINDOWPOSCHANGED | WM_DPICHANGED => {
            if let Some(inner) = ctrl {
                HoverCardController { inner }.reposition();
            }
        }
        WM_SIZE => {
            if let Some(inner) = ctrl {
                HoverCardController { inner }.hide();
            }
        }
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xFFFF) as u32;
            let creating = PENDING_CREATE
                .try_with(|c| c.get().is_some())
                .unwrap_or(false);
            if state == WA_INACTIVE && !creating && let Some(inner) = ctrl {
                HoverCardController { inner }.hide();
            }
        }
        WM_NCDESTROY => {
            let _ = OWNER_HOVERS.try_with(|map| {
                if let Ok(mut map) = map.try_borrow_mut() {
                    map.remove(&(hwnd.0 as isize));
                }
            });
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(owner_subclass_proc), OWNER_SUBCLASS_ID);
            }
        }
        _ => {}
    }

    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Helper kept for diagnostics/tests when inspecting actual Win32 rect.
#[allow(dead_code)]
pub fn actual_hover_rect(ctrl: &HoverCardController) -> Option<HoverRect> {
    let hwnd = ctrl.inner.borrow().hover_hwnd?;
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(HWND(hwnd as *mut c_void), &mut rc) }.is_ok() {
        Some(HoverRect {
            x: rc.left,
            y: rc.top,
            width: rc.right - rc.left,
            height: rc.bottom - rc.top,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_hover_card_to_right_of_sidebar_across_dpis_and_monitors() {
        let anchor = HoverAnchor {
            sidebar_right: 240.0,
            row_y: 180.0,
            row_height: 45.0,
        };
        // 100% DPI on secondary monitor (x 2560..4480).
        let r100 = compute_hover_rect((2660, 239), 96, anchor, 60.0, (2560, 139, 4480, 1219));
        assert_eq!(
            r100,
            HoverRect {
                x: 2660 + 246,
                y: 239 + 180,
                width: 208,
                height: 60,
            }
        );

        // 125% DPI.
        let r125 = compute_hover_rect((0, 0), 120, anchor, 60.0, (0, 0, 1920, 1040));
        assert_eq!(
            r125,
            HoverRect {
                x: 308,
                y: 225,
                width: 260,
                height: 75,
            }
        );

        // 150% DPI.
        let r150 = compute_hover_rect((0, 0), 144, anchor, 60.0, (0, 0, 1920, 1040));
        assert_eq!(
            r150,
            HoverRect {
                x: 369,
                y: 270,
                width: 312,
                height: 90,
            }
        );

        // Clamped to bottom edge of monitor work area.
        let low = HoverAnchor {
            sidebar_right: 50.0,
            row_y: 1000.0,
            row_height: 45.0,
        };
        let clamped = compute_hover_rect((0, 0), 96, low, 90.0, (0, 0, 1920, 1040));
        assert_eq!(clamped.y, 1040 - 4 - 90);
    }

    #[test]
    fn hover_content_rules_for_expanded_and_collapsed_sidebar() {
        let live_no_title = HoverCardData {
            name: "xQc".into(),
            game: "Bara chatta".into(),
            title: "   ".into(),
            viewers: "36,7 tn".into(),
            live: true,
            collapsed: false,
        };
        assert!(!live_no_title.has_content());

        let collapsed_offline = HoverCardData {
            name: "xQc".into(),
            game: String::new(),
            title: String::new(),
            viewers: String::new(),
            live: false,
            collapsed: true,
        };
        assert!(collapsed_offline.has_content());
    }

    #[test]
    fn wide_characters_make_a_two_line_card() {
        assert_eq!(title_columns("Minecraft"), 9);
        assert!(title_columns("ほぼ二年ぐらい前の知識で止まってるタルコフ") > 26);
    }
}
