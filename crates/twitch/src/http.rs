//! The one HTTP agent of the crate (schannel TLS with ALPN, timeouts) and bounded reads.

use std::io::Read;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use ureq::Agent;
use ureq::http::header::LOCATION;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, TcpConnector};

use crate::error::TwitchError;
use crate::tls::AlpnTlsConnector;

/// Deliberately says nothing about this program or its user.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// Covers the whole call, including reading the body.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Per connection. ureq's default is 128 KiB each way, held twice (TCP and TLS)
/// for as long as the connection is pooled.
const INPUT_BUFFER: usize = 32 * 1024;
const OUTPUT_BUFFER: usize = 16 * 1024;
const MAX_API_REDIRECTS: usize = 3;
/// Where the emote APIs may redirect: within the same one of these.
const API_DOMAINS: &[&str] = &["7tv.io", "betterttv.net", "frankerfacez.com"];

/// Holds the agent, and with it the connection pool, between uses.
struct Pool(Mutex<Option<Agent>>);

impl Pool {
    fn lock(&self) -> MutexGuard<'_, Option<Agent>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn agent(&self) -> Agent {
        self.lock().get_or_insert_with(new_agent).clone()
    }

    fn release(&self) {
        // Dropped after the lock: it closes sockets.
        let agent = self.lock().take();
        drop(agent);
    }
}

static POOL: Pool = Pool(Mutex::new(None));

/// Shared by the API client and the image loader so connections are reused.
pub(crate) fn agent() -> Agent {
    POOL.agent()
}

/// Returns the HTTP agent to use for `url`.
///
/// The HTTPS-only shared [`agent`], except for `http://127.0.0.1:...`, which only tests use (see
/// [`crate::Endpoints::loopback`]): mock servers have no TLS certificates.
pub(crate) fn agent_for(url: &str) -> Agent {
    if url.starts_with("http://127.0.0.1:") {
        let config = Agent::config_builder()
            .https_only(false)
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(USER_AGENT)
            .proxy(None)
            .build();
        Agent::new_with_config(config)
    } else {
        agent()
    }
}

/// Closes pooled HTTP connections and frees their buffers. Worth calling when
/// Twitch is no longer in use; the next request sets everything up again.
/// Requests in progress are not disturbed.
pub fn release_idle() {
    POOL.release();
}

fn new_agent() -> Agent {
    let config = Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(TOTAL_TIMEOUT))
        .http_status_as_error(false)
        // Callers that accept redirects check every hop themselves.
        .max_redirects(0)
        .user_agent(USER_AGENT)
        .input_buffer_size(INPUT_BUFFER)
        .output_buffer_size(OUTPUT_BUFFER)
        .max_idle_connections(4)
        .max_idle_connections_per_host(3)
        .max_idle_age(Duration::from_secs(30))
        // The connector below does not speak to proxies.
        .proxy(None)
        .build();
    let connector = TcpConnector::default().chain(AlpnTlsConnector::default());
    Agent::with_parts(config, connector, DefaultResolver::default())
}

/// GET with a cap on the (decompressed) body. Returns the status as well.
/// Redirects are not followed.
pub(crate) fn get(url: &str, max_bytes: usize) -> Result<(u16, Vec<u8>), TwitchError> {
    let resp = agent_for(url).get(url).call().map_err(map_ureq_error)?;
    let status = resp.status().as_u16();
    let bytes = read_limited_body(resp.into_body(), max_bytes)?;
    Ok((status, bytes))
}

/// Like [`get`], but follows redirects that stay within the API's own domain.
pub(crate) fn get_api(url: &str, max_bytes: usize) -> Result<(u16, Vec<u8>), TwitchError> {
    let mut url = url.to_string();
    for _ in 0..=MAX_API_REDIRECTS {
        let resp = agent().get(&url).call().map_err(map_ureq_error)?;
        let status = resp.status().as_u16();
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            let bytes = read_limited_body(resp.into_body(), max_bytes)?;
            return Ok((status, bytes));
        }
        url = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|location| api_redirect(&url, location))
            .ok_or_else(|| TwitchError::Protocol("refused redirect".to_string()))?;
    }
    Err(TwitchError::Protocol("too many redirects".to_string()))
}

/// Resolves a `Location` header against the URL that sent it.
pub(crate) fn redirect_target(from: &str, location: &str) -> Option<String> {
    if location.starts_with("https://") {
        Some(location.to_string())
    } else if let Some(rest) = location.strip_prefix("//") {
        Some(format!("https://{rest}"))
    } else if location.starts_with('/') {
        Some(format!("https://{}{location}", https_host(from)?))
    } else {
        None
    }
}

/// The authority of an https URL, as written.
pub(crate) fn https_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    Some(&rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())])
}

fn api_domain(url: &str) -> Option<&'static str> {
    let host = https_host(url)?.to_ascii_lowercase();
    // Rules out user info, ports and backslashes.
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    API_DOMAINS.iter().copied().find(|domain| {
        host.strip_suffix(domain)
            .is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
    })
}

fn api_redirect(from: &str, location: &str) -> Option<String> {
    let target = redirect_target(from, location)?;
    (api_domain(from)? == api_domain(&target)?).then_some(target)
}

pub(crate) fn read_limited_body(
    body: ureq::Body,
    max_bytes: usize,
) -> Result<Vec<u8>, TwitchError> {
    let mut reader = body.into_reader().take(max_bytes as u64 + 1);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| TwitchError::Network(format!("read response body: {e}")))?;
    if buf.len() > max_bytes {
        return Err(TwitchError::Protocol(format!(
            "response body exceeded {max_bytes} byte limit"
        )));
    }
    Ok(buf)
}

pub(crate) fn map_ureq_error(err: ureq::Error) -> TwitchError {
    match err {
        // These can carry the full URL, which may contain an access token.
        ureq::Error::BadUri(_) | ureq::Error::RequireHttpsOnly(_) => {
            TwitchError::Protocol("refused URL".to_string())
        }
        other => TwitchError::Network(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_drops_the_agent_until_next_use() {
        let pool = Pool(Mutex::new(None));
        let in_use = pool.agent();
        assert_eq!(in_use.config().max_redirects(), 0);
        assert_eq!(in_use.config().input_buffer_size(), INPUT_BUFFER);
        pool.release();
        assert!(pool.lock().is_none());
        pool.agent();
        assert!(pool.lock().is_some());
    }

    #[test]
    fn api_redirects_stay_within_their_domain() {
        let from = "https://7tv.io/v3/a";
        for (location, to) in [
            ("/v3/b", "https://7tv.io/v3/b"),
            ("https://api.7tv.io/b", "https://api.7tv.io/b"),
        ] {
            assert_eq!(api_redirect(from, location).as_deref(), Some(to));
        }
        for location in [
            "http://7tv.io/b",
            "https://example.com/b",
            "//example.com/b",
            "https://evil7tv.io/b",
            "https://7tv.io.example.com/b",
            "https://x@7tv.io/b",
            "https://7tv.io:444/b",
            "https://api.betterttv.net/b",
            "b",
        ] {
            assert_eq!(api_redirect(from, location), None, "{location}");
        }
    }
}
