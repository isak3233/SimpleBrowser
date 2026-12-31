//! Local loopback HLS ad-filtering proxy and deterministic playlist stitcher.
//!
//! When Twitch stitches server-side ads (`SSAI`) into a live channel's media playlist,
//! `mpv` reads from a per-tab `127.0.0.1` playlist route instead of directly from Twitch.
//! Every ad segment is stripped before `mpv` ever sees it, and the proxy seamlessly rotates
//! through anonymous backup player profiles (`embed`, `popout`, `frontpage`, `thunderdome`,
//! `autoplay`, `site`) while keeping `MEDIA-SEQUENCE` monotonic and inserting
//! `#EXT-X-DISCONTINUITY` markers across upstream switches.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::client::{BackupPlayerType, TwitchClient, next_random_u32};
use crate::hls::{Quality, is_allowed_stream_url, parse_attr_list};
use crate::http;
use crate::media_playlist::{Content, MAX_BYTES, MediaPlaylist, parse_media_playlist};

const MAIN_SOURCE_ID: u64 = 0;
const STITCH_WINDOW_CAP: usize = 6;
const SEEN_URI_CAP: usize = 96;
const MAX_BACKUP_OPENS_PER_BREAK: u32 = 60;
const PROBES_PER_REQUEST: usize = BackupPlayerType::ALL.len();
const CLEAN_TAIL_FOR_RETURN: usize = 4;
const MAIN_CLEAN_POLLS_TO_RETURN: u8 = 2;
const MAIN_POLL_INTERVAL: Duration = Duration::from_secs(2);
const UPSTREAM_TIMEOUT: Duration = Duration::from_millis(1500);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(3);
const HOLD_CLEAN_WINDOW_MAX: Duration = Duration::from_secs(18);
const MAX_REQUEST_LINE: usize = 4096;

/// One clean live HLS segment retained inside [`PlaylistStitcher`]'s sliding window.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StitchedSegment {
    uri: String,
    /// `#EXT-X-MAP` attributes, for fMP4 segments.
    map: Option<String>,
    duration: Duration,
    discontinuity: bool,
    source_id: u64,
}

/// Deterministic, I/O-free HLS media playlist stitcher that strips ad segments,
/// deduplicates URIs, maintains strictly monotonic `MEDIA-SEQUENCE`, and marks
/// upstream source transitions with `#EXT-X-DISCONTINUITY`.
#[derive(Debug, Default)]
pub struct PlaylistStitcher {
    window: VecDeque<StitchedSegment>,
    seen_uris: VecDeque<String>,
    media_sequence: u64,
    discontinuity_sequence: u64,
    target_duration_secs: u64,
    last_source_id: Option<u64>,
    ad_segments_stripped: u64,
}

