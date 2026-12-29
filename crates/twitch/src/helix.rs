//! Authenticated Twitch Helix API client with single-flight token refresh.
//!
//! Blocking, cheaply cloneable (`Arc`), `Send + Sync`. Every refresh runs
//! `on_tokens` on the calling thread BEFORE the new tokens are made visible or
//! used. Tokens are never logged, printed in `Debug`/`Display`, or placed in URLs.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::auth::{self, AuthError, Tokens};
use crate::chat::twitch_emote_url;
use crate::client::{StreamCard, sanitize_tags};
use crate::error::TwitchError;
use crate::http;
use crate::route::{is_valid_channel_login, percent_encode};

pub(crate) const HELIX_BASE: &str = "https://api.twitch.tv/helix";
const MAX_HELIX_BYTES: usize = 2 * 1024 * 1024;
const PROACTIVE_REFRESH_SECS: i64 = 60;
const MAX_RATE_LIMIT_SECS: u64 = 300;
const DEFAULT_RATE_LIMIT_SECS: u64 = 5;

const MAX_FOLLOWED_LIVE: usize = 500;
const MAX_FOLLOWED_CHANNELS: usize = 500;
const MAX_FOLLOWED_PAGES: usize = 5;
const MAX_USER_EMOTES: usize = 1000;
const MAX_EMOTE_PAGES: usize = 20;
const MAX_CHAT_CHARS: usize = 500;
const USERS_BATCH_SIZE: usize = 100;

/// Authenticated Twitch user profile returned by [`HelixClient::me`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

/// A followed channel returned by [`HelixClient::followed_channels`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedChannel {
    pub id: String,
    pub login: String,
    pub name: String,
}

/// An emote available to the authenticated user returned by [`HelixClient::user_emotes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserEmote {
    pub id: String,
    pub name: String,
    pub url: String,
    pub emote_type: String,
    pub owner_id: String,
}

/// Errors returned by [`HelixClient`] API methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelixError {
    /// Session is no longer valid (revoked/expired refresh token or rejected access token).
    LoginRequired,
    /// Twitch returned HTTP 429 Too Many Requests.
    RateLimited { retry_in: Duration },
    /// Underlying network or protocol error.
    Twitch(TwitchError),
}

impl HelixError {
    /// Short Swedish message suitable for displaying in the UI.
    pub fn user_message_sv(&self) -> String {
        match self {
            HelixError::LoginRequired => "Logga in på Twitch igen.".to_string(),
            HelixError::RateLimited { .. } => {
                "För många förfrågningar mot Twitch. Vänta en stund.".to_string()
            }
            HelixError::Twitch(err) => err.user_message_sv(),
        }
    }
}

impl fmt::Display for HelixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HelixError::LoginRequired => write!(f, "login required"),
            HelixError::RateLimited { retry_in } => {
                write!(f, "rate limited (retry in {}s)", retry_in.as_secs())
            }
            HelixError::Twitch(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for HelixError {}

/// Errors returned by [`HelixClient::send_chat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// Twitch accepted or evaluated the request but rejected the chat message.
    Dropped { reason_sv: String },
    /// Message exceeded 500 characters after removing control characters.
    TooLong,
    /// Message was empty after removing control characters and trimming.
    Empty,
    /// Authentication, rate-limit, network, or protocol failure.
    Helix(HelixError),
}

impl SendError {
    /// Short Swedish message suitable for displaying in the UI.
    pub fn user_message_sv(&self) -> String {
        match self {
            SendError::Dropped { reason_sv } => reason_sv.clone(),
            SendError::TooLong => "Meddelandet är för långt (max 500 tecken).".to_string(),
            SendError::Empty => "Meddelandet kan inte vara tomt.".to_string(),
            SendError::Helix(err) => err.user_message_sv(),
        }
    }
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Dropped { reason_sv } => write!(f, "chat message dropped: {reason_sv}"),
            SendError::TooLong => write!(f, "chat message exceeds 500 characters"),
            SendError::Empty => write!(f, "chat message is empty"),
            SendError::Helix(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for SendError {}

struct TokenState {
    tokens: Tokens,
    generation: u64,
    refreshing: bool,
    refresh_attempt: u64,
    login_required: bool,
    last_refresh_error: Option<(u64, HelixError)>,
}

struct HelixInner {
    helix_base: String,
    oauth_base: String,
    client_id: String,
    user_id: String,
    on_tokens: Box<dyn Fn(&Tokens) + Send + Sync>,
    state: Mutex<TokenState>,
    condvar: Condvar,
}

impl HelixInner {
    fn lock(&self) -> MutexGuard<'_, TokenState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn helix_base(&self) -> &str {
        &self.helix_base
    }

    fn call_refresh(&self, refresh_token: &str) -> Result<Tokens, AuthError> {
        auth::refresh_at(&self.oauth_base, &self.client_id, refresh_token)
    }
}

/// Ensures `refreshing` is always cleared and waiters are woken if `on_tokens` panics.
struct RefreshGuard<'a> {
    inner: &'a HelixInner,
    attempt: u64,
    completed: bool,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.inner.lock();
            state.refreshing = false;
            state.last_refresh_error = Some((
                self.attempt,
                HelixError::Twitch(TwitchError::Protocol("token refresh aborted".to_string())),
            ));
            self.inner.condvar.notify_all();
        }
    }
}

