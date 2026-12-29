//! Borderless owned top-level popup window for address bar suggestions and the browser menu.
//!
//! Because WebView2 and mpv render inside native child HWNDs that cover Slint's content area,
//! popups must be their own top-level owned Win32 window (Slint software renderer).
//! This module guarantees:
//! - Zero activation / focus stealing (`WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` + `WM_MOUSEACTIVATE => MA_NOACTIVATE`).
//! - Drawn above WebView2/mpv child windows via Win32 ownership (`GWLP_HWNDPARENT`).
//! - Native Windows 11 DWM rounded corners, subtle border, and drop shadow.
//! - Automatic follow/hide on owner move, resize, minimize, DPI change, and deactivation.
//! - High-DPI and monitor work-area edge clamping.
//! - Lazy creation on first use and automatic destruction after ~10 s hidden to keep idle RAM minimal.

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
use slint::{ComponentHandle, Model, Timer, TimerMode, VecModel};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateSolidBrush, DeleteObject, FillRect, GetMonitorInfoW, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GWL_EXSTYLE, GWL_STYLE, GWLP_HWNDPARENT, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, GetWindowRect, HC_ACTION, HHOOK, HTCLIENT, HWND_TOP, IsChild, IsIconic,
    IsWindow, MA_NOACTIVATE, MOUSEHOOKSTRUCT, PostMessageW, SIZE_MINIMIZED, SW_HIDE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx,
    WA_INACTIVE, WH_MOUSE, WM_ACTIVATE, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOVE, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
    WM_NCLBUTTONDOWN, WM_NCMBUTTONDOWN, WM_NCRBUTTONDOWN, WM_NCXBUTTONDOWN, WM_NCXBUTTONUP,
    WM_PARENTNOTIFY, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SIZE, WM_WINDOWPOSCHANGED, WM_XBUTTONDOWN,
    WM_XBUTTONUP, WS_CAPTION, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

use crate::{
    ContextAction, ContextEntry, MenuState, PopupMode, PopupWindow, SuggestionItem, SuggestionKind,
};

pub const MAX_SUGGESTIONS: usize = 7;
pub const DEFAULT_IDLE_DESTROY_SECS: u64 = 10;

const SUGGESTION_ROW_HEIGHT_LOGICAL: f32 = 44.0;
const SUGGESTION_ROW_SPACING_LOGICAL: f32 = 2.0;
const POPUP_PADDING_LOGICAL: f32 = 6.0;
const SUGGESTIONS_MIN_WIDTH_LOGICAL: f32 = 280.0;
const SUGGESTIONS_MAX_WIDTH_LOGICAL: f32 = 760.0;

const MENU_WIDTH_LOGICAL: f32 = 276.0;
/// 12px padding + 11*32px items + 34px zoom row + 3*9px dividers = 425px.
const MENU_HEIGHT_LOGICAL: f32 = 425.0;

const POPUP_GAP_LOGICAL: f32 = 4.0;
const MONITOR_EDGE_MARGIN_LOGICAL: f32 = 4.0;

const POPUP_SUBCLASS_ID: usize = 0x5342_5055; // "SBPU"
const OWNER_SUBCLASS_ID: usize = 0x5342_504F; // "SBPO"

/// `Theme.bg-surface` (`#2b2d31`) in Win32 BGR COLORREF format.
const BG_SURFACE_COLORREF: COLORREF = COLORREF(0x0031_2D2B);
/// `Theme.border-subtle` (`#363941`) in Win32 BGR COLORREF format for Win11 DWM border.
const DWM_BORDER_COLORREF: u32 = 0x0041_3936;

/// Horizontal alignment of the popup relative to its anchor rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupAlign {
    /// Align popup left edge to anchor left edge (e.g. suggestions under address bar).
    Left,
    /// Align popup right edge to anchor right edge (e.g. menu under hamburger button).
    Right,
}

/// Anchor rectangle in owner-window client logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopupAnchor {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub align: PopupAlign,
}

/// Menu actions emitted when the user clicks an item in the main browser menu popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    NewTab,
    NewWindow,
    History,
    Bookmarks,
    ToggleBookmarkBar,
    FindInPage,
    ZoomOut,
    ZoomReset,
    ZoomIn,
    Print,
    Downloads,
    Extensions,
    Settings,
    Restart,
    Exit,
}

fn entry(id: ContextAction, label: &str, enabled: bool, separator_before: bool) -> ContextEntry {
    ContextEntry {
        id,
        label: label.into(),
        enabled,
        separator_before,
        ..Default::default()
    }
}

/// `others` are the other open windows: id and the title of the tab shown there.
pub fn tab_menu_entries(
    muted: bool,
    index: usize,
    count: usize,
    others: &[(i32, String)],
) -> Vec<ContextEntry> {
    use ContextAction::*;
    let mut entries = vec![
        entry(Reload, "Ladda om", true, false),
        entry(Duplicate, "Duplicera flik", true, false),
        entry(
            Mute,
            if muted {
                "Slå på ljudet för fliken"
            } else {
                "Stäng av ljudet för fliken"
            },
            true,
            false,
        ),
        // Window-management actions belong above the close group.
        entry(MoveToNewWindow, "Flytta till nytt fönster", count > 1, false),
    ];
    entries.extend(others.iter().map(|(window, title)| ContextEntry {
        window: *window,
        ..entry(
            MoveToWindow,
            &format!("Flytta till fönster: {title}"),
            true,
            false,
        )
    }));
    entries.extend([
        entry(Close, "Stäng flik", true, true),
        entry(CloseOthers, "Stäng andra flikar", count > 1, false),
        entry(
            CloseRight,
            "Stäng flikar till höger",
            index + 1 < count,
            false,
        ),
    ]);
    entries
}

pub fn link_menu_entries(twitch: bool) -> Vec<ContextEntry> {
    use ContextAction::*;
    let mut entries = vec![
        entry(OpenBackground, "Öppna i ny flik", true, false),
        entry(
            OpenForeground,
            "Öppna i ny flik och byt till den",
            true,
            false,
        ),
    ];
    if twitch {
        entries.push(entry(OpenWeb, "Öppna som webbsida i ny flik", true, false));
    }
    entries.push(entry(CopyLink, "Kopiera länkadress", true, true));
    entries
}

fn next_enabled(entries: &[ContextEntry], selected: i32, forward: bool) -> Option<usize> {
    let count = entries.len() as i32;
    let start = if selected < 0 && !forward {
        0
    } else {
        selected
    };
    (1..=count)
        .map(|step| (start + if forward { step } else { -step }).rem_euclid(count) as usize)
        .find(|&i| entries[i].enabled)
}

/// Physical screen rectangle `(x, y, width, height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy)]
struct PendingCreateParams {
    rect: PhysicalRect,
    owner_hwnd: isize,
}

type SuggestionClickCb = Rc<dyn Fn(String)>;
type SuggestionDeleteCb = Rc<dyn Fn(String)>;
type ChildSideButtonCb = Rc<dyn Fn(bool)>;
/// The chosen row's action and window (0 unless it names one).
type ContextActionCb = Rc<dyn Fn(ContextAction, i32)>;
type MenuActionCb = Rc<dyn Fn(MenuAction)>;
type CreatedCb = Rc<dyn Fn(&PopupWindow)>;
type VisibilityCb = Rc<dyn Fn(bool)>;
type DestroyedCb = Rc<dyn Fn()>;
type ChildClickCb = Rc<dyn Fn()>;

thread_local! {
    static PENDING_CREATE: Cell<Option<PendingCreateParams>> = const { Cell::new(None) };
    static OWNER_CONTROLLERS: RefCell<HashMap<isize, Weak<RefCell<PopupInner>>>> =
        RefCell::new(HashMap::new());
    static POPUP_CONTROLLERS: RefCell<HashMap<isize, Weak<RefCell<PopupInner>>>> =
        RefCell::new(HashMap::new());
    static ACTIVE_MOUSE_HOOK_CTRL: RefCell<Option<Weak<RefCell<PopupInner>>>> =
        const { RefCell::new(None) };
}

/// RAII guard that guarantees `PENDING_CREATE` is cleared when popup creation finishes or unwinds.
struct PendingCreateGuard;

impl PendingCreateGuard {
    fn enter(params: PendingCreateParams) -> Self {
        PENDING_CREATE.with(|cell| cell.set(Some(params)));
        Self
    }
}

impl Drop for PendingCreateGuard {
    fn drop(&mut self) {
        let _ = PENDING_CREATE.try_with(|cell| cell.set(None));
    }
}

pub const POPUP_WINDOW_TITLE: &str = "SimpleBrowserPopup";

/// Returns `true` if `attrs` is for the Slint `PopupWindow` (or while `PopupController` has a
/// pending popup creation). Call this from `BackendSelector::with_winit_window_attributes_hook`
/// and delegate to [`apply_popup_window_attributes`] so the popup is created borderless,
/// non-activating, owned by the main window, skipped from the taskbar, and positioned on frame 0.
pub fn is_popup_window(attrs: &WindowAttributes) -> bool {
    attrs.title == POPUP_WINDOW_TITLE || PENDING_CREATE.with(|cell| cell.get().is_some())
}

