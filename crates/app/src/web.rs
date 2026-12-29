use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::num::NonZeroIsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use raw_window_handle::{
    HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
};
use serde::Deserialize;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_BROWSING_DATA_KINDS, COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE,
    COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY,
    COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY,
    COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE, COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES,
    COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE, COREWEBVIEW2_BROWSING_DATA_KINDS_FILE_SYSTEMS,
    COREWEBVIEW2_BROWSING_DATA_KINDS_INDEXED_DB, COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE,
    COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS, COREWEBVIEW2_BROWSING_DATA_KINDS_WEB_SQL,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON, COREWEBVIEW2_DOWNLOAD_STATE,
    COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, COREWEBVIEW2_KEY_EVENT_KIND,
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
    COREWEBVIEW2_PHYSICAL_KEY_STATUS, COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER,
    COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
    COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED, COREWEBVIEW2_WEB_ERROR_STATUS,
    COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID,
    COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED,
    COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS,
    COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED,
    COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET, COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED,
    COREWEBVIEW2_WEB_ERROR_STATUS_ERROR_HTTP_INVALID_SERVER_RESPONSE,
    COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED,
    COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
    COREWEBVIEW2_WEB_ERROR_STATUS_REDIRECT_FAILED,
    COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE, COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT,
    COREWEBVIEW2_WEB_ERROR_STATUS_UNEXPECTED_ERROR, COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN,
    COREWEBVIEW2_WEB_ERROR_STATUS_VALID_AUTHENTICATION_CREDENTIALS_REQUIRED,
    COREWEBVIEW2_WEB_ERROR_STATUS_VALID_PROXY_AUTHENTICATION_REQUIRED,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS,
    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SERVICE_WORKER,
    COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SHARED_WORKER, ICoreWebView2, ICoreWebView2_2,
    ICoreWebView2_3, ICoreWebView2_4, ICoreWebView2_8, ICoreWebView2_13, ICoreWebView2_15,
    ICoreWebView2_16, ICoreWebView2_22, ICoreWebView2_28, ICoreWebView2BrowserExtension,
    ICoreWebView2Controller, ICoreWebView2Deferral, ICoreWebView2DownloadOperation,
    ICoreWebView2DownloadStartingEventArgs, ICoreWebView2Environment, ICoreWebView2Environment15,
    ICoreWebView2Frame2, ICoreWebView2HttpRequestHeaders,
    ICoreWebView2NavigationCompletedEventArgs2, ICoreWebView2NewWindowRequestedEventArgs,
    ICoreWebView2Profile2, ICoreWebView2Profile7, ICoreWebView2WebResourceRequestedEventArgs2,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    BrowserExtensionEnableCompletedHandler, BrowserExtensionRemoveCompletedHandler,
    BytesReceivedChangedEventHandler,
    ClearBrowsingDataCompletedHandler, ContainsFullScreenElementChangedEventHandler,
    ContentLoadingEventHandler, DOMContentLoadedEventHandler,
    DevToolsProtocolEventReceivedEventHandler, DocumentTitleChangedEventHandler,
    DownloadStartingEventHandler, EstimatedEndTimeChangedEventHandler, FaviconChangedEventHandler,
    FindStartCompletedHandler, FocusChangedEventHandler, FrameContentLoadingEventHandler,
    FrameCreatedEventHandler, FrameNavigationStartingEventHandler, GetFaviconCompletedHandler,
    HistoryChangedEventHandler, IsDocumentPlayingAudioChangedEventHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, ProcessFailedEventHandler,
    ProfileAddBrowserExtensionCompletedHandler, ProfileGetBrowserExtensionsCompletedHandler,
    SourceChangedEventHandler, StateChangedEventHandler, TrySuspendCompletedHandler,
    WebResourceRequestedEventHandler, WindowCloseRequestedEventHandler,
    ZoomFactorChangedEventHandler, take_pwstr,
};
use windows::Win32::System::Com::IStream;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows_core::{BOOL, HSTRING, Interface, PWSTR, w};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{
    MemoryUsageLevel, Rect, Theme, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use crate::adblock_scriptlets::wrap_scriptlet_for_host;
use crate::adblock::{
    AdblockRuntime, COSMETIC_BINDING_NAME, COSMETIC_OBSERVER_JS, COSMETIC_WORLD_NAME,
    NetworkDecision, build_hide_css, cdp_covers_frame, is_main_document_request,
    map_resource_context, parse_cosmetic_report, request_source, same_site,
};
use crate::address::{is_dangerous_scheme, is_simple_scheme};
use crate::memory::app_data_dir;
use crate::shortcuts::{ShortcutAction, match_win32_shortcut};

/// Keep SmartScreen at WebView2's default (enabled) and Chromium's default autoplay policy.
/// Only disable Edge's mini-menu overlays (msWebOOUI/msPdfOOUI).
const BASE_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI";
const MAX_FAVICON_DIM: u32 = 256;
const TARGET_FAVICON_DIM: u32 = 32;

pub fn build_browser_args(muted: bool) -> String {
    if muted {
        format!("{BASE_BROWSER_ARGS} --mute-audio")
    } else {
        BASE_BROWSER_ARGS.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupDecision {
    Deny,
    OpenInForeground,
    OpenInBackground,
}

/// Which page a tab shows, kept apart from a navigation that has not committed and may never do
/// so (`mailto:`, 204, download, cancel). Only the committed URL says which site the page belongs
/// to; the pending one is used for the request for that document itself.
#[derive(Debug, Default)]
pub struct NavState {
    /// HTTP(S) URL of the committed document, or empty.
    committed: String,
    pending: Option<PendingNavigation>,
    /// Address of the latest `NavigationStarting`, for error messages.
    started_url: String,
    committed_nav_id: u64,
    /// Requests blocked for the committed document.
    blocked: u32,
    /// When the app last asked for back, forward or reload.
    traversal_requested: Option<Instant>,
    gesture: NavGesture,
}

/// How long after such a request a `NavigationStarting` is taken to be its result. Same-document
/// traversals raise no event, so the request must not linger.
const TRAVERSAL_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct PendingNavigation {
    id: u64,
    url: String,
    blocked: u32,
}

impl NavState {
    pub fn committed(&self) -> &str {
        &self.committed
    }

    pub fn pending_url(&self) -> &str {
        self.pending.as_ref().map_or("", |p| p.url.as_str())
    }

    pub fn blocked_count(&self) -> u32 {
        self.blocked
    }

    pub fn started_url(&self) -> &str {
        &self.started_url
    }

    pub fn request_traversal(&mut self, now: Instant) {
        self.traversal_requested = Some(now);
    }

    pub fn take_traversal(&mut self, now: Instant) -> bool {
        self.traversal_requested
            .take()
            .is_some_and(|at| now.duration_since(at) < TRAVERSAL_WINDOW)
    }

    /// `NavigationStarting`, also raised again for each redirect with the same id.
    pub fn navigation_starting(&mut self, id: u64, url: &str) {
        if url.is_empty() {
            return;
        }
        self.started_url = url.to_string();
        match &mut self.pending {
            Some(p) if p.id == id => p.url = url.to_string(),
            _ => {
                self.pending = Some(PendingNavigation {
                    id,
                    url: url.to_string(),
                    blocked: 0,
                });
            }
        }
    }

    /// `SourceChanged`; `new_document` is false for fragment and `history` navigations.
    pub fn source_changed(&mut self, source: &str, new_document: bool) {
        self.set_committed(source);
        if new_document && self.pending_url() == source {
            self.promote();
        }
    }

    /// `ContentLoading`: a new document (also an error page) has committed.
    pub fn content_loading(&mut self, id: u64, source: &str) {
        self.set_committed(source);
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.promote();
        } else if self.committed_nav_id != id {
            self.committed_nav_id = id;
            self.blocked = 0;
        }
    }

    /// `NavigationCompleted`: whatever is still pending under this id never committed.
    pub fn navigation_completed(&mut self, id: u64) {
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.pending = None;
        }
    }

    pub fn is_nav_committed(&self, id: u64) -> bool {
        id != 0 && self.committed_nav_id == id
    }

    fn set_committed(&mut self, source: &str) {
        if source.starts_with("http://") || source.starts_with("https://") {
            self.committed = source.to_string();
        } else if !(source.is_empty()
            || source.starts_with("about:")
            || source.starts_with("blob:"))
        {
            // `data:`, `file:` and the like belong to no site. `about:`/`blob:` inherit.
            self.committed.clear();
        }
    }

    fn promote(&mut self) {
        if let Some(p) = self.pending.take() {
            self.committed_nav_id = p.id;
            self.blocked = p.blocked;
        }
    }

    /// `for_pending`: the blocked request was for the document that has not committed yet.
    pub fn count_blocked(&mut self, for_pending: bool) {
        match &mut self.pending {
            Some(p) if for_pending => p.blocked = p.blocked.saturating_add(1),
            _ => self.blocked = self.blocked.saturating_add(1),
        }
    }
}

/// Whether a main-frame navigation was asked for by the user (a link, the address bar, back and
/// forward) rather than by the page itself. A redirect belongs to the navigation it continues.
/// WebView2 does not flag the app's own back, forward and reload calls, so those are passed in.
#[derive(Debug, Default)]
pub struct NavGesture {
    nav_id: u64,
    by_user: bool,
    traversal: bool,
    /// A popup's first page load was asked for by the gesture that opened the window.
    popup_load: bool,
}

impl NavGesture {
    pub fn new(popup: bool) -> Self {
        Self {
            popup_load: popup,
            ..Self::default()
        }
    }

    /// Returns whether the navigation counts as the user's. `is_user_initiated` is WebView2's
    /// flag, which is also set for the app's own `navigate()` calls. `traversal` marks the app's
    /// back, forward and reload.
    pub fn navigation_starting(
        &mut self,
        id: u64,
        url: &str,
        is_user_initiated: bool,
        is_redirected: bool,
        traversal: bool,
    ) -> bool {
        let same = is_redirected && id == self.nav_id;
        let continued = same && self.by_user;
        self.traversal = traversal || (same && self.traversal);
        let popup = self.popup_load && url.starts_with("http");
        if popup {
            self.popup_load = false;
        }
        self.nav_id = id;
        self.by_user = is_user_initiated || continued || popup || traversal;
        self.by_user
    }

    /// The latest navigation is a back, forward or reload (or a redirect of one).
    pub fn is_traversal(&self) -> bool {
        self.traversal
    }
}

/// Returns `true` if a popup/new-window URI uses a scheme that pages must never open.
pub fn is_disallowed_popup_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_simple_scheme(trimmed) || is_dangerous_scheme(trimmed) {
        return true;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    if lower == "about:blank"
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("blob:")
    {
        return false;
    }
    // Deny file:, data:, custom protocols, etc. from page popups.
    true
}

/// Pure popup policy:
/// - Allow only with a user gesture (`is_user_initiated == true`).
/// - Deny disallowed schemes (including `simple://`, `javascript:`, `file:`).
/// - Popups from background tabs open in the background without stealing focus.
pub fn decide_popup(
    uri: &str,
    is_user_initiated: bool,
    opener_is_active: bool,
) -> PopupDecision {
    if !is_user_initiated || is_disallowed_popup_uri(uri) {
        return PopupDecision::Deny;
    }
    if opener_is_active {
        PopupDecision::OpenInForeground
    } else {
        PopupDecision::OpenInBackground
    }
}

/// Classifies a WebView2 `ProcessFailed` event.
/// Returns `Some((browser_exited, swedish_message))` ONLY for fatal exits (dead renderer or
/// browser process). Unresponsive renderers and GPU/utility/subframe exits are non-fatal.
pub fn classify_process_failed(
    kind: COREWEBVIEW2_PROCESS_FAILED_KIND,
) -> Option<(bool, &'static str)> {
    match kind {
        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => Some((
            true,
            "WebView2-webbläsarprocessen avslutades oväntat. Ladda om för att starta om.",
        )),
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => Some((
            false,
            "Flikens renderingsprocess kraschade. Ladda om för att återställa sidan.",
        )),
        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
        | COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED
        | COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED => None,
        _ => None,
    }
}

/// RAII wrapper ensuring a WebView2 `ICoreWebView2Deferral` is always completed exactly once.
pub struct DeferralGuard {
    deferral: Option<ICoreWebView2Deferral>,
}

impl std::fmt::Debug for DeferralGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferralGuard")
            .field("pending", &self.deferral.is_some())
            .finish()
    }
}

impl DeferralGuard {
    pub fn new(deferral: ICoreWebView2Deferral) -> Self {
        Self {
            deferral: Some(deferral),
        }
    }

    pub fn complete(mut self) {
        if let Some(d) = self.deferral.take() {
            let _ = unsafe { d.Complete() };
        }
    }
}

