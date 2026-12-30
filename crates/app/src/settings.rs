//! Persistent browser settings (`ui_prefs.json`).
//!
//! Design goals:
//! - Single JSON file extending `ui_prefs.json` so existing `bookmark_bar` preferences stay valid.
//! - Field-by-field parsing: unknown keys are ignored and any corrupt/out-of-range field falls back
//!   to its default without discarding the rest of the settings.
//! - Atomic off-UI-thread writes via a lazily-spawned worker thread that exits when idle and flushes
//!   on `flush()` / `shutdown()`.
//! - Strict `read_only` support: writes nothing to disk when read-only mode is active.

use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Map, Value};

#[cfg(test)]
use crate::address::encode_query_component;

const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

static SETTINGS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub const GOOGLE_SEARCH_TEMPLATE: &str = "https://www.google.com/search?q=%s";
pub const DUCKDUCKGO_SEARCH_TEMPLATE: &str = "https://duckduckgo.com/?q=%s";
pub const BING_SEARCH_TEMPLATE: &str = "https://www.bing.com/search?q=%s";
pub const BRAVE_SEARCH_TEMPLATE: &str = "https://search.brave.com/search?q=%s";
pub const STARTPAGE_SEARCH_TEMPLATE: &str = "https://www.startpage.com/sp/search?query=%s";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchEngineId {
    #[default]
    Google,
    DuckDuckGo,
    Bing,
    BraveSearch,
    Startpage,
    Custom,
}

impl SearchEngineId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::DuckDuckGo => "duckduckgo",
            Self::Bing => "bing",
            Self::BraveSearch => "brave",
            Self::Startpage => "startpage",
            Self::Custom => "custom",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "google" => Some(Self::Google),
            "duckduckgo" | "ddg" => Some(Self::DuckDuckGo),
            "bing" => Some(Self::Bing),
            "brave" | "bravesearch" | "brave-search" | "brave_search" => Some(Self::BraveSearch),
            "startpage" => Some(Self::Startpage),
            "custom" | "egen" => Some(Self::Custom),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Google => "Google",
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Bing => "Bing",
            Self::BraveSearch => "Brave Search",
            Self::Startpage => "Startpage",
            Self::Custom => "egen sökmotor",
        }
    }

    pub fn builtin_template(self) -> Option<&'static str> {
        match self {
            Self::Google => Some(GOOGLE_SEARCH_TEMPLATE),
            Self::DuckDuckGo => Some(DUCKDUCKGO_SEARCH_TEMPLATE),
            Self::Bing => Some(BING_SEARCH_TEMPLATE),
            Self::BraveSearch => Some(BRAVE_SEARCH_TEMPLATE),
            Self::Startpage => Some(STARTPAGE_SEARCH_TEMPLATE),
            Self::Custom => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupMode {
    #[default]
    Continue,
    NewTab,
    CustomUrl,
}

impl StartupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::NewTab => "new_tab",
            Self::CustomUrl => "custom_url",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "continue" | "fortsatt" => Some(Self::Continue),
            "new_tab" | "new-tab" | "newtab" => Some(Self::NewTab),
            "custom_url" | "custom-url" | "custom" | "url" => Some(Self::CustomUrl),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewTabMode {
    #[default]
    SearchPage,
    CustomUrl,
}

impl NewTabMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SearchPage => "search_page",
            Self::CustomUrl => "custom_url",
        }
    }

    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "search_page" | "search-page" | "search" => Some(Self::SearchPage),
            "custom_url" | "custom-url" | "custom" | "url" => Some(Self::CustomUrl),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Kept compatible with Phase 5 `ui_prefs.json`: `None` means auto-show on first bookmark.
    pub bookmark_bar: Option<bool>,
    pub search_engine: SearchEngineId,
    pub custom_search_url: String,
    pub startup_mode: StartupMode,
    pub startup_url: String,
    pub new_tab_mode: NewTabMode,
    pub new_tab_url: String,
    pub adblock_enabled: bool,
    pub download_dir: Option<String>,
    pub ask_where_to_save: bool,
    /// Download new versions of the browser and install them when it closes.
    pub auto_update: bool,
    /// Take Twitch's bonus points while a stream plays in a tab.
    pub twitch_auto_claim: bool,
    /// Play another stream line while Twitch runs an ad.
    pub twitch_block_ads: bool,
    /// Minutes before muted/paused background Twitch tabs disable video decoding: `0` (never), `1`, `5`, `15`, or `60`.
    pub twitch_hidden_video_minutes: u32,
    /// Hidden tab auto-suspend delay in minutes: `0` (off), `5`, `15`, or `60`.
    pub suspend_after_minutes: u32,
    /// Default web page zoom percentage (25..=500).
    pub default_zoom_percent: i32,
    /// Enable unpacked WebView2 browser extensions (off by default = zero overhead).
    pub extensions_enabled: bool,
    /// Use light color theme across browser chrome, native pages, popups, and Twitch UI.
    pub light_theme: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bookmark_bar: None,
            search_engine: SearchEngineId::Google,
            custom_search_url: String::new(),
            startup_mode: StartupMode::Continue,
            startup_url: String::new(),
            new_tab_mode: NewTabMode::SearchPage,
            new_tab_url: String::new(),
            adblock_enabled: true,
            download_dir: None,
            ask_where_to_save: false,
            auto_update: true,
            twitch_auto_claim: true,
            twitch_block_ads: true,
            twitch_hidden_video_minutes: 1,
            suspend_after_minutes: 5,
            default_zoom_percent: 100,
            extensions_enabled: false,
            light_theme: false,
        }
    }
}