/// Applies borderless, non-activating, owned popup attributes inside the Slint winit window hook.
pub fn apply_popup_window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    // Use `get()` (not `take()`) so `PENDING_CREATE` remains active until `PendingCreateGuard`
    // drops after `PopupWindow::new()` + `show()`, keeping deactivation suppression intact and
    // working regardless of whether Slint invokes this hook inside `new()` or `show()`.
    let params = PENDING_CREATE.with(|cell| cell.get());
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

/// Computes the exact logical popup dimensions `(width, height)` for the suggestions list.
pub fn suggestions_logical_size(anchor_width: f32, row_count: usize) -> (f32, f32) {
    let count = row_count.clamp(1, MAX_SUGGESTIONS);
    let w = anchor_width.clamp(SUGGESTIONS_MIN_WIDTH_LOGICAL, SUGGESTIONS_MAX_WIDTH_LOGICAL);
    let h = POPUP_PADDING_LOGICAL * 2.0
        + (count as f32) * SUGGESTION_ROW_HEIGHT_LOGICAL
        + ((count.saturating_sub(1)) as f32) * SUGGESTION_ROW_SPACING_LOGICAL;
    (w, h)
}

/// Computes the exact logical popup dimensions `(width, height)` for the browser menu.
pub fn menu_logical_size() -> (f32, f32) {
    (MENU_WIDTH_LOGICAL, MENU_HEIGHT_LOGICAL)
}

/// Pure positioning calculation (unit-testable across DPIs, negative/secondary monitors, and edges).
///
/// - `owner_client_origin`: physical screen coordinates `(x, y)` of the owner's client `(0, 0)`.
/// - `dpi`: owner window DPI (96 = 100%, 120 = 125%, 144 = 150%, 192 = 200%).
/// - `work_area`: monitor work area `(left, top, right, bottom)` in physical screen pixels.
pub fn compute_popup_rect(
    owner_client_origin: (i32, i32),
    dpi: u32,
    anchor: PopupAnchor,
    logical_size: (f32, f32),
    work_area: (i32, i32, i32, i32),
) -> PhysicalRect {
    let scale = (dpi.max(96) as f32) / 96.0;
    let to_px = |v: f32| (v * scale).round() as i32;

    let (work_left, work_top, work_right, work_bottom) = work_area;
    let edge = to_px(MONITOR_EDGE_MARGIN_LOGICAL).max(0);
    let avail_w = (work_right - work_left - 2 * edge).max(80);
    let avail_h = (work_bottom - work_top - 2 * edge).max(40);

    let width = to_px(logical_size.0).clamp(80, avail_w);
    let height = to_px(logical_size.1).clamp(40, avail_h);

    let ax = owner_client_origin.0 + to_px(anchor.x);
    let ay = owner_client_origin.1 + to_px(anchor.y);
    let aw = to_px(anchor.width);
    let ah = to_px(anchor.height);
    let gap = to_px(POPUP_GAP_LOGICAL);

    let preferred_x = match anchor.align {
        PopupAlign::Left => ax,
        PopupAlign::Right => ax + aw - width,
    };

    let below_y = ay + ah + gap;
    let above_y = ay - gap - height;
    let preferred_y = if below_y + height <= work_bottom - edge {
        below_y
    } else if above_y >= work_top + edge {
        above_y
    } else {
        below_y
    };

    let max_x = (work_right - edge - width).max(work_left + edge);
    let max_y = (work_bottom - edge - height).max(work_top + edge);
    let x = preferred_x.clamp(work_left + edge, max_x);
    let y = preferred_y.clamp(work_top + edge, max_y);

    PhysicalRect {
        x,
        y,
        width,
        height,
    }
}

/// Builds a Slint `SuggestionItem` with Unicode-safe case-insensitive bold highlighting for `query`.
#[allow(dead_code)] // Used by fas5_preview and unit tests.
pub fn make_suggestion_item(
    kind: SuggestionKind,
    url: &str,
    title: &str,
    query: &str,
    deletable: bool,
) -> SuggestionItem {
    make_suggestion_item_with_engine(kind, url, title, query, deletable, "Google")
}

/// Like [`make_suggestion_item`], labelling search rows with the chosen search engine name.
pub fn make_suggestion_item_with_engine(
    kind: SuggestionKind,
    url: &str,
    title: &str,
    query: &str,
    deletable: bool,
    search_engine_name: &str,
) -> SuggestionItem {
    let clean_title = if title.trim().is_empty() {
        display_url_for_suggestion(url)
    } else {
        truncate_chars(title.trim(), 120)
    };

    let display_url = if kind == SuggestionKind::Search {
        format!("Sök med {search_engine_name}")
    } else {
        truncate_chars(&display_url_for_suggestion(url), 140)
    };

    let (title_before, title_match, title_after) = split_first_match(&clean_title, query);
    let (url_before, url_match, url_after) = if kind == SuggestionKind::Search {
        (display_url, String::new(), String::new())
    } else {
        split_first_match(&display_url, query)
    };

    SuggestionItem {
        kind,
        url: url.into(),
        title_before: title_before.into(),
        title_match: title_match.into(),
        title_after: title_after.into(),
        url_before: url_before.into(),
        url_match: url_match.into(),
        url_after: url_after.into(),
        deletable,
    }
}

fn display_url_for_suggestion(url: &str) -> String {
    let trimmed = url.trim();
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    // Drop a bare trailing slash on root URLs like "example.com/" -> "example.com".
    if let Some(without_slash) = stripped.strip_suffix('/')
        && !without_slash.contains('/')
        && !without_slash.contains('?')
        && !without_slash.contains('#')
    {
        return without_slash.to_string();
    }
    stripped.to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Splits `text` into `(before, matched, after)` on the first case-insensitive Unicode match
/// of `query` (or its first whitespace-delimited token if the full query does not appear contiguously).
pub fn split_first_match(text: &str, query: &str) -> (String, String, String) {
    let q_trimmed = query.trim();
    if q_trimmed.is_empty() || text.is_empty() {
        return (text.to_string(), String::new(), String::new());
    }

    if let Some((start, end)) = find_case_insensitive_byte_span(text, q_trimmed) {
        return (
            text[..start].to_string(),
            text[start..end].to_string(),
            text[end..].to_string(),
        );
    }

    for token in q_trimmed.split_whitespace() {
        if token.chars().count() < 2 {
            continue;
        }
        if let Some((start, end)) = find_case_insensitive_byte_span(text, token) {
            return (
                text[..start].to_string(),
                text[start..end].to_string(),
                text[end..].to_string(),
            );
        }
    }

    (text.to_string(), String::new(), String::new())
}

fn find_case_insensitive_byte_span(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let needle_chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return None;
    }

    // Map each lowercased character back to its original (start_byte, end_byte) span in `haystack`.
    let mut mapped: Vec<(usize, usize, char)> = Vec::with_capacity(haystack.len());
    for (byte_idx, ch) in haystack.char_indices() {
        let end_idx = byte_idx + ch.len_utf8();
        for lower in ch.to_lowercase() {
            mapped.push((byte_idx, end_idx, lower));
        }
    }

    if needle_chars.len() > mapped.len() {
        return None;
    }

    let n = needle_chars.len();
    for i in 0..=(mapped.len() - n) {
        let mut matched = true;
        for j in 0..n {
            if mapped[i + j].2 != needle_chars[j] {
                matched = false;
                break;
            }
        }
        if matched {
            let start_byte = mapped[i].0;
            let end_byte = mapped[i + n - 1].1;
            return Some((start_byte, end_byte));
        }
    }
    None
}

struct PopupInner {
    owner_hwnd: isize,
    owner_subclassed: bool,
    window: Option<PopupWindow>,
    popup_hwnd: Option<isize>,
    suggestions_model: Option<Rc<VecModel<SuggestionItem>>>,
    visible: bool,
    closing: bool,
    mode: Option<PopupMode>,
    anchor: Option<PopupAnchor>,
    logical_size: (f32, f32),
    last_rect: Option<PhysicalRect>,
    context_action: Option<ContextActionCb>,
    context_point: Option<POINT>,
    menu_state: MenuState,
    idle_destroy_delay: Duration,
    idle_timer: Timer,
    light_theme: bool,
    /// Temporary thread-local `WH_MOUSE` hook handle, installed ONLY while `visible == true`.
    mouse_hook: Option<isize>,
    on_created: Option<CreatedCb>,
    on_suggestion_activate: Option<SuggestionClickCb>,
    on_suggestion_delete: Option<SuggestionDeleteCb>,
    on_menu_action: Option<MenuActionCb>,
    on_visibility_changed: Option<VisibilityCb>,
    on_destroyed: Option<DestroyedCb>,
    on_child_click: Option<ChildClickCb>,
    on_child_side_button: Option<ChildSideButtonCb>,
}

impl PopupInner {
    fn new(owner_hwnd: isize) -> Self {
        Self {
            owner_hwnd,
            owner_subclassed: false,
            window: None,
            popup_hwnd: None,
            suggestions_model: None,
            visible: false,
            closing: false,
            mode: None,
            anchor: None,
            logical_size: (MENU_WIDTH_LOGICAL, MENU_HEIGHT_LOGICAL),
            last_rect: None,
            context_action: None,
            context_point: None,
            menu_state: MenuState {
                update_ready: false,
                bookmark_bar_visible: false,
                is_web_tab: true,
                zoom_percent: 100,
            },
            idle_destroy_delay: Duration::from_secs(DEFAULT_IDLE_DESTROY_SECS),
            idle_timer: Timer::default(),
            light_theme: false,
            mouse_hook: None,
            on_created: None,
            on_suggestion_activate: None,
            on_suggestion_delete: None,
            on_menu_action: None,
            on_visibility_changed: None,
            on_destroyed: None,
            on_child_click: None,
            on_child_side_button: None,
        }
    }
}

