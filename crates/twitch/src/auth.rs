//! Blocking OAuth 2.0 Device Code Grant Flow and token lifecycle for a public Twitch client.
//!
//! No client secret is used. Tokens and device codes are redacted from `Debug`,
//! never placed in URLs, and never included in errors.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::error::TwitchError;
use crate::http;
use crate::route::percent_encode;

pub(crate) const OAUTH_BASE: &str = "https://id.twitch.tv/oauth2";

/// Space-delimited OAuth scopes requested during device login.
pub const OAUTH_SCOPES: &str = "user:read:follows user:write:chat user:read:emotes";

const MAX_AUTH_BYTES: usize = 64 * 1024;
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
const MAX_POLL_INTERVAL_SECS: u64 = 60;
const MAX_EXPIRES_IN_SECS: u64 = 365 * 24 * 60 * 60;
const MAX_SCOPES: usize = 64;

/// Response from starting the OAuth 2.0 Device Code Grant Flow.
///
/// `Debug` redacts `device_code`.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    /// Always verified to use `https://` on a `twitch.tv` host.
    pub verification_uri: String,
    pub expires_in: Duration,
    pub interval: Duration,
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCode")
            .field("device_code", &"<redacted>")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

/// User OAuth tokens for a public Twitch client.
///
/// `Debug` redacts both `access` and `refresh`.
#[derive(Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
    pub expires_at_unix: i64,
    pub scopes: Vec<String>,
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tokens")
            .field("access", &"<redacted>")
            .field("refresh", &"<redacted>")
            .field("expires_at_unix", &self.expires_at_unix)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Outcome of a single poll against Twitch's token endpoint during device login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollResult {
    /// User has not completed authorization yet; keep polling after `interval`.
    Pending,
    /// Polling too quickly; increase the polling interval by at least 5 seconds.
    SlowDown,
    /// User rejected the authorization request.
    Denied,
    /// Device code expired or was invalidated; restart the flow.
    Expired,
    /// Authorization succeeded and tokens were issued.
    Done(Tokens),
}

/// Errors returned by [`refresh`] and [`validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Access or refresh token is invalid, expired, or revoked: the user must log in again.
    Invalid,
    /// Network, DNS, TLS, timeout, or transient server error: keep existing tokens.
    Network(String),
    /// Unexpected response format or client configuration error: keep existing tokens.
    Protocol(String),
}

impl AuthError {
    /// Short Swedish message suitable for displaying in the UI.
    pub fn user_message_sv(&self) -> String {
        match self {
            AuthError::Invalid => "Inloggningen har gått ut. Logga in på Twitch igen.".to_string(),
            AuthError::Network(_) => "Nätverksfel vid kontakt med Twitch.".to_string(),
            AuthError::Protocol(_) => "Oväntat svar vid inloggning mot Twitch.".to_string(),
        }
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::Invalid => write!(f, "invalid or revoked token"),
            AuthError::Network(msg) => write!(f, "network error: {msg}"),
            AuthError::Protocol(msg) => write!(f, "protocol error: {msg}"),
        }
    }
}

impl std::error::Error for AuthError {}

/// Metadata returned by [`validate`] for an active user access token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validated {
    /// The application the token was issued to.
    pub client_id: String,
    pub user_id: String,
    pub login: String,
    pub scopes: Vec<String>,
    pub expires_in: Duration,
}

/// Starts the OAuth 2.0 Device Code Grant Flow for a public Twitch client.
pub fn request_device_code(client_id: &str) -> Result<DeviceCode, TwitchError> {
    request_device_code_inner(OAUTH_BASE, client_id)
}

/// Polls Twitch once to check whether the user has authorized `device_code`.
pub fn poll_token(client_id: &str, device_code: &str) -> Result<PollResult, TwitchError> {
    poll_token_inner(OAUTH_BASE, client_id, device_code)
}

/// Exchanges a refresh token for fresh access and refresh tokens (public client, no secret).
///
/// Returns [`AuthError::Invalid`] if the refresh token was rejected/revoked (user must log in
/// again), or [`AuthError::Network`]/[`AuthError::Protocol`] if the caller should keep the old
/// tokens and retry later.
pub fn refresh(client_id: &str, refresh_token: &str) -> Result<Tokens, AuthError> {
    refresh_inner(OAUTH_BASE, client_id, refresh_token)
}

/// Validates an active access token via `GET /oauth2/validate`.
pub fn validate(access: &str) -> Result<Validated, AuthError> {
    validate_inner(OAUTH_BASE, access)
}

