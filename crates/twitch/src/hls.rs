//! Pure HLS master playlist parser for Twitch Usher responses.

use std::collections::HashMap;

/// A playable HLS stream quality variant.
#[derive(Clone, PartialEq, Eq)]
pub struct Quality {
    pub id: String,
    pub name: String,
    pub height: u32,
    pub fps: u32,
    pub bandwidth: u64,
    pub codecs: String,
    pub url: String,
    pub is_source: bool,
    pub audio_only: bool,
}

impl std::fmt::Debug for Quality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Even the display name and group ID come from the remote playlist.
        f.debug_struct("Quality")
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("bandwidth", &self.bandwidth)
            .field("is_source", &self.is_source)
            .field("audio_only", &self.audio_only)
            .finish_non_exhaustive()
    }
}

/// A real master playlist has under a dozen variants.
const MAX_VARIANTS: usize = 32;

/// Parses a Twitch HLS master playlist and returns valid quality variants
/// sorted best-first (source first, then resolution/fps/bandwidth desc, audio-only last).
///
/// Variant URLs that are not `https://` on an allowed Twitch CDN host are dropped.
pub fn parse_master_playlist(playlist: &str) -> Vec<Quality> {
    let mut media_by_group: HashMap<String, String> = HashMap::new();
    let mut qualities: Vec<Quality> = Vec::new();
    let mut pending_stream: Option<HashMap<String, String>> = None;

    for raw_line in playlist.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_attr_list(rest);
            if let Some(group_id) = attrs.get("GROUP-ID") {
                let name = attrs
                    .get("NAME")
                    .cloned()
                    .unwrap_or_else(|| group_id.clone());
                media_by_group.insert(group_id.clone(), name);
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_stream = Some(parse_attr_list(rest));
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        // URI line following #EXT-X-STREAM-INF.
        let Some(attrs) = pending_stream.take() else {
            continue;
        };

        if qualities.len() >= MAX_VARIANTS || !is_allowed_stream_url(line) {
            continue;
        }

        let video_group = attrs.get("VIDEO").cloned().unwrap_or_default();
        let media = media_by_group.get(&video_group);

        let bandwidth = attrs
            .get("BANDWIDTH")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let (width, height) = attrs
            .get("RESOLUTION")
            .and_then(|s| parse_resolution(s))
            .unwrap_or((0, 0));

        let fps = attrs
            .get("FRAME-RATE")
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1000.0)
            .map(|v| v.round() as u32)
            .unwrap_or(0);

        let codecs = attrs.get("CODECS").cloned().unwrap_or_default();

        let audio_only = video_group.eq_ignore_ascii_case("audio_only")
            || (height == 0
                && width == 0
                && media.is_some_and(|name| name.to_ascii_lowercase().contains("audio")));

        let raw_name = media
            .map(|name| name.as_str())
            .unwrap_or_default()
            .trim();

        let is_source = !audio_only
            && (video_group.eq_ignore_ascii_case("chunked")
                || raw_name.to_ascii_lowercase().contains("source"));

        let id = if !video_group.is_empty() {
            video_group.clone()
        } else if audio_only {
            "audio_only".to_string()
        } else if height > 0 && fps > 0 {
            format!("{height}p{fps}")
        } else if height > 0 {
            format!("{height}p")
        } else {
            format!("bw_{bandwidth}")
        };

        let name = if !raw_name.is_empty() {
            raw_name.to_string()
        } else if audio_only {
            "Audio Only".to_string()
        } else if height > 0 && fps >= 50 {
            format!("{height}p{fps}")
        } else if height > 0 {
            format!("{height}p")
        } else {
            id.clone()
        };

        qualities.push(Quality {
            id,
            name,
            height,
            fps,
            bandwidth,
            codecs,
            url: line.to_string(),
            is_source,
            audio_only,
        });
    }

    // Sort best first: non-audio first, source first, height desc, fps desc, bandwidth desc.
    qualities.sort_by(|a, b| {
        a.audio_only
            .cmp(&b.audio_only)
            .then_with(|| b.is_source.cmp(&a.is_source))
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| b.fps.cmp(&a.fps))
            .then_with(|| b.bandwidth.cmp(&a.bandwidth))
    });

    qualities
}

