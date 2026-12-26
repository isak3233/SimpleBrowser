//! Pure URL routing for native Twitch pages.

/// Routes handled natively by the Twitch module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchRoute {
    Home,
    Channel(String),
    Search(String),
    Following,
    Categories,
    AllChannels,
    Category(String),
}

/// Top-level Twitch paths that are not user channels.
const RESERVED_NAMES: &[&str] = &[
    "about",
    "activate",
    "advertise",
    "annual-recap",
    "bits",
    "blog",
    "broadcast",
    "categories",
    "clip",
    "clips",
    "collections",
    "communities",
    "creatorcamp",
    "dashboard",
    "developers",
    "directory",
    "downloads",
    "drops",
    "embed",
    "events",
    "extensions",
    "following",
    "friends",
    "gift",
    "help",
    "inventory",
    "jobs",
    "legal",
    "login",
    "logout",
    "manager",
    "messages",
    "moderator",
    "music",
    "p",
    "partners",
    "payments",
    "popout",
    "press",
    "prime",
    "privacy",
    "products",
    "redeem",
    "safety",
    "search",
    "security",
    "settings",
    "signup",
    "social",
    "squad",
    "store",
    "stories",
    "streams",
    "subscriptions",
    "support",
    "tags",
    "team",
    "terms",
    "tickets",
    "turbo",
    "twitchcon",
    "u",
    "user",
    "videos",
    "wallet",
    "watch",
    "whispers",
    "year",
];

/// Parses a URL into a native [`TwitchRoute`], or returns `None` if it should
/// fall back to an ordinary web tab.
///
/// Accepts `http` and `https` URLs on `twitch.tv`, `www.twitch.tv`, and
/// `m.twitch.tv` only.
pub fn parse_route(url: &str) -> Option<TwitchRoute> {
    let trimmed = url.trim();
    let (scheme, rest) = if let Some(r) = strip_ascii_prefix_ignore_case(trimmed, "https://") {
        ("https", r)
    } else {
        let r = strip_ascii_prefix_ignore_case(trimmed, "http://")?;
        ("http", r)
    };

    // Strip fragment first.
    let without_frag = rest.split('#').next().unwrap_or(rest);

    // Split authority from path/query.
    let auth_end = without_frag
        .find(['/', '?'])
        .unwrap_or(without_frag.len());
    let authority = &without_frag[..auth_end];
    let path_and_query = &without_frag[auth_end..];

    // Reject userinfo (`user:pass@host`) or empty authority.
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    // Handle optional default port only (:443 for https, :80 for http).
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            let ok_port = (scheme == "https" && port == "443")
                || (scheme == "http" && port == "80");
            if !ok_port {
                return None;
            }
            h
        }
        None => authority,
    };

    if !is_twitch_host(host) {
        return None;
    }

    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };

    // Home: empty path or "/"
    if path.is_empty() || path == "/" {
        return Some(TwitchRoute::Home);
    }

    // Must start with '/'. Strip a single trailing '/' if present.
    let rel = path.strip_prefix('/')?;
    let rel = rel.strip_suffix('/').unwrap_or(rel);
    if rel.is_empty() {
        return None;
    }

    let mut segments = rel.split('/');
    let first = segments.next()?;
    let second = segments.next();
    let third = segments.next();
    let fourth = segments.next();

    // Directory routes:
    // - `/directory` -> Categories
    // - `/directory/all` -> AllChannels
    // - `/directory/following` or `/directory/following/live` -> Following
    // - `/directory/category/<slug>` -> Category(slug)
    // Other `/directory/...` paths (such as `/directory/game/<name>`) stay web.
    if first.eq_ignore_ascii_case("directory") {
        if fourth.is_some() {
            return None;
        }
        return match (second, third) {
            (None, None) => Some(TwitchRoute::Categories),
            (Some(s1), None) if s1.eq_ignore_ascii_case("all") => Some(TwitchRoute::AllChannels),
            (Some(s1), None) if s1.eq_ignore_ascii_case("following") => {
                Some(TwitchRoute::Following)
            }
            (Some(s1), Some(s2))
                if s1.eq_ignore_ascii_case("following") && s2.eq_ignore_ascii_case("live") =>
            {
                Some(TwitchRoute::Following)
            }
            (Some(s1), Some(slug))
                if s1.eq_ignore_ascii_case("category") && is_valid_category_slug(slug) =>
            {
                Some(TwitchRoute::Category(slug.to_ascii_lowercase()))
            }
            _ => None,
        };
    }

    // All other native routes are a single path segment (no nested '/').
    if second.is_some() {
        return None;
    }

    // `/search?term=x`
    if first.eq_ignore_ascii_case("search") {
        let q = query?;
        let term = extract_query_param(q, "term")?;
        let trimmed_term = term.trim();
        if trimmed_term.is_empty() {
            return None;
        }
        return Some(TwitchRoute::Search(trimmed_term.to_string()));
    }

    // Channel name: 3..=25 chars [a-z0-9_] (lowercased), not reserved.
    if !is_valid_channel_login(first) {
        return None;
    }
    let login = first.to_ascii_lowercase();
    if is_reserved_name(&login) {
        return None;
    }

    Some(TwitchRoute::Channel(login))
}