/// Revokes an access token via `POST /oauth2/revoke`.
pub fn revoke(client_id: &str, access: &str) -> Result<(), TwitchError> {
    revoke_inner(OAUTH_BASE, client_id, access)
}

pub(crate) fn refresh_at(
    base: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Tokens, AuthError> {
    refresh_inner(base, client_id, refresh_token)
}

#[cfg(test)]
pub(crate) fn request_device_code_with_base(
    base: &str,
    client_id: &str,
) -> Result<DeviceCode, TwitchError> {
    request_device_code_inner(base, client_id)
}

#[cfg(test)]
pub(crate) fn poll_token_with_base(
    base: &str,
    client_id: &str,
    device_code: &str,
) -> Result<PollResult, TwitchError> {
    poll_token_inner(base, client_id, device_code)
}

#[cfg(test)]
pub(crate) fn refresh_with_base(
    base: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Tokens, AuthError> {
    refresh_inner(base, client_id, refresh_token)
}

#[cfg(test)]
pub(crate) fn validate_with_base(base: &str, access: &str) -> Result<Validated, AuthError> {
    validate_inner(base, access)
}

#[cfg(test)]
pub(crate) fn revoke_with_base(
    base: &str,
    client_id: &str,
    access: &str,
) -> Result<(), TwitchError> {
    revoke_inner(base, client_id, access)
}

fn request_device_code_inner(base: &str, client_id: &str) -> Result<DeviceCode, TwitchError> {
    let client_id = validate_client_id(client_id)?;
    let url = format!("{base}/device");
    let body = form_encode(&[("client_id", client_id), ("scopes", OAUTH_SCOPES)]);
    let (status, bytes) = post_form(&url, &body)?;

    if status == 200 {
        let resp: DeviceCodeResponse = serde_json::from_slice(&bytes)
            .map_err(|e| TwitchError::Protocol(format!("parse device code json: {e}")))?;
        return parse_device_code(resp);
    }

    if status == 429 || (500..=599).contains(&status) {
        return Err(TwitchError::Network(format!("OAuth HTTP {status}")));
    }
    let msg = extract_oauth_error_message(&bytes);
    Err(TwitchError::Protocol(format_http_error(status, msg.as_deref())))
}

fn poll_token_inner(
    base: &str,
    client_id: &str,
    device_code: &str,
) -> Result<PollResult, TwitchError> {
    let client_id = validate_client_id(client_id)?;
    let device_code = device_code.trim();
    if !is_valid_secret(device_code) {
        return Err(TwitchError::Protocol("invalid device code".to_string()));
    }

    let url = format!("{base}/token");
    let body = form_encode(&[
        ("client_id", client_id),
        ("scopes", OAUTH_SCOPES),
        ("device_code", device_code),
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:device_code",
        ),
    ]);
    let (status, bytes) = post_form(&url, &body)?;

    if status == 200 {
        let resp: TokenResponse = serde_json::from_slice(&bytes)
            .map_err(|e| TwitchError::Protocol(format!("parse token json: {e}")))?;
        let tokens = parse_tokens(resp, None)?;
        return Ok(PollResult::Done(tokens));
    }

    if status == 429 {
        return Ok(PollResult::SlowDown);
    }
    if (500..=599).contains(&status) {
        return Err(TwitchError::Network(format!("OAuth HTTP {status}")));
    }

    let msg = extract_oauth_error_message(&bytes);
    if status == 400
        && let Some(ref m) = msg
        && let Some(state) = classify_poll_error(m)
    {
        return Ok(state);
    }

    Err(TwitchError::Protocol(format_http_error(
        status,
        msg.as_deref(),
    )))
}

fn refresh_inner(base: &str, client_id: &str, refresh_token: &str) -> Result<Tokens, AuthError> {
    let client_id = validate_client_id(client_id).map_err(twitch_to_auth_error)?;
    let refresh_token = refresh_token.trim();
    if !is_valid_secret(refresh_token) {
        return Err(AuthError::Invalid);
    }

    let url = format!("{base}/token");
    let body = form_encode(&[
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ]);
    let (status, bytes) = post_form(&url, &body).map_err(twitch_to_auth_error)?;

    if status == 200 {
        let resp: TokenResponse = serde_json::from_slice(&bytes)
            .map_err(|e| AuthError::Protocol(format!("parse refresh json: {e}")))?;
        return parse_tokens(resp, Some(refresh_token)).map_err(twitch_to_auth_error);
    }

    if status == 401 {
        return Err(AuthError::Invalid);
    }
    if status == 429 || (500..=599).contains(&status) {
        return Err(AuthError::Network(format!("OAuth HTTP {status}")));
    }

    let msg = extract_oauth_error_message(&bytes);
    if status == 400
        && msg
            .as_deref()
            .is_some_and(is_invalid_refresh_message)
    {
        return Err(AuthError::Invalid);
    }

    Err(AuthError::Protocol(format_http_error(
        status,
        msg.as_deref(),
    )))
}

pub(crate) fn validate_inner(base: &str, access: &str) -> Result<Validated, AuthError> {
    let access = access.trim();
    if !is_valid_secret(access) {
        return Err(AuthError::Invalid);
    }

    let url = format!("{base}/validate");
    let auth_header = format!("OAuth {access}");
    let resp = http::agent_for(&url)
        .get(&url)
        .header("Authorization", &auth_header)
        .call()
        .map_err(|e| twitch_to_auth_error(http::map_ureq_error(e)))?;

    let status = resp.status().as_u16();
    let bytes = http::read_limited_body(resp.into_body(), MAX_AUTH_BYTES)
        .map_err(twitch_to_auth_error)?;

    if status == 200 {
        let parsed: ValidateResponse = serde_json::from_slice(&bytes)
            .map_err(|e| AuthError::Protocol(format!("parse validate json: {e}")))?;
        if parsed.user_id.trim().is_empty() || parsed.login.trim().is_empty() {
            return Err(AuthError::Protocol(
                "incomplete validate response".to_string(),
            ));
        }
        let expires_in = parsed.expires_in.min(MAX_EXPIRES_IN_SECS);
        return Ok(Validated {
            client_id: parsed.client_id,
            user_id: parsed.user_id,
            login: parsed.login,
            scopes: parsed.scopes.into_iter().take(MAX_SCOPES).collect(),
            expires_in: Duration::from_secs(expires_in),
        });
    }

    if status == 401 {
        return Err(AuthError::Invalid);
    }
    if status == 429 || (500..=599).contains(&status) {
        return Err(AuthError::Network(format!("OAuth HTTP {status}")));
    }

    let msg = extract_oauth_error_message(&bytes);
    Err(AuthError::Protocol(format_http_error(
        status,
        msg.as_deref(),
    )))
}

pub(crate) fn revoke_inner(base: &str, client_id: &str, access: &str) -> Result<(), TwitchError> {
    let client_id = validate_client_id(client_id)?;
    let access = access.trim();
    if !is_valid_secret(access) {
        return Err(TwitchError::Protocol("invalid token".to_string()));
    }

    let url = format!("{base}/revoke");
    let body = form_encode(&[("client_id", client_id), ("token", access)]);
    let (status, bytes) = post_form(&url, &body)?;

    if (200..300).contains(&status) {
        return Ok(());
    }
    if status == 429 || (500..=599).contains(&status) {
        return Err(TwitchError::Network(format!("OAuth HTTP {status}")));
    }

    let msg = extract_oauth_error_message(&bytes);
    Err(TwitchError::Protocol(format_http_error(
        status,
        msg.as_deref(),
    )))
}

fn post_form(url: &str, body: &str) -> Result<(u16, Vec<u8>), TwitchError> {
    let resp = http::agent_for(url)
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body.as_bytes())
        .map_err(http::map_ureq_error)?;
    let status = resp.status().as_u16();
    let bytes = http::read_limited_body(resp.into_body(), MAX_AUTH_BYTES)?;
    Ok((status, bytes))
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
    }
    out
}

