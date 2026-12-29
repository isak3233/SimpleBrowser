//! Unpacked WebView2 browser extension manifest parsing, metadata persistence, icon decoding,
//! and lazy owned popup window hosting.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::mem::size_of;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, ICoreWebView2Environment,
};
use webview2_com::{AcceleratorKeyPressedEventHandler, WindowCloseRequestedEventHandler};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateSolidBrush, GetMonitorInfoW, HBRUSH, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA,
    GetClientRect, IsChild, IsWindow, RegisterClassW, SW_SHOW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SWP_NOZORDER, WA_INACTIVE, WM_ACTIVATE,
    WM_CLOSE, WM_NCDESTROY, WNDCLASSW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows_core::{BOOL, w};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{Rect, Theme, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows};

use crate::web::{ParentHwndHandle, WebViewExtensionInfo};
use crate::{ExtensionRow, ToolbarExtensionItem};

const MAX_MANIFEST_BYTES: u64 = 512 * 1024;
const MAX_LOCALES_BYTES: u64 = 256 * 1024;
const MAX_ICON_BYTES: u64 = 256 * 1024;
const ICON_MAX_DIM: u32 = 32;
pub const MAX_TOOLBAR_EXTENSIONS: usize = 6;
const POPUP_DEFAULT_WIDTH_LOGICAL: f32 = 380.0;
const POPUP_DEFAULT_HEIGHT_LOGICAL: f32 = 500.0;
const POPUP_EDGE_MARGIN_LOGICAL: f32 = 6.0;
const POPUP_GAP_LOGICAL: f32 = 4.0;
const DWM_BORDER_COLORREF: u32 = 0x0041_3936;
const BG_WINDOW_COLORREF: COLORREF = COLORREF(0x0022_1F1E);

static EXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_version: u8,
    pub default_popup: Option<String>,
    pub default_title: Option<String>,
    pub options_page: Option<String>,
    pub icon_rel_path: Option<String>,
}

