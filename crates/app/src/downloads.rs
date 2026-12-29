//! Download list persistence, safe file naming, dangerous type checks, and Windows Shell helpers.
//!
//! Design goals:
//! - Pure Rust data & validation logic (unit-testable without WebView2 or Slint).
//! - Lazy load of `downloads.json` (zero startup RAM overhead).
//! - Atomic off-UI-thread writes via a lazily-spawned worker thread; respects `read_only`.
//! - Safe filenames (no path traversal, reserved Windows device names, trailing dots, bidi/control
//!   characters) and Windows-style collision suffixes (`" (1)"`).
//! - Opening files strictly goes through `ShellExecuteW` ONLY for completed files tracked in our
//!   list that still exist on disk, preserving Windows Mark of the Web and SmartScreen checks.

use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_DOWNLOAD_PROCESS_CRASHED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_FAILED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_HASH_MISMATCH,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NAME_TOO_LONG,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TOO_LARGE,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TOO_SHORT,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TRANSIENT_ERROR,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_INVALID_REQUEST,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CERTIFICATE_PROBLEM,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CONTENT_LENGTH_MISMATCH,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CROSS_ORIGIN_REDIRECT,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FAILED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_NO_RANGE,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNEXPECTED_RESPONSE,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED,
    COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN,
};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Downloads, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, IFileOpenDialog, IFileSaveDialog, IShellItem,
    KF_FLAG_DEFAULT, SHCreateItemFromParsingName, SHGetKnownFolderPath, SIGDN_FILESYSPATH,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_core::{HSTRING, PCWSTR, w};

pub const MAX_DOWNLOAD_ENTRIES: usize = 200;
const MAX_FILENAME_CHARS: usize = 180;
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

static DOWNLOADS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    InProgress,
    Paused,
    Completed,
    Canceled,
    Failed,
}

impl DownloadState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Canceled => "canceled",
            Self::Failed => "failed",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::InProgress | Self::Paused)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: u64,
    pub url: String,
    pub host: String,
    pub file_name: String,
    pub file_path: String,
    #[serde(default)]
    pub mime_type: String,
    pub total_bytes: Option<u64>,
    pub received_bytes: u64,
    pub state: DownloadState,
    #[serde(default)]
    pub error_text: String,
    pub started_unix: i64,
    pub finished_unix: Option<i64>,
}

impl DownloadItem {
    pub fn is_dangerous(&self) -> bool {
        is_dangerous_download(&self.file_name) || is_dangerous_download(&self.file_path)
    }

    pub fn file_exists(&self) -> bool {
        !self.file_path.is_empty() && Path::new(&self.file_path).is_file()
    }
}

// ============================================================================
// Filename safety, Content-Disposition parsing, collisions, dangerous types
// ============================================================================

/// Extracts a filename candidate from an HTTP `Content-Disposition` header value.
/// Prefers RFC 5987 `filename*` over `filename`.
pub fn extract_filename_from_content_disposition(header: &str) -> Option<String> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut plain_name: Option<String> = None;
    let mut ext_name: Option<String> = None;

    for part in split_cd_params(trimmed) {
        let Some((k_raw, v_raw)) = part.split_once('=') else {
            continue;
        };
        let key = k_raw.trim().to_ascii_lowercase();
        let val = v_raw.trim();
        if key == "filename*" {
            let unquoted = strip_quotes(val);
            // RFC 5987 format: charset'language'percent-encoded-value
            if let Some((_, rest)) = unquoted.split_once('\'')
                && let Some((_, encoded)) = rest.split_once('\'')
            {
                let decoded = percent_decode_utf8(encoded);
                if !decoded.trim().is_empty() {
                    ext_name = Some(decoded);
                }
            }
        } else if key == "filename" && plain_name.is_none() {
            let unquoted = unescape_quoted_string(val);
            if !unquoted.trim().is_empty() {
                plain_name = Some(unquoted);
            }
        }
    }

    ext_name.or(plain_name)
}

fn split_cd_params(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= input.len() {
        parts.push(&input[start..]);
    }
    parts
}

fn strip_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(s)
}