pub(crate) fn validate_client_id(client_id: &str) -> Result<&str, TwitchError> {
    let trimmed = client_id.trim();
    if (1..=128).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        Ok(trimmed)
    } else {
        Err(TwitchError::Protocol("invalid client id".to_string()))
    }
}

pub(crate) fn is_valid_secret(s: &str) -> bool {
    !s.is_empty() && s.len() <= 4096 && s.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_device_code(resp: DeviceCodeResponse) -> Result<DeviceCode, TwitchError> {
    if !is_valid_secret(&resp.device_code) || resp.user_code.trim().is_empty() {
        return Err(TwitchError::Protocol(
            "missing device_code or user_code".to_string(),
        ));
    }
    let verification_uri = resp.verification_uri.trim().to_string();
    if !is_valid_verification_uri(&verification_uri) {
        return Err(TwitchError::Protocol(
            "refused verification_uri".to_string(),
        ));
    }
    if resp.expires_in == 0 {
        return Err(TwitchError::Protocol("invalid expires_in".to_string()));
    }
    let expires_in = resp.expires_in.min(MAX_EXPIRES_IN_SECS);
    let interval = match resp.interval {
        0 => DEFAULT_POLL_INTERVAL_SECS,
        n => n.clamp(1, MAX_POLL_INTERVAL_SECS),
    };
    Ok(DeviceCode {
        device_code: resp.device_code,
        user_code: resp
            .user_code
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect(),
        verification_uri,
        expires_in: Duration::from_secs(expires_in),
        interval: Duration::from_secs(interval),
    })
}

fn parse_tokens(resp: TokenResponse, fallback_refresh: Option<&str>) -> Result<Tokens, TwitchError> {
    if !is_valid_secret(&resp.access_token) {
        return Err(TwitchError::Protocol("missing access_token".to_string()));
    }
    let refresh = match resp.refresh_token.filter(|r| is_valid_secret(r)) {
        Some(r) => r,
        None => match fallback_refresh {
            Some(old) if is_valid_secret(old) => old.to_string(),
            _ => return Err(TwitchError::Protocol("missing refresh_token".to_string())),
        },
    };
    let expires_in = resp.expires_in.unwrap_or(0).min(MAX_EXPIRES_IN_SECS);
    let expires_at_unix = if expires_in > 0 {
        now_unix().saturating_add(expires_in as i64)
    } else {
        0
    };
    Ok(Tokens {
        access: resp.access_token,
        refresh,
        expires_at_unix,
        scopes: resp.scope.into_iter().take(MAX_SCOPES).collect(),
    })
}

/// Validates that `verification_uri` is `https://` on `twitch.tv` or a subdomain.
pub(crate) fn is_valid_verification_uri(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return false;
    }
    let Some(authority) = http::https_host(url) else {
        return false;
    };
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || host.contains("..")
        || host.starts_with('.')
        || host.starts_with('-')
    {
        return false;
    }
    host == "twitch.tv" || host.ends_with(".twitch.tv")
}

