//! Anonymous Twitch IRC chat client over TLS with pure IRCv3 parsing.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use native_tls::{TlsConnector, TlsStream};

use crate::client::{EmoteMap, next_random_u32};
use crate::route::is_valid_channel_login;

const TWITCH_IRC_HOST: &str = "irc.chat.twitch.tv";
const TWITCH_IRC_PORT: u16 = 6697;

const CHAT_STACK_SIZE: usize = 256 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Handshake, writes and the server's first answer.
const IO_TIMEOUT: Duration = Duration::from_secs(8);
const OPEN_DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const STABLE_SESSION: Duration = Duration::from_secs(30);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(6 * 60);
const KEEPALIVE_PONG_TIMEOUT: Duration = Duration::from_secs(10);
const BACKOFF_SECS: &[u64] = &[1, 2, 5, 10, 30];

/// Viewer follow relationship relative to the current channel, used to decide
/// whether followers-only mode applies to the viewer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FollowAge {
    /// Anonymous viewer: followers-only applies.
    #[default]
    LoggedOut,
    /// Logged in, follow status still unknown/loading: avoid flashing followers-only.
    Unknown,
    /// Logged in, confirmed not following.
    NotFollowing,
    /// Logged in, confirmed following since UTC Unix seconds (`None` if timestamp missing).
    FollowingSince(Option<i64>),
}

/// Active chat modes for a channel, kept in sync with IRC `ROOMSTATE`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomState {
    pub emote_only: bool,
    /// `None` = off (`-1`), `Some(0)` = all followers, `Some(n)` = N minutes.
    pub followers_only_mins: Option<u32>,
    pub subs_only: bool,
    /// `0` = off, `> 0` = seconds between messages.
    pub slow_secs: u32,
    pub r9k: bool,
}

/// Full or partial chat mode update parsed from an IRC `ROOMSTATE` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomStateUpdate {
    pub emote_only: Option<bool>,
    /// `Some(None)` = turned off (`-1`), `Some(Some(0))` = all followers, `Some(Some(n))` = N minutes.
    pub followers_only_mins: Option<Option<u32>>,
    pub subs_only: Option<bool>,
    pub slow_secs: Option<u32>,
    pub r9k: Option<bool>,
}

impl RoomStateUpdate {
    pub fn is_empty(&self) -> bool {
        self.emote_only.is_none()
            && self.followers_only_mins.is_none()
            && self.subs_only.is_none()
            && self.slow_secs.is_none()
            && self.r9k.is_none()
    }

    pub(crate) fn from_tags(tags: &HashMap<String, String>) -> Self {
        let parse_bool_tag = |key: &str| match tags.get(key).map(String::as_str) {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
        let followers_only_mins = tags.get("followers-only").and_then(|v| {
            let n = v.trim().parse::<i64>().ok()?;
            if n < 0 {
                Some(None)
            } else {
                Some(Some(n.min(i64::from(u32::MAX)) as u32))
            }
        });
        let slow_secs = tags
            .get("slow")
            .and_then(|v| v.trim().parse::<u32>().ok());
        Self {
            emote_only: parse_bool_tag("emote-only"),
            followers_only_mins,
            subs_only: parse_bool_tag("subs-only"),
            slow_secs,
            r9k: parse_bool_tag("r9k"),
        }
    }
}

impl RoomState {
    pub fn apply(&mut self, update: &RoomStateUpdate) {
        if let Some(v) = update.emote_only {
            self.emote_only = v;
        }
        if let Some(v) = update.followers_only_mins {
            self.followers_only_mins = v;
        }
        if let Some(v) = update.subs_only {
            self.subs_only = v;
        }
        if let Some(v) = update.slow_secs {
            self.slow_secs = v;
        }
        if let Some(v) = update.r9k {
            self.r9k = v;
        }
    }

    pub fn is_any_active(&self) -> bool {
        self.emote_only
            || self.followers_only_mins.is_some()
            || self.subs_only
            || self.slow_secs > 0
            || self.r9k
    }

    /// Returns whether followers-only mode currently restricts a viewer with `follow` status.
    pub fn followers_only_applies(&self, follow: FollowAge, now_unix_secs: i64) -> bool {
        let Some(mins) = self.followers_only_mins else {
            return false;
        };
        match follow {
            FollowAge::LoggedOut | FollowAge::NotFollowing => true,
            FollowAge::Unknown | FollowAge::FollowingSince(None) => false,
            FollowAge::FollowingSince(Some(followed_at)) => {
                if mins == 0 {
                    false
                } else {
                    now_unix_secs < followed_at.saturating_add(i64::from(mins).saturating_mul(60))
                }
            }
        }
    }

    /// Returns the UTC Unix second when a currently active followers-only wait expires
    /// for a follower whose `followed_at` timestamp is known.
    pub fn followers_only_expires_at(
        &self,
        follow: FollowAge,
        now_unix_secs: i64,
    ) -> Option<i64> {
        let mins = self.followers_only_mins?;
        if mins == 0 {
            return None;
        }
        let FollowAge::FollowingSince(Some(followed_at)) = follow else {
            return None;
        };
        let expires = followed_at.saturating_add(i64::from(mins).saturating_mul(60));
        (now_unix_secs < expires).then_some(expires)
    }

    /// Formats the active chat modes that apply to a viewer with `follow` status
    /// into a single Swedish summary row (empty if none apply).
    pub fn format_modes_sv_for(&self, follow: FollowAge, now_unix_secs: i64) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.emote_only {
            parts.push("Chatt med endast emotes".to_string());
        }
        if let Some(mins) = self.followers_only_mins
            && self.followers_only_applies(follow, now_unix_secs)
        {
            parts.push(format_followers_only_sv(mins));
        }
        if self.subs_only {
            parts.push("Chatt endast för prenumeranter".to_string());
        }
        if self.slow_secs > 0 {
            parts.push(format!("Långsam chatt ({} s)", self.slow_secs));
        }
        if self.r9k {
            parts.push("Endast unika meddelanden".to_string());
        }
        parts.join(" · ")
    }

    /// Formats the active chat modes into a single Swedish summary row (empty if none are active).
    pub fn format_modes_sv(&self) -> String {
        self.format_modes_sv_for(FollowAge::LoggedOut, 0)
    }
}

fn format_followers_only_sv(mins: u32) -> String {
    match mins {
        0 => "Chatt endast för följare".to_string(),
        1 => "Chatt endast för följare (1 minut)".to_string(),
        m if m < 60 => format!("Chatt endast för följare ({m} minuter)"),
        60 => "Chatt endast för följare (1 timme)".to_string(),
        m if m.is_multiple_of(60) && m < 60 * 24 => {
            format!("Chatt endast för följare ({} timmar)", m / 60)
        }
        m if m == 60 * 24 => "Chatt endast för följare (1 dag)".to_string(),
        m if m.is_multiple_of(60 * 24) && m < 60 * 24 * 7 => {
            format!("Chatt endast för följare ({} dagar)", m / (60 * 24))
        }
        m if m == 60 * 24 * 7 => "Chatt endast för följare (1 vecka)".to_string(),
        m if m.is_multiple_of(60 * 24 * 7) => {
            format!("Chatt endast för följare ({} veckor)", m / (60 * 24 * 7))
        }
        m => format!("Chatt endast för följare ({m} minuter)"),
    }
}

/// Events delivered by [`ChatConnection`] to its callback sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    Connected,
    Message(ChatMessage),
    RoomState(RoomStateUpdate),
    ClearAll,
    ClearUser { login: String },
    DeleteMessage { id: String },
    Notice {
        msg_id: Option<String>,
        text: String,
    },
    Disconnected { retry_in_secs: u64 },
}

/// Accent stripe color for a Twitch `/announce` message (`msg-param-color`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnouncementColor {
    Primary,
    Blue,
    Green,
    Orange,
    Purple,
}

impl AnnouncementColor {
    pub fn from_tag(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "BLUE" => Self::Blue,
            "GREEN" => Self::Green,
            "ORANGE" => Self::Orange,
            "PURPLE" => Self::Purple,
            _ => Self::Primary,
        }
    }
}

/// Category of a Twitch `USERNOTICE` system line for Twitch-style styling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SystemKind {
    #[default]
    None,
    Sub,
    Gift,
    Raid,
    Other,
}

/// Formats a Twitch username using the localized pattern `DisplayName (login)` when the
/// display name differs beyond ASCII case (e.g., Japanese/Korean/Cyrillic localized names).
pub fn format_localized_display_name(display_name: &str, login: &str) -> String {
    let dn = display_name.trim();
    let lg = login.trim();
    if dn.is_empty() {
        return lg.to_string();
    }
    if lg.is_empty() || dn.eq_ignore_ascii_case(lg) {
        return dn.to_string();
    }
    format!("{dn} ({lg})")
}

