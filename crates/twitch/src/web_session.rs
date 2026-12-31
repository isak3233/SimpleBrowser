//! What the user's own twitch.tv session allows: playback as that user, channel points,
//! following and watch reports.
//!
//! The web token gives full access to the account. It is sent only in the `Authorization`
//! header to the client's GQL address, without following redirects, and is never part of a
//! URL, a body, an error or `Debug` output.

use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::chat::twitch_emote_url;
use crate::client::{GqlResponse, StreamCard, TwitchClient, gql_failure, normalize_login, sanitize_tags};
use crate::error::TwitchError;
use crate::helix::{Account, UserEmote};
use crate::http;
use crate::route::{is_valid_channel_login, percent_encode};

const MAX_HEADER_TOKEN: usize = 512;
/// Integrity tokens are far longer than login tokens.
const MAX_INTEGRITY_TOKEN: usize = 8 * 1024;
const MAX_HEADER_ID: usize = 128;
const MAX_ID_DIGITS: usize = 20;
const MAX_CLAIM_ID: usize = 64;
const MAX_NAME_CHARS: usize = 64;
const MAX_INTEGRITY_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const ICON_PREFIX: &str = "https://static-cdn.jtvnw.net/";
const MAX_WEB_FOLLOWED_PAGES: usize = 20;
const MAX_WEB_FOLLOWED_LIVE: usize = 500;
const MAX_WEB_FOLLOWS_PAGES: usize = 100;
/// The most Twitch gives in one page. Pages after the first need an integrity token.
const WEB_FOLLOWS_PAGE: usize = 100;

/// A query registered by twitch.tv, sent by name and hash. Twitch refuses our own query text
/// for the follow lists (`service error`). A new hash is needed if Twitch drops one of these.
struct Persisted {
    name: &'static str,
    hash: &'static str,
    /// Where the list is in `data`.
    user: &'static str,
    list: &'static str,
}

const CHANNEL_FOLLOWS: Persisted = Persisted {
    name: "ChannelFollows",
    hash: "eecf815273d3d949e5cf0085cc5084cd8a1b5b7b6f7990cf43cb0beadf546907",
    user: "user",
    list: "follows",
};

const FOLLOWING_LIVE: Persisted = Persisted {
    name: "FollowingLive_CurrentUser",
    hash: "bbfa83064e90280dce3eaa9de3a18eb6647505546336313241afdf569b6b34b6",
    user: "currentUser",
    list: "followedLiveUsers",
};
const MAX_WEB_USER_EMOTES: usize = 1000;
const MAX_WEB_CHAT_CHARS: usize = 500;

/// The logged-in session of twitch.tv: its `auth-token` cookie and what belongs to it.
pub struct WebAuth {
    token: String,
    user_id: String,
    device_id: Option<String>,
}

impl WebAuth {
    pub fn new(token: String, user_id: String, device_id: Option<String>) -> Self {
        Self {
            token,
            user_id,
            device_id: device_id.filter(|d| !d.is_empty()),
        }
    }

    /// Whether everything here can be sent; anything else counts as not logged in.
    fn is_usable(&self) -> bool {
        header_safe(&self.token, MAX_HEADER_TOKEN)
            && is_numeric_id(&self.user_id)
            && self.user_id.parse::<u64>().is_ok()
            && self
                .device_id
                .as_deref()
                .is_none_or(|d| header_safe(d, MAX_HEADER_ID))
    }
}

impl fmt::Debug for WebAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for WebAuth {
    fn drop(&mut self) {
        wipe(&mut self.token);
    }
}

/// The `Client-Integrity` token of a browser session and the headers that go with it.
pub struct Integrity {
    token: String,
    device_id: String,
    session_id: String,
    client_version: String,
    expires: Instant,
}

impl Integrity {
    pub fn new(
        token: String,
        device_id: String,
        session_id: String,
        client_version: String,
        lifetime: Duration,
    ) -> Self {
        Self {
            token,
            device_id,
            session_id,
            client_version,
            expires: Instant::now() + lifetime.min(MAX_INTEGRITY_LIFETIME),
        }
    }

    fn is_usable(&self) -> bool {
        header_safe(&self.token, MAX_INTEGRITY_TOKEN)
            && [&self.device_id, &self.session_id, &self.client_version]
                .iter()
                .all(|v| header_safe(v, MAX_HEADER_ID))
    }

    fn is_current(&self) -> bool {
        Instant::now() < self.expires
    }
}

impl fmt::Debug for Integrity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for Integrity {
    fn drop(&mut self) {
        wipe(&mut self.token);
    }
}

/// Who Twitch took the viewer to be when it allowed playback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaybackIdentity {
    pub logged_in: bool,
    /// The web token was refused (and forgotten); playback is anonymous.
    pub auth_rejected: bool,
    pub subscriber: bool,
    pub turbo: bool,
    pub shows_ads: bool,
    pub max_resolution: String,
}