impl Drop for DeferralGuard {
    fn drop(&mut self) {
        if let Some(d) = self.deferral.take() {
            let _ = unsafe { d.Complete() };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl PhysicalBounds {
    pub fn to_wry_rect(self) -> Rect {
        Rect {
            position: PhysicalPosition::new(self.x, self.y).into(),
            size: PhysicalSize::new(self.width.max(0) as u32, self.height.max(0) as u32).into(),
        }
    }
}

pub(crate) struct ParentHwndHandle(pub(crate) isize);

impl HasWindowHandle for ParentHwndHandle {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
        // SAFETY: The parent HWND outlives WebView construction and all child window operations.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

pub fn webview2_data_dir() -> PathBuf {
    app_data_dir().join("WebView2")
}

#[derive(Debug)]
pub struct DecodedFavicon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub enum WebEvent {
    TitleChanged {
        tab_id: i32,
        title: String,
    },
    SourceChanged {
        tab_id: i32,
        url: String,
        is_new_document: bool,
        can_go_back: bool,
        can_go_forward: bool,
    },
    HistoryChanged {
        tab_id: i32,
        url: String,
        can_go_back: bool,
        can_go_forward: bool,
    },
    NavigationStarting {
        tab_id: i32,
    },
    TwitchRouteIntercepted {
        tab_id: i32,
        route: sb_twitch::TwitchRoute,
        /// False when the page navigated there on its own.
        user_initiated: bool,
        /// Reached by back, forward or reload: the route takes the current history entry's place.
        traversal: bool,
    },
    NavigationCompleted {
        tab_id: i32,
        url: String,
        title: String,
        is_success: bool,
        committed: bool,
        can_go_back: bool,
        can_go_forward: bool,
    },
    NavigationFailed {
        tab_id: i32,
        url: String,
        message: String,
        can_go_back: bool,
        can_go_forward: bool,
    },
    NewWindowRequested {
        opener_tab_id: i32,
        uri: String,
        env: ICoreWebView2Environment,
        args: ICoreWebView2NewWindowRequestedEventArgs,
        deferral: DeferralGuard,
    },
    FaviconChanged {
        tab_id: i32,
        favicon: Option<DecodedFavicon>,
    },
    AudibleChanged {
        tab_id: i32,
        audible: bool,
    },
    ProcessFailed {
        tab_id: i32,
        browser_exited: bool,
        message: String,
    },
    HtmlFullscreenChanged {
        tab_id: i32,
        fullscreen: bool,
    },
    WindowCloseRequested {
        tab_id: i32,
    },
    SuspendCompleted {
        tab_id: i32,
        succeeded: bool,
    },
    ZoomFactorChanged {
        tab_id: i32,
        zoom_percent: i32,
    },
    DownloadStarting {
        tab_id: i32,
        operation: ICoreWebView2DownloadOperation,
        args: ICoreWebView2DownloadStartingEventArgs,
        deferral: DeferralGuard,
        uri: String,
        content_disposition: String,
        mime_type: String,
        default_result_path: String,
        total_bytes: Option<u64>,
    },
    GotFocus {
        tab_id: i32,
    },
    Shortcut {
        tab_id: i32,
        action: ShortcutAction,
    },
}

impl WebEvent {
    /// Tab that owns this event (always resolved in the window registry when handled).
    pub fn tab_id(&self) -> i32 {
        match self {
            Self::TitleChanged { tab_id, .. }
            | Self::SourceChanged { tab_id, .. }
            | Self::HistoryChanged { tab_id, .. }
            | Self::NavigationStarting { tab_id }
            | Self::TwitchRouteIntercepted { tab_id, .. }
            | Self::NavigationCompleted { tab_id, .. }
            | Self::NavigationFailed { tab_id, .. }
            | Self::NewWindowRequested {
                opener_tab_id: tab_id,
                ..
            }
            | Self::FaviconChanged { tab_id, .. }
            | Self::AudibleChanged { tab_id, .. }
            | Self::ProcessFailed { tab_id, .. }
            | Self::HtmlFullscreenChanged { tab_id, .. }
            | Self::WindowCloseRequested { tab_id }
            | Self::SuspendCompleted { tab_id, .. }
            | Self::ZoomFactorChanged { tab_id, .. }
            | Self::DownloadStarting { tab_id, .. }
            | Self::GotFocus { tab_id }
            | Self::Shortcut { tab_id, .. } => *tab_id,
        }
    }
}

/// RAII wrapper around an active `ICoreWebView2DownloadOperation` that guarantees all event
/// handlers are unregistered and COM pointers released when finished or dropped.
pub struct ActiveDownloadOp {
    op: ICoreWebView2DownloadOperation,
    bytes_token: i64,
    eta_token: i64,
    state_token: i64,
    detached: bool,
}

impl ActiveDownloadOp {
    pub fn attach(
        op: ICoreWebView2DownloadOperation,
        on_progress: impl Fn(u64, Option<u64>) + 'static,
        on_state: impl Fn(COREWEBVIEW2_DOWNLOAD_STATE, COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON, bool, u64, Option<u64>) + 'static,
    ) -> Result<Self, String> {
        let on_progress: Rc<dyn Fn(u64, Option<u64>)> = Rc::new(on_progress);
        let mut bytes_token = 0i64;
        let mut eta_token = 0i64;
        let mut state_token = 0i64;

        {
            let cb = Rc::clone(&on_progress);
            unsafe {
                op.add_BytesReceivedChanged(
                    &BytesReceivedChangedEventHandler::create(Box::new(move |dl, _| {
                        let Some(dl) = dl else { return Ok(()) };
                        let (rec, tot) = read_download_progress(&dl);
                        cb(rec, tot);
                        Ok(())
                    })),
                    &mut bytes_token,
                )
            }
            .map_err(|e| format!("add_BytesReceivedChanged failed: {e}"))?;
        }

        {
            let cb = Rc::clone(&on_progress);
            let _ = unsafe {
                op.add_EstimatedEndTimeChanged(
                    &EstimatedEndTimeChangedEventHandler::create(Box::new(move |dl, _| {
                        let Some(dl) = dl else { return Ok(()) };
                        let (rec, tot) = read_download_progress(&dl);
                        cb(rec, tot);
                        Ok(())
                    })),
                    &mut eta_token,
                )
            };
        }

        {
            unsafe {
                op.add_StateChanged(
                    &StateChangedEventHandler::create(Box::new(move |dl, _| {
                        let Some(dl) = dl else { return Ok(()) };
                        let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
                        let _ = dl.State(&mut st);
                        let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                        let _ = dl.InterruptReason(&mut reason);
                        let mut can_res = BOOL::default();
                        let _ = dl.CanResume(&mut can_res);
                        let (rec, tot) = read_download_progress(&dl);
                        on_state(st, reason, can_res.as_bool(), rec, tot);
                        Ok(())
                    })),
                    &mut state_token,
                )
            }
            .map_err(|e| format!("add_StateChanged failed: {e}"))?;
        }

        Ok(Self {
            op,
            bytes_token,
            eta_token,
            state_token,
            detached: false,
        })
    }

    pub fn pause(&self) {
        let _ = unsafe { self.op.Pause() };
    }

    pub fn resume(&self) {
        let _ = unsafe { self.op.Resume() };
    }

    pub fn cancel(&self) {
        let _ = unsafe { self.op.Cancel() };
    }

    pub fn raw_ptr(&self) -> usize {
        self.op.as_raw() as usize
    }

    pub fn query_state(
        &self,
    ) -> (
        COREWEBVIEW2_DOWNLOAD_STATE,
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
        bool,
        u64,
        Option<u64>,
    ) {
        let mut st = COREWEBVIEW2_DOWNLOAD_STATE::default();
        let _ = unsafe { self.op.State(&mut st) };
        let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
        let _ = unsafe { self.op.InterruptReason(&mut reason) };
        let mut can_res = BOOL::default();
        let _ = unsafe { self.op.CanResume(&mut can_res) };
        let (rec, tot) = read_download_progress(&self.op);
        (st, reason, can_res.as_bool(), rec, tot)
    }

    pub fn detach(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        unsafe {
            if self.bytes_token != 0 {
                let _ = self.op.remove_BytesReceivedChanged(self.bytes_token);
                self.bytes_token = 0;
            }
            if self.eta_token != 0 {
                let _ = self.op.remove_EstimatedEndTimeChanged(self.eta_token);
                self.eta_token = 0;
            }
            if self.state_token != 0 {
                let _ = self.op.remove_StateChanged(self.state_token);
                self.state_token = 0;
            }
        }
    }
}

impl Drop for ActiveDownloadOp {
    fn drop(&mut self) {
        self.detach();
    }
}

fn read_download_progress(dl: &ICoreWebView2DownloadOperation) -> (u64, Option<u64>) {
    let mut rec = 0i64;
    let _ = unsafe { dl.BytesReceived(&mut rec) };
    let mut tot = -1i64;
    let _ = unsafe { dl.TotalBytesToReceive(&mut tot) };
    let received = rec.max(0) as u64;
    let total = if tot > 0 { Some(tot as u64) } else { None };
    (received, total)
}

pub type WebEventCallback = Rc<dyn Fn(WebEvent)>;

pub struct WebTabCreateParams {
    pub tab_id: i32,
    pub parent_hwnd: isize,
    pub shared_env: Option<ICoreWebView2Environment>,
    /// Applied only when `shared_env` is `None` (WebView2 locks this per userDataFolder).
    pub extensions_enabled: bool,
    pub bounds: PhysicalBounds,
    pub visible: bool,
    pub focused: bool,
    pub muted: bool,
    pub adblock: Rc<AdblockRuntime>,
    /// True when `SIMPLEBROWSER_ADBLOCK=off` locked adblocking off for the whole session.
    pub adblock_env_disabled: bool,
    pub is_fullscreen: Rc<Cell<bool>>,
    pub twitch_force_web: bool,
    /// A window that a page opened in response to a user gesture.
    pub popup: bool,
    pub on_event: WebEventCallback,
    pub on_blocked_activity: Rc<dyn Fn()>,
}

#[derive(Default)]
struct TabScriptletState {
    generation: u64,
    registered_id: Option<String>,
    registered_key: Option<(String, [u8; 32])>,
}

fn sync_scriptlet_for_url(
    core: &ICoreWebView2,
    adblock: &AdblockRuntime,
    adblock_env_disabled: bool,
    state: &Rc<RefCell<TabScriptletState>>,
    url: &str,
) {
    let desired = if adblock_env_disabled || !adblock.is_site_active(url) {
        None
    } else {
        adblock
            .engine()
            .and_then(|e| e.scriptlet_for_url(url))
            .and_then(|s| wrap_scriptlet_for_host(url, &s))
    };
    let desired_key = desired.as_ref().map(|(h, _, hash)| (h.clone(), *hash));

    let (old_id, generation) = {
        let mut st = state.borrow_mut();
        if st.registered_key == desired_key {
            return;
        }
        st.generation = st.generation.wrapping_add(1);
        st.registered_key = desired_key;
        (st.registered_id.take(), st.generation)
    };

    if let Some(id) = old_id {
        let _ = unsafe { core.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(id)) };
    }

    if let Some((_, wrapped_js, _)) = desired {
        let core_cb = core.clone();
        let state_cb = Rc::clone(state);
        let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |hr, id_pw| {
                if hr.is_ok() {
                    let id = id_pw.to_string();
                    if !id.is_empty() {
                        let stale = {
                            let mut st = state_cb.borrow_mut();
                            if st.generation == generation {
                                st.registered_id = Some(id.clone());
                                false
                            } else {
                                true
                            }
                        };
                        if stale {
                            let _ = unsafe {
                                core_cb.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(id))
                            };
                        }
                    }
                }
                Ok(())
            },
        ));
        let _ = unsafe {
            core.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(wrapped_js), &handler)
        };
    }
}

pub struct WebTab {
    webview: WebView,
    /// Set when the tab is gone and only its download keeps this view alive.
    parked: Rc<Cell<bool>>,
    nav: Rc<RefCell<NavState>>,
    twitch_force_web: Rc<Cell<bool>>,
    /// The fullscreen flag of the window that holds the tab; swapped when the tab moves.
    fullscreen_flag: Rc<RefCell<Rc<Cell<bool>>>>,
    adblock: Rc<AdblockRuntime>,
    adblock_env_disabled: bool,
    scriptlet_state: Rc<RefCell<TabScriptletState>>,
}

impl WebTab {
    /// Creates a new WebView2 child tab WITHOUT an initial URL so a bad URL can never fail
    /// mid-construction and leak wry's container HWND. Call `navigate()` afterwards.
    ///
    /// IMPORTANT: Callers must NOT hold any `RefCell` borrow across this call because
    /// WebView2 creation pumps the Win32 message loop (`wait_with_pump`).
    pub fn create(params: WebTabCreateParams) -> Result<Self, String> {
        let data_dir = webview2_data_dir();
        fs::create_dir_all(&data_dir).map_err(|e| {
            format!(
                "Kunde inte skapa WebView2-datakatalog {}: {e}",
                data_dir.display()
            )
        })?;

        let mut context = WebContext::new(Some(data_dir));
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_bounds(params.bounds.to_wry_rect())
            .with_visible(params.visible)
            .with_focused(params.focused)
            .with_autoplay(false)
            .with_theme(Theme::Dark)
            .with_background_color((0x1e, 0x1f, 0x22, 0xff))
            .with_additional_browser_args(build_browser_args(params.muted));

        if let Some(env) = params.shared_env {
            builder = builder.with_environment(env);
        } else {
            builder = builder.with_browser_extensions_enabled(params.extensions_enabled);
        }

        let parent = ParentHwndHandle(params.parent_hwnd);
        let webview = builder
            .build_as_child(&parent)
            .map_err(|e| format!("Kunde inte starta WebView2-vyn: {e}"))?;

        let parked = Rc::new(Cell::new(false));
        let on_event: WebEventCallback = {
            let parked = Rc::clone(&parked);
            let inner = params.on_event;
            Rc::new(move |event| {
                // Downloads are still handled; everything else from a parked page is dropped.
                if !parked.get() || matches!(event, WebEvent::DownloadStarting { .. }) {
                    inner(event);
                }
            })
        };

        let tab = Self {
            webview,
            parked,
            nav: Rc::new(RefCell::new(NavState {
                gesture: NavGesture::new(params.popup),
                ..NavState::default()
            })),
            twitch_force_web: Rc::new(Cell::new(params.twitch_force_web)),
            fullscreen_flag: Rc::new(RefCell::new(params.is_fullscreen)),
            adblock: Rc::clone(&params.adblock),
            adblock_env_disabled: params.adblock_env_disabled,
            scriptlet_state: Rc::new(RefCell::new(TabScriptletState::default())),
        };

        if params.muted {
            let _ = tab.set_muted(true);
        }

        tab.attach_com_handlers(
            params.tab_id,
            Rc::clone(&tab.fullscreen_flag),
            Rc::clone(&tab.twitch_force_web),
            params.adblock,
            params.adblock_env_disabled,
            Rc::clone(&tab.scriptlet_state),
            on_event,
            params.on_blocked_activity,
        )?;

        Ok(tab)
    }