/// Returns the canonical `https://www.twitch.tv/...` URL for a [`TwitchRoute`].
pub fn canonical_url(route: &TwitchRoute) -> String {
    match route {
        TwitchRoute::Home => "https://www.twitch.tv/".to_string(),
        TwitchRoute::Channel(login) => {
            format!("https://www.twitch.tv/{}", login.to_ascii_lowercase())
        }
        TwitchRoute::Search(term) => {
            format!("https://www.twitch.tv/search?term={}", percent_encode(term))
        }
        TwitchRoute::Following => "https://www.twitch.tv/directory/following".to_string(),
        TwitchRoute::Categories => "https://www.twitch.tv/directory".to_string(),
        TwitchRoute::AllChannels => "https://www.twitch.tv/directory/all".to_string(),
        TwitchRoute::Category(slug) => {
            format!(
                "https://www.twitch.tv/directory/category/{}",
                slug.to_ascii_lowercase()
            )
        }
    }
}

/// Validates a Twitch login syntax (`3..=25` ASCII `[a-zA-Z0-9_]`).
pub(crate) fn is_valid_channel_login(s: &str) -> bool {
    let len = s.len();
    (3..=25).contains(&len)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Validates a Twitch category slug (`1..=100` ASCII `[a-zA-Z0-9_-]`, at least one alphanumeric).
pub(crate) fn is_valid_category_slug(s: &str) -> bool {
    (1..=100).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && s.bytes().any(|b| b.is_ascii_alphanumeric())
}

fn is_twitch_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("twitch.tv")
        || host.eq_ignore_ascii_case("www.twitch.tv")
        || host.eq_ignore_ascii_case("m.twitch.tv")
}

fn is_reserved_name(lower: &str) -> bool {
    RESERVED_NAMES.binary_search(&lower).is_ok()
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if k == key {
            return percent_decode_query(v);
        }
    }
    None
}

