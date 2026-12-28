use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adblock::Engine;
use adblock::lists::{ExpiresInterval, FilterSet, ParseOptions, ParsedLine, parse_filter, read_list_metadata};
use adblock::request::Request;
use adblock::resources::{MimeType, PermissionMask, Resource, ResourceType};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_CSP_VIOLATION_REPORT,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MANIFEST,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SIGNED_EXCHANGE,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_TEXT_TRACK,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST,
};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DECOMPRESSION_FLAG_DEFLATE,
    WINHTTP_DECOMPRESSION_FLAG_GZIP, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_DECOMPRESSION,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_ETAG, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_LAST_MODIFIED, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::System::Memory::{
    GetProcessHeap, HEAP_FLAGS, HeapCompact, HeapOptimizeResources, HeapSetInformation,
};
use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows_core::{HSTRING, PCWSTR, w};

use crate::adblock_scriptlets::{TRUSTED_SCRIPTLET_PERMISSION, builtin_scriptlet_resources};
use crate::memory;

/// Embedded site-polish filter list for Swedish news sites (Expressen / Aftonbladet).
pub const SIMPLEBROWSER_FILTERS: &str = include_str!("../assets/simplebrowser-filters.txt");

/// Included in the serialized cache key so upgrading `adblock` invalidates old caches cleanly.
const ADBLOCK_CRATE_VERSION: &str = "0.14.0";
const CACHE_MAGIC: &[u8; 4] = b"SBAC";
const CACHE_FORMAT_VERSION: u32 = 2;
const CACHE_HEADER_LEN: usize = 4 + 4 + 32;
/// Position and size of the crate-version field in `adblock`'s own serialized header
/// (magic 4, format 1, padding 3, checksum 8, version 16; see its `data_format` module).
const DAT_VERSION_OFFSET: usize = 16;
const DAT_VERSION_LEN: usize = 16;

/// Maximum uncompressed size per downloaded filter list (20 MB).
pub const MAX_LIST_BYTES: usize = 20 * 1024 * 1024;
/// Minimum refresh interval for any filter list (1 day).
pub const MIN_EXPIRES_SECS: u64 = 24 * 60 * 60;
/// Maximum refresh interval for any filter list (14 days).
pub const MAX_EXPIRES_SECS: u64 = 14 * 24 * 60 * 60;
/// Background update check interval while the browser stays running (12 hours).
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
/// Retry delays while at least one list has never been downloaded; the last one repeats.
const MISSING_LIST_BACKOFF: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(10 * 60),
    Duration::from_secs(30 * 60),
];
/// Temporary files older than this were left behind by an exit in the middle of a write.
const STALE_TEMP_AGE: Duration = Duration::from_secs(10 * 60);

/// Generic User-Agent with no personal data, machine name, locale, or build info.
const GENERIC_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) SimpleBrowser/0.1";

/// Limits for untrusted page -> app cosmetic messages.
pub const MAX_COSMETIC_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_COSMETIC_ITEMS_PER_FIELD: usize = 512;
/// In UTF-16 units, i.e. the page script's `String.length`.
pub const MAX_COSMETIC_TOKEN_LEN: usize = 128;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy)]
pub struct FilterListSpec {
    pub id: &'static str,
    pub filename: &'static str,
    pub url: &'static str,
    pub min_rules: usize,
    pub default_expires_secs: u64,
    pub trusted_scriptlets: bool,
}

/// Official upstream HTTPS filter lists (fetched at runtime into `<data_dir>/adblock/lists/`).
pub const FILTER_LISTS: &[FilterListSpec] = &[
    FilterListSpec {
        id: "easylist",
        filename: "easylist.txt",
        url: "https://easylist.to/easylist/easylist.txt",
        min_rules: 5_000,
        default_expires_secs: 4 * MIN_EXPIRES_SECS,
        trusted_scriptlets: false,
    },
    FilterListSpec {
        id: "easyprivacy",
        filename: "easyprivacy.txt",
        url: "https://easylist.to/easylist/easyprivacy.txt",
        min_rules: 5_000,
        default_expires_secs: 4 * MIN_EXPIRES_SECS,
        trusted_scriptlets: false,
    },
    FilterListSpec {
        id: "frellwit-swedish",
        filename: "frellwit-swedish.txt",
        url: "https://raw.githubusercontent.com/lassekongo83/Frellwits-filter-lists/master/Frellwits-Swedish-Filter.txt",
        min_rules: 300,
        default_expires_secs: 4 * MIN_EXPIRES_SECS,
        trusted_scriptlets: false,
    },
    FilterListSpec {
        id: "ublock-filters",
        filename: "ublock-filters.txt",
        url: "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/filters.txt",
        min_rules: 1_000,
        default_expires_secs: 5 * MIN_EXPIRES_SECS,
        trusted_scriptlets: true,
    },
    FilterListSpec {
        id: "ublock-unbreak",
        filename: "ublock-unbreak.txt",
        url: "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/unbreak.txt",
        min_rules: 200,
        default_expires_secs: 5 * MIN_EXPIRES_SECS,
        trusted_scriptlets: true,
    },
    FilterListSpec {
        id: "ublock-quick-fixes",
        filename: "ublock-quick-fixes.txt",
        url: "https://raw.githubusercontent.com/uBlockOrigin/uAssets/master/filters/quick-fixes.txt",
        min_rules: 20,
        default_expires_secs: MIN_EXPIRES_SECS,
        trusted_scriptlets: true,
    },
];

/// Returns `Some(bool)` if `SIMPLEBROWSER_ADBLOCK` is explicitly set in the environment,
/// or `None` when unset (so saved settings decide).
pub fn adblock_env_override() -> Option<bool> {
    match env::var("SIMPLEBROWSER_ADBLOCK")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("off") | Some("0") | Some("false") => Some(false),
        Some("on") | Some("engine") | Some("1") | Some("true") => Some(true),
        Some("") | None => None,
        Some(other) => {
            eprintln!("Okänd SIMPLEBROWSER_ADBLOCK='{other}', använder standard (på)");
            Some(true)
        }
    }
}

/// Returns `true` by default; `SIMPLEBROWSER_ADBLOCK=off` disables adblocking.
#[allow(dead_code)]
pub fn adblock_enabled_from_env() -> bool {
    adblock_env_override().unwrap_or(true)
}

pub fn adblock_data_dir() -> PathBuf {
    memory::app_data_dir().join("adblock")
}

pub fn adblock_lists_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("lists")
}

pub fn adblock_cache_path(base_dir: &Path) -> PathBuf {
    base_dir.join("engine.cache")
}

pub fn disabled_sites_path(base_dir: &Path) -> PathBuf {
    base_dir.join("disabled-sites.txt")
}

/// Extracts the lowercase registrable domain (eTLD+1 via the Public Suffix List) from an HTTP(S) URL.
/// Returns `None` for non-HTTP(S) URLs (`about:blank`, `simple://`, `file://`, invalid URLs).
pub fn registrable_domain(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let is_http = trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !is_http {
        return None;
    }
    let parsed = adblock::url_parser::parse_url(trimmed)?;
    let domain = parsed.domain().trim().trim_end_matches('.');
    if domain.is_empty() {
        return None;
    }
    Some(domain.to_ascii_lowercase())
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// `true` when both are HTTP(S) URLs of the same registrable domain.
pub fn same_site(a: &str, b: &str) -> bool {
    registrable_domain(a).is_some_and(|da| registrable_domain(b) == Some(da))
}

/// The page a request says it comes from: `Origin`, else `Referer`, HTTP(S) only. Scripts cannot
/// forge either one. This is the source of service/shared worker requests, which may be raised
/// on any tab's WebView.
pub fn request_source(origin: Option<&str>, referer: Option<&str>) -> Option<String> {
    [origin, referer]
        .into_iter()
        .flatten()
        .find(|v| is_http_url(v))
        .map(str::to_string)
}

/// Whether the DevTools observer script already runs in a frame: it reaches the frames in the
/// page's own renderer process (same scheme and registrable domain), not out-of-process ones.
/// A sandboxed frame with an opaque origin is out of process too; only the frame itself knows that.
pub fn cdp_covers_frame(top_url: &str, frame_url: &str) -> bool {
    let scheme = |u: &str| u.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    scheme(top_url) == scheme(frame_url) && same_site(top_url, frame_url)
}

fn without_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(base, _)| base)
}

/// Maps a WebView2 `COREWEBVIEW2_WEB_RESOURCE_CONTEXT` (and optional `Sec-Fetch-Dest` header)
/// to an `adblock::request::Request` resource type.
///
/// Note on WebSockets: WebView2's `WebResourceRequested` maps `WEBSOCKET` here if fired,
/// however Chromium/WebView2 does not reliably dispatch WebSocket upgrade requests through
/// `WebResourceRequested` in all runtime versions (see README.md).
pub fn map_resource_context(
    ctx: COREWEBVIEW2_WEB_RESOURCE_CONTEXT,
    is_main_document: bool,
    sec_fetch_dest: Option<&str>,
) -> &'static str {
    match ctx {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => {
            if is_main_document {
                "document"
            } else {
                "subdocument"
            }
        }
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_CSP_VIOLATION_REPORT => "csp_report",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_OTHER
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_TEXT_TRACK
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_EVENT_SOURCE
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MANIFEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SIGNED_EXCHANGE => match sec_fetch_dest {
            Some("object") | Some("embed") => "object",
            Some("worker") | Some("sharedworker") | Some("serviceworker") | Some("script") => {
                "script"
            }
            Some("image") => "image",
            Some("media") | Some("audio") | Some("video") => "media",
            Some("font") => "font",
            Some("style") => "stylesheet",
            Some("iframe") | Some("frame") | Some("fencedframe") => "subdocument",
            _ => "other",
        },
        _ => "other",
    }
}

