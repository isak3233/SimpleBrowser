//! Unit tests against a local loopback mock HTTP server (`127.0.0.1`) plus
//! `#[ignore]` live tests for anonymous Twitch GQL endpoints and invalid-client error handling.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::auth::{
    self, AuthError, OAUTH_SCOPES, PollResult, Tokens, poll_token_with_base, refresh_with_base,
    request_device_code_with_base, revoke_with_base, validate_with_base,
};
use crate::client::TwitchClient;
use crate::error::TwitchError;
use crate::helix::{HelixClient, HelixError, SendError};
use crate::web_session::{ChannelPoints, Integrity, WatchReport, WebAuth, WebError};

#[derive(Debug, Clone)]
struct MockRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

impl MockRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
        }
    }

    fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

struct MockServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(MockRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let addr = format!("127.0.0.1:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::Builder::new()
            .name("mock-http".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else { break };
                    let h = Arc::clone(&handler);
                    let _ = thread::Builder::new()
                        .stack_size(256 * 1024)
                        .spawn(move || handle_connection(stream, &*h));
                }
            })
            .expect("spawn mock server");

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(&self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    handler: &(dyn Fn(MockRequest) -> MockResponse + Send + Sync),
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next().map(str::to_string) else {
        return;
    };
    let Some(target) = parts.next().map(str::to_string) else {
        return;
    };

    let mut headers = HashMap::new();
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        return;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();

    let resp = handler(MockRequest {
        method,
        target,
        headers,
        body,
    });

    let reason = match resp.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(resp.body.as_bytes());
    let _ = stream.flush();
}

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            Some((pct_decode(k), pct_decode(v)))
        })
        .collect()
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// --- OAuth Device Code Flow & token lifecycle tests ---

#[test]
fn device_flow_state_machine_and_security_invariants() {
    let step = Arc::new(AtomicUsize::new(0));
    let step_srv = Arc::clone(&step);

    let server = MockServer::start(move |req| {
        // Generic User-Agent, no secrets in URLs.
        assert_eq!(
            req.header("user-agent"),
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        );
        assert!(!req.target.contains("secret_dev_code"));
        assert!(!req.target.contains("tok_access"));
        assert!(!req.target.contains("tok_refresh"));

        match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/oauth2/device") => {
                let form = parse_form(&req.body);
                assert_eq!(form.get("client_id").map(String::as_str), Some("cid123"));
                assert_eq!(form.get("scopes").map(String::as_str), Some(OAUTH_SCOPES));
                assert!(!form.contains_key("client_secret"));
                MockResponse::json(
                    200,
                    json!({
                        "device_code": "secret_dev_code",
                        "user_code": "WXYZ-1234",
                        "verification_uri": "https://www.twitch.tv/activate?device-user-code=WXYZ-1234",
                        "expires_in": 1800,
                        "interval": 5
                    }),
                )
            }
            ("POST", "/oauth2/token") => {
                let form = parse_form(&req.body);
                assert_eq!(form.get("client_id").map(String::as_str), Some("cid123"));
                assert!(!form.contains_key("client_secret"));
                assert_eq!(
                    form.get("grant_type").map(String::as_str),
                    Some("urn:ietf:params:oauth:grant-type:device_code")
                );
                assert_eq!(
                    form.get("device_code").map(String::as_str),
                    Some("secret_dev_code")
                );
                assert_eq!(form.get("scopes").map(String::as_str), Some(OAUTH_SCOPES));

                match step_srv.fetch_add(1, Ordering::SeqCst) {
                    0 => MockResponse::json(
                        400,
                        json!({"status": 400, "message": "authorization_pending"}),
                    ),
                    1 => MockResponse::json(400, json!({"status": 400, "message": "slow_down"})),
                    2 => MockResponse::json(429, json!({"status": 429, "message": "rate limited"})),
                    3 => {
                        MockResponse::json(400, json!({"status": 400, "message": "access_denied"}))
                    }
                    4 => MockResponse::json(
                        400,
                        json!({"status": 400, "message": "invalid device code"}),
                    ),
                    _ => MockResponse::json(
                        200,
                        json!({
                            "access_token": "tok_access_1",
                            "refresh_token": "tok_refresh_1",
                            "expires_in": 14400,
                            "scope": ["user:read:follows", "user:write:chat", "user:read:emotes"],
                            "token_type": "bearer"
                        }),
                    ),
                }
            }
            ("GET", "/oauth2/validate") => {
                assert_eq!(req.header("authorization"), Some("OAuth tok_access_1"));
                MockResponse::json(
                    200,
                    json!({
                        "client_id": "cid123",
                        "login": "tester",
                        "scopes": ["user:read:follows", "user:write:chat", "user:read:emotes"],
                        "user_id": "999",
                        "expires_in": 14300
                    }),
                )
            }
            ("POST", "/oauth2/revoke") => {
                let form = parse_form(&req.body);
                assert_eq!(form.get("client_id").map(String::as_str), Some("cid123"));
                assert_eq!(form.get("token").map(String::as_str), Some("tok_access_1"));
                MockResponse::empty(200)
            }
            _ => MockResponse::empty(404),
        }
    });

    let base = format!("{}/oauth2", server.base_url());
    let dc = request_device_code_with_base(&base, "cid123").unwrap();
    assert_eq!(dc.user_code, "WXYZ-1234");
    assert_eq!(dc.expires_in, Duration::from_secs(1800));
    assert_eq!(dc.interval, Duration::from_secs(5));

    assert_eq!(
        poll_token_with_base(&base, "cid123", &dc.device_code).unwrap(),
        PollResult::Pending
    );
    assert_eq!(
        poll_token_with_base(&base, "cid123", &dc.device_code).unwrap(),
        PollResult::SlowDown
    );
    assert_eq!(
        poll_token_with_base(&base, "cid123", &dc.device_code).unwrap(),
        PollResult::SlowDown
    );
    assert_eq!(
        poll_token_with_base(&base, "cid123", &dc.device_code).unwrap(),
        PollResult::Denied
    );
    assert_eq!(
        poll_token_with_base(&base, "cid123", &dc.device_code).unwrap(),
        PollResult::Expired
    );
    let PollResult::Done(tokens) = poll_token_with_base(&base, "cid123", &dc.device_code).unwrap()
    else {
        panic!("expected Done");
    };
    assert_eq!(tokens.access, "tok_access_1");
    assert_eq!(tokens.refresh, "tok_refresh_1");
    assert_eq!(tokens.scopes.len(), 3);

    let validated = validate_with_base(&base, &tokens.access).unwrap();
    assert_eq!(validated.user_id, "999");
    assert_eq!(validated.login, "tester");
    assert_eq!(validated.expires_in, Duration::from_secs(14300));

    revoke_with_base(&base, "cid123", &tokens.access).unwrap();
}