fn unescape_quoted_string(s: &str) -> String {
    let inner = strip_quotes(s);
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    out
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitizes an untrusted download filename so it is always a single safe Windows filename.
/// - Strips path components (`/`, `\`) and drive prefixes.
/// - Strips ASCII control chars, Unicode bidi/format overrides, and Windows forbidden chars.
/// - Trims leading/trailing whitespace and trailing dots.
/// - Defangs Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
/// - Caps filename length while preserving the extension.
pub fn sanitize_download_filename(raw: &str) -> String {
    // 1. Take only the last non-empty path component across both `/` and `\`.
    let last_segment = raw
        .split(['/', '\\'])
        .rev()
        .find(|seg| !seg.trim().is_empty())
        .unwrap_or("");

    // 2. Filter out control chars, bidi/zero-width format chars, and Windows forbidden characters.
    let mut cleaned = String::with_capacity(last_segment.len());
    for ch in last_segment.chars() {
        if is_forbidden_filename_char(ch) {
            continue;
        }
        if ch.is_whitespace() {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }

    // 3. Collapse runs of spaces and trim leading/trailing spaces and trailing dots.
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for ch in cleaned.chars() {
        if ch == ' ' {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }

    let mut name = collapsed.trim().trim_end_matches(['.', ' ']).to_string();
    // Strip leading dots if nothing remains or it's `.` / `..`.
    if name.chars().all(|c| c == '.' || c == ' ') {
        name.clear();
    }
    if name.starts_with("..") {
        name = name.trim_start_matches('.').trim().to_string();
    }

    if name.is_empty() {
        return "nedladdning".to_string();
    }

    // 4. Cap length while preserving extension.
    if name.chars().count() > MAX_FILENAME_CHARS {
        let (stem, ext) = split_filename_ext(&name);
        let ext_len = ext.chars().count();
        if !ext.is_empty() && ext_len <= 24 && ext_len < MAX_FILENAME_CHARS {
            let keep_stem: String = stem
                .chars()
                .take(MAX_FILENAME_CHARS - ext_len)
                .collect();
            let keep_stem = keep_stem.trim_end_matches(['.', ' ']);
            name = format!(
                "{}{}",
                if keep_stem.is_empty() {
                    "nedladdning"
                } else {
                    keep_stem
                },
                ext
            );
        } else {
            name = name
                .chars()
                .take(MAX_FILENAME_CHARS)
                .collect::<String>()
                .trim_end_matches(['.', ' '])
                .to_string();
            if name.is_empty() {
                return "nedladdning".to_string();
            }
        }
    }

    // 5. Defang Windows reserved device names (check base before the FIRST dot!).
    let base_before_first_dot = name.split('.').next().unwrap_or("").trim();
    if is_windows_reserved_name(base_before_first_dot) {
        name.insert(0, '_');
    }

    name
}

fn is_forbidden_filename_char(ch: char) -> bool {
    if ch.is_control() {
        return true;
    }
    // Bidi overrides/isolates, BOM, zero-width format characters (RTLO spoofing protection).
    if matches!(
        ch,
        '\u{061C}'
            | '\u{00AD}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{E0000}'..='\u{E007F}'
            | '\u{FEFF}'
    ) {
        return true;
    }
    matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
}

fn is_windows_reserved_name(base: &str) -> bool {
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "COM0"
            | "LPT0"
            | "COM\u{B9}"
            | "COM\u{B2}"
            | "COM\u{B3}"
            | "LPT\u{B9}"
            | "LPT\u{B2}"
            | "LPT\u{B3}"
    )
}

/// Splits a filename into `(stem, ext)` where `ext` includes the leading `.` (e.g. `".pdf"`).
/// Leading dotfiles like `".gitignore"` have empty `ext`.
pub fn split_filename_ext(name: &str) -> (&str, &str) {
    if let Some(dot) = name.rfind('.')
        && dot > 0
        && dot + 1 < name.len()
    {
        return (&name[..dot], &name[dot..]);
    }
    (name, "")
}

/// Chooses the best sanitized filename from Content-Disposition, WebView2's suggested path, and URL.
pub fn choose_download_filename(
    content_disposition: &str,
    default_result_path: &str,
    uri: &str,
) -> String {
    if let Some(cd_name) = extract_filename_from_content_disposition(content_disposition) {
        let safe = sanitize_download_filename(&cd_name);
        if safe != "nedladdning" {
            return safe;
        }
    }
    if !default_result_path.trim().is_empty() {
        let safe = sanitize_download_filename(default_result_path);
        if safe != "nedladdning" {
            return safe;
        }
    }
    if let Some(from_url) = extract_filename_from_url(uri) {
        let safe = sanitize_download_filename(&from_url);
        if safe != "nedladdning" {
            return safe;
        }
    }
    "nedladdning".to_string()
}

fn extract_filename_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let path_part = without_query
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(without_query);
    let (_, path) = path_part.split_once('/')?;
    let last = path.rsplit('/').find(|s| !s.is_empty())?;
    let decoded = percent_decode_utf8(last);
    if decoded.trim().is_empty() {
        None
    } else {
        Some(decoded)
    }
}

/// Resolves a collision-free file path in `dir` using `" (1)"`, `" (2)"`, ... suffixes.
/// Checks both disk existence and `reserved_lower` (lowercased paths of currently starting/active downloads).
pub fn resolve_collision_free_path(
    dir: &Path,
    safe_name: &str,
    reserved_lower: &HashSet<String>,
) -> PathBuf {
    let safe = sanitize_download_filename(safe_name);
    let candidate = dir.join(&safe);
    if !path_taken(&candidate, reserved_lower) {
        return candidate;
    }

    let (stem, ext) = split_filename_ext(&safe);
    for n in 1..=9_999u32 {
        let next_name = format!("{stem} ({n}){ext}");
        let next_path = dir.join(&next_name);
        if !path_taken(&next_path, reserved_lower) {
            return next_path;
        }
    }

    let ts = now_unix_secs();
    dir.join(format!("{stem} ({ts}){ext}"))
}

fn path_taken(path: &Path, reserved_lower: &HashSet<String>) -> bool {
    let key = path.to_string_lossy().to_lowercase();
    reserved_lower.contains(&key) || fs::symlink_metadata(path).is_ok()
}

/// Returns `true` if `file_name` has an executable, script, installer, or shortcut extension
/// that must require an in-page confirmation step before opening.
pub fn is_dangerous_download(file_name: &str) -> bool {
    let trimmed = file_name.trim().trim_end_matches(['.', ' ']);
    let (_, ext_with_dot) = split_filename_ext(trimmed);
    let Some(ext) = ext_with_dot.strip_prefix('.') else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "exe"
            | "msi"
            | "msp"
            | "msu"
            | "bat"
            | "cmd"
            | "com"
            | "scr"
            | "pif"
            | "ps1"
            | "psm1"
            | "psd1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "wsf"
            | "wsh"
            | "hta"
            | "cpl"
            | "msc"
            | "jar"
            | "reg"
            | "inf"
            | "lnk"
            | "url"
            | "scf"
            | "sh"
            | "dll"
            | "sys"
            | "drv"
            | "ocx"
            | "chm"
            | "iso"
            | "img"
            | "vhd"
            | "vhdx"
            | "appx"
            | "msix"
            | "appinstaller"
            | "py"
            | "pyw"
            | "rb"
            | "pl"
            | "application"
            | "appref-ms"
            | "appxbundle"
            | "msixbundle"
            | "diagcab"
            | "gadget"
            | "ahk"
            | "vb"
            | "ws"
            | "wsc"
            | "sct"
            | "shb"
            | "shs"
            | "xll"
            | "xbap"
            | "xnk"
            | "ps1xml"
            | "psc1"
            | "mst"
            | "hlp"
            | "website"
            | "desktop"
            | "theme"
            | "themepack"
            | "settingcontent-ms"
            | "library-ms"
            | "search-ms"
            | "searchconnector-ms"
    )
}