/// Authenticated Twitch Helix API client. Cheap to clone (`Arc`), `Send + Sync`.
#[derive(Clone)]
pub struct HelixClient {
    inner: Arc<HelixInner>,
}

impl fmt::Debug for HelixClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HelixClient")
            .field("user_id", &self.inner.user_id)
            .field("tokens", &"<redacted>")
            .finish()
    }
}

impl HelixClient {
    /// Creates a new authenticated Helix client.
    ///
    /// `on_tokens` runs (on the calling thread) every time the tokens are renewed,
    /// BEFORE the new tokens are stored or used, so the application can persist them
    /// (public client refresh tokens are single-use). Only one refresh runs at a time
    /// across all clones/threads; other callers wait for it. HTTP 401 triggers one
    /// refresh and one retry.
    pub fn new(
        client_id: String,
        tokens: Tokens,
        user_id: String,
        on_tokens: Box<dyn Fn(&Tokens) + Send + Sync>,
    ) -> Self {
        Self::with_bases(
            HELIX_BASE.to_string(),
            auth::OAUTH_BASE.to_string(),
            client_id,
            tokens,
            user_id,
            on_tokens,
        )
    }

    pub(crate) fn with_bases(
        helix_base: String,
        oauth_base: String,
        client_id: String,
        tokens: Tokens,
        user_id: String,
        on_tokens: Box<dyn Fn(&Tokens) + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(HelixInner {
                helix_base,
                oauth_base,
                client_id,
                user_id,
                on_tokens,
                state: Mutex::new(TokenState {
                    tokens,
                    generation: 0,
                    refreshing: false,
                    refresh_attempt: 0,
                    login_required: false,
                    last_refresh_error: None,
                }),
                condvar: Condvar::new(),
            }),
        }
    }

    /// Fetches the authenticated user's profile via `GET /helix/users`.
    pub fn me(&self) -> Result<Account, HelixError> {
        let url = format!("{}/users", self.inner.helix_base());
        let parsed: HelixList<HelixUser> = self.get_json(&url)?;
        let Some(user) = parsed.data.into_iter().next() else {
            return Err(HelixError::Twitch(TwitchError::Protocol(
                "no user in Helix response".to_string(),
            )));
        };
        if user.id.trim().is_empty() || user.login.trim().is_empty() {
            return Err(HelixError::Twitch(TwitchError::Protocol(
                "incomplete user in Helix response".to_string(),
            )));
        }
        let display_name = if user.display_name.trim().is_empty() {
            user.login.clone()
        } else {
            user.display_name
        };
        Ok(Account {
            id: user.id,
            login: user.login,
            display_name,
            avatar_url: user.profile_image_url.filter(|u| !u.is_empty()),
        })
    }

    /// Fetches live streams from channels followed by the authenticated user,
    /// sorted by viewer count descending and enriched with channel avatars.
    pub fn followed_live(&self) -> Result<Vec<StreamCard>, HelixError> {
        let user_id = validate_numeric_id(&self.inner.user_id)?;
        let mut streams: Vec<HelixStream> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();

        for _ in 0..MAX_FOLLOWED_PAGES {
            let mut url = format!(
                "{}/streams/followed?user_id={}&first=100",
                self.inner.helix_base(),
                percent_encode(user_id)
            );
            if let Some(ref c) = cursor {
                url.push_str("&after=");
                url.push_str(&percent_encode(c));
            }
            let page: HelixPagedList<HelixStream> = self.get_json(&url)?;
            let remaining = MAX_FOLLOWED_LIVE.saturating_sub(streams.len());
            streams.extend(page.data.into_iter().take(remaining));
            if streams.len() >= MAX_FOLLOWED_LIVE {
                break;
            }
            let next = page
                .pagination
                .and_then(|p| p.cursor)
                .filter(|c| !c.is_empty());
            match next {
                Some(c) if seen_cursors.insert(c.clone()) => cursor = Some(c),
                _ => break,
            }
        }

        if streams.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch channel avatars in batches of up to 100 user IDs.
        let mut unique_ids: Vec<String> = Vec::with_capacity(streams.len());
        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(streams.len());
        for s in &streams {
            if is_numeric_id(&s.user_id) && seen_ids.insert(&s.user_id) {
                unique_ids.push(s.user_id.clone());
            }
        }
        let avatars = self.fetch_user_avatars(&unique_ids)?;

        let mut cards = Vec::with_capacity(streams.len());
        for s in streams {
            let login = s.user_login.trim().to_ascii_lowercase();
            if !is_valid_channel_login(&login) {
                continue;
            }
            let display_name = if s.user_name.trim().is_empty() {
                login.clone()
            } else {
                s.user_name
            };
            let thumbnail_url = s
                .thumbnail_url
                .filter(|u| !u.is_empty())
                .map(|u| u.replace("{width}", "640").replace("{height}", "360"));
            let avatar_url = avatars.get(&s.user_id).cloned();
            cards.push(StreamCard {
                login,
                display_name,
                title: s.title.unwrap_or_default(),
                game: s.game_name.unwrap_or_default(),
                game_slug: String::new(),
                viewers: s.viewer_count.unwrap_or(0),
                live: true,
                started_at: s.started_at.unwrap_or_default(),
                tags: sanitize_tags(s.tags.unwrap_or_default()),
                thumbnail_url,
                avatar_url,
                partner: false,
            });
        }

        cards.sort_by(|a, b| b.viewers.cmp(&a.viewers).then_with(|| a.login.cmp(&b.login)));
        Ok(cards)
    }

    /// Fetches up to 500 channels followed by the authenticated user.
    pub fn followed_channels(&self) -> Result<Vec<FollowedChannel>, HelixError> {
        let user_id = validate_numeric_id(&self.inner.user_id)?;
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();

        for _ in 0..MAX_FOLLOWED_PAGES {
            let mut url = format!(
                "{}/channels/followed?user_id={}&first=100",
                self.inner.helix_base(),
                percent_encode(user_id)
            );
            if let Some(ref c) = cursor {
                url.push_str("&after=");
                url.push_str(&percent_encode(c));
            }
            let page: HelixPagedList<HelixFollowedChannel> = self.get_json(&url)?;
            for ch in page.data {
                if out.len() >= MAX_FOLLOWED_CHANNELS {
                    break;
                }
                let login = ch.broadcaster_login.trim().to_ascii_lowercase();
                if ch.broadcaster_id.trim().is_empty() || !is_valid_channel_login(&login) {
                    continue;
                }
                let name = if ch.broadcaster_name.trim().is_empty() {
                    login.clone()
                } else {
                    ch.broadcaster_name
                };
                out.push(FollowedChannel {
                    id: ch.broadcaster_id,
                    login,
                    name,
                });
            }
            if out.len() >= MAX_FOLLOWED_CHANNELS {
                break;
            }
            let next = page
                .pagination
                .and_then(|p| p.cursor)
                .filter(|c| !c.is_empty());
            match next {
                Some(c) if seen_cursors.insert(c.clone()) => cursor = Some(c),
                _ => break,
            }
        }

        Ok(out)
    }

    /// Checks whether the authenticated user follows `broadcaster_id`.
    ///
    /// Returns `Ok(Some(followed_at))` (RFC 3339 timestamp) if following, or `Ok(None)` if not.
    pub fn is_following(&self, broadcaster_id: &str) -> Result<Option<String>, HelixError> {
        let user_id = validate_numeric_id(&self.inner.user_id)?;
        let broadcaster_id = validate_numeric_id(broadcaster_id)?;
        let url = format!(
            "{}/channels/followed?user_id={}&broadcaster_id={}",
            self.inner.helix_base(),
            percent_encode(user_id),
            percent_encode(broadcaster_id)
        );
        let page: HelixList<HelixFollowedChannel> = self.get_json(&url)?;
        Ok(page
            .data
            .into_iter()
            .next()
            .map(|ch| ch.followed_at.unwrap_or_default()))
    }

    /// Sends a chat message to `broadcaster_id`'s channel via `POST /helix/chat/messages`.
    ///
    /// Control characters are stripped. Empty messages return [`SendError::Empty`],
    /// messages longer than 500 characters return [`SendError::TooLong`]. Dropped messages
    /// and HTTP 400/403 rejections are mapped to short Swedish texts in [`SendError::Dropped`].
    pub fn send_chat(
        &self,
        broadcaster_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(), SendError> {
        let cleaned = sanitize_chat_text(text);
        if cleaned.is_empty() {
            return Err(SendError::Empty);
        }
        if cleaned.chars().count() > MAX_CHAT_CHARS {
            return Err(SendError::TooLong);
        }

        let sender_id = validate_numeric_id(&self.inner.user_id).map_err(SendError::Helix)?;
        let broadcaster_id = validate_numeric_id(broadcaster_id).map_err(SendError::Helix)?;
        let reply_parent = reply_to
            .map(|s| {
                s.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(128)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty());

        let payload = SendChatRequest {
            broadcaster_id,
            sender_id,
            message: &cleaned,
            reply_parent_message_id: reply_parent.as_deref(),
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|e| SendError::Helix(HelixError::Twitch(TwitchError::Protocol(format!("serialize chat: {e}")))))?;

        let url = format!("{}/chat/messages", self.inner.helix_base());
        let (status, bytes) = self
            .execute_request(HttpMethod::Post(&body), &url)
            .map_err(SendError::Helix)?;

        match status {
            200..=299 => {
                let parsed: HelixList<SendChatResult> =
                    serde_json::from_slice(&bytes).map_err(|e| {
                        SendError::Helix(HelixError::Twitch(TwitchError::Protocol(format!(
                            "parse send chat json: {e}"
                        ))))
                    })?;
                let Some(entry) = parsed.data.into_iter().next() else {
                    return Err(SendError::Helix(HelixError::Twitch(TwitchError::Protocol(
                        "empty send chat response".to_string(),
                    ))));
                };
                if entry.is_sent {
                    return Ok(());
                }
                let (code, msg) = entry
                    .drop_reason
                    .map(|r| (r.code.unwrap_or_default(), r.message.unwrap_or_default()))
                    .unwrap_or_default();
                Err(SendError::Dropped {
                    reason_sv: map_drop_reason_sv(&code, &msg),
                })
            }
            400 | 403 => {
                let msg = extract_helix_error_message(&bytes).unwrap_or_default();
                Err(map_chat_http_error(status, &msg))
            }
            _ => Err(SendError::Helix(HelixError::Twitch(TwitchError::Protocol(
                format!("Helix HTTP {status}"),
            )))),
        }
    }

    /// Fetches emotes available to the authenticated user (paginated and capped at 1000).
    ///
    /// Pass `broadcaster_id` to include follower emotes for that channel.
    pub fn user_emotes(&self, broadcaster_id: Option<&str>) -> Result<Vec<UserEmote>, HelixError> {
        let user_id = validate_numeric_id(&self.inner.user_id)?;
        let broadcaster = match broadcaster_id {
            Some(b) => Some(validate_numeric_id(b)?),
            None => None,
        };

        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();

        for _ in 0..MAX_EMOTE_PAGES {
            let mut url = format!(
                "{}/chat/emotes/user?user_id={}",
                self.inner.helix_base(),
                percent_encode(user_id)
            );
            if let Some(b) = broadcaster {
                url.push_str("&broadcaster_id=");
                url.push_str(&percent_encode(b));
            }
            if let Some(ref c) = cursor {
                url.push_str("&after=");
                url.push_str(&percent_encode(c));
            }
            let page: UserEmotesResponse = self.get_json(&url)?;
            let template = page.template.as_deref().unwrap_or("");
            for item in page.data {
                if out.len() >= MAX_USER_EMOTES {
                    break;
                }
                if item.id.trim().is_empty() || item.name.trim().is_empty() {
                    continue;
                }
                let Some(url) = build_emote_url(template, &item) else {
                    continue;
                };
                out.push(UserEmote {
                    id: item.id,
                    name: item.name,
                    url,
                    emote_type: item.emote_type.unwrap_or_default(),
                    owner_id: item.owner_id.unwrap_or_default(),
                });
            }
            if out.len() >= MAX_USER_EMOTES {
                break;
            }
            let next = page
                .pagination
                .and_then(|p| p.cursor)
                .filter(|c| !c.is_empty());
            match next {
                Some(c) if seen_cursors.insert(c.clone()) => cursor = Some(c),
                _ => break,
            }
        }

        Ok(out)
    }

    fn fetch_user_avatars(&self, ids: &[String]) -> Result<HashMap<String, String>, HelixError> {
        let mut avatars = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(USERS_BATCH_SIZE) {
            let mut url = format!("{}/users?", self.inner.helix_base());
            for (idx, id) in chunk.iter().enumerate() {
                if idx > 0 {
                    url.push('&');
                }
                url.push_str("id=");
                url.push_str(&percent_encode(id));
            }
            let page: HelixList<HelixUser> = self.get_json(&url)?;
            for u in page.data {
                if let Some(avatar) = u.profile_image_url.filter(|s| !s.is_empty()) {
                    avatars.insert(u.id, avatar);
                }
            }
        }
        Ok(avatars)
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T, HelixError> {
        let (status, bytes) = self.execute_request(HttpMethod::Get, url)?;
        if !(200..300).contains(&status) {
            return Err(HelixError::Twitch(TwitchError::Protocol(format!(
                "Helix HTTP {status}"
            ))));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| HelixError::Twitch(TwitchError::Protocol(format!("parse Helix json: {e}"))))
    }

    /// Executes an authenticated Helix request with proactive expiry refresh,
    /// single-flight 401 refresh + one retry, and 429 `Ratelimit-Reset` handling.
    fn execute_request(
        &self,
        method: HttpMethod<'_>,
        url: &str,
    ) -> Result<(u16, Vec<u8>), HelixError> {
        let client_id = auth::validate_client_id(&self.inner.client_id).map_err(HelixError::Twitch)?;
        let (mut access, mut generation) = self.acquire_token()?;

        for attempt in 0..2 {
            let auth_header = format!("Bearer {access}");
            let agent = http::agent_for(url);
            let resp = match method {
                HttpMethod::Get => agent
                    .get(url)
                    .header("Authorization", &auth_header)
                    .header("Client-Id", client_id)
                    .call(),
                HttpMethod::Post(body) => agent
                    .post(url)
                    .header("Authorization", &auth_header)
                    .header("Client-Id", client_id)
                    .header("Content-Type", "application/json")
                    .send(body),
            }
            .map_err(|e| HelixError::Twitch(http::map_ureq_error(e)))?;

            let status = resp.status().as_u16();
            if status == 401 {
                // Drain/drop response body before retrying.
                drop(resp);
                if attempt == 0 {
                    (access, generation) = self.refresh_single_flight(generation)?;
                    continue;
                }
                return Err(HelixError::LoginRequired);
            }

            if status == 429 {
                let retry_in = parse_rate_limit_delay(&resp);
                return Err(HelixError::RateLimited { retry_in });
            }

            if (500..=599).contains(&status) {
                return Err(HelixError::Twitch(TwitchError::Network(format!(
                    "Helix HTTP {status}"
                ))));
            }

            let bytes = http::read_limited_body(resp.into_body(), MAX_HELIX_BYTES)
                .map_err(HelixError::Twitch)?;
            return Ok((status, bytes));
        }

        Err(HelixError::LoginRequired)
    }

    fn acquire_token(&self) -> Result<(String, u64), HelixError> {
        let mut state = self.inner.lock();
        loop {
            if state.login_required {
                return Err(HelixError::LoginRequired);
            }
            if state.refreshing {
                let attempt = state.refresh_attempt;
                while state.refreshing && state.refresh_attempt == attempt {
                    state = self
                        .inner
                        .condvar
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if state.login_required {
                    return Err(HelixError::LoginRequired);
                }
                if let Some((err_attempt, ref err)) = state.last_refresh_error
                    && err_attempt == attempt
                {
                    return Err(err.clone());
                }
                continue;
            }
            // Without a refresh token (implicit grant) the access token is used until Twitch
            // refuses it.
            if !auth::is_valid_secret(&state.tokens.access)
                || (!state.tokens.refresh.is_empty() && is_expiring_soon(&state.tokens))
            {
                let generation = state.generation;
                drop(state);
                return self.refresh_single_flight(generation);
            }
            return Ok((state.tokens.access.clone(), state.generation));
        }
    }

    fn refresh_single_flight(&self, failed_gen: u64) -> Result<(String, u64), HelixError> {
        let mut state = self.inner.lock();
        loop {
            if state.login_required {
                return Err(HelixError::LoginRequired);
            }
            if state.generation > failed_gen {
                return Ok((state.tokens.access.clone(), state.generation));
            }
            if state.refreshing {
                let attempt = state.refresh_attempt;
                while state.refreshing && state.refresh_attempt == attempt {
                    state = self
                        .inner
                        .condvar
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                if state.login_required {
                    return Err(HelixError::LoginRequired);
                }
                if state.generation > failed_gen {
                    return Ok((state.tokens.access.clone(), state.generation));
                }
                if let Some((err_attempt, ref err)) = state.last_refresh_error
                    && err_attempt == attempt
                {
                    return Err(err.clone());
                }
                continue;
            }

            // Nothing to renew with (implicit grant): the user has to log in again.
            if state.tokens.refresh.is_empty() {
                state.login_required = true;
                return Err(HelixError::LoginRequired);
            }

            // Become the single-flight refresh leader.
            state.refreshing = true;
            state.refresh_attempt += 1;
            let attempt = state.refresh_attempt;
            let refresh_token = state.tokens.refresh.clone();
            drop(state);

            let mut guard = RefreshGuard {
                inner: &self.inner,
                attempt,
                completed: false,
            };

            match self.inner.call_refresh(&refresh_token) {
                Ok(new_tokens) => {
                    // Notify the app BEFORE storing/using the new tokens so it can persist
                    // the rotated single-use refresh token.
                    (self.inner.on_tokens)(&new_tokens);

                    let mut state = self.inner.lock();
                    state.tokens = new_tokens;
                    state.generation += 1;
                    state.last_refresh_error = None;
                    state.refreshing = false;
                    let result = (state.tokens.access.clone(), state.generation);
                    guard.completed = true;
                    self.inner.condvar.notify_all();
                    return Ok(result);
                }
                Err(AuthError::Invalid) => {
                    let mut state = self.inner.lock();
                    state.login_required = true;
                    state.last_refresh_error = Some((attempt, HelixError::LoginRequired));
                    state.refreshing = false;
                    guard.completed = true;
                    self.inner.condvar.notify_all();
                    return Err(HelixError::LoginRequired);
                }
                Err(AuthError::Network(msg)) => {
                    // Keep the old tokens intact on transient network failure.
                    let err = HelixError::Twitch(TwitchError::Network(msg));
                    let mut state = self.inner.lock();
                    state.last_refresh_error = Some((attempt, err.clone()));
                    state.refreshing = false;
                    guard.completed = true;
                    self.inner.condvar.notify_all();
                    return Err(err);
                }
                Err(AuthError::Protocol(msg)) => {
                    // Keep the old tokens intact on unexpected protocol error.
                    let err = HelixError::Twitch(TwitchError::Protocol(msg));
                    let mut state = self.inner.lock();
                    state.last_refresh_error = Some((attempt, err.clone()));
                    state.refreshing = false;
                    guard.completed = true;
                    self.inner.condvar.notify_all();
                    return Err(err);
                }
            }
        }
    }
}

enum HttpMethod<'a> {
    Get,
    Post(&'a [u8]),
}

fn is_expiring_soon(tokens: &Tokens) -> bool {
    tokens.expires_at_unix > 0
        && auth::now_unix().saturating_add(PROACTIVE_REFRESH_SECS) >= tokens.expires_at_unix
}

fn is_numeric_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

fn validate_numeric_id(id: &str) -> Result<&str, HelixError> {
    let trimmed = id.trim();
    if is_numeric_id(trimmed) {
        Ok(trimmed)
    } else {
        Err(HelixError::Twitch(TwitchError::Protocol(
            "invalid numeric id".to_string(),
        )))
    }
}

fn sanitize_chat_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn parse_rate_limit_delay(resp: &ureq::http::Response<ureq::Body>) -> Duration {
    if let Some(raw) = resp
        .headers()
        .get("Ratelimit-Reset")
        .and_then(|v| v.to_str().ok())
        && let Ok(reset_unix) = raw.trim().parse::<i64>()
    {
        return delay_from_reset_unix(reset_unix, auth::now_unix());
    }
    if let Some(raw) = resp
        .headers()
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        && let Ok(secs) = raw.trim().parse::<u64>()
    {
        return Duration::from_secs(secs.clamp(1, MAX_RATE_LIMIT_SECS));
    }
    Duration::from_secs(DEFAULT_RATE_LIMIT_SECS)
}

fn delay_from_reset_unix(reset_unix: i64, now_unix: i64) -> Duration {
    let delta = reset_unix.saturating_sub(now_unix);
    let secs = if delta <= 0 {
        1
    } else {
        (delta as u64).min(MAX_RATE_LIMIT_SECS)
    };
    Duration::from_secs(secs)
}

fn build_emote_url(template: &str, item: &HelixUserEmote) -> Option<String> {
    if !item
        .id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let format = "static";
    let theme = if item.theme_mode.iter().any(|t| t == "dark") || item.theme_mode.is_empty() {
        "dark"
    } else {
        item.theme_mode[0].as_str()
    };
    let scale = if item.scale.iter().any(|s| s == "1.0") || item.scale.is_empty() {
        "1.0"
    } else {
        item.scale[0].as_str()
    };

    if !template.is_empty() {
        let candidate = template
            .replace("{{id}}", &item.id)
            .replace("{{format}}", format)
            .replace("{{theme_mode}}", theme)
            .replace("{{scale}}", scale);
        if candidate.starts_with("https://static-cdn.jtvnw.net/")
            && candidate
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'\\')
        {
            return Some(candidate);
        }
    }

    Some(twitch_emote_url(&item.id))
}

fn map_drop_reason_sv(code: &str, message: &str) -> String {
    let code_lower = code.trim().to_ascii_lowercase();
    let msg_lower = message.trim().to_ascii_lowercase();

    match code_lower.as_str() {
        "followers_only_mode"
        | "msg_followersonly"
        | "msg_followersonly_followed"
        | "msg_followersonly_zero" => return "Chatten är endast för följare.".to_string(),
        "slow_mode" | "msg_slowmode" => {
            return "Långsamt läge är aktivt. Vänta en stund innan du skickar igen.".to_string();
        }
        "subs_only_mode" | "msg_subsonly" => {
            return "Chatten är endast för prenumeranter.".to_string();
        }
        "user_banned" | "msg_banned" => return "Du är avstängd från den här chatten.".to_string(),
        "user_timed_out" | "msg_timedout" => {
            return "Du har fått en timeout i den här chatten.".to_string();
        }
        "user_warned" => {
            return "Du har en varning som måste bekräftas på Twitch innan du kan chatta."
                .to_string();
        }
        "msg_duplicate" | "duplicate" => {
            return "Samma meddelande kan inte skickas två gånger i rad.".to_string();
        }
        "verified_account" | "msg_verified_email" | "msg_requires_verified_phone_number" => {
            return "Chatten kräver verifierad e-post eller telefonnummer på Twitch.".to_string();
        }
        "emote_only_mode" | "msg_emoteonly" => {
            return "Chatten är i endast emote-läge.".to_string();
        }
        "unique_mode" | "msg_r9k" => return "Chatten kräver unika meddelanden.".to_string(),
        "automod_held" | "msg_rejected" | "msg_rejected_mandatory" => {
            return "Meddelandet blockerades av kanalens moderering.".to_string();
        }
        "channel_settings" | "channel_settings_block" => {
            // Fall through to keyword inspection on `message` in case Twitch specifies the exact rule.
        }
        _ => {}
    }

    if let Some(mapped) = map_chat_keywords_sv(&msg_lower) {
        return mapped.to_string();
    }
    if code_lower == "channel_settings" || code_lower == "channel_settings_block" {
        return "Meddelandet tillåts inte av kanalens chattinställningar.".to_string();
    }
    "Meddelandet kunde inte skickas.".to_string()
}

fn map_chat_http_error(status: u16, message: &str) -> SendError {
    let lower = message.trim().to_ascii_lowercase();
    if status == 400 && (lower.contains("500") || lower.contains("too long")) {
        return SendError::TooLong;
    }
    if let Some(mapped) = map_chat_keywords_sv(&lower) {
        return SendError::Dropped {
            reason_sv: mapped.to_string(),
        };
    }
    let reason_sv = match status {
        403 => "Du har inte behörighet att skicka meddelanden i den här chatten.",
        _ => "Meddelandet kunde inte skickas.",
    };
    SendError::Dropped {
        reason_sv: reason_sv.to_string(),
    }
}

fn map_chat_keywords_sv(lower: &str) -> Option<&'static str> {
    if lower.is_empty() {
        return None;
    }
    if lower.contains("follower") {
        Some("Chatten är endast för följare.")
    } else if lower.contains("slow mode") || lower.contains("slowmode") || lower.contains("too quickly")
    {
        Some("Långsamt läge är aktivt. Vänta en stund innan du skickar igen.")
    } else if lower.contains("subscriber") || lower.contains("sub-only") || lower.contains("subs-only")
    {
        Some("Chatten är endast för prenumeranter.")
    } else if lower.contains("timed out") || lower.contains("timeout") {
        Some("Du har fått en timeout i den här chatten.")
    } else if lower.contains("banned") || lower.contains("suspended") {
        Some("Du är avstängd från den här chatten.")
    } else if lower.contains("warning") || lower.contains("warned") {
        Some("Du har en varning som måste bekräftas på Twitch innan du kan chatta.")
    } else if lower.contains("identical") || lower.contains("duplicate") {
        Some("Samma meddelande kan inte skickas två gånger i rad.")
    } else if lower.contains("verified") || lower.contains("email") || lower.contains("phone") {
        Some("Chatten kräver verifierad e-post eller telefonnummer på Twitch.")
    } else if lower.contains("emote-only") || lower.contains("emote only") {
        Some("Chatten är i endast emote-läge.")
    } else if lower.contains("unique") || lower.contains("r9k") {
        Some("Chatten kräver unika meddelanden.")
    } else if lower.contains("automod") || lower.contains("prohibited") || lower.contains("blocked") {
        Some("Meddelandet blockerades av kanalens moderering.")
    } else {
        None
    }
}

fn extract_helix_error_message(bytes: &[u8]) -> Option<String> {
    let err: HelixErrorBody = serde_json::from_slice(bytes).ok()?;
    err.message.filter(|s| !s.trim().is_empty())
}

// --- JSON DTOs ---

#[derive(Deserialize)]
struct HelixList<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
}

#[derive(Deserialize)]
struct HelixPagedList<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    pagination: Option<HelixPagination>,
}

