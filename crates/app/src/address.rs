use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressAction {
    /// Navigate to a regular web URL in WebView2.
    Web(String),
    /// Open the internal libmpv video test page (`simple://video`, optionally with custom URL).
    Video {
        display_url: String,
        stream_url: Option<String>,
    },
    /// Open the native Slint NewTab page (`simple://newtab`).
    NewTab,
    /// Open the native Slint History page (`simple://historik`).
    History,
    /// Open the native Slint Bookmarks page (`simple://bokmarken`).
    Bookmarks,
    /// Open the native Slint Settings page (`simple://installningar`).
    Settings,
    /// Open the native Slint Downloads page (`simple://nedladdningar`).
    Downloads,
    /// Blocked dangerous scheme (e.g. `javascript:` typed in the address bar).
    Blocked,
    /// Empty input (no-op).
    Empty,
}

/// Returns the remaining suffix to show inline inside the address bar when `typed` is a
/// case-insensitive prefix of `candidate_url` (or of the URL without scheme / `www.`).
/// Multi-word inputs (containing whitespace) are never autocompleted.
pub fn compute_inline_autocomplete(typed: &str, candidate_url: &str) -> Option<String> {
    if typed.is_empty() || typed.chars().any(char::is_whitespace) {
        return None;
    }
    let typed_lower = typed.to_lowercase();
    let cand = candidate_url.trim();
    if cand.is_empty() {
        return None;
    }

    let without_scheme = cand
        .strip_prefix("https://")
        .or_else(|| cand.strip_prefix("http://"))
        .unwrap_or(cand);
    let without_www = without_scheme
        .strip_prefix("www.")
        .unwrap_or(without_scheme);

    for raw in [cand, without_scheme, without_www] {
        // Strip a lone trailing slash on a bare host (`example.com/` -> `example.com`).
        let normalized = match raw.strip_suffix('/') {
            Some(stripped)
                if !stripped.contains('/')
                    || (stripped.starts_with("https://")
                        && !stripped["https://".len()..].contains('/'))
                    || (stripped.starts_with("http://")
                        && !stripped["http://".len()..].contains('/')) =>
            {
                stripped
            }
            _ => raw,
        };
        if let Some(rest) = strip_prefix_case_insensitive(normalized, &typed_lower)
            && !rest.is_empty()
        {
            return Some(rest.to_string());
        }
    }
    None
}

fn strip_prefix_case_insensitive<'a>(haystack: &'a str, lower_prefix: &str) -> Option<&'a str> {
    let mut h_idx = 0;
    let mut p_chars = lower_prefix.chars();
    let mut next_p = p_chars.next()?;
    for (byte_idx, ch) in haystack.char_indices() {
        let mut ch_lower = ch.to_lowercase();
        for lc in ch_lower.by_ref() {
            if lc != next_p {
                return None;
            }
            match p_chars.next() {
                Some(np) => next_p = np,
                None => {
                    h_idx = byte_idx + ch.len_utf8();
                    return Some(&haystack[h_idx..]);
                }
            }
        }
    }
    let _ = h_idx;
    None
}

/// Returns `true` if the input starts with the internal `simple:` scheme
/// (ignoring surrounding whitespace and ASCII control characters, case-insensitively).
pub fn is_simple_scheme(raw: &str) -> bool {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect();
    let bytes = cleaned.as_bytes();
    bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"simple:")
}

/// Returns `true` for dangerous script schemes (`javascript:`, `vbscript:`) that must never
/// execute from the address field or stored/popup URLs.
pub fn is_dangerous_scheme(raw: &str) -> bool {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    lower.starts_with("javascript:") || lower.starts_with("vbscript:")
}