/// Validates a manifest-relative path so it cannot escape the extension folder.
pub fn sanitize_extension_rel_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    // Reject URL schemes or Windows drive letters / UNC paths.
    if trimmed.contains(':') || trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    let stripped = normalized.trim_start_matches('/');
    if stripped.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Normal(s) => {
                let text = s.to_str()?;
                if text.is_empty() {
                    return None;
                }
                parts.push(text);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn load_locale_messages(dir: &Path, default_locale: Option<&str>) -> HashMap<String, String> {
    let mut candidates: Vec<&str> = Vec::new();
    candidates.push("sv");
    candidates.push("en");
    if let Some(def) = default_locale {
        let ok = !def.is_empty()
            && def
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if ok && def != "sv" && def != "en" {
            candidates.push(def);
        }
    }
    for locale in candidates {
        let path = dir.join("_locales").join(locale).join("messages.json");
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_LOCALES_BYTES {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let mut out = HashMap::new();
        for (k, v) in map {
            if let Some(msg) = v.get("message").and_then(Value::as_str) {
                out.insert(k.to_ascii_lowercase(), msg.to_string());
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    HashMap::new()
}

fn resolve_msg(raw: &str, messages: &HashMap<String, String>) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix("__MSG_")
        .and_then(|s| s.strip_suffix("__"))
        && let Some(resolved) = messages.get(&inner.to_ascii_lowercase())
    {
        return resolved.clone();
    }
    trimmed.to_string()
}

fn pick_icon_path(dir: &Path, value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(s) => {
            let rel = sanitize_extension_rel_path(s)?;
            if dir.join(&rel).is_file() {
                Some(rel)
            } else {
                None
            }
        }
        Value::Object(map) => {
            const PREFERRED: [&str; 6] = ["32", "48", "24", "16", "64", "128"];
            for key in PREFERRED {
                if let Some(raw) = map.get(key).and_then(Value::as_str)
                    && let Some(rel) = sanitize_extension_rel_path(raw)
                    && dir.join(&rel).is_file()
                {
                    return Some(rel);
                }
            }
            for raw in map.values().filter_map(Value::as_str) {
                if let Some(rel) = sanitize_extension_rel_path(raw)
                    && dir.join(&rel).is_file()
                {
                    return Some(rel);
                }
            }
            None
        }
        _ => None,
    }
}

/// Parses and validates an unpacked browser extension's `manifest.json`.
pub fn parse_unpacked_manifest(dir: &Path) -> Result<ParsedManifest, String> {
    if !dir.is_dir() {
        return Err("Vald sökväg är inte en mapp.".to_string());
    }
    let manifest_path = dir.join("manifest.json");
    let meta = fs::metadata(&manifest_path)
        .map_err(|_| "Mappen innehåller ingen manifest.json.".to_string())?;
    if !meta.is_file() {
        return Err("manifest.json är inte en vanlig fil.".to_string());
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err("manifest.json är för stor (max 512 KB).".to_string());
    }
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Kunde inte läsa manifest.json: {e}"))?;
    let root: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Ogiltig JSON i manifest.json: {e}"))?;
    let obj = root
        .as_object()
        .ok_or_else(|| "manifest.json måste vara ett JSON-objekt.".to_string())?;

    let mv = obj
        .get("manifest_version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "manifest_version saknas i manifest.json.".to_string())?;
    let manifest_version = match mv {
        2 => 2u8,
        3 => 3u8,
        _ => {
            return Err(format!(
                "manifest_version {mv} stöds inte (endast MV2 och MV3)."
            ));
        }
    };

    let default_locale = obj.get("default_locale").and_then(Value::as_str);
    let messages = load_locale_messages(dir, default_locale);

    let name_raw = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "Tillägget saknar namn i manifest.json.".to_string())?;
    let name = resolve_msg(name_raw, &messages);
    if name.is_empty() {
        return Err("Tilläggets namn får inte vara tomt.".to_string());
    }

    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(|s| resolve_msg(s, &messages))
        .unwrap_or_default();

    let action_obj = obj
        .get("action")
        .or_else(|| obj.get("browser_action"))
        .or_else(|| obj.get("page_action"))
        .and_then(Value::as_object);

    let default_popup = action_obj
        .and_then(|a| a.get("default_popup"))
        .and_then(Value::as_str)
        .and_then(sanitize_extension_rel_path);

    let default_title = action_obj
        .and_then(|a| a.get("default_title"))
        .and_then(Value::as_str)
        .map(|s| resolve_msg(s, &messages))
        .filter(|s| !s.is_empty());

    let options_page = obj
        .get("options_ui")
        .and_then(|o| o.get("page"))
        .or_else(|| obj.get("options_page"))
        .and_then(Value::as_str)
        .and_then(sanitize_extension_rel_path);

    let icon_rel_path = pick_icon_path(
        dir,
        obj.get("action").and_then(|a| a.get("default_icon")),
    )
    .or_else(|| {
        pick_icon_path(
            dir,
            obj.get("browser_action")
                .and_then(|a| a.get("default_icon")),
        )
    })
    .or_else(|| pick_icon_path(dir, obj.get("icons")));

    Ok(ParsedManifest {
        name,
        version,
        description,
        manifest_version,
        default_popup,
        default_title,
        options_page,
        icon_rel_path,
    })
}

/// Decodes a PNG extension icon into a Slint image capped at 32×32 RGBA.
pub fn decode_extension_icon(dir: &Path, rel_path: &str) -> Option<Image> {
    let rel = sanitize_extension_rel_path(rel_path)?;
    let full = dir.join(rel);
    let meta = fs::metadata(&full).ok()?;
    if !meta.is_file() || meta.len() > MAX_ICON_BYTES {
        return None;
    }
    let bytes = fs::read(&full).ok()?;
    let (w, h, rgba) = decode_png_rgba(&bytes)?;
    let (dw, dh, scaled) = downscale_rgba(w, h, &rgba, ICON_MAX_DIM);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(dw, dh);
    buf.make_mut_bytes().copy_from_slice(&scaled);
    Some(Image::from_rgba8(buf))
}

fn decode_png_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 || info.width > 1024 || info.height > 1024 {
        return None;
    }
    let out_size = reader.output_buffer_size()?;
    if out_size > 4 * 1024 * 1024 {
        return None;
    }
    let mut raw = vec![0u8; out_size];
    let frame = reader.next_frame(&mut raw).ok()?;
    let data = &raw[..frame.buffer_size()];
    let w = frame.width;
    let h = frame.height;
    let rgba = match frame.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &[r, g, b] in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &[g, a] in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    if rgba.len() != (w as usize) * (h as usize) * 4 {
        return None;
    }
    Some((w, h, rgba))
}

fn downscale_rgba(w: u32, h: u32, rgba: &[u8], max_dim: u32) -> (u32, u32, Vec<u8>) {
    if w <= max_dim && h <= max_dim {
        return (w, h, rgba.to_vec());
    }
    let scale = (w.max(h) as f32) / (max_dim as f32);
    let nw = ((w as f32) / scale).round().clamp(1.0, max_dim as f32) as u32;
    let nh = ((h as f32) / scale).round().clamp(1.0, max_dim as f32) as u32;
    let mut out = vec![0u8; (nw as usize) * (nh as usize) * 4];
    for ny in 0..nh {
        let y0 = ((ny as u64) * (h as u64) / (nh as u64)) as u32;
        let y1 = (((ny + 1) as u64) * (h as u64) / (nh as u64))
            .max(y0 as u64 + 1)
            .min(h as u64) as u32;
        for nx in 0..nw {
            let x0 = ((nx as u64) * (w as u64) / (nw as u64)) as u32;
            let x1 = (((nx + 1) as u64) * (w as u64) / (nw as u64))
                .max(x0 as u64 + 1)
                .min(w as u64) as u32;
            let (mut sr, mut sg, mut sb, mut sa, mut count) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let idx = ((sy * w + sx) as usize) * 4;
                    let a = rgba[idx + 3] as u64;
                    sr += rgba[idx] as u64 * a;
                    sg += rgba[idx + 1] as u64 * a;
                    sb += rgba[idx + 2] as u64 * a;
                    sa += a;
                    count += 1;
                }
            }
            let out_idx = ((ny * nw + nx) as usize) * 4;
            if let Some(r) = sr.checked_div(sa) {
                out[out_idx] = r.min(255) as u8;
                out[out_idx + 1] = (sg / sa).min(255) as u8;
                out[out_idx + 2] = (sb / sa).min(255) as u8;
                out[out_idx + 3] = (sa / count.max(1)).min(255) as u8;
            }
        }
    }
    (nw, nh, out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRecord {
    pub id: String,
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub manifest_version: u8,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub pinned: bool,
    #[serde(default)]
    pub default_popup: Option<String>,
    #[serde(default)]
    pub options_page: Option<String>,
    #[serde(default)]
    pub icon_rel_path: Option<String>,
}

fn default_true() -> bool {
    true
}

impl ExtensionRecord {
    pub fn popup_url(&self) -> Option<String> {
        let rel = sanitize_extension_rel_path(self.default_popup.as_deref()?)?;
        Some(format!("chrome-extension://{}/{}", self.id, rel))
    }

    pub fn options_url(&self) -> Option<String> {
        let rel = sanitize_extension_rel_path(self.options_page.as_deref()?)?;
        Some(format!("chrome-extension://{}/{}", self.id, rel))
    }
}

pub fn extensions_path(data_dir: &Path) -> PathBuf {
    data_dir.join("extensions.json")
}

pub struct ExtensionStore {
    path: PathBuf,
    read_only: bool,
    records: Vec<ExtensionRecord>,
    icons: HashMap<String, Option<Image>>,
}

impl ExtensionStore {
    pub fn load(data_dir: &Path, read_only: bool) -> Self {
        let path = extensions_path(data_dir);
        let records = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<ExtensionRecord>>(&raw).ok())
            .unwrap_or_default();
        Self {
            path,
            read_only,
            records,
            icons: HashMap::new(),
        }
    }

    pub fn records(&self) -> &[ExtensionRecord] {
        &self.records
    }

    pub fn find(&self, id: &str) -> Option<&ExtensionRecord> {
        self.records.iter().find(|r| r.id == id)
    }

    pub fn upsert_from_install(
        &mut self,
        info: WebViewExtensionInfo,
        folder: &Path,
        manifest: &ParsedManifest,
    ) {
        let folder_str = folder.to_string_lossy().to_string();
        let existing_pinned = self.find(&info.id).map(|r| r.pinned).unwrap_or(true);
        let rec = ExtensionRecord {
            id: info.id.clone(),
            path: folder_str,
            name: if manifest.name.is_empty() {
                info.name
            } else {
                manifest.name.clone()
            },
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            manifest_version: manifest.manifest_version,
            enabled: info.enabled,
            pinned: existing_pinned,
            default_popup: manifest.default_popup.clone(),
            options_page: manifest.options_page.clone(),
            icon_rel_path: manifest.icon_rel_path.clone(),
        };
        if let Some(slot) = self.records.iter_mut().find(|r| r.id == rec.id) {
            *slot = rec;
        } else {
            self.records.push(rec);
        }
        self.icons.remove(&info.id);
        self.save();
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        if let Some(rec) = self.records.iter_mut().find(|r| r.id == id) {
            rec.enabled = enabled;
            self.save();
            true
        } else {
            false
        }
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) -> bool {
        if let Some(rec) = self.records.iter_mut().find(|r| r.id == id) {
            rec.pinned = pinned;
            self.save();
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.records.len();
        self.records.retain(|r| r.id != id);
        self.icons.remove(id);
        if self.records.len() != before {
            self.save();
            true
        } else {
            false
        }
    }

    /// Merges live WebView2 profile state into stored metadata.
    /// WebView2's `enabled` state and membership are authoritative.
    pub fn reconcile_with_profile(&mut self, live: &[WebViewExtensionInfo]) {
        let old_by_id: HashMap<String, ExtensionRecord> = self
            .records
            .drain(..)
            .map(|r| (r.id.clone(), r))
            .collect();
        let mut next = Vec::with_capacity(live.len());
        for info in live {
            if let Some(mut existing) = old_by_id.get(&info.id).cloned() {
                existing.enabled = info.enabled;
                if !existing.path.is_empty()
                    && let Ok(manifest) = parse_unpacked_manifest(Path::new(&existing.path))
                {
                    existing.name = manifest.name;
                    existing.version = manifest.version;
                    existing.description = manifest.description;
                    existing.manifest_version = manifest.manifest_version;
                    existing.default_popup = manifest.default_popup;
                    existing.options_page = manifest.options_page;
                    existing.icon_rel_path = manifest.icon_rel_path;
                } else if !info.name.is_empty() {
                    existing.name = info.name.clone();
                }
                next.push(existing);
            } else {
                next.push(ExtensionRecord {
                    id: info.id.clone(),
                    path: String::new(),
                    name: if info.name.is_empty() {
                        info.id.clone()
                    } else {
                        info.name.clone()
                    },
                    version: String::new(),
                    description: String::new(),
                    manifest_version: 0,
                    enabled: info.enabled,
                    pinned: false,
                    default_popup: None,
                    options_page: None,
                    icon_rel_path: None,
                });
            }
        }
        self.records = next;
        let active_ids: std::collections::HashSet<&str> =
            self.records.iter().map(|r| r.id.as_str()).collect();
        self.icons.retain(|k, _| active_ids.contains(k.as_str()));
        self.save();
    }

    fn icon_for(&mut self, rec: &ExtensionRecord) -> Option<Image> {
        if let Some(cached) = self.icons.get(&rec.id) {
            return cached.clone();
        }
        let img = if !rec.path.is_empty()
            && let Some(rel) = rec.icon_rel_path.as_deref()
        {
            decode_extension_icon(Path::new(&rec.path), rel)
        } else {
            None
        };
        self.icons.insert(rec.id.clone(), img.clone());
        img
    }

    pub fn build_rows(&mut self) -> Vec<ExtensionRow> {
        let recs = self.records.clone();
        recs.into_iter()
            .map(|r| {
                let icon = self.icon_for(&r);
                let has_icon = icon.is_some();
                ExtensionRow {
                    id: SharedString::from(r.id.as_str()),
                    name: SharedString::from(r.name.as_str()),
                    version: SharedString::from(r.version.as_str()),
                    description: SharedString::from(r.description.as_str()),
                    manifest_version: i32::from(r.manifest_version),
                    enabled: r.enabled,
                    pinned: r.pinned,
                    has_popup: r.popup_url().is_some(),
                    has_options: r.options_url().is_some(),
                    path: SharedString::from(r.path.as_str()),
                    icon: icon.unwrap_or_default(),
                    has_icon,
                }
            })
            .collect()
    }

    pub fn build_toolbar_items(&mut self, active_popup_id: Option<&str>) -> Vec<ToolbarExtensionItem> {
        let recs: Vec<ExtensionRecord> = self
            .records
            .iter()
            .filter(|r| r.enabled && r.pinned)
            .take(MAX_TOOLBAR_EXTENSIONS)
            .cloned()
            .collect();
        recs.into_iter()
            .map(|r| {
                let icon = self.icon_for(&r);
                let has_icon = icon.is_some();
                let active = active_popup_id == Some(r.id.as_str());
                ToolbarExtensionItem {
                    id: SharedString::from(r.id.as_str()),
                    name: SharedString::from(r.name.as_str()),
                    icon: icon.unwrap_or_default(),
                    has_icon,
                    active,
                }
            })
            .collect()
    }

    pub fn save(&self) {
        if self.read_only {
            return;
        }
        let Some(parent) = self.path.parent() else {
            return;
        };
        let _ = fs::create_dir_all(parent);
        let Ok(bytes) = serde_json::to_vec_pretty(&self.records) else {
            return;
        };
        let seq = EXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        let write_res = (|| -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            Ok(())
        })();
        if write_res.is_ok() {
            if fs::rename(&tmp, &self.path).is_err() {
                let _ = fs::remove_file(&self.path);
                let _ = fs::rename(&tmp, &self.path);
            }
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

// ============================================================================
// Lazy owned Win32 + WebView2 popup host for extension action popups
// ============================================================================

struct PopupWindowState {
    allow_deactivate_close: Rc<Cell<bool>>,
    on_close_requested: Rc<dyn Fn()>,
}

struct ActiveExtensionPopup {
    ext_id: String,
    hwnd: isize,
    _webview: WebView,
}

impl Drop for ActiveExtensionPopup {
    fn drop(&mut self) {
        let hwnd = HWND(self.hwnd as *mut c_void);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

pub struct ExtensionPopupHost {
    active: RefCell<Option<ActiveExtensionPopup>>,
    on_state_change: Rc<dyn Fn(Option<String>)>,
}

impl ExtensionPopupHost {
    pub fn new(on_state_change: Rc<dyn Fn(Option<String>)>) -> Self {
        Self {
            active: RefCell::new(None),
            on_state_change,
        }
    }

    pub fn active_id(&self) -> Option<String> {
        self.active.borrow().as_ref().map(|p| p.ext_id.clone())
    }

    pub fn close(&self) {
        let prev = self.active.borrow_mut().take();
        if prev.is_some() {
            drop(prev);
            (self.on_state_change)(None);
        }
    }

    /// Toggles or opens an extension popup anchored at logical `(anchor_x, anchor_y)` in the owner window.
    pub fn open_or_toggle(
        self: &Rc<Self>,
        owner_hwnd: isize,
        env: ICoreWebView2Environment,
        ext_id: String,
        popup_url: String,
        anchor_logical: (f32, f32),
    ) -> Result<(), String> {
        if self.active_id().as_deref() == Some(ext_id.as_str()) {
            self.close();
            return Ok(());
        }
        self.close();

        register_popup_class()?;

        let owner = HWND(owner_hwnd as *mut c_void);
        let dpi = unsafe { GetDpiForWindow(owner) }.max(96) as f32;
        let scale = dpi / 96.0;
        let w = (POPUP_DEFAULT_WIDTH_LOGICAL * scale).round() as i32;
        let h = (POPUP_DEFAULT_HEIGHT_LOGICAL * scale).round() as i32;
        let margin = (POPUP_EDGE_MARGIN_LOGICAL * scale).round() as i32;
        let gap = (POPUP_GAP_LOGICAL * scale).round() as i32;

        let mut pt = POINT {
            x: (anchor_logical.0 * scale).round() as i32,
            y: (anchor_logical.1 * scale).round() as i32 + gap,
        };
        unsafe {
            let _ = ClientToScreen(owner, &mut pt);
        }

        let (x, y) = clamp_popup_to_monitor(owner, pt.x - w + (30.0 * scale).round() as i32, pt.y, w, h, margin);

        let allow_deactivate_close = Rc::new(Cell::new(false));
        let host_weak = Rc::downgrade(self);
        let on_close_requested: Rc<dyn Fn()> = Rc::new(move || {
            let host_weak = host_weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(host) = host_weak.upgrade() {
                    host.close();
                }
            });
        });

        let state_box = Box::new(PopupWindowState {
            allow_deactivate_close: Rc::clone(&allow_deactivate_close),
            on_close_requested: Rc::clone(&on_close_requested),
        });
        let state_ptr = Box::into_raw(state_box);

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("SimpleBrowserExtPopup"),
                w!(""),
                WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                x,
                y,
                w,
                h,
                Some(owner),
                None,
                GetModuleHandleW(None).ok().map(Into::into),
                Some(state_ptr as *const c_void),
            )
        };
        let hwnd = match hwnd {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) | Err(_) => {
                unsafe {
                    drop(Box::from_raw(state_ptr));
                }
                return Err("Kunde inte skapa popupfönster för tillägg.".to_string());
            }
        };

        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
            let dark: BOOL = true.into();
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const c_void,
                size_of::<BOOL>() as u32,
            );
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const c_void,
                size_of::<u32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &DWM_BORDER_COLORREF as *const _ as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let mut client_rect = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut client_rect);
        }
        let cw = (client_rect.right - client_rect.left).max(1) as u32;
        let ch = (client_rect.bottom - client_rect.top).max(1) as u32;

        let webview = WebViewBuilder::new()
            .with_environment(env)
            .with_bounds(Rect {
                position: PhysicalPosition::new(0, 0).into(),
                size: PhysicalSize::new(cw, ch).into(),
            })
            .with_visible(true)
            .with_focused(true)
            .with_theme(Theme::Dark)
            .with_background_color((0x1e, 0x1f, 0x22, 0xff))
            .with_url(&popup_url)
            .build_as_child(&ParentHwndHandle(hwnd.0 as isize))
            .map_err(|e| {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                format!("Kunde inte starta popup-WebView för tillägg: {e}")
            })?;

        let core = webview.webview();
        let close_cb = Rc::clone(&on_close_requested);
        let mut tok = 0i64;
        let close_handler = WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
            close_cb();
            Ok(())
        }));
        let _ = unsafe { core.add_WindowCloseRequested(&close_handler, &mut tok) };

        let esc_cb = Rc::clone(&on_close_requested);
        let mut key_tok = 0i64;
        let key_handler = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
            if let Some(args) = args {
                let mut kind = Default::default();
                let mut vkey = 0u32;
                if unsafe { args.KeyEventKind(&mut kind) }.is_ok()
                    && kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                    && unsafe { args.VirtualKey(&mut vkey) }.is_ok()
                    && vkey == VK_ESCAPE.0 as u32
                {
                    let _ = unsafe { args.SetHandled(true) };
                    esc_cb();
                }
            }
            Ok(())
        }));
        let _ = unsafe { webview.controller().add_AcceleratorKeyPressed(&key_handler, &mut key_tok) };

        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }

        let created_at = Instant::now();
        let allow_flag = Rc::clone(&allow_deactivate_close);
        Timer::single_shot(Duration::from_millis(120), move || {
            if created_at.elapsed() >= Duration::from_millis(100) {
                allow_flag.set(true);
            }
        });

        *self.active.borrow_mut() = Some(ActiveExtensionPopup {
            ext_id: ext_id.clone(),
            hwnd: hwnd.0 as isize,
            _webview: webview,
        });
        (self.on_state_change)(Some(ext_id));
        Ok(())
    }
}