#[test]
fn device_code_rejects_untrusted_verification_uri() {
    let server = MockServer::start(|_req| {
        MockResponse::json(
            200,
            json!({
                "device_code": "dc1",
                "user_code": "AAAA",
                "verification_uri": "https://evil-twitch.tv/activate",
                "expires_in": 900,
                "interval": 5
            }),
        )
    });
    let base = format!("{}/oauth2", server.base_url());
    let err = request_device_code_with_base(&base, "cid123").unwrap_err();
    assert!(matches!(err, TwitchError::Protocol(_)), "got {err:?}");
    assert!(!err.to_string().contains("dc1"));
}

#[test]
fn auth_refresh_and_validate_error_classification() {
    let server = MockServer::start(|req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/oauth2/token") => {
            let form = parse_form(&req.body);
            assert!(!form.contains_key("client_secret"));
            match form.get("refresh_token").map(String::as_str) {
                Some("revoked") => {
                    MockResponse::json(400, json!({"status": 400, "message": "Invalid refresh token"}))
                }
                Some("outage") => MockResponse::empty(503),
                Some("good") => MockResponse::json(
                    200,
                    json!({
                        "access_token": "new_acc",
                        "refresh_token": "new_ref",
                        "expires_in": 3600,
                        "scope": ["user:read:follows"]
                    }),
                ),
                _ => MockResponse::json(400, json!({"status": 400, "message": "invalid client"})),
            }
        }
        ("GET", "/oauth2/validate") => match req.header("authorization") {
            Some("OAuth expired") => {
                MockResponse::json(401, json!({"status": 401, "message": "invalid access token"}))
            }
            _ => MockResponse::empty(503),
        },
        _ => MockResponse::empty(404),
    });

    let base = format!("{}/oauth2", server.base_url());
    assert_eq!(
        refresh_with_base(&base, "cid", "revoked"),
        Err(AuthError::Invalid)
    );
    assert!(matches!(
        refresh_with_base(&base, "cid", "outage"),
        Err(AuthError::Network(_))
    ));
    let refreshed = refresh_with_base(&base, "cid", "good").unwrap();
    assert_eq!(refreshed.access, "new_acc");
    assert_eq!(refreshed.refresh, "new_ref");

    assert_eq!(
        validate_with_base(&base, "expired"),
        Err(AuthError::Invalid)
    );
    assert!(matches!(
        validate_with_base(&base, "other"),
        Err(AuthError::Network(_))
    ));
}

// --- Helix single-flight refresh, on_tokens ordering, 429, and endpoints ---