/// Validates a stream URL intended for libmpv:
/// must be `http://` or `https://` with a non-empty valid host (and optional valid port),
/// with no whitespace, control characters, or backslashes in the authority.
pub fn validate_mpv_stream_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Tom videoadress.".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("Ogiltig videoadress (innehåller blanksteg eller kontrolltecken).".to_string());
    }

    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("Endast http:// och https:// tillåts för videoströmmar.".to_string());
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("Endast http:// och https:// tillåts för videoströmmar.".to_string());
    }

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('\\') {
        return Err("Videoadressen saknar giltig värd.".to_string());
    }

    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return Err("Videoadressen saknar giltig värd.".to_string());
    }

    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ip_str, tail)) = after_open.split_once(']') else {
            return Err("Ogiltig IPv6-värd i videoadressen.".to_string());
        };
        if !tail.is_empty() {
            let Some(port_str) = tail.strip_prefix(':') else {
                return Err("Ogiltig port i videoadressen.".to_string());
            };
            if !is_valid_port(port_str) {
                return Err("Ogiltig port i videoadressen.".to_string());
            }
        }
        if ip_str.parse::<Ipv6Addr>().is_err() {
            return Err("Ogiltig IPv6-värd i videoadressen.".to_string());
        }
    } else {
        let host = if let Some((h, port_str)) = host_port.rsplit_once(':') {
            if !is_valid_port(port_str) {
                return Err("Ogiltig port i videoadressen.".to_string());
            }
            h
        } else {
            host_port
        };
        let host_lower = host.to_ascii_lowercase();
        let valid_host = host.parse::<Ipv4Addr>().is_ok()
            || is_valid_hostname(host_lower.trim_end_matches('.'));
        if host.is_empty() || !valid_host {
            return Err("Videoadressen saknar giltig värd.".to_string());
        }
    }

    Ok(trimmed.to_string())
}

/// Resolve raw address bar input into either a URL, internal page, search, or blocked action,
/// using the default Google search engine.
#[cfg_attr(not(test), allow(dead_code))]
pub fn resolve_address(raw: &str) -> AddressAction {
    resolve_address_with_search(raw, "https://www.google.com/search?q=%s")
}

/// Resolve raw address bar input using the given search engine template (`https://...%s`).
pub fn resolve_address_with_search(raw: &str, search_template: &str) -> AddressAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return AddressAction::Empty;
    }

    // Never execute javascript: (or vbscript:) from the address field, even with control chars/mixed case.
    if is_dangerous_scheme(trimmed) {
        return AddressAction::Blocked;
    }

    let lower = trimmed.to_ascii_lowercase();

    // Internal SimpleBrowser pages (only allowed from user address bar / internal UI).
    if lower == "simple://video" || lower.starts_with("simple://video?") {
        let query = trimmed
            .split_once('?')
            .map(|(_, q)| q.trim())
            .filter(|q| !q.is_empty());
        let stream_url = match query {
            None => None,
            Some(q) => match validate_mpv_stream_url(q) {
                Ok(valid) => Some(valid),
                Err(_) => return AddressAction::Blocked,
            },
        };
        return AddressAction::Video {
            display_url: trimmed.to_string(),
            stream_url,
        };
    }
    if lower == "simple://newtab" {
        return AddressAction::NewTab;
    }
    if lower == "simple://historik" {
        return AddressAction::History;
    }
    if lower == "simple://bokmarken" {
        return AddressAction::Bookmarks;
    }
    if lower == "simple://installningar" {
        return AddressAction::Settings;
    }
    if lower == "simple://nedladdningar" {
        return AddressAction::Downloads;
    }
    if is_simple_scheme(trimmed) {
        return AddressAction::Blocked;
    }

    // Explicit allowed schemes.
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("about:")
    {
        return AddressAction::Web(trimmed.to_string());
    }

    // Other explicit `scheme://...` URLs (without whitespace) are treated as URLs, except blocked ones above.
    if !trimmed.chars().any(char::is_whitespace)
        && let Some((scheme, rest)) = trimmed.split_once("://")
        && !scheme.is_empty()
        && !rest.is_empty()
        && is_valid_scheme(scheme)
    {
        return AddressAction::Web(trimmed.to_string());
    }

    // No whitespace -> check if it looks like a URL (localhost, IP, host:port, or domain).
    if !trimmed.chars().any(char::is_whitespace)
        && let Some(scheme) = infer_scheme_for_url_like(trimmed)
    {
        return AddressAction::Web(format!("{scheme}://{trimmed}"));
    }

    // Everything else -> configured search engine with proper percent-encoding.
    AddressAction::Web(search_url_from_template(search_template, trimmed))
}

pub fn search_url_from_template(template: &str, query: &str) -> String {
    let trimmed = template.trim();
    let encoded = encode_query_component(query);
    if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        && trimmed.contains("%s")
        && !trimmed
            .chars()
            .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        trimmed.replace("%s", &encoded)
    } else {
        google_search_url(query)
    }
}

pub fn google_search_url(query: &str) -> String {
    format!(
        "https://www.google.com/search?q={}",
        encode_query_component(query)
    )
}