/// Determines whether a `DOCUMENT` request is the top-level document navigation vs a subframe.
pub fn is_main_document_request(
    ctx: COREWEBVIEW2_WEB_RESOURCE_CONTEXT,
    sec_fetch_dest: Option<&str>,
    url: &str,
    pending_nav_url: &str,
    committed_url: &str,
) -> bool {
    if ctx != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT {
        return false;
    }
    if let Some(dest) = sec_fetch_dest {
        return dest.eq_ignore_ascii_case("document");
    }
    // WebView2 does not show Sec-Fetch-Dest to WebResourceRequested (checked on secure origins too),
    // so this is the normal path: NavigationStarting reports the main frame only, and reports every
    // redirect hop before its request.
    if !pending_nav_url.is_empty() {
        return without_fragment(url) == without_fragment(pending_nav_url);
    }
    committed_url.is_empty()
}

/// Result of checking a single network request against the adblock engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkDecision {
    Allow,
    Block,
    Redirect { mime: String, body: Vec<u8> },
}

/// Cosmetic data for a page URL (site-specific selectors + generic exception info).
#[derive(Debug, Default)]
pub struct PageCosmeticState {
    pub hide_selectors: Vec<String>,
    pub exceptions: HashSet<String>,
    pub generichide: bool,
}

/// Runtime adblock engine living on the UI thread ONLY while at least one web tab exists.
pub struct AdblockEngine {
    engine: Engine,
    cache_key: [u8; 32],
}

/// Shared UI-thread runtime handle passed to `WebTab` instances so newly ready lists,
/// global on/off toggles, and per-site shield toggles take effect across open tabs.
pub struct AdblockRuntime {
    enabled: Cell<bool>,
    read_only: bool,
    pub engine: RefCell<Option<Rc<AdblockEngine>>>,
    pub disabled_sites: RefCell<DisabledSites>,
}

impl AdblockRuntime {
    pub fn new(enabled: bool, base_dir: &Path, read_only: bool) -> Self {
        let disabled = DisabledSites::load(disabled_sites_path(base_dir));
        Self {
            enabled: Cell::new(enabled),
            read_only,
            engine: RefCell::new(None),
            disabled_sites: RefCell::new(disabled),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.get()
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.set(enabled);
    }

    pub fn engine(&self) -> Option<Rc<AdblockEngine>> {
        self.engine.borrow().clone()
    }

    pub fn set_engine(&self, engine: Option<Rc<AdblockEngine>>) {
        *self.engine.borrow_mut() = engine;
    }

    pub fn is_site_active(&self, top_level_url: &str) -> bool {
        if !self.enabled.get() {
            return false;
        }
        match registrable_domain(top_level_url) {
            Some(domain) => !self.disabled_sites.borrow().is_disabled(&domain),
            None => true,
        }
    }

    pub fn is_domain_active(&self, domain: &str) -> bool {
        self.enabled.get() && !self.disabled_sites.borrow().is_disabled(domain)
    }

    /// Toggles per-site blocking for `domain`. Returns `true` if blocking is now ON.
    pub fn toggle_domain(&self, domain: &str) -> bool {
        self.disabled_sites
            .borrow_mut()
            .toggle_with_save(domain, !self.read_only)
    }

    pub fn disabled_sites_list(&self) -> Vec<String> {
        self.disabled_sites.borrow().list()
    }

    pub fn remove_disabled_site(&self, domain: &str) -> bool {
        self.disabled_sites
            .borrow_mut()
            .remove_with_save(domain, !self.read_only)
    }
}

/// Isolated-world name used with CDP `Page.addScriptToEvaluateOnNewDocument` and `Runtime.addBinding`.
pub const COSMETIC_WORLD_NAME: &str = "sb_cosmetic_world";
/// Binding function name exposed ONLY inside `COSMETIC_WORLD_NAME` (never in the page's main world).
pub const COSMETIC_BINDING_NAME: &str = "__sbCosmeticReport";

/// Script injected into the isolated world (`sb_cosmetic_world`) on every new document.
/// - Never touches page JS globals (runs in an isolated V8 world).
/// - Uses `document.adoptedStyleSheets` (with `<style>` fallback) to avoid DOM hydration issues.
/// - Observes from document start, scans subtrees in short time slices and sends classes/ids in
///   batches bounded by count and size. Its token rules mirror `is_valid_css_token`.
pub const COSMETIC_OBSERVER_JS: &str = r#"(() => {
  try {
    if (globalThis.__sbCosmeticInstalled) return;
    globalThis.__sbCosmeticInstalled = true;
    const MAX_SEEN = 20000;
    const MAX_BATCH = 480;
    const MAX_BATCH_BYTES = 60000;
    const MAX_TOKEN_LEN = 128;
    const SCAN_CHUNK = 1000;
    const SCAN_SLICE_MS = 8;
    const MAX_SHEETS = 64;
    const BAD_RE = /[\x00-\x20\x7f-\x9f\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000"'\{\};<>\\\/(),]/;
    const LONE_SURROGATE_RE = /[\ud800-\udfff]/u;
    const seenC = new Set();
    const seenI = new Set();
    const pendC = new Set();
    const pendI = new Set();
    const roots = new Set();
    let rootsDirty = false;
    let scanList = null;
    let scanPos = 0;
    let scanTimer = 0;
    let flushTimer = 0;
    let firstFlush = true;
    let sheetsAdded = 0;
    let fallbackStyle = null;

    globalThis.__sbApplyCss = (css) => {
      try {
        if (!css || typeof css !== 'string') return;
        if (typeof CSSStyleSheet === 'function' && 'adoptedStyleSheets' in document && sheetsAdded < MAX_SHEETS) {
          const s = new CSSStyleSheet();
          s.replaceSync(css);
          document.adoptedStyleSheets = document.adoptedStyleSheets.concat(s);
          sheetsAdded++;
          return;
        }
        if (!fallbackStyle) {
          fallbackStyle = document.createElement('style');
          (document.head || document.documentElement).appendChild(fallbackStyle);
        }
        fallbackStyle.appendChild(document.createTextNode(css));
      } catch (_) {}
    };

    const report = (obj) => {
      try {
        if (typeof globalThis.__sbCosmeticReport === 'function') {
          globalThis.__sbCosmeticReport(JSON.stringify(obj));
        }
      } catch (_) {}
    };

    const utf8Len = (s) => {
      let n = 0;
      for (let k = 0; k < s.length; k++) {
        const u = s.charCodeAt(k);
        n += u < 0x80 ? 1 : (u < 0x800 || (u >= 0xd800 && u <= 0xdfff)) ? 2 : 3;
      }
      return n;
    };

    const take = (pending, out, room) => {
      for (const v of pending) {
        const cost = utf8Len(v) + 3;
        if (out.length >= MAX_BATCH || cost > room) break;
        out.push(v);
        pending.delete(v);
        room -= cost;
      }
      return room;
    };

    const scheduleFlush = () => {
      if (flushTimer) return;
      // Faster while a backlog remains, still well inside the app's message rate limit.
      const backlog = pendC.size >= MAX_BATCH || pendI.size >= MAX_BATCH;
      const delay = firstFlush ? 40 : backlog ? 100 : 250;
      flushTimer = setTimeout(() => {
        flushTimer = 0;
        firstFlush = false;
        const c = [];
        const i = [];
        take(pendI, i, take(pendC, c, MAX_BATCH_BYTES));
        if (c.length || i.length) report({ c, i });
        if (pendC.size > 0 || pendI.size > 0) scheduleFlush();
      }, delay);
    };

    const add = (tok, seen, pending) => {
      if (!tok || tok.length > MAX_TOKEN_LEN || seen.has(tok) || pending.size >= MAX_SEEN) return;
      if (BAD_RE.test(tok) || LONE_SURROGATE_RE.test(tok)) return;
      // Bounded memory without a limit on the page: forget and possibly report again.
      if (seen.size >= MAX_SEEN) seen.clear();
      seen.add(tok);
      pending.add(tok);
    };

    const scanEl = (el) => {
      if (!el || el.nodeType !== 1) return;
      const id = el.getAttribute('id');
      if (id) add(id, seenI, pendI);
      const cl = el.classList;
      if (cl && cl.length) {
        for (let k = 0; k < cl.length; k++) add(cl[k], seenC, pendC);
      }
    };

    const covered = (el) => {
      for (let p = el.parentNode; p; p = p.parentNode) {
        if (roots.has(p)) return true;
      }
      return false;
    };

    const pump = () => {
      scanTimer = 0;
      const start = performance.now();
      let budget = SCAN_CHUNK;
      if (rootsDirty) {
        rootsDirty = false;
        for (const r of roots) {
          if (covered(r)) roots.delete(r);
        }
      }
      while (budget > 0 && performance.now() - start < SCAN_SLICE_MS) {
        if (!scanList) {
          const next = roots.values().next();
          if (next.done) break;
          const root = next.value;
          roots.delete(root);
          budget--;
          try {
            if (root.isConnected) {
              scanList = root.querySelectorAll('[class],[id]');
              scanPos = 0;
            }
          } catch (_) {}
          continue;
        }
        while (scanPos < scanList.length && budget > 0) {
          try { scanEl(scanList[scanPos]); } catch (_) {}
          scanPos++;
          budget--;
          if ((budget & 63) === 0 && performance.now() - start >= SCAN_SLICE_MS) break;
        }
        if (scanPos >= scanList.length) scanList = null;
      }
      if (pendC.size > 0 || pendI.size > 0) scheduleFlush();
      if (scanList || roots.size > 0) schedulePump();
    };

    const schedulePump = () => {
      if (!scanTimer) scanTimer = setTimeout(pump, 0);
    };

    const addRoot = (el) => {
      roots.add(el);
      rootsDirty = true;
      schedulePump();
    };

    report({ init: true });

    new MutationObserver((mutations) => {
      for (let m = 0; m < mutations.length; m++) {
        const mut = mutations[m];
        if (mut.type === 'attributes') {
          scanEl(mut.target);
          continue;
        }
        for (let n = 0; n < mut.addedNodes.length; n++) {
          const node = mut.addedNodes[n];
          if (node.nodeType !== 1) continue;
          scanEl(node);
          if (node.firstElementChild) addRoot(node);
        }
      }
      if (pendC.size > 0 || pendI.size > 0) scheduleFlush();
    }).observe(document, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['class', 'id'],
    });

    if (document.documentElement) {
      scanEl(document.documentElement);
      addRoot(document.documentElement);
    }
  } catch (_) {}
})();"#;