/// The user's channel points on one channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelPoints {
    pub balance: u64,
    /// A bonus that can be claimed now.
    pub claim_id: Option<String>,
    pub name: Option<String>,
    pub icon_url: Option<String>,
}

/// A channel the user follows, live or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFollow {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

/// The stream that is being watched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchReport {
    pub channel_login: String,
    pub channel_id: String,
    pub broadcast_id: String,
}

/// Errors returned by [`TwitchClient::web_send_chat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebChatError {
    Empty,
    TooLong,
    Dropped { reason_sv: String },
    Web(WebError),
}

impl WebChatError {
    pub fn user_message_sv(&self) -> String {
        match self {
            WebChatError::Empty => "Meddelandet kan inte vara tomt.".to_string(),
            WebChatError::TooLong => "Meddelandet är för långt (max 500 tecken).".to_string(),
            WebChatError::Dropped { reason_sv } => reason_sv.clone(),
            WebChatError::Web(WebError::NotLoggedIn | WebError::AuthRejected) => {
                "Logga in på Twitch igen.".to_string()
            }
            WebChatError::Web(WebError::IntegrityRequired) => {
                "Verifiering krävs av Twitch. Försök igen.".to_string()
            }
            WebChatError::Web(WebError::Twitch(err)) => err.user_message_sv(),
        }
    }
}

impl fmt::Display for WebChatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebChatError::Empty => write!(f, "chat message is empty"),
            WebChatError::TooLong => write!(f, "chat message exceeds 500 characters"),
            WebChatError::Dropped { reason_sv } => write!(f, "chat message dropped: {reason_sv}"),
            WebChatError::Web(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for WebChatError {}

impl From<WebError> for WebChatError {
    fn from(e: WebError) -> Self {
        WebChatError::Web(e)
    }
}

/// Errors of the calls that act as the logged-in user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebError {
    NotLoggedIn,
    /// The token was refused and has been forgotten.
    AuthRejected,
    /// There is no usable `Client-Integrity` token.
    IntegrityRequired,
    Twitch(TwitchError),
}

