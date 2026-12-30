//! Pure helpers for the native Twitch controller: settings persistence, quality selection,
//! chat color contrast, Swedish formatting, and retry backoff.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sb_twitch::Quality;
use serde::{Deserialize, Serialize};

static SETTINGS_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Default readable username colors on the `#18191c` chat background (all WCAG AA >= 4.5:1).
const DEFAULT_NAME_PALETTE: &[[u8; 3]] = &[
    [255, 127, 80],  // coral
    [100, 181, 246], // sky blue
    [129, 199, 132], // mint green
    [255, 213, 79],  // amber
    [206, 147, 216], // lavender
    [77, 208, 225],  // cyan
    [240, 138, 168], // rose
    [255, 171, 112], // peach
    [149, 168, 255], // periwinkle
    [165, 214, 167], // sage
    [255, 138, 128], // salmon
    [128, 222, 234], // aqua
    [220, 231, 117], // lime
    [239, 154, 154], // blush
];

/// Relative luminance of the chat background (`#18191c`).
const CHAT_BG_LUMINANCE: f64 = 0.0093;
/// Minimum WCAG AA contrast ratio (4.5:1) plus a small margin for readability.
const MIN_CONTRAST_RATIO: f64 = 4.6;

/// Persisted Twitch viewer preferences stored in `<data_dir>/twitch-settings.json`.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TwitchSettings {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "read_device_id")]
    pub device_id: Option<String>,
    pub volume: f32,
    /// Legacy persisted mute field kept for backwards-compatible JSON loading; stream mute is per-tab.
    pub muted: bool,
    pub preferred_quality: Option<String>,
    pub chat_visible: bool,
    pub sidebar_collapsed: bool,
    pub chat_timestamps: bool,
    pub chat_font_size: u8,
    pub chat_animated_emotes: bool,
    pub chat_readable_colors: bool,
    pub chat_pause_on_hover: bool,
    pub chat_show_deleted: bool,
    pub chat_filter_words: String,
    pub frequent_emotes: Vec<String>,
    pub muted_notifications: Vec<String>,
    pub followed_categories: Vec<String>,
}

fn read_device_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(id) => Some(id),
        _ => None,
    })
}

impl Default for TwitchSettings {
    fn default() -> Self {
        Self {
            device_id: None,
            volume: 0.8,
            muted: false,
            preferred_quality: None,
            chat_visible: true,
            sidebar_collapsed: false,
            chat_timestamps: false,
            chat_font_size: 14,
            chat_animated_emotes: true,
            chat_readable_colors: true,
            chat_pause_on_hover: false,
            chat_show_deleted: false,
            chat_filter_words: String::new(),
            frequent_emotes: Vec::new(),
            muted_notifications: Vec::new(),
            followed_categories: Vec::new(),
        }
    }
}

impl TwitchSettings {
    /// Loads settings from `path`, falling back to defaults if missing or corrupt.
    pub fn load(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut parsed: Self = serde_json::from_str(&raw).unwrap_or_default();
        parsed.sanitize();
        parsed
    }