impl Settings {
    /// Returns the active search URL template (`https://...%s`), falling back to Google if custom is invalid.
    pub fn effective_search_template(&self) -> &str {
        match self.search_engine {
            SearchEngineId::Custom => {
                if validate_custom_search_url(&self.custom_search_url).is_ok() {
                    self.custom_search_url.trim()
                } else {
                    GOOGLE_SEARCH_TEMPLATE
                }
            }
            other => other.builtin_template().unwrap_or(GOOGLE_SEARCH_TEMPLATE),
        }
    }

    pub fn effective_search_engine_name(&self) -> &'static str {
        if self.search_engine == SearchEngineId::Custom
            && validate_custom_search_url(&self.custom_search_url).is_err()
        {
            return SearchEngineId::Google.display_name();
        }
        self.search_engine.display_name()
    }

    #[cfg(test)]
    pub fn search_url(&self, query: &str) -> String {
        build_search_url(self.effective_search_template(), query)
    }

    pub fn twitch_hidden_video_grace(&self) -> Option<Duration> {
        if self.twitch_hidden_video_minutes == 0 {
            None
        } else {
            Some(Duration::from_secs(
                u64::from(self.twitch_hidden_video_minutes) * 60,
            ))
        }
    }

    pub fn suspend_duration(&self) -> Option<Duration> {
        if self.suspend_after_minutes == 0 {
            None
        } else {
            Some(Duration::from_secs(u64::from(self.suspend_after_minutes) * 60))
        }
    }

    pub fn default_zoom_factor(&self) -> f64 {
        (f64::from(self.default_zoom_percent.clamp(25, 500)) / 100.0).clamp(0.25, 5.0)
    }

    pub fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "bookmark_bar".to_string(),
            match self.bookmark_bar {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        );
        map.insert(
            "search_engine".to_string(),
            Value::String(self.search_engine.as_str().to_string()),
        );
        map.insert(
            "custom_search_url".to_string(),
            Value::String(self.custom_search_url.clone()),
        );
        map.insert(
            "startup_mode".to_string(),
            Value::String(self.startup_mode.as_str().to_string()),
        );
        map.insert(
            "startup_url".to_string(),
            Value::String(self.startup_url.clone()),
        );
        map.insert(
            "new_tab_mode".to_string(),
            Value::String(self.new_tab_mode.as_str().to_string()),
        );
        map.insert(
            "new_tab_url".to_string(),
            Value::String(self.new_tab_url.clone()),
        );
        map.insert(
            "adblock_enabled".to_string(),
            Value::Bool(self.adblock_enabled),
        );
        map.insert(
            "download_dir".to_string(),
            match &self.download_dir {
                Some(d) => Value::String(d.clone()),
                None => Value::Null,
            },
        );
        map.insert(
            "ask_where_to_save".to_string(),
            Value::Bool(self.ask_where_to_save),
        );
        map.insert("auto_update".into(), Value::Bool(self.auto_update));
        map.insert(
            "twitch_auto_claim".to_string(),
            Value::Bool(self.twitch_auto_claim),
        );
        map.insert(
            "twitch_block_ads".to_string(),
            Value::Bool(self.twitch_block_ads),
        );
        map.insert(
            "twitch_hidden_video_minutes".to_string(),
            Value::from(self.twitch_hidden_video_minutes),
        );
        map.insert(
            "suspend_after_minutes".to_string(),
            Value::from(self.suspend_after_minutes),
        );
        map.insert(
            "default_zoom_percent".to_string(),
            Value::from(self.default_zoom_percent),
        );
        map.insert(
            "extensions_enabled".to_string(),
            Value::Bool(self.extensions_enabled),
        );
        map.insert("light_theme".to_string(), Value::Bool(self.light_theme));
        Value::Object(map)
    }
}