/// Validates that a playlist variant URL is HTTPS and targets a trusted Twitch host.
pub fn is_allowed_stream_url(url: &str) -> bool {
    // No spaces, control characters, backslashes or non-ASCII: different URL
    // parsers disagree on what those mean.
    if !url.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port != "443" {
                return false;
            }
            h
        }
        None => authority,
    };

    is_allowed_twitch_stream_host(host)
}

fn is_allowed_twitch_stream_host(host: &str) -> bool {
    if host.is_empty()
        || host.contains("..")
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    // Subdomains of ttvnw.net (includes *.playlist.ttvnw.net), twitch.tv, and jtvnw.net.
    ends_with_domain(&lower, "ttvnw.net")
        || ends_with_domain(&lower, "twitch.tv")
        || ends_with_domain(&lower, "jtvnw.net")
}

fn ends_with_domain(host_lower: &str, domain: &str) -> bool {
    host_lower == domain
        || host_lower
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn parse_resolution(value: &str) -> Option<(u32, u32)> {
    let (w, h) = value.split_once(['x', 'X'])?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Parses an RFC 8216 HLS attribute-list (`KEY=VALUE,KEY2="QUOTED,VALUE"`).
pub(crate) fn parse_attr_list(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Skip leading whitespace and stray commas.
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        // Read attribute key up to '=' or ','.
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = input[key_start..i].trim();
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='

        if i >= bytes.len() {
            if !key.is_empty() {
                map.insert(key.to_ascii_uppercase(), String::new());
            }
            break;
        }

        // Quoted strings cannot contain quotes, and HLS has no escapes.
        let value = if bytes[i] == b'"' {
            let start = i + 1;
            let end = input[start..].find('"').map_or(input.len(), |n| start + n);
            // Skip to next comma if any trailing junk exists.
            i = end;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[start..end].to_string()
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim().to_string()
        };

        if !key.is_empty() {
            map.insert(key.to_ascii_uppercase(), value);
        }
    }

    map
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PLAYLIST: &str = "\
#EXTM3U
#EXT-X-TWITCH-INFO:NODE=\"video-edge-c2c4ac.arn03\",MANIFEST-NODE-TYPE=\"weaver_cluster\"
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"chunked\",NAME=\"1080p60 (source)\",AUTOSELECT=YES,DEFAULT=YES
#EXT-X-STREAM-INF:BANDWIDTH=6420000,RESOLUTION=1920x1080,CODECS=\"avc1.64002A,mp4a.40.2\",VIDEO=\"chunked\",FRAME-RATE=60.000
https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/source.m3u8
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"720p60\",NAME=\"720p60\",AUTOSELECT=YES,DEFAULT=YES
#EXT-X-STREAM-INF:BANDWIDTH=3200000,RESOLUTION=1280x720,CODECS=\"avc1.4D401F,mp4a.40.2\",VIDEO=\"720p60\",FRAME-RATE=59.940
https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/720p60.m3u8
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"480p30\",NAME=\"480p\",AUTOSELECT=YES,DEFAULT=NO
#EXT-X-STREAM-INF:BANDWIDTH=1400000,RESOLUTION=852x480,CODECS=\"avc1.4D401F,mp4a.40.2\",VIDEO=\"480p30\",FRAME-RATE=30.000
https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/480p30.m3u8
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"audio_only\",NAME=\"audio_only\",AUTOSELECT=NO,DEFAULT=NO
#EXT-X-STREAM-INF:BANDWIDTH=180000,CODECS=\"mp4a.40.2\",VIDEO=\"audio_only\"
https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/audio.m3u8
";

    #[test]
    fn parses_and_sorts_twitch_master_playlist() {
        let qs = parse_master_playlist(SAMPLE_PLAYLIST);
        assert_eq!(qs.len(), 4);

        assert_eq!(qs[0].id, "chunked");
        assert_eq!(qs[0].name, "1080p60 (source)");
        assert_eq!(qs[0].height, 1080);
        assert_eq!(qs[0].fps, 60);
        assert_eq!(qs[0].bandwidth, 6_420_000);
        assert_eq!(qs[0].codecs, "avc1.64002A,mp4a.40.2");
        assert!(qs[0].is_source);
        assert!(!qs[0].audio_only);

        assert_eq!(qs[1].id, "720p60");
        assert_eq!(qs[1].fps, 60);
        assert!(!qs[1].is_source);

        assert_eq!(qs[2].id, "480p30");
        assert_eq!(qs[2].height, 480);

        assert_eq!(qs[3].id, "audio_only");
        assert!(qs[3].audio_only);
        assert!(!qs[3].is_source);
    }

    #[test]
    fn hevc_and_av1_variants_above_1080p_are_kept() {
        let playlist = "\
#EXTM3U
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"chunked\",NAME=\"1440p60 (source)\"
#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=2560x1440,CODECS=\"hvc1.1.6.L150.90,mp4a.40.2\",VIDEO=\"chunked\",FRAME-RATE=60.000
https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/source.m3u8
#EXT-X-MEDIA:TYPE=VIDEO,GROUP-ID=\"1080p60\",NAME=\"1080p60\"
#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"av01.0.09M.08,mp4a.40.2\",VIDEO=\"1080p60\",FRAME-RATE=60.000
https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/1080p60.m3u8
";
        let qs = parse_master_playlist(playlist);
        assert_eq!(qs.len(), 2);
        assert_eq!((qs[0].height, qs[0].fps), (1440, 60));
        assert_eq!(qs[0].codecs, "hvc1.1.6.L150.90,mp4a.40.2");
        assert!(qs[0].is_source && !qs[0].audio_only);
        assert_eq!(qs[1].codecs, "av01.0.09M.08,mp4a.40.2");
        assert!(!qs[1].audio_only);
    }

    #[test]
    fn drops_untrusted_or_http_urls() {
        let playlist = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,VIDEO=\"chunked\"
http://video-weaver.arn03.hls.ttvnw.net/insecure.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1280x720,VIDEO=\"720p\"
https://evil.example.com/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,VIDEO=\"720p2\"
https://notttvnw.net/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,VIDEO=\"720p3\"
https://user@video-weaver.hls.ttvnw.net/720.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1500000,RESOLUTION=852x480,VIDEO=\"480p\"
https://edge.playlist.ttvnw.net/ok.m3u8
";
        let qs = parse_master_playlist(playlist);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].id, "480p");
        assert_eq!(qs[0].url, "https://edge.playlist.ttvnw.net/ok.m3u8");
    }

    #[test]
    fn tolerates_malformed_input() {
        let garbage = "\
#EXT-X-STREAM-INF:BANDWIDTH=notanumber,RESOLUTION=bad,FRAME-RATE=NaN,CODECS=\"unterminated
https://video-weaver.hls.ttvnw.net/x.m3u8
#EXT-X-MEDIA:===,,,\"\"\"
https://orphan.ttvnw.net/no-stream-inf.m3u8
";
        let qs = parse_master_playlist(garbage);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].bandwidth, 0);
        assert_eq!(qs[0].height, 0);
        assert_eq!(qs[0].fps, 0);
    }

    #[test]
    fn hostile_attributes_do_not_panic() {
        let attrs = parse_attr_list("NAME=\"\\é€\",A=\"x,y\"junk,B=\",C");
        assert_eq!(attrs["NAME"], "\\é€");
        assert_eq!(attrs["A"], "x,y");
        assert_eq!(attrs["B"], ",C");
        for input in ["=", "\"", "A=", "A=\"", "é=é,=\"\\", ",,,"] {
            parse_attr_list(input);
        }
    }

    #[test]
    fn url_host_allowlist_checks() {
        assert!(is_allowed_stream_url("https://video-weaver.arn03.hls.ttvnw.net/a.m3u8"));
        assert!(is_allowed_stream_url("https://usher.ttvnw.net/a.m3u8"));
        assert!(is_allowed_stream_url("https://foo.playlist.ttvnw.net/a.m3u8"));
        assert!(is_allowed_stream_url("https://edge.jtvnw.net/a.m3u8"));
        assert!(is_allowed_stream_url("https://video.twitch.tv/a.m3u8"));
        assert!(!is_allowed_stream_url("http://usher.ttvnw.net/a.m3u8"));
        assert!(!is_allowed_stream_url("https://evil-ttvnw.net/a.m3u8"));
        assert!(!is_allowed_stream_url("https://ttvnw.net.evil.com/a.m3u8"));
        assert!(!is_allowed_stream_url("https://usher.ttvnw.net:8443/a.m3u8"));
        assert!(!is_allowed_stream_url("https://evil.com\\.ttvnw.net/a.m3u8"));
        assert!(!is_allowed_stream_url("https://evil.com%2f.ttvnw.net/a.m3u8"));
        assert!(!is_allowed_stream_url("https://usher.ttvnw.net/a b.m3u8"));
    }
}