/// A parsed Twitch chat or system message (`PRIVMSG` / `USERNOTICE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub color: Option<[u8; 3]>,
    pub badges: Vec<(String, String)>,
    pub fragments: Vec<Fragment>,
    pub is_action: bool,
    pub reply_to: Option<String>,
    pub reply_parent_id: Option<String>,
    pub reply_body: Option<String>,
    pub is_highlight: bool,
    pub bits: u32,
    pub system_text: Option<String>,
    pub system_kind: SystemKind,
    pub gift_count: u32,
    pub announcement: Option<AnnouncementColor>,
}

/// A single rendered segment within a [`ChatMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fragment {
    Text(String),
    Emote { id: String, name: String },
    ImageEmote { name: String, url: String },
}

/// Returns the default 1.0-scale URL (animated GIF when available, otherwise PNG)
/// for a Twitch emote ID.
pub fn twitch_emote_url(id: &str) -> String {
    format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/default/dark/1.0")
}

/// Returns the human-readable provider label for an emote image URL.
pub fn emote_provider_from_url(url: &str) -> &'static str {
    let Some(host) = crate::http::https_host(url) else {
        return "";
    };
    if host.eq_ignore_ascii_case("static-cdn.jtvnw.net") {
        "Twitch"
    } else if host.eq_ignore_ascii_case("cdn.7tv.app") {
        "7TV"
    } else if host.eq_ignore_ascii_case("cdn.betterttv.net") {
        "BetterTTV"
    } else if host.eq_ignore_ascii_case("cdn.frankerfacez.com")
        || host.eq_ignore_ascii_case("cdn2.frankerfacez.com")
    {
        "FrankerFaceZ"
    } else {
        ""
    }
}

/// Derives the 2x/3x preview image URL for a known emote provider from its 1x URL.
pub fn emote_large_url(url: &str) -> String {
    match emote_provider_from_url(url) {
        "Twitch" => {
            if let Some(prefix) = url.strip_suffix("/1.0") {
                return format!("{prefix}/3.0");
            }
        }
        "7TV" => {
            if let Some(prefix) = url.strip_suffix("/1x.webp") {
                return format!("{prefix}/3x.webp");
            }
            if let Some(prefix) = url.strip_suffix("/1x_static.webp") {
                return format!("{prefix}/3x_static.webp");
            }
            if let Some(prefix) = url.strip_suffix("/1x.png") {
                return format!("{prefix}/3x.png");
            }
        }
        "BetterTTV" => {
            if let Some(prefix) = url.strip_suffix("/1x.webp") {
                return format!("{prefix}/3x.webp");
            }
            if let Some(prefix) = url.strip_suffix("/1x") {
                return format!("{prefix}/3x");
            }
        }
        "FrankerFaceZ" => {
            if let Some(prefix) = url.strip_suffix("/1") {
                return format!("{prefix}/2");
            }
        }
        _ => {}
    }
    url.to_string()
}

/// Returns a Swedish system line for known Twitch IRC `NOTICE` `msg-id`s, or falls back to
/// Twitch's raw notice text when unknown.
pub fn notice_text_sv(msg_id: Option<&str>, raw_text: &str) -> String {
    let fallback = || raw_text.trim().to_string();
    let Some(id) = msg_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback();
    };
    match id {
        "emote_only_on" => "Chatten är nu i läget endast emotes.".to_string(),
        "emote_only_off" => "Chatten är inte längre i läget endast emotes.".to_string(),
        "already_emote_only_on" => "Chatten är redan i läget endast emotes.".to_string(),
        "already_emote_only_off" => "Chatten är inte i läget endast emotes.".to_string(),
        "subs_on" => "Chatten är nu endast för prenumeranter.".to_string(),
        "subs_off" => "Chatten är inte längre endast för prenumeranter.".to_string(),
        "already_subs_on" => "Chatten är redan endast för prenumeranter.".to_string(),
        "already_subs_off" => "Chatten är inte endast för prenumeranter.".to_string(),
        "slow_on" => match extract_slow_seconds(raw_text) {
            Some(secs) => format!("Långsam chatt är nu aktiverad ({secs} s)."),
            None => "Långsam chatt är nu aktiverad.".to_string(),
        },
        "slow_off" => "Långsam chatt är inte längre aktiverad.".to_string(),
        "followers_on" | "followers_on_zero" => "Chatten är nu endast för följare.".to_string(),
        "followers_off" => "Chatten är inte längre endast för följare.".to_string(),
        "r9k_on" => "Chatten kräver nu unika meddelanden.".to_string(),
        "r9k_off" => "Chatten kräver inte längre unika meddelanden.".to_string(),
        "already_r9k_on" => "Chatten kräver redan unika meddelanden.".to_string(),
        "already_r9k_off" => "Chatten kräver inte unika meddelanden.".to_string(),
        "msg_emoteonly" => {
            "Meddelandet kunde inte skickas: chatten har endast emotes.".to_string()
        }
        "msg_subsonly" => {
            "Meddelandet kunde inte skickas: chatten är endast för prenumeranter.".to_string()
        }
        "msg_followersonly" | "msg_followersonly_followed" | "msg_followersonly_zero" => {
            "Meddelandet kunde inte skickas: chatten är endast för följare.".to_string()
        }
        "msg_slowmode" => {
            "Meddelandet kunde inte skickas: långsam chatt är aktiv.".to_string()
        }
        "msg_r9k" => {
            "Meddelandet kunde inte skickas: chatten kräver unika meddelanden.".to_string()
        }
        "msg_duplicate" => "Samma meddelande kan inte skickas två gånger i rad.".to_string(),
        "msg_banned" => "Du är avstängd från den här chatten.".to_string(),
        "msg_timedout" => "Du har fått en timeout i den här chatten.".to_string(),
        "msg_ratelimit" => "Du skickar meddelanden för snabbt. Vänta en stund.".to_string(),
        "msg_rejected" | "msg_rejected_mandatory" => {
            "Meddelandet blockerades av kanalens moderering.".to_string()
        }
        "msg_verified_email" => "Chatten kräver verifierad e-postadress på Twitch.".to_string(),
        "msg_requires_verified_phone_number" => {
            "Chatten kräver verifierat telefonnummer på Twitch.".to_string()
        }
        "msg_bad_characters" => "Meddelandet innehåller ogiltiga tecken.".to_string(),
        "msg_channel_suspended" => "Kanalen är avstängd.".to_string(),
        "msg_suspended" => "Kontot är avstängt.".to_string(),
        "msg_room_not_found" => "Chattrummet hittades inte.".to_string(),
        "msg_facebook" => "Meddelandet kunde inte skickas.".to_string(),
        "msg_banned_email_alias" => "Du kan inte chatta med det här kontot.".to_string(),
        _ => fallback(),
    }
}

fn extract_slow_seconds(raw_text: &str) -> Option<u32> {
    let words: Vec<&str> = raw_text.split_whitespace().collect();
    for pair in words.windows(2) {
        if let Ok(n) = pair[0].parse::<u32>()
            && n > 0
            && pair[1].to_ascii_lowercase().starts_with("second")
        {
            return Some(n);
        }
    }
    None
}

/// Extracts an `http://`, `https://`, or `www.` link from a single whitespace-delimited chat
/// word, separating any wrapping punctuation. Returns `(leading, display, url, trailing)`.
pub fn extract_chat_link(word: &str) -> Option<(&str, &str, String, &str)> {
    let lead_len = word
        .find(|c: char| !matches!(c, '(' | '[' | '<' | '"' | '\''))
        .unwrap_or(word.len());
    let (leading, mut core) = word.split_at(lead_len);
    if core.is_empty() {
        return None;
    }

    let mut trail_start = core.len();
    while let Some(ch) = core[..trail_start].chars().next_back() {
        let strip = match ch {
            '.' | ',' | '!' | '?' | ';' | ':' | '>' | '"' | '\'' => true,
            ')' => {
                let open = core[..trail_start].chars().filter(|&c| c == '(').count();
                let close = core[..trail_start].chars().filter(|&c| c == ')').count();
                close > open
            }
            ']' => {
                let open = core[..trail_start].chars().filter(|&c| c == '[').count();
                let close = core[..trail_start].chars().filter(|&c| c == ']').count();
                close > open
            }
            _ => false,
        };
        if strip {
            trail_start -= ch.len_utf8();
        } else {
            break;
        }
    }
    let trailing = &core[trail_start..];
    core = &core[..trail_start];
    if core.is_empty() || core.chars().any(char::is_control) {
        return None;
    }

    let lower = core.to_ascii_lowercase();
    let (after_scheme, normalized) = if lower.starts_with("https://") {
        (&core[8..], format!("https://{}", &core[8..]))
    } else if lower.starts_with("http://") {
        (&core[7..], format!("http://{}", &core[7..]))
    } else if lower.starts_with("www.") {
        (core, format!("https://{core}"))
    } else {
        return None;
    };

    let host_port = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = match host_port.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host_port,
    };
    if !is_plausible_link_host(host) {
        return None;
    }

    Some((leading, core, normalized, trailing))
}