#[test]
fn single_flight_refresh_calls_on_tokens_before_use_across_threads() {
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let on_tokens_calls = Arc::new(AtomicUsize::new(0));
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let refresh_calls_srv = Arc::clone(&refresh_calls);
    let events_srv = Arc::clone(&events);

    let server = MockServer::start(move |req| {
        assert!(!req.target.contains("old_access"));
        assert!(!req.target.contains("new_access"));
        assert!(!req.target.contains("old_refresh"));
        assert!(!req.target.contains("new_refresh"));

        match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/oauth2/token") => {
                let n = refresh_calls_srv.fetch_add(1, Ordering::SeqCst);
                let form = parse_form(&req.body);
                assert_eq!(form.get("refresh_token").map(String::as_str), Some("old_refresh"));
                assert!(!form.contains_key("client_secret"));
                // Hold the refresh open so other threads pile up on the single-flight lock.
                thread::sleep(Duration::from_millis(120));
                MockResponse::json(
                    200,
                    json!({
                        "access_token": format!("new_access_{n}"),
                        "refresh_token": format!("new_refresh_{n}"),
                        "expires_in": 7200,
                        "scope": ["user:read:follows"]
                    }),
                )
            }
            ("GET", "/helix/users") => {
                assert_eq!(req.header("client-id"), Some("cid_abc"));
                match req.header("authorization") {
                    Some("Bearer old_access") => {
                        MockResponse::json(401, json!({"status": 401, "message": "Invalid OAuth token"}))
                    }
                    Some("Bearer new_access_0") => {
                        events_srv.lock().unwrap().push("helix_used_new_token".into());
                        MockResponse::json(
                            200,
                            json!({
                                "data": [{
                                    "id": "42",
                                    "login": "streamer",
                                    "display_name": "Streamer",
                                    "profile_image_url": "https://static-cdn.jtvnw.net/avatar.png"
                                }]
                            }),
                        )
                    }
                    other => panic!("unexpected Authorization header: {other:?}"),
                }
            }
            _ => MockResponse::empty(404),
        }
    });

    let on_tokens_calls_cb = Arc::clone(&on_tokens_calls);
    let events_cb = Arc::clone(&events);
    let client = HelixClient::with_bases(
        format!("{}/helix", server.base_url()),
        format!("{}/oauth2", server.base_url()),
        "cid_abc".into(),
        Tokens {
            access: "old_access".into(),
            refresh: "old_refresh".into(),
            expires_at_unix: auth::now_unix() + 3600,
            scopes: vec!["user:read:follows".into()],
        },
        "42".into(),
        Box::new(move |t| {
            assert_eq!(t.access, "new_access_0");
            assert_eq!(t.refresh, "new_refresh_0");
            on_tokens_calls_cb.fetch_add(1, Ordering::SeqCst);
            events_cb.lock().unwrap().push("on_tokens_saved".into());
        }),
    );

    const WORKERS: usize = 6;
    let barrier = Arc::new(Barrier::new(WORKERS));
    let results: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = (0..WORKERS)
            .map(|_| {
                let c = client.clone();
                let b = Arc::clone(&barrier);
                thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn_scoped(scope, move || {
                        b.wait();
                        c.me()
                    })
                    .unwrap()
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    for res in results {
        let acc = res.expect("all concurrent callers should succeed");
        assert_eq!(acc.id, "42");
        assert_eq!(acc.login, "streamer");
        assert_eq!(
            acc.avatar_url.as_deref(),
            Some("https://static-cdn.jtvnw.net/avatar.png")
        );
    }

    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(on_tokens_calls.load(Ordering::SeqCst), 1);

    let log = events.lock().unwrap();
    assert_eq!(log.first().map(String::as_str), Some("on_tokens_saved"));
    assert_eq!(log.len(), WORKERS + 1);
}

#[test]
fn network_failure_during_refresh_keeps_old_tokens_and_recovers() {
    let fail_refresh = Arc::new(AtomicBool::new(true));
    let fail_refresh_srv = Arc::clone(&fail_refresh);
    let on_tokens_calls = Arc::new(AtomicUsize::new(0));
    let on_tokens_cb = Arc::clone(&on_tokens_calls);

    let server = MockServer::start(move |req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/oauth2/token") => {
            let form = parse_form(&req.body);
            // Must still send the original refresh token on retry after transient failure.
            assert_eq!(
                form.get("refresh_token").map(String::as_str),
                Some("orig_refresh")
            );
            if fail_refresh_srv.load(Ordering::SeqCst) {
                MockResponse::empty(503)
            } else {
                MockResponse::json(
                    200,
                    json!({
                        "access_token": "recovered_access",
                        "refresh_token": "rotated_refresh",
                        "expires_in": 3600,
                        "scope": []
                    }),
                )
            }
        }
        ("GET", "/helix/users") => match req.header("authorization") {
            Some("Bearer recovered_access") => MockResponse::json(
                200,
                json!({"data": [{"id": "1", "login": "okuser", "display_name": "OkUser"}]}),
            ),
            _ => MockResponse::json(401, json!({"status": 401, "message": "expired"})),
        },
        _ => MockResponse::empty(404),
    });

    let client = HelixClient::with_bases(
        format!("{}/helix", server.base_url()),
        format!("{}/oauth2", server.base_url()),
        "cid".into(),
        Tokens {
            access: "orig_access".into(),
            refresh: "orig_refresh".into(),
            expires_at_unix: auth::now_unix() + 3600,
            scopes: vec![],
        },
        "1".into(),
        Box::new(move |_| {
            on_tokens_cb.fetch_add(1, Ordering::SeqCst);
        }),
    );

    // First call hits 401 -> refresh fails with 503 -> Network error, tokens kept, callback not run.
    let err = client.me().unwrap_err();
    assert!(
        matches!(err, HelixError::Twitch(TwitchError::Network(_))),
        "got {err:?}"
    );
    assert_eq!(on_tokens_calls.load(Ordering::SeqCst), 0);

    // OAuth recovers -> second call retries with the preserved orig_refresh and succeeds.
    fail_refresh.store(false, Ordering::SeqCst);
    let acc = client.me().unwrap();
    assert_eq!(acc.login, "okuser");
    assert_eq!(on_tokens_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn invalid_refresh_token_returns_login_required_and_stops_retrying() {
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_srv = Arc::clone(&refresh_calls);
    let on_tokens_calls = Arc::new(AtomicUsize::new(0));
    let on_tokens_cb = Arc::clone(&on_tokens_calls);

    let server = MockServer::start(move |req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/oauth2/token") => {
            refresh_calls_srv.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(
                400,
                json!({"status": 400, "message": "Invalid refresh token"}),
            )
        }
        ("GET", "/helix/users") => {
            MockResponse::json(401, json!({"status": 401, "message": "Invalid OAuth token"}))
        }
        _ => MockResponse::empty(404),
    });

    let client = HelixClient::with_bases(
        format!("{}/helix", server.base_url()),
        format!("{}/oauth2", server.base_url()),
        "cid".into(),
        Tokens {
            access: "stale".into(),
            refresh: "dead".into(),
            expires_at_unix: auth::now_unix() + 3600,
            scopes: vec![],
        },
        "1".into(),
        Box::new(move |_| {
            on_tokens_cb.fetch_add(1, Ordering::SeqCst);
        }),
    );

    assert_eq!(client.me(), Err(HelixError::LoginRequired));
    // Subsequent call immediately fails with LoginRequired without hitting OAuth again.
    assert_eq!(client.me(), Err(HelixError::LoginRequired));
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(on_tokens_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn proactive_refresh_when_expired_and_second_401_gives_login_required() {
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_srv = Arc::clone(&refresh_calls);
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let order_srv = Arc::clone(&order);

    let server = MockServer::start(move |req| match (req.method.as_str(), req.target.as_str()) {
        ("POST", "/oauth2/token") => {
            let n = refresh_calls_srv.fetch_add(1, Ordering::SeqCst);
            MockResponse::json(
                200,
                json!({
                    "access_token": format!("fresh_{n}"),
                    "refresh_token": format!("fresh_ref_{n}"),
                    "expires_in": 3600,
                    "scope": ["user:write:chat"]
                }),
            )
        }
        ("POST", "/helix/chat/messages") => {
            order_srv.lock().unwrap().push("chat_post");
            assert_eq!(req.header("authorization"), Some("Bearer fresh_0"));
            MockResponse::json(
                200,
                json!({"data": [{"message_id": "m9", "is_sent": true, "drop_reason": null}]}),
            )
        }
        ("GET", "/helix/users") => {
            // Always returns 401 even after refresh -> client must stop after 1 retry.
            MockResponse::json(401, json!({"status": 401, "message": "still unauthorized"}))
        }
        _ => MockResponse::empty(404),
    });

    let order_cb = Arc::clone(&order);
    let client = HelixClient::with_bases(
        format!("{}/helix", server.base_url()),
        format!("{}/oauth2", server.base_url()),
        "cid".into(),
        Tokens {
            access: "expired_tok".into(),
            refresh: "ref0".into(),
            expires_at_unix: 1, // in the past -> proactive refresh before first call
            scopes: vec!["user:write:chat".into()],
        },
        "42".into(),
        Box::new(move |_| {
            order_cb.lock().unwrap().push("on_tokens");
        }),
    );

    client.send_chat("99", "hej", None).unwrap();
    assert_eq!(*order.lock().unwrap(), vec!["on_tokens", "chat_post"]);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);

    // Now test 401 -> 1 refresh -> still 401 -> LoginRequired (only 1 additional refresh).
    assert_eq!(client.me(), Err(HelixError::LoginRequired));
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn helix_429_respects_ratelimit_reset() {
    let reset = auth::now_unix() + 42;
    let server = MockServer::start(move |_req| {
        MockResponse::json(429, json!({"status": 429, "message": "Too Many Requests"}))
            .with_header("Ratelimit-Reset", reset.to_string())
    });

    let client = HelixClient::with_bases(
        format!("{}/helix", server.base_url()),
        format!("{}/oauth2", server.base_url()),
        "cid".into(),
        Tokens {
            access: "ok".into(),
            refresh: "ref".into(),
            expires_at_unix: auth::now_unix() + 3600,
            scopes: vec![],
        },
        "1".into(),
        Box::new(|_| {}),
    );

    let err = client.me().unwrap_err();
    match err {
        HelixError::RateLimited { retry_in } => {
            assert!(
                (35..=45).contains(&retry_in.as_secs()),
                "unexpected retry_in: {retry_in:?}"
            );
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[test]
fn helix_followed_live_followed_channels_is_following_emotes_and_chat() {
    let server = MockServer::start(|req| {
        assert_eq!(req.header("authorization"), Some("Bearer valid_tok"));
        assert_eq!(req.header("client-id"), Some("cid_live"));

        match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/helix/streams/followed?user_id=77&first=100") => MockResponse::json(
                200,
                json!({
                    "data": [
                        {
                            "user_id": "10",
                            "user_login": "smallstream",
                            "user_name": "SmallStream",
                            "game_name": "Rust",
                            "title": "Coding",
                            "viewer_count": 50,
                            "started_at": "2026-12-25T10:00:00Z",
                            "thumbnail_url": "https://static-cdn.jtvnw.net/previews-ttv/live_user_smallstream-{width}x{height}.jpg",
                            "tags": ["t1", "t2", "t3", "t4", "t5", "t6"]
                        },
                        {
                            "user_id": "20",
                            "user_login": "bigstream",
                            "user_name": "BigStream",
                            "game_name": "Just Chatting",
                            "title": "Hello",
                            "viewer_count": 5000,
                            "started_at": "2026-12-25T09:00:00Z",
                            "thumbnail_url": "https://static-cdn.jtvnw.net/previews-ttv/live_user_bigstream-{width}x{height}.jpg",
                            "tags": ["Swedish"]
                        }
                    ],
                    "pagination": {}
                }),
            ),
            ("GET", "/helix/users?id=10&id=20") => MockResponse::json(
                200,
                json!({
                    "data": [
                        {"id": "10", "login": "smallstream", "display_name": "SmallStream", "profile_image_url": "https://static-cdn.jtvnw.net/a10.png"},
                        {"id": "20", "login": "bigstream", "display_name": "BigStream", "profile_image_url": "https://static-cdn.jtvnw.net/a20.png"}
                    ]
                }),
            ),
            ("GET", "/helix/channels/followed?user_id=77&first=100") => MockResponse::json(
                200,
                json!({
                    "data": [
                        {"broadcaster_id": "10", "broadcaster_login": "alpha", "broadcaster_name": "Alpha", "followed_at": "2025-01-01T00:00:00Z"}
                    ],
                    "pagination": {"cursor": "p2"}
                }),
            ),
            ("GET", "/helix/channels/followed?user_id=77&first=100&after=p2") => MockResponse::json(
                200,
                json!({
                    "data": [
                        {"broadcaster_id": "20", "broadcaster_login": "beta", "broadcaster_name": "Beta", "followed_at": "2024-05-01T00:00:00Z"}
                    ],
                    // Deliberate repeating cursor: client must stop instead of looping.
                    "pagination": {"cursor": "p2"}
                }),
            ),
            ("GET", "/helix/channels/followed?user_id=77&broadcaster_id=10") => MockResponse::json(
                200,
                json!({
                    "data": [
                        {"broadcaster_id": "10", "broadcaster_login": "alpha", "broadcaster_name": "Alpha", "followed_at": "2025-01-01T00:00:00Z"}
                    ]
                }),
            ),
            ("GET", "/helix/channels/followed?user_id=77&broadcaster_id=999") => {
                MockResponse::json(200, json!({"data": []}))
            }
            ("GET", "/helix/chat/emotes/user?user_id=77&broadcaster_id=10") => MockResponse::json(
                200,
                json!({
                    "template": "https://static-cdn.jtvnw.net/emoticons/v2/{{id}}/{{format}}/{{theme_mode}}/{{scale}}",
                    "data": [
                        {
                            "id": "25",
                            "name": "Kappa",
                            "emote_type": "globals",
                            "owner_id": "0",
                            "format": ["static"],
                            "scale": ["1.0", "2.0"],
                            "theme_mode": ["light", "dark"]
                        }
                    ],
                    "pagination": {"cursor": "e2"}
                }),
            ),
            ("GET", "/helix/chat/emotes/user?user_id=77&broadcaster_id=10&after=e2") => {
                MockResponse::json(
                    200,
                    json!({
                        "template": "https://static-cdn.jtvnw.net/emoticons/v2/{{id}}/{{format}}/{{theme_mode}}/{{scale}}",
                        "data": [
                            {
                                "id": "emotesv2_xyz",
                                "name": "alphaWave",
                                "emote_type": "follower",
                                "owner_id": "10",
                                "format": ["static", "animated"],
                                "scale": ["1.0"],
                                "theme_mode": ["dark"]
                            }
                        ],
                        "pagination": {}
                    }),
                )
            }
            ("POST", "/helix/chat/messages") => {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(body["sender_id"], "77");
                match body["message"].as_str() {
                    Some("hej chatten") => {
                        assert_eq!(body["reply_parent_message_id"], "parent-1");
                        MockResponse::json(
                            200,
                            json!({"data": [{"message_id": "m1", "is_sent": true, "drop_reason": null}]}),
                        )
                    }
                    Some("slow") => MockResponse::json(
                        200,
                        json!({
                            "data": [{
                                "message_id": "",
                                "is_sent": false,
                                "drop_reason": {"code": "slow_mode", "message": "Slow mode"}
                            }]
                        }),
                    ),
                    Some("forbidden") => MockResponse::json(
                        403,
                        json!({"status": 403, "message": "The sender is banned in this channel"}),
                    ),
                    _ => MockResponse::json(400, json!({"status": 400, "message": "bad request"})),
                }
            }
            other => panic!("unexpected mock request: {other:?}"),
        }
    });

    let client = HelixClient::with_bases(
        format!("{}/helix", server.base_url()),
        format!("{}/oauth2", server.base_url()),
        "cid_live".into(),
        Tokens {
            access: "valid_tok".into(),
            refresh: "ref".into(),
            expires_at_unix: auth::now_unix() + 3600,
            scopes: vec![],
        },
        "77".into(),
        Box::new(|_| {}),
    );

    // followed_live: sorted by viewers desc, avatars populated, tags capped at 5.
    let live = client.followed_live().unwrap();
    assert_eq!(live.len(), 2);
    assert_eq!(live[0].login, "bigstream");
    assert_eq!(live[0].viewers, 5000);
    assert_eq!(
        live[0].avatar_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/a20.png")
    );
    assert_eq!(
        live[0].thumbnail_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/previews-ttv/live_user_bigstream-640x360.jpg")
    );
    assert_eq!(live[1].login, "smallstream");
    assert_eq!(live[1].tags.len(), 5);
    assert_eq!(
        live[1].avatar_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/a10.png")
    );

    // followed_channels: paginated and stops on duplicate cursor.
    let channels = client.followed_channels().unwrap();
    assert_eq!(channels.len(), 2);
    assert_eq!(channels[0].login, "alpha");
    assert_eq!(channels[1].login, "beta");

    // is_following
    assert_eq!(
        client.is_following("10").unwrap().as_deref(),
        Some("2025-01-01T00:00:00Z")
    );
    assert_eq!(client.is_following("999").unwrap(), None);

    // user_emotes: paginated + static dark 1.0 URL.
    let emotes = client.user_emotes(Some("10")).unwrap();
    assert_eq!(emotes.len(), 2);
    assert_eq!(emotes[0].name, "Kappa");
    assert_eq!(
        emotes[0].url,
        "https://static-cdn.jtvnw.net/emoticons/v2/25/static/dark/1.0"
    );
    assert_eq!(emotes[1].name, "alphaWave");
    assert_eq!(emotes[1].emote_type, "follower");
    assert_eq!(emotes[1].owner_id, "10");

    // send_chat: strips control chars, succeeds, maps drop_reason and 403.
    client
        .send_chat("10", "  hej\r\n chatten\x00 ", Some("parent-1"))
        .unwrap();
    assert!(matches!(
        client.send_chat("10", "slow", None),
        Err(SendError::Dropped { reason_sv }) if reason_sv.contains("Långsamt")
    ));
    assert!(matches!(
        client.send_chat("10", "forbidden", None),
        Err(SendError::Dropped { reason_sv }) if reason_sv.contains("avstängd")
    ));
}

// --- Anonymous GQL extra-fields parsing tests against mock server ---

#[test]
fn gql_extra_fields_categories_and_category_streams() {
    let server = MockServer::start(|req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/gql");
        let body: Value = serde_json::from_str(&req.body).unwrap();
        let query = body["query"].as_str().unwrap_or("");
        if query.contains("user(login:") {
            MockResponse::json(
                200,
                json!({
                    "data": {
                        "user": {
                            "id": "555",
                            "login": "testchan",
                            "displayName": "TestChan",
                            "profileImageURL": "https://static-cdn.jtvnw.net/avatar555.png",
                            "description": "Hej från beskrivningen",
                            "roles": {"isPartner": true},
                            "followers": {"totalCount": 12345},
                            "lastBroadcast": {"startedAt": "2026-12-25T12:00:00Z"},
                            "stream": {
                                "id": "777",
                                "title": "Live nu",
                                "viewersCount": 321,
                                "createdAt": "2026-12-25T12:00:00Z",
                                "freeformTags": [
                                    {"name": "Svenska"},
                                    {"name": "Rust"},
                                    {"name": "3"},
                                    {"name": "4"},
                                    {"name": "5"},
                                    {"name": "6_dropped"}
                                ],
                                "game": {
                                    "name": "Software and Game Development",
                                    "displayName": "Software and Game Development",
                                    "slug": "software-and-game-development",
                                    "boxArtURL": "https://static-cdn.jtvnw.net/ttv-boxart/1469308723-285x380.jpg"
                                }
                            }
                        }
                    }
                }),
            )
        } else if query.contains("games(first:") {
            MockResponse::json(
                200,
                json!({
                    "data": {
                        "games": {
                            "edges": [
                                {
                                    "node": {
                                        "slug": "just-chatting",
                                        "name": "Just Chatting",
                                        "displayName": "Just Chatting",
                                        "viewersCount": 200000,
                                        "boxArtURL": "https://static-cdn.jtvnw.net/ttv-boxart/509658-285x380.jpg",
                                        "tags": [{"localizedName": "IRL", "tagName": "IRL"}]
                                    }
                                }
                            ]
                        }
                    }
                }),
            )
        } else if query.contains("game(slug:") && query.contains("streams(first:") {
            let slug = body["variables"]["slug"].as_str().unwrap_or("");
            if slug == "missing-game" {
                MockResponse::json(200, json!({"data": {"game": null}}))
            } else {
                MockResponse::json(
                    200,
                    json!({
                        "data": {
                            "game": {
                                "streams": {
                                    "edges": [
                                        {
                                            "node": {
                                                "title": "Chatting",
                                                "viewersCount": 900,
                                                "createdAt": "2026-12-25T11:00:00Z",
                                                "previewImageURL": "https://static-cdn.jtvnw.net/p.jpg",
                                                "freeformTags": [{"name": "English"}],
                                                "broadcaster": {
                                                    "login": "host1",
                                                    "displayName": "Host1",
                                                    "profileImageURL": "https://static-cdn.jtvnw.net/h1.png"
                                                },
                                                "game": {
                                                    "name": "Just Chatting",
                                                    "displayName": "Just Chatting",
                                                    "slug": "just-chatting"
                                                }
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }),
                )
            }
        } else {
            MockResponse::json(200, json!({"data": {}}))
        }
    });

    let client = TwitchClient::with_test_gql_url(format!("{}/gql", server.base_url()));

    let ch = client.channel("testchan").unwrap();
    assert_eq!(ch.followers, Some(12345));
    assert_eq!(ch.description, "Hej från beskrivningen");
    assert!(ch.partner);
    assert_eq!(ch.last_broadcast.as_deref(), Some("2026-12-25T12:00:00Z"));
    let live = ch.live.unwrap();
    assert_eq!(live.game_slug, "software-and-game-development");
    assert_eq!(
        live.box_art_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/ttv-boxart/1469308723-285x380.jpg")
    );
    assert_eq!(live.tags, vec!["Svenska", "Rust", "3", "4", "5"]);

    let cats = client.top_categories(5).unwrap();
    assert_eq!(cats.len(), 1);
    assert_eq!(cats[0].slug, "just-chatting");
    assert_eq!(cats[0].name, "Just Chatting");
    assert_eq!(cats[0].viewers, 200_000);
    assert_eq!(cats[0].tags, vec!["IRL"]);

    let streams = client.category_streams("just-chatting", 5).unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].login, "host1");
    assert_eq!(streams[0].game_slug, "just-chatting");
    assert_eq!(streams[0].started_at, "2026-12-25T11:00:00Z");
    assert_eq!(
        streams[0].avatar_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/h1.png")
    );

    assert_eq!(
        client.category_streams("missing-game", 5),
        Err(TwitchError::NotFound)
    );
}

// --- Live tests (anonymous endpoints + invalid client ID verification) ---

#[test]
#[ignore = "hits live gql.twitch.tv anonymously"]
fn live_categories_and_category_streams() {
    let client = TwitchClient::new();
    let cats = client.top_categories(5).expect("top_categories");
    assert!(!cats.is_empty());
    let first = &cats[0];
    assert!(!first.slug.is_empty());
    assert!(!first.name.is_empty());
    assert!(first.tags.len() <= 5);
    if let Some(ref art) = first.box_art_url {
        assert!(art.starts_with("https://static-cdn.jtvnw.net/"), "{art}");
    }

    let fetched = client.category(&first.slug).expect("category by slug");
    assert_eq!(fetched.slug, first.slug);

    let streams = client
        .category_streams(&first.slug, 5)
        .expect("category_streams");
    assert!(!streams.is_empty());
    for s in &streams {
        assert!(!s.login.is_empty());
        assert!(s.live);
        assert!(s.tags.len() <= 5);
        assert!(!s.started_at.is_empty());
        if let Some(ref av) = s.avatar_url {
            assert!(av.starts_with("https://static-cdn.jtvnw.net/"), "{av}");
        }
    }
}

#[test]
#[ignore = "hits live gql.twitch.tv anonymously"]
fn live_channel_details_and_top_streams() {
    let client = TwitchClient::new();
    let top = client.top_streams(3).expect("top_streams");
    assert!(!top.is_empty());
    assert!(top[0].avatar_url.is_some());
    assert!(!top[0].started_at.is_empty());
    assert!(top[0].tags.len() <= 5);

    let ch = client.channel(&top[0].login).expect("channel details");
    assert_eq!(ch.login, top[0].login);
    assert!(ch.followers.is_some());
    assert!(ch.last_broadcast.is_some());
    let live = ch.live.expect("top stream should be live");
    assert!(live.tags.len() <= 5);
    if let Some(ref art) = live.box_art_url {
        assert!(art.starts_with("https://static-cdn.jtvnw.net/"), "{art}");
    }
}

#[test]
#[ignore = "hits live id.twitch.tv with invalid client id / token"]
fn live_invalid_client_id_and_token_handled_cleanly() {
    let fake_cid = "invalidclientid000000";
    let fake_secret = "never_leak_this_secret_token_xyz";

    let err = auth::request_device_code(fake_cid).unwrap_err();
    assert!(matches!(err, TwitchError::Protocol(_)), "got {err:?}");

    let err = auth::refresh(fake_cid, fake_secret).unwrap_err();
    assert!(
        matches!(err, AuthError::Protocol(_) | AuthError::Invalid),
        "got {err:?}"
    );
    assert!(!err.to_string().contains(fake_secret));

    let err = auth::validate(fake_secret).unwrap_err();
    assert_eq!(err, AuthError::Invalid);

    let err = auth::revoke(fake_cid, fake_secret).unwrap_err();
    assert!(matches!(err, TwitchError::Protocol(_)), "got {err:?}");
    assert!(!err.to_string().contains(fake_secret));
}

#[test]
fn implicit_token_rejected_means_log_in_again_without_a_refresh_call() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let server = MockServer::start(move |req| {
        seen.lock()
            .unwrap()
            .push(format!("{} {}", req.method, req.target));
        match req.target.as_str() {
            "/helix/users" => MockResponse::json(401, json!({"status": 401, "message": "expired"})),
            _ => MockResponse::empty(404),
        }
    });
    let endpoints = crate::Endpoints::loopback(&server.base_url()).unwrap();
    // Also a token about to run out is used as it is: there is nothing to renew it with.
    let client = endpoints.implicit_client(
        "cid".into(),
        "tok".into(),
        auth::now_unix() + 1,
        "7".into(),
    );
    assert_eq!(client.me().unwrap_err(), HelixError::LoginRequired);
    assert_eq!(client.me().unwrap_err(), HelixError::LoginRequired);
    assert_eq!(requests.lock().unwrap().as_slice(), ["GET /helix/users"]);
}

// --- Calls made with the web login, against mock server ---

const INSTALL_ID: &str = "0123456789abcdef0123456789abcdef";
const WEB_TOKEN: &str = "webtoken0123456789";
const PLAYLIST: &str = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=1280x720,VIDEO=\"720p\"\n\
https://video-weaver.hls.ttvnw.net/a.m3u8\n";

type Seen = Arc<Mutex<Vec<MockRequest>>>;

/// A server that records what it was sent, and a client logged in against it.
fn web_setup<F>(handler: F) -> (MockServer, TwitchClient, Seen)
where
    F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
{
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let server = MockServer::start(move |req| {
        log.lock().unwrap().push(req.clone());
        handler(&req)
    });
    let client = TwitchClient::with_test_origin(&server.base_url());
    client.set_device_id(Some(INSTALL_ID.into()));
    client.set_web_auth(Some(WebAuth::new(
        WEB_TOKEN.into(),
        "4242".into(),
        Some("cookiedevice".into()),
    )));
    (server, client, seen)
}

fn integrity() -> Integrity {
    Integrity::new(
        "integritytoken".into(),
        "integritydevice".into(),
        "session1".into(),
        "version1".into(),
        Duration::from_secs(600),
    )
}

/// Usher and a GQL that refuses the web token with `refusal`.
fn playback_answer(req: &MockRequest, refusal: Option<u16>) -> MockResponse {
    if req.method == "GET" {
        return MockResponse {
            status: 200,
            headers: Vec::new(),
            body: PLAYLIST.into(),
        };
    }
    let authed = req.header("authorization").is_some();
    if authed && let Some(status) = refusal {
        return MockResponse::json(status, json!({"error": "Unauthorized", "status": status}));
    }
    let value = if authed {
        r#"{"user_id":4242,"turbo":true,"show_ads":false,"maximum_resolution":"QUAD_HD"}"#
    } else {
        r#"{"user_id":null,"show_ads":true,"maximum_resolution":"FULL_HD"}"#
    };
    MockResponse::json(
        200,
        json!({"data": {"streamPlaybackAccessToken": {"value": value, "signature": "abc"}}}),
    )
}

#[test]
fn playback_is_authenticated_and_usher_never_sees_the_token() {
    let (_server, client, seen) = web_setup(|req| playback_answer(req, None));
    let playback = client.clone().playback("Chan").unwrap();
    assert!(playback.identity.logged_in && playback.identity.turbo);
    assert!(!playback.identity.auth_rejected && !playback.identity.shows_ads);
    assert_eq!(playback.identity.max_resolution, "QUAD_HD");
    assert_eq!(playback.qualities.len(), 1);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let authorization = format!("OAuth {WEB_TOKEN}");
    assert_eq!(seen[0].header("authorization"), Some(authorization.as_str()));
    assert_eq!(seen[0].header("x-device-id"), Some("cookiedevice"));
    assert_eq!(seen[0].header("client-integrity"), None);
    let usher = &seen[1];
    assert!(usher.target.starts_with("/api/channel/hls/chan.m3u8?"));
    assert!(usher.target.contains("&supported_codecs=av1%2Ch265%2Ch264&"));
    assert!(!usher.target.contains(WEB_TOKEN));
    assert_eq!(usher.header("authorization"), None);
}

#[test]
fn a_refused_token_is_forgotten_and_playback_goes_on_anonymously() {
    let (_server, client, seen) = web_setup(|req| playback_answer(req, Some(401)));
    client.set_integrity(Some(integrity()));
    let first = client.playback("chan").unwrap();
    assert!(first.identity.auth_rejected && !first.identity.logged_in);
    assert!(!client.has_integrity());
    let second = client.playback("chan").unwrap();
    assert!(!second.identity.auth_rejected);

    let seen = seen.lock().unwrap();
    let authed: Vec<bool> = seen
        .iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.header("authorization").is_some())
        .collect();
    assert_eq!(authed, [true, false, false]);
    let devices: Vec<_> = seen.iter().filter(|r| r.method == "POST")
        .map(|r| r.header("x-device-id")).collect();
    assert_eq!(devices, [Some("cookiedevice"), Some(INSTALL_ID), Some(INSTALL_ID)]);
}

#[test]
fn anonymous_playback_reuses_the_install_id_only_for_the_token() {
    let (_server, client, seen) = web_setup(|req| playback_answer(req, None));
    client.set_web_auth(None);
    client.playback("first").unwrap();
    client.clone().playback("second").unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    for [token, usher] in seen.as_chunks::<2>().0 {
        assert_eq!(token.target, "/gql");
        assert_eq!(token.header("x-device-id"), Some(INSTALL_ID));
        assert_eq!(token.header("authorization"), None);
        assert!(!token.body.contains(INSTALL_ID));
        assert_eq!(usher.header("x-device-id"), None);
        assert!(!usher.target.contains(INSTALL_ID));
    }
}

#[test]
fn logged_in_playback_uses_the_install_id_without_a_cookie_device() {
    let (_server, client, seen) = web_setup(|req| playback_answer(req, None));
    client.set_web_auth(Some(WebAuth::new(WEB_TOKEN.into(), "4242".into(), None)));
    assert!(client.playback("chan").unwrap().identity.logged_in);
    assert_eq!(seen.lock().unwrap()[0].header("x-device-id"), Some(INSTALL_ID));
}

#[test]
fn an_echoed_device_id_stays_out_of_playback_errors() {
    let (_server, client, _) = web_setup(|_| {
        MockResponse::json(200, json!({"errors": [{"message": format!("invalid {INSTALL_ID}")}]}))
    });
    client.set_web_auth(None);
    let error = client.playback("chan").unwrap_err();
    assert!(!format!("{error:?} {error}").contains(INSTALL_ID));
}

#[test]
fn invalid_install_ids_are_forgotten() {
    let (_server, client, seen) = web_setup(|req| playback_answer(req, None));
    client.set_web_auth(None);
    for id in ["a".repeat(31), "0".repeat(33), "A".repeat(32), "g".repeat(32)] {
        client.set_device_id(Some(INSTALL_ID.into()));
        client.set_device_id(Some(id));
        client.playback("chan").unwrap();
    }
    assert!(seen.lock().unwrap().iter().all(|r| r.header("x-device-id").is_none()));
}

#[test]
fn another_failure_of_the_login_also_falls_back_but_keeps_the_token() {
    let (_server, client, seen) = web_setup(|req| playback_answer(req, Some(500)));
    let playback = client.playback("chan").unwrap();
    assert!(!playback.identity.auth_rejected && !playback.identity.logged_in);
    client.playback("chan").unwrap();
    // Authenticated, anonymous, Usher; twice.
    assert_eq!(seen.lock().unwrap().len(), 6);
    assert!(seen.lock().unwrap()[3].header("authorization").is_some());
}

#[test]
fn anonymous_calls_carry_no_login_and_redirects_are_not_followed() {
    let (_server, client, seen) = web_setup(|_| {
        MockResponse::empty(302).with_header("Location", "/elsewhere")
    });
    client.set_integrity(Some(integrity()));
    assert!(client.channel("chan").is_err());
    assert!(matches!(
        client.channel_points("chan"),
        Err(WebError::Twitch(TwitchError::Protocol(_)))
    ));

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|r| r.target == "/gql"));
    for name in ["authorization", "x-device-id", "client-integrity"] {
        assert_eq!(seen[0].header(name), None, "{name}");
    }
    assert!(seen[1].header("authorization").is_some());
}

#[test]
fn mutations_need_a_login_and_integrity() {
    let (_server, client, seen) = web_setup(|_| {
        MockResponse::json(
            200,
            json!({
                "data": {"followUser": null},
                "errors": [{
                    "message": "failed integrity check",
                    "extensions": {"code": "IntegrityCheckFailed"}
                }]
            }),
        )
    });
    assert_eq!(
        client.set_following("10", true),
        Err(WebError::IntegrityRequired)
    );
    assert_eq!(
        client.claim_points("10", "abc-1"),
        Err(WebError::IntegrityRequired)
    );
    assert!(seen.lock().unwrap().is_empty());

    client.set_integrity(Some(integrity()));
    assert_eq!(
        client.set_following("10", true),
        Err(WebError::IntegrityRequired)
    );
    assert!(!client.has_integrity());
    assert_eq!(seen.lock().unwrap().len(), 1);

    client.set_web_auth(None);
    assert_eq!(client.set_following("10", true), Err(WebError::NotLoggedIn));
    assert_eq!(client.channel_points("chan"), Err(WebError::NotLoggedIn));
    let report = WatchReport {
        channel_login: "chan".into(),
        channel_id: "10".into(),
        broadcast_id: "20".into(),
    };
    assert_eq!(client.report_watching(&report), Err(WebError::NotLoggedIn));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn claim_and_follow_send_their_input_with_integrity() {
    let (_server, client, seen) = web_setup(|req| {
        let data = if req.body.contains("unfollowUser(") {
            json!({"unfollowUser": {"follow": null}})
        } else if req.body.contains("followUser(") {
            json!({"followUser": {"follow": {"user": {"id": "10"}}, "error": null}})
        } else {
            json!({"claimCommunityPoints": {"claim": null, "error": {"code": "NOT_FOUND"}}})
        };
        MockResponse::json(200, json!({ "data": data }))
    });
    client.set_integrity(Some(integrity()));
    assert_eq!(client.set_following("10", true), Ok(()));
    assert_eq!(client.set_following("10", false), Ok(()));
    assert!(matches!(
        client.claim_points("10", "ab-12"),
        Err(WebError::Twitch(TwitchError::Protocol(m))) if m.contains("NOT_FOUND")
    ));
    assert!(client.claim_points("10", "no spaces").is_err());
    assert!(client.set_following("x", true).is_err());

    let seen = seen.lock().unwrap();
    let inputs: Vec<Value> = seen
        .iter()
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["variables"]["input"].clone())
        .collect();
    assert_eq!(
        inputs,
        [
            json!({"targetID": "10", "disableNotifications": true}),
            json!({"targetID": "10"}),
            json!({"channelID": "10", "claimID": "ab-12"}),
        ]
    );
    for request in seen.iter() {
        assert_eq!(request.header("client-integrity"), Some("integritytoken"));
        assert_eq!(request.header("client-session-id"), Some("session1"));
        assert_eq!(request.header("client-version"), Some("version1"));
        assert_eq!(request.header("x-device-id"), Some("integritydevice"));
        assert!(!request.body.contains(WEB_TOKEN));
    }
}

#[test]
fn channel_points_are_parsed() {
    let (_server, client, seen) = web_setup(|req| {
        let body: Value = serde_json::from_str(&req.body).unwrap();
        let channel = match body["variables"]["login"].as_str().unwrap() {
            "full" => json!({
                "id": "1",
                "self": {"communityPoints": {"balance": 1250, "availableClaim": {"id": "a-1"}}},
                "communityPointsSettings": {
                    "name": "Kex",
                    "isEnabled": true,
                    "image": {"url": "https://static-cdn.jtvnw.net/points.png"}
                }
            }),
            "bare" => json!({
                "id": "1",
                "self": {"communityPoints": {"balance": 0, "availableClaim": null}},
                "communityPointsSettings": {
                    "name": null,
                    "isEnabled": true,
                    "image": {"url": "https://evil.example/points.png"}
                }
            }),
            "off" => json!({
                "id": "1",
                "self": {"communityPoints": {"balance": 5, "availableClaim": null}},
                "communityPointsSettings": {"name": null, "isEnabled": false, "image": null}
            }),
            "null" => json!({
                "id": "1",
                "self": {"communityPoints": null},
                "communityPointsSettings": {"name": null, "isEnabled": true, "image": null}
            }),
            _ => Value::Null,
        };
        MockResponse::json(200, json!({"data": {"channel": channel}}))
    });
    assert_eq!(
        client.channel_points("full"),
        Ok(Some(ChannelPoints {
            balance: 1250,
            claim_id: Some("a-1".into()),
            name: Some("Kex".into()),
            icon_url: Some("https://static-cdn.jtvnw.net/points.png".into()),
        }))
    );
    assert_eq!(
        client.channel_points("bare"),
        Ok(Some(ChannelPoints {
            balance: 0,
            claim_id: None,
            name: None,
            icon_url: None,
        }))
    );
    assert_eq!(client.channel_points("off"), Ok(None));
    assert_eq!(client.channel_points("null"), Ok(None));
    assert_eq!(
        client.channel_points("gone"),
        Err(WebError::Twitch(TwitchError::NotFound))
    );
    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|r| r.header("authorization").is_some()));
}