/// RFC 3986 percent-encoding suitable for URL query values.
pub fn encode_query_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Produce a short fallback tab title from a URL before the document title arrives.
pub fn fallback_title_from_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return "Ny flik".to_string();
    }
    if trimmed.eq_ignore_ascii_case("simple://historik") {
        return "Historik".to_string();
    }
    if trimmed.eq_ignore_ascii_case("simple://bokmarken") {
        return "Bokmärken".to_string();
    }
    if trimmed.eq_ignore_ascii_case("simple://installningar") {
        return "Inställningar".to_string();
    }
    if trimmed.eq_ignore_ascii_case("simple://nedladdningar") {
        return "Nedladdningar".to_string();
    }
    if trimmed.eq_ignore_ascii_case("simple://video")
        || trimmed
            .to_ascii_lowercase()
            .starts_with("simple://video?")
    {
        return "Video".to_string();
    }
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    if authority.is_empty() {
        trimmed.to_string()
    } else {
        authority.to_string()
    }
}

/// Returns `true` if `url` has `http://` or `https://` scheme and contains userinfo (`user@` / `user:pass@`)
/// in its authority component.
pub fn has_url_userinfo(url: &str) -> bool {
    let trimmed = url.trim();
    let Some((_, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

/// Extracts canonical `scheme://host_port/path` for `http://`/`https://` URLs, ignoring `?query`
/// and `#fragment` and normalizing an empty path to `"/"`. Used to detect pushState path changes.
pub fn url_origin_and_path(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = if scheme_raw.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme_raw.eq_ignore_ascii_case("http") {
        "http"
    } else {
        return None;
    };
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() {
        return None;
    }
    let tail = &rest[auth_end..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..path_end];
    let normalized_path = if path.is_empty() { "/" } else { path };
    Some(format!(
        "{scheme}://{}{normalized_path}",
        authority.to_ascii_lowercase()
    ))
}

fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn infer_scheme_for_url_like(input: &str) -> Option<&'static str> {
    let authority = input.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }

    // Strip optional userinfo (`user@host`).
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }

    // Bracketed IPv6 literal, e.g. `[::1]` or `[::1]:8080`.
    if let Some(after_open) = host_port.strip_prefix('[') {
        let (ip_str, rest) = after_open.split_once(']')?;
        if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            if !is_valid_port(port_str) {
                return None;
            }
        }
        let ipv6: Ipv6Addr = ip_str.parse().ok()?;
        return Some(if is_private_ipv6(ipv6) { "http" } else { "https" });
    }

    let (host, has_port) = if let Some((h, port_str)) = host_port.rsplit_once(':') {
        if !is_valid_port(port_str) {
            return None;
        }
        (h, true)
    } else {
        (host_port, false)
    };

    if host.is_empty() {
        return None;
    }

    let host_lower = host.to_ascii_lowercase();

    // localhost or *.localhost -> http
    if host_lower == "localhost" || host_lower.ends_with(".localhost") {
        return Some("http");
    }

    // IPv4 address -> http for private/loopback/link-local, https for public.
    if let Ok(ipv4) = host.parse::<Ipv4Addr>() {
        return Some(if is_private_ipv4(ipv4) { "http" } else { "https" });
    }

    // Explicit valid port on a valid hostname label(s), e.g. `myserver:8080` or `example.com:8443`.
    if has_port && is_valid_hostname(&host_lower) {
        if host_lower.ends_with(".local") {
            return Some("http");
        }
        return Some("https");
    }

    // Domain-like text: must contain at least one dot, valid labels, and a plausible TLD.
    if host_lower.contains('.') && is_domain_like(&host_lower) {
        if host_lower.ends_with(".local") {
            return Some("http");
        }
        return Some("https");
    }

    None
}

fn is_valid_port(port_str: &str) -> bool {
    !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
        && port_str.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.split('.').all(is_valid_label)
}

fn is_domain_like(host: &str) -> bool {
    if !is_valid_hostname(host) {
        return false;
    }
    let Some(tld) = host.rsplit('.').next() else {
        return false;
    };
    // TLD must be at least 2 ASCII letters (rejects `3.14`, `v1.2`) or punycode `xn--...`.
    (tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()))
        || (tld.starts_with("xn--") && tld.len() > 4)
}

fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        // Shared address space (CGNAT 100.64.0.0/10)
        || (a == 100 && (64..=127).contains(&b))
}

fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        // Unique Local Address (fc00::/7)
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local (fe80::/10)
        || (seg0 & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_explicit_schemes() {
        assert_eq!(
            resolve_address("https://example.com/path?a=1"),
            AddressAction::Web("https://example.com/path?a=1".into())
        );
        assert_eq!(
            resolve_address("http://example.com"),
            AddressAction::Web("http://example.com".into())
        );
        assert_eq!(
            resolve_address("about:blank"),
            AddressAction::Web("about:blank".into())
        );
        assert_eq!(
            resolve_address("file:///C:/test.html"),
            AddressAction::Web("file:///C:/test.html".into())
        );
    }

    #[test]
    fn resolves_internal_pages() {
        assert_eq!(
            resolve_address("simple://video"),
            AddressAction::Video {
                display_url: "simple://video".into(),
                stream_url: None,
            }
        );
        assert_eq!(
            resolve_address("simple://video?https://example.com/stream.m3u8"),
            AddressAction::Video {
                display_url: "simple://video?https://example.com/stream.m3u8".into(),
                stream_url: Some("https://example.com/stream.m3u8".into()),
            }
        );
        assert_eq!(resolve_address("simple://newtab"), AddressAction::NewTab);
        assert_eq!(resolve_address("simple://historik"), AddressAction::History);
        assert_eq!(
            resolve_address("SIMPLE://BOKMARKEN"),
            AddressAction::Bookmarks
        );
        assert_eq!(
            resolve_address("simple://installningar"),
            AddressAction::Settings
        );
        assert_eq!(
            resolve_address("SIMPLE://NEDLADDNINGAR"),
            AddressAction::Downloads
        );
        assert_eq!(
            resolve_address_with_search("rust lang", "https://duckduckgo.com/?q=%s"),
            AddressAction::Web("https://duckduckgo.com/?q=rust%20lang".into())
        );
        assert_eq!(
            resolve_address_with_search("rust", "http://insecure.test/?q=%s"),
            AddressAction::Web("https://www.google.com/search?q=rust".into())
        );
        assert_eq!(
            resolve_address("simple://video?\\\\attacker\\share\\a.mp4"),
            AddressAction::Blocked
        );
        assert_eq!(
            resolve_address("simple://video?file:///C:/secret.mp4"),
            AddressAction::Blocked
        );
        assert_eq!(
            resolve_address("simple://video?http://"),
            AddressAction::Blocked
        );
        assert_eq!(resolve_address("simple://unknown"), AddressAction::Blocked);
    }

    #[test]
    fn validates_mpv_stream_urls_strictly() {
        assert!(validate_mpv_stream_url("https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8").is_ok());
        assert!(validate_mpv_stream_url("http://127.0.0.1:8080/video.mp4").is_ok());
        assert!(validate_mpv_stream_url("http://localhost:8000/live.m3u8").is_ok());
        assert!(validate_mpv_stream_url("http://[::1]:8080/a.m3u8").is_ok());
        assert!(validate_mpv_stream_url("HTTPS://example.com/path?x=1").is_ok());

        // Reject UNC, local paths, non-http(s) schemes, missing host, whitespace/control chars.
        assert!(validate_mpv_stream_url("\\\\attacker\\share\\a.mp4").is_err());
        assert!(validate_mpv_stream_url("file:///C:/a.mp4").is_err());
        assert!(validate_mpv_stream_url("C:\\Users\\test\\a.mp4").is_err());
        assert!(validate_mpv_stream_url("ftp://example.com/a.mp4").is_err());
        assert!(validate_mpv_stream_url("http://").is_err());
        assert!(validate_mpv_stream_url("https:///only-path").is_err());
        assert!(validate_mpv_stream_url("https://:8080/path").is_err());
        assert!(validate_mpv_stream_url("http://a\\b/c.mp4").is_err());
        assert!(validate_mpv_stream_url("https://example.com/a b.mp4").is_err());
        assert!(validate_mpv_stream_url("https://example.com/a\nb.mp4").is_err());
    }

    #[test]
    fn detects_simple_scheme_including_obfuscation() {
        assert!(is_simple_scheme("simple://video"));
        assert!(is_simple_scheme("  SiMpLe://video?https://a.test/v.mp4"));
        assert!(is_simple_scheme("sim\tple:video"));
        assert!(!is_simple_scheme("https://simple.example.com"));
    }

    #[test]
    fn blocks_javascript_scheme() {
        assert_eq!(resolve_address("javascript:alert(1)"), AddressAction::Blocked);
        assert_eq!(
            resolve_address("   JaVaScRiPt:alert(document.cookie)"),
            AddressAction::Blocked
        );
        assert_eq!(
            resolve_address("java\tscript:alert(1)"),
            AddressAction::Blocked
        );
    }

    #[test]
    fn resolves_domains_as_https() {
        assert_eq!(
            resolve_address("example.com"),
            AddressAction::Web("https://example.com".into())
        );
        assert_eq!(
            resolve_address("en.wikipedia.org/wiki/Rust"),
            AddressAction::Web("https://en.wikipedia.org/wiki/Rust".into())
        );
        assert_eq!(
            resolve_address("example.com:8443/app"),
            AddressAction::Web("https://example.com:8443/app".into())
        );
    }

    #[test]
    fn resolves_localhost_and_private_ips_as_http() {
        assert_eq!(
            resolve_address("localhost"),
            AddressAction::Web("http://localhost".into())
        );
        assert_eq!(
            resolve_address("localhost:3000/dashboard"),
            AddressAction::Web("http://localhost:3000/dashboard".into())
        );
        assert_eq!(
            resolve_address("127.0.0.1:8080"),
            AddressAction::Web("http://127.0.0.1:8080".into())
        );
        assert_eq!(
            resolve_address("192.168.1.1"),
            AddressAction::Web("http://192.168.1.1".into())
        );
        assert_eq!(
            resolve_address("10.0.0.5/status"),
            AddressAction::Web("http://10.0.0.5/status".into())
        );
        assert_eq!(
            resolve_address("172.16.0.1"),
            AddressAction::Web("http://172.16.0.1".into())
        );
        assert_eq!(
            resolve_address("[::1]:8000"),
            AddressAction::Web("http://[::1]:8000".into())
        );
    }

    #[test]
    fn resolves_public_ip_as_https() {
        assert_eq!(
            resolve_address("1.1.1.1"),
            AddressAction::Web("https://1.1.1.1".into())
        );
        assert_eq!(
            resolve_address("8.8.8.8:443"),
            AddressAction::Web("https://8.8.8.8:443".into())
        );
    }

    #[test]
    fn resolves_host_with_port() {
        assert_eq!(
            resolve_address("mybox:8080"),
            AddressAction::Web("https://mybox:8080".into())
        );
    }

    #[test]
    fn resolves_search_queries_with_proper_encoding() {
        assert_eq!(
            resolve_address("wikipedia rust"),
            AddressAction::Web("https://www.google.com/search?q=wikipedia%20rust".into())
        );
        assert_eq!(
            resolve_address("C++ & Rust åäö"),
            AddressAction::Web(
                "https://www.google.com/search?q=C%2B%2B%20%26%20Rust%20%C3%A5%C3%A4%C3%B6".into()
            )
        );
        assert_eq!(
            resolve_address("3.14"),
            AddressAction::Web("https://www.google.com/search?q=3.14".into())
        );
        assert_eq!(
            resolve_address("v1.2"),
            AddressAction::Web("https://www.google.com/search?q=v1.2".into())
        );
        assert_eq!(
            resolve_address("rust"),
            AddressAction::Web("https://www.google.com/search?q=rust".into())
        );
        assert_eq!(resolve_address("   "), AddressAction::Empty);
    }

    #[test]
    fn detects_userinfo_and_extracts_origin_and_path() {
        assert!(has_url_userinfo("https://user:pass@example.com/path"));
        assert!(has_url_userinfo("http://alice@example.com"));
        assert!(!has_url_userinfo("https://example.com/user@domain"));
        assert!(!has_url_userinfo("https://example.com/?email=a@b.com"));

        assert_eq!(
            url_origin_and_path("https://Example.COM/a/b?x=1#top"),
            Some("https://example.com/a/b".into())
        );
        assert_eq!(
            url_origin_and_path("https://example.com#frag"),
            url_origin_and_path("https://example.com/?q=1")
        );
        assert_ne!(
            url_origin_and_path("https://example.com/page1"),
            url_origin_and_path("https://example.com/page2")
        );
    }

    #[test]
    fn computes_inline_autocomplete_suffixes() {
        assert_eq!(
            compute_inline_autocomplete("x", "https://x.com/home"),
            Some(".com/home".into())
        );
        assert_eq!(
            compute_inline_autocomplete("x.c", "https://x.com/home"),
            Some("om/home".into())
        );
        assert_eq!(
            compute_inline_autocomplete("https://x", "https://x.com/home"),
            Some(".com/home".into())
        );
        assert_eq!(
            compute_inline_autocomplete("www.ex", "https://www.example.com/"),
            Some("ample.com".into())
        );
        assert_eq!(
            compute_inline_autocomplete("hello world", "https://hello.com"),
            None
        );
        assert_eq!(
            compute_inline_autocomplete("z", "https://x.com/home"),
            None
        );
        assert_eq!(
            compute_inline_autocomplete("", "https://x.com/home"),
            None
        );
    }
}