fn classify_poll_error(raw: &str) -> Option<PollResult> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "authorization_pending" => Some(PollResult::Pending),
        "slow_down" => Some(PollResult::SlowDown),
        "access_denied" => Some(PollResult::Denied),
        "expired_token" | "invalid device code" => Some(PollResult::Expired),
        _ if lower.contains("authorization_pending") => Some(PollResult::Pending),
        _ if lower.contains("slow_down") => Some(PollResult::SlowDown),
        _ if lower.contains("access_denied") || lower.contains("denied") => {
            Some(PollResult::Denied)
        }
        _ if lower.contains("expired") || lower.contains("invalid device code") => {
            Some(PollResult::Expired)
        }
        _ => None,
    }
}

fn is_invalid_refresh_message(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.contains("invalid refresh token")
        || lower.contains("invalid_grant")
        || lower.contains("invalid token")
        || lower.contains("missing refresh token")
        || lower.contains("revoked")
        || lower.contains("expired")
}

fn extract_oauth_error_message(bytes: &[u8]) -> Option<String> {
    let err: OAuthErrorBody = serde_json::from_slice(bytes).ok()?;
    let raw = err
        .message
        .filter(|s| !s.trim().is_empty())
        .or_else(|| err.error.filter(|s| !s.trim().is_empty()))?;
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

fn format_http_error(status: u16, msg: Option<&str>) -> String {
    match msg {
        Some(m) => format!("OAuth HTTP {status}: {m}"),
        None => format!("OAuth HTTP {status}"),
    }
}

fn twitch_to_auth_error(err: TwitchError) -> AuthError {
    match err {
        TwitchError::Network(msg) => AuthError::Network(msg),
        TwitchError::Protocol(msg) | TwitchError::Restricted(msg) => AuthError::Protocol(msg),
        TwitchError::NotFound | TwitchError::Offline => AuthError::Protocol(err.to_string()),
    }
}

// --- JSON DTOs ---

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default)]
    interval: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_scopes")]
    scope: Vec<String>,
}

#[derive(Deserialize)]
struct ValidateResponse {
    #[serde(default)]
    client_id: String,
    user_id: String,
    login: String,
    #[serde(default, deserialize_with = "deserialize_scopes")]
    scopes: Vec<String>,
    #[serde(default)]
    expires_in: u64,
}

