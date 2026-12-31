//! The Twitch account backed by a single twitch.tv web session (`auth-token` cookie).
//!
//! No custom OAuth Client-ID is required: logging in opens Twitch's normal sign-in page
//! (or reuses an existing twitch.tv cookie session immediately), validates it once, fetches
//! the user's profile via `currentUser`, and uses that single session for playback, followed
//! live streams, follow state, channel points, user emotes, and sending chat messages.
//!
//! Everything here runs on the UI thread. Requests and file work go to short-lived workers that
//! report back as [`AccountEvent`]s. A token never appears in an event's `Debug` output, a
//! message or a log.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak as RcWeak};
use std::thread;
use std::time::{Duration, Instant};

use sb_twitch::{
    AuthError, EmoteMap, Endpoints, FollowAge, StreamCard, TwitchClient, UserEmote, Validated,
    WebAuth, WebChatError, WebError, WebFollow,
};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel, Weak};
use webview2_com::GetCookiesCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2, ICoreWebView2_2};
use windows_core::{HSTRING, Interface, PWSTR};

use crate::twitch::{AccountView, TwitchController};
use crate::twitch_login::{self, Secret};
use crate::twitch_util::{format_short_sv, parse_rfc3339_utc_secs};
use crate::twitch_vault::{self, WebSaved};
use crate::{
    EmoteItem, MainWindow, SidebarChannel, TwitchChannel, TwitchLogin, TwitchLoginState,
    TwitchHome, TwitchShell,
};

const VALIDATE_EVERY: Duration = Duration::from_secs(60 * 60);
const VALIDATE_RETRY: Duration = Duration::from_secs(5 * 60);
const FOLLOWED_EVERY: Duration = Duration::from_secs(60);
const FOLLOWING_EVERY: Duration = Duration::from_secs(60);
const LOGIN_POLL_EVERY: Duration = Duration::from_millis(1500);
const SIDEBAR_MAX: usize = 50;
/// As many as the front page shows: every card has a thumbnail in memory.
const FOLLOWING_VIEW_MAX: usize = 30;
/// All followed channels, for the offline ones: rarely, as live polls say who is live.
const FOLLOWS_EVERY: Duration = Duration::from_secs(30 * 60);
const FOLLOWS_RETRY: Duration = Duration::from_secs(5 * 60);
/// Rows of the sidebar's followed section before "Visa mer".
const SIDEBAR_FIRST: usize = 8;
/// Offline channels of the Following view before "Visa mer", and per click after that.
const OFFLINE_FIRST: usize = 30;
const OFFLINE_MORE: usize = 60;
/// A renewed integrity token that Twitch also refuses is not replaced again for this long.
const INTEGRITY_AGAIN: Duration = Duration::from_secs(15 * 60);
const MSG_INTEGRITY: &str = "Verifiering krävs av Twitch. Försök igen.";
const MSG_FOLLOWS_FAILED: &str = "Kunde inte hämta offline-kanaler.";
const EMOTE_LIST_MAX: usize = 2000;
/// Images are kept for at most this many picker tiles.
const EMOTE_IMAGES_MAX: i32 = 200;
const EMOTE_DIM: (u32, u32) = (56, 56);
const WORKER_STACK_SIZE: usize = 256 * 1024;
const FOLLOW_ERROR_SHOWN: Duration = Duration::from_secs(8);
const MSG_FOLLOW_FAILED: &str = "Kunde inte ändra. Öppna kanalen som webbsida och försök där.";
const MSG_EXPIRED: &str = "Logga in igen – inloggningen har gått ut.";
const MSG_CANCELLED: &str = "Inloggningen avbröts. Du är inte inloggad.";
const MSG_NOT_LOGGED_IN: &str = " Du är inte inloggad.";
const MSG_LOGIN_TAB_WAIT: &str =
    "Logga in på Twitch i fliken som öppnades. Fönstret stängs automatiskt när du är klar.";

/// Points the account at a server on this computer instead of Twitch, for tests. Only
/// `http://127.0.0.1:<port>` is accepted, and such a run has its own account file.
const TEST_SERVER_VAR: &str = "SIMPLEBROWSER_TWITCH_TEST_SERVER";

/// The public client id of twitch.tv itself, which its web token belongs to.
const WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TWITCH_LOGIN_URL: &str = "https://www.twitch.tv/login";

#[derive(Debug)]
pub enum AccountEvent {
    // From the UI.
    Login,
    CancelLogin,
    ShowLoginTab,
    Logout,
    /// Log out here and remove the twitch.tv cookies of the web pages.
    LogoutWeb,
    SendChat(String),
    BeginReply(String),
    CancelReply,
    EmotePicker(bool),
    EmoteSearch(String),
    EmotesVisible(i32, i32),
    Script(String),
    /// "Följ"/"Följer" with the web session.
    ToggleFollowing,
    /// "Visa mer" (true) or "Visa färre" under the sidebar's followed channels.
    SidebarMore(bool),
    /// "Visa mer" under the offline channels of the Following view.
    OfflineMore,

    // From the browser.
    /// The login tab was closed or turned into something else.
    LoginTabGone(i32),
    /// Periodic check while the Twitch login tab is open.
    PollLoginCookies,
    ImagesReady,
    /// The answer to [`AccountAction::ReadWebSession`].
    WebCookies {
        epoch: u64,
        session: Option<WebCookies>,
    },
    /// Twitch no longer accepts the web token.
    WebAuthRejected,
    /// The answer to [`AccountAction::NeedIntegrity`].
    IntegrityDone {
        ok: bool,
    },

    // From workers. `epoch` changes with every login and logout; older results are ignored.
    Loaded {
        epoch: u64,
        web: Option<WebSaved>,
    },
    Completed {
        epoch: u64,
        result: Result<Completed, String>,
    },
    ProfileRefreshed {
        epoch: u64,
        result: Result<ProfileInfo, WebError>,
    },
    Checked {
        epoch: u64,
        result: Result<Validated, AuthError>,
    },
    Followed {
        epoch: u64,
        result: Result<Vec<StreamCard>, WebError>,
    },
    Follows {
        epoch: u64,
        result: Result<Vec<WebFollow>, WebError>,
    },
    FollowingKnown {
        epoch: u64,
        channel_id: String,
        result: Result<Option<String>, WebError>,
    },
    Sent {
        epoch: u64,
        channel_id: String,
        text: String,
        reply: Option<String>,
        fresh: bool,
        result: Result<(), WebChatError>,
    },
    UserEmotes {
        epoch: u64,
        channel_id: String,
        result: Result<Vec<UserEmote>, WebError>,
    },
    Revoked {
        ok: bool,
    },
    FollowDone {
        epoch: u64,
        channel_id: String,
        result: Result<(), WebError>,
    },
}

/// What the browser has to do for the account.
#[derive(Debug, PartialEq, Eq)]
pub enum AccountAction {
    /// Open a new tab for logging in: call [`TwitchAccount::login_tab_opened`] before it loads.
    OpenLoginTab { url: String },
    CloseLoginTab { tab_id: i32, return_to: Option<i32> },
    ActivateTab(i32),
    /// Delete the twitch.tv cookies; answer with [`TwitchAccount::web_cookies_cleared`].
    ClearTwitchCookies,
    /// Read the web session of twitch.tv; answer with [`AccountEvent::WebCookies`].
    ReadWebSession { epoch: u64 },
    /// A click waits for a `Client-Integrity` token; answer with [`AccountEvent::IntegrityDone`].
    /// The same for a background request has `clicked` false.
    NeedIntegrity { login: String, clicked: bool },
}

/// The cookies of a logged-in twitch.tv. Both are `Secret` so that neither is ever printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebCookies {
    pub token: Secret,
    pub device_id: Option<Secret>,
}

/// Cached user profile fields refreshed via `currentUser`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInfo {
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

/// A finished web-session login.
#[derive(Debug)]
pub struct Completed {
    pub saved: WebSaved,
    /// False if the account file could not be written.
    pub stored: bool,
}

struct Session {
    saved: WebSaved,
    client: TwitchClient,
}

struct Flow {
    started: Instant,
    /// The tab "Logga in" was pressed in.
    origin: i32,
    /// Whether that was a Twitch page, which then shows the login panel.
    from_twitch: bool,
    login_tab: Option<i32>,
    last_poll: Instant,
    /// Waiting for an initial cookie check before opening the login tab.
    checking_existing: bool,
    /// The token has arrived and is being validated.
    completing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stored {
    Unread,
    Reading,
    Read,
}

#[derive(Default)]
struct Draft {
    input: String,
    /// Message id, name and text.
    reply: Option<(String, String, String)>,
    error: String,
}

struct PendingChat {
    window_id: Option<u64>,
    channel_id: String,
    login: String,
    text: String,
    reply: Option<String>,
    waiting: bool,
}

struct PickerEmote {
    name: String,
    url: String,
    /// 1 = this channel, 2 = global and other.
    group: i32,
    owner: String,
    source: &'static str,
    /// 2 = Twitch, 3 = 7TV, 4 = BetterTTV, 5 = FrankerFaceZ
    source_id: i32,
    locked: bool,
}

struct Picker {
    window_id: u64,
    channel_id: String,
    third_party: EmoteMap,
    all: Vec<PickerEmote>,
    /// Indices into `all`, one per row of the model.
    shown: Vec<usize>,
    query: String,
    visible: (i32, i32),
    with_image: HashSet<usize>,
}

/// Per-window UI tracking inside [`TwitchAccount`].
#[derive(Default)]
struct WindowUiState {
    models_live: bool,
    sidebar_version: u64,
    shown: Option<(i32, String)>,
    following_view: bool,
}

struct WindowTarget {
    id: u64,
    ui: Weak<MainWindow>,
    twitch: RcWeak<TwitchController>,
}

/// Cached follow relationship and parsed UTC follow timestamp (if following).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FollowRecord {
    following: bool,
    followed_at_secs: Option<i64>,
}

/// A follow or unfollow that has been asked for.
struct FollowJob {
    login: String,
    follow: bool,
    /// Waiting for an integrity token.
    waiting: bool,
    /// The token was fetched for this click; no more than one is.
    fresh: bool,
}

struct Inner {
    epoch: u64,
    stored: Stored,
    session: Option<Session>,
    flow: Option<Flow>,
    /// Shown in the settings page.
    notice: String,
    had_tabs: bool,
    checking: bool,
    next_check: Instant,

    followed: Vec<StreamCard>,
    followed_loaded: bool,
    followed_busy: bool,
    followed_error: String,
    next_followed: Option<Instant>,
    /// The live list has been fetched: only then is it known who is offline.
    followed_ok: bool,
    follows: Vec<WebFollow>,
    follows_busy: bool,
    follows_error: String,
    next_follows: Option<Instant>,
    /// Which fetches wait for a renewed integrity token, and when one was last asked for.
    live_waits: bool,
    follows_wait: bool,
    integrity_asked: Option<Instant>,
    sidebar_limit: usize,
    offline_limit: usize,
    /// Avatar addresses of the rows in the sidebar and offline models.
    sidebar_urls: Vec<Option<String>>,
    offline_urls: Vec<Option<String>>,
    /// Bumped when what the sidebar and the Following view show changes.
    version: u64,

    following: HashMap<String, (FollowRecord, Instant)>,
    following_busy: HashSet<String>,
    /// By channel id.
    follow_jobs: HashMap<String, FollowJob>,
    /// Channel id and when.
    follow_failed: Option<(String, Instant)>,

    /// Per-window live view / sidebar version / shown channel state.
    window_ui: HashMap<u64, WindowUiState>,
    drafts: HashMap<String, Draft>,
    /// Channel id of the message being sent; one at a time.
    sending: Option<String>,
    pending_chat: Option<PendingChat>,
    picker: Option<Picker>,
}

impl Inner {
    fn new() -> Self {
        Self {
            epoch: 1,
            stored: Stored::Unread,
            session: None,
            flow: None,
            notice: String::new(),
            had_tabs: false,
            checking: false,
            next_check: Instant::now(),
            followed: Vec::new(),
            followed_loaded: false,
            followed_busy: false,
            followed_error: String::new(),
            next_followed: None,
            followed_ok: false,
            follows: Vec::new(),
            follows_busy: false,
            follows_error: String::new(),
            next_follows: None,
            live_waits: false,
            follows_wait: false,
            integrity_asked: None,
            sidebar_limit: SIDEBAR_FIRST,
            offline_limit: OFFLINE_FIRST,
            sidebar_urls: Vec::new(),
            offline_urls: Vec::new(),
            version: 1,
            following: HashMap::new(),
            following_busy: HashSet::new(),
            follow_jobs: HashMap::new(),
            follow_failed: None,
            window_ui: HashMap::new(),
            drafts: HashMap::new(),
            sending: None,
            pending_chat: None,
            picker: None,
        }
    }

