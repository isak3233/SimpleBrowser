//! The Twitch account: logging in through a web tab, the saved login, following, chat sending and
//! the emote picker.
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
    AuthError, EmoteMap, Endpoints, FollowAge, HelixClient, HelixError, OAUTH_SCOPES, SendError,
    StreamCard, UserEmote, Validated, WebError,
};
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel, Weak};
use webview2_com::GetCookiesCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2, ICoreWebView2_2};
use windows_core::{HSTRING, Interface, PWSTR};

use crate::twitch::{AccountView, TwitchController};
use crate::twitch_login::{self, Redirect, Secret};
use crate::twitch_util::{format_short_sv, parse_rfc3339_utc_secs};
use crate::twitch_vault::{self, Saved, WebSaved};
use crate::{
    EmoteItem, MainWindow, SidebarChannel, TwitchChannel, TwitchLogin, TwitchLoginState,
    TwitchShell,
};

const VALIDATE_EVERY: Duration = Duration::from_secs(60 * 60);
const VALIDATE_RETRY: Duration = Duration::from_secs(5 * 60);
const FOLLOWED_EVERY: Duration = Duration::from_secs(60);
const FOLLOWING_EVERY: Duration = Duration::from_secs(60);
const SIDEBAR_MAX: usize = 50;
/// As many as the front page shows: every card has a thumbnail in memory.
const FOLLOWING_VIEW_MAX: usize = 30;
const EMOTE_LIST_MAX: usize = 2000;
/// Images are kept for at most this many picker tiles.
const EMOTE_IMAGES_MAX: i32 = 200;
const EMOTE_DIM: (u32, u32) = (56, 56);
const WORKER_STACK_SIZE: usize = 256 * 1024;
const FOLLOW_ERROR_SHOWN: Duration = Duration::from_secs(8);
const MSG_FOLLOW_FAILED: &str = "Kunde inte ändra. Öppna kanalen som webbsida och försök där.";

/// Points the account at a server on this computer instead of Twitch, for tests. Only
/// `http://127.0.0.1:<port>` is accepted, and such a run has its own account file, so a real
/// token never gets near it.
const TEST_SERVER_VAR: &str = "SIMPLEBROWSER_TWITCH_TEST_SERVER";

const MSG_EXPIRED: &str = "Logga in igen – inloggningen har gått ut.";
const MSG_CANCELLED: &str = "Inloggningen avbröts. Du är inte inloggad.";
const MSG_NOT_LOGGED_IN: &str = " Du är inte inloggad.";
const MSG_WEB_CONNECTING: &str = "Kopplar uppspelningen…";
const MSG_WEB_MISSING: &str = "Inloggad uppspelning kunde inte kopplas. Uppspelningen är anonym.";
const MSG_WEB_OTHER: &str =
    "Webbinloggningen gäller ett annat Twitch-konto. Uppspelningen är anonym.";
const MSG_WEB_EXPIRED: &str =
    "Inloggad uppspelning har gått ut. Logga in igen för att koppla den.";

/// The public client id of twitch.tv itself, which its web token belongs to.
const WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";

#[derive(Debug)]
pub enum AccountEvent {
    // From the UI.
    Login,
    CancelLogin,
    ShowLoginTab,
    Logout,
    /// Log out here and remove the twitch.tv cookies of the web pages.
    LogoutWeb,
    SaveClientId(String),
    SendChat(String),
    BeginReply(String),
    CancelReply,
    EmotePicker(bool),
    EmoteSearch(String),
    EmotesVisible(i32, i32),
    Script(String),
    /// "Koppla uppspelning" in the settings.
    ConnectWeb,
    /// "Följ"/"Följer" with a web session.
    ToggleFollowing,

    // From the browser.
    /// The login tab's redirect has been caught.
    Redirect,
    /// The login tab was closed or turned into something else.
    LoginTabGone(i32),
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
        saved: Option<Saved>,
        web: Option<WebSaved>,
    },
    WebChecked {
        epoch: u64,
        result: Result<WebSaved, WebRefused>,
    },
    Checked {
        epoch: u64,
        result: Result<Validated, AuthError>,
    },
    Completed {
        epoch: u64,
        result: Result<Completed, String>,
    },
    Followed {
        epoch: u64,
        result: Result<Vec<StreamCard>, HelixError>,
    },
    FollowingKnown {
        epoch: u64,
        channel_id: String,
        result: Result<Option<String>, HelixError>,
    },
    Sent {
        epoch: u64,
        channel_id: String,
        text: String,
        result: Result<(), SendError>,
    },
    UserEmotes {
        epoch: u64,
        channel_id: String,
        result: Result<Vec<UserEmote>, HelixError>,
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
    NeedIntegrity { login: String },
}

/// The cookies of a logged-in twitch.tv. Both are `Secret` so that neither is ever printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebCookies {
    pub token: Secret,
    pub device_id: Option<Secret>,
}

/// Why a web session was not taken into use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebRefused {
    /// The token no longer works.
    Invalid,
    OtherAccount,
    Unreachable,
}

/// A finished login.
#[derive(Debug)]
pub struct Completed {
    pub saved: Saved,
    /// False if the account file could not be written.
    pub stored: bool,
}

struct Session {
    saved: Saved,
    helix: HelixClient,
}

struct Flow {
    state: String,
    client_id: String,
    started: Instant,
    /// The tab "Logga in" was pressed in.
    origin: i32,
    /// Whether that was a Twitch page, which then shows the login panel.
    from_twitch: bool,
    login_tab: Option<i32>,
    /// The token has arrived and is being checked.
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

/// Per-window UI tracking inside [`TwitchAccount`] (kept apart so multiple windows can view
/// different Twitch pages or channels at the same time).
#[derive(Default)]
struct WindowUiState {
    models_live: bool,
    sidebar_version: u64,
    shown: Option<(i32, String)>,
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
    /// The web session of the same account, for logged-in playback.
    web: Option<WebSaved>,
    /// The web session is being read because of "Koppla uppspelning": log in if there is none.
    web_connect: bool,
    flow: Option<Flow>,
    /// Shown in the settings page.
    notice: String,
    /// `None` until read from disk.
    client_override: Option<Option<String>>,
    had_tabs: bool,
    checking: bool,
    next_check: Instant,