fn clamp_popup_to_monitor(
    owner: HWND,
    desired_x: i32,
    desired_y: i32,
    w: i32,
    h: i32,
    margin: i32,
) -> (i32, i32) {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let monitor = unsafe { MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST) };
    if unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
        let work = mi.rcWork;
        let max_x = (work.right - w - margin).max(work.left + margin);
        let max_y = (work.bottom - h - margin).max(work.top + margin);
        (
            desired_x.clamp(work.left + margin, max_x),
            desired_y.clamp(work.top + margin, max_y),
        )
    } else {
        (desired_x, desired_y)
    }
}

fn register_popup_class() -> Result<(), String> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let brush: HBRUSH = unsafe { CreateSolidBrush(BG_WINDOW_COLORREF) };
            let wc = WNDCLASSW {
                style: CS_DROPSHADOW,
                lpfnWndProc: Some(ext_popup_wnd_proc),
                hInstance: unsafe { GetModuleHandleW(None) }
                    .map(Into::into)
                    .unwrap_or_default(),
                hbrBackground: brush,
                lpszClassName: w!("SimpleBrowserExtPopup"),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                Err("RegisterClassW misslyckades för SimpleBrowserExtPopup.".to_string())
            } else {
                Ok(())
            }
        })
        .clone()
}