impl PlaylistStitcher {
    pub fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(STITCH_WINDOW_CAP),
            seen_uris: VecDeque::with_capacity(SEEN_URI_CAP),
            media_sequence: 1,
            discontinuity_sequence: 0,
            target_duration_secs: 2,
            last_source_id: None,
            ad_segments_stripped: 0,
        }
    }

    pub fn ad_segments_stripped(&self) -> u64 {
        self.ad_segments_stripped
    }

    pub fn media_sequence(&self) -> u64 {
        self.media_sequence
    }

    pub fn discontinuity_sequence(&self) -> u64 {
        self.discontinuity_sequence
    }

    pub fn len(&self) -> usize {
        self.window.len()
    }

    pub fn is_empty(&self) -> bool {
        self.window.is_empty()
    }

    /// Appends only clean `Content::Live` segments from `playlist` into the output window.
    /// Returns the number of newly added segments.
    pub fn ingest_live(&mut self, source_id: u64, playlist: &MediaPlaylist<'_>) -> usize {
        self.ingest_live_with(source_id, playlist, is_allowed_stream_url)
    }

    fn ingest_live_with(
        &mut self,
        source_id: u64,
        playlist: &MediaPlaylist<'_>,
        allow_uri: fn(&str) -> bool,
    ) -> usize {
        let mut live_candidates = Vec::new();
        for seg in &playlist.segments {
            if seg.prefetch {
                continue;
            }
            if seg.content == Content::Ad {
                self.ad_segments_stripped = self.ad_segments_stripped.saturating_add(1);
                continue;
            }
            if seg.content != Content::Live || !allow_uri(seg.uri) {
                continue;
            }
            // The player fetches the init section too, so its host is held to the same rule.
            if let Some(map) = seg.map
                && !parse_attr_list(map).get("URI").is_some_and(|uri| allow_uri(uri))
            {
                continue;
            }
            live_candidates.push(seg);
        }

        if live_candidates.is_empty() {
            return 0;
        }

        let switched_source = self.last_source_id.is_some_and(|prev| prev != source_id);
        let start_idx = if switched_source && live_candidates.len() > 3 {
            // Stay near the live edge when switching upstream lines.
            live_candidates.len() - 3
        } else {
            0
        };

        let mut added = 0usize;
        let mut need_discontinuity = switched_source;
        for seg in &live_candidates[start_idx..] {
            if self.seen_uris.iter().any(|u| u == seg.uri) {
                continue;
            }
            let duration = seg
                .duration
                .filter(|d| !d.is_zero())
                .unwrap_or_else(|| playlist.target_duration.unwrap_or(Duration::from_secs(2)));
            let dur_ceil = duration.as_secs_f64().ceil().max(1.0) as u64;
            if dur_ceil > self.target_duration_secs {
                self.target_duration_secs = dur_ceil.min(10);
            }

            let disc = need_discontinuity || (added > 0 && seg.discontinuity);
            need_discontinuity = false;

            if self.window.len() == STITCH_WINDOW_CAP
                && let Some(popped) = self.window.pop_front()
            {
                self.media_sequence = self.media_sequence.saturating_add(1);
                if popped.discontinuity {
                    self.discontinuity_sequence = self.discontinuity_sequence.saturating_add(1);
                }
            }

            if self.seen_uris.len() == SEEN_URI_CAP {
                self.seen_uris.pop_front();
            }
            let uri = seg.uri.to_string();
            self.seen_uris.push_back(uri.clone());
            self.window.push_back(StitchedSegment {
                uri,
                map: seg.map.map(str::to_string),
                duration,
                discontinuity: disc,
                source_id,
            });
            added += 1;
        }

        if added > 0 {
            self.last_source_id = Some(source_id);
        }
        added
    }

    /// Renders the current sliding window as a valid HLS media playlist.
    pub fn render(&self) -> Option<String> {
        if self.window.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(self.window.len() * 192 + 128);
        // `#EXT-X-MAP` needs version 6.
        let version = if self.window.iter().any(|s| s.map.is_some()) { 6 } else { 3 };
        let _ = writeln!(out, "#EXTM3U");
        let _ = writeln!(out, "#EXT-X-VERSION:{version}");
        let _ = writeln!(out, "#EXT-X-TARGETDURATION:{}", self.target_duration_secs.max(1));
        let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{}", self.media_sequence);
        let _ = writeln!(
            out,
            "#EXT-X-DISCONTINUITY-SEQUENCE:{}",
            self.discontinuity_sequence
        );
        let mut map_in_force = None;
        for seg in &self.window {
            if seg.discontinuity {
                let _ = writeln!(out, "#EXT-X-DISCONTINUITY");
            }
            if let Some(map) = seg.map.as_deref()
                && map_in_force != Some(map)
            {
                let _ = writeln!(out, "#EXT-X-MAP:{map}");
                map_in_force = Some(map);
            }
            let _ = writeln!(out, "#EXTINF:{:.3},live", seg.duration.as_secs_f64());
            let _ = writeln!(out, "{}", seg.uri);
        }
        Some(out)
    }

    /// Renders the current window followed by `#EXT-X-ENDLIST` when a stream ends.
    pub fn render_ended(&self) -> String {
        let mut out = self
            .render()
            .unwrap_or_else(|| "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n".to_string());
        out.push_str("#EXT-X-ENDLIST\n");
        out
    }
}

/// Snapshot of a proxied stream's ad-blocking state (URL-free, safe to log or dump).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyDiagnostics {
    pub in_break: bool,
    pub active_profile: Option<&'static str>,
    pub ad_breaks: u64,
    pub switches: u64,
    pub backup_opens: u64,
    pub ad_segments_stripped: u64,
    pub fallback_active: bool,
}

#[derive(Debug)]
struct ActiveBackup {
    profile: BackupPlayerType,
    url: String,
    source_id: u64,
    opened_at: Instant,
}

type LogSink = Arc<dyn Fn(String) + Send + Sync>;

trait ProxyBackend: Send + Sync {
    fn fetch_playlist(&self, url: &str) -> Result<String, ()>;
    fn open_backup(
        &self,
        client: &TwitchClient,
        login: &str,
        quality_id: &str,
        profile: BackupPlayerType,
    ) -> Result<(String, String), ()>;
    fn allow_uri(&self, uri: &str) -> bool;
}

struct LiveBackend;