/// The form of a source URL that is kept in `downloads.json`: no user name or password, and a
/// bounded length (`data:` URLs can be many megabytes).
pub fn stored_url(url: &str) -> String {
    const MAX_URL_CHARS: usize = 2000;
    let mut out = url.trim().to_string();
    if let Some(scheme_end) = out.find("://") {
        let start = scheme_end + 3;
        let end = out[start..]
            .find(['/', '?', '#'])
            .map_or(out.len(), |i| start + i);
        if let Some(at) = out[start..end].rfind('@') {
            out.replace_range(start..=start + at, "");
        }
    }
    if let Some((cut, _)) = out.char_indices().nth(MAX_URL_CHARS) {
        out.truncate(cut);
    }
    out
}

pub fn host_from_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        return String::new();
    }
    let rest = trimmed
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(trimmed);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_else(|| host_port.to_string())
    } else {
        host_port
            .split(':')
            .next()
            .unwrap_or(host_port)
            .to_ascii_lowercase()
    }
}

// ============================================================================
// Swedish human-readable formatting helpers
// ============================================================================

pub fn format_bytes_sv(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB).replace('.', ",")
    } else if b >= MB {
        format!("{:.1} MB", b / MB).replace('.', ",")
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speed_sv(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 1.0 {
        return String::new();
    }
    format!("{}/s", format_bytes_sv(bytes_per_sec.round() as u64))
}

pub fn format_eta_sv(secs: u64) -> String {
    if secs < 60 {
        format!("~{} s kvar", secs.max(1))
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem >= 10 && mins < 10 {
            format!("~{mins} min {rem} s kvar")
        } else {
            format!("~{mins} min kvar")
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        if mins > 0 {
            format!("~{hours} tim {mins} min kvar")
        } else {
            format!("~{hours} tim kvar")
        }
    }
}

pub fn interrupt_reason_sv(reason: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON) -> String {
    let msg = match reason {
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NONE => "",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED => "Avbruten",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED => "Pausad",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => "Avbruten när webbläsaren stängdes",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED => "Åtkomst nekad till målfilen",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => "Otillräckligt diskutrymme",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NAME_TOO_LONG => "Filnamnet är för långt",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TOO_LARGE => "Filen är för stor",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS => "Blockerad som skadlig fil",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => {
            "Säkerhetskontrollen misslyckades"
        }
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY => "Blockerad av princip",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TRANSIENT_ERROR
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_FAILED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_TOO_SHORT
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_HASH_MISMATCH => "Filfel vid skrivning",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED => "Nätverket kopplades från",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT => "Nätverks-timeout",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN => "Servern svarar inte",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_INVALID_REQUEST => "Nätverksfel",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN => "Åtkomst nekad av servern (403)",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED => "Inloggning krävs (401)",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CERTIFICATE_PROBLEM => "Certifikatfel",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FAILED
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_BAD_CONTENT
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CONTENT_LENGTH_MISMATCH
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_CROSS_ORIGIN_REDIRECT
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_NO_RANGE
        | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNEXPECTED_RESPONSE => "Serverfel",
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_DOWNLOAD_PROCESS_CRASHED => {
            "Nedladdningsprocessen avslutades oväntat"
        }
        _ => "Nedladdningen avbröts",
    };
    msg.to_string()
}

// ============================================================================
// Persistence (`downloads.json`, lazy load, cap 200, atomic off-UI-thread writes)
// ============================================================================

#[derive(Debug, Default, Serialize, Deserialize)]
struct DownloadsFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default = "default_next_id")]
    next_id: u64,
    #[serde(default)]
    items: Vec<serde_json::Value>,
}