    pub fn set_twitch_force_web(&self, force: bool) {
        self.twitch_force_web.set(force);
    }

    /// Points Esc at the window the tab is in now.
    pub fn set_fullscreen_flag(&self, flag: Rc<Cell<bool>>) {
        *self.fullscreen_flag.borrow_mut() = flag;
    }

    pub fn blocked_count(&self) -> u32 {
        self.nav.borrow().blocked_count()
    }

    pub fn environment(&self) -> ICoreWebView2Environment {
        self.webview.environment()
    }

    pub fn core_webview(&self) -> ICoreWebView2 {
        self.webview.webview()
    }

    pub fn controller(&self) -> ICoreWebView2Controller {
        self.webview.controller()
    }

    pub fn browser_process_id(&self) -> Option<u32> {
        let mut pid = 0u32;
        unsafe { self.core_webview().BrowserProcessId(&mut pid) }.ok()?;
        Some(pid)
    }

    pub fn set_muted(&self, muted: bool) -> Result<(), String> {
        let core8: ICoreWebView2_8 = self
            .core_webview()
            .cast()
            .map_err(|e| format!("Failed to cast to ICoreWebView2_8: {e}"))?;
        unsafe { core8.SetIsMuted(muted) }.map_err(|e| format!("SetIsMuted failed: {e}"))
    }

    pub fn is_document_playing_audio(&self) -> bool {
        let Ok(core8) = self.core_webview().cast::<ICoreWebView2_8>() else {
            return false;
        };
        let mut playing = BOOL::default();
        if unsafe { core8.IsDocumentPlayingAudio(&mut playing) }.is_ok() {
            playing.as_bool()
        } else {
            false
        }
    }

    pub fn nav_state(&self) -> (String, bool, bool) {
        unsafe { read_nav_state(&self.core_webview()) }
    }

    pub fn navigate(&self, url: &str) -> Result<(), String> {
        sync_scriptlet_for_url(
            &self.core_webview(),
            &self.adblock,
            self.adblock_env_disabled,
            &self.scriptlet_state,
            url,
        );
        self.webview
            .load_url(url)
            .map_err(|e| format!("Kunde inte öppna {url}: {e}"))
    }

    pub fn go_back(&self) {
        self.nav.borrow_mut().request_traversal(Instant::now());
        let _ = unsafe { self.core_webview().GoBack() };
    }

    pub fn go_forward(&self) {
        self.nav.borrow_mut().request_traversal(Instant::now());
        let _ = unsafe { self.core_webview().GoForward() };
    }

    pub fn reload(&self) {
        let url = {
            let nav = self.nav.borrow();
            let committed = nav.committed();
            if !committed.is_empty() {
                committed.to_string()
            } else {
                nav.pending_url().to_string()
            }
        };
        if !url.is_empty() {
            sync_scriptlet_for_url(
                &self.core_webview(),
                &self.adblock,
                self.adblock_env_disabled,
                &self.scriptlet_state,
                &url,
            );
        }
        self.nav.borrow_mut().request_traversal(Instant::now());
        let _ = self.webview.reload();
    }

    pub fn stop(&self) {
        let _ = unsafe { self.core_webview().Stop() };
    }

    pub fn eval(&self, js: &str) -> Result<(), String> {
        self.webview
            .evaluate_script(js)
            .map_err(|e| format!("Failed to eval script: {e}"))
    }

    pub fn set_bounds(&self, bounds: PhysicalBounds) -> Result<(), String> {
        self.webview
            .set_bounds(bounds.to_wry_rect())
            .map_err(|e| format!("Failed to resize WebView2: {e}"))
    }

    pub fn set_visible(&self, visible: bool) -> Result<(), String> {
        self.webview
            .set_visible(visible)
            .map_err(|e| format!("Failed to change WebView2 visibility: {e}"))
    }

    pub fn focus(&self) {
        let _ = self.webview.focus();
    }

    pub fn zoom_factor(&self) -> f64 {
        let mut factor = 1.0_f64;
        if unsafe { self.controller().ZoomFactor(&mut factor) }.is_ok()
            && factor.is_finite()
            && factor > 0.0
        {
            factor
        } else {
            1.0
        }
    }

    pub fn set_zoom_factor(&self, factor: f64) -> f64 {
        let clamped = factor.clamp(0.25, 5.0);
        let _ = unsafe { self.controller().SetZoomFactor(clamped) };
        self.zoom_factor()
    }