    pub fn sanitize(&mut self) {
        if self.device_id.as_deref().is_some_and(|id| !sb_twitch::is_valid_device_id(id)) {
            self.device_id = None;
        }
        if !self.volume.is_finite() {
            self.volume = 0.8;
        }
        self.volume = self.volume.clamp(0.0, 1.0);
        if let Some(ref q) = self.preferred_quality
            && q.trim().is_empty()
        {
            self.preferred_quality = None;
        }
        if self.chat_font_size == 0 {
            self.chat_font_size = 14;
        }
        self.chat_font_size = self.chat_font_size.clamp(12, 18);
        if self.chat_filter_words.chars().count() > 256 {
            self.chat_filter_words = self.chat_filter_words.chars().take(256).collect();
        }
        let mut seen = Vec::with_capacity(self.frequent_emotes.len().min(24));
        for e in &self.frequent_emotes {
            let trimmed = e.trim();
            if !trimmed.is_empty()
                && !seen.iter().any(|x: &String| x == trimmed)
                && seen.len() < 24
            {
                seen.push(trimmed.to_string());
            }
        }
        self.frequent_emotes = seen;
        let mut muted = Vec::with_capacity(self.muted_notifications.len().min(200));
        for m in &self.muted_notifications {
            let norm = m.trim().to_ascii_lowercase();
            if !norm.is_empty()
                && norm
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !muted.iter().any(|x: &String| x == &norm)
                && muted.len() < 200
            {
                muted.push(norm);
            }
        }
        self.muted_notifications = muted;
        let mut fc = Vec::with_capacity(self.followed_categories.len().min(200));
        for slug in &self.followed_categories {
            let norm = slug.trim().to_ascii_lowercase();
            if !norm.is_empty()
                && norm
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                && !fc.iter().any(|x: &String| x == &norm)
                && fc.len() < 200
            {
                fc.push(norm);
            }
        }
        self.followed_categories = fc;
    }