#[derive(Deserialize)]
struct OAuthErrorBody {
    message: Option<String>,
    error: Option<String>,
}

fn deserialize_scopes<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ScopesRepr {
        List(Vec<String>),
        Single(String),
        Null,
    }
    match Option::<ScopesRepr>::deserialize(deserializer)? {
        Some(ScopesRepr::List(v)) => Ok(v),
        Some(ScopesRepr::Single(s)) => Ok(s.split_whitespace().map(str::to_string).collect()),
        Some(ScopesRepr::Null) | None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_tokens_and_device_codes() {
        let access = "super_secret_access_token_12345";
        let refresh = "super_secret_refresh_token_67890";
        let dev = "super_secret_device_code_abcde";

        let tokens = Tokens {
            access: access.into(),
            refresh: refresh.into(),
            expires_at_unix: 1_700_000_000,
            scopes: vec!["user:read:follows".into()],
        };
        let tokens_dbg = format!("{tokens:?}");
        assert!(!tokens_dbg.contains(access), "{tokens_dbg}");
        assert!(!tokens_dbg.contains(refresh), "{tokens_dbg}");
        assert!(tokens_dbg.contains("<redacted>"));

        let poll_dbg = format!("{:?}", PollResult::Done(tokens));
        assert!(!poll_dbg.contains(access), "{poll_dbg}");
        assert!(!poll_dbg.contains(refresh), "{poll_dbg}");

        let dc = DeviceCode {
            device_code: dev.into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://www.twitch.tv/activate".into(),
            expires_in: Duration::from_secs(1800),
            interval: Duration::from_secs(5),
        };
        let dc_dbg = format!("{dc:?}");
        assert!(!dc_dbg.contains(dev), "{dc_dbg}");
        assert!(dc_dbg.contains("ABCD-EFGH"));
        assert!(dc_dbg.contains("<redacted>"));
    }

    #[test]
    fn verification_uri_only_allows_https_twitch_hosts() {
        for good in [
            "https://www.twitch.tv/activate",
            "https://twitch.tv/activate?device-user-code=ABCD",
            "https://id.twitch.tv/activate",
            "https://WWW.TWITCH.TV/activate",
        ] {
            assert!(is_valid_verification_uri(good), "expected ok: {good}");
        }
        for bad in [
            "http://www.twitch.tv/activate",
            "https://evil-twitch.tv/activate",
            "https://twitch.tv.evil.com/activate",
            "https://user@www.twitch.tv/activate",
            "https://www.twitch.tv:444/activate",
            "https://www.twitch.tv\\@evil.com",
            "https://.twitch.tv/activate",
            "https://www.twitch.tv/activate\nEvil",
            "javascript:alert(1)",
            "",
        ] {
            assert!(!is_valid_verification_uri(bad), "expected reject: {bad}");
        }
    }

    #[test]
    fn classifies_poll_errors() {
        assert_eq!(
            classify_poll_error("authorization_pending"),
            Some(PollResult::Pending)
        );
        assert_eq!(classify_poll_error("slow_down"), Some(PollResult::SlowDown));
        assert_eq!(
            classify_poll_error("access_denied"),
            Some(PollResult::Denied)
        );
        assert_eq!(
            classify_poll_error("expired_token"),
            Some(PollResult::Expired)
        );
        assert_eq!(
            classify_poll_error("invalid device code"),
            Some(PollResult::Expired)
        );
        assert_eq!(classify_poll_error("invalid client"), None);
    }

    #[test]
    fn parses_token_response_with_array_or_string_scope() {
        let array_json = r#"{"access_token":"a1","refresh_token":"r1","expires_in":3600,"scope":["user:read:follows","user:write:chat"]}"#;
        let resp: TokenResponse = serde_json::from_str(array_json).unwrap();
        let tokens = parse_tokens(resp, None).unwrap();
        assert_eq!(tokens.access, "a1");
        assert_eq!(tokens.refresh, "r1");
        assert_eq!(tokens.scopes, vec!["user:read:follows", "user:write:chat"]);
        assert!(tokens.expires_at_unix > 0);

        let str_json = r#"{"access_token":"a2","refresh_token":"r2","expires_in":60,"scope":"user:read:follows user:read:emotes"}"#;
        let resp: TokenResponse = serde_json::from_str(str_json).unwrap();
        let tokens = parse_tokens(resp, None).unwrap();
        assert_eq!(tokens.scopes, vec!["user:read:follows", "user:read:emotes"]);
    }
}