#[test]
fn a_watch_report_names_the_viewer_but_carries_no_token() {
    let (_server, client, seen) = web_setup(|_| MockResponse::empty(204));
    let report = WatchReport {
        channel_login: "Chan".into(),
        channel_id: "10".into(),
        broadcast_id: "20".into(),
    };
    assert_eq!(client.report_watching(&report), Ok(()));

    let seen = seen.lock().unwrap();
    let request = &seen[0];
    assert_eq!((request.method.as_str(), request.target.as_str()), ("POST", "/track"));
    assert_eq!(request.header("authorization"), None);
    assert!(!format!("{request:?}").contains(WEB_TOKEN));
    let json = base64_decode(&parse_form(&request.body)["data"]);
    assert!(!json.contains(WEB_TOKEN));
    assert_eq!(
        serde_json::from_str::<Value>(&json).unwrap(),
        json!([{
            "event": "minute-watched",
            "properties": {
                "channel_id": "10",
                "broadcast_id": "20",
                "player": "site",
                "user_id": 4242,
                "live": true,
                "channel": "chan"
            }
        }])
    );
}

fn base64_decode(input: &str) -> String {
    let (mut bits, mut count, mut out) = (0u32, 0, Vec::new());
    for b in input.bytes().take_while(|&b| b != b'=') {
        let digit = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("not base64: {b}"),
        };
        bits = (bits << 6) | u32::from(digit);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    String::from_utf8(out).unwrap()
}

