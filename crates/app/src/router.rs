//! Pure URL routing between native views (Twitch) and ordinary web tabs.

pub use sb_twitch::{TwitchRoute, canonical_url};

/// Destination kind chosen for a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    Native(TwitchRoute),
    Web,
}

/// Resolves `url` into either a native Twitch route or an ordinary web page.
pub fn resolve(url: &str) -> RouteTarget {
    match sb_twitch::parse_route(url) {
        Some(route) => RouteTarget::Native(route),
        None => RouteTarget::Web,
    }
}

/// Returns `true` if `url` is an `http://` or `https://` URL on `twitch.tv` or any subdomain.
///
/// Used to track the per-tab "Öppna som webbsida" override, which stays active until
/// the tab navigates away from twitch.tv.
pub fn is_twitch_domain(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = if let Some(r) = strip_prefix_ignore_case(trimmed, "https://") {
        r
    } else if let Some(r) = strip_prefix_ignore_case(trimmed, "http://") {
        r
    } else {
        return false;
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = authority
        .split_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority);
    let lower = host.to_ascii_lowercase();
    lower == "twitch.tv" || lower.ends_with(".twitch.tv")
}

/// Returns `true` if `url` is a real non-blank navigable document URL (http/https/file)
/// that lies outside `twitch.tv`, meaning a per-tab forced-web flag should be cleared.
pub fn leaves_twitch_domain(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("about:") || lower.starts_with("blob:") {
        return false;
    }
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
    {
        return !is_twitch_domain(trimmed);
    }
    false
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_twitch_native_routes() {
        assert_eq!(
            resolve("https://twitch.tv/"),
            RouteTarget::Native(TwitchRoute::Home)
        );
        assert_eq!(
            resolve("https://www.twitch.tv"),
            RouteTarget::Native(TwitchRoute::Home)
        );
        assert_eq!(
            resolve("http://m.twitch.tv/Shroud"),
            RouteTarget::Native(TwitchRoute::Channel("shroud".into()))
        );
        assert_eq!(
            resolve("https://www.twitch.tv/search?term=rust"),
            RouteTarget::Native(TwitchRoute::Search("rust".into()))
        );
    }

    #[test]
    fn resolves_twitch_directory_routes() {
        for (url, route) in [
            ("https://www.twitch.tv/directory", TwitchRoute::Categories),
            ("https://www.twitch.tv/directory/all", TwitchRoute::AllChannels),
            ("https://www.twitch.tv/directory/following", TwitchRoute::Following),
            (
                "https://www.twitch.tv/directory/category/Just-Chatting",
                TwitchRoute::Category("just-chatting".into()),
            ),
        ] {
            assert_eq!(resolve(url), RouteTarget::Native(route), "{url}");
        }
    }

    #[test]
    fn falls_back_to_web_for_unsupported_twitch_and_other_sites() {
        for url in [
            "https://www.twitch.tv/videos",
            "https://www.twitch.tv/shroud/videos",
            "https://www.twitch.tv/shroud/clip/abc",
            "https://www.twitch.tv/settings",
            "https://www.twitch.tv/login",
            "https://www.twitch.tv/directory/game/Just%20Chatting",
            "https://clips.twitch.tv/SomeClip",
            "https://example.com/",
            "https://evil-twitch.tv/shroud",
            "file:///C:/test.html",
            "about:blank",
        ] {
            assert_eq!(resolve(url), RouteTarget::Web, "expected Web for {url}");
        }
    }

    #[test]
    fn identifies_twitch_domains_and_leaving_twitch() {
        assert!(is_twitch_domain("https://twitch.tv/shroud"));
        assert!(is_twitch_domain("https://www.twitch.tv/videos"));
        assert!(is_twitch_domain("https://id.twitch.tv/oauth2/authorize"));
        assert!(is_twitch_domain("http://m.twitch.tv/"));
        assert!(!is_twitch_domain("https://not-twitch.tv/"));
        assert!(!is_twitch_domain("https://twitch.tv.evil.com/"));
        assert!(!is_twitch_domain("https://example.com/twitch.tv"));

        assert!(!leaves_twitch_domain("about:blank"));
        assert!(!leaves_twitch_domain(""));
        assert!(!leaves_twitch_domain("https://www.twitch.tv/login"));
        assert!(!leaves_twitch_domain("https://id.twitch.tv/login"));
        assert!(leaves_twitch_domain("https://example.com/"));
        assert!(leaves_twitch_domain("file:///C:/local.html"));
    }
}