    pub fn show_print_ui(&self) -> Result<(), String> {
        if let Ok(core16) = self.core_webview().cast::<ICoreWebView2_16>()
            && unsafe { core16.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_BROWSER) }.is_ok()
        {
            return Ok(());
        }
        self.eval("window.print();")
    }

    /// Hides and silences the view and stops it reporting to the app. With `leave_page` the page
    /// itself is unloaded too; a download already started is not affected by that.
    pub fn park(&self, leave_page: bool) {
        self.parked.set(true);
        let _ = self.set_visible(false);
        let _ = self.set_muted(true);
        self.set_memory_usage_low(false);
        if leave_page {
            let _ = self.navigate("about:blank");
        }
    }

    /// Moves this WebView2 child container under another top-level window HWND (used when a
    /// closing window hands off a parked download or hidden profile view to a surviving window).
    pub fn reparent(&self, parent_hwnd: isize) -> Result<(), String> {
        self.webview
            .reparent(parent_hwnd)
            .map_err(|e| format!("Failed to reparent WebView2: {e}"))
    }

    /// Clears WebView2 profile browsing data (cookies/site data and/or cache).
    /// `start_unix_secs == None` clears all time; `Some(start)` clears `[start, now]`.
    pub fn clear_browsing_data(
        &self,
        history: bool,
        cookies: bool,
        cache: bool,
        start_unix_secs: Option<i64>,
        on_done: impl FnOnce(Result<(), String>) + 'static,
    ) -> Result<(), String> {
        let mut kinds_bits = 0i32;
        if history {
            kinds_bits |= COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY.0;
        }
        if cookies {
            kinds_bits |= COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_FILE_SYSTEMS.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_INDEXED_DB.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_LOCAL_STORAGE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_WEB_SQL.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_SERVICE_WORKERS.0;
        }
        if cache {
            kinds_bits |= COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE.0;
        }
        if kinds_bits == 0 {
            on_done(Ok(()));
            return Ok(());
        }
        let kinds = COREWEBVIEW2_BROWSING_DATA_KINDS(kinds_bits);
        let core13: ICoreWebView2_13 = self
            .core_webview()
            .cast()
            .map_err(|e| format!("ICoreWebView2_13 saknas: {e}"))?;
        let profile = unsafe { core13.Profile() }
            .map_err(|e| format!("Kunde inte hämta WebView2-profil: {e}"))?;
        let profile2: ICoreWebView2Profile2 = profile
            .cast()
            .map_err(|e| format!("ICoreWebView2Profile2 saknas: {e}"))?;
        let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |hr| {
            let res = hr.map_err(|e| format!("Rensning av webbdata misslyckades: {e}"));
            on_done(res);
            Ok(())
        }));
        match start_unix_secs {
            Some(start) => {
                let end = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                unsafe {
                    profile2.ClearBrowsingDataInTimeRange(kinds, start.max(0) as f64, end, &handler)
                }
                .map_err(|e| format!("ClearBrowsingDataInTimeRange misslyckades: {e}"))
            }
            None => unsafe { profile2.ClearBrowsingData(kinds, &handler) }
                .map_err(|e| format!("ClearBrowsingData misslyckades: {e}")),
        }
    }

    /// Opens WebView2's built-in find bar via `ICoreWebView2_28::Find` when available.
    pub fn open_find_bar(&self) -> Result<(), String> {
        let core28: ICoreWebView2_28 = self
            .core_webview()
            .cast()
            .map_err(|e| format!("ICoreWebView2_28 saknas: {e}"))?;
        let env15: ICoreWebView2Environment15 = self
            .environment()
            .cast()
            .map_err(|e| format!("ICoreWebView2Environment15 saknas: {e}"))?;
        let find = unsafe { core28.Find() }.map_err(|e| format!("Find() misslyckades: {e}"))?;
        let opts = unsafe { env15.CreateFindOptions() }
            .map_err(|e| format!("CreateFindOptions misslyckades: {e}"))?;
        unsafe {
            let _ = opts.SetSuppressDefaultFindDialog(false);
            let _ = opts.SetShouldHighlightAllMatches(true);
            let _ = opts.SetFindTerm(w!(""));
            let handler = FindStartCompletedHandler::create(Box::new(|_hr| Ok(())));
            find.Start(&opts, &handler)
        }
        .map_err(|e| format!("Find.Start misslyckades: {e}"))
    }

    pub fn notify_parent_position_changed(&self) {
        let _ = unsafe { self.controller().NotifyParentWindowPositionChanged() };
    }

    pub fn set_memory_usage_low(&self, low: bool) {
        let level = if low {
            MemoryUsageLevel::Low
        } else {
            MemoryUsageLevel::Normal
        };
        let _ = self.webview.set_memory_usage_level(level);
    }

    pub fn try_suspend(&self, tab_id: i32, on_event: WebEventCallback) -> bool {
        let Ok(core3) = self.core_webview().cast::<ICoreWebView2_3>() else {
            return false;
        };
        let handler = TrySuspendCompletedHandler::create(Box::new(move |hr, is_successful| {
            on_event(WebEvent::SuspendCompleted {
                tab_id,
                succeeded: hr.is_ok() && is_successful,
            });
            Ok(())
        }));
        unsafe { core3.TrySuspend(&handler) }.is_ok()
    }

    pub fn resume(&self) {
        if let Ok(core3) = self.core_webview().cast::<ICoreWebView2_3>() {
            let _ = unsafe { core3.Resume() };
        }
    }

    pub fn is_suspended(&self) -> bool {
        let Ok(core3) = self.core_webview().cast::<ICoreWebView2_3>() else {
            return false;
        };
        let mut suspended = BOOL::default();
        if unsafe { core3.IsSuspended(&mut suspended) }.is_ok() {
            suspended.as_bool()
        } else {
            false
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_com_handlers(
        &self,
        tab_id: i32,
        is_fullscreen: Rc<RefCell<Rc<Cell<bool>>>>,
        twitch_force_web: Rc<Cell<bool>>,
        adblock: Rc<AdblockRuntime>,
        adblock_env_disabled: bool,
        scriptlet_state: Rc<RefCell<TabScriptletState>>,
        on_event: WebEventCallback,
        on_blocked_activity: Rc<dyn Fn()>,
    ) -> Result<(), String> {
        let core = self.core_webview();
        let controller = self.controller();
        let env = self.environment();
        let mut token = 0i64;
        let nav = Rc::clone(&self.nav);

        // 1. Document title changed
        {
            let on_event = Rc::clone(&on_event);
            unsafe {
                core.add_DocumentTitleChanged(
                    &DocumentTitleChangedEventHandler::create(Box::new(move |wv, _| {
                        let Some(wv) = wv else { return Ok(()) };
                        let mut pwstr = PWSTR::null();
                        if wv.DocumentTitle(&mut pwstr).is_ok() {
                            let title = take_pwstr(pwstr);
                            on_event(WebEvent::TitleChanged { tab_id, title });
                        }
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_DocumentTitleChanged failed: {e}"))?;
        }

        // 2. Source changed (URL updates, including SPA history.pushState)
        {
            let on_event = Rc::clone(&on_event);
            let nav = Rc::clone(&nav);
            let on_blocked_activity = Rc::clone(&on_blocked_activity);
            unsafe {
                core.add_SourceChanged(
                    &SourceChangedEventHandler::create(Box::new(move |wv, args| {
                        let Some(wv) = wv else { return Ok(()) };
                        let (url, can_go_back, can_go_forward) = read_nav_state(&wv);
                        let mut new_document = BOOL::default();
                        if let Some(args) = args {
                            let _ = args.IsNewDocument(&mut new_document);
                        }
                        nav.borrow_mut()
                            .source_changed(&url, new_document.as_bool());
                        on_blocked_activity();
                        on_event(WebEvent::SourceChanged {
                            tab_id,
                            url,
                            is_new_document: new_document.as_bool(),
                            can_go_back,
                            can_go_forward,
                        });
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_SourceChanged failed: {e}"))?;
        }

        // 3. History changed (back/forward availability)
        {
            let on_event = Rc::clone(&on_event);
            unsafe {
                core.add_HistoryChanged(
                    &HistoryChangedEventHandler::create(Box::new(move |wv, _| {
                        let Some(wv) = wv else { return Ok(()) };
                        let (url, can_go_back, can_go_forward) = read_nav_state(&wv);
                        on_event(WebEvent::HistoryChanged {
                            tab_id,
                            url,
                            can_go_back,
                            can_go_forward,
                        });
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_HistoryChanged failed: {e}"))?;
        }

        let latest_nav_id = Rc::new(Cell::new(0u64));
        let download_started = Rc::new(Cell::new(false));

        // 4. Navigation starting (loading = true; block page-initiated `simple:` navigations;
        //    intercept main-frame Twitch routes unless tab is pinned to web mode)
        {
            let on_event = Rc::clone(&on_event);
            let latest_nav_id = Rc::clone(&latest_nav_id);
            let nav = Rc::clone(&nav);
            let download_started = Rc::clone(&download_started);
            let twitch_force_web = Rc::clone(&twitch_force_web);
            let adblock = Rc::clone(&adblock);
            let scriptlet_state = Rc::clone(&scriptlet_state);
            unsafe {
                core.add_NavigationStarting(
                    &NavigationStartingEventHandler::create(Box::new(move |wv, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut pwstr = PWSTR::null();
                        let mut url = if args.Uri(&mut pwstr).is_ok() {
                            take_pwstr(pwstr)
                        } else {
                            String::new()
                        };
                        if is_simple_scheme(&url) {
                            let _ = args.SetCancel(true);
                            return Ok(());
                        }
                        // The Twitch login's redirect carries the token: it is stopped before
                        // anything is requested or remembered. Login tabs only.
                        if crate::twitch_account::take_redirect(tab_id, &mut url) {
                            let _ = args.SetCancel(true);
                            return Ok(());
                        }
                        let mut nav_id = 0u64;
                        let _ = args.NavigationId(&mut nav_id);
                        let mut initiated = BOOL::default();
                        let _ = args.IsUserInitiated(&mut initiated);
                        let mut redirected = BOOL::default();
                        let _ = args.IsRedirected(&mut redirected);
                        let (user_initiated, traversal) = {
                            let mut nav = nav.borrow_mut();
                            let traversal = nav.take_traversal(Instant::now());
                            let user_initiated = nav.gesture.navigation_starting(
                                nav_id,
                                &url,
                                initiated.as_bool(),
                                redirected.as_bool(),
                                traversal,
                            );
                            (user_initiated, nav.gesture.is_traversal())
                        };
                        if !twitch_force_web.get()
                            && !crate::twitch_login::is_login_tab(tab_id)
                            && let crate::router::RouteTarget::Native(route) =
                                crate::router::resolve(&url)
                        {
                            let _ = args.SetCancel(true);
                            on_event(WebEvent::TwitchRouteIntercepted {
                                tab_id,
                                route,
                                user_initiated,
                                traversal,
                            });
                            return Ok(());
                        }
                        latest_nav_id.set(nav_id);
                        download_started.set(false);
                        nav.borrow_mut().navigation_starting(nav_id, &url);
                        if !adblock_env_disabled
                            && let Some(wv) = wv
                        {
                            sync_scriptlet_for_url(
                                &wv,
                                &adblock,
                                adblock_env_disabled,
                                &scriptlet_state,
                                &url,
                            );
                        }
                        on_event(WebEvent::NavigationStarting { tab_id });
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_NavigationStarting failed: {e}"))?;
        }

        // 4a. Content loading: the new document has committed. Registered before the cosmetic
        // handlers so they see the new URL.
        {
            let nav = Rc::clone(&nav);
            let on_blocked_activity = Rc::clone(&on_blocked_activity);
            unsafe {
                core.add_ContentLoading(
                    &ContentLoadingEventHandler::create(Box::new(move |wv, args| {
                        let (Some(wv), Some(args)) = (wv, args) else {
                            return Ok(());
                        };
                        let mut nav_id = 0u64;
                        let _ = args.NavigationId(&mut nav_id);
                        let (url, _, _) = read_nav_state(&wv);
                        nav.borrow_mut().content_loading(nav_id, &url);
                        on_blocked_activity();
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_ContentLoading failed: {e}"))?;
        }

        // 4b. Download starting (ICoreWebView2_4): suppress WebView2's own bubble (SetHandled)
        //     except for programs (see below) and hand the deferred download operation to SimpleBrowser's own download manager.
        if let Ok(core4) = core.cast::<ICoreWebView2_4>() {
            let download_started = Rc::clone(&download_started);
            let on_event = Rc::clone(&on_event);
            let _ = unsafe {
                core4.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            download_started.set(true);
                            let Some(args) = args else { return };
                            let Ok(operation) = args.DownloadOperation() else {
                                let _ = args.SetCancel(true);
                                return;
                            };
                            let mut pw = PWSTR::null();
                            let uri = if operation.Uri(&mut pw).is_ok() {
                                take_pwstr(pw)
                            } else {
                                String::new()
                            };
                            let mut pw = PWSTR::null();
                            let content_disposition =
                                if operation.ContentDisposition(&mut pw).is_ok() {
                                    take_pwstr(pw)
                                } else {
                                    String::new()
                                };
                            let mut pw = PWSTR::null();
                            let mime_type = if operation.MimeType(&mut pw).is_ok() {
                                take_pwstr(pw)
                            } else {
                                String::new()
                            };
                            let mut pw = PWSTR::null();
                            let default_result_path = if args.ResultFilePath(&mut pw).is_ok() {
                                take_pwstr(pw)
                            } else {
                                String::new()
                            };
                            // SmartScreen holds an uncommon program until the user answers it, and
                            // only WebView2's own dialog can take that answer. So the dialog is
                            // hidden for every other file, never for one that can run code.
                            let name = crate::downloads::choose_download_filename(
                                &content_disposition,
                                &default_result_path,
                                &uri,
                            );
                            let _ = args
                                .SetHandled(!crate::downloads::is_dangerous_download(&name));

                            let mut total_raw = -1i64;
                            let _ = operation.TotalBytesToReceive(&mut total_raw);
                            let total_bytes = if total_raw > 0 {
                                Some(total_raw as u64)
                            } else {
                                None
                            };

                            if let Ok(deferral) = args.GetDeferral() {
                                on_event(WebEvent::DownloadStarting {
                                    tab_id,
                                    operation,
                                    args,
                                    deferral: DeferralGuard::new(deferral),
                                    uri,
                                    content_disposition,
                                    mime_type,
                                    default_result_path,
                                    total_bytes,
                                });
                            }
                        }));
                        Ok(())
                    })),
                    &mut token,
                )
            };

            // 4c. Block subframes/iframes from ever navigating to internal `simple:` pages.
            let _ = unsafe {
                core4.add_FrameCreated(
                    &FrameCreatedEventHandler::create(Box::new(move |_, args| {
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            let Some(args) = args else { return };
                            let Ok(frame) = args.Frame() else { return };
                            let Ok(frame2) = frame.cast::<ICoreWebView2Frame2>() else {
                                return;
                            };
                            let mut ft = 0i64;
                            let _ = frame2.add_NavigationStarting(
                                &FrameNavigationStartingEventHandler::create(Box::new(
                                    move |_, nav_args| {
                                        if let Some(nav_args) = nav_args {
                                            let mut pw = PWSTR::null();
                                            if nav_args.Uri(&mut pw).is_ok() {
                                                let uri = take_pwstr(pw);
                                                if is_simple_scheme(&uri) {
                                                    let _ = nav_args.SetCancel(true);
                                                }
                                            }
                                        }
                                        Ok(())
                                    },
                                )),
                                &mut ft,
                            );
                        }));
                        Ok(())
                    })),
                    &mut token,
                )
            };
        }

        // 5. Navigation completed (loading = false, or Swedish error page on real failure)
        {
            let on_event = Rc::clone(&on_event);
            let latest_nav_id = Rc::clone(&latest_nav_id);
            let nav = Rc::clone(&nav);
            let download_started = Rc::clone(&download_started);
            unsafe {
                core.add_NavigationCompleted(
                    &NavigationCompletedEventHandler::create(Box::new(move |wv, args| {
                        let Some(wv) = wv else { return Ok(()) };
                        let mut nav_id = 0u64;
                        let mut is_success = BOOL(1);
                        let mut err = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        let mut http_status = 0i32;
                        if let Some(args) = args {
                            let _ = args.NavigationId(&mut nav_id);
                            let _ = args.IsSuccess(&mut is_success);
                            let _ = args.WebErrorStatus(&mut err);
                            if let Ok(args2) =
                                args.cast::<ICoreWebView2NavigationCompletedEventArgs2>()
                            {
                                let _ = args2.HttpStatusCode(&mut http_status);
                            }
                        }
                        let (url, can_go_back, can_go_forward) = read_nav_state(&wv);
                        let attempted_url = nav.borrow().started_url().to_string();
                        let committed = nav.borrow().is_nav_committed(nav_id);
                        nav.borrow_mut().navigation_completed(nav_id);

                        if !is_success.as_bool() {
                            let superseded =
                                nav_id != 0 && latest_nav_id.get() != 0 && nav_id != latest_nav_id.get();
                            let was_download = download_started.replace(false);
                            if !superseded && !was_download {
                                let failed_url = if !url.is_empty() && url != "about:blank" {
                                    url.clone()
                                } else {
                                    attempted_url
                                };
                                if let Some(message) =
                                    format_navigation_error_sv(err, http_status, &failed_url)
                                {
                                    on_event(WebEvent::NavigationFailed {
                                        tab_id,
                                        url: failed_url,
                                        message,
                                        can_go_back,
                                        can_go_forward,
                                    });
                                    return Ok(());
                                }
                            }
                        } else {
                            download_started.set(false);
                        }

                        let mut title_pwstr = PWSTR::null();
                        let title = if wv.DocumentTitle(&mut title_pwstr).is_ok() {
                            take_pwstr(title_pwstr)
                        } else {
                            String::new()
                        };
                        on_event(WebEvent::NavigationCompleted {
                            tab_id,
                            url,
                            title,
                            is_success: is_success.as_bool(),
                            committed,
                            can_go_back,
                            can_go_forward,
                        });
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_NavigationCompleted failed: {e}"))?;
        }

        // 6. Favicon changed (ICoreWebView2_15 -> PNG stream decoded to RGBA8)
        if let Ok(core15) = core.cast::<ICoreWebView2_15>() {
            let on_event = Rc::clone(&on_event);
            let _ = unsafe {
                core15.add_FaviconChanged(
                    &FaviconChangedEventHandler::create(Box::new(move |wv, _| {
                        let Some(wv) = wv else { return Ok(()) };
                        let Ok(wv15) = wv.cast::<ICoreWebView2_15>() else {
                            return Ok(());
                        };
                        let on_event = Rc::clone(&on_event);
                        let _ = wv15.GetFavicon(
                            COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG,
                            &GetFaviconCompletedHandler::create(Box::new(move |hr, stream| {
                                let favicon = if hr.is_ok() {
                                    stream.and_then(decode_favicon_stream)
                                } else {
                                    None
                                };
                                on_event(WebEvent::FaviconChanged { tab_id, favicon });
                                Ok(())
                            })),
                        );
                        Ok(())
                    })),
                    &mut token,
                )
            };
        }

        // 7. Document playing audio changed (ICoreWebView2_8)
        if let Ok(core8) = core.cast::<ICoreWebView2_8>() {
            let on_event = Rc::clone(&on_event);
            let _ = unsafe {
                core8.add_IsDocumentPlayingAudioChanged(
                    &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |wv, _| {
                        let Some(wv) = wv else { return Ok(()) };
                        let Ok(wv8) = wv.cast::<ICoreWebView2_8>() else {
                            return Ok(());
                        };
                        let mut playing = BOOL::default();
                        if wv8.IsDocumentPlayingAudio(&mut playing).is_ok() {
                            on_event(WebEvent::AudibleChanged {
                                tab_id,
                                audible: playing.as_bool(),
                            });
                        }
                        Ok(())
                    })),
                    &mut token,
                )
            };
        }

        // 8. Process failed (only dead renderer or browser process triggers error page)
        {
            let on_event = Rc::clone(&on_event);
            unsafe {
                core.add_ProcessFailed(
                    &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                        if args.ProcessFailedKind(&mut kind).is_ok()
                            && let Some((browser_exited, message)) = classify_process_failed(kind)
                        {
                            on_event(WebEvent::ProcessFailed {
                                tab_id,
                                browser_exited,
                                message: message.to_string(),
                            });
                        }
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_ProcessFailed failed: {e}"))?;
        }

        // 8b. NewWindowRequested (check IsUserInitiated & disallow simple:// / dangerous URIs,
        // then apply `$popup` adblock rules if blocking is active for the opener site).
        {
            let on_event = Rc::clone(&on_event);
            let env = env.clone();
            let adblock_for_popup = Rc::clone(&adblock);
            let nav_for_popup = Rc::clone(&nav);
            let on_blocked_for_popup = Rc::clone(&on_blocked_activity);
            unsafe {
                core.add_NewWindowRequested(
                    &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            let Some(args) = args else { return };
                            let _ = args.SetHandled(true);

                            let mut initiated = BOOL::default();
                            let is_user_initiated = args
                                .IsUserInitiated(&mut initiated)
                                .is_ok()
                                && initiated.as_bool();

                            let mut pwstr = PWSTR::null();
                            let uri = if args.Uri(&mut pwstr).is_ok() {
                                take_pwstr(pwstr)
                            } else {
                                String::new()
                            };

                            if decide_popup(&uri, is_user_initiated, true) == PopupDecision::Deny {
                                return;
                            }

                            if adblock_for_popup.is_enabled() {
                                let opener_url = nav_for_popup.borrow().committed().to_string();
                                if adblock_for_popup.is_site_active(&opener_url)
                                    && let Some(engine) = adblock_for_popup.engine()
                                    && engine.should_block_popup(&uri, &opener_url)
                                {
                                    nav_for_popup.borrow_mut().count_blocked(false);
                                    on_blocked_for_popup();
                                    return;
                                }
                            }

                            if let Ok(deferral) = args.GetDeferral() {
                                on_event(WebEvent::NewWindowRequested {
                                    opener_tab_id: tab_id,
                                    uri,
                                    env: env.clone(),
                                    args,
                                    deferral: DeferralGuard::new(deferral),
                                });
                            }
                        }));
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_NewWindowRequested failed: {e}"))?;
        }

        // 9. HTML fullscreen element changed (video fullscreen)
        {
            let on_event = Rc::clone(&on_event);
            unsafe {
                core.add_ContainsFullScreenElementChanged(
                    &ContainsFullScreenElementChangedEventHandler::create(Box::new(
                        move |wv, _| {
                            let Some(wv) = wv else { return Ok(()) };
                            let mut fs = BOOL::default();
                            if wv.ContainsFullScreenElement(&mut fs).is_ok() {
                                on_event(WebEvent::HtmlFullscreenChanged {
                                    tab_id,
                                    fullscreen: fs.as_bool(),
                                });
                            }
                            Ok(())
                        },
                    )),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_ContainsFullScreenElementChanged failed: {e}"))?;
        }

        // 10. WindowCloseRequested (`window.close()` from JS)
        {
            let on_event = Rc::clone(&on_event);
            unsafe {
                core.add_WindowCloseRequested(
                    &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                        on_event(WebEvent::WindowCloseRequested { tab_id });
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_WindowCloseRequested failed: {e}"))?;
        }

        // 11. AcceleratorKeyPressed (browser shortcuts while WebView2 has focus)
        {
            let on_event = Rc::clone(&on_event);
            let is_fullscreen = Rc::clone(&is_fullscreen);
            unsafe {
                controller.add_AcceleratorKeyPressed(
                    &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                        const VK_ESCAPE: u32 = 0x1B;
                        let Some(args) = args else { return Ok(()) };
                        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                        args.KeyEventKind(&mut kind)?;
                        if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                            && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                        {
                            return Ok(());
                        }
                        let mut vk = 0u32;
                        args.VirtualKey(&mut vk)?;
                        let mut phys = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
                        let _ = args.PhysicalKeyStatus(&mut phys);

                        let ctrl = GetKeyState(i32::from(VK_CONTROL.0)) < 0;
                        let shift = GetKeyState(i32::from(VK_SHIFT.0)) < 0;
                        let alt =
                            GetKeyState(i32::from(VK_MENU.0)) < 0 || phys.IsMenuKeyDown.as_bool();

                        if vk == VK_ESCAPE && !ctrl && !shift && !alt && is_fullscreen.borrow().get() {
                            args.SetHandled(true)?;
                            on_event(WebEvent::Shortcut {
                                tab_id,
                                action: ShortcutAction::ExitFullscreen,
                            });
                            return Ok(());
                        }

                        if let Some(action) = match_win32_shortcut(vk, ctrl, shift, alt) {
                            args.SetHandled(true)?;
                            on_event(WebEvent::Shortcut { tab_id, action });
                        }
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_AcceleratorKeyPressed failed: {e}"))?;
        }

        // 12. GotFocus (user clicked into web page -> leave address bar editing state)
        {
            let on_event = Rc::clone(&on_event);
            let _ = unsafe {
                controller.add_GotFocus(
                    &FocusChangedEventHandler::create(Box::new(move |_, _| {
                        on_event(WebEvent::GotFocus { tab_id });
                        Ok(())
                    })),
                    &mut token,
                )
            };
        }

        // 12b. ZoomFactorChanged (keep menu zoom percentage synced with Ctrl+scroll / WebView2 zoom)
        {
            let on_event = Rc::clone(&on_event);
            let _ = unsafe {
                controller.add_ZoomFactorChanged(
                    &ZoomFactorChangedEventHandler::create(Box::new(move |ctrl, _| {
                        let Some(ctrl) = ctrl else { return Ok(()) };
                        let mut z = 1.0_f64;
                        if ctrl.ZoomFactor(&mut z).is_ok() && z.is_finite() && z > 0.0 {
                            let zoom_percent = (z * 100.0).round() as i32;
                            on_event(WebEvent::ZoomFactorChanged {
                                tab_id,
                                zoom_percent,
                            });
                        }
                        Ok(())
                    })),
                    &mut token,
                )
            };
        }

        // 13. Adblock: WebResourceRequested (with source kinds, $redirect, CORS-safe responses)
        //     + Isolated-World CDP cosmetic filtering (site-specific + generic class/id hiding).
        //     Attached whenever adblock is not locked off by env so global on/off toggles in
        //     Settings take effect for already-open tabs after reload.
        if !adblock_env_disabled {
            let used_source_kinds = if let Ok(core22) = core.cast::<ICoreWebView2_22>() {
                unsafe {
                    core22.AddWebResourceRequestedFilterWithRequestSourceKinds(
                        w!("*"),
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
                    )
                }
                .is_ok()
            } else {
                false
            };

            if !used_source_kinds {
                unsafe {
                    core.AddWebResourceRequestedFilter(
                        w!("*"),
                        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                    )
                }
                .map_err(|e| format!("AddWebResourceRequestedFilter failed: {e}"))?;
            }

            let adblock_for_req = Rc::clone(&adblock);
            let nav_for_req = Rc::clone(&nav);
            let on_blocked_for_req = Rc::clone(&on_blocked_activity);
            let env_for_req = env.clone();
            unsafe {
                core.add_WebResourceRequested(
                    &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            if !adblock_for_req.is_enabled() {
                                return;
                            }
                            let Some(args) = args else { return };
                            let Ok(req) = args.Request() else { return };
                            let mut uri_pw = PWSTR::null();
                            let url = if req.Uri(&mut uri_pw).is_ok() {
                                take_pwstr(uri_pw)
                            } else {
                                return;
                            };
                            if !url.starts_with("http://")
                                && !url.starts_with("https://")
                                && !url.starts_with("ws://")
                                && !url.starts_with("wss://")
                            {
                                return;
                            }

                            let mut ctx = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                            let _ = args.ResourceContext(&mut ctx);

                            let headers_obj = req.Headers().ok();
                            let header = |name| {
                                headers_obj
                                    .as_ref()
                                    .and_then(|h| get_request_header(h, name))
                            };
                            let sec_fetch_dest = header(w!("Sec-Fetch-Dest"));
                            let origin = header(w!("Origin"));
                            let referer = header(w!("Referer"));

                            // Worker requests may be raised on any tab's WebView, so this tab's
                            // URL says nothing about them.
                            let mut kind = COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS::default();
                            if let Ok(args2) =
                                args.cast::<ICoreWebView2WebResourceRequestedEventArgs2>()
                            {
                                let _ = args2.RequestedSourceKind(&mut kind);
                            }
                            let is_worker = kind
                                == COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SERVICE_WORKER
                                || kind
                                    == COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_SHARED_WORKER;

                            // Subresources belong to the committed page: WebView2 reports the commit
                            // before the new document's first request. Only the main document
                            // request is judged by the pending URL, which is its own.
                            // (source page, is main document, count here)
                            let (source_url, is_main_doc, count) = if is_worker {
                                let Some(from) =
                                    request_source(origin.as_deref(), referer.as_deref())
                                else {
                                    return;
                                };
                                let here = same_site(&from, nav_for_req.borrow().committed());
                                (from, false, here)
                            } else {
                                let nav = nav_for_req.borrow();
                                let is_main_doc = is_main_document_request(
                                    ctx,
                                    sec_fetch_dest.as_deref(),
                                    &url,
                                    nav.pending_url(),
                                    nav.committed(),
                                );
                                let from = if is_main_doc || nav.committed().is_empty() {
                                    url.clone()
                                } else {
                                    nav.committed().to_string()
                                };
                                (from, is_main_doc, true)
                            };

                            if !adblock_for_req.is_site_active(&source_url) {
                                return;
                            }
                            let Some(engine) = adblock_for_req.engine() else {
                                return;
                            };

                            let req_type =
                                map_resource_context(ctx, is_main_doc, sec_fetch_dest.as_deref());
                            let mut method_pw = PWSTR::null();
                            let method = if req.Method(&mut method_pw).is_ok() {
                                take_pwstr(method_pw)
                            } else {
                                "GET".to_string()
                            };

                            let record_block = || {
                                if count {
                                    nav_for_req.borrow_mut().count_blocked(is_main_doc);
                                    on_blocked_for_req();
                                }
                            };

                            match engine.check_network_request(&url, &source_url, req_type, &method)
                            {
                                NetworkDecision::Allow => {}
                                NetworkDecision::Block => {
                                    let resp_headers = build_cors_headers(
                                        "text/plain",
                                        origin.as_deref(),
                                        false,
                                    );
                                    if let Ok(resp) = env_for_req.CreateWebResourceResponse(
                                        None,
                                        403,
                                        w!("Blocked"),
                                        &HSTRING::from(resp_headers),
                                    ) {
                                        let _ = args.SetResponse(&resp);
                                        record_block();
                                    }
                                }
                                NetworkDecision::Redirect { mime, body } => {
                                    let stream = SHCreateMemStream(Some(&body));
                                    let resp_headers =
                                        build_cors_headers(&mime, origin.as_deref(), true);
                                    if let Ok(resp) = env_for_req.CreateWebResourceResponse(
                                        stream.as_ref(),
                                        200,
                                        w!("OK"),
                                        &HSTRING::from(resp_headers),
                                    ) {
                                        let _ = args.SetResponse(&resp);
                                        record_block();
                                    }
                                }
                            }
                        }));
                        Ok(())
                    })),
                    &mut token,
                )
            }
            .map_err(|e| format!("add_WebResourceRequested failed: {e}"))?;

            attach_cosmetic_handlers(&core, Rc::clone(&adblock), Rc::clone(&nav));
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// WebView2 Browser Extensions (`ICoreWebView2Profile7`)
// ---------------------------------------------------------------------------

/// Live extension metadata returned by WebView2's `ICoreWebView2Profile7`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebViewExtensionInfo {
    pub id: String,
    pub name: String,
    pub enabled: bool,
}

fn read_extension_info(ext: &ICoreWebView2BrowserExtension) -> Result<WebViewExtensionInfo, String> {
    unsafe {
        let mut id_pw = PWSTR::null();
        ext.Id(&mut id_pw)
            .map_err(|e| format!("Kunde inte läsa tilläggets ID: {e}"))?;
        let id = take_pwstr(id_pw);

        let mut name_pw = PWSTR::null();
        ext.Name(&mut name_pw)
            .map_err(|e| format!("Kunde inte läsa tilläggets namn: {e}"))?;
        let name = take_pwstr(name_pw);

        let mut enabled = BOOL::from(false);
        ext.IsEnabled(&mut enabled)
            .map_err(|e| format!("Kunde inte läsa tilläggets status: {e}"))?;

        Ok(WebViewExtensionInfo {
            id,
            name,
            enabled: enabled.as_bool(),
        })
    }
}

fn profile7(core: &ICoreWebView2) -> Result<ICoreWebView2Profile7, String> {
    let core13: ICoreWebView2_13 = core
        .cast()
        .map_err(|e| format!("ICoreWebView2_13 saknas: {e}"))?;
    let profile = unsafe { core13.Profile() }
        .map_err(|e| format!("Kunde inte hämta WebView2-profil: {e}"))?;
    profile
        .cast()
        .map_err(|e| format!("ICoreWebView2Profile7 saknas (tillägg stöds ej av runtime): {e}"))
}

pub fn get_browser_extensions(
    core: &ICoreWebView2,
    on_done: Box<dyn FnOnce(Result<Vec<WebViewExtensionInfo>, String>)>,
) {
    let profile = match profile7(core) {
        Ok(p) => p,
        Err(e) => {
            on_done(Err(e));
            return;
        }
    };
    let on_done = Rc::new(RefCell::new(Some(on_done)));
    let on_done_cb = Rc::clone(&on_done);
    let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |hr, list| {
        let Some(cb) = on_done_cb.borrow_mut().take() else {
            return Ok(());
        };
        let res = (|| -> Result<Vec<WebViewExtensionInfo>, String> {
            hr.map_err(|e| format!("Kunde inte hämta tillägg: {e}"))?;
            let Some(list) = list else {
                return Ok(Vec::new());
            };
            let mut count = 0u32;
            unsafe { list.Count(&mut count) }
                .map_err(|e| format!("Kunde inte läsa antal tillägg: {e}"))?;
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let ext = unsafe { list.GetValueAtIndex(i) }
                    .map_err(|e| format!("Kunde inte läsa tillägg {i}: {e}"))?;
                out.push(read_extension_info(&ext)?);
            }
            Ok(out)
        })();
        cb(res);
        Ok(())
    }));
    if let Err(e) = unsafe { profile.GetBrowserExtensions(&handler) }
        && let Some(cb) = on_done.borrow_mut().take()
    {
        cb(Err(format!("GetBrowserExtensions misslyckades: {e}")));
    }
}

pub fn add_browser_extension(
    core: &ICoreWebView2,
    folder_path: &std::path::Path,
    on_done: Box<dyn FnOnce(Result<WebViewExtensionInfo, String>)>,
) {
    let profile = match profile7(core) {
        Ok(p) => p,
        Err(e) => {
            on_done(Err(e));
            return;
        }
    };
    let folder_h = HSTRING::from(folder_path.as_os_str());
    let on_done = Rc::new(RefCell::new(Some(on_done)));
    let on_done_cb = Rc::clone(&on_done);
    let handler = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(move |hr, ext| {
        let Some(cb) = on_done_cb.borrow_mut().take() else {
            return Ok(());
        };
        let res = (|| -> Result<WebViewExtensionInfo, String> {
            hr.map_err(|e| format!("Kunde inte lägga till tillägg: {e}"))?;
            let ext = ext.ok_or_else(|| "WebView2 returnerade inget tillägg.".to_string())?;
            read_extension_info(&ext)
        })();
        cb(res);
        Ok(())
    }));
    if let Err(e) = unsafe { profile.AddBrowserExtension(&folder_h, &handler) }
        && let Some(cb) = on_done.borrow_mut().take()
    {
        cb(Err(format!("AddBrowserExtension misslyckades: {e}")));
    }
}

fn find_browser_extension(
    core: &ICoreWebView2,
    target_id: &str,
    on_found: Box<dyn FnOnce(Result<ICoreWebView2BrowserExtension, String>)>,
) {
    let profile = match profile7(core) {
        Ok(p) => p,
        Err(e) => {
            on_found(Err(e));
            return;
        }
    };
    let target_id = target_id.to_string();
    let on_found = Rc::new(RefCell::new(Some(on_found)));
    let on_found_cb = Rc::clone(&on_found);
    let handler = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(move |hr, list| {
        let Some(cb) = on_found_cb.borrow_mut().take() else {
            return Ok(());
        };
        let res = (|| -> Result<ICoreWebView2BrowserExtension, String> {
            hr.map_err(|e| format!("Kunde inte hämta tillägg: {e}"))?;
            let list = list.ok_or_else(|| "Tilläggslistan saknas.".to_string())?;
            let mut count = 0u32;
            unsafe { list.Count(&mut count) }
                .map_err(|e| format!("Kunde inte läsa antal tillägg: {e}"))?;
            for i in 0..count {
                let ext = unsafe { list.GetValueAtIndex(i) }
                    .map_err(|e| format!("Kunde inte läsa tillägg {i}: {e}"))?;
                let mut id_pw = PWSTR::null();
                if unsafe { ext.Id(&mut id_pw) }.is_ok() && take_pwstr(id_pw) == target_id {
                    return Ok(ext);
                }
            }
            Err("Tillägget hittades inte i WebView2-profilen.".to_string())
        })();
        cb(res);
        Ok(())
    }));
    if let Err(e) = unsafe { profile.GetBrowserExtensions(&handler) }
        && let Some(cb) = on_found.borrow_mut().take()
    {
        cb(Err(format!("GetBrowserExtensions misslyckades: {e}")));
    }
}

pub fn set_browser_extension_enabled(
    core: &ICoreWebView2,
    id: &str,
    enabled: bool,
    on_done: Box<dyn FnOnce(Result<(), String>)>,
) {
    find_browser_extension(
        core,
        id,
        Box::new(move |res| match res {
            Err(e) => on_done(Err(e)),
            Ok(ext) => {
                let on_done = Rc::new(RefCell::new(Some(on_done)));
                let on_done_cb = Rc::clone(&on_done);
                let handler = BrowserExtensionEnableCompletedHandler::create(Box::new(move |hr| {
                    if let Some(cb) = on_done_cb.borrow_mut().take() {
                        cb(hr.map_err(|e| format!("Kunde inte ändra tilläggets status: {e}")));
                    }
                    Ok(())
                }));
                if let Err(e) = unsafe { ext.Enable(enabled, &handler) }
                    && let Some(cb) = on_done.borrow_mut().take()
                {
                    cb(Err(format!("Enable misslyckades: {e}")));
                }
            }
        }),
    );
}

pub fn remove_browser_extension(
    core: &ICoreWebView2,
    id: &str,
    on_done: Box<dyn FnOnce(Result<(), String>)>,
) {
    find_browser_extension(
        core,
        id,
        Box::new(move |res| match res {
            Err(e) => on_done(Err(e)),
            Ok(ext) => {
                let on_done = Rc::new(RefCell::new(Some(on_done)));
                let on_done_cb = Rc::clone(&on_done);
                let handler = BrowserExtensionRemoveCompletedHandler::create(Box::new(move |hr| {
                    if let Some(cb) = on_done_cb.borrow_mut().take() {
                        cb(hr.map_err(|e| format!("Kunde inte ta bort tillägget: {e}")));
                    }
                    Ok(())
                }));
                if let Err(e) = unsafe { ext.Remove(&handler) }
                    && let Some(cb) = on_done.borrow_mut().take()
                {
                    cb(Err(format!("Remove misslyckades: {e}")));
                }
            }
        }),
    );
}

// ---------------------------------------------------------------------------
// Isolated-World CDP Cosmetic Filtering + Cross-Origin Iframe CSS Hiding
// ---------------------------------------------------------------------------

const MAX_TRACKED_COSMETIC_CONTEXTS: usize = 64;
const MAX_INJECTED_SELECTORS_PER_CTX: usize = 4_000;
/// The observer sends at most ten batches a second; the margin covers batches that queued up
/// while the UI thread was busy, since a dropped batch is not sent again.
const MAX_COSMETIC_MSGS_PER_SEC: u32 = 40;

struct CosmeticContextState {
    is_main_frame: bool,
    url: String,
    exceptions: HashSet<String>,
    generichide: bool,
    site_css_injected_url: String,
    injected_selectors: HashSet<String>,
    msg_window_start: Instant,
    msg_window_count: u32,
}

#[derive(Default)]
struct TabCosmeticContexts {
    contexts: HashMap<i64, CosmeticContextState>,
    main_ctx_id: Option<i64>,
}

/// Makes room for one more context, oldest first, without ever evicting `keep` (the main frame's).
fn evict_contexts<T>(contexts: &mut HashMap<i64, T>, keep: Option<i64>, max: usize) {
    while contexts.len() >= max {
        let oldest = contexts.keys().copied().filter(|id| Some(*id) != keep).min();
        let Some(oldest) = oldest else {
            break;
        };
        contexts.remove(&oldest);
    }
}

/// URL to use for the main frame's cosmetic rules. Its context can be reported before the commit,
/// so the committed URL is trusted only when it has the context's origin.
fn main_frame_page_url(committed: &str, context_origin: &str) -> String {
    if !context_origin.starts_with("http://") && !context_origin.starts_with("https://") {
        return committed.to_string();
    }
    let base = context_origin.strip_suffix('/').unwrap_or(context_origin);
    match committed.strip_prefix(base) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '?', '#']) => committed.to_string(),
        _ => format!("{base}/"),
    }
}

#[derive(Deserialize)]
struct CdpExecContextCreated {
    context: CdpExecContextDesc,
}

#[derive(Deserialize)]
struct CdpExecContextDesc {
    id: i64,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "auxData", default)]
    aux_data: Option<CdpExecContextAuxData>,
}

#[derive(Deserialize)]
struct CdpExecContextAuxData {
    #[serde(rename = "isDefault", default)]
    is_default: bool,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "frameId", default)]
    frame_id: String,
}

#[derive(Deserialize)]
struct CdpExecContextDestroyed {
    #[serde(rename = "executionContextId")]
    execution_context_id: i64,
}

#[derive(Deserialize)]
struct CdpBindingCalled {
    name: String,
    payload: String,
    #[serde(rename = "executionContextId")]
    execution_context_id: i64,
}

fn cdp_call(core: &ICoreWebView2, method: &str, params_json: &str) {
    let _ = unsafe {
        core.CallDevToolsProtocolMethod(
            &HSTRING::from(method),
            &HSTRING::from(params_json),
            None,
        )
    };
}

fn inject_css_into_isolated_context(core: &ICoreWebView2, ctx_id: i64, css: &str) {
    let Ok(css_json) = serde_json::to_string(css) else {
        return;
    };
    let expr = format!("globalThis.__sbApplyCss && globalThis.__sbApplyCss({css_json});");
    let params = serde_json::json!({
        "contextId": ctx_id,
        "expression": expr,
        "silent": true,
    })
    .to_string();
    cdp_call(core, "Runtime.evaluate", &params);
}

fn apply_site_specific_cosmetics(
    core: &ICoreWebView2,
    adblock: &AdblockRuntime,
    top_url: &str,
    ctx_id: i64,
    entry: &mut CosmeticContextState,
) {
    let page_url = if entry.is_main_frame && !top_url.is_empty() {
        top_url
    } else {
        entry.url.as_str()
    };
    if (!page_url.starts_with("http://") && !page_url.starts_with("https://"))
        || !adblock.is_site_active(top_url)
    {
        return;
    }
    let Some(engine) = adblock.engine() else {
        return;
    };

    if entry.site_css_injected_url == page_url {
        return;
    }

    let res = engine.cosmetic_for_url(page_url);
    entry.site_css_injected_url = page_url.to_string();
    entry.exceptions = res.exceptions;
    entry.generichide = res.generichide;

    let mut fresh = Vec::new();
    for sel in res.hide_selectors {
        if entry.injected_selectors.len() >= MAX_INJECTED_SELECTORS_PER_CTX {
            break;
        }
        if entry.injected_selectors.insert(sel.clone()) {
            fresh.push(sel);
        }
    }

    if let Some(css) = build_hide_css(&fresh) {
        inject_css_into_isolated_context(core, ctx_id, &css);
    }
}

fn attach_cosmetic_handlers(
    core: &ICoreWebView2,
    adblock: Rc<AdblockRuntime>,
    nav: Rc<RefCell<NavState>>,
) {
    let state = Rc::new(RefCell::new(TabCosmeticContexts::default()));
    let main_frame_id: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let mut token = 0i64;

    // 1. Track isolated-world creation so we only ever accept bindings from verified isolated worlds
    //    and inject site-specific CSS right at document creation (before first paint).
    if let Ok(receiver) = unsafe {
        core.GetDevToolsProtocolEventReceiver(w!("Runtime.executionContextCreated"))
    } {
        let state = Rc::clone(&state);
        let adblock = Rc::clone(&adblock);
        let nav = Rc::clone(&nav);
        let main_frame_id = Rc::clone(&main_frame_id);
        let _ = unsafe {
            receiver.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |wv, args| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let (Some(wv), Some(args)) = (wv, args) else {
                            return;
                        };
                        let mut pw = PWSTR::null();
                        if args.ParameterObjectAsJson(&mut pw).is_err() {
                            return;
                        }
                        let raw = take_pwstr(pw);
                        let Ok(ev) = serde_json::from_str::<CdpExecContextCreated>(&raw) else {
                            return;
                        };
                        let Some(aux) = ev.context.aux_data else {
                            return;
                        };

                        // Record main frameId from the first default context if unknown.
                        if aux.is_default
                            && aux.kind == "default"
                            && !aux.frame_id.is_empty()
                            && main_frame_id.borrow().is_none()
                        {
                            *main_frame_id.borrow_mut() = Some(aux.frame_id.clone());
                            return;
                        }

                        // Accept ONLY our isolated cosmetic world.
                        if aux.is_default
                            || aux.kind != "isolated"
                            || ev.context.name != COSMETIC_WORLD_NAME
                        {
                            return;
                        }

                        let mut st = state.borrow_mut();

                        let known_main = main_frame_id.borrow().clone();
                        let is_main = match known_main.as_deref() {
                            Some(mf) => aux.frame_id == mf,
                            None => {
                                if !aux.frame_id.is_empty() {
                                    *main_frame_id.borrow_mut() = Some(aux.frame_id.clone());
                                }
                                true
                            }
                        };

                        let keep = if is_main { None } else { st.main_ctx_id };
                        evict_contexts(&mut st.contexts, keep, MAX_TRACKED_COSMETIC_CONTEXTS);

                        let committed = nav.borrow().committed().to_string();
                        let ctx_url = if is_main {
                            main_frame_page_url(&committed, &ev.context.origin)
                        } else if ev.context.origin.starts_with("http://")
                            || ev.context.origin.starts_with("https://")
                        {
                            ev.context.origin
                        } else {
                            String::new()
                        };

                        let top_url = if is_main {
                            ctx_url.clone()
                        } else {
                            committed
                        };
                        let mut entry = CosmeticContextState {
                            is_main_frame: is_main,
                            url: ctx_url,
                            exceptions: HashSet::new(),
                            generichide: false,
                            site_css_injected_url: String::new(),
                            injected_selectors: HashSet::new(),
                            msg_window_start: Instant::now(),
                            msg_window_count: 0,
                        };
                        apply_site_specific_cosmetics(&wv, &adblock, &top_url, ev.context.id, &mut entry);
                        if is_main {
                            st.main_ctx_id = Some(ev.context.id);
                        }
                        st.contexts.insert(ev.context.id, entry);
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    // 2. Clean up destroyed contexts so memory stays bounded.
    if let Ok(receiver) = unsafe {
        core.GetDevToolsProtocolEventReceiver(w!("Runtime.executionContextDestroyed"))
    } {
        let state = Rc::clone(&state);
        let _ = unsafe {
            receiver.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let Some(args) = args else { return };
                        let mut pw = PWSTR::null();
                        if args.ParameterObjectAsJson(&mut pw).is_err() {
                            return;
                        }
                        let raw = take_pwstr(pw);
                        if let Ok(ev) = serde_json::from_str::<CdpExecContextDestroyed>(&raw) {
                            let mut st = state.borrow_mut();
                            st.contexts.remove(&ev.execution_context_id);
                            if st.main_ctx_id == Some(ev.execution_context_id) {
                                st.main_ctx_id = None;
                            }
                        }
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    if let Ok(receiver) = unsafe {
        core.GetDevToolsProtocolEventReceiver(w!("Runtime.executionContextsCleared"))
    } {
        let state = Rc::clone(&state);
        let _ = unsafe {
            receiver.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, _| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let mut st = state.borrow_mut();
                        st.contexts.clear();
                        st.main_ctx_id = None;
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    // 3. Receive strictly validated, size-limited, rate-limited class/id batches from isolated world.
    if let Ok(receiver) =
        unsafe { core.GetDevToolsProtocolEventReceiver(w!("Runtime.bindingCalled")) }
    {
        let state = Rc::clone(&state);
        let adblock = Rc::clone(&adblock);
        let nav = Rc::clone(&nav);
        let _ = unsafe {
            receiver.add_DevToolsProtocolEventReceived(
                &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |wv, args| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let (Some(wv), Some(args)) = (wv, args) else {
                            return;
                        };
                        let mut pw = PWSTR::null();
                        if args.ParameterObjectAsJson(&mut pw).is_err() {
                            return;
                        }
                        let raw = take_pwstr(pw);
                        let Ok(ev) = serde_json::from_str::<CdpBindingCalled>(&raw) else {
                            return;
                        };
                        if ev.name != COSMETIC_BINDING_NAME {
                            return;
                        }

                        // Strict validation & size limit on untrusted payload.
                        let Ok(report) = parse_cosmetic_report(&ev.payload) else {
                            return;
                        };

                        let Some(engine) = adblock.engine() else {
                            return;
                        };

                        let mut st = state.borrow_mut();
                        let Some(entry) = st.contexts.get_mut(&ev.execution_context_id) else {
                            // Reject calls from unverified contexts (e.g. main world).
                            return;
                        };

                        let committed = nav.borrow().committed().to_string();
                        let top_url = if entry.is_main_frame {
                            main_frame_page_url(&committed, &entry.url)
                        } else {
                            committed
                        };
                        if !adblock.is_site_active(&top_url) {
                            return;
                        }

                        // Per-context rate limit.
                        let now = Instant::now();
                        if now.duration_since(entry.msg_window_start) >= Duration::from_secs(1) {
                            entry.msg_window_start = now;
                            entry.msg_window_count = 0;
                        }
                        entry.msg_window_count = entry.msg_window_count.saturating_add(1);
                        if entry.msg_window_count > MAX_COSMETIC_MSGS_PER_SEC {
                            return;
                        }

                        if report.init {
                            apply_site_specific_cosmetics(
                                &wv,
                                &adblock,
                                &top_url,
                                ev.execution_context_id,
                                entry,
                            );
                        }

                        if entry.generichide || (report.classes.is_empty() && report.ids.is_empty())
                        {
                            return;
                        }

                        let selectors = engine.hidden_class_id_selectors(
                            &report.classes,
                            &report.ids,
                            &entry.exceptions,
                        );
                        let mut fresh = Vec::new();
                        for sel in selectors {
                            if entry.injected_selectors.len() >= MAX_INJECTED_SELECTORS_PER_CTX {
                                break;
                            }
                            if entry.injected_selectors.insert(sel.clone()) {
                                fresh.push(sel);
                            }
                        }
                        if let Some(css) = build_hide_css(&fresh) {
                            inject_css_into_isolated_context(&wv, ev.execution_context_id, &css);
                        }
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    // 4. Backup main-frame site-specific injection on ContentLoading (before first paint)
    //    and DOMContentLoaded (in case a redirect finalized the URL after context creation).
    {
        let state = Rc::clone(&state);
        let adblock = Rc::clone(&adblock);
        let nav = Rc::clone(&nav);
        let _ = unsafe {
            core.add_ContentLoading(
                &ContentLoadingEventHandler::create(Box::new(move |wv, _| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let Some(wv) = wv else { return };
                        let committed = nav.borrow().committed().to_string();
                        let mut st = state.borrow_mut();
                        if let Some(ctx_id) = st.main_ctx_id
                            && let Some(entry) = st.contexts.get_mut(&ctx_id)
                        {
                            let top_url = main_frame_page_url(&committed, &entry.url);
                            apply_site_specific_cosmetics(&wv, &adblock, &top_url, ctx_id, entry);
                        }
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    if let Ok(core2) = core.cast::<ICoreWebView2_2>() {
        let state = Rc::clone(&state);
        let adblock = Rc::clone(&adblock);
        let nav = Rc::clone(&nav);
        let _ = unsafe {
            core2.add_DOMContentLoaded(
                &DOMContentLoadedEventHandler::create(Box::new(move |wv, _| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let Some(wv) = wv else { return };
                        let committed = nav.borrow().committed().to_string();
                        let mut st = state.borrow_mut();
                        if let Some(ctx_id) = st.main_ctx_id
                            && let Some(entry) = st.contexts.get_mut(&ctx_id)
                        {
                            let url = main_frame_page_url(&committed, &entry.url);
                            apply_site_specific_cosmetics(&wv, &adblock, &url, ctx_id, entry);
                        }
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    // 5. Cross-site iframe (OOPIF) site-specific CSS hiding via ICoreWebView2_4::add_FrameCreated,
    //    once per frame document and only where the observer script does not run.
    //    No host object or IPC is ever exposed to iframes.
    if let Ok(core4) = core.cast::<ICoreWebView2_4>() {
        let adblock = Rc::clone(&adblock);
        let nav = Rc::clone(&nav);
        let _ = unsafe {
            core4.add_FrameCreated(
                &FrameCreatedEventHandler::create(Box::new(move |_, args| {
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        let Some(args) = args else { return };
                        let Ok(frame) = args.Frame() else { return };
                        let Ok(frame2) = frame.cast::<ICoreWebView2Frame2>() else {
                            return;
                        };
                        let frame_url = Rc::new(RefCell::new(String::new()));
                        let mut ft = 0i64;
                        {
                            let frame_url = Rc::clone(&frame_url);
                            let _ = frame2.add_NavigationStarting(
                                &FrameNavigationStartingEventHandler::create(Box::new(
                                    move |_, nav_args| {
                                        let _ = catch_unwind(AssertUnwindSafe(|| {
                                            if let Some(nav_args) = nav_args {
                                                let mut pw = PWSTR::null();
                                                if nav_args.Uri(&mut pw).is_ok() {
                                                    frame_url.replace(take_pwstr(pw));
                                                }
                                            }
                                        }));
                                        Ok(())
                                    },
                                )),
                                &mut ft,
                            );
                        }
                        {
                            let adblock = Rc::clone(&adblock);
                            let nav = Rc::clone(&nav);
                            let frame_url = Rc::clone(&frame_url);
                            let _ = frame2.add_ContentLoading(
                                &FrameContentLoadingEventHandler::create(Box::new(
                                    move |fr, _| {
                                        let _ = catch_unwind(AssertUnwindSafe(|| {
                                            if let Some(fr) = fr
                                                && let Ok(fr2) = fr.cast::<ICoreWebView2Frame2>()
                                            {
                                                let top = nav.borrow().committed().to_string();
                                                inject_oopif_cosmetic_css(
                                                    &fr2,
                                                    &adblock,
                                                    &top,
                                                    &frame_url.borrow(),
                                                );
                                            }
                                        }));
                                        Ok(())
                                    },
                                )),
                                &mut ft,
                            );
                        }
                    }));
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    // 6. Enable CDP domains and register isolated-world binding + new-document observer script.
    cdp_call(core, "Page.enable", "{}");
    cdp_call(core, "Runtime.enable", "{}");
    let binding_params = serde_json::json!({
        "name": COSMETIC_BINDING_NAME,
        "executionContextName": COSMETIC_WORLD_NAME,
    })
    .to_string();
    cdp_call(core, "Runtime.addBinding", &binding_params);

    let script_params = serde_json::json!({
        "source": COSMETIC_OBSERVER_JS,
        "worldName": COSMETIC_WORLD_NAME,
    })
    .to_string();
    cdp_call(core, "Page.addScriptToEvaluateOnNewDocument", &script_params);
}

fn inject_oopif_cosmetic_css(
    frame2: &ICoreWebView2Frame2,
    adblock: &AdblockRuntime,
    top_url: &str,
    frame_url: &str,
) {
    if (!frame_url.starts_with("http://") && !frame_url.starts_with("https://"))
        || !adblock.is_site_active(top_url)
    {
        return;
    }
    let Some(engine) = adblock.engine() else {
        return;
    };
    let res = engine.cosmetic_for_url(frame_url);
    let Some(css) = build_hide_css(&res.hide_selectors) else {
        return;
    };
    let Ok(css_json) = serde_json::to_string(&css) else {
        return;
    };
    // Where the observer script runs, only an opaque-origin (sandboxed) frame still needs this.
    let covered = cdp_covers_frame(top_url, frame_url);
    let js = format!(
        "(()=>{{try{{if({covered}&&self.origin!=='null')return;if(typeof CSSStyleSheet==='function'&&'adoptedStyleSheets' in document){{const s=new CSSStyleSheet();s.replaceSync({css_json});document.adoptedStyleSheets=document.adoptedStyleSheets.concat(s);return;}}const st=document.createElement('style');st.textContent={css_json};(document.head||document.documentElement).appendChild(st);}}catch(_){{}}}})();"
    );
    let _ = unsafe { frame2.ExecuteScript(&HSTRING::from(js), None) };
}

fn get_request_header(headers: &ICoreWebView2HttpRequestHeaders, name: windows_core::PCWSTR) -> Option<String> {
    let mut pw = PWSTR::null();
    unsafe { headers.GetHeader(name, &mut pw) }.ok()?;
    let val = take_pwstr(pw);
    if val.is_empty() { None } else { Some(val) }
}

fn sanitize_cors_origin(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return None;
    }
    if trimmed.bytes().any(|b| b < 0x21 || b == b'\r' || b == b'\n') {
        return None;
    }
    Some(trimmed)
}

fn build_cors_headers(content_type: &str, origin: Option<&str>, no_store: bool) -> String {
    let mut headers = format!("Content-Type: {content_type}\r\n");
    if no_store {
        headers.push_str("Cache-Control: no-store\r\n");
    }
    if let Some(orig) = origin.and_then(sanitize_cors_origin) {
        headers.push_str("Access-Control-Allow-Origin: ");
        headers.push_str(orig);
        headers.push_str("\r\nAccess-Control-Allow-Credentials: true\r\n");
        headers.push_str("Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n");
        headers.push_str("Access-Control-Allow-Headers: *\r\n");
    } else {
        headers.push_str("Access-Control-Allow-Origin: *\r\n");
    }
    headers
}

unsafe fn read_nav_state(wv: &ICoreWebView2) -> (String, bool, bool) {
    let mut pwstr = PWSTR::null();
    let url = if unsafe { wv.Source(&mut pwstr) }.is_ok() {
        take_pwstr(pwstr)
    } else {
        String::new()
    };
    let mut back = BOOL::default();
    let _ = unsafe { wv.CanGoBack(&mut back) };
    let mut fwd = BOOL::default();
    let _ = unsafe { wv.CanGoForward(&mut fwd) };
    (url, back.as_bool(), fwd.as_bool())
}

fn decode_favicon_stream(stream: IStream) -> Option<DecodedFavicon> {
    const MAX_FAVICON_BYTES: usize = 512 * 1024;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut read = 0u32;
        let hr = unsafe { stream.Read(chunk.as_mut_ptr().cast(), chunk.len() as u32, Some(&mut read)) };
        if hr.is_err() || read == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..(read as usize)]);
        if raw.len() > MAX_FAVICON_BYTES {
            return None;
        }
    }
    if raw.is_empty() {
        return None;
    }
    decode_favicon_png(&raw)
}

/// Decodes a PNG favicon, rejecting dimensions above 256x256 BEFORE allocating the decode
/// buffer, and downscaling larger icons to at most 32x32 for the 16px UI slot (crisp at 200% DPI).
pub fn decode_favicon_png(raw: &[u8]) -> Option<DecodedFavicon> {
    if raw.is_empty() {
        return None;
    }

    let mut decoder = png::Decoder::new(Cursor::new(raw));
    decoder.set_transformations(
        png::Transformations::EXPAND
            | png::Transformations::STRIP_16
            | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let header_info = reader.info();
    if header_info.width == 0
        || header_info.height == 0
        || header_info.width > MAX_FAVICON_DIM
        || header_info.height > MAX_FAVICON_DIM
    {
        return None;
    }

    let buf_size = reader.output_buffer_size()?;
    let max_buf_size = (MAX_FAVICON_DIM as usize) * (MAX_FAVICON_DIM as usize) * 4;
    if buf_size > max_buf_size {
        return None;
    }

    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.width == 0
        || info.height == 0
        || info.width > MAX_FAVICON_DIM
        || info.height > MAX_FAVICON_DIM
    {
        return None;
    }
    let pixels = &buf[..info.buffer_size()];
    let pixel_count = (info.width as usize).checked_mul(info.height as usize)?;

    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &[r, g, b] in pixels.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &[g, a] in pixels.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in pixels {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };

    if rgba.len() != pixel_count * 4 {
        return None;
    }

    let (width, height, rgba) =
        downscale_rgba_if_needed(info.width, info.height, rgba, TARGET_FAVICON_DIM);

    Some(DecodedFavicon {
        width,
        height,
        rgba,
    })
}

fn downscale_rgba_if_needed(
    src_w: u32,
    src_h: u32,
    src: Vec<u8>,
    max_dim: u32,
) -> (u32, u32, Vec<u8>) {
    if src_w <= max_dim && src_h <= max_dim {
        return (src_w, src_h, src);
    }

    let (dst_w, dst_h) = if src_w >= src_h {
        let h = ((u64::from(src_h) * u64::from(max_dim) + u64::from(src_w) / 2) / u64::from(src_w))
            .max(1) as u32;
        (max_dim, h)
    } else {
        let w = ((u64::from(src_w) * u64::from(max_dim) + u64::from(src_h) / 2) / u64::from(src_h))
            .max(1) as u32;
        (w, max_dim)
    };

    // Box-filter downscale (area average) for clean favicon edges.
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    for dy in 0..dst_h {
        let y0 = (u64::from(dy) * u64::from(src_h) / u64::from(dst_h)) as u32;
        let y1 = ((u64::from(dy + 1) * u64::from(src_h)).div_ceil(u64::from(dst_h)))
            .min(u64::from(src_h)) as u32;
        let y1 = y1.max(y0 + 1).min(src_h);
        for dx in 0..dst_w {
            let x0 = (u64::from(dx) * u64::from(src_w) / u64::from(dst_w)) as u32;
            let x1 = ((u64::from(dx + 1) * u64::from(src_w)).div_ceil(u64::from(dst_w)))
                .min(u64::from(src_w)) as u32;
            let x1 = x1.max(x0 + 1).min(src_w);

            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = (sy as usize) * (src_w as usize) * 4;
                for sx in x0..x1 {
                    let idx = row + (sx as usize) * 4;
                    sum[0] += u64::from(src[idx]);
                    sum[1] += u64::from(src[idx + 1]);
                    sum[2] += u64::from(src[idx + 2]);
                    sum[3] += u64::from(src[idx + 3]);
                    count += 1;
                }
            }
            let out_idx = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
            for c in 0..4 {
                dst[out_idx + c] = ((sum[c] + count / 2) / count) as u8;
            }
        }
    }

    (dst_w, dst_h, dst)
}

/// Converts a WebView2 `COREWEBVIEW2_WEB_ERROR_STATUS` into a clear Swedish error message
/// including the address. Returns `None` for non-error cancellations/aborts (e.g. user stop,
/// replaced navigation, downloads, or HTTP 4xx/5xx pages served by the site itself).
pub fn format_navigation_error_sv(
    status: COREWEBVIEW2_WEB_ERROR_STATUS,
    http_status: i32,
    url: &str,
) -> Option<String> {
    let addr = if url.trim().is_empty() {
        "den begärda adressen"
    } else {
        url.trim()
    };

    let msg = match status {
        COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED => return None,
        // HTTP 4xx/5xx pages from a real server report UNKNOWN with http_status >= 400: let the site render.
        // Client-side failures with no HTTP response (e.g. ERR_UNSAFE_PORT, ERR_INVALID_URL) have http_status == 0.
        COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN => {
            if http_status >= 400 {
                return None;
            }
            format!("Kunde inte öppna {addr}. Kontrollera webbadressen och försök igen.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => format!(
            "Kunde inte hitta servern för {addr} (DNS-fel). Kontrollera webbadressen och försök igen."
        ),
        COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED => format!(
            "Ingen internetanslutning när {addr} skulle öppnas. Kontrollera nätverket och försök igen."
        ),
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT => {
            format!("Kunde inte ansluta till {addr}. Servern svarade inte eller nekade anslutningen.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE => {
            format!("Servern för {addr} kan inte nås just nu.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => {
            format!("Anslutningen till {addr} tog för lång tid (timeout).")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET => {
            format!("Anslutningen till {addr} avbröts oväntat.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_REDIRECT_FAILED => {
            format!("För många omdirigeringar vid inläsning av {addr}.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_ERROR_HTTP_INVALID_SERVER_RESPONSE => {
            format!("Servern på {addr} skickade ett ogiltigt svar.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => {
            format!("Säkerhetscertifikatet för {addr} kunde inte verifieras.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_VALID_AUTHENTICATION_CREDENTIALS_REQUIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_VALID_PROXY_AUTHENTICATION_REQUIRED => {
            format!("Inloggning krävs för att öppna {addr}.")
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_UNEXPECTED_ERROR => {
            format!("Ett oväntat nätverksfel inträffade vid inläsning av {addr}.")
        }
        _ => format!("Kunde inte läsa in {addr} (felkod {}).", status.0),
    };

    Some(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_gesture_covers_redirects_popups_and_traversals() {
        let mut gesture = NavGesture::new(false);
        assert!(gesture.navigation_starting(1, "https://a.test/", true, false, false));
        assert!(gesture.navigation_starting(1, "https://b.test/", false, true, false));
        // The page navigating on its own, and its redirect.
        assert!(!gesture.navigation_starting(2, "https://c.test/", false, false, false));
        assert!(!gesture.navigation_starting(2, "https://d.test/", false, true, false));
        assert!(!gesture.is_traversal());
        // Back/forward/reload stay traversals across their redirects only.
        assert!(gesture.navigation_starting(3, "https://e.test/", false, false, true));
        assert!(gesture.navigation_starting(3, "https://f.test/", false, true, false));
        assert!(gesture.is_traversal());
        assert!(gesture.navigation_starting(4, "https://g.test/", true, false, false));
        assert!(!gesture.is_traversal());

        let mut popup = NavGesture::new(true);
        assert!(popup.navigation_starting(1, "https://a.test/", false, false, false));
        assert!(!popup.navigation_starting(2, "https://b.test/", false, false, false));
    }

    #[test]
    fn a_traversal_request_is_used_once_and_expires() {
        let mut nav = NavState::default();
        let now = Instant::now();
        assert!(!nav.take_traversal(now));
        nav.request_traversal(now);
        assert!(nav.take_traversal(now));
        assert!(!nav.take_traversal(now));
        nav.request_traversal(now);
        assert!(!nav.take_traversal(now + TRAVERSAL_WINDOW));
    }

    #[test]
    fn formats_dns_and_offline_errors_in_swedish_with_url() {
        let dns = format_navigation_error_sv(
            COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED,
            0,
            "https://finns-inte.invalid",
        )
        .expect("DNS error should produce a message");
        assert!(dns.contains("https://finns-inte.invalid"));
        assert!(dns.contains("DNS-fel"));

        let offline = format_navigation_error_sv(
            COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED,
            0,
            "https://example.com",
        )
        .expect("Disconnected error should produce a message");
        assert!(offline.contains("https://example.com"));
        assert!(offline.contains("internetanslutning"));

        let invalid = format_navigation_error_sv(
            COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN,
            0,
            "https://a%20b/",
        )
        .expect("UNKNOWN without HTTP response should produce an error message");
        assert!(invalid.contains("https://a%20b/"));
    }

    #[test]
    fn ignores_cancelled_and_aborted_navigations() {
        assert!(
            format_navigation_error_sv(
                COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
                0,
                "https://example.com",
            )
            .is_none()
        );
        assert!(
            format_navigation_error_sv(
                COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED,
                0,
                "https://example.com/file.zip",
            )
            .is_none()
        );
        assert!(
            format_navigation_error_sv(
                COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN,
                404,
                "https://example.com/404",
            )
            .is_none()
        );
    }

    #[test]
    fn popup_policy_enforces_gesture_scheme_and_background_focus() {
        // Without user gesture -> always denied.
        assert_eq!(
            decide_popup("https://example.com", false, true),
            PopupDecision::Deny
        );
        assert_eq!(
            decide_popup("about:blank", false, true),
            PopupDecision::Deny
        );

        // Dangerous or internal schemes -> denied even WITH user gesture.
        assert_eq!(
            decide_popup("simple://video?\\\\attacker\\share\\a.mp4", true, true),
            PopupDecision::Deny
        );
        assert_eq!(
            decide_popup("SIMPLE://newtab", true, true),
            PopupDecision::Deny
        );
        assert_eq!(
            decide_popup("javascript:alert(1)", true, true),
            PopupDecision::Deny
        );
        assert_eq!(
            decide_popup("file:///C:/Windows/win.ini", true, true),
            PopupDecision::Deny
        );

        // With user gesture + allowed scheme -> foreground only if opener is active.
        assert_eq!(
            decide_popup("https://login.example.com", true, true),
            PopupDecision::OpenInForeground
        );
        assert_eq!(
            decide_popup("https://login.example.com", true, false),
            PopupDecision::OpenInBackground
        );
        assert_eq!(
            decide_popup("about:blank", true, true),
            PopupDecision::OpenInForeground
        );
        assert_eq!(
            decide_popup("", true, false),
            PopupDecision::OpenInBackground
        );
    }

    fn nav_on(url: &str) -> NavState {
        let mut nav = NavState::default();
        nav.navigation_starting(1, url);
        nav.content_loading(1, url);
        nav
    }

    #[test]
    fn navigation_that_never_commits_changes_nothing() {
        for target in ["mailto:x@y.se", "sbtest:x", "https://paused.example/204"] {
            let mut nav = nav_on("https://one.se/");
            nav.count_blocked(false);
            nav.navigation_starting(2, target);
            assert_eq!(nav.committed(), "https://one.se/");
            assert_eq!(nav.blocked_count(), 1);
            nav.navigation_completed(2);
            assert_eq!(nav.pending_url(), "");
            assert_eq!(nav.committed(), "https://one.se/");
            assert_eq!(nav.blocked_count(), 1);
        }
    }

    #[test]
    fn commit_moves_the_source_and_takes_over_the_counter() {
        let mut nav = nav_on("https://one.se/");
        nav.count_blocked(false);
        nav.navigation_starting(2, "https://two.se/x");
        nav.navigation_starting(2, "https://www.two.se/y"); // redirect
        nav.count_blocked(true);
        assert_eq!(nav.blocked_count(), 1);

        nav.source_changed("https://www.two.se/y", true);
        nav.count_blocked(false);
        nav.content_loading(2, "https://www.two.se/y");
        assert_eq!(nav.committed(), "https://www.two.se/y");
        assert_eq!(nav.blocked_count(), 2, "the second commit event must not reset");

        // history.pushState keeps the counter; a reload resets it.
        nav.source_changed("https://www.two.se/z", false);
        assert_eq!((nav.committed(), nav.blocked_count()), ("https://www.two.se/z", 2));
        nav.navigation_starting(3, "https://www.two.se/z");
        nav.content_loading(3, "https://www.two.se/z");
        assert_eq!(nav.blocked_count(), 0);
    }

    #[test]
    fn non_http_documents_belong_to_no_site_unless_they_inherit() {
        let mut nav = nav_on("https://one.se/");
        nav.content_loading(2, "about:blank");
        assert_eq!(nav.committed(), "https://one.se/");
        nav.content_loading(3, "data:text/html,x");
        assert_eq!(nav.committed(), "");
    }

    #[test]
    fn context_eviction_never_drops_the_main_frame() {
        let mut contexts: HashMap<i64, ()> = (1..=4).map(|id| (id, ())).collect();
        evict_contexts(&mut contexts, Some(1), 4);
        let mut left: Vec<i64> = contexts.keys().copied().collect();
        left.sort_unstable();
        assert_eq!(left, [1, 3, 4]);
        evict_contexts(&mut contexts, Some(1), 1);
        assert_eq!(contexts.keys().copied().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn main_frame_url_follows_the_context_origin() {
        let url = main_frame_page_url("https://one.se/x?y", "https://one.se");
        assert_eq!(url, "https://one.se/x?y");
        assert_eq!(main_frame_page_url("https://one.se/", "https://two.se"), "https://two.se/");
        assert_eq!(main_frame_page_url("https://one.se.evil/", "https://one.se"), "https://one.se/");
        assert_eq!(main_frame_page_url("https://one.se/", "://"), "https://one.se/");
    }

    #[test]
    fn process_failed_classifies_only_browser_and_renderer_exits_as_fatal() {
        assert!(matches!(
            classify_process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED),
            Some((true, _))
        ));
        assert!(matches!(
            classify_process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED),
            Some((false, _))
        ));
        assert!(
            classify_process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE)
                .is_none()
        );
        assert!(
            classify_process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED).is_none()
        );
        assert!(
            classify_process_failed(COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED)
                .is_none()
        );
    }

    #[test]
    fn browser_args_keep_smartscreen_and_default_autoplay() {
        let normal = build_browser_args(false);
        assert!(!normal.contains("msSmartScreenProtection"));
        assert!(!normal.contains("autoplay-policy"));
        assert!(!normal.contains("--mute-audio"));

        let muted = build_browser_args(true);
        assert!(!muted.contains("msSmartScreenProtection"));
        assert!(!muted.contains("autoplay-policy"));
        assert!(muted.contains("--mute-audio"));
    }

    fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let mut data = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for _ in 0..(width * height) {
                data.extend_from_slice(&rgba);
            }
            writer.write_image_data(&data).unwrap();
        }
        out
    }

    #[test]
    fn favicon_rejects_oversized_and_downscales_to_32() {
        // 257x257 must be rejected before decoding.
        let oversized = make_solid_png(257, 257, [10, 20, 30, 255]);
        assert!(decode_favicon_png(&oversized).is_none());

        // 128x128 must downscale to 32x32 preserving color.
        let large = make_solid_png(128, 128, [200, 100, 50, 255]);
        let decoded = decode_favicon_png(&large).expect("128x128 favicon should decode");
        assert_eq!((decoded.width, decoded.height), (32, 32));
        assert_eq!(&decoded.rgba[0..4], &[200, 100, 50, 255]);

        // 16x16 stays 16x16.
        let small = make_solid_png(16, 16, [1, 2, 3, 255]);
        let decoded_small = decode_favicon_png(&small).expect("16x16 favicon should decode");
        assert_eq!((decoded_small.width, decoded_small.height), (16, 16));
    }
}