fn follow_node(login: &str) -> Value {
    json!({
        "id": "1", "login": login, "displayName": login.to_uppercase(),
        "profileImageURL": "https://static-cdn.jtvnw.net/a.png",
        "stream": {"id": "2", "viewersCount": 5}
    })
}

fn connection(field: &str, edges: Value, has_next: bool) -> MockResponse {
    MockResponse::json(
        200,
        json!({"data": {"currentUser": {field: {
            "edges": edges, "pageInfo": {"hasNextPage": has_next}
        }}}}),
    )
}

fn after(req: &MockRequest) -> Option<String> {
    let body: Value = serde_json::from_str(&req.body).unwrap();
    body["variables"]["after"].as_str().map(str::to_string)
}

#[test]
fn follow_lists_are_paged_thirty_at_a_time() {
    let (_server, client, seen) = web_setup(|req| {
        let field = if req.body.contains("followedLiveUsers") {
            "followedLiveUsers"
        } else {
            "follows"
        };
        match after(req).as_deref() {
            None => connection(
                field,
                json!([{"cursor": "c1", "node": follow_node("alpha")}, null,
                       {"cursor": "c2", "node": null}]),
                true,
            ),
            Some("c2") => connection(
                field,
                json!([{"cursor": "c3", "node": follow_node("Alpha")},
                       {"cursor": "c3", "node": follow_node("beta")}]),
                false,
            ),
            other => panic!("unexpected cursor {other:?}"),
        }
    });
    let follows = client.web_follows().unwrap();
    let names: Vec<&str> = follows.iter().map(|f| f.login.as_str()).collect();
    assert_eq!(names, ["alpha", "beta"]);
    assert_eq!(client.web_followed_live().unwrap().len(), 2);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|r| r.body.contains("first: 30")));
    assert_eq!(after(&seen[1]).as_deref(), Some("c2"));
    assert_eq!(after(&seen[3]).as_deref(), Some("c2"));
}

