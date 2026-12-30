use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak as RcWeak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel, Weak,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED, COREWEBVIEW2_DOWNLOAD_STATE,
    COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS,
    COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED, ICoreWebView2DownloadOperation,
    ICoreWebView2DownloadStartingEventArgs, ICoreWebView2Environment,
    ICoreWebView2NewWindowRequestedEventArgs,
};
use windows::Win32::Foundation::FILETIME;
use windows_core::{HSTRING, Interface};

use crate::adblock::{
    AdblockEngine, AdblockListManager, AdblockRuntime, ReadyCacheInfo, adblock_data_dir,
    registrable_domain, trim_process_memory,
};
use crate::address::{
    AddressAction, compute_inline_autocomplete, fallback_title_from_url, has_url_userinfo,
    is_dangerous_scheme, is_simple_scheme, resolve_address_with_search, url_origin_and_path,
    validate_mpv_stream_url,
};
use crate::downloads::{
    DownloadItem, DownloadState, DownloadStore, choose_download_filename, default_downloads_dir,
    format_bytes_sv, format_eta_sv, format_speed_sv, interrupt_reason_sv,
    resolve_collision_free_path, stored_url, shell_open_file, shell_open_folder, shell_show_in_folder,
    show_pick_folder_dialog_blocking, show_pick_folder_dialog_with_title_blocking,
    show_save_file_dialog_blocking,
};
use crate::extensions::{ExtensionPopupHost, ExtensionStore, parse_unpacked_manifest};
use crate::memory::{self, RamSnapshot};
use crate::player::{
    DEFAULT_VIDEO_URL, MpvPlayer, preload_library, reap_teardowns, wait_for_teardowns,
};
use crate::popup::{
    MenuAction, PopupAlign, PopupAnchor, PopupController, make_suggestion_item_with_engine,
};
use crate::router::{RouteTarget, TwitchRoute};
use crate::script::{
    DumpContext, ScriptCommand, WindowDumpInfo, append_dump_line, format_dump_json_line,
};
use crate::settings::{
    NewTabMode, SearchEngineId, Settings, SettingsWriter, StartupMode, load_settings,
    normalize_suspend_minutes, normalize_twitch_hidden_video_minutes, validate_custom_search_url,
    validate_http_url,
};
use crate::shortcuts::ShortcutAction;
use crate::single_instance::ForwardedLaunch;
use crate::store::{
    Bookmark, HistoryEntry as StoreHistoryEntry, Session, SessionTab, Store,
    SuggestionKind as StoreSuggestionKind, sanitize_http_url,
};
use crate::tabs::{Closed, ClosedList, remember_closed, 
    HistoryEntry, HistoryMode, ModelDiffOp, OpenPosition, TabEntry, TabKind, TabStore, diff_rows,
};
use crate::twitch::{TwitchAction, TwitchController, TwitchEvent};
use crate::twitch_account::{self, AccountAction, AccountEvent, TwitchAccount, WebCookies};
use crate::twitch_integrity::{self, CachedIntegrity};
use crate::twitch_login;
use crate::web::{
    ActiveDownloadOp, DecodedFavicon, DeferralGuard, PhysicalBounds, PopupDecision, WebEvent,
    WebTab, WebTabCreateParams, add_browser_extension, decide_popup, get_browser_extensions,
    remove_browser_extension, set_browser_extension_enabled,
};
use crate::{
    BookmarkItem, ContextAction, DownloadRow, DownloadRowState, ExtensionRow, HistoryClearRange,
    HistoryRow, MainWindow, MenuState, PageKind, PopupMode, SettingsData, SuggestionKind, TabInfo,
    ToolbarExtensionItem, window_ops,
};

const DOWNLOAD_UI_THROTTLE: Duration = Duration::from_millis(250);
const STALLED_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10);

const SUSPEND_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const SHIELD_COUNTER_THROTTLE: Duration = Duration::from_millis(250);
/// How long shutdown waits for mpv cores to be destroyed before the process ends anyway.
const MPV_SHUTDOWN_WAIT: Duration = Duration::from_secs(1);
/// How long a restored session must stay alive before the crash-loop guard resets.
const RESTORE_STABLE_SECS: u64 = 10;
const RESTORE_CRASH_LIMIT: u32 = 2;
/// Quiet delay before writing a coalesced history title update.
const TITLE_QUIET_DELAY: Duration = Duration::from_secs(3);
/// Upper bound on how long a pending title update can wait before writing.
const TITLE_MAX_DELAY: Duration = Duration::from_secs(10);
/// Maximum number of `update_title` writes per page visit to cap ticking-title disk I/O.
const MAX_TITLE_WRITES_PER_VISIT: u8 = 3;
/// Stability delay before recording an in-document SPA URL change (pushState / replaceState).
const SPA_VISIT_STABLE_DELAY: Duration = Duration::from_millis(1500);
/// Minimum time a SPA URL must remain unchanged before a title change can commit it early.
const SPA_TITLE_COMMIT_MIN_AGE: Duration = Duration::from_millis(500);
mod drag;
mod move_tab;
mod session;

const ZOOM_LEVELS: &[f64] = &[
    0.25, 0.33, 0.50, 0.67, 0.75, 0.80, 0.90, 1.0, 1.10, 1.25, 1.50, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

pub type WindowId = u64;

/// Position and client size of a window to open; `None` leaves it to the system.
type WindowPlacement = (Option<(i32, i32)>, Option<(u32, u32)>);

/// Process-wide registry of open browser windows. Owns the sole strong `Rc<AppController>` for
/// every live window and tracks activation order so the last active window is always known.
pub(crate) struct WindowRegistry<T> {
    next_id: WindowId,
    windows: Vec<(WindowId, T)>,
    /// Most recently active window id is at the back.
    activation_order: Vec<WindowId>,
}

impl<T> WindowRegistry<T> {
    pub(crate) fn new() -> Self {
        Self {
            next_id: 1,
            windows: Vec::new(),
            activation_order: Vec::new(),
        }
    }

    pub(crate) fn alloc_id(&mut self) -> WindowId {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    pub(crate) fn insert(&mut self, id: WindowId, item: T) {
        self.windows.push((id, item));
        self.mark_active(id);
    }

    pub(crate) fn mark_active(&mut self, id: WindowId) {
        if !self.windows.iter().any(|(wid, _)| *wid == id) {
            return;
        }
        self.activation_order.retain(|&wid| wid != id);
        self.activation_order.push(id);
    }

    pub(crate) fn remove(&mut self, id: WindowId) -> Option<T> {
        self.activation_order.retain(|&wid| wid != id);
        let pos = self.windows.iter().position(|(wid, _)| *wid == id)?;
        Some(self.windows.remove(pos).1)
    }

    pub(crate) fn get(&self, id: WindowId) -> Option<&T> {
        self.windows
            .iter()
            .find(|(wid, _)| *wid == id)
            .map(|(_, item)| item)
    }

    pub(crate) fn last_active_id(&self) -> Option<WindowId> {
        self.activation_order
            .last()
            .copied()
            .or_else(|| self.windows.last().map(|(id, _)| *id))
    }

    pub(crate) fn last_active(&self) -> Option<&T> {
        let id = self.last_active_id()?;
        self.get(id)
    }

    pub(crate) fn find_by(&self, mut pred: impl FnMut(&T) -> bool) -> Option<&T> {
        self.windows
            .iter()
            .find(|(_, item)| pred(item))
            .map(|(_, item)| item)
    }

    /// The ids of the windows that have been active, the latest first.
    pub(crate) fn by_recency(&self) -> impl Iterator<Item = WindowId> {
        self.activation_order.iter().rev().copied()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (WindowId, &T)> {
        self.windows.iter().map(|(id, item)| (*id, item))
    }

    pub(crate) fn len(&self) -> usize {
        self.windows.len()
    }

    pub(crate) fn clear(&mut self) -> Vec<T> {
        self.activation_order.clear();
        self.windows.drain(..).map(|(_, item)| item).collect()
    }
}

thread_local! {
    static UI_APP: RefCell<Option<RcWeak<SharedApp>>> = const { RefCell::new(None) };
}

fn current_shared_app() -> Option<Rc<SharedApp>> {
    UI_APP
        .try_with(|slot| slot.borrow().as_ref().and_then(RcWeak::upgrade))
        .ok()
        .flatten()
}

/// Enqueues an event from a worker thread.
fn post_app_event_from_bg(event: impl FnOnce() -> AppEvent + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(shared) = current_shared_app() {
            shared.enqueue(event());
        }
    });
}

/// The same for the Twitch account's workers. The event is queued, not handled at once, so this
/// is safe to call while a controller is busy.
pub fn post_account_event_from_bg(event: AccountEvent) {
    post_app_event_from_bg(move || AppEvent::Account {
        window: None,
        event,
    });
}

/// Enqueues an account event originating from a specific window's UI callbacks.
pub fn post_account_event_from_ui(window_id: WindowId, event: AccountEvent) {
    if let Some(shared) = current_shared_app() {
        shared.enqueue(AppEvent::Account {
            window: Some(window_id),
            event,
        });
    }
}

/// Thread-safe bridge allowing background Twitch worker threads to enqueue events on the UI thread.
pub fn post_twitch_event_from_bg(window_id: WindowId, event: TwitchEvent) {
    post_app_event_from_bg(move || AppEvent::Twitch {
        window: Some(window_id),
        event,
    });
}

/// Dispatches a validated single-instance IPC launch on the UI thread.
///
/// Returns `false` when the browser is closing and the launch must be handled by the sender.
pub fn dispatch_forwarded_launch_on_ui(launch: ForwardedLaunch) -> bool {
    match current_shared_app() {
        Some(shared) if !shared.exiting.get() => {
            shared.enqueue(AppEvent::ForwardedLaunch(launch));
            true
        }
        _ => false,
    }
}

/// Brings the last active window to the front on the UI thread (for single-instance `RaiseOnly`).
/// Returns `false` if no window has an HWND yet.
pub fn raise_last_active_window_on_ui(no_activate: bool) -> bool {
    let Some(shared) = current_shared_app() else {
        return false;
    };
    let Some(ctrl) = shared.last_active_window() else {
        return false;
    };
    let Some(hwnd) = ctrl.parent_hwnd() else {
        return false;
    };
    window_ops::bring_to_front(hwnd, no_activate);
    true
}

/// Windows is ending the session: the windows are saved now, there may be no later.
pub fn end_session_on_ui() {
    if let Some(shared) = current_shared_app()
        && !shared.exiting.get()
    {
        shared.save_session();
        shared.store.flush();
    }
}

/// True once the browser has started closing (events are dropped from then on).
pub fn is_exiting_on_ui() -> bool {
    current_shared_app().is_none_or(|shared| shared.exiting.get())
}

#[derive(Clone)]
pub struct AppConfig {
    pub window_pos: Option<(i32, i32)>,
    pub window_size: Option<(u32, u32)>,
    pub muted: bool,
    pub no_activate: bool,
    pub no_restore: bool,
    /// True when another instance holds the data-folder mutex and failed to respond;
    /// skips writing history/bookmarks/session/prefs so the other instance's files aren't clobbered.
    pub read_only: bool,
    /// Set only when `SIMPLEBROWSER_ADBLOCK` env var explicitly overrides settings.
    pub adblock_env_override: Option<bool>,
    /// Set only when `SIMPLEBROWSER_SUSPEND_SECS` env var explicitly overrides settings.
    pub suspend_env_override: Option<Duration>,
    pub mpv_opts: Vec<(String, String)>,
    pub initial_urls: Vec<String>,
    pub script: Option<Vec<ScriptCommand>>,
    pub script_log: Option<PathBuf>,
}

#[derive(Debug)]
pub enum UiCommand {
    NewTab,
    CloseTab(i32),
    ActivateTab(i32),
    ToggleTabMute(i32),
    MoveTab(i32, usize),
    Navigate(String),
    AddressEdited(String),
    AddressFocusChanged(bool),
    AddressKeyDown,
    AddressKeyUp,
    AddressShiftDelete,
    AddressDismissSuggestions,
    AddressAcceptInline,
    AddressClearInline,
    AddressCancelled,
    ActivateSuggestion(String),
    DeleteHistorySuggestion(String),
    ChildViewClicked,
    /// A side button went down over a child window (`true` = forward).
    ChildSideButton(bool),
    TabMenu(i32),
    TabAction(i32, ContextAction),
    /// Tab menu: move the tab to another window.
    MoveTabToWindow(i32, WindowId),
    ToggleBookmark,
    ToggleMenu,
    OpenUrl(String),
    NativeLink { url: String, force_web: bool, context_menu: bool },
    OpenBookmarksPage,
    HistorySearchChanged(String),
    HistoryDeleteUrl(String),
    HistoryClear(HistoryClearRange),
    BookmarksSearchChanged(String),
    BookmarkRename(i32, String),
    BookmarkDelete(i32),
    BookmarkMoveUp(i32),
    BookmarkMoveDown(i32),
    DownloadsSearchChanged(String),
    DownloadPause(i32),
    DownloadResume(i32),
    DownloadCancel(i32),
    DownloadOpen(i32),
    DownloadShowInFolder(i32),
    DownloadRemove(i32),
    DownloadsClearFinished,
    DownloadsOpenFolder,
    ExtensionToolbarClicked(String, f32, f32),
    ExtensionsSetEnabled(bool),
    ExtensionsPickAndAdd,
    ExtensionsRefresh,
    ExtensionToggleEnabled(String, bool),
    ExtensionTogglePinned(String, bool),
    ExtensionRemove(String),
    ExtensionOpenPopup(String),
    ExtensionOpenOptions(String),
    ConfirmCloseWithDownloads,
    CancelCloseWithDownloads,
    SettingsSetSearchEngine(String),
    SettingsSetCustomSearchUrl(String),
    SettingsSetStartupMode(String),
    SettingsSetStartupUrl(String),
    SettingsSetNewTabMode(String),
    SettingsSetNewTabUrl(String),
    SettingsSetAdblockEnabled(bool),
    SettingsRemoveAdblockSite(String),
    SettingsSetBookmarkBarVisible(bool),
    SettingsSetLightTheme(bool),
    SettingsPickDownloadDir,
    SettingsResetDownloadDir,
    SettingsSetAskWhereToSave(bool),
    SettingsSetTwitchAutoClaim(bool),
    SettingsSetTwitchBlockAds(bool),
    SettingsSetTwitchHiddenVideoMinutes(i32),
    SettingsSetSuspendMinutes(i32),
    SettingsSetDefaultZoom(i32),
    SettingsClearBrowsingData {
        history: bool,
        cookies: bool,
        cache: bool,
        range: HistoryClearRange,
    },
    SettingsOpenDataDir,
    GoBack,
    GoForward,
    Reload,
    StopLoading,
    ToggleAdblockSite,
}

#[derive(Debug)]
pub enum AppEvent {
    Ui(WindowId, UiCommand),
    Web(WebEvent),
    Twitch {
        window: Option<WindowId>,
        event: TwitchEvent,
    },
    Account {
        window: Option<WindowId>,
        event: AccountEvent,
    },
    Shortcut(WindowId, ShortcutAction),
    Menu(WindowId, MenuAction),
    /// Validated launch forwarded from a secondary process sharing the same data folder.
    ForwardedLaunch(ForwardedLaunch),
    /// libmpv is loaded: a video tab's player can be created.
    VideoLibraryReady(i32),
    /// Background history load finished on the store worker thread.
    HistoryLoadFinished { load_gen: u64, ok: bool },
    /// Background Windows Save File dialog completed for a deferred download.
    DownloadSaveDialogDone {
        pending_id: u64,
        chosen_path: Result<Option<PathBuf>, String>,
    },
    /// Background Windows Folder Picker completed for Settings -> download folder.
    DownloadDirPicked(Result<Option<PathBuf>, String>),
    /// Background Windows Folder Picker completed for Extensions -> add unpacked.
    ExtensionDirPicked(Result<Option<PathBuf>, String>),
    /// Active WebView2 download progress update.
    DownloadProgress {
        download_id: u64,
        received: u64,
        total: Option<u64>,
    },
    /// Active WebView2 download state transition.
    DownloadStateChanged {
        download_id: u64,
        state: COREWEBVIEW2_DOWNLOAD_STATE,
        reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
        can_resume: bool,
        received: u64,
        total: Option<u64>,
    },
    /// WebView2 profile ClearBrowsingData completed.
    TwitchCookiesCleared {
        result: Result<u32, ()>,
        temp: Option<u64>,
    },
    /// The twitch.tv web session has been read, or there is none.
    TwitchWebSessionRead {
        epoch: u64,
        session: Option<WebCookies>,
        temp: Option<u64>,
    },
    WebClearDataFinished { message: String, cookies_cleared: bool },
    /// Create the hidden page of the integrity job.
    IntegrityPage { job: u64, login: String },
    /// The hidden page has made a request that carried the token.
    IntegrityFound { job: u64, integrity: CachedIntegrity },
    /// Whether what waits for a token can go on.
    IntegrityDone { ok: bool },
}

/// The hidden page that is being watched for a `Client-Integrity` token.
struct IntegrityJob {
    id: u64,
    view: Option<Rc<WebTab>>,
    deadline: Instant,
    /// The web session it was started in.
    web_epoch: u64,
}

struct ActiveDownloadEntry {
    op: ActiveDownloadOp,
    source_tab_id: i32,
    file_path_lower: String,
    last_sample_time: Instant,
    last_sample_bytes: u64,
    speed_bps: f64,
    eta_secs: Option<u64>,
    can_resume: bool,
    /// Since when, and at how many bytes, an "in progress" operation has carried an error.
    stalled: Cell<Option<(Instant, u64)>>,
}

struct PendingSaveDownload {
    tab_id: i32,
    operation: ICoreWebView2DownloadOperation,
    args: ICoreWebView2DownloadStartingEventArgs,
    deferral: DeferralGuard,
    uri: String,
    mime_type: String,
    total_bytes: Option<u64>,
    suggested_name: String,
}

#[derive(Debug, Clone, Default)]
struct SettingsUiFeedback {
    custom_search_error: String,
    startup_url_error: String,
    new_tab_url_error: String,
    clear_data_status: String,
    clear_data_busy: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct RestoreGuardState {
    restore_in_progress: bool,
    restore_started_unix: i64,
    consecutive_crashes: u32,
}

#[derive(Debug, Clone)]
struct PendingTitleWrite {
    title: String,
    first_queued_at: Instant,
    deadline: Instant,
}

#[derive(Debug, Clone)]
struct TabTitleWriteState {
    recorded_url: String,
    last_written_title: String,
    writes_this_visit: u8,
    pending: Option<PendingTitleWrite>,
}

/// Coalesces rapid `TitleChanged` events per tab visit: writes only the latest title after a
/// quiet period (with a hard upper bound) and caps total title writes per visit.
#[derive(Debug, Default)]
struct TitleWriteCoalescer {
    tabs: HashMap<i32, TabTitleWriteState>,
}

impl TitleWriteCoalescer {
    fn on_visit_recorded(&mut self, tab_id: i32, clean_url: String, initial_title: String) {
        self.tabs.insert(
            tab_id,
            TabTitleWriteState {
                recorded_url: clean_url,
                last_written_title: initial_title.trim().to_string(),
                writes_this_visit: 0,
                pending: None,
            },
        );
    }

    fn queue_title(
        &mut self,
        tab_id: i32,
        clean_url: &str,
        title: String,
        now: Instant,
    ) -> Option<Instant> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return None;
        }
        let state = self.tabs.entry(tab_id).or_insert_with(|| TabTitleWriteState {
            recorded_url: clean_url.to_string(),
            last_written_title: String::new(),
            writes_this_visit: 0,
            pending: None,
        });
        if state.recorded_url != clean_url {
            state.recorded_url = clean_url.to_string();
            state.last_written_title.clear();
            state.writes_this_visit = 0;
            state.pending = None;
        }
        if state.writes_this_visit >= MAX_TITLE_WRITES_PER_VISIT {
            state.pending = None;
            return None;
        }
        if state.last_written_title == trimmed {
            state.pending = None;
            return None;
        }
        let first_queued_at = state
            .pending
            .as_ref()
            .map(|p| p.first_queued_at)
            .unwrap_or(now);
        let deadline = (now + TITLE_QUIET_DELAY).min(first_queued_at + TITLE_MAX_DELAY);
        state.pending = Some(PendingTitleWrite {
            title: trimmed.to_string(),
            first_queued_at,
            deadline,
        });
        Some(deadline)
    }

    fn take_due(&mut self, now: Instant) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for state in self.tabs.values_mut() {
            let is_due = state.pending.as_ref().is_some_and(|p| p.deadline <= now);
            if is_due
                && let Some(p) = state.pending.take()
                && state.writes_this_visit < MAX_TITLE_WRITES_PER_VISIT
                && state.last_written_title != p.title
            {
                state.last_written_title = p.title.clone();
                state.writes_this_visit = state.writes_this_visit.saturating_add(1);
                out.push((state.recorded_url.clone(), p.title));
            }
        }
        out
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.tabs
            .values()
            .filter_map(|s| s.pending.as_ref().map(|p| p.deadline))
            .min()
    }

    fn flush_and_remove_tab(&mut self, tab_id: i32) -> Option<(String, String)> {
        let mut state = self.tabs.remove(&tab_id)?;
        let p = state.pending.take()?;
        if state.writes_this_visit < MAX_TITLE_WRITES_PER_VISIT
            && state.last_written_title != p.title
        {
            Some((state.recorded_url, p.title))
        } else {
            None
        }
    }

    fn flush_all(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for state in self.tabs.values_mut() {
            if let Some(p) = state.pending.take()
                && state.writes_this_visit < MAX_TITLE_WRITES_PER_VISIT
                && state.last_written_title != p.title
            {
                state.last_written_title = p.title.clone();
                state.writes_this_visit = state.writes_this_visit.saturating_add(1);
                out.push((state.recorded_url.clone(), p.title));
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommittedSpaVisit {
    tab_id: i32,
    clean_url: String,
    raw_url: String,
    title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SpaTitleOutcome {
    NotPending,
    UpdatedPending,
    CommitNow(CommittedSpaVisit),
}

#[derive(Debug, Clone)]
struct PendingSpaVisit {
    clean_url: String,
    raw_url: String,
    title: String,
    initial_title: String,
    changed_at: Instant,
    deadline: Instant,
}

/// Debounces in-document SPA URL updates (pushState / replaceState) so query changes like
/// YouTube `/watch?v=A -> /watch?v=B` are recorded once stable without logging search-as-you-type
/// keystroke noise.
#[derive(Debug, Default)]
struct SpaVisitCoalescer {
    pending: HashMap<i32, PendingSpaVisit>,
}

impl SpaVisitCoalescer {
    fn schedule(
        &mut self,
        tab_id: i32,
        clean_url: String,
        raw_url: String,
        title: String,
        now: Instant,
    ) -> Instant {
        let deadline = now + SPA_VISIT_STABLE_DELAY;
        self.pending.insert(
            tab_id,
            PendingSpaVisit {
                clean_url,
                raw_url,
                initial_title: title.clone(),
                title,
                changed_at: now,
                deadline,
            },
        );
        deadline
    }

    fn on_title_changed(
        &mut self,
        tab_id: i32,
        committed_url: &str,
        new_title: &str,
        now: Instant,
    ) -> SpaTitleOutcome {
        let matches_pending = self.pending.get(&tab_id).is_some_and(|p| {
            url_without_fragment(&p.clean_url) == url_without_fragment(committed_url)
        });
        if !matches_pending {
            return SpaTitleOutcome::NotPending;
        }
        let ready_to_commit = {
            let p = self.pending.get_mut(&tab_id).unwrap();
            p.title = new_title.to_string();
            new_title != p.initial_title
                && now.duration_since(p.changed_at) >= SPA_TITLE_COMMIT_MIN_AGE
        };
        if ready_to_commit {
            let p = self.pending.remove(&tab_id).unwrap();
            SpaTitleOutcome::CommitNow(CommittedSpaVisit {
                tab_id,
                clean_url: p.clean_url,
                raw_url: p.raw_url,
                title: p.title,
            })
        } else {
            SpaTitleOutcome::UpdatedPending
        }
    }

    fn take_due(&mut self, now: Instant) -> Vec<CommittedSpaVisit> {
        let due_ids: Vec<i32> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(&id, _)| id)
            .collect();
        let mut out = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            if let Some(p) = self.pending.remove(&id) {
                out.push(CommittedSpaVisit {
                    tab_id: id,
                    clean_url: p.clean_url,
                    raw_url: p.raw_url,
                    title: p.title,
                });
            }
        }
        out
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|p| p.deadline).min()
    }

    fn cancel(&mut self, tab_id: i32) {
        self.pending.remove(&tab_id);
    }

    fn flush_all(&mut self) -> Vec<CommittedSpaVisit> {
        self.pending
            .drain()
            .map(|(tab_id, p)| CommittedSpaVisit {
                tab_id,
                clean_url: p.clean_url,
                raw_url: p.raw_url,
                title: p.title,
            })
            .collect()
    }
}

struct FullscreenState {
    user_fullscreen: bool,
    html_fullscreen_tab: Option<i32>,
    saved_placement: Option<window_ops::SavedWindowPlacement>,
}

impl FullscreenState {
    fn new() -> Self {
        Self {
            user_fullscreen: false,
            html_fullscreen_tab: None,
            saved_placement: None,
        }
    }

    fn is_active(&self) -> bool {
        self.user_fullscreen || self.html_fullscreen_tab.is_some()
    }
}

pub struct AppController {
    window_id: WindowId,
    shared: Rc<SharedApp>,
    /// Owns the Slint `MainWindow` handle for this browser window; callbacks hold only `Weak`.
    window: RefCell<Option<MainWindow>>,
    ui: Weak<MainWindow>,
    parent_hwnd: Cell<Option<isize>>,
    closing: Cell<bool>,
    pending_restore: RefCell<Option<session::PendingRestore>>,
    /// Restored behind another window: it takes no focus until the user goes to it.
    stay_behind: Cell<bool>,
    last_place: Cell<Option<(crate::store::WindowPlace, bool)>>,
    /// A tab to move here as soon as this new window has its HWND.
    adopt_tab: Cell<Option<i32>>,
    /// Last pointer position reported to this window, client px.
    pointer: Cell<(i32, i32)>,
    /// The window is cloaked until the adopted tab is in it.
    uncover: Cell<bool>,

    // Pure state (never borrowed across WebView2 / mpv / Win32 calls!)
    tabs: RefCell<TabStore>,
    favicons: RefCell<HashMap<i32, Image>>,
    hidden_since: RefCell<HashMap<i32, Instant>>,
    suspend_pending: RefCell<HashSet<i32>>,
    suspend_retry_after: RefCell<HashMap<i32, Instant>>,
    video_urls: RefCell<HashMap<i32, String>>,
    fullscreen: RefCell<FullscreenState>,
    is_fullscreen_flag: Rc<Cell<bool>>,
    last_bounds: Cell<Option<PhysicalBounds>>,
    last_tab_count: Cell<usize>,
    last_maximized: Cell<bool>,
    chrome_refresh_scheduled: Cell<bool>,
    pending_chrome_scale: Cell<Option<f64>>,

    // Persistent Slint tab strip model (updated in place via row diffing)
    tab_model: Rc<VecModel<TabInfo>>,
    tab_model_attached: Cell<bool>,

    /// Owned popup and native page models
    popup: PopupController,
    ext_popup: Rc<ExtensionPopupHost>,
    extension_rows_model: Rc<VecModel<ExtensionRow>>,
    extension_rows_attached: Cell<bool>,
    toolbar_extensions_model: Rc<VecModel<ToolbarExtensionItem>>,
    toolbar_extensions_attached: Cell<bool>,
    extensions_status: RefCell<String>,
    settings_feedback: RefCell<SettingsUiFeedback>,
    adblock_paused_model: Rc<VecModel<SharedString>>,
    adblock_paused_attached: Cell<bool>,
    downloads_model: Rc<VecModel<DownloadRow>>,
    downloads_model_attached: Cell<bool>,
    downloads_query: RefCell<String>,
    downloads_status: RefCell<String>,
    downloads_ui_timer: RefCell<Timer>,
    downloads_ui_timer_armed: Cell<bool>,
    downloads_ui_last_push: Cell<Option<Instant>>,
    close_confirm_visible: Cell<bool>,
    force_close_confirmed: Cell<bool>,
    bookmark_bar_visible: Cell<bool>,
    bookmark_bar_model: Rc<VecModel<BookmarkItem>>,
    bookmark_bar_attached: Cell<bool>,
    history_model: Rc<VecModel<HistoryRow>>,
    history_model_attached: Cell<bool>,
    bookmarks_page_model: Rc<VecModel<BookmarkItem>>,
    bookmarks_page_attached: Cell<bool>,
    history_query: RefCell<String>,
    bookmarks_query: RefCell<String>,
    ignore_next_focus_load: Cell<bool>,
    history_load_gen: Cell<u64>,
    history_load_in_flight: Cell<Option<u64>>,
    pending_suggest_query: RefCell<Option<String>>,
    last_address_typed: RefCell<String>,
    inline_autocomplete_url: RefCell<Option<String>>,
    title_writes: RefCell<TitleWriteCoalescer>,
    title_flush_timer: RefCell<Timer>,
    spa_visits: RefCell<SpaVisitCoalescer>,
    spa_visit_timer: RefCell<Timer>,
    page_search_focus_seq: Cell<i32>,

    // Native child-view instances (Rc cloned out or removed BEFORE calling into COM/mpv!)
    blocked_ui_timer: RefCell<Timer>,
    blocked_ui_timer_armed: Cell<bool>,
    web_tabs: RefCell<HashMap<i32, Rc<WebTab>>>,
    video_tabs: RefCell<HashMap<i32, Rc<MpvPlayer>>>,
    twitch: Rc<TwitchController>,
}

pub struct SharedApp {
    windows: RefCell<WindowRegistry<Rc<AppController>>>,
    next_tab_id: Rc<Cell<i32>>,
    updater: crate::update::Updater,
    last_update_status: RefCell<Option<crate::update::Status>>,
    restart_for_update: Cell<bool>,
    /// The window that asked for another version, to be restarted when it is downloaded.
    switch_window: Cell<Option<WindowId>>,
    cfg: AppConfig,
    store: Rc<Store>,
    settings: RefCell<Settings>,
    settings_writer: SettingsWriter,
    download_store: RefCell<DownloadStore>,
    active_downloads: RefCell<HashMap<u64, ActiveDownloadEntry>>,
    pending_save_dialogs: RefCell<HashMap<u64, PendingSaveDownload>>,
    next_pending_save_id: Cell<u64>,
    /// Views of closed tabs that still have a download; a tab id can occur more than once.
    parked_download_webviews: RefCell<Vec<(i32, Rc<WebTab>)>>,
    temp_clear_webview: RefCell<Option<Rc<WebTab>>>,
    /// Like `temp_clear_webview`, for reading and deleting the twitch.tv cookies: one view per
    /// job, so that jobs running at once cannot close each other's.
    temp_cookie_webviews: RefCell<Vec<(u64, Rc<WebTab>)>>,
    /// One at a time: the page costs a few hundred MB.
    integrity_job: RefCell<Option<IntegrityJob>>,
    integrity_gate: RefCell<twitch_integrity::Gate>,
    cached_integrity: RefCell<Option<CachedIntegrity>>,
    next_integrity_job: Cell<u64>,
    next_cookie_job: Cell<u64>,
    /// "Logga ut även på twitch.tv" could not run yet: do it with the next web engine.
    pending_cookie_logout: Cell<bool>,
    restore_guard_active: Cell<bool>,
    restore_guard_timer: RefCell<Timer>,
    pending_forwarded: RefCell<Vec<ForwardedLaunch>>,
    exiting: Cell<bool>,
    web_env: RefCell<Option<ICoreWebView2Environment>>,
    /// The `extensions_enabled` value used when `web_env` was first created (`None` = no env yet).
    web_env_extensions_enabled: Cell<Option<bool>>,
    extensions_synced_once: Cell<bool>,
    extension_store: RefCell<ExtensionStore>,
    temp_extension_webview: RefCell<Option<Rc<WebTab>>>,
    adblock_runtime: Rc<AdblockRuntime>,
    adblock_ready_cache: RefCell<Option<ReadyCacheInfo>>,
    /// Key of a cache that could not be loaded, so it is rebuilt only once.
    adblock_failed_key: Cell<Option<[u8; 32]>>,
    adblock_list_manager: RefCell<Option<AdblockListManager>>,
    account: Rc<TwitchAccount>,
    event_queue: RefCell<VecDeque<AppEvent>>,
    drain_scheduled: Cell<bool>,
    draining: Cell<bool>,
    shutdown_deadline: Cell<Option<Instant>>,
    script_queue: RefCell<VecDeque<ScriptCommand>>,
    script_timer: RefCell<Timer>,
    /// A tab held with the mouse.
    drag: RefCell<Option<Box<drag::DragSession>>>,
    /// The closed tabs and windows, one list for all windows.
    closed: ClosedList,
    /// False until the startup has its windows back; nothing is saved before that.
    session_live: Cell<bool>,
    layout_save_timer: RefCell<Timer>,
    /// The restored window that the next `create_window` is for.
    next_window: RefCell<Option<session::RestoreWindow>>,
    windows_to_restore: RefCell<Vec<session::RestoreWindow>>,
    /// Per-host cached bookmark icons (`None` = checked disk and missing).
    bookmark_favicons: RefCell<HashMap<String, Option<Image>>>,
    /// Built-in Twitch logo SVG loaded lazily for Twitch bookmarks.
    twitch_bookmark_icon: RefCell<Option<Image>>,
}

impl SharedApp {
    pub fn new(cfg: AppConfig) -> Rc<Self> {
        let script_queue = cfg
            .script
            .clone()
            .map(VecDeque::from)
            .unwrap_or_default();
        let data_dir = memory::app_data_dir();
        let extension_store = ExtensionStore::load(&data_dir, cfg.read_only);
        let store = Rc::new(Store::new(data_dir.clone()));
        store.set_error_callback(move |message| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(shared) = current_shared_app() {
                    for win in shared.windows_snapshot() {
                        if let Some(ui) = win.ui.upgrade() {
                            ui.set_storage_error(SharedString::from(message.as_str()));
                        }
                    }
                }
            });
        });
        let settings = load_settings(&data_dir);
        let settings_writer = SettingsWriter::new(data_dir.clone(), cfg.read_only);
        let download_store = DownloadStore::new(data_dir.clone(), cfg.read_only);
        let effective_adblock = cfg.adblock_env_override.unwrap_or(settings.adblock_enabled);
        let adblock_runtime = Rc::new(AdblockRuntime::new(
            effective_adblock,
            &adblock_data_dir(),
            cfg.read_only,
        ));
        let account = TwitchAccount::new(data_dir.clone(), cfg.read_only);
        let updater = crate::update::Updater::new(
            &data_dir,
            cfg.read_only || cfg.no_activate || cfg.script.is_some(),
            settings.auto_update,
        );
        let shared = Rc::new(Self {
            windows: RefCell::new(WindowRegistry::new()),
            next_tab_id: Rc::new(Cell::new(1)),
            updater,
            last_update_status: RefCell::new(None),
            restart_for_update: Cell::new(false),
            switch_window: Cell::new(None),
            cfg,
            store,
            settings: RefCell::new(settings),
            settings_writer,
            download_store: RefCell::new(download_store),
            active_downloads: RefCell::new(HashMap::new()),
            pending_save_dialogs: RefCell::new(HashMap::new()),
            next_pending_save_id: Cell::new(1),
            parked_download_webviews: RefCell::new(Vec::new()),
            temp_clear_webview: RefCell::new(None),
            temp_cookie_webviews: RefCell::new(Vec::new()),
            integrity_job: RefCell::new(None),
            integrity_gate: RefCell::default(),
            cached_integrity: RefCell::new(None),
            next_integrity_job: Cell::new(1),
            next_cookie_job: Cell::new(1),
            pending_cookie_logout: Cell::new(false),
            restore_guard_active: Cell::new(false),
            restore_guard_timer: RefCell::new(Timer::default()),
            pending_forwarded: RefCell::new(Vec::new()),
            exiting: Cell::new(false),
            web_env: RefCell::new(None),
            web_env_extensions_enabled: Cell::new(None),
            extensions_synced_once: Cell::new(false),
            extension_store: RefCell::new(extension_store),
            temp_extension_webview: RefCell::new(None),
            adblock_runtime,
            adblock_ready_cache: RefCell::new(None),
            adblock_failed_key: Cell::new(None),
            adblock_list_manager: RefCell::new(None),
            account,
            event_queue: RefCell::new(VecDeque::new()),
            drain_scheduled: Cell::new(false),
            draining: Cell::new(false),
            shutdown_deadline: Cell::new(None),
            script_queue: RefCell::new(script_queue),
            script_timer: RefCell::new(Timer::default()),
            drag: RefCell::new(None),
            closed: ClosedList::default(),
            session_live: Cell::new(false),
            layout_save_timer: RefCell::new(Timer::default()),
            next_window: RefCell::new(None),
            windows_to_restore: RefCell::new(Vec::new()),
            bookmark_favicons: RefCell::new(HashMap::new()),
            twitch_bookmark_icon: RefCell::new(None),
        });
        UI_APP.with(|slot| {
            *slot.borrow_mut() = Some(Rc::downgrade(&shared));
        });
        shared
    }

    pub fn is_read_only(&self) -> bool {
        self.cfg.read_only
    }

    pub fn window_dump_list(&self) -> Vec<WindowDumpInfo> {
        let reg = self.windows.borrow();
        let active_id = reg.last_active_id();
        reg.iter()
            .map(|(id, win)| WindowDumpInfo {
                id,
                active: Some(id) == active_id,
                tab_ids: win.tabs.borrow().tabs().iter().map(|t| t.id).collect(),
                active_tab: win.tabs.borrow().active_id(),
                place: win.current_place(),
            })
            .collect()
    }

    pub fn create_window(self: &Rc<Self>, window: MainWindow) -> Rc<AppController> {
        let ui = window.as_weak();
        let window_id = self.windows.borrow_mut().alloc_id();
        let (bookmark_bar_visible, auto_claim, block_ads, hidden_video_grace, auto_update) = {
            let s = self.settings.borrow();
            (
                s.bookmark_bar.unwrap_or(false),
                s.twitch_auto_claim,
                s.twitch_block_ads,
                s.twitch_hidden_video_grace(),
                s.auto_update,
            )
        };
        let popup = PopupController::new(0);
        let ext_win_id = window_id;
        let ext_shared_weak = Rc::downgrade(self);
        let ext_popup = Rc::new(ExtensionPopupHost::new(Rc::new(move |_| {
            if let Some(shared) = ext_shared_weak.upgrade()
                && let Some(win) = shared.window_by_id(ext_win_id)
            {
                win.sync_toolbar_extensions();
            }
        })));
        let shared_weak = Rc::downgrade(self);
        let twitch = TwitchController::new(
            window_id,
            ui.clone(),
            self.cfg.muted,
            self.cfg.read_only,
            self.cfg.mpv_opts.clone(),
            Rc::new(move |ev| {
                if let Some(shared) = shared_weak.upgrade() {
                    shared.enqueue(AppEvent::Twitch {
                        window: Some(window_id),
                        event: ev,
                    });
                }
            }),
        );
        twitch.set_auto_claim(auto_claim);
        twitch.set_block_ads(block_ads);
        twitch.set_hidden_video_grace(hidden_video_grace);
        if let Some(integrity) = self.cached_integrity.borrow().clone() {
            twitch.set_integrity(integrity);
        }

        let controller = Rc::new(AppController {
            window_id,
            shared: Rc::clone(self),
            window: RefCell::new(Some(window)),
            ui: ui.clone(),
            parent_hwnd: Cell::new(None),
            closing: Cell::new(false),
            adopt_tab: Cell::new(None),
            pointer: Cell::new((0, 0)),
            uncover: Cell::new(false),
            tabs: RefCell::new(TabStore::with_shared(
                Rc::clone(&self.next_tab_id),
                Rc::clone(&self.closed),
            )),
            pending_restore: RefCell::new(None),
            stay_behind: Cell::new(false),
            last_place: Cell::new(None),
            favicons: RefCell::new(HashMap::new()),
            hidden_since: RefCell::new(HashMap::new()),
            suspend_pending: RefCell::new(HashSet::new()),
            suspend_retry_after: RefCell::new(HashMap::new()),
            video_urls: RefCell::new(HashMap::new()),
            fullscreen: RefCell::new(FullscreenState::new()),
            is_fullscreen_flag: Rc::new(Cell::new(false)),
            last_bounds: Cell::new(None),
            last_tab_count: Cell::new(0),
            last_maximized: Cell::new(false),
            chrome_refresh_scheduled: Cell::new(false),
            pending_chrome_scale: Cell::new(None),
            tab_model: Rc::new(VecModel::default()),
            tab_model_attached: Cell::new(false),
            popup,
            ext_popup,
            extension_rows_model: Rc::new(VecModel::default()),
            extension_rows_attached: Cell::new(false),
            toolbar_extensions_model: Rc::new(VecModel::default()),
            toolbar_extensions_attached: Cell::new(false),
            extensions_status: RefCell::new(String::new()),
            settings_feedback: RefCell::new(SettingsUiFeedback::default()),
            adblock_paused_model: Rc::new(VecModel::default()),
            adblock_paused_attached: Cell::new(false),
            downloads_model: Rc::new(VecModel::default()),
            downloads_model_attached: Cell::new(false),
            downloads_query: RefCell::new(String::new()),
            downloads_status: RefCell::new(String::new()),
            downloads_ui_timer: RefCell::new(Timer::default()),
            downloads_ui_timer_armed: Cell::new(false),
            downloads_ui_last_push: Cell::new(None),
            close_confirm_visible: Cell::new(false),
            force_close_confirmed: Cell::new(false),
            bookmark_bar_visible: Cell::new(bookmark_bar_visible),
            bookmark_bar_model: Rc::new(VecModel::default()),
            bookmark_bar_attached: Cell::new(false),
            history_model: Rc::new(VecModel::default()),
            history_model_attached: Cell::new(false),
            bookmarks_page_model: Rc::new(VecModel::default()),
            bookmarks_page_attached: Cell::new(false),
            history_query: RefCell::new(String::new()),
            bookmarks_query: RefCell::new(String::new()),
            ignore_next_focus_load: Cell::new(false),
            history_load_gen: Cell::new(0),
            history_load_in_flight: Cell::new(None),
            pending_suggest_query: RefCell::new(None),
            last_address_typed: RefCell::new(String::new()),
            inline_autocomplete_url: RefCell::new(None),
            title_writes: RefCell::new(TitleWriteCoalescer::default()),
            title_flush_timer: RefCell::new(Timer::default()),
            spa_visits: RefCell::new(SpaVisitCoalescer::default()),
            spa_visit_timer: RefCell::new(Timer::default()),
            page_search_focus_seq: Cell::new(0),
            blocked_ui_timer: RefCell::new(Timer::default()),
            blocked_ui_timer_armed: Cell::new(false),
            web_tabs: RefCell::new(HashMap::new()),
            video_tabs: RefCell::new(HashMap::new()),
            twitch: Rc::clone(&twitch),
        });

        let other = self.windows_snapshot().into_iter().next();
        self.windows
            .borrow_mut()
            .insert(window_id, Rc::clone(&controller));
        self.account
            .register_window(window_id, ui.clone(), Rc::downgrade(&twitch));
        if let Some(other) = other {
            twitch.adopt_web_epoch(other.twitch.web_epoch());
        }

        if let Some(ui_strong) = ui.upgrade() {
            twitch_account::wire_ui(&ui_strong, window_id);
            let weak = Rc::downgrade(&controller);
            ui_strong.global::<crate::UpdateView>().on_action(move |action| {
                if let Some(app) = weak.upgrade() {
                    match action.as_str() {
                        "check" => app.shared.updater.check(),
                        "download" => app.shared.updater.download(),
                        "restart" => app.handle_menu_action(MenuAction::Restart),
                        "dismiss" => app.shared.broadcast_update_notice(""),
                        "versions" => app.toggle_versions(),
                        "toggle" => {
                            let on = !app.shared.settings.borrow().auto_update;
                            app.set_auto_update(on);
                        }
                        other => {
                            if let Some(version) = other.strip_prefix("switch:") {
                                app.switch_version(version);
                            }
                        }
                    }
                }
            });
            ui_strong
                .global::<crate::UpdateView>()
                .set_automatic(auto_update);
            if let Some(status) = self.last_update_status.borrow().as_ref() {
                let _ = crate::update::show_status(&ui_strong, status);
            }
        }

        let weak = Rc::downgrade(&controller);
        controller.popup.on_created(move |popup| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.wire_native_links(popup.global::<crate::NativeLinks>());
            }
        });
        controller.wire_popup_callbacks();
        controller.apply_theme(self.settings.borrow().light_theme);

        if let Some(restore) = self.next_window.borrow_mut().take() {
            controller.take_restore(restore);
        }

        controller
    }

    pub fn window_count(&self) -> usize {
        self.windows.borrow().len()
    }

    pub fn windows_snapshot(&self) -> Vec<Rc<AppController>> {
        self.windows
            .borrow()
            .iter()
            .map(|(_, c)| Rc::clone(c))
            .collect()
    }

    pub fn window_by_id(&self, id: WindowId) -> Option<Rc<AppController>> {
        self.windows.borrow().get(id).cloned()
    }

    pub fn last_active_window(&self) -> Option<Rc<AppController>> {
        self.windows.borrow().last_active().cloned()
    }

    pub fn window_owning_tab(&self, tab_id: i32) -> Option<Rc<AppController>> {
        self.windows
            .borrow()
            .find_by(|w| w.tabs.borrow().get(tab_id).is_some())
            .cloned()
    }

    pub fn mark_window_active(&self, id: WindowId) {
        // Hiding the windows on the way out hands the focus around.
        if self.exiting.get() {
            return;
        }
        if let Some(window) = self.window_by_id(id)
            && window.parent_hwnd.get().is_some_and(window_ops::is_foreground)
        {
            window.stay_behind.set(false);
        }
        let before = self.windows.borrow().last_active_id();
        self.windows.borrow_mut().mark_active(id);
        if self.windows.borrow().last_active_id() != before {
            self.schedule_layout_save();
        }
    }

    pub fn any_window_has_web_tabs(&self) -> bool {
        self.windows.borrow().iter().any(|(_, w)| {
            !w.web_tabs.borrow().is_empty() || w.tabs.borrow().has_loaded_web_tabs()
        })
    }

    pub fn any_window_needs_history(&self) -> bool {
        self.windows.borrow().iter().any(|(_, w)| w.needs_history())
    }

    pub fn any_window_has_twitch_tabs(&self) -> bool {
        self.windows
            .borrow()
            .iter()
            .any(|(_, w)| w.twitch.has_any_tabs())
    }

    pub fn start_adblock_background_updater(self: &Rc<Self>) {
        if !self.adblock_runtime.is_enabled() {
            return;
        }
        if self.adblock_list_manager.borrow().is_some() {
            return;
        }
        let manager = AdblockListManager::start(adblock_data_dir(), |ready| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(shared) = current_shared_app() {
                    shared.on_adblock_cache_ready(ready);
                }
            });
        });
        *self.adblock_list_manager.borrow_mut() = Some(manager);
    }

    fn on_adblock_cache_ready(&self, ready: ReadyCacheInfo) {
        *self.adblock_ready_cache.borrow_mut() = Some(ready.clone());

        // Only load the engine into UI memory if at least one loaded web tab currently exists
        // in any window. When only native or unloaded restored tabs exist, keep RAM at baseline.
        if !self.any_window_has_web_tabs() {
            return;
        }

        let already_same = self
            .adblock_runtime
            .engine()
            .is_some_and(|e| e.cache_key() == ready.cache_key);
        if already_same {
            return;
        }

        self.load_adblock_engine(&ready);
        self.broadcast_adblock_changed();
    }

    fn load_adblock_engine(&self, ready: &ReadyCacheInfo) {
        match AdblockEngine::load_from_cache(&ready.cache_path, ready.cache_key) {
            Ok(engine) => {
                self.adblock_runtime.set_engine(Some(Rc::new(engine)));
            }
            Err(err) => {
                memory::log_ram_line(&format!("[adblock] cache load failed: {err}"));
                let _ = fs::remove_file(&ready.cache_path);
                *self.adblock_ready_cache.borrow_mut() = None;
                if self.adblock_failed_key.replace(Some(ready.cache_key)) != Some(ready.cache_key)
                    && let Some(mgr) = self.adblock_list_manager.borrow().as_ref()
                {
                    mgr.request_rebuild();
                }
            }
        }
    }

    fn broadcast_settings_changed(&self) {
        let light = self.settings.borrow().light_theme;
        for win in self.windows_snapshot() {
            win.apply_theme(light);
            if win
                .tabs
                .borrow()
                .active_tab()
                .is_some_and(|t| t.kind == TabKind::Settings)
            {
                win.refresh_settings_page();
            }
        }
    }

    fn broadcast_bookmark_bar_visible(&self, visible: bool) {
        for win in self.windows_snapshot() {
            win.set_bookmark_bar_visible(visible);
            if win
                .tabs
                .borrow()
                .active_tab()
                .is_some_and(|t| t.kind == TabKind::Settings)
            {
                win.refresh_settings_page();
            }
        }
    }

    fn broadcast_bookmarks_changed(&self) {
        let mut any_visible = false;
        for win in self.windows_snapshot() {
            if win.bookmark_bar_visible.get() {
                any_visible = true;
                win.sync_bookmark_bar_items();
            }
            if win
                .tabs
                .borrow()
                .active_tab()
                .is_some_and(|t| t.kind == TabKind::Bookmarks)
            {
                any_visible = true;
                win.refresh_bookmarks_page();
            }
            win.sync_ui(false);
        }
        if !any_visible {
            self.bookmark_favicons.borrow_mut().clear();
        }
    }

    fn resolve_bookmark_favicon(&self, url: &str) -> (Image, bool) {
        if sb_twitch::parse_route(url).is_some() {
            let mut slot = self.twitch_bookmark_icon.borrow_mut();
            if slot.is_none() {
                *slot = Image::load_from_svg_data(include_bytes!(
                    "../ui/twitch/icons/twitch-logo.svg"
                ))
                .ok();
            }
            return match slot.clone() {
                Some(img) => (img, true),
                None => (Image::default(), false),
            };
        }
        let Some(host) = bookmark_favicon_host(url) else {
            return (Image::default(), false);
        };
        if let Some(cached) = self.bookmark_favicons.borrow().get(&host).cloned() {
            return match cached {
                Some(img) => (img, true),
                None => (Image::default(), false),
            };
        }
        let path = favicon_cache_path(&memory::app_data_dir(), &host);
        let loaded = load_png_as_slint_image(&path);
        self.bookmark_favicons
            .borrow_mut()
            .insert(host, loaded.clone());
        match loaded {
            Some(img) => (img, true),
            None => (Image::default(), false),
        }
    }

    fn store_bookmark_favicon(&self, url: &str, img: &Image) {
        if sb_twitch::parse_route(url).is_some() {
            return;
        }
        let Some(host) = bookmark_favicon_host(url) else {
            return;
        };
        if !self.cfg.read_only {
            let path = favicon_cache_path(&memory::app_data_dir(), &host);
            let _ = save_slint_image_as_png(&path, img);
        }
        self.bookmark_favicons
            .borrow_mut()
            .insert(host, Some(img.clone()));
    }

    fn prune_bookmark_favicon_if_unused(&self, removed_url: &str) {
        if sb_twitch::parse_route(removed_url).is_some() {
            return;
        }
        let Some(host) = bookmark_favicon_host(removed_url) else {
            return;
        };
        let still_used = self
            .store
            .bookmarks()
            .iter()
            .any(|b| bookmark_favicon_host(&b.url).as_deref() == Some(host.as_str()));
        if still_used {
            return;
        }
        self.bookmark_favicons.borrow_mut().remove(&host);
        if !self.cfg.read_only {
            let path = favicon_cache_path(&memory::app_data_dir(), &host);
            let _ = fs::remove_file(path);
        }
    }

    fn any_bookmark_ui_visible(&self) -> bool {
        self.windows_snapshot().into_iter().any(|win| {
            win.bookmark_bar_visible.get()
                || win
                    .tabs
                    .borrow()
                    .active_tab()
                    .is_some_and(|t| t.kind == TabKind::Bookmarks)
        })
    }

    fn prune_unused_bookmark_favicons(&self) {
        if !self.any_bookmark_ui_visible() {
            self.bookmark_favicons.borrow_mut().clear();
        }
    }

    fn broadcast_history_changed(&self) {
        for win in self.windows_snapshot() {
            if win
                .tabs
                .borrow()
                .active_tab()
                .is_some_and(|t| t.kind == TabKind::History)
            {
                win.refresh_history_page();
            }
        }
    }

    fn broadcast_downloads_changed(&self, immediate: bool) {
        for win in self.windows_snapshot() {
            win.schedule_downloads_ui_refresh(immediate);
        }
    }

    fn broadcast_adblock_changed(&self) {
        for win in self.windows_snapshot() {
            win.sync_shield_ui();
            if win
                .tabs
                .borrow()
                .active_tab()
                .is_some_and(|t| t.kind == TabKind::Settings)
            {
                win.refresh_settings_page();
            }
        }
    }

    fn broadcast_auto_update(&self, on: bool) {
        for win in self.windows_snapshot() {
            if let Some(ui) = win.ui.upgrade() {
                ui.global::<crate::UpdateView>().set_automatic(on);
            }
        }
    }

    fn broadcast_update_notice(&self, text: &str) {
        for win in self.windows_snapshot() {
            win.show_update_notice(text);
        }
    }

    fn on_version_event(self: &Rc<Self>, event: crate::update::VersionEvent) {
        use crate::update::VersionEvent;
        match event {
            VersionEvent::List(list) => self.for_version_lists(|view| {
                crate::update::show_versions(view, &list);
            }),
            VersionEvent::Busy(text) => self.show_version_message(&text, true),
            VersionEvent::Failed(text) => self.show_version_message(&text, false),
            VersionEvent::Ready => {
                let window = self
                    .switch_window
                    .take()
                    .and_then(|id| self.window_by_id(id))
                    .or_else(|| self.last_active_window());
                if let Some(why) = self.updater.blocker() {
                    self.updater.cancel_switch();
                    self.show_version_message(why, false);
                } else if let Some(window) = window {
                    self.show_version_message("Startar om…", false);
                    window.handle_menu_action(MenuAction::Restart);
                }
            }
            VersionEvent::RestoreAuto => {
                if let Some(window) = self.windows_snapshot().first() {
                    window.set_auto_update(true);
                }
            }
        }
    }

    /// The windows that have the version list open.
    fn for_version_lists(&self, apply: impl Fn(&crate::UpdateView<'_>)) {
        use slint::ComponentHandle;
        for win in self.windows_snapshot() {
            if let Some(ui) = win.ui.upgrade() {
                let view = ui.global::<crate::UpdateView>();
                if view.get_versions_open() {
                    apply(&view);
                }
            }
        }
    }

    fn show_version_message(&self, text: &str, busy: bool) {
        self.for_version_lists(|view| {
            view.set_versions_message(text.into());
            view.set_versions_busy(busy);
        });
    }

    pub fn apply_ram_snapshot(&self, snapshot: &RamSnapshot) {
        for win in self.windows_snapshot() {
            win.apply_ram_snapshot(snapshot);
        }
    }

    pub fn enqueue(self: &Rc<Self>, event: AppEvent) {
        if self.exiting.get() {
            return;
        }
        self.event_queue.borrow_mut().push_back(event);
        if !self.drain_scheduled.replace(true) {
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(shared) = weak.upgrade() {
                    shared.drain_events();
                }
            });
        }
    }

    pub fn drain_events(self: &Rc<Self>) {
        self.drain_scheduled.set(false);
        if self.exiting.get() {
            self.event_queue.borrow_mut().clear();
            return;
        }
        if self.draining.replace(true) {
            return;
        }

        loop {
            if self.exiting.get() {
                self.event_queue.borrow_mut().clear();
                break;
            }
            let next = self.event_queue.borrow_mut().pop_front();
            let Some(ev) = next else {
                break;
            };
            self.handle_event(ev);
        }

        self.draining.set(false);
        if !self.exiting.get() {
            self.account.sync();
            if let Some(win) = self.last_active_window() {
                win.check_integrity_job();
            }
        }
        if !self.exiting.get()
            && !self.event_queue.borrow().is_empty()
            && !self.drain_scheduled.replace(true)
        {
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(shared) = weak.upgrade() {
                    shared.drain_events();
                }
            });
        }
    }

    fn handle_event(self: &Rc<Self>, event: AppEvent) {
        if self.exiting.get() {
            return;
        }
        match event {
            AppEvent::Ui(win_id, cmd) => {
                if let Some(win) = self.window_by_id(win_id) {
                    win.handle_ui_command(cmd);
                }
            }
            AppEvent::Web(ev) => {
                if let WebEvent::ProcessFailed {
                    browser_exited: true,
                    message,
                    ..
                } = ev
                {
                    self.handle_browser_process_failed(message);
                    return;
                }
                let tab_id = ev.tab_id();
                if let Some(owner) = self.window_owning_tab(tab_id) {
                    if matches!(ev, WebEvent::GotFocus { .. }) {
                        self.mark_window_active(owner.window_id);
                    }
                    owner.handle_web_event(ev);
                }
            }
            AppEvent::Twitch { window, event } => {
                let target = if let Some(tab_id) = event.tab_id() {
                    // Always look up the current owner of the tab in the registry.
                    self.window_owning_tab(tab_id)
                } else {
                    window
                        .and_then(|id| self.window_by_id(id))
                        .or_else(|| self.last_active_window())
                };
                if let Some(win) = target {
                    let actions = win.twitch.handle_event(event, win.parent_hwnd.get());
                    win.apply_twitch_actions(actions);
                }
            }
            AppEvent::Account { window, event } => {
                let target = window
                    .and_then(|id| self.window_by_id(id))
                    .or_else(|| self.last_active_window());
                let (win_id, active_tab) = target
                    .as_ref()
                    .map(|w| (Some(w.window_id), w.tabs.borrow().active_id()))
                    .unwrap_or((None, -1));
                let actions = self.account.handle(event, win_id, active_tab);
                if let Some(win) = target {
                    win.apply_account_actions(actions);
                }
            }
            AppEvent::Shortcut(win_id, action) => {
                if let Some(win) = self.window_by_id(win_id) {
                    win.handle_shortcut(action);
                }
            }
            AppEvent::Menu(win_id, action) => {
                if let Some(win) = self.window_by_id(win_id) {
                    win.handle_menu_action(action);
                }
            }
            AppEvent::ForwardedLaunch(launch) => {
                if let Some(win) = self.last_active_window() {
                    win.handle_forwarded_launch(launch);
                } else {
                    self.pending_forwarded.borrow_mut().push(launch);
                }
            }
            AppEvent::VideoLibraryReady(tab_id) => {
                if let Some(owner) = self.window_owning_tab(tab_id) {
                    owner.create_video_player(tab_id);
                }
            }
            AppEvent::HistoryLoadFinished { load_gen, ok } => {
                for win in self.windows_snapshot() {
                    win.handle_history_load_finished(load_gen, ok);
                }
            }
            AppEvent::DownloadSaveDialogDone {
                pending_id,
                chosen_path,
            } => {
                let owner_tab = self
                    .pending_save_dialogs
                    .borrow()
                    .get(&pending_id)
                    .map(|p| p.tab_id);
                let target = owner_tab
                    .and_then(|tid| self.window_owning_tab(tid))
                    .or_else(|| self.last_active_window());
                if let Some(win) = target {
                    win.handle_download_save_dialog_done(pending_id, chosen_path);
                }
            }
            AppEvent::DownloadDirPicked(result) => {
                if let Some(win) = self.last_active_window() {
                    win.handle_download_dir_picked(result);
                }
            }
            AppEvent::ExtensionDirPicked(result) => {
                if let Some(win) = self.last_active_window() {
                    win.handle_extension_dir_picked(result);
                }
            }
            AppEvent::DownloadProgress {
                download_id,
                received,
                total,
            } => {
                if let Some(win) = self.last_active_window() {
                    win.handle_download_progress(download_id, received, total);
                }
            }
            AppEvent::DownloadStateChanged {
                download_id,
                state,
                reason,
                can_resume,
                received,
                total,
            } => {
                if let Some(win) = self.last_active_window() {
                    win.handle_download_state_changed(
                        download_id,
                        state,
                        reason,
                        can_resume,
                        received,
                        total,
                    );
                }
            }
            AppEvent::WebClearDataFinished {
                message,
                cookies_cleared,
            } => {
                if cookies_cleared {
                    for win in self.windows_snapshot() {
                        win.twitch.renew_device_id();
                    }
                }
                if let Some(win) = self.last_active_window() {
                    win.handle_web_clear_data_finished(message);
                }
            }
            AppEvent::TwitchCookiesCleared { result, temp } => {
                if let Some(win) = self.last_active_window() {
                    win.handle_twitch_cookies_cleared(result, temp);
                }
            }
            AppEvent::TwitchWebSessionRead {
                epoch,
                session,
                temp,
            } => {
                if let Some(win) = self.last_active_window() {
                    win.release_cookie_view(temp);
                }
                self.enqueue(AppEvent::Account {
                    window: None,
                    event: AccountEvent::WebCookies { epoch, session },
                });
            }
            AppEvent::IntegrityPage { job, login } => {
                if let Some(win) = self.last_active_window() {
                    win.open_integrity_page(job, &login);
                }
            }
            AppEvent::IntegrityFound { job, integrity } => {
                if let Some(win) = self.last_active_window() {
                    win.integrity_found(job, integrity);
                }
            }
            AppEvent::IntegrityDone { ok } => {
                for win in self.windows_snapshot() {
                    let actions = win.twitch.integrity_done(ok);
                    win.apply_twitch_actions(actions);
                }
                self.enqueue(AppEvent::Account {
                    window: None,
                    event: AccountEvent::IntegrityDone { ok },
                });
            }
        }
    }

    fn handle_browser_process_failed(self: &Rc<Self>, message: String) {
        let windows = self.windows_snapshot();
        for win in &windows {
            win.handle_browser_process_failed_in_window(&message);
        }
        let parked = std::mem::take(&mut *self.parked_download_webviews.borrow_mut());
        let temp_clear = self.temp_clear_webview.borrow_mut().take();
        let temp_cookies = std::mem::take(&mut *self.temp_cookie_webviews.borrow_mut());
        if let Some(win) = windows.first() {
            win.fail_all_active_downloads("WebView2-processen avslutades oväntat");
        }
        drop(parked);
        drop(temp_clear);
        drop(temp_cookies);
        let integrity = self.integrity_job.borrow_mut().take();
        if integrity.is_some() {
            drop(integrity);
            self.integrity_gate.borrow_mut().failed(Instant::now());
            post_app_event_from_bg(|| AppEvent::IntegrityDone { ok: false });
        }
        let env = self.web_env.borrow_mut().take();
        drop(env);
        let had_engine = self.adblock_runtime.engine.borrow_mut().take().is_some();
        if had_engine {
            trim_process_memory();
        }
        for win in &windows {
            win.sync_ui(false);
            win.schedule_session_save();
        }
    }

    pub fn on_periodic_tick(self: &Rc<Self>, tick: u64) {
        for status in self.updater.events.try_iter() {
            *self.last_update_status.borrow_mut() = Some(status.clone());
            for win in self.windows_snapshot() {
                if let Some(ui) = win.ui.upgrade() {
                    if let Some(notice) = crate::update::show_status(&ui, &status) {
                        win.show_update_notice(&notice);
                    }
                    win.popup.update_menu_state(win.current_menu_state());
                }
            }
        }
        for event in self.updater.versions.try_iter() {
            self.on_version_event(event);
        }
        if self.exiting.get() {
            return;
        }
        let windows = self.windows_snapshot();
        let mut any_visible = false;
        for win in &windows {
            let minimized = win
                .parent_hwnd
                .get()
                .is_some_and(window_ops::is_minimized);
            if !minimized {
                any_visible = true;
                win.relayout(false, None);
            }
            win.check_suspend_candidates();

            let video: Vec<Rc<MpvPlayer>> = win.video_tabs.borrow().values().cloned().collect();
            for player in video {
                player.pump_events();
            }

            let twitch_actions = win.twitch.on_periodic_tick(tick, win.parent_hwnd.get());
            win.apply_twitch_actions(twitch_actions);
        }
        reap_teardowns();

        // Only runs when at least one download is active (zero work when idle).
        if !self.active_downloads.borrow().is_empty()
            && let Some(win) = self.last_active_window()
        {
            win.reconcile_active_downloads();
        }

        self.account.sync();
        if let Some(win) = self.last_active_window() {
            win.check_integrity_job();
        }

        // Sample RAM every 5 s, and never while all windows are minimized.
        if any_visible && tick.is_multiple_of(5) {
            let snapshot = memory::sample();
            self.apply_ram_snapshot(&snapshot);
            memory::log_ram_line(&snapshot.format_log_line(tick));

            if let Some(win) = self.last_active_window() {
                let active_id = win.tabs.borrow().active_id();
                let player = win.video_tabs.borrow().get(&active_id).cloned();
                if let Some(player) = player
                    && let Some(diag) = player.diagnostics_summary()
                {
                    memory::log_ram_line(&diag);
                }
            }
        }
    }

    pub fn schedule_script_step(self: &Rc<Self>, delay: Duration) {
        let weak = Rc::downgrade(self);
        self.script_timer
            .borrow()
            .start(TimerMode::SingleShot, delay, move || {
                if let Some(shared) = weak.upgrade()
                    && let Some(win) = shared.last_active_window()
                {
                    win.run_next_script_step();
                }
            });
    }

    pub fn begin_exit(&self) {
        self.exiting.set(true);
        self.drag.borrow_mut().take();
        *self.script_timer.borrow_mut() = Timer::default();
        *self.restore_guard_timer.borrow_mut() = Timer::default();
        *self.layout_save_timer.borrow_mut() = Timer::default();
        for win in self.windows_snapshot() {
            win.begin_window_close();
        }
    }

    /// Quits the entire browser process cleanly (Menu -> Avsluta / Restart / scripted `quit`).
    pub fn quit_all_windows(&self) {
        self.save_session();
        self.begin_exit();
        for win in self.windows_snapshot() {
            if let Some(hwnd) = win.parent_hwnd.get() {
                window_ops::hide(hwnd);
            }
            if let Some(ui) = win.ui.upgrade() {
                let _ = ui.hide();
            }
        }
        let _ = slint::quit_event_loop();
    }

    pub fn shutdown(&self) -> bool {
        let deadline = self
            .shutdown_deadline
            .get()
            .unwrap_or_else(|| Instant::now() + MPV_SHUTDOWN_WAIT);
        self.shutdown_deadline.set(Some(deadline));
        self.exiting.set(true);
        *self.script_timer.borrow_mut() = Timer::default();
        *self.restore_guard_timer.borrow_mut() = Timer::default();

        let last_active = self.last_active_window();
        let windows = self.windows_snapshot();
        for win in &windows {
            win.begin_window_close();
        }
        if let Some(win) = last_active.as_ref().or_else(|| windows.first()) {
            win.cancel_all_active_downloads_for_shutdown();
        }
        if !self.cfg.read_only {
            for win in &windows {
                win.flush_pending_history_writes();
            }
            self.save_session();
        }
        self.settings_writer.shutdown();
        self.download_store.borrow().shutdown();
        self.store.shutdown();
        if self.restore_guard_active.replace(false) && !self.cfg.read_only {
            let mut stable = RestoreGuardState::default();
            mark_restore_stable(&mut stable);
            save_restore_guard(&memory::app_data_dir(), &stable);
        }

        for win in &windows {
            if let Some(hwnd) = win.parent_hwnd.get() {
                window_ops::hide(hwnd);
            }
            let players: Vec<Rc<MpvPlayer>> = win
                .video_tabs
                .borrow_mut()
                .drain()
                .map(|(_, v)| v)
                .collect();
            drop(players);
            win.twitch.shutdown();
            let web_views: Vec<Rc<WebTab>> = win
                .web_tabs
                .borrow_mut()
                .drain()
                .map(|(_, v)| v)
                .collect();
            drop(web_views);
            self.account.unregister_window(win.window_id);
            let ui_handle = win.window.borrow_mut().take();
            if let Some(ui) = ui_handle {
                let _ = ui.hide();
            }
        }

        let parked_views = std::mem::take(&mut *self.parked_download_webviews.borrow_mut());
        let temp_clear = self.temp_clear_webview.borrow_mut().take();
        let temp_cookies = std::mem::take(&mut *self.temp_cookie_webviews.borrow_mut());
        drop(parked_views);
        drop(temp_clear);
        drop(temp_cookies);
        let integrity = self.integrity_job.borrow_mut().take();
        drop(integrity);
        let env = self.web_env.borrow_mut().take();
        drop(env);
        let had_engine = self.adblock_runtime.engine.borrow_mut().take().is_some();
        if had_engine {
            trim_process_memory();
        }

        if let Some(mut mgr) = self.adblock_list_manager.borrow_mut().take() {
            mgr.stop();
        }

        let drained_windows = self.windows.borrow_mut().clear();
        drop(drained_windows);
        drop(last_active);
        drop(windows);

        let _ = UI_APP.try_with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                *guard = None;
            }
        });

        wait_for_teardowns(deadline)
    }

    pub fn install_ready_update(&self) {
        let auto = self.settings.borrow().auto_update;
        // The writer is shut down by now.
        let set_auto = |on| {
            self.settings.borrow_mut().auto_update = on;
            self.settings_writer.write_now(&self.settings.borrow())
        };
        if let Err(e) = self
            .updater
            .install(self.restart_for_update.get(), auto, set_auto)
        {
            memory::log_ram_line(&format!("[update] {e}"));
        }
    }
}

impl Drop for SharedApp {
    fn drop(&mut self) {
        let _ = UI_APP.try_with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                *guard = None;
            }
        });
    }
}

impl AppController {
    pub fn mark_active(&self) {
        self.shared.mark_window_active(self.window_id);
    }

    fn may_take_focus(&self) -> bool {
        !self.shared.cfg.no_activate && !self.stay_behind.get()
    }

    /// The window was moved, resized, maximized or restored.
    pub fn note_layout_change(&self) {
        self.shared.schedule_layout_save();
    }

    pub fn enqueue_ui(&self, cmd: UiCommand) {
        self.shared.enqueue(AppEvent::Ui(self.window_id, cmd));
    }

    pub fn enqueue_shortcut(&self, action: ShortcutAction) {
        self.shared
            .enqueue(AppEvent::Shortcut(self.window_id, action));
    }

    pub fn enqueue_menu(&self, action: MenuAction) {
        self.shared.enqueue(AppEvent::Menu(self.window_id, action));
    }

    pub fn enqueue_twitch(&self, event: TwitchEvent) {
        self.shared.enqueue(AppEvent::Twitch {
            window: Some(self.window_id),
            event,
        });
    }

    pub fn wire_native_links(self: &Rc<Self>, links: crate::NativeLinks<'_>) {
        let weak = Rc::downgrade(self);
        links.on_open(move |url, force_web, context_menu| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.enqueue_ui(UiCommand::NativeLink {
                    url: url.to_string(),
                    force_web,
                    context_menu,
                });
            }
        });
        let weak = Rc::downgrade(self);
        links.on_current_web_url(move || {
            weak.upgrade()
                .and_then(|ctrl| ctrl.tabs.borrow().active_tab().map(|tab| tab.url.clone()))
                .unwrap_or_default()
                .into()
        });
        let weak = Rc::downgrade(self);
        links.on_current_game_url(move || {
            let Some(ctrl) = weak.upgrade() else { return Default::default() };
            // OpenGame resolves the active channel's validated API slug.
            ctrl.twitch
                .handle_event(TwitchEvent::OpenGame, ctrl.parent_hwnd.get())
                .into_iter()
                .find_map(|action| match action {
                    TwitchAction::NavigateRoute { route, .. } => Some(crate::router::canonical_url(&route)),
                    _ => None,
                })
                .unwrap_or_default()
                .into()
        });
    }

    fn wire_popup_callbacks(self: &Rc<Self>) {
        {
            let weak = Rc::downgrade(self);
            self.popup.on_suggestion_activate(move |url| {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.enqueue_ui(UiCommand::ActivateSuggestion(url));
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.popup.on_suggestion_delete(move |url| {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.enqueue_ui(UiCommand::DeleteHistorySuggestion(url));
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.popup.on_menu_action(move |action| {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.enqueue_menu(action);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.popup.on_visibility_changed(move |_visible| {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.sync_popup_ui_flags();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.popup.on_child_click(move || {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.enqueue_ui(UiCommand::ChildViewClicked);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.popup.on_child_side_button(move |forward| {
                if let Some(ctrl) = weak.upgrade() {
                    ctrl.enqueue_ui(UiCommand::ChildSideButton(forward));
                }
            });
        }
    }

    fn load_adblock_engine(&self, ready: &ReadyCacheInfo) {
        self.shared.load_adblock_engine(ready);
    }

    pub fn set_parent_hwnd(self: &Rc<Self>, hwnd: isize, is_initial: bool) {
        self.parent_hwnd.set(Some(hwnd));
        self.popup.set_owner_hwnd(hwnd);
        self.twitch.set_owner_hwnd(hwnd);

        // Apply saved bookmark bar visibility (lazy: only reads bookmarks if bar is visible).
        if self.bookmark_bar_visible.get() {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_bookmark_bar_visible(true);
            }
            self.sync_bookmark_bar_items();
        }

        let restore = self.pending_restore.borrow_mut().take();
        if let Some(restore) = &restore {
            self.finish_restore(hwnd, restore);
        }

        if is_initial {
            // Apply startup mode (NewTab / CustomUrl) unless SIMPLEBROWSER_NO_RESTORE=1; the
            // tabs of "continue" are in the window already.
            let (startup_mode, startup_url, new_tab_mode, new_tab_url) = {
                let s = self.shared.settings.borrow();
                (
                    s.startup_mode,
                    s.startup_url.clone(),
                    s.new_tab_mode,
                    s.new_tab_url.clone(),
                )
            };
            let restored = if restore.is_some() {
                true
            } else if !self.shared.cfg.no_restore {
                match startup_mode {
                    StartupMode::Continue => false,
                    StartupMode::CustomUrl => {
                        if self.shared.cfg.initial_urls.is_empty()
                            && validate_http_url(&startup_url).is_ok()
                        {
                            let active_id = self.tabs.borrow().active_id();
                            self.navigate_stored_url(active_id, TabKind::Web, startup_url);
                            true
                        } else {
                            false
                        }
                    }
                    StartupMode::NewTab => {
                        if self.shared.cfg.initial_urls.is_empty()
                            && new_tab_mode == NewTabMode::CustomUrl
                            && validate_http_url(&new_tab_url).is_ok()
                        {
                            let active_id = self.tabs.borrow().active_id();
                            self.navigate_stored_url(active_id, TabKind::Web, new_tab_url);
                            true
                        } else {
                            false
                        }
                    }
                }
            } else {
                false
            };

            // Open any URL(s) passed on the command line in addition to restored session tabs.
            if !self.shared.cfg.initial_urls.is_empty() {
                let urls = self.shared.cfg.initial_urls.clone();
                for (idx, raw) in urls.into_iter().enumerate() {
                    if idx == 0 && !restored {
                        let active_id = self.tabs.borrow().active_id();
                        self.navigate_tab_raw(active_id, &raw);
                    } else {
                        let prev_active = self.tabs.borrow().active_id();
                        let new_id = self
                            .tabs
                            .borrow_mut()
                            .open_tab_for_page(OpenPosition::End, true);
                        self.hide_tab_view(prev_active, false);
                        self.navigate_tab_raw(new_id, &raw);
                    }
                }
            }

            self.complete_startup(restore.as_ref().is_some_and(|r| r.load_active));
        }

        self.sync_ui(true);
        self.relayout(true, None);
        self.update_maximized_property();
        self.refresh_chrome_rects(None);
        self.schedule_chrome_rects_refresh(None);
        self.finish_adoption();

        // Focus address bar on initial new tab without eagerly loading history into startup RAM.
        let is_new_tab = self
            .tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::NewTab);
        // Not in a window restored behind another: the focus would bring it forward.
        if is_new_tab && restore.as_ref().is_none_or(|r| r.behind.is_none()) {
            self.ignore_next_focus_load.set(true);
            self.focus_address_bar();
        }

        if is_initial {
            if !self.shared.script_queue.borrow().is_empty() {
                self.shared.schedule_script_step(Duration::from_millis(100));
            }

            // Replay any IPC launches that arrived before `parent_hwnd` was ready.
            let early_forwards: Vec<ForwardedLaunch> =
                self.shared.pending_forwarded.borrow_mut().drain(..).collect();
            for launch in early_forwards {
                self.handle_forwarded_launch(launch);
            }
        }
    }

    pub fn hide_popup(&self) {
        self.popup.hide();
        self.ext_popup.close();
        self.sync_popup_ui_flags();
    }

    /// Stops timers, popup, and hover card owned by this window without ending the process.
    fn begin_window_close(&self) {
        *self.pending_suggest_query.borrow_mut() = None;
        *self.blocked_ui_timer.borrow_mut() = Timer::default();
        self.blocked_ui_timer_armed.set(false);
        *self.title_flush_timer.borrow_mut() = Timer::default();
        *self.spa_visit_timer.borrow_mut() = Timer::default();
        *self.downloads_ui_timer.borrow_mut() = Timer::default();
        self.downloads_ui_timer_armed.set(false);
        self.popup.close_for_exit();
        self.ext_popup.close();
        self.twitch.close_hover_for_exit();
        self.sync_popup_ui_flags();
    }

    /// Closes this single window and frees all of its tabs, web views, mpv players, Twitch
    /// controllers, popup, and hover card. Ends the process cleanly when the last window closes.
    pub fn close_window(self: &Rc<Self>) {
        if self.closing.replace(true) {
            return;
        }
        let is_last = self.shared.window_count() <= 1;

        if !self.shared.cfg.read_only {
            self.flush_pending_history_writes();
            if is_last {
                self.shared.save_session();
            }
        }
        if !is_last && let Some(closed) = self.session_window() {
            remember_closed(&self.shared.closed, Closed::Window(closed));
        }
        if is_last {
            self.shared.exiting.set(true);
        }

        self.begin_window_close();

        // Hide immediately so sound and video disappear before teardown.
        if let Some(hwnd) = self.parent_hwnd.get() {
            window_ops::hide(hwnd);
        }

        // Tear down ONLY this window's video players and Twitch controller (zero borrows held).
        let players: Vec<Rc<MpvPlayer>> = self
            .video_tabs
            .borrow_mut()
            .drain()
            .map(|(_, v)| v)
            .collect();
        drop(players);
        self.twitch.shutdown();

        // Find a surviving window HWND so parked downloads / hidden profile views outlive this window.
        let surviving_hwnd = if !is_last {
            self.shared
                .windows_snapshot()
                .into_iter()
                .filter(|w| w.window_id != self.window_id)
                .find_map(|w| w.parent_hwnd.get())
        } else {
            None
        };

        // Tear down ONLY this window's WebView2 tabs (parking any tab with an active download).
        let web_views: Vec<(i32, Rc<WebTab>)> = self.web_tabs.borrow_mut().drain().collect();
        let mut to_drop = Vec::new();
        for (tab_id, wv) in web_views {
            if twitch_login::with_guard(|g| g.forget(tab_id)) {
                post_account_event_from_bg(AccountEvent::LoginTabGone(tab_id));
            }
            if !is_last && self.has_active_download_for_tab(tab_id) {
                wv.park(!self.has_blob_download_for_tab(tab_id));
                if let Some(target_hwnd) = surviving_hwnd {
                    let _ = wv.reparent(target_hwnd);
                }
                self.shared
                    .parked_download_webviews
                    .borrow_mut()
                    .push((tab_id, wv));
            } else {
                to_drop.push(wv);
            }
        }
        drop(to_drop);

        if let Some(target_hwnd) = surviving_hwnd {
            let mut to_reparent: Vec<Rc<WebTab>> = self
                .shared
                .parked_download_webviews
                .borrow()
                .iter()
                .map(|(_, wv)| Rc::clone(wv))
                .collect();
            if let Some(wv) = self.shared.temp_clear_webview.borrow().as_ref() {
                to_reparent.push(Rc::clone(wv));
            }
            for (_, wv) in self.shared.temp_cookie_webviews.borrow().iter() {
                to_reparent.push(Rc::clone(wv));
            }
            if let Some(job) = self.shared.integrity_job.borrow().as_ref()
                && let Some(wv) = job.view.as_ref()
            {
                to_reparent.push(Rc::clone(wv));
            }
            for wv in to_reparent {
                let _ = wv.reparent(target_hwnd);
            }
        }

        // Clear per-window caches and Slint models to free memory promptly.
        self.favicons.borrow_mut().clear();
        self.hidden_since.borrow_mut().clear();
        self.suspend_pending.borrow_mut().clear();
        self.suspend_retry_after.borrow_mut().clear();
        self.video_urls.borrow_mut().clear();
        self.tab_model.set_vec(Vec::new());
        self.bookmark_bar_model.set_vec(Vec::new());
        self.history_model.set_vec(Vec::new());
        self.bookmarks_page_model.set_vec(Vec::new());
        self.downloads_model.set_vec(Vec::new());
        self.adblock_paused_model.set_vec(Vec::new());

        if is_last {
            // Keep the last `MainWindow` registered until `SharedApp::shutdown()` runs after
            // `slint::run_event_loop()` exits, so winit never drops a window inside its own
            // `on_close_requested` callback and shutdown still cancels any active downloads.
            if let Some(ui) = self.ui.upgrade() {
                let _ = ui.hide();
            }
            self.shared.begin_exit();
            let _ = slint::quit_event_loop();
        } else {
            // Unregister from TwitchAccount and the SharedApp window registry.
            self.shared.account.unregister_window(self.window_id);
            let removed = self.shared.windows.borrow_mut().remove(self.window_id);
            let ui_handle = self.window.borrow_mut().take();

            // The closed window leaves the session.
            self.shared.save_session();
            self.release_env_if_no_web_tabs();
            if !self.shared.any_window_needs_history() {
                self.shared.store.unload_history();
            }
            crate::player::trim_after_teardowns();
            trim_process_memory();

            // Defer dropping `MainWindow` and the last `Rc<AppController>` until after winit
            // returns from `on_close_requested`.
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(ui) = ui_handle {
                    let _ = ui.hide();
                    drop(ui);
                }
                drop(removed);
                trim_process_memory();
            });
        }
    }

    /// The browser menu of the toolbar button (context menus share its popup mode).
    pub fn is_menu_open(&self) -> bool {
        self.popup.mode() == Some(PopupMode::Menu) && !self.popup.is_context_menu()
    }

    pub fn on_main_window_mouse_press(&self, cursor_phys: Option<(f64, f64)>) {
        let Some(mode) = self.popup.mode() else {
            return;
        };
        let Some(ui) = self.ui.upgrade() else {
            self.hide_popup();
            return;
        };
        let scale = f64::from(ui.window().scale_factor()).max(0.5);
        let pt = cursor_phys.map(|(x, y)| ((x / scale) as f32, (y / scale) as f32));
        let keep_open = match (mode, pt) {
            (PopupMode::Menu, Some((x, y))) if !self.popup.is_context_menu() => {
                let bx = ui.get_menu_button_x();
                let by = ui.get_menu_button_y();
                let bw = ui.get_menu_button_width();
                let bh = ui.get_menu_button_height();
                x >= bx && x <= bx + bw && y >= by && y <= by + bh
            }
            (PopupMode::Suggestions, Some((x, y))) => {
                let ax = ui.get_address_bar_x();
                let ay = ui.get_address_bar_y();
                let aw = ui.get_address_bar_width();
                let ah = ui.get_address_bar_height();
                x >= ax && x <= ax + aw && y >= ay && y <= ay + ah
            }
            _ => false,
        };
        if !keep_open {
            self.hide_popup();
        }
    }

    fn sync_popup_ui_flags(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let mode = self.popup.mode();
            ui.set_menu_open(self.is_menu_open());
            ui.set_suggestions_open(mode == Some(PopupMode::Suggestions));
        }
    }

    pub fn parent_hwnd(&self) -> Option<isize> {
        self.parent_hwnd.get()
    }

    pub fn focus_host(&self) {
        if let Some(hwnd) = self.parent_hwnd.get() {
            window_ops::focus_host(hwnd, !self.may_take_focus());
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        self.is_fullscreen_flag.get()
    }

    pub fn is_active_twitch_channel(&self) -> bool {
        self.tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::TwitchChannel)
    }

    pub fn is_twitch_theater(&self) -> bool {
        self.twitch.in_theater()
    }

    fn handle_forwarded_launch(self: &Rc<Self>, launch: ForwardedLaunch) {
        let Some(hwnd) = self.parent_hwnd.get() else {
            self.shared.pending_forwarded.borrow_mut().push(launch);
            return;
        };

        self.hide_popup();
        if launch.urls.is_empty() {
            self.cmd_new_tab();
        } else {
            for url in launch.urls {
                let prev_active = self.tabs.borrow().active_id();
                let next_twitch = matches!(crate::router::resolve(&url), RouteTarget::Native(_));
                let new_id = self
                    .tabs
                    .borrow_mut()
                    .open_tab_for_page(OpenPosition::End, true);
                self.hide_tab_view(prev_active, next_twitch);
                self.navigate_tab_raw(new_id, &url);
            }
            self.sync_ui(true);
            self.relayout(true, None);
            self.schedule_session_save();
        }
        window_ops::bring_to_front(hwnd, self.shared.cfg.no_activate);
    }

    fn apply_account_actions(self: &Rc<Self>, actions: Vec<AccountAction>) {
        for action in actions {
            match action {
                AccountAction::OpenLoginTab { url } => self.open_login_tab(url),
                AccountAction::CloseLoginTab { tab_id, return_to } => {
                    if let Some(owner) = self.shared.window_owning_tab(tab_id) {
                        let was_active = owner.tabs.borrow().active_id() == tab_id;
                        owner.cmd_close_tab(tab_id);
                        // Only go back if the user was still looking at the login page.
                        if was_active
                            && let Some(id) = return_to
                            && let Some(ret_owner) = self.shared.window_owning_tab(id)
                        {
                            ret_owner.cmd_activate_tab(id);
                        }
                    }
                }
                AccountAction::ActivateTab(id) => {
                    if let Some(owner) = self.shared.window_owning_tab(id) {
                        owner.cmd_activate_tab(id);
                    }
                }
                AccountAction::ClearTwitchCookies => self.clear_twitch_cookies(),
                AccountAction::ReadWebSession { epoch } => self.read_twitch_web_session(epoch),
                AccountAction::NeedIntegrity { login, clicked } => {
                    self.need_integrity(login, clicked);
                }
            }
        }
    }

    /// A new tab for logging in to Twitch. The account learns its id before anything loads, so
    /// that the redirect cannot be missed.
    fn open_login_tab(self: &Rc<Self>, url: String) {
        self.hide_popup();
        let prev_active = self.tabs.borrow().active_id();
        let new_id = self
            .tabs
            .borrow_mut()
            .open_tab_for_page(OpenPosition::End, true);
        self.shared.account.login_tab_opened(new_id);
        self.hide_tab_view(prev_active, false);
        self.navigate_tab_to_web(new_id, url, true, true);
    }

    /// An engine of the web profile for cookie work: an open page's, or a hidden one. A hidden
    /// one comes with a number to give to `release_cookie_view` when the work is done.
    fn cookie_view(self: &Rc<Self>) -> Option<(Rc<WebTab>, Option<u64>)> {
        let existing = self
            .web_tabs
            .borrow()
            .values()
            .next()
            .cloned()
            .or_else(|| {
                self.shared
                    .windows_snapshot()
                    .into_iter()
                    .find_map(|w| w.web_tabs.borrow().values().next().cloned())
            })
            .or_else(|| {
                self.shared
                    .parked_download_webviews
                    .borrow()
                    .first()
                    .map(|(_, wv)| Rc::clone(wv))
            });
        if let Some(wv) = existing {
            return Some((wv, None));
        }
        let temp = self.create_hidden_webview().ok()?;
        let job = self.shared.next_cookie_job.get();
        self.shared.next_cookie_job.set(job + 1);
        self.shared.temp_cookie_webviews
            .borrow_mut()
            .push((job, Rc::clone(&temp)));
        Some((temp, Some(job)))
    }

    fn release_cookie_view(&self, temp: Option<u64>) {
        let Some(job) = temp else {
            return;
        };
        let view = {
            let mut views = self.shared.temp_cookie_webviews.borrow_mut();
            let index = views.iter().position(|(id, _)| *id == job);
            index.map(|i| views.swap_remove(i))
        };
        drop(view);
        self.release_env_if_no_web_tabs();
    }

    /// Deletes the twitch.tv cookies of the web profile.
    fn clear_twitch_cookies(self: &Rc<Self>) {
        let Some((wv, temp)) = self.cookie_view() else {
            self.shared.pending_cookie_logout.set(true);
            self.shared.account.web_cookies_cleared(Err(()));
            return;
        };
        let shared_weak = Rc::downgrade(&self.shared);
        let started = twitch_account::delete_twitch_cookies(&wv.core_webview(), move |result| {
            if let Some(shared) = shared_weak.upgrade() {
                shared.enqueue(AppEvent::TwitchCookiesCleared { result, temp });
            }
        });
        if started.is_err() {
            self.shared.enqueue(AppEvent::TwitchCookiesCleared {
                result: Err(()),
                temp,
            });
        }
    }

    /// Reads the twitch.tv web session of the web profile for the account.
    fn read_twitch_web_session(self: &Rc<Self>, epoch: u64) {
        let Some((wv, temp)) = self.cookie_view() else {
            self.shared.enqueue(AppEvent::Account {
                window: None,
                event: AccountEvent::WebCookies {
                    epoch,
                    session: None,
                },
            });
            return;
        };
        let shared_weak = Rc::downgrade(&self.shared);
        let started = twitch_account::read_web_session(&wv.core_webview(), move |session| {
            if let Some(shared) = shared_weak.upgrade() {
                shared.enqueue(AppEvent::TwitchWebSessionRead {
                    epoch,
                    session,
                    temp,
                });
            }
        });
        if started.is_err() {
            self.shared.enqueue(AppEvent::TwitchWebSessionRead {
                epoch,
                session: None,
                temp,
            });
        }
    }

    // -----------------------------------------------------------------------
    // The Client-Integrity token of twitch.tv
    // -----------------------------------------------------------------------

    /// Something the user's web session does needs a token. `clicked`: the user asked for it.
    fn need_integrity(self: &Rc<Self>, login: String, clicked: bool) {
        // The one under way answers everyone.
        if self.shared.integrity_job.borrow().is_some() {
            return;
        }
        let ready = self.twitch.has_integrity();
        let may_start = self.twitch.has_web_session()
            && self.shared.any_window_has_twitch_tabs()
            && self.shared.integrity_gate.borrow().may_start(Instant::now(), clicked);
        if ready || !may_start {
            self.shared.enqueue(AppEvent::IntegrityDone { ok: ready });
            return;
        }
        let id = self.shared.next_integrity_job.get();
        self.shared.next_integrity_job.set(id + 1);
        *self.shared.integrity_job.borrow_mut() = Some(IntegrityJob {
            id,
            view: None,
            deadline: Instant::now() + twitch_integrity::PAGE_TIMEOUT,
            web_epoch: self.twitch.web_epoch(),
        });
        // Queued: creating a view pumps messages, which the event queue allows for.
        self.shared.enqueue(AppEvent::IntegrityPage { job: id, login });
    }

    fn is_integrity_job(&self, job: u64) -> bool {
        self.shared.integrity_job.borrow().as_ref().is_some_and(|j| j.id == job)
    }

    fn open_integrity_page(self: &Rc<Self>, job: u64, login: &str) {
        if !self.is_integrity_job(job) {
            return;
        }
        let opened = (|| -> Option<()> {
            let url = twitch_integrity::page_url(login)?;
            let view = self.create_integrity_view().ok()?;
            // Cancelled while the view was being created.
            if !self.is_integrity_job(job) {
                return Some(());
            }
            if let Some(j) = self.shared.integrity_job.borrow_mut().as_mut() {
                j.view = Some(Rc::clone(&view));
            }
            twitch_integrity::listen(&view.core_webview(), move |integrity| {
                // Never from inside the callback: the view is closed when this is handled.
                post_app_event_from_bg(move || AppEvent::IntegrityFound { job, integrity });
            })
            .ok()?;
            view.navigate(&url).ok()
        })();
        if opened.is_none() {
            self.end_integrity_job(true);
        } else if !self.is_integrity_job(job) {
            self.release_env_if_no_web_tabs();
        }
    }

    /// A muted, invisible page of the web profile that belongs to no tab: nothing it does is
    /// recorded, counted or shown.
    fn create_integrity_view(self: &Rc<Self>) -> Result<Rc<WebTab>, String> {
        let hwnd = self
            .parent_hwnd
            .get()
            .ok_or_else(|| "fönstret är inte redo".to_string())?;
        let shared_env = self.shared.web_env.borrow().clone();
        let ext_enabled = self.shared.settings.borrow().extensions_enabled;
        let view = WebTab::create(WebTabCreateParams {
            tab_id: -998,
            parent_hwnd: hwnd,
            shared_env,
            extensions_enabled: ext_enabled,
            bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            visible: false,
            focused: false,
            // The same browser arguments as the web tabs, which may join this environment.
            muted: self.shared.cfg.muted,
            adblock: Rc::clone(&self.shared.adblock_runtime),
            adblock_env_disabled: true,
            is_fullscreen: Rc::clone(&self.is_fullscreen_flag),
            // The address is a Twitch one and must not open a native page.
            twitch_force_web: true,
            popup: false,
            on_event: Rc::new(|event| {
                if let WebEvent::DownloadStarting { args, .. } = event {
                    // SAFETY: a COM call on the UI thread.
                    let _ = unsafe { args.SetCancel(true) };
                }
            }),
            on_blocked_activity: Rc::new(|| {}),
        })?;
        view.set_muted(true)?;
        let mut env = self.shared.web_env.borrow_mut();
        if env.is_none() {
            *env = Some(view.environment());
            self.shared.web_env_extensions_enabled.set(Some(ext_enabled));
        }
        drop(env);
        Ok(Rc::new(view))
    }

    fn integrity_found(&self, job: u64, integrity: CachedIntegrity) {
        if !self.is_integrity_job(job) {
            return;
        }
        // A new web session since the page was opened has its own token to make.
        self.check_integrity_job();
        if !self.is_integrity_job(job) {
            return;
        }
        *self.shared.cached_integrity.borrow_mut() = Some(integrity.clone());
        for win in self.shared.windows_snapshot() {
            win.twitch.set_integrity(integrity.clone());
        }
        self.shared.integrity_gate.borrow_mut().succeeded();
        self.close_integrity_job();
        post_app_event_from_bg(|| AppEvent::IntegrityDone { ok: true });
    }

    /// Closes the hidden page when its time is up or nothing can use its token any more.
    fn check_integrity_job(&self) {
        let Some((deadline, web_epoch)) = self
            .shared.integrity_job
            .borrow()
            .as_ref()
            .map(|j| (j.deadline, j.web_epoch))
        else {
            return;
        };
        if web_epoch != self.twitch.web_epoch() || !self.shared.any_window_has_twitch_tabs() {
            self.end_integrity_job(false);
        } else if Instant::now() >= deadline {
            self.end_integrity_job(true);
        }
    }

    fn end_integrity_job(&self, failed: bool) {
        if failed {
            self.shared.integrity_gate.borrow_mut().failed(Instant::now());
        }
        self.close_integrity_job();
        post_app_event_from_bg(|| AppEvent::IntegrityDone { ok: false });
    }

    fn close_integrity_job(&self) {
        // Out of the slot before it drops: closing a view can pump messages.
        let job = self.shared.integrity_job.borrow_mut().take();
        drop(job);
        self.release_env_if_no_web_tabs();
    }

    /// A hidden, throwaway WebView2 for work on the web profile when no page is open.
    fn create_hidden_webview(self: &Rc<Self>) -> Result<Rc<WebTab>, String> {
        let hwnd = self
            .parent_hwnd
            .get()
            .ok_or_else(|| "fönstret är inte redo".to_string())?;
        let shared_env = self.shared.web_env.borrow().clone();
        let ext_enabled = self.shared.settings.borrow().extensions_enabled;
        let created = WebTab::create(WebTabCreateParams {
            tab_id: -999,
            parent_hwnd: hwnd,
            shared_env,
            extensions_enabled: ext_enabled,
            bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            visible: false,
            focused: false,
            muted: true,
            adblock: Rc::clone(&self.shared.adblock_runtime),
            adblock_env_disabled: true,
            is_fullscreen: Rc::clone(&self.is_fullscreen_flag),
            twitch_force_web: false,
            popup: false,
            on_event: Rc::new(|_| {}),
            on_blocked_activity: Rc::new(|| {}),
        });
        created.map(Rc::new)
    }

    fn handle_twitch_cookies_cleared(&self, result: Result<u32, ()>, temp: Option<u64>) {
        self.release_cookie_view(temp);
        if result.is_err() {
            self.shared.pending_cookie_logout.set(true);
        }
        self.shared.account.web_cookies_cleared(result);
    }

    fn apply_twitch_actions(self: &Rc<Self>, actions: Vec<TwitchAction>) {
        let mut need_sync = false;
        for action in actions {
            match action {
                TwitchAction::NeedIntegrity { login, clicked } => {
                    self.need_integrity(login, clicked);
                }
                TwitchAction::UpdateTabMeta {
                    tab_id,
                    title,
                    loading,
                    audible,
                    muted,
                } => {
                    let mut title_update: Option<(String, String)> = None;
                    let mut meta_changed = false;
                    if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id)
                        && t.kind.is_twitch()
                    {
                        if let Some(title) = title {
                            if t.title != title {
                                meta_changed = true;
                            }
                            t.title = title.clone();
                            if let Some(recorded_url) = t.last_recorded_url.clone() {
                                title_update = Some((recorded_url, title));
                            }
                        }
                        if let Some(loading) = loading {
                            t.loading = loading;
                        }
                        if let Some(audible) = audible {
                            t.audible = audible;
                        }
                        if let Some(muted) = muted {
                            t.muted = muted;
                        }
                        need_sync = true;
                    }
                    if !self.shared.cfg.read_only
                        && let Some((url, title)) = title_update
                    {
                        self.queue_title_update(tab_id, &url, title);
                    }
                    if meta_changed {
                        self.schedule_session_save();
                    }
                }
                TwitchAction::SetTabAvatar { tab_id, image } => {
                    let is_twitch = self
                        .tabs
                        .borrow()
                        .get(tab_id)
                        .is_some_and(|t| t.kind.is_twitch());
                    if is_twitch {
                        self.favicons.borrow_mut().insert(tab_id, image);
                        if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                            t.has_favicon = true;
                        }
                        need_sync = true;
                    }
                }
                TwitchAction::NavigateRoute {
                    tab_id,
                    route,
                    push_history,
                } => {
                    if need_sync {
                        self.sync_ui(false);
                        need_sync = false;
                    }
                    self.navigate_tab_to_twitch(tab_id, route, push_history, true);
                }
                TwitchAction::OpenAsWeb { tab_id, url } => {
                    if need_sync {
                        self.sync_ui(false);
                        need_sync = false;
                    }
                    self.open_twitch_tab_as_web(tab_id, url);
                }
                TwitchAction::OpenExternalWeb(url) => {
                    if need_sync {
                        self.sync_ui(false);
                        need_sync = false;
                    }
                    if url.starts_with("https://") {
                        let force_twitch_web = crate::router::is_twitch_domain(&url);
                        let prev_active = self.tabs.borrow().active_id();
                        let new_id = self
                            .tabs
                            .borrow_mut()
                            .open_tab_for_page(OpenPosition::End, true);
                        self.hide_tab_view(prev_active, false);
                        self.navigate_tab_to_web(new_id, url, true, force_twitch_web);
                    }
                }
                TwitchAction::PopoutPlayer { url } => {
                    if need_sync {
                        self.sync_ui(false);
                        need_sync = false;
                    }
                    let (pos, _) = self.new_window_placement();
                    let pop_win = crate::open_browser_window(
                        &self.shared,
                        crate::MainWindowPlacement {
                            pos,
                            size: Some((800, 500)),
                            no_activate: self.shared.cfg.no_activate,
                            cloaked: false,
                        },
                        false,
                    );
                    pop_win.cmd_navigate(&url);
                }
                TwitchAction::PopoutChat { url } => {
                    if need_sync {
                        self.sync_ui(false);
                        need_sync = false;
                    }
                    let (pos, _) = self.new_window_placement();
                    let pop_win = crate::open_browser_window(
                        &self.shared,
                        crate::MainWindowPlacement {
                            pos,
                            size: Some((420, 720)),
                            no_activate: self.shared.cfg.no_activate,
                            cloaked: false,
                        },
                        false,
                    );
                    pop_win.cmd_navigate(&url);
                }
                TwitchAction::ToggleFullscreen => {
                    if need_sync {
                        self.sync_ui(false);
                        need_sync = false;
                    }
                    self.toggle_user_fullscreen();
                }
            }
        }
        if need_sync {
            self.sync_ui(false);
        }
    }

    fn handle_ui_command(self: &Rc<Self>, cmd: UiCommand) {
        match cmd {
            UiCommand::NewTab => self.cmd_new_tab(),
            UiCommand::CloseTab(id) => self.cmd_close_tab(id),
            UiCommand::ActivateTab(id) => self.cmd_activate_tab(id),
            UiCommand::ToggleTabMute(id) => self.cmd_toggle_tab_mute(id),
            UiCommand::MoveTab(id, new_idx) => self.cmd_move_tab(id, new_idx),
            UiCommand::Navigate(raw) => self.cmd_navigate(&raw),
            UiCommand::AddressEdited(txt) => self.cmd_address_edited(&txt),
            UiCommand::AddressFocusChanged(focused) => self.cmd_address_focus_changed(focused),
            UiCommand::AddressKeyDown => self.cmd_address_key_down(),
            UiCommand::AddressKeyUp => self.cmd_address_key_up(),
            UiCommand::AddressShiftDelete => self.cmd_address_shift_delete(),
            UiCommand::AddressDismissSuggestions => self.cmd_address_dismiss_suggestions(),
            UiCommand::AddressAcceptInline => self.cmd_address_accept_inline(),
            UiCommand::AddressClearInline => self.cmd_address_clear_inline(),
            UiCommand::AddressCancelled => self.cmd_address_cancelled(),
            UiCommand::ActivateSuggestion(url) => self.cmd_activate_suggestion(url),
            UiCommand::DeleteHistorySuggestion(url) => self.cmd_delete_history_suggestion(&url),
            UiCommand::TabMenu(id) => self.show_tab_menu(id),
            UiCommand::TabAction(id, action) => self.tab_menu_action(id, action),
            UiCommand::MoveTabToWindow(id, window) => {
                self.shared.move_tab(id, window, usize::MAX);
            }
            UiCommand::ChildViewClicked => self.cmd_child_view_clicked(),
            UiCommand::ChildSideButton(forward) => self.child_side_button(forward),
            UiCommand::ToggleBookmark => self.cmd_toggle_bookmark(),
            UiCommand::ToggleMenu => self.cmd_toggle_menu(),
            UiCommand::OpenUrl(url) => {
                let active_id = self.tabs.borrow().active_id();
                self.hide_popup();
                self.clear_address_focus();
                self.navigate_stored_url(active_id, TabKind::Web, url);
            }
            UiCommand::NativeLink {
                url,
                force_web,
                context_menu,
            } => {
                if context_menu {
                    let entries =
                        crate::popup::link_menu_entries(crate::router::is_twitch_domain(&url));
                    let weak = Rc::downgrade(self);
                    self.focus_host();
                    self.popup.show_context(entries, move |action, _| {
                        if let Some(ctrl) = weak.upgrade() {
                            if action == ContextAction::CopyLink {
                                ctrl.popup.copy_link(&url);
                            } else {
                                ctrl.open_link(
                                    url.clone(),
                                    force_web || action == ContextAction::OpenWeb,
                                    action == ContextAction::OpenForeground,
                                );
                            }
                        }
                    });
                } else {
                    self.open_link(url, force_web, false);
                }
            }
            UiCommand::OpenBookmarksPage => self.cmd_open_bookmarks(),
            UiCommand::HistorySearchChanged(q) => self.cmd_history_search_changed(q),
            UiCommand::HistoryDeleteUrl(url) => self.cmd_history_delete_url(&url),
            UiCommand::HistoryClear(range) => self.cmd_history_clear(range),
            UiCommand::BookmarksSearchChanged(q) => self.cmd_bookmarks_search_changed(q),
            UiCommand::BookmarkRename(id, title) => self.cmd_bookmark_rename(id, &title),
            UiCommand::BookmarkDelete(id) => self.cmd_bookmark_delete(id),
            UiCommand::BookmarkMoveUp(id) => self.cmd_bookmark_move(id, -1),
            UiCommand::BookmarkMoveDown(id) => self.cmd_bookmark_move(id, 1),
            UiCommand::DownloadsSearchChanged(q) => self.cmd_downloads_search_changed(q),
            UiCommand::DownloadPause(id) => self.cmd_download_pause(id),
            UiCommand::DownloadResume(id) => self.cmd_download_resume(id),
            UiCommand::DownloadCancel(id) => self.cmd_download_cancel(id),
            UiCommand::DownloadOpen(id) => self.cmd_download_open(id),
            UiCommand::DownloadShowInFolder(id) => self.cmd_download_show_in_folder(id),
            UiCommand::DownloadRemove(id) => self.cmd_download_remove(id),
            UiCommand::DownloadsClearFinished => self.cmd_downloads_clear_finished(),
            UiCommand::DownloadsOpenFolder => self.cmd_downloads_open_folder(),
            UiCommand::ExtensionToolbarClicked(id, x, y) => {
                self.cmd_extension_toolbar_clicked(&id, (x, y));
            }
            UiCommand::ExtensionsSetEnabled(v) => self.cmd_extensions_set_enabled(v),
            UiCommand::ExtensionsPickAndAdd => self.cmd_extensions_pick_and_add(),
            UiCommand::ExtensionsRefresh => self.sync_extensions_from_profile(false),
            UiCommand::ExtensionToggleEnabled(id, v) => {
                self.cmd_extension_set_enabled(&id, v);
            }
            UiCommand::ExtensionTogglePinned(id, v) => self.cmd_extension_set_pinned(&id, v),
            UiCommand::ExtensionRemove(id) => self.cmd_extension_remove(&id),
            UiCommand::ExtensionOpenPopup(id) => self.cmd_extension_open_popup_default(&id),
            UiCommand::ExtensionOpenOptions(id) => self.cmd_extension_open_options(&id),
            UiCommand::ConfirmCloseWithDownloads => self.cmd_confirm_close_with_downloads(),
            UiCommand::CancelCloseWithDownloads => self.cmd_cancel_close_with_downloads(),
            UiCommand::SettingsSetSearchEngine(e) => self.cmd_settings_set_search_engine(&e),
            UiCommand::SettingsSetCustomSearchUrl(u) => self.cmd_settings_set_custom_search_url(&u),
            UiCommand::SettingsSetStartupMode(m) => self.cmd_settings_set_startup_mode(&m),
            UiCommand::SettingsSetStartupUrl(u) => self.cmd_settings_set_startup_url(&u),
            UiCommand::SettingsSetNewTabMode(m) => self.cmd_settings_set_new_tab_mode(&m),
            UiCommand::SettingsSetNewTabUrl(u) => self.cmd_settings_set_new_tab_url(&u),
            UiCommand::SettingsSetAdblockEnabled(v) => self.cmd_settings_set_adblock_enabled(v),
            UiCommand::SettingsRemoveAdblockSite(s) => self.cmd_settings_remove_adblock_site(&s),
            UiCommand::SettingsSetBookmarkBarVisible(v) => {
                self.cmd_settings_set_bookmark_bar_visible(v)
            }
            UiCommand::SettingsSetLightTheme(v) => self.cmd_settings_set_light_theme(v),
            UiCommand::SettingsPickDownloadDir => self.cmd_settings_pick_download_dir(),
            UiCommand::SettingsResetDownloadDir => self.cmd_settings_reset_download_dir(),
            UiCommand::SettingsSetAskWhereToSave(v) => self.cmd_settings_set_ask_where_to_save(v),
            UiCommand::SettingsSetTwitchAutoClaim(v) => self.cmd_settings_set_twitch_auto_claim(v),
            UiCommand::SettingsSetTwitchBlockAds(v) => self.cmd_settings_set_twitch_block_ads(v),
            UiCommand::SettingsSetTwitchHiddenVideoMinutes(m) => {
                self.cmd_settings_set_twitch_hidden_video_minutes(m)
            }
            UiCommand::SettingsSetSuspendMinutes(m) => self.cmd_settings_set_suspend_minutes(m),
            UiCommand::SettingsSetDefaultZoom(z) => self.cmd_settings_set_default_zoom(z),
            UiCommand::SettingsClearBrowsingData {
                history,
                cookies,
                cache,
                range,
            } => self.cmd_settings_clear_browsing_data(history, cookies, cache, range),
            UiCommand::SettingsOpenDataDir => self.cmd_settings_open_data_dir(),
            UiCommand::GoBack => self.cmd_go_back(),
            UiCommand::GoForward => self.cmd_go_forward(),
            UiCommand::Reload => self.cmd_reload(),
            UiCommand::StopLoading => self.cmd_stop_loading(),
            UiCommand::ToggleAdblockSite => self.cmd_toggle_adblock_site(),
        }
    }

    fn handle_menu_action(self: &Rc<Self>, action: MenuAction) {
        self.sync_popup_ui_flags();
        match action {
            MenuAction::NewTab => self.cmd_new_tab(),
            MenuAction::NewWindow => self.cmd_new_window(),
            MenuAction::History => self.cmd_open_history(),
            MenuAction::Bookmarks => self.cmd_open_bookmarks(),
            MenuAction::ToggleBookmarkBar => self.cmd_toggle_bookmark_bar(),
            MenuAction::FindInPage => self.cmd_find_in_page(),
            MenuAction::ZoomOut => self.cmd_zoom_out(),
            MenuAction::ZoomReset => self.cmd_zoom_reset(),
            MenuAction::ZoomIn => self.cmd_zoom_in(),
            MenuAction::Print => self.cmd_print(),
            MenuAction::Downloads => self.cmd_open_downloads(),
            MenuAction::Extensions => self.cmd_open_extensions(),
            MenuAction::Settings => self.cmd_open_settings(),
            MenuAction::Restart | MenuAction::Exit => {
                if action == MenuAction::Restart
                    && let Some(why) = self.shared.updater.blocker()
                {
                    self.show_update_notice(why);
                    return;
                }
                self.shared.restart_for_update.set(action == MenuAction::Restart);
                if self.should_block_quit_for_downloads() {
                    self.show_close_confirm_bar(true);
                    return;
                }
                self.shared.quit_all_windows();
            }
        }
    }

    fn handle_shortcut(self: &Rc<Self>, action: ShortcutAction) {
        match action {
            ShortcutAction::NewTab => self.cmd_new_tab(),
            ShortcutAction::NewWindow => self.cmd_new_window(),
            ShortcutAction::CloseActiveTab => {
                let id = self.tabs.borrow().active_id();
                self.cmd_close_tab(id);
            }
            ShortcutAction::ReopenClosedTab => self.cmd_reopen_last_closed(),
            ShortcutAction::NextTab => {
                let prev_active = self.tabs.borrow().active_id();
                let id = self.tabs.borrow_mut().cycle_next();
                if id != prev_active {
                    let next_twitch = self
                        .tabs
                        .borrow()
                        .get(id)
                        .is_some_and(|t| t.kind.is_twitch());
                    self.hide_tab_view(prev_active, next_twitch);
                    self.activate_tab_views(id, true);
                    self.schedule_session_save();
                }
            }
            ShortcutAction::PrevTab => {
                let prev_active = self.tabs.borrow().active_id();
                let id = self.tabs.borrow_mut().cycle_prev();
                if id != prev_active {
                    let next_twitch = self
                        .tabs
                        .borrow()
                        .get(id)
                        .is_some_and(|t| t.kind.is_twitch());
                    self.hide_tab_view(prev_active, next_twitch);
                    self.activate_tab_views(id, true);
                    self.schedule_session_save();
                }
            }
            ShortcutAction::ActivateTabIndex(idx) => {
                let prev_active = self.tabs.borrow().active_id();
                let target = self.tabs.borrow_mut().activate_index(idx);
                if let Some(id) = target
                    && id != prev_active
                {
                    let next_twitch = self
                        .tabs
                        .borrow()
                        .get(id)
                        .is_some_and(|t| t.kind.is_twitch());
                    self.hide_tab_view(prev_active, next_twitch);
                    self.activate_tab_views(id, true);
                    self.schedule_session_save();
                }
            }
            ShortcutAction::ActivateLastTab => {
                let prev_active = self.tabs.borrow().active_id();
                let id = self.tabs.borrow_mut().activate_last();
                if id != prev_active {
                    let next_twitch = self
                        .tabs
                        .borrow()
                        .get(id)
                        .is_some_and(|t| t.kind.is_twitch());
                    self.hide_tab_view(prev_active, next_twitch);
                    self.activate_tab_views(id, true);
                    self.schedule_session_save();
                }
            }
            ShortcutAction::FocusAddress => {
                self.focus_address_bar();
            }
            ShortcutAction::Reload => self.cmd_reload(),
            ShortcutAction::GoBack => self.cmd_go_back(),
            ShortcutAction::GoForward => self.cmd_go_forward(),
            ShortcutAction::ToggleFullscreen => self.toggle_user_fullscreen(),
            ShortcutAction::ExitFullscreen => self.exit_all_fullscreen(),
            ShortcutAction::ToggleBookmark => self.cmd_toggle_bookmark(),
            ShortcutAction::OpenHistory => self.cmd_open_history(),
            ShortcutAction::OpenBookmarks => self.cmd_open_bookmarks(),
            ShortcutAction::ToggleBookmarkBar => self.cmd_toggle_bookmark_bar(),
            ShortcutAction::OpenDownloads => self.cmd_open_downloads(),
            ShortcutAction::OpenSettings => self.cmd_open_settings(),
            ShortcutAction::FindInPage => self.cmd_find_in_page(),
            ShortcutAction::Print => self.cmd_print(),
            ShortcutAction::ZoomIn => self.cmd_zoom_in(),
            ShortcutAction::ZoomOut => self.cmd_zoom_out(),
            ShortcutAction::ZoomReset => self.cmd_zoom_reset(),
            ShortcutAction::ToggleMuteTab => {
                let id = self.tabs.borrow().active_id();
                self.cmd_toggle_tab_mute(id);
            }
        }
    }

    fn handle_web_event(self: &Rc<Self>, event: WebEvent) {
        match event {
            WebEvent::TitleChanged { tab_id, title } => {
                let mut committed_url: Option<String> = None;
                let mut recorded_url: Option<String> = None;
                let mut next_title_opt: Option<String> = None;
                let changed = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id) {
                        if t.kind == TabKind::Web {
                            let next_title = if title.trim().is_empty() {
                                fallback_title_from_url(&t.url)
                            } else {
                                title
                            };
                            let title_changed = t.title != next_title;
                            t.title = next_title.clone();
                            committed_url = t.committed_url.clone();
                            recorded_url = t.last_recorded_url.clone();
                            next_title_opt = Some(next_title);
                            title_changed
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if let (Some(committed), Some(next_title)) = (committed_url, next_title_opt) {
                    let spa_outcome = self.spa_visits.borrow_mut().on_title_changed(
                        tab_id,
                        &committed,
                        &next_title,
                        Instant::now(),
                    );
                    match spa_outcome {
                        SpaTitleOutcome::CommitNow(visit) => {
                            self.commit_spa_visit(visit);
                            self.arm_spa_visit_timer();
                        }
                        SpaTitleOutcome::UpdatedPending => {
                            // Pending SPA URL will be recorded with the new title once stable;
                            // do not overwrite the previous URL's title in history.jsonl.
                        }
                        SpaTitleOutcome::NotPending => {
                            if !self.shared.cfg.read_only
                                && let Some(recorded) = recorded_url
                                && sanitize_http_url(&committed).as_deref()
                                    == Some(recorded.as_str())
                                && !next_title.trim().is_empty()
                            {
                                self.queue_title_update(tab_id, &recorded, next_title);
                            }
                        }
                    }
                }
                if changed {
                    self.sync_ui(false);
                    self.schedule_session_save();
                }
            }
            WebEvent::SourceChanged {
                tab_id,
                url,
                is_new_document,
                can_go_back,
                can_go_forward,
            } => {
                let mut clear_force_web = false;
                let mut pending_spa_action: Option<Option<(String, String, String)>> = None;
                let mut url_changed_for_session = false;
                let changed = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id) {
                        if t.kind == TabKind::Web {
                            if !url.is_empty()
                                && (url != "about:blank" || t.committed_url.is_some())
                            {
                                let prev_committed = t.committed_url.clone();
                                let had_committed = prev_committed.is_some();
                                let url_changed =
                                    had_committed && prev_committed.as_deref() != Some(url.as_str());
                                t.committed_url = Some(url.clone());
                                if !is_new_document && !t.loading && t.last_good_url.is_some() {
                                    // In-document SPA navigation (history.pushState / replaceState / hash).
                                    t.last_good_url = Some(url.clone());
                                    if prev_committed
                                        .as_deref()
                                        .is_some_and(|prev| pushstate_url_changed(prev, &url))
                                    {
                                        if should_record_history_url(&url)
                                            && !twitch_login::is_login_tab(tab_id)
                                            && let Some(clean) = sanitize_http_url(&url)
                                        {
                                            let same_as_recorded = t
                                                .last_recorded_url
                                                .as_deref()
                                                .and_then(url_without_fragment)
                                                == url_without_fragment(&clean);
                                            if same_as_recorded {
                                                pending_spa_action = Some(None);
                                            } else {
                                                pending_spa_action = Some(Some((
                                                    clean,
                                                    url.clone(),
                                                    t.title.clone(),
                                                )));
                                            }
                                        } else {
                                            pending_spa_action = Some(None);
                                        }
                                    }
                                }
                                if url_changed && !can_go_forward {
                                    t.history.truncate_forward();
                                }
                                t.history.update_current_url(HistoryMode::Web, &url);
                                if t.twitch_force_web && crate::router::leaves_twitch_domain(&url) {
                                    t.twitch_force_web = false;
                                    clear_force_web = true;
                                }
                                url_changed_for_session = t.url != url;
                                t.url = url;
                            }
                            t.web_can_go_back = can_go_back;
                            t.web_can_go_forward = can_go_forward;
                            t.refresh_nav_flags();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if let Some(action) = pending_spa_action {
                    match action {
                        Some((clean, raw, title)) => {
                            self.spa_visits.borrow_mut().schedule(
                                tab_id,
                                clean,
                                raw,
                                title,
                                Instant::now(),
                            );
                        }
                        None => {
                            self.spa_visits.borrow_mut().cancel(tab_id);
                        }
                    }
                    self.arm_spa_visit_timer();
                }
                if clear_force_web
                    && let Some(wv) = self.web_tabs.borrow().get(&tab_id).cloned()
                {
                    wv.set_twitch_force_web(false);
                }
                if changed {
                    self.sync_ui(false);
                    if url_changed_for_session {
                        self.schedule_session_save();
                    }
                }
            }
            WebEvent::HistoryChanged {
                tab_id,
                url,
                can_go_back,
                can_go_forward,
            } => {
                let mut clear_force_web = false;
                let changed = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id) {
                        if t.kind == TabKind::Web {
                            // Ignore the synthetic initial `about:blank` before a real URL commits
                            // (WebView2 starts empty because we create without initial_url).
                            if !url.is_empty()
                                && (url != "about:blank" || t.committed_url.is_some())
                            {
                                let had_committed = t.committed_url.is_some();
                                let url_changed =
                                    had_committed && t.committed_url.as_deref() != Some(url.as_str());
                                t.committed_url = Some(url.clone());
                                if !t.loading && t.last_good_url.is_some() {
                                    t.last_good_url = Some(url.clone());
                                }
                                if url_changed && !can_go_forward {
                                    t.history.truncate_forward();
                                }
                                t.history.update_current_url(HistoryMode::Web, &url);
                                if t.twitch_force_web && crate::router::leaves_twitch_domain(&url) {
                                    t.twitch_force_web = false;
                                    clear_force_web = true;
                                }
                                t.url = url;
                            }
                            t.web_can_go_back = can_go_back;
                            t.web_can_go_forward = can_go_forward;
                            t.refresh_nav_flags();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if clear_force_web
                    && let Some(wv) = self.web_tabs.borrow().get(&tab_id).cloned()
                {
                    wv.set_twitch_force_web(false);
                }
                if changed {
                    self.sync_ui(false);
                }
            }
            WebEvent::NavigationStarting { tab_id } => {
                // Never update address bar or lock icon from pending NavigationStarting URLs!
                let changed = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id) {
                        if t.kind == TabKind::Web {
                            t.loading = true;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if changed {
                    self.sync_ui(false);
                }
            }
            WebEvent::TwitchRouteIntercepted {
                tab_id,
                route,
                user_initiated,
                traversal,
            } => {
                // `Some(push)` when the tab is to turn native.
                let push = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id)
                        && t.kind == TabKind::Web
                        && !t.twitch_force_web
                    {
                        // A redirect (nothing committed, or the page went there on its own)
                        // replaces the current entry, or Back would only redirect again. So does
                        // back/forward/reload: it moves within the history, it adds nothing.
                        let redirect =
                            t.committed_url.is_none() || !user_initiated || traversal;
                        if redirect {
                            t.history.replace_current(
                                crate::router::canonical_url(&route),
                                HistoryMode::Native,
                            );
                        } else if let Some(prev_url) = t.committed_url.clone() {
                            t.history.update_current_url(HistoryMode::Web, &prev_url);
                        }
                        Some(!redirect)
                    } else {
                        None
                    }
                };
                if let Some(push) = push {
                    self.navigate_tab_to_twitch(tab_id, route, push, user_initiated);
                }
            }
            WebEvent::NavigationCompleted {
                tab_id,
                url,
                title,
                is_success,
                committed,
                can_go_back,
                can_go_forward,
            } => {
                let mut clear_force_web = false;
                let mut visit_to_record: Option<(String, String, String)> = None;
                let changed = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id) {
                        if t.kind == TabKind::Web {
                            t.loading = false;
                            if !url.is_empty()
                                && (url != "about:blank" || t.committed_url.is_some())
                            {
                                t.committed_url = Some(url.clone());
                                t.last_good_url = Some(url.clone());
                                t.history.update_current_url(HistoryMode::Web, &url);
                                if t.twitch_force_web && crate::router::leaves_twitch_domain(&url) {
                                    t.twitch_force_web = false;
                                    clear_force_web = true;
                                }
                                t.url = url.clone();
                            }
                            if !title.trim().is_empty() {
                                t.title = title;
                            } else if t.title.trim().is_empty() {
                                t.title = fallback_title_from_url(&t.url);
                            }
                            t.web_can_go_back = can_go_back;
                            t.web_can_go_forward = can_go_forward;
                            t.refresh_nav_flags();

                            // Record visit ONLY when main-frame navigation committed AND succeeded,
                            // skipping reloads (same URL as last_recorded_url), error pages, non-http, and userinfo.
                            if is_success
                                && committed
                                && should_record_history_url(&url)
                                && !twitch_login::is_login_tab(tab_id)
                                && let Some(clean) = sanitize_http_url(&url)
                                && t.last_recorded_url.as_deref() != Some(clean.as_str())
                            {
                                t.last_recorded_url = Some(clean.clone());
                                visit_to_record = Some((clean, url, t.title.clone()));
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                self.spa_visits.borrow_mut().cancel(tab_id);
                self.arm_spa_visit_timer();
                if let Some((clean, visit_url, visit_title)) = visit_to_record {
                    self.flush_and_remove_tab_title(tab_id);
                    self.title_writes.borrow_mut().on_visit_recorded(
                        tab_id,
                        clean,
                        visit_title.clone(),
                    );
                    if !self.shared.cfg.read_only {
                        self.shared.store.record_visit(&visit_url, &visit_title);
                    }
                }
                if clear_force_web
                    && let Some(wv) = self.web_tabs.borrow().get(&tab_id).cloned()
                {
                    wv.set_twitch_force_web(false);
                }
                if changed {
                    self.sync_ui(false);
                    self.schedule_session_save();
                }
            }
            WebEvent::NavigationFailed {
                tab_id,
                url,
                message,
                can_go_back,
                can_go_forward,
            } => {
                let state = self
                    .tabs
                    .borrow()
                    .get(tab_id)
                    .filter(|t| t.kind == TabKind::Web)
                    .map(|t| t.last_good_url.is_some());
                let Some(has_committed_history) = state else {
                    return;
                };

                self.favicons.borrow_mut().remove(&tab_id);
                // Always change tab kind BEFORE potentially destroying the WebView2 so the
                // shared environment is released when the last web tab fails without history.
                if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                    t.kind = TabKind::Error;
                    t.last_recorded_url = None;
                    if !url.is_empty() {
                        t.url = url;
                    }
                    t.title = fallback_title_from_url(&t.url);
                    t.loading = false;
                    t.audible = false;
                    t.has_favicon = false;
                    t.error_text = message;
                    if has_committed_history {
                        t.committed_url = t.last_good_url.clone();
                        t.web_can_go_back = can_go_back;
                        t.web_can_go_forward = can_go_forward;
                        t.error_in_history = can_go_back;
                    } else {
                        t.committed_url = None;
                        t.last_good_url = None;
                        t.suspended = false;
                        t.web_can_go_back = false;
                        t.web_can_go_forward = false;
                        t.error_in_history = false;
                    }
                    t.refresh_nav_flags();
                }

                if has_committed_history {
                    // Keep the WebView2 alive and hidden so Back history is preserved.
                    let wv = self.web_tabs.borrow().get(&tab_id).cloned();
                    if let Some(wv) = wv {
                        let _ = wv.set_visible(false);
                        wv.set_memory_usage_low(true);
                        self.hidden_since.borrow_mut().insert(tab_id, Instant::now());
                    }
                } else {
                    self.destroy_web_tab(tab_id);
                }

                if self.fullscreen.borrow().html_fullscreen_tab == Some(tab_id) {
                    self.fullscreen.borrow_mut().html_fullscreen_tab = None;
                    self.apply_fullscreen_state();
                }
                self.spa_visits.borrow_mut().cancel(tab_id);
                self.arm_spa_visit_timer();
                self.flush_and_remove_tab_title(tab_id);
                if self.tabs.borrow().active_id() == tab_id {
                    self.focus_host();
                }
                self.sync_ui(true);
                self.schedule_session_save();
            }
            WebEvent::NewWindowRequested {
                opener_tab_id,
                uri,
                env,
                args,
                deferral,
            } => {
                self.handle_new_window_request(opener_tab_id, uri, env, args, deferral);
            }
            WebEvent::FaviconChanged { tab_id, favicon } => {
                let tab_url = {
                    let tabs = self.tabs.borrow();
                    match tabs.get(tab_id) {
                        Some(t) if t.kind == TabKind::Web => t.url.clone(),
                        _ => return,
                    }
                };
                let mut saved_img = None;
                let has = if let Some(decoded) = favicon {
                    if let Some(img) = decoded_favicon_to_slint_image(decoded) {
                        self.favicons.borrow_mut().insert(tab_id, img.clone());
                        saved_img = Some(img);
                        true
                    } else {
                        self.favicons.borrow_mut().remove(&tab_id);
                        false
                    }
                } else {
                    self.favicons.borrow_mut().remove(&tab_id);
                    false
                };
                if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                    t.has_favicon = has;
                }
                if let Some(img) = saved_img
                    && self.shared.any_bookmark_ui_visible()
                    && let Some(host) = bookmark_favicon_host(&tab_url)
                    && self.shared.store.bookmarks().iter().any(|b| {
                        bookmark_favicon_host(&b.url).as_deref() == Some(host.as_str())
                    })
                {
                    self.shared.store_bookmark_favicon(&tab_url, &img);
                    self.shared.broadcast_bookmarks_changed();
                }
                self.sync_ui(false);
            }
            WebEvent::AudibleChanged { tab_id, audible } => {
                let changed = {
                    let mut tabs = self.tabs.borrow_mut();
                    if let Some(t) = tabs.get_mut(tab_id) {
                        if t.kind == TabKind::Web {
                            t.audible = audible;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if changed {
                    self.sync_ui(false);
                }
            }
            WebEvent::ProcessFailed {
                tab_id,
                browser_exited,
                message,
            } => {
                self.handle_process_failed(tab_id, browser_exited, message);
            }
            WebEvent::HtmlFullscreenChanged { tab_id, fullscreen } => {
                let is_active = self.tabs.borrow().active_id() == tab_id;
                if fullscreen && is_active {
                    self.fullscreen.borrow_mut().html_fullscreen_tab = Some(tab_id);
                    self.apply_fullscreen_state();
                } else if !fullscreen
                    && self.fullscreen.borrow().html_fullscreen_tab == Some(tab_id)
                {
                    self.fullscreen.borrow_mut().html_fullscreen_tab = None;
                    self.apply_fullscreen_state();
                }
            }
            WebEvent::WindowCloseRequested { tab_id } => {
                self.cmd_close_tab(tab_id);
            }
            WebEvent::SuspendCompleted { tab_id, succeeded } => {
                self.suspend_pending.borrow_mut().remove(&tab_id);
                let is_still_hidden_web = {
                    let tabs = self.tabs.borrow();
                    tabs.active_id() != tab_id
                        && tabs
                            .get(tab_id)
                            .is_some_and(|t| t.kind == TabKind::Web)
                };
                if !is_still_hidden_web {
                    // Tab was activated (or closed) while TrySuspend was in flight -> resume immediately.
                    // Clone Rc out BEFORE calling COM so no RefCell borrow is held across resume().
                    let wv = self.web_tabs.borrow().get(&tab_id).cloned();
                    if let Some(wv) = wv {
                        wv.resume();
                        wv.set_memory_usage_low(false);
                    }
                    if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                        t.suspended = false;
                    }
                } else if succeeded {
                    self.suspend_retry_after.borrow_mut().remove(&tab_id);
                    if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                        t.suspended = true;
                    }
                } else {
                    // Back off 30 s before retrying a refused suspend.
                    self.suspend_retry_after
                        .borrow_mut()
                        .insert(tab_id, Instant::now() + SUSPEND_RETRY_BACKOFF);
                }
            }
            WebEvent::ZoomFactorChanged {
                tab_id,
                zoom_percent,
            } => {
                if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                    t.zoom_percent = zoom_percent;
                }
                if self.tabs.borrow().active_id() == tab_id
                    && self.popup.mode() == Some(PopupMode::Menu)
                {
                    self.popup.update_menu_state(self.current_menu_state());
                }
            }
            WebEvent::DownloadStarting {
                tab_id,
                operation,
                args,
                deferral,
                uri,
                content_disposition,
                mime_type,
                default_result_path,
                total_bytes,
            } => {
                self.handle_download_starting(
                    tab_id,
                    operation,
                    args,
                    deferral,
                    uri,
                    content_disposition,
                    mime_type,
                    default_result_path,
                    total_bytes,
                );
            }
            WebEvent::GotFocus { .. } => {
                // Drop any unsent address-bar edit, hide popups, and sync back to the committed URL.
                *self.pending_suggest_query.borrow_mut() = None;
                self.hide_popup();
                self.clear_address_focus();
                self.sync_ui(true);
                self.maybe_unload_history();
            }
            WebEvent::Shortcut { action, .. } => self.handle_shortcut(action),
        }
    }

    fn handle_browser_process_failed_in_window(self: &Rc<Self>, message: &str) {
        let affected: Vec<i32> = self.tabs.borrow().web_tab_ids();
        let mut crashed_ids = Vec::new();
        {
            let mut tabs = self.tabs.borrow_mut();
            for id in &affected {
                // Never clobber unloaded restored tabs: they have no WebView2 process yet
                // and must keep their kind/URL intact for lazy loading on activation.
                if let Some(t) = tabs.get_mut(*id)
                    && !t.unloaded
                {
                    t.kind = TabKind::Error;
                    t.committed_url = None;
                    t.last_good_url = None;
                    t.error_in_history = false;
                    t.web_can_go_back = false;
                    t.web_can_go_forward = false;
                    t.refresh_nav_flags();
                    t.loading = false;
                    t.audible = false;
                    t.suspended = false;
                    t.error_text = message.to_string();
                    crashed_ids.push(*id);
                }
            }
        }
        for id in crashed_ids {
            self.spa_visits.borrow_mut().cancel(id);
            self.flush_and_remove_tab_title(id);
        }
        self.arm_spa_visit_timer();
        let drained: Vec<Rc<WebTab>> = self
            .web_tabs
            .borrow_mut()
            .drain()
            .map(|(_, v)| v)
            .collect();
        self.hidden_since.borrow_mut().clear();
        self.suspend_pending.borrow_mut().clear();
        self.suspend_retry_after.borrow_mut().clear();
        drop(drained);
        let active_is_error = self
            .tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::Error);
        if active_is_error {
            self.focus_host();
        }
    }

    fn handle_process_failed(self: &Rc<Self>, tab_id: i32, browser_exited: bool, message: String) {
        if browser_exited {
            self.shared.handle_browser_process_failed(message);
            return;
        } else {
            let exists = {
                let mut tabs = self.tabs.borrow_mut();
                if let Some(t) = tabs.get_mut(tab_id)
                    && !t.unloaded
                {
                    t.kind = TabKind::Error;
                    t.committed_url = None;
                    t.last_good_url = None;
                    t.error_in_history = false;
                    t.web_can_go_back = false;
                    t.web_can_go_forward = false;
                    t.refresh_nav_flags();
                    t.loading = false;
                    t.audible = false;
                    t.suspended = false;
                    t.error_text = message;
                    true
                } else {
                    false
                }
            };
            if exists {
                self.spa_visits.borrow_mut().cancel(tab_id);
                self.arm_spa_visit_timer();
                self.flush_and_remove_tab_title(tab_id);
                self.destroy_web_tab(tab_id);
            }
        }

        if self.fullscreen.borrow().html_fullscreen_tab == Some(tab_id) {
            self.fullscreen.borrow_mut().html_fullscreen_tab = None;
            self.apply_fullscreen_state();
        }
        let active_is_error = self
            .tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::Error);
        if active_is_error {
            self.focus_host();
        }
        self.sync_ui(false);
        self.schedule_session_save();
    }

    fn show_tab_menu(self: &Rc<Self>, id: i32) {
        let entries = {
            let tabs = self.tabs.borrow();
            let Some(index) = tabs.index_of(id) else {
                return;
            };
            let others: Vec<(i32, String)> = self
                .shared
                .windows_snapshot()
                .into_iter()
                .filter(|w| w.window_id != self.window_id)
                .filter_map(|w| {
                    let title = w.tabs.borrow().active_tab()?.title.clone();
                    Some((i32::try_from(w.window_id).ok()?, title))
                })
                .collect();
            crate::popup::tab_menu_entries(
                tabs.tabs()[index].muted,
                index,
                tabs.tabs().len(),
                &others,
            )
        };
        let weak = Rc::downgrade(self);
        self.focus_host();
        self.popup.show_context(entries, move |action, window| {
            if let Some(ctrl) = weak.upgrade() {
                ctrl.enqueue_ui(match action {
                    ContextAction::MoveToWindow => {
                        UiCommand::MoveTabToWindow(id, window as WindowId)
                    }
                    _ => UiCommand::TabAction(id, action),
                });
            }
        });
    }

    fn tab_menu_action(self: &Rc<Self>, id: i32, action: ContextAction) {
        match action {
            ContextAction::Reload => self.reload_tab(id),
            ContextAction::Mute => self.cmd_toggle_tab_mute(id),
            ContextAction::Close => self.cmd_close_tab(id),
            ContextAction::MoveToNewWindow => {
                self.shared.move_tab_to_new_window(id, None);
            }
            ContextAction::Duplicate => {
                let mut tabs = self.tabs.borrow_mut();
                let Some(source) = tabs.get(id) else { return };
                let (kind, url, muted, force_web) = (
                    source.kind,
                    source.url.clone(),
                    source.muted,
                    source.twitch_force_web,
                );
                let copy = tabs.open_tab_for_page(OpenPosition::NextTo(id), false);
                if let Some(tab) = tabs.get_mut(copy) {
                    tab.muted = muted;
                    tab.twitch_force_web = force_web
                        || (kind == TabKind::Web && crate::router::is_twitch_domain(&url));
                }
                drop(tabs);
                self.cmd_activate_tab(copy);
                self.navigate_stored_url(copy, kind, url);
                self.schedule_session_save();
            }
            ContextAction::CloseOthers | ContextAction::CloseRight => {
                let tabs = self.tabs.borrow();
                let Some(index) = tabs.index_of(id) else {
                    return;
                };
                let closing: Vec<_> = tabs
                    .tabs()
                    .iter()
                    .enumerate()
                    .filter(|(i, tab)| {
                        tab.id != id && (action == ContextAction::CloseOthers || *i > index)
                    })
                    .map(|(_, tab)| tab.id)
                    .collect();
                let active = tabs.active_id();
                drop(tabs);
                if closing.contains(&active) {
                    self.cmd_activate_tab(id);
                }
                for tab in closing.into_iter().rev() {
                    self.cmd_close_tab(tab);
                }
            }
            _ => {}
        }
    }

    pub fn handle_context_key(&self, key: &slint::winit_030::winit::keyboard::Key) -> bool {
        self.popup.handle_context_key(key)
    }

    /// A side button over a web page. WebView2 gets the press too and walks its own history, so
    /// the tab history is only used when the page has none in that direction. Video windows post
    /// the button to the main window instead and end up in `mouse_navigate`.
    fn child_side_button(self: &Rc<Self>, forward: bool) {
        let web_history = self
            .tabs
            .borrow()
            .active_tab()
            .filter(|t| t.kind == TabKind::Web)
            .map(|t| {
                if forward {
                    t.web_can_go_forward
                } else {
                    t.web_can_go_back
                }
            });
        let Some(web_history) = web_history else {
            return;
        };
        if self.popup.is_visible() {
            self.hide_popup();
        } else if !web_history {
            self.mouse_navigate(if forward {
                ShortcutAction::GoForward
            } else {
                ShortcutAction::GoBack
            });
        }
    }

    pub fn mouse_navigate(self: &Rc<Self>, action: ShortcutAction) {
        if self.popup.is_visible() {
            self.hide_popup();
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            if ui.get_close_confirm_visible() {
                self.cmd_cancel_close_with_downloads();
                return;
            }
            let channel = ui.global::<crate::TwitchChannel>();
            if self.is_active_twitch_channel()
                && (channel.get_quality_menu_open() || channel.get_emote_picker_open())
            {
                channel.set_quality_menu_open(false);
                channel.set_emote_picker_open(false);
                return;
            }
        }
        self.enqueue_shortcut(action);
    }

    /// Position and size of a window opened from this one.
    fn new_window_placement(&self) -> WindowPlacement {
        match self
            .parent_hwnd
            .get()
            .and_then(window_ops::cascaded_placement_from_hwnd)
        {
            Some((pos, size)) => (Some(pos), Some(size)),
            None => (
                self.shared.cfg.window_pos.map(|(x, y)| {
                    (
                        x + window_ops::NEW_WINDOW_CASCADE_PX,
                        y + window_ops::NEW_WINDOW_CASCADE_PX,
                    )
                }),
                self.shared.cfg.window_size,
            ),
        }
    }

    pub fn cmd_new_window(self: &Rc<Self>) {
        if self.shared.exiting.get() {
            return;
        }
        self.hide_popup();
        let (pos, size) = self.new_window_placement();
        crate::open_browser_window(
            &self.shared,
            crate::MainWindowPlacement {
                pos,
                size,
                no_activate: self.shared.cfg.no_activate,
                cloaked: false,
            },
            false,
        );
    }

    pub fn cmd_new_tab(self: &Rc<Self>) {
        self.hide_popup();
        let prev_active = self.tabs.borrow().active_id();
        let new_id = self
            .tabs
            .borrow_mut()
            .open_new_tab(OpenPosition::End, true);
        self.hide_tab_view(prev_active, false);

        let custom_new_tab = {
            let s = self.shared.settings.borrow();
            if s.new_tab_mode == NewTabMode::CustomUrl
                && validate_http_url(&s.new_tab_url).is_ok()
            {
                Some(s.new_tab_url.clone())
            } else {
                None
            }
        };

        if let Some(url) = custom_new_tab {
            // The built-in new tab page was never shown, so there is nothing to go back to.
            if let Some(tab) = self.tabs.borrow_mut().get_mut(new_id) {
                tab.history = Default::default();
            }
            self.navigate_stored_url(new_id, TabKind::Web, url);
            self.schedule_session_save();
            return;
        }

        self.sync_ui(true);
        self.maybe_unload_history();
        self.focus_address_bar();
        self.schedule_session_save();
    }

    pub fn cmd_close_tab(self: &Rc<Self>, id: i32) {
        self.hide_popup();
        self.spa_visits.borrow_mut().cancel(id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(id);
        let prev_active = self.tabs.borrow().active_id();
        let was_login_tab = twitch_login::is_login_tab(id);
        let outcome = self.tabs.borrow_mut().close_tab(id);
        let Some(outcome) = outcome else {
            return;
        };
        // "Reopen closed tab" must not bring a login page back.
        if was_login_tab && !outcome.closed.url.is_empty() {
            self.tabs.borrow_mut().pop_last_closed();
        }

        // Clean up fullscreen if the closed tab owned HTML fullscreen or Twitch theater.
        if self.fullscreen.borrow().html_fullscreen_tab == Some(id)
            || (outcome.closed.kind.is_twitch() && self.fullscreen.borrow().is_active())
        {
            self.fullscreen.borrow_mut().html_fullscreen_tab = None;
            self.fullscreen.borrow_mut().user_fullscreen = false;
            self.apply_fullscreen_state();
        }

        // Destroy native views for the closed tab (with ZERO borrows held across drop!).
        self.favicons.borrow_mut().remove(&id);
        self.video_urls.borrow_mut().remove(&id);
        self.destroy_web_tab(id);
        self.destroy_video_tab(id);
        self.twitch.close_tab(id);

        if outcome.new_active_id != prev_active {
            self.activate_tab_views(outcome.new_active_id, true);
            if outcome.replacement_new_tab.is_some() {
                self.focus_address_bar();
            }
        } else {
            self.sync_ui(false);
        }
        self.maybe_unload_history();
        self.schedule_session_save();
    }

    pub fn cmd_activate_tab(self: &Rc<Self>, id: i32) {
        self.hide_popup();
        let prev_active = self.tabs.borrow().active_id();
        if prev_active == id {
            return;
        }
        if !self.tabs.borrow_mut().activate_tab(id) {
            return;
        }
        let next_twitch = self
            .tabs
            .borrow()
            .get(id)
            .is_some_and(|t| t.kind.is_twitch());
        self.hide_tab_view(prev_active, next_twitch);
        self.activate_tab_views(id, true);
        self.schedule_session_save();
    }

    pub fn cmd_toggle_tab_mute(self: &Rc<Self>, id: i32) {
        let info = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(t) = tabs.get_mut(id) else {
                return;
            };
            t.muted = !t.muted;
            (t.kind, t.muted)
        };
        let (kind, muted) = info;
        match kind {
            TabKind::Web => {
                if let Some(wv) = self.web_tabs.borrow().get(&id).cloned() {
                    let _ = wv.set_muted(self.shared.cfg.muted || muted);
                }
                self.sync_ui(false);
            }
            TabKind::TwitchChannel | TabKind::TwitchHome => {
                let actions = self.twitch.set_tab_muted(id, muted);
                if actions.is_empty() {
                    self.sync_ui(false);
                } else {
                    self.apply_twitch_actions(actions);
                }
            }
            TabKind::Video => {
                let eff_muted = self.shared.cfg.muted || muted;
                let player = self.video_tabs.borrow().get(&id).cloned();
                let is_active = self.tabs.borrow().active_id() == id;
                if let Some(player) = player {
                    let _ = player.set_mute(eff_muted);
                    if let Some(t) = self.tabs.borrow_mut().get_mut(id) {
                        t.audible = is_active && !eff_muted;
                    }
                }
                self.sync_ui(false);
            }
            _ => {
                self.sync_ui(false);
            }
        }
    }

    pub fn cmd_move_tab(self: &Rc<Self>, id: i32, new_index: usize) {
        if self.tabs.borrow_mut().move_tab(id, new_index) {
            self.sync_ui(false);
            self.schedule_session_save();
        }
    }

    pub fn cmd_reopen_last_closed(self: &Rc<Self>) {
        self.hide_popup();
        let closed = self.tabs.borrow_mut().pop_last_closed();
        let closed = match closed {
            Some(Closed::Tab(tab)) => tab,
            Some(Closed::Window(window)) => {
                self.shared.reopen_window(self, window);
                self.schedule_session_save();
                return;
            }
            None => return,
        };
        let prev_active = self.tabs.borrow().active_id();
        let new_id = self
            .tabs
            .borrow_mut()
            .open_tab_for_page(OpenPosition::At(closed.original_index), true);
        let next_twitch = matches!(crate::router::resolve(&closed.url), RouteTarget::Native(_));
        self.hide_tab_view(prev_active, next_twitch);
        self.navigate_stored_url(new_id, closed.kind, closed.url);
        self.schedule_session_save();
    }

    pub fn cmd_navigate(self: &Rc<Self>, raw: &str) {
        // If a suggestion row is explicitly selected via Up/Down, Enter opens that suggestion.
        // Without a selection (selected_index == -1), Enter behaves identically to today.
        *self.pending_suggest_query.borrow_mut() = None;
        self.clear_inline_autocomplete();
        let selected_url = self
            .popup
            .selected_suggestion()
            .map(|item| item.url.to_string());
        self.hide_popup();
        let active_id = self.tabs.borrow().active_id();
        self.clear_address_focus();
        self.maybe_unload_history();
        if let Some(url) = selected_url {
            self.navigate_stored_url(active_id, TabKind::Web, url);
        } else {
            self.navigate_tab_raw(active_id, raw);
        }
    }

    fn cmd_address_cancelled(self: &Rc<Self>) {
        *self.pending_suggest_query.borrow_mut() = None;
        self.clear_inline_autocomplete();
        self.hide_popup();
        self.clear_address_focus();
        self.sync_ui(true);
        self.maybe_unload_history();
        if self.may_take_focus() {
            let active_web = self
                .tabs
                .borrow()
                .active_tab()
                .filter(|t| t.kind == TabKind::Web)
                .map(|t| t.id);
            if let Some(active_id) = active_web {
                let wv = self.web_tabs.borrow().get(&active_id).cloned();
                if let Some(wv) = wv {
                    wv.focus();
                }
            }
        }
    }

    fn focus_address_bar(&self) {
        self.focus_host();
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_focus_address();
        }
    }

    fn clear_address_focus(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_clear_address_focus();
        }
    }

    pub fn cmd_go_back(self: &Rc<Self>) {
        let active_info = self.tabs.borrow().active_tab().map(|t| {
            (
                t.id,
                t.kind,
                t.error_in_history,
                t.committed_url.clone(),
                t.web_can_go_back,
            )
        });
        let Some((active_id, kind, error_in_history, committed_url, web_can_go_back)) = active_info
        else {
            return;
        };
        let wv = self.web_tabs.borrow().get(&active_id).cloned();

        match kind {
            TabKind::Web => {
                if web_can_go_back
                    && let Some(wv) = wv
                {
                    wv.go_back();
                    return;
                }
                let prev = self
                    .tabs
                    .borrow_mut()
                    .get_mut(active_id)
                    .and_then(|t| t.history.go_back());
                if let Some(entry) = prev {
                    self.navigate_history_entry(active_id, entry);
                }
            }
            TabKind::Error => {
                if let Some(wv) = wv {
                    // Recover the preserved WebView2 from an Error page with committed history.
                    self.hidden_since.borrow_mut().remove(&active_id);
                    self.suspend_pending.borrow_mut().remove(&active_id);
                    self.suspend_retry_after.borrow_mut().remove(&active_id);

                    if wv.is_suspended() {
                        wv.resume();
                    }
                    wv.set_memory_usage_low(false);
                    let bounds = self.current_content_bounds();
                    let _ = wv.set_bounds(bounds);
                    let _ = wv.set_visible(true);
                    if self.may_take_focus() {
                        wv.focus();
                    }

                    if error_in_history {
                        if let Some(t) = self.tabs.borrow_mut().get_mut(active_id) {
                            t.kind = TabKind::Web;
                            t.error_text.clear();
                            t.error_in_history = false;
                            t.loading = true;
                            t.suspended = false;
                            if let Some(ref prev) = committed_url {
                                t.url = prev.clone();
                            }
                        }
                        self.sync_ui(true);
                        wv.go_back();
                    } else {
                        // Synchronous navigate() error: WebView2 is still on `committed_url`.
                        let (src, can_go_back, can_go_forward) = wv.nav_state();
                        if let Some(t) = self.tabs.borrow_mut().get_mut(active_id) {
                            t.kind = TabKind::Web;
                            t.error_text.clear();
                            t.error_in_history = false;
                            t.loading = false;
                            t.suspended = false;
                            if let Some(prev) = committed_url {
                                t.url = prev;
                            } else if !src.is_empty() {
                                t.url = src;
                            }
                            t.title = fallback_title_from_url(&t.url);
                            t.web_can_go_back = can_go_back;
                            t.web_can_go_forward = can_go_forward;
                            t.refresh_nav_flags();
                        }
                        self.sync_ui(true);
                    }
                } else {
                    let prev = self
                        .tabs
                        .borrow_mut()
                        .get_mut(active_id)
                        .and_then(|t| t.history.go_back());
                    if let Some(entry) = prev {
                        self.navigate_history_entry(active_id, entry);
                    }
                }
            }
            TabKind::NewTab
            | TabKind::Video
            | TabKind::TwitchChannel
            | TabKind::TwitchHome
            | TabKind::History
            | TabKind::Bookmarks
            | TabKind::Settings
            | TabKind::Downloads
            | TabKind::Extensions => {
                let prev = self
                    .tabs
                    .borrow_mut()
                    .get_mut(active_id)
                    .and_then(|t| t.history.go_back());
                if let Some(entry) = prev {
                    self.navigate_history_entry(active_id, entry);
                }
            }
        }
    }

    pub fn cmd_go_forward(self: &Rc<Self>) {
        let active_info = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.id, t.kind, t.web_can_go_forward));
        let Some((active_id, kind, web_can_go_forward)) = active_info else {
            return;
        };
        let wv = self.web_tabs.borrow().get(&active_id).cloned();
        if kind == TabKind::Web
            && web_can_go_forward
            && let Some(wv) = wv
        {
            wv.go_forward();
            return;
        }
        let next = self
            .tabs
            .borrow_mut()
            .get_mut(active_id)
            .and_then(|t| t.history.go_forward());
        if let Some(entry) = next {
            self.navigate_history_entry(active_id, entry);
        }
    }

    fn navigate_history_entry(self: &Rc<Self>, tab_id: i32, entry: HistoryEntry) {
        match entry.mode {
            HistoryMode::Native => {
                if entry.url == "simple://newtab" {
                    self.transition_tab_to_new_tab(tab_id);
                } else if entry.url.starts_with("simple://video") {
                    self.navigate_stored_url(tab_id, TabKind::Video, entry.url);
                } else if entry.url.eq_ignore_ascii_case("simple://historik") {
                    self.navigate_tab_to_history(tab_id, false);
                } else if entry.url.eq_ignore_ascii_case("simple://bokmarken") {
                    self.navigate_tab_to_bookmarks(tab_id, false);
                } else if entry.url.eq_ignore_ascii_case("simple://installningar") {
                    self.navigate_tab_to_settings(tab_id, false);
                } else if entry.url.eq_ignore_ascii_case("simple://nedladdningar") {
                    self.navigate_tab_to_downloads(tab_id, false);
                } else if entry.url.eq_ignore_ascii_case("simple://tillagg")
                    || entry.url.eq_ignore_ascii_case("simple://extensions")
                {
                    self.navigate_tab_to_extensions(tab_id, false);
                } else if let RouteTarget::Native(route) = crate::router::resolve(&entry.url) {
                    self.navigate_tab_to_twitch(tab_id, route, false, true);
                } else {
                    self.navigate_tab_to_web(tab_id, entry.url, false, false);
                }
            }
            HistoryMode::Web => {
                let force = crate::router::is_twitch_domain(&entry.url);
                self.navigate_tab_to_web(tab_id, entry.url, false, force);
            }
        }
    }

    pub fn cmd_reload(self: &Rc<Self>) {
        let id = self.tabs.borrow().active_id();
        self.reload_tab(id);
    }

    fn reload_tab(self: &Rc<Self>, id: i32) {
        let unloaded = self
            .tabs
            .borrow()
            .get(id)
            .filter(|t| t.unloaded)
            .map(|t| (t.kind, t.id == self.tabs.borrow().active_id()));
        if let Some((kind, active)) = unloaded {
            if active || kind == TabKind::Web || kind.is_twitch() {
                self.load_restored_tab(id, false);
            }
            return;
        }
        let active_info = self
            .tabs
            .borrow()
            .get(id)
            .map(|t| (t.id, t.kind, t.url.clone()));
        let Some((id, kind, url)) = active_info else {
            return;
        };
        match kind {
            TabKind::Web => {
                let wv = self.web_tabs.borrow().get(&id).cloned();
                if let Some(wv) = wv {
                    wv.reload();
                } else if !url.is_empty() {
                    self.navigate_stored_url(id, TabKind::Web, url);
                }
            }
            TabKind::Error => {
                if !url.is_empty() {
                    self.navigate_stored_url(id, TabKind::Error, url);
                }
            }
            TabKind::Video => {
                let stream = self
                    .video_urls
                    .borrow()
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| DEFAULT_VIDEO_URL.to_string());
                let player = self.video_tabs.borrow().get(&id).cloned();
                if let Some(player) = player {
                    let tab_muted = self.tabs.borrow().get(id).is_some_and(|t| t.muted);
                    let eff_muted = self.shared.cfg.muted || tab_muted;
                    let _ = player.set_mute(eff_muted);
                    if player.reload(&stream).is_ok() {
                        if let Some(t) = self.tabs.borrow_mut().get_mut(id) {
                            t.audible = !eff_muted;
                        }
                        self.sync_ui(false);
                    }
                } else {
                    self.navigate_tab_to_video(id, url, Some(stream));
                }
            }
            TabKind::TwitchChannel | TabKind::TwitchHome => {
                let actions = self.twitch.reload_tab(id, self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
            }
            TabKind::History => {
                self.refresh_history_page();
            }
            TabKind::Bookmarks => {
                self.refresh_bookmarks_page();
            }
            TabKind::Settings => {
                self.refresh_settings_page();
            }
            TabKind::Downloads => {
                self.refresh_downloads_page();
            }
            TabKind::Extensions => {
                self.refresh_extensions_page();
            }
            TabKind::NewTab => {}
        }
    }

    pub fn cmd_stop_loading(self: &Rc<Self>) {
        let active_id = self.tabs.borrow().active_id();
        let wv = self.web_tabs.borrow().get(&active_id).cloned();
        if let Some(wv) = wv {
            wv.stop();
        }
        if let Some(t) = self.tabs.borrow_mut().get_mut(active_id) {
            t.loading = false;
        }
        self.sync_ui(false);
    }

    pub fn cmd_toggle_adblock_site(self: &Rc<Self>) {
        if !self.shared.adblock_runtime.is_enabled() {
            return;
        }
        let domain = {
            let tabs = self.tabs.borrow();
            tabs.active_tab()
                .filter(|t| t.kind == TabKind::Web)
                .and_then(|t| {
                    t.committed_url
                        .as_deref()
                        .and_then(registrable_domain)
                        .or_else(|| registrable_domain(&t.url))
                })
        };
        let Some(domain) = domain else {
            return;
        };
        let _ = self.shared.adblock_runtime.toggle_domain(&domain);
        self.shared.broadcast_adblock_changed();
        self.cmd_reload();
    }

    /// Navigate a previously stored URL (from Reload / Reopen / Duplicate) directly without
    /// ever re-parsing it as address-bar search text (so `data:` / `blob:` URLs are preserved).
    fn navigate_stored_url(self: &Rc<Self>, tab_id: i32, kind_hint: TabKind, url: String) {
        let trimmed = url.trim();
        if trimmed.is_empty() || is_dangerous_scheme(trimmed) {
            self.sync_ui(true);
            return;
        }

        if kind_hint == TabKind::Video || is_simple_scheme(trimmed) {
            let lower = trimmed.to_ascii_lowercase();
            if lower == "simple://newtab" {
                self.transition_tab_to_new_tab(tab_id);
                return;
            }
            if lower == "simple://historik" {
                self.navigate_tab_to_history(tab_id, true);
                return;
            }
            if lower == "simple://bokmarken" {
                self.navigate_tab_to_bookmarks(tab_id, true);
                return;
            }
            if lower == "simple://installningar" {
                self.navigate_tab_to_settings(tab_id, true);
                return;
            }
            if lower == "simple://nedladdningar" {
                self.navigate_tab_to_downloads(tab_id, true);
                return;
            }
            if lower == "simple://tillagg" || lower == "simple://extensions" {
                self.navigate_tab_to_extensions(tab_id, true);
                return;
            }
            if lower == "simple://video" || lower.starts_with("simple://video?") {
                let query = trimmed
                    .split_once('?')
                    .map(|(_, q)| q.trim())
                    .filter(|q| !q.is_empty());
                let stream = match query {
                    None => None,
                    Some(q) => match validate_mpv_stream_url(q) {
                        Ok(valid) => Some(valid),
                        Err(err) => {
                            self.set_tab_error(tab_id, err);
                            self.sync_ui(true);
                            return;
                        }
                    },
                };
                self.navigate_tab_to_video(tab_id, trimmed.to_string(), stream);
                return;
            }
            self.sync_ui(true);
            return;
        }

        // "Öppna som webbsida" holds also when the page is loaded again from an error.
        let keep_web = self
            .tabs
            .borrow()
            .get(tab_id)
            .is_some_and(|t| t.twitch_force_web)
            && crate::router::is_twitch_domain(trimmed);
        if !keep_web && let RouteTarget::Native(route) = crate::router::resolve(trimmed) {
            self.navigate_tab_to_twitch(tab_id, route, true, true);
            return;
        }

        self.navigate_tab_to_web(tab_id, trimmed.to_string(), true, keep_web);
    }

    /// Address-bar navigation. Every arm that navigates also ends "Öppna som webbsida".
    fn navigate_tab_raw(self: &Rc<Self>, tab_id: i32, raw: &str) {
        let search_template = self.shared.settings.borrow().effective_search_template().to_string();
        match resolve_address_with_search(raw, &search_template) {
            AddressAction::Empty | AddressAction::Blocked => {
                // Never execute javascript: or invalid simple: from address bar; restore URL.
                self.sync_ui(true);
            }
            AddressAction::NewTab => {
                self.transition_tab_to_new_tab(tab_id);
            }
            AddressAction::History => {
                self.navigate_tab_to_history(tab_id, true);
            }
            AddressAction::Bookmarks => {
                self.navigate_tab_to_bookmarks(tab_id, true);
            }
            AddressAction::Settings => {
                self.navigate_tab_to_settings(tab_id, true);
            }
            AddressAction::Downloads => {
                self.navigate_tab_to_downloads(tab_id, true);
            }
            AddressAction::Video {
                display_url,
                stream_url,
            } => {
                self.navigate_tab_to_video(tab_id, display_url, stream_url);
            }
            AddressAction::Web(url) => match crate::router::resolve(&url) {
                RouteTarget::Native(route) => {
                    self.navigate_tab_to_twitch(tab_id, route, true, true);
                }
                RouteTarget::Web => {
                    self.navigate_tab_to_web(tab_id, url, true, false);
                }
            },
        }
    }

    fn navigate_tab_to_twitch(
        self: &Rc<Self>,
        tab_id: i32,
        route: TwitchRoute,
        push_history: bool,
        autoplay: bool,
    ) {
        let canonical = crate::router::canonical_url(&route);
        let new_kind = match &route {
            TwitchRoute::Channel(_) => TabKind::TwitchChannel,
            TwitchRoute::Home
            | TwitchRoute::Search(_)
            | TwitchRoute::Following
            | TwitchRoute::Categories
            | TwitchRoute::AllChannels
            | TwitchRoute::Category(_) => TabKind::TwitchHome,
        };
        let initial_title = match &route {
            TwitchRoute::Channel(login) => format!("{login} – Twitch"),
            TwitchRoute::Home => "Twitch".to_string(),
            TwitchRoute::Search(q) => format!("{q} – Twitch"),
            TwitchRoute::Following => "Följer – Twitch".to_string(),
            TwitchRoute::Categories => "Kategorier – Twitch".to_string(),
            TwitchRoute::AllChannels => "Livekanaler – Twitch".to_string(),
            TwitchRoute::Category(slug) => format!("{slug} – Twitch"),
        };

        // Leave fullscreen if this tab owned it: its page goes away, or the channel it showed
        // is left for Home. A background tab must not touch the visible tab's fullscreen.
        let owns_window = self.tabs.borrow().active_id() == tab_id;
        let leave_fullscreen = {
            let mut fs = self.fullscreen.borrow_mut();
            let mut leave = false;
            if fs.html_fullscreen_tab == Some(tab_id) {
                fs.html_fullscreen_tab = None;
                leave = true;
            }
            if owns_window && new_kind != TabKind::TwitchChannel && fs.user_fullscreen {
                fs.user_fullscreen = false;
                leave = true;
            }
            leave
        };
        if leave_fullscreen {
            self.apply_fullscreen_state();
        }

        // Update tab kind BEFORE destroying WebView2 so shared env + adblock are released cleanly
        // when this was the last web tab.
        let mut visit_to_record: Option<(String, String, String)> = None;
        let (is_active, tab_muted) = {
            let mut tabs = self.tabs.borrow_mut();
            let active = tabs.active_id() == tab_id;
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            t.kind = new_kind;
            t.url = canonical.clone();
            t.committed_url = Some(canonical.clone());
            t.last_good_url = Some(canonical.clone());
            t.error_in_history = false;
            t.title = initial_title.clone();
            t.loading = true;
            t.audible = false;
            t.suspended = false;
            t.unloaded = false;
            t.error_text.clear();
            t.has_favicon = false;
            t.twitch_force_web = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            if push_history {
                t.history.push(canonical.clone(), HistoryMode::Native);
            }
            if should_record_history_url(&canonical)
                && let Some(clean) = sanitize_http_url(&canonical)
                && t.last_recorded_url.as_deref() != Some(clean.as_str())
            {
                t.last_recorded_url = Some(clean.clone());
                visit_to_record = Some((clean, canonical, initial_title));
            }
            t.refresh_nav_flags();
            (active, t.muted)
        };

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        if let Some((clean, url, title)) = visit_to_record {
            self.flush_and_remove_tab_title(tab_id);
            self.title_writes
                .borrow_mut()
                .on_visit_recorded(tab_id, clean, title.clone());
            if !self.shared.cfg.read_only {
                self.shared.store.record_visit(&url, &title);
            }
        }
        self.favicons.borrow_mut().remove(&tab_id);
        self.video_urls.borrow_mut().remove(&tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);

        if is_active {
            self.focus_host();
            self.sync_ui(true);
        } else {
            self.sync_ui(false);
        }
        self.maybe_unload_history();
        self.schedule_session_save();

        let actions = match route {
            TwitchRoute::Channel(login) => {
                let mut a = self.twitch.open_channel(
                    tab_id,
                    login,
                    is_active,
                    self.parent_hwnd.get(),
                    autoplay,
                );
                if tab_muted {
                    a.extend(self.twitch.set_tab_muted(tab_id, true));
                }
                a
            }
            route => {
                if !matches!(route, TwitchRoute::Channel(_)) && self.fullscreen.borrow().is_active() {
                    self.fullscreen.borrow_mut().user_fullscreen = false;
                    self.apply_fullscreen_state();
                }
                let mut a = self
                    .twitch
                    .open_home(tab_id, route, is_active, self.parent_hwnd.get());
                if tab_muted {
                    a.extend(self.twitch.set_tab_muted(tab_id, true));
                }
                a
            }
        };
        self.apply_twitch_actions(actions);
    }

    fn open_twitch_tab_as_web(self: &Rc<Self>, tab_id: i32, url: String) {
        if self.fullscreen.borrow().is_active() {
            self.fullscreen.borrow_mut().user_fullscreen = false;
            self.apply_fullscreen_state();
        }
        self.twitch.close_tab(tab_id);
        self.navigate_tab_to_web(tab_id, url, true, true);
    }

    fn transition_tab_to_new_tab(self: &Rc<Self>, tab_id: i32) {
        // Change tab kind BEFORE destroying WebView2 so the shared environment is released
        // when the last web tab transitions to NewTab.
        if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
            t.kind = TabKind::NewTab;
            t.twitch_force_web = false;
            t.url.clear();
            t.committed_url = None;
            t.last_good_url = None;
            t.last_recorded_url = None;
            t.error_in_history = false;
            t.title = "Ny flik".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.history
                .push("simple://newtab".into(), HistoryMode::Native);
            t.refresh_nav_flags();
            t.suspended = false;
            t.unloaded = false;
            t.zoom_percent = 100;
            t.error_text.clear();
            t.has_favicon = false;
        }
        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons.borrow_mut().remove(&tab_id);
        self.video_urls.borrow_mut().remove(&tab_id);

        self.sync_ui(true);
        self.maybe_unload_history();
        self.schedule_session_save();
        if self.tabs.borrow().active_id() == tab_id {
            self.focus_address_bar();
        }
    }

    fn navigate_tab_to_history(self: &Rc<Self>, tab_id: i32, push_history: bool) {
        self.hide_popup();
        let is_active = {
            let mut tabs = self.tabs.borrow_mut();
            let active = tabs.active_id() == tab_id;
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            if push_history
                && t.kind == TabKind::Web
                && let Some(prev_url) = t.committed_url.clone()
            {
                t.history.update_current_url(HistoryMode::Web, &prev_url);
            }
            t.kind = TabKind::History;
            t.twitch_force_web = false;
            t.url = "simple://historik".to_string();
            t.committed_url = None;
            t.last_good_url = None;
            t.last_recorded_url = None;
            t.error_in_history = false;
            t.title = "Historik".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.suspended = false;
            t.unloaded = false;
            t.zoom_percent = 100;
            t.error_text.clear();
            t.has_favicon = false;
            if push_history {
                t.history
                    .push("simple://historik".to_string(), HistoryMode::Native);
            }
            t.refresh_nav_flags();
            active
        };

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons.borrow_mut().remove(&tab_id);
        self.video_urls.borrow_mut().remove(&tab_id);

        if is_active {
            self.clear_address_focus();
            self.refresh_history_page();
            self.focus_host();
            self.sync_ui(true);
        } else {
            self.sync_ui(false);
        }
        self.schedule_session_save();
    }

    fn navigate_tab_to_bookmarks(self: &Rc<Self>, tab_id: i32, push_history: bool) {
        self.hide_popup();
        let is_active = {
            let mut tabs = self.tabs.borrow_mut();
            let active = tabs.active_id() == tab_id;
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            if push_history
                && t.kind == TabKind::Web
                && let Some(prev_url) = t.committed_url.clone()
            {
                t.history.update_current_url(HistoryMode::Web, &prev_url);
            }
            t.kind = TabKind::Bookmarks;
            t.twitch_force_web = false;
            t.url = "simple://bokmarken".to_string();
            t.committed_url = None;
            t.last_good_url = None;
            t.last_recorded_url = None;
            t.error_in_history = false;
            t.title = "Bokmärken".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.suspended = false;
            t.unloaded = false;
            t.zoom_percent = 100;
            t.error_text.clear();
            t.has_favicon = false;
            if push_history {
                t.history
                    .push("simple://bokmarken".to_string(), HistoryMode::Native);
            }
            t.refresh_nav_flags();
            active
        };

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons.borrow_mut().remove(&tab_id);
        self.video_urls.borrow_mut().remove(&tab_id);

        if is_active {
            self.clear_address_focus();
            self.refresh_bookmarks_page();
            self.focus_host();
            self.sync_ui(true);
        } else {
            self.sync_ui(false);
        }
        self.maybe_unload_history();
        self.schedule_session_save();
    }

    fn navigate_tab_to_video(
        self: &Rc<Self>,
        tab_id: i32,
        display_url: String,
        stream_url: Option<String>,
    ) {
        let stream = match stream_url {
            Some(raw) => match validate_mpv_stream_url(&raw) {
                Ok(valid) => valid,
                Err(err) => {
                    self.set_tab_error(tab_id, err);
                    self.sync_ui(true);
                    return;
                }
            },
            None => DEFAULT_VIDEO_URL.to_string(),
        };

        // Change tab kind BEFORE destroying WebView2 so the shared environment is released
        // when the last web tab transitions to Video.
        {
            let mut tabs = self.tabs.borrow_mut();
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            t.kind = TabKind::Video;
            t.twitch_force_web = false;
            t.url = display_url;
            t.committed_url = None;
            t.last_good_url = None;
            t.error_in_history = false;
            t.title = "Video".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.history.push(t.url.clone(), HistoryMode::Native);
            t.refresh_nav_flags();
            t.suspended = false;
            t.error_text.clear();
            t.has_favicon = false;
        }
        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons.borrow_mut().remove(&tab_id);
        self.video_urls.borrow_mut().insert(tab_id, stream.clone());
        self.maybe_unload_history();

        let is_active = self.tabs.borrow().active_id() == tab_id;
        let existing_player = self.video_tabs.borrow().get(&tab_id).cloned();
        if let Some(player) = existing_player {
            let tab_muted = self.tabs.borrow().get(tab_id).is_some_and(|t| t.muted);
            let eff_muted = self.shared.cfg.muted || tab_muted;
            let _ = player.set_mute(eff_muted);
            let bounds = self.current_content_bounds();
            if is_active {
                let _ = player.set_bounds(bounds);
                if player.play(&stream).is_ok()
                    && let Some(t) = self.tabs.borrow_mut().get_mut(tab_id)
                {
                    t.audible = !eff_muted;
                }
            } else {
                let _ = player.play(&stream);
                player.hide_and_pause();
            }
            self.sync_ui(true);
            return;
        }

        // Loading the library takes too long for the UI thread.
        let spawned = std::thread::Builder::new()
            .name("sb-mpv-load".to_string())
            .spawn(move || {
                preload_library();
                post_app_event_from_bg(move || AppEvent::VideoLibraryReady(tab_id));
            });
        if spawned.is_err() {
            self.create_video_player(tab_id);
        }
        self.sync_ui(true);
    }

    /// The second half of `navigate_tab_to_video`, once libmpv is loaded.
    fn create_video_player(self: &Rc<Self>, tab_id: i32) {
        // The tab may have been closed, navigated away or navigated here twice meanwhile.
        let is_video = self
            .tabs
            .borrow()
            .get(tab_id)
            .is_some_and(|t| t.kind == TabKind::Video);
        let stream = self.video_urls.borrow().get(&tab_id).cloned();
        let has_player = self.video_tabs.borrow().contains_key(&tab_id);
        let (true, Some(stream), false) = (is_video, stream, has_player) else {
            return;
        };
        let Some(hwnd) = self.parent_hwnd.get() else {
            return;
        };
        let bounds = self.current_content_bounds();
        let tab_muted = self.tabs.borrow().get(tab_id).is_some_and(|t| t.muted);
        let muted = self.shared.cfg.muted || tab_muted;
        let mpv_opts = self.shared.cfg.mpv_opts.clone();

        // Create mpv with ZERO RefCell borrows held.
        match MpvPlayer::new(hwnd, bounds, muted, &mpv_opts) {
            Ok(player) => {
                // Verify tab was not closed or changed while initializing.
                let still_video = self
                    .tabs
                    .borrow()
                    .get(tab_id)
                    .is_some_and(|t| t.kind == TabKind::Video);
                if !still_video {
                    drop(player);
                    return;
                }
                let player = Rc::new(player);
                let play_res = player.play(&stream);
                let now_active = self.tabs.borrow().active_id() == tab_id;
                if !now_active {
                    player.hide_and_pause();
                } else {
                    let _ = player.set_bounds(self.current_content_bounds());
                }
                if let Err(err) = play_res {
                    drop(player);
                    self.set_tab_error(tab_id, err);
                } else {
                    if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                        t.audible = now_active && !muted;
                    }
                    self.video_tabs.borrow_mut().insert(tab_id, player);
                }
            }
            Err(err) => {
                self.set_tab_error(tab_id, err);
            }
        }
        self.sync_ui(true);
    }

    fn navigate_tab_to_web(
        self: &Rc<Self>,
        tab_id: i32,
        url: String,
        push_history: bool,
        force_twitch_web: bool,
    ) {
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.video_urls.borrow_mut().remove(&tab_id);

        let (has_committed, cleared_kind) = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            let was_web = t.kind == TabKind::Web && !t.unloaded;
            t.kind = TabKind::Web;
            t.unloaded = false;
            t.twitch_force_web = force_twitch_web;
            if !was_web {
                t.committed_url = None;
                t.last_good_url = None;
                t.last_recorded_url = None;
                t.web_can_go_back = false;
                t.web_can_go_forward = false;
                t.audible = false;
                t.has_favicon = false;
                t.zoom_percent = 100;
            }
            // Show the user-typed URL only while nothing has committed yet (with no lock).
            // Once a page has committed, keep displaying the committed URL until the new URL commits.
            if let Some(ref committed) = t.committed_url {
                t.url = committed.clone();
            } else {
                t.url = url.clone();
                t.title = fallback_title_from_url(&url);
            }
            t.loading = true;
            t.suspended = false;
            t.error_text.clear();
            t.error_in_history = false;
            if push_history {
                if was_web {
                    t.history.truncate_forward();
                    t.history.update_current_url(HistoryMode::Web, &url);
                } else {
                    t.history.push(url.clone(), HistoryMode::Web);
                }
            }
            t.refresh_nav_flags();
            (t.last_good_url.is_some(), !was_web)
        };
        if cleared_kind {
            self.favicons.borrow_mut().remove(&tab_id);
        }
        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.maybe_unload_history();

        // Reuse existing WebView2 for this tab if already alive.
        let existing = self.web_tabs.borrow().get(&tab_id).cloned();
        if let Some(wv) = existing {
            wv.set_twitch_force_web(force_twitch_web);
            let tab_muted = self.tabs.borrow().get(tab_id).is_some_and(|t| t.muted);
            let _ = wv.set_muted(self.shared.cfg.muted || tab_muted);
            self.hidden_since.borrow_mut().remove(&tab_id);
            self.suspend_pending.borrow_mut().remove(&tab_id);
            self.suspend_retry_after.borrow_mut().remove(&tab_id);
            if self.tabs.borrow().active_id() == tab_id {
                wv.resume();
                wv.set_memory_usage_low(false);
            }
            if let Err(err) = wv.navigate(&url) {
                self.handle_sync_navigate_error(tab_id, url, err, has_committed);
            } else if self.tabs.borrow().active_id() == tab_id {
                let _ = wv.set_bounds(self.current_content_bounds());
                let _ = wv.set_visible(true);
                if self.may_take_focus() {
                    wv.focus();
                }
            }
            self.sync_ui(true);
            return;
        }

        let Some(hwnd) = self.parent_hwnd.get() else {
            self.sync_ui(true);
            return;
        };

        let shared_env = self.shared.web_env.borrow().clone();
        self.ensure_adblock_engine();
        let bounds = self.current_content_bounds();
        let on_event = self.make_web_event_cb();
        let on_blocked_activity = self.make_blocked_activity_cb(tab_id);

        // Sync UI immediately so tab strip shows loading before WebView2 creation pumps messages.
        self.sync_ui(true);

        // Create WebView2 WITHOUT an initial URL (and hidden) so a bad URL can never fail
        // inside wry's builder and leak an orphaned container HWND. Zero RefCell borrows held!
        let tab_muted = self.tabs.borrow().get(tab_id).is_some_and(|t| t.muted);
        let ext_enabled = self.shared.settings.borrow().extensions_enabled;
        let had_env = shared_env.is_some();
        let created = WebTab::create(WebTabCreateParams {
            tab_id,
            parent_hwnd: hwnd,
            shared_env,
            extensions_enabled: ext_enabled,
            bounds,
            visible: false,
            focused: false,
            muted: self.shared.cfg.muted || tab_muted,
            adblock: Rc::clone(&self.shared.adblock_runtime),
            adblock_env_disabled: self.shared.cfg.adblock_env_override == Some(false),
            is_fullscreen: Rc::clone(&self.is_fullscreen_flag),
            twitch_force_web: force_twitch_web,
            popup: false,
            on_event,
            on_blocked_activity,
        });

        match created {
            Ok(wv) => {
                // Re-check whether tab still exists & is still a Web tab (could have been closed
                // during WebView2 creation's message pump!).
                let still_web = self
                    .tabs
                    .borrow()
                    .get(tab_id)
                    .is_some_and(|t| t.kind == TabKind::Web);
                if !still_web {
                    drop(wv);
                    self.release_env_if_no_web_tabs();
                    return;
                }

                // Store shared environment if this was the first web tab.
                let first_ext_env = {
                    let mut env_slot = self.shared.web_env.borrow_mut();
                    if env_slot.is_none() {
                        *env_slot = Some(wv.environment());
                        self.shared.web_env_extensions_enabled.set(Some(ext_enabled));
                        !had_env && ext_enabled
                    } else {
                        false
                    }
                };
                if first_ext_env && !self.shared.extensions_synced_once.get() {
                    self.shared.extensions_synced_once.set(true);
                    self.sync_extensions_from_profile(true);
                }

                // Apply configured default zoom level on new WebTab.
                let default_zoom = self.shared.settings.borrow().default_zoom_factor();
                let applied_zoom = if (default_zoom - 1.0).abs() > 0.005 {
                    wv.set_zoom_factor(default_zoom)
                } else {
                    1.0
                };
                if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                    t.zoom_percent = (applied_zoom * 100.0).round() as i32;
                }

                let wv = Rc::new(wv);
                self.web_tabs.borrow_mut().insert(tab_id, Rc::clone(&wv));
                self.run_pending_cookie_logout(&wv);

                if let Err(err) = wv.navigate(&url) {
                    self.handle_sync_navigate_error(tab_id, url, err, false);
                    self.sync_ui(true);
                    return;
                }

                let now_active = self.tabs.borrow().active_id() == tab_id;
                if now_active {
                    let _ = wv.set_bounds(self.current_content_bounds());
                    let _ = wv.set_visible(true);
                    wv.set_memory_usage_low(false);
                    if self.may_take_focus() {
                        wv.focus();
                    }
                } else {
                    let _ = wv.set_visible(false);
                    wv.set_memory_usage_low(true);
                    self.hidden_since.borrow_mut().insert(tab_id, Instant::now());
                }
                self.sync_ui(false);
            }
            Err(err) => {
                self.set_tab_error(tab_id, err);
                self.release_env_if_no_web_tabs();
                self.spa_visits.borrow_mut().cancel(tab_id);
                self.arm_spa_visit_timer();
                self.flush_and_remove_tab_title(tab_id);
                if self.tabs.borrow().active_id() == tab_id {
                    self.focus_host();
                }
                self.sync_ui(true);
                self.schedule_session_save();
            }
        }
    }

    fn handle_sync_navigate_error(
        self: &Rc<Self>,
        tab_id: i32,
        failed_url: String,
        err: String,
        has_committed: bool,
    ) {
        // Change tab kind BEFORE destroying WebView2 so shared env is released cleanly.
        if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
            t.kind = TabKind::Error;
            t.url = failed_url;
            t.title = fallback_title_from_url(&t.url);
            t.loading = false;
            t.audible = false;
            t.error_text = err;
            t.error_in_history = false;
            if has_committed {
                // Back returns to the preserved page.
                t.web_can_go_back = true;
            } else {
                t.committed_url = None;
                t.last_good_url = None;
                t.suspended = false;
                t.web_can_go_back = false;
                t.web_can_go_forward = false;
            }
            t.refresh_nav_flags();
        }

        if has_committed {
            let wv = self.web_tabs.borrow().get(&tab_id).cloned();
            if let Some(wv) = wv {
                let _ = wv.set_visible(false);
                wv.set_memory_usage_low(true);
                self.hidden_since.borrow_mut().insert(tab_id, Instant::now());
            }
        } else {
            self.destroy_web_tab(tab_id);
        }

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        if self.tabs.borrow().active_id() == tab_id {
            self.focus_host();
        }
        self.schedule_session_save();
    }

    fn handle_new_window_request(
        self: &Rc<Self>,
        opener_tab_id: i32,
        uri: String,
        env: ICoreWebView2Environment,
        args: ICoreWebView2NewWindowRequestedEventArgs,
        deferral: DeferralGuard,
    ) {
        // Ignore popups from tabs that were closed in the meantime.
        let (opener_exists, opener_is_active) = {
            let tabs = self.tabs.borrow();
            (
                tabs.get(opener_tab_id).is_some(),
                tabs.active_id() == opener_tab_id,
            )
        };
        if !opener_exists {
            deferral.complete();
            return;
        }

        // Enforce popup policy (never route popups to `simple://` or libmpv; background tabs
        // must never steal the active tab).
        let decision = decide_popup(&uri, true, opener_is_active);
        let activate = match decision {
            PopupDecision::Deny => {
                deferral.complete();
                return;
            }
            PopupDecision::OpenInForeground => true,
            PopupDecision::OpenInBackground => false,
        };

        // Route `target=_blank` links targeting native Twitch views directly without creating a WebView2.
        if let RouteTarget::Native(route) = crate::router::resolve(&uri) {
            deferral.complete();
            let prev_active = self.tabs.borrow().active_id();
            let new_id = self
                .tabs
                .borrow_mut()
                .open_tab_for_page(OpenPosition::NextTo(opener_tab_id), activate);
            if activate {
                self.hide_tab_view(prev_active, true);
            }
            self.navigate_tab_to_twitch(new_id, route, true, true);
            if !activate {
                self.twitch.defer_play_until_shown(new_id);
            }
            return;
        }

        let Some(hwnd) = self.parent_hwnd.get() else {
            deferral.complete();
            return;
        };

        let prev_active = self.tabs.borrow().active_id();
        // Popups ALWAYS display `about:blank` (with no lock) until a real URL commits.
        let new_id = self.tabs.borrow_mut().open_tab(
            TabKind::Web,
            "about:blank".to_string(),
            "Ny flik".to_string(),
            OpenPosition::NextTo(opener_tab_id),
            activate,
        );
        if let Some(t) = self.tabs.borrow_mut().get_mut(new_id) {
            t.loading = true;
        }

        if activate {
            self.hide_tab_view(prev_active, false);
        }
        self.sync_ui(activate);

        let bounds = self.current_content_bounds();
        let on_event = self.make_web_event_cb();
        let on_blocked_activity = self.make_blocked_activity_cb(new_id);
        self.ensure_adblock_engine();

        // Create WebView2 in the SAME environment with NO initial URL so WebView2 attaches
        // `window.opener` and navigates the new window itself via `SetNewWindow`.
        let tab_muted = self.tabs.borrow().get(new_id).is_some_and(|t| t.muted);
        let created = WebTab::create(WebTabCreateParams {
            tab_id: new_id,
            parent_hwnd: hwnd,
            shared_env: Some(env),
            extensions_enabled: false,
            bounds,
            visible: activate,
            focused: activate && !self.shared.cfg.no_activate,
            muted: self.shared.cfg.muted || tab_muted,
            adblock: Rc::clone(&self.shared.adblock_runtime),
            adblock_env_disabled: self.shared.cfg.adblock_env_override == Some(false),
            is_fullscreen: Rc::clone(&self.is_fullscreen_flag),
            twitch_force_web: false,
            popup: true,
            on_event,
            on_blocked_activity,
        });

        match created {
            Ok(wv) => {
                let still_web = self
                    .tabs
                    .borrow()
                    .get(new_id)
                    .is_some_and(|t| t.kind == TabKind::Web);
                if !still_web {
                    drop(wv);
                    self.release_env_if_no_web_tabs();
                    deferral.complete();
                    return;
                }

                {
                    let mut env_slot = self.shared.web_env.borrow_mut();
                    if env_slot.is_none() {
                        *env_slot = Some(wv.environment());
                    }
                }

                let default_zoom = self.shared.settings.borrow().default_zoom_factor();
                if (default_zoom - 1.0).abs() > 0.005 {
                    let applied = wv.set_zoom_factor(default_zoom);
                    if let Some(t) = self.tabs.borrow_mut().get_mut(new_id) {
                        t.zoom_percent = (applied * 100.0).round() as i32;
                    }
                }

                let core_wv = wv.core_webview();
                let wv = Rc::new(wv);
                self.web_tabs.borrow_mut().insert(new_id, Rc::clone(&wv));

                let now_active = self.tabs.borrow().active_id() == new_id;
                if now_active {
                    let _ = wv.set_bounds(self.current_content_bounds());
                    let _ = wv.set_visible(true);
                    wv.set_memory_usage_low(false);
                } else {
                    let _ = wv.set_visible(false);
                    wv.set_memory_usage_low(true);
                    self.hidden_since.borrow_mut().insert(new_id, Instant::now());
                }
                self.sync_ui(false);

                let _ = unsafe { args.SetNewWindow(&core_wv) };
                deferral.complete();
            }
            Err(err) => {
                self.set_tab_error(new_id, err);
                self.release_env_if_no_web_tabs();
                self.sync_ui(activate);
                deferral.complete();
            }
        }
    }

    fn set_tab_error(&self, tab_id: i32, error_text: String) {
        if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
            t.kind = TabKind::Error;
            t.loading = false;
            t.audible = false;
            t.suspended = false;
            t.error_text = error_text;
        }
    }

    fn exit_html_fullscreen_in_page(&self, tab_id: i32) {
        let wv = self.web_tabs.borrow().get(&tab_id).cloned();
        if let Some(wv) = wv {
            let _ = wv.eval(
                "if (document.fullscreenElement) { document.exitFullscreen().catch(() => {}); }",
            );
        }
    }

    fn hide_tab_view(self: &Rc<Self>, tab_id: i32, next_is_twitch: bool) {
        // Exit HTML fullscreen or Twitch theater fullscreen if leaving the tab that owned it.
        let leaving_twitch = self.twitch.is_channel_tab(tab_id);
        if self.fullscreen.borrow().html_fullscreen_tab == Some(tab_id)
            || (leaving_twitch && self.fullscreen.borrow().is_active())
        {
            self.fullscreen.borrow_mut().html_fullscreen_tab = None;
            if leaving_twitch {
                self.fullscreen.borrow_mut().user_fullscreen = false;
            }
            self.exit_html_fullscreen_in_page(tab_id);
            self.apply_fullscreen_state();
        }

        let wv = self.web_tabs.borrow().get(&tab_id).cloned();
        if let Some(wv) = wv {
            let _ = wv.set_visible(false);
            wv.set_memory_usage_low(true);
            self.hidden_since.borrow_mut().insert(tab_id, Instant::now());
        }

        let player = self.video_tabs.borrow().get(&tab_id).cloned();
        if let Some(player) = player {
            player.hide_and_pause();
            if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id)
                && t.kind == TabKind::Video
            {
                t.audible = false;
            }
        }

        self.twitch.on_tab_hidden(tab_id, next_is_twitch);
    }

    fn activate_tab_views(self: &Rc<Self>, tab_id: i32, force_address_sync: bool) {
        self.hide_popup();

        // Hide any other visible web/video views just in case.
        let other_web: Vec<(i32, Rc<WebTab>)> = self
            .web_tabs
            .borrow()
            .iter()
            .filter(|&(&id, _)| id != tab_id)
            .map(|(&id, wv)| (id, Rc::clone(wv)))
            .collect();
        for (id, wv) in other_web {
            let _ = wv.set_visible(false);
            wv.set_memory_usage_low(true);
            self.hidden_since
                .borrow_mut()
                .entry(id)
                .or_insert_with(Instant::now);
        }

        let other_video: Vec<(i32, Rc<MpvPlayer>)> = self
            .video_tabs
            .borrow()
            .iter()
            .filter(|&(&id, _)| id != tab_id)
            .map(|(&id, p)| (id, Rc::clone(p)))
            .collect();
        for (id, player) in other_video {
            player.hide_and_pause();
            if let Some(t) = self.tabs.borrow_mut().get_mut(id)
                && t.kind == TabKind::Video
            {
                t.audible = false;
            }
        }

        self.hidden_since.borrow_mut().remove(&tab_id);
        self.suspend_pending.borrow_mut().remove(&tab_id);
        self.suspend_retry_after.borrow_mut().remove(&tab_id);

        if force_address_sync {
            self.clear_address_focus();
        }

        // Lazily materialize a session-restored unloaded tab when the user selects it.
        let is_unloaded = self
            .tabs
            .borrow()
            .get(tab_id)
            .is_some_and(|t| t.unloaded);
        if is_unloaded {
            self.load_restored_tab(tab_id, false);
            return;
        }

        let bounds = self.current_content_bounds();
        let tab_kind = self.tabs.borrow().get(tab_id).map(|t| t.kind);

        let wv = self.web_tabs.borrow().get(&tab_id).cloned();
        if let Some(wv) = wv {
            if tab_kind == Some(TabKind::Web) {
                let was_suspended = self
                    .tabs
                    .borrow()
                    .get(tab_id)
                    .is_some_and(|t| t.suspended)
                    || wv.is_suspended();
                if was_suspended {
                    wv.resume();
                }
                if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                    t.suspended = false;
                }
                wv.set_memory_usage_low(false);
                let _ = wv.set_bounds(bounds);
                let _ = wv.set_visible(true);
                if self.may_take_focus() {
                    wv.focus();
                }
            } else {
                // Error tab keeping a preserved WebView2 must keep it hidden!
                let _ = wv.set_visible(false);
                wv.set_memory_usage_low(true);
                self.hidden_since
                    .borrow_mut()
                    .entry(tab_id)
                    .or_insert_with(Instant::now);
            }
        }

        let player = self.video_tabs.borrow().get(&tab_id).cloned();
        if let Some(player) = player
            && tab_kind == Some(TabKind::Video)
        {
            let tab_muted = self.tabs.borrow().get(tab_id).is_some_and(|t| t.muted);
            let eff_muted = self.shared.cfg.muted || tab_muted;
            let _ = player.set_mute(eff_muted);
            player.show_and_resume(bounds);
            if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                t.audible = !eff_muted;
            }
        }

        if tab_kind == Some(TabKind::History) {
            self.refresh_history_page();
        } else if tab_kind == Some(TabKind::Bookmarks) {
            self.refresh_bookmarks_page();
        } else if tab_kind == Some(TabKind::Settings) {
            self.refresh_settings_page();
        } else if tab_kind == Some(TabKind::Downloads) {
            self.refresh_downloads_page();
        } else if tab_kind == Some(TabKind::Extensions) {
            self.refresh_extensions_page();
        }

        if matches!(
            tab_kind,
            Some(
                TabKind::NewTab
                    | TabKind::Error
                    | TabKind::TwitchChannel
                    | TabKind::TwitchHome
                    | TabKind::History
                    | TabKind::Bookmarks
                    | TabKind::Settings
                    | TabKind::Downloads
                    | TabKind::Extensions
            )
        ) {
            self.focus_host();
        }

        self.sync_ui(force_address_sync);
        self.maybe_unload_history();

        if tab_kind.is_some_and(TabKind::is_twitch) {
            let actions = self.twitch.on_tab_shown(tab_id, self.parent_hwnd.get());
            self.apply_twitch_actions(actions);
        }
    }

    fn destroy_web_tab(&self, tab_id: i32) {
        if twitch_login::with_guard(|g| g.forget(tab_id)) {
            post_account_event_from_bg(AccountEvent::LoginTabGone(tab_id));
        }
        self.hidden_since.borrow_mut().remove(&tab_id);
        self.suspend_pending.borrow_mut().remove(&tab_id);
        self.suspend_retry_after.borrow_mut().remove(&tab_id);
        // Remove and drop borrow BEFORE dropping WebTab (Close() can pump Win32 messages).
        let removed = self.web_tabs.borrow_mut().remove(&tab_id);
        if let Some(wv) = removed {
            if self.has_active_download_for_tab(tab_id) {
                // Keep this WebView2 alive hidden until its active download(s) finish so
                // closing/navigating the tab never kills an in-progress download.
                // A blob: download reads from the page, so that page has to stay loaded.
                wv.park(!self.has_blob_download_for_tab(tab_id));
                self.shared.parked_download_webviews.borrow_mut().push((tab_id, wv));
                return;
            }
            drop(wv);
        }
        self.release_env_if_no_web_tabs();
    }

    fn ensure_adblock_engine(&self) {
        if !self.shared.adblock_runtime.is_enabled() || self.shared.adblock_runtime.engine().is_some() {
            return;
        }
        let Some(ready) = self.shared.adblock_ready_cache.borrow().clone() else {
            return;
        };
        self.load_adblock_engine(&ready);
    }

    fn drop_adblock_engine(&self) {
        let had_engine = self.shared.adblock_runtime.engine.borrow_mut().take().is_some();
        if had_engine {
            trim_process_memory();
        }
    }

    fn release_env_if_no_web_tabs(&self) {
        let should_release = !self.shared.any_window_has_web_tabs()
            && self.shared.parked_download_webviews.borrow().is_empty()
            && self.shared.active_downloads.borrow().is_empty()
            && self.shared.pending_save_dialogs.borrow().is_empty()
            && self.shared.temp_clear_webview.borrow().is_none()
            && self.shared.temp_cookie_webviews.borrow().is_empty()
            && self.shared.temp_extension_webview.borrow().is_none()
            && self.shared.integrity_job.borrow().is_none();
        if should_release {
            let env = self.shared.web_env.borrow_mut().take();
            self.shared.web_env_extensions_enabled.set(None);
            self.shared.extensions_synced_once.set(false);
            if env.is_some() {
                drop(env);
                memory::log_ram_line("[web] released last WebView2 tab and shared environment");
            }
            self.drop_adblock_engine();
        }
    }

    fn destroy_video_tab(&self, tab_id: i32) {
        let removed = self.video_tabs.borrow_mut().remove(&tab_id);
        drop(removed);
    }

    /// The line below the toolbar; empty hides it.
    fn show_update_notice(self: &Rc<Self>, text: &str) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.global::<crate::UpdateView>().set_notice(text.into());
        self.relayout(true, None);
        let weak = Rc::downgrade(self);
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(this) = weak.upgrade() {
                this.relayout(true, None);
            }
        });
    }

    /// Opens or closes the list of released versions. It is only fetched when opened.
    fn toggle_versions(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let view = ui.global::<crate::UpdateView>();
        if view.get_versions_open() {
            crate::update::close_versions(&view);
        } else {
            view.set_versions_open(true);
            view.set_versions_busy(true);
            view.set_versions_message("Hämtar versioner…".into());
            self.shared.updater.list_versions();
        }
    }

    fn switch_version(self: &Rc<Self>, version: &str) {
        if self.shared.cfg.read_only {
            return;
        }
        if let Some(why) = self.shared.updater.blocker() {
            self.shared.show_version_message(why, false);
            return;
        }
        self.shared.switch_window.set(Some(self.window_id));
        self.shared
            .show_version_message(&format!("Förbereder version {version}…"), true);
        self.shared.updater.switch_to(version);
    }

    fn set_auto_update(&self, on: bool) {
        self.shared.settings.borrow_mut().auto_update = on;
        self.shared.updater.auto(on);
        self.shared.broadcast_auto_update(on);
        self.save_settings_now();
    }

    pub fn apply_ram_snapshot(&self, snapshot: &RamSnapshot) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_ram_text(snapshot.format_short_badge().as_str().into());
            ui.set_ram_details(snapshot.format_details().as_str().into());
        }
    }

    fn effective_suspend_after(&self) -> Option<Duration> {
        self.shared.cfg
            .suspend_env_override
            .or_else(|| self.shared.settings.borrow().suspend_duration())
    }

    fn check_suspend_candidates(self: &Rc<Self>) {
        let Some(suspend_after) = self.effective_suspend_after() else {
            return;
        };
        let now = Instant::now();
        let active_id = self.tabs.borrow().active_id();

        let candidates: Vec<(i32, Rc<WebTab>)> = {
            let tabs = self.tabs.borrow();
            let hidden = self.hidden_since.borrow();
            let pending = self.suspend_pending.borrow();
            let retry_after = self.suspend_retry_after.borrow();
            let web_tabs = self.web_tabs.borrow();

            tabs.tabs()
                .iter()
                .filter(|t| {
                    t.id != active_id
                        && t.kind == TabKind::Web
                        && !t.suspended
                        && !is_web_tab_audible_for_suspend(t)
                        && !pending.contains(&t.id)
                        && !retry_after.get(&t.id).is_some_and(|&until| now < until)
                        && !self.has_active_download_for_tab(t.id)
                })
                .filter_map(|t| {
                    let since = hidden.get(&t.id)?;
                    if now.duration_since(*since) < suspend_after {
                        return None;
                    }
                    let wv = web_tabs.get(&t.id)?;
                    Some((t.id, Rc::clone(wv)))
                })
                .collect()
        };

        for (tab_id, wv) in candidates {
            // Double-check live audio state directly on ICoreWebView2_8 before suspending.
            let is_muted = self.tabs.borrow().get(tab_id).is_some_and(|t| t.muted);
            if !is_muted && wv.is_document_playing_audio() {
                if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
                    t.audible = true;
                }
                continue;
            }
            self.suspend_pending.borrow_mut().insert(tab_id);
            let on_event = self.make_web_event_cb();
            if !wv.try_suspend(tab_id, on_event) {
                self.suspend_pending.borrow_mut().remove(&tab_id);
                self.suspend_retry_after
                    .borrow_mut()
                    .insert(tab_id, Instant::now() + SUSPEND_RETRY_BACKOFF);
            }
        }
    }

    pub fn relayout(&self, force: bool, scale_override: Option<f64>) {
        let bounds = self.compute_content_bounds(scale_override);
        if !force && self.last_bounds.get() == Some(bounds) {
            return;
        }
        self.last_bounds.set(Some(bounds));
        self.ext_popup.close();

        let active_info = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.id, t.kind));
        let Some((active_id, active_kind)) = active_info else {
            return;
        };
        if active_kind == TabKind::Web {
            let active_wv = self.web_tabs.borrow().get(&active_id).cloned();
            if let Some(wv) = active_wv {
                let _ = wv.set_bounds(bounds);
            }
        }
        if active_kind == TabKind::Video {
            let active_video = self.video_tabs.borrow().get(&active_id).cloned();
            if let Some(player) = active_video {
                let _ = player.set_bounds(bounds);
            }
        }
        if active_kind == TabKind::TwitchChannel {
            self.twitch.relayout(self.parent_hwnd.get(), force);
        }
    }

    pub fn notify_window_moved(&self) {
        let active_id = self.tabs.borrow().active_id();
        let active_wv = self.web_tabs.borrow().get(&active_id).cloned();
        if let Some(wv) = active_wv {
            wv.notify_parent_position_changed();
        }
    }

    pub fn update_maximized_property(self: &Rc<Self>) {
        let Some(hwnd) = self.parent_hwnd.get() else {
            return;
        };
        let maximized = window_ops::is_maximized(hwnd);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_window_maximized(maximized);
        }
        if maximized != self.last_maximized.replace(maximized) {
            self.refresh_chrome_rects(None);
            self.schedule_chrome_rects_refresh(None);
        }
    }

    pub fn refresh_chrome_rects(&self, scale_override: Option<f64>) {
        let Some(hwnd) = self.parent_hwnd.get() else {
            return;
        };
        if self.fullscreen.borrow().is_active() {
            window_ops::set_interactive_rects(hwnd, 0, &[]);
            window_ops::set_max_button_rect(hwnd, None);
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let ui_scale = f64::from(ui.window().scale_factor());
        let scale = scale_override.unwrap_or(ui_scale);
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let to_px = |logical: f32| (f64::from(logical) * scale).round() as i32;

        let strip_h = to_px(ui.get_tab_strip_height());
        let tabs_l = to_px(ui.get_tabs_area_left());
        let tabs_r = to_px(ui.get_tabs_area_right());
        let win_l = to_px(ui.get_window_buttons_left());
        let win_r = to_px(ui.get_window_buttons_right());
        let max_l = to_px(ui.get_max_button_left());
        let max_r = to_px(ui.get_max_button_right());

        let interactive = [(tabs_l, 0, tabs_r, strip_h), (win_l, 0, win_r, strip_h)];
        window_ops::set_interactive_rects(hwnd, strip_h, &interactive);
        window_ops::set_max_button_rect(hwnd, Some((max_l, 0, max_r, strip_h)));
    }

    pub fn schedule_chrome_rects_refresh(self: &Rc<Self>, scale_override: Option<f64>) {
        if scale_override.is_some() {
            self.pending_chrome_scale.set(scale_override);
        }
        if !self.chrome_refresh_scheduled.replace(true) {
            // Weak: a timer still pending at exit must not be what keeps the controller alive.
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(this) = weak.upgrade() {
                    this.chrome_refresh_scheduled.set(false);
                    let scale = this.pending_chrome_scale.take();
                    this.refresh_chrome_rects(scale);
                }
            });
        }
    }

    pub fn toggle_user_fullscreen(self: &Rc<Self>) {
        // F11 must ALWAYS get the user out if ANY fullscreen (user or HTML video) is active.
        if self.fullscreen.borrow().is_active() {
            self.exit_all_fullscreen();
        } else {
            self.fullscreen.borrow_mut().user_fullscreen = true;
            self.apply_fullscreen_state();
        }
    }

    pub fn exit_all_fullscreen(self: &Rc<Self>) {
        let html_tab = {
            let mut fs = self.fullscreen.borrow_mut();
            if !fs.is_active() {
                return;
            }
            fs.user_fullscreen = false;
            fs.html_fullscreen_tab.take()
        };
        if let Some(tab_id) = html_tab {
            self.exit_html_fullscreen_in_page(tab_id);
        }
        self.apply_fullscreen_state();
    }

    fn apply_fullscreen_state(self: &Rc<Self>) {
        let want_fs = self.fullscreen.borrow().is_active();
        if want_fs {
            self.hide_popup();
        }
        self.is_fullscreen_flag.set(want_fs);
        let Some(hwnd) = self.parent_hwnd.get() else {
            return;
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_fullscreen(want_fs);
        }
        let mut saved = self.fullscreen.borrow_mut().saved_placement.take();
        window_ops::set_fullscreen(hwnd, want_fs, &mut saved, self.shared.cfg.no_activate);
        self.fullscreen.borrow_mut().saved_placement = saved;
        self.twitch.set_fullscreen_state(want_fs, Some(hwnd));
        self.relayout(true, None);
        self.update_maximized_property();
        self.refresh_chrome_rects(None);
        self.schedule_chrome_rects_refresh(None);
    }

    fn current_content_bounds(&self) -> PhysicalBounds {
        self.compute_content_bounds(None)
    }

    fn compute_content_bounds(&self, scale_override: Option<f64>) -> PhysicalBounds {
        let Some(hwnd) = self.parent_hwnd.get() else {
            return PhysicalBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            };
        };
        let (client_w, client_h) = window_ops::client_size(hwnd);
        if self.fullscreen.borrow().is_active() {
            return PhysicalBounds {
                x: 0,
                y: 0,
                width: client_w,
                height: client_h,
            };
        }

        let (chrome_logical, ui_scale) = self
            .ui
            .upgrade()
            .map(|ui| {
                (
                    f64::from(ui.get_chrome_height()),
                    f64::from(ui.window().scale_factor()),
                )
            })
            .unwrap_or((76.0, 1.0));

        let scale = scale_override.unwrap_or(ui_scale);
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let chrome_px = ((chrome_logical * scale).round() as i32).clamp(0, client_h);
        PhysicalBounds {
            x: 0,
            y: chrome_px,
            width: client_w,
            height: (client_h - chrome_px).max(0),
        }
    }

    pub fn sync_ui(self: &Rc<Self>, force_address: bool) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };

        let (tab_infos, active_id, active_snapshot) = {
            let tabs = self.tabs.borrow();
            let favicons = self.favicons.borrow();
            let list: Vec<TabInfo> = tabs
                .tabs()
                .iter()
                .map(|t| TabInfo {
                    id: t.id,
                    title: SharedString::from(t.title.as_str()),
                    favicon: match favicons.get(&t.id) {
                        Some(icon) => icon.clone(),
                        None if t.kind == TabKind::TwitchHome => twitch_tab_icon(),
                        None => Image::default(),
                    },
                    has_favicon: t.has_favicon || t.kind == TabKind::TwitchHome,
                    loading: t.loading,
                    audible: t.audible,
                    muted: t.muted,
                    native: t.is_native(),
                })
                .collect();
            let active = tabs.active_tab().cloned();
            (list, tabs.active_id(), active)
        };

        let tab_count = tab_infos.len();
        if !self.tab_model_attached.replace(true) {
            ui.set_tabs(ModelRc::from(Rc::clone(&self.tab_model)));
        }

        // Keep one persistent VecModel and apply only minimal remove/move/insert/update ops
        // so Slint does not rebuild tab strip items or drop clicks/drags/hover state.
        let current_rows: Vec<TabInfo> = (0..self.tab_model.row_count())
            .filter_map(|i| self.tab_model.row_data(i))
            .collect();
        let ops = diff_rows(&current_rows, &tab_infos, |r| r.id, |a, b| a == b);
        for op in ops {
            match op {
                ModelDiffOp::Remove(idx) => {
                    self.tab_model.remove(idx);
                }
                ModelDiffOp::Move { from, to } => {
                    let item = self.tab_model.remove(from);
                    self.tab_model.insert(to, item);
                }
                ModelDiffOp::Insert(idx, item) => {
                    self.tab_model.insert(idx, item);
                }
                ModelDiffOp::Update(idx, item) => {
                    self.tab_model.set_row_data(idx, item);
                }
            }
        }

        ui.set_active_tab_id(active_id);

        if tab_count != self.last_tab_count.replace(tab_count) {
            self.refresh_chrome_rects(None);
            self.schedule_chrome_rects_refresh(None);
        }

        if let Some(active) = active_snapshot {
            let page_kind = match active.kind {
                TabKind::NewTab => PageKind::NewTab,
                TabKind::Web => PageKind::Web,
                TabKind::Video => PageKind::Video,
                TabKind::Error => PageKind::Error,
                TabKind::TwitchChannel => PageKind::TwitchChannel,
                TabKind::TwitchHome => PageKind::TwitchHome,
                TabKind::History => PageKind::History,
                TabKind::Bookmarks => PageKind::Bookmarks,
                TabKind::Settings => PageKind::Settings,
                TabKind::Downloads => PageKind::Downloads,
                TabKind::Extensions => PageKind::Extensions,
            };
            ui.set_page_kind(page_kind);
            ui.set_can_go_back(active.can_go_back);
            ui.set_can_go_forward(active.can_go_forward);
            ui.set_loading(active.loading);
            ui.set_secure(active.is_secure());
            ui.set_error_text(SharedString::from(active.error_text.as_str()));

            // Update star button ONLY on bookmarkable pages so startup NewTab never loads bookmarks.json.
            if let Some((bm_url, _)) = is_bookmarkable_tab(&active) {
                ui.set_bookmarkable(true);
                ui.set_bookmarked(self.shared.store.is_bookmarked(&bm_url));
            } else {
                ui.set_bookmarkable(false);
                ui.set_bookmarked(false);
            }

            // Update address bar ONLY when forced (tab switch, nav, Escape) or when unfocused.
            if force_address || !ui.get_address_focused() {
                let current_ui_text = ui.get_address_text();
                if current_ui_text.as_str() != active.url.as_str() {
                    ui.set_address_text(SharedString::from(active.url.as_str()));
                }
            }
        }

        self.sync_popup_ui_flags();
        self.sync_shield_ui();
    }

    fn sync_shield_ui(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let active_web = {
            let tabs = self.tabs.borrow();
            tabs.active_tab()
                .filter(|t| t.kind == TabKind::Web)
                .and_then(|t| {
                    let domain = t
                        .committed_url
                        .as_deref()
                        .and_then(registrable_domain)
                        .or_else(|| registrable_domain(&t.url))?;
                    Some((t.id, domain))
                })
        };

        if let Some((tab_id, domain)) = active_web
            && self.shared.adblock_runtime.is_enabled()
        {
            let active = self.shared.adblock_runtime.is_domain_active(&domain);
            let blocked = self
                .web_tabs
                .borrow()
                .get(&tab_id)
                .map(|wv| wv.blocked_count().min(i32::MAX as u32) as i32)
                .unwrap_or(0);
            ui.set_adblock_visible(true);
            ui.set_adblock_active(active);
            ui.set_adblock_blocked_count(blocked);
            ui.set_adblock_site(SharedString::from(domain.as_str()));
        } else {
            ui.set_adblock_visible(false);
            ui.set_adblock_active(self.shared.adblock_runtime.is_enabled());
            ui.set_adblock_blocked_count(0);
            ui.set_adblock_site(SharedString::default());
        }
    }

    fn make_blocked_activity_cb(&self, tab_id: i32) -> Rc<dyn Fn()> {
        let shared_weak = Rc::downgrade(&self.shared);
        Rc::new(move || {
            let Some(shared) = shared_weak.upgrade() else {
                return;
            };
            let Some(owner) = shared.window_owning_tab(tab_id) else {
                return;
            };
            if !owner.blocked_ui_timer_armed.replace(true) {
                let target = Rc::downgrade(&owner);
                owner.blocked_ui_timer.borrow().start(
                    TimerMode::SingleShot,
                    SHIELD_COUNTER_THROTTLE,
                    move || {
                        if let Some(target) = target.upgrade() {
                            target.blocked_ui_timer_armed.set(false);
                            target.sync_shield_ui();
                        }
                    },
                );
            }
        })
    }

    fn make_web_event_cb(&self) -> crate::web::WebEventCallback {
        let shared_weak = Rc::downgrade(&self.shared);
        Rc::new(move |ev| {
            if let Some(shared) = shared_weak.upgrade() {
                shared.enqueue(AppEvent::Web(ev));
            }
        })
    }

    // --- Test script automation (SIMPLEBROWSER_SCRIPT) ---

    fn schedule_script_step(&self, delay: Duration) {
        self.shared.schedule_script_step(delay);
    }

    fn run_next_script_step(self: &Rc<Self>) {
        let cmd = self.shared.script_queue.borrow_mut().pop_front();
        let Some(cmd) = cmd else {
            return;
        };

        // Drain any pending UI/Web events before running the next scripted step.
        self.shared.drain_events();

        match cmd {
            ScriptCommand::Open(raw) => {
                self.cmd_new_tab();
                self.cmd_navigate(&raw);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::NewTab => {
                self.cmd_new_tab();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::NewWindow => {
                self.cmd_new_window();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::MoveTabToWindow { tab, window } => {
                let moved = match window {
                    Some(window) => self.shared.move_tab(tab, window, usize::MAX),
                    None => self.shared.move_tab_to_new_window(tab, None),
                };
                if !moved {
                    memory::log_ram_line(&format!("[script] movetab {tab}: not moved"));
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::FocusWindow(id) => {
                self.shared.mark_window_active(id);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Navigate(raw) => {
                self.cmd_navigate(&raw);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Activate(index) => {
                let id = self.tabs.borrow().id_at(index);
                if let Some(id) = id {
                    self.cmd_activate_tab(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ActivateId(id) => {
                self.cmd_activate_tab(id);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Close(index) => {
                let id = self.tabs.borrow().id_at(index);
                if let Some(id) = id {
                    self.cmd_close_tab(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::CloseActive => {
                let id = self.tabs.borrow().active_id();
                self.cmd_close_tab(id);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Move(from, to) => {
                let id = self.tabs.borrow().id_at(from);
                if let Some(id) = id {
                    self.cmd_move_tab(id, to);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Reopen => {
                self.cmd_reopen_last_closed();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::NextTab => {
                self.handle_shortcut(ShortcutAction::NextTab);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::PrevTab => {
                self.handle_shortcut(ShortcutAction::PrevTab);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Back => {
                self.cmd_go_back();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Forward => {
                self.cmd_go_forward();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Reload => {
                self.cmd_reload();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Stop => {
                self.cmd_stop_loading();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Fullscreen => {
                self.toggle_user_fullscreen();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ToggleAdblock => {
                self.cmd_toggle_adblock_site();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Eval(js) => {
                let active_id = self.tabs.borrow().active_id();
                let wv = self.web_tabs.borrow().get(&active_id).cloned();
                if let Some(wv) = wv {
                    let _ = wv.eval(&js);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TabDrag { tab, x, y, end } => {
                self.shared.script_drag(tab, x, y, end);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DragShot(path) => {
                if let Err(err) = self.shared.save_drag_preview(std::path::Path::new(&path)) {
                    eprintln!("dragshot failed: {err}");
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::MoveWindow(x, y) => {
                if let Some(window) = self.window.borrow().as_ref() {
                    window
                        .window()
                        .set_position(slint::PhysicalPosition::new(x, y));
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::CloseWindow => {
                // The next step runs in the window that is left.
                self.schedule_script_step(Duration::from_millis(500));
                if let Some(hwnd) = self.parent_hwnd.get() {
                    window_ops::close(hwnd);
                }
            }
            ScriptCommand::Resize(w, h) => {
                if let Some(hwnd) = self.parent_hwnd.get() {
                    window_ops::resize_window(hwnd, w as i32, h as i32, self.shared.cfg.no_activate);
                    self.relayout(true, None);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Screenshot(path) => {
                if let Some(hwnd) = self.parent_hwnd.get()
                    && let Err(err) =
                        window_ops::capture_window_screenshot(hwnd, std::path::Path::new(&path))
                {
                    eprintln!("screenshot failed: {err}");
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchSetQuality(q) => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::SelectQuality(q), self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchTogglePause => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::TogglePause, self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchToggleMute => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::ToggleMute, self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchVolume(vol) => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::SetVolume(vol), self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchToggleChat => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::ToggleChat, self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchToggleFullscreen => {
                self.toggle_user_fullscreen();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchOpenAsWeb => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::OpenAsWeb, self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchOpenChannel(login) => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::HomeOpenChannel(login), self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchHomeSearch(query) => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::HomeSearch(query), self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchHomeRefresh => {
                let actions = self
                    .twitch
                    .handle_event(TwitchEvent::HomeRefresh, self.parent_hwnd.get());
                self.apply_twitch_actions(actions);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchChatScroll(notches) => {
                self.twitch.scroll_chat_for_script(notches);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchChatIrc(line) => {
                self.twitch.inject_chat_irc_for_script(&line);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchPointer(action, x, y) => {
                self.twitch.dispatch_pointer_for_script(&action, x, y);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Scroll(px) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.global::<crate::TwitchChannel>().invoke_scroll_page(-px as f32);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchAd(seconds) => {
                self.twitch.fake_ad(seconds);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchAdBackup(clean) => {
                self.twitch.fake_ad_backup(clean);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchAdAudible(on) => {
                self.twitch.fake_ad_audible(on);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchAdBroken(on) => {
                self.twitch.fake_ad_broken(on);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchSimulateFail(fails) => {
                self.twitch.simulate_stream_failure(fails);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchUi(action, arg) => {
                if let Some(ui) = self.ui.upgrade() {
                    crate::twitch::invoke_ui(&ui, &action, &arg);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchClick(x, y) => {
                self.twitch.click_video_for_script(x, y);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::PostKey(key) => {
                if let Some(hwnd) = self.parent_hwnd.get() {
                    window_ops::post_key(hwnd, key);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::PostMouse(target, button, x, y) => {
                if let Some(hwnd) = self.parent_hwnd.get() {
                    let popup = self.popup.popup_hwnd();
                    window_ops::post_mouse(hwnd, popup, &target, &button, x, y);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TypeAddress(text) => {
                self.ignore_next_focus_load.set(false);
                if let Some(ui) = self.ui.upgrade() {
                    ui.invoke_set_address_typed(SharedString::from(text.as_str()));
                }
                self.shared.store.ensure_history_loaded();
                self.cmd_address_edited(&text);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::AddressFocus => {
                self.ignore_next_focus_load.set(false);
                self.focus_address_bar();
                self.cmd_address_focus_changed(true);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::AddressBlur => {
                self.clear_address_focus();
                self.cmd_address_focus_changed(false);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::AddressKey(key) => {
                match key.as_str() {
                    "down" => self.cmd_address_key_down(),
                    "up" => self.cmd_address_key_up(),
                    "enter" => {
                        let raw = self
                            .ui
                            .upgrade()
                            .map(|u| u.get_address_text().to_string())
                            .unwrap_or_default();
                        self.cmd_navigate(&raw);
                    }
                    "esc" | "escape" => {
                        if self.popup.mode() == Some(PopupMode::Suggestions) {
                            self.cmd_address_dismiss_suggestions();
                        } else {
                            self.cmd_address_cancelled();
                        }
                    }
                    "shift-del" | "shift_del" => self.cmd_address_shift_delete(),
                    _ => {}
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::BookmarkToggle => {
                self.cmd_toggle_bookmark();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::BookmarkBarToggle => {
                self.cmd_toggle_bookmark_bar();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::MenuToggle => {
                self.cmd_toggle_menu();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::MenuAction(name) => {
                if let Some(act) = parse_menu_action_name(&name) {
                    self.hide_popup();
                    self.handle_menu_action(act);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::OpenHistory => {
                self.cmd_open_history();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::OpenBookmarks => {
                self.cmd_open_bookmarks();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::OpenSettings => {
                self.cmd_open_settings();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::OpenDownloads => {
                self.cmd_open_downloads();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::OpenExtensions => {
                self.cmd_open_extensions();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ExtensionAdd(path) => {
                self.cmd_extension_add_path(PathBuf::from(path));
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ExtensionSetEnabled(id, on) => {
                self.cmd_extension_set_enabled(&id, on);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ExtensionRemove(id) => {
                self.cmd_extension_remove(&id);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ExtensionOpenPopup(id) => {
                self.cmd_extension_open_popup_default(&id);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::SettingSet(key, value) => {
                self.script_setting_set(&key, &value);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::AdblockRemoveSite(domain) => {
                self.cmd_settings_remove_adblock_site(&domain);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::ClearBrowsingData(targets, range) => {
                let history = targets == "all" || targets.contains("history");
                let cookies = targets == "all" || targets.contains("cookies");
                let cache = targets == "all" || targets.contains("cache");
                let r = match range.as_str() {
                    "last-hour" | "last_hour" | "hour" => HistoryClearRange::LastHour,
                    "today" | "idag" => HistoryClearRange::Today,
                    _ => HistoryClearRange::All,
                };
                self.cmd_settings_clear_browsing_data(history, cookies, cache, r);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DownloadPause(idx) => {
                let id = self.download_id_at(idx);
                if let Some(id) = id {
                    self.cmd_download_pause(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DownloadResume(idx) => {
                let id = self.download_id_at(idx);
                if let Some(id) = id {
                    self.cmd_download_resume(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DownloadCancel(idx) => {
                let id = self.download_id_at(idx);
                if let Some(id) = id {
                    self.cmd_download_cancel(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DownloadRemove(idx) => {
                let id = self.download_id_at(idx);
                if let Some(id) = id {
                    self.cmd_download_remove(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DownloadClear => {
                self.cmd_downloads_clear_finished();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::DownloadOpen(idx, confirm) => {
                if let Some(id) = self.download_id_at(idx) {
                    let is_dangerous = self
                        .shared.download_store
                        .borrow_mut()
                        .get(id as u64)
                        .is_some_and(DownloadItem::is_dangerous);
                    if !is_dangerous || confirm {
                        self.cmd_download_open(id);
                    } else {
                        *self.downloads_status.borrow_mut() =
                            "Bekräftelse krävs för farlig filtyp.".to_string();
                        self.refresh_downloads_page();
                    }
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::RequestClose => {
                if self.handle_window_close_request() {
                    let is_last = self.shared.window_count() <= 1;
                    self.close_window();
                    if !is_last {
                        self.shared.schedule_script_step(Duration::ZERO);
                    }
                } else {
                    self.schedule_script_step(Duration::ZERO);
                }
            }
            ScriptCommand::ConfirmClose => {
                self.cmd_confirm_close_with_downloads();
            }
            ScriptCommand::CancelClose => {
                self.cmd_cancel_close_with_downloads();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::HistorySearch(q) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_history_search_query(SharedString::from(q.as_str()));
                }
                self.cmd_history_search_changed(q);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::HistoryDelete(url) => {
                self.cmd_history_delete_url(&url);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::HistoryClear(range) => {
                let r = match range.as_str() {
                    "last-hour" | "last_hour" | "hour" => HistoryClearRange::LastHour,
                    "today" | "idag" => HistoryClearRange::Today,
                    _ => HistoryClearRange::All,
                };
                self.cmd_history_clear(r);
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::BookmarkRename(idx, title) => {
                let id = self.shared.store.bookmarks().get(idx).map(|b| b.id as i32);
                if let Some(id) = id {
                    self.cmd_bookmark_rename(id, &title);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::BookmarkDelete(idx) => {
                let id = self.shared.store.bookmarks().get(idx).map(|b| b.id as i32);
                if let Some(id) = id {
                    self.cmd_bookmark_delete(id);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::BookmarkMove(idx, dir) => {
                let id = self.shared.store.bookmarks().get(idx).map(|b| b.id as i32);
                if let Some(id) = id {
                    let delta = if dir == "up" { -1 } else { 1 };
                    self.cmd_bookmark_move(id, delta);
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Zoom(dir) => {
                match dir.as_str() {
                    "in" | "+" => self.cmd_zoom_in(),
                    "out" | "-" => self.cmd_zoom_out(),
                    _ => self.cmd_zoom_reset(),
                }
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Find => {
                self.cmd_find_in_page();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::PopupHide => {
                self.hide_popup();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::FlushStore => {
                if !self.shared.cfg.read_only {
                    self.flush_pending_history_writes();
                }
                self.shared.save_session();
                self.shared.settings_writer.flush();
                self.shared.download_store.borrow().flush();
                self.shared.store.flush();
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::TwitchAccount(command) => {
                self.shared.enqueue(AppEvent::Account {
                    window: Some(self.window_id),
                    event: AccountEvent::Script(command),
                });
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Wait(secs) => {
                self.schedule_script_step(Duration::from_secs_f64(secs));
            }
            ScriptCommand::Dump(label) => {
                self.dump_state(label.as_deref());
                self.schedule_script_step(Duration::ZERO);
            }
            ScriptCommand::Quit => {
                self.shared.quit_all_windows();
            }
        }
    }

    fn dump_state(&self, label: Option<&str>) {
        let ram = memory::sample();
        self.apply_ram_snapshot(&ram);

        let web_pairs: Vec<(i32, Rc<WebTab>)> = self
            .web_tabs
            .borrow()
            .iter()
            .map(|(&id, wv)| (id, Rc::clone(wv)))
            .collect();
        let mut browser_pids = HashMap::new();
        for (id, wv) in web_pairs {
            if let Some(pid) = wv.browser_process_id() {
                browser_pids.insert(id, pid);
            }
        }

        let active_id = self.tabs.borrow().active_id();
        let active_player = self.video_tabs.borrow().get(&active_id).cloned();
        let mpv_diag = active_player.and_then(|p| p.diagnostics_summary());

        let active_domain = self
            .tabs
            .borrow()
            .active_tab()
            .filter(|t| t.kind == TabKind::Web)
            .and_then(|t| {
                t.committed_url
                    .as_deref()
                    .and_then(registrable_domain)
                    .or_else(|| registrable_domain(&t.url))
            });
        let active_blocked = self
            .web_tabs
            .borrow()
            .get(&active_id)
            .map(|wv| wv.blocked_count())
            .unwrap_or(0);
        let site_active = active_domain
            .as_deref()
            .map(|d| self.shared.adblock_runtime.is_domain_active(d))
            .unwrap_or_else(|| self.shared.adblock_runtime.is_enabled());
        let engine_loaded = self.shared.adblock_runtime.engine().is_some();
        let (cache_ready, list_count) = self
            .shared.adblock_ready_cache
            .borrow()
            .as_ref()
            .map(|c| (true, c.list_count))
            .unwrap_or((false, 0));

        let adblock_json = Some(
            serde_json::json!({
                "enabled": self.shared.adblock_runtime.is_enabled(),
                "engine_loaded": engine_loaded,
                "cache_ready": cache_ready,
                "list_count": list_count,
                "site": active_domain,
                "site_active": site_active,
                "blocked_count": active_blocked,
                "paused_sites": self.shared.adblock_runtime.disabled_sites_list(),
            })
            .to_string(),
        );

        let twitch_json = self.twitch.format_dump_json(active_id);
        let fullscreen = self.fullscreen.borrow().is_active();
        let popup_mode_str = match self.popup.mode() {
            Some(PopupMode::Suggestions) => Some("suggestions"),
            Some(PopupMode::Menu) => Some("menu"),
            None => None,
        };
        let (chrome_height, bookmarked, zoom_percent, history_rows_count) = self
            .ui
            .upgrade()
            .map(|u| {
                let z = self
                    .tabs
                    .borrow()
                    .active_tab()
                    .map(|t| t.zoom_percent)
                    .unwrap_or(100);
                (
                    u.get_chrome_height(),
                    u.get_bookmarked(),
                    z,
                    self.history_model.row_count(),
                )
            })
            .unwrap_or((0.0, false, 100, 0));
        // Important: read loaded counts without forcing lazy history/bookmarks disk loads!
        let phase5_json = Some(
            serde_json::json!({
                "popup_visible": self.popup.is_visible(),
                "popup_alive": self.popup.is_window_alive(),
                "popup_hook_active": self.popup.has_active_mouse_hook(),
                "popup_mode": popup_mode_str,
                "popup_selected_index": self.popup.selected_index(),
                "popup_suggestions_count": self.popup.suggestions_count(),
                "history_loaded": self.shared.store.is_history_loaded(),
                "loaded_history_count": self.shared.store.loaded_history_count(),
                "history_rows_count": history_rows_count,
                "bookmark_bar_visible": self.bookmark_bar_visible.get(),
                "bookmarked": bookmarked,
                "loaded_bookmark_count": self.shared.store.loaded_bookmark_count(),
                "chrome_height": chrome_height,
                "zoom_percent": zoom_percent,
            })
            .to_string(),
        );
        let settings_json = Some(self.format_settings_dump_json());
        let downloads_json = Some(self.format_downloads_dump_json());
        let extensions_json = Some(self.format_extensions_dump_json());
        let windows = self.shared.window_dump_list();
        let line = {
            let tabs = self.tabs.borrow();
            format_dump_json_line(&DumpContext {
                label,
                tabs: &tabs,
                windows: &windows,
                browser_pids: &browser_pids,
                ram: &ram,
                fullscreen,
                mpv_diag: mpv_diag.as_deref(),
                adblock_json: adblock_json.as_deref(),
                twitch_json: twitch_json.as_deref(),
                phase5_json: phase5_json.as_deref(),
                settings_json: settings_json.as_deref(),
                downloads_json: downloads_json.as_deref(),
                extensions_json: extensions_json.as_deref(),
            })
        };

        if let Some(path) = &self.shared.cfg.script_log {
            if let Err(err) = append_dump_line(path, &line) {
                eprintln!("{err}");
            }
        } else {
            println!("{line}");
        }
    }
}

fn decoded_favicon_to_slint_image(decoded: DecodedFavicon) -> Option<Image> {
    if decoded.width == 0 || decoded.height == 0 {
        return None;
    }
    let buffer =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&decoded.rgba, decoded.width, decoded.height);
    Some(Image::from_rgba8(buffer))
}

// ============================================================================
// Phase 5 GLUE: Suggestions, Bookmarks, Native Pages, Menu, WebView2 Tools,
//               Session Restore & Crash-Loop Guard
// ============================================================================

impl AppController {
    fn address_popup_anchor(&self) -> Option<PopupAnchor> {
        let ui = self.ui.upgrade()?;
        let x = ui.get_address_bar_x();
        let y = ui.get_address_bar_y();
        let w = ui.get_address_bar_width();
        let h = ui.get_address_bar_height();
        if w > 40.0 && h > 10.0 {
            Some(PopupAnchor {
                x,
                y,
                width: w,
                height: h,
                align: PopupAlign::Left,
            })
        } else {
            let scale = ui.window().scale_factor().max(0.5);
            let win_w = ui.window().size().width as f32 / scale;
            Some(PopupAnchor {
                x: 108.0,
                y: ui.get_tab_strip_height() + 6.0,
                width: (win_w - 200.0).clamp(240.0, 760.0),
                height: 31.0,
                align: PopupAlign::Left,
            })
        }
    }

    fn menu_popup_anchor(&self) -> Option<PopupAnchor> {
        let ui = self.ui.upgrade()?;
        let x = ui.get_menu_button_x();
        let y = ui.get_menu_button_y();
        let w = ui.get_menu_button_width();
        let h = ui.get_menu_button_height();
        if w > 10.0 && h > 10.0 {
            Some(PopupAnchor {
                x,
                y,
                width: w,
                height: h,
                align: PopupAlign::Right,
            })
        } else {
            let scale = ui.window().scale_factor().max(0.5);
            let win_w = ui.window().size().width as f32 / scale;
            Some(PopupAnchor {
                x: (win_w - 40.0).max(16.0),
                y: ui.get_tab_strip_height() + 6.0,
                width: 30.0,
                height: 30.0,
                align: PopupAlign::Right,
            })
        }
    }

    fn current_menu_state(&self) -> MenuState {
        let (is_web_tab, zoom_percent) = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.kind == TabKind::Web && !t.unloaded, t.zoom_percent))
            .unwrap_or((false, 100));
        MenuState {
            update_ready: self.ui.upgrade().is_some_and(|ui| ui.global::<crate::UpdateView>().get_ready()),
            bookmark_bar_visible: self.bookmark_bar_visible.get(),
            is_web_tab,
            zoom_percent,
        }
    }

    fn clear_history_model(&self) {
        if self.history_model.row_count() > 0 {
            self.history_model.set_vec(Vec::new());
        }
        if let Some(ui) = self.ui.upgrade()
            && ui.get_history_total_count() != 0
        {
            ui.set_history_total_count(0);
        }
    }

    fn needs_history(&self) -> bool {
        let address_focused = self
            .ui
            .upgrade()
            .is_some_and(|u| u.get_address_focused());
        let on_history_page = self
            .tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::History);
        let suggestions_open = self.popup.mode() == Some(PopupMode::Suggestions);
        address_focused || on_history_page || suggestions_open
    }

    fn maybe_unload_history(&self) {
        let active_kind = self.tabs.borrow().active_tab().map(|t| t.kind);
        let on_history_page = active_kind == Some(TabKind::History);
        let on_bookmarks_page = active_kind == Some(TabKind::Bookmarks);
        let on_downloads_page = active_kind == Some(TabKind::Downloads);
        let on_extensions_page = active_kind == Some(TabKind::Extensions);
        let on_settings_page = active_kind == Some(TabKind::Settings);
        if !on_settings_page && let Some(ui) = self.ui.upgrade() {
            let view = ui.global::<crate::UpdateView>();
            if view.get_versions_open() {
                crate::update::close_versions(&view);
            }
        }
        if !on_history_page {
            self.clear_history_model();
        }
        if !on_bookmarks_page && self.bookmarks_page_model.row_count() > 0 {
            self.bookmarks_page_model.set_vec(Vec::new());
        }
        if !on_downloads_page && self.downloads_model.row_count() > 0 {
            self.downloads_model.set_vec(Vec::new());
        }
        if !on_extensions_page && self.extension_rows_model.row_count() > 0 {
            self.extension_rows_model.set_vec(Vec::new());
        }
        if !on_settings_page && self.adblock_paused_model.row_count() > 0 {
            self.adblock_paused_model.set_vec(Vec::new());
        }
        if !self.shared.any_window_needs_history() {
            self.shared.store.unload_history();
            self.history_load_in_flight.set(None);
        }
    }

    fn request_history_load_with_refresh(&self) {
        if self.shared.exiting.get() || self.shared.store.is_history_loaded() {
            return;
        }
        if self.history_load_in_flight.get().is_some() {
            return;
        }
        let load_gen = self.history_load_gen.get().wrapping_add(1).max(1);
        self.history_load_gen.set(load_gen);
        self.history_load_in_flight.set(Some(load_gen));
        self.shared.store.load_history_async(move |ok| {
            post_app_event_from_bg(move || AppEvent::HistoryLoadFinished { load_gen, ok });
        });
    }

    fn handle_history_load_finished(&self, load_gen: u64, ok: bool) {
        if self.history_load_in_flight.get() == Some(load_gen) {
            self.history_load_in_flight.set(None);
        }
        let pending_query = self.pending_suggest_query.borrow_mut().take();
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let address_focused = ui.get_address_focused();
        let current_text = ui.get_address_text().to_string();
        if should_refresh_suggestions_after_load(
            ok,
            self.shared.exiting.get(),
            self.is_fullscreen(),
            self.shared.store.is_history_loaded(),
            address_focused,
            pending_query.as_deref(),
            &current_text,
            self.popup.selected_index(),
            self.popup.mode(),
        ) {
            self.show_suggestions_for_query(&current_text, -1, false);
        }
    }

    fn queue_title_update(self: &Rc<Self>, tab_id: i32, clean_url: &str, title: String) {
        if self.shared.cfg.read_only || self.shared.exiting.get() {
            return;
        }
        let _ = self
            .title_writes
            .borrow_mut()
            .queue_title(tab_id, clean_url, title, Instant::now());
        self.arm_title_flush_timer();
    }

    fn arm_title_flush_timer(self: &Rc<Self>) {
        if self.shared.exiting.get() {
            self.title_flush_timer.borrow().stop();
            return;
        }
        let Some(next_deadline) = self.title_writes.borrow().next_deadline() else {
            self.title_flush_timer.borrow().stop();
            return;
        };
        let delay = next_deadline.saturating_duration_since(Instant::now());
        let weak = Rc::downgrade(self);
        self.title_flush_timer
            .borrow()
            .start(TimerMode::SingleShot, delay, move || {
                if let Some(this) = weak.upgrade() {
                    this.flush_due_titles();
                }
            });
    }

    fn flush_due_titles(self: &Rc<Self>) {
        if self.shared.exiting.get() {
            return;
        }
        let due = self.title_writes.borrow_mut().take_due(Instant::now());
        if !self.shared.cfg.read_only {
            for (url, title) in due {
                self.shared.store.update_title(&url, &title);
            }
        }
        self.arm_title_flush_timer();
    }

    fn flush_and_remove_tab_title(&self, tab_id: i32) {
        let flushed = self.title_writes.borrow_mut().flush_and_remove_tab(tab_id);
        if !self.shared.cfg.read_only
            && let Some((url, title)) = flushed
        {
            self.shared.store.update_title(&url, &title);
        }
        if self.title_writes.borrow().next_deadline().is_none() {
            self.title_flush_timer.borrow().stop();
        }
    }

    fn arm_spa_visit_timer(self: &Rc<Self>) {
        if self.shared.exiting.get() {
            self.spa_visit_timer.borrow().stop();
            return;
        }
        let Some(next_deadline) = self.spa_visits.borrow().next_deadline() else {
            self.spa_visit_timer.borrow().stop();
            return;
        };
        let delay = next_deadline.saturating_duration_since(Instant::now());
        let weak = Rc::downgrade(self);
        self.spa_visit_timer
            .borrow()
            .start(TimerMode::SingleShot, delay, move || {
                if let Some(this) = weak.upgrade() {
                    this.flush_due_spa_visits();
                }
            });
    }

    fn flush_due_spa_visits(self: &Rc<Self>) {
        if self.shared.exiting.get() {
            return;
        }
        let due = self.spa_visits.borrow_mut().take_due(Instant::now());
        for visit in due {
            self.commit_spa_visit(visit);
        }
        self.arm_spa_visit_timer();
    }

    fn commit_spa_visit(&self, visit: CommittedSpaVisit) {
        let should_record = {
            let mut tabs = self.tabs.borrow_mut();
            if let Some(t) = tabs.get_mut(visit.tab_id)
                && t.kind == TabKind::Web
                && t.committed_url
                    .as_deref()
                    .and_then(url_without_fragment)
                    == url_without_fragment(&visit.clean_url)
                && t.last_recorded_url
                    .as_deref()
                    .and_then(url_without_fragment)
                    != url_without_fragment(&visit.clean_url)
            {
                t.last_recorded_url = Some(visit.clean_url.clone());
                true
            } else {
                false
            }
        };
        if should_record {
            self.flush_and_remove_tab_title(visit.tab_id);
            self.title_writes.borrow_mut().on_visit_recorded(
                visit.tab_id,
                visit.clean_url,
                visit.title.clone(),
            );
            if !self.shared.cfg.read_only {
                self.shared.store.record_visit(&visit.raw_url, &visit.title);
            }
        }
    }

    fn flush_pending_history_writes(&self) {
        let pending_spa = self.spa_visits.borrow_mut().flush_all();
        for visit in pending_spa {
            self.commit_spa_visit(visit);
        }
        let pending_titles = self.title_writes.borrow_mut().flush_all();
        if !self.shared.cfg.read_only {
            for (url, title) in pending_titles {
                self.shared.store.update_title(&url, &title);
            }
        }
    }

    fn cmd_address_focus_changed(&self, focused: bool) {
        if focused {
            if self.popup.mode() == Some(PopupMode::Menu) {
                self.hide_popup();
            }
            if !self.ignore_next_focus_load.replace(false) {
                self.request_history_load_with_refresh();
            }
        } else {
            *self.pending_suggest_query.borrow_mut() = None;
            self.clear_inline_autocomplete();
            if self.popup.mode() == Some(PopupMode::Suggestions) {
                self.hide_popup();
            }
            self.maybe_unload_history();
        }
    }

    fn cmd_address_edited(&self, text: &str) {
        if self.shared.exiting.get() || self.is_fullscreen() {
            *self.pending_suggest_query.borrow_mut() = None;
            self.clear_inline_autocomplete();
            self.hide_popup();
            return;
        }
        let allow_inline = {
            let mut prev = self.last_address_typed.borrow_mut();
            let growing = text.chars().count() > prev.chars().count()
                || (!prev.is_empty() && !prev.starts_with(text));
            prev.clear();
            prev.push_str(text);
            growing
        };
        if text.trim().is_empty() {
            *self.pending_suggest_query.borrow_mut() = None;
            self.clear_inline_autocomplete();
            if self.popup.mode() == Some(PopupMode::Suggestions) {
                self.hide_popup();
            }
            return;
        }
        self.show_suggestions_for_query(text, -1, allow_inline);
    }

    fn clear_inline_autocomplete(&self) {
        *self.inline_autocomplete_url.borrow_mut() = None;
        if let Some(ui) = self.ui.upgrade()
            && !ui.get_address_inline_suffix().is_empty()
        {
            ui.set_address_inline_suffix(SharedString::default());
        }
    }

    fn cmd_address_accept_inline(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let suffix = ui.get_address_inline_suffix().to_string();
        if suffix.is_empty() {
            return;
        }
        let full = format!("{}{}", ui.get_address_text(), suffix);
        self.clear_inline_autocomplete();
        *self.last_address_typed.borrow_mut() = full.clone();
        ui.invoke_set_address_typed(SharedString::from(full.as_str()));
        self.show_suggestions_for_query(&full, -1, false);
    }

    fn cmd_address_clear_inline(&self) {
        self.clear_inline_autocomplete();
    }

    fn show_suggestions_for_query(&self, query: &str, selected_index: i32, allow_inline: bool) {
        if self.shared.exiting.get() {
            return;
        }
        if !self.shared.store.is_history_loaded() {
            *self.pending_suggest_query.borrow_mut() = Some(query.to_string());
            self.request_history_load_with_refresh();
        } else {
            *self.pending_suggest_query.borrow_mut() = None;
        }
        let Some(anchor) = self.address_popup_anchor() else {
            return;
        };
        let (search_template, search_name) = {
            let s = self.shared.settings.borrow();
            (
                s.effective_search_template().to_string(),
                s.effective_search_engine_name(),
            )
        };
        let suggestions =
            self.shared.store
                .suggest_with_search(query, crate::popup::MAX_SUGGESTIONS, &search_template);
        if suggestions.is_empty() {
            self.clear_inline_autocomplete();
            self.hide_popup();
            return;
        }
        if allow_inline && selected_index < 0 {
            let inline = suggestions.iter().find_map(|s| {
                if matches!(s.kind, StoreSuggestionKind::Bookmark | StoreSuggestionKind::History) {
                    compute_inline_autocomplete(query, &s.url)
                        .map(|suffix| (suffix, s.url.clone()))
                } else {
                    None
                }
            });
            match inline {
                Some((suffix, url)) => {
                    *self.inline_autocomplete_url.borrow_mut() = Some(url);
                    if let Some(ui) = self.ui.upgrade() {
                        ui.set_address_inline_suffix(SharedString::from(suffix.as_str()));
                    }
                }
                None => self.clear_inline_autocomplete(),
            }
        } else {
            self.clear_inline_autocomplete();
        }
        let items = suggestions
            .into_iter()
            .map(|s| {
                let (kind, deletable) = match s.kind {
                    StoreSuggestionKind::Bookmark => (SuggestionKind::Bookmark, false),
                    StoreSuggestionKind::History => (SuggestionKind::History, true),
                    StoreSuggestionKind::Search => (SuggestionKind::Search, false),
                };
                make_suggestion_item_with_engine(
                    kind,
                    &s.url,
                    &s.title,
                    query,
                    deletable,
                    search_name,
                )
            })
            .collect();
        self.popup.show_suggestions(anchor, items, selected_index);
        self.sync_popup_ui_flags();
    }

    fn cmd_address_key_down(&self) {
        if self.is_fullscreen() {
            return;
        }
        self.clear_inline_autocomplete();
        if self.popup.mode() == Some(PopupMode::Suggestions) {
            let _ = self.popup.select_next();
            return;
        }
        let query = self
            .ui
            .upgrade()
            .map(|u| u.get_address_text().to_string())
            .unwrap_or_default();
        self.show_suggestions_for_query(&query, 0, false);
    }

    fn cmd_address_key_up(&self) {
        self.clear_inline_autocomplete();
        if self.popup.mode() == Some(PopupMode::Suggestions) {
            let _ = self.popup.select_prev();
        }
    }

    fn cmd_address_shift_delete(&self) {
        if self.popup.mode() != Some(PopupMode::Suggestions) {
            return;
        }
        let idx = self.popup.selected_index();
        if idx < 0 {
            return;
        }
        if let Some(item) = self.popup.selected_suggestion()
            && item.deletable
        {
            let url = item.url.to_string();
            if !self.shared.cfg.read_only {
                self.shared.store.delete_url(&url);
            }
            self.popup.remove_suggestion_at(idx as usize);
            self.sync_popup_ui_flags();
        }
    }

    fn cmd_address_dismiss_suggestions(&self) {
        *self.pending_suggest_query.borrow_mut() = None;
        self.clear_inline_autocomplete();
        if self.popup.mode() == Some(PopupMode::Suggestions) {
            self.hide_popup();
        }
    }

    fn cmd_activate_suggestion(self: &Rc<Self>, url: String) {
        *self.pending_suggest_query.borrow_mut() = None;
        self.hide_popup();
        let active_id = self.tabs.borrow().active_id();
        self.clear_address_focus();
        self.maybe_unload_history();
        self.navigate_stored_url(active_id, TabKind::Web, url);
    }

    fn cmd_delete_history_suggestion(&self, url: &str) {
        if !self.shared.cfg.read_only {
            self.shared.store.delete_url(url);
        }
        self.sync_popup_ui_flags();
        self.shared.broadcast_history_changed();
    }

    fn cmd_child_view_clicked(self: &Rc<Self>) {
        *self.pending_suggest_query.borrow_mut() = None;
        self.hide_popup();
        let was_focused = self
            .ui
            .upgrade()
            .is_some_and(|u| u.get_address_focused());
        if was_focused {
            self.clear_address_focus();
            self.sync_ui(true);
        }
        self.maybe_unload_history();
    }

    fn cmd_toggle_menu(self: &Rc<Self>) {
        if self.shared.exiting.get() || self.is_fullscreen() {
            return;
        }
        *self.pending_suggest_query.borrow_mut() = None;
        if self.is_menu_open() {
            self.hide_popup();
            return;
        }
        let was_addr_focused = self.ui.upgrade().is_some_and(|u| u.get_address_focused());
        if was_addr_focused {
            self.clear_address_focus();
            self.sync_ui(true);
            self.maybe_unload_history();
        }
        // Move Win32 keyboard focus off WebView2 (when !no_activate) so clicking back into
        // the web page reliably triggers WebView2::GotFocus and closes the menu.
        self.focus_host();
        let Some(anchor) = self.menu_popup_anchor() else {
            return;
        };
        let state = self.current_menu_state();
        self.popup.show_menu(anchor, state);
        self.sync_popup_ui_flags();
    }

    fn cmd_toggle_bookmark(self: &Rc<Self>) {
        if self.shared.cfg.read_only {
            return;
        }
        let target = self
            .tabs
            .borrow()
            .active_tab()
            .and_then(|t| is_bookmarkable_tab(t).map(|(url, title)| (t.id, url, title)));
        let Some((tab_id, url, title)) = target else {
            return;
        };

        if self.shared.store.is_bookmarked(&url) {
            self.shared.store.remove_bookmark_by_url(&url);
            self.shared.prune_bookmark_favicon_if_unused(&url);
        } else {
            if let Some(img) = self.favicons.borrow().get(&tab_id).cloned() {
                self.shared.store_bookmark_favicon(&url, &img);
            }
            if self.shared.store.add_bookmark(&title, &url).is_some()
                && self.shared.settings.borrow().bookmark_bar.is_none()
            {
                // Bookmark bar is off by default until the first bookmark is added.
                self.shared.settings.borrow_mut().bookmark_bar = Some(true);
                self.save_settings_now();
                self.shared.broadcast_bookmark_bar_visible(true);
            }
        }

        self.shared.broadcast_bookmarks_changed();
    }

    fn cmd_toggle_bookmark_bar(self: &Rc<Self>) {
        let next = !self.bookmark_bar_visible.get();
        self.shared.settings.borrow_mut().bookmark_bar = Some(next);
        self.save_settings_now();
        self.shared.broadcast_bookmark_bar_visible(next);
    }

    fn set_bookmark_bar_visible(self: &Rc<Self>, visible: bool) {
        if self.bookmark_bar_visible.replace(visible) == visible {
            return;
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_bookmark_bar_visible(visible);
        }
        if visible {
            self.sync_bookmark_bar_items();
        } else {
            self.shared.prune_unused_bookmark_favicons();
        }
        if self.popup.mode() == Some(PopupMode::Menu) {
            self.popup.update_menu_state(self.current_menu_state());
        }
        self.relayout(true, None);
        // Re-apply after Slint finishes updating layout geometry (important for Twitch video rect).
        // Weak: a timer still pending at exit must not be what keeps the controller alive.
        let weak = Rc::downgrade(self);
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(this) = weak.upgrade() {
                this.relayout(true, None);
            }
        });
    }

    fn sync_bookmark_bar_items(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.bookmark_bar_attached.replace(true) {
            ui.set_bookmark_bar_items(ModelRc::from(Rc::clone(&self.bookmark_bar_model)));
        }
        let items = build_bookmark_items(&self.shared.store.bookmarks(), "", |url| {
            self.shared.resolve_bookmark_favicon(url)
        });
        self.bookmark_bar_model.set_vec(items);
    }

    fn cmd_open_history(self: &Rc<Self>) {
        self.hide_popup();
        let active_info = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.id, t.kind));
        match active_info {
            Some((id, TabKind::History)) => {
                self.refresh_history_page();
                self.bump_page_search_focus();
                let _ = id;
            }
            Some((id, TabKind::NewTab)) => {
                self.navigate_tab_to_history(id, true);
            }
            _ => {
                let prev_active = self.tabs.borrow().active_id();
                let new_id = self
                    .tabs
                    .borrow_mut()
                    .open_tab_for_page(OpenPosition::End, true);
                self.hide_tab_view(prev_active, false);
                self.navigate_tab_to_history(new_id, true);
            }
        }
    }

    fn cmd_open_bookmarks(self: &Rc<Self>) {
        self.hide_popup();
        let active_info = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.id, t.kind));
        match active_info {
            Some((id, TabKind::Bookmarks)) => {
                self.refresh_bookmarks_page();
                self.bump_page_search_focus();
                let _ = id;
            }
            Some((id, TabKind::NewTab)) => {
                self.navigate_tab_to_bookmarks(id, true);
            }
            _ => {
                let prev_active = self.tabs.borrow().active_id();
                let new_id = self
                    .tabs
                    .borrow_mut()
                    .open_tab_for_page(OpenPosition::End, true);
                self.hide_tab_view(prev_active, false);
                self.navigate_tab_to_bookmarks(new_id, true);
            }
        }
    }

    fn open_link(self: &Rc<Self>, url: String, force_web: bool, activate: bool) {
        self.hide_popup();
        let mut tabs = self.tabs.borrow_mut();
        let prev_active = tabs.active_id();
        let new_id = tabs.open_tab_for_page(OpenPosition::NextTo(prev_active), false);
        if let Some(tab) = tabs.get_mut(new_id) {
            tab.twitch_force_web = force_web;
        }
        drop(tabs);
        self.navigate_stored_url(new_id, TabKind::Web, url);
        self.twitch.defer_play_until_shown(new_id);
        if activate {
            self.cmd_activate_tab(new_id);
        }
        self.schedule_session_save();
    }

    fn refresh_history_page(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.history_model_attached.replace(true) {
            ui.set_history_rows(ModelRc::from(Rc::clone(&self.history_model)));
        }
        let query = self.history_query.borrow().clone();
        let q_opt = if query.trim().is_empty() {
            None
        } else {
            Some(query.as_str())
        };
        let entries = self.shared.store.history_entries(q_opt);
        let total_count = entries.len().min(i32::MAX as usize) as i32;
        let now = now_unix_secs();
        let offset = local_utc_offset_secs();
        let rows = build_history_rows(&entries, now, offset);
        self.history_model.set_vec(rows);
        ui.set_history_total_count(total_count);
    }

    fn cmd_history_search_changed(&self, query: String) {
        *self.history_query.borrow_mut() = query;
        self.refresh_history_page();
    }

    fn cmd_history_delete_url(&self, url: &str) {
        if self.shared.cfg.read_only {
            return;
        }
        self.shared.store.delete_url(url);
        self.shared.broadcast_history_changed();
    }

    fn cmd_history_clear(&self, range: HistoryClearRange) {
        if self.shared.cfg.read_only {
            return;
        }
        let now = now_unix_secs();
        let offset = local_utc_offset_secs();
        let since = clear_range_cutoff(range, now, offset);
        for win in self.shared.windows_snapshot() {
            if let Some(ui) = win.ui.upgrade() {
                ui.set_storage_error(SharedString::default());
            }
        }
        self.shared.store.clear_since(since);
        self.shared.broadcast_history_changed();
    }

    fn refresh_bookmarks_page(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.bookmarks_page_attached.replace(true) {
            ui.set_bookmarks_page_items(ModelRc::from(Rc::clone(&self.bookmarks_page_model)));
        }
        let query = self.bookmarks_query.borrow().clone();
        let items = build_bookmark_items(&self.shared.store.bookmarks(), &query, |url| {
            self.shared.resolve_bookmark_favicon(url)
        });
        self.bookmarks_page_model.set_vec(items);
    }

    fn cmd_bookmarks_search_changed(&self, query: String) {
        *self.bookmarks_query.borrow_mut() = query;
        self.refresh_bookmarks_page();
    }

    fn cmd_bookmark_rename(&self, id: i32, new_title: &str) {
        if self.shared.cfg.read_only || id <= 0 {
            return;
        }
        if self.shared.store.rename_bookmark(id as u64, new_title) {
            self.shared.broadcast_bookmarks_changed();
        }
    }

    fn cmd_bookmark_delete(self: &Rc<Self>, id: i32) {
        if self.shared.cfg.read_only || id <= 0 {
            return;
        }
        let removed_url = self
            .shared
            .store
            .bookmarks()
            .into_iter()
            .find(|b| b.id == id as u64)
            .map(|b| b.url);
        if self.shared.store.remove_bookmark(id as u64) {
            if let Some(url) = removed_url {
                self.shared.prune_bookmark_favicon_if_unused(&url);
            }
            self.shared.broadcast_bookmarks_changed();
        }
    }

    fn cmd_bookmark_move(&self, id: i32, delta: isize) {
        if self.shared.cfg.read_only || id <= 0 {
            return;
        }
        let list = self.shared.store.bookmarks();
        let Some(pos) = list.iter().position(|b| b.id == id as u64) else {
            return;
        };
        let target = (pos as isize + delta).clamp(0, list.len().saturating_sub(1) as isize) as usize;
        if target != pos && self.shared.store.move_bookmark(id as u64, target) {
            self.shared.broadcast_bookmarks_changed();
        }
    }

    fn bump_page_search_focus(&self) {
        let next = self.page_search_focus_seq.get().wrapping_add(1).max(1);
        self.page_search_focus_seq.set(next);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_page_search_focus_seq(next);
        }
    }

    fn active_web_tab(&self) -> Option<(i32, Rc<WebTab>)> {
        let active = self.tabs.borrow().active_tab().map(|t| (t.id, t.kind, t.unloaded))?;
        if active.1 != TabKind::Web || active.2 {
            return None;
        }
        let wv = self.web_tabs.borrow().get(&active.0).cloned()?;
        Some((active.0, wv))
    }

    fn cmd_find_in_page(&self) {
        self.hide_popup();
        self.clear_address_focus();
        let kind = self.tabs.borrow().active_tab().map(|t| t.kind);
        match kind {
            Some(TabKind::History | TabKind::Bookmarks | TabKind::Downloads) => {
                self.bump_page_search_focus();
            }
            Some(TabKind::Web) => {
                if let Some((_, wv)) = self.active_web_tab() {
                    if self.may_take_focus() {
                        wv.focus();
                    }
                    if let Err(err) = wv.open_find_bar() {
                        memory::log_ram_line(&format!("[find] {err}"));
                    }
                }
            }
            _ => {}
        }
    }

    fn cmd_zoom_in(&self) {
        let Some((tab_id, wv)) = self.active_web_tab() else {
            return;
        };
        let cur = wv.zoom_factor();
        let next = next_zoom_in(cur);
        let applied = wv.set_zoom_factor(next);
        self.update_tab_zoom(tab_id, applied);
    }

    fn cmd_zoom_out(&self) {
        let Some((tab_id, wv)) = self.active_web_tab() else {
            return;
        };
        let cur = wv.zoom_factor();
        let next = next_zoom_out(cur);
        let applied = wv.set_zoom_factor(next);
        self.update_tab_zoom(tab_id, applied);
    }

    fn cmd_zoom_reset(&self) {
        let Some((tab_id, wv)) = self.active_web_tab() else {
            return;
        };
        let target = self.shared.settings.borrow().default_zoom_factor();
        let applied = wv.set_zoom_factor(target);
        self.update_tab_zoom(tab_id, applied);
    }

    fn update_tab_zoom(&self, tab_id: i32, factor: f64) {
        let pct = (factor * 100.0).round() as i32;
        if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
            t.zoom_percent = pct;
        }
        if self.popup.mode() == Some(PopupMode::Menu) {
            self.popup.update_menu_state(self.current_menu_state());
        }
    }

    fn cmd_print(&self) {
        self.hide_popup();
        if let Some((_, wv)) = self.active_web_tab()
            && let Err(err) = wv.show_print_ui()
        {
            memory::log_ram_line(&format!("[print] {err}"));
        }
    }

    fn cmd_open_downloads(self: &Rc<Self>) {
        self.hide_popup();
        let active_info = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.id, t.kind));
        match active_info {
            Some((_, TabKind::Downloads)) => {
                self.refresh_downloads_page();
                self.bump_page_search_focus();
            }
            Some((id, TabKind::NewTab)) => {
                self.navigate_tab_to_downloads(id, true);
            }
            _ => {
                let prev_active = self.tabs.borrow().active_id();
                let new_id = self
                    .tabs
                    .borrow_mut()
                    .open_tab_for_page(OpenPosition::End, true);
                self.hide_tab_view(prev_active, false);
                self.navigate_tab_to_downloads(new_id, true);
            }
        }
    }

    fn cmd_open_settings(self: &Rc<Self>) {
        self.hide_popup();
        let active_info = self
            .tabs
            .borrow()
            .active_tab()
            .map(|t| (t.id, t.kind));
        match active_info {
            Some((_, TabKind::Settings)) => {
                self.refresh_settings_page();
            }
            Some((id, TabKind::NewTab)) => {
                self.navigate_tab_to_settings(id, true);
            }
            _ => {
                let prev_active = self.tabs.borrow().active_id();
                let new_id = self
                    .tabs
                    .borrow_mut()
                    .open_tab_for_page(OpenPosition::End, true);
                self.hide_tab_view(prev_active, false);
                self.navigate_tab_to_settings(new_id, true);
            }
        }
    }

    // --- Session save & restore ---

    fn schedule_session_save(&self) {
        self.shared.save_session();
    }

    fn load_restored_tab(self: &Rc<Self>, tab_id: i32, is_initial_active: bool) {
        let info = self
            .tabs
            .borrow()
            .get(tab_id)
            .map(|t| (t.kind, t.url.clone()));
        let Some((kind, url)) = info else {
            return;
        };
        if let Some(t) = self.tabs.borrow_mut().get_mut(tab_id) {
            t.unloaded = false;
        }
        match kind {
            TabKind::NewTab => {
                self.sync_ui(true);
                self.maybe_unload_history();
            }
            TabKind::History => {
                self.navigate_tab_to_history(tab_id, true);
            }
            TabKind::Bookmarks => {
                self.navigate_tab_to_bookmarks(tab_id, true);
            }
            TabKind::Settings => {
                self.navigate_tab_to_settings(tab_id, true);
            }
            TabKind::Downloads => {
                self.navigate_tab_to_downloads(tab_id, true);
            }
            TabKind::Extensions => {
                self.navigate_tab_to_extensions(tab_id, true);
            }
            TabKind::TwitchChannel | TabKind::TwitchHome => {
                if let RouteTarget::Native(route) = crate::router::resolve(&url) {
                    // Restored Twitch tabs start paused if they were not the active tab.
                    self.navigate_tab_to_twitch(tab_id, route, true, is_initial_active);
                } else if !url.is_empty() {
                    self.navigate_tab_to_web(tab_id, url, true, false);
                } else {
                    self.transition_tab_to_new_tab(tab_id);
                }
            }
            TabKind::Web => {
                if !url.is_empty() {
                    let force_web = crate::router::is_twitch_domain(&url);
                    self.navigate_tab_to_web(tab_id, url, true, force_web);
                } else {
                    self.transition_tab_to_new_tab(tab_id);
                }
            }
            TabKind::Error | TabKind::Video => {
                if !url.is_empty() && !is_dangerous_scheme(&url) {
                    self.navigate_stored_url(tab_id, kind, url);
                } else {
                    self.transition_tab_to_new_tab(tab_id);
                }
            }
        }
    }
}

type RestoredTabSpec = (TabKind, String, String, bool);

/// Converts a loaded [`Session`] into `(restored_entries, active_index)`.
/// When `allow_active_load` is `false` (crash-loop guard tripped), every non-NewTab tab stays
/// unloaded and a NewTab is made active so no tabs are lost and nothing dangerous loads.
fn plan_session_restore(
    session: Session,
    allow_active_load: bool,
) -> Option<(Vec<RestoredTabSpec>, usize)> {
    let mut restored_entries = Vec::with_capacity(session.tabs.len() + 1);
    let mut active_index = 0usize;
    for (orig_idx, tab) in session.tabs.into_iter().enumerate() {
        let trimmed = tab.url.trim();
        let entry = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("simple://newtab") {
            Some((TabKind::NewTab, String::new(), "Ny flik".to_string(), false))
        } else if trimmed.eq_ignore_ascii_case("simple://historik") {
            Some((
                TabKind::History,
                "simple://historik".to_string(),
                "Historik".to_string(),
                !allow_active_load,
            ))
        } else if trimmed.eq_ignore_ascii_case("simple://bokmarken") {
            Some((
                TabKind::Bookmarks,
                "simple://bokmarken".to_string(),
                "Bokmärken".to_string(),
                !allow_active_load,
            ))
        } else if trimmed.eq_ignore_ascii_case("simple://installningar") {
            Some((
                TabKind::Settings,
                "simple://installningar".to_string(),
                "Inställningar".to_string(),
                !allow_active_load,
            ))
        } else if trimmed.eq_ignore_ascii_case("simple://nedladdningar") {
            Some((
                TabKind::Downloads,
                "simple://nedladdningar".to_string(),
                "Nedladdningar".to_string(),
                !allow_active_load,
            ))
        } else if trimmed.eq_ignore_ascii_case("simple://tillagg")
            || trimmed.eq_ignore_ascii_case("simple://extensions")
        {
            Some((
                TabKind::Extensions,
                "simple://tillagg".to_string(),
                "Tillägg".to_string(),
                !allow_active_load,
            ))
        } else if is_simple_scheme(trimmed) || is_dangerous_scheme(trimmed) {
            // Never restore `simple:` error/video/unknown states.
            None
        } else if tab.native
            && let RouteTarget::Native(route) = crate::router::resolve(trimmed)
        {
            let kind = match route {
                TwitchRoute::Channel(_) => TabKind::TwitchChannel,
                TwitchRoute::Home
                | TwitchRoute::Search(_)
                | TwitchRoute::Following
                | TwitchRoute::Categories
                | TwitchRoute::AllChannels
                | TwitchRoute::Category(_) => TabKind::TwitchHome,
            };
            let title = if tab.title.trim().is_empty() {
                fallback_title_from_url(trimmed)
            } else {
                tab.title
            };
            Some((kind, trimmed.to_string(), title, true))
        } else {
            let title = if tab.title.trim().is_empty() {
                fallback_title_from_url(trimmed)
            } else {
                tab.title
            };
            Some((TabKind::Web, trimmed.to_string(), title, true))
        };

        if let Some(item) = entry {
            if orig_idx == session.active {
                active_index = restored_entries.len();
            }
            restored_entries.push(item);
        }
    }

    if restored_entries.is_empty() {
        return None;
    }

    if !allow_active_load {
        if restored_entries
            .last()
            .is_some_and(|(kind, _, _, _)| *kind == TabKind::NewTab)
        {
            active_index = restored_entries.len() - 1;
        } else {
            restored_entries.push((TabKind::NewTab, String::new(), "Ny flik".to_string(), false));
            active_index = restored_entries.len() - 1;
        }
    } else {
        active_index = active_index.min(restored_entries.len() - 1);
    }

    Some((restored_entries, active_index))
}

fn parse_menu_action_name(name: &str) -> Option<MenuAction> {
    match name {
        "new-tab" | "new_tab" | "newtab" => Some(MenuAction::NewTab),
        "new-window" | "new_window" | "newwindow" => Some(MenuAction::NewWindow),
        "history" | "historik" => Some(MenuAction::History),
        "bookmarks" | "bokmarken" => Some(MenuAction::Bookmarks),
        "toggle-bookmark-bar" | "toggle_bookmark_bar" | "bookmark-bar" => {
            Some(MenuAction::ToggleBookmarkBar)
        }
        "find" | "find-in-page" | "find_in_page" => Some(MenuAction::FindInPage),
        "zoom-out" | "zoom_out" => Some(MenuAction::ZoomOut),
        "zoom-reset" | "zoom_reset" => Some(MenuAction::ZoomReset),
        "zoom-in" | "zoom_in" => Some(MenuAction::ZoomIn),
        "print" | "skriv-ut" => Some(MenuAction::Print),
        "downloads" | "nedladdningar" => Some(MenuAction::Downloads),
        "extensions" | "tillagg" => Some(MenuAction::Extensions),
        "settings" | "installningar" => Some(MenuAction::Settings),
        "exit" | "avsluta" | "quit" => Some(MenuAction::Exit),
        _ => None,
    }
}

fn should_record_history_url(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return false;
    }
    if has_url_userinfo(trimmed) {
        return false;
    }
    sanitize_http_url(trimmed).is_some()
}

/// Canonical `scheme://host/path?query` (ignoring only `#fragment`, normalizing empty path to `/`).
fn url_without_fragment(url: &str) -> Option<String> {
    let mut base = url_origin_and_path(url)?;
    let trimmed = url.trim();
    let before_frag = trimmed.split('#').next().unwrap_or(trimmed);
    if let Some(q_idx) = before_frag.find('?') {
        base.push_str(&before_frag[q_idx..]);
    }
    Some(base)
}

fn pushstate_url_changed(prev_url: &str, next_url: &str) -> bool {
    match (url_without_fragment(prev_url), url_without_fragment(next_url)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn should_refresh_suggestions_after_load(
    loaded_ok: bool,
    exiting: bool,
    fullscreen: bool,
    history_loaded: bool,
    address_focused: bool,
    pending_query: Option<&str>,
    current_text: &str,
    selected_index: i32,
    popup_mode: Option<PopupMode>,
) -> bool {
    loaded_ok
        && !exiting
        && !fullscreen
        && history_loaded
        && address_focused
        && selected_index < 0
        && popup_mode != Some(PopupMode::Menu)
        && pending_query.is_some_and(|q| q == current_text && !q.trim().is_empty())
}

fn is_bookmarkable_tab(tab: &TabEntry) -> Option<(String, String)> {
    if tab.unloaded || twitch_login::is_login_tab(tab.id) {
        return None;
    }
    match tab.kind {
        TabKind::Web => {
            let url = tab.committed_url.as_deref()?;
            if !should_record_history_url(url) {
                return None;
            }
            Some((url.to_string(), tab.title.clone()))
        }
        TabKind::TwitchChannel | TabKind::TwitchHome => {
            if !should_record_history_url(&tab.url) {
                return None;
            }
            Some((tab.url.clone(), tab.title.clone()))
        }
        TabKind::NewTab
        | TabKind::Video
        | TabKind::Error
        | TabKind::History
        | TabKind::Bookmarks
        | TabKind::Settings
        | TabKind::Downloads
        | TabKind::Extensions => None,
    }
}

fn build_session_snapshot(tabs: &TabStore) -> Session {
    let active_id = tabs.active_id();
    let mut out_tabs = Vec::new();
    let mut active_idx = 0usize;

    for t in tabs.tabs() {
        if twitch_login::is_login_tab(t.id) {
            continue;
        }
        let maybe_tab = match t.kind {
            TabKind::Web => {
                let raw_url = if t.unloaded {
                    t.url.as_str()
                } else {
                    t.committed_url.as_deref().unwrap_or(t.url.as_str())
                };
                if should_record_history_url(raw_url) {
                    Some(SessionTab {
                        url: raw_url.to_string(),
                        title: t.title.clone(),
                        native: false,
                    })
                } else {
                    None
                }
            }
            TabKind::TwitchChannel | TabKind::TwitchHome => {
                if should_record_history_url(&t.url) {
                    Some(SessionTab {
                        url: t.url.clone(),
                        title: t.title.clone(),
                        native: true,
                    })
                } else {
                    None
                }
            }
            TabKind::History => Some(SessionTab {
                url: "simple://historik".to_string(),
                title: "Historik".to_string(),
                native: true,
            }),
            TabKind::Bookmarks => Some(SessionTab {
                url: "simple://bokmarken".to_string(),
                title: "Bokmärken".to_string(),
                native: true,
            }),
            TabKind::Settings => Some(SessionTab {
                url: "simple://installningar".to_string(),
                title: "Inställningar".to_string(),
                native: true,
            }),
            TabKind::Downloads => Some(SessionTab {
                url: "simple://nedladdningar".to_string(),
                title: "Nedladdningar".to_string(),
                native: true,
            }),
            TabKind::Extensions => Some(SessionTab {
                url: "simple://tillagg".to_string(),
                title: "Tillägg".to_string(),
                native: true,
            }),
            TabKind::NewTab => Some(SessionTab {
                url: String::new(),
                title: "Ny flik".to_string(),
                native: true,
            }),
            // Persist Error tabs that have an http(s) URL as normal web tabs (e.g. offline start
            // or crashed WebView2), while skipping non-http Error and Video tabs.
            TabKind::Error => {
                if should_record_history_url(&t.url) {
                    Some(SessionTab {
                        url: t.url.clone(),
                        title: t.title.clone(),
                        native: false,
                    })
                } else {
                    None
                }
            }
            TabKind::Video => None,
        };

        if let Some(st) = maybe_tab {
            if t.id == active_id {
                active_idx = out_tabs.len();
            }
            out_tabs.push(st);
        }
    }

    let only_empty_new_tab = out_tabs.len() <= 1
        && out_tabs
            .first()
            .is_none_or(|t| t.url.is_empty() || t.url.eq_ignore_ascii_case("simple://newtab"));
    if only_empty_new_tab {
        return Session::default();
    }

    Session {
        active: active_idx.min(out_tabs.len().saturating_sub(1)),
        tabs: out_tabs,
        ..Default::default()
    }
}

fn next_zoom_in(current: f64) -> f64 {
    for &lvl in ZOOM_LEVELS {
        if lvl > current + 0.005 {
            return lvl;
        }
    }
    *ZOOM_LEVELS.last().unwrap_or(&5.0)
}

fn next_zoom_out(current: f64) -> f64 {
    for &lvl in ZOOM_LEVELS.iter().rev() {
        if lvl < current - 0.005 {
            return lvl;
        }
    }
    *ZOOM_LEVELS.first().unwrap_or(&0.25)
}

fn evaluate_restore_guard(prev: RestoreGuardState, now_unix: i64) -> (bool, RestoreGuardState) {
    let crashes = if prev.restore_in_progress {
        prev.consecutive_crashes.saturating_add(1)
    } else {
        prev.consecutive_crashes
    };

    if crashes >= RESTORE_CRASH_LIMIT {
        (
            false,
            RestoreGuardState {
                restore_in_progress: false,
                restore_started_unix: 0,
                consecutive_crashes: 0,
            },
        )
    } else {
        (
            true,
            RestoreGuardState {
                restore_in_progress: true,
                restore_started_unix: now_unix,
                consecutive_crashes: crashes,
            },
        )
    }
}

fn mark_restore_stable(state: &mut RestoreGuardState) {
    state.restore_in_progress = false;
    state.restore_started_unix = 0;
    state.consecutive_crashes = 0;
}

fn restore_guard_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session_guard.json")
}

fn load_restore_guard(data_dir: &Path) -> RestoreGuardState {
    fs::read_to_string(restore_guard_path(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_restore_guard(data_dir: &Path, state: &RestoreGuardState) {
    if let Ok(json) = serde_json::to_string(state) {
        write_small_json_atomic(&restore_guard_path(data_dir), json.as_bytes());
    }
}

fn write_small_json_atomic(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        let _ = fs::rename(&tmp, path);
    }
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn local_utc_offset_secs() -> i64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemTimeAsFileTime(lpSystemTimeAsFileTime: *mut FILETIME);
        fn FileTimeToLocalFileTime(
            lpFileTime: *const FILETIME,
            lpLocalFileTime: *mut FILETIME,
        ) -> i32;
    }

    let mut utc = FILETIME::default();
    let mut local = FILETIME::default();
    unsafe {
        GetSystemTimeAsFileTime(&mut utc);
        if FileTimeToLocalFileTime(&utc, &mut local) == 0 {
            return 0;
        }
    }
    let utc_100ns = (u64::from(utc.dwHighDateTime) << 32) | u64::from(utc.dwLowDateTime);
    let local_100ns = (u64::from(local.dwHighDateTime) << 32) | u64::from(local.dwLowDateTime);
    (local_100ns as i128 - utc_100ns as i128) as i64 / 10_000_000
}

/// Converts days since 1970-01-01 to `(year, month 1..=12, day 1..=31)`.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn swedish_day_label(entry_day: i64, today_day: i64) -> String {
    const MONTHS_SV: [&str; 12] = [
        "januari",
        "februari",
        "mars",
        "april",
        "maj",
        "juni",
        "juli",
        "augusti",
        "september",
        "oktober",
        "november",
        "december",
    ];
    match today_day - entry_day {
        0 => "Idag".to_string(),
        1 => "Igår".to_string(),
        _ => {
            let (ty, _, _) = civil_from_days(today_day);
            let (ey, em, ed) = civil_from_days(entry_day);
            let month = MONTHS_SV
                .get(em.saturating_sub(1) as usize)
                .copied()
                .unwrap_or("");
            if ey == ty {
                format!("{ed} {month}")
            } else {
                format!("{ed} {month} {ey}")
            }
        }
    }
}

fn clear_range_cutoff(range: HistoryClearRange, now_unix: i64, offset_secs: i64) -> Option<i64> {
    match range {
        HistoryClearRange::LastHour => Some(now_unix.saturating_sub(3_600)),
        HistoryClearRange::Today => {
            let today_day = now_unix.saturating_add(offset_secs).div_euclid(86_400);
            Some(today_day * 86_400 - offset_secs)
        }
        HistoryClearRange::All => None,
    }
}

fn short_display_url(url: &str) -> String {
    let trimmed = url.trim();
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    if let Some(without_slash) = stripped.strip_suffix('/')
        && !without_slash.contains('/')
        && !without_slash.contains('?')
        && !without_slash.contains('#')
    {
        return without_slash.to_string();
    }
    stripped.to_string()
}

fn build_history_rows(
    entries: &[StoreHistoryEntry],
    now_unix: i64,
    offset_secs: i64,
) -> Vec<HistoryRow> {
    let today_day = now_unix.saturating_add(offset_secs).div_euclid(86_400);
    let mut rows = Vec::with_capacity(entries.len() + 8);
    let mut current_day: Option<i64> = None;

    for e in entries {
        let local_ts = e.last_visit.saturating_add(offset_secs);
        let entry_day = local_ts.div_euclid(86_400);
        if current_day != Some(entry_day) {
            current_day = Some(entry_day);
            rows.push(HistoryRow {
                is_header: true,
                day_label: swedish_day_label(entry_day, today_day).into(),
                time_text: SharedString::default(),
                title: SharedString::default(),
                url: SharedString::default(),
                display_url: SharedString::default(),
            });
        }
        let secs_in_day = local_ts.rem_euclid(86_400);
        let hour = (secs_in_day / 3600) % 24;
        let min = (secs_in_day % 3600) / 60;
        rows.push(HistoryRow {
            is_header: false,
            day_label: SharedString::default(),
            time_text: format!("{hour:02}:{min:02}").into(),
            title: e.title.as_str().into(),
            url: e.url.as_str().into(),
            display_url: short_display_url(&e.url).into(),
        });
    }
    rows
}

const MAX_BOOKMARK_FAVICON_DIM: u32 = 64;
const MAX_BOOKMARK_FAVICON_FILE_BYTES: u64 = 64 * 1024;

fn bookmark_favicon_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

fn favicon_cache_path(data_dir: &Path, host: &str) -> PathBuf {
    let digest = Sha256::digest(host.as_bytes());
    let mut name = String::with_capacity(36);
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(name, "{b:02x}");
    }
    name.push_str(".png");
    data_dir.join("favicons").join(name)
}

fn save_slint_image_as_png(path: &Path, img: &Image) -> Option<()> {
    let buf = img.to_rgba8()?;
    let (w, h) = (buf.width(), buf.height());
    if w == 0 || h == 0 || w > MAX_BOOKMARK_FAVICON_DIM || h > MAX_BOOKMARK_FAVICON_DIM {
        return None;
    }
    let parent = path.parent()?;
    fs::create_dir_all(parent).ok()?;
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(buf.as_bytes()).ok()?;
    }
    if encoded.len() as u64 > MAX_BOOKMARK_FAVICON_FILE_BYTES {
        return None;
    }
    let tmp = path.with_extension(format!("png.tmp.{}", std::process::id()));
    fs::write(&tmp, &encoded).ok()?;
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    Some(())
}

fn load_png_as_slint_image(path: &Path) -> Option<Image> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BOOKMARK_FAVICON_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_BOOKMARK_FAVICON_DIM
        || info.height > MAX_BOOKMARK_FAVICON_DIM
    {
        return None;
    }
    let out_len = reader.output_buffer_size()?;
    let mut buf = vec![0u8; out_len];
    let frame = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((frame.width * frame.height * 4) as usize);
            for &[r, g, b] in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((frame.width * frame.height * 4) as usize);
            for &[g, a] in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((frame.width * frame.height * 4) as usize);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    let expected = (frame.width * frame.height * 4) as usize;
    if rgba.len() != expected {
        return None;
    }
    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, frame.width, frame.height);
    Some(Image::from_rgba8(pixels))
}

fn build_bookmark_items(
    bookmarks: &[Bookmark],
    query: &str,
    mut resolve_favicon: impl FnMut(&str) -> (Image, bool),
) -> Vec<BookmarkItem> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|t| !t.is_empty())
        .collect();
    bookmarks
        .iter()
        .filter(|b| {
            if tokens.is_empty() {
                return true;
            }
            let t_low = b.title.to_lowercase();
            let u_low = b.url.to_lowercase();
            tokens
                .iter()
                .all(|tok| t_low.contains(tok.as_str()) || u_low.contains(tok.as_str()))
        })
        .map(|b| {
            let (favicon, has_favicon) = resolve_favicon(&b.url);
            BookmarkItem {
                id: b.id.min(i32::MAX as u64) as i32,
                title: b.title.as_str().into(),
                url: b.url.as_str().into(),
                display_url: short_display_url(&b.url).into(),
                favicon,
                has_favicon,
            }
        })
        .collect()
}

// ============================================================================
// Phase 4 BROWSER: Settings (`simple://installningar`) & Downloads (`simple://nedladdningar`)
// ============================================================================

impl AppController {
    fn save_settings_now(&self) {
        if self.shared.cfg.read_only {
            return;
        }
        let snapshot = self.shared.settings.borrow().clone();
        self.shared.settings_writer.save(&snapshot);
    }

    fn effective_download_dir(&self) -> PathBuf {
        self.shared.settings
            .borrow()
            .download_dir
            .as_deref()
            // WebView2 cannot write to a result path with forward slashes, and a relative path
            // would depend on where the program happened to be started.
            .map(|dir| PathBuf::from(dir.replace('/', "\\")))
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(default_downloads_dir)
    }

    pub fn has_active_downloads(&self) -> bool {
        !self.shared.active_downloads.borrow().is_empty() || !self.shared.pending_save_dialogs.borrow().is_empty()
    }

    pub fn should_block_close_for_downloads(&self) -> bool {
        should_block_window_close(
            self.shared.window_count(),
            self.has_active_downloads(),
            self.force_close_confirmed.get(),
        )
    }

    fn should_block_quit_for_downloads(&self) -> bool {
        should_block_window_close(1, self.has_active_downloads(), self.force_close_confirmed.get())
    }

    /// Returns `true` if the window may close now, or `false` if active downloads triggered the
    /// in-page confirmation bar instead (only when closing the last window).
    pub fn handle_window_close_request(self: &Rc<Self>) -> bool {
        if !self.should_block_close_for_downloads() {
            return true;
        }
        self.show_close_confirm_bar(true);
        false
    }

    fn show_close_confirm_bar(self: &Rc<Self>, visible: bool) {
        // Hidden without "Stäng ändå": a "Starta om och uppdatera" that led here is off.
        if !visible && !self.force_close_confirmed.get() {
            self.shared.restart_for_update.set(false);
            self.shared.updater.cancel_switch();
            self.shared.show_version_message("", false);
        }
        let count = self.shared.active_downloads.borrow().len() + self.shared.pending_save_dialogs.borrow().len();
        let changed = self.close_confirm_visible.replace(visible) != visible;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_close_confirm_count(count.min(i32::MAX as usize) as i32);
            ui.set_close_confirm_visible(visible);
        }
        // Not while closing: there is nothing left to lay out.
        if changed && !self.force_close_confirmed.get() {
            self.relayout(true, None);
            // Weak: a timer still pending at exit must not be what keeps the controller alive.
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(this) = weak.upgrade() {
                    this.relayout(true, None);
                }
            });
        }
    }

    fn cmd_confirm_close_with_downloads(self: &Rc<Self>) {
        self.force_close_confirmed.set(true);
        self.show_close_confirm_bar(false);
        self.shared.quit_all_windows();
    }

    fn cmd_cancel_close_with_downloads(self: &Rc<Self>) {
        self.show_close_confirm_bar(false);
    }

    fn has_active_download_for_tab(&self, tab_id: i32) -> bool {
        self.shared.active_downloads
            .borrow()
            .values()
            .any(|d| d.source_tab_id == tab_id)
            || self
                .shared.pending_save_dialogs
                .borrow()
                .values()
                .any(|p| p.tab_id == tab_id)
    }

    fn has_blob_download_for_tab(&self, tab_id: i32) -> bool {
        let active = self.shared.active_downloads.borrow();
        let store = self.shared.download_store.borrow();
        store.items_if_loaded().iter().any(|item| {
            item.url.starts_with("blob:")
                && active
                    .get(&item.id)
                    .is_some_and(|d| d.source_tab_id == tab_id)
        })
    }

    fn cleanup_parked_download_webviews(&self) {
        let finished: Vec<(i32, Rc<WebTab>)> = {
            let mut parked = self.shared.parked_download_webviews.borrow_mut();
            let (keep, finished): (Vec<_>, Vec<_>) = std::mem::take(&mut *parked)
                .into_iter()
                .partition(|(tab_id, _)| self.has_active_download_for_tab(*tab_id));
            *parked = keep;
            finished
        };
        // Dropped with no borrow held: closing a view pumps window messages.
        drop(finished);
        self.release_env_if_no_web_tabs();
    }

    fn cancel_all_active_downloads_for_shutdown(&self) {
        // Complete any pending save-dialog deferrals as canceled.
        let pending: Vec<PendingSaveDownload> = self
            .shared.pending_save_dialogs
            .borrow_mut()
            .drain()
            .map(|(_, v)| v)
            .collect();
        for p in pending {
            let _ = unsafe { p.args.SetCancel(true) };
            p.deferral.complete();
        }
        // Cancel and detach all active COM download operations so every COM pointer is released.
        let active: Vec<(u64, ActiveDownloadEntry)> = self
            .shared.active_downloads
            .borrow_mut()
            .drain()
            .collect();
        for (id, mut entry) in active {
            entry.op.cancel();
            entry.op.detach();
            self.shared.download_store.borrow_mut().set_state(
                id,
                DownloadState::Canceled,
                "Avbruten när webbläsaren stängdes".to_string(),
                None,
                None,
            );
        }
    }

    fn fail_all_active_downloads(&self, reason: &str) {
        let pending: Vec<PendingSaveDownload> = self
            .shared.pending_save_dialogs
            .borrow_mut()
            .drain()
            .map(|(_, v)| v)
            .collect();
        for p in pending {
            p.deferral.complete();
        }
        let active: Vec<(u64, ActiveDownloadEntry)> = self
            .shared.active_downloads
            .borrow_mut()
            .drain()
            .collect();
        for (id, mut entry) in active {
            entry.op.detach();
            self.shared.download_store.borrow_mut().set_state(
                id,
                DownloadState::Failed,
                reason.to_string(),
                None,
                None,
            );
        }
        self.sync_downloads_toolbar_indicator();
    }

    fn navigate_tab_to_settings(self: &Rc<Self>, tab_id: i32, push_history: bool) {
        self.hide_popup();
        let is_active = {
            let mut tabs = self.tabs.borrow_mut();
            let active = tabs.active_id() == tab_id;
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            if push_history
                && t.kind == TabKind::Web
                && let Some(prev_url) = t.committed_url.clone()
            {
                t.history.update_current_url(HistoryMode::Web, &prev_url);
            }
            t.kind = TabKind::Settings;
            t.twitch_force_web = false;
            t.url = "simple://installningar".to_string();
            t.committed_url = None;
            t.last_good_url = None;
            t.last_recorded_url = None;
            t.error_in_history = false;
            t.title = "Inställningar".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.suspended = false;
            t.unloaded = false;
            t.zoom_percent = 100;
            t.error_text.clear();
            t.has_favicon = true;
            if push_history {
                t.history
                    .push("simple://installningar".to_string(), HistoryMode::Native);
            }
            t.refresh_nav_flags();
            active
        };

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons
            .borrow_mut()
            .insert(tab_id, make_settings_tab_icon());
        self.video_urls.borrow_mut().remove(&tab_id);

        if is_active {
            self.clear_address_focus();
            self.refresh_settings_page();
            self.focus_host();
            self.sync_ui(true);
        } else {
            self.sync_ui(false);
        }
        self.maybe_unload_history();
        self.schedule_session_save();
    }

    fn cmd_open_extensions(self: &Rc<Self>) {
        self.hide_popup();
        let active_info = self.tabs.borrow().active_tab().map(|t| (t.id, t.kind));
        match active_info {
            Some((_, TabKind::Extensions)) => {
                self.refresh_extensions_page();
            }
            Some((id, TabKind::NewTab)) => {
                self.navigate_tab_to_extensions(id, true);
            }
            _ => {
                let prev_active = self.tabs.borrow().active_id();
                let new_id = self
                    .tabs
                    .borrow_mut()
                    .open_tab_for_page(OpenPosition::End, true);
                self.hide_tab_view(prev_active, false);
                self.navigate_tab_to_extensions(new_id, true);
            }
        }
    }

    fn navigate_tab_to_extensions(self: &Rc<Self>, tab_id: i32, push_history: bool) {
        self.hide_popup();
        let is_active = {
            let mut tabs = self.tabs.borrow_mut();
            let active = tabs.active_id() == tab_id;
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            if push_history
                && t.kind == TabKind::Web
                && let Some(prev_url) = t.committed_url.clone()
            {
                t.history.update_current_url(HistoryMode::Web, &prev_url);
            }
            t.kind = TabKind::Extensions;
            t.twitch_force_web = false;
            t.url = "simple://tillagg".to_string();
            t.committed_url = None;
            t.last_good_url = None;
            t.last_recorded_url = None;
            t.error_in_history = false;
            t.title = "Tillägg".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.suspended = false;
            t.unloaded = false;
            t.zoom_percent = 100;
            t.error_text.clear();
            t.has_favicon = true;
            if push_history {
                t.history
                    .push("simple://tillagg".to_string(), HistoryMode::Native);
            }
            t.refresh_nav_flags();
            active
        };

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons
            .borrow_mut()
            .insert(tab_id, make_extensions_tab_icon());
        self.video_urls.borrow_mut().remove(&tab_id);

        if is_active {
            self.clear_address_focus();
            self.refresh_extensions_page();
            if self.extensions_active_in_session() && !self.shared.extensions_synced_once.get() {
                self.shared.extensions_synced_once.set(true);
                self.sync_extensions_from_profile(true);
            }
            self.focus_host();
            self.sync_ui(true);
        } else {
            self.sync_ui(false);
        }
        self.maybe_unload_history();
        self.schedule_session_save();
    }

    fn extensions_active_in_session(&self) -> bool {
        let enabled = self.shared.settings.borrow().extensions_enabled;
        let env_ext = self.shared.web_env_extensions_enabled.get();
        match env_ext {
            Some(active) => active,
            None => enabled,
        }
    }

    fn extensions_restart_required(&self) -> bool {
        let enabled = self.shared.settings.borrow().extensions_enabled;
        self.shared
            .web_env_extensions_enabled
            .get()
            .is_some_and(|env_ext| env_ext != enabled)
    }

    fn refresh_extensions_page(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.extension_rows_attached.replace(true) {
            ui.set_extension_rows(self.extension_rows_model.clone().into());
        }
        let rows = self.shared.extension_store.borrow_mut().build_rows();
        self.extension_rows_model.set_vec(rows);
        ui.set_extensions_enabled(self.shared.settings.borrow().extensions_enabled);
        ui.set_extensions_active_in_session(self.extensions_active_in_session());
        ui.set_extensions_restart_required(self.extensions_restart_required());
        ui.set_extensions_status_message(SharedString::from(
            self.extensions_status.borrow().as_str(),
        ));
        self.sync_toolbar_extensions();
    }

    fn sync_toolbar_extensions(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.toolbar_extensions_attached.replace(true) {
            ui.set_toolbar_extensions(self.toolbar_extensions_model.clone().into());
        }
        if !self.extensions_active_in_session() {
            if self.toolbar_extensions_model.row_count() > 0 {
                self.toolbar_extensions_model.set_vec(Vec::new());
            }
            return;
        }
        let active_id = self.ext_popup.active_id();
        let items = self
            .shared
            .extension_store
            .borrow_mut()
            .build_toolbar_items(active_id.as_deref());
        self.toolbar_extensions_model.set_vec(items);
    }

    fn set_extensions_status(&self, msg: impl Into<String>) {
        let msg = msg.into();
        *self.extensions_status.borrow_mut() = msg.clone();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_extensions_status_message(SharedString::from(msg.as_str()));
        }
    }

    fn refresh_all_windows_extensions(&self) {
        for win in self.shared.windows_snapshot() {
            win.sync_toolbar_extensions();
            let on_page = win
                .tabs
                .borrow()
                .active_tab()
                .is_some_and(|t| t.kind == TabKind::Extensions);
            if on_page {
                win.refresh_extensions_page();
            }
        }
    }

    fn cmd_extensions_set_enabled(self: &Rc<Self>, enabled: bool) {
        {
            let mut s = self.shared.settings.borrow_mut();
            s.extensions_enabled = enabled;
            self.shared.settings_writer.save(&s);
        }
        if !enabled {
            self.ext_popup.close();
            let helper = self.shared.temp_extension_webview.borrow_mut().take();
            drop(helper);
            self.release_env_if_no_web_tabs();
        }
        if self.extensions_restart_required() {
            self.set_extensions_status(
                "Starta om SimpleBrowser för att ändringen ska gälla.",
            );
        } else if enabled {
            self.set_extensions_status("Tilläggsstöd är aktiverat.");
        } else {
            self.set_extensions_status("Tilläggsstöd är avstängt.");
        }
        self.refresh_all_windows_extensions();
    }

    fn cmd_extensions_pick_and_add(self: &Rc<Self>) {
        if !self.extensions_active_in_session() {
            self.set_extensions_status(
                "Aktivera tillägg och starta om SimpleBrowser först.",
            );
            return;
        }
        let owner = self.parent_hwnd.get();
        let initial = memory::app_data_dir();
        let _ = std::thread::Builder::new()
            .name("sb-ext-picker".into())
            .spawn(move || {
                let res = show_pick_folder_dialog_with_title_blocking(
                    owner,
                    &initial,
                    "Välj mapp med uppackat tillägg (manifest.json)",
                );
                post_app_event_from_bg(move || AppEvent::ExtensionDirPicked(res));
            });
    }

    fn handle_extension_dir_picked(self: &Rc<Self>, result: Result<Option<PathBuf>, String>) {
        match result {
            Ok(Some(folder)) => self.cmd_extension_add_path(folder),
            Ok(None) => {}
            Err(err) => self.set_extensions_status(err),
        }
    }

    fn existing_any_core_webview(&self) -> Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2> {
        if let Some(wv) = self.web_tabs.borrow().values().next() {
            return Some(wv.core_webview());
        }
        for win in self.shared.windows_snapshot() {
            if let Some(wv) = win.web_tabs.borrow().values().next() {
                return Some(wv.core_webview());
            }
        }
        self.shared
            .temp_extension_webview
            .borrow()
            .as_ref()
            .map(|wv| wv.core_webview())
    }

    fn ensure_extension_core_webview(
        self: &Rc<Self>,
    ) -> Result<(webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2, bool), String> {
        if !self.extensions_active_in_session() {
            return Err("Tilläggsstöd är inte aktivt i denna session. Starta om SimpleBrowser.".to_string());
        }
        if let Some(core) = self.existing_any_core_webview() {
            return Ok((core, false));
        }
        let hwnd = self
            .parent_hwnd
            .get()
            .ok_or_else(|| "Fönstret är inte redo.".to_string())?;
        let shared_env = self.shared.web_env.borrow().clone();
        let wv = WebTab::create(WebTabCreateParams {
            tab_id: -997,
            parent_hwnd: hwnd,
            shared_env,
            extensions_enabled: true,
            bounds: PhysicalBounds {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            visible: false,
            focused: false,
            muted: true,
            adblock: Rc::clone(&self.shared.adblock_runtime),
            adblock_env_disabled: true,
            is_fullscreen: Rc::clone(&self.is_fullscreen_flag),
            twitch_force_web: false,
            popup: false,
            on_event: Rc::new(|_| {}),
            on_blocked_activity: Rc::new(|| {}),
        })?;
        {
            let mut env_slot = self.shared.web_env.borrow_mut();
            if env_slot.is_none() {
                *env_slot = Some(wv.environment());
                self.shared.web_env_extensions_enabled.set(Some(true));
            }
        }
        let core = wv.core_webview();
        *self.shared.temp_extension_webview.borrow_mut() = Some(Rc::new(wv));
        Ok((core, true))
    }

    fn schedule_release_temp_extension_webview(self: &Rc<Self>, created_temp: bool) {
        if !created_temp {
            return;
        }
        let weak = Rc::downgrade(self);
        Timer::single_shot(Duration::from_millis(500), move || {
            if let Some(this) = weak.upgrade() {
                if this.ext_popup.active_id().is_some() {
                    return;
                }
                let prev = this.shared.temp_extension_webview.borrow_mut().take();
                drop(prev);
                this.release_env_if_no_web_tabs();
            }
        });
    }

    fn sync_extensions_from_profile(self: &Rc<Self>, silent: bool) {
        let (core, created_temp) = match self.ensure_extension_core_webview() {
            Ok(v) => v,
            Err(err) => {
                if !silent {
                    self.set_extensions_status(err);
                }
                return;
            }
        };
        let weak = Rc::downgrade(self);
        get_browser_extensions(
            &core,
            Box::new(move |res| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(live) => {
                        let count = live.len();
                        this.shared
                            .extension_store
                            .borrow_mut()
                            .reconcile_with_profile(&live);
                        if !silent {
                            this.set_extensions_status(format!("{count} tillägg synkroniserade."));
                        }
                        this.refresh_all_windows_extensions();
                    }
                    Err(err) => {
                        if !silent {
                            this.set_extensions_status(err);
                        }
                    }
                }
                this.schedule_release_temp_extension_webview(created_temp);
            }),
        );
    }

    fn cmd_extension_add_path(self: &Rc<Self>, folder: PathBuf) {
        let manifest = match parse_unpacked_manifest(&folder) {
            Ok(m) => m,
            Err(err) => {
                self.set_extensions_status(err);
                return;
            }
        };
        let (core, created_temp) = match self.ensure_extension_core_webview() {
            Ok(v) => v,
            Err(err) => {
                self.set_extensions_status(err);
                return;
            }
        };
        let weak = Rc::downgrade(self);
        let folder_cb = folder.clone();
        add_browser_extension(
            &core,
            &folder,
            Box::new(move |res| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(info) => {
                        let name = manifest.name.clone();
                        let mv = manifest.manifest_version;
                        this.shared
                            .extension_store
                            .borrow_mut()
                            .upsert_from_install(info, &folder_cb, &manifest);
                        this.set_extensions_status(format!("Lade till \"{name}\" (MV{mv})."));
                        this.refresh_all_windows_extensions();
                    }
                    Err(err) => {
                        this.set_extensions_status(err);
                    }
                }
                this.schedule_release_temp_extension_webview(created_temp);
            }),
        );
    }

    fn cmd_extension_set_enabled(self: &Rc<Self>, id: &str, enabled: bool) {
        if !enabled && self.ext_popup.active_id().as_deref() == Some(id) {
            self.ext_popup.close();
        }
        let (core, created_temp) = match self.ensure_extension_core_webview() {
            Ok(v) => v,
            Err(err) => {
                self.set_extensions_status(err);
                return;
            }
        };
        let id_owned = id.to_string();
        let weak = Rc::downgrade(self);
        set_browser_extension_enabled(
            &core,
            id,
            enabled,
            Box::new(move |res| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(()) => {
                        this.shared
                            .extension_store
                            .borrow_mut()
                            .set_enabled(&id_owned, enabled);
                        this.set_extensions_status(if enabled {
                            "Tillägget aktiverades."
                        } else {
                            "Tillägget stängdes av."
                        });
                        this.refresh_all_windows_extensions();
                    }
                    Err(err) => this.set_extensions_status(err),
                }
                this.schedule_release_temp_extension_webview(created_temp);
            }),
        );
    }

    fn cmd_extension_set_pinned(self: &Rc<Self>, id: &str, pinned: bool) {
        self.shared.extension_store.borrow_mut().set_pinned(id, pinned);
        self.refresh_all_windows_extensions();
    }

    fn cmd_extension_remove(self: &Rc<Self>, id: &str) {
        if self.ext_popup.active_id().as_deref() == Some(id) {
            self.ext_popup.close();
        }
        let (core, created_temp) = match self.ensure_extension_core_webview() {
            Ok(v) => v,
            Err(err) => {
                self.set_extensions_status(err);
                return;
            }
        };
        let id_owned = id.to_string();
        let weak = Rc::downgrade(self);
        remove_browser_extension(
            &core,
            id,
            Box::new(move |res| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match res {
                    Ok(()) => {
                        this.shared.extension_store.borrow_mut().remove(&id_owned);
                        this.set_extensions_status("Tillägget togs bort.");
                        this.refresh_all_windows_extensions();
                    }
                    Err(err) => this.set_extensions_status(err),
                }
                this.schedule_release_temp_extension_webview(created_temp);
            }),
        );
    }

    fn cmd_extension_open_options(self: &Rc<Self>, id: &str) {
        let url = self
            .shared
            .extension_store
            .borrow()
            .find(id)
            .and_then(|r| r.options_url());
        if let Some(url) = url {
            self.open_extension_page_in_new_tab(url);
        }
    }

    fn open_extension_page_in_new_tab(self: &Rc<Self>, url: String) {
        let prev_active = self.tabs.borrow().active_id();
        let new_id = self
            .tabs
            .borrow_mut()
            .open_tab_for_page(OpenPosition::End, true);
        self.hide_tab_view(prev_active, false);
        self.navigate_tab_to_web(new_id, url, true, false);
    }

    fn cmd_extension_open_popup_default(self: &Rc<Self>, id: &str) {
        let anchor = self
            .ui
            .upgrade()
            .map(|u| (u.get_menu_button_x(), u.get_menu_button_y() + u.get_menu_button_height()))
            .unwrap_or((100.0, 84.0));
        self.cmd_extension_toolbar_clicked(id, anchor);
    }

    fn cmd_extension_toolbar_clicked(self: &Rc<Self>, id: &str, anchor_logical: (f32, f32)) {
        self.popup.hide();
        let rec = self
            .shared
            .extension_store
            .borrow()
            .find(id)
            .cloned();
        let Some(rec) = rec else {
            self.cmd_open_extensions();
            return;
        };
        if !rec.enabled {
            self.cmd_open_extensions();
            return;
        }
        let Some(popup_url) = rec.popup_url() else {
            if let Some(options_url) = rec.options_url() {
                self.open_extension_page_in_new_tab(options_url);
            } else {
                self.cmd_open_extensions();
            }
            return;
        };
        let Some(owner_hwnd) = self.parent_hwnd.get() else {
            return;
        };
        if let Err(err) = self.ensure_extension_core_webview() {
            self.set_extensions_status(err);
            return;
        }
        let Some(env) = self.shared.web_env.borrow().clone() else {
            self.set_extensions_status("WebView2-miljön är inte redo ännu.");
            return;
        };
        if let Err(err) = self.ext_popup.open_or_toggle(
            owner_hwnd,
            env,
            rec.id,
            popup_url,
            anchor_logical,
        ) {
            self.set_extensions_status(err);
        }
    }

    fn format_extensions_dump_json(&self) -> String {
        let store = self.shared.extension_store.borrow();
        let items: Vec<serde_json::Value> = store
            .records()
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "name": r.name,
                    "version": r.version,
                    "manifest_version": r.manifest_version,
                    "enabled": r.enabled,
                    "pinned": r.pinned,
                    "has_popup": r.popup_url().is_some(),
                    "has_options": r.options_url().is_some(),
                    "path": r.path,
                })
            })
            .collect();
        serde_json::json!({
            "enabled": self.shared.settings.borrow().extensions_enabled,
            "active_in_env": self.shared.web_env_extensions_enabled.get(),
            "restart_required": self.extensions_restart_required(),
            "popup_open_id": self.ext_popup.active_id(),
            "status": self.extensions_status.borrow().as_str(),
            "items": items,
        })
        .to_string()
    }

    fn navigate_tab_to_downloads(self: &Rc<Self>, tab_id: i32, push_history: bool) {
        self.hide_popup();
        let is_active = {
            let mut tabs = self.tabs.borrow_mut();
            let active = tabs.active_id() == tab_id;
            let Some(t) = tabs.get_mut(tab_id) else {
                return;
            };
            if push_history
                && t.kind == TabKind::Web
                && let Some(prev_url) = t.committed_url.clone()
            {
                t.history.update_current_url(HistoryMode::Web, &prev_url);
            }
            t.kind = TabKind::Downloads;
            t.twitch_force_web = false;
            t.url = "simple://nedladdningar".to_string();
            t.committed_url = None;
            t.last_good_url = None;
            t.last_recorded_url = None;
            t.error_in_history = false;
            t.title = "Nedladdningar".to_string();
            t.loading = false;
            t.audible = false;
            t.web_can_go_back = false;
            t.web_can_go_forward = false;
            t.suspended = false;
            t.unloaded = false;
            t.zoom_percent = 100;
            t.error_text.clear();
            t.has_favicon = true;
            if push_history {
                t.history
                    .push("simple://nedladdningar".to_string(), HistoryMode::Native);
            }
            t.refresh_nav_flags();
            active
        };

        self.spa_visits.borrow_mut().cancel(tab_id);
        self.arm_spa_visit_timer();
        self.flush_and_remove_tab_title(tab_id);
        self.destroy_web_tab(tab_id);
        self.destroy_video_tab(tab_id);
        self.twitch.close_tab(tab_id);
        self.favicons
            .borrow_mut()
            .insert(tab_id, make_downloads_tab_icon());
        self.video_urls.borrow_mut().remove(&tab_id);

        if is_active {
            self.clear_address_focus();
            self.refresh_downloads_page();
            self.focus_host();
            self.sync_ui(true);
        } else {
            self.sync_ui(false);
        }
        self.maybe_unload_history();
        self.schedule_session_save();
    }

    // --- Downloads handling ---

    #[allow(clippy::too_many_arguments)]
    fn handle_download_starting(
        self: &Rc<Self>,
        tab_id: i32,
        operation: ICoreWebView2DownloadOperation,
        args: ICoreWebView2DownloadStartingEventArgs,
        deferral: DeferralGuard,
        uri: String,
        content_disposition: String,
        mime_type: String,
        default_result_path: String,
        total_bytes: Option<u64>,
    ) {
        if self.shared.exiting.get() {
            let _ = unsafe { args.SetCancel(true) };
            deferral.complete();
            return;
        }

        // Reconcile any active downloads whose WebView2 state already transitioned before this event.
        if !self.shared.active_downloads.borrow().is_empty() {
            self.reconcile_active_downloads();
        }

        // WebView2 retries a broken transfer by itself and raises DownloadStarting again, with a
        // new operation object each time. The abandoned operation still says "in progress" but
        // carries the interrupt reason, which a healthy download never does. Reuse its row, or
        // every retry becomes another "file (1)", "file (2)", ...
        let op_raw = operation.as_raw() as usize;
        let retry_match_id = {
            let active = self.shared.active_downloads.borrow();
            let store = self.shared.download_store.borrow();
            active
                .iter()
                .find(|(id, entry)| {
                    if entry.op.raw_ptr() == op_raw {
                        return true;
                    }
                    if entry.source_tab_id != tab_id
                        || !store.items_if_loaded().iter().any(|item| {
                            item.id == **id
                                && item.url == stored_url(&uri)
                                && item.state == DownloadState::InProgress
                        })
                    {
                        return false;
                    }
                    let (state, reason, ..) = entry.op.query_state();
                    state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS
                        && reason != COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE
                })
                .map(|(&id, _)| id)
        };

        if let Some(existing_id) = retry_match_id {
            let existing_path = self
                .shared.download_store
                .borrow_mut()
                .get(existing_id)
                .map(|i| i.file_path.clone());
            if let Some(path_str) = existing_path {
                let path_h = HSTRING::from(path_str.as_str());
                let _ = unsafe { args.SetResultFilePath(&path_h) };
                if let Some(mut old) = self.shared.active_downloads.borrow_mut().remove(&existing_id) {
                    old.op.detach();
                }
                let on_progress = {
                    let shared_weak = Rc::downgrade(&self.shared);
                    move |received: u64, total: Option<u64>| {
                        if let Some(shared) = shared_weak.upgrade() {
                            shared.enqueue(AppEvent::DownloadProgress {
                                download_id: existing_id,
                                received,
                                total,
                            });
                        }
                    }
                };
                let on_state = {
                    let shared_weak = Rc::downgrade(&self.shared);
                    move |state: COREWEBVIEW2_DOWNLOAD_STATE,
                          reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
                          can_resume: bool,
                          received: u64,
                          total: Option<u64>| {
                        if let Some(shared) = shared_weak.upgrade() {
                            shared.enqueue(AppEvent::DownloadStateChanged {
                                download_id: existing_id,
                                state,
                                reason,
                                can_resume,
                                received,
                                total,
                            });
                        }
                    }
                };
                if let Ok(new_op) = ActiveDownloadOp::attach(operation, on_progress, on_state) {
                    self.shared.active_downloads.borrow_mut().insert(
                        existing_id,
                        ActiveDownloadEntry {
                            op: new_op,
                            source_tab_id: tab_id,
                            file_path_lower: path_str.to_lowercase(),
                            last_sample_time: Instant::now(),
                            last_sample_bytes: 0,
                            speed_bps: 0.0,
                            eta_secs: None,
                            can_resume: false,
                            stalled: Cell::new(None),
                        },
                    );
                }
                deferral.complete();
                self.shared.broadcast_downloads_changed(true);
                return;
            }
        }

        let suggested_name =
            choose_download_filename(&content_disposition, &default_result_path, &uri);
        let ask_where = self.shared.settings.borrow().ask_where_to_save;
        let initial_dir = self.effective_download_dir();

        if ask_where {
            let pending_id = self.shared.next_pending_save_id.get();
            self.shared.next_pending_save_id.set(pending_id.wrapping_add(1).max(1));
            self.shared.pending_save_dialogs.borrow_mut().insert(
                pending_id,
                PendingSaveDownload {
                    tab_id,
                    operation,
                    args,
                    deferral,
                    uri,
                    mime_type,
                    total_bytes,
                    suggested_name: suggested_name.clone(),
                },
            );
            let owner = self.parent_hwnd.get();
            let dir_clone = initial_dir.clone();
            let name_clone = suggested_name.clone();
            let spawned = std::thread::Builder::new()
                .name("sb-save-dialog".to_string())
                .spawn(move || {
                    let chosen_path = show_save_file_dialog_blocking(owner, &dir_clone, &name_clone);
                    post_app_event_from_bg(move || AppEvent::DownloadSaveDialogDone {
                        pending_id,
                        chosen_path,
                    });
                });
            if spawned.is_err() {
                // Fallback if thread creation failed: save directly to configured download dir.
                if let Some(p) = self.shared.pending_save_dialogs.borrow_mut().remove(&pending_id) {
                    self.finalize_download_start(
                        p.tab_id,
                        p.operation,
                        p.args,
                        p.deferral,
                        p.uri,
                        p.mime_type,
                        p.total_bytes,
                        initial_dir,
                        p.suggested_name,
                        None,
                    );
                }
            }
            return;
        }

        self.finalize_download_start(
            tab_id,
            operation,
            args,
            deferral,
            uri,
            mime_type,
            total_bytes,
            initial_dir,
            suggested_name,
            None,
        );
    }

    fn handle_download_save_dialog_done(
        self: &Rc<Self>,
        pending_id: u64,
        chosen_path: Result<Option<PathBuf>, String>,
    ) {
        let Some(p) = self.shared.pending_save_dialogs.borrow_mut().remove(&pending_id) else {
            return;
        };
        if self.shared.exiting.get() {
            let _ = unsafe { p.args.SetCancel(true) };
            p.deferral.complete();
            return;
        }
        match chosen_path {
            Ok(Some(path)) => {
                let dir = path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.effective_download_dir());
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.suggested_name.clone());
                self.finalize_download_start(
                    p.tab_id,
                    p.operation,
                    p.args,
                    p.deferral,
                    p.uri,
                    p.mime_type,
                    p.total_bytes,
                    dir,
                    name,
                    Some(path),
                );
            }
            Ok(None) | Err(_) => {
                let _ = unsafe { p.args.SetCancel(true) };
                p.deferral.complete();
                self.cleanup_parked_download_webviews();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_download_start(
        self: &Rc<Self>,
        tab_id: i32,
        operation: ICoreWebView2DownloadOperation,
        args: ICoreWebView2DownloadStartingEventArgs,
        deferral: DeferralGuard,
        uri: String,
        mime_type: String,
        total_bytes: Option<u64>,
        dest_dir: PathBuf,
        suggested_name: String,
        explicit_path: Option<PathBuf>,
    ) {
        let dest_path = if let Some(explicit) = explicit_path {
            if let Some(parent) = explicit.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = fs::create_dir_all(parent);
            }
            explicit
        } else {
            let _ = fs::create_dir_all(&dest_dir);
            let reserved: HashSet<String> = self
                .shared.active_downloads
                .borrow()
                .values()
                .map(|e| e.file_path_lower.clone())
                .collect();
            resolve_collision_free_path(&dest_dir, &suggested_name, &reserved)
        };

        let final_name = dest_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| suggested_name.clone());
        let final_path_str = dest_path.to_string_lossy().into_owned();

        let path_h = HSTRING::from(dest_path.as_os_str());
        if unsafe { args.SetResultFilePath(&path_h) }.is_err() {
            let _ = unsafe { args.SetCancel(true) };
            deferral.complete();
            self.cleanup_parked_download_webviews();
            return;
        }

        let download_id = self.shared.download_store.borrow_mut().add_download(
            uri,
            final_name,
            final_path_str.clone(),
            mime_type,
            total_bytes,
        );

        let on_progress = {
            let shared_weak = Rc::downgrade(&self.shared);
            move |received: u64, total: Option<u64>| {
                if let Some(shared) = shared_weak.upgrade() {
                    shared.enqueue(AppEvent::DownloadProgress {
                        download_id,
                        received,
                        total,
                    });
                }
            }
        };
        let on_state = {
            let shared_weak = Rc::downgrade(&self.shared);
            move |state: COREWEBVIEW2_DOWNLOAD_STATE,
                  reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
                  can_resume: bool,
                  received: u64,
                  total: Option<u64>| {
                if let Some(shared) = shared_weak.upgrade() {
                    shared.enqueue(AppEvent::DownloadStateChanged {
                        download_id,
                        state,
                        reason,
                        can_resume,
                        received,
                        total,
                    });
                }
            }
        };

        match ActiveDownloadOp::attach(operation, on_progress, on_state) {
            Ok(op) => {
                self.shared.active_downloads.borrow_mut().insert(
                    download_id,
                    ActiveDownloadEntry {
                        op,
                        source_tab_id: tab_id,
                        file_path_lower: final_path_str.to_lowercase(),
                        last_sample_time: Instant::now(),
                        last_sample_bytes: 0,
                        speed_bps: 0.0,
                        eta_secs: None,
                        can_resume: false,
                        stalled: Cell::new(None),
                    },
                );
                deferral.complete();
                self.shared.broadcast_downloads_changed(true);
            }
            Err(err) => {
                let _ = unsafe { args.SetCancel(true) };
                deferral.complete();
                self.shared.download_store.borrow_mut().set_state(
                    download_id,
                    DownloadState::Failed,
                    err,
                    None,
                    None,
                );
                self.cleanup_parked_download_webviews();
                self.shared.broadcast_downloads_changed(true);
            }
        }
    }

    fn handle_download_progress(
        self: &Rc<Self>,
        download_id: u64,
        received: u64,
        total: Option<u64>,
    ) {
        self.shared.download_store
            .borrow_mut()
            .update_progress(download_id, received, total);

        let now = Instant::now();
        if let Some(entry) = self.shared.active_downloads.borrow_mut().get_mut(&download_id) {
            let dt = now.duration_since(entry.last_sample_time).as_secs_f64();
            if dt >= 0.15 {
                let delta = received.saturating_sub(entry.last_sample_bytes) as f64;
                let inst_bps = delta / dt;
                entry.speed_bps = if entry.speed_bps <= 0.0 {
                    inst_bps
                } else {
                    entry.speed_bps * 0.65 + inst_bps * 0.35
                };
                entry.last_sample_time = now;
                entry.last_sample_bytes = received;
            }
            entry.eta_secs = total.and_then(|tot| {
                if tot > received && entry.speed_bps > 1.0 {
                    Some(((tot - received) as f64 / entry.speed_bps).ceil() as u64)
                } else {
                    None
                }
            });
        }

        self.shared.broadcast_downloads_changed(false);
    }

    fn handle_download_state_changed(
        self: &Rc<Self>,
        download_id: u64,
        state: COREWEBVIEW2_DOWNLOAD_STATE,
        reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
        can_resume: bool,
        received: u64,
        total: Option<u64>,
    ) {
        if !self.shared.active_downloads.borrow().contains_key(&download_id) {
            return;
        }
        let mut finished = false;
        let (new_state, error_text) = match state {
            COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS => {
                if let Some(entry) = self.shared.active_downloads.borrow_mut().get_mut(&download_id) {
                    entry.can_resume = false;
                    entry.last_sample_time = Instant::now();
                    entry.last_sample_bytes = received;
                }
                (DownloadState::InProgress, String::new())
            }
            COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => {
                finished = true;
                (DownloadState::Completed, String::new())
            }
            COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => {
                if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED && can_resume {
                    if let Some(entry) = self.shared.active_downloads.borrow_mut().get_mut(&download_id) {
                        entry.can_resume = true;
                        entry.speed_bps = 0.0;
                        entry.eta_secs = None;
                    }
                    (DownloadState::Paused, "Pausad".to_string())
                } else if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                    finished = true;
                    (DownloadState::Canceled, "Avbruten".to_string())
                } else {
                    finished = true;
                    (DownloadState::Failed, interrupt_reason_sv(reason))
                }
            }
            _ => {
                finished = true;
                (DownloadState::Failed, interrupt_reason_sv(reason))
            }
        };

        self.shared.download_store.borrow_mut().set_state(
            download_id,
            new_state,
            error_text,
            Some(received),
            total,
        );

        if finished {
            // Explicitly remove and drop COM download operation (detaches all event handlers).
            let removed = self.shared.active_downloads.borrow_mut().remove(&download_id);
            if let Some(mut entry) = removed
                && new_state != DownloadState::Completed
            {
                // An interrupted download keeps its partial file until it is cancelled.
                entry.op.detach();
                entry.op.cancel();
            }
            self.cleanup_parked_download_webviews();
            if !self.has_active_downloads() {
                for win in self.shared.windows_snapshot() {
                    if win.close_confirm_visible.get() {
                        win.show_close_confirm_bar(false);
                    }
                }
            }
        }

        self.shared.broadcast_downloads_changed(true);
    }

    /// Safety net called only while `active_downloads` is non-empty: polls COM `State()` on
    /// active downloads so any operation that finished or was interrupted silently (e.g. during
    /// WebView2 internal retries) still releases its COM pointers and updates the UI.
    fn reconcile_active_downloads(self: &Rc<Self>) {
        let snapshots: Vec<(
            u64,
            COREWEBVIEW2_DOWNLOAD_STATE,
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
            bool,
            u64,
            Option<u64>,
        )> = {
            let active = self.shared.active_downloads.borrow();
            let store = self.shared.download_store.borrow();
            active
                .iter()
                .filter_map(|(&id, entry)| {
                    let (st, reason, can_res, rec, tot) = entry.op.query_state();
                    let stored_state = store
                        .items_if_loaded()
                        .iter()
                        .find(|i| i.id == id)
                        .map(|i| i.state);
                    // When WebView2 gives up retrying it leaves the operation "in progress" with
                    // the error, and raises no further event.
                    if st == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS
                        && reason != COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE
                    {
                        match entry.stalled.get() {
                            Some((since, bytes)) if bytes == rec => {
                                if since.elapsed() >= STALLED_DOWNLOAD_TIMEOUT {
                                    let gave_up = COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED;
                                    return Some((id, gave_up, reason, false, rec, tot));
                                }
                            }
                            _ => entry.stalled.set(Some((Instant::now(), rec))),
                        }
                    } else {
                        entry.stalled.set(None);
                    }
                    let needs_sync = match st {
                        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => true,
                        COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => {
                            if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED
                                && can_res
                            {
                                stored_state != Some(DownloadState::Paused)
                            } else {
                                true
                            }
                        }
                        _ => false,
                    };
                    needs_sync.then_some((id, st, reason, can_res, rec, tot))
                })
                .collect()
        };

        for (id, st, reason, can_res, rec, tot) in snapshots {
            self.handle_download_state_changed(id, st, reason, can_res, rec, tot);
        }
    }

    /// Throttles download progress UI refreshes to at most ~4/s, with zero timers when idle.
    fn schedule_downloads_ui_refresh(self: &Rc<Self>, immediate: bool) {
        if self.shared.exiting.get() {
            return;
        }
        let now = Instant::now();
        let can_push_now = immediate
            || self
                .downloads_ui_last_push
                .get()
                .is_none_or(|prev| now.duration_since(prev) >= DOWNLOAD_UI_THROTTLE);

        if can_push_now {
            self.downloads_ui_timer.borrow().stop();
            self.downloads_ui_timer_armed.set(false);
            self.downloads_ui_last_push.set(Some(now));
            self.push_downloads_ui();
            return;
        }

        if !self.downloads_ui_timer_armed.replace(true) {
            let elapsed = self
                .downloads_ui_last_push
                .get()
                .map(|p| now.duration_since(p))
                .unwrap_or(Duration::ZERO);
            let wait = DOWNLOAD_UI_THROTTLE.saturating_sub(elapsed);
            let weak = Rc::downgrade(self);
            self.downloads_ui_timer
                .borrow()
                .start(TimerMode::SingleShot, wait, move || {
                    if let Some(this) = weak.upgrade() {
                        this.downloads_ui_timer_armed.set(false);
                        if !this.shared.exiting.get() {
                            this.downloads_ui_last_push.set(Some(Instant::now()));
                            this.push_downloads_ui();
                        }
                    }
                });
        }
    }

    fn push_downloads_ui(&self) {
        self.sync_downloads_toolbar_indicator();
        let on_downloads_page = self
            .tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind == TabKind::Downloads);
        if on_downloads_page {
            self.refresh_downloads_page();
        }
    }

    fn sync_downloads_toolbar_indicator(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let active_ids: Vec<u64> = self.shared.active_downloads.borrow().keys().copied().collect();
        if active_ids.is_empty() {
            ui.set_downloads_active(false);
            ui.set_downloads_progress(0.0);
            return;
        }
        let mut known_total = 0u64;
        let mut known_received = 0u64;
        let mut has_known = false;
        let store = self.shared.download_store.borrow();
        for id in &active_ids {
            if let Some(item) = store.items_if_loaded().iter().find(|i| i.id == *id)
                && let Some(tot) = item.total_bytes
                && tot > 0
            {
                known_total = known_total.saturating_add(tot);
                known_received = known_received.saturating_add(item.received_bytes.min(tot));
                has_known = true;
            }
        }
        ui.set_downloads_active(true);
        let progress = if has_known && known_total > 0 {
            (known_received as f32 / known_total as f32).clamp(0.0, 1.0)
        } else {
            -1.0
        };
        ui.set_downloads_progress(progress);
        if self.close_confirm_visible.get() {
            ui.set_close_confirm_count(
                (active_ids.len() + self.shared.pending_save_dialogs.borrow().len()) as i32,
            );
        }
    }

    fn refresh_downloads_page(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.downloads_model_attached.replace(true) {
            ui.set_download_rows(ModelRc::from(Rc::clone(&self.downloads_model)));
        }

        let query = self.downloads_query.borrow().clone();
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(str::to_lowercase)
            .filter(|t| !t.is_empty())
            .collect();

        let (rows, total_count, active_count) = {
            let mut store = self.shared.download_store.borrow_mut();
            let active_map = self.shared.active_downloads.borrow();
            let all_items = store.items();
            let total = all_items.len();
            let active = all_items.iter().filter(|i| i.state.is_active()).count();
            let rows: Vec<DownloadRow> = all_items
                .iter()
                .filter(|item| {
                    if tokens.is_empty() {
                        return true;
                    }
                    let n_low = item.file_name.to_lowercase();
                    let h_low = item.host.to_lowercase();
                    tokens
                        .iter()
                        .all(|t| n_low.contains(t.as_str()) || h_low.contains(t.as_str()))
                })
                .map(|item| {
                    let active_info = active_map.get(&item.id);
                    let (progress, indeterminate) = match item.total_bytes {
                        Some(tot) if tot > 0 => {
                            ((item.received_bytes as f32 / tot as f32).clamp(0.0, 1.0), false)
                        }
                        _ => (0.0, item.state.is_active()),
                    };
                    let size_text = match item.total_bytes {
                        Some(tot) if item.state.is_active() => format!(
                            "{} / {}",
                            format_bytes_sv(item.received_bytes),
                            format_bytes_sv(tot)
                        ),
                        Some(tot) => format_bytes_sv(tot),
                        None if item.received_bytes > 0 => format_bytes_sv(item.received_bytes),
                        None => String::new(),
                    };
                    let speed_text = active_info
                        .filter(|_| item.state == DownloadState::InProgress)
                        .map(|a| format_speed_sv(a.speed_bps))
                        .unwrap_or_default();
                    let mut eta_text = active_info
                        .filter(|_| item.state == DownloadState::InProgress)
                        .and_then(|a| a.eta_secs)
                        .map(format_eta_sv)
                        .unwrap_or_default();
                    // A program that is not moving is normally waiting for SmartScreen's question.
                    if eta_text.is_empty()
                        && item.state == DownloadState::InProgress
                        && item.is_dangerous()
                    {
                        eta_text = "Väntar på kontroll: svara i varningen på sidan, eller avbryt och ladda ner igen"
                            .to_string();
                    }
                    let file_exists = item.state == DownloadState::Completed && item.file_exists();
                    let status_text = match item.state {
                        DownloadState::InProgress => "Laddar ner".to_string(),
                        DownloadState::Paused => "Pausad".to_string(),
                        DownloadState::Completed => {
                            if file_exists {
                                "Slutförd".to_string()
                            } else {
                                "Borttagen eller flyttad".to_string()
                            }
                        }
                        DownloadState::Canceled => "Avbruten".to_string(),
                        DownloadState::Failed => {
                            if item.error_text.is_empty() {
                                "Misslyckades".to_string()
                            } else {
                                item.error_text.clone()
                            }
                        }
                    };
                    let row_state = match item.state {
                        DownloadState::InProgress => DownloadRowState::InProgress,
                        DownloadState::Paused => DownloadRowState::Paused,
                        DownloadState::Completed => DownloadRowState::Completed,
                        DownloadState::Canceled => DownloadRowState::Canceled,
                        DownloadState::Failed => DownloadRowState::Failed,
                    };
                    DownloadRow {
                        id: item.id.min(i32::MAX as u64) as i32,
                        file_name: item.file_name.as_str().into(),
                        host: item.host.as_str().into(),
                        status_text: status_text.into(),
                        size_text: size_text.into(),
                        speed_text: speed_text.into(),
                        eta_text: eta_text.into(),
                        progress,
                        indeterminate,
                        state: row_state,
                        is_dangerous: item.is_dangerous(),
                        file_exists,
                        error_text: item.error_text.as_str().into(),
                    }
                })
                .collect();
            (rows, total, active)
        };

        // Replacing the model recreates every row, and a button held down at that moment never
        // gets its click. Same downloads in the same order: change only the rows that differ.
        let model = &self.downloads_model;
        let same_rows = model.row_count() == rows.len()
            && rows
                .iter()
                .enumerate()
                .all(|(i, row)| model.row_data(i).is_some_and(|old| old.id == row.id));
        if same_rows {
            for (i, row) in rows.into_iter().enumerate() {
                if model.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        } else {
            model.set_vec(rows);
        }
        ui.set_downloads_total_count(total_count.min(i32::MAX as usize) as i32);
        ui.set_downloads_active_count(active_count.min(i32::MAX as usize) as i32);
        ui.set_downloads_dir_display(
            self.effective_download_dir()
                .to_string_lossy()
                .as_ref()
                .into(),
        );
        ui.set_downloads_status_message(self.downloads_status.borrow().as_str().into());
    }

    fn download_id_at(&self, index: usize) -> Option<i32> {
        self.shared.download_store
            .borrow_mut()
            .items()
            .get(index)
            .map(|i| i.id.min(i32::MAX as u64) as i32)
    }

    fn cmd_downloads_search_changed(&self, q: String) {
        *self.downloads_query.borrow_mut() = q;
        self.refresh_downloads_page();
    }

    fn cmd_download_pause(&self, id: i32) {
        if id <= 0 {
            return;
        }
        if let Some(entry) = self.shared.active_downloads.borrow().get(&(id as u64)) {
            entry.op.pause();
        }
    }

    fn cmd_download_resume(&self, id: i32) {
        if id <= 0 {
            return;
        }
        if let Some(entry) = self.shared.active_downloads.borrow().get(&(id as u64)) {
            entry.op.resume();
        }
    }

    fn cmd_download_cancel(self: &Rc<Self>, id: i32) {
        if id <= 0 {
            return;
        }
        let snapshot = self
            .shared.active_downloads
            .borrow()
            .get(&(id as u64))
            .map(|entry| {
                entry.op.cancel();
                entry.op.query_state()
            });
        // Cancelling a paused download raises no StateChanged event.
        if let Some((state, reason, can_resume, received, total)) = snapshot
            && state == COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED
            && reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED
        {
            self.handle_download_state_changed(
                id as u64, state, reason, can_resume, received, total,
            );
        }
    }

    fn cmd_download_open(&self, id: i32) {
        if id <= 0 {
            return;
        }
        // Security: open ONLY a completed file tracked in our download list that still exists.
        let path_opt = {
            let mut store = self.shared.download_store.borrow_mut();
            store
                .get(id as u64)
                .filter(|item| item.state == DownloadState::Completed)
                .map(|item| PathBuf::from(&item.file_path))
        };
        match path_opt {
            Some(path) => match shell_open_file(self.parent_hwnd.get(), &path) {
                Ok(()) => self.downloads_status.borrow_mut().clear(),
                Err(err) => *self.downloads_status.borrow_mut() = err,
            },
            None => {
                *self.downloads_status.borrow_mut() =
                    "Filen kan inte öppnas eftersom den inte är en slutförd nedladdning.".to_string();
            }
        }
        self.refresh_downloads_page();
    }

    fn cmd_download_show_in_folder(&self, id: i32) {
        if id <= 0 {
            return;
        }
        let path_opt = {
            let mut store = self.shared.download_store.borrow_mut();
            store.get(id as u64).map(|item| PathBuf::from(&item.file_path))
        };
        if let Some(path) = path_opt {
            match shell_show_in_folder(self.parent_hwnd.get(), &path) {
                Ok(()) => self.downloads_status.borrow_mut().clear(),
                Err(err) => *self.downloads_status.borrow_mut() = err,
            }
            self.refresh_downloads_page();
        }
    }

    fn cmd_download_remove(&self, id: i32) {
        if id <= 0 {
            return;
        }
        if self.shared.active_downloads.borrow().contains_key(&(id as u64)) {
            return;
        }
        self.shared.download_store.borrow_mut().remove(id as u64);
        self.downloads_status.borrow_mut().clear();
        self.shared.broadcast_downloads_changed(true);
    }

    fn cmd_downloads_clear_finished(&self) {
        self.shared.download_store.borrow_mut().clear_finished();
        self.downloads_status.borrow_mut().clear();
        self.shared.broadcast_downloads_changed(true);
    }

    fn cmd_downloads_open_folder(&self) {
        let dir = self.effective_download_dir();
        let _ = fs::create_dir_all(&dir);
        match shell_open_folder(self.parent_hwnd.get(), &dir) {
            Ok(()) => self.downloads_status.borrow_mut().clear(),
            Err(err) => *self.downloads_status.borrow_mut() = err,
        }
        self.refresh_downloads_page();
    }

    // --- Settings page handling ---

    fn refresh_settings_page(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.adblock_paused_attached.replace(true) {
            ui.set_adblock_paused_sites(ModelRc::from(Rc::clone(&self.adblock_paused_model)));
        }

        let s = self.shared.settings.borrow().clone();
        let fb = self.settings_feedback.borrow().clone();
        let effective_dl = self.effective_download_dir().to_string_lossy().into_owned();
        let data_dir = memory::app_data_dir().to_string_lossy().into_owned();

        let data = SettingsData {
            search_engine: s.search_engine.as_str().into(),
            custom_search_url: s.custom_search_url.as_str().into(),
            custom_search_error: fb.custom_search_error.as_str().into(),
            startup_mode: s.startup_mode.as_str().into(),
            startup_url: s.startup_url.as_str().into(),
            startup_url_error: fb.startup_url_error.as_str().into(),
            new_tab_mode: s.new_tab_mode.as_str().into(),
            new_tab_url: s.new_tab_url.as_str().into(),
            new_tab_url_error: fb.new_tab_url_error.as_str().into(),
            adblock_enabled: self.shared.adblock_runtime.is_enabled(),
            adblock_env_locked: self.shared.cfg.adblock_env_override.is_some(),
            bookmark_bar_visible: self.bookmark_bar_visible.get(),
            light_theme: s.light_theme,
            download_dir: effective_dl.into(),
            download_dir_is_custom: s.download_dir.is_some(),
            ask_where_to_save: s.ask_where_to_save,
            twitch_auto_claim: s.twitch_auto_claim,
            twitch_block_ads: s.twitch_block_ads,
            twitch_hidden_video_minutes: s.twitch_hidden_video_minutes as i32,
            suspend_after_minutes: s.suspend_after_minutes as i32,
            suspend_env_locked: self.shared.cfg.suspend_env_override.is_some(),
            default_zoom_percent: s.default_zoom_percent,
            clear_data_status: fb.clear_data_status.as_str().into(),
            clear_data_busy: fb.clear_data_busy,
            app_version: env!("CARGO_PKG_VERSION").into(),
            data_dir: data_dir.into(),
        };
        ui.set_settings_data(data);
        ui.set_settings_read_only(self.shared.cfg.read_only);
        self.shared.account.show_settings();

        let paused: Vec<SharedString> = self
            .shared.adblock_runtime
            .disabled_sites_list()
            .into_iter()
            .map(SharedString::from)
            .collect();
        self.adblock_paused_model.set_vec(paused);
    }

    fn cmd_settings_set_search_engine(&self, engine: &str) {
        if let Some(id) = SearchEngineId::from_str_opt(engine) {
            self.shared.settings.borrow_mut().search_engine = id;
            let missing = id == SearchEngineId::Custom
                && validate_custom_search_url(&self.shared.settings.borrow().custom_search_url).is_err();
            self.settings_feedback.borrow_mut().custom_search_error = if missing {
                "Ange en adress och tryck på Spara. Tills dess används Google.".to_string()
            } else {
                String::new()
            };
            self.save_settings_now();
            self.shared.broadcast_settings_changed();
        }
    }

    fn cmd_settings_set_custom_search_url(&self, raw: &str) {
        match validate_custom_search_url(raw) {
            Ok(valid) => {
                {
                    let mut s = self.shared.settings.borrow_mut();
                    s.custom_search_url = valid;
                    s.search_engine = SearchEngineId::Custom;
                }
                self.settings_feedback.borrow_mut().custom_search_error.clear();
                self.save_settings_now();
            }
            Err(err) => {
                self.settings_feedback.borrow_mut().custom_search_error = err;
            }
        }
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_startup_mode(&self, mode: &str) {
        if let Some(m) = StartupMode::from_str_opt(mode) {
            self.shared.settings.borrow_mut().startup_mode = m;
            let missing =
                m == StartupMode::CustomUrl && self.shared.settings.borrow().startup_url.is_empty();
            self.settings_feedback.borrow_mut().startup_url_error = if missing {
                "Ange en adress och tryck på Spara.".to_string()
            } else {
                String::new()
            };
            self.save_settings_now();
            self.shared.broadcast_settings_changed();
        }
    }

    fn cmd_settings_set_startup_url(&self, raw: &str) {
        match validate_http_url(raw) {
            Ok(valid) => {
                {
                    let mut s = self.shared.settings.borrow_mut();
                    s.startup_url = valid;
                    s.startup_mode = StartupMode::CustomUrl;
                }
                self.settings_feedback.borrow_mut().startup_url_error.clear();
                self.save_settings_now();
            }
            Err(err) => {
                self.settings_feedback.borrow_mut().startup_url_error = err;
            }
        }
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_new_tab_mode(&self, mode: &str) {
        if let Some(m) = NewTabMode::from_str_opt(mode) {
            self.shared.settings.borrow_mut().new_tab_mode = m;
            let missing =
                m == NewTabMode::CustomUrl && self.shared.settings.borrow().new_tab_url.is_empty();
            self.settings_feedback.borrow_mut().new_tab_url_error = if missing {
                "Ange en adress och tryck på Spara.".to_string()
            } else {
                String::new()
            };
            self.save_settings_now();
            self.shared.broadcast_settings_changed();
        }
    }

    fn cmd_settings_set_new_tab_url(&self, raw: &str) {
        match validate_http_url(raw) {
            Ok(valid) => {
                {
                    let mut s = self.shared.settings.borrow_mut();
                    s.new_tab_url = valid;
                    s.new_tab_mode = NewTabMode::CustomUrl;
                }
                self.settings_feedback.borrow_mut().new_tab_url_error.clear();
                self.save_settings_now();
            }
            Err(err) => {
                self.settings_feedback.borrow_mut().new_tab_url_error = err;
            }
        }
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_adblock_enabled(self: &Rc<Self>, enabled: bool) {
        if self.shared.cfg.adblock_env_override.is_some() {
            return;
        }
        self.shared.settings.borrow_mut().adblock_enabled = enabled;
        self.save_settings_now();
        self.shared.adblock_runtime.set_enabled(enabled);
        if enabled {
            self.shared.start_adblock_background_updater();
            if self.shared.any_window_has_web_tabs() {
                self.ensure_adblock_engine();
            }
        } else {
            self.drop_adblock_engine();
        }
        self.shared.broadcast_adblock_changed();
    }

    fn cmd_settings_remove_adblock_site(&self, site: &str) {
        if self.shared.adblock_runtime.remove_disabled_site(site) {
            self.shared.broadcast_adblock_changed();
        }
    }

    fn cmd_settings_set_bookmark_bar_visible(self: &Rc<Self>, visible: bool) {
        self.shared.settings.borrow_mut().bookmark_bar = Some(visible);
        self.save_settings_now();
        self.shared.broadcast_bookmark_bar_visible(visible);
    }

    fn apply_theme(&self, light: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.global::<crate::Theme>().set_light(light);
            ui.global::<crate::TwitchTheme>().set_light(light);
        }
        self.popup.set_light_theme(light);
    }

    fn cmd_settings_set_light_theme(self: &Rc<Self>, light: bool) {
        self.shared.settings.borrow_mut().light_theme = light;
        self.save_settings_now();
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_pick_download_dir(&self) {
        let initial = self.effective_download_dir();
        let owner = self.parent_hwnd.get();
        let _ = std::thread::Builder::new()
            .name("sb-folder-picker".to_string())
            .spawn(move || {
                let res = show_pick_folder_dialog_blocking(owner, &initial);
                post_app_event_from_bg(move || AppEvent::DownloadDirPicked(res));
            });
    }

    fn handle_download_dir_picked(&self, res: Result<Option<PathBuf>, String>) {
        if let Ok(Some(dir)) = res {
            self.shared.settings.borrow_mut().download_dir = Some(dir.to_string_lossy().into_owned());
            self.save_settings_now();
            self.shared.broadcast_settings_changed();
            self.shared.broadcast_downloads_changed(true);
        }
    }

    fn cmd_settings_reset_download_dir(&self) {
        self.shared.settings.borrow_mut().download_dir = None;
        self.save_settings_now();
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_ask_where_to_save(&self, ask: bool) {
        self.shared.settings.borrow_mut().ask_where_to_save = ask;
        self.save_settings_now();
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_twitch_block_ads(self: &Rc<Self>, on: bool) {
        self.shared.settings.borrow_mut().twitch_block_ads = on;
        for win in self.shared.windows_snapshot() {
            win.twitch.set_block_ads(on);
        }
        self.save_settings_now();
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_twitch_hidden_video_minutes(&self, minutes: i32) {
        if let Ok(m) = u32::try_from(minutes)
            && let Some(valid) = normalize_twitch_hidden_video_minutes(m)
        {
            let grace = {
                let mut s = self.shared.settings.borrow_mut();
                s.twitch_hidden_video_minutes = valid;
                s.twitch_hidden_video_grace()
            };
            for win in self.shared.windows_snapshot() {
                win.twitch.set_hidden_video_grace(grace);
            }
            self.save_settings_now();
            self.shared.broadcast_settings_changed();
        }
    }

    fn cmd_settings_set_twitch_auto_claim(self: &Rc<Self>, on: bool) {
        self.shared.settings.borrow_mut().twitch_auto_claim = on;
        for win in self.shared.windows_snapshot() {
            let actions = win.twitch.set_auto_claim(on);
            win.apply_twitch_actions(actions);
        }
        self.save_settings_now();
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_set_suspend_minutes(&self, minutes: i32) {
        if self.shared.cfg.suspend_env_override.is_some() {
            return;
        }
        if let Ok(m) = u32::try_from(minutes)
            && let Some(valid) = normalize_suspend_minutes(m)
        {
            self.shared.settings.borrow_mut().suspend_after_minutes = valid;
            self.save_settings_now();
            self.shared.broadcast_settings_changed();
        }
    }

    fn cmd_settings_set_default_zoom(&self, percent: i32) {
        let clamped = percent.clamp(25, 500);
        self.shared.settings.borrow_mut().default_zoom_percent = clamped;
        self.save_settings_now();
        self.shared.broadcast_settings_changed();
    }

    fn cmd_settings_open_data_dir(&self) {
        let dir = memory::app_data_dir();
        let _ = fs::create_dir_all(&dir);
        let _ = shell_open_folder(self.parent_hwnd.get(), &dir);
    }

    fn cmd_settings_clear_browsing_data(
        self: &Rc<Self>,
        history: bool,
        cookies: bool,
        cache: bool,
        range: HistoryClearRange,
    ) {
        if !history && !cookies && !cache {
            return;
        }
        if self.settings_feedback.borrow().clear_data_busy {
            return;
        }
        if self.shared.cfg.read_only {
            self.settings_feedback.borrow_mut().clear_data_status =
                "Inget rensades: fönstret är skrivskyddat. Rensa i det andra fönstret.".to_string();
            self.refresh_settings_page();
            return;
        }
        let cutoff = clear_range_cutoff(range, now_unix_secs(), local_utc_offset_secs());

        let mut parts: Vec<&'static str> = Vec::new();
        if history {
            self.shared.store.clear_since(cutoff);
            self.shared.broadcast_history_changed();
            parts.push("historik");
        }
        if cookies {
            parts.push("cookies och webbplatsdata");
        }
        if cache {
            parts.push("cache");
        }
        let done_msg = format!("Rensat: {}.", parts.join(", "));
        let failed_msg = if history {
            "Appens historik rensades, men inte webbmotorns data"
        } else {
            "Inget rensades"
        };

        {
            let mut fb = self.settings_feedback.borrow_mut();
            fb.clear_data_busy = true;
            fb.clear_data_status = "Rensar webbdata…".to_string();
        }
        self.refresh_settings_page();

        // A hidden view of its own: it works with no web tab open, and closing a tab while the
        // data is being removed cannot take the completion callback with it.
        let temp = match self.create_hidden_webview() {
            Ok(temp) => temp,
            Err(err) => {
                self.handle_web_clear_data_finished(format!("{failed_msg}: {err}"));
                return;
            }
        };
        *self.shared.temp_clear_webview.borrow_mut() = Some(Rc::clone(&temp));

        let shared_weak = Rc::downgrade(&self.shared);
        let res = temp.clear_browsing_data(history, cookies, cache, cutoff, move |outcome| {
            let cookies_cleared = cookies && outcome.is_ok();
            let message = match outcome {
                Ok(()) => done_msg,
                Err(err) => format!("{failed_msg}: {err}"),
            };
            if let Some(shared) = shared_weak.upgrade() {
                shared.enqueue(AppEvent::WebClearDataFinished {
                    message,
                    cookies_cleared,
                });
            }
        });
        if let Err(err) = res {
            self.handle_web_clear_data_finished(format!("{failed_msg}: {err}"));
        }
    }

    fn handle_web_clear_data_finished(&self, message: String) {
        let temp = self.shared.temp_clear_webview.borrow_mut().take();
        drop(temp);
        self.release_env_if_no_web_tabs();
        for win in self.shared.windows_snapshot() {
            let mut fb = win.settings_feedback.borrow_mut();
            fb.clear_data_busy = false;
            fb.clear_data_status = message.clone();
        }
        self.shared.broadcast_settings_changed();
    }

    fn run_pending_cookie_logout(self: &Rc<Self>, wv: &Rc<WebTab>) {
        if !self.shared.pending_cookie_logout.take() {
            return;
        }
        let shared_weak = Rc::downgrade(&self.shared);
        let _ = twitch_account::delete_twitch_cookies(&wv.core_webview(), move |result| {
            if let Some(shared) = shared_weak.upgrade() {
                shared.enqueue(AppEvent::TwitchCookiesCleared {
                    result,
                    temp: None,
                });
            }
        });
    }

    fn script_setting_set(self: &Rc<Self>, key: &str, value: &str) {
        match key {
            "search_engine" | "search-engine" => self.cmd_settings_set_search_engine(value),
            "custom_search_url" | "custom-search-url" => {
                self.cmd_settings_set_custom_search_url(value)
            }
            "startup_mode" | "startup-mode" => self.cmd_settings_set_startup_mode(value),
            "startup_url" | "startup-url" => self.cmd_settings_set_startup_url(value),
            "new_tab_mode" | "new-tab-mode" => self.cmd_settings_set_new_tab_mode(value),
            "new_tab_url" | "new-tab-url" => self.cmd_settings_set_new_tab_url(value),
            "adblock_enabled" | "adblock-enabled" | "adblock" => {
                let on = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
                self.cmd_settings_set_adblock_enabled(on);
            }
            "bookmark_bar" | "bookmark-bar" => {
                let on = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
                self.cmd_settings_set_bookmark_bar_visible(on);
            }
            "download_dir" | "download-dir" => {
                if value.is_empty() || value.eq_ignore_ascii_case("default") {
                    self.cmd_settings_reset_download_dir();
                } else {
                    self.shared.settings.borrow_mut().download_dir = Some(value.to_string());
                    self.save_settings_now();
                    self.refresh_settings_page();
                }
            }
            "ask_where_to_save" | "ask-where-to-save" => {
                let on = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
                self.cmd_settings_set_ask_where_to_save(on);
            }
            "auto_update" | "auto-update" => {
                self.set_auto_update(matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"));
            }
            "twitch_auto_claim" | "twitch-auto-claim" => {
                let on = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
                self.cmd_settings_set_twitch_auto_claim(on);
            }
            "twitch_block_ads" | "twitch-block-ads" => {
                let on = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
                self.cmd_settings_set_twitch_block_ads(on);
            }
            "twitch_hidden_video_minutes" | "twitch-hidden-video-minutes" => {
                if let Ok(m) = value.parse::<i32>() {
                    self.cmd_settings_set_twitch_hidden_video_minutes(m);
                }
            }
            "suspend_after_minutes" | "suspend-after-minutes" => {
                if let Ok(m) = value.parse::<i32>() {
                    self.cmd_settings_set_suspend_minutes(m);
                }
            }
            "default_zoom_percent" | "default-zoom-percent" | "default_zoom" => {
                if let Ok(z) = value.parse::<i32>() {
                    self.cmd_settings_set_default_zoom(z);
                }
            }
            "extensions" | "extensions_enabled" | "extensions-enabled" => {
                let on = matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes");
                self.cmd_extensions_set_enabled(on);
            }
            _ => {}
        }
    }

    fn format_settings_dump_json(&self) -> String {
        let s = self.shared.settings.borrow();
        let fb = self.settings_feedback.borrow();
        serde_json::json!({
            "search_engine": s.search_engine.as_str(),
            "effective_search_template": s.effective_search_template(),
            "custom_search_url": s.custom_search_url,
            "startup_mode": s.startup_mode.as_str(),
            "startup_url": s.startup_url,
            "new_tab_mode": s.new_tab_mode.as_str(),
            "new_tab_url": s.new_tab_url,
            "adblock_enabled": self.shared.adblock_runtime.is_enabled(),
            "adblock_setting": s.adblock_enabled,
            "bookmark_bar": s.bookmark_bar,
            "download_dir": s.download_dir,
            "effective_download_dir": self.effective_download_dir().to_string_lossy(),
            "ask_where_to_save": s.ask_where_to_save,
            "auto_update": s.auto_update,
            "twitch_auto_claim": s.twitch_auto_claim,
            "twitch_block_ads": s.twitch_block_ads,
            "twitch_hidden_video_minutes": s.twitch_hidden_video_minutes,
            "suspend_after_minutes": s.suspend_after_minutes,
            "default_zoom_percent": s.default_zoom_percent,
            "clear_data_status": fb.clear_data_status,
            "clear_data_busy": fb.clear_data_busy,
            "read_only": self.shared.cfg.read_only,
            "twitch_account": self.shared.account.dump_json(Some(self.window_id)),
        })
        .to_string()
    }

    fn format_downloads_dump_json(&self) -> String {
        let active_map = self.shared.active_downloads.borrow();
        let store = self.shared.download_store.borrow();
        let items: Vec<serde_json::Value> = store
            .items_if_loaded()
            .iter()
            .map(|item| {
                let speed = active_map.get(&item.id).map(|a| a.speed_bps).unwrap_or(0.0);
                serde_json::json!({
                    "id": item.id,
                    "file_name": item.file_name,
                    "file_path": item.file_path,
                    "host": item.host,
                    "state": item.state.as_str(),
                    "received_bytes": item.received_bytes,
                    "total_bytes": item.total_bytes,
                    "speed_bps": speed.round() as u64,
                    "is_dangerous": item.is_dangerous(),
                    "file_exists": item.file_exists(),
                    "error_text": item.error_text,
                })
            })
            .collect();
        serde_json::json!({
            "loaded": store.is_loaded(),
            "active_count": active_map.len(),
            "pending_save_dialogs": self.shared.pending_save_dialogs.borrow().len(),
            "parked_webviews": self.shared.parked_download_webviews.borrow().len(),
            "close_confirm_visible": self.close_confirm_visible.get(),
            "total_count": items.len(),
            "items": items,
        })
        .to_string()
    }
}

/// Returns whether closing a browser window should prompt about active downloads.
/// Only the last remaining window asks; earlier windows close freely while downloads continue.
fn should_block_window_close(
    window_count: usize,
    has_active_downloads: bool,
    force_confirmed: bool,
) -> bool {
    window_count <= 1 && has_active_downloads && !force_confirmed
}

/// Returns whether a web tab is actively producing audible sound for tab-suspend eligibility.
fn is_web_tab_audible_for_suspend(tab: &TabEntry) -> bool {
    !tab.muted && tab.audible
}

/// Renders a crisp 16x16 native tab icon from a 16x16 monochrome bitmap (`#` = filled).
fn render_16x16_icon(rows: [&str; 16], rgba: [u8; 4]) -> Image {
    let mut pixels = vec![0u8; 16 * 16 * 4];
    for (y, row) in rows.iter().enumerate() {
        for (x, ch) in row.chars().take(16).enumerate() {
            if ch == '#' {
                let off = (y * 16 + x) * 4;
                pixels[off..off + 4].copy_from_slice(&rgba);
            }
        }
    }
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&pixels, 16, 16);
    Image::from_rgba8(buf)
}

/// The Twitch logo, for the tabs of the native Twitch start pages.
fn twitch_tab_icon() -> Image {
    thread_local! {
        static ICON: Image =
            Image::load_from_svg_data(include_bytes!("../ui/twitch/icons/twitch.svg"))
                .unwrap_or_default();
    }
    ICON.with(Image::clone)
}

fn make_settings_tab_icon() -> Image {
    render_16x16_icon(
        [
            "......####......",
            "......####......",
            "..##..####..##..",
            ".####.####.####.",
            ".##############.",
            "..####....####..",
            "#####......#####",
            "#####......#####",
            "#####......#####",
            "#####......#####",
            "..####....####..",
            ".##############.",
            ".####.####.####.",
            "..##..####..##..",
            "......####......",
            "......####......",
        ],
        [0xfb, 0x54, 0x2b, 0xff],
    )
}

fn make_extensions_tab_icon() -> Image {
    render_16x16_icon(
        [
            "......####......",
            "......####......",
            "...###.##.###...",
            "..###########...",
            "..###########...",
            "..###########...",
            ".####.####.####.",
            ".####.####.####.",
            "..###########...",
            "..###########...",
            "..###########...",
            "..###..##..###..",
            "..###..##..###..",
            "..###..##..###..",
            "................",
            "................",
        ],
        [251, 84, 43, 255],
    )
}

fn make_downloads_tab_icon() -> Image {
    render_16x16_icon(
        [
            "................",
            "......####......",
            "......####......",
            "......####......",
            "......####......",
            "......####......",
            "..############..",
            "...##########...",
            "....########....",
            ".....######.....",
            "......####......",
            ".......##.......",
            "................",
            "..############..",
            "..############..",
            "................",
        ],
        [0xfb, 0x54, 0x2b, 0xff],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_url_filter_rejects_simple_data_error_and_userinfo() {
        assert!(should_record_history_url("https://example.com/page"));
        assert!(should_record_history_url("http://localhost:8080/test"));
        assert!(!should_record_history_url("https://user:pass@example.com/"));
        assert!(!should_record_history_url("http://alice@example.com/"));
        assert!(!should_record_history_url("simple://historik"));
        assert!(!should_record_history_url("simple://bokmarken"));
        assert!(!should_record_history_url("data:text/html,<h1>hi</h1>"));
        assert!(!should_record_history_url("about:blank"));
        assert!(!should_record_history_url("file:///C:/index.html"));
    }

    #[test]
    fn pushstate_url_change_includes_query_and_ignores_fragment_only() {
        assert!(!pushstate_url_changed(
            "https://example.com/docs",
            "https://example.com/docs#section-2"
        ));
        assert!(!pushstate_url_changed(
            "https://www.youtube.com/watch?v=A#t=10",
            "https://www.youtube.com/watch?v=A#t=90"
        ));
        assert!(pushstate_url_changed(
            "https://www.youtube.com/watch?v=A",
            "https://www.youtube.com/watch?v=B"
        ));
        assert!(pushstate_url_changed(
            "https://example.com/docs?a=1",
            "https://example.com/docs?a=2&b=3#top"
        ));
        assert!(!pushstate_url_changed(
            "https://example.com",
            "https://example.com/#home"
        ));
        assert!(pushstate_url_changed(
            "https://example.com/docs",
            "https://example.com/guide"
        ));
        assert!(pushstate_url_changed(
            "https://example.com/a",
            "https://example.com/a/b?x=1"
        ));
    }

    #[test]
    fn restore_guard_allows_single_crash_and_skips_after_two_consecutive_crashes() {
        // Fresh start restores -> marks in progress, crashes = 0.
        let (allow1, st1) = evaluate_restore_guard(RestoreGuardState::default(), 1000);
        assert!(allow1);
        assert!(st1.restore_in_progress);
        assert_eq!(st1.consecutive_crashes, 0);

        // Crashed within 10s -> 2nd start still restores (crashes becomes 1).
        let (allow2, st2) = evaluate_restore_guard(st1, 1004);
        assert!(allow2);
        assert!(st2.restore_in_progress);
        assert_eq!(st2.consecutive_crashes, 1);

        // Crashed within 10s a 2nd time in a row -> 3rd start skips restore and resets!
        let (allow3, st3) = evaluate_restore_guard(st2, 1007);
        assert!(!allow3);
        assert!(!st3.restore_in_progress);
        assert_eq!(st3.consecutive_crashes, 0);

        // Clean exit or 10s alive resets guard so a later start restores again.
        let (allow4, mut st4) = evaluate_restore_guard(st3, 2000);
        assert!(allow4);
        mark_restore_stable(&mut st4);
        assert!(!st4.restore_in_progress);
        assert_eq!(st4.consecutive_crashes, 0);
    }

    #[test]
    fn zoom_steps_move_predictably_and_clamp() {
        assert!((next_zoom_in(1.0) - 1.10).abs() < 1e-6);
        assert!((next_zoom_out(1.0) - 0.90).abs() < 1e-6);
        assert!((next_zoom_in(5.0) - 5.0).abs() < 1e-6);
        assert!((next_zoom_out(0.25) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn session_snapshot_skips_error_video_and_single_new_tab() {
        let mut store = TabStore::new();
        // Only a single NewTab -> empty session (nothing to restore).
        assert!(build_session_snapshot(&store).tabs.is_empty());

        let t2 = store.open_tab(
            TabKind::Web,
            "https://example.com/".into(),
            "Example".into(),
            OpenPosition::End,
            true,
        );
        store.get_mut(t2).unwrap().committed_url = Some("https://example.com/".into());
        let _err = store.open_tab(
            TabKind::Error,
            "simple://broken".into(),
            "Fel".into(),
            OpenPosition::End,
            false,
        );
        let _err_http = store.open_tab(
            TabKind::Error,
            "http://127.0.0.1:9/".into(),
            "127.0.0.1:9".into(),
            OpenPosition::End,
            false,
        );
        let _vid = store.open_tab(
            TabKind::Video,
            "simple://video".into(),
            "Video".into(),
            OpenPosition::End,
            false,
        );
        let _hist = store.open_tab(
            TabKind::History,
            "simple://historik".into(),
            "Historik".into(),
            OpenPosition::End,
            false,
        );
        let _settings = store.open_tab(
            TabKind::Settings,
            "simple://installningar".into(),
            "Inställningar".into(),
            OpenPosition::End,
            false,
        );
        let _dl = store.open_tab(
            TabKind::Downloads,
            "simple://nedladdningar".into(),
            "Nedladdningar".into(),
            OpenPosition::End,
            false,
        );

        let snap = build_session_snapshot(&store);
        // NewTab + Example + HTTP Error (saved as web) + History + Settings + Downloads (simple:// Error & Video skipped)
        assert_eq!(snap.tabs.len(), 6);
        assert_eq!(snap.active, 1);
        assert_eq!(snap.tabs[1].url, "https://example.com/");
        assert_eq!(snap.tabs[2].url, "http://127.0.0.1:9/");
        assert!(!snap.tabs[2].native);
        assert_eq!(snap.tabs[3].url, "simple://historik");
        assert_eq!(snap.tabs[4].url, "simple://installningar");
        assert_eq!(snap.tabs[5].url, "simple://nedladdningar");
    }

    #[test]
    fn crash_loop_restore_keeps_all_tabs_unloaded_with_new_tab_active() {
        let session = Session {
            tabs: vec![
                SessionTab {
                    url: "https://a.example.com/".into(),
                    title: "A".into(),
                    native: false,
                },
                SessionTab {
                    url: "https://www.twitch.tv/gamesdonequick".into(),
                    title: "GDQ".into(),
                    native: true,
                },
                SessionTab {
                    url: "simple://historik".into(),
                    title: "Historik".into(),
                    native: true,
                },
            ],
            active: 0,
            ..Default::default()
        };
        let (entries, active_idx) = plan_session_restore(session, false).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(active_idx, 3);
        assert_eq!(entries[3].0, TabKind::NewTab);
        assert!(!entries[3].3);
        // All previously open tabs are preserved and unloaded so nothing risky loads.
        assert_eq!(entries[0].0, TabKind::Web);
        assert_eq!(entries[0].1, "https://a.example.com/");
        assert!(entries[0].3);
        assert_eq!(entries[1].0, TabKind::TwitchChannel);
        assert!(entries[1].3);
        assert_eq!(entries[2].0, TabKind::History);
        assert!(entries[2].3);

        // Saving the resulting TabStore keeps all tabs in session.json.
        let mut store = TabStore::new();
        store.restore_tabs(entries, active_idx);
        let snap = build_session_snapshot(&store);
        assert_eq!(snap.tabs.len(), 4);
        assert_eq!(snap.tabs[0].url, "https://a.example.com/");
        assert_eq!(snap.tabs[1].url, "https://www.twitch.tv/gamesdonequick");
        assert_eq!(snap.tabs[2].url, "simple://historik");
    }

    #[test]
    fn title_write_coalescer_debounces_caps_upper_bound_and_limits_writes_per_visit() {
        let mut c = TitleWriteCoalescer::default();
        let t0 = Instant::now();
        let url = "https://clock.example.com/";
        c.on_visit_recorded(1, url.into(), "clock.example.com".into());

        // Normal quiet write: updates after TITLE_QUIET_DELAY.
        let d1 = c.queue_title(1, url, "Clock 00:01".into(), t0).unwrap();
        assert_eq!(d1, t0 + TITLE_QUIET_DELAY);
        assert!(c.take_due(t0 + Duration::from_secs(2)).is_empty());
        let due1 = c.take_due(t0 + TITLE_QUIET_DELAY);
        assert_eq!(due1, vec![(url.into(), "Clock 00:01".into())]);

        // Continuous ticking every 1 s hits TITLE_MAX_DELAY upper bound and writes latest title.
        let t_tick0 = t0 + Duration::from_secs(10);
        for sec in 0..10 {
            c.queue_title(
                1,
                url,
                format!("Clock 00:{:02}", sec + 2),
                t_tick0 + Duration::from_secs(sec),
            );
        }
        assert!(c.take_due(t_tick0 + Duration::from_secs(9)).is_empty());
        let due2 = c.take_due(t_tick0 + TITLE_MAX_DELAY);
        assert_eq!(due2, vec![(url.into(), "Clock 00:11".into())]);

        // 3rd write succeeds; 4th write in the same visit is suppressed by MAX_TITLE_WRITES_PER_VISIT.
        let t_third = t_tick0 + Duration::from_secs(20);
        c.queue_title(1, url, "Clock 00:30".into(), t_third);
        let due3 = c.take_due(t_third + TITLE_QUIET_DELAY);
        assert_eq!(due3, vec![(url.into(), "Clock 00:30".into())]);

        assert!(
            c.queue_title(1, url, "Clock 00:31".into(), t_third + Duration::from_secs(5))
                .is_none()
        );
        assert!(c.take_due(t_third + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn spa_visit_coalescer_records_query_changes_without_search_as_you_type_noise() {
        let mut spa = SpaVisitCoalescer::default();
        let t0 = Instant::now();

        // Search-as-you-type: 5 rapid replaceState calls (100 ms apart) + title updates -> only final URL recorded!
        for (i, q) in ["r", "ru", "rus", "rust", "rusty"].iter().enumerate() {
            let now = t0 + Duration::from_millis((i as u64) * 100);
            let u = format!("https://search.example.com/?q={q}");
            spa.schedule(1, u.clone(), u.clone(), format!("{q} - Search"), now);
            assert_eq!(
                spa.on_title_changed(1, &u, &format!("{q} - Results"), now + Duration::from_millis(50)),
                SpaTitleOutcome::UpdatedPending
            );
        }
        // Not due yet at 1.0 s after last keystroke.
        assert!(spa.take_due(t0 + Duration::from_millis(1400)).is_empty());
        // Due after SPA_VISIT_STABLE_DELAY from last keystroke (400 ms + 1500 ms = 1900 ms).
        let due = spa.take_due(t0 + Duration::from_millis(1900));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].clean_url, "https://search.example.com/?q=rusty");
        assert_eq!(due[0].title, "rusty - Results");

        // YouTube-style navigation: URL changes once, then title changes 600 ms later -> commits promptly!
        let ty = t0 + Duration::from_secs(5);
        let yt_b = "https://www.youtube.com/watch?v=BBB";
        spa.schedule(1, yt_b.into(), yt_b.into(), "Video A - YouTube".into(), ty);
        let outcome = spa.on_title_changed(
            1,
            yt_b,
            "Video B - YouTube",
            ty + Duration::from_millis(600),
        );
        assert_eq!(
            outcome,
            SpaTitleOutcome::CommitNow(CommittedSpaVisit {
                tab_id: 1,
                clean_url: yt_b.into(),
                raw_url: yt_b.into(),
                title: "Video B - YouTube".into(),
            })
        );
        assert!(spa.next_deadline().is_none());
    }

    #[test]
    fn suggestion_refresh_after_history_load_checks_focus_text_and_selection() {
        assert!(should_refresh_suggestions_after_load(
            true,
            false,
            false,
            true,
            true,
            Some("rust"),
            "rust",
            -1,
            Some(PopupMode::Suggestions),
        ));
        // Still refreshes if popup wasn't opened yet (e.g. empty before history loaded).
        assert!(should_refresh_suggestions_after_load(
            true,
            false,
            false,
            true,
            true,
            Some("rust"),
            "rust",
            -1,
            None,
        ));
        // Does NOT refresh if user selected a row, blurred, changed text, opened menu, or exiting.
        assert!(!should_refresh_suggestions_after_load(
            true,
            false,
            false,
            true,
            true,
            Some("rust"),
            "rust",
            0,
            Some(PopupMode::Suggestions),
        ));
        assert!(!should_refresh_suggestions_after_load(
            true,
            false,
            false,
            true,
            false,
            Some("rust"),
            "rust",
            -1,
            Some(PopupMode::Suggestions),
        ));
        assert!(!should_refresh_suggestions_after_load(
            true,
            false,
            false,
            true,
            true,
            Some("rust"),
            "rusty",
            -1,
            Some(PopupMode::Suggestions),
        ));
        assert!(!should_refresh_suggestions_after_load(
            true,
            false,
            false,
            true,
            true,
            Some("rust"),
            "rust",
            -1,
            Some(PopupMode::Menu),
        ));
        assert!(!should_refresh_suggestions_after_load(
            true,
            true,
            false,
            true,
            true,
            Some("rust"),
            "rust",
            -1,
            Some(PopupMode::Suggestions),
        ));
    }

    #[test]
    fn history_grouping_and_clear_cutoffs_use_local_days() {
        // 2026-12-25 12:00:00 UTC + 1h offset = 13:00 local
        let now = 1_798_200_000_i64;
        let offset = 3_600_i64;
        let entries = vec![
            StoreHistoryEntry {
                url: "https://a.test/".into(),
                title: "A".into(),
                last_visit: now - 300,
                visits: 1,
            },
            StoreHistoryEntry {
                url: "https://b.test/".into(),
                title: "B".into(),
                last_visit: now - 86_400,
                visits: 1,
            },
        ];
        let rows = build_history_rows(&entries, now, offset);
        assert_eq!(rows.len(), 4);
        assert!(rows[0].is_header);
        assert_eq!(rows[0].day_label.as_str(), "Idag");
        assert!(rows[2].is_header);
        assert_eq!(rows[2].day_label.as_str(), "Igår");
        assert_eq!(clear_range_cutoff(HistoryClearRange::All, now, offset), None);
        assert_eq!(
            clear_range_cutoff(HistoryClearRange::LastHour, now, offset),
            Some(now - 3600)
        );
        let today_cut = clear_range_cutoff(HistoryClearRange::Today, now, offset).unwrap();
        assert!(today_cut <= now && now - today_cut < 86_400);
    }

    #[test]
    fn toggle_tab_mute_updates_tab_entry_and_suspend_eligibility() {
        let mut tab = TabEntry::new(
            1,
            TabKind::Web,
            "https://example.com/".into(),
            "Example".into(),
            None,
        );
        tab.audible = true;
        assert!(!tab.muted);
        assert!(is_web_tab_audible_for_suspend(&tab));

        // Toggling mute marks the tab muted and non-audible for suspend checks.
        tab.muted = !tab.muted;
        assert!(tab.muted);
        assert!(!is_web_tab_audible_for_suspend(&tab));

        // Toggling back restores suspend protection while audible.
        tab.muted = !tab.muted;
        assert!(!tab.muted);
        assert!(is_web_tab_audible_for_suspend(&tab));

        // Verify UiCommand::ToggleTabMute carries the target tab id.
        let cmd = UiCommand::ToggleTabMute(42);
        assert!(matches!(cmd, UiCommand::ToggleTabMute(42)));
    }

    #[test]
    fn window_registry_tracks_activation_order_and_tab_owner_lookup() {
        let mut reg: WindowRegistry<Vec<i32>> = WindowRegistry::new();
        let w1 = reg.alloc_id();
        let w2 = reg.alloc_id();
        let w3 = reg.alloc_id();
        reg.insert(w1, vec![1, 2]);
        reg.insert(w2, vec![3]);
        reg.insert(w3, vec![4, 5]);
        assert_eq!(reg.len(), 3);
        assert_eq!(reg.last_active_id(), Some(w3));

        reg.mark_active(w1);
        assert_eq!(reg.last_active_id(), Some(w1));

        // Tab lookup finds whichever window owns the tab now.
        assert_eq!(reg.find_by(|tabs| tabs.contains(&3)), Some(&vec![3]));
        assert_eq!(reg.find_by(|tabs| tabs.contains(&5)), Some(&vec![4, 5]));
        assert_eq!(reg.find_by(|tabs| tabs.contains(&99)), None);

        // Removing the active window falls back to the previous active window (w3, then w2).
        assert_eq!(reg.remove(w1), Some(vec![1, 2]));
        assert_eq!(reg.last_active_id(), Some(w3));
        assert_eq!(reg.remove(w3), Some(vec![4, 5]));
        assert_eq!(reg.last_active_id(), Some(w2));
        assert_eq!(reg.remove(w2), Some(vec![3]));
        assert_eq!(reg.last_active_id(), None);
        assert_eq!(reg.len(), 0);
    }

    #[test]
    fn web_and_twitch_events_expose_tab_id_for_registry_routing() {
        let w_focus = WebEvent::GotFocus { tab_id: 11 };
        let w_key = WebEvent::Shortcut {
            tab_id: 12,
            action: ShortcutAction::NewTab,
        };
        assert_eq!(w_focus.tab_id(), 11);
        assert_eq!(w_key.tab_id(), 12);

        let t_overlay = TwitchEvent::Overlay(7, crate::player_overlay::OverlayAction::ToggleMute);
        let t_pause = TwitchEvent::TogglePause;
        assert_eq!(t_overlay.tab_id(), Some(7));
        assert_eq!(t_pause.tab_id(), None);
    }

    #[test]
    fn download_close_prompt_only_triggers_for_last_window() {
        assert!(!should_block_window_close(2, true, false));
        assert!(!should_block_window_close(3, true, false));
        assert!(should_block_window_close(1, true, false));
        assert!(!should_block_window_close(1, false, false));
        assert!(!should_block_window_close(1, true, true));
    }

    #[test]
    fn bookmark_favicon_host_cache_roundtrip_and_empty_titles() {
        assert_eq!(
            bookmark_favicon_host("https://Example.COM/path?q=1"),
            Some("example.com".to_string())
        );
        assert_eq!(bookmark_favicon_host("simple://bokmarken"), None);
        assert_eq!(bookmark_favicon_host("not a url"), None);

        let dir = std::env::temp_dir().join(format!(
            "sb_bm_fav_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let path = favicon_cache_path(&dir, "example.com");
        assert!(path.starts_with(dir.join("favicons")));

        let rgba = vec![255u8, 0, 128, 255, 0, 255, 128, 255, 10, 20, 30, 255, 200, 210, 220, 255];
        let src = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, 2, 2));
        save_slint_image_as_png(&path, &src).expect("save favicon png");
        let loaded = load_png_as_slint_image(&path).expect("load favicon png");
        let buf = loaded.to_rgba8().unwrap();
        assert_eq!((buf.width(), buf.height()), (2, 2));
        assert_eq!(buf.as_bytes(), rgba.as_slice());

        // Oversized file guard rejects > 64 KB payloads.
        fs::write(&path, vec![0u8; (MAX_BOOKMARK_FAVICON_FILE_BYTES + 1) as usize]).unwrap();
        assert!(load_png_as_slint_image(&path).is_none());
        let _ = fs::remove_dir_all(&dir);

        let bookmarks = vec![
            Bookmark {
                id: 1,
                title: String::new(),
                url: "https://example.com/abc".into(),
            },
            Bookmark {
                id: 2,
                title: "Docs".into(),
                url: "https://docs.example.org/".into(),
            },
        ];
        let items = build_bookmark_items(&bookmarks, "example.com", |_| (Image::default(), false));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "");
        assert_eq!(items[0].url, "https://example.com/abc");
        assert!(!items[0].has_favicon);
    }
}