/// Manages a lazily-created, auto-destroyed, non-activating owned Slint popup window.
#[derive(Clone)]
pub struct PopupController {
    inner: Rc<RefCell<PopupInner>>,
}

impl PopupController {
    /// Creates a controller with NO popup window allocated yet (zero startup RAM overhead).
    pub fn new(owner_hwnd: isize) -> Self {
        let ctrl = Self {
            inner: Rc::new(RefCell::new(PopupInner::new(0))),
        };
        if owner_hwnd != 0 {
            ctrl.set_owner_hwnd(owner_hwnd);
        }
        ctrl
    }

    /// Attaches the controller to the main browser window HWND and installs the owner observer
    /// subclass (follow on move/resize/DPI, hide on minimize/deactivation).
    pub fn set_owner_hwnd(&self, owner_hwnd: isize) {
        if owner_hwnd == 0 {
            return;
        }
        let prev_owner = {
            let mut inner = self.inner.borrow_mut();
            if inner.owner_hwnd == owner_hwnd && inner.owner_subclassed {
                return;
            }
            let prev = inner.owner_hwnd;
            inner.owner_hwnd = owner_hwnd;
            prev
        };

        if prev_owner != 0 && prev_owner != owner_hwnd {
            uninstall_owner_subclass(prev_owner);
        }

        OWNER_CONTROLLERS.with(|map| {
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

        // If popup already exists, re-associate its Win32 owner.
        if let Some(popup_hwnd) = self.inner.borrow().popup_hwnd {
            unsafe {
                let _ = SetWindowLongPtrW(
                    HWND(popup_hwnd as *mut c_void),
                    GWLP_HWNDPARENT,
                    owner_hwnd,
                );
            }
        }
    }

    /// Overrides the idle-destroy delay (default: 10 seconds). Useful for tests.
    #[allow(dead_code)] // Used by fas5_preview and tests; GLUE uses the 10 s default.
    pub fn set_idle_destroy_delay(&self, delay: Duration) {
        self.inner.borrow_mut().idle_destroy_delay = delay;
    }

    pub fn set_light_theme(&self, light: bool) {
        self.inner.borrow_mut().light_theme = light;
        if let Some(popup) = self.inner.borrow().window.as_ref() {
            popup.global::<crate::Theme>().set_light(light);
        }
    }

    pub fn on_created(&self, cb: impl Fn(&PopupWindow) + 'static) {
        self.inner.borrow_mut().on_created = Some(Rc::new(cb));
    }

    pub fn on_suggestion_activate(&self, cb: impl Fn(String) + 'static) {
        self.inner.borrow_mut().on_suggestion_activate = Some(Rc::new(cb));
    }

    pub fn on_suggestion_delete(&self, cb: impl Fn(String) + 'static) {
        self.inner.borrow_mut().on_suggestion_delete = Some(Rc::new(cb));
    }

    pub fn on_menu_action(&self, cb: impl Fn(MenuAction) + 'static) {
        self.inner.borrow_mut().on_menu_action = Some(Rc::new(cb));
    }

    #[allow(dead_code)] // Optional hook for GLUE / preview diagnostics.
    pub fn on_visibility_changed(&self, cb: impl Fn(bool) + 'static) {
        self.inner.borrow_mut().on_visibility_changed = Some(Rc::new(cb));
    }

    #[allow(dead_code)] // Optional hook for preview / RAM measurement after idle destroy.
    pub fn on_destroyed(&self, cb: impl Fn() + 'static) {
        self.inner.borrow_mut().on_destroyed = Some(Rc::new(cb));
    }

    #[allow(dead_code)] // Called when a native child HWND (WebView2 / mpv) is clicked.
    /// A side button pressed over a child window of the owner (`true` = forward).
    pub fn on_child_side_button(&self, cb: impl Fn(bool) + 'static) {
        self.inner.borrow_mut().on_child_side_button = Some(Rc::new(cb));
    }

    pub fn on_child_click(&self, cb: impl Fn() + 'static) {
        self.inner.borrow_mut().on_child_click = Some(Rc::new(cb));
    }

    #[allow(dead_code)] // Used by GLUE diagnostics / dump.
    pub fn suggestions_count(&self) -> usize {
        let inner = self.inner.borrow();
        if !inner.visible || inner.mode != Some(PopupMode::Suggestions) {
            return 0;
        }
        inner
            .suggestions_model
            .as_ref()
            .map(|m| m.row_count())
            .unwrap_or(0)
    }

    pub fn is_visible(&self) -> bool {
        self.inner.borrow().visible
    }

    pub fn is_window_alive(&self) -> bool {
        self.inner.borrow().window.is_some()
    }

    pub fn mode(&self) -> Option<PopupMode> {
        let inner = self.inner.borrow();
        if inner.visible { inner.mode } else { None }
    }

    #[allow(dead_code)] // Used by fas5_preview and Win32 tests.
    pub fn popup_hwnd(&self) -> Option<isize> {
        self.inner.borrow().popup_hwnd
    }

    #[allow(dead_code)] // Used by GLUE / preview diagnostics.
    pub fn last_rect(&self) -> Option<PhysicalRect> {
        self.inner.borrow().last_rect
    }

    #[allow(dead_code)] // Diagnostic / test helper: verifies no permanent hooks remain when hidden.
    pub fn has_active_mouse_hook(&self) -> bool {
        self.inner.borrow().mouse_hook.is_some()
    }

    /// Shows the address-bar suggestions popup with up to 7 items.
    /// Hides the popup automatically if `items` is empty.
    pub fn show_suggestions(
        &self,
        anchor: PopupAnchor,
        mut items: Vec<SuggestionItem>,
        selected_index: i32,
    ) {
        if self.inner.borrow().closing {
            return;
        }
        if items.is_empty() {
            self.hide();
            return;
        }
        items.truncate(MAX_SUGGESTIONS);
        let clamped_selected = if selected_index >= 0 && (selected_index as usize) < items.len() {
            selected_index
        } else {
            -1
        };
        let logical_size = suggestions_logical_size(anchor.width, items.len());

        let rect = match self.compute_current_rect(anchor, logical_size) {
            Some(r) => r,
            None => return,
        };

        self.ensure_window(rect);

        let (notify_vis, prev_vis) = {
            let mut inner = self.inner.borrow_mut();
            inner.idle_timer.stop();
            inner.context_action = None;
            inner.mode = Some(PopupMode::Suggestions);
            inner.anchor = Some(anchor);
            inner.logical_size = logical_size;
            inner.last_rect = Some(rect);
            let prev = inner.visible;
            inner.visible = true;

            if let Some(model) = inner.suggestions_model.as_ref() {
                model.set_vec(items);
            }
            if let Some(win) = inner.window.as_ref() {
                win.set_mode(PopupMode::Suggestions);
                win.set_selected_index(clamped_selected);
                win.window().set_size(slint::PhysicalSize::new(
                    rect.width.max(1) as u32,
                    rect.height.max(1) as u32,
                ));
            }
            (inner.on_visibility_changed.clone(), prev)
        };

        self.apply_position_and_show(rect);
        self.install_mouse_hook();

        if !prev_vis && let Some(cb) = notify_vis {
            cb(true);
        }
    }

    /// Shows the browser menu popup anchored to the toolbar menu button.
    pub fn show_menu(&self, anchor: PopupAnchor, state: MenuState) {
        let mut size = menu_logical_size();
        if state.update_ready {
            size.1 += 34.0;
        }
        self.show_menu_rows(anchor, size, state, Vec::new(), None);
    }

    pub fn show_context(&self, entries: Vec<ContextEntry>, cb: impl Fn(ContextAction, i32) + 'static) {
        let (owner, point) = {
            let inner = self.inner.borrow();
            (HWND(inner.owner_hwnd as *mut _), inner.context_point)
        };
        let mut point = point.unwrap_or_else(|| {
            let mut cursor = POINT::default();
            let _ = unsafe { GetCursorPos(&mut cursor) };
            cursor
        });
        if !unsafe { ScreenToClient(owner, &mut point) }.as_bool() {
            return;
        }
        let scale = unsafe { GetDpiForWindow(owner) }.max(96) as f32 / 96.0;
        let anchor = PopupAnchor {
            x: point.x as f32 / scale,
            y: point.y as f32 / scale,
            width: 0.0,
            height: 0.0,
            align: PopupAlign::Left,
        };
        let height = 12.0
            + entries
                .iter()
                .map(|e| if e.separator_before { 41.0 } else { 32.0 })
                .sum::<f32>();
        self.show_menu_rows(
            anchor,
            (MENU_WIDTH_LOGICAL, height),
            MenuState::default(),
            entries,
            Some(Rc::new(cb)),
        );
    }

    fn show_menu_rows(
        &self,
        anchor: PopupAnchor,
        logical_size: (f32, f32),
        state: MenuState,
        entries: Vec<ContextEntry>,
        cb: Option<ContextActionCb>,
    ) {
        if self.inner.borrow().closing {
            return;
        }
        let rect = match self.compute_current_rect(anchor, logical_size) {
            Some(r) => r,
            None => return,
        };

        self.ensure_window(rect);

        let (notify_vis, prev_vis) = {
            let mut inner = self.inner.borrow_mut();
            inner.idle_timer.stop();
            inner.mode = Some(PopupMode::Menu);
            inner.anchor = Some(anchor);
            inner.logical_size = logical_size;
            inner.last_rect = Some(rect);
            inner.context_action = cb;
            inner.menu_state = state.clone();
            let prev = inner.visible;
            inner.visible = true;

            if let Some(win) = inner.window.as_ref() {
                win.set_context_entries(std::rc::Rc::new(VecModel::from(entries)).into());
                win.set_selected_index(-1);
                win.set_mode(PopupMode::Menu);
                win.set_menu_state(state);
                win.window().set_size(slint::PhysicalSize::new(
                    rect.width.max(1) as u32,
                    rect.height.max(1) as u32,
                ));
            }
            (inner.on_visibility_changed.clone(), prev)
        };

        self.apply_position_and_show(rect);
        self.install_mouse_hook();

        if !prev_vis && let Some(cb) = notify_vis {
            cb(true);
        }
    }

    pub fn is_context_menu(&self) -> bool {
        self.inner.borrow().context_action.is_some()
    }

    pub fn handle_context_key(&self, key: &slint::winit_030::winit::keyboard::Key) -> bool {
        use slint::winit_030::winit::keyboard::{Key, NamedKey};
        if !self.is_context_menu() {
            return false;
        }
        let inner = self.inner.borrow();
        let Some(win) = inner.window.as_ref() else {
            return false;
        };
        let selected = win.get_selected_index();
        match key {
            Key::Named(NamedKey::ArrowDown | NamedKey::ArrowUp) => {
                let entries: Vec<_> = win.get_context_entries().iter().collect();
                if let Some(i) =
                    next_enabled(&entries, selected, *key == Key::Named(NamedKey::ArrowDown))
                {
                    win.set_selected_index(i as i32);
                }
            }
            Key::Named(NamedKey::Enter) => {
                drop(inner);
                self.choose_context_entry(selected);
            }
            Key::Named(NamedKey::Escape) => {
                drop(inner);
                self.hide();
            }
            _ => return false,
        }
        true
    }

    fn choose_context_entry(&self, index: i32) {
        let inner = self.inner.borrow();
        let Some(cb) = inner.context_action.clone() else {
            return;
        };
        let entry = inner
            .window
            .as_ref()
            .and_then(|win| win.get_context_entries().row_data(index as usize));
        drop(inner);
        if let Some(entry) = entry.filter(|e| e.enabled) {
            self.hide();
            cb(entry.id, entry.window);
        }
    }

    pub fn copy_link(&self, url: &str) {
        if let Some(win) = self.inner.borrow().window.as_ref() {
            win.invoke_copy_link(url.into());
        }
    }

    /// Updates menu properties (e.g. zoom percentage or bookmark bar checkmark) while open.
    #[allow(dead_code)] // Used by GLUE when zoom or bookmark bar state changes while menu is open.
    pub fn update_menu_state(&self, state: MenuState) {
        let mut inner = self.inner.borrow_mut();
        if inner.context_action.is_some() {
            return;
        }
        let resize = inner.visible
            && inner.mode == Some(PopupMode::Menu)
            && inner.menu_state.update_ready != state.update_ready;
        inner.menu_state = state.clone();
        if resize && let Some(anchor) = inner.anchor {
            drop(inner);
            self.show_menu(anchor, state);
            return;
        }
        if let Some(win) = inner.window.as_ref() {
            win.set_menu_state(state);
        }
    }

    /// Moves keyboard selection down in the suggestions list (called by GLUE on Down arrow).
    pub fn select_next(&self) -> Option<usize> {
        let inner = self.inner.borrow();
        if !inner.visible || inner.mode != Some(PopupMode::Suggestions) {
            return None;
        }
        let model = inner.suggestions_model.as_ref()?;
        let count = model.row_count();
        if count == 0 {
            return None;
        }
        let win = inner.window.as_ref()?;
        let cur = win.get_selected_index();
        let next = if cur < 0 || (cur as usize) + 1 >= count {
            0
        } else {
            (cur as usize) + 1
        };
        win.set_selected_index(next as i32);
        Some(next)
    }

    /// Moves keyboard selection up in the suggestions list (called by GLUE on Up arrow).
    pub fn select_prev(&self) -> Option<usize> {
        let inner = self.inner.borrow();
        if !inner.visible || inner.mode != Some(PopupMode::Suggestions) {
            return None;
        }
        let model = inner.suggestions_model.as_ref()?;
        let count = model.row_count();
        if count == 0 {
            return None;
        }
        let win = inner.window.as_ref()?;
        let cur = win.get_selected_index();
        let prev = if cur <= 0 || (cur as usize) >= count {
            count - 1
        } else {
            (cur as usize) - 1
        };
        win.set_selected_index(prev as i32);
        Some(prev)
    }

    /// Returns the currently selected suggestion index (`-1` if none).
    #[allow(dead_code)] // Part of GLUE keyboard navigation API.
    pub fn selected_index(&self) -> i32 {
        let inner = self.inner.borrow();
        if !inner.visible || inner.mode != Some(PopupMode::Suggestions) {
            return -1;
        }
        inner
            .window
            .as_ref()
            .map(|w| w.get_selected_index())
            .unwrap_or(-1)
    }

    /// Returns the currently selected suggestion item (for Enter or Shift+Del in the address bar).
    pub fn selected_suggestion(&self) -> Option<SuggestionItem> {
        let inner = self.inner.borrow();
        if !inner.visible || inner.mode != Some(PopupMode::Suggestions) {
            return None;
        }
        let idx = inner.window.as_ref()?.get_selected_index();
        if idx < 0 {
            return None;
        }
        inner.suggestions_model.as_ref()?.row_data(idx as usize)
    }

    /// Removes the suggestion at `index` (e.g. after Shift+Del) and shrinks or hides the popup.
    pub fn remove_suggestion_at(&self, index: usize) {
        let (remaining, anchor, new_selected) = {
            let inner = self.inner.borrow();
            if !inner.visible || inner.mode != Some(PopupMode::Suggestions) {
                return;
            }
            let Some(model) = inner.suggestions_model.as_ref() else {
                return;
            };
            if index >= model.row_count() {
                return;
            }
            model.remove(index);
            let rem = model.row_count();
            let cur = inner
                .window
                .as_ref()
                .map(|w| w.get_selected_index())
                .unwrap_or(-1);
            let next_sel = if rem == 0 {
                -1
            } else if cur >= rem as i32 {
                (rem as i32) - 1
            } else {
                cur
            };
            if let Some(win) = inner.window.as_ref() {
                win.set_selected_index(next_sel);
            }
            (rem, inner.anchor, next_sel)
        };

        if remaining == 0 {
            self.hide();
            return;
        }

        if let Some(anchor) = anchor {
            let logical_size = suggestions_logical_size(anchor.width, remaining);
            if let Some(rect) = self.compute_current_rect(anchor, logical_size) {
                {
                    let mut inner = self.inner.borrow_mut();
                    inner.logical_size = logical_size;
                    inner.last_rect = Some(rect);
                    if let Some(win) = inner.window.as_ref() {
                        win.set_selected_index(new_selected);
                        win.window().set_size(slint::PhysicalSize::new(
                            rect.width.max(1) as u32,
                            rect.height.max(1) as u32,
                        ));
                    }
                }
                self.apply_position_and_show(rect);
            }
        }
    }

    /// Updates the anchor (e.g. after main window resize changes address bar width or menu button X)
    /// and immediately repositions the popup if visible.
    #[allow(dead_code)] // Used by fas5_preview when following resizes.
    pub fn update_anchor(&self, anchor: PopupAnchor) {
        let (visible, mode, row_count) = {
            let mut inner = self.inner.borrow_mut();
            if inner.closing {
                return;
            }
            inner.anchor = Some(anchor);
            let rows = inner
                .suggestions_model
                .as_ref()
                .map(|m| m.row_count())
                .unwrap_or(0);
            (inner.visible, inner.mode, rows)
        };
        if !visible {
            return;
        }
        let logical_size = match mode {
            Some(PopupMode::Suggestions) => suggestions_logical_size(anchor.width, row_count),
            Some(PopupMode::Menu) | None => self.inner.borrow().logical_size,
        };
        self.inner.borrow_mut().logical_size = logical_size;
        self.reposition();
    }

    /// Recomputes screen position from the owner window's current position, DPI, and monitor work area.
    pub fn reposition(&self) {
        let (visible, closing, owner_hwnd, anchor, logical_size) = {
            let inner = self.inner.borrow();
            (
                inner.visible,
                inner.closing,
                inner.owner_hwnd,
                inner.anchor,
                inner.logical_size,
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
        let Some(rect) = self.compute_current_rect(anchor, logical_size) else {
            return;
        };

        let (popup_hwnd, size_changed) = {
            let mut inner = self.inner.borrow_mut();
            if !inner.visible {
                return;
            }
            let hwnd = inner.popup_hwnd;
            let actual_size = hwnd.and_then(actual_window_size);
            let slint_size = inner.window.as_ref().map(|w| {
                let s = w.window().size();
                (s.width, s.height)
            });
            let changed = needs_size_update(inner.last_rect, actual_size, slint_size, rect);
            inner.last_rect = Some(rect);
            if changed && let Some(win) = inner.window.as_ref() {
                win.window().set_size(slint::PhysicalSize::new(
                    rect.width.max(1) as u32,
                    rect.height.max(1) as u32,
                ));
            }
            (hwnd, changed)
        };

        if let Some(popup_hwnd) = popup_hwnd {
            let mut flags = SWP_NOACTIVATE;
            if !size_changed {
                flags |= SWP_NOSIZE;
            }
            unsafe {
                let _ = SetWindowPos(
                    HWND(popup_hwnd as *mut c_void),
                    Some(HWND_TOP),
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    flags,
                );
            }
            // Moving across monitors with different DPI can trigger WM_DPICHANGED inside winit,
            // rescaling the popup away from `rect`. Compare against the real window size and fix up.
            self.enforce_real_size(popup_hwnd, rect);
        }
    }

    /// Hides the popup without destroying it yet; starts the idle-destroy timer (~10 s).
    pub fn hide(&self) {
        let (was_visible, popup_hwnd, delay, closing, notify_vis) = {
            let mut inner = self.inner.borrow_mut();
            let prev = inner.visible;
            inner.visible = false;
            inner.context_action = None;
            uninstall_mouse_hook(&mut inner);
            (
                prev,
                inner.popup_hwnd,
                inner.idle_destroy_delay,
                inner.closing,
                inner.on_visibility_changed.clone(),
            )
        };

        if let Some(hwnd) = popup_hwnd {
            unsafe {
                let _ = ShowWindow(HWND(hwnd as *mut c_void), SW_HIDE);
            }
        }

        if !closing && self.inner.borrow().window.is_some() {
            let weak = Rc::downgrade(&self.inner);
            self.inner
                .borrow()
                .idle_timer
                .start(TimerMode::SingleShot, delay, move || {
                    let Some(inner_rc) = weak.upgrade() else {
                        return;
                    };
                    destroy_popup_inner(&inner_rc);
                });
        }

        if was_visible && let Some(cb) = notify_vis {
            cb(false);
        }
    }

    /// Immediately hides and destroys the popup window (frees its Slint framebuffer and HWND).
    pub fn destroy_now(&self) {
        if self.is_visible() {
            self.hide();
        }
        self.inner.borrow().idle_timer.stop();
        destroy_popup_inner(&self.inner);
    }

    /// Hides, destroys, and permanently disables the popup during application exit so Slint's
    /// event loop exits immediately and no timer or callback can recreate the popup window.
    pub fn close_for_exit(&self) {
        self.inner.borrow_mut().closing = true;
        self.hide();
        self.destroy_now();
    }

    fn compute_current_rect(
        &self,
        anchor: PopupAnchor,
        logical_size: (f32, f32),
    ) -> Option<PhysicalRect> {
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
        let work_area = monitor_work_area_for_anchor(owner, origin, dpi, anchor);

        Some(compute_popup_rect(
            (origin.x, origin.y),
            dpi,
            anchor,
            logical_size,
            work_area,
        ))
    }

    fn ensure_window(&self, initial_rect: PhysicalRect) {
        if self.inner.borrow().closing || self.inner.borrow().window.is_some() {
            return;
        }

        let owner_hwnd = self.inner.borrow().owner_hwnd;
        // Set thread-local creation parameters BEFORE `PopupWindow::new()` because Slint runs the
        // winit window-attributes hook inside `new()`. Keep the guard alive across `show()` as well
        // so owner `WM_ACTIVATE(WA_INACTIVE)` is ignored while creation is still pending.
        let _create_guard = PendingCreateGuard::enter(PendingCreateParams {
            rect: initial_rect,
            owner_hwnd,
        });

        let popup = PopupWindow::new().expect("Failed to create PopupWindow");
        popup
            .global::<crate::Theme>()
            .set_light(self.inner.borrow().light_theme);
        if let Some(cb) = self.inner.borrow().on_created.as_ref() {
            cb(&popup);
        }
        let model = Rc::new(VecModel::<SuggestionItem>::default());
        popup.set_suggestions(model.clone().into());

        // Wire Slint callbacks before first show.
        {
            let weak = Rc::downgrade(&self.inner);
            popup.on_suggestion_clicked(move |idx| {
                let Some(inner_rc) = weak.upgrade() else {
                    return;
                };
                if inner_rc.borrow().closing {
                    return;
                }
                let (url, cb) = {
                    let inner = inner_rc.borrow();
                    let url = if idx >= 0 {
                        inner
                            .suggestions_model
                            .as_ref()
                            .and_then(|m| m.row_data(idx as usize))
                            .map(|item| item.url.to_string())
                    } else {
                        None
                    };
                    (url, inner.on_suggestion_activate.clone())
                };
                let ctrl = PopupController { inner: inner_rc };
                ctrl.hide();
                if let (Some(url), Some(cb)) = (url, cb) {
                    cb(url);
                }
            });
        }

        {
            let weak = Rc::downgrade(&self.inner);
            popup.on_suggestion_delete(move |idx| {
                let Some(inner_rc) = weak.upgrade() else {
                    return;
                };
                if inner_rc.borrow().closing {
                    return;
                }
                if idx < 0 {
                    return;
                }
                let idx_usize = idx as usize;
                let (url, cb) = {
                    let inner = inner_rc.borrow();
                    let url = inner
                        .suggestions_model
                        .as_ref()
                        .and_then(|m| m.row_data(idx_usize))
                        .filter(|item| item.deletable)
                        .map(|item| item.url.to_string());
                    (url, inner.on_suggestion_delete.clone())
                };
                let ctrl = PopupController { inner: inner_rc };
                if let Some(url) = url {
                    ctrl.remove_suggestion_at(idx_usize);
                    if let Some(cb) = cb {
                        cb(url);
                    }
                }
            });
        }

        let weak = Rc::downgrade(&self.inner);
        popup.on_context_clicked(move |idx| {
            if let Some(inner) = weak.upgrade() {
                PopupController { inner }.choose_context_entry(idx);
            }
        });

        let wire_menu = |action: MenuAction, close_on_click: bool| {
            let weak = Rc::downgrade(&self.inner);
            move || {
                let Some(inner_rc) = weak.upgrade() else {
                    return;
                };
                if inner_rc.borrow().closing {
                    return;
                }
                let cb = inner_rc.borrow().on_menu_action.clone();
                if close_on_click {
                    let ctrl = PopupController { inner: inner_rc };
                    ctrl.hide();
                }
                if let Some(cb) = cb {
                    cb(action);
                }
            }
        };

        popup.on_menu_new_tab(wire_menu(MenuAction::NewTab, true));
        popup.on_menu_new_window(wire_menu(MenuAction::NewWindow, true));
        popup.on_menu_history(wire_menu(MenuAction::History, true));
        popup.on_menu_bookmarks(wire_menu(MenuAction::Bookmarks, true));
        popup.on_menu_toggle_bookmark_bar(wire_menu(MenuAction::ToggleBookmarkBar, true));
        popup.on_menu_find_in_page(wire_menu(MenuAction::FindInPage, true));
        popup.on_menu_zoom_out(wire_menu(MenuAction::ZoomOut, false));
        popup.on_menu_zoom_reset(wire_menu(MenuAction::ZoomReset, false));
        popup.on_menu_zoom_in(wire_menu(MenuAction::ZoomIn, false));
        popup.on_menu_print(wire_menu(MenuAction::Print, true));
        popup.on_menu_downloads(wire_menu(MenuAction::Downloads, true));
        popup.on_menu_extensions(wire_menu(MenuAction::Extensions, true));
        popup.on_menu_settings(wire_menu(MenuAction::Settings, true));
        popup.on_menu_restart(wire_menu(MenuAction::Restart, true));
        popup.on_menu_exit(wire_menu(MenuAction::Exit, true));

        let show_res = popup.show();
        if let Err(err) = show_res {
            eprintln!("PopupWindow::show failed: {err}");
            return;
        }

        // Try extracting the Win32 HWND synchronously first.
        let sync_hwnd = popup
            .window()
            .with_winit_window(extract_hwnd)
            .flatten();
        let popup_weak = popup.as_weak();

        {
            let mut inner = self.inner.borrow_mut();
            inner.window = Some(popup);
            inner.suggestions_model = Some(model);
            inner.popup_hwnd = sync_hwnd;
        }

        // Release `PENDING_CREATE` immediately once `new()` + `show()` have completed and
        // `popup_hwnd` is stored.
        drop(_create_guard);

        if let Some(popup_hwnd) = sync_hwnd {
            POPUP_CONTROLLERS.with(|map| {
                map.borrow_mut()
                    .insert(popup_hwnd, Rc::downgrade(&self.inner));
            });
            // Do not pass SWP_SHOWWINDOW here; `show_suggestions` / `show_menu` populates items
            // and sets `visible = true` before calling `apply_position_and_show(rect)`.
            apply_popup_win32_style(popup_hwnd, owner_hwnd, initial_rect, false);
        } else {
            // Fallback: resolve HWND once winit finishes async creation.
            let weak = Rc::downgrade(&self.inner);
            let _ = slint::spawn_local(async move {
                let Some(popup) = popup_weak.upgrade() else {
                    return;
                };
                let Ok(winit_win) = popup.window().winit_window().await else {
                    return;
                };
                let Some(popup_hwnd) = extract_hwnd(&winit_win) else {
                    return;
                };
                drop(winit_win);
                let Some(inner_rc) = weak.upgrade() else {
                    return;
                };
                if inner_rc.borrow().closing {
                    let _ = popup.hide();
                    destroy_popup_inner(&inner_rc);
                    return;
                }
                let (owner, rect, visible) = {
                    let mut inner = inner_rc.borrow_mut();
                    inner.popup_hwnd = Some(popup_hwnd);
                    (
                        inner.owner_hwnd,
                        inner.last_rect.unwrap_or(initial_rect),
                        inner.visible,
                    )
                };
                POPUP_CONTROLLERS.with(|map| {
                    map.borrow_mut()
                        .insert(popup_hwnd, Rc::downgrade(&inner_rc));
                });
                apply_popup_win32_style(popup_hwnd, owner, rect, visible);
                if !visible {
                    unsafe {
                        let _ = ShowWindow(HWND(popup_hwnd as *mut c_void), SW_HIDE);
                    }
                }
            });
        }
    }

    fn apply_position_and_show(&self, rect: PhysicalRect) {
        let popup_hwnd = {
            let inner = self.inner.borrow();
            if !inner.visible {
                return;
            }
            inner.popup_hwnd
        };
        let Some(popup_hwnd) = popup_hwnd else {
            return;
        };
        unsafe {
            let _ = SetWindowPos(
                HWND(popup_hwnd as *mut c_void),
                Some(HWND_TOP),
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        // If SetWindowPos moved the popup onto a monitor with a different DPI, winit's
        // WM_DPICHANGED handler may have rescaled it. Verify real size and re-apply if needed.
        self.enforce_real_size(popup_hwnd, rect);
    }

    fn enforce_real_size(&self, popup_hwnd: isize, rect: PhysicalRect) {
        let actual = actual_window_size(popup_hwnd);
        let slint_size = self.inner.borrow().window.as_ref().map(|w| {
            let s = w.window().size();
            (s.width, s.height)
        });
        if !needs_size_update(Some(rect), actual, slint_size, rect) {
            return;
        }
        if let Some(win) = self.inner.borrow().window.as_ref() {
            win.window().set_size(slint::PhysicalSize::new(
                rect.width.max(1) as u32,
                rect.height.max(1) as u32,
            ));
        }
        if !self.inner.borrow().visible {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                HWND(popup_hwnd as *mut c_void),
                Some(HWND_TOP),
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                SWP_NOACTIVATE,
            );
        }
    }

    fn install_mouse_hook(&self) {
        let mut inner = self.inner.borrow_mut();
        if !inner.visible || inner.mouse_hook.is_some() {
            return;
        }
        let thread_id = unsafe { GetCurrentThreadId() };
        if let Ok(hook) = unsafe {
            SetWindowsHookExW(WH_MOUSE, Some(thread_mouse_hook_proc), None, thread_id)
        } {
            inner.mouse_hook = Some(hook.0 as isize);
            ACTIVE_MOUSE_HOOK_CTRL.with(|slot| {
                *slot.borrow_mut() = Some(Rc::downgrade(&self.inner));
            });
        }
    }
}

impl Drop for PopupInner {
    fn drop(&mut self) {
        self.idle_timer.stop();
        uninstall_mouse_hook(self);
        if let Some(popup_hwnd) = self.popup_hwnd.take() {
            let _ = POPUP_CONTROLLERS.try_with(|map| {
                map.borrow_mut().remove(&popup_hwnd);
            });
        }
        if self.owner_hwnd != 0 {
            uninstall_owner_subclass(self.owner_hwnd);
        }
        if let Some(win) = self.window.take() {
            let _ = win.hide();
        }
    }
}

fn uninstall_mouse_hook(inner: &mut PopupInner) {
    if let Some(raw) = inner.mouse_hook.take() {
        let _ = ACTIVE_MOUSE_HOOK_CTRL.try_with(|slot| {
            *slot.borrow_mut() = None;
        });
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut c_void));
        }
    }
}

fn actual_window_size(hwnd: isize) -> Option<(i32, i32)> {
    if hwnd == 0 {
        return None;
    }
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(HWND(hwnd as *mut c_void), &mut rc) }.is_ok() {
        Some((rc.right - rc.left, rc.bottom - rc.top))
    } else {
        None
    }
}

/// Returns `true` when the popup window's cached, real Win32, or Slint size differs from `target`.
fn needs_size_update(
    last_rect: Option<PhysicalRect>,
    actual_size: Option<(i32, i32)>,
    slint_size: Option<(u32, u32)>,
    target: PhysicalRect,
) -> bool {
    let target_w = target.width.max(1);
    let target_h = target.height.max(1);
    if last_rect.is_none_or(|prev| prev.width != target_w || prev.height != target_h) {
        return true;
    }
    if actual_size.is_some_and(|(w, h)| w != target_w || h != target_h) {
        return true;
    }
    if slint_size.is_some_and(|(w, h)| w != target_w as u32 || h != target_h as u32) {
        return true;
    }
    false
}

fn destroy_popup_inner(inner_rc: &Rc<RefCell<PopupInner>>) {
    let (win_to_drop, was_visible, vis_cb, destroyed_cb) = {
        let mut inner = inner_rc.borrow_mut();
        if inner.visible {
            return;
        }
        uninstall_mouse_hook(&mut inner);
        if let Some(popup_hwnd) = inner.popup_hwnd.take() {
            POPUP_CONTROLLERS.with(|map| {
                map.borrow_mut().remove(&popup_hwnd);
            });
        }
        let win = inner.window.take();
        inner.suggestions_model = None;
        inner.last_rect = None;
        let vis = inner.visible;
        (
            win,
            vis,
            inner.on_visibility_changed.clone(),
            inner.on_destroyed.clone(),
        )
    };

    if let Some(win) = win_to_drop {
        PENDING_CREATE.with(|cell| cell.set(None));
        let _ = win.hide();
        drop(win);
        if was_visible && let Some(cb) = vis_cb {
            cb(false);
        }
        if let Some(cb) = destroyed_cb {
            cb();
        }
    }
}

fn extract_hwnd(w: &slint::winit_030::winit::window::Window) -> Option<isize> {
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

fn monitor_work_area_for_anchor(
    owner: HWND,
    origin: POINT,
    dpi: u32,
    anchor: PopupAnchor,
) -> (i32, i32, i32, i32) {
    let scale = (dpi.max(96) as f32) / 96.0;
    let anchor_pt = POINT {
        x: origin.x + (anchor.x * scale).round() as i32,
        y: origin.y + (anchor.y * scale).round() as i32,
    };
    let monitor = unsafe {
        let m = MonitorFromPoint(anchor_pt, MONITOR_DEFAULTTONEAREST);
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

fn apply_popup_win32_style(popup_hwnd: isize, owner_hwnd: isize, rect: PhysicalRect, show_now: bool) {
    let win = HWND(popup_hwnd as *mut c_void);
    unsafe {
        if owner_hwnd != 0 {
            let _ = SetWindowLongPtrW(win, GWLP_HWNDPARENT, owner_hwnd);
        }

        // Borderless popup with WS_THICKFRAME + zero-inset WM_NCCALCSIZE so Windows 11 DWM
        // gives full native rounded corners, crisp 1px dark border, and native drop shadow,
        // while WM_NCHITTEST returns HTCLIENT so it cannot be resized by the user.
        let style = GetWindowLongPtrW(win, GWL_STYLE);
        let remove = (WS_CAPTION | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU).0 as isize;
        let add = (WS_POPUP | WS_THICKFRAME | WS_CLIPSIBLINGS | WS_CLIPCHILDREN).0 as isize;
        let _ = SetWindowLongPtrW(win, GWL_STYLE, (style & !remove) | add);

        let ex_style = GetWindowLongPtrW(win, GWL_EXSTYLE);
        let new_ex = (ex_style & !(WS_EX_APPWINDOW.0 as isize))
            | ((WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW).0 as isize);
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

        let _ = SetWindowSubclass(win, Some(popup_subclass_proc), POPUP_SUBCLASS_ID, 0);

        let mut swp_flags = SWP_FRAMECHANGED | SWP_NOACTIVATE;
        if show_now {
            swp_flags |= SWP_SHOWWINDOW;
        }
        let _ = SetWindowPos(
            win,
            Some(HWND_TOP),
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            swp_flags,
        );
    }
}

fn uninstall_owner_subclass(owner_hwnd: isize) {
    // Can run while the thread's data is torn down at exit, when the map may already be gone.
    let _ = OWNER_CONTROLLERS.try_with(|map| {
        map.borrow_mut().remove(&owner_hwnd);
    });
    let win = HWND(owner_hwnd as *mut c_void);
    if unsafe { IsWindow(Some(win)).as_bool() } {
        unsafe {
            let _ = RemoveWindowSubclass(win, Some(owner_subclass_proc), OWNER_SUBCLASS_ID);
        }
    }
}

fn remember_context_point(ctrl: Option<PopupController>, hwnd: HWND, lparam: LPARAM) {
    if let Some(ctrl) = ctrl {
        let mut pt = POINT {
            x: lparam.0 as i16 as i32,
            y: (lparam.0 >> 16) as i16 as i32,
        };
        if unsafe { ClientToScreen(hwnd, &mut pt) }.as_bool()
            && let Ok(mut inner) = ctrl.inner.try_borrow_mut()
        {
            inner.context_point = Some(pt);
        }
    }
}

unsafe extern "system" fn popup_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid_subclass: usize,
    _dw_ref_data: usize,
) -> LRESULT {
    match msg {
        WM_RBUTTONUP => {
            remember_context_point(lookup_popup_controller(hwnd.0 as isize), hwnd, lparam)
        }
        WM_XBUTTONDOWN => {
            if let Some(ctrl) = lookup_popup_controller(hwnd.0 as isize) {
                Timer::single_shot(Duration::ZERO, move || ctrl.hide());
            }
            return LRESULT(1);
        }
        WM_XBUTTONUP => return LRESULT(1),
        WM_MOUSEACTIVATE => {
            // Never activate the popup on mouse click so keyboard focus stays in the main window.
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_NCCALCSIZE if wparam.0 != 0 => {
            // Client rect fills the entire popup window rect (0 px non-client inset).
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            // Prevent resize grips from WS_THICKFRAME.
            return LRESULT(HTCLIENT as isize);
        }
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rect = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok() {
                let brush = unsafe { CreateSolidBrush(BG_SURFACE_COLORREF) };
                if !brush.is_invalid() {
                    let _ = unsafe { FillRect(hdc, &rect, brush) };
                    let _ = unsafe { DeleteObject(brush.into()) };
                    return LRESULT(1);
                }
            }
        }
        WM_DPICHANGED => {
            let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            let hwnd_raw = hwnd.0 as isize;
            if let Some(ctrl) = lookup_popup_controller(hwnd_raw)
                && ctrl.inner.try_borrow().is_ok_and(|g| g.visible)
            {
                Timer::single_shot(Duration::ZERO, move || {
                    ctrl.reposition();
                });
            }
            return res;
        }
        WM_NCDESTROY => {
            let hwnd_raw = hwnd.0 as isize;
            let _ = POPUP_CONTROLLERS.try_with(|map| {
                if let Ok(mut map) = map.try_borrow_mut() {
                    map.remove(&hwnd_raw);
                }
            });
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(popup_subclass_proc), POPUP_SUBCLASS_ID) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn owner_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid_subclass: usize,
    _dw_ref_data: usize,
) -> LRESULT {
    let hwnd_raw = hwnd.0 as isize;
    match msg {
        WM_RBUTTONUP => remember_context_point(lookup_owner_controller(hwnd_raw), hwnd, lparam),
        WM_NCXBUTTONDOWN | WM_NCXBUTTONUP => {
            let client_msg = if msg == WM_NCXBUTTONDOWN {
                WM_XBUTTONDOWN
            } else {
                WM_XBUTTONUP
            };
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd),
                    client_msg,
                    WPARAM(wparam.0 & 0xffff0000),
                    LPARAM(0),
                )
            };
            return LRESULT(1);
        }
        _ => {}
    }
    let res = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };

    match msg {
        WM_MOVE | WM_WINDOWPOSCHANGED | WM_DPICHANGED => {
            if let Some(ctrl) = lookup_owner_controller(hwnd_raw)
                && ctrl.inner.try_borrow().is_ok_and(|g| g.visible)
            {
                ctrl.reposition();
            }
        }
        WM_SIZE => {
            if let Some(ctrl) = lookup_owner_controller(hwnd_raw) {
                if wparam.0 == SIZE_MINIMIZED as usize {
                    ctrl.hide();
                } else if ctrl.inner.try_borrow().is_ok_and(|g| g.visible) {
                    ctrl.reposition();
                }
            }
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == WA_INACTIVE as usize
                && !PENDING_CREATE.with(|cell| cell.get().is_some())
                && let Some(ctrl) = lookup_owner_controller(hwnd_raw)
            {
                let other_hwnd = lparam.0;
                let is_own_popup = ctrl
                    .inner
                    .try_borrow()
                    .ok()
                    .and_then(|g| g.popup_hwnd)
                    .is_some_and(|p| p == other_hwnd && p != 0);
                if !is_own_popup && ctrl.inner.try_borrow().is_ok_and(|g| g.visible) {
                    ctrl.hide();
                }
            }
        }
        WM_PARENTNOTIFY => {
            let child_msg = (wparam.0 & 0xFFFF) as u32;
            if child_msg == WM_XBUTTONDOWN
                && let Some(ctrl) = lookup_owner_controller(hwnd_raw)
            {
                // HIWORD: XBUTTON1 (back) or XBUTTON2 (forward).
                let forward = (wparam.0 >> 16) & 0xFFFF == 2;
                let cb = ctrl
                    .inner
                    .try_borrow()
                    .ok()
                    .and_then(|g| g.on_child_side_button.clone());
                if let Some(cb) = cb {
                    cb(forward);
                }
            }
            if matches!(child_msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN)
                && let Some(ctrl) = lookup_owner_controller(hwnd_raw)
            {
                let (was_vis, cb) = ctrl
                    .inner
                    .try_borrow()
                    .map(|g| (g.visible, g.on_child_click.clone()))
                    .unwrap_or((false, None));
                if was_vis {
                    ctrl.hide();
                }
                if let Some(cb) = cb {
                    Timer::single_shot(Duration::ZERO, move || cb());
                }
            }
        }
        WM_NCDESTROY => {
            if let Some(ctrl) = lookup_owner_controller(hwnd_raw) {
                ctrl.close_for_exit();
            }
            let _ = OWNER_CONTROLLERS.try_with(|map| {
                if let Ok(mut map) = map.try_borrow_mut() {
                    map.remove(&hwnd_raw);
                }
            });
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(owner_subclass_proc), OWNER_SUBCLASS_ID) };
        }
        _ => {}
    }

    res
}