impl ProxyBackend for LiveBackend {
    fn fetch_playlist(&self, url: &str) -> Result<String, ()> {
        if !is_allowed_stream_url(url) {
            return Err(());
        }
        fetch_playlist_text(url)
    }

    fn open_backup(
        &self,
        client: &TwitchClient,
        login: &str,
        quality_id: &str,
        profile: BackupPlayerType,
    ) -> Result<(String, String), ()> {
        let playback = client.playback_backup(login, profile).map_err(|_| ())?;
        let quality = select_backup_quality(&playback.qualities, quality_id).ok_or(())?;
        let body = fetch_playlist_text(&quality.url)?;
        Ok((quality.url.clone(), body))
    }

    fn allow_uri(&self, uri: &str) -> bool {
        is_allowed_stream_url(uri)
    }
}

fn fetch_playlist_text(url: &str) -> Result<String, ()> {
    let response = http::agent()
        .get(url)
        .config()
        .timeout_global(Some(UPSTREAM_TIMEOUT))
        .build()
        .call()
        .map_err(|_| ())?;
    if response.status().as_u16() != 200 {
        return Err(());
    }
    let bytes = http::read_limited_body(response.into_body(), MAX_BYTES).map_err(|_| ())?;
    String::from_utf8(bytes).map_err(|_| ())
}

/// Picks the closest non-audio variant matching `quality_id` (falling back to the best
/// available video variant when `autoplay` / `thunderdome` omit source/1080p).
pub fn select_backup_quality<'a>(qualities: &'a [Quality], quality_id: &str) -> Option<&'a Quality> {
    if qualities.is_empty() {
        return None;
    }
    if let Some(exact) = qualities
        .iter()
        .find(|q| q.id.eq_ignore_ascii_case(quality_id))
    {
        return Some(exact);
    }
    let want_audio = quality_id.eq_ignore_ascii_case("audio_only");
    if want_audio
        && let Some(audio) = qualities.iter().find(|q| q.audio_only)
    {
        return Some(audio);
    }
    // Prefer best non-audio video variant (qualities are sorted best-first).
    qualities
        .iter()
        .find(|q| !q.audio_only)
        .or_else(|| qualities.first())
}

#[derive(Default)]
struct StreamFake {
    main_ad_until: Option<Instant>,
    backup_clean_for: Option<Duration>,
}

struct StreamProxyState {
    client: TwitchClient,
    login: String,
    quality_id: String,
    main_url: String,
    in_break: bool,
    break_started: Option<Instant>,
    last_clean_segment_at: Option<Instant>,
    last_main_poll: Option<Instant>,
    main_clean_polls: u8,
    active_backup: Option<ActiveBackup>,
    profile_cursor: usize,
    opens_in_break: u32,
    next_source_id: u64,
    fallback_active: bool,
    stitcher: PlaylistStitcher,
    ad_breaks: u64,
    switches: u64,
    backup_opens: u64,
    log: Option<LogSink>,
    fake: StreamFake,
    backend: Arc<dyn ProxyBackend>,
}

impl StreamProxyState {
    fn log_line(&self, msg: String) {
        if let Some(sink) = &self.log {
            sink(msg);
        }
    }

    fn diagnostics(&self) -> ProxyDiagnostics {
        ProxyDiagnostics {
            in_break: self.in_break,
            active_profile: self.active_backup.as_ref().map(|b| b.profile.label()),
            ad_breaks: self.ad_breaks,
            switches: self.switches,
            backup_opens: self.backup_opens,
            ad_segments_stripped: self.stitcher.ad_segments_stripped(),
            fallback_active: self.fallback_active,
        }
    }

    fn ingest_allowed(&mut self, source_id: u64, playlist: &MediaPlaylist<'_>) -> usize {
        if self.backend.allow_uri("https://video-weaver.hls.ttvnw.net/a.ts") {
            self.stitcher.ingest_live(source_id, playlist)
        } else {
            self.stitcher.ingest_live_with(source_id, playlist, |_| true)
        }
    }