#[test]
fn a_repeated_or_missing_cursor_ends_the_paging() {
    for edges in [json!([{"cursor": "same", "node": follow_node("a")}]), json!([])] {
        let calls = edges.as_array().unwrap().len() + 1;
        let (_server, client, seen) =
            web_setup(move |_| connection("follows", edges.clone(), true));
        assert!(client.web_follows().is_ok());
        assert_eq!(seen.lock().unwrap().len(), calls);
    }
}

#[test]
fn a_failed_follow_list_is_an_error_not_an_empty_list() {
    let cases = [
        json!({"data": {"currentUser": {"follows": null, "followedLiveUsers": null}}}),
        json!({"data": {"currentUser": {}}}),
        json!({"data": {}}),
        json!({"errors": [{"message": "service error"}]}),
        json!({"data": {"currentUser": null}, "errors": [{"message": "service timeout"}]}),
        json!({
            "data": {"currentUser": {
                "follows": {"edges": []}, "followedLiveUsers": {"edges": []}
            }},
            "errors": [{"message": "service timeout"}]
        }),
    ];
    for body in cases {
        let answer = body.clone();
        let (_server, client, _) = web_setup(move |_| MockResponse::json(200, answer.clone()));
        for failed in [client.web_follows().err(), client.web_followed_live().err()] {
            assert!(matches!(failed, Some(WebError::Twitch(_))), "{body}: {failed:?}");
        }
    }

    let (_server, client, _) =
        web_setup(|_| MockResponse::json(200, json!({"data": {"currentUser": null}})));
    assert_eq!(client.web_follows(), Err(WebError::AuthRejected));
    assert_eq!(client.web_followed_live(), Err(WebError::AuthRejected));

    let (_server, client, _) = web_setup(|_| connection("follows", json!([]), false));
    assert_eq!(client.web_follows(), Ok(Vec::new()));
}