impl AdblockEngine {
    /// Loads a serialized `engine.cache` (~4 ms) verifying magic, format version, key hash,
    /// and internal FlatBuffer/checksum integrity.
    pub fn load_from_cache(cache_path: &Path, expected_key: [u8; 32]) -> Result<Self, String> {
        let mut bytes = fs::read(cache_path)
            .map_err(|e| format!("Kunde inte läsa adblock-cache: {e}"))?;
        let engine = deserialize_engine_cache(&mut bytes, expected_key)?;
        Ok(Self {
            engine,
            cache_key: expected_key,
        })
    }

    #[cfg(test)]
    pub fn from_filter_list_text(text: &str) -> Self {
        let mut set = FilterSet::new(false);
        set.add_filter_list(text.to_string(), ParseOptions::default());
        let mut engine = Engine::new_with_filter_set(set);
        engine.use_resources(builtin_resources());
        Self {
            engine,
            cache_key: [0u8; 32],
        }
    }

    #[cfg(test)]
    pub fn from_trusted_filter_list_text(text: &str) -> Self {
        let mut set = FilterSet::new(false);
        let opts = ParseOptions {
            permissions: TRUSTED_SCRIPTLET_PERMISSION,
            ..Default::default()
        };
        set.add_filter_list(text.to_string(), opts);
        let mut engine = Engine::new_with_filter_set(set);
        engine.use_resources(builtin_resources());
        Self {
            engine,
            cache_key: [0u8; 32],
        }
    }

    pub fn cache_key(&self) -> [u8; 32] {
        self.cache_key
    }

    /// Evaluates a network request against the engine.
    /// Top-level `document` navigations are only blocked when a `$document` / strict-host rule
    /// matches (and is not excepted); normal subresource rules never block top-level navigations.
    pub fn check_network_request(
        &self,
        url: &str,
        source_url: &str,
        request_type: &str,
        method: &str,
    ) -> NetworkDecision {
        let effective_source = if source_url.is_empty() || request_type == "document" {
            url
        } else {
            source_url
        };

        let Ok(req) = Request::new(url, effective_source, request_type, method) else {
            return NetworkDecision::Allow;
        };

        let res = self.engine.check_network_request(&req);
        if !res.should_block() {
            return NetworkDecision::Allow;
        }

        // Apply $redirect resource if available and not a top-level document navigation.
        if request_type != "document"
            && let Some(data_url) = res.redirect.as_deref()
            && let Some((mime, body)) = decode_redirect_data_url(data_url)
        {
            return NetworkDecision::Redirect { mime, body };
        }

        NetworkDecision::Block
    }

    /// Evaluates `$popup` rules for a popup URI initiated from `opener_url`.
    /// Untyped network rules never match `"popup"` in `adblock-rust`; only `$popup` rules apply.
    pub fn should_block_popup(&self, popup_url: &str, opener_url: &str) -> bool {
        if !popup_url.starts_with("http://") && !popup_url.starts_with("https://") {
            return false;
        }
        let source = if opener_url.is_empty() {
            popup_url
        } else {
            opener_url
        };
        let Ok(req) = Request::new(popup_url, source, "popup", "GET") else {
            return false;
        };
        self.engine.check_network_request(&req).should_block()
    }

    /// Computes site-specific hide selectors, exceptions, and `generichide` flag for `url`.
    /// Note: Scriptlets (`injected_script`) are retrieved separately via [`Self::scriptlet_for_url`]
    /// for main-world pre-page execution.
    pub fn cosmetic_for_url(&self, url: &str) -> PageCosmeticState {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return PageCosmeticState::default();
        }
        let res = self.engine.url_cosmetic_resources(url);
        let mut hide_selectors: Vec<String> = res
            .hide_selectors
            .into_iter()
            .filter(|s| is_safe_css_selector(s))
            .collect();
        hide_selectors.sort_unstable();
        PageCosmeticState {
            hide_selectors,
            exceptions: res.exceptions,
            generichide: res.generichide,
        }
    }

    /// Returns the expanded scriptlet bundle for `url`, or `None` when no scriptlet rules match.
    pub fn scriptlet_for_url(&self, url: &str) -> Option<String> {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return None;
        }
        let script = self.engine.url_cosmetic_resources(url).injected_script;
        if script.trim().is_empty() {
            None
        } else {
            Some(script)
        }
    }

    /// Queries generic class/id cosmetic hiding rules for newly observed classes and ids on a page.
    pub fn hidden_class_id_selectors(
        &self,
        classes: &[String],
        ids: &[String],
        exceptions: &HashSet<String>,
    ) -> Vec<String> {
        let mut selectors: Vec<String> = self
            .engine
            .hidden_class_id_selectors(classes, ids, exceptions)
            .into_iter()
            .filter(|s| is_safe_css_selector(s))
            .collect();
        selectors.sort_unstable();
        selectors.dedup();
        selectors
    }
}

/// Formats CSS hiding rules one selector per rule so an unsupported/non-standard selector
/// from an upstream list can never invalidate neighbouring valid selectors.
pub fn build_hide_css(selectors: &[String]) -> Option<String> {
    if selectors.is_empty() {
        return None;
    }
    let mut css = String::with_capacity(selectors.len() * 48);
    for sel in selectors {
        css.push_str(sel);
        css.push_str("{display:none!important;}\n");
    }
    Some(css)
}

/// Filter lists are untrusted: a selector is pasted in front of `{display:none!important;}`, so it
/// must not be able to open a block or an at-rule of its own, nor swallow ours into a comment,
/// string or bracket. Rejecting a few valid selectors is fine.
/// (`:style()` filters are not in `hide_selectors` and are never injected.)
fn is_safe_css_selector(s: &str) -> bool {
    if s.is_empty() || s.len() > 1024 || s.trim_start().starts_with('@') || s.contains("/*") {
        return false;
    }
    let forbidden = |c| matches!(c, '\0' | '\n' | '\r' | '\x0c' | '{' | '}');
    let mut closers = Vec::new();
    let mut quote = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            _ if forbidden(c) => return false,
            '\\' => {
                if chars.next().is_none_or(forbidden) {
                    return false;
                }
            }
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            '"' | '\'' => quote = Some(c),
            '(' => closers.push(')'),
            '[' => closers.push(']'),
            ')' | ']' if closers.pop() != Some(c) => return false,
            _ => {}
        }
    }
    quote.is_none() && closers.is_empty()
}

/// Combines clean-room `$redirect` placeholders with SimpleBrowser's MIT scriptlets.
fn builtin_resources() -> Vec<Resource> {
    let mut resources = builtin_redirect_resources();
    resources.extend(builtin_scriptlet_resources());
    resources
}

/// Clean-room minimal `$redirect` placeholder resources (empty/noop JS, CSS, HTML, text, JSON,
/// and minimal transparent 1x1 GIF / 1x1 PNG). No third-party scriptlets are included.
fn builtin_redirect_resources() -> Vec<Resource> {
    // Standard 42-byte 1x1 transparent GIF89a.
    const TRANSPARENT_GIF_1X1: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
    ];
    // Standard 67-byte 1x1 transparent PNG.
    const TRANSPARENT_PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let mk = |name: &str, aliases: &[&str], mime: MimeType, raw: &[u8]| Resource {
        name: name.to_string(),
        aliases: aliases.iter().map(|s| (*s).to_string()).collect(),
        kind: ResourceType::Mime(mime),
        content: BASE64_STANDARD.encode(raw),
        dependencies: Vec::new(),
        permission: PermissionMask::default(),
    };

    vec![
        mk(
            "empty",
            &["nooptext", "noop.txt", "empty.txt"],
            MimeType::TextPlain,
            b"",
        ),
        mk(
            "noopjs",
            &["noop.js", "hd-main.js"],
            MimeType::ApplicationJavascript,
            b"(()=>{})();",
        ),
        mk("noopcss", &["noop.css"], MimeType::TextCss, b""),
        mk(
            "noopframe",
            &["noop.html", "noop-0.1s.mp3"],
            MimeType::TextHtml,
            b"<!DOCTYPE html><html><head></head><body></body></html>",
        ),
        mk("noopjson", &["noop.json"], MimeType::ApplicationJson, b"{}"),
        mk(
            "1x1.gif",
            &["1x1-transparent.gif"],
            MimeType::ImageGif,
            TRANSPARENT_GIF_1X1,
        ),
        mk(
            "2x2.png",
            &[
                "2x2-transparent.png",
                "3x2.png",
                "3x2-transparent.png",
                "32x32.png",
                "32x32-transparent.png",
            ],
            MimeType::ImagePng,
            TRANSPARENT_PNG_1X1,
        ),
    ]
}