fn percent_decode_query(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = hex_val(bytes[i + 1])?;
                let lo = hex_val(bytes[i + 2])?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_names_is_sorted() {
        assert!(RESERVED_NAMES.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn parses_home_variants() {
        assert_eq!(parse_route("https://twitch.tv"), Some(TwitchRoute::Home));
        assert_eq!(parse_route("https://www.twitch.tv/"), Some(TwitchRoute::Home));
        assert_eq!(parse_route("http://m.twitch.tv/?ref=abc"), Some(TwitchRoute::Home));
        assert_eq!(parse_route("HTTPS://WWW.TWITCH.TV:443/#top"), Some(TwitchRoute::Home));
    }

    #[test]
    fn parses_channels_and_normalizes_case() {
        assert_eq!(
            parse_route("https://www.twitch.tv/Shroud"),
            Some(TwitchRoute::Channel("shroud".into()))
        );
        assert_eq!(
            parse_route("https://twitch.tv/xqc/?referrer=raid"),
            Some(TwitchRoute::Channel("xqc".into()))
        );
        assert_eq!(
            parse_route("https://m.twitch.tv/user_123"),
            Some(TwitchRoute::Channel("user_123".into()))
        );
    }

    #[test]
    fn parses_search() {
        assert_eq!(
            parse_route("https://www.twitch.tv/search?term=rust+lang"),
            Some(TwitchRoute::Search("rust lang".into()))
        );
        assert_eq!(
            parse_route("https://twitch.tv/search?foo=1&term=%C3%A5%C3%A4%C3%B6"),
            Some(TwitchRoute::Search("åäö".into()))
        );
        assert_eq!(parse_route("https://twitch.tv/search"), None);
        assert_eq!(parse_route("https://twitch.tv/search?term="), None);
        assert_eq!(parse_route("https://twitch.tv/search?term=%ZZ"), None);
    }

    #[test]
    fn parses_directory_routes() {
        assert_eq!(
            parse_route("https://www.twitch.tv/directory"),
            Some(TwitchRoute::Categories)
        );
        assert_eq!(
            parse_route("https://twitch.tv/directory/"),
            Some(TwitchRoute::Categories)
        );
        assert_eq!(
            parse_route("https://www.twitch.tv/directory/all"),
            Some(TwitchRoute::AllChannels)
        );
        assert_eq!(
            parse_route("https://www.twitch.tv/directory/all/?sort=VIEWER_COUNT"),
            Some(TwitchRoute::AllChannels)
        );
        assert_eq!(
            parse_route("https://www.twitch.tv/directory/following"),
            Some(TwitchRoute::Following)
        );
        assert_eq!(
            parse_route("https://www.twitch.tv/directory/following/live"),
            Some(TwitchRoute::Following)
        );
        assert_eq!(
            parse_route("https://m.twitch.tv/DIRECTORY/Following/Live/"),
            Some(TwitchRoute::Following)
        );
        assert_eq!(
            parse_route("https://www.twitch.tv/directory/category/Just-Chatting"),
            Some(TwitchRoute::Category("just-chatting".into()))
        );
        assert_eq!(
            parse_route("https://www.twitch.tv/directory/category/path-of-exile-2/"),
            Some(TwitchRoute::Category("path-of-exile-2".into()))
        );
    }

    #[test]
    fn rejects_reserved_nested_and_other_hosts() {
        for url in [
            "https://www.twitch.tv/directory/game/Just%20Chatting",
            "https://www.twitch.tv/directory/category",
            "https://www.twitch.tv/directory/category/",
            "https://www.twitch.tv/directory/category/just-chatting/videos",
            "https://www.twitch.tv/directory/category/---",
            "https://www.twitch.tv/directory/category/bad%20slug",
            "https://www.twitch.tv/directory/following/channels",
            "https://www.twitch.tv/directory/following/live/extra",
            "https://www.twitch.tv/directory/esports",
            "https://www.twitch.tv/videos",
            "https://www.twitch.tv/settings",
            "https://www.twitch.tv/login",
            "https://www.twitch.tv/drops",
            "https://www.twitch.tv/following",
            "https://www.twitch.tv/shroud/videos",
            "https://www.twitch.tv/shroud/clip/abc",
            "https://www.twitch.tv/ab", // too short
            "https://www.twitch.tv/abcdefghijklmnopqrstuvwxyz", // 26 chars
            "https://www.twitch.tv/bad-name",
            "https://clips.twitch.tv/SomeClip",
            "https://dashboard.twitch.tv/u/shroud",
            "https://evil-twitch.tv/shroud",
            "https://user@twitch.tv/shroud",
            "https://twitch.tv:8443/shroud",
            "ftp://twitch.tv/shroud",
            "javascript:alert(1)",
        ] {
            assert_eq!(parse_route(url), None, "expected None for {url}");
        }
    }

    #[test]
    fn canonical_urls_roundtrip() {
        let home = TwitchRoute::Home;
        assert_eq!(canonical_url(&home), "https://www.twitch.tv/");
        assert_eq!(parse_route(&canonical_url(&home)), Some(home));

        let ch = TwitchRoute::Channel("Shroud".into());
        assert_eq!(canonical_url(&ch), "https://www.twitch.tv/shroud");
        assert_eq!(
            parse_route(&canonical_url(&ch)),
            Some(TwitchRoute::Channel("shroud".into()))
        );

        let sr = TwitchRoute::Search("counter strike 2!".into());
        assert_eq!(
            canonical_url(&sr),
            "https://www.twitch.tv/search?term=counter%20strike%202%21"
        );
        assert_eq!(parse_route(&canonical_url(&sr)), Some(sr));

        let following = TwitchRoute::Following;
        assert_eq!(
            canonical_url(&following),
            "https://www.twitch.tv/directory/following"
        );
        assert_eq!(parse_route(&canonical_url(&following)), Some(following));

        let cats = TwitchRoute::Categories;
        assert_eq!(canonical_url(&cats), "https://www.twitch.tv/directory");
        assert_eq!(parse_route(&canonical_url(&cats)), Some(cats));

        let all = TwitchRoute::AllChannels;
        assert_eq!(canonical_url(&all), "https://www.twitch.tv/directory/all");
        assert_eq!(parse_route(&canonical_url(&all)), Some(all));

        let cat = TwitchRoute::Category("Just-Chatting".into());
        assert_eq!(
            canonical_url(&cat),
            "https://www.twitch.tv/directory/category/just-chatting"
        );
        assert_eq!(
            parse_route(&canonical_url(&cat)),
            Some(TwitchRoute::Category("just-chatting".into()))
        );
    }
}