    /// Atomically writes settings JSON via a temporary file in the same directory.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let Some(parent) = path.parent() else {
            return Err("settings path has no parent directory".into());
        };
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create settings dir failed: {e}"))?;
        }

        let mut clean = self.clone();
        clean.sanitize();
        let data = serde_json::to_vec_pretty(&clean)
            .map_err(|e| format!("serialize twitch settings failed: {e}"))?;

        let seq = SETTINGS_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp = parent.join(format!("twitch-settings.json.tmp.{pid}.{seq}"));

        let write_res = (|| -> Result<(), String> {
            let mut file = fs::File::create(&tmp)
                .map_err(|e| format!("create temp settings file failed: {e}"))?;
            file.write_all(&data)
                .map_err(|e| format!("write temp settings file failed: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("sync temp settings file failed: {e}"))?;
            drop(file);
            fs::rename(&tmp, path)
                .map_err(|e| format!("replace settings file failed: {e}"))?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_res
    }
}

/// Writes settings on a worker thread, so that the UI thread never waits for the disk.
/// The latest value handed over wins.
#[derive(Default)]
pub struct SettingsWriter {
    shared: Arc<WriterShared>,
}

#[derive(Default)]
struct WriterShared {
    /// Handed over and not yet taken by a writer.
    pending: Mutex<Option<(PathBuf, TwitchSettings)>>,
    /// Held while a value is taken and written, which keeps the writes in order.
    io: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WriterShared {
    fn write_pending(&self) {
        let _io = lock(&self.io);
        let next = lock(&self.pending).take();
        if let Some((path, settings)) = next {
            let _ = settings.save_atomic(&path);
        }
    }
}

impl SettingsWriter {
    pub fn save(&self, path: PathBuf, settings: TwitchSettings) {
        // A value still pending means a writer is on its way and will take this one instead.
        if lock(&self.shared.pending).replace((path, settings)).is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let spawned = thread::Builder::new()
            .name("sb-twitch-save".to_string())
            .stack_size(256 * 1024)
            .spawn(move || shared.write_pending());
        if spawned.is_err() {
            self.shared.write_pending();
        }
    }

    /// Returns once everything handed over is on disk (for shutdown).
    pub fn finish(&self) {
        self.shared.write_pending();
    }
}

/// Formats a stream quality label in Swedish for the UI quality selector.
pub fn display_quality_name(q: &Quality) -> String {
    if q.audio_only {
        return "Endast ljud".to_string();
    }
    if q.is_source && q.height > 0 {
        if q.fps >= 50 {
            return format!("{}p{} (källa)", q.height, q.fps);
        }
        return format!("{}p (källa)", q.height);
    }
    if q.height > 0 {
        if q.fps >= 50 {
            return format!("{}p{}", q.height, q.fps);
        }
        return format!("{}p", q.height);
    }
    q.name.clone()
}

/// The name in the quality menu. Above 1080p Twitch can offer one size in several codecs; then
/// the codec tells them apart.
pub fn quality_label(all: &[Quality], q: &Quality) -> String {
    let name = display_quality_name(q);
    let shared = all
        .iter()
        .any(|o| o.id != q.id && display_quality_name(o) == name);
    let codec = match q.codecs.split(['.', ',']).next() {
        Some("avc1" | "avc3") => "H.264",
        Some("hvc1" | "hev1") => "HEVC",
        Some("av01") => "AV1",
        _ => "",
    };
    if shared && !codec.is_empty() {
        format!("{name} {codec}")
    } else {
        name
    }
}

/// Picks the best stream quality according to:
/// 1. User's manual preference (if present and matched).
/// 2. Otherwise, the tallest non-audio variant with `height <= max(video_physical_height, 720)`,
///    falling back to the lowest-height video variant if all variants exceed that cap.
pub fn pick_quality<'a>(
    qualities: &'a [Quality],
    preferred: Option<&str>,
    video_physical_height: u32,
) -> Option<&'a Quality> {
    if qualities.is_empty() {
        return None;
    }

    if let Some(pref_raw) = preferred.map(str::trim).filter(|s| !s.is_empty())
        && let Some(q) = match_preferred_quality(qualities, pref_raw)
    {
        return Some(q);
    }

    let video_variants: Vec<&Quality> = qualities.iter().filter(|q| !q.audio_only).collect();
    if video_variants.is_empty() {
        return qualities.first();
    }

    let cap_h = video_physical_height.max(720);
    // Not simply the first: the source comes first even when a transcode is taller. Among equals
    // the list's order decides (`max_by_key` takes the last of the reversed list).
    if let Some(best_fit) = video_variants
        .iter()
        .rev()
        .copied()
        .filter(|q| q.height > 0 && q.height <= cap_h)
        .max_by_key(|q| (q.height, q.fps))
    {
        return Some(best_fit);
    }

    // All variants are taller than cap_h (e.g. only 1080p source, no transcodes): pick smallest video.
    video_variants
        .iter()
        .copied()
        .min_by_key(|q| (if q.height == 0 { u32::MAX } else { q.height }, q.fps))
        .or_else(|| qualities.first())
}

pub fn match_preferred_quality<'a>(qualities: &'a [Quality], pref: &str) -> Option<&'a Quality> {
    let pref_lower = pref.to_ascii_lowercase();

    // 1. Exact id match
    if let Some(q) = qualities
        .iter()
        .find(|q| q.id.eq_ignore_ascii_case(pref))
    {
        return Some(q);
    }

    // 2. Exact display name or raw name match
    if let Some(q) = qualities.iter().find(|q| {
        q.name.eq_ignore_ascii_case(pref) || display_quality_name(q).eq_ignore_ascii_case(pref)
    }) {
        return Some(q);
    }

    // 3. Semantic aliases ("source"/"källa"/"chunked", "audio_only"/"endast ljud")
    if (pref_lower == "chunked" || pref_lower == "source" || pref_lower.contains("källa"))
        && let Some(q) = qualities
            .iter()
            .find(|q| q.is_source)
            .or_else(|| qualities.iter().find(|q| !q.audio_only))
    {
        return Some(q);
    }
    if (pref_lower == "audio_only" || pref_lower == "audio" || pref_lower.contains("ljud"))
        && let Some(q) = qualities.iter().find(|q| q.audio_only)
    {
        return Some(q);
    }

    // 4. Resolution match e.g. "720p60" or "720p" -> best non-audio <= requested height
    if let Some((want_h, want_fps)) = parse_height_fps(&pref_lower) {
        let non_audio: Vec<&Quality> = qualities.iter().filter(|q| !q.audio_only).collect();
        if let Some(exact) = non_audio
            .iter()
            .copied()
            .find(|q| q.height == want_h && (want_fps == 0 || q.fps == want_fps))
        {
            return Some(exact);
        }
        if let Some(same_h) = non_audio.iter().copied().find(|q| q.height == want_h) {
            return Some(same_h);
        }
        if let Some(under) = non_audio
            .iter()
            .copied()
            .find(|q| q.height > 0 && q.height <= want_h)
        {
            return Some(under);
        }
    }

    None
}