fn is_plausible_link_host(host: &str) -> bool {
    if host.len() < 4 || host.len() > 253 || !host.contains('.') {
        return false;
    }
    let mut last_label = "";
    for label in host.split('.') {
        if label.is_empty()
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        last_label = label;
    }
    last_label.len() >= 2 && last_label.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Parses a single raw IRCv3 line into a [`ChatEvent`] (used by tests and script commands).
pub fn parse_irc_event(raw: &str) -> Option<ChatEvent> {
    let parsed = parse_irc_line(raw)?;
    irc_to_chat_event(&parsed)
}

/// Replaces whole whitespace-delimited words in [`Fragment::Text`] segments that match
/// an entry in `map` with [`Fragment::ImageEmote`].
pub fn apply_third_party(msg: &mut ChatMessage, map: &EmoteMap) {
    if map.is_empty() || msg.fragments.is_empty() {
        return;
    }

    let old = std::mem::take(&mut msg.fragments);
    let mut out = Vec::with_capacity(old.len());

    for frag in old {
        match frag {
            Fragment::Text(text) => {
                let mut pending = String::new();
                let mut pos = 0;
                while pos < text.len() {
                    let rest = &text[pos..];
                    let ch = rest.chars().next().unwrap();
                    if ch.is_whitespace() {
                        let ws_len = rest
                            .find(|c: char| !c.is_whitespace())
                            .unwrap_or(rest.len());
                        pending.push_str(&rest[..ws_len]);
                        pos += ws_len;
                    } else {
                        let word_len = rest
                            .find(|c: char| c.is_whitespace())
                            .unwrap_or(rest.len());
                        let word = &rest[..word_len];
                        if let Some(url) = map.get(word) {
                            if !pending.is_empty() {
                                out.push(Fragment::Text(std::mem::take(&mut pending)));
                            }
                            out.push(Fragment::ImageEmote {
                                name: word.to_string(),
                                url: url.to_string(),
                            });
                        } else {
                            pending.push_str(word);
                        }
                        pos += word_len;
                    }
                }
                if !pending.is_empty() {
                    out.push(Fragment::Text(pending));
                }
            }
            other => out.push(other),
        }
    }

    msg.fragments = out;
}

/// The socket of the current connect attempt or session.
#[derive(Default)]
struct SocketSlot {
    /// Only the helper of this attempt may store a socket.
    attempt: u64,
    socket: Option<TcpStream>,
}

impl SocketSlot {
    fn close(&mut self) {
        if let Some(sock) = self.socket.take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }
}

/// Shared between the handle, the chat thread and the connect helper.
struct ChatControl {
    stop: AtomicBool,
    socket: Mutex<SocketSlot>,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

impl ChatControl {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            socket: Mutex::new(SocketSlot::default()),
            wake_lock: Mutex::new(()),
            wake_cv: Condvar::new(),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.close_socket();
        // Taking the lock first means a sleeper cannot miss the notification.
        drop(self.wake_lock.lock());
        self.wake_cv.notify_all();
    }

    fn slot(&self) -> MutexGuard<'_, SocketSlot> {
        self.socket.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close_socket(&self) {
        self.slot().close();
    }

    /// Starts a connect attempt, which supersedes all earlier ones.
    fn begin_attempt(&self) -> u64 {
        let mut slot = self.slot();
        slot.close();
        slot.attempt += 1;
        slot.attempt
    }

    /// Gives up on `attempt`: its socket is closed and it cannot store another.
    fn cancel_attempt(&self, attempt: u64) {
        let mut slot = self.slot();
        if slot.attempt == attempt {
            slot.close();
            slot.attempt += 1;
        }
    }

    fn is_cancelled(&self, attempt: u64) -> bool {
        self.is_stopped() || self.slot().attempt != attempt
    }

    /// Stores the socket so that it can be shut down from outside. Returns `false`,
    /// without touching the current one, if `attempt` is no longer wanted.
    fn set_socket(&self, attempt: u64, stream: TcpStream) -> bool {
        let mut slot = self.slot();
        // `request_stop` sets the flag before taking this lock.
        if self.is_stopped() || slot.attempt != attempt {
            let _ = stream.shutdown(Shutdown::Both);
            return false;
        }
        slot.socket = Some(stream);
        true
    }

    /// Returns `false` if a stop was requested.
    fn sleep(&self, duration: Duration) -> bool {
        if let Ok(guard) = self.wake_lock.lock() {
            let _unused = self
                .wake_cv
                .wait_timeout_while(guard, duration, |_| !self.is_stopped());
        }
        !self.is_stopped()
    }
}

/// Active anonymous Twitch IRC chat connection.
///
/// Dropping [`ChatConnection`] signals shutdown and returns immediately without joining
/// the background thread; the thread ends and the socket closes within ~1 second. A
/// DNS lookup or TCP connect that is in progress at that moment finishes (at most a
/// few seconds) on a short-lived helper thread, which then closes the socket.
///
/// The sink runs on the chat thread. A call already in progress when the handle is
/// dropped completes; no new events are delivered after that.
pub struct ChatConnection {
    ctrl: Arc<ChatControl>,
}

impl ChatConnection {
    /// Connects asynchronously on a dedicated low-stack background thread to `login`'s chat.
    pub fn connect(login: &str, sink: Box<dyn Fn(ChatEvent) + Send>) -> Self {
        Self::connect_to(TWITCH_IRC_HOST, TWITCH_IRC_PORT, login, sink)
    }

    fn connect_to(
        host: &str,
        port: u16,
        login: &str,
        sink: Box<dyn Fn(ChatEvent) + Send>,
    ) -> Self {
        let ctrl = Arc::new(ChatControl::new());
        let channel = login.trim().to_ascii_lowercase();
        let host = host.to_string();
        let ctrl_bg = Arc::clone(&ctrl);

        // If the thread cannot be spawned there is nothing to report it on: the
        // sink moved into it.
        let _ = thread::Builder::new()
            .name("sb-twitch-chat".to_string())
            .stack_size(CHAT_STACK_SIZE)
            .spawn(move || {
                let emit = |event: ChatEvent| {
                    if !ctrl_bg.is_stopped() {
                        sink(event);
                    }
                };
                if is_valid_channel_login(&channel) {
                    run_chat_loop(&host, port, &channel, &ctrl_bg, &emit);
                } else {
                    emit(ChatEvent::Notice {
                        msg_id: None,
                        text: "Ogiltigt kanalnamn.".to_string(),
                    });
                }
            });

        Self { ctrl }
    }
}

impl Drop for ChatConnection {
    fn drop(&mut self) {
        self.ctrl.request_stop();
    }
}

fn run_chat_loop(
    host: &str,
    port: u16,
    channel: &str,
    ctrl: &Arc<ChatControl>,
    emit: &dyn Fn(ChatEvent),
) {
    let mut attempt: usize = 0;

    while !ctrl.is_stopped() {
        let end = run_session(host, port, channel, ctrl, emit);
        ctrl.close_socket();

        if ctrl.is_stopped() {
            break;
        }

        let delay_ms = reconnect_delay_ms(&end, &mut attempt);
        emit(ChatEvent::Disconnected {
            retry_in_secs: delay_ms.div_ceil(1000).max(1),
        });
        if !ctrl.sleep(Duration::from_millis(delay_ms)) {
            break;
        }
    }
}

/// How long to wait before reconnecting. `attempt` counts the failures in a row.
fn reconnect_delay_ms(end: &SessionEnd, attempt: &mut usize) -> u64 {
    if end.stable {
        *attempt = 0;
        // A routine server restart: come back quickly.
        if end.server_asked {
            return 1000;
        }
    }
    let delay = backoff_with_jitter_ms(*attempt);
    *attempt = attempt.saturating_add(1);
    delay
}

struct SessionEnd {
    /// The server sent RECONNECT.
    server_asked: bool,
    /// The session was joined long enough to reset the backoff.
    stable: bool,
}

type Tls = TlsStream<TcpStream>;

/// DNS, TCP and TLS. None of these can be interrupted, so they run on a helper
/// thread that is simply abandoned if a stop is requested or it takes too long.
fn open_connection(host: &str, port: u16, ctrl: &Arc<ChatControl>) -> Option<Tls> {
    let (tx, rx) = mpsc::sync_channel(1);
    let host = host.to_string();
    let helper_ctrl = Arc::clone(ctrl);
    let attempt = ctrl.begin_attempt();
    let deadline = Instant::now() + OPEN_DEADLINE;
    thread::Builder::new()
        .name("sb-twitch-connect".to_string())
        .stack_size(CHAT_STACK_SIZE)
        .spawn(move || {
            let _ = tx.send(connect_blocking(
                &host,
                port,
                &helper_ctrl,
                attempt,
                deadline,
            ));
        })
        .ok()?;

    while !ctrl.is_stopped() && Instant::now() < deadline {
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(Some(tls)) => return Some(tls),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    ctrl.cancel_attempt(attempt);
    None
}

/// `deadline` bounds all address attempts together.
fn connect_blocking(
    host: &str,
    port: u16,
    ctrl: &ChatControl,
    attempt: u64,
    deadline: Instant,
) -> Option<Tls> {
    let mut addrs = (host, port).to_socket_addrs().ok()?;
    let tcp = loop {
        let addr = addrs.next()?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || ctrl.is_cancelled(attempt) {
            return None;
        }
        if let Ok(tcp) = TcpStream::connect_timeout(&addr, left.min(CONNECT_TIMEOUT)) {
            break tcp;
        }
    };
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    tcp.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    if !ctrl.set_socket(attempt, tcp.try_clone().ok()?) {
        return None;
    }
    TlsConnector::new().ok()?.connect(host, tcp).ok()
}

/// Writes in blocking mode (with the write timeout), then returns to polling mode.
fn send(tls: &mut Tls, data: &str) -> io::Result<()> {
    tls.get_ref().set_nonblocking(false)?;
    tls.write_all(data.as_bytes())?;
    tls.flush()?;
    tls.get_ref().set_nonblocking(true)
}

fn run_session(
    host: &str,
    port: u16,
    channel: &str,
    ctrl: &Arc<ChatControl>,
    emit: &dyn Fn(ChatEvent),
) -> SessionEnd {
    let mut joined_at: Option<Instant> = None;
    let server_asked = match open_connection(host, port, ctrl) {
        Some(tls) => read_session(tls, channel, ctrl, emit, &mut joined_at),
        None => false,
    };
    SessionEnd {
        server_asked,
        stable: joined_at.is_some_and(|at| at.elapsed() >= STABLE_SESSION),
    }
}

/// Runs until the connection is lost. Returns `true` if the server asked for a reconnect.
///
/// The socket is non-blocking and polled: a blocking read that times out leaves a
/// Windows socket in an undefined state.
fn read_session(
    mut tls: Tls,
    channel: &str,
    ctrl: &ChatControl,
    emit: &dyn Fn(ChatEvent),
    joined_at: &mut Option<Instant>,
) -> bool {
    let nick = format!("justinfan{}", 10000 + (next_random_u32() % 900_000));
    let handshake = format!(
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\nNICK {nick}\r\nJOIN #{channel}\r\n"
    );
    if send(&mut tls, &handshake).is_err() {
        return false;
    }

    let mut read_buf = [0u8; 4096];
    let mut lines = LineBuffer::default();
    let started = Instant::now();
    let mut last_rx: Option<Instant> = None;
    let mut ping_sent_at: Option<Instant> = None;

    while !ctrl.is_stopped() {
        match tls.read(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => {
                last_rx = Some(Instant::now());
                ping_sent_at = None;

                let flow = lines.push(&read_buf[..n], |line| {
                    match handle_irc_line(line, &nick, joined_at, emit) {
                        LineAction::None => ControlFlow::Continue(()),
                        LineAction::Pong(payload) => {
                            let reply = format!("PONG :{payload}\r\n");
                            match send(&mut tls, &reply) {
                                Ok(()) => ControlFlow::Continue(()),
                                Err(_) => ControlFlow::Break(false),
                            }
                        }
                        LineAction::Reconnect => ControlFlow::Break(true),
                    }
                });
                if let ControlFlow::Break(server_asked) = flow {
                    return server_asked;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                match (ping_sent_at, last_rx) {
                    (Some(sent), _) if sent.elapsed() >= KEEPALIVE_PONG_TIMEOUT => break,
                    (None, None) if started.elapsed() >= IO_TIMEOUT => break,
                    (None, Some(rx)) if rx.elapsed() >= KEEPALIVE_IDLE => {
                        if send(&mut tls, "PING :sb-keepalive\r\n").is_err() {
                            break;
                        }
                        ping_sent_at = Some(Instant::now());
                    }
                    _ => {}
                }
                ctrl.sleep(POLL_INTERVAL);
            }
            Err(_) => break,
        }
    }

    false
}

/// Splits the byte stream into lines. Lines over [`MAX_LINE_BYTES`] are dropped whole.
#[derive(Default)]
struct LineBuffer {
    line: Vec<u8>,
    discarding: bool,
}

impl LineBuffer {
    fn push<B>(
        &mut self,
        data: &[u8],
        mut on_line: impl FnMut(&str) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        for &b in data {
            if b == b'\n' {
                if !std::mem::take(&mut self.discarding) {
                    let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
                    if !line.is_empty() {
                        let flow = on_line(&String::from_utf8_lossy(line));
                        if flow.is_break() {
                            self.line.clear();
                            return flow;
                        }
                    }
                }
                self.line.clear();
            } else if !self.discarding {
                if self.line.len() >= MAX_LINE_BYTES {
                    self.discarding = true;
                    self.line.clear();
                } else {
                    self.line.push(b);
                }
            }
        }
        ControlFlow::Continue(())
    }
}

enum LineAction {
    None,
    Pong(String),
    Reconnect,
}

fn handle_irc_line(
    line: &str,
    our_nick: &str,
    joined_at: &mut Option<Instant>,
    emit: &dyn Fn(ChatEvent),
) -> LineAction {
    let Some(parsed) = parse_irc_line(line) else {
        return LineAction::None;
    };

    let joined = match parsed.command.as_str() {
        "PING" => return LineAction::Pong(parsed.trailing.unwrap_or_default()),
        "PONG" => return LineAction::None,
        "RECONNECT" => return LineAction::Reconnect,
        "JOIN" => parsed
            .prefix_nick()
            .is_some_and(|n| n.eq_ignore_ascii_case(our_nick)),
        "ROOMSTATE" => {
            if joined_at.is_none() {
                *joined_at = Some(Instant::now());
                emit(ChatEvent::Connected);
            }
            if let Some(event) = irc_to_chat_event(&parsed) {
                emit(event);
            }
            return LineAction::None;
        }
        _ => {
            if let Some(event) = irc_to_chat_event(&parsed) {
                emit(event);
            }
            return LineAction::None;
        }
    };

    if joined && joined_at.is_none() {
        *joined_at = Some(Instant::now());
        emit(ChatEvent::Connected);
    }

    LineAction::None
}

fn backoff_with_jitter_ms(attempt: usize) -> u64 {
    let base_secs = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];
    let base_ms = base_secs * 1000;
    // ±20% jitter
    let span = (base_ms / 5).max(1);
    let rand_offset = (next_random_u32() as u64) % (span * 2 + 1);
    (base_ms - span + rand_offset).max(500)
}

// --- Pure IRCv3 parser ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IrcLine {
    pub tags: HashMap<String, String>,
    pub prefix: Option<String>,
    pub command: String,
    pub params: Vec<String>,
    pub trailing: Option<String>,
}

impl IrcLine {
    pub fn prefix_nick(&self) -> Option<&str> {
        let p = self.prefix.as_deref()?;
        let end = p.find(['!', '@']).unwrap_or(p.len());
        let nick = &p[..end];
        if nick.is_empty() { None } else { Some(nick) }
    }
}

/// Parses a single IRCv3 line (without trailing CRLF) into tags, prefix, command, and params.
pub(crate) fn parse_irc_line(raw: &str) -> Option<IrcLine> {
    let mut rest = raw.trim_end_matches(['\r', '\n']);
    if rest.is_empty() {
        return None;
    }

    let mut tags = HashMap::new();
    if let Some(after_at) = rest.strip_prefix('@') {
        let (tag_str, next) = match after_at.split_once(' ') {
            Some((t, r)) => (t, r.trim_start_matches(' ')),
            None => return None,
        };
        parse_tags_into(tag_str, &mut tags);
        rest = next;
    }

    let mut prefix = None;
    if let Some(after_colon) = rest.strip_prefix(':') {
        let (pref, next) = match after_colon.split_once(' ') {
            Some((p, r)) => (p, r.trim_start_matches(' ')),
            None => return None,
        };
        prefix = Some(pref.to_string());
        rest = next;
    }

    if rest.is_empty() {
        return None;
    }

    let (cmd, mut args) = match rest.split_once(' ') {
        Some((c, r)) => (c, r.trim_start_matches(' ')),
        None => (rest, ""),
    };

    if cmd.is_empty() {
        return None;
    }

    let mut params = Vec::new();
    let mut trailing = None;

    while !args.is_empty() {
        if let Some(after_colon) = args.strip_prefix(':') {
            trailing = Some(after_colon.to_string());
            break;
        }
        match args.split_once(' ') {
            Some((p, next)) => {
                if !p.is_empty() {
                    params.push(p.to_string());
                }
                args = next.trim_start_matches(' ');
            }
            None => {
                params.push(args.to_string());
                break;
            }
        }
    }

    Some(IrcLine {
        tags,
        prefix,
        command: cmd.to_ascii_uppercase(),
        params,
        trailing,
    })
}

fn parse_tags_into(tag_str: &str, out: &mut HashMap<String, String>) {
    for part in tag_str.split(';') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, unescape_tag_value(v)),
            None => (part, String::new()),
        };
        if !k.is_empty() {
            out.insert(k.to_string(), v);
        }
    }
}

