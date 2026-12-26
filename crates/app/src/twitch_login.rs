//! Logging in through Twitch's own page in a web tab: the authorize address, the one-time `state`,
//! and catching the redirect to `http://localhost` before anything is requested from it.
//!
//! The redirect address carries the token. It is taken on the UI thread inside
//! `NavigationStarting`, judged here, and goes nowhere else: not to history, the session file, the
//! address field, a log or a message.

use std::cell::RefCell;
use std::fmt;
use std::time::{Duration, Instant};

use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

/// The user's registered public application. Not a secret; settings can replace it.
pub const DEFAULT_CLIENT_ID: &str = "1ra65ubuwwh5ihq8ziufti12bgovnk";
const REDIRECT_PREFIX: &str = "http://localhost";
/// How long a `state` is accepted after "Logga in" was pressed.
pub const STATE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_REDIRECT_PARAMS: usize = 8 * 1024;
const MAX_TOKEN_LEN: usize = 512;

/// Overwrites `bytes` with zeros in a way the compiler may not remove.
pub fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, exclusive reference.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

pub fn wipe_string(text: &mut String) {
    // SAFETY: zeros are valid UTF-8.
    wipe(unsafe { text.as_bytes_mut() });
    text.clear();
}

/// A token. Its memory is zeroed when dropped and it never prints itself.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe_string(&mut self.0);
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// The client ID as Twitch issues them: lower-case letters and digits, 30 of them today.
pub fn valid_client_id(raw: &str) -> Option<&str> {
    let id = raw.trim();
    ((10..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
    .then_some(id)
}

/// 128 random bits from the system, as 32 hex digits. `None` if the system will not give any.
pub fn random_state() -> Option<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: the buffer is valid for its whole length.
    let status =
        unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    status
        .is_ok()
        .then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `endpoint` is Twitch's `…/oauth2/authorize`.
pub fn authorize_url(endpoint: &str, client_id: &str, scopes: &str, state: &str) -> String {
    format!(
        "{endpoint}?client_id={}&redirect_uri={REDIRECT_PREFIX}&response_type=token&scope={}&state={}",
        encode_query_value(client_id),
        encode_query_value(scopes),
        encode_query_value(state),
    )
}

/// What a caught redirect amounts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redirect {
    Token(Secret),
    /// The user said no on Twitch's page.
    Denied,
    /// Twitch reported another error, or the parameters make no sense.
    Failed,
    /// The `state` is not the one this login was started with.
    WrongState,
    /// Too long since "Logga in" was pressed.
    Expired,
}

/// The parameters of the redirect address, or `None` for any other address.
///
/// Only `http://localhost` itself counts: no port, no user name, no path. Chromium hands over
/// addresses with scheme and host already in lower case, so the comparison is exact.
pub fn redirect_params(url: &str) -> Option<&str> {
    let rest = url.strip_prefix(REDIRECT_PREFIX)?;
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    if let Some(fragment) = rest.strip_prefix('#') {
        return Some(fragment);
    }
    let query = rest.strip_prefix('?')?;
    let (query, fragment) = query.split_once('#').unwrap_or((query, ""));
    let has = |params: &str, name: &str| {
        params
            .split('&')
            .any(|p| p.split_once('=').map_or(p, |(k, _)| k) == name)
    };
    if has(fragment, "access_token") {
        Some(fragment)
    } else if has(query, "error") || has(query, "access_token") {
        Some(query)
    } else {
        None
    }
}

/// Compares without telling through timing where the first difference is.
fn same_secret(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a
        .bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Reads the parameters strictly. The `state` is checked before anything else counts.
pub fn parse_redirect(params: &str, expected_state: &str) -> Redirect {
    if params.len() > MAX_REDIRECT_PARAMS {
        return Redirect::Failed;
    }
    let (mut token, mut state, mut error, mut token_type) = (None, None, None, None);
    for pair in params.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let slot = match key {
            "access_token" => &mut token,
            "state" => &mut state,
            "error" => &mut error,
            "token_type" => &mut token_type,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Redirect::Failed;
        }
    }
    if expected_state.is_empty() || !state.is_some_and(|s| same_secret(s, expected_state)) {
        return Redirect::WrongState;
    }
    if let Some(error) = error {
        return if token.is_none() && error == "access_denied" {
            Redirect::Denied
        } else {
            Redirect::Failed
        };
    }
    if token_type.is_some_and(|t: &str| !t.eq_ignore_ascii_case("bearer")) {
        return Redirect::Failed;
    }
    match token {
        Some(t)
            if !t.is_empty()
                && t.len() <= MAX_TOKEN_LEN
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
        {
            Redirect::Token(Secret::new(t.to_string()))
        }
        _ => Redirect::Failed,
    }
}

/// The login tabs and the one login that is waiting for its redirect.
#[derive(Default)]
pub struct Guard {
    /// Tabs opened for logging in, until they are closed. Nothing they visit is recorded, and a
    /// redirect to `localhost` in one of them is always stopped, also a second or a late one.
    tabs: Vec<i32>,
    pending: Option<Pending>,
    outcome: Option<(i32, Redirect)>,
}

struct Pending {
    tab_id: i32,
    state: String,
    started: Instant,
}

impl Guard {
    pub fn bind(&mut self, tab_id: i32, state: String, started: Instant) {
        if !self.tabs.contains(&tab_id) {
            self.tabs.push(tab_id);
        }
        self.pending = Some(Pending {
            tab_id,
            state,
            started,
        });
    }

    pub fn is_login_tab(&self, tab_id: i32) -> bool {
        self.tabs.contains(&tab_id)
    }

    /// Whether the navigation of `tab_id` to `url` must be cancelled. If it was the awaited
    /// redirect, what it said is kept for [`Self::take_outcome`]; the `state` is then used up.
    pub fn intercept(&mut self, tab_id: i32, url: &str, now: Instant) -> bool {
        if !self.is_login_tab(tab_id) {
            return false;
        }
        let Some(params) = redirect_params(url) else {
            return false;
        };
        if let Some(pending) = self.pending.take_if(|p| p.tab_id == tab_id) {
            let outcome = if now.saturating_duration_since(pending.started) > STATE_LIFETIME {
                Redirect::Expired
            } else {
                parse_redirect(params, &pending.state)
            };
            self.outcome = Some((tab_id, outcome));
        }
        true
    }

    pub fn take_outcome(&mut self) -> Option<(i32, Redirect)> {
        self.outcome.take()
    }

    /// Gives up on the awaited redirect. The tab stays a login tab.
    pub fn cancel(&mut self) {
        self.pending = None;
        self.outcome = None;
    }

    /// The tab is gone. Whether it was a login tab.
    pub fn forget(&mut self, tab_id: i32) -> bool {
        let was = self.is_login_tab(tab_id);
        self.tabs.retain(|&t| t != tab_id);
        if self.pending.as_ref().is_some_and(|p| p.tab_id == tab_id) {
            self.pending = None;
        }
        was
    }
}

thread_local! {
    /// Used on the UI thread only, where WebView2 raises its events.
    static GUARD: RefCell<Guard> = RefCell::default();
}

pub fn with_guard<R>(f: impl FnOnce(&mut Guard) -> R) -> R {
    GUARD.with(|g| f(&mut g.borrow_mut()))
}

/// Whether `tab_id` was opened for logging in: nothing in it goes into history or the session.
pub fn is_login_tab(tab_id: i32) -> bool {
    with_guard(|g| g.is_login_tab(tab_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = "0123456789abcdef0123456789abcdef";

    fn token_url(state: &str) -> String {
        format!(
            "http://localhost/#access_token=abc123def456&scope=user%3Aread%3Afollows&state={state}&token_type=bearer"
        )
    }

    fn judge(url: &str) -> Option<Redirect> {
        redirect_params(url).map(|p| parse_redirect(p, STATE))
    }

    #[test]
    fn authorize_address_has_every_parameter() {
        let url = authorize_url(
            "https://id.twitch.tv/oauth2/authorize",
            DEFAULT_CLIENT_ID,
            "user:read:follows user:write:chat",
            STATE,
        );
        assert_eq!(
            url,
            format!(
                "https://id.twitch.tv/oauth2/authorize?client_id={DEFAULT_CLIENT_ID}&redirect_uri=http://localhost&response_type=token&scope=user%3Aread%3Afollows%20user%3Awrite%3Achat&state={STATE}"
            )
        );
        // A hostile client ID cannot add parameters.
        let url = authorize_url("https://x/a", "a&redirect_uri=https://evil", "s", STATE);
        assert!(url.contains("client_id=a%26redirect_uri%3Dhttps%3A%2F%2Fevil&redirect_uri="));
    }

    #[test]
    fn client_id_format() {
        assert_eq!(valid_client_id(DEFAULT_CLIENT_ID), Some(DEFAULT_CLIENT_ID));
        assert_eq!(valid_client_id("  abcdefghij  "), Some("abcdefghij"));
        for bad in ["", "short", "ABCDEFGHIJKLMNOP", "abcdefghij&x=1", "abcde fghij", &"a".repeat(65)] {
            assert_eq!(valid_client_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn state_is_random_and_128_bits() {
        let a = random_state().unwrap();
        let b = random_state().unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn takes_the_token_from_the_redirect() {
        let expected = Some(Redirect::Token(Secret::new("abc123def456".into())));
        assert_eq!(judge(&token_url(STATE)), expected);
        assert_eq!(judge(&token_url(STATE).replace("localhost/#", "localhost#")), expected);
    }

    #[test]
    fn denial_and_errors() {
        assert_eq!(
            judge(&format!(
                "http://localhost/?error=access_denied&error_description=The+user+denied+you+access&state={STATE}"
            )),
            Some(Redirect::Denied)
        );
        assert_eq!(
            judge(&format!("http://localhost/#error=access_denied&state={STATE}")),
            Some(Redirect::Denied)
        );
        assert_eq!(
            judge(&format!("http://localhost/?error=invalid_scope&state={STATE}")),
            Some(Redirect::Failed)
        );
        assert_eq!(
            judge("http://localhost/?error=access_denied&state=wrong"),
            Some(Redirect::WrongState)
        );
    }

    #[test]
    fn only_localhost_itself_counts() {
        let tail = format!("#access_token=abc&state={STATE}");
        for url in [
            "http://localhost@evil.example/",
            "http://localhost.evil.example/",
            "http://localhost:80@evil.example/",
            "http://evil.example@localhost/",
            "http://localhost:8080/",
            "http://localhost:80/",
            "https://localhost/",
            "http://LOCALHOST/",
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://localhost./",
            "http://localhostx/",
            "http://localhost/callback",
            "http://localhost//",
            "http://localhost\\@evil.example/",
            "https://evil.example/?u=http://localhost/",
            "file://localhost/",
            " http://localhost/",
        ] {
            assert_eq!(redirect_params(&format!("{url}{tail}")), None, "{url}");
        }
        assert_eq!(redirect_params("http://localhost/"), None);
        assert_eq!(redirect_params("http://localhost"), None);
        assert_eq!(redirect_params("http://localhost/?q=1"), None);
    }

    #[test]
    fn hostile_parameters() {
        let j = |p: &str| parse_redirect(p, STATE);
        assert_eq!(j(""), Redirect::WrongState);
        assert_eq!(j("access_token=abc"), Redirect::WrongState);
        assert_eq!(j("access_token=abc&state="), Redirect::WrongState);
        assert_eq!(j(&format!("access_token=abc&state={}", &STATE[..31])), Redirect::WrongState);
        assert_eq!(j(&format!("access_token=abc&state={STATE}0")), Redirect::WrongState);
        assert_eq!(
            j(&format!("access_token=abc&state={STATE}&state={STATE}")),
            Redirect::Failed
        );
        assert_eq!(
            j(&format!("access_token=abc&access_token=def&state={STATE}")),
            Redirect::Failed
        );
        assert_eq!(j(&format!("state={STATE}")), Redirect::Failed);
        assert_eq!(j(&format!("access_token=&state={STATE}")), Redirect::Failed);
        assert_eq!(j(&format!("access_token=a%0d%0aX:y&state={STATE}")), Redirect::Failed);
        assert_eq!(
            j(&format!("access_token={}&state={STATE}", "a".repeat(513))),
            Redirect::Failed
        );
        assert_eq!(
            j(&format!("access_token=abc&token_type=mac&state={STATE}")),
            Redirect::Failed
        );
        assert_eq!(
            j(&format!("access_token=abc&state={STATE}&x={}", "a".repeat(9000))),
            Redirect::Failed
        );
        // Without an expected state nothing is accepted.
        assert_eq!(parse_redirect("access_token=abc&state=", ""), Redirect::WrongState);
    }

    #[test]
    fn only_the_login_tab_is_stopped_and_the_state_works_once() {
        let now = Instant::now();
        let mut guard = Guard::default();
        assert!(!guard.intercept(7, &token_url(STATE), now));
        guard.bind(7, STATE.to_string(), now);
        assert!(!guard.intercept(8, &token_url(STATE), now));
        assert!(!guard.intercept(7, "https://id.twitch.tv/oauth2/authorize", now));
        assert!(!guard.intercept(7, "http://localhost:3000/#x", now));
        assert!(guard.intercept(7, &token_url(STATE), now));
        assert!(matches!(guard.take_outcome(), Some((7, Redirect::Token(_)))));
        // Used up: stopped all the same, but nothing comes out of it.
        assert!(guard.intercept(7, &token_url(STATE), now));
        assert_eq!(guard.take_outcome(), None);
        assert!(guard.forget(7));
        assert!(!guard.forget(7));
        assert!(!guard.intercept(7, &token_url(STATE), now));
    }

    #[test]
    fn a_wrong_state_uses_the_login_up() {
        let now = Instant::now();
        let mut guard = Guard::default();
        guard.bind(1, STATE.to_string(), now);
        assert!(guard.intercept(1, &token_url("f".repeat(32).as_str()), now));
        assert_eq!(guard.take_outcome(), Some((1, Redirect::WrongState)));
        assert!(guard.intercept(1, &token_url(STATE), now));
        assert_eq!(guard.take_outcome(), None);
    }

    #[test]
    fn state_expires_after_ten_minutes() {
        let now = Instant::now();
        let mut guard = Guard::default();
        guard.bind(1, STATE.to_string(), now);
        assert!(guard.intercept(1, &token_url(STATE), now + STATE_LIFETIME));
        assert!(matches!(guard.take_outcome(), Some((1, Redirect::Token(_)))));
        guard.bind(1, STATE.to_string(), now);
        assert!(guard.intercept(1, &token_url(STATE), now + STATE_LIFETIME + Duration::from_secs(1)));
        assert_eq!(guard.take_outcome(), Some((1, Redirect::Expired)));
    }

    #[test]
    fn cancelled_login_takes_nothing() {
        let now = Instant::now();
        let mut guard = Guard::default();
        guard.bind(1, STATE.to_string(), now);
        guard.cancel();
        assert!(guard.intercept(1, &token_url(STATE), now));
        assert_eq!(guard.take_outcome(), None);
    }

    #[test]
    fn secrets_do_not_print() {
        let secret = Secret::new("topsecret".into());
        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert!(!format!("{:?}", Redirect::Token(secret)).contains("topsecret"));
        let mut s = String::from("abc");
        wipe_string(&mut s);
        assert!(s.is_empty());
    }
}