    followed: Vec<StreamCard>,
    followed_loaded: bool,
    followed_busy: bool,
    followed_error: String,
    next_followed: Option<Instant>,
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
    picker: Option<Picker>,
}

impl Inner {
    fn new() -> Self {
        Self {
            epoch: 1,
            stored: Stored::Unread,
            session: None,
            web: None,
            web_connect: false,
            flow: None,
            notice: String::new(),
            client_override: None,
            had_tabs: false,
            checking: false,
            next_check: Instant::now(),
            followed: Vec::new(),
            followed_loaded: false,
            followed_busy: false,
            followed_error: String::new(),
            next_followed: None,
            version: 1,
            following: HashMap::new(),
            following_busy: HashSet::new(),
            follow_jobs: HashMap::new(),
            follow_failed: None,
            window_ui: HashMap::new(),
            drafts: HashMap::new(),
            sending: None,
            picker: None,
        }
    }

    /// Forgets everything that belongs to the account that was logged in.
    fn forget_user_data(&mut self) {
        self.followed = Vec::new();
        self.followed_loaded = false;
        self.followed_busy = false;
        self.followed_error.clear();
        self.next_followed = None;
        self.following.clear();
        self.following_busy.clear();
        self.follow_jobs.clear();
        self.follow_failed = None;
        self.sending = None;
        self.checking = false;
        self.version += 1;
    }
}

pub struct TwitchAccount {
    windows: RefCell<Vec<WindowTarget>>,
    data_dir: PathBuf,
    file: PathBuf,
    web_file: PathBuf,
    endpoints: Endpoints,
    read_only: bool,
    inner: RefCell<Inner>,
    sidebar: Rc<VecModel<SidebarChannel>>,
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

fn has_all_scopes(granted: &[String]) -> bool {
    OAUTH_SCOPES
        .split_whitespace()
        .all(|scope| granted.iter().any(|g| g == scope))
}

/// Everything between the redirect and being logged in: check the token, ask who it is, save.
/// Blocking. `file` is `None` in read-only mode.
pub fn complete_login(
    endpoints: &Endpoints,
    client_id: &str,
    token: Secret,
    file: Option<&Path>,
) -> Result<Completed, String> {
    let validated = endpoints
        .validate(token.expose())
        .map_err(|err| match err {
            AuthError::Invalid => "Twitch godkände inte inloggningen. Försök igen.".to_string(),
            other => other.user_message_sv(),
        })?;
    if validated.client_id != client_id {
        return Err("Inloggningen gäller ett annat klient-ID. Försök igen.".to_string());
    }
    if !has_all_scopes(&validated.scopes) {
        let _ = endpoints.revoke(client_id, token.expose());
        return Err("Alla behörigheter beviljades inte. Försök igen.".to_string());
    }
    let expires_at_unix = match validated.expires_in.as_secs() {
        0 => 0,
        secs => now_unix().saturating_add(secs as i64),
    };
    let helix = endpoints.implicit_client(
        client_id.to_string(),
        token.expose().to_string(),
        expires_at_unix,
        validated.user_id.clone(),
    );
    let me = helix.me().map_err(|err| err.user_message_sv())?;
    let saved = Saved {
        client_id: client_id.to_string(),
        token,
        user_id: validated.user_id,
        login: validated.login,
        display_name: me.display_name,
        avatar_url: me.avatar_url,
        expires_at_unix,
    };
    let stored = file.is_none_or(|path| twitch_vault::save(path, &saved).is_ok());
    Ok(Completed { saved, stored })
}

/// Asks Twitch whose the web token is. Only the account that is logged in is accepted. Blocking.
pub fn check_web_session(
    endpoints: &Endpoints,
    cookies: WebCookies,
    user_id: &str,
) -> Result<WebSaved, WebRefused> {
    let validated = endpoints
        .validate(cookies.token.expose())
        .map_err(|err| match err {
            AuthError::Invalid => WebRefused::Invalid,
            _ => WebRefused::Unreachable,
        })?;
    if validated.user_id != user_id {
        return Err(WebRefused::OtherAccount);
    }
    Ok(WebSaved {
        token: cookies.token,
        user_id: validated.user_id,
        device_id: cookies.device_id,
    })
}

/// Whether a re-validation still describes the saved login.
fn still_same_login(saved: &Saved, validated: &Validated) -> bool {
    validated.client_id == saved.client_id
        && validated.user_id == saved.user_id
        && has_all_scopes(&validated.scopes)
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

/// The emotes for the picker: the account's own first by group, owner and name, then third-party
/// ones with a name not taken.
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

/// The hook for a tab's `NavigationStarting`. `true`: this was the login's redirect, so cancel
/// it; `url`, which held the token, has been wiped.
pub fn take_redirect(tab_id: i32, url: &mut String) -> bool {
    if !twitch_login::with_guard(|g| g.intercept(tab_id, url, Instant::now())) {
        return false;
    }
    twitch_login::wipe_string(url);
    crate::app::post_account_event_from_bg(AccountEvent::Redirect);
    true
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

    ui.on_twitch_login(move || post(E::Login));
    ui.on_twitch_logout(move || post(E::Logout));
    ui.on_twitch_logout_web(move || post(E::LogoutWeb));
    ui.on_twitch_connect_web(move || post(E::ConnectWeb));
    ui.on_twitch_save_client_id(move |id| post(E::SaveClientId(id.to_string())));
}

impl TwitchAccount {
    /// Reads nothing: the saved login is loaded when the first Twitch tab (or the settings
    /// page) is opened.
    pub fn new(data_dir: PathBuf, read_only: bool) -> Rc<Self> {
        let test = std::env::var(TEST_SERVER_VAR)
            .ok()
            .and_then(|origin| Endpoints::loopback(origin.trim()));
        let file = data_dir.join(if test.is_some() {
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
            data_dir,
            file,
            web_file,
            endpoints: test.unwrap_or_else(Endpoints::twitch),
            read_only,
            inner: RefCell::new(Inner::new()),
            sidebar: Rc::new(VecModel::default()),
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
            let web_auth = self.inner.borrow().web.as_ref().map(|w| {
                let device_id = w.device_id.as_ref().map(|d| d.expose().to_string());
                (w.token.clone(), w.user_id.clone(), device_id)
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

    fn any_client(&self) -> Option<sb_twitch::TwitchClient> {
        self.live_windows()
            .into_iter()
            .find_map(|(_, _, t)| t.client())
    }

    fn client_id_file(&self) -> PathBuf {
        self.data_dir.join("twitch_client_id.txt")
    }

    /// The client ID from settings, if the user has given one. A few bytes, read once.
    fn client_override(&self) -> Option<String> {
        if let Some(known) = &self.inner.borrow().client_override {
            return known.clone();
        }
        let read = std::fs::read_to_string(self.client_id_file())
            .ok()
            .filter(|s| s.len() < 256)
            .and_then(|s| twitch_login::valid_client_id(&s).map(str::to_string));
        self.inner.borrow_mut().client_override = Some(read.clone());
        read
    }

    // -----------------------------------------------------------------------
    // Events
    // -----------------------------------------------------------------------

    /// `active_tab` is the id of the tab the user is looking at in `window_id`.
    pub fn handle(
        &self,
        event: AccountEvent,
        window_id: Option<u64>,
        active_tab: i32,
    ) -> Vec<AccountAction> {
        use AccountEvent as E;
        let mut actions = Vec::new();
        match event {
            E::Login => actions = self.login(window_id, active_tab, false),
            E::ConnectWeb => self.connect_web(&mut actions),
            E::WebCookies { epoch, session } => {
                self.web_cookies(epoch, session, window_id, active_tab, &mut actions)
            }
            E::WebChecked { epoch, result } => {
                self.web_checked(epoch, result, window_id, active_tab, &mut actions)
            }
            E::WebAuthRejected => self.web_rejected(),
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
                // Before the cookies go: they are the other copy of this token.
                if let Some(web) = self.known_web() {
                    self.revoke(WEB_CLIENT_ID.to_string(), web.token);
                }
                self.logout(&mut actions);
                self.set_notice("Loggar ut från twitch.tv…");
                actions.push(AccountAction::ClearTwitchCookies);
            }
            E::SaveClientId(raw) => self.save_client_id(&raw),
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
            E::Redirect => self.redirect(&mut actions),
            E::LoginTabGone(tab_id) => self.login_tab_gone(tab_id),
            E::ImagesReady => self.load_images(),
            E::Loaded { epoch, saved, web } => self.loaded(epoch, saved, web),
            E::Checked { epoch, result } => self.checked(epoch, result),
            E::Completed { epoch, result } => self.completed(epoch, result, &mut actions),
            E::Followed { epoch, result } => self.followed(epoch, result),
            E::FollowingKnown {
                epoch,
                channel_id,
                result,
            } => self.following_known(epoch, channel_id, result),
            E::Sent {
                epoch,
                channel_id,
                text,
                result,
            } => self.sent(epoch, &channel_id, &text, result),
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

    /// Brings the account and what it shows up to date with the tabs. Cheap when nothing has
    /// changed; called after events and once a second.
    pub fn sync(&self) {
        self.expire_old_flow();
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
        let fetch = {
            let mut i = self.inner.borrow_mut();
            let due = !i.followed_busy && i.next_followed.is_none_or(|t| now >= t);
            match &i.session {
                Some(s) if due => {
                    let helix = s.helix.clone();
                    let epoch = i.epoch;
                    i.followed_busy = true;
                    i.next_followed = Some(now + FOLLOWED_EVERY);
                    Some((helix, epoch))
                }
                _ => None,
            }
        };
        if let Some((helix, epoch)) = fetch {
            spawn_worker(move || AccountEvent::Followed {
                epoch,
                result: helix.followed_live(),
            });
        }
    }

    // -----------------------------------------------------------------------
    // Loading, validating and dropping the login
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
        let (file, web_file, read_only) =
            (self.file.clone(), self.web_file.clone(), self.read_only);
        spawn_worker(move || {
            let saved = twitch_vault::load(&file);
            let user = saved.as_ref().map(|s| s.user_id.as_str());
            let web = twitch_vault::load_web_for(&web_file, user, read_only);
            AccountEvent::Loaded { epoch, saved, web }
        });
    }

    fn session_for(&self, saved: Saved) -> Session {
        let helix = self.endpoints.implicit_client(
            saved.client_id.clone(),
            saved.token.expose().to_string(),
            saved.expires_at_unix,
            saved.user_id.clone(),
        );
        Session { saved, helix }
    }

    fn loaded(&self, epoch: u64, saved: Option<Saved>, web: Option<WebSaved>) {
        {
            let mut i = self.inner.borrow_mut();
            i.stored = Stored::Read;
            if epoch != i.epoch || i.session.is_some() {
                return;
            }
        }
        if let Some(saved) = saved {
            let session = self.session_for(saved);
            {
                let mut i = self.inner.borrow_mut();
                i.session = Some(session);
                i.next_check = Instant::now();
            }
            self.set_web(web);
            for (_, _, t) in self.live_windows() {
                t.set_all_channels_follow_age(FollowAge::Unknown);
            }
        }
        self.inner.borrow_mut().version += 1;
        self.show_settings_state();
    }

    fn check(&self) {
        let job = {
            let mut i = self.inner.borrow_mut();
            let Some(saved) = i.session.as_ref().map(|s| &s.saved) else {
                return;
            };
            if saved.expires_at_unix > 0 && now_unix() >= saved.expires_at_unix {
                None
            } else {
                let token = saved.token.clone();
                i.checking = true;
                i.next_check = Instant::now() + VALIDATE_EVERY;
                Some((token, i.epoch))
            }
        };
        match job {
            Some((token, epoch)) => {
                let endpoints = self.endpoints.clone();
                spawn_worker(move || AccountEvent::Checked {
                    epoch,
                    result: endpoints.validate(token.expose()),
                });
            }
            None => self.expire(),
        }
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
                Ok(v) => !still_same_login(&session.saved, &v),
                Err(AuthError::Invalid) => true,
                // Twitch cannot be reached: keep the login and ask again soon.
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

    fn delete_file(&self) {
        if !self.read_only {
            let _ = std::fs::remove_file(&self.file);
        }
    }

    /// Twitch no longer accepts the token.
    fn expire(&self) {
        {
            let mut i = self.inner.borrow_mut();
            if i.session.take().is_none() {
                return;
            }
            i.epoch += 1;
            i.forget_user_data();
        }
        self.delete_file();
        self.forget_web();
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
        // Logging out before the file has been read must still revoke what is in it.
        let unread = {
            let i = self.inner.borrow();
            i.session.is_none() && i.stored != Stored::Read
        };
        let saved = if unread {
            twitch_vault::load(&self.file)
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
        if let Some(saved) = session_saved.or(saved) {
            self.revoke(saved.client_id, saved.token);
        }
        self.delete_file();
        self.forget_web();
        self.close_picker();
        for (_, _, t) in self.live_windows() {
            t.set_all_channels_follow_age(FollowAge::LoggedOut);
        }
        self.set_notice("Du är utloggad.");
    }

    // -----------------------------------------------------------------------
    // The web session of twitch.tv
    // -----------------------------------------------------------------------

    /// Every change of the web session goes through here, so that playback always has the same.
    fn set_web(&self, web: Option<WebSaved>) {
        let changed =
            self.inner.borrow().web.as_ref().map(|w| &w.token) != web.as_ref().map(|w| &w.token);
        if changed {
            let mut i = self.inner.borrow_mut();
            i.follow_jobs.clear();
            i.follow_failed = None;
        }
        for (_, _, twitch) in self.live_windows() {
            twitch.set_web_auth(web.as_ref().map(|w| {
                let device_id = w.device_id.as_ref().map(|d| d.expose().to_string());
                (w.token.clone(), w.user_id.clone(), device_id)
            }));
        }
        self.inner.borrow_mut().web = web;
        self.show_settings_state();
    }

    /// The web session in memory, or the saved one if nothing has been read yet.
    fn known_web(&self) -> Option<WebSaved> {
        let (web, unread) = {
            let i = self.inner.borrow();
            (i.web.clone(), i.stored != Stored::Read)
        };
        web.or_else(|| {
            unread
                .then(|| twitch_vault::load_web(&self.web_file))
                .flatten()
        })
    }

    fn forget_web(&self) {
        self.set_web(None);
        if !self.read_only {
            let _ = std::fs::remove_file(&self.web_file);
        }
    }

    fn connect_web(&self, actions: &mut Vec<AccountAction>) {
        let epoch = {
            let mut i = self.inner.borrow_mut();
            if i.session.is_none() || i.web.is_some() || i.flow.is_some() {
                return;
            }
            i.web_connect = true;
            i.epoch
        };
        self.set_notice(MSG_WEB_CONNECTING);
        actions.push(AccountAction::ReadWebSession { epoch });
    }

    fn web_cookies(
        &self,
        epoch: u64,
        cookies: Option<WebCookies>,
        window_id: Option<u64>,
        active_tab: i32,
        actions: &mut Vec<AccountAction>,
    ) {
        let user_id = {
            let i = self.inner.borrow();
            match &i.session {
                Some(s) if epoch == i.epoch => s.saved.user_id.clone(),
                _ => return,
            }
        };
        match cookies {
            Some(cookies) => {
                let endpoints = self.endpoints.clone();
                spawn_worker(move || AccountEvent::WebChecked {
                    epoch,
                    result: check_web_session(&endpoints, cookies, &user_id),
                });
            }
            None => self.no_web_session(window_id, active_tab, actions),
        }
    }

    fn web_checked(
        &self,
        epoch: u64,
        result: Result<WebSaved, WebRefused>,
        window_id: Option<u64>,
        active_tab: i32,
        actions: &mut Vec<AccountAction>,
    ) {
        {
            let i = self.inner.borrow();
            if epoch != i.epoch || i.session.is_none() {
                return;
            }
        }
        match result {
            Ok(web) => {
                if !self.read_only {
                    // If it cannot be written it still works until the browser is closed.
                    let _ = twitch_vault::save_web(&self.web_file, &web);
                }
                let connecting = {
                    let mut i = self.inner.borrow_mut();
                    i.web_connect = false;
                    i.notice == MSG_WEB_CONNECTING
                };
                self.set_web(Some(web));
                if connecting {
                    self.set_notice("");
                }
            }
            Err(WebRefused::Invalid) => self.no_web_session(window_id, active_tab, actions),
            Err(refused) => {
                self.inner.borrow_mut().web_connect = false;
                self.set_notice(match refused {
                    WebRefused::OtherAccount => MSG_WEB_OTHER,
                    _ => MSG_WEB_MISSING,
                });
            }
        }
    }

    /// twitch.tv is not logged in. If the user asked for the connection, logging in makes it so.
    fn no_web_session(
        &self,
        window_id: Option<u64>,
        active_tab: i32,
        actions: &mut Vec<AccountAction>,
    ) {
        if std::mem::take(&mut self.inner.borrow_mut().web_connect) {
            actions.extend(self.login(window_id, active_tab, true));
        } else {
            self.set_notice(MSG_WEB_MISSING);
        }
    }

    fn web_rejected(&self) {
        if self.inner.borrow().web.is_none() {
            return;
        }
        self.forget_web();
        self.set_notice(MSG_WEB_EXPIRED);
    }

    fn revoke(&self, client_id: String, token: Secret) {
        let endpoints = self.endpoints.clone();
        spawn_worker(move || AccountEvent::Revoked {
            ok: endpoints.revoke(&client_id, token.expose()).is_ok(),
        });
    }

    /// The last Twitch tab is gone: drop lists, images and drafts, keep only the login itself.
    fn release(&self) {
        {
            let mut i = self.inner.borrow_mut();
            i.followed = Vec::new();
            i.followed_loaded = false;
            i.next_followed = None;
            i.followed_error.clear();
            i.following.clear();
            i.follow_jobs.clear();
            i.follow_failed = None;
            i.drafts = HashMap::new();
            i.picker = None;
            i.window_ui.clear();
            i.version += 1;
        }
        self.sidebar.set_vec(Vec::new());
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
    // Logging in
    // -----------------------------------------------------------------------

    /// `relink`: go through the login although logged in, to get twitch.tv logged in too.
    fn login(&self, window_id: Option<u64>, origin: i32, relink: bool) -> Vec<AccountAction> {
        {
            let i = self.inner.borrow();
            if i.session.is_some() && !relink {
                drop(i);
                self.panel(TwitchLoginState::LoggedOut, "");
                self.show_settings_state();
                return Vec::new();
            }
            if let Some(flow) = &i.flow {
                if flow.completing {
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
        let Some(state) = twitch_login::random_state() else {
            self.fail(from_twitch, "Windows kunde inte ge slumptal för inloggningen.");
            return Vec::new();
        };
        let client_id = self
            .client_override()
            .unwrap_or_else(|| twitch_login::DEFAULT_CLIENT_ID.to_string());
        let url = twitch_login::authorize_url(
            &self.endpoints.authorize_endpoint(),
            &client_id,
            OAUTH_SCOPES,
            &state,
        );
        self.inner.borrow_mut().flow = Some(Flow {
            state,
            client_id,
            started: Instant::now(),
            origin,
            from_twitch,
            login_tab: None,
            completing: false,
        });
        if from_twitch {
            self.panel(TwitchLoginState::Waiting, "");
        }
        self.set_notice("Logga in i fliken som öppnades.");
        vec![AccountAction::OpenLoginTab { url }]
    }

    /// The tab for [`AccountAction::OpenLoginTab`] exists but has loaded nothing yet.
    pub fn login_tab_opened(&self, tab_id: i32) {
        let mut i = self.inner.borrow_mut();
        if let Some(flow) = i.flow.as_mut() {
            flow.login_tab = Some(tab_id);
            let (state, started) = (flow.state.clone(), flow.started);
            twitch_login::with_guard(|g| g.bind(tab_id, state, started));
        }
    }

    /// A login that did not finish leaves an earlier one in place, which the message must not deny.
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
        twitch_login::with_guard(|g| g.cancel());
        // The panel's buttons "Avbryt" and "Klar" all end here.
        self.panel(TwitchLoginState::LoggedOut, "");
        let Some(flow) = flow else {
            return;
        };
        if flow.completing {
            let mut i = self.inner.borrow_mut();
            i.epoch += 1;
            // Requests of an earlier login are stale now too and must be asked again.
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
        twitch_login::with_guard(|g| g.cancel());
        self.fail(from_twitch, MSG_CANCELLED);
    }

    fn expire_old_flow(&self) {
        let from_twitch = match &self.inner.borrow().flow {
            Some(f) if !f.completing && f.started.elapsed() > twitch_login::STATE_LIFETIME => {
                f.from_twitch
            }
            _ => return,
        };
        twitch_login::with_guard(|g| g.cancel());
        self.fail(from_twitch, "Inloggningen tog för lång tid. Försök igen.");
    }

    fn redirect(&self, actions: &mut Vec<AccountAction>) {
        let Some((tab_id, outcome)) = twitch_login::with_guard(|g| g.take_outcome()) else {
            return;
        };
        let flow = self
            .inner
            .borrow()
            .flow
            .as_ref()
            .filter(|f| f.login_tab == Some(tab_id) && !f.completing)
            .map(|f| (f.origin, f.from_twitch, f.client_id.clone()));
        let Some((origin, from_twitch, client_id)) = flow else {
            return;
        };
        actions.push(AccountAction::CloseLoginTab {
            tab_id,
            return_to: Some(origin),
        });
        let message = match outcome {
            Redirect::Token(token) => {
                let epoch = {
                    let mut i = self.inner.borrow_mut();
                    if let Some(f) = i.flow.as_mut() {
                        f.completing = true;
                    }
                    i.epoch
                };
                if from_twitch {
                    self.panel(TwitchLoginState::Requesting, "Slutför inloggningen…");
                }
                self.set_notice("Slutför inloggningen…");
                let endpoints = self.endpoints.clone();
                let file = (!self.read_only).then(|| self.file.clone());
                spawn_worker(move || AccountEvent::Completed {
                    epoch,
                    result: complete_login(&endpoints, &client_id, token, file.as_deref()),
                });
                return;
            }
            Redirect::Denied => "Du avbröt inloggningen. Du är inte inloggad.",
            Redirect::Failed => "Twitch kunde inte slutföra inloggningen. Försök igen.",
            Redirect::WrongState => "Inloggningen kunde inte verifieras. Försök igen.",
            Redirect::Expired => "Inloggningen tog för lång tid. Försök igen.",
        };
        self.fail(from_twitch, message);
    }

    fn completed(
        &self,
        epoch: u64,
        result: Result<Completed, String>,
        actions: &mut Vec<AccountAction>,
    ) {
        if epoch != self.inner.borrow().epoch {
            // Cancelled or logged out while the token was being checked.
            if let Ok(done) = result {
                // The file now holds the cancelled login; put back the one still in use, if any.
                let kept = self.inner.borrow().session.as_ref().map(|s| s.saved.clone());
                match kept {
                    Some(kept) if !self.read_only => {
                        let _ = twitch_vault::save(&self.file, &kept);
                    }
                    Some(_) => {}
                    None => self.delete_file(),
                }
                self.revoke(done.saved.client_id, done.saved.token);
            }
            return;
        }
        let from_twitch = match self.inner.borrow_mut().flow.take() {
            Some(flow) => flow.from_twitch,
            None => return,
        };
        match result {
            Ok(done) => {
                let session = self.session_for(done.saved);
                {
                    let mut i = self.inner.borrow_mut();
                    i.stored = Stored::Read;
                    i.epoch += 1;
                    i.forget_user_data();
                    i.session = Some(session);
                    i.next_check = Instant::now() + VALIDATE_EVERY;
                    i.web_connect = false;
                }
                // Read anew: the login may have been another account than the web session's.
                self.forget_web();
                for (_, _, t) in self.live_windows() {
                    t.set_all_channels_follow_age(FollowAge::Unknown);
                }
                actions.push(AccountAction::ReadWebSession {
                    epoch: self.inner.borrow().epoch,
                });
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

    /// The settings page is being shown.
    pub fn show_settings(&self) {
        self.read();
        let id = self.client_override().unwrap_or_default();
        for (_, ui, _) in self.live_windows() {
            ui.set_twitch_section_visible(true);
            if ui.get_twitch_client_id().is_empty() {
                ui.set_twitch_client_id(id.as_str().into());
            }
        }
        self.show_settings_state();
    }

    fn show_settings_state_for(&self, ui: &MainWindow) {
        let i = self.inner.borrow();
        let user = i
            .session
            .as_ref()
            .map_or("", |s| s.saved.display_name.as_str());
        ui.set_twitch_user(user.into());
        ui.set_twitch_web(i.web.is_some());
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

    fn save_client_id(&self, raw: &str) {
        let trimmed = raw.trim();
        let new = if trimmed.is_empty() {
            None
        } else if let Some(id) = twitch_login::valid_client_id(trimmed) {
            Some(id.to_string())
        } else {
            self.set_notice("Ogiltigt klient-ID. Det består av små bokstäver och siffror.");
            return;
        };
        if !self.read_only {
            let path = self.client_id_file();
            let written = match &new {
                Some(id) => twitch_vault::write_atomically(&path, id.as_bytes()),
                None => match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                },
            };
            if written.is_err() {
                self.set_notice("Klient-ID:t kunde inte sparas.");
                return;
            }
        }
        for (_, ui, _) in self.live_windows() {
            ui.set_twitch_client_id(new.clone().unwrap_or_default().into());
        }
        let notice = if new.is_some() {
            "Klient-ID sparat. Det används nästa gång du loggar in."
        } else {
            "Det inbyggda klient-ID:t används."
        };
        self.inner.borrow_mut().client_override = Some(new);
        self.set_notice(notice);
    }

    /// `Err` means the engine could not be asked now.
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
                Some(s) => (s.saved.display_name.clone(), true),
                None => (String::new(), false),
            }
        };
        if shell.get_user_name().as_str() != name {
            shell.set_user_name(name.into());
            shell.set_has_user_avatar(false);
            shell.set_user_avatar(Image::default());
        }

        let visible = *view != AccountView::None;
        let was_live = {
            let mut i = self.inner.borrow_mut();
            let ws = i.window_ui.entry(window_id).or_default();
            std::mem::replace(&mut ws.models_live, visible)
        };
        if !visible {
            if was_live {
                // Hidden Twitch tabs hold no images.
                self.switch_channel(window_id, ui, None);
                if let Some(ws) = self.inner.borrow_mut().window_ui.get_mut(&window_id) {
                    ws.sidebar_version = 0;
                }
                if !self.any_live_models() {
                    self.sidebar.set_vec(Vec::new());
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
        if rebuild || !was_live {
            self.rebuild_sidebar(&shell);
        }

        if let AccountView::Following { fed } = view {
            let version = self.inner.borrow().version;
            if *fed != version {
                // A tab that was just opened or reloaded asks for a fresh list.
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
                    if i.followed.is_empty() {
                        i.followed_error.clone()
                    } else {
                        String::new()
                    },
                ),
                None => (Vec::new(), i.stored != Stored::Read, String::new()),
            }
        };
        twitch.feed_following(&cards, loading, &message, version);
    }

    fn rebuild_sidebar(&self, shell: &TwitchShell<'_>) {
        shell.set_followed(ModelRc::from(Rc::clone(&self.sidebar)));
        let rows: Vec<SidebarChannel> = self
            .inner
            .borrow()
            .followed
            .iter()
            .take(SIDEBAR_MAX)
            .map(|c| SidebarChannel {
                login: c.login.as_str().into(),
                name: c.display_name.as_str().into(),
                title: c.title.as_str().into(),
                game: crate::twitch_util::localize_category_sv(c.game.as_str()).into(),
                viewers: format_short_sv(c.viewers).into(),
                live: c.live,
                avatar: Image::default(),
                has_avatar: false,
                has_hype_train: false,
                shared_count: 0,
            })
            .collect();
        // Rows are replaced in place so that the list keeps its scroll position.
        for (idx, mut row) in rows.iter().cloned().enumerate() {
            match self.sidebar.row_data(idx) {
                Some(old) => {
                    if old.login == row.login && old.has_avatar {
                        row.avatar = old.avatar;
                        row.has_avatar = true;
                    }
                    self.sidebar.set_row_data(idx, row);
                }
                None => self.sidebar.push(row),
            }
        }
        while self.sidebar.row_count() > rows.len() {
            self.sidebar.remove(self.sidebar.row_count() - 1);
        }
        self.load_images();
    }

    /// Asks for the images that are still missing, and tells the image cache what to keep.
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
        let (avatars, user_avatar) = {
            let i = self.inner.borrow();
            (
                i.followed
                    .iter()
                    .take(SIDEBAR_MAX)
                    .map(|c| c.avatar_url.clone())
                    .collect::<Vec<_>>(),
                i.session.as_ref().and_then(|s| s.saved.avatar_url.clone()),
            )
        };
        self.keep_images();
        for (idx, url) in avatars.iter().enumerate() {
            let Some(url) = url else { continue };
            let Some(mut row) = self.sidebar.row_data(idx) else {
                continue;
            };
            if !row.has_avatar
                && let Some(image) = first_twitch.sidebar_avatar_image(url)
            {
                row.avatar = image;
                row.has_avatar = true;
                self.sidebar.set_row_data(idx, row);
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
            .followed
            .iter()
            .take(SIDEBAR_MAX)
            .filter_map(|c| c.avatar_url.clone())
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

    fn followed(&self, epoch: u64, result: Result<Vec<StreamCard>, HelixError>) {
        let expired = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            i.followed_busy = false;
            match result {
                Ok(cards) => {
                    let changed = !i.followed_loaded
                        || !i.followed_error.is_empty()
                        || i.followed != cards;
                    i.followed_loaded = true;
                    i.followed_error.clear();
                    if changed {
                        i.followed = cards;
                        i.version += 1;
                    }
                    false
                }
                Err(HelixError::LoginRequired) => true,
                Err(err) => {
                    if let HelixError::RateLimited { retry_in } = err {
                        i.next_followed = Some(Instant::now() + retry_in.max(FOLLOWED_EVERY));
                    }
                    i.followed_loaded = true;
                    i.followed_error = err.user_message_sv();
                    i.version += 1;
                    false
                }
            }
        };
        if expired {
            self.expire();
        }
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
                    let helix = s.helix.clone();
                    let epoch = i.epoch;
                    i.following_busy.insert(channel_id.clone());
                    Some((helix, epoch, channel_id.clone()))
                }
                _ => None,
            };
            let shown = i
                .window_ui
                .get(&window_id)
                .and_then(|ws| ws.shown.as_ref().map(|(_, id)| id.clone()));
            let toggle = known.is_some() && i.web.is_some();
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
        if let Some((helix, epoch, channel_id)) = job {
            spawn_worker(move || AccountEvent::FollowingKnown {
                epoch,
                result: helix.is_following(&channel_id),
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
            if i.web.is_none() || i.follow_jobs.contains_key(&channel_id) {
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
    }

    /// Ends a job; a failed one leaves the button as it was and says so.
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
                // The followed list has changed.
                i.next_followed = None;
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
            Err(WebError::AuthRejected) => {
                self.end_follow(&channel_id, false);
                self.web_rejected();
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
        result: Result<Option<String>, HelixError>,
    ) {
        let (expired, updated_age) = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            match result {
                Ok(followed_at) => {
                    i.following_busy.remove(&channel_id);
                    // An answer from before a change that is under way would undo it.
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
                Err(HelixError::LoginRequired) => (true, None),
                // Stays unknown; the channel stays "busy" so that it is not asked again at once.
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

    /// A tab is about to leave the window: its half-typed message and reply target are put
    /// away now, so that the window it goes to finds them whichever window is synced first.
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

    /// Puts the chat box of the previous channel away and brings out the new one's.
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
        let Some((wid, ui, _)) = self.live_window(window_id) else {
            return;
        };
        let job = {
            let mut i = self.inner.borrow_mut();
            let Some((_, channel_id)) = i
                .window_ui
                .get(&wid)
                .and_then(|ws| ws.shown.clone())
            else {
                return;
            };
            if i.sending.is_some() || text.trim().is_empty() {
                return;
            }
            let Some(helix) = i.session.as_ref().map(|s| s.helix.clone()) else {
                return;
            };
            let draft = i.drafts.entry(channel_id.clone()).or_default();
            draft.input = text.clone();
            draft.error.clear();
            let reply = draft.reply.as_ref().map(|(id, _, _)| id.clone());
            i.sending = Some(channel_id.clone());
            (helix, i.epoch, channel_id, reply)
        };
        let chat = ui.global::<TwitchChannel>();
        chat.set_chat_error(SharedString::default());
        chat.set_chat_sending(true);
        let (helix, epoch, channel_id, reply) = job;
        spawn_worker(move || AccountEvent::Sent {
            epoch,
            result: helix.send_chat(&channel_id, &text, reply.as_deref()),
            channel_id,
            text,
        });
    }

    fn sent(&self, epoch: u64, channel_id: &str, text: &str, result: Result<(), SendError>) {
        let affected_windows: Vec<u64> = {
            let mut i = self.inner.borrow_mut();
            if epoch != i.epoch {
                return;
            }
            i.sending = None;
            i.window_ui
                .iter()
                .filter(|(_, ws)| ws.shown.as_ref().is_some_and(|(_, id)| id == channel_id))
                .map(|(&wid, _)| wid)
                .collect()
        };
        let expired = matches!(result, Err(SendError::Helix(HelixError::LoginRequired)));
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
        // The message itself comes back through the anonymous chat connection.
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
        let (helix, epoch) = {
            let mut i = self.inner.borrow_mut();
            let Some(helix) = i.session.as_ref().map(|s| s.helix.clone()) else {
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
            (helix, i.epoch)
        };
        let chat = ui.global::<TwitchChannel>();
        chat.set_emote_query(SharedString::default());
        chat.set_emotes(ModelRc::from(Rc::clone(&self.emotes)));
        self.fill_picker();
        spawn_worker(move || AccountEvent::UserEmotes {
            epoch,
            result: helix.user_emotes(Some(&channel_id)),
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
        result: Result<Vec<UserEmote>, HelixError>,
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
            Err(HelixError::LoginRequired) => self.expire(),
            Err(err) => {
                let wid = self.inner.borrow().picker.as_ref().map(|p| p.window_id);
                if let Some((_, ui, _)) = self.live_window(wid) {
                    ui.global::<TwitchChannel>()
                        .set_chat_error(err.user_message_sv().into());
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

    /// The model rows for the current search and group, without images yet.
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

    /// Images only for the tiles that can be seen; the others are let go.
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

    /// `twitch-account <verb> [argument]` of `SIMPLEBROWSER_SCRIPT`.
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
            "connect-web" => E::ConnectWeb,
            "web-rejected" => E::WebAuthRejected,
            "client-id" => E::SaveClientId(arg.to_string()),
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

    /// State for `dump`. No token, no addresses.
    pub fn dump_json(&self, window_id: Option<u64>) -> serde_json::Value {
        let live = self.live_window(window_id);
        let ui = live.as_ref().map(|(_, ui, _)| ui);
        let chat = ui.map(|ui| ui.global::<TwitchChannel>());
        let panel = ui.map(|ui| ui.global::<TwitchLogin>());
        let i = self.inner.borrow();
        serde_json::json!({
            "stored": format!("{:?}", i.stored),
            "logged_in": i.session.as_ref().map(|s| s.saved.login.clone()),
            "web_session": i.web.is_some(),
            "flow": match &i.flow {
                None => "none",
                Some(f) if f.completing => "completing",
                Some(_) => "waiting",
            },
            "notice": i.notice,
            "panel": panel.as_ref().map(|p| format!("{:?}", p.get_state())),
            "panel_message": panel.as_ref().map(|p| p.get_message().to_string()),
            "followed": i.followed.len(),
            "sidebar_rows": self.sidebar.row_count(),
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

/// Reads the web session of twitch.tv from the profile of `webview`. Only the values of
/// `auth-token` and `unique_id` are touched. `done` gets `None` without a usable token.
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
            // SAFETY: COM calls on the UI thread with valid out-pointers.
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
                    // Wrapped at once, so that a refused value is wiped too.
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

/// Deletes the cookies of twitch.tv and its subdomains from the profile of `webview`. Only the
/// domain of a cookie is looked at, never its value. `done` gets the number deleted.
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
                // SAFETY: COM calls on the UI thread with valid out-pointers.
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
    // An empty address means every cookie of the profile.
    unsafe { manager.GetCookies(&HSTRING::new(), &handler) }.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A stand-in for id.twitch.tv and api.twitch.tv on 127.0.0.1. Returns its origin and the
    /// requests it has had, as `METHOD /path?query | authorization | body`.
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
                let (status, reply) = respond(path, token);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (origin, log)
    }

    fn respond(path: &str, token: &str) -> (u16, String) {
        let scopes = match token {
            "goodtoken" => vec!["user:read:follows", "user:write:chat", "user:read:emotes"],
            "narrowtoken" => vec!["user:read:follows"],
            "othertoken" => vec!["user:read:follows", "user:write:chat", "user:read:emotes"],
            "webtoken0123456789012345" | "strangerweb012345678901" => vec![],
            _ if path == "/oauth2/revoke" => return (200, String::new()),
            _ => return (401, r#"{"status":401,"message":"invalid access token"}"#.into()),
        };
        let client = if token == "othertoken" {
            "someoneelse0000000000"
        } else {
            twitch_login::DEFAULT_CLIENT_ID
        };
        let user = if token == "strangerweb012345678901" {
            "999"
        } else {
            "4242"
        };
        let value = match path {
            "/oauth2/validate" => serde_json::json!({
                "client_id": client, "login": "tester", "user_id": user,
                "scopes": scopes, "expires_in": 5_000_000
            }),
            "/helix/users" => serde_json::json!({"data": [{
                "id": "4242", "login": "tester", "display_name": "Tester"
            }]}),
            "/helix/streams/followed" => serde_json::json!({"data": [{
                "user_id": "7", "user_login": "friend", "user_name": "Friend",
                "title": "hej", "game_name": "Spel", "viewer_count": 3
            }]}),
            "/helix/channels/followed" => serde_json::json!({"data": []}),
            "/helix/chat/messages" => serde_json::json!({"data": [{
                "message_id": "m1", "is_sent": true
            }]}),
            _ => serde_json::json!({}),
        };
        (200, value.to_string())
    }

    fn redirect_from(authorize: &str, token: &str) -> String {
        let state = authorize.rsplit("state=").next().unwrap();
        format!("http://localhost/#access_token={token}&state={state}&token_type=bearer")
    }

    /// The whole login against the imitation: address, redirect, check, save, load, use.
    #[test]
    fn login_from_address_to_saved_account_and_helix_calls() {
        let (origin, log) = imitation();
        let endpoints = Endpoints::loopback(&origin).unwrap();
        let dir = std::env::temp_dir().join(format!("sb-account-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("twitch_account.bin");

        let state = twitch_login::random_state().unwrap();
        let url = twitch_login::authorize_url(
            &endpoints.authorize_endpoint(),
            twitch_login::DEFAULT_CLIENT_ID,
            OAUTH_SCOPES,
            &state,
        );
        assert!(url.starts_with(&origin));

        let mut guard = twitch_login::Guard::default();
        guard.bind(5, state, Instant::now());
        assert!(guard.intercept(5, &redirect_from(&url, "goodtoken"), Instant::now()));
        let Some((5, Redirect::Token(token))) = guard.take_outcome() else {
            panic!("no token");
        };

        let done = complete_login(
            &endpoints,
            twitch_login::DEFAULT_CLIENT_ID,
            token,
            Some(&file),
        )
        .unwrap();
        assert!(done.stored);
        assert_eq!(done.saved.login, "tester");
        assert!(done.saved.expires_at_unix > now_unix());

        let saved = twitch_vault::load(&file).expect("saved");
        assert_eq!(saved, done.saved);
        let helix = endpoints.implicit_client(
            saved.client_id.clone(),
            saved.token.expose().to_string(),
            saved.expires_at_unix,
            saved.user_id.clone(),
        );
        let followed = helix.followed_live().unwrap();
        assert_eq!(followed[0].login, "friend");
        assert_eq!(helix.is_following("7").unwrap(), None);
        helix.send_chat("7", "hej", None).unwrap();
        assert!(still_same_login(
            &saved,
            &endpoints.validate(saved.token.expose()).unwrap()
        ));
        endpoints
            .revoke(&saved.client_id, saved.token.expose())
            .unwrap();

        let log = log.lock().unwrap();
        // The token goes in headers and the revoke form only, never in an address.
        for line in log.iter() {
            let target = line.split(" | ").next().unwrap();
            assert!(!target.contains("goodtoken"), "{target}");
        }
        assert!(log.iter().any(|l| l.starts_with("POST /helix/chat/messages")
            && l.contains("Bearer goodtoken")
            && l.contains("\"message\":\"hej\"")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn web_session_is_only_taken_for_the_same_account() {
        let (origin, log) = imitation();
        let endpoints = Endpoints::loopback(&origin).unwrap();
        let check = |token: &str| {
            let cookies = WebCookies {
                token: Secret::new(token.into()),
                device_id: Some(Secret::new("device".into())),
            };
            check_web_session(&endpoints, cookies, "4242")
        };
        let web = check("webtoken0123456789012345").unwrap();
        assert_eq!(web.user_id, "4242");
        assert_eq!(web.device_id.as_ref().map(Secret::expose), Some("device"));
        assert_eq!(
            check("strangerweb012345678901"),
            Err(WebRefused::OtherAccount)
        );
        assert_eq!(check("expiredweb0123456789012"), Err(WebRefused::Invalid));
        for line in log.lock().unwrap().iter() {
            assert!(line.starts_with("GET /oauth2/validate | "), "{line}");
        }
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
        for no in [String::new(), "a".repeat(65), "a b".into(), "a\r\n".into(), "ö".into()] {
            assert!(!valid_device_id(&no), "{no:?}");
        }
    }

    #[test]
    fn unusable_tokens_are_refused_and_not_saved() {
        let (origin, _log) = imitation();
        let endpoints = Endpoints::loopback(&origin).unwrap();
        let dir = std::env::temp_dir().join(format!("sb-account-bad-{}", std::process::id()));
        let file = dir.join("twitch_account.bin");
        for token in ["expiredtoken", "narrowtoken", "othertoken"] {
            let err = complete_login(
                &endpoints,
                twitch_login::DEFAULT_CLIENT_ID,
                Secret::new(token.into()),
                Some(&file),
            )
            .unwrap_err();
            assert!(!err.contains(token), "{err}");
            assert!(!file.exists(), "{token}");
        }
    }

    #[test]
    fn events_do_not_print_tokens() {
        let saved = Saved {
            client_id: "c".into(),
            token: Secret::new("topsecret".into()),
            user_id: "1".into(),
            login: "l".into(),
            display_name: "L".into(),
            avatar_url: None,
            expires_at_unix: 0,
        };
        let event = AccountEvent::Completed {
            epoch: 1,
            result: Ok(Completed {
                saved,
                stored: true,
            }),
        };
        assert!(!format!("{event:?}").contains("topsecret"));

        let secret = || Secret::new("topsecret".into());
        let web = WebSaved {
            token: secret(),
            user_id: "1".into(),
            device_id: Some(secret()),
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
            AccountEvent::WebChecked {
                epoch: 1,
                result: Ok(web.clone()),
            },
            AccountEvent::Loaded {
                epoch: 1,
                saved: None,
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
        // Logged out -> always LoggedOut.
        assert_eq!(TwitchAccount::resolve_follow_age(&inner, "42"), FollowAge::LoggedOut);

        let endpoints = Endpoints::loopback("http://127.0.0.1:1").unwrap();
        let saved = Saved {
            client_id: "cid".into(),
            token: Secret::new("tok".into()),
            user_id: "7".into(),
            login: "me".into(),
            display_name: "Me".into(),
            avatar_url: None,
            expires_at_unix: 0,
        };
        let helix = endpoints.implicit_client(
            saved.client_id.clone(),
            saved.token.expose().to_string(),
            0,
            saved.user_id.clone(),
        );
        inner.session = Some(Session { saved, helix });

        // Broadcaster's own channel.
        assert_eq!(
            TwitchAccount::resolve_follow_age(&inner, "7"),
            FollowAge::FollowingSince(Some(0))
        );
        // Unknown channel while lookup is in flight.
        assert_eq!(TwitchAccount::resolve_follow_age(&inner, "42"), FollowAge::Unknown);

        // Confirmed not following.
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

        // Confirmed following with timestamp.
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