    fn forget_user_data(&mut self) {
        self.followed = Vec::new();
        self.followed_loaded = false;
        self.followed_busy = false;
        self.followed_error.clear();
        self.next_followed = None;
        self.followed_ok = false;
        self.follows = Vec::new();
        self.follows_busy = false;
        self.follows_error.clear();
        self.next_follows = None;
        self.live_waits = false;
        self.follows_wait = false;
        self.integrity_asked = None;
        self.sidebar_limit = SIDEBAR_FIRST;
        self.offline_limit = OFFLINE_FIRST;
        self.sidebar_urls = Vec::new();
        self.offline_urls = Vec::new();
        self.following.clear();
        self.following_busy.clear();
        self.follow_jobs.clear();
        self.follow_failed = None;
        self.sending = None;
        self.pending_chat = None;
        self.checking = false;
        self.version += 1;
    }
}

pub struct TwitchAccount {
    windows: RefCell<Vec<WindowTarget>>,
    legacy_file: PathBuf,
    web_file: PathBuf,
    endpoints: Endpoints,
    read_only: bool,
    inner: RefCell<Inner>,
    sidebar: Rc<VecModel<SidebarChannel>>,
    offline: Rc<VecModel<SidebarChannel>>,
    emotes: Rc<VecModel<EmoteItem>>,
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn spawn_worker(task: impl FnOnce() -> AccountEvent + Send + 'static) {
    let _ = thread::Builder::new()
        .name("sb-twitch-acct".to_string())
        .stack_size(WORKER_STACK_SIZE)
        .spawn(move || {
            if let Ok(event) = catch_unwind(AssertUnwindSafe(task)) {
                crate::app::post_account_event_from_bg(event);
            }
        });
}

fn make_web_client(endpoints: &Endpoints, saved: &WebSaved) -> TwitchClient {
    let device_id = saved.device_id.as_ref().map(|d| d.expose().to_string());
    let auth = WebAuth::new(
        saved.token.expose().to_string(),
        saved.user_id.clone(),
        device_id,
    );
    endpoints.web_client(auth)
}

/// Validates the twitch.tv `auth-token` cookie, fetches `currentUser` profile metadata,
/// and saves `twitch_web.bin`. Blocking.
pub fn complete_web_login(
    endpoints: &Endpoints,
    cookies: WebCookies,
    file: Option<&Path>,
) -> Result<Completed, String> {
    let validated = endpoints
        .validate(cookies.token.expose())
        .map_err(|err| match err {
            AuthError::Invalid => "Twitch godkände inte inloggningen. Försök igen.".to_string(),
            other => other.user_message_sv(),
        })?;
    let device_str = cookies.device_id.as_ref().map(|d| d.expose().to_string());
    let auth = WebAuth::new(
        cookies.token.expose().to_string(),
        validated.user_id.clone(),
        device_str,
    );
    let client = endpoints.web_client(auth);
    let (login, display_name, avatar_url) = match client.web_me() {
        Ok(me) => (me.login, me.display_name, me.avatar_url),
        Err(_) => (validated.login.clone(), validated.login.clone(), None),
    };
    let saved = WebSaved {
        token: cookies.token,
        user_id: validated.user_id,
        device_id: cookies.device_id,
        login,
        display_name,
        avatar_url,
    };
    let stored = file.is_none_or(|path| twitch_vault::save_web(path, &saved).is_ok());
    Ok(Completed { saved, stored })
}

/// The followed channels that are not live, by name.
fn offline_follows<'a>(follows: &'a [WebFollow], live: &[StreamCard]) -> Vec<&'a WebFollow> {
    let mut seen: HashSet<String> = live.iter().map(|c| c.login.to_ascii_lowercase()).collect();
    let mut offline: Vec<&WebFollow> = follows
        .iter()
        .filter(|f| seen.insert(f.login.to_ascii_lowercase()))
        .collect();
    offline.sort_by_cached_key(|f| (f.display_name.to_lowercase(), f.login.clone()));
    offline
}

/// What a background fetch that Twitch wants an integrity token for does next.
#[derive(Debug, PartialEq, Eq)]
enum Renewal {
    Ask,
    /// Another fetch has asked already.
    Wait,
    /// A renewed token did not help.
    GiveUp,
}

fn renewal(waiting: bool, asked: Option<Instant>, now: Instant) -> Renewal {
    if waiting {
        Renewal::Wait
    } else if asked.is_none_or(|at| now.saturating_duration_since(at) >= INTEGRITY_AGAIN) {
        Renewal::Ask
    } else {
        Renewal::GiveUp
    }
}

/// How many sidebar rows "Visa mer" leads to.
fn more_sidebar_rows(limit: usize, live: usize) -> usize {
    if limit <= SIDEBAR_FIRST {
        live.clamp(SIDEBAR_FIRST, SIDEBAR_MAX) + 20
    } else {
        limit + 50
    }
}

fn channel_row(login: &str, name: &str) -> SidebarChannel {
    SidebarChannel {
        login: login.into(),
        name: name.into(),
        ..Default::default()
    }
}

/// Replaces the rows of `model`, keeping the avatars that a channel already has.
fn set_rows(model: &VecModel<SidebarChannel>, rows: Vec<SidebarChannel>) {
    let had: HashMap<SharedString, Image> = model
        .iter()
        .filter(|r| r.has_avatar)
        .map(|r| (r.login, r.avatar))
        .collect();
    let len = rows.len();
    for (idx, mut row) in rows.into_iter().enumerate() {
        if let Some(avatar) = had.get(&row.login) {
            row.avatar = avatar.clone();
            row.has_avatar = true;
        }
        if idx < model.row_count() {
            model.set_row_data(idx, row);
        } else {
            model.push(row);
        }
    }
    while model.row_count() > len {
        model.remove(model.row_count() - 1);
    }
}

fn emote_source_info(url: &str) -> (&'static str, i32) {
    match sb_twitch::emote_provider_from_url(url) {
        "Twitch" => ("Twitch", 2),
        "7TV" => ("7TV", 3),
        "BetterTTV" => ("BetterTTV", 4),
        "FrankerFaceZ" => ("FrankerFaceZ", 5),
        _ => ("Twitch", 2),
    }
}

fn picker_list(channel_id: &str, user: &[UserEmote], third_party: &EmoteMap) -> Vec<PickerEmote> {
    let mut seen = HashSet::new();
    let mut all: Vec<PickerEmote> = Vec::new();
    for e in user {
        if seen.insert(e.name.clone()) {
            let (source, source_id) = emote_source_info(&e.url);
            let group = if e.owner_id == channel_id { 1 } else { 2 };
            let owner = if e.owner_id == channel_id {
                "Kanal".to_string()
            } else if e.owner_id.is_empty() || e.owner_id == "0" {
                "Globala".to_string()
            } else {
                format!("Kanal #{}", e.owner_id)
            };
            let locked = e.emote_type.eq_ignore_ascii_case("locked");
            all.push(PickerEmote {
                name: e.name.clone(),
                url: e.url.clone(),
                group,
                owner,
                source,
                source_id,
                locked,
            });
        }
    }
    for (name, url) in third_party.iter() {
        if seen.insert(name.to_string()) {
            let (source, source_id) = emote_source_info(url);
            all.push(PickerEmote {
                name: name.to_string(),
                url: url.to_string(),
                group: 1,
                owner: source.to_string(),
                source,
                source_id,
                locked: false,
            });
        }
    }
    all.sort_by_cached_key(|e| (e.group, e.owner.to_lowercase(), e.name.to_lowercase()));
    all.truncate(EMOTE_LIST_MAX);
    all
}

fn filter_emotes(
    all: &[PickerEmote],
    query: &str,
    group: i32,
    source_filter: i32,
    frequent: &[String],
) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    if source_filter == 1 {
        let mut out = Vec::new();
        for name in frequent {
            if let Some((i, e)) = all.iter().enumerate().find(|(_, e)| &e.name == name)
                && (group == 0 || e.group == group)
                && (query.is_empty() || e.name.to_lowercase().contains(&query))
            {
                out.push(i);
            }
        }
        return out;
    }
    all.iter()
        .enumerate()
        .filter(|(_, e)| group == 0 || e.group == group)
        .filter(|(_, e)| source_filter < 2 || e.source_id == source_filter)
        .filter(|(_, e)| query.is_empty() || e.name.to_lowercase().contains(&query))
        .map(|(i, _)| i)
        .collect()
}

/// Kept as a clean hook for `web.rs`: login tabs use Twitch's regular sign-in page now
/// rather than an OAuth localhost redirect, so no navigation is cancelled.
pub fn take_redirect(_tab_id: i32, _url: &mut String) -> bool {
    false
}

/// The callbacks of the Twitch UI and the settings page that belong to the account.
pub fn wire_ui(ui: &MainWindow, window_id: u64) {
    use AccountEvent as E;
    let post = move |ev| crate::app::post_account_event_from_ui(window_id, ev);

    let shell = ui.global::<TwitchShell>();
    shell.on_login(move || post(E::Login));
    shell.on_logout(move || post(E::Logout));

    let login = ui.global::<TwitchLogin>();
    login.on_cancel(move || post(E::CancelLogin));
    login.on_open_verification(move || post(E::ShowLoginTab));

    let chat = ui.global::<TwitchChannel>();
    chat.on_toggle_following(move || post(E::ToggleFollowing));
    chat.on_send_chat(move |text| post(E::SendChat(text.to_string())));
    chat.on_begin_reply(move |id| post(E::BeginReply(id.to_string())));
    chat.on_cancel_reply(move || post(E::CancelReply));
    chat.on_emote_picker_toggled(move |open| post(E::EmotePicker(open)));
    chat.on_emote_search(move |query| post(E::EmoteSearch(query.to_string())));
    chat.on_emotes_visible(move |first, last| post(E::EmotesVisible(first, last)));

    shell.on_followed_more(move || post(E::SidebarMore(true)));
    shell.on_followed_less(move || post(E::SidebarMore(false)));
    ui.global::<TwitchHome>()
        .on_show_more_offline(move || post(E::OfflineMore));

    ui.on_twitch_login(move || post(E::Login));
    ui.on_twitch_logout(move || post(E::Logout));
    ui.on_twitch_logout_web(move || post(E::LogoutWeb));
}

impl TwitchAccount {
    /// Reads nothing until the first Twitch tab or the settings page opens.
    pub fn new(data_dir: PathBuf, read_only: bool) -> Rc<Self> {
        let test = std::env::var(TEST_SERVER_VAR)
            .ok()
            .and_then(|origin| Endpoints::loopback(origin.trim()));
        let legacy_file = data_dir.join(if test.is_some() {
            "twitch_account_test.bin"
        } else {
            "twitch_account.bin"
        });
        let web_file = data_dir.join(if test.is_some() {
            "twitch_web_test.bin"
        } else {
            "twitch_web.bin"
        });
        Rc::new(Self {
            windows: RefCell::new(Vec::new()),
            legacy_file,
            web_file,
            endpoints: test.unwrap_or_else(Endpoints::twitch),
            read_only,
            inner: RefCell::new(Inner::new()),
            sidebar: Rc::new(VecModel::default()),
            offline: Rc::new(VecModel::default()),
            emotes: Rc::new(VecModel::default()),
        })
    }

    pub fn register_window(
        &self,
        id: u64,
        ui: Weak<MainWindow>,
        twitch: RcWeak<TwitchController>,
    ) {
        if let Some(t) = twitch.upgrade() {
            t.set_account_image_sink(Box::new(|| {
                crate::app::post_account_event_from_bg(AccountEvent::ImagesReady);
            }));
            let web_auth = self.inner.borrow().session.as_ref().map(|s| {
                let device_id = s.saved.device_id.as_ref().map(|d| d.expose().to_string());
                (s.saved.token.clone(), s.saved.user_id.clone(), device_id)
            });
            if web_auth.is_some() {
                t.set_web_auth(web_auth);
            }
        }
        self.windows.borrow_mut().push(WindowTarget {
            id,
            ui: ui.clone(),
            twitch,
        });
        if let Some(ui) = ui.upgrade() {
            self.show_settings_state_for(&ui);
        }
    }

    pub fn unregister_window(&self, id: u64) {
        self.windows.borrow_mut().retain(|w| w.id != id);
        let close_picker = {
            let mut i = self.inner.borrow_mut();
            i.window_ui.remove(&id);
            i.picker.as_ref().is_some_and(|p| p.window_id == id)
        };
        if close_picker {
            self.close_picker();
        }
    }

    fn live_windows(&self) -> Vec<(u64, MainWindow, Rc<TwitchController>)> {
        self.windows
            .borrow()
            .iter()
            .filter_map(|w| Some((w.id, w.ui.upgrade()?, w.twitch.upgrade()?)))
            .collect()
    }

    fn live_window(&self, window_id: Option<u64>) -> Option<(u64, MainWindow, Rc<TwitchController>)> {
        let mut windows = self.live_windows();
        if let Some(id) = window_id
            && let Some(pos) = windows.iter().position(|(wid, _, _)| *wid == id)
        {
            return Some(windows.swap_remove(pos));
        }
        windows.into_iter().next()
    }

    fn any_live_models(&self) -> bool {
        self.inner.borrow().window_ui.values().any(|s| s.models_live)
    }