fn default_version() -> u32 {
    1
}

fn default_next_id() -> u64 {
    1
}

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

pub struct DownloadStore {
    path: PathBuf,
    read_only: bool,
    loaded: bool,
    next_id: u64,
    /// Stored newest-first.
    items: Vec<DownloadItem>,
    shared: Arc<WriterShared>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl DownloadStore {
    /// Creates a lazy store: reads NOTHING from disk and spawns ZERO threads at startup.
    pub fn new(data_dir: PathBuf, read_only: bool) -> Self {
        let path = data_dir.join("downloads.json");
        Self {
            path: path.clone(),
            read_only,
            loaded: false,
            next_id: 1,
            items: Vec::new(),
            shared: Arc::new(WriterShared {
                path,
                state: Mutex::new(WriterState::default()),
                cv: Condvar::new(),
            }),
            handle: Mutex::new(None),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return;
        };
        let Ok(file) = serde_json::from_str::<DownloadsFile>(&raw) else {
            return;
        };
        let mut max_id = 0u64;
        let mut items = Vec::with_capacity(file.items.len().min(MAX_DOWNLOAD_ENTRIES));
        let mut changed = false;
        for val in file.items {
            let Ok(mut item) = serde_json::from_value::<DownloadItem>(val) else {
                changed = true;
                continue;
            };
            if item.id == 0 {
                max_id += 1;
                item.id = max_id;
                changed = true;
            } else {
                max_id = max_id.max(item.id);
            }
            if item.state.is_active() {
                // Active operations cannot survive a process restart.
                item.state = DownloadState::Failed;
                if item.error_text.is_empty() {
                    item.error_text = "Avbruten innan den hann slutföras".to_string();
                }
                changed = true;
            }
            items.push(item);
            if items.len() >= MAX_DOWNLOAD_ENTRIES {
                break;
            }
        }
        self.next_id = file.next_id.max(max_id.saturating_add(1)).max(1);
        self.items = items;
        if changed {
            self.persist();
        }
    }

    pub fn items(&mut self) -> &[DownloadItem] {
        self.ensure_loaded();
        &self.items
    }

    pub fn items_if_loaded(&self) -> &[DownloadItem] {
        &self.items
    }

    pub fn get(&mut self, id: u64) -> Option<&DownloadItem> {
        self.ensure_loaded();
        self.items.iter().find(|i| i.id == id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_download(
        &mut self,
        url: String,
        file_name: String,
        file_path: String,
        mime_type: String,
        total_bytes: Option<u64>,
    ) -> u64 {
        self.ensure_loaded();
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let host = host_from_url(&url);
        let url = stored_url(&url);
        let item = DownloadItem {
            id,
            url,
            host,
            file_name,
            file_path,
            mime_type,
            total_bytes,
            received_bytes: 0,
            state: DownloadState::InProgress,
            error_text: String::new(),
            started_unix: now_unix_secs(),
            finished_unix: None,
        };
        self.items.insert(0, item);
        self.enforce_cap();
        self.persist();
        id
    }

    pub fn update_progress(&mut self, id: u64, received: u64, total: Option<u64>) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.received_bytes = received;
            if total.is_some() {
                item.total_bytes = total;
            }
        }
    }

    pub fn set_state(
        &mut self,
        id: u64,
        state: DownloadState,
        error_text: String,
        received: Option<u64>,
        total: Option<u64>,
    ) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.state = state;
            item.error_text = error_text;
            if let Some(r) = received {
                item.received_bytes = r;
            }
            if total.is_some() {
                item.total_bytes = total;
            }
            if !state.is_active() && item.finished_unix.is_none() {
                item.finished_unix = Some(now_unix_secs());
            }
            self.persist();
        }
    }

    pub fn remove(&mut self, id: u64) -> bool {
        self.ensure_loaded();
        let before = self.items.len();
        self.items.retain(|i| i.id != id);
        let changed = self.items.len() != before;
        if changed {
            self.persist();
        }
        changed
    }

    /// Removes all non-active (completed, canceled, failed) downloads from the list.
    pub fn clear_finished(&mut self) -> usize {
        self.ensure_loaded();
        let before = self.items.len();
        self.items.retain(|i| i.state.is_active());
        let removed = before - self.items.len();
        if removed > 0 {
            self.persist();
        }
        removed
    }

    fn enforce_cap(&mut self) {
        while self.items.len() > MAX_DOWNLOAD_ENTRIES {
            // Drop oldest finished item first; only drop an active one if all 200 are active.
            if let Some(pos) = self.items.iter().rposition(|i| !i.state.is_active()) {
                self.items.remove(pos);
            } else {
                self.items.pop();
            }
        }
    }

    pub fn persist(&self) {
        if self.read_only || !self.loaded {
            return;
        }
        let values: Vec<serde_json::Value> = self
            .items
            .iter()
            .filter_map(|i| serde_json::to_value(i).ok())
            .collect();
        let file = DownloadsFile {
            version: 1,
            next_id: self.next_id,
            items: values,
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&file) else {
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
            .name("sb-downloads-io".to_string())
            .spawn(move || downloads_worker_loop(shared))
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

impl Drop for DownloadStore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn downloads_worker_loop(shared: Arc<WriterShared>) {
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
    let seq = DOWNLOADS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "downloads.json".to_string());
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

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ============================================================================
// Windows Shell & Native Dialog Helpers
// ============================================================================

/// Returns the user's Windows Downloads folder (via `SHGetKnownFolderPath`), with safe fallback.
pub fn default_downloads_dir() -> PathBuf {
    unsafe {
        if let Ok(pwstr) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None)
        {
            let path = pwstr.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            if let Some(p) = path
                && !p.as_os_str().is_empty()
            {
                return p;
            }
        }
    }
    std::env::var_os("USERPROFILE")
        .map(|u| PathBuf::from(u).join("Downloads"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Opens a verified downloaded file via `ShellExecuteW` (preserving MOTW & SmartScreen).
/// Caller MUST verify the item belongs to our `DownloadStore` and is `Completed`.
pub fn shell_open_file(hwnd: Option<isize>, path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("Filen finns inte längre på disken.".to_string());
    }
    let path_h = HSTRING::from(path.as_os_str());
    let owner = hwnd.map(|h| HWND(h as *mut c_void));
    let res = unsafe {
        ShellExecuteW(
            owner,
            w!("open"),
            PCWSTR(path_h.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        return Err(format!("Kunde inte öppna filen (kod {}).", res.0 as isize));
    }
    Ok(())
}

/// Opens a directory in Windows Explorer via `ShellExecuteW`.
pub fn shell_open_folder(hwnd: Option<isize>, dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err("Mappen finns inte.".to_string());
    }
    let dir_h = HSTRING::from(dir.as_os_str());
    let owner = hwnd.map(|h| HWND(h as *mut c_void));
    let res = unsafe {
        ShellExecuteW(
            owner,
            w!("explore"),
            PCWSTR(dir_h.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as isize) <= 32 {
        return Err(format!("Kunde inte öppna mappen (kod {}).", res.0 as isize));
    }
    Ok(())
}

/// Opens Explorer and selects `file_path` via `SHOpenFolderAndSelectItems`.
/// Falls back to opening the parent folder if the file no longer exists.
pub fn shell_show_in_folder(hwnd: Option<isize>, file_path: &Path) -> Result<(), String> {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ILCreateFromPathW(psz_path: *const u16) -> *mut c_void;
        fn ILFree(pidl: *mut c_void);
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *const c_void,
            cidl: u32,
            apidl: *const *const c_void,
            dw_flags: u32,
        ) -> i32;
    }

    if !file_path.exists() {
        if let Some(parent) = file_path.parent()
            && parent.is_dir()
        {
            return shell_open_folder(hwnd, parent);
        }
        return Err("Filen finns inte längre på disken.".to_string());
    }
    let path_h = HSTRING::from(file_path.as_os_str());
    unsafe {
        let pidl = ILCreateFromPathW(path_h.as_ptr());
        if pidl.is_null() {
            if let Some(parent) = file_path.parent()
                && parent.is_dir()
            {
                return shell_open_folder(hwnd, parent);
            }
            return Err("Kunde inte hitta filen i Utforskaren.".to_string());
        }
        let hr = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
        ILFree(pidl);
        if hr < 0
            && let Some(parent) = file_path.parent()
            && parent.is_dir()
        {
            return shell_open_folder(hwnd, parent);
        }
    }
    Ok(())
}

/// Runs the native Windows Save File dialog on a dedicated STA thread (never call on the UI thread!).
/// Returns `Ok(Some(path))` if the user chose a location, `Ok(None)` if canceled.
pub fn show_save_file_dialog_blocking(
    owner: Option<isize>,
    initial_dir: &Path,
    default_filename: &str,
) -> Result<Option<PathBuf>, String> {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let need_uninit = com_hr.is_ok();

    let result = (|| -> Result<Option<PathBuf>, String> {
        let dialog: IFileSaveDialog =
            unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("Kunde inte öppna Spara-dialogen: {e}"))?;
        unsafe {
            let opts = dialog.GetOptions().unwrap_or_default();
            let _ = dialog.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT | FOS_PATHMUSTEXIST);
            let _ = dialog.SetTitle(w!("Spara som"));
            let name_h = HSTRING::from(default_filename);
            let _ = dialog.SetFileName(PCWSTR(name_h.as_ptr()));

            if initial_dir.is_dir() {
                let dir_h = HSTRING::from(initial_dir.as_os_str());
                if let Ok(folder_item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(dir_h.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&folder_item);
                }
            }

            // Owned by the browser window: same monitor, and always above it.
            match dialog.Show(owner.map(|h| HWND(h as *mut c_void))) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
                Err(e) => return Err(format!("Spara-dialogen avbröts: {e}")),
            }

            let item = dialog
                .GetResult()
                .map_err(|e| format!("Kunde inte läsa vald sökväg: {e}"))?;
            let pwstr = item
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|e| format!("Kunde inte läsa filnamn: {e}"))?;
            let path = pwstr.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            Ok(path)
        }
    })();

    if need_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Runs the native Windows Folder Picker dialog on a dedicated STA thread.
pub fn show_pick_folder_dialog_blocking(
    owner: Option<isize>,
    initial_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    show_pick_folder_dialog_with_title_blocking(owner, initial_dir, "Välj nedladdningsmapp")
}

/// Runs the native Windows Folder Picker dialog with a custom title on a dedicated STA thread.
pub fn show_pick_folder_dialog_with_title_blocking(
    owner: Option<isize>,
    initial_dir: &Path,
    title: &str,
) -> Result<Option<PathBuf>, String> {
    let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let need_uninit = com_hr.is_ok();

    let result = (|| -> Result<Option<PathBuf>, String> {
        let dialog: IFileOpenDialog =
            unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("Kunde inte öppna mappväljaren: {e}"))?;
        unsafe {
            let opts = dialog.GetOptions().unwrap_or_default();
            let _ = dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
            let title_h = HSTRING::from(title);
            let _ = dialog.SetTitle(PCWSTR(title_h.as_ptr()));

            if initial_dir.is_dir() {
                let dir_h = HSTRING::from(initial_dir.as_os_str());
                if let Ok(folder_item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(dir_h.as_ptr()), None)
                {
                    let _ = dialog.SetFolder(&folder_item);
                }
            }

            // Owned by the browser window: same monitor, and always above it.
            match dialog.Show(owner.map(|h| HWND(h as *mut c_void))) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
                Err(e) => return Err(format!("Mappväljaren avbröts: {e}")),
            }

            let item = dialog
                .GetResult()
                .map_err(|e| format!("Kunde inte läsa vald mapp: {e}"))?;
            let pwstr = item
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(|e| format!("Kunde inte läsa mappsökväg: {e}"))?;
            let path = pwstr.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            Ok(path)
        }
    })();

    if need_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "sb_dl_test_{name}_{}_{}",
            std::process::id(),
            DOWNLOADS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn sanitizes_reserved_trailing_dots_separators_bidi_and_control_chars() {
        // Reserved Windows device names
        assert_eq!(sanitize_download_filename("CON"), "_CON");
        assert_eq!(sanitize_download_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_download_filename("NUL.exe"), "_NUL.exe");
        assert_eq!(sanitize_download_filename("LPT1.pdf"), "_LPT1.pdf");
        assert_eq!(sanitize_download_filename("com9.tar.gz"), "_com9.tar.gz");

        // Path traversal and separators
        assert_eq!(sanitize_download_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_download_filename("C:\\Windows\\System32\\evil.dll"),
            "evil.dll"
        );
        assert_eq!(sanitize_download_filename("a/b/c/report.pdf"), "report.pdf");

        // Trailing dots and spaces
        assert_eq!(sanitize_download_filename("document.pdf...  "), "document.pdf");
        assert_eq!(sanitize_download_filename("..."), "nedladdning");
        assert_eq!(sanitize_download_filename(".."), "nedladdning");
        assert_eq!(sanitize_download_filename("   "), "nedladdning");

        // Bidi override (RTLO) and control characters
        assert_eq!(
            sanitize_download_filename("invoice\u{202E}fdp.exe"),
            "invoicefdp.exe"
        );
        assert_eq!(
            sanitize_download_filename("bad\x00\x07\nname\u{2066}.txt"),
            "badname.txt"
        );
        assert_eq!(
            sanitize_download_filename("a<b>c:d\"e|f?g*h.txt"),
            "abcdefgh.txt"
        );
    }

    #[test]
    fn parses_content_disposition_headers() {
        assert_eq!(
            extract_filename_from_content_disposition(
                "attachment; filename=\"rapport 2026.pdf\""
            )
            .as_deref(),
            Some("rapport 2026.pdf")
        );
        assert_eq!(
            extract_filename_from_content_disposition(
                "attachment; filename=\"fallback.txt\"; filename*=UTF-8''%C3%A5%C3%A4%C3%B6%20fil.txt"
            )
            .as_deref(),
            Some("åäö fil.txt")
        );
        assert_eq!(
            choose_download_filename(
                "attachment; filename=\"../../CON.txt...\"",
                "C:\\tmp\\other.bin",
                "http://127.0.0.1/dl"
            ),
            "_CON.txt"
        );
    }

    #[test]
    fn resolves_name_collisions_with_numbered_suffixes() {
        let dir = temp_dir("collisions");
        let mut reserved = HashSet::new();

        let p0 = resolve_collision_free_path(&dir, "test.txt", &reserved);
        assert_eq!(p0, dir.join("test.txt"));
        fs::write(&p0, b"a").unwrap();

        let p1 = resolve_collision_free_path(&dir, "test.txt", &reserved);
        assert_eq!(p1, dir.join("test (1).txt"));
        reserved.insert(p1.to_string_lossy().to_lowercase());

        // Reserved in memory (in-flight download) also avoids collision!
        let p2 = resolve_collision_free_path(&dir, "test.txt", &reserved);
        assert_eq!(p2, dir.join("test (2).txt"));

        // Filename without extension
        let f0 = resolve_collision_free_path(&dir, "README", &reserved);
        assert_eq!(f0, dir.join("README"));
        fs::write(&f0, b"b").unwrap();
        let f1 = resolve_collision_free_path(&dir, "README", &reserved);
        assert_eq!(f1, dir.join("README (1)"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identifies_dangerous_file_types() {
        for name in [
            "setup.exe",
            "INSTALLER.MSI",
            "script.bat",
            "run.ps1",
            "evil.cmd",
            "macro.vbs",
            "link.lnk",
            "disk.iso",
            "app.jar",
            "file.exe...",
        ] {
            assert!(is_dangerous_download(name), "expected dangerous: {name}");
        }
        for name in [
            "photo.png",
            "report.pdf",
            "notes.txt",
            "archive.zip",
            "video.mp4",
            "README",
        ] {
            assert!(!is_dangerous_download(name), "expected safe: {name}");
        }
    }

    #[test]
    fn download_store_persists_caps_at_200_and_handles_restart_and_readonly() {
        let dir = temp_dir("store");
        {
            let mut store = DownloadStore::new(dir.clone(), false);
            assert!(!store.is_loaded());
            for i in 0..205 {
                let id = store.add_download(
                    format!("https://example.com/file{i}.txt"),
                    format!("file{i}.txt"),
                    dir.join(format!("file{i}.txt")).to_string_lossy().into_owned(),
                    "text/plain".into(),
                    Some(100),
                );
                if i < 204 {
                    store.set_state(id, DownloadState::Completed, String::new(), Some(100), Some(100));
                }
            }
            assert_eq!(store.items().len(), MAX_DOWNLOAD_ENTRIES);
            store.flush();
            store.shutdown();
        }

        // Reload: in-progress item #205 becomes Failed on restart; total stays <= 200.
        {
            let mut store = DownloadStore::new(dir.clone(), false);
            let items = store.items();
            assert_eq!(items.len(), MAX_DOWNLOAD_ENTRIES);
            assert_eq!(items[0].file_name, "file204.txt");
            assert_eq!(items[0].state, DownloadState::Failed);
            assert_eq!(items[1].state, DownloadState::Completed);

            let first_id = items[0].id;
            assert!(store.remove(first_id));
            assert_eq!(store.items().len(), MAX_DOWNLOAD_ENTRIES - 1);
            let cleared = store.clear_finished();
            assert_eq!(cleared, MAX_DOWNLOAD_ENTRIES - 1);
            assert!(store.items().is_empty());
            store.flush();
            store.shutdown();
        }

        // Read-only writes nothing.
        let ro_dir = temp_dir("ro_store");
        let mut ro = DownloadStore::new(ro_dir.clone(), true);
        ro.add_download(
            "https://example.com/a.txt".into(),
            "a.txt".into(),
            "a.txt".into(),
            "text/plain".into(),
            Some(10),
        );
        ro.flush();
        ro.shutdown();
        assert!(!ro_dir.join("downloads.json").exists());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ro_dir);
    }
}