fn decode_redirect_data_url(data_url: &str) -> Option<(String, Vec<u8>)> {
    let rest = data_url.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if let Some(mime) = meta.strip_suffix(";base64") {
        let mime = if mime.is_empty() {
            "application/octet-stream"
        } else {
            mime
        };
        let bytes = BASE64_STANDARD.decode(payload).ok()?;
        Some((mime.to_string(), bytes))
    } else {
        let mime = if meta.is_empty() { "text/plain" } else { meta };
        Some((mime.to_string(), payload.as_bytes().to_vec()))
    }
}

// ---------------------------------------------------------------------------
// Per-site allowlist (disabled-sites.txt)
// ---------------------------------------------------------------------------

const MAX_DISABLED_SITES: usize = 10_000;

/// Persists registrable domains where the user paused adblocking (`<data_dir>/adblock/disabled-sites.txt`).
#[derive(Debug, Clone)]
pub struct DisabledSites {
    path: PathBuf,
    sites: BTreeSet<String>,
}

impl DisabledSites {
    pub fn load(path: PathBuf) -> Self {
        let mut sites = BTreeSet::new();
        if let Ok(bytes) = fs::read(&path) {
            // Corrupt-safe: tolerate non-UTF-8 garbage by lossy conversion and strict line validation.
            let text = String::from_utf8_lossy(&bytes);
            for line in text.lines() {
                if sites.len() >= MAX_DISABLED_SITES {
                    break;
                }
                if let Some(domain) = normalize_site_entry(line) {
                    sites.insert(domain);
                }
            }
        }
        Self { path, sites }
    }

    pub fn is_disabled(&self, domain: &str) -> bool {
        let lower = domain.trim().to_ascii_lowercase();
        self.sites.contains(&lower)
    }

    pub fn list(&self) -> Vec<String> {
        self.sites.iter().cloned().collect()
    }

    /// Toggles adblocking for `domain`. Returns `true` if adblocking is now ACTIVE, `false` if paused.
    #[allow(dead_code)]
    pub fn toggle(&mut self, domain: &str) -> bool {
        self.toggle_with_save(domain, true)
    }

    pub fn toggle_with_save(&mut self, domain: &str, persist: bool) -> bool {
        let Some(norm) = normalize_site_entry(domain) else {
            return true;
        };
        let now_active = if self.sites.remove(&norm) {
            true
        } else {
            if self.sites.len() < MAX_DISABLED_SITES {
                self.sites.insert(norm);
            }
            false
        };
        if persist {
            let _ = self.save();
        }
        now_active
    }

    pub fn remove_with_save(&mut self, domain: &str, persist: bool) -> bool {
        let Some(norm) = normalize_site_entry(domain) else {
            return false;
        };
        let removed = self.sites.remove(&norm);
        if removed && persist {
            let _ = self.save();
        }
        removed
    }

    pub fn save(&self) -> Result<(), String> {
        let mut out = String::with_capacity(self.sites.len() * 24);
        for site in &self.sites {
            out.push_str(site);
            out.push('\n');
        }
        write_file_atomic(&self.path, out.as_bytes())
    }
}

fn normalize_site_entry(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    // `[::1]` and hosts such as `my_server` have no registrable domain beyond the host itself.
    if !lower
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-:_[]".contains(&b))
    {
        return None;
    }
    if lower.starts_with('.') || lower.starts_with('-') || lower.contains("..") {
        return None;
    }
    Some(lower)
}

// ---------------------------------------------------------------------------
// Untrusted page -> app cosmetic IPC message validation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CosmeticReport {
    pub init: bool,
    pub classes: Vec<String>,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CosmeticMessageError {
    TooLarge,
    InvalidJson,
    TooManyItems,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCosmeticReport {
    #[serde(default)]
    init: bool,
    #[serde(default)]
    c: Vec<String>,
    #[serde(default)]
    i: Vec<String>,
}

/// Validates and parses an untrusted JSON message sent from the isolated cosmetic script.
/// A token that breaks the rules is dropped on its own; the rest of the batch is used.
pub fn parse_cosmetic_report(raw: &str) -> Result<CosmeticReport, CosmeticMessageError> {
    if raw.len() > MAX_COSMETIC_MESSAGE_BYTES {
        return Err(CosmeticMessageError::TooLarge);
    }
    let parsed: RawCosmeticReport =
        serde_json::from_str(raw).map_err(|_| CosmeticMessageError::InvalidJson)?;
    if parsed.c.len() > MAX_COSMETIC_ITEMS_PER_FIELD
        || parsed.i.len() > MAX_COSMETIC_ITEMS_PER_FIELD
    {
        return Err(CosmeticMessageError::TooManyItems);
    }
    let (mut classes, mut ids) = (parsed.c, parsed.i);
    classes.retain(|tok| is_valid_css_token(tok));
    ids.retain(|tok| is_valid_css_token(tok));
    Ok(CosmeticReport {
        init: parsed.init,
        classes,
        ids,
    })
}

fn is_valid_css_token(tok: &str) -> bool {
    if tok.is_empty() || tok.encode_utf16().count() > MAX_COSMETIC_TOKEN_LEN {
        return false;
    }
    tok.chars().all(|c| {
        !c.is_control()
            && !c.is_whitespace()
            && !matches!(
                c,
                '"' | '\'' | '{' | '}' | ';' | '<' | '>' | '\\' | '/' | '(' | ')' | ','
            )
    })
}

// ---------------------------------------------------------------------------
// Filter list validation, cache serialization, and metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedList {
    pub rule_count: usize,
    pub expires_secs: u64,
    pub sha256_hex: String,
}

/// Validates that `bytes` looks like a real ABP/uBO filter list (UTF-8, not HTML/JSON,
/// enough parseable rules) and extracts its clamped `Expires` interval (minimum 1 day).
pub fn validate_filter_list(
    bytes: &[u8],
    min_rules: usize,
    default_expires_secs: u64,
) -> Result<ValidatedList, String> {
    if bytes.is_empty() {
        return Err("Filterlistan är tom".into());
    }
    if bytes.len() > MAX_LIST_BYTES {
        return Err(format!(
            "Filterlistan överskrider maxgränsen ({} bytes)",
            bytes.len()
        ));
    }
    if bytes.contains(&0) {
        return Err("Filterlistan innehåller NUL-byte (binär fil)".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "Filterlistan är inte giltig UTF-8")?;

    // Reject HTML / XML / JSON error pages immediately.
    let trimmed_start = text.trim_start_matches('\u{feff}').trim_start();
    let head_lower: String = trimmed_start
        .chars()
        .take(32)
        .collect::<String>()
        .to_ascii_lowercase();
    if head_lower.starts_with("<!doctype")
        || head_lower.starts_with("<html")
        || head_lower.starts_with("<?xml")
        || head_lower.starts_with('{')
    {
        return Err("Svaret ser ut som en HTML/XML/JSON-sida istället för en filterlista".into());
    }

    let meta = read_list_metadata(text);
    let expires_secs = match meta.expires {
        Some(ExpiresInterval::Hours(h)) => {
            (u64::from(h) * 3600).clamp(MIN_EXPIRES_SECS, MAX_EXPIRES_SECS)
        }
        Some(ExpiresInterval::Days(d)) => {
            (u64::from(d) * 86_400).clamp(MIN_EXPIRES_SECS, MAX_EXPIRES_SECS)
        }
        None => default_expires_secs.clamp(MIN_EXPIRES_SECS, MAX_EXPIRES_SECS),
    };

    let mut rule_count = 0usize;
    let opts = ParseOptions::default();
    for line in text.lines() {
        match parse_filter(line, false, opts) {
            Ok(ParsedLine::Network(_)) | Ok(ParsedLine::Cosmetic(_)) => {
                rule_count += 1;
            }
            Err(_) => {}
        }
    }

    if rule_count < min_rules {
        return Err(format!(
            "För få giltiga regler i filterlistan ({rule_count} < {min_rules})"
        ));
    }

    let sha256_hex = hex_encode(&sha256(bytes));
    Ok(ValidatedList {
        rule_count,
        expires_secs,
        sha256_hex,
    })
}

/// Computes the 32-byte cache key binding `engine.cache` to the `adblock` crate version,
/// cache format, embedded Swedish site-polish list, and exact hashes of all present disk lists.
pub fn compute_cache_key(list_hashes: &[(&str, [u8; 32])]) -> [u8; 32] {
    let mut data = Vec::with_capacity(256 + list_hashes.len() * 48);
    data.extend_from_slice(b"simplebrowser-adblock-cache-key\0");
    data.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
    data.extend_from_slice(ADBLOCK_CRATE_VERSION.as_bytes());
    data.push(0);
    data.extend_from_slice(&sha256(SIMPLEBROWSER_FILTERS.as_bytes()));
    for (id, hash) in list_hashes {
        data.extend_from_slice(id.as_bytes());
        data.push(b'=');
        data.extend_from_slice(hash);
    }
    sha256(&data)
}

pub fn serialize_engine_cache(engine: &Engine, cache_key: [u8; 32]) -> Vec<u8> {
    let payload = engine.serialize();
    let mut out = Vec::with_capacity(CACHE_HEADER_LEN + payload.len());
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&cache_key);
    out.extend_from_slice(&payload);
    out
}