    fn has_any_integrity(&self) -> bool {
        self.live_windows()
            .into_iter()
            .any(|(_, _, t)| t.has_integrity())
    }

    fn any_client(&self) -> Option<TwitchClient> {
        self.live_windows()
            .into_iter()
            .find_map(|(_, _, t)| t.client())
            .or_else(|| self.inner.borrow().session.as_ref().map(|s| s.client.clone()))
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    pub fn handle(
        &self,
        event: AccountEvent,
        window_id: Option<u64>,
        active_tab: i32,
    ) -> Vec<AccountAction> {
        use AccountEvent as E;
        let mut actions = Vec::new();
        match event {
            E::Login => actions = self.login(window_id, active_tab),
            E::PollLoginCookies => {
                if let Some(epoch) = {
                    let mut i = self.inner.borrow_mut();
                    let epoch = i.epoch;
                    i.flow.as_mut().and_then(|f| {
                        (!f.completing
                            && !f.checking_existing
                            && f.login_tab.is_some()
                            && f.last_poll.elapsed() >= LOGIN_POLL_EVERY)
                            .then(|| {
                                f.last_poll = Instant::now();
                                epoch
                            })
                    })
                } {
                    actions.push(AccountAction::ReadWebSession { epoch });
                }
            }
            E::WebCookies { epoch, session } => {
                self.web_cookies(epoch, session, &mut actions)
            }
            E::WebAuthRejected => self.expire(),
            E::ToggleFollowing => self.toggle_following(window_id, &mut actions),
            E::IntegrityDone { ok } => self.integrity_done(ok),
            E::FollowDone {
                epoch,
                channel_id,
                result,
            } => self.follow_done(epoch, channel_id, result, &mut actions),
            E::CancelLogin => self.cancel_login(&mut actions),
            E::ShowLoginTab => {
                if let Some(tab) = self.inner.borrow().flow.as_ref().and_then(|f| f.login_tab) {
                    actions.push(AccountAction::ActivateTab(tab));
                }
            }
            E::Logout => self.logout(&mut actions),
            E::LogoutWeb => {
                self.logout(&mut actions);
                self.set_notice("Loggar ut från twitch.tv…");
                actions.push(AccountAction::ClearTwitchCookies);
            }
            E::SendChat(text) => self.send_chat(window_id, text),
            E::BeginReply(id) => self.begin_reply(window_id, &id),
            E::CancelReply => self.cancel_reply(window_id),
            E::EmotePicker(true) => self.open_picker(window_id),
            E::EmotePicker(false) => self.close_picker(),
            E::EmoteSearch(query) => self.search_emotes(query),
            E::EmotesVisible(first, last) => {
                if let Some(p) = self.inner.borrow_mut().picker.as_mut() {
                    p.visible = (first, last);
                }
                self.load_emote_images();
            }
            E::Script(command) => actions = self.script(&command, window_id, active_tab),
            E::LoginTabGone(tab_id) => self.login_tab_gone(tab_id),
            E::ImagesReady => self.load_images(),
            E::Loaded { epoch, web } => self.loaded(epoch, web),
            E::Completed { epoch, result } => self.completed(epoch, result, &mut actions),
            E::ProfileRefreshed { epoch, result } => self.profile_refreshed(epoch, result),
            E::Checked { epoch, result } => self.checked(epoch, result),
            E::Followed { epoch, result } => self.followed(epoch, result, &mut actions),
            E::Follows { epoch, result } => self.follows(epoch, result, &mut actions),
            E::SidebarMore(more) => {
                let mut i = self.inner.borrow_mut();
                let live = i.followed.len();
                i.sidebar_limit = if more {
                    more_sidebar_rows(i.sidebar_limit, live)
                } else {
                    SIDEBAR_FIRST
                };
                i.version += 1;
            }
            E::OfflineMore => {
                let mut i = self.inner.borrow_mut();
                i.offline_limit += OFFLINE_MORE;
                i.version += 1;
            }
            E::FollowingKnown {
                epoch,
                channel_id,
                result,
            } => self.following_known(epoch, channel_id, result),
            E::Sent {
                epoch,
                channel_id,
                text,
                reply,
                fresh,
                result,
            } => self.sent(epoch, &channel_id, &text, reply, fresh, result, &mut actions),
            E::UserEmotes {
                epoch,
                channel_id,
                result,
            } => self.user_emotes(epoch, &channel_id, result),
            E::Revoked { ok } => {
                if !ok && self.inner.borrow().session.is_none() {
                    self.set_notice(
                        "Utloggad här, men Twitch kunde inte nås för att återkalla inloggningen.",
                    );
                }
            }
        }
        self.sync();
        actions
    }

    pub fn sync(&self) {
        self.expire_old_flow();
        let should_poll_login = {
            let i = self.inner.borrow();
            i.flow.as_ref().is_some_and(|f| {
                !f.completing
                    && !f.checking_existing
                    && f.login_tab.is_some()
                    && f.last_poll.elapsed() >= LOGIN_POLL_EVERY
            })
        };
        if should_poll_login {
            crate::app::post_account_event_from_bg(AccountEvent::PollLoginCookies);
        }

        let windows = self.live_windows();
        let has_tabs = windows.iter().any(|(_, _, t)| t.has_any_tabs());
        let had_tabs = std::mem::replace(&mut self.inner.borrow_mut().had_tabs, has_tabs);
        if !has_tabs {
            if had_tabs {
                self.release();
            }
            return;
        }
        if !had_tabs {
            let stored = self.inner.borrow().stored;
            match stored {
                Stored::Unread => self.read(),
                _ => self.inner.borrow_mut().next_check = Instant::now(),
            }
        }
        let views: Vec<(u64, MainWindow, Rc<TwitchController>, AccountView)> = windows
            .into_iter()
            .map(|(id, ui, t)| {
                let view = t.account_view();
                (id, ui, t, view)
            })
            .collect();
        let any_visible = views.iter().any(|(_, _, _, v)| *v != AccountView::None);
        self.refresh_if_due(any_visible);
        for (id, ui, twitch, view) in &views {
            self.apply(*id, ui, twitch, view);
        }
    }

    fn refresh_if_due(&self, any_visible: bool) {
        let now = Instant::now();
        let check = {
            let i = self.inner.borrow();
            i.session.is_some() && !i.checking && now >= i.next_check
        };
        if check {
            self.check();
        }
        if !any_visible {
            return;
        }
        let (live, follows) = {
            let mut i = self.inner.borrow_mut();
            let Some(client) = i.session.as_ref().map(|s| s.client.clone()) else {
                return;
            };
            let epoch = i.epoch;
            let live = !i.followed_busy && i.next_followed.is_none_or(|t| now >= t);
            if live {
                i.followed_busy = true;
                i.next_followed = Some(now + FOLLOWED_EVERY);
            }
            let follows = !i.follows_busy && i.next_follows.is_none_or(|t| now >= t);
            if follows {
                i.follows_busy = true;
                i.next_follows = Some(now + FOLLOWS_EVERY);
            }
            (
                live.then(|| (client.clone(), epoch)),
                follows.then_some((client, epoch)),
            )
        };
        if live.is_none() && follows.is_none() {
            return;
        }
        // The token a window has: the account's own client makes these requests.
        let integrity = || {
            self.live_windows()
                .into_iter()
                .find_map(|(_, _, t)| t.core_integrity())
        };
        if let Some((client, epoch)) = live {
            client.set_integrity(integrity());
            spawn_worker(move || AccountEvent::Followed {
                epoch,
                result: client.web_followed_live(),
            });
        }
        if let Some((client, epoch)) = follows {
            client.set_integrity(integrity());
            spawn_worker(move || AccountEvent::Follows {
                epoch,
                result: client.web_follows(),
            });
        }
    }

    // -----------------------------------------------------------------------
    // Loading, validating and dropping the session
    // -----------------------------------------------------------------------

    fn read(&self) {
        let epoch = {
            let mut i = self.inner.borrow_mut();
            if i.stored != Stored::Unread {
                return;
            }
            i.stored = Stored::Reading;
            i.epoch
        };
        let web_file = self.web_file.clone();
        spawn_worker(move || AccountEvent::Loaded {
            epoch,
            web: twitch_vault::load_web(&web_file),
        });
    }

    fn session_for(&self, saved: WebSaved) -> Session {
        let client = make_web_client(&self.endpoints, &saved);
        Session { saved, client }
    }

    fn push_web_auth(&self, saved: Option<&WebSaved>) {
        let payload = saved.map(|w| {
            let device_id = w.device_id.as_ref().map(|d| d.expose().to_string());
            (w.token.clone(), w.user_id.clone(), device_id)
        });
        for (_, _, twitch) in self.live_windows() {
            twitch.set_web_auth(payload.clone());
        }
    }

    fn loaded(&self, epoch: u64, web: Option<WebSaved>) {
        {
            let mut i = self.inner.borrow_mut();
            i.stored = Stored::Read;
            if epoch != i.epoch || i.session.is_some() {
                return;
            }
        }
        if let Some(saved) = web {
            let need_profile = saved.display_name.is_empty() || saved.login.is_empty();
            let session = self.session_for(saved.clone());
            let client = session.client.clone();
            {
                let mut i = self.inner.borrow_mut();
                i.session = Some(session);
                i.next_check = Instant::now();
            }
            self.push_web_auth(Some(&saved));
            for (_, _, t) in self.live_windows() {
                t.set_all_channels_follow_age(FollowAge::Unknown);
            }
            if need_profile {
                spawn_worker(move || AccountEvent::ProfileRefreshed {
                    epoch,
                    result: client.web_me().map(|me| ProfileInfo {
                        login: me.login,
                        display_name: me.display_name,
                        avatar_url: me.avatar_url,
                    }),
                });
            }
        }
        self.inner.borrow_mut().version += 1;
        self.show_settings_state();
    }

    fn profile_refreshed(&self, epoch: u64, result: Result<ProfileInfo, WebError>) {
        let Ok(profile) = result else {
            return;
        };
        let to_save = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            let saved = {
                let Some(session) = i.session.as_mut() else {
                    return;
                };
                session.saved.login = profile.login;
                session.saved.display_name = profile.display_name;
                session.saved.avatar_url = profile.avatar_url;
                session.saved.clone()
            };
            i.version += 1;
            saved
        };
        if !self.read_only {
            let _ = twitch_vault::save_web(&self.web_file, &to_save);
        }
        self.show_settings_state();
    }

    fn check(&self) {
        let job = {
            let mut i = self.inner.borrow_mut();
            let Some(saved) = i.session.as_ref().map(|s| &s.saved) else {
                return;
            };
            let token = saved.token.clone();
            i.checking = true;
            i.next_check = Instant::now() + VALIDATE_EVERY;
            (token, i.epoch)
        };
        let (token, epoch) = job;
        let endpoints = self.endpoints.clone();
        spawn_worker(move || AccountEvent::Checked {
            epoch,
            result: endpoints.validate(token.expose()),
        });
    }