    fn serve_playlist(&mut self) -> Result<String, ()> {
        let now = Instant::now();
        let backend = Arc::clone(&self.backend);

        // 1. Not currently in an ad break: poll main playlist directly.
        if !self.in_break {
            let body = backend.fetch_playlist(&self.main_url)?;
            let list = parse_media_playlist(&body).map_err(|_| ())?;
            self.last_main_poll = Some(now);
            if list.end_list {
                return Ok(self.stitcher.render_ended());
            }
            let report = list.report();
            let fake_ad = self
                .fake
                .main_ad_until
                .is_some_and(|until| now < until);
            if !fake_ad && report.edge == Content::Live && !list.has_any_ad() {
                if self.ingest_allowed(MAIN_SOURCE_ID, &list) > 0 {
                    self.last_clean_segment_at = Some(now);
                }
                self.fallback_active = false;
                return self.stitcher.render().ok_or(());
            }

            // Ad detected on main: ingest any leading clean live segments first, then switch.
            if !fake_ad && self.ingest_allowed(MAIN_SOURCE_ID, &list) > 0 {
                self.last_clean_segment_at = Some(now);
            }
            self.in_break = true;
            self.break_started = Some(now);
            self.main_clean_polls = 0;
            self.opens_in_break = 0;
            self.fallback_active = false;
            self.ad_breaks = self.ad_breaks.saturating_add(1);
            self.log_line("ad started (proxy)".to_string());

            if self.acquire_backup(now, &backend) {
                return self.stitcher.render().ok_or(());
            }
            return self.handle_no_backup(&body, now);
        }

        // 2. Currently in an ad break: check main periodically to detect break end.
        let mut latest_main_body = None;
        let should_poll_main = self
            .last_main_poll
            .is_none_or(|t| now.saturating_duration_since(t) >= MAIN_POLL_INTERVAL);
        if should_poll_main {
            self.last_main_poll = Some(now);
            if let Ok(body) = backend.fetch_playlist(&self.main_url) {
                if let Ok(list) = parse_media_playlist(&body) {
                    if list.end_list {
                        return Ok(self.stitcher.render_ended());
                    }
                    let report = list.report();
                    let fake_ad = self
                        .fake
                        .main_ad_until
                        .is_some_and(|until| now < until);
                    if !fake_ad
                        && report.edge == Content::Live
                        && report.trailing_clean_segments >= CLEAN_TAIL_FOR_RETURN
                        && !list.has_any_ad()
                    {
                        self.main_clean_polls = self.main_clean_polls.saturating_add(1);
                        if self.main_clean_polls >= MAIN_CLEAN_POLLS_TO_RETURN {
                            let elapsed = self
                                .break_started
                                .map_or(0, |s| s.elapsed().as_secs());
                            self.in_break = false;
                            self.break_started = None;
                            self.main_clean_polls = 0;
                            self.opens_in_break = 0;
                            self.active_backup = None;
                            self.fallback_active = false;
                            if self.ingest_allowed(MAIN_SOURCE_ID, &list) > 0 {
                                self.last_clean_segment_at = Some(now);
                            }
                            self.switches = self.switches.saturating_add(1);
                            self.log_line(format!("ad ended after {elapsed} s, returned to main"));
                            return self.stitcher.render().ok_or(());
                        }
                    } else {
                        self.main_clean_polls = 0;
                    }
                }
                latest_main_body = Some(body);
            }
        }

        // 3. Poll active backup line if we have one.
        if let Some(backup_url) = self.active_backup.as_ref().map(|b| b.url.clone())
            && let Some((source_id, profile, opened_at)) = self
                .active_backup
                .as_ref()
                .map(|b| (b.source_id, b.profile, b.opened_at))
        {
            let fake_dirty = self
                .fake
                .backup_clean_for
                .is_some_and(|clean| now.saturating_duration_since(opened_at) >= clean);
            if !fake_dirty
                && let Ok(body) = backend.fetch_playlist(&backup_url)
                && let Ok(list) = parse_media_playlist(&body)
                && !list.end_list
                && list.report().edge == Content::Live
                && !list.has_any_ad()
            {
                if self.ingest_allowed(source_id, &list) > 0 {
                    self.last_clean_segment_at = Some(now);
                }
                self.fallback_active = false;
                return self.stitcher.render().ok_or(());
            }
            let clean_s = now.saturating_duration_since(opened_at).as_secs();
            self.log_line(format!(
                "backup {} rotated after {clean_s} s",
                profile.label()
            ));
            self.active_backup = None;
            self.profile_cursor = (self.profile_cursor + 1) % BackupPlayerType::ALL.len();
        }

        // 4. Acquire a fresh clean backup immediately.
        if self.acquire_backup(now, &backend) {
            return self.stitcher.render().ok_or(());
        }

        // 5. No clean backup right now: hold last clean playlist briefly before fallback.
        let fallback_body = latest_main_body.unwrap_or_default();
        self.handle_no_backup(&fallback_body, now)
    }