/// `adblock` skips FlatBuffer verification when the payload carries its own crate version, and its
/// accessors then trust every offset in the file. Changing that field (not covered by the
/// checksum) selects the verified path.
fn force_flatbuffer_verification(payload: &mut [u8]) -> Result<(), String> {
    let mut expected = [0u8; DAT_VERSION_LEN];
    expected[..ADBLOCK_CRATE_VERSION.len()].copy_from_slice(ADBLOCK_CRATE_VERSION.as_bytes());
    match payload.get_mut(DAT_VERSION_OFFSET..DAT_VERSION_OFFSET + DAT_VERSION_LEN) {
        Some(field) if *field == expected => {
            field[0] ^= 0x80;
            Ok(())
        }
        _ => Err("Okänt format i adblock-cache".into()),
    }
}

/// Validates and loads a cache file image. Alters `bytes` (see `force_flatbuffer_verification`).
pub fn deserialize_engine_cache(
    bytes: &mut [u8],
    expected_key: [u8; 32],
) -> Result<Engine, String> {
    if bytes.len() < CACHE_HEADER_LEN {
        return Err("Adblock-cache är för kort".into());
    }
    if &bytes[0..4] != CACHE_MAGIC {
        return Err("Ogiltig header i adblock-cache".into());
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != CACHE_FORMAT_VERSION {
        return Err(format!("Gammal cache-version ({version})"));
    }
    if bytes[8..40] != expected_key {
        return Err("Cache-nyckel matchar inte aktuella listor/crate-version".into());
    }
    let payload = &mut bytes[CACHE_HEADER_LEN..];
    force_flatbuffer_verification(payload)?;
    let mut engine = Engine::default();
    engine
        .deserialize(payload)
        .map_err(|e| format!("Korrupt eller inkompatibel adblock-cache: {e:?}"))?;
    engine.use_resources(builtin_resources());
    Ok(engine)
}

fn check_cache_file_valid(cache_path: &Path, expected_key: [u8; 32]) -> bool {
    let Ok(mut bytes) = fs::read(cache_path) else {
        return false;
    };
    deserialize_engine_cache(&mut bytes, expected_key).is_ok()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ListsMetadata {
    #[serde(default)]
    entries: HashMap<String, ListMetaEntry>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ListMetaEntry {
    etag: Option<String>,
    last_modified: Option<String>,
    last_checked_unix: u64,
    last_updated_unix: u64,
    expires_secs: u64,
    sha256_hex: String,
}

impl ListsMetadata {
    fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = write_file_atomic(path, json.as_bytes());
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_file_atomic(dest: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Kunde inte skapa katalog {}: {e}", parent.display()))?;
    }
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_string());
    let tmp_path = dest.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Kunde inte skriva {}: {e}", tmp_path.display()));
    }

    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Kunde inte ersätta {}: {e}", dest.display()));
    }
    Ok(())
}

/// Gives freed memory of every heap in the process back to Windows. Unlike
/// [`trim_process_memory`] it leaves the pages in use alone, so a playing video does not stutter.
pub fn release_free_heap_memory() {
    // HEAP_OPTIMIZE_RESOURCES_INFORMATION: version 1, no flags.
    let info = [1u32, 0];
    // SAFETY: no heap handle means all heaps; the structure is valid for the stated length.
    unsafe {
        let _ = HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some((&raw const info).cast()),
            size_of_val(&info),
        );
        if let Ok(heap) = GetProcessHeap() {
            let _ = HeapCompact(heap, HEAP_FLAGS(0));
        }
    }
}