/// Unescapes an IRCv3 tag value (`\:` -> `;`, `\s` -> ` `, `\\` -> `\`, `\r` -> `\r`, `\n` -> `\n`).
pub(crate) fn unescape_tag_value(val: &str) -> String {
    if !val.contains('\\') {
        return val.to_string();
    }
    let mut out = String::with_capacity(val.len());
    let mut chars = val.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(':') => out.push(';'),
                Some('s') => out.push(' '),
                Some('\\') => out.push('\\'),
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => {} // lone trailing backslash ignored per IRCv3 spec
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Converts a parsed IRC line into a [`ChatEvent`] if it maps to one.
pub(crate) fn irc_to_chat_event(line: &IrcLine) -> Option<ChatEvent> {
    match line.command.as_str() {
        "PRIVMSG" => {
            let raw_text = line.trailing.as_deref().unwrap_or("");
            let (text, is_action) = unwrap_ctcp_action(raw_text);
            let login = line
                .prefix_nick()
                .map(str::to_string)
                .unwrap_or_default();
            let display_name = non_empty_tag(&line.tags, "display-name")
                .map(str::to_string)
                .unwrap_or_else(|| login.clone());
            let id = line.tags.get("id").cloned().unwrap_or_default();
            let color = line.tags.get("color").and_then(|c| parse_hex_color(c));
            let badges = line
                .tags
                .get("badges")
                .map(|b| parse_badges_tag(b))
                .unwrap_or_default();
            let emotes_tag = line.tags.get("emotes").map(String::as_str).unwrap_or("");
            let fragments = split_twitch_emotes(text, emotes_tag);
            let reply_to = non_empty_tag(&line.tags, "reply-parent-display-name")
                .or_else(|| non_empty_tag(&line.tags, "reply-parent-user-login"))
                .map(str::to_string);
            let reply_parent_id =
                non_empty_tag(&line.tags, "reply-parent-msg-id").map(str::to_string);
            let reply_body = non_empty_tag(&line.tags, "reply-parent-msg-body").map(|b| {
                let trimmed = b.trim();
                if trimmed.chars().count() <= 120 {
                    trimmed.to_string()
                } else {
                    format!("{}…", trimmed.chars().take(119).collect::<String>())
                }
            });
            let bits = line
                .tags
                .get("bits")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            let is_highlight =
                non_empty_tag(&line.tags, "msg-id") == Some("highlighted-message") || bits > 0;

            Some(ChatEvent::Message(ChatMessage {
                id,
                login,
                display_name,
                color,
                badges,
                fragments,
                is_action,
                reply_to,
                reply_parent_id,
                reply_body,
                is_highlight,
                bits,
                system_text: None,
                system_kind: SystemKind::None,
                gift_count: 0,
                announcement: None,
            }))
        }
        "USERNOTICE" => {
            let msg_id = non_empty_tag(&line.tags, "msg-id");
            let announcement = (msg_id == Some("announcement")).then(|| {
                let raw = line
                    .tags
                    .get("msg-param-color")
                    .map(String::as_str)
                    .unwrap_or("");
                AnnouncementColor::from_tag(raw)
            });
            let system_kind = if announcement.is_some() {
                SystemKind::None
            } else {
                match msg_id {
                    Some("sub" | "resub") => SystemKind::Sub,
                    Some(
                        "subgift"
                        | "submysterygift"
                        | "anonsubgift"
                        | "giftpaidupgrade"
                        | "anongiftpaidupgrade",
                    ) => SystemKind::Gift,
                    Some("raid") => SystemKind::Raid,
                    _ => SystemKind::Other,
                }
            };
            let gift_count = match msg_id {
                Some("subgift" | "anonsubgift") => 1,
                Some("submysterygift") => line
                    .tags
                    .get("msg-param-mass-gift-count")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .map(|n| n.clamp(1, 1000))
                    .unwrap_or(1),
                _ => 0,
            };
            let system_text = non_empty_tag(&line.tags, "system-msg").map(str::to_string);
            let raw_text = line.trailing.as_deref().unwrap_or("");
            let (text, is_action) = unwrap_ctcp_action(raw_text);
            if system_text.is_none() && announcement.is_none() && text.is_empty() {
                return None;
            }
            let login = non_empty_tag(&line.tags, "login")
                .or_else(|| line.prefix_nick())
                .unwrap_or_default()
                .to_string();
            let display_name = non_empty_tag(&line.tags, "display-name")
                .map(str::to_string)
                .unwrap_or_else(|| login.clone());
            let id = line.tags.get("id").cloned().unwrap_or_default();
            let color = line.tags.get("color").and_then(|c| parse_hex_color(c));
            let badges = line
                .tags
                .get("badges")
                .map(|b| parse_badges_tag(b))
                .unwrap_or_default();
            let emotes_tag = line.tags.get("emotes").map(String::as_str).unwrap_or("");
            let fragments = if text.is_empty() {
                Vec::new()
            } else {
                split_twitch_emotes(text, emotes_tag)
            };

            Some(ChatEvent::Message(ChatMessage {
                id,
                login,
                display_name,
                color,
                badges,
                fragments,
                is_action,
                reply_to: None,
                reply_parent_id: None,
                reply_body: None,
                is_highlight: false,
                bits: 0,
                system_text,
                system_kind,
                gift_count,
                announcement,
            }))
        }
        "CLEARCHAT" => match line.trailing.as_deref().filter(|s| !s.is_empty()) {
            Some(login) => Some(ChatEvent::ClearUser {
                login: login.to_string(),
            }),
            None => Some(ChatEvent::ClearAll),
        },
        "CLEARMSG" => {
            let id = non_empty_tag(&line.tags, "target-msg-id")?.to_string();
            Some(ChatEvent::DeleteMessage { id })
        }
        "ROOMSTATE" => {
            let update = RoomStateUpdate::from_tags(&line.tags);
            if update.is_empty() {
                None
            } else {
                Some(ChatEvent::RoomState(update))
            }
        }
        "NOTICE" => {
            let text = line.trailing.as_deref()?.trim();
            if text.is_empty() {
                None
            } else {
                let msg_id = non_empty_tag(&line.tags, "msg-id").map(str::to_string);
                Some(ChatEvent::Notice {
                    msg_id,
                    text: text.to_string(),
                })
            }
        }
        _ => None,
    }
}

fn non_empty_tag<'a>(tags: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    tags.get(key).map(String::as_str).filter(|v| !v.is_empty())
}