    fn acquire_backup(&mut self, now: Instant, backend: &Arc<dyn ProxyBackend>) -> bool {
        if self.opens_in_break >= MAX_BACKUP_OPENS_PER_BREAK {
            return false;
        }
        let total_profiles = BackupPlayerType::ALL.len();
        let probes = PROBES_PER_REQUEST
            .min(total_profiles)
            .min((MAX_BACKUP_OPENS_PER_BREAK - self.opens_in_break) as usize);

        for offset in 0..probes {
            let idx = (self.profile_cursor + offset) % total_profiles;
            let profile = BackupPlayerType::ALL[idx];
            self.opens_in_break = self.opens_in_break.saturating_add(1);
            self.backup_opens = self.backup_opens.saturating_add(1);

            let Ok((url, body)) =
                backend.open_backup(&self.client, &self.login, &self.quality_id, profile)
            else {
                continue;
            };
            let Ok(list) = parse_media_playlist(&body) else {
                continue;
            };
            if list.end_list {
                continue;
            }
            let report = list.report();
            if report.edge != Content::Live || list.has_any_ad() {
                continue;
            }
            let source_id = self.next_source_id;
            self.next_source_id = self.next_source_id.saturating_add(1);
            let added = self.ingest_allowed(source_id, &list);
            if added == 0 && self.stitcher.is_empty() {
                continue;
            }
            if added > 0 {
                self.last_clean_segment_at = Some(now);
            }
            self.profile_cursor = idx;
            self.active_backup = Some(ActiveBackup {
                profile,
                url,
                source_id,
                opened_at: now,
            });
            self.fallback_active = false;
            self.switches = self.switches.saturating_add(1);
            self.log_line(format!("switched to backup ({})", profile.label()));
            return true;
        }
        self.profile_cursor = (self.profile_cursor + 1) % total_profiles;
        false
    }

    fn handle_no_backup(&mut self, main_body: &str, now: Instant) -> Result<String, ()> {
        let held_for = self
            .last_clean_segment_at
            .map_or(HOLD_CLEAN_WINDOW_MAX, |t| now.saturating_duration_since(t));
        if held_for < HOLD_CLEAN_WINDOW_MAX
            && let Some(rendered) = self.stitcher.render()
        {
            return Ok(rendered);
        }
        // Last-resort passthrough only after exhausting backups for >HOLD_CLEAN_WINDOW_MAX
        // so playback cannot hang permanently.
        if !self.fallback_active {
            self.fallback_active = true;
            self.log_line("no clean backup available, temporary main fallback".to_string());
        }
        if !main_body.is_empty() {
            Ok(main_body.to_string())
        } else {
            self.backend.fetch_playlist(&self.main_url)
        }
    }
}

/// Shared loopback HTTP proxy serving filtered HLS media playlists to `mpv`.
pub struct HlsAdProxy {
    port: u16,
    stop: Arc<AtomicBool>,
    routes: Arc<Mutex<HashMap<String, Arc<Mutex<StreamProxyState>>>>>,
    accept_thread: Option<JoinHandle<()>>,
    backend: Arc<dyn ProxyBackend>,
    next_route: AtomicU64,
}

impl HlsAdProxy {
    /// Starts the loopback listener on `127.0.0.1:0`.
    pub fn start() -> Result<Self, String> {
        Self::start_with_backend(Arc::new(LiveBackend))
    }