/// Releases freed heap segments and trims working set back down after heavy builds or drops.
pub fn trim_process_memory() {
    unsafe {
        if let Ok(heap) = GetProcessHeap() {
            let _ = HeapCompact(heap, HEAP_FLAGS(0));
        }
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

// ---------------------------------------------------------------------------
// Background List Updater & Off-UI-Thread Cache Builder
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ReadyCacheInfo {
    pub cache_path: PathBuf,
    pub cache_key: [u8; 32],
    pub list_count: usize,
}

struct WorkerSync {
    stop: AtomicBool,
    rebuild_requested: AtomicBool,
    cv_lock: Mutex<()>,
    cv: Condvar,
}

/// Owns the background thread that fetches/updates filter lists and compiles `engine.cache`
/// off the UI thread so the UI never freezes and raw list text never remains in memory.
pub struct AdblockListManager {
    sync: Arc<WorkerSync>,
}

impl AdblockListManager {
    pub fn start(
        base_dir: PathBuf,
        on_ready: impl Fn(ReadyCacheInfo) + Send + Sync + 'static,
    ) -> Self {
        let sync = Arc::new(WorkerSync {
            stop: AtomicBool::new(false),
            rebuild_requested: AtomicBool::new(false),
            cv_lock: Mutex::new(()),
            cv: Condvar::new(),
        });
        let worker_sync = Arc::clone(&sync);
        let base_url_override = env::var("SIMPLEBROWSER_ADBLOCK_LIST_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        // Detached: see `stop`.
        let _ = thread::Builder::new()
            .name("sb-adblock-lists".to_string())
            .spawn(move || {
                run_list_worker(base_dir, base_url_override, worker_sync, on_ready);
            });

        Self { sync }
    }

    /// Requests an immediate cache rebuild (e.g. if UI thread encountered a corrupt cache).
    pub fn request_rebuild(&self) {
        self.sync.rebuild_requested.store(true, Ordering::SeqCst);
        let _guard = self.sync.cv_lock.lock();
        self.sync.cv.notify_all();
    }

    /// Tells the worker to stop without waiting for it: it can sit in a blocking WinHTTP call for
    /// 30 s. Process exit ends it; all files are written under a temporary name and then renamed,
    /// so no final name is ever left half-written.
    pub fn stop(&mut self) {
        self.sync.stop.store(true, Ordering::SeqCst);
        let _guard = self.sync.cv_lock.lock();
        self.sync.cv.notify_all();
    }
}

impl Drop for AdblockListManager {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_list_worker(
    base_dir: PathBuf,
    base_url_override: Option<String>,
    sync: Arc<WorkerSync>,
    on_ready: impl Fn(ReadyCacheInfo) + Send + Sync + 'static,
) {
    let lists_dir = adblock_lists_dir(&base_dir);
    let meta_path = lists_dir.join("meta.json");
    let cache_path = adblock_cache_path(&base_dir);
    let mut failed_passes = 0u32;

    remove_stale_temp_files(&base_dir);
    remove_stale_temp_files(&lists_dir);

    // 1. Immediately check if disk already has lists + a valid cache (or needs immediate rebuild).
    if !sync.stop.load(Ordering::Relaxed)
        && let Some(ready) = ensure_cache_for_disk_lists(&lists_dir, &cache_path)
    {
        on_ready(ready);
    }

    // 2. Startup update pass + periodic loop (woken immediately by stop or rebuild request).
    loop {
        if sync.stop.load(Ordering::Relaxed) {
            break;
        }

        let force_rebuild = sync.rebuild_requested.swap(false, Ordering::SeqCst);
        let mut updated_any = false;
        let mut meta = ListsMetadata::load(&meta_path);
        let now = unix_now_secs();

        for spec in FILTER_LISTS {
            if sync.stop.load(Ordering::Relaxed) {
                break;
            }
            let list_path = lists_dir.join(spec.filename);
            let exists = list_path.is_file();
            let entry = meta.entries.get(spec.id).cloned();

            let needs_fetch = if !exists {
                true
            } else if let Some(ref e) = entry {
                let ttl = e.expires_secs.clamp(MIN_EXPIRES_SECS, MAX_EXPIRES_SECS);
                now.saturating_sub(e.last_checked_unix) >= ttl
            } else {
                true
            };

            if !needs_fetch {
                continue;
            }

            let url = match base_url_override.as_deref() {
                Some(base) => format!("{base}/{}", spec.filename),
                None => spec.url.to_string(),
            };

            let cond_etag = if exists {
                entry.as_ref().and_then(|e| e.etag.as_deref())
            } else {
                None
            };
            let cond_lastmod = if exists {
                entry.as_ref().and_then(|e| e.last_modified.as_deref())
            } else {
                None
            };

            match fetch_https_list(&url, cond_etag, cond_lastmod, &sync.stop) {
                Ok(FetchOutcome::NotModified { etag, last_modified }) => {
                    let mut e = entry.unwrap_or_default();
                    e.last_checked_unix = unix_now_secs();
                    if etag.is_some() {
                        e.etag = etag;
                    }
                    if last_modified.is_some() {
                        e.last_modified = last_modified;
                    }
                    if e.expires_secs < MIN_EXPIRES_SECS {
                        e.expires_secs = spec.default_expires_secs;
                    }
                    meta.entries.insert(spec.id.to_string(), e);
                    meta.save(&meta_path);
                }
                Ok(FetchOutcome::Downloaded {
                    bytes,
                    etag,
                    last_modified,
                }) => match validate_filter_list(&bytes, spec.min_rules, spec.default_expires_secs)
                {
                    Ok(valid) => {
                        if write_file_atomic(&list_path, &bytes).is_ok() {
                            let ts = unix_now_secs();
                            meta.entries.insert(
                                spec.id.to_string(),
                                ListMetaEntry {
                                    etag,
                                    last_modified,
                                    last_checked_unix: ts,
                                    last_updated_unix: ts,
                                    expires_secs: valid.expires_secs,
                                    sha256_hex: valid.sha256_hex,
                                },
                            );
                            meta.save(&meta_path);
                            updated_any = true;
                        }
                    }
                    Err(err) => {
                        memory::log_ram_line(&format!(
                            "[adblock] validation failed for {}: {err}",
                            spec.id
                        ));
                    }
                },
                Err(err) => {
                    memory::log_ram_line(&format!(
                        "[adblock] update skipped for {}: {err}",
                        spec.id
                    ));
                }
            }
        }

        if sync.stop.load(Ordering::Relaxed) {
            break;
        }

        if (updated_any || force_rebuild || !cache_path.is_file())
            && let Some(ready) = build_cache_from_disk_lists(&lists_dir, &cache_path)
        {
            on_ready(ready);
        }

        let missing = FILTER_LISTS
            .iter()
            .any(|spec| !lists_dir.join(spec.filename).is_file());
        failed_passes = if missing {
            failed_passes.saturating_add(1)
        } else {
            0
        };

        // Wait for the next check, waking immediately on shutdown or explicit rebuild request.
        let Ok(guard) = sync.cv_lock.lock() else {
            break;
        };
        let _ = sync
            .cv
            .wait_timeout_while(guard, next_update_wait(failed_passes), |_| {
                !sync.stop.load(Ordering::Relaxed)
                    && !sync.rebuild_requested.load(Ordering::Relaxed)
            });
    }
}

/// How long to wait after an update pass. `failed_passes` counts the consecutive passes that
/// ended with a list still missing.
fn next_update_wait(failed_passes: u32) -> Duration {
    match failed_passes {
        0 => UPDATE_CHECK_INTERVAL,
        n => MISSING_LIST_BACKOFF[(n as usize).min(MISSING_LIST_BACKOFF.len()) - 1],
    }
}

fn is_temp_file_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(".tmp.")
}

fn remove_stale_temp_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= STALE_TEMP_AGE);
        if stale && entry.file_name().to_str().is_some_and(is_temp_file_name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn scan_disk_list_hashes(lists_dir: &Path) -> Vec<(&'static str, PathBuf, [u8; 32])> {
    let mut found = Vec::new();
    for spec in FILTER_LISTS {
        let path = lists_dir.join(spec.filename);
        if let Ok(bytes) = fs::read(&path)
            && bytes.len() <= MAX_LIST_BYTES
            && !bytes.is_empty()
        {
            found.push((spec.id, path, sha256(&bytes)));
        }
    }
    found
}

fn ensure_cache_for_disk_lists(lists_dir: &Path, cache_path: &Path) -> Option<ReadyCacheInfo> {
    let found = scan_disk_list_hashes(lists_dir);
    let key_inputs: Vec<(&str, [u8; 32])> = found.iter().map(|(id, _, h)| (*id, *h)).collect();
    let expected_key = compute_cache_key(&key_inputs);

    if check_cache_file_valid(cache_path, expected_key) {
        return Some(ReadyCacheInfo {
            cache_path: cache_path.to_path_buf(),
            cache_key: expected_key,
            list_count: found.len(),
        });
    }

    if found.is_empty() {
        // First start without any lists yet: let the download pass run first.
        return None;
    }

    build_cache_from_disk_lists(lists_dir, cache_path)
}

fn build_cache_from_disk_lists(lists_dir: &Path, cache_path: &Path) -> Option<ReadyCacheInfo> {
    let (cache_key, list_count, write_ok) = {
        let mut filter_set = FilterSet::new(false);
        let mut key_inputs: Vec<(&str, [u8; 32])> = Vec::new();

        for spec in FILTER_LISTS {
            let path = lists_dir.join(spec.filename);
            if let Ok(bytes) = fs::read(&path)
                && bytes.len() <= MAX_LIST_BYTES
                && let Ok(text) = String::from_utf8(bytes)
            {
                let hash = sha256(text.as_bytes());
                key_inputs.push((spec.id, hash));
                let opts = ParseOptions {
                    permissions: if spec.trusted_scriptlets {
                        TRUSTED_SCRIPTLET_PERMISSION
                    } else {
                        PermissionMask::default()
                    },
                    ..Default::default()
                };
                filter_set.add_filter_list(text, opts);
            }
        }

        // Always include SimpleBrowser's own small embedded rules for Swedish news sites.
        filter_set.add_filter_list(
            SIMPLEBROWSER_FILTERS.to_string(),
            ParseOptions {
                permissions: TRUSTED_SCRIPTLET_PERMISSION,
                ..Default::default()
            },
        );

        let cache_key = compute_cache_key(&key_inputs);
        let list_count = key_inputs.len();
        let engine = Engine::new_with_filter_set(filter_set);
        let serialized = serialize_engine_cache(&engine, cache_key);
        drop(engine);

        let write_ok = write_file_atomic(cache_path, &serialized).is_ok();
        drop(serialized);
        (cache_key, list_count, write_ok)
    };

    // Immediately compact heap and trim working set so raw list buffers don't inflate App RAM.
    trim_process_memory();

    if write_ok {
        memory::log_ram_line(&format!(
            "[adblock] cache built off-UI-thread lists={list_count}"
        ));
        Some(ReadyCacheInfo {
            cache_path: cache_path.to_path_buf(),
            cache_key,
            list_count,
        })
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// WinHTTP HTTPS-only Fetcher (TLS cert validation ON, size-limited, ETag/IMS)
// ---------------------------------------------------------------------------

enum FetchOutcome {
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Downloaded {
        bytes: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedHttpsUrl {
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_https_url(url: &str) -> Result<ParsedHttpsUrl, String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "Endast HTTPS tillåts för filterlistor".to_string())?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("Ogiltig värd i HTTPS-URL".into());
    }
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| "Ogiltigt portnummer i HTTPS-URL".to_string())?;
        (h, port)
    } else {
        (authority, 443u16)
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Ogiltigt värdnamn i HTTPS-URL".into());
    }
    Ok(ParsedHttpsUrl {
        host: host.to_string(),
        port,
        path_and_query: path_and_query.to_string(),
    })
}

fn fetch_https_list(
    url: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
    stop: &AtomicBool,
) -> Result<FetchOutcome, String> {
    let parsed = parse_https_url(url)?;

    let session_raw = unsafe {
        WinHttpOpen(
            &HSTRING::from(GENERIC_USER_AGENT),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session_raw.is_null() {
        return Err("WinHttpOpen misslyckades".into());
    }
    let session = WinHttpHandle(session_raw);

    // Reasonable timeouts (resolve 10s, connect 15s, send 15s, receive 30s).
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 10_000, 15_000, 15_000, 30_000);
        let decomp: u32 = WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE;
        let _ = WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_DECOMPRESSION,
            Some(&decomp.to_ne_bytes()),
        );
    }

    let connect_raw = unsafe { WinHttpConnect(session.0, &HSTRING::from(&parsed.host), parsed.port, 0) };
    if connect_raw.is_null() {
        return Err("WinHttpConnect misslyckades".into());
    }
    let connect = WinHttpHandle(connect_raw);

    // WINHTTP_FLAG_SECURE enforces TLS with full Windows certificate store validation.
    let request_raw = unsafe {
        WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            &HSTRING::from(&parsed.path_and_query),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if request_raw.is_null() {
        return Err("WinHttpOpenRequest misslyckades".into());
    }
    let request = WinHttpHandle(request_raw);

    // Never allow an HTTPS -> HTTP redirect downgrade.
    unsafe {
        let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        let _ = WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_ne_bytes()),
        );
    }

    let mut headers = String::new();
    if let Some(tag) = etag.map(sanitize_header_val).filter(|s| !s.is_empty()) {
        headers.push_str("If-None-Match: ");
        headers.push_str(&tag);
        headers.push_str("\r\n");
    }
    if let Some(lm) = last_modified.map(sanitize_header_val).filter(|s| !s.is_empty()) {
        headers.push_str("If-Modified-Since: ");
        headers.push_str(&lm);
        headers.push_str("\r\n");
    }
    let headers_w: Option<Vec<u16>> = if headers.is_empty() {
        None
    } else {
        Some(headers.encode_utf16().collect())
    };

    unsafe {
        WinHttpSendRequest(request.0, headers_w.as_deref(), None, 0, 0, 0)
            .map_err(|e| format!("WinHttpSendRequest misslyckades: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("WinHttpReceiveResponse misslyckades: {e}"))?;
    }

    let mut status_code = 0u32;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    let mut idx = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut status_len,
            &mut idx,
        )
        .map_err(|e| format!("Kunde inte läsa HTTP-statuskod: {e}"))?;
    }

    let resp_etag = query_header_string(request.0, WINHTTP_QUERY_ETAG);
    let resp_lastmod = query_header_string(request.0, WINHTTP_QUERY_LAST_MODIFIED);

    if status_code == 304 {
        return Ok(FetchOutcome::NotModified {
            etag: resp_etag,
            last_modified: resp_lastmod,
        });
    }
    if status_code != 200 {
        return Err(format!("Oväntad HTTP-status {status_code}"));
    }

    if let Some(cl_str) = query_header_string(request.0, WINHTTP_QUERY_CONTENT_LENGTH)
        && let Ok(cl) = cl_str.trim().parse::<usize>()
        && cl > MAX_LIST_BYTES
    {
        return Err(format!("Content-Length ({cl}) överskrider maxgränsen"));
    }

    let mut bytes = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("Nedladdning avbruten vid avstängning".into());
        }
        let mut read = 0u32;
        unsafe {
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
            )
            .map_err(|e| format!("WinHttpReadData misslyckades: {e}"))?;
        }
        if read == 0 {
            break;
        }
        if bytes.len().saturating_add(read as usize) > MAX_LIST_BYTES {
            return Err("Nedladdningen överskred 20 MB-gränsen".into());
        }
        bytes.extend_from_slice(&buf[..(read as usize)]);
    }

    Ok(FetchOutcome::Downloaded {
        bytes,
        etag: resp_etag,
        last_modified: resp_lastmod,
    })
}