fn point_in_owner_anchor(owner_hwnd: isize, anchor: Option<PopupAnchor>, screen_pt: POINT) -> bool {
    let Some(anchor) = anchor else {
        return false;
    };
    if owner_hwnd == 0 {
        return false;
    }
    let owner = HWND(owner_hwnd as *mut c_void);
    let mut pt = screen_pt;
    if !unsafe { ScreenToClient(owner, &mut pt).as_bool() } {
        return false;
    }
    let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
    let scale = (dpi as f32) / 96.0;
    let left = (anchor.x * scale).floor() as i32;
    let top = (anchor.y * scale).floor() as i32;
    let right = ((anchor.x + anchor.width) * scale).ceil() as i32;
    let bottom = ((anchor.y + anchor.height) * scale).ceil() as i32;
    pt.x >= left && pt.x <= right && pt.y >= top && pt.y <= bottom
}

/// Temporary thread-local `WH_MOUSE` hook (installed ONLY while a popup is visible).
/// Dismisses the popup on mouse-down anywhere outside the popup window (including non-client
/// caption clicks and native child windows like mpv / wry on the UI thread).
unsafe extern "system" fn thread_mouse_hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let res = unsafe { CallNextHookEx(None, code, wparam, lparam) };
    if code != HC_ACTION as i32 || lparam.0 == 0 {
        return res;
    }

    let msg = wparam.0 as u32;
    if !matches!(
        msg,
        WM_LBUTTONDOWN
            | WM_RBUTTONDOWN
            | WM_MBUTTONDOWN
            | WM_NCLBUTTONDOWN
            | WM_NCRBUTTONDOWN
            | WM_NCMBUTTONDOWN
    ) {
        return res;
    }

    let mhs = unsafe { &*(lparam.0 as *const MOUSEHOOKSTRUCT) };
    let target = mhs.hwnd;

    let ctrl = ACTIVE_MOUSE_HOOK_CTRL.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|inner| PopupController { inner })
    });
    let Some(ctrl) = ctrl else {
        return res;
    };

    let decision = ctrl.inner.try_borrow().ok().map(|g| {
        if !g.visible {
            return (false, None);
        }
        if let Some(p_raw) = g.popup_hwnd {
            let p_hwnd = HWND(p_raw as *mut c_void);
            if target == p_hwnd || unsafe { IsChild(p_hwnd, target).as_bool() } {
                return (false, None);
            }
        }
        let owner_raw = g.owner_hwnd;
        let owner_hwnd = HWND(owner_raw as *mut c_void);
        if target == owner_hwnd && point_in_owner_anchor(owner_raw, g.anchor, mhs.pt) {
            // Let the toolbar's anchor (menu button or address bar) handle its own click.
            return (false, None);
        }
        let is_child = owner_raw != 0
            && target != owner_hwnd
            && unsafe { IsChild(owner_hwnd, target).as_bool() };
        (true, if is_child { g.on_child_click.clone() } else { None })
    });

    if let Some((should_hide, child_cb)) = decision
        && should_hide
    {
        ctrl.hide();
        if let Some(cb) = child_cb {
            Timer::single_shot(Duration::ZERO, move || cb());
        }
    }

    res
}