impl fmt::Display for WebError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WebError::NotLoggedIn => write!(f, "not logged in"),
            WebError::AuthRejected => write!(f, "web login rejected"),
            WebError::IntegrityRequired => write!(f, "integrity token required"),
            WebError::Twitch(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for WebError {}

impl From<TwitchError> for WebError {
    fn from(e: TwitchError) -> Self {
        WebError::Twitch(e)
    }
}

/// Creates a new install id in the format used by twitch.tv's unique_id cookie.
pub fn new_device_id() -> String {
    let state = RandomState::new();
    format!("{:016x}{:016x}", state.hash_one(0_u8), state.hash_one(1_u8))
}

pub fn is_valid_device_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Shared by all clones of a client.
#[derive(Default)]
pub(crate) struct Session {
    device_id: Option<String>,
    auth: Option<Arc<WebAuth>>,
    integrity: Option<Arc<Integrity>>,
}

impl TwitchClient {
    /// Sets or forgets the web login. Unusable values count as not logged in.
    pub fn set_web_auth(&self, auth: Option<WebAuth>) {
        let auth = auth.filter(WebAuth::is_usable).map(Arc::new);
        let mut session = self.session();
        // An integrity token belongs to the session it was made in.
        let replaced = match (&session.auth, &auth) {
            (Some(old), Some(new)) => old.token != new.token,
            (_, new) => new.is_none(),
        };
        if replaced {
            session.integrity = None;
        }
        session.auth = auth;
    }

    pub fn set_device_id(&self, id: Option<String>) {
        self.session().device_id = id.filter(|id| is_valid_device_id(id));
    }

    pub(crate) fn device_id(&self) -> Option<String> {
        self.session().device_id.clone()
    }

    pub fn set_integrity(&self, integrity: Option<Integrity>) {
        self.session().integrity = integrity.filter(Integrity::is_usable).map(Arc::new);
    }

    /// Whether an integrity token is present and has not expired.
    pub fn has_integrity(&self) -> bool {
        self.integrity().is_some()
    }

    /// The logged-in user's profile via twitch.tv's web session (`currentUser`).
    pub fn web_me(&self) -> Result<Account, WebError> {
        const QUERY: &str = "query { \
            currentUser { id login displayName profileImageURL(width: 300) } \
        }";
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let resp: GqlResponse<WebMeData> = self.authed_query(&auth, None, QUERY, json!({}))?;
        let Some(user) = resp.data.and_then(|d| d.current_user) else {
            return Err(WebError::AuthRejected);
        };
        if user.id.trim().is_empty() || user.login.trim().is_empty() {
            return Err(TwitchError::Protocol("incomplete currentUser in GQL response".into()).into());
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

    /// Followed live streams via twitch.tv's web session (`currentUser.followedLiveUsers`).
    ///
    /// Sends the cached `Client-Integrity` token when there is one; returns
    /// [`WebError::IntegrityRequired`] if Twitch demands a fresh one.
    pub fn web_followed_live(&self) -> Result<Vec<StreamCard>, WebError> {
        let mut out: Vec<StreamCard> = Vec::new();
        let mut seen = HashSet::new();
        self.web_pages(
            &FOLLOWING_LIVE,
            json!({ "imageWidth": 300, "limit": WEB_FOLLOWS_PAGE, "includeCostreaming": true }),
            MAX_WEB_FOLLOWED_PAGES,
            |node| {
                if let Some(card) = parse_web_followed_node(node)
                    && seen.insert(card.login.clone())
                {
                    out.push(card);
                }
                out.len() < MAX_WEB_FOLLOWED_LIVE
            },
        )?;
        out.sort_by(|a, b| b.viewers.cmp(&a.viewers).then_with(|| a.login.cmp(&b.login)));
        Ok(out)
    }

    /// All channels the user follows (`currentUser.follows`), in Twitch's order. Errors and
    /// integrity work as for [`Self::web_followed_live`].
    pub fn web_follows(&self) -> Result<Vec<WebFollow>, WebError> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let variables = json!({ "limit": WEB_FOLLOWS_PAGE, "order": "DESC" });
        self.web_pages(&CHANNEL_FOLLOWS, variables, MAX_WEB_FOLLOWS_PAGES, |node| {
            if let Some(follow) = parse_web_follow(node)
                && seen.insert(follow.login.clone())
            {
                out.push(follow);
            }
            true
        })?;
        Ok(out)
    }

    /// Walks the list of `query`, handing every node to `take` until it
    /// returns false. A failed or incomplete answer is an error, never a shorter list.
    fn web_pages(
        &self,
        query: &Persisted,
        mut variables: Value,
        max_pages: usize,
        mut take: impl FnMut(&Value) -> bool,
    ) -> Result<(), WebError> {
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let integrity = self.integrity();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..max_pages {
            if let Some(cursor) = &cursor {
                variables["cursor"] = json!(cursor);
            }
            let payload = json!({
                "operationName": query.name,
                "variables": variables,
                "extensions": { "persistedQuery": { "version": 1, "sha256Hash": query.hash } },
            });
            let resp: GqlResponse<Value> =
                self.authed_request(&auth, integrity.as_deref(), payload)?;
            let field = query.list;
            let user = resp.data.as_ref().and_then(|d| d.get(query.user));
            let conn = user.and_then(|u| u.get(field));
            // An error about a single channel comes with a usable list, which is kept.
            let edges = conn.and_then(|c| c.get("edges")).and_then(Value::as_array);
            if edges.is_none_or(Vec::is_empty)
                && let Some(error) = gql_failure(&resp.errors)
            {
                return Err(error.into());
            }
            let Some(edges) = edges else {
                if user.is_some_and(Value::is_null) {
                    return Err(WebError::AuthRejected);
                }
                return Err(TwitchError::Protocol(format!("no {field} in response")).into());
            };
            let mut last_cursor = None;
            for edge in edges {
                if let Some(c) = edge.get("cursor").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    last_cursor = Some(c.to_string());
                }
                if let Some(node) = edge.get("node").filter(|n| !n.is_null())
                    && !take(node)
                {
                    return Ok(());
                }
            }
            let has_next = conn
                .and_then(|c| c.get("pageInfo"))
                .and_then(|p| p.get("hasNextPage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_next {
                break;
            }
            match last_cursor {
                Some(c) if seen_cursors.insert(c.clone()) => cursor = Some(c),
                _ => break,
            }
        }
        Ok(())
    }

    /// Checks whether the logged-in web session follows `broadcaster_id`.
    /// Returns `Ok(Some(followed_at))` if following, or `Ok(None)` if not.
    pub fn web_is_following(&self, broadcaster_id: &str) -> Result<Option<String>, WebError> {
        if !is_numeric_id(broadcaster_id) {
            return Err(invalid_id());
        }
        const QUERY: &str = "query($id: ID!) { \
            user(id: $id) { id self { follower { followedAt } } } \
        }";
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let resp: GqlResponse<Value> =
            self.authed_query(&auth, None, QUERY, json!({ "id": broadcaster_id }))?;
        let follower = resp
            .data
            .as_ref()
            .and_then(|d| d.get("user"))
            .and_then(|u| u.get("self"))
            .and_then(|s| s.get("follower"))
            .filter(|f| !f.is_null());
        Ok(follower.map(|f| {
            f.get("followedAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }))
    }

    /// Fetches emotes available to the logged-in web session (`currentUser.emoteSets`).
    pub fn web_user_emotes(&self, _broadcaster_id: Option<&str>) -> Result<Vec<UserEmote>, WebError> {
        const QUERY: &str = "query { \
            currentUser { \
                emoteSets { \
                    id \
                    owner { id login displayName } \
                    emotes { id token type } \
                } \
            } \
        }";
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let resp: GqlResponse<Value> = self.authed_query(&auth, None, QUERY, json!({}))?;
        let Some(sets) = resp
            .data
            .as_ref()
            .and_then(|d| d.get("currentUser"))
            .and_then(|u| u.get("emoteSets"))
            .and_then(Value::as_array)
        else {
            if resp.data.as_ref().and_then(|d| d.get("currentUser")).is_some_and(Value::is_null) {
                return Err(WebError::AuthRejected);
            }
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for set in sets {
            let owner_id = set
                .get("owner")
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("0");
            let Some(emotes) = set.get("emotes").and_then(Value::as_array) else {
                continue;
            };
            for em in emotes {
                if out.len() >= MAX_WEB_USER_EMOTES {
                    return Ok(out);
                }
                let Some(id) = em.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let Some(token) = em
                    .get("token")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !seen.insert(token.to_string()) {
                    continue;
                }
                let emote_type = em
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                out.push(UserEmote {
                    id: id.to_string(),
                    name: token.to_string(),
                    url: twitch_emote_url(id),
                    emote_type,
                    owner_id: owner_id.to_string(),
                });
            }
        }
        Ok(out)
    }

    /// Sends a chat message via twitch.tv's web session (`sendChatMessage` GQL mutation).
    /// Passes the cached `Client-Integrity` token when available; returns
    /// [`WebError::IntegrityRequired`] if Twitch demands a fresh one.
    pub fn web_send_chat(
        &self,
        broadcaster_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(), WebChatError> {
        let cleaned: String = text
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        if cleaned.is_empty() {
            return Err(WebChatError::Empty);
        }
        if cleaned.chars().count() > MAX_WEB_CHAT_CHARS {
            return Err(WebChatError::TooLong);
        }
        if !is_numeric_id(broadcaster_id) {
            return Err(invalid_id().into());
        }
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let integrity = self.integrity();
        let nonce = new_device_id();
        let mut input = json!({
            "channelID": broadcaster_id,
            "message": cleaned,
            "nonce": nonce,
        });
        if let Some(reply) = reply_to
            .map(|s| {
                s.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(128)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty())
        {
            input["replyParentMessageID"] = Value::String(reply);
        }
        const MUTATION: &str = "mutation($input: SendChatMessageInput!) { \
            sendChatMessage(input: $input) { message { id } dropReason } \
        }";
        let resp: GqlResponse<Value> = self.authed_query(
            &auth,
            integrity.as_deref(),
            MUTATION,
            json!({ "input": input }),
        )?;
        let payload = resp.data.as_ref().and_then(|d| d.get("sendChatMessage"));
        let Some(payload) = payload.filter(|p| !p.is_null()) else {
            return Err(gql_failure(&resp.errors)
                .map(WebError::from)
                .unwrap_or_else(|| TwitchError::Protocol("no sendChatMessage in response".into()).into())
                .into());
        };
        if let Some(reason) = payload
            .get("dropReason")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Err(WebChatError::Dropped {
                reason_sv: map_web_chat_drop_reason_sv(reason),
            });
        }
        Ok(())
    }

    /// The user's points on a channel; `None` when the channel has them turned off.
    pub fn channel_points(&self, login: &str) -> Result<Option<ChannelPoints>, WebError> {
        let login = normalize_login(login)?;
        const QUERY: &str = "query($login: String!) { \
            channel(name: $login) { \
                id \
                self { communityPoints { balance availableClaim { id } } } \
                communityPointsSettings { name isEnabled image { url } } \
            } \
        }";

        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let resp: GqlResponse<PointsData> =
            self.authed_query(&auth, None, QUERY, json!({ "login": login }))?;
        channel_points(resp)
    }

    /// Claims the bonus that [`ChannelPoints::claim_id`] names.
    pub fn claim_points(&self, channel_id: &str, claim_id: &str) -> Result<(), WebError> {
        const QUERY: &str = "mutation($input: ClaimCommunityPointsInput!) { \
            claimCommunityPoints(input: $input) { claim { id } error { code } } \
        }";

        let (auth, integrity) = self.auth_and_integrity()?;
        if !is_numeric_id(channel_id) || !is_claim_id(claim_id) {
            return Err(invalid_id());
        }
        let input = json!({ "channelID": channel_id, "claimID": claim_id });
        self.mutate(&auth, &integrity, QUERY, input, "claimCommunityPoints")
    }

    /// Follows or unfollows a channel.
    pub fn set_following(&self, channel_id: &str, follow: bool) -> Result<(), WebError> {
        const FOLLOW: &str = "mutation($input: FollowUserInput!) { \
            followUser(input: $input) { follow { user { id } } error { code } } \
        }";
        // `UnfollowUserPayload` has no `error` field; asking for one fails the whole request.
        const UNFOLLOW: &str = "mutation($input: UnfollowUserInput!) { \
            unfollowUser(input: $input) { follow { user { id } } } \
        }";

        let (auth, integrity) = self.auth_and_integrity()?;
        if !is_numeric_id(channel_id) {
            return Err(invalid_id());
        }
        let (query, input, field) = if follow {
            let input = json!({ "targetID": channel_id, "disableNotifications": true });
            (FOLLOW, input, "followUser")
        } else {
            (UNFOLLOW, json!({ "targetID": channel_id }), "unfollowUser")
        };
        self.mutate(&auth, &integrity, query, input, field)
    }

    /// Tells Twitch that a minute of a stream was watched, which is what earns points.
    pub fn report_watching(&self, report: &WatchReport) -> Result<(), WebError> {
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let user_id: u64 = auth.user_id.parse().map_err(|_| WebError::NotLoggedIn)?;
        let login = normalize_login(&report.channel_login)?;
        if !is_numeric_id(&report.channel_id) || !is_numeric_id(&report.broadcast_id) {
            return Err(invalid_id());
        }

        let event = json!([{
            "event": "minute-watched",
            "properties": {
                "channel_id": report.channel_id,
                "broadcast_id": report.broadcast_id,
                "player": "site",
                "user_id": user_id,
                "live": true,
                "channel": login,
            },
        }]);
        let body = format!("data={}", percent_encode(&base64(event.to_string().as_bytes())));

        // Deliberately no `Authorization`: the token does not belong here.
        let url = self.spade_url();
        let resp = http::agent_for(url)
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.as_bytes())
            .map_err(http::map_ureq_error)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(TwitchError::Protocol(format!("watch report HTTP {status}")).into());
        }
        Ok(())
    }

    fn session(&self) -> MutexGuard<'_, Session> {
        self.session_lock().lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A snapshot, so that no lock is held during a request.
    pub(crate) fn web_auth(&self) -> Option<Arc<WebAuth>> {
        self.session().auth.clone()
    }

    fn integrity(&self) -> Option<Arc<Integrity>> {
        self.session().integrity.clone().filter(|i| i.is_current())
    }

    fn auth_and_integrity(&self) -> Result<(Arc<WebAuth>, Arc<Integrity>), WebError> {
        let auth = self.web_auth().ok_or(WebError::NotLoggedIn)?;
        let integrity = self.integrity().ok_or(WebError::IntegrityRequired)?;
        Ok((auth, integrity))
    }

    /// Forgets the login Twitch refused, unless a newer one has replaced it meanwhile.
    fn forget_auth(&self, rejected: &WebAuth) {
        let mut session = self.session();
        if session.auth.as_ref().is_some_and(|a| a.token == rejected.token) {
            session.auth = None;
            session.integrity = None;
        }
    }

    fn forget_integrity(&self, failed: Option<&Integrity>) {
        let mut session = self.session();
        if let Some(failed) = failed
            && session
                .integrity
                .as_ref()
                .is_some_and(|i| i.token == failed.token)
        {
            session.integrity = None;
        }
    }

    /// A GQL request made as the logged-in user. It goes to the GQL address only.
    pub(crate) fn authed_query<T: for<'de> Deserialize<'de>>(
        &self,
        auth: &WebAuth,
        integrity: Option<&Integrity>,
        query: &str,
        variables: Value,
    ) -> Result<GqlResponse<T>, WebError> {
        let payload = json!({ "query": query, "variables": variables });
        self.authed_request(auth, integrity, payload)
    }

    fn authed_request<T: for<'de> Deserialize<'de>>(
        &self,
        auth: &WebAuth,
        integrity: Option<&Integrity>,
        payload: Value,
    ) -> Result<GqlResponse<T>, WebError> {
        let mut headers = vec![("Authorization", format!("OAuth {}", auth.token))];
        let device_id = match integrity {
            Some(i) => {
                headers.push(("Client-Integrity", i.token.clone()));
                headers.push(("Client-Session-Id", i.session_id.clone()));
                headers.push(("Client-Version", i.client_version.clone()));
                Some(i.device_id.clone())
            }
            None => auth.device_id.clone().or_else(|| self.device_id()),
        };
        if let Some(id) = &device_id {
            headers.push(("X-Device-Id", id.clone()));
        }

        let sent = self.send_gql_payload(payload, &headers);
        for (_, value) in &mut headers {
            wipe(value);
        }
        let (status, bytes) = sent?;

        if status == 401 {
            self.forget_auth(auth);
            return Err(WebError::AuthRejected);
        }
        if !(200..300).contains(&status) {
            return Err(TwitchError::Protocol(format!("GQL HTTP {status}")).into());
        }
        let parsed = GqlResponse::parse(&bytes, device_id.as_deref())?;
        if parsed
            .errors
            .iter()
            .flatten()
            .any(|e| e.code() == Some("IntegrityCheckFailed"))
        {
            self.forget_integrity(integrity);
            return Err(WebError::IntegrityRequired);
        }
        if parsed.data.is_none()
            && let Some(error) = gql_failure(&parsed.errors)
        {
            return Err(error.into());
        }
        Ok(parsed)
    }

    fn mutate(
        &self,
        auth: &WebAuth,
        integrity: &Integrity,
        query: &str,
        input: Value,
        field: &str,
    ) -> Result<(), WebError> {
        let resp: GqlResponse<Value> = self.authed_query(
            auth,
            Some(integrity),
            query,
            json!({ "input": input }),
        )?;
        let payload = resp.data.as_ref().and_then(|d| d.get(field));
        let Some(payload) = payload.filter(|p| !p.is_null()) else {
            return Err(gql_failure(&resp.errors)
                .unwrap_or_else(|| TwitchError::Protocol(format!("no {field} in response")))
                .into());
        };
        if let Some(error) = payload.get("error").filter(|e| !e.is_null()) {
            let code: String = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .chars()
                .take(80)
                .collect();
            return Err(TwitchError::Protocol(format!("{field}: {code}")).into());
        }
        Ok(())
    }
}

/// What the `value` of a playback token says about the viewer.
pub(crate) fn playback_identity(token_json: &str) -> PlaybackIdentity {
    let value: Value = serde_json::from_str(token_json).unwrap_or_default();
    let flag = |name: &str| value.get(name).and_then(Value::as_bool).unwrap_or(false);
    PlaybackIdentity {
        logged_in: value.get("user_id").is_some_and(|id| !id.is_null()),
        auth_rejected: false,
        subscriber: flag("subscriber"),
        turbo: flag("turbo"),
        shows_ads: flag("show_ads"),
        max_resolution: value
            .get("maximum_resolution")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .chars()
            .take(MAX_NAME_CHARS)
            .collect(),
    }
}

fn channel_points(resp: GqlResponse<PointsData>) -> Result<Option<ChannelPoints>, WebError> {
    let Some(channel) = resp.data.and_then(|d| d.channel) else {
        return Err(gql_failure(&resp.errors)
            .unwrap_or(TwitchError::NotFound)
            .into());
    };
    let settings = channel.community_points_settings;
    if settings.as_ref().and_then(|s| s.is_enabled) == Some(false) {
        return Ok(None);
    }
    let Some(points) = channel.viewer.and_then(|v| v.community_points) else {
        // Null because it failed is not the same as turned off.
        return match gql_failure(&resp.errors) {
            Some(error) => Err(error.into()),
            None => Ok(None),
        };
    };
    let (name, image) = settings.map_or((None, None), |s| (s.name, s.image));
    Ok(Some(ChannelPoints {
        balance: points.balance,
        claim_id: points
            .available_claim
            .map(|c| c.id)
            .filter(|id| is_claim_id(id)),
        name: name
            .map(|n| n.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect())
            .filter(|n: &String| !n.is_empty()),
        icon_url: image
            .and_then(|i| i.url)
            .filter(|u| u.starts_with(ICON_PREFIX) && u.bytes().all(|b| b.is_ascii_graphic())),
    }))
}

fn header_safe(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn is_numeric_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_DIGITS && id.bytes().all(|b| b.is_ascii_digit())
}

fn is_claim_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CLAIM_ID
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn invalid_id() -> WebError {
    TwitchError::Protocol("invalid id".to_string()).into()
}

/// Overwrites a secret before its memory is freed.
fn wipe(secret: &mut String) {
    let mut bytes = std::mem::take(secret).into_bytes();
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// Standard alphabet, padded.
pub(crate) fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let mut group = [0u8; 3];
        group[..chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes([0, group[0], group[1], group[2]]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(bits >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn parse_web_follow(node: &Value) -> Option<WebFollow> {
    let text = |name: &str| node.get(name).and_then(Value::as_str).filter(|s| !s.is_empty());
    let login = text("login")
        .filter(|l| is_valid_channel_login(l))?
        .to_ascii_lowercase();
    Some(WebFollow {
        id: text("id").unwrap_or_default().to_string(),
        display_name: text("displayName").unwrap_or(&login).to_string(),
        avatar_url: text("profileImageURL").map(str::to_string),
        login,
    })
}

fn parse_web_followed_node(node: &Value) -> Option<StreamCard> {
    let login = node
        .get("login")
        .and_then(Value::as_str)
        .filter(|l| is_valid_channel_login(l))?
        .to_ascii_lowercase();
    let display_name = node
        .get("displayName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&login)
        .to_string();
    let avatar_url = node
        .get("profileImageURL")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    let stream = node.get("stream").filter(|s| !s.is_null())?;
    let partner = stream
        .pointer("/broadcaster/roles/isPartner")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let title = stream
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let viewers = stream
        .get("viewersCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let started_at = stream
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let thumbnail_url = stream
        .get("previewImageURL")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    let tags = sanitize_tags(
        stream
            .get("freeformTags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string)),
    );
    let game_obj = stream.get("game").filter(|g| !g.is_null());
    let game = game_obj
        .and_then(|g| g.get("displayName").or_else(|| g.get("name")))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let game_slug = game_obj
        .and_then(|g| g.get("slug"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(StreamCard {
        login,
        display_name,
        title,
        game,
        game_slug,
        viewers,
        live: true,
        started_at,
        tags,
        thumbnail_url,
        avatar_url,
        partner,
    })
}

fn map_web_chat_drop_reason_sv(reason: &str) -> String {
    let lower = reason.trim().to_ascii_lowercase();
    match lower.as_str() {
        "followers_only" | "followers_only_mode" | "msg_followersonly" => {
            "Chatten är endast för följare.".to_string()
        }
        "subs_only" | "subs_only_mode" | "msg_subsonly" => {
            "Chatten är endast för prenumeranter.".to_string()
        }
        "emote_only" | "emote_only_mode" | "msg_emoteonly" => {
            "Chatten är i endast emote-läge.".to_string()
        }
        "slow_mode" | "msg_slowmode" => {
            "Långsamt läge är aktivt. Vänta en stund innan du skickar igen.".to_string()
        }
        "unique_mode" | "r9k" | "msg_r9k" => "Chatten kräver unika meddelanden.".to_string(),
        "banned" | "user_banned" | "msg_banned" => {
            "Du är avstängd från den här chatten.".to_string()
        }
        "timed_out" | "user_timed_out" | "msg_timedout" => {
            "Du har fått en timeout i den här chatten.".to_string()
        }
        "duplicate" | "msg_duplicate" => {
            "Samma meddelande kan inte skickas två gånger i rad.".to_string()
        }
        "rate_limited" | "msg_ratelimit" => {
            "Du skickar meddelanden för snabbt. Vänta en stund.".to_string()
        }
        "verified_account" | "msg_verified_email" | "msg_requires_verified_phone_number" => {
            "Chatten kräver verifierad e-post eller telefonnummer på Twitch.".to_string()
        }
        "automod_held" | "msg_rejected" | "msg_rejected_mandatory" => {
            "Meddelandet blockerades av kanalens moderering.".to_string()
        }
        _ => "Meddelandet kunde inte skickas.".to_string(),
    }
}

#[derive(Deserialize)]
struct WebMeData {
    #[serde(rename = "currentUser")]
    current_user: Option<WebMeUser>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebMeUser {
    id: String,
    login: String,
    #[serde(default)]
    display_name: String,
    #[serde(rename = "profileImageURL")]
    profile_image_url: Option<String>,
}

#[derive(Deserialize)]
struct PointsData {
    channel: Option<PointsChannel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PointsChannel {
    #[serde(rename = "self")]
    viewer: Option<PointsViewer>,
    community_points_settings: Option<PointsSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PointsViewer {
    community_points: Option<Points>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Points {
    balance: u64,
    available_claim: Option<Claim>,
}

#[derive(Deserialize)]
struct Claim {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PointsSettings {
    name: Option<String>,
    is_enabled: Option<bool>,
    image: Option<PointsImage>,
}

#[derive(Deserialize)]
struct PointsImage {
    url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn secrets_are_not_printed() {
        let auth = WebAuth::new("secrettoken".into(), "1".into(), Some("device".into()));
        let integrity = Integrity::new(
            "secretintegrity".into(),
            "d".into(),
            "s".into(),
            "v".into(),
            Duration::MAX,
        );
        assert_eq!(format!("{auth:?}"), "<redacted>");
        assert_eq!(format!("{integrity:#?}"), "<redacted>");
    }

    #[test]
    fn unusable_values_mean_not_logged_in_or_no_integrity() {
        let client = TwitchClient::new();
        let long = "a".repeat(MAX_HEADER_TOKEN + 1);
        for (token, user, device) in [
            ("", "1", None),
            ("to ken", "1", None),
            ("tok\r\nX: y", "1", None),
            ("tök", "1", None),
            (long.as_str(), "1", None),
            ("tok", "abc", None),
            ("tok", "1", Some("dev\n")),
        ] {
            client.set_web_auth(Some(WebAuth::new(
                token.into(),
                user.into(),
                device.map(str::to_string),
            )));
            assert!(client.web_auth().is_none(), "{token:?} {user:?} {device:?}");
        }

        let integrity = |token: &str, lifetime| {
            Integrity::new(token.into(), "d".into(), "s".into(), "v".into(), lifetime)
        };
        let hour = Duration::from_secs(3600);
        client.set_integrity(Some(integrity("ok", hour)));
        assert!(client.clone().has_integrity());
        client.set_integrity(Some(integrity("o\nk", hour)));
        assert!(!client.has_integrity());
        client.set_integrity(Some(integrity("ok", Duration::ZERO)));
        assert!(!client.has_integrity());
    }

    #[test]
    fn a_playback_token_tells_who_is_watching() {
        let anonymous = playback_identity(
            r#"{"user_id":null,"show_ads":true,"maximum_resolution":"FULL_HD"}"#,
        );
        assert!(!anonymous.logged_in && anonymous.shows_ads);
        assert_eq!(anonymous.max_resolution, "FULL_HD");
        let turbo = playback_identity(
            r#"{"user_id":7,"subscriber":true,"turbo":true,"show_ads":false}"#,
        );
        assert!(turbo.logged_in && turbo.subscriber && turbo.turbo && !turbo.shows_ads);
        assert_eq!(playback_identity("garbage"), PlaybackIdentity::default());
    }

    #[test]
    fn web_session_gql_me_followed_follow_emotes_and_chat() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let req_log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().take(10) {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let mut content_len = 0usize;
                let mut auth = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                let _ = reader.read_exact(&mut body);
                let body_str = String::from_utf8_lossy(&body).into_owned();
                req_log.lock().unwrap().push((auth, body_str.clone()));

                let (status, resp) = if body_str.contains("profileImageURL") && !body_str.contains("FollowingLive_CurrentUser") {
                    (200, r#"{"data":{"currentUser":{"id":"42","login":"me","displayName":"Me","profileImageURL":"https://static-cdn.jtvnw.net/me.png"}}}"#)
                } else if body_str.contains("FollowingLive_CurrentUser") {
                    (200, r#"{"data":{"currentUser":{"followedLiveUsers":{"edges":[{"cursor":"c1","node":{"id":"7","login":"alice","displayName":"Alice","profileImageURL":"https://static-cdn.jtvnw.net/a.png","stream":{"broadcaster":{"roles":{"isPartner":true}},"id":"99","title":"Hej!","viewersCount":123,"createdAt":"2026-01-01T00:00:00Z","previewImageURL":"https://static-cdn.jtvnw.net/p.jpg","freeformTags":[{"name":"Svenska"}],"game":{"name":"Just Chatting","displayName":"Just Chatting","slug":"just-chatting"}}}}],"pageInfo":{"hasNextPage":false}}}}}"#)
                } else if body_str.contains("followedAt") {
                    (200, r#"{"data":{"user":{"id":"7","self":{"follower":{"followedAt":"2025-05-01T12:00:00Z"}}}}}"#)
                } else if body_str.contains("emoteSets") {
                    (200, r#"{"data":{"currentUser":{"emoteSets":[{"id":"0","owner":{"id":"0","login":"","displayName":""},"emotes":[{"id":"25","token":"Kappa","type":"GLOBALS"},{"id":"25","token":"Kappa","type":"GLOBALS"}]}]}}}"#)
                } else if body_str.contains("sendChatMessage") && body_str.contains("NEED_INT") {
                    (200, r#"{"errors":[{"message":"failed integrity check","extensions":{"code":"IntegrityCheckFailed"}}],"data":{"sendChatMessage":null}}"#)
                } else if body_str.contains("sendChatMessage") && body_str.contains("SUBONLY") {
                    (200, r#"{"data":{"sendChatMessage":{"message":null,"dropReason":"SUBS_ONLY_MODE"}}}"#)
                } else if body_str.contains("sendChatMessage") && body_str.contains("EXPIRED") {
                    (401, r#"{"status":401,"message":"invalid"}"#)
                } else if body_str.contains("sendChatMessage") {
                    (200, r#"{"data":{"sendChatMessage":{"message":{"id":"msg1"},"dropReason":null}}}"#)
                } else {
                    (200, r#"{"data":{}}"#)
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
            }
        });

        let client = TwitchClient::with_test_origin(&origin);
        client.set_web_auth(Some(WebAuth::new("webtoken".into(), "42".into(), None)));

        let me = client.web_me().unwrap();
        assert_eq!(me.login, "me");
        assert_eq!(me.display_name, "Me");

        let followed = client.web_followed_live().unwrap();
        assert_eq!(followed.len(), 1);
        assert_eq!(followed[0].login, "alice");
        assert_eq!(followed[0].viewers, 123);
        assert!(followed[0].partner);

        assert_eq!(
            client.web_is_following("7").unwrap().as_deref(),
            Some("2025-05-01T12:00:00Z")
        );

        let emotes = client.web_user_emotes(Some("7")).unwrap();
        assert_eq!(emotes.len(), 1);
        assert_eq!(emotes[0].name, "Kappa");

        assert!(client.web_send_chat("7", "hello", None).is_ok());
        assert_eq!(client.web_send_chat("7", "  ", None), Err(WebChatError::Empty));
        assert_eq!(
            client.web_send_chat("7", &"a".repeat(501), None),
            Err(WebChatError::TooLong)
        );
        assert_eq!(
            client.web_send_chat("7", "NEED_INT", None),
            Err(WebChatError::Web(WebError::IntegrityRequired))
        );
        assert!(matches!(
            client.web_send_chat("7", "SUBONLY", None),
            Err(WebChatError::Dropped { .. })
        ));
        assert_eq!(
            client.web_send_chat("7", "EXPIRED", None),
            Err(WebChatError::Web(WebError::AuthRejected))
        );
    }
}