    fn start_with_backend(backend: Arc<dyn ProxyBackend>) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("hls proxy bind failed: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("hls proxy local_addr failed: {e}"))?
            .port();
        let stop = Arc::new(AtomicBool::new(false));
        let routes: Arc<Mutex<HashMap<String, Arc<Mutex<StreamProxyState>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let stop_bg = Arc::clone(&stop);
        let routes_bg = Arc::clone(&routes);
        let accept_thread = thread::Builder::new()
            .name("sb-hls-proxy".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    // Restrict strictly to IPv4 loopback peers.
                    if !stream
                        .peer_addr()
                        .is_ok_and(|addr| addr.ip().is_loopback())
                    {
                        continue;
                    }
                    let routes_req = Arc::clone(&routes_bg);
                    let _ = thread::Builder::new()
                        .name("sb-hls-req".to_string())
                        .stack_size(256 * 1024)
                        .spawn(move || handle_client(stream, &routes_req));
                }
            })
            .map_err(|e| format!("hls proxy thread failed: {e}"))?;

        Ok(Self {
            port,
            stop,
            routes,
            accept_thread: Some(accept_thread),
            backend,
            next_route: AtomicU64::new(1),
        })
    }

    /// Registers a live stream and returns `(route_token, local_http_url)`.
    pub fn register(
        &self,
        client: TwitchClient,
        login: String,
        quality_id: String,
        main_url: String,
        log: Option<LogSink>,
    ) -> (String, String) {
        let token = format!(
            "{:08x}{:08x}{:08x}{:08x}",
            next_random_u32(),
            next_random_u32(),
            next_random_u32(),
            self.next_route.fetch_add(1, Ordering::Relaxed) as u32
        );
        let state = StreamProxyState {
            client,
            login,
            quality_id,
            main_url,
            in_break: false,
            break_started: None,
            last_clean_segment_at: None,
            last_main_poll: None,
            main_clean_polls: 0,
            active_backup: None,
            profile_cursor: 0,
            opens_in_break: 0,
            next_source_id: 1,
            fallback_active: false,
            stitcher: PlaylistStitcher::new(),
            ad_breaks: 0,
            switches: 0,
            backup_opens: 0,
            log,
            fake: StreamFake::default(),
            backend: Arc::clone(&self.backend),
        };
        let url = format!("http://127.0.0.1:{}/{token}.m3u8", self.port);
        if let Ok(mut map) = self.routes.lock() {
            map.insert(token.clone(), Arc::new(Mutex::new(state)));
        }
        (token, url)
    }

    /// Updates a registered route when quality changes or a stream is refreshed.
    pub fn update_main(&self, token: &str, quality_id: String, main_url: String) {
        let entry = self
            .routes
            .lock()
            .ok()
            .and_then(|map| map.get(token).cloned());
        if let Some(state) = entry
            && let Ok(mut st) = state.lock()
            && (st.main_url != main_url || st.quality_id != quality_id)
        {
            st.quality_id = quality_id;
            st.main_url = main_url;
            st.in_break = false;
            st.break_started = None;
            st.main_clean_polls = 0;
            st.opens_in_break = 0;
            st.active_backup = None;
            st.fallback_active = false;
            st.last_main_poll = None;
            st.stitcher = PlaylistStitcher::new();
        }
    }

    /// Removes a registered stream route immediately.
    pub fn unregister(&self, token: &str) {
        if let Ok(mut map) = self.routes.lock() {
            map.remove(token);
        }
    }

    /// Returns a URL-free snapshot of the route's ad-blocking counters.
    pub fn diagnostics(&self, token: &str) -> Option<ProxyDiagnostics> {
        let entry = self
            .routes
            .lock()
            .ok()
            .and_then(|map| map.get(token).cloned())?;
        let st = entry.lock().ok()?;
        Some(st.diagnostics())
    }

    /// Test hook: forces main to be treated as an ad until `until`.
    pub fn set_fake_ad(&self, token: &str, until: Option<Instant>) {
        let entry = self
            .routes
            .lock()
            .ok()
            .and_then(|map| map.get(token).cloned());
        if let Some(state) = entry
            && let Ok(mut st) = state.lock()
        {
            st.fake.main_ad_until = until;
        }
    }

    /// Test hook: marks every backup dirty after `clean_for`.
    pub fn set_fake_backup_clean(&self, token: &str, clean_for: Option<Duration>) {
        let entry = self
            .routes
            .lock()
            .ok()
            .and_then(|map| map.get(token).cloned());
        if let Some(state) = entry
            && let Ok(mut st) = state.lock()
        {
            st.fake.backup_clean_for = clean_for;
        }
    }

    pub fn active_routes(&self) -> usize {
        self.routes.lock().map_or(0, |m| m.len())
    }
}

impl Drop for HlsAdProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock the blocking accept() call with one local connection.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_client(
    mut stream: TcpStream,
    routes: &Mutex<HashMap<String, Arc<Mutex<StreamProxyState>>>>,
) {
    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut line = String::new();
    if reader
        .by_ref()
        .take(MAX_REQUEST_LINE as u64)
        .read_line(&mut line)
        .unwrap_or(0)
        == 0
    {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if method != "GET" && method != "HEAD" {
        write_http(&mut stream, 405, "text/plain", b"Method Not Allowed", true);
        return;
    }
    let clean_path = path.split('?').next().unwrap_or("");
    let Some(token) = clean_path
        .strip_prefix('/')
        .and_then(|s| s.strip_suffix(".m3u8"))
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        write_http(&mut stream, 404, "text/plain", b"Not Found", method == "HEAD");
        return;
    };

    // Consume remaining request headers so TCP close is clean.
    let mut hdr = String::new();
    loop {
        hdr.clear();
        if reader.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" || hdr == "\n" {
            break;
        }
    }

    let entry = routes.lock().ok().and_then(|map| map.get(token).cloned());
    let Some(entry) = entry else {
        write_http(&mut stream, 404, "text/plain", b"Not Found", method == "HEAD");
        return;
    };

    let result = match entry.lock() {
        Ok(mut state) => state.serve_playlist(),
        Err(_) => Err(()),
    };
    match result {
        Ok(body) => write_http(
            &mut stream,
            200,
            "application/vnd.apple.mpegurl",
            body.as_bytes(),
            method == "HEAD",
        ),
        Err(()) => write_http(
            &mut stream,
            502,
            "text/plain",
            b"Upstream unavailable",
            method == "HEAD",
        ),
    }
}

fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8], head: bool) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Gateway",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if !head {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn seg_url(name: &str) -> String {
        format!("https://video-weaver.arn03.hls.ttvnw.net/v1/segment/{name}.ts")
    }

    fn live_playlist(names: &[&str]) -> String {
        let mut s = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n");
        for n in names {
            let _ = writeln!(s, "#EXTINF:2.000,live\n{}", seg_url(n));
        }
        s
    }

    fn mixed_ad_playlist(live: &[&str], ads: &[&str]) -> String {
        let mut s = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n");
        for n in live {
            let _ = writeln!(s, "#EXTINF:2.000,live\n{}", seg_url(n));
        }
        if !ads.is_empty() {
            let _ = writeln!(
                s,
                "#EXT-X-DATERANGE:ID=\"stitched-ad-1\",DURATION=6,X-TV-TWITCH-AD-ROLL-TYPE=\"MIDROLL\""
            );
            for a in ads {
                let _ = writeln!(s, "#EXTINF:2.000,Amazon\n{}", seg_url(a));
            }
        }
        s
    }

    #[test]
    fn stitcher_strips_ads_dedupes_and_tracks_discontinuities() {
        let mut st = PlaylistStitcher::new();
        let s1 = live_playlist(&["m1", "m2", "m3"]);
        let p1 = parse_media_playlist(&s1).unwrap();
        assert_eq!(st.ingest_live(0, &p1), 3);
        assert_eq!(st.media_sequence(), 1);
        assert_eq!(st.discontinuity_sequence(), 0);

        // Mixed playlist: leading live segment kept, ad segments stripped.
        let s_mix = mixed_ad_playlist(&["m3", "m4"], &["ad1", "ad2"]);
        let p_mix = parse_media_playlist(&s_mix).unwrap();
        assert_eq!(st.ingest_live(0, &p_mix), 1);
        assert_eq!(st.ad_segments_stripped(), 2);
        let out = st.render().unwrap();
        assert!(out.contains("m4.ts"));
        assert!(!out.contains("ad1.ts") && !out.contains("ad2.ts"));
        assert!(!out.contains("#EXT-X-DISCONTINUITY\n"));

        // Switch to backup (source 1): inserts discontinuity and takes latest <=3 live segments.
        let s_bak = live_playlist(&["b1", "b2", "b3", "b4"]);
        let p_bak = parse_media_playlist(&s_bak).unwrap();
        assert_eq!(st.ingest_live(1, &p_bak), 3);
        let out = st.render().unwrap();
        assert!(out.contains("#EXT-X-DISCONTINUITY\n"));
        assert!(!out.contains("b1.ts"));
        assert!(out.contains("b2.ts") && out.contains("b3.ts") && out.contains("b4.ts"));
        assert_eq!(st.media_sequence(), 2); // 4 + 3 = 7 -> popped 1

        // Push more segments until discontinuity slides out the front.
        let s_bak2 = live_playlist(&["b5", "b6", "b7", "b8"]);
        let p_bak2 = parse_media_playlist(&s_bak2).unwrap();
        assert_eq!(st.ingest_live(1, &p_bak2), 4);
        assert!(st.discontinuity_sequence() >= 1);
        assert_eq!(st.media_sequence(), 6);
    }

    /// Some channels send fMP4 in every quality; without the init section nothing plays.
    #[test]
    fn stitcher_keeps_the_init_section_of_fmp4_segments() {
        let fmp4 = |map_url: &str, names: &[&str]| {
            let mut s = format!("#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-MAP:URI=\"{map_url}\"\n");
            for n in names {
                let _ = writeln!(s, "#EXTINF:2.000,live\n{}", seg_url(n));
            }
            s
        };
        let init = |n: &str| format!("https://a.j.cloudfront.hls.ttvnw.net/{n}.mp4");
        let mut st = PlaylistStitcher::new();

        let main = fmp4(&init("init-main"), &["m1", "m2", "m3", "m4", "m5", "m6"]);
        assert_eq!(st.ingest_live(0, &parse_media_playlist(&main).unwrap()), 6);
        let out = st.render().unwrap();
        assert!(out.contains("#EXT-X-VERSION:6\n"));
        assert_eq!(out.matches("#EXT-X-MAP:").count(), 1);
        assert!(out.find("init-main").unwrap() < out.find("m1.ts").unwrap());

        // The tag is still there once the segment it first came with has left the window, and
        // another source brings its own.
        let backup = fmp4(&init("init-backup"), &["b1", "b2"]);
        assert_eq!(st.ingest_live(1, &parse_media_playlist(&backup).unwrap()), 2);
        let out = st.render().unwrap();
        assert!(!out.contains("m1.ts"));
        assert!(out.find("init-main").unwrap() < out.find("m3.ts").unwrap());
        assert!(out.contains(&format!(
            "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"{}\"\n",
            init("init-backup")
        )));

        // An init section on a foreign host is never handed to the player.
        let foreign = fmp4("https://example.com/init.mp4", &["x1"]);
        assert_eq!(st.ingest_live(1, &parse_media_playlist(&foreign).unwrap()), 0);
    }

    struct MockBackend {
        main_seq: Mutex<VecDeque<String>>,
        backup_body: String,
        backup_calls: AtomicUsize,
    }

    impl ProxyBackend for MockBackend {
        fn fetch_playlist(&self, _url: &str) -> Result<String, ()> {
            let mut q = self.main_seq.lock().unwrap();
            if q.len() > 1 {
                Ok(q.pop_front().unwrap())
            } else {
                Ok(q.front().cloned().unwrap_or_default())
            }
        }

        fn open_backup(
            &self,
            _client: &TwitchClient,
            _login: &str,
            _quality_id: &str,
            _profile: BackupPlayerType,
        ) -> Result<(String, String), ()> {
            self.backup_calls.fetch_add(1, Ordering::Relaxed);
            Ok((
                "https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/backup.m3u8".into(),
                self.backup_body.clone(),
            ))
        }

        fn allow_uri(&self, uri: &str) -> bool {
            is_allowed_stream_url(uri)
        }
    }

    fn http_get(url: &str) -> (u16, String) {
        let addr = url.strip_prefix("http://").unwrap();
        let (host_port, path) = addr.split_once('/').unwrap();
        let mut s = TcpStream::connect(host_port).unwrap();
        write!(
            s,
            "GET /{path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let status: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    #[test]
    fn proxy_strips_all_ads_rotates_to_backup_and_returns_to_main() {
        let backend = Arc::new(MockBackend {
            main_seq: Mutex::new(VecDeque::from(vec![
                live_playlist(&["m1", "m2"]),
                mixed_ad_playlist(&["m2", "m3"], &["AD_LEAK_1", "AD_LEAK_2"]),
                live_playlist(&["m4", "m5", "m6", "m7"]),
                live_playlist(&["m5", "m6", "m7", "m8"]),
            ])),
            backup_body: live_playlist(&["bak1", "bak2", "bak3"]),
            backup_calls: AtomicUsize::new(0),
        });
        let proxy = HlsAdProxy::start_with_backend(backend.clone()).unwrap();
        let (token, url) = proxy.register(
            TwitchClient::new(),
            "demo".into(),
            "chunked".into(),
            "https://video-weaver.arn03.hls.ttvnw.net/v1/playlist/main.m3u8".into(),
            None,
        );

        // 1. Clean main playlist.
        let (st1, b1) = http_get(&url);
        assert_eq!(st1, 200);
        assert!(b1.contains("m1.ts") && b1.contains("m2.ts"));
        assert!(!b1.contains("AD_LEAK"));

        // 2. Ad starts on main -> proxy immediately switches to backup, zero ad leaks.
        let (st2, b2) = http_get(&url);
        assert_eq!(st2, 200);
        assert!(!b2.contains("AD_LEAK"));
        assert!(b2.contains("bak1.ts"));
        assert!(proxy.diagnostics(&token).unwrap().in_break);
        assert!(backend.backup_calls.load(Ordering::Relaxed) >= 1);

        // 3. Unknown route returns 404.
        let (st404, _) = http_get(&format!("http://127.0.0.1:{}/deadbeef.m3u8", proxy.port));
        assert_eq!(st404, 404);

        // 4. Unregister returns 404 immediately.
        proxy.unregister(&token);
        let (st_gone, _) = http_get(&url);
        assert_eq!(st_gone, 404);
    }
}