fn lookup_owner_controller(owner_hwnd: isize) -> Option<PopupController> {
    OWNER_CONTROLLERS
        .try_with(|map| {
            map.try_borrow()
                .ok()?
                .get(&owner_hwnd)
                .and_then(Weak::upgrade)
                .map(|inner| PopupController { inner })
        })
        .ok()
        .flatten()
}

fn lookup_popup_controller(popup_hwnd: isize) -> Option<PopupController> {
    POPUP_CONTROLLERS
        .try_with(|map| {
            map.try_borrow()
                .ok()?
                .get(&popup_hwnd)
                .and_then(Weak::upgrade)
                .map(|inner| PopupController { inner })
        })
        .ok()
        .flatten()
}

/// Ensures the popup stays cleanly positioned after a non-activating frame refresh.
#[allow(dead_code)]
pub fn force_popup_topmost_above_owner(popup_hwnd: isize) {
    if popup_hwnd == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(popup_hwnd as *mut c_void),
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_menu_offers_the_moves_that_exist() {
        let new_window = |entries: &[ContextEntry]| {
            entries
                .iter()
                .find(|e| e.id == ContextAction::MoveToNewWindow)
                .map(|e| e.enabled)
        };
        let alone = tab_menu_entries(false, 0, 1, &[]);
        assert_eq!(new_window(&alone), Some(false));
        assert!(alone.iter().all(|e| e.id != ContextAction::MoveToWindow));

        let two = tab_menu_entries(false, 0, 2, &[(2, "A".into()), (5, "B".into())]);
        assert_eq!(new_window(&two), Some(true));
        let targets: Vec<(i32, String)> = two
            .iter()
            .filter(|e| e.id == ContextAction::MoveToWindow)
            .map(|e| (e.window, e.label.to_string()))
            .collect();
        assert_eq!(
            targets,
            [
                (2, "Flytta till fönster: A".to_string()),
                (5, "Flytta till fönster: B".to_string())
            ]
        );
    }

    #[test]
    fn tab_menu_disables_entries_with_nothing_to_close() {
        let ids = |muted, index, count| -> Vec<_> {
            tab_menu_entries(muted, index, count, &[])
                .into_iter()
                .filter(|e| !e.enabled)
                .map(|e| e.id)
                .collect()
        };
        assert_eq!(
            ids(false, 0, 1),
            [
                ContextAction::MoveToNewWindow,
                ContextAction::CloseOthers,
                ContextAction::CloseRight
            ]
        );
        assert_eq!(ids(false, 1, 2), [ContextAction::CloseRight]);
        assert!(ids(false, 0, 2).is_empty());
        assert_eq!(
            tab_menu_entries(true, 0, 1, &[])[2].label,
            "Slå på ljudet för fliken"
        );
    }

    #[test]
    fn link_menu_offers_web_page_only_for_twitch() {
        let has_web = |twitch| {
            link_menu_entries(twitch)
                .iter()
                .any(|e| e.id == ContextAction::OpenWeb)
        };
        assert!(has_web(true));
        assert!(!has_web(false));
    }

    #[test]
    fn arrow_keys_skip_disabled_entries_and_wrap() {
        let entries = tab_menu_entries(false, 0, 1, &[]);
        // The move row and the last two entries are disabled.
        assert_eq!(next_enabled(&entries, -1, true), Some(0));
        assert_eq!(next_enabled(&entries, -1, false), Some(4));
        assert_eq!(next_enabled(&entries, 2, true), Some(4));
        assert_eq!(next_enabled(&entries, 4, true), Some(0));
        assert_eq!(next_enabled(&entries, 0, false), Some(4));
        assert_eq!(next_enabled(&[], -1, true), None);
    }

    #[test]
    fn compute_rect_places_left_aligned_below_anchor_at_100_dpi() {
        let anchor = PopupAnchor {
            x: 112.0,
            y: 46.0,
            width: 520.0,
            height: 31.0,
            align: PopupAlign::Left,
        };
        let rect = compute_popup_rect((2560, 139), 96, anchor, (520.0, 200.0), (2560, 0, 4480, 1040));
        assert_eq!(rect.x, 2560 + 112);
        assert_eq!(rect.y, 139 + 46 + 31 + 4);
        assert_eq!(rect.width, 520);
        assert_eq!(rect.height, 200);
    }

    #[test]
    fn compute_rect_scales_properly_at_150_and_200_dpi() {
        let anchor = PopupAnchor {
            x: 100.0,
            y: 50.0,
            width: 400.0,
            height: 30.0,
            align: PopupAlign::Right,
        };
        // 150% DPI = 144
        let rect150 = compute_popup_rect((0, 0), 144, anchor, (276.0, 329.0), (0, 0, 3840, 2100));
        assert_eq!(rect150.width, 414);
        assert_eq!(rect150.height, 494);
        // Right edge aligned: (100 + 400) * 1.5 - 414 = 750 - 414 = 336
        assert_eq!(rect150.x, 336);
        assert_eq!(rect150.y, 75 + 45 + 6);

        // 200% DPI = 192
        let rect200 = compute_popup_rect((0, 0), 192, anchor, (276.0, 329.0), (0, 0, 3840, 2100));
        assert_eq!(rect200.width, 552);
        assert_eq!(rect200.height, 658);
        assert_eq!(rect200.x, 1000 - 552);
    }

    #[test]
    fn compute_rect_clamps_to_monitor_edges_and_flips_above_when_near_bottom() {
        // Near right edge of secondary monitor (2560..4480)
        let anchor_right = PopupAnchor {
            x: 800.0,
            y: 46.0,
            width: 500.0,
            height: 31.0,
            align: PopupAlign::Left,
        };
        let rect = compute_popup_rect((4000, 100), 96, anchor_right, (500.0, 200.0), (2560, 0, 4480, 1040));
        assert!(rect.x + rect.width <= 4480 - 4, "clamped right edge: {rect:?}");
        assert!(rect.x >= 2560 + 4);

        // Near bottom edge: should flip above anchor
        let anchor_bottom = PopupAnchor {
            x: 100.0,
            y: 850.0,
            width: 300.0,
            height: 31.0,
            align: PopupAlign::Left,
        };
        let rect_flip = compute_popup_rect((2560, 0), 96, anchor_bottom, (300.0, 250.0), (2560, 0, 4480, 1040));
        assert_eq!(rect_flip.y, 850 - 4 - 250);
    }

    #[test]
    fn split_first_match_handles_swedish_unicode_case_insensitively() {
        let (b, m, a) = split_first_match("Göteborgs-Posten — Äpplen och Åar", "äpplen");
        assert_eq!(b, "Göteborgs-Posten — ");
        assert_eq!(m, "Äpplen");
        assert_eq!(a, " och Åar");

        let (b2, m2, a2) = split_first_match("Åkerbär och Örebro", "örebro");
        assert_eq!(b2, "Åkerbär och ");
        assert_eq!(m2, "Örebro");
        assert_eq!(a2, "");
    }

    #[test]
    fn needs_size_update_detects_dpi_rescaling_when_last_rect_matches() {
        let target = PhysicalRect {
            x: 2600,
            y: 220,
            width: 414,
            height: 494,
        };
        // Even if `last_rect` matches `target`, a rescaled Win32 window size must trigger update.
        assert!(needs_size_update(
            Some(target),
            Some((276, 329)),
            Some((414, 494)),
            target
        ));
        // A drifted Slint logical/physical buffer size must also trigger update.
        assert!(needs_size_update(
            Some(target),
            Some((414, 494)),
            Some((276, 329)),
            target
        ));
        // Exact match across cached, Win32, and Slint sizes needs no resize.
        assert!(!needs_size_update(
            Some(target),
            Some((414, 494)),
            Some((414, 494)),
            target
        ));
    }

    #[test]
    fn pending_create_guard_sets_and_clears_popup_detection() {
        let dummy = WindowAttributes::default();
        assert!(!is_popup_window(&dummy));
        {
            let _guard = PendingCreateGuard::enter(PendingCreateParams {
                rect: PhysicalRect {
                    x: 100,
                    y: 200,
                    width: 300,
                    height: 150,
                },
                owner_hwnd: 42,
            });
            assert!(is_popup_window(&dummy));
            // Calling `apply_popup_window_attributes` keeps PENDING_CREATE alive until guard drops.
            let _attrs = apply_popup_window_attributes(WindowAttributes::default());
            assert!(is_popup_window(&dummy));
        }
        assert!(!is_popup_window(&dummy));
    }

    #[test]
    fn close_for_exit_prevents_popup_creation_and_clears_visibility() {
        let ctrl = PopupController::new(0);
        ctrl.close_for_exit();
        assert!(!ctrl.is_visible());
        assert!(!ctrl.is_window_alive());

        let anchor = PopupAnchor {
            x: 10.0,
            y: 40.0,
            width: 300.0,
            height: 30.0,
            align: PopupAlign::Right,
        };
        ctrl.show_menu(
            anchor,
            MenuState {
                update_ready: false,
                bookmark_bar_visible: false,
                is_web_tab: true,
                zoom_percent: 100,
            },
        );
        assert!(!ctrl.is_visible());
        assert!(!ctrl.is_window_alive());
    }
}