#[test]
fn an_error_about_one_channel_keeps_the_rest_of_the_list() {
    let (_server, client, _) = web_setup(|_| {
        MockResponse::json(
            200,
            json!({
                "data": {"currentUser": {"follows": {
                    "edges": [{"cursor": "c1", "node": null},
                              {"cursor": "c2", "node": follow_node("beta")}],
                    "pageInfo": {"hasNextPage": false}
                }}},
                "errors": [{"message": "service timeout"}]
            }),
        )
    });
    assert_eq!(client.web_follows().unwrap().len(), 1);
}

#[test]
fn a_service_error_without_integrity_asks_for_a_token() {
    let (_server, client, _) = web_setup(|_| {
        MockResponse::json(
            200,
            json!({
                "data": {"currentUser": {"follows": null, "followedLiveUsers": null}},
                "errors": [{"message": "service error"}]
            }),
        )
    });
    assert_eq!(client.web_follows(), Err(WebError::IntegrityRequired));
    assert_eq!(client.web_followed_live(), Err(WebError::IntegrityRequired));
    // With a token it is an ordinary failure, not another renewal.
    client.set_integrity(Some(integrity()));
    assert!(matches!(client.web_follows(), Err(WebError::Twitch(_))));
}

#[test]
fn follow_lists_send_integrity_and_report_when_it_fails() {
    let (_server, client, seen) = web_setup(|req| {
        if req.header("client-integrity").is_some() {
            connection("follows", json!([]), false)
        } else {
            MockResponse::json(
                200,
                json!({"errors": [{
                    "message": "failed integrity check",
                    "extensions": {"code": "IntegrityCheckFailed"}
                }]}),
            )
        }
    });
    assert_eq!(client.web_follows(), Err(WebError::IntegrityRequired));
    // The retry, with a renewed token.
    client.set_integrity(Some(integrity()));
    assert_eq!(client.web_follows(), Ok(Vec::new()));
    let seen = seen.lock().unwrap();
    assert_eq!(seen[1].header("client-integrity"), Some("integritytoken"));
}