fn unwrap_ctcp_action(text: &str) -> (&str, bool) {
    if let Some(rest) = text.strip_prefix("\x01ACTION ") {
        let stripped = rest.strip_suffix('\x01').unwrap_or(rest);
        (stripped, true)
    } else {
        (text, false)
    }
}

fn parse_hex_color(s: &str) -> Option<[u8; 3]> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn parse_badges_tag(tag: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in tag.split(',') {
        if let Some((set, version)) = entry.split_once('/')
            && !set.is_empty()
            && !version.is_empty()
        {
            out.push((set.to_string(), version.to_string()));
        }
    }
    out
}

/// Splits `text` using Twitch's `emotes` tag where indices count Unicode code points
/// (`char` indices, 0-based inclusive `start-end`).
///
/// Malformed, out-of-bounds, reversed, or overlapping ranges are ignored without panicking.
pub(crate) fn split_twitch_emotes(text: &str, emotes_tag: &str) -> Vec<Fragment> {
    if text.is_empty() {
        return Vec::new();
    }
    if emotes_tag.is_empty() {
        return vec![Fragment::Text(text.to_string())];
    }

    // Map each char index -> UTF-8 byte offset, plus sentinel text.len() at index char_count.
    let mut char_offsets: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    let char_count = char_offsets.len();
    char_offsets.push(text.len());

    let mut spans: Vec<(usize, usize, &str)> = Vec::new();
    for group in emotes_tag.split('/') {
        let Some((id, ranges)) = group.split_once(':') else {
            continue;
        };
        // The id ends up in a URL.
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            continue;
        }
        for range in ranges.split(',') {
            let Some((start_s, end_s)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end)) = (start_s.parse::<usize>(), end_s.parse::<usize>()) else {
                continue;
            };
            if start <= end && end < char_count {
                spans.push((start, end, id));
            }
        }
    }

    if spans.is_empty() {
        return vec![Fragment::Text(text.to_string())];
    }

    spans.sort_unstable_by_key(|&(start, end, _)| (start, end));

    let mut fragments = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor_char = 0usize;

    for (start, end, id) in spans {
        if start < cursor_char {
            // Overlapping range: skip safely.
            continue;
        }
        if start > cursor_char {
            let slice = &text[char_offsets[cursor_char]..char_offsets[start]];
            if !slice.is_empty() {
                fragments.push(Fragment::Text(slice.to_string()));
            }
        }
        let name = &text[char_offsets[start]..char_offsets[end + 1]];
        fragments.push(Fragment::Emote {
            id: id.to_string(),
            name: name.to_string(),
        });
        cursor_char = end + 1;
    }

    if cursor_char < char_count {
        let tail = &text[char_offsets[cursor_char]..];
        if !tail.is_empty() {
            fragments.push(Fragment::Text(tail.to_string()));
        }
    }

    fragments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_ircv3_tags() {
        assert_eq!(unescape_tag_value(r"a\:b\sc\\d\re\nf"), "a;b c\\d\re\nf");
        assert_eq!(unescape_tag_value(r"trailing\"), "trailing");
        assert_eq!(unescape_tag_value("plain"), "plain");
    }

    #[test]
    fn parses_privmsg_with_unicode_emoji_before_emote() {
        // '🔥' is 4 UTF-8 bytes (2 UTF-16 code units), 1 Unicode scalar value.
        // Chars: 0='🔥', 1=' ', 2..=6="Kappa", 7=' ', 8='🎉', 9=' ', 10..=14="Kappa"
        let line = "@badge-info=;badges=moderator/1,subscriber/12;color=#1E90FF;\
            display-name=Alice;emotes=25:2-6,10-14;id=msg-1;\
            reply-parent-display-name=Bob :alice!alice@alice.tmi.twitch.tv \
            PRIVMSG #test :🔥 Kappa 🎉 Kappa";
        let parsed = parse_irc_line(line).unwrap();
        let event = irc_to_chat_event(&parsed).unwrap();

        match event {
            ChatEvent::Message(msg) => {
                assert_eq!(msg.id, "msg-1");
                assert_eq!(msg.login, "alice");
                assert_eq!(msg.display_name, "Alice");
                assert_eq!(msg.color, Some([0x1E, 0x90, 0xFF]));
                assert_eq!(
                    msg.badges,
                    vec![
                        ("moderator".into(), "1".into()),
                        ("subscriber".into(), "12".into())
                    ]
                );
                assert_eq!(msg.reply_to.as_deref(), Some("Bob"));
                assert!(!msg.is_action);
                assert_eq!(
                    msg.fragments,
                    vec![
                        Fragment::Text("🔥 ".into()),
                        Fragment::Emote {
                            id: "25".into(),
                            name: "Kappa".into()
                        },
                        Fragment::Text(" 🎉 ".into()),
                        Fragment::Emote {
                            id: "25".into(),
                            name: "Kappa".into()
                        },
                    ]
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_action_privmsg() {
        let line = "@display-name=Bob;emotes=25:6-10 :bob!bob@bob.tmi.twitch.tv \
            PRIVMSG #test :\x01ACTION waves Kappa\x01";
        let parsed = parse_irc_line(line).unwrap();
        let Some(ChatEvent::Message(msg)) = irc_to_chat_event(&parsed) else {
            panic!("expected message");
        };
        assert!(msg.is_action);
        assert_eq!(
            msg.fragments,
            vec![
                Fragment::Text("waves ".into()),
                Fragment::Emote {
                    id: "25".into(),
                    name: "Kappa".into()
                }
            ]
        );
    }

    #[test]
    fn parses_usernotice_clearchat_clearmsg_notice_ping_reconnect() {
        let un = parse_irc_line(
            r"@id=u1;login=charlie;display-name=Charlie;system-msg=Charlie\ssubscribed\sfor\s3\smonths! :tmi.twitch.tv USERNOTICE #test :hype!",
        )
        .unwrap();
        match irc_to_chat_event(&un) {
            Some(ChatEvent::Message(m)) => {
                assert_eq!(
                    m.system_text.as_deref(),
                    Some("Charlie subscribed for 3 months!")
                );
                assert_eq!(m.fragments, vec![Fragment::Text("hype!".into())]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let cc_all = parse_irc_line(":tmi.twitch.tv CLEARCHAT #test").unwrap();
        assert_eq!(irc_to_chat_event(&cc_all), Some(ChatEvent::ClearAll));

        let cc_user = parse_irc_line(":tmi.twitch.tv CLEARCHAT #test :baduser").unwrap();
        assert_eq!(
            irc_to_chat_event(&cc_user),
            Some(ChatEvent::ClearUser {
                login: "baduser".into()
            })
        );

        let cm = parse_irc_line("@target-msg-id=dead-beef :tmi.twitch.tv CLEARMSG #test :hi")
            .unwrap();
        assert_eq!(
            irc_to_chat_event(&cm),
            Some(ChatEvent::DeleteMessage {
                id: "dead-beef".into()
            })
        );

        let notice = parse_irc_line(":tmi.twitch.tv NOTICE #test :Slow mode enabled").unwrap();
        assert_eq!(
            irc_to_chat_event(&notice),
            Some(ChatEvent::Notice {
                msg_id: None,
                text: "Slow mode enabled".into(),
            })
        );

        let mut joined = None;
        let ping_action =
            handle_irc_line("PING :tmi.twitch.tv", "justinfan1", &mut joined, &|_| {});
        assert!(matches!(ping_action, LineAction::Pong(ref s) if s == "tmi.twitch.tv"));

        let reconnect_action =
            handle_irc_line(":tmi.twitch.tv RECONNECT", "justinfan1", &mut joined, &|_| {});
        assert!(matches!(reconnect_action, LineAction::Reconnect));
    }

    #[test]
    fn parses_announcement_usernotice_colors_badges_and_emotes() {
        for (raw_color, expected) in [
            ("PRIMARY", AnnouncementColor::Primary),
            ("BLUE", AnnouncementColor::Blue),
            ("GREEN", AnnouncementColor::Green),
            ("ORANGE", AnnouncementColor::Orange),
            ("PURPLE", AnnouncementColor::Purple),
            ("purple", AnnouncementColor::Purple),
            ("UNKNOWN", AnnouncementColor::Primary),
        ] {
            let line = format!(
                "@badges=moderator/1;color=#1E90FF;display-name=ModName;emotes=25:6-10;id=ann-1;msg-id=announcement;msg-param-color={raw_color} :tmi.twitch.tv USERNOTICE #test :Hello Kappa!"
            );
            let ev = parse_irc_event(&line).expect("announcement parsed");
            match ev {
                ChatEvent::Message(msg) => {
                    assert_eq!(msg.announcement, Some(expected));
                    assert_eq!(msg.display_name, "ModName");
                    assert_eq!(msg.id, "ann-1");
                    assert_eq!(msg.badges, vec![("moderator".into(), "1".into())]);
                    assert!(msg.fragments.iter().any(|f| matches!(
                        f,
                        Fragment::Emote { id, name } if id == "25" && name == "Kappa"
                    )));
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }

        // Missing msg-param-color defaults to Primary.
        let no_color = "@msg-id=announcement;display-name=Mod :tmi.twitch.tv USERNOTICE #test :Notice";
        match parse_irc_event(no_color) {
            Some(ChatEvent::Message(msg)) => {
                assert_eq!(msg.announcement, Some(AnnouncementColor::Primary));
            }
            other => panic!("unexpected: {other:?}"),
        }

        // Non-announcement USERNOTICE keeps announcement as None.
        let sub = "@msg-id=sub;display-name=Sub;system-msg=Sub\\sjust\\ssubscribed :tmi.twitch.tv USERNOTICE #test :yay";
        match parse_irc_event(sub) {
            Some(ChatEvent::Message(msg)) => {
                assert_eq!(msg.announcement, None);
                assert_eq!(msg.system_text.as_deref(), Some("Sub just subscribed"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn emote_parser_never_panics_on_overlapping_or_invalid_ranges() {
        let frags = split_twitch_emotes(
            "héllo world",
            "1:0-4,2-6/2:99-120/3:5-2/4:bad-range/:1-2/5:0-0",
        );
        // Span 0-0 (id=5) comes first, then 0-4 overlaps (skipped), 2-6 starts at 2 >= 1 so valid!
        assert!(!frags.is_empty());
        // Completely out-of-bounds / garbage emotes tag falls back to plain text.
        assert_eq!(
            split_twitch_emotes("hi 🚀", "99:10-20/x:a-b"),
            vec![Fragment::Text("hi 🚀".into())]
        );
    }

    #[test]
    fn applies_third_party_emotes_preserving_whitespace_and_twitch_emotes() {
        let map: EmoteMap = vec![
            (
                "KEKW".to_string(),
                "https://cdn.7tv.app/emote/1/1x_static.webp".to_string(),
            ),
            (
                "Pog".to_string(),
                "https://cdn.betterttv.net/emote/2/1x.webp".to_string(),
            ),
        ]
        .into_iter()
        .collect();

        let mut msg = ChatMessage {
            id: "1".into(),
            login: "u".into(),
            display_name: "U".into(),
            color: None,
            badges: vec![],
            fragments: vec![
                Fragment::Text("yo KEKW  notKEKW ".into()),
                Fragment::Emote {
                    id: "25".into(),
                    name: "Kappa".into(),
                },
                Fragment::Text(" Pog".into()),
            ],
            is_action: false,
            reply_to: None,
            reply_parent_id: None,
            reply_body: None,
            is_highlight: false,
            bits: 0,
            system_text: None,
            system_kind: SystemKind::None,
            gift_count: 0,
            announcement: None,
        };

        apply_third_party(&mut msg, &map);
        assert_eq!(
            twitch_emote_url("25"),
            "https://static-cdn.jtvnw.net/emoticons/v2/25/default/dark/1.0"
        );
        assert_eq!(
            msg.fragments,
            vec![
                Fragment::Text("yo ".into()),
                Fragment::ImageEmote {
                    name: "KEKW".into(),
                    url: "https://cdn.7tv.app/emote/1/1x_static.webp".into(),
                },
                Fragment::Text("  notKEKW ".into()),
                Fragment::Emote {
                    id: "25".into(),
                    name: "Kappa".into(),
                },
                Fragment::Text(" ".into()),
                Fragment::ImageEmote {
                    name: "Pog".into(),
                    url: "https://cdn.betterttv.net/emote/2/1x.webp".into(),
                },
            ]
        );
    }

    #[test]
    fn line_buffer_joins_split_reads_and_drops_overlong_lines() {
        let mut lines = LineBuffer::default();
        let mut seen = Vec::new();
        let mut long = vec![b'x'; MAX_LINE_BYTES + 100];
        long.extend_from_slice(b"\r\nafter\r\n");
        for chunk in [&b"he"[..], b"llo\r", b"\n\r\nsecond\n", &long, b"tail"] {
            let _ = lines.push(chunk, |line| {
                seen.push(line.to_string());
                ControlFlow::<()>::Continue(())
            });
        }
        assert_eq!(seen, ["hello", "second", "after"]);
    }

    #[test]
    fn connected_is_emitted_once() {
        let events = Mutex::new(Vec::new());
        let emit = |e| events.lock().unwrap().push(e);
        let mut joined = None;
        for line in [
            ":justinfan1!justinfan1@justinfan1.tmi.twitch.tv JOIN #test",
            "@room-id=1 :tmi.twitch.tv ROOMSTATE #test",
        ] {
            handle_irc_line(line, "justinfan1", &mut joined, &emit);
        }
        assert_eq!(*events.lock().unwrap(), [ChatEvent::Connected]);
    }

    /// Waits for the chat thread to end, which drops the sink and its token.
    fn assert_thread_ends(token: &Arc<()>) {
        let start = Instant::now();
        while Arc::strong_count(token) > 1 {
            assert!(start.elapsed() < Duration::from_secs(1), "thread still alive");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect_with_token(host: &str, port: u16) -> (ChatConnection, Arc<()>) {
        let token = Arc::new(());
        let held = Arc::clone(&token);
        let sink = Box::new(move |_| {
            let _ = &held;
        });
        (
            ChatConnection::connect_to(host, port, "testchan", sink),
            token,
        )
    }

    fn assert_drop_is_quick(conn: ChatConnection) {
        let start = Instant::now();
        drop(conn);
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "Drop took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn reconnect_is_quick_only_after_a_stable_session() {
        let end = |server_asked, stable| SessionEnd {
            server_asked,
            stable,
        };
        let mut attempt = 0;
        // RECONNECT over and over without a stable session backs off.
        let delays: Vec<u64> = (0..5)
            .map(|_| reconnect_delay_ms(&end(true, false), &mut attempt))
            .collect();
        assert_eq!(attempt, 5);
        assert!(delays[4] >= 24_000, "{delays:?}");
        assert_eq!(reconnect_delay_ms(&end(true, true), &mut attempt), 1000);
        assert_eq!(attempt, 0);
    }

    #[test]
    fn an_abandoned_attempt_cannot_replace_the_socket() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let ctrl = ChatControl::new();

        let old = ctrl.begin_attempt();
        ctrl.cancel_attempt(old);
        let new = ctrl.begin_attempt();
        let live = TcpStream::connect(addr).unwrap();
        let live_port = live.local_addr().unwrap().port();
        assert!(ctrl.set_socket(new, live));

        assert!(!ctrl.set_socket(old, TcpStream::connect(addr).unwrap()));
        ctrl.cancel_attempt(old);
        let slot = ctrl.slot();
        let kept = slot.socket.as_ref().unwrap().local_addr().unwrap();
        assert_eq!(kept.port(), live_port);
    }

    #[test]
    fn connecting_stops_at_the_deadline() {
        let ctrl = ChatControl::new();
        let attempt = ctrl.begin_attempt();
        let past = Instant::now();
        assert!(connect_blocking("127.0.0.1", 1, &ctrl, attempt, past).is_none());
    }

    #[test]
    fn drop_while_connecting_returns_immediately() {
        // TEST-NET-2: the TCP connect hangs until its timeout.
        let (conn, token) = connect_with_token("198.51.100.1", 6697);
        thread::sleep(Duration::from_millis(100));
        assert_drop_is_quick(conn);
        assert_thread_ends(&token);
    }

    #[test]
    fn drop_during_tls_handshake_closes_thread_and_socket() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let (conn, token) = connect_with_token("127.0.0.1", port);
        // Accept, read the ClientHello and never answer.
        let (mut peer, _) = server.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 4096];
        assert!(peer.read(&mut buf).unwrap() > 0);

        assert_drop_is_quick(conn);
        assert_thread_ends(&token);
        let start = Instant::now();
        while matches!(peer.read(&mut buf), Ok(n) if n > 0) {}
        assert!(start.elapsed() < Duration::from_secs(1), "socket left open");
    }

    #[test]
    fn parses_roomstate_full_and_partial_updates_and_formats_sv() {
        let full = parse_irc_event(
            "@emote-only=0;followers-only=10;r9k=0;room-id=123;slow=30;subs-only=0 :tmi.twitch.tv ROOMSTATE #xqc",
        )
        .unwrap();
        let mut state = RoomState::default();
        match full {
            ChatEvent::RoomState(u) => state.apply(&u),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            state.format_modes_sv(),
            "Chatt endast för följare (10 minuter) · Långsam chatt (30 s)"
        );

        // Partial update turns on emote-only without changing followers-only or slow.
        let partial_on =
            parse_irc_event("@emote-only=1;room-id=123 :tmi.twitch.tv ROOMSTATE #xqc").unwrap();
        match partial_on {
            ChatEvent::RoomState(u) => state.apply(&u),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            state.format_modes_sv(),
            "Chatt med endast emotes · Chatt endast för följare (10 minuter) · Långsam chatt (30 s)"
        );

        // Partial updates for subs-only, r9k, and followers-only=0 (all followers).
        let partial_more = parse_irc_event(
            "@subs-only=1;r9k=1;followers-only=0;slow=0;emote-only=0 :tmi.twitch.tv ROOMSTATE #xqc",
        )
        .unwrap();
        match partial_more {
            ChatEvent::RoomState(u) => state.apply(&u),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            state.format_modes_sv(),
            "Chatt endast för följare · Chatt endast för prenumeranter · Endast unika meddelanden"
        );

        // Turning every mode off hides the row completely.
        let partial_off = parse_irc_event(
            "@followers-only=-1;subs-only=0;r9k=0 :tmi.twitch.tv ROOMSTATE #xqc",
        )
        .unwrap();
        match partial_off {
            ChatEvent::RoomState(u) => state.apply(&u),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(!state.is_any_active());
        assert_eq!(state.format_modes_sv(), "");
    }

    #[test]
    fn formats_followers_only_durations_sv() {
        let mut state = RoomState::default();
        for (mins, expected) in [
            (0, "Chatt endast för följare"),
            (1, "Chatt endast för följare (1 minut)"),
            (10, "Chatt endast för följare (10 minuter)"),
            (60, "Chatt endast för följare (1 timme)"),
            (180, "Chatt endast för följare (3 timmar)"),
            (1440, "Chatt endast för följare (1 dag)"),
            (10080, "Chatt endast för följare (1 vecka)"),
        ] {
            state.followers_only_mins = Some(mins);
            assert_eq!(state.format_modes_sv(), expected);
        }
    }

    #[test]
    fn followers_only_mode_respects_viewer_follow_age_and_expiry() {
        let followed_at = 1_700_000_000i64;
        let state = RoomState {
            emote_only: true,
            followers_only_mins: Some(10),
            subs_only: false,
            slow_secs: 30,
            r9k: false,
        };

        assert!(state.followers_only_applies(FollowAge::LoggedOut, followed_at));
        assert!(state.followers_only_applies(FollowAge::NotFollowing, followed_at));
        assert!(!state.followers_only_applies(FollowAge::Unknown, followed_at));
        assert!(!state.followers_only_applies(FollowAge::FollowingSince(None), followed_at));

        // 1 second before threshold: shown and expires_at is set.
        assert!(state.followers_only_applies(FollowAge::FollowingSince(Some(followed_at)), followed_at + 599));
        assert_eq!(
            state.followers_only_expires_at(FollowAge::FollowingSince(Some(followed_at)), followed_at + 599),
            Some(followed_at + 600)
        );
        assert_eq!(
            state.format_modes_sv_for(FollowAge::FollowingSince(Some(followed_at)), followed_at + 599),
            "Chatt med endast emotes · Chatt endast för följare (10 minuter) · Långsam chatt (30 s)"
        );

        // At exact threshold: hidden, other modes remain.
        assert!(!state.followers_only_applies(FollowAge::FollowingSince(Some(followed_at)), followed_at + 600));
        assert_eq!(
            state.followers_only_expires_at(FollowAge::FollowingSince(Some(followed_at)), followed_at + 600),
            None
        );
        assert_eq!(
            state.format_modes_sv_for(FollowAge::FollowingSince(Some(followed_at)), followed_at + 600),
            "Chatt med endast emotes · Långsam chatt (30 s)"
        );

        // Unknown hides only followers-only so emote-only and slow remain visible.
        assert_eq!(
            state.format_modes_sv_for(FollowAge::Unknown, followed_at),
            "Chatt med endast emotes · Långsam chatt (30 s)"
        );

        // followers-only=0 (all followers) never restricts an existing follower.
        let any_follower = RoomState {
            followers_only_mins: Some(0),
            ..RoomState::default()
        };
        assert!(!any_follower.followers_only_applies(FollowAge::FollowingSince(Some(followed_at)), followed_at));
        assert_eq!(
            any_follower.followers_only_expires_at(FollowAge::FollowingSince(Some(followed_at)), followed_at),
            None
        );
    }

    #[test]
    fn roomstate_first_join_emits_connected_then_roomstate() {
        let events = Mutex::new(Vec::new());
        let emit = |e| events.lock().unwrap().push(e);
        let mut joined = None;
        handle_irc_line(
            "@emote-only=1;followers-only=-1;r9k=0;room-id=1;slow=0;subs-only=0 :tmi.twitch.tv ROOMSTATE #test",
            "justinfan1",
            &mut joined,
            &emit,
        );
        let evs = events.lock().unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0], ChatEvent::Connected);
        assert!(matches!(evs[1], ChatEvent::RoomState(ref u) if u.emote_only == Some(true)));
    }

    #[test]
    fn parses_notice_msg_id_and_maps_known_texts_to_sv() {
        let line = "@msg-id=slow_on :tmi.twitch.tv NOTICE #xqc :This room is now in slow mode. You may send messages every 30 seconds.";
        let ev = parse_irc_event(line).unwrap();
        match ev {
            ChatEvent::Notice { msg_id, text } => {
                assert_eq!(msg_id.as_deref(), Some("slow_on"));
                assert_eq!(
                    notice_text_sv(msg_id.as_deref(), &text),
                    "Långsam chatt är nu aktiverad (30 s)."
                );
            }
            other => panic!("unexpected: {other:?}"),
        }

        assert_eq!(
            notice_text_sv(Some("emote_only_on"), "raw"),
            "Chatten är nu i läget endast emotes."
        );
        assert_eq!(
            notice_text_sv(Some("emote_only_off"), "raw"),
            "Chatten är inte längre i läget endast emotes."
        );
        assert_eq!(
            notice_text_sv(Some("subs_on"), "raw"),
            "Chatten är nu endast för prenumeranter."
        );
        assert_eq!(
            notice_text_sv(Some("subs_off"), "raw"),
            "Chatten är inte längre endast för prenumeranter."
        );
        assert_eq!(
            notice_text_sv(Some("followers_on"), "raw"),
            "Chatten är nu endast för följare."
        );
        assert_eq!(
            notice_text_sv(Some("followers_off"), "raw"),
            "Chatten är inte längre endast för följare."
        );
        assert_eq!(
            notice_text_sv(Some("r9k_on"), "raw"),
            "Chatten kräver nu unika meddelanden."
        );
        assert_eq!(
            notice_text_sv(Some("r9k_off"), "raw"),
            "Chatten kräver inte längre unika meddelanden."
        );
        assert_eq!(
            notice_text_sv(Some("msg_subsonly"), "raw"),
            "Meddelandet kunde inte skickas: chatten är endast för prenumeranter."
        );
        assert_eq!(
            notice_text_sv(Some("msg_emoteonly"), "raw"),
            "Meddelandet kunde inte skickas: chatten har endast emotes."
        );
        assert_eq!(
            notice_text_sv(Some("msg_followersonly"), "raw"),
            "Meddelandet kunde inte skickas: chatten är endast för följare."
        );
        assert_eq!(
            notice_text_sv(Some("msg_slowmode"), "raw"),
            "Meddelandet kunde inte skickas: långsam chatt är aktiv."
        );
        assert_eq!(
            notice_text_sv(Some("msg_r9k"), "raw"),
            "Meddelandet kunde inte skickas: chatten kräver unika meddelanden."
        );
        // Unknown msg-id falls back to Twitch's own text.
        assert_eq!(
            notice_text_sv(Some("some_future_notice"), "Custom Twitch notice"),
            "Custom Twitch notice"
        );
        assert_eq!(
            notice_text_sv(None, "Plain server notice"),
            "Plain server notice"
        );
    }

    #[test]
    fn derives_emote_provider_and_large_preview_urls() {
        let tw = "https://static-cdn.jtvnw.net/emoticons/v2/25/default/dark/1.0";
        assert_eq!(emote_provider_from_url(tw), "Twitch");
        assert_eq!(
            emote_large_url(tw),
            "https://static-cdn.jtvnw.net/emoticons/v2/25/default/dark/3.0"
        );

        let stv = "https://cdn.7tv.app/emote/01F6M/1x.webp";
        assert_eq!(emote_provider_from_url(stv), "7TV");
        assert_eq!(
            emote_large_url(stv),
            "https://cdn.7tv.app/emote/01F6M/3x.webp"
        );

        let bttv = "https://cdn.betterttv.net/emote/5f1b/1x.webp";
        assert_eq!(emote_provider_from_url(bttv), "BetterTTV");
        assert_eq!(
            emote_large_url(bttv),
            "https://cdn.betterttv.net/emote/5f1b/3x.webp"
        );

        let ffz = "https://cdn.frankerfacez.com/emote/214129/1";
        assert_eq!(emote_provider_from_url(ffz), "FrankerFaceZ");
        assert_eq!(
            emote_large_url(ffz),
            "https://cdn.frankerfacez.com/emote/214129/2"
        );
    }

    #[test]
    fn extracts_safe_chat_links_and_preserves_punctuation() {
        assert_eq!(
            extract_chat_link("https://www.twitch.tv/xqc"),
            Some((
                "",
                "https://www.twitch.tv/xqc",
                "https://www.twitch.tv/xqc".to_string(),
                ""
            ))
        );
        assert_eq!(
            extract_chat_link("(https://example.com/a?x=1)."),
            Some((
                "(",
                "https://example.com/a?x=1",
                "https://example.com/a?x=1".to_string(),
                ")."
            ))
        );
        assert_eq!(
            extract_chat_link("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            Some((
                "",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)".to_string(),
                ""
            ))
        );
        assert_eq!(
            extract_chat_link("www.example.org/test,"),
            Some((
                "",
                "www.example.org/test",
                "https://www.example.org/test".to_string(),
                ","
            ))
        );
        assert_eq!(extract_chat_link("javascript:alert(1)"), None);
        assert_eq!(extract_chat_link("file:///C:/Windows"), None);
        assert_eq!(extract_chat_link("notalink"), None);
        assert_eq!(extract_chat_link("https://localhost"), None);
    }

    #[test]
    fn parses_highlight_bits_reply_thread_system_kinds_and_localized_names() {
        let priv_line = parse_irc_line(
            "@id=m2;msg-id=highlighted-message;bits=250;reply-parent-msg-id=m1;reply-parent-display-name=Bob;reply-parent-msg-body=Original\\smessage;display-name=Alice :alice!a@a PRIVMSG #ch :Cheer250 hi",
        )
        .unwrap();
        let Some(ChatEvent::Message(m)) = irc_to_chat_event(&priv_line) else {
            panic!("expected privmsg");
        };
        assert!(m.is_highlight);
        assert_eq!(m.bits, 250);
        assert_eq!(m.reply_parent_id.as_deref(), Some("m1"));
        assert_eq!(m.reply_body.as_deref(), Some("Original message"));
        assert_eq!(m.system_kind, SystemKind::None);
        assert_eq!(m.gift_count, 0);

        let gift_line = parse_irc_line(
            "@id=g1;msg-id=submysterygift;msg-param-mass-gift-count=5;login=gifter;display-name=Gifter;system-msg=Gifter\\sgifted\\s5! :tmi.twitch.tv USERNOTICE #ch",
        )
        .unwrap();
        let Some(ChatEvent::Message(g)) = irc_to_chat_event(&gift_line) else {
            panic!("expected usernotice");
        };
        assert_eq!(g.system_kind, SystemKind::Gift);
        assert_eq!(g.gift_count, 5);

        let raid_line = parse_irc_line(
            "@id=r1;msg-id=raid;login=raider;display-name=Raider;system-msg=Raid! :tmi.twitch.tv USERNOTICE #ch",
        )
        .unwrap();
        let Some(ChatEvent::Message(r)) = irc_to_chat_event(&raid_line) else {
            panic!("expected raid");
        };
        assert_eq!(r.system_kind, SystemKind::Raid);

        assert_eq!(format_localized_display_name("Alice", "alice"), "Alice");
        assert_eq!(
            format_localized_display_name("テスト", "test_user"),
            "テスト (test_user)"
        );
        assert_eq!(format_localized_display_name("", "bob"), "bob");
    }
}