fn parse_height_fps(s: &str) -> Option<(u32, u32)> {
    let p_idx = s.find('p')?;
    let h: u32 = s[..p_idx].trim().parse().ok()?;
    if h == 0 {
        return None;
    }
    let tail = &s[p_idx + 1..];
    let fps_digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    let fps = fps_digits.parse::<u32>().unwrap_or(0);
    Some((h, fps))
}

/// Picks a stable readable RGB username color for `login`, respecting Twitch's tag color
/// when present and lightening dark colors to meet WCAG AA contrast on `#18191c`.
pub fn name_color_rgb(login: &str, twitch_color: Option<[u8; 3]>) -> [u8; 3] {
    if let Some(rgb) = twitch_color {
        return ensure_readable_color(rgb);
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in login.as_bytes() {
        hash ^= u64::from(b.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    DEFAULT_NAME_PALETTE[(hash as usize) % DEFAULT_NAME_PALETTE.len()]
}

/// Returns the username color respecting `readable` (WCAG AA contrast adjustment on dark bg).
pub fn name_color_rgb_opt(login: &str, twitch_color: Option<[u8; 3]>, readable: bool) -> [u8; 3] {
    if readable {
        name_color_rgb(login, twitch_color)
    } else {
        twitch_color.unwrap_or_else(|| name_color_rgb(login, None))
    }
}

/// Formats the current wall-clock time as `HH:MM` (UTC).
pub fn local_hhmm() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let day_secs = secs % 86_400;
    let h = day_secs / 3_600;
    let m = (day_secs % 3_600) / 60;
    format!("{h:02}:{m:02}")
}

/// Lightens `rgb` if necessary so its contrast against `#18191c` is at least WCAG AA (~4.6:1).
pub fn ensure_readable_color(rgb: [u8; 3]) -> [u8; 3] {
    if contrast_ratio(relative_luminance(rgb), CHAT_BG_LUMINANCE) >= MIN_CONTRAST_RATIO {
        return rgb;
    }

    let (h, s, l) = rgb_to_hsl(rgb);
    let mut lo = l;
    let mut hi = 0.92;
    let mut best = [200u8, 204, 212];

    for _ in 0..16 {
        let mid = (lo + hi) * 0.5;
        let cand = hsl_to_rgb(h, s.min(0.85), mid);
        if contrast_ratio(relative_luminance(cand), CHAT_BG_LUMINANCE) >= MIN_CONTRAST_RATIO {
            best = cand;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    best
}

pub fn contrast_ratio(l1: f64, l2: f64) -> f64 {
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

pub fn relative_luminance([r, g, b]: [u8; 3]) -> f64 {
    fn channel(c: u8) -> f64 {
        let v = f64::from(c) / 255.0;
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

fn rgb_to_hsl([r, g, b]: [u8; 3]) -> (f64, f64, f64) {
    let r = f64::from(r) / 255.0;
    let g = f64::from(g) / 255.0;
    let b = f64::from(b) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let mut h = if (max - r).abs() < 1e-6 {
        (g - b) / d + if g < b { 6.0 } else { 0.0 }
    } else if (max - g).abs() < 1e-6 {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    h /= 6.0;
    (h, s, l)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> [u8; 3] {
    if s < 1e-6 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return [v, v, v];
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue2rgb = |mut t: f64| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    let to_u8 = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    [
        to_u8(hue2rgb(h + 1.0 / 3.0)),
        to_u8(hue2rgb(h)),
        to_u8(hue2rgb(h - 1.0 / 3.0)),
    ]
}

/// Formats a viewer count in Swedish with space thousands separators (e.g. `12 450`).
pub fn format_viewers_sv(viewers: u64) -> String {
    let s = viewers.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let len = s.len();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// Formats a count in Twitch's short Swedish form: `986`, `3 tn`, `32,6 tn`, `1,2 mn`, `12,7 mn`.
pub fn format_short_sv(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    // Round to one decimal in thousands first so 999_950+ promotes cleanly to 1 mn.
    if count < 999_950 {
        let tenths = (count + 50) / 100;
        let whole = tenths / 10;
        let frac = tenths % 10;
        return if frac == 0 {
            format!("{whole} tn")
        } else {
            format!("{whole},{frac} tn")
        };
    }
    if count < 999_950_000 {
        let tenths = (count + 50_000) / 100_000;
        let whole = tenths / 10;
        let frac = tenths % 10;
        return if frac == 0 {
            format!("{whole} mn")
        } else {
            format!("{whole},{frac} mn")
        };
    }
    let tenths = count.saturating_add(50_000_000) / 100_000_000;
    let whole = tenths / 10;
    let frac = tenths % 10;
    if frac == 0 {
        format!("{whole} md")
    } else {
        format!("{whole},{frac} md")
    }
}

/// Localizes well-known Twitch category names to Swedish (matching twitch.tv in Swedish).
pub fn localize_category_sv(name: &str) -> &str {
    match name.trim() {
        "Just Chatting" => "Bara chatta",
        "Software and Game Development" => "Programvaru- och spelutveckling",
        "Art" => "Konst",
        "Music" => "Musik",
        "Sports" => "Sport",
        "Food & Drink" => "Mat & dryck",
        "Travel & Outdoors" => "Resor & friluftsliv",
        "Science & Technology" => "Vetenskap & teknik",
        "Chess" => "Schack",
        "Talk Shows & Podcasts" => "Pratprogram & poddar",
        "Special Events" => "Särskilda evenemang",
        "Politics" => "Politik",
        "Makers & Crafting" => "Hantverk & skapande",
        "Games + Demos" => "Spel + demon",
        "Watch Parties" => "Tittarfester",
        "Beauty & Body Art" => "Skönhet & kroppskonst",
        "Fitness & Health" => "Träning & hälsa",
        "Animals, Aquariums, and Zoos" => "Djur, akvarier och djurparker",
        "Retro" => "Retro",
        "I'm Only Sleeping" => "Sover bara",
        other => other,
    }
}

/// Formats stream uptime like twitch.tv (`1:09:03`) from an RFC3339 UTC timestamp (`2026-01-01T12:00:00Z`).
pub fn format_uptime(started_at: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_uptime_at(started_at, now)
}

pub fn format_uptime_at(started_at: &str, now_unix_secs: i64) -> String {
    let Some(start) = parse_rfc3339_utc_secs(started_at) else {
        return String::new();
    };
    let elapsed = now_unix_secs.saturating_sub(start).max(0) as u64;
    format!(
        "{}:{:02}:{:02}",
        elapsed / 3600,
        elapsed / 60 % 60,
        elapsed % 60
    )
}

/// Parses `"YYYY-MM-DDTHH:MM:SSZ"` (with optional `.fractional` seconds) into Unix seconds.
pub fn parse_rfc3339_utc_secs(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    // `get`: the text is from the network and may not split on character boundaries.
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Backoff schedule for stream EOF / stall retries before checking offline status: 2s, 5s, 15s.
pub const STREAM_RETRY_BACKOFF_SECS: [u64; 3] = [2, 5, 15];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    RetryAfter(Duration),
    CheckOffline,
}

#[derive(Debug, Clone, Default)]
pub struct StreamRetryState {
    pub attempt: usize,
    pub next_retry_at: Option<Instant>,
    pub checking_offline: bool,
}

impl StreamRetryState {
    pub fn reset(&mut self) {
        self.attempt = 0;
        self.next_retry_at = None;
        self.checking_offline = false;
    }

    pub fn schedule_next(&mut self, now: Instant) -> RetryDecision {
        if self.attempt < STREAM_RETRY_BACKOFF_SECS.len() {
            let delay = Duration::from_secs(STREAM_RETRY_BACKOFF_SECS[self.attempt]);
            self.attempt += 1;
            self.next_retry_at = Some(now + delay);
            RetryDecision::RetryAfter(delay)
        } else {
            self.next_retry_at = None;
            self.checking_offline = true;
            RetryDecision::CheckOffline
        }
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.next_retry_at.is_some_and(|at| now >= at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_q(id: &str, name: &str, height: u32, fps: u32, source: bool, audio: bool) -> Quality {
        Quality {
            id: id.into(),
            name: name.into(),
            height,
            fps,
            bandwidth: u64::from(height) * 5_000,
            codecs: "avc1".into(),
            url: format!("https://video-weaver.arn03.hls.ttvnw.net/v1/{id}.m3u8"),
            is_source: source,
            audio_only: audio,
        }
    }

    #[test]
    fn quality_picker_respects_height_cap_720p_floor_and_manual_preference() {
        let qs = vec![
            mk_q("chunked", "1080p60 (source)", 1080, 60, true, false),
            mk_q("720p60", "720p60", 720, 60, false, false),
            mk_q("480p30", "480p", 480, 30, false, false),
            mk_q("audio_only", "audio_only", 0, 0, false, true),
        ];

        // Small area (400px) -> 720p60 (not 1080p60, at least 720p).
        assert_eq!(pick_quality(&qs, None, 400).unwrap().id, "720p60");
        // Medium area (900px) -> 720p60 (1080 > 900).
        assert_eq!(pick_quality(&qs, None, 900).unwrap().id, "720p60");
        // Full HD area (1080px) -> 1080p60 (chunked).
        assert_eq!(pick_quality(&qs, None, 1080).unwrap().id, "chunked");

        // Manual preference always wins, even on small area.
        assert_eq!(
            pick_quality(&qs, Some("chunked"), 400).unwrap().id,
            "chunked"
        );
        assert_eq!(
            pick_quality(&qs, Some("480p"), 1080).unwrap().id,
            "480p30"
        );
        assert_eq!(
            pick_quality(&qs, Some("audio_only"), 1080).unwrap().id,
            "audio_only"
        );

        // Stream without transcodes (only 1080p + audio_only) -> still picks video, never audio_only.
        let no_transcodes = vec![
            mk_q("chunked", "1080p60 (source)", 1080, 60, true, false),
            mk_q("audio_only", "audio_only", 0, 0, false, true),
        ];
        assert_eq!(
            pick_quality(&no_transcodes, None, 400).unwrap().id,
            "chunked"
        );
    }

    #[test]
    fn variants_above_1080p_in_several_codecs_are_picked_and_named() {
        let with = |mut q: Quality, codecs: &str| {
            q.codecs = codecs.into();
            q
        };
        let qs = vec![
            mk_q("chunked", "1080p60 (source)", 1080, 60, true, false),
            with(mk_q("1440p60", "1440p60", 1440, 60, false, false), "hvc1.1.6.L150.90,mp4a.40.2"),
            mk_q("720p60", "720p60", 720, 60, false, false),
            with(mk_q("720p60av1", "720p60", 720, 60, false, false), "av01.0.09M.08,mp4a.40.2"),
        ];
        assert_eq!(pick_quality(&qs, None, 2160).unwrap().id, "1440p60");
        assert_eq!(pick_quality(&qs, None, 1080).unwrap().id, "chunked");
        assert_eq!(pick_quality(&qs, None, 720).unwrap().id, "720p60");
        assert_eq!(quality_label(&qs, &qs[1]), "1440p60");
        assert_eq!(quality_label(&qs, &qs[2]), "720p60 H.264");
        assert_eq!(quality_label(&qs, &qs[3]), "720p60 AV1");
    }

    #[test]
    fn dark_chat_colors_are_lightened_to_readable_contrast() {
        for dark in [[0, 0, 0], [0, 0, 255], [20, 20, 40], [100, 0, 0], [0, 60, 0]] {
            let adjusted = ensure_readable_color(dark);
            let ratio = contrast_ratio(relative_luminance(adjusted), CHAT_BG_LUMINANCE);
            assert!(
                ratio >= 4.5,
                "expected contrast >= 4.5 for {dark:?} -> {adjusted:?}, got {ratio:.2}"
            );
        }

        // Already bright colors are preserved verbatim.
        let coral = [255, 127, 80];
        assert_eq!(ensure_readable_color(coral), coral);

        // Default palette entries are all readable and deterministic.
        for &c in DEFAULT_NAME_PALETTE {
            let ratio = contrast_ratio(relative_luminance(c), CHAT_BG_LUMINANCE);
            assert!(ratio >= 4.5, "palette color {c:?} contrast {ratio:.2}");
        }
        assert_eq!(name_color_rgb("Alice", None), name_color_rgb("alice", None));
    }

    #[test]
    fn formats_viewers_and_uptime_in_swedish() {
        assert_eq!(format_viewers_sv(0), "0");
        assert_eq!(format_viewers_sv(999), "999");
        assert_eq!(format_viewers_sv(12450), "12 450");
        assert_eq!(format_viewers_sv(1_234_567), "1 234 567");

        let start = parse_rfc3339_utc_secs("2026-01-01T10:00:00Z").unwrap();
        assert_eq!(format_uptime_at("2026-01-01T10:00:00Z", start + 30), "0:00:30");
        assert_eq!(format_uptime_at("2026-01-01T10:00:00Z", start + 15 * 60), "0:15:00");
        assert_eq!(
            format_uptime_at("2026-01-01T10:00:00Z", start + 26 * 3600 + 7 * 60 + 5),
            "26:07:05"
        );
    }

    #[test]
    fn formats_short_swedish_counts_like_twitch() {
        assert_eq!(format_short_sv(0), "0");
        assert_eq!(format_short_sv(105), "105");
        assert_eq!(format_short_sv(986), "986");
        assert_eq!(format_short_sv(999), "999");
        assert_eq!(format_short_sv(1_000), "1 tn");
        assert_eq!(format_short_sv(1_049), "1 tn");
        assert_eq!(format_short_sv(1_050), "1,1 tn");
        assert_eq!(format_short_sv(3_000), "3 tn");
        assert_eq!(format_short_sv(3_020), "3 tn");
        assert_eq!(format_short_sv(32_577), "32,6 tn");
        assert_eq!(format_short_sv(36_684), "36,7 tn");
        assert_eq!(format_short_sv(999_949), "999,9 tn");
        assert_eq!(format_short_sv(999_950), "1 mn");
        assert_eq!(format_short_sv(1_000_000), "1 mn");
        assert_eq!(format_short_sv(1_200_000), "1,2 mn");
        assert_eq!(format_short_sv(12_000_000), "12 mn");
        assert_eq!(format_short_sv(12_744_613), "12,7 mn");
        assert_eq!(format_short_sv(999_950_000), "1 md");
        assert_eq!(format_short_sv(1_500_000_000), "1,5 md");
    }

    #[test]
    fn localizes_common_twitch_categories_and_sanitizes_muted_notifications() {
        assert_eq!(localize_category_sv("Just Chatting"), "Bara chatta");
        assert_eq!(localize_category_sv("Music"), "Musik");
        assert_eq!(localize_category_sv("Counter-Strike 2"), "Counter-Strike 2");

        let mut s = TwitchSettings {
            muted_notifications: vec![
                "  Alice ".into(),
                "alice".into(),
                "bad!name".into(),
                "Bob_2".into(),
            ],
            ..TwitchSettings::default()
        };
        s.sanitize();
        assert_eq!(s.muted_notifications, vec!["alice", "bob_2"]);
    }

    #[test]
    fn timestamps_with_non_ascii_text_are_rejected_not_sliced() {
        // Byte 19 falls inside the two-byte character.
        assert_eq!(parse_rfc3339_utc_secs("2026-01-01T10:00:0åZ"), None);
        assert_eq!(parse_rfc3339_utc_secs("ååååååååååååååååååååå"), None);
    }

    #[test]
    fn settings_writer_keeps_the_latest_value() {
        let dir = std::env::temp_dir().join(format!("sb_twitch_writer_test_{}", std::process::id()));
        let path = dir.join("twitch-settings.json");
        let _ = fs::remove_dir_all(&dir);

        let writer = SettingsWriter::default();
        for step in 1..=50u8 {
            writer.save(
                path.clone(),
                TwitchSettings {
                    volume: f32::from(step) / 100.0,
                    ..TwitchSettings::default()
                },
            );
        }
        writer.finish();
        assert_eq!(TwitchSettings::load(&path).volume, 0.5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_schedule_follows_2_5_15_then_check_offline() {
        let mut r = StreamRetryState::default();
        let now = Instant::now();
        assert_eq!(r.schedule_next(now), RetryDecision::RetryAfter(Duration::from_secs(2)));
        assert_eq!(r.schedule_next(now), RetryDecision::RetryAfter(Duration::from_secs(5)));
        assert_eq!(r.schedule_next(now), RetryDecision::RetryAfter(Duration::from_secs(15)));
        assert_eq!(r.schedule_next(now), RetryDecision::CheckOffline);
        assert!(r.checking_offline);
        r.reset();
        assert_eq!(r.attempt, 0);
        assert!(!r.checking_offline);
    }

    #[test]
    fn settings_load_tolerates_missing_or_corrupt_and_saves_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "sb_twitch_settings_test_{}",
            std::process::id()
        ));
        let path = dir.join("twitch-settings.json");
        let _ = fs::remove_dir_all(&dir);

        // Missing file -> defaults
        assert!(TwitchSettings::load(&path) == TwitchSettings::default());

        // Corrupt file -> defaults
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "{not valid json!!!").unwrap();
        assert!(TwitchSettings::load(&path) == TwitchSettings::default());

        // Old settings and malformed ids retain the other preferences.
        for raw in [
            r#"{"volume":0.42}"#,
            r#"{"volume":0.42,"device_id":"BAD"}"#,
            r#"{"volume":0.42,"device_id":123}"#,
        ] {
            fs::write(&path, raw).unwrap();
            let loaded = TwitchSettings::load(&path);
            assert!(loaded.device_id.is_none());
            assert_eq!(loaded.volume, 0.42);
        }

        // Save and reload roundtrip
        let custom = TwitchSettings {
            device_id: Some(sb_twitch::new_device_id()),
            volume: 0.42,
            muted: true,
            preferred_quality: Some("720p60".into()),
            chat_visible: false,
            sidebar_collapsed: true,
            chat_timestamps: true,
            chat_font_size: 16,
            chat_animated_emotes: false,
            chat_readable_colors: false,
            chat_pause_on_hover: true,
            chat_show_deleted: true,
            chat_filter_words: "spam,bad".into(),
            frequent_emotes: vec!["KEKW".into(), "Kappa".into()],
            muted_notifications: vec!["alice".into()],
            followed_categories: vec!["just-chatting".into()],
        };
        custom.save_atomic(&path).unwrap();
        assert!(TwitchSettings::load(&path) == custom);

        let mut clamped = custom.clone();
        clamped.chat_font_size = 99;
        clamped.sanitize();
        assert_eq!(clamped.chat_font_size, 18);

        assert_eq!(name_color_rgb_opt("u", Some([10, 10, 10]), false), [10, 10, 10]);
        assert_ne!(name_color_rgb_opt("u", Some([10, 10, 10]), true), [10, 10, 10]);

        let hhmm = local_hhmm();
        assert_eq!(hhmm.len(), 5);
        assert_eq!(hhmm.as_bytes()[2], b':');

        let _ = fs::remove_dir_all(&dir);
    }
}