#[derive(Deserialize)]
struct HelixPagination {
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct HelixUser {
    id: String,
    login: String,
    #[serde(default)]
    display_name: String,
    profile_image_url: Option<String>,
}

#[derive(Deserialize)]
struct HelixStream {
    user_id: String,
    user_login: String,
    #[serde(default)]
    user_name: String,
    game_name: Option<String>,
    title: Option<String>,
    viewer_count: Option<u64>,
    started_at: Option<String>,
    thumbnail_url: Option<String>,
    tags: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct HelixFollowedChannel {
    broadcaster_id: String,
    broadcaster_login: String,
    #[serde(default)]
    broadcaster_name: String,
    followed_at: Option<String>,
}

#[derive(Serialize)]
struct SendChatRequest<'a> {
    broadcaster_id: &'a str,
    sender_id: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_parent_message_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct SendChatResult {
    is_sent: bool,
    drop_reason: Option<DropReason>,
}

#[derive(Deserialize)]
struct DropReason {
    code: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct HelixErrorBody {
    message: Option<String>,
}

#[derive(Deserialize)]
struct UserEmotesResponse {
    #[serde(default)]
    data: Vec<HelixUserEmote>,
    template: Option<String>,
    pagination: Option<HelixPagination>,
}

#[derive(Deserialize)]
struct HelixUserEmote {
    id: String,
    name: String,
    emote_type: Option<String>,
    owner_id: Option<String>,
    #[serde(default)]
    scale: Vec<String>,
    #[serde(default)]
    theme_mode: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_helix_client_tokens() {
        let secret = "secret_helix_access_999";
        let refresh = "secret_helix_refresh_888";
        let client = HelixClient::new(
            "cid".into(),
            Tokens {
                access: secret.into(),
                refresh: refresh.into(),
                expires_at_unix: 0,
                scopes: vec![],
            },
            "42".into(),
            Box::new(|_| {}),
        );
        let dbg = format!("{client:?}");
        assert!(!dbg.contains(secret), "{dbg}");
        assert!(!dbg.contains(refresh), "{dbg}");
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn chat_text_sanitization_and_length_checks() {
        assert_eq!(sanitize_chat_text("  hej\r\n\t\x00världen  "), "hejvärlden");
        assert_eq!(sanitize_chat_text("\r\n\x07   "), "");
        let client = HelixClient::new(
            "cid".into(),
            Tokens {
                access: "a".into(),
                refresh: "r".into(),
                expires_at_unix: 0,
                scopes: vec![],
            },
            "42".into(),
            Box::new(|_| {}),
        );
        assert_eq!(client.send_chat("100", " \r\n\t ", None), Err(SendError::Empty));
        let over = "ö".repeat(501);
        assert_eq!(client.send_chat("100", &over, None), Err(SendError::TooLong));
    }

    #[test]
    fn maps_drop_reasons_and_http_errors_to_swedish() {
        for (code, msg, expected_substr) in [
            ("followers_only_mode", "", "följare"),
            ("slow_mode", "", "Långsamt"),
            ("subs_only_mode", "", "prenumeranter"),
            ("user_banned", "", "avstängd"),
            ("user_timed_out", "", "timeout"),
            ("msg_duplicate", "", "två gånger"),
            ("verified_account", "", "verifierad"),
            ("emote_only_mode", "", "emote"),
            ("automod_held", "", "moderering"),
            (
                "channel_settings",
                "You must verify your phone number to chat",
                "verifierad",
            ),
            (
                "channel_settings",
                "This room is in followers-only mode",
                "följare",
            ),
        ] {
            let sv = map_drop_reason_sv(code, msg);
            assert!(
                sv.contains(expected_substr),
                "code={code} msg={msg} -> {sv}"
            );
        }

        assert_eq!(
            map_chat_http_error(400, "message may not exceed 500 characters"),
            SendError::TooLong
        );
        assert!(matches!(
            map_chat_http_error(403, "The sender is banned in this channel"),
            SendError::Dropped { reason_sv } if reason_sv.contains("avstängd")
        ));
        assert!(matches!(
            map_chat_http_error(403, "The user must have a verified email"),
            SendError::Dropped { reason_sv } if reason_sv.contains("verifierad")
        ));
        assert!(matches!(
            map_chat_http_error(403, "missing scope"),
            SendError::Dropped { reason_sv } if reason_sv.contains("behörighet")
        ));
    }

    #[test]
    fn rate_limit_delay_is_bounded() {
        assert_eq!(delay_from_reset_unix(1010, 1000), Duration::from_secs(10));
        assert_eq!(delay_from_reset_unix(1000, 1000), Duration::from_secs(1));
        assert_eq!(delay_from_reset_unix(990, 1000), Duration::from_secs(1));
        assert_eq!(
            delay_from_reset_unix(1000 + 99999, 1000),
            Duration::from_secs(MAX_RATE_LIMIT_SECS)
        );
    }

    #[test]
    fn builds_safe_emote_urls_from_template() {
        let item = HelixUserEmote {
            id: "emotesv2_abc123".into(),
            name: "Kappa".into(),
            emote_type: Some("globals".into()),
            owner_id: Some("0".into()),
            scale: vec!["1.0".into(), "2.0".into()],
            theme_mode: vec!["light".into(), "dark".into()],
        };
        assert_eq!(
            build_emote_url(
                "https://static-cdn.jtvnw.net/emoticons/v2/{{id}}/{{format}}/{{theme_mode}}/{{scale}}",
                &item
            )
            .as_deref(),
            Some("https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_abc123/static/dark/1.0")
        );
        // Untrusted template host falls back to static-cdn.jtvnw.net.
        assert_eq!(
            build_emote_url("https://evil.example/{{id}}", &item).as_deref(),
            Some("https://static-cdn.jtvnw.net/emoticons/v2/emotesv2_abc123/default/dark/1.0")
        );
    }
}