    fn checked(&self, epoch: u64, result: Result<Validated, AuthError>) {
        let expired = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            i.checking = false;
            let Some(session) = i.session.as_ref() else {
                return;
            };
            match result {
                Ok(v) => v.user_id != session.saved.user_id,
                Err(AuthError::Invalid) => true,
                Err(_) => {
                    i.next_check = Instant::now() + VALIDATE_RETRY;
                    false
                }
            }
        };
        if expired {
            self.expire();
        }
    }

    fn delete_files(&self) {
        if !self.read_only {
            let _ = std::fs::remove_file(&self.web_file);
            let _ = std::fs::remove_file(&self.legacy_file);
        }
    }

    fn expire(&self) {
        {
            let mut i = self.inner.borrow_mut();
            if i.session.take().is_none() {
                return;
            }
            i.epoch += 1;
            i.forget_user_data();
        }
        self.delete_files();
        self.push_web_auth(None);
        self.close_picker();
        for (_, _, t) in self.live_windows() {
            t.set_all_channels_follow_age(FollowAge::LoggedOut);
        }
        if self
            .live_windows()
            .iter()
            .any(|(_, _, t)| t.account_view() != AccountView::None)
        {
            self.panel(TwitchLoginState::Error, MSG_EXPIRED);
        }
        self.set_notice(MSG_EXPIRED);
    }

    fn logout(&self, actions: &mut Vec<AccountAction>) {
        self.cancel_login(actions);
        let unread = {
            let i = self.inner.borrow();
            i.session.is_none() && i.stored != Stored::Read
        };
        let saved_disk = if unread {
            twitch_vault::load_web(&self.web_file)
        } else {
            None
        };
        let session_saved = {
            let mut i = self.inner.borrow_mut();
            i.stored = Stored::Read;
            i.epoch += 1;
            i.forget_user_data();
            i.drafts.clear();
            i.session.take().map(|s| s.saved)
        };
        if let Some(saved) = session_saved.or(saved_disk) {
            self.revoke(saved.token);
        }
        self.delete_files();
        self.push_web_auth(None);
        self.close_picker();
        for (_, _, t) in self.live_windows() {
            t.set_all_channels_follow_age(FollowAge::LoggedOut);
        }
        self.set_notice("Du är utloggad.");
    }

    fn revoke(&self, token: Secret) {
        let endpoints = self.endpoints.clone();
        spawn_worker(move || AccountEvent::Revoked {
            ok: endpoints.revoke(WEB_CLIENT_ID, token.expose()).is_ok(),
        });
    }

    fn release(&self) {
        {
            let mut i = self.inner.borrow_mut();
            i.followed = Vec::new();
            i.followed_loaded = false;
            i.followed_ok = false;
            i.next_followed = None;
            i.followed_error.clear();
            i.live_waits = false;
            i.follows_wait = false;
            i.sidebar_limit = SIDEBAR_FIRST;
            i.offline_limit = OFFLINE_FIRST;
            i.sidebar_urls = Vec::new();
            i.offline_urls = Vec::new();
            i.following.clear();
            i.follow_jobs.clear();
            i.follow_failed = None;
            i.drafts = HashMap::new();
            i.picker = None;
            i.window_ui.clear();
            i.version += 1;
        }
        self.sidebar.set_vec(Vec::new());
        self.offline.set_vec(Vec::new());
        self.emotes.set_vec(Vec::new());
        for (_, ui, twitch) in self.live_windows() {
            twitch.set_account_images(HashSet::new());
            let shell = ui.global::<TwitchShell>();
            shell.set_user_avatar(Image::default());
            shell.set_has_user_avatar(false);
            let chat = ui.global::<TwitchChannel>();
            chat.set_emote_picker_open(false);
            chat.set_chat_input(SharedString::default());
            chat.set_chat_error(SharedString::default());
            chat.set_reply_name(SharedString::default());
            chat.set_reply_text(SharedString::default());
        }
    }

    // -----------------------------------------------------------------------
    // Logging in (single unified twitch.tv web session)
    // -----------------------------------------------------------------------

    fn login(&self, window_id: Option<u64>, origin: i32) -> Vec<AccountAction> {
        {
            let i = self.inner.borrow();
            if i.session.is_some() {
                drop(i);
                self.panel(TwitchLoginState::LoggedOut, "");
                self.show_settings_state();
                return Vec::new();
            }
            if let Some(flow) = &i.flow {
                if flow.completing || flow.checking_existing {
                    return Vec::new();
                }
                if let Some(tab) = flow.login_tab {
                    return vec![AccountAction::ActivateTab(tab)];
                }
            }
        }
        let from_twitch = self
            .live_window(window_id)
            .is_some_and(|(_, _, t)| t.account_view() != AccountView::None);
        let epoch = {
            let mut i = self.inner.borrow_mut();
            i.flow = Some(Flow {
                started: Instant::now(),
                origin,
                from_twitch,
                login_tab: None,
                last_poll: Instant::now(),
                checking_existing: true,
                completing: false,
            });
            i.epoch
        };
        if from_twitch {
            self.panel(TwitchLoginState::Requesting, "Kontrollerar inloggning…");
        }
        self.set_notice("Kontrollerar om du redan är inloggad på twitch.tv…");
        vec![AccountAction::ReadWebSession { epoch }]
    }

    pub fn login_tab_opened(&self, tab_id: i32) {
        let mut i = self.inner.borrow_mut();
        if let Some(flow) = i.flow.as_mut() {
            flow.login_tab = Some(tab_id);
            flow.last_poll = Instant::now();
            twitch_login::with_guard(|g| g.bind(tab_id));
        }
    }

    fn web_cookies(
        &self,
        epoch: u64,
        cookies: Option<WebCookies>,
        actions: &mut Vec<AccountAction>,
    ) {
        let (checking_existing, completable, from_twitch, login_tab, origin) = {
            let i = self.inner.borrow();
            if epoch != i.epoch {
                return;
            }
            let Some(flow) = &i.flow else {
                return;
            };
            if flow.completing {
                return;
            }
            (
                flow.checking_existing,
                true,
                flow.from_twitch,
                flow.login_tab,
                flow.origin,
            )
        };
        if !completable {
            return;
        }
        match cookies {
            Some(cookies) => {
                if let Some(flow) = self.inner.borrow_mut().flow.as_mut() {
                    flow.checking_existing = false;
                    flow.completing = true;
                }
                if let Some(tab_id) = login_tab {
                    actions.push(AccountAction::CloseLoginTab {
                        tab_id,
                        return_to: Some(origin),
                    });
                }
                if from_twitch {
                    self.panel(TwitchLoginState::Requesting, "Slutför inloggningen…");
                }
                self.set_notice("Slutför inloggningen…");
                let endpoints = self.endpoints.clone();
                let file = (!self.read_only).then(|| self.web_file.clone());
                spawn_worker(move || AccountEvent::Completed {
                    epoch,
                    result: complete_web_login(&endpoints, cookies, file.as_deref()),
                });
            }
            None if checking_existing => {
                if let Some(flow) = self.inner.borrow_mut().flow.as_mut() {
                    flow.checking_existing = false;
                    flow.last_poll = Instant::now();
                }
                if from_twitch {
                    self.panel(TwitchLoginState::Waiting, MSG_LOGIN_TAB_WAIT);
                }
                self.set_notice(MSG_LOGIN_TAB_WAIT);
                actions.push(AccountAction::OpenLoginTab {
                    url: TWITCH_LOGIN_URL.to_string(),
                });
            }
            None => {}
        }
    }

    fn still_logged_in<'a>(&self, message: &'a str) -> &'a str {
        match self.inner.borrow().session {
            Some(_) => message.strip_suffix(MSG_NOT_LOGGED_IN).unwrap_or(message),
            None => message,
        }
    }

    fn fail(&self, from_twitch: bool, message: &str) {
        let message = self.still_logged_in(message);
        self.inner.borrow_mut().flow = None;
        if from_twitch {
            self.panel(TwitchLoginState::Error, message);
        }
        self.set_notice(message);
    }

    fn cancel_login(&self, actions: &mut Vec<AccountAction>) {
        let flow = self.inner.borrow_mut().flow.take();
        self.panel(TwitchLoginState::LoggedOut, "");
        let Some(flow) = flow else {
            return;
        };
        if flow.completing {
            let mut i = self.inner.borrow_mut();
            i.epoch += 1;
            i.forget_user_data();
        } else if let Some(tab_id) = flow.login_tab {
            actions.push(AccountAction::CloseLoginTab {
                tab_id,
                return_to: None,
            });
        }
        self.set_notice(self.still_logged_in(MSG_CANCELLED));
    }

    fn login_tab_gone(&self, tab_id: i32) {
        let from_twitch = match &self.inner.borrow().flow {
            Some(f) if f.login_tab == Some(tab_id) && !f.completing => f.from_twitch,
            _ => return,
        };
        self.fail(from_twitch, MSG_CANCELLED);
    }

    fn expire_old_flow(&self) {
        let from_twitch = match &self.inner.borrow().flow {
            Some(f) if !f.completing && f.started.elapsed() > twitch_login::STATE_LIFETIME => {
                f.from_twitch
            }
            _ => return,
        };
        self.fail(from_twitch, "Inloggningen tog för lång tid. Försök igen.");
    }

    fn completed(
        &self,
        epoch: u64,
        result: Result<Completed, String>,
        _actions: &mut Vec<AccountAction>,
    ) {
        if epoch != self.inner.borrow().epoch {
            if let Ok(done) = result {
                let kept = self.inner.borrow().session.as_ref().map(|s| s.saved.clone());
                match kept {
                    Some(kept) if !self.read_only => {
                        let _ = twitch_vault::save_web(&self.web_file, &kept);
                    }
                    Some(_) => {}
                    None => self.delete_files(),
                }
                self.revoke(done.saved.token);
            }
            return;
        }
        let from_twitch = match self.inner.borrow_mut().flow.take() {
            Some(flow) => flow.from_twitch,
            None => return,
        };
        match result {
            Ok(done) => {
                let saved = done.saved;
                let session = self.session_for(saved.clone());
                {
                    let mut i = self.inner.borrow_mut();
                    i.stored = Stored::Read;
                    i.epoch += 1;
                    i.forget_user_data();
                    i.session = Some(session);
                    i.next_check = Instant::now() + VALIDATE_EVERY;
                }
                self.push_web_auth(Some(&saved));
                for (_, _, t) in self.live_windows() {
                    t.set_all_channels_follow_age(FollowAge::Unknown);
                }
                if from_twitch {
                    self.panel(TwitchLoginState::LoggedIn, "");
                }
                self.set_notice(if done.stored {
                    ""
                } else {
                    "Inloggningen kunde inte sparas och gäller bara tills webbläsaren stängs."
                });
            }
            Err(message) => self.fail(from_twitch, &message),
        }
    }

    // -----------------------------------------------------------------------
    // Settings
    // -----------------------------------------------------------------------

    pub fn show_settings(&self) {
        self.read();
        for (_, ui, _) in self.live_windows() {
            ui.set_twitch_section_visible(true);
        }
        self.show_settings_state();
    }

    fn show_settings_state_for(&self, ui: &MainWindow) {
        let i = self.inner.borrow();
        let user = i.session.as_ref().map_or("", |s| {
            if !s.saved.display_name.is_empty() {
                s.saved.display_name.as_str()
            } else {
                s.saved.login.as_str()
            }
        });
        ui.set_twitch_user(user.into());
        ui.set_twitch_status(i.notice.as_str().into());
    }

    fn show_settings_state(&self) {
        for (_, ui, _) in self.live_windows() {
            self.show_settings_state_for(&ui);
        }
    }

    fn set_notice(&self, notice: &str) {
        self.inner.borrow_mut().notice = notice.to_string();
        self.show_settings_state();
    }

    pub fn web_cookies_cleared(&self, result: Result<u32, ()>) {
        self.set_notice(match result {
            Ok(_) => "Du är utloggad, även från twitch.tv på webbsidor.",
            Err(()) => {
                "Du är utloggad här. Kakorna för twitch.tv tas bort nästa gång en webbsida öppnas."
            }
        });
    }

    // -----------------------------------------------------------------------
    // What the Twitch pages show
    // -----------------------------------------------------------------------

    fn panel(&self, state: TwitchLoginState, message: &str) {
        for (_, ui, _) in self.live_windows() {
            let login = ui.global::<TwitchLogin>();
            login.set_message(message.into());
            login.set_state(state);
        }
    }

    fn apply(&self, window_id: u64, ui: &MainWindow, twitch: &TwitchController, view: &AccountView) {
        let shell = ui.global::<TwitchShell>();
        let (name, logged_in) = {
            let i = self.inner.borrow();
            match &i.session {
                Some(s) => {
                    let n = if !s.saved.display_name.is_empty() {
                        s.saved.display_name.clone()
                    } else {
                        s.saved.login.clone()
                    };
                    (n, true)
                }
                None => (String::new(), false),
            }
        };
        if shell.get_user_name().as_str() != name {
            shell.set_user_name(name.into());
            shell.set_has_user_avatar(false);
            shell.set_user_avatar(Image::default());
        }

        let visible = *view != AccountView::None;
        let following = matches!(view, AccountView::Following { .. });
        let (was_live, was_following) = {
            let mut i = self.inner.borrow_mut();
            let ws = i.window_ui.entry(window_id).or_default();
            (
                std::mem::replace(&mut ws.models_live, visible),
                std::mem::replace(&mut ws.following_view, following),
            )
        };
        if !visible {
            if was_live {
                self.switch_channel(window_id, ui, None);
                if let Some(ws) = self.inner.borrow_mut().window_ui.get_mut(&window_id) {
                    ws.sidebar_version = 0;
                }
                if !self.any_live_models() {
                    self.sidebar.set_vec(Vec::new());
                    self.offline.set_vec(Vec::new());
                }
                shell.set_has_user_avatar(false);
                shell.set_user_avatar(Image::default());
                twitch.set_account_images(HashSet::new());
            }
            return;
        }

        let rebuild = {
            let mut i = self.inner.borrow_mut();
            let version = i.version;
            let ws = i.window_ui.entry(window_id).or_default();
            let changed = ws.sidebar_version != version;
            ws.sidebar_version = version;
            changed
        };
        if rebuild || !was_live || following != was_following {
            self.rebuild_sidebar(ui);
        }

        if let AccountView::Following { fed } = view {
            let version = self.inner.borrow().version;
            if *fed != version {
                if *fed == 0 {
                    let mut i = self.inner.borrow_mut();
                    let stale = i
                        .next_followed
                        .is_some_and(|t| t < Instant::now() + FOLLOWED_EVERY / 6 * 5);
                    if stale && !i.followed_busy {
                        i.next_followed = None;
                    }
                }
                self.feed_following(twitch, version);
            }
        }

        let channel = match view {
            AccountView::Channel { tab_id, channel_id } if !channel_id.is_empty() => {
                Some((*tab_id, channel_id.clone()))
            }
            _ => None,
        };
        let prev_shown = self
            .inner
            .borrow()
            .window_ui
            .get(&window_id)
            .and_then(|ws| ws.shown.clone());
        if prev_shown != channel {
            self.switch_channel(window_id, ui, channel.clone());
        }
        let chat = ui.global::<TwitchChannel>();
        chat.set_chat_can_send(logged_in && channel.is_some());
        self.show_following(window_id, &chat, channel.map(|(_, id)| id));
    }

    fn feed_following(&self, twitch: &TwitchController, version: u64) {
        let (cards, loading, message) = {
            let i = self.inner.borrow();
            match &i.session {
                Some(_) => (
                    i.followed
                        .iter()
                        .take(FOLLOWING_VIEW_MAX)
                        .cloned()
                        .collect::<Vec<_>>(),
                    !i.followed_loaded,
                    // Shown above the last good list, which stays.
                    if i.followed_error.is_empty() {
                        i.follows_error.clone()
                    } else {
                        i.followed_error.clone()
                    },
                ),
                None => (Vec::new(), i.stored != Stored::Read, String::new()),
            }
        };
        twitch.feed_following(&cards, loading, &message, version);
    }

    /// Fills the sidebar and, while a Following view shows, its offline channels. Both
    /// models only hold the rows that are shown, so that only those get avatars.
    fn rebuild_sidebar(&self, ui: &MainWindow) {
        let shell = ui.global::<TwitchShell>();
        let home = ui.global::<TwitchHome>();
        shell.set_followed(ModelRc::from(Rc::clone(&self.sidebar)));
        home.set_offline(ModelRc::from(Rc::clone(&self.offline)));
        let (rows, total, offline_rows, offline_total) = {
            let mut i = self.inner.borrow_mut();
            let following = i.window_ui.values().any(|w| w.models_live && w.following_view);
            let offline = if i.followed_ok {
                offline_follows(&i.follows, &i.followed)
            } else {
                Vec::new()
            };
            let live = i.followed.len().min(SIDEBAR_MAX);
            let total = live + offline.len();
            let mut urls = Vec::new();
            let mut rows: Vec<SidebarChannel> = i
                .followed
                .iter()
                .take(SIDEBAR_MAX.min(i.sidebar_limit))
                .map(|c| {
                    urls.push(c.avatar_url.clone());
                    SidebarChannel {
                        title: c.title.as_str().into(),
                        game: crate::twitch_util::localize_category_sv(c.game.as_str()).into(),
                        viewers: format_short_sv(c.viewers).into(),
                        live: c.live,
                        ..channel_row(&c.login, &c.display_name)
                    }
                })
                .collect();
            for f in offline.iter().take(i.sidebar_limit.saturating_sub(rows.len())) {
                urls.push(f.avatar_url.clone());
                rows.push(channel_row(&f.login, &f.display_name));
            }
            let mut offline_urls = Vec::new();
            let shown = if following { i.offline_limit } else { 0 };
            let offline_rows: Vec<SidebarChannel> = offline
                .iter()
                .take(shown)
                .map(|f| {
                    offline_urls.push(f.avatar_url.clone());
                    channel_row(&f.login, &f.display_name)
                })
                .collect();
            let offline_total = offline.len();
            drop(offline);
            i.sidebar_urls = urls;
            i.offline_urls = offline_urls;
            (rows, total, offline_rows, offline_total)
        };
        shell.set_followed_total(total as i32);
        home.set_offline_more(offline_rows.len() < offline_total);
        set_rows(&self.sidebar, rows);
        set_rows(&self.offline, offline_rows);
        self.load_images();
    }

    fn load_images(&self) {
        if !self.any_live_models() {
            return;
        }
        let windows: Vec<(u64, MainWindow, Rc<TwitchController>)> = self
            .live_windows()
            .into_iter()
            .filter(|(id, _, _)| {
                self.inner
                    .borrow()
                    .window_ui
                    .get(id)
                    .is_some_and(|ws| ws.models_live)
            })
            .collect();
        let Some((_, _, first_twitch)) = windows.first() else {
            return;
        };
        let (avatars, offline_avatars, user_avatar) = {
            let i = self.inner.borrow();
            (
                i.sidebar_urls.clone(),
                i.offline_urls.clone(),
                i.session.as_ref().and_then(|s| s.saved.avatar_url.clone()),
            )
        };
        self.keep_images();
        for (model, urls) in [(&self.sidebar, avatars), (&self.offline, offline_avatars)] {
            for (idx, url) in urls.iter().enumerate() {
                let Some(url) = url else { continue };
                let Some(mut row) = model.row_data(idx) else {
                    continue;
                };
                if !row.has_avatar
                    && let Some(image) = first_twitch.sidebar_avatar_image(url)
                {
                    row.avatar = image;
                    row.has_avatar = true;
                    model.set_row_data(idx, row);
                }
            }
        }
        for (_, ui, twitch) in &windows {
            let shell = ui.global::<TwitchShell>();
            if !shell.get_has_user_avatar()
                && let Some(url) = &user_avatar
                && let Some(image) = twitch.sidebar_avatar_image(url)
            {
                shell.set_user_avatar(image);
                shell.set_has_user_avatar(true);
            }
        }
        self.load_emote_images();
    }

    fn keep_images(&self) {
        let i = self.inner.borrow();
        let mut keep: HashSet<String> = i
            .sidebar_urls
            .iter()
            .chain(&i.offline_urls)
            .filter_map(Clone::clone)
            .collect();
        keep.extend(i.session.as_ref().and_then(|s| s.saved.avatar_url.clone()));
        if let Some(p) = &i.picker {
            keep.extend(
                p.with_image
                    .iter()
                    .filter_map(|&row| p.shown.get(row))
                    .map(|&e| p.all[e].url.clone()),
            );
        }
        drop(i);
        for (id, _, twitch) in self.live_windows() {
            let live = self
                .inner
                .borrow()
                .window_ui
                .get(&id)
                .is_some_and(|ws| ws.models_live);
            twitch.set_account_images(if live { keep.clone() } else { HashSet::new() });
        }
    }

    fn followed(
        &self,
        epoch: u64,
        result: Result<Vec<StreamCard>, WebError>,
        actions: &mut Vec<AccountAction>,
    ) {
        {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            i.followed_busy = false;
            if let Ok(cards) = result {
                let changed = !i.followed_loaded
                    || !i.followed_ok
                    || !i.followed_error.is_empty()
                    || i.followed != cards;
                i.followed_loaded = true;
                i.followed_ok = true;
                i.followed_error.clear();
                if changed {
                    i.followed = cards;
                    i.version += 1;
                }
                return;
            }
        }
        if let Err(err) = result {
            self.fetch_failed(false, err, actions);
        }
    }

    fn follows(
        &self,
        epoch: u64,
        result: Result<Vec<WebFollow>, WebError>,
        actions: &mut Vec<AccountAction>,
    ) {
        {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            i.follows_busy = false;
            if let Ok(follows) = result {
                if i.follows != follows || !i.follows_error.is_empty() {
                    i.follows = follows;
                    i.follows_error.clear();
                    i.version += 1;
                }
                return;
            }
        }
        if let Err(err) = result {
            self.fetch_failed(true, err, actions);
        }
    }

    /// The live list (or, with `offline`, all follows) could not be fetched. The last good
    /// list stays.
    fn fetch_failed(&self, offline: bool, err: WebError, actions: &mut Vec<AccountAction>) {
        let message = match err {
            WebError::AuthRejected | WebError::NotLoggedIn => return self.expire(),
            WebError::IntegrityRequired => {
                let (next, login) = {
                    let mut i = self.inner.borrow_mut();
                    let waiting = i.live_waits || i.follows_wait;
                    let next = renewal(waiting, i.integrity_asked, Instant::now());
                    if next != Renewal::GiveUp {
                        if offline {
                            i.follows_wait = true;
                        } else {
                            i.live_waits = true;
                        }
                    }
                    if next == Renewal::Ask {
                        i.integrity_asked = Some(Instant::now());
                    }
                    let login = i.session.as_ref().map(|s| s.saved.login.clone());
                    (next, login.unwrap_or_default())
                };
                match next {
                    Renewal::Ask => {
                        for (_, _, t) in self.live_windows() {
                            t.forget_integrity();
                        }
                        actions.push(AccountAction::NeedIntegrity {
                            login,
                            clicked: false,
                        });
                        return;
                    }
                    Renewal::Wait => return,
                    Renewal::GiveUp => MSG_INTEGRITY.to_string(),
                }
            }
            WebError::Twitch(t) if !offline => t.user_message_sv(),
            WebError::Twitch(_) => MSG_FOLLOWS_FAILED.to_string(),
        };
        let mut i = self.inner.borrow_mut();
        if !offline {
            i.followed_loaded = true;
            i.followed_error = message;
        } else {
            i.next_follows = Some(Instant::now() + FOLLOWS_RETRY);
            i.follows_error = if message == MSG_INTEGRITY {
                MSG_FOLLOWS_FAILED.to_string()
            } else {
                message
            };
        }
        i.version += 1;
    }

    fn resolve_follow_age(inner: &Inner, channel_id: &str) -> FollowAge {
        let Some(session) = inner.session.as_ref() else {
            return FollowAge::LoggedOut;
        };
        if session.saved.user_id == channel_id {
            return FollowAge::FollowingSince(Some(0));
        }
        match inner.following.get(channel_id) {
            None => FollowAge::Unknown,
            Some((rec, _)) if !rec.following => FollowAge::NotFollowing,
            Some((rec, _)) => FollowAge::FollowingSince(rec.followed_at_secs),
        }
    }

    fn show_following(
        &self,
        window_id: u64,
        chat: &TwitchChannel<'_>,
        channel_id: Option<String>,
    ) {
        let (known, follow_age, target_channel_id, toggle, busy, failed, job) = {
            let mut i = self.inner.borrow_mut();
            let Some(channel_id) = channel_id else {
                drop(i);
                chat.set_following_known(false);
                chat.set_following(false);
                chat.set_follow_toggle(false);
                chat.set_following_busy(false);
                chat.set_follow_error(SharedString::default());
                return;
            };
            let models_live = i
                .window_ui
                .get(&window_id)
                .is_some_and(|ws| ws.models_live);
            let known = i.following.get(&channel_id).copied();
            let follow_age = Self::resolve_follow_age(&i, &channel_id);
            let due = known.is_none_or(|(_, at)| at.elapsed() >= FOLLOWING_EVERY)
                && !i.following_busy.contains(&channel_id);
            let job = match &i.session {
                Some(s) if due && models_live => {
                    let client = s.client.clone();
                    let epoch = i.epoch;
                    i.following_busy.insert(channel_id.clone());
                    Some((client, epoch, channel_id.clone()))
                }
                _ => None,
            };
            let shown = i
                .window_ui
                .get(&window_id)
                .and_then(|ws| ws.shown.as_ref().map(|(_, id)| id.clone()));
            let toggle = known.is_some() && i.session.is_some();
            let busy = shown.as_ref().is_some_and(|id| i.follow_jobs.contains_key(id));
            let failed = i.follow_failed.as_ref().is_some_and(|(id, at)| {
                Some(id) == shown.as_ref() && at.elapsed() < FOLLOW_ERROR_SHOWN
            });
            (known, follow_age, channel_id, toggle, busy, failed, job)
        };
        chat.set_follow_toggle(toggle);
        chat.set_following_busy(busy);
        chat.set_follow_error(if failed { MSG_FOLLOW_FAILED } else { "" }.into());
        chat.set_following_known(known.is_some());
        chat.set_following(known.is_some_and(|(rec, _)| rec.following));
        if let Some((_, _, twitch)) = self.live_window(Some(window_id)) {
            twitch.set_channel_follow_age(&target_channel_id, follow_age);
        }
        if let Some((client, epoch, channel_id)) = job {
            spawn_worker(move || AccountEvent::FollowingKnown {
                epoch,
                result: client.web_is_following(&channel_id),
                channel_id,
            });
        }
    }

    // -----------------------------------------------------------------------
    // Following as the web session
    // -----------------------------------------------------------------------

    fn toggle_following(&self, window_id: Option<u64>, actions: &mut Vec<AccountAction>) {
        let Some((wid, _, twitch)) = self.live_window(window_id) else {
            return;
        };
        let Some((tab_id, channel_id)) = self
            .inner
            .borrow()
            .window_ui
            .get(&wid)
            .and_then(|ws| ws.shown.clone())
        else {
            return;
        };
        let Some(login) = twitch.channel_login(tab_id) else {
            return;
        };
        {
            let mut i = self.inner.borrow_mut();
            let Some(&(rec, _)) = i.following.get(&channel_id) else {
                return;
            };
            if i.session.is_none() || i.follow_jobs.contains_key(&channel_id) {
                return;
            }
            i.follow_failed = None;
            i.follow_jobs.insert(
                channel_id.clone(),
                FollowJob {
                    login,
                    follow: !rec.following,
                    waiting: true,
                    fresh: false,
                },
            );
        }
        for (_, _, t) in self.live_windows() {
            t.set_following_busy(&channel_id, true);
        }
        if self.has_any_integrity() {
            self.send_follow(&channel_id);
        } else {
            self.ask_integrity(&channel_id, actions);
        }
    }

    fn ask_integrity(&self, channel_id: &str, actions: &mut Vec<AccountAction>) {
        if let Some(job) = self.inner.borrow().follow_jobs.get(channel_id) {
            actions.push(AccountAction::NeedIntegrity {
                login: job.login.clone(),
                clicked: true,
            });
        }
    }

    fn send_follow(&self, channel_id: &str) {
        let client = self.any_client();
        let job = {
            let mut i = self.inner.borrow_mut();
            let epoch = i.epoch;
            i.follow_jobs.get_mut(channel_id).map(|job| {
                job.waiting = false;
                (epoch, job.follow)
            })
        };
        let Some((epoch, follow)) = job else {
            return;
        };
        let Some(client) = client else {
            self.end_follow(channel_id, false);
            return;
        };
        let channel_id = channel_id.to_string();
        spawn_worker(move || AccountEvent::FollowDone {
            epoch,
            result: client.set_following(&channel_id, follow),
            channel_id,
        });
    }

    fn integrity_done(&self, ok: bool) {
        let waiting: Vec<String> = self
            .inner
            .borrow()
            .follow_jobs
            .iter()
            .filter(|(_, job)| job.waiting)
            .map(|(id, _)| id.clone())
            .collect();
        for channel_id in waiting {
            if ok && self.has_any_integrity() {
                if let Some(job) = self.inner.borrow_mut().follow_jobs.get_mut(&channel_id) {
                    job.fresh = true;
                }
                self.send_follow(&channel_id);
            } else {
                self.end_follow(&channel_id, false);
            }
        }

        // Fetch again what Twitch wanted a fresh token for.
        let (live, follows) = {
            let mut i = self.inner.borrow_mut();
            (
                std::mem::take(&mut i.live_waits),
                std::mem::take(&mut i.follows_wait),
            )
        };
        if ok && self.has_any_integrity() {
            let mut i = self.inner.borrow_mut();
            if live {
                i.next_followed = None;
            }
            if follows {
                i.next_follows = None;
            }
        } else {
            let mut i = self.inner.borrow_mut();
            if live {
                i.followed_loaded = true;
                i.followed_error = MSG_INTEGRITY.to_string();
                i.version += 1;
            }
            if follows {
                i.next_follows = Some(Instant::now() + FOLLOWS_RETRY);
                i.follows_error = MSG_FOLLOWS_FAILED.to_string();
                i.version += 1;
            }
        }

        // Resume any pending chat message that waited for a fresh integrity token.
        let pending_chat = {
            let mut i = self.inner.borrow_mut();
            if i.pending_chat.as_ref().is_some_and(|p| p.waiting) {
                i.pending_chat.take()
            } else {
                None
            }
        };
        if let Some(p) = pending_chat {
            if ok && self.has_any_integrity() {
                self.dispatch_chat(p.window_id, p.channel_id, p.login, p.text, p.reply, true);
            } else {
                let epoch = self.inner.borrow().epoch;
                let mut ignored = Vec::new();
                self.sent(
                    epoch,
                    &p.channel_id,
                    &p.text,
                    p.reply,
                    true,
                    Err(WebChatError::Web(WebError::IntegrityRequired)),
                    &mut ignored,
                );
            }
        }
    }

    fn end_follow(&self, channel_id: &str, ok: bool) {
        let updated_age = {
            let mut i = self.inner.borrow_mut();
            let Some(job) = i.follow_jobs.remove(channel_id) else {
                return;
            };
            if ok {
                let rec = FollowRecord {
                    following: job.follow,
                    followed_at_secs: job.follow.then(now_unix),
                };
                i.following
                    .insert(channel_id.to_string(), (rec, Instant::now()));
                i.next_followed = None;
                i.next_follows = None;
                if !job.follow {
                    i.follows.retain(|f| !f.login.eq_ignore_ascii_case(&job.login));
                    i.version += 1;
                }
                Some(Self::resolve_follow_age(&i, channel_id))
            } else {
                i.follow_failed = Some((channel_id.to_string(), Instant::now()));
                None
            }
        };
        for (_, _, t) in self.live_windows() {
            t.set_following_busy(channel_id, false);
            if let Some(age) = updated_age {
                t.set_channel_follow_age(channel_id, age);
            }
        }
    }

    fn follow_done(
        &self,
        epoch: u64,
        channel_id: String,
        result: Result<(), WebError>,
        actions: &mut Vec<AccountAction>,
    ) {
        let fresh = {
            let i = self.inner.borrow();
            match i.follow_jobs.get(&channel_id) {
                Some(job) if epoch == i.epoch && !job.waiting => job.fresh,
                _ => return,
            }
        };
        match result {
            Ok(()) => self.end_follow(&channel_id, true),
            Err(WebError::AuthRejected | WebError::NotLoggedIn) => {
                self.end_follow(&channel_id, false);
                self.expire();
            }
            Err(WebError::IntegrityRequired) => {
                for (_, _, t) in self.live_windows() {
                    t.forget_integrity();
                }
                if fresh {
                    self.end_follow(&channel_id, false);
                } else {
                    if let Some(job) = self.inner.borrow_mut().follow_jobs.get_mut(&channel_id) {
                        job.waiting = true;
                    }
                    self.ask_integrity(&channel_id, actions);
                }
            }
            Err(_) => self.end_follow(&channel_id, false),
        }
    }

    fn following_known(
        &self,
        epoch: u64,
        channel_id: String,
        result: Result<Option<String>, WebError>,
    ) {
        let (expired, updated_age) = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            match result {
                Ok(followed_at) => {
                    i.following_busy.remove(&channel_id);
                    let age = if !i.follow_jobs.contains_key(&channel_id) {
                        let rec = FollowRecord {
                            following: followed_at.is_some(),
                            followed_at_secs: followed_at
                                .as_deref()
                                .and_then(parse_rfc3339_utc_secs),
                        };
                        i.following
                            .insert(channel_id.clone(), (rec, Instant::now()));
                        Some(Self::resolve_follow_age(&i, &channel_id))
                    } else {
                        None
                    };
                    (false, age)
                }
                Err(WebError::AuthRejected | WebError::NotLoggedIn) => (true, None),
                Err(_) => (false, None),
            }
        };
        if let Some(age) = updated_age {
            for (_, _, t) in self.live_windows() {
                t.set_channel_follow_age(&channel_id, age);
            }
        }
        if expired {
            self.expire();
        }
    }

    // -----------------------------------------------------------------------
    // Chat
    // -----------------------------------------------------------------------

    pub fn put_away_chat(&self, window_id: u64, tab_id: i32) {
        let shown = self
            .inner
            .borrow()
            .window_ui
            .get(&window_id)
            .and_then(|ws| ws.shown.as_ref().map(|(tab, _)| *tab));
        if shown == Some(tab_id)
            && let Some((window_id, ui, _)) = self.live_window(Some(window_id))
        {
            self.switch_channel(window_id, &ui, None);
        }
    }

    fn switch_channel(&self, window_id: u64, ui: &MainWindow, to: Option<(i32, String)>) {
        let chat = ui.global::<TwitchChannel>();
        if self
            .inner
            .borrow()
            .picker
            .as_ref()
            .is_some_and(|p| p.window_id == window_id)
        {
            self.close_picker();
        }
        let mut i = self.inner.borrow_mut();
        let old = i
            .window_ui
            .entry(window_id)
            .or_default()
            .shown
            .take();
        if let Some((_, old)) = old {
            let input = chat.get_chat_input().to_string();
            let error = chat.get_chat_error().to_string();
            let draft = i.drafts.entry(old).or_default();
            draft.input = input;
            draft.error = error;
        }
        i.window_ui.entry(window_id).or_default().shown = to.clone();
        let (input, reply, error, sending) = match &to {
            Some((_, id)) => {
                let draft = i.drafts.entry(id.clone()).or_default();
                let parts = (draft.input.clone(), draft.reply.clone(), draft.error.clone());
                (parts.0, parts.1, parts.2, i.sending.as_ref() == Some(id))
            }
            None => (String::new(), None, String::new(), false),
        };
        drop(i);
        chat.set_chat_input(input.into());
        chat.set_chat_error(error.into());
        chat.set_chat_sending(sending);
        let (name, text) = reply.map_or_else(Default::default, |(_, n, t)| (n, t));
        chat.set_reply_name(name.into());
        chat.set_reply_text(text.into());
    }

    fn send_chat(&self, window_id: Option<u64>, text: String) {
        let Some((wid, _ui, twitch)) = self.live_window(window_id) else {
            return;
        };
        let Some((tab_id, channel_id)) = self
            .inner
            .borrow()
            .window_ui
            .get(&wid)
            .and_then(|ws| ws.shown.clone())
        else {
            return;
        };
        if self.inner.borrow().sending.is_some() || text.trim().is_empty() {
            return;
        }
        let login = twitch.channel_login(tab_id).unwrap_or_default();
        let reply = self
            .inner
            .borrow_mut()
            .drafts
            .entry(channel_id.clone())
            .or_default()
            .reply
            .as_ref()
            .map(|(id, _, _)| id.clone());
        self.dispatch_chat(Some(wid), channel_id, login, text, reply, false);
    }

    fn dispatch_chat(
        &self,
        window_id: Option<u64>,
        channel_id: String,
        login: String,
        text: String,
        reply: Option<String>,
        fresh: bool,
    ) {
        let Some(client) = self.any_client() else {
            return;
        };
        let epoch = {
            let mut i = self.inner.borrow_mut();
            let draft = i.drafts.entry(channel_id.clone()).or_default();
            draft.input = text.clone();
            draft.error.clear();
            i.sending = Some(channel_id.clone());
            i.pending_chat = Some(PendingChat {
                window_id,
                channel_id: channel_id.clone(),
                login,
                text: text.clone(),
                reply: reply.clone(),
                waiting: false,
            });
            i.epoch
        };
        if let Some((_, ui, _)) = self.live_window(window_id) {
            let chat = ui.global::<TwitchChannel>();
            chat.set_chat_error(SharedString::default());
            chat.set_chat_sending(true);
        }
        spawn_worker(move || AccountEvent::Sent {
            epoch,
            result: client.web_send_chat(&channel_id, &text, reply.as_deref()),
            channel_id,
            text,
            reply,
            fresh,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn sent(
        &self,
        epoch: u64,
        channel_id: &str,
        text: &str,
        _reply: Option<String>,
        fresh: bool,
        result: Result<(), WebChatError>,
        actions: &mut Vec<AccountAction>,
    ) {
        if matches!(result, Err(WebChatError::Web(WebError::IntegrityRequired))) && !fresh {
            for (_, _, t) in self.live_windows() {
                t.forget_integrity();
            }
            let login = {
                let mut i = self.inner.borrow_mut();
                if epoch != i.epoch {
                    return;
                }
                i.pending_chat.as_mut().map(|p| {
                    p.waiting = true;
                    p.login.clone()
                })
            };
            if let Some(login) = login
                && !login.is_empty()
            {
                actions.push(AccountAction::NeedIntegrity {
                    login,
                    clicked: true,
                });
                return;
            }
        }

        let affected_windows: Vec<u64> = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            i.sending = None;
            i.pending_chat = None;
            i.window_ui
                .iter()
                .filter(|(_, ws)| ws.shown.as_ref().is_some_and(|(_, id)| id == channel_id))
                .map(|(&wid, _)| wid)
                .collect()
        };
        let expired = matches!(
            result,
            Err(WebChatError::Web(WebError::AuthRejected | WebError::NotLoggedIn))
        );
        {
            let mut i = self.inner.borrow_mut();
            let draft = i.drafts.entry(channel_id.to_string()).or_default();
            match &result {
                Ok(()) => {
                    draft.reply = None;
                    draft.error.clear();
                    if draft.input == text {
                        draft.input.clear();
                    }
                }
                Err(err) => draft.error = err.user_message_sv(),
            }
        }
        for (wid, ui, _) in self.live_windows() {
            if !affected_windows.contains(&wid) {
                continue;
            }
            let chat = ui.global::<TwitchChannel>();
            chat.set_chat_sending(false);
            match &result {
                Ok(()) => {
                    if chat.get_chat_input().as_str() == text {
                        chat.set_chat_input(SharedString::default());
                    }
                    chat.set_reply_name(SharedString::default());
                    chat.set_reply_text(SharedString::default());
                }
                Err(err) => chat.set_chat_error(err.user_message_sv().into()),
            }
        }
        if expired {
            self.expire();
        }
    }

    fn begin_reply(&self, window_id: Option<u64>, message_id: &str) {
        let Some((wid, ui, twitch)) = self.live_window(window_id) else {
            return;
        };
        let Some((tab_id, channel_id)) = self
            .inner
            .borrow()
            .window_ui
            .get(&wid)
            .and_then(|ws| ws.shown.clone())
        else {
            return;
        };
        let Some((name, text)) = twitch.reply_preview(tab_id, message_id) else {
            return;
        };
        let chat = ui.global::<TwitchChannel>();
        chat.set_reply_name(name.as_str().into());
        chat.set_reply_text(text.as_str().into());
        self.inner
            .borrow_mut()
            .drafts
            .entry(channel_id)
            .or_default()
            .reply = Some((message_id.to_string(), name, text));
    }

    fn cancel_reply(&self, window_id: Option<u64>) {
        let Some((wid, ui, _)) = self.live_window(window_id) else {
            return;
        };
        {
            let mut i = self.inner.borrow_mut();
            if let Some((_, channel_id)) = i
                .window_ui
                .get(&wid)
                .and_then(|ws| ws.shown.clone())
            {
                i.drafts.entry(channel_id).or_default().reply = None;
            }
        }
        let chat = ui.global::<TwitchChannel>();
        chat.set_reply_name(SharedString::default());
        chat.set_reply_text(SharedString::default());
    }

    // -----------------------------------------------------------------------
    // Emote picker
    // -----------------------------------------------------------------------

    fn open_picker(&self, window_id: Option<u64>) {
        let Some((wid, ui, twitch)) = self.live_window(window_id) else {
            return;
        };
        let Some((tab_id, channel_id)) = self
            .inner
            .borrow()
            .window_ui
            .get(&wid)
            .and_then(|ws| ws.shown.clone())
        else {
            return;
        };
        if self
            .inner
            .borrow()
            .picker
            .as_ref()
            .is_some_and(|p| p.window_id != wid)
        {
            self.close_picker();
        }
        let third_party = twitch.third_party_emotes(tab_id);
        let (client, epoch) = {
            let mut i = self.inner.borrow_mut();
            let Some(client) = i.session.as_ref().map(|s| s.client.clone()) else {
                return;
            };
            i.picker = Some(Picker {
                window_id: wid,
                channel_id: channel_id.clone(),
                all: picker_list(&channel_id, &[], &third_party),
                third_party,
                shown: Vec::new(),
                query: String::new(),
                visible: (0, 79),
                with_image: HashSet::new(),
            });
            (client, i.epoch)
        };
        let chat = ui.global::<TwitchChannel>();
        chat.set_emote_query(SharedString::default());
        chat.set_emotes(ModelRc::from(Rc::clone(&self.emotes)));
        self.fill_picker();
        spawn_worker(move || AccountEvent::UserEmotes {
            epoch,
            result: client.web_user_emotes(Some(&channel_id)),
            channel_id,
        });
    }

    fn close_picker(&self) {
        let picker = self.inner.borrow_mut().picker.take();
        for (_, ui, _) in self.live_windows() {
            ui.global::<TwitchChannel>().set_emote_picker_open(false);
        }
        if picker.is_some() {
            self.emotes.set_vec(Vec::new());
            self.keep_images();
            for (_, _, twitch) in self.live_windows() {
                twitch.drop_unused_images();
            }
        }
    }

    fn user_emotes(
        &self,
        epoch: u64,
        channel_id: &str,
        result: Result<Vec<UserEmote>, WebError>,
    ) {
        if epoch != self.inner.borrow().epoch {
            return;
        }
        match result {
            Ok(user) => {
                let mut i = self.inner.borrow_mut();
                match i.picker.as_mut() {
                    Some(p) if p.channel_id == channel_id => {
                        p.all = picker_list(channel_id, &user, &p.third_party);
                    }
                    _ => return,
                }
                drop(i);
                self.fill_picker();
            }
            Err(WebError::AuthRejected | WebError::NotLoggedIn) => self.expire(),
            Err(_) => {
                let wid = self.inner.borrow().picker.as_ref().map(|p| p.window_id);
                if let Some((_, ui, _)) = self.live_window(wid) {
                    ui.global::<TwitchChannel>()
                        .set_chat_error("Kunde inte hämta emotes.".into());
                }
            }
        }
    }

    fn search_emotes(&self, query: String) {
        if let Some(p) = self.inner.borrow_mut().picker.as_mut() {
            p.query = query;
        }
        self.fill_picker();
    }

    fn fill_picker(&self) {
        let wid = self.inner.borrow().picker.as_ref().map(|p| p.window_id);
        let Some((_, ui, _)) = self.live_window(wid) else {
            return;
        };
        let tc = ui.global::<TwitchChannel>();
        let group = tc.get_emote_group();
        let source_filter = tc.get_emote_source();
        let frequent = if source_filter == 1 {
            crate::twitch_util::TwitchSettings::load(
                &crate::memory::app_data_dir().join("twitch-settings.json"),
            )
            .frequent_emotes
        } else {
            Vec::new()
        };
        let rows: Vec<EmoteItem> = {
            let mut i = self.inner.borrow_mut();
            let Some(p) = i.picker.as_mut() else {
                return;
            };
            p.shown = filter_emotes(&p.all, &p.query, group, source_filter, &frequent);
            p.with_image.clear();
            p.shown
                .iter()
                .map(|&e| {
                    let em = &p.all[e];
                    EmoteItem {
                        name: em.name.as_str().into(),
                        image: Image::default(),
                        has_image: false,
                        owner: em.owner.as_str().into(),
                        source: em.source.into(),
                        locked: em.locked,
                    }
                })
                .collect()
        };
        self.emotes.set_vec(rows);
        self.load_emote_images();
    }

    fn load_emote_images(&self) {
        let (wid, drop_rows, want) = {
            let mut i = self.inner.borrow_mut();
            let Some(p) = i.picker.as_mut() else {
                return;
            };
            let len = p.shown.len() as i32;
            let first = p.visible.0.clamp(0, (len - 1).max(0));
            let last = p
                .visible
                .1
                .min(first + EMOTE_IMAGES_MAX - 1)
                .min(len - 1);
            let range = first as usize..(last + 1).max(first) as usize;
            let drop_rows: Vec<usize> = p
                .with_image
                .iter()
                .copied()
                .filter(|row| !range.contains(row))
                .collect();
            for row in &drop_rows {
                p.with_image.remove(row);
            }
            let want: Vec<(usize, String)> = range
                .filter(|row| !p.with_image.contains(row))
                .filter_map(|row| Some((row, p.all[*p.shown.get(row)?].url.clone())))
                .collect();
            (p.window_id, drop_rows, want)
        };
        let Some((_, _, twitch)) = self.live_window(Some(wid)) else {
            return;
        };
        for row in drop_rows {
            if let Some(mut item) = self.emotes.row_data(row) {
                item.image = Image::default();
                item.has_image = false;
                self.emotes.set_row_data(row, item);
            }
        }
        let mut got = Vec::new();
        for (row, url) in want {
            if let Some(image) = twitch.account_image(&url, EMOTE_DIM)
                && let Some(mut item) = self.emotes.row_data(row)
            {
                item.image = image;
                item.has_image = true;
                self.emotes.set_row_data(row, item);
                got.push(row);
            }
        }
        if !got.is_empty() {
            if let Some(p) = self.inner.borrow_mut().picker.as_mut() {
                p.with_image.extend(got);
            }
            self.keep_images();
        }
    }

    // -----------------------------------------------------------------------
    // Test automation
    // -----------------------------------------------------------------------

    fn script(&self, command: &str, window_id: Option<u64>, active_tab: i32) -> Vec<AccountAction> {
        use AccountEvent as E;
        let (verb, arg) = command.split_once(' ').unwrap_or((command, ""));
        let live = self.live_window(window_id);
        let chat = live.as_ref().map(|(_, ui, _)| ui.global::<TwitchChannel>());
        let event = match verb {
            "login" => E::Login,
            "cancel" => E::CancelLogin,
            "show-login-tab" => E::ShowLoginTab,
            "logout" => E::Logout,
            "logout-web" => E::LogoutWeb,
            "web-rejected" => E::WebAuthRejected,
            "send" => {
                if let Some(chat) = &chat {
                    chat.set_chat_input(arg.into());
                }
                E::SendChat(arg.to_string())
            }
            "type" => {
                if let Some(chat) = &chat {
                    chat.set_chat_input(arg.into());
                }
                return Vec::new();
            }
            "reply" => {
                let back = arg.parse().unwrap_or(0);
                let Some((_, _, twitch)) = live.as_ref() else {
                    return Vec::new();
                };
                match twitch.recent_message_id(active_tab, back) {
                    Some(id) => E::BeginReply(id),
                    None => return Vec::new(),
                }
            }
            "cancel-reply" => E::CancelReply,
            "emotes" => {
                if let Some(chat) = &chat {
                    chat.set_emote_picker_open(arg == "on");
                }
                E::EmotePicker(arg == "on")
            }
            "emote-search" => E::EmoteSearch(arg.to_string()),
            "emote-group" => {
                if let Some(chat) = &chat {
                    chat.set_emote_group(arg.parse().unwrap_or(0));
                }
                let query = chat.map(|c| c.get_emote_query().to_string());
                E::EmoteSearch(query.unwrap_or_default())
            }
            "emotes-visible" => {
                let mut parts = arg.split(' ').map(|p| p.parse().unwrap_or(0));
                E::EmotesVisible(parts.next().unwrap_or(0), parts.next().unwrap_or(0))
            }
            _ => return Vec::new(),
        };
        self.handle(event, window_id, active_tab)
    }

    pub fn dump_json(&self, window_id: Option<u64>) -> serde_json::Value {
        let live = self.live_window(window_id);
        let ui = live.as_ref().map(|(_, ui, _)| ui);
        let chat = ui.map(|ui| ui.global::<TwitchChannel>());
        let panel = ui.map(|ui| ui.global::<TwitchLogin>());
        let i = self.inner.borrow();
        serde_json::json!({
            "stored": format!("{:?}", i.stored),
            "logged_in": i.session.as_ref().map(|s| s.saved.login.clone()),
            "web_session": i.session.is_some(),
            "flow": match &i.flow {
                None => "none",
                Some(f) if f.completing => "completing",
                Some(f) if f.checking_existing => "checking",
                Some(_) => "waiting",
            },
            "notice": i.notice,
            "panel": panel.as_ref().map(|p| format!("{:?}", p.get_state())),
            "panel_message": panel.as_ref().map(|p| p.get_message().to_string()),
            "followed": i.followed.len(),
            "sidebar_rows": self.sidebar.row_count(),
            "follows": i.follows.len(),
            "offline_rows": self.offline.row_count(),
            "sidebar_avatars": (0..self.sidebar.row_count())
                .filter(|&r| self.sidebar.row_data(r).is_some_and(|row| row.has_avatar))
                .count(),
            "chat_can_send": chat.as_ref().map(|c| c.get_chat_can_send()),
            "chat_sending": chat.as_ref().map(|c| c.get_chat_sending()),
            "chat_input": chat.as_ref().map(|c| c.get_chat_input().to_string()),
            "chat_error": chat.as_ref().map(|c| c.get_chat_error().to_string()),
            "reply_name": chat.as_ref().map(|c| c.get_reply_name().to_string()),
            "following_known": chat.as_ref().map(|c| c.get_following_known()),
            "following": chat.as_ref().map(|c| c.get_following()),
            "emotes": self.emotes.row_count(),
            "emote_images": i.picker.as_ref().map_or(0, |p| p.with_image.len()),
        })
    }
}

// ---------------------------------------------------------------------------
// twitch.tv cookies of the web pages
// ---------------------------------------------------------------------------

fn is_twitch_cookie_domain(domain: &str) -> bool {
    let host = domain.strip_prefix('.').unwrap_or(domain).to_ascii_lowercase();
    host == "twitch.tv" || host.ends_with(".twitch.tv")
}

fn valid_web_token(value: &str) -> bool {
    (20..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn valid_device_id(value: &str) -> bool {
    (1..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

/// Reads the web session of twitch.tv from the profile of `webview`. Only `auth-token` and
/// `unique_id` are inspected.
pub fn read_web_session(
    webview: &ICoreWebView2,
    done: impl FnOnce(Option<WebCookies>) + 'static,
) -> Result<(), ()> {
    let manager = webview
        .cast::<ICoreWebView2_2>()
        .and_then(|w| unsafe { w.CookieManager() })
        .map_err(|_| ())?;
    let handler = GetCookiesCompletedHandler::create(Box::new(move |result, list| {
        let (mut token, mut device_id) = (None, None);
        if let (Ok(()), Some(list)) = (result, list) {
            let mut count = 0u32;
            unsafe {
                let _ = list.Count(&mut count);
                for index in 0..count {
                    let Ok(cookie) = list.GetValueAtIndex(index) else {
                        continue;
                    };
                    let mut domain = PWSTR::null();
                    if cookie.Domain(&mut domain).is_err()
                        || !is_twitch_cookie_domain(&webview2_com::take_pwstr(domain))
                    {
                        continue;
                    }
                    let mut name = PWSTR::null();
                    if cookie.Name(&mut name).is_err() {
                        continue;
                    }
                    let (slot, valid): (&mut Option<Secret>, fn(&str) -> bool) =
                        match webview2_com::take_pwstr(name).as_str() {
                            "auth-token" => (&mut token, valid_web_token),
                            "unique_id" => (&mut device_id, valid_device_id),
                            _ => continue,
                        };
                    let mut value = PWSTR::null();
                    if cookie.Value(&mut value).is_err() {
                        continue;
                    }
                    let value = Secret::new(webview2_com::take_pwstr(value));
                    if slot.is_none() && valid(value.expose()) {
                        *slot = Some(value);
                    }
                }
            }
        }
        done(token.map(|token| WebCookies { token, device_id }));
        Ok(())
    }));
    let address = HSTRING::from("https://www.twitch.tv");
    unsafe { manager.GetCookies(&address, &handler) }.map_err(|_| ())
}

/// Deletes the cookies of twitch.tv and its subdomains from the profile of `webview`.
pub fn delete_twitch_cookies(
    webview: &ICoreWebView2,
    done: impl FnOnce(Result<u32, ()>) + 'static,
) -> Result<(), ()> {
    let manager = webview
        .cast::<ICoreWebView2_2>()
        .and_then(|w| unsafe { w.CookieManager() })
        .map_err(|_| ())?;
    let deleter = manager.clone();
    let handler = GetCookiesCompletedHandler::create(Box::new(move |result, list| {
        let outcome = match (result, list) {
            (Ok(()), Some(list)) => {
                let mut deleted = 0;
                let mut count = 0u32;
                unsafe {
                    let _ = list.Count(&mut count);
                    for index in 0..count {
                        let Ok(cookie) = list.GetValueAtIndex(index) else {
                            continue;
                        };
                        let mut domain = PWSTR::null();
                        if cookie.Domain(&mut domain).is_err() {
                            continue;
                        }
                        if is_twitch_cookie_domain(&webview2_com::take_pwstr(domain))
                            && deleter.DeleteCookie(&cookie).is_ok()
                        {
                            deleted += 1;
                        }
                    }
                }
                Ok(deleted)
            }
            _ => Err(()),
        };
        done(outcome);
        Ok(())
    }));
    unsafe { manager.GetCookies(&HSTRING::new(), &handler) }.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn imitation() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let (mut auth, mut length) = (String::new(), 0usize);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        match name.to_ascii_lowercase().as_str() {
                            "authorization" => auth = value.trim().to_string(),
                            "content-length" => length = value.trim().parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                seen.lock()
                    .unwrap()
                    .push(format!("{method} {target} | {auth} | {body}"));
                let path = target.split('?').next().unwrap_or("");
                let token = auth.split_whitespace().nth(1).unwrap_or("");
                let (status, reply) = respond(path, token, &body);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (origin, log)
    }

    fn respond(path: &str, token: &str, body: &str) -> (u16, String) {
        if path == "/oauth2/revoke" {
            return (200, String::new());
        }
        if path == "/oauth2/validate" {
            if token == "goodweb0123456789012345" {
                return (
                    200,
                    serde_json::json!({
                        "client_id": WEB_CLIENT_ID,
                        "login": "tester",
                        "user_id": "4242",
                        "scopes": [],
                        "expires_in": 5_000_000
                    })
                    .to_string(),
                );
            }
            return (401, r#"{"status":401,"message":"invalid access token"}"#.into());
        }
        if path == "/gql" {
            if body.contains("FollowingLive_CurrentUser") {
                return (
                    200,
                    r#"{"data":{"currentUser":{"followedLiveUsers":{"edges":[{"cursor":"c1","node":{"id":"7","login":"friend","displayName":"Friend","profileImageURL":"https://static-cdn.jtvnw.net/f.png","stream":{"broadcaster":{"roles":{"isPartner":false}},"id":"1","title":"hej","viewersCount":3,"createdAt":"2026-01-01T00:00:00Z","previewImageURL":"https://static-cdn.jtvnw.net/p.jpg","freeformTags":[],"game":{"name":"Spel","displayName":"Spel","slug":"spel"}}}}],"pageInfo":{"hasNextPage":false}}}}}"#
                        .into(),
                );
            }
            if body.contains("followedAt") {
                return (200, r#"{"data":{"user":{"id":"7","self":{"follower":null}}}}"#.into());
            }
            if body.contains("sendChatMessage") {
                return (
                    200,
                    r#"{"data":{"sendChatMessage":{"message":{"id":"m1"},"dropReason":null}}}"#
                        .into(),
                );
            }
            if body.contains("profileImageURL") {
                return (
                    200,
                    r#"{"data":{"currentUser":{"id":"4242","login":"tester","displayName":"Tester","profileImageURL":"https://static-cdn.jtvnw.net/me.png"}}}"#
                        .into(),
                );
            }
        }
        (200, "{}".into())
    }

    #[test]
    fn unified_web_session_login_save_load_and_gql_calls() {
        let (origin, log) = imitation();
        let endpoints = Endpoints::loopback(&origin).unwrap();
        let dir = std::env::temp_dir().join(format!("sb-web-acct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("twitch_web.bin");

        let cookies = WebCookies {
            token: Secret::new("goodweb0123456789012345".into()),
            device_id: Some(Secret::new("dev123".into())),
        };
        let done = complete_web_login(&endpoints, cookies, Some(&file)).unwrap();
        assert!(done.stored);
        assert_eq!(done.saved.login, "tester");
        assert_eq!(done.saved.display_name, "Tester");
        assert_eq!(done.saved.user_id, "4242");

        let loaded = twitch_vault::load_web(&file).expect("saved web session");
        assert_eq!(loaded, done.saved);

        let client = make_web_client(&endpoints, &loaded);
        let followed = client.web_followed_live().unwrap();
        assert_eq!(followed[0].login, "friend");
        assert_eq!(client.web_is_following("7").unwrap(), None);
        client.web_send_chat("7", "hej", None).unwrap();
        endpoints.revoke(WEB_CLIENT_ID, loaded.token.expose()).unwrap();

        let log = log.lock().unwrap();
        assert!(log.iter().any(|l| l.starts_with("POST /gql")
            && l.contains("OAuth goodweb0123456789012345")
            && l.contains("sendChatMessage")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn offline_follows_leave_out_the_live_ones_and_are_sorted_by_name() {
        let follow = |login: &str, name: &str| WebFollow {
            id: String::new(),
            login: login.into(),
            display_name: name.into(),
            avatar_url: None,
        };
        let follows = [
            follow("zed", "Zed"),
            follow("friend", "Friend"),
            follow("beta", "beta"),
            follow("alpha", "Alpha"),
            follow("BETA", "Beta"),
        ];
        let live = [StreamCard {
            login: "Friend".into(),
            display_name: "Friend".into(),
            title: String::new(),
            game: String::new(),
            game_slug: String::new(),
            viewers: 1,
            live: true,
            started_at: String::new(),
            tags: Vec::new(),
            thumbnail_url: None,
            avatar_url: None,
            partner: false,
        }];
        let names: Vec<&str> = offline_follows(&follows, &live)
            .iter()
            .map(|f| f.login.as_str())
            .collect();
        assert_eq!(names, ["alpha", "beta", "zed"]);
    }

    #[test]
    fn integrity_is_renewed_once() {
        let now = Instant::now();
        assert_eq!(renewal(false, None, now), Renewal::Ask);
        assert_eq!(renewal(true, Some(now), now), Renewal::Wait);
        assert_eq!(renewal(false, Some(now), now), Renewal::GiveUp);
        assert_eq!(renewal(false, Some(now), now + INTEGRITY_AGAIN), Renewal::Ask);
    }

    #[test]
    fn show_more_grows_the_sidebar() {
        assert_eq!(more_sidebar_rows(SIDEBAR_FIRST, 2), 28);
        assert_eq!(more_sidebar_rows(SIDEBAR_FIRST, 40), 60);
        assert_eq!(more_sidebar_rows(SIDEBAR_FIRST, 200), SIDEBAR_MAX + 20);
        assert_eq!(more_sidebar_rows(28, 2), 78);
    }

    #[test]
    fn invalid_web_token_is_refused_and_not_saved() {
        let (origin, _log) = imitation();
        let endpoints = Endpoints::loopback(&origin).unwrap();
        let dir = std::env::temp_dir().join(format!("sb-web-acct-bad-{}", std::process::id()));
        let file = dir.join("twitch_web.bin");
        let err = complete_web_login(
            &endpoints,
            WebCookies {
                token: Secret::new("expired0123456789012345".into()),
                device_id: None,
            },
            Some(&file),
        )
        .unwrap_err();
        assert!(!err.contains("expired0123456789012345"));
        assert!(!file.exists());
    }

    #[test]
    fn web_cookie_values() {
        for yes in ["a".repeat(20), "Z9".repeat(32)] {
            assert!(valid_web_token(&yes), "{yes}");
        }
        for no in [
            String::new(),
            "a".repeat(19),
            "a".repeat(65),
            format!("{}-", "a".repeat(20)),
            format!("{} ", "a".repeat(20)),
            "å".repeat(20),
        ] {
            assert!(!valid_web_token(&no), "{no}");
        }
        assert!(valid_device_id("x"));
        assert!(valid_device_id(&"-_%".repeat(21)));
        for no in [
            String::new(),
            "a".repeat(65),
            "a b".into(),
            "a\r\n".into(),
            "ö".into(),
        ] {
            assert!(!valid_device_id(&no), "{no:?}");
        }
    }

    #[test]
    fn events_do_not_print_tokens() {
        let secret = || Secret::new("topsecret".into());
        let web = WebSaved {
            token: secret(),
            user_id: "1".into(),
            device_id: Some(secret()),
            login: "l".into(),
            display_name: "L".into(),
            avatar_url: None,
        };
        let cookies = WebCookies {
            token: secret(),
            device_id: Some(secret()),
        };
        for event in [
            AccountEvent::WebCookies {
                epoch: 1,
                session: Some(cookies),
            },
            AccountEvent::Completed {
                epoch: 1,
                result: Ok(Completed {
                    saved: web.clone(),
                    stored: true,
                }),
            },
            AccountEvent::Loaded {
                epoch: 1,
                web: Some(web),
            },
        ] {
            assert!(!format!("{event:?}").contains("topsecret"));
        }
    }

    #[test]
    fn picker_groups_dedupes_and_searches() {
        let user = |name: &str, owner: &str| UserEmote {
            id: name.into(),
            name: name.into(),
            url: format!("https://static-cdn.jtvnw.net/{name}"),
            emote_type: String::new(),
            owner_id: owner.into(),
        };
        let third: HashMap<Box<str>, Box<str>> = [("Zed", "u1"), ("Kappa", "u2")]
            .into_iter()
            .map(|(n, u)| (n.into(), u.into()))
            .collect();
        let all = picker_list(
            "7",
            &[user("Kappa", "0"), user("ownB", "7"), user("ownA", "7")],
            &EmoteMap::from_map(third),
        );
        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["ownA", "ownB", "Zed", "Kappa"]);
        assert_eq!(filter_emotes(&all, "", 0, 0, &[]).len(), 4);
        assert_eq!(filter_emotes(&all, "OWN", 0, 0, &[]), [0, 1]);
        assert_eq!(filter_emotes(&all, "", 2, 0, &[]), [3]);
        assert_eq!(filter_emotes(&all, "zed", 2, 0, &[]), [] as [usize; 0]);
        assert_eq!(
            filter_emotes(&all, "", 0, 1, &["Kappa".into(), "ownB".into()]),
            [3, 1]
        );
    }

    #[test]
    fn cookie_domains() {
        for yes in ["twitch.tv", ".twitch.tv", "www.twitch.tv", ".id.Twitch.tv"] {
            assert!(is_twitch_cookie_domain(yes), "{yes}");
        }
        for no in ["eviltwitch.tv", "twitch.tv.evil.com", "jtvnw.net", ""] {
            assert!(!is_twitch_cookie_domain(no), "{no}");
        }
    }

    #[test]
    fn resolve_follow_age_covers_all_states() {
        let mut inner = Inner::new();
        assert_eq!(
            TwitchAccount::resolve_follow_age(&inner, "42"),
            FollowAge::LoggedOut
        );

        let endpoints = Endpoints::loopback("http://127.0.0.1:1").unwrap();
        let saved = WebSaved {
            token: Secret::new("tok".into()),
            user_id: "7".into(),
            device_id: None,
            login: "me".into(),
            display_name: "Me".into(),
            avatar_url: None,
        };
        let client = make_web_client(&endpoints, &saved);
        inner.session = Some(Session { saved, client });

        assert_eq!(
            TwitchAccount::resolve_follow_age(&inner, "7"),
            FollowAge::FollowingSince(Some(0))
        );
        assert_eq!(
            TwitchAccount::resolve_follow_age(&inner, "42"),
            FollowAge::Unknown
        );

        inner.following.insert(
            "42".into(),
            (
                FollowRecord {
                    following: false,
                    followed_at_secs: None,
                },
                Instant::now(),
            ),
        );
        assert_eq!(
            TwitchAccount::resolve_follow_age(&inner, "42"),
            FollowAge::NotFollowing
        );

        inner.following.insert(
            "42".into(),
            (
                FollowRecord {
                    following: true,
                    followed_at_secs: Some(1_700_000_000),
                },
                Instant::now(),
            ),
        );
        assert_eq!(
            TwitchAccount::resolve_follow_age(&inner, "42"),
            FollowAge::FollowingSince(Some(1_700_000_000))
        );
    }
}