fn sanitize_header_val(s: &str) -> String {
    s.chars()
        .filter(|&c| c != '\r' && c != '\n' && !c.is_control())
        .take(256)
        .collect()
}

fn query_header_string(hrequest: *mut c_void, query_flag: u32) -> Option<String> {
    let mut byte_len = 0u32;
    let mut idx = 0u32;
    let _ = unsafe {
        WinHttpQueryHeaders(
            hrequest,
            query_flag,
            PCWSTR::null(),
            None,
            &mut byte_len,
            &mut idx,
        )
    };
    if byte_len == 0 || byte_len > 4096 {
        return None;
    }
    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let mut idx2 = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            hrequest,
            query_flag,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &mut byte_len,
            &mut idx2,
        )
        .ok()?;
    }
    let chars = (byte_len as usize) / 2;
    let end = buf[..chars.min(buf.len())]
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(chars.min(buf.len()));
    let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust SHA-256 (FIPS 180-4) — zero external dependencies
// ---------------------------------------------------------------------------

pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "sb_adblock_unit_{tag}_{}_{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn matching_handles_third_party_exceptions_document_popup_and_redirect() {
        let rules = "\
||ads.example.net^$third-party
@@||ads.example.net/allowed.js$script,domain=expressen.se
/banner.js
||strict-block.test^$document
@@||strict-allowed.test^$document
||strict-allowed.test^$document
||pop.example.org^$popup
||redir.example.com/pixel.gif$image,redirect=1x1.gif
||redir.example.com/ad.js$script,redirect=noopjs
expressen.se##.ad-slot
##.generic-ad-box
expressen.se#@#.generic-excepted
";
        let eng = AdblockEngine::from_filter_list_text(rules);

        // Third-party blocked; first-party allowed.
        assert_eq!(
            eng.check_network_request(
                "https://ads.example.net/track.js",
                "https://www.expressen.se/",
                "script",
                "GET",
            ),
            NetworkDecision::Block
        );
        assert_eq!(
            eng.check_network_request(
                "https://ads.example.net/track.js",
                "https://ads.example.net/",
                "script",
                "GET",
            ),
            NetworkDecision::Allow
        );

        // Exception rule allows matching script on expressen.se.
        assert_eq!(
            eng.check_network_request(
                "https://ads.example.net/allowed.js",
                "https://www.expressen.se/",
                "script",
                "GET",
            ),
            NetworkDecision::Allow
        );

        // Normal subresource rule `/banner.js` must NOT block top-level document navigation.
        assert_eq!(
            eng.check_network_request(
                "https://news.example.se/banner.js",
                "https://news.example.se/banner.js",
                "document",
                "GET",
            ),
            NetworkDecision::Allow
        );
        // Explicit `$document` rule DOES block top-level document, unless `@@$document` excepts it.
        assert_eq!(
            eng.check_network_request(
                "https://strict-block.test/",
                "https://strict-block.test/",
                "document",
                "GET",
            ),
            NetworkDecision::Block
        );
        assert_eq!(
            eng.check_network_request(
                "https://strict-allowed.test/",
                "https://strict-allowed.test/",
                "document",
                "GET",
            ),
            NetworkDecision::Allow
        );

        // `$popup` blocks matching popup, while normal subresource rules do NOT block popups.
        assert!(eng.should_block_popup("https://pop.example.org/offer", "https://www.expressen.se/"));
        assert!(!eng.should_block_popup(
            "https://news.example.se/banner.js",
            "https://www.expressen.se/",
        ));

        // `$redirect` returns clean-room placeholder body & MIME type.
        match eng.check_network_request(
            "https://redir.example.com/pixel.gif",
            "https://www.expressen.se/",
            "image",
            "GET",
        ) {
            NetworkDecision::Redirect { mime, body } => {
                assert_eq!(mime, "image/gif");
                assert!(body.starts_with(b"GIF89a"));
            }
            other => panic!("Expected image/gif redirect, got {other:?}"),
        }
        match eng.check_network_request(
            "https://redir.example.com/ad.js",
            "https://www.expressen.se/",
            "script",
            "GET",
        ) {
            NetworkDecision::Redirect { mime, body } => {
                assert_eq!(mime, "application/javascript");
                assert_eq!(body, b"(()=>{})();");
            }
            other => panic!("Expected noopjs redirect, got {other:?}"),
        }

        // Cosmetic site-specific + generic class/id hiding with exceptions.
        let cos = eng.cosmetic_for_url("https://www.expressen.se/");
        assert!(cos.hide_selectors.iter().any(|s| s == ".ad-slot"));
        let generic = eng.hidden_class_id_selectors(
            &["generic-ad-box".into(), "generic-excepted".into()],
            &[],
            &cos.exceptions,
        );
        assert_eq!(generic, vec![".generic-ad-box".to_string()]);
    }

    #[test]
    fn registrable_domain_handles_public_suffixes_and_non_http() {
        assert_eq!(
            registrable_domain("https://news.bbc.co.uk/world").as_deref(),
            Some("bbc.co.uk")
        );
        assert_eq!(
            registrable_domain("https://www.expressen.se/nyheter/").as_deref(),
            Some("expressen.se")
        );
        assert_eq!(
            registrable_domain("http://sub.example.com.au:8080/x").as_deref(),
            Some("example.com.au")
        );
        assert_eq!(registrable_domain("about:blank"), None);
        assert_eq!(registrable_domain("simple://video"), None);
        assert_eq!(registrable_domain("file:///C:/test.html"), None);
    }

    #[test]
    fn disabled_sites_toggle_persists_and_survives_corrupt_lines() {
        let dir = temp_test_dir("disabled_sites");
        let path = dir.join("disabled-sites.txt");

        // Pre-seed with corrupt/garbage lines + one valid site.
        fs::write(&path, b"expressen.se\n\xff\xfeinvalid\n..bad..\n# comment\nbbc.co.uk\n")
            .unwrap();

        let mut sites = DisabledSites::load(path.clone());
        assert!(sites.is_disabled("expressen.se"));
        assert!(sites.is_disabled("bbc.co.uk"));
        assert!(!sites.is_disabled("aftonbladet.se"));

        // Toggle aftonbladet.se OFF (paused), then expressen.se ON (active).
        assert!(!sites.toggle("aftonbladet.se"));
        assert!(sites.toggle("expressen.se"));

        let reloaded = DisabledSites::load(path);
        assert!(!reloaded.is_disabled("expressen.se"));
        assert!(reloaded.is_disabled("aftonbladet.se"));
        assert!(reloaded.is_disabled("bbc.co.uk"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_rejects_version_mismatch_key_mismatch_and_corruption() {
        let mut set = FilterSet::new(false);
        set.add_filter_list("||ads.test^\n".to_string(), ParseOptions::default());
        let engine = Engine::new_with_filter_set(set);

        let key_a = compute_cache_key(&[("easylist", sha256(b"v1"))]);
        let key_b = compute_cache_key(&[("easylist", sha256(b"v2"))]);
        let blob = serialize_engine_cache(&engine, key_a);

        // Valid cache loads cleanly.
        assert!(deserialize_engine_cache(&mut blob.clone(), key_a).is_ok());

        // Different list hash / key fails.
        assert!(deserialize_engine_cache(&mut blob.clone(), key_b).is_err());

        // Different cache format version fails.
        let mut wrong_ver = blob.clone();
        wrong_ver[4] ^= 0xff;
        assert!(deserialize_engine_cache(&mut wrong_ver, key_a).is_err());

        // Flipped byte in payload fails checksum.
        let mut corrupt = blob.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0x55;
        assert!(deserialize_engine_cache(&mut corrupt, key_a).is_err());

        // Truncated file fails.
        assert!(deserialize_engine_cache(&mut blob[..16].to_vec(), key_a).is_err());
    }

    #[test]
    fn cache_is_flatbuffer_verified_even_when_the_checksum_matches() {
        let mut set = FilterSet::new(false);
        set.add_filter_list("||ads.test^\n".to_string(), ParseOptions::default());
        let key = compute_cache_key(&[]);
        let blob = serialize_engine_cache(&Engine::new_with_filter_set(set), key);

        // Same crate version and a correct checksum over garbage: only verification can reject it.
        const DAT_HEADER_LEN: usize = DAT_VERSION_OFFSET + DAT_VERSION_LEN;
        let mut forged = blob[..CACHE_HEADER_LEN + DAT_HEADER_LEN].to_vec();
        let garbage = [0xffu8; 256];
        let hash = seahash::hash(&garbage).to_le_bytes();
        forged[CACHE_HEADER_LEN + 8..CACHE_HEADER_LEN + 16].copy_from_slice(&hash);
        forged.extend_from_slice(&garbage);

        let err = deserialize_engine_cache(&mut forged, key).err().expect("must be rejected");
        assert!(err.contains("FlatBufferParsingError"), "{err}");
    }

    #[test]
    fn hostile_selectors_are_rejected() {
        for bad in [
            "body{background:url(https://evil/p)}x",
            "a}",
            "a/*",
            "@import url(https://evil/x)",
            "  @media screen",
            "a\\",
            "a[href=\"x]",
            "a[title='x']'",
            "a:not(.b",
            "a)",
            "a[x",
            "a([)]",
            "a\n.b",
            "a\x0c.b",
            "",
        ] {
            assert!(!is_safe_css_selector(bad), "accepted {bad:?}");
        }
        for good in [
            ".ad-slot",
            "div[class*=\"ad-wrapper\"]",
            "a[href^=\"https://x/?a=(\"]",
            "[data-x='[']",
            ".w-\\[10px\\]",
            "#a > .b:not([c]):nth-child(2n+1)",
            "div:has(> .ad)",
        ] {
            assert!(is_safe_css_selector(good), "rejected {good:?}");
        }
        let built_in = AdblockEngine::from_filter_list_text(SIMPLEBROWSER_FILTERS);
        assert!(built_in.cosmetic_for_url("https://www.aftonbladet.se/").hide_selectors.len() >= 8);
    }

    #[test]
    fn bad_tokens_are_skipped_one_by_one() {
        let report =
            parse_cosmetic_report("{\"c\":[\"ad\",\"x\\u00a0y\",\"a{b\",\"ok\"],\"i\":[\"\",\"top\"]}")
                .unwrap();
        assert_eq!(report.classes, vec!["ad", "ok"]);
        assert_eq!(report.ids, vec!["top"]);

        // The length limit counts UTF-16 units like the page script does.
        assert!(is_valid_css_token(&"å".repeat(MAX_COSMETIC_TOKEN_LEN)));
        assert!(!is_valid_css_token(&"å".repeat(MAX_COSMETIC_TOKEN_LEN + 1)));
    }

    fn js_const(name: &str) -> usize {
        let decl = format!("const {name} = ");
        let rest = &COSMETIC_OBSERVER_JS[COSMETIC_OBSERVER_JS.find(&decl).unwrap() + decl.len()..];
        rest[..rest.find(';').unwrap()].parse().unwrap()
    }

    #[test]
    fn page_script_and_app_agree_on_token_and_batch_rules() {
        let start = COSMETIC_OBSERVER_JS.find("const BAD_RE = /").unwrap() + "const BAD_RE = /".len();
        let pattern = &COSMETIC_OBSERVER_JS[start..];
        let pattern = &pattern[..pattern.find("/;").unwrap()];
        let bad = regex::Regex::new(pattern).unwrap();
        let mut buf = [0u8; 4];
        for c in (0..=0x10ffff_u32).filter_map(char::from_u32) {
            let tok: &str = c.encode_utf8(&mut buf);
            assert_eq!(!bad.is_match(tok), is_valid_css_token(tok), "U+{:04X}", u32::from(c));
        }
        assert_eq!(js_const("MAX_TOKEN_LEN"), MAX_COSMETIC_TOKEN_LEN);
        assert!(js_const("MAX_BATCH") <= MAX_COSMETIC_ITEMS_PER_FIELD);
        // Room for the JSON punctuation around the items.
        assert!(js_const("MAX_BATCH_BYTES") + 64 <= MAX_COSMETIC_MESSAGE_BYTES);
    }

    #[test]
    fn missing_lists_are_retried_with_backoff() {
        let secs: Vec<u64> = (0..7).map(|n| next_update_wait(n).as_secs()).collect();
        assert_eq!(secs, [43_200, 30, 120, 600, 1800, 1800, 1800]);
        assert_eq!(next_update_wait(u32::MAX).as_secs(), 1800);
        assert!(is_temp_file_name(".engine.cache.tmp.12.1"));
        assert!(!is_temp_file_name("engine.cache"));
    }

    #[test]
    fn unusual_hosts_can_be_paused() {
        let dir = temp_test_dir("odd_hosts");
        let mut sites = DisabledSites::load(dir.join("disabled-sites.txt"));
        for url in ["http://[::1]:8000/x", "http://my_server/", "http://127.0.0.1/"] {
            let domain = registrable_domain(url).expect(url);
            assert!(!sites.toggle(&domain), "{url} -> {domain}");
            assert!(sites.is_disabled(&domain), "{url} -> {domain}");
        }
        assert!(DisabledSites::load(dir.join("disabled-sites.txt")).is_disabled("my_server"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_source_and_frame_coverage() {
        let src = request_source(Some("null"), Some("https://one.se/sw.js"));
        assert_eq!(src.as_deref(), Some("https://one.se/sw.js"));
        let src = request_source(Some("https://two.se"), Some("https://one.se/"));
        assert_eq!(src.as_deref(), Some("https://two.se"));
        assert_eq!(request_source(None, Some("about:client")), None);

        assert!(same_site("https://www.one.se/x", "https://cdn.one.se"));
        assert!(!same_site("https://one.se/", "https://two.se/"));
        assert!(!same_site("", ""));

        assert!(cdp_covers_frame("https://www.one.se/", "https://video.one.se/p"));
        assert!(cdp_covers_frame("http://localhost:1/", "http://localhost:2/"));
        assert!(!cdp_covers_frame("https://one.se/", "http://one.se/"));
        assert!(!cdp_covers_frame("https://one.se/", "https://ads.example/"));
    }

    #[test]
    fn list_validation_checks_format_rule_count_and_clamps_expires() {
        let valid_list = "\
[Adblock Plus 2.0]
! Title: Test List
! Expires: 6 hours
||ad1.example^
||ad2.example^
||ad3.example^
example.com##.ad
";
        let res = validate_filter_list(valid_list.as_bytes(), 4, 4 * MIN_EXPIRES_SECS).unwrap();
        assert_eq!(res.rule_count, 4);
        // 6 hours clamped up to 1 day minimum!
        assert_eq!(res.expires_secs, MIN_EXPIRES_SECS);

        // Too few rules rejected.
        assert!(validate_filter_list(valid_list.as_bytes(), 10, MIN_EXPIRES_SECS).is_err());

        // HTML error page rejected.
        assert!(
            validate_filter_list(b"<!DOCTYPE html><html><body>502</body></html>", 1, MIN_EXPIRES_SECS)
                .is_err()
        );

        // NUL bytes / binary rejected.
        assert!(validate_filter_list(b"||ad.test^\0\x01", 1, MIN_EXPIRES_SECS).is_err());

        // HTTPS-only URL check.
        assert!(parse_https_url("http://easylist.to/easylist.txt").is_err());
        assert_eq!(
            parse_https_url("https://easylist.to/easylist/easylist.txt").unwrap(),
            ParsedHttpsUrl {
                host: "easylist.to".into(),
                port: 443,
                path_and_query: "/easylist/easylist.txt".into(),
            }
        );
    }

    #[test]
    fn cosmetic_message_validation_enforces_schema_size_and_token_safety() {
        let ok = parse_cosmetic_report(r#"{"c":["ad-box","banner_1"],"i":["top-ad"]}"#).unwrap();
        assert!(!ok.init);
        assert_eq!(ok.classes, vec!["ad-box", "banner_1"]);
        assert_eq!(ok.ids, vec!["top-ad"]);

        let init = parse_cosmetic_report(r#"{"init":true}"#).unwrap();
        assert!(init.init);

        // Unknown field rejected.
        assert_eq!(
            parse_cosmetic_report(r#"{"c":[],"evil":1}"#),
            Err(CosmeticMessageError::InvalidJson)
        );

        // Oversized payload rejected.
        let huge = format!("{{\"c\":[\"{}\"]}}", "a".repeat(MAX_COSMETIC_MESSAGE_BYTES));
        assert_eq!(parse_cosmetic_report(&huge), Err(CosmeticMessageError::TooLarge));

        // Too many items rejected.
        let items = vec!["\"a\""; MAX_COSMETIC_ITEMS_PER_FIELD + 1].join(",");
        let too_many = format!("{{\"c\":[{items}]}}");
        assert_eq!(
            parse_cosmetic_report(&too_many),
            Err(CosmeticMessageError::TooManyItems)
        );

        // CSS injection characters rejected.
        let injected =
            parse_cosmetic_report(r#"{"c":["foo{display:block}"],"i":["bad;selector"]}"#).unwrap();
        assert!(injected.classes.is_empty() && injected.ids.is_empty());
    }

    #[test]
    fn sha256_matches_nist_test_vector() {
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn main_document_detection_handles_sec_fetch_dest_and_http_fallback() {
        assert!(is_main_document_request(
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            Some("document"),
            "https://www.expressen.se/",
            "https://expressen.se/",
            "https://other.se/",
        ));
        assert!(!is_main_document_request(
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            Some("iframe"),
            "https://ads.example.com/frame",
            "https://www.expressen.se/",
            "https://www.expressen.se/",
        ));
        assert!(is_main_document_request(
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            None,
            "http://example.com/",
            "http://example.com/#top",
            "https://other.se/",
        ));
        // Without the header, an iframe of the committed page is not the main document.
        assert!(!is_main_document_request(
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
            None,
            "http://example.com/",
            "",
            "http://example.com/",
        ));
    }

    #[test]
    fn scriptlet_for_url_respects_domain_and_trust_permission() {
        let rules = "www.youtube.com##+js(set, ytInitialPlayerResponse.adPlacements, undefined)\n\
                     www.youtube.com##+js(trusted-rpfr, '\"adSlots\"', '\"no_ads\"', player?)\n";
        let trusted = AdblockEngine::from_trusted_filter_list_text(rules);
        let yt = trusted
            .scriptlet_for_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .expect("youtube scriptlet should expand");
        assert!(yt.contains("sbSetConstant("));
        assert!(yt.contains("sbTrustedReplaceFetch("));
        assert!(trusted.scriptlet_for_url("https://example.com/").is_none());
        assert!(trusted.scriptlet_for_url("simple://newtab").is_none());

        let untrusted = AdblockEngine::from_filter_list_text(rules);
        let yt_u = untrusted
            .scriptlet_for_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .expect("untrusted set-constant should expand");
        assert!(yt_u.contains("sbSetConstant("));
        assert!(!yt_u.contains("sbTrustedReplaceFetch("));
    }
}
