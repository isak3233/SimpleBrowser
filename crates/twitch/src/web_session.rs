//! What the user's own twitch.tv session allows: playback as that user, channel points,
//! following and watch reports.
//!
//! The web token gives full access to the account. It is sent only in the `Authorization`
//! header to the client's GQL address, without following redirects, and is never part of a
//! URL, a body, an error or `Debug` output.

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::client::{GqlResponse, TwitchClient, gql_failure, normalize_login};
use crate::error::TwitchError;
use crate::http;
use crate::route::percent_encode;

const MAX_HEADER_TOKEN: usize = 512;
/// Integrity tokens are far longer than login tokens.
const MAX_INTEGRITY_TOKEN: usize = 8 * 1024;
const MAX_HEADER_ID: usize = 128;
const MAX_ID_DIGITS: usize = 20;
const MAX_CLAIM_ID: usize = 64;
const MAX_NAME_CHARS: usize = 64;
const MAX_INTEGRITY_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const ICON_PREFIX: &str = "https://static-cdn.jtvnw.net/";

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

/// The stream that is being watched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchReport {
    pub channel_login: String,
    pub channel_id: String,
    pub broadcast_id: String,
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

        let sent = self.send_gql(query, variables, &headers);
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
}