/// Validates a custom search engine URL template:
/// must use `https://`, have a valid host, contain no whitespace/control chars, and contain `%s`.
pub fn validate_custom_search_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Ange en sökmotoradress (t.ex. https://example.com/search?q=%s).".to_string());
    }
    if trimmed.len() > 1000 {
        return Err("Adressen är för lång.".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("Adressen får inte innehålla blanksteg eller kontrolltecken.".to_string());
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        if trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        {
            return validate_custom_search_url(&format!("https://{}", &trimmed[8..]));
        }
        return Err("Egen sökmotor måste börja med https://.".to_string());
    };
    if !trimmed.contains("%s") {
        return Err("Egen sökmotor måste innehålla %s för sökordet.".to_string());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('\\') || authority.contains('@') {
        return Err("Ogiltig värd i sökmotoradressen.".to_string());
    }
    if !is_valid_authority_host(authority) {
        return Err("Ogiltig värd i sökmotoradressen.".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validates an HTTP or HTTPS URL for startup / new-tab custom pages.
pub fn validate_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Ange en webbadress.".to_string());
    }
    if trimmed.len() > 2000 {
        return Err("Webbadressen är för lång.".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("Webbadressen får inte innehålla blanksteg eller kontrolltecken.".to_string());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err("Adressen måste börja med https:// eller http://.".to_string());
    };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return Err("Endast https:// och http:// tillåts.".to_string());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('\\') {
        return Err("Ogiltig värd i webbadressen.".to_string());
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if !is_valid_authority_host(host_port) {
        return Err("Ogiltig värd i webbadressen.".to_string());
    }
    Ok(trimmed.to_string())
}

fn is_valid_authority_host(host_port: &str) -> bool {
    if host_port.is_empty() || host_port.contains("%s") {
        return false;
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ip_str, tail)) = after_open.split_once(']') else {
            return false;
        };
        if !tail.is_empty() {
            let Some(port_str) = tail.strip_prefix(':') else {
                return false;
            };
            if port_str.parse::<u16>().is_err_and(|_| true) || port_str == "0" {
                return false;
            }
        }
        return ip_str.parse::<Ipv6Addr>().is_ok();
    }
    let host = if let Some((h, port_str)) = host_port.rsplit_once(':') {
        if port_str.is_empty()
            || !port_str.bytes().all(|b| b.is_ascii_digit())
            || port_str.parse::<u16>().ok().is_none_or(|p| p == 0)
        {
            return false;
        }
        h
    } else {
        host_port
    };
    if host.is_empty() {
        return false;
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let lower = host.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('.');
    !trimmed.is_empty()
        && !trimmed.starts_with('.')
        && trimmed.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Formats a search URL from a validated template (or falls back to Google).
#[cfg(test)]
pub fn build_search_url(template: &str, query: &str) -> String {
    let encoded = encode_query_component(query);
    if validate_custom_search_url(template).is_ok() {
        template.trim().replace("%s", &encoded)
    } else {
        GOOGLE_SEARCH_TEMPLATE.replace("%s", &encoded)
    }
}

pub fn normalize_twitch_hidden_video_minutes(raw: u32) -> Option<u32> {
    match raw {
        0 | 1 | 5 | 15 | 60 => Some(raw),
        _ => None,
    }
}

pub fn normalize_suspend_minutes(raw: u32) -> Option<u32> {
    match raw {
        0 | 5 | 15 | 60 => Some(raw),
        _ => None,
    }
}

/// Parses `ui_prefs.json` field-by-field: any missing, unknown, or corrupt field falls back to default.
pub fn parse_settings_json(raw: &str) -> Settings {
    let mut out = Settings::default();
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return out;
    };

    if let Some(v) = map.get("bookmark_bar") {
        match v {
            Value::Bool(b) => out.bookmark_bar = Some(*b),
            Value::Null => out.bookmark_bar = None,
            _ => {}
        }
    }

    if let Some(s) = map.get("search_engine").and_then(Value::as_str)
        && let Some(id) = SearchEngineId::from_str_opt(s)
    {
        out.search_engine = id;
    }

    if let Some(s) = map.get("custom_search_url").and_then(Value::as_str)
        && let Ok(valid) = validate_custom_search_url(s)
    {
        out.custom_search_url = valid;
    }

    if let Some(s) = map.get("startup_mode").and_then(Value::as_str)
        && let Some(mode) = StartupMode::from_str_opt(s)
    {
        out.startup_mode = mode;
    }

    if let Some(s) = map.get("startup_url").and_then(Value::as_str)
        && let Ok(valid) = validate_http_url(s)
    {
        out.startup_url = valid;
    }

    if let Some(s) = map.get("new_tab_mode").and_then(Value::as_str)
        && let Some(mode) = NewTabMode::from_str_opt(s)
    {
        out.new_tab_mode = mode;
    }

    if let Some(s) = map.get("new_tab_url").and_then(Value::as_str)
        && let Ok(valid) = validate_http_url(s)
    {
        out.new_tab_url = valid;
    }

    if let Some(b) = map.get("adblock_enabled").and_then(Value::as_bool) {
        out.adblock_enabled = b;
    }

    if let Some(v) = map.get("download_dir") {
        match v {
            Value::String(s) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() && !trimmed.chars().any(|c| c.is_ascii_control()) {
                    out.download_dir = Some(trimmed.to_string());
                }
            }
            Value::Null => out.download_dir = None,
            _ => {}
        }
    }

    if let Some(b) = map.get("ask_where_to_save").and_then(Value::as_bool) {
        out.ask_where_to_save = b;
    }

    if let Some(b) = map.get("auto_update").and_then(Value::as_bool) {
        out.auto_update = b;
    }
    if let Some(b) = map.get("twitch_auto_claim").and_then(Value::as_bool) {
        out.twitch_auto_claim = b;
    }
    if let Some(b) = map.get("twitch_block_ads").and_then(Value::as_bool) {
        out.twitch_block_ads = b;
    }

    if let Some(n) = map.get("twitch_hidden_video_minutes").and_then(Value::as_u64)
        && let Ok(m) = u32::try_from(n)
        && let Some(valid) = normalize_twitch_hidden_video_minutes(m)
    {
        out.twitch_hidden_video_minutes = valid;
    }

    if let Some(n) = map.get("suspend_after_minutes").and_then(Value::as_u64)
        && let Ok(m) = u32::try_from(n)
        && let Some(valid) = normalize_suspend_minutes(m)
    {
        out.suspend_after_minutes = valid;
    }

    if let Some(n) = map.get("default_zoom_percent").and_then(Value::as_i64)
        && (25..=500).contains(&n)
    {
        out.default_zoom_percent = n as i32;
    }
    if let Some(b) = map.get("extensions_enabled").and_then(Value::as_bool) {
        out.extensions_enabled = b;
    }
    if let Some(b) = map.get("light_theme").and_then(Value::as_bool) {
        out.light_theme = b;
    }

    out
}

pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ui_prefs.json")
}

pub fn load_settings(data_dir: &Path) -> Settings {
    fs::read_to_string(settings_path(data_dir))
        .ok()
        .map(|raw| parse_settings_json(&raw))
        .unwrap_or_default()
}

// ============================================================================
// Off-UI-thread atomic writer (lazy thread, zero startup overhead)
// ============================================================================

#[derive(Default)]
struct WriterState {
    pending: Option<Vec<u8>>,
    flush_requested: u64,
    flush_done: u64,
    shutting_down: bool,
    running: bool,
}

struct WriterShared {
    path: PathBuf,
    state: Mutex<WriterState>,
    cv: Condvar,
}

pub struct SettingsWriter {
    read_only: bool,
    shared: Arc<WriterShared>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SettingsWriter {
    pub fn new(data_dir: PathBuf, read_only: bool) -> Self {
        Self {
            read_only,
            shared: Arc::new(WriterShared {
                path: settings_path(&data_dir),
                state: Mutex::new(WriterState::default()),
                cv: Condvar::new(),
            }),
            handle: Mutex::new(None),
        }
    }

    pub fn save(&self, settings: &Settings) {
        if self.read_only {
            return;
        }
        let Ok(bytes) = serde_json::to_vec_pretty(&settings.to_json_value()) else {
            return;
        };
        let spawn = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutting_down {
                return;
            }
            st.pending = Some(bytes);
            self.shared.cv.notify_all();
            !st.running
        };
        if spawn {
            self.spawn_worker();
        }
    }

    /// Writes at once, also after [`Self::shutdown`]: for the last change before exit.
    pub fn write_now(&self, settings: &Settings) -> std::io::Result<()> {
        if self.read_only {
            return Err(std::io::Error::other("read only"));
        }
        self.flush();
        write_atomic(&self.shared.path, &serde_json::to_vec_pretty(&settings.to_json_value())?)
    }

    pub fn flush(&self) {
        if self.read_only {
            return;
        }
        let target = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pending.is_none() && !st.running {
                return;
            }
            st.flush_requested += 1;
            let target = st.flush_requested;
            self.shared.cv.notify_all();
            target
        };
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + FLUSH_TIMEOUT;
        while st.flush_done < target && st.running {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let (guard, _) = self
                .shared
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }

    pub fn shutdown(&self) {
        self.flush();
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutting_down = true;
            self.shared.cv.notify_all();
        }
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }

    fn spawn_worker(&self) {
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = guard.take() {
            let _ = old.join();
        }
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.running || st.shutting_down {
                return;
            }
            st.running = true;
        }
        let shared = Arc::clone(&self.shared);
        match thread::Builder::new()
            .name("sb-settings-io".to_string())
            .spawn(move || settings_worker_loop(shared))
        {
            Ok(h) => *guard = Some(h),
            Err(_) => {
                let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                st.running = false;
                if let Some(bytes) = st.pending.take() {
                    let _ = write_atomic(&self.shared.path, &bytes);
                }
                st.flush_done = st.flush_requested;
                self.shared.cv.notify_all();
            }
        }
    }
}