unsafe extern "system" fn ext_popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xffff) as u32;
            if state == WA_INACTIVE {
                let ptr = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                    as *const PopupWindowState;
                if !ptr.is_null() {
                    let st = unsafe { &*ptr };
                    let other = HWND(lparam.0 as *mut c_void);
                    let stay_open = !other.0.is_null()
                        && (other == hwnd || unsafe { IsChild(hwnd, other) }.as_bool());
                    if st.allow_deactivate_close.get() && !stay_open {
                        (st.on_close_requested)();
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let ptr = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                as *const PopupWindowState;
            if !ptr.is_null() {
                let st = unsafe { &*ptr };
                (st.on_close_requested)();
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCDESTROY => {
            let ptr = unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                as *mut PopupWindowState;
            if !ptr.is_null() {
                unsafe {
                    let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let seq = EXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("sb_ext_test_{name}_{}_{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_tiny_png(path: &Path, w: u32, h: u32) {
        let mut buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut buf, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let pixels = vec![0x80u8; (w as usize) * (h as usize) * 4];
            writer.write_image_data(&pixels).unwrap();
        }
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn sanitizes_relative_extension_paths_strictly() {
        assert_eq!(
            sanitize_extension_rel_path("/popup/index.html").as_deref(),
            Some("popup/index.html")
        );
        assert_eq!(
            sanitize_extension_rel_path("icons\\icon32.png").as_deref(),
            Some("icons/icon32.png")
        );
        for bad in [
            "",
            "../secret.html",
            "a/../../b.html",
            "C:\\Windows\\system32\\cmd.exe",
            "https://evil.example/popup.html",
            "//server/share/a.png",
            "\\\\server\\share\\a.png",
            "foo\0bar.png",
        ] {
            assert_eq!(sanitize_extension_rel_path(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn parses_mv3_and_mv2_manifests_with_localization_and_icon_preference() {
        let mv3 = temp_dir("mv3");
        fs::create_dir_all(mv3.join("_locales/sv")).unwrap();
        fs::write(
            mv3.join("_locales/sv/messages.json"),
            r#"{"extName": {"message": "Mitt Tillägg"}, "extDesc": {"message": "Beskrivning"}}"#,
        )
        .unwrap();
        write_tiny_png(&mv3.join("i16.png"), 16, 16);
        write_tiny_png(&mv3.join("i32.png"), 32, 32);
        fs::write(
            mv3.join("manifest.json"),
            r#"{
                "manifest_version": 3,
                "name": "__MSG_extName__",
                "version": "1.2.3",
                "description": "__MSG_extDesc__",
                "action": {
                    "default_popup": "popup.html",
                    "default_icon": {"16": "i16.png", "32": "i32.png"}
                },
                "options_ui": {"page": "options.html"}
            }"#,
        )
        .unwrap();
        let parsed = parse_unpacked_manifest(&mv3).unwrap();
        assert_eq!(parsed.manifest_version, 3);
        assert_eq!(parsed.name, "Mitt Tillägg");
        assert_eq!(parsed.description, "Beskrivning");
        assert_eq!(parsed.version, "1.2.3");
        assert_eq!(parsed.default_popup.as_deref(), Some("popup.html"));
        assert_eq!(parsed.options_page.as_deref(), Some("options.html"));
        assert_eq!(parsed.icon_rel_path.as_deref(), Some("i32.png"));
        let _ = fs::remove_dir_all(&mv3);

        let mv2 = temp_dir("mv2");
        fs::write(
            mv2.join("manifest.json"),
            r#"{
                "manifest_version": 2,
                "name": "MV2 Test",
                "version": "0.1",
                "browser_action": {"default_popup": "../escape.html"},
                "options_page": "opts.html"
            }"#,
        )
        .unwrap();
        let p2 = parse_unpacked_manifest(&mv2).unwrap();
        assert_eq!(p2.manifest_version, 2);
        assert_eq!(p2.default_popup, None);
        assert_eq!(p2.options_page.as_deref(), Some("opts.html"));
        let _ = fs::remove_dir_all(&mv2);
    }

    #[test]
    fn rejects_invalid_manifest_version_and_empty_name() {
        let dir = temp_dir("bad");
        fs::write(dir.join("manifest.json"), r#"{"manifest_version": 4, "name": "X"}"#).unwrap();
        assert!(parse_unpacked_manifest(&dir).is_err());
        fs::write(dir.join("manifest.json"), r#"{"manifest_version": 3, "name": "  "}"#).unwrap();
        assert!(parse_unpacked_manifest(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_persists_reconciles_and_respects_read_only() {
        let dir = temp_dir("store");
        let ext_dir = temp_dir("ext_folder");
        fs::write(
            ext_dir.join("manifest.json"),
            r#"{"manifest_version": 3, "name": "Renamed Ext", "version": "2.0"}"#,
        )
        .unwrap();
        let manifest = parse_unpacked_manifest(&ext_dir).unwrap();

        let mut store = ExtensionStore::load(&dir, false);
        store.upsert_from_install(
            WebViewExtensionInfo {
                id: "aaa".into(),
                name: "Old Name".into(),
                enabled: true,
            },
            &ext_dir,
            &manifest,
        );
        store.set_pinned("aaa", false);

        let mut reloaded = ExtensionStore::load(&dir, false);
        assert_eq!(reloaded.records().len(), 1);
        assert!(!reloaded.records()[0].pinned);

        reloaded.reconcile_with_profile(&[
            WebViewExtensionInfo {
                id: "aaa".into(),
                name: "FromProfile".into(),
                enabled: false,
            },
            WebViewExtensionInfo {
                id: "bbb".into(),
                name: "Unknown Ext".into(),
                enabled: true,
            },
        ]);
        assert_eq!(reloaded.records().len(), 2);
        assert!(!reloaded.find("aaa").unwrap().enabled);
        assert_eq!(reloaded.find("aaa").unwrap().name, "Renamed Ext");
        assert_eq!(reloaded.find("bbb").unwrap().name, "Unknown Ext");

        // Read-only store writes nothing.
        let ro_dir = temp_dir("ro");
        let mut ro = ExtensionStore::load(&ro_dir, true);
        ro.upsert_from_install(
            WebViewExtensionInfo {
                id: "ccc".into(),
                name: "RO".into(),
                enabled: true,
            },
            &ext_dir,
            &manifest,
        );
        assert!(!extensions_path(&ro_dir).exists());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ext_dir);
        let _ = fs::remove_dir_all(&ro_dir);
    }

    #[test]
    fn downscales_png_icon_to_32px_max() {
        let dir = temp_dir("icon");
        write_tiny_png(&dir.join("big.png"), 64, 64);
        let img = decode_extension_icon(&dir, "big.png").unwrap();
        assert_eq!(img.size().width, 32);
        assert_eq!(img.size().height, 32);
        let _ = fs::remove_dir_all(&dir);
    }
}
