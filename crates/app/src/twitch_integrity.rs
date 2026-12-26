//! The `Client-Integrity` token, which twitch.tv makes by script: it is read from the requests
//! of a real page of the user's own web profile, loaded in a hidden view.
//!
//! The token is a secret. It is never logged, dumped or shown by `Debug`.

use std::cell::Cell;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use sb_twitch::Integrity;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL, COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
    ICoreWebView2, ICoreWebView2_22,
};
use webview2_com::WebResourceRequestedEventHandler;
use windows_core::{HSTRING, Interface, PWSTR};

use crate::twitch_login::Secret;

/// A page that has shown no token by now will not.
pub const PAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Twitch refusing the token forgets it earlier.
const LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
/// The hidden page costs some 400 MB, so a failure is not soon tried again unasked.
const AUTO_BACKOFF: Duration = Duration::from_secs(15 * 60);
const CLICK_BACKOFF: Duration = Duration::from_secs(30);
const GQL_FILTER: &str = "https://gql.twitch.tv/gql*";
const MAX_TOKEN: usize = 8 * 1024;
const MAX_ID: usize = 128;

/// What one request of the site's page carried, and when that stops being used.
#[derive(Clone)]
pub struct CachedIntegrity {
    token: Secret,
    device_id: String,
    session_id: String,
    client_version: String,
    expires: Instant,
}

impl fmt::Debug for CachedIntegrity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl CachedIntegrity {
    pub fn is_current(&self) -> bool {
        Instant::now() < self.expires
    }

    /// For a client of the core; `None` once expired.
    pub fn to_core(&self) -> Option<Integrity> {
        let left = self.expires.saturating_duration_since(Instant::now());
        (!left.is_zero()).then(|| {
            Integrity::new(
                self.token.expose().to_string(),
                self.device_id.clone(),
                self.session_id.clone(),
                self.client_version.clone(),
                left,
            )
        })
    }
}

/// Takes the four headers from a request; `header` looks one up by name, ignoring case.
/// `None` unless all of them are there and can be sent again.
pub fn harvest(header: impl Fn(&str) -> Option<String>) -> Option<CachedIntegrity> {
    let get = |name: &str, max: usize| {
        header(name).filter(|v| {
            !v.is_empty() && v.len() <= max && v.bytes().all(|b| b.is_ascii_graphic())
        })
    };
    Some(CachedIntegrity {
        token: Secret::new(get("Client-Integrity", MAX_TOKEN)?),
        device_id: get("X-Device-Id", MAX_ID)?,
        session_id: get("Client-Session-Id", MAX_ID)?,
        client_version: get("Client-Version", MAX_ID)?,
        expires: Instant::now() + LIFETIME,
    })
}

/// The smallest page of the site that makes a token: a channel's embedded chat.
pub fn page_url(login: &str) -> Option<String> {
    let valid = (1..=25).contains(&login.len())
        && login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then(|| format!("https://www.twitch.tv/embed/{login}/chat?parent=www.twitch.tv"))
}

/// When a new attempt may be made.
#[derive(Debug, Default)]
pub struct Gate {
    failed_at: Option<Instant>,
}

impl Gate {
    /// `clicked`: the user asked for what needs the token.
    pub fn may_start(&self, now: Instant, clicked: bool) -> bool {
        let wait = if clicked { CLICK_BACKOFF } else { AUTO_BACKOFF };
        self.failed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= wait)
    }

    pub fn failed(&mut self, now: Instant) {
        self.failed_at = Some(now);
    }

    pub fn succeeded(&mut self) {
        self.failed_at = None;
    }
}

/// Calls `found` once, with the first GQL request of `webview` that carries all four headers.
/// It runs inside the WebView2 callback, so it must only queue what is to be done.
pub fn listen(
    webview: &ICoreWebView2,
    found: impl Fn(CachedIntegrity) + 'static,
) -> Result<(), ()> {
    let filter = HSTRING::from(GQL_FILTER);
    // With source kinds, requests made by workers are seen too.
    let with_kinds = webview.cast::<ICoreWebView2_22>().is_ok_and(|w| unsafe {
        w.AddWebResourceRequestedFilterWithRequestSourceKinds(
            &filter,
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        )
        .is_ok()
    });
    if !with_kinds {
        unsafe {
            webview.AddWebResourceRequestedFilter(&filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)
        }
        .map_err(|_| ())?;
    }

    let done = Cell::new(false);
    let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if done.get() {
                return;
            }
            let Some(headers) = args
                .and_then(|a| unsafe { a.Request() }.ok())
                .and_then(|r| unsafe { r.Headers() }.ok())
            else {
                return;
            };
            let harvested = harvest(|name| {
                let mut value = PWSTR::null();
                unsafe { headers.GetHeader(&HSTRING::from(name), &mut value) }
                    .ok()
                    .map(|()| webview2_com::take_pwstr(value))
            });
            if let Some(harvested) = harvested {
                done.set(true);
                found(harvested);
            }
        }));
        Ok(())
    }));
    let mut token = 0i64;
    unsafe { webview.add_WebResourceRequested(&handler, &mut token) }.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [(&str, &str); 4] = [
        ("client-integrity", "secretintegrity"),
        ("X-Device-ID", "device"),
        ("Client-Session-Id", "session"),
        ("client-version", "version"),
    ];

    fn from(headers: &[(&str, &str)]) -> Option<CachedIntegrity> {
        harvest(|name| {
            headers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn all_four_headers_are_needed() {
        let found = from(&ALL).expect("all there");
        assert!(found.is_current() && found.to_core().is_some());
        assert_eq!(format!("{found:?}"), "<redacted>");
        for (missing, (name, _)) in ALL.iter().enumerate() {
            let mut some = ALL.to_vec();
            some.remove(missing);
            assert!(from(&some).is_none(), "{name}");
        }
        for bad in ["", "a b", "a\r\nX: y"] {
            let mut headers = ALL;
            headers[0].1 = bad;
            assert!(from(&headers).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn only_a_valid_login_gets_into_the_address() {
        assert_eq!(
            page_url("some_one1").as_deref(),
            Some("https://www.twitch.tv/embed/some_one1/chat?parent=www.twitch.tv")
        );
        for bad in ["", "a/b", "a?b=1", "a#", "..", "a b", "å", &"a".repeat(26)] {
            assert!(page_url(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_failure_is_not_soon_retried() {
        let mut gate = Gate::default();
        let start = Instant::now();
        assert!(gate.may_start(start, false));
        gate.failed(start);
        let after = |secs| start + Duration::from_secs(secs);
        assert!(!gate.may_start(after(29), true));
        assert!(gate.may_start(after(30), true));
        assert!(!gate.may_start(after(30), false));
        assert!(!gate.may_start(after(899), false));
        assert!(gate.may_start(after(900), false));
        gate.succeeded();
        assert!(gate.may_start(start, false));
    }
}