impl Drop for SettingsWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn settings_worker_loop(shared: Arc<WriterShared>) {
    loop {
        let work = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(bytes) = st.pending.take() {
                    break Some((bytes, st.flush_requested));
                }
                if st.flush_done < st.flush_requested {
                    st.flush_done = st.flush_requested;
                    shared.cv.notify_all();
                }
                if st.shutting_down {
                    st.running = false;
                    shared.cv.notify_all();
                    return;
                }
                let (guard, timeout) = shared
                    .cv
                    .wait_timeout(st, WORKER_IDLE_TIMEOUT)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if timeout.timed_out() && st.pending.is_none() {
                    st.running = false;
                    shared.cv.notify_all();
                    return;
                }
            }
        };

        if let Some((bytes, flush_seen)) = work {
            let _ = write_atomic(&shared.path, &bytes);
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pending.is_none() {
                st.flush_done = st.flush_done.max(flush_seen);
                shared.cv.notify_all();
            }
        }
    }
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let seq = SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ui_prefs.json".to_string());
    let tmp = dest.with_file_name(format!(".{name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    // `rename` replaces an existing file in one step. Retry while a scanner holds the old one;
    // never delete it first, so a failure leaves the previous contents in place.
    let mut result = fs::rename(&tmp, dest);
    for _ in 0..5 {
        if result.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
        result = fs::rename(&tmp, dest);
    }
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "sb_settings_test_{name}_{}_{}",
            std::process::id(),
            SETTINGS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn migrates_legacy_ui_prefs_json() {
        let s1 = parse_settings_json(r#"{"bookmark_bar": true}"#);
        assert_eq!(s1.bookmark_bar, Some(true));
        assert_eq!(s1.search_engine, SearchEngineId::Google);
        assert!(s1.adblock_enabled);
        assert!(s1.twitch_auto_claim);
        assert!(s1.twitch_block_ads);
        assert_eq!(s1.suspend_after_minutes, 5);
        assert_eq!(s1.default_zoom_percent, 100);

        let s2 = parse_settings_json(r#"{"bookmark_bar": false}"#);
        assert_eq!(s2.bookmark_bar, Some(false));

        let s3 = parse_settings_json(r#"{"bookmark_bar": null}"#);
        assert_eq!(s3.bookmark_bar, None);
    }

    #[test]
    fn corrupt_and_unknown_fields_fall_back_field_by_field() {
        let raw = r#"{
            "bookmark_bar": true,
            "search_engine": "duckduckgo",
            "custom_search_url": "http://insecure.example/?q=%s",
            "startup_mode": "not_a_mode",
            "startup_url": "https://sv.wikipedia.org/",
            "new_tab_mode": "custom_url",
            "new_tab_url": "javascript:alert(1)",
            "adblock_enabled": false,
            "download_dir": "C:\\Temp\\DL",
            "ask_where_to_save": "yes_wrong_type",
            "suspend_after_minutes": 42,
            "default_zoom_percent": 9999,
            "unknown_future_field": [1, 2, 3]
        }"#;
        let s = parse_settings_json(raw);
        // Valid fields preserved:
        assert_eq!(s.bookmark_bar, Some(true));
        assert_eq!(s.search_engine, SearchEngineId::DuckDuckGo);
        assert_eq!(s.startup_url, "https://sv.wikipedia.org/");
        assert_eq!(s.new_tab_mode, NewTabMode::CustomUrl);
        assert!(!s.adblock_enabled);
        assert_eq!(s.download_dir.as_deref(), Some("C:\\Temp\\DL"));
        // Invalid / wrong-typed fields fell back individually:
        assert_eq!(s.custom_search_url, "");
        assert_eq!(s.startup_mode, StartupMode::Continue);
        assert_eq!(s.new_tab_url, "");
        assert!(!s.ask_where_to_save);
        assert_eq!(s.suspend_after_minutes, 5);
        assert_eq!(s.default_zoom_percent, 100);

        // Completely broken JSON returns full defaults.
        assert_eq!(parse_settings_json("{not json"), Settings::default());
        assert_eq!(parse_settings_json("[1,2,3]"), Settings::default());
    }

    #[test]
    fn search_engine_urls_and_custom_validation() {
        let mut s = Settings::default();
        assert_eq!(
            s.search_url("rust åäö"),
            "https://www.google.com/search?q=rust%20%C3%A5%C3%A4%C3%B6"
        );

        s.search_engine = SearchEngineId::DuckDuckGo;
        assert_eq!(s.search_url("test"), "https://duckduckgo.com/?q=test");

        s.search_engine = SearchEngineId::Bing;
        assert_eq!(s.search_url("test"), "https://www.bing.com/search?q=test");

        s.search_engine = SearchEngineId::BraveSearch;
        assert_eq!(
            s.search_url("test"),
            "https://search.brave.com/search?q=test"
        );

        s.search_engine = SearchEngineId::Startpage;
        assert_eq!(
            s.search_url("test"),
            "https://www.startpage.com/sp/search?query=test"
        );

        // Custom requires https and %s.
        assert!(validate_custom_search_url("https://kagi.com/search?q=%s").is_ok());
        assert!(validate_custom_search_url("http://kagi.com/search?q=%s").is_err());
        assert!(validate_custom_search_url("https://kagi.com/search?q=fixed").is_err());
        assert!(validate_custom_search_url("javascript:alert('%s')").is_err());
        assert!(validate_custom_search_url("https://bad host/search?q=%s").is_err());
        assert!(validate_custom_search_url("https://%s.example.com/").is_err());

        s.search_engine = SearchEngineId::Custom;
        s.custom_search_url = "https://kagi.com/search?q=%s".into();
        assert_eq!(
            s.search_url("a+b"),
            "https://kagi.com/search?q=a%2Bb"
        );

        // Invalid custom falls back to Google.
        s.custom_search_url = "http://invalid".into();
        assert_eq!(s.effective_search_template(), GOOGLE_SEARCH_TEMPLATE);
    }

    #[test]
    fn atomic_save_roundtrip_and_read_only_mode() {
        let dir = temp_dir("roundtrip");
        let writer = SettingsWriter::new(dir.clone(), false);
        let s = Settings {
            bookmark_bar: Some(true),
            search_engine: SearchEngineId::BraveSearch,
            custom_search_url: "https://example.org/q=%s".into(),
            startup_mode: StartupMode::CustomUrl,
            startup_url: "https://example.com".into(),
            new_tab_mode: NewTabMode::CustomUrl,
            new_tab_url: "https://example.org".into(),
            adblock_enabled: false,
            download_dir: Some("C:\\Downloads\\Custom".into()),
            ask_where_to_save: true,
            auto_update: false,
            twitch_auto_claim: false,
            twitch_block_ads: false,
            twitch_hidden_video_minutes: 15,
            suspend_after_minutes: 15,
            default_zoom_percent: 125,
            extensions_enabled: true,
            light_theme: true,
        };

        assert_eq!(Settings::default().twitch_hidden_video_minutes, 1);
        assert_eq!(
            Settings::default().twitch_hidden_video_grace(),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            Settings {
                twitch_hidden_video_minutes: 0,
                ..Settings::default()
            }
            .twitch_hidden_video_grace(),
            None
        );
        for valid in [0, 1, 5, 15, 60] {
            assert_eq!(normalize_twitch_hidden_video_minutes(valid), Some(valid));
        }
        assert_eq!(normalize_twitch_hidden_video_minutes(99), None);
        assert_eq!(
            parse_settings_json(r#"{"twitch_hidden_video_minutes": 99}"#)
                .twitch_hidden_video_minutes,
            1
        );
        assert!(!Settings::default().extensions_enabled);
        assert!(!Settings::default().light_theme);

        writer.save(&s);
        writer.flush();
        writer.shutdown();

        let loaded = load_settings(&dir);
        assert_eq!(loaded, s);

        // Read-only mode must write nothing.
        let ro_dir = temp_dir("readonly");
        let ro_writer = SettingsWriter::new(ro_dir.clone(), true);
        ro_writer.save(&s);
        ro_writer.flush();
        ro_writer.shutdown();
        assert!(!settings_path(&ro_dir).exists());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ro_dir);
    }
}
