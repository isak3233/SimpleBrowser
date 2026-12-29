//! Local persistence for Phase 5: browsing history (`history.jsonl`), bookmarks (`bookmarks.json`),
//! and session restore (`session.json`).
//!
//! Design goals:
//! - Pure Rust, zero Slint dependency, zero personal data in logs.
//! - Zero startup RAM overhead: history and bookmarks load lazily on first use, and history can
//!   be unloaded (`unload_history`) when neither the address bar nor the history page is active.
//! - All disk writes run on a lazily-spawned background worker thread that exits automatically
//!   when idle and performs a final synchronous flush on `flush()` / `Drop`.
//! - Whole-file writes use atomic temp-file + `sync_all` + `rename` replacement.
//! - Tolerant of missing, corrupt, truncated, or non-UTF-8 files (corrupt `bookmarks.json` is
//!   preserved as `bookmarks.json.bak`, at most three copies).
//! - Only a missing file counts as empty. A file that cannot be read is never overwritten.
//! - Failed writes stay pending, are retried with backoff and reported by `last_error()`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const MAX_HISTORY_URLS: usize = 5_000;
pub const HISTORY_RETENTION_SECS: i64 = 90 * 86_400;
pub const MAX_URL_CHARS: usize = 2_000;
pub const MAX_TITLE_CHARS: usize = 200;

const DEFAULT_SESSION_DEBOUNCE: Duration = Duration::from_secs(2);
const DEFAULT_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const COMPACT_EXTRA_OPS_THRESHOLD: usize = 1_000;
/// Compact when the file has grown this much (or by half) since the last compaction.
const COMPACT_GROWTH_BYTES: u64 = 512 * 1_024;
/// Size at which a file not seen before in this process is compacted.
const COMPACT_UNSEEN_BYTES: u64 = 4 * 1_024 * 1_024;
const RETRY_MIN: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(30);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);
const LOAD_WAIT: Duration = Duration::from_secs(5);
const READ_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(30)];
const BOOKMARK_READ_RETRY: Duration = Duration::from_millis(500);
/// Ids for bookmarks added while the file is unreadable, clear of the ids stored in it.
const UNREAD_BOOKMARK_ID: u64 = 1_000_000_000;
const MAX_BACKUPS: usize = 3;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// A deduplicated history entry stored per canonical URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    pub last_visit: i64,
    pub visits: u32,
}

/// Kind of address-bar suggestion returned by [`Store::suggest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    Bookmark,
    History,
    Search,
}

/// Ranked address-bar suggestion.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub kind: SuggestionKind,
    pub url: String,
    pub title: String,
    pub score: f64,
}

/// An ordered flat bookmark entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: u64,
    pub title: String,
    pub url: String,
}

/// A single tab entry persisted for session restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTab {
    pub url: String,
    pub title: String,
    pub native: bool,
}

/// Where a window is: the outer top-left corner and the client size in physical screen pixels,
/// as it is when not maximized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPlace {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One window of the session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWindow {
    pub tabs: Vec<SessionTab>,
    #[serde(default)]
    pub active: usize,
    #[serde(default, deserialize_with = "lenient_place")]
    pub place: Option<WindowPlace>,
    #[serde(default)]
    pub maximized: bool,
}

/// A place that cannot be read costs the window its place, not its tabs.
fn lenient_place<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<WindowPlace>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// The persisted session (`session.json`).
///
/// `tabs` and `active` are those of the last active window: all that 0.2.x wrote, and all that
/// it reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Session {
    pub tabs: Vec<SessionTab>,
    pub active: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<SessionWindow>,
    /// Index into `windows`.
    pub last_active: usize,
}

impl Session {
    pub fn from_windows(windows: Vec<SessionWindow>, last_active: usize) -> Self {
        let mut session = Self {
            windows,
            last_active,
            ..Default::default()
        };
        session.copy_last_active();
        session
    }

    fn copy_last_active(&mut self) {
        self.last_active = self.last_active.min(self.windows.len().saturating_sub(1));
        if let Some(window) = self.windows.get(self.last_active) {
            self.tabs = window.tabs.clone();
            self.active = window.active;
        }
    }

    /// The windows to restore, the last active one first. A file from 0.2.x is one window.
    pub fn into_windows(mut self) -> Vec<SessionWindow> {
        if self.windows.is_empty() {
            if self.tabs.is_empty() {
                return Vec::new();
            }
            return vec![SessionWindow {
                tabs: self.tabs,
                active: self.active,
                ..Default::default()
            }];
        }
        let front = self.windows.remove(self.last_active.min(self.windows.len() - 1));
        self.windows.insert(0, front);
        self.windows
    }
}

/// Reads `session.json`, and whether parts of it had to be left out.
fn parse_session(raw: &[u8]) -> Option<(Session, bool)> {
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let mut damaged = false;
    let windows: Vec<SessionWindow> = match value.get("windows") {
        None => Vec::new(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                let window = serde_json::from_value(item.clone()).ok();
                damaged |= window.is_none();
                window
            })
            .collect(),
        Some(_) => {
            damaged = true;
            Vec::new()
        }
    };
    let index = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
    };
    if !windows.is_empty() {
        let last_active = index("last_active").unwrap_or(0);
        return Some((Session::from_windows(windows, last_active), damaged));
    }
    let tabs = serde_json::from_value(value.get("tabs")?.clone()).ok()?;
    Some((
        Session {
            tabs,
            active: index("active")?,
            ..Default::default()
        },
        damaged,
    ))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op")]
enum HistoryLogRecord {
    #[serde(rename = "v")]
    Visit {
        url: String,
        title: String,
        ts: i64,
        #[serde(default = "default_one")]
        visits: u32,
    },
    #[serde(rename = "t")]
    Title {
        url: String,
        title: String,
        ts: i64,
    },
    #[serde(rename = "du")]
    DeleteUrl { url: String, ts: i64 },
    #[serde(rename = "dh")]
    DeleteHost { host: String, ts: i64 },
    #[serde(rename = "cs")]
    ClearSince { since: Option<i64> },
}

fn default_one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BookmarksFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default = "default_next_id")]
    next_id: u64,
    #[serde(default)]
    bookmarks: Vec<Bookmark>,
}

fn default_version() -> u32 {
    1
}

fn default_next_id() -> u64 {
    1
}

impl Default for BookmarksFile {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 1,
            bookmarks: Vec::new(),
        }
    }
}

/// Matching keys of a URL: lowercase, percent- and punycode-decoded.
#[derive(Debug, Clone)]
struct UrlKeys {
    /// Host as stored, for exact deletion.
    host_ascii: String,
    host: String,
    path: String,
    /// Host without `www.` followed by the path (at least `/`).
    location: String,
}

impl UrlKeys {
    fn new(url: &str) -> Self {
        let (host_ascii, tail) = split_url(url);
        let host = unicode_host(host_ascii);
        let path = percent_decode(tail).to_lowercase();
        let bare = host.strip_prefix("www.").unwrap_or(&host);
        let slash = if path.starts_with('/') { "" } else { "/" };
        let location = format!("{bare}{slash}{path}");
        Self {
            host_ascii: host_ascii.to_lowercase(),
            host,
            path,
            location,
        }
    }

    fn host_no_www(&self) -> &str {
        self.host.strip_prefix("www.").unwrap_or(&self.host)
    }
}

#[derive(Debug, Clone)]
struct IndexedHistory {
    entry: HistoryEntry,
    url: UrlKeys,
    title_lower: String,
}

impl IndexedHistory {
    fn from_entry(entry: HistoryEntry) -> Self {
        let url = UrlKeys::new(&entry.url);
        let title_lower = entry.title.to_lowercase();
        Self {
            entry,
            url,
            title_lower,
        }
    }
}

#[derive(Debug, Default)]
struct HistoryCache {
    /// Indexed entries keyed by canonical URL for O(1) updates and deduplication.
    by_url: HashMap<String, usize>,
    entries: Vec<IndexedHistory>,
}

impl HistoryCache {
    fn upsert_visit(&mut self, url: String, title: String, ts: i64, add_visits: u32) {
        let add_visits = add_visits.max(1);
        if let Some(&idx) = self.by_url.get(&url) {
            let item = &mut self.entries[idx];
            if ts >= item.entry.last_visit {
                item.entry.last_visit = ts;
                if !title.is_empty() {
                    item.entry.title = title;
                    item.title_lower = item.entry.title.to_lowercase();
                }
            } else if item.entry.title.is_empty() && !title.is_empty() {
                item.entry.title = title;
                item.title_lower = item.entry.title.to_lowercase();
            }
            item.entry.visits = item.entry.visits.saturating_add(add_visits);
            return;
        }

        let idx = self.entries.len();
        self.by_url.insert(url.clone(), idx);
        self.entries.push(IndexedHistory::from_entry(HistoryEntry {
            url,
            title,
            last_visit: ts,
            visits: add_visits,
        }));
    }

    fn update_title(&mut self, canonical_url: &str, title: String) -> bool {
        let Some(&idx) = self.by_url.get(canonical_url) else {
            return false;
        };
        if title.is_empty() || self.entries[idx].entry.title == title {
            return false;
        }
        self.entries[idx].title_lower = title.to_lowercase();
        self.entries[idx].entry.title = title;
        true
    }

    fn delete_url(&mut self, canonical_url: &str) -> bool {
        let Some(idx) = self.by_url.remove(canonical_url) else {
            return false;
        };
        self.entries.swap_remove(idx);
        if idx < self.entries.len() {
            let moved_url = self.entries[idx].entry.url.clone();
            self.by_url.insert(moved_url, idx);
        }
        true
    }

    fn delete_host(&mut self, host_lower: &str) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|item| item.url.host_ascii != host_lower && item.url.host != host_lower);
        let removed = before - self.entries.len();
        if removed > 0 {
            self.rebuild_index();
        }
        removed
    }

    fn clear_since(&mut self, since: Option<i64>) -> usize {
        let before = self.entries.len();
        match since {
            None => {
                self.entries.clear();
                self.by_url.clear();
            }
            Some(cutoff) => {
                self.entries.retain(|item| item.entry.last_visit < cutoff);
                if self.entries.len() != before {
                    self.rebuild_index();
                }
            }
        }
        before - self.entries.len()
    }

    fn prune(&mut self, now_unix: i64) -> bool {
        let cutoff = now_unix.saturating_sub(HISTORY_RETENTION_SECS);
        let before = self.entries.len();
        self.entries.retain(|item| item.entry.last_visit >= cutoff);
        let mut changed = self.entries.len() != before;

        if self.entries.len() > MAX_HISTORY_URLS {
            // Keep the MAX_HISTORY_URLS most recently visited URLs.
            self.entries.sort_unstable_by(|a, b| {
                b.entry
                    .last_visit
                    .cmp(&a.entry.last_visit)
                    .then_with(|| b.entry.visits.cmp(&a.entry.visits))
            });
            self.entries.truncate(MAX_HISTORY_URLS);
            changed = true;
        }

        if changed {
            self.rebuild_index();
        }
        changed
    }

    /// Replays one log line. Returns `false` if it is corrupt.
    fn apply_line(&mut self, line: &[u8]) -> bool {
        let Ok(record) = serde_json::from_slice::<HistoryLogRecord>(line) else {
            return false;
        };
        match record {
            HistoryLogRecord::Visit {
                url,
                title,
                ts,
                visits,
            } => {
                if let Some(clean_url) = sanitize_http_url(&url) {
                    let clean_title = sanitize_title(&title, &clean_url);
                    self.upsert_visit(clean_url, clean_title, ts, visits);
                }
            }
            HistoryLogRecord::Title { url, title, .. } => {
                if let Some(clean_url) = sanitize_http_url(&url) {
                    let clean_title = sanitize_title(&title, &clean_url);
                    self.update_title(&clean_url, clean_title);
                }
            }
            HistoryLogRecord::DeleteUrl { url, .. } => {
                if let Some(clean_url) = sanitize_http_url(&url) {
                    self.delete_url(&clean_url);
                }
            }
            HistoryLogRecord::DeleteHost { host, .. } => {
                let clean_host = normalize_host_arg(&host);
                if !clean_host.is_empty() {
                    self.delete_host(&clean_host);
                }
            }
            HistoryLogRecord::ClearSince { since } => {
                self.clear_since(since);
            }
        }
        true
    }

    fn rebuild_index(&mut self) {
        self.by_url.clear();
        self.by_url.reserve(self.entries.len());
        for (idx, item) in self.entries.iter().enumerate() {
            self.by_url.insert(item.entry.url.clone(), idx);
        }
    }

    fn snapshot_entries_sorted(&self) -> Vec<HistoryEntry> {
        let mut out: Vec<HistoryEntry> = self.entries.iter().map(|i| i.entry.clone()).collect();
        out.sort_unstable_by(|a, b| {
            b.last_visit
                .cmp(&a.last_visit)
                .then_with(|| b.visits.cmp(&a.visits))
        });
        out
    }
}

#[derive(Debug, Default)]
struct BookmarkCache {
    next_id: u64,
    items: Vec<Bookmark>,
    urls: HashSet<String>,
    /// Set while the file exists but cannot be read; nothing is saved then.
    read_failed: Option<Instant>,
}

impl BookmarkCache {
    fn from_file(file: BookmarksFile) -> Self {
        let mut max_id = 0u64;
        let mut items = Vec::with_capacity(file.bookmarks.len());
        let mut urls = HashSet::with_capacity(file.bookmarks.len());
        for mut b in file.bookmarks {
            let Some(clean_url) = sanitize_http_url(&b.url) else {
                continue;
            };
            if !urls.insert(clean_url.clone()) {
                continue;
            }
            b.url = clean_url;
            b.title = sanitize_optional_title(&b.title);
            if b.id == 0 {
                max_id += 1;
                b.id = max_id;
            } else {
                max_id = max_id.max(b.id);
            }
            items.push(b);
        }
        let next_id = file.next_id.max(max_id.saturating_add(1)).max(1);
        Self {
            next_id,
            items,
            urls,
            read_failed: None,
        }
    }

    /// Adds bookmarks created while the file was unreadable.
    fn merge(&mut self, pending: Vec<Bookmark>) -> bool {
        let mut changed = false;
        for mut bm in pending {
            if !self.urls.insert(bm.url.clone()) {
                continue;
            }
            if self.items.iter().any(|b| b.id == bm.id) {
                bm.id = self.next_id;
            }
            self.next_id = self.next_id.max(bm.id.saturating_add(1));
            self.items.push(bm);
            changed = true;
        }
        changed
    }

    /// What to save, or `None` while the file must not be overwritten.
    fn snapshot(&self) -> Option<BookmarksFile> {
        self.read_failed.is_none().then(|| self.to_file())
    }

    fn to_file(&self) -> BookmarksFile {
        BookmarksFile {
            version: 1,
            next_id: self.next_id,
            bookmarks: self.items.clone(),
        }
    }
}

// ============================================================================
// Background worker: the only code that writes to disk
// ============================================================================

#[derive(Debug, Clone, Copy)]
enum FileKind {
    History = 0,
    Bookmarks = 1,
    Session = 2,
}

impl FileKind {
    fn message(self, error: &io::Error) -> String {
        let what = match self {
            FileKind::History => "historiken",
            FileKind::Bookmarks => "bokmärkena",
            FileKind::Session => "sessionen",
        };
        format!("Kunde inte läsa eller spara {what} ({})", error.kind())
    }
}

type ErrorCallback = Arc<dyn Fn(String) + Send + Sync>;
type LoadCallback = Box<dyn FnOnce(bool) + Send>;

#[derive(Default)]
struct HistorySlot {
    /// Complete when `loaded`; otherwise only what happened since the load was requested.
    cache: HistoryCache,
    wanted: bool,
    loaded: bool,
    /// Number of finished load attempts.
    attempts: u64,
    callbacks: Vec<LoadCallback>,
}

#[derive(Default)]
struct WorkerState {
    /// "Clear all": runs before `appends`, which are held back until it has succeeded.
    wipe: bool,
    wipe_epoch: u64,
    /// History records not yet on disk, oldest first.
    appends: Vec<String>,
    load: bool,
    /// Rewrite of `history.jsonl` wanted; the value is "now" for pruning.
    rewrite: Option<i64>,
    /// History `.bak` files still to be removed.
    purge_bak: bool,
    bookmarks: Option<BookmarksFile>,
    session: Option<(Session, Instant)>,
    /// `session.json` exists but could not be read: preserve it before the first write.
    session_unread: bool,
    cleanup_done: bool,
    /// Size of `history.jsonl` after the last compaction (or when first seen).
    compacted_len: Option<u64>,
    flush_requested: u64,
    flush_done: u64,
    retry_at: Option<Instant>,
    backoff: Duration,
    busy: bool,
    shutting_down: bool,
    thread_running: bool,
    errors: [Option<String>; 3],
    on_error: Option<ErrorCallback>,
}

impl WorkerState {
    fn dirty(&self) -> bool {
        self.wipe
            || !self.appends.is_empty()
            || self.rewrite.is_some()
            || self.purge_bak
            || self.bookmarks.is_some()
            || self.session.is_some()
    }
}

/// Work taken from [`WorkerState`] for one cycle.
struct Batch {
    cleanup: bool,
    wipe: bool,
    wipe_epoch: u64,
    appends: Vec<String>,
    load: bool,
    rewrite: Option<i64>,
    purge_bak: bool,
    bookmarks: Option<BookmarksFile>,
    session: Option<(Session, Instant)>,
    flush_seen: u64,
}

static PROCESS_READ_ONLY: AtomicBool = AtomicBool::new(false);

/// Marks stores created afterwards in this process as read-only (worker never writes to disk).
pub fn set_process_read_only(read_only: bool) {
    PROCESS_READ_ONLY.store(read_only, Ordering::Release);
}

fn take_batch(st: &mut WorkerState, session_due: bool, read_only: bool) -> Batch {
    st.busy = true;
    let batch = Batch {
        cleanup: !std::mem::replace(&mut st.cleanup_done, true),
        wipe: std::mem::take(&mut st.wipe),
        wipe_epoch: st.wipe_epoch,
        appends: std::mem::take(&mut st.appends),
        load: std::mem::take(&mut st.load),
        rewrite: st.rewrite.take(),
        purge_bak: std::mem::take(&mut st.purge_bak),
        bookmarks: st.bookmarks.take(),
        session: if session_due { st.session.take() } else { None },
        flush_seen: st.flush_requested,
    };
    if read_only {
        st.session = None;
        return Batch {
            cleanup: false,
            wipe: false,
            wipe_epoch: batch.wipe_epoch,
            appends: Vec::new(),
            load: batch.load,
            rewrite: None,
            purge_bak: false,
            bookmarks: None,
            session: None,
            flush_seen: batch.flush_seen,
        };
    }
    batch
}

struct Shared {
    data_dir: PathBuf,
    read_only: bool,
    state: Mutex<WorkerState>,
    cv: Condvar,
    history: Mutex<HistorySlot>,
    history_cv: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Per-cycle outcome of each file: `None` = not touched.
#[derive(Default)]
struct Outcome([Option<Result<(), io::Error>>; 3]);

impl Outcome {
    /// Records a result; the first failure of a file wins.
    fn note(&mut self, kind: FileKind, result: io::Result<()>) -> bool {
        let ok = result.is_ok();
        let slot = &mut self.0[kind as usize];
        if !matches!(slot, Some(Err(_))) {
            *slot = Some(result);
        }
        ok
    }
}

fn run_cycle(shared: &Shared, batch: Batch) {
    let dir = shared.data_dir.as_path();
    let history_path = dir.join("history.jsonl");
    let mut outcome = Outcome::default();

    if batch.cleanup {
        remove_tmp_files(dir);
    }

    // 1. "Clear all"
    let mut wipe_ok = true;
    if batch.wipe {
        wipe_ok = outcome.note(FileKind::History, write_file_atomic(&history_path, b""));
        let mut st = lock(&shared.state);
        if wipe_ok {
            st.compacted_len = Some(0);
        } else {
            st.wipe = true;
        }
    }

    // 2. Appends
    let mut appended = wipe_ok;
    let mut rewrite = batch.rewrite;
    if !batch.appends.is_empty() {
        let result = if wipe_ok {
            append_history_lines(dir, &batch.appends)
        } else {
            Err(io::Error::other("waiting for clear"))
        };
        match result {
            Ok((before, after)) => {
                outcome.note(FileKind::History, Ok(()));
                let mut st = lock(&shared.state);
                let first_seen = st.compacted_len.is_none();
                let base = *st.compacted_len.get_or_insert(before);
                if after >= base + (base / 2).max(COMPACT_GROWTH_BYTES)
                    || (first_seen && before >= COMPACT_UNSEEN_BYTES)
                {
                    rewrite.get_or_insert_with(now_unix_secs);
                }
            }
            Err(error) => {
                appended = false;
                outcome.note(FileKind::History, Err(error));
                let mut st = lock(&shared.state);
                // A "clear all" requested meanwhile also covers these records.
                if st.wipe_epoch == batch.wipe_epoch {
                    let newer = std::mem::replace(&mut st.appends, batch.appends);
                    st.appends.extend(newer);
                }
            }
        }
    }

    // 3. Load into memory (before the slower rewrites: the UI may be waiting)
    if batch.load {
        publish_history(shared, &history_path, &mut outcome);
    }

    // 4. Compaction / removal of deleted data
    if let Some(now) = rewrite {
        // Only when every delete record is on disk.
        let result = appended.then(|| rewrite_history(&history_path, now));
        let mut st = lock(&shared.state);
        match result {
            Some(Ok(len)) => {
                st.compacted_len = Some(len);
                outcome.note(FileKind::History, Ok(()));
                drop(st);
                remove_tmp_files(dir);
            }
            failed => {
                if st.wipe_epoch == batch.wipe_epoch {
                    st.rewrite.get_or_insert(now);
                }
                if let Some(Err(error)) = failed {
                    outcome.note(FileKind::History, Err(error));
                }
            }
        }
    }

    if batch.wipe || batch.purge_bak {
        remove_tmp_files(dir);
        if !outcome.note(FileKind::History, remove_history_backups(dir)) {
            lock(&shared.state).purge_bak = true;
        }
    }

    if let Some(file) = batch.bookmarks
        && !outcome.note(
            FileKind::Bookmarks,
            sync_backups(&dir.join("bookmarks.json"))
                .and_then(|()| write_bookmarks_atomic(dir, &file)),
        )
    {
        // A newer snapshot replaces this one.
        lock(&shared.state).bookmarks.get_or_insert(file);
    }

    if let Some((session, deadline)) = batch.session {
        let unread = lock(&shared.state).session_unread;
        let mut result = Ok(());
        if unread {
            result = preserve_unread_session(&dir.join("session.json"));
            if result.is_ok() {
                lock(&shared.state).session_unread = false;
            }
        }
        let result = result.and_then(|()| write_session_atomic(dir, &session));
        if !outcome.note(FileKind::Session, result) {
            lock(&shared.state)
                .session
                .get_or_insert((session, deadline));
        }
    }

    // Bookkeeping: errors, backoff and flush waiters.
    let mut new_errors = Vec::new();
    let callback = {
        let mut st = lock(&shared.state);
        let mut failed = false;
        for (kind, result) in [FileKind::History, FileKind::Bookmarks, FileKind::Session]
            .into_iter()
            .zip(outcome.0)
        {
            match result {
                Some(Ok(())) => st.errors[kind as usize] = None,
                Some(Err(error)) => {
                    failed = true;
                    let message = kind.message(&error);
                    if st.errors[kind as usize].replace(message.clone()).is_none() {
                        new_errors.push(message);
                    }
                }
                None => {}
            }
        }
        if failed {
            st.backoff = (st.backoff * 2).clamp(RETRY_MIN, RETRY_MAX);
            st.retry_at = Some(Instant::now() + st.backoff);
        } else {
            st.backoff = Duration::ZERO;
            st.retry_at = None;
        }
        st.on_error.clone()
    };
    if let Some(callback) = callback {
        for message in new_errors {
            callback(message);
        }
    }
    let mut st = lock(&shared.state);
    st.flush_done = st.flush_done.max(batch.flush_seen);
    st.busy = false;
    shared.cv.notify_all();
}

/// Reads the history and merges in the records that are not on disk yet.
fn publish_history(shared: &Shared, path: &Path, outcome: &mut Outcome) {
    let needed = {
        let slot = lock(&shared.history);
        slot.wanted && !slot.loaded
    };
    let read = needed.then(|| load_history_from_disk(path, now_unix_secs()));

    let (callbacks, ok, new_error) = {
        // Lock order history -> state, as in every Store mutation: nothing can slip in between.
        let mut slot = lock(&shared.history);
        let mut st = lock(&shared.state);
        let mut new_error = None;
        match read {
            Some(Ok((mut cache, needs_compact))) => {
                outcome.note(FileKind::History, Ok(()));
                st.errors[FileKind::History as usize] = None;
                if slot.wanted {
                    if st.wipe {
                        cache = HistoryCache::default();
                    }
                    for line in &st.appends {
                        cache.apply_line(line.as_bytes());
                    }
                    slot.cache = cache;
                    slot.loaded = true;
                }
                if needs_compact && !shared.read_only {
                    st.rewrite.get_or_insert_with(now_unix_secs);
                }
            }
            Some(Err(error)) => {
                let message = FileKind::History.message(&error);
                if st.errors[FileKind::History as usize]
                    .replace(message.clone())
                    .is_none()
                {
                    new_error = Some((message, st.on_error.clone()));
                }
                outcome.note(FileKind::History, Err(error));
            }
            None => {}
        }
        slot.attempts += 1;
        (std::mem::take(&mut slot.callbacks), slot.loaded, new_error)
    };
    if let Some((message, Some(cb))) = new_error {
        cb(message);
    }
    shared.history_cv.notify_all();
    for callback in callbacks {
        callback(ok);
    }
}

fn worker_loop(shared: Arc<Shared>, idle_timeout: Duration) {
    loop {
        let batch = {
            let mut st = lock(&shared.state);
            loop {
                let now = Instant::now();
                let flushing = st.flush_done < st.flush_requested;
                if st.shutting_down && !flushing {
                    st.thread_running = false;
                    shared.cv.notify_all();
                    return;
                }
                let may_try = st.retry_at.is_none_or(|t| now >= t);
                let session_due = flushing
                    || (shared.read_only && st.session.is_some())
                    || (may_try && st.session.as_ref().is_some_and(|(_, d)| now >= *d));
                let writes = st.wipe
                    || !st.appends.is_empty()
                    || st.rewrite.is_some()
                    || st.purge_bak
                    || st.bookmarks.is_some();
                if flushing || st.load || (may_try && (writes || session_due)) {
                    break take_batch(&mut st, session_due, shared.read_only);
                }

                // Sleep until the next retry or session deadline, or exit when idle.
                let wake = if writes {
                    st.retry_at
                } else {
                    st.session
                        .as_ref()
                        .map(|(_, d)| st.retry_at.map_or(*d, |r| r.max(*d)))
                };
                let wait = wake.map_or(idle_timeout, |t| t.saturating_duration_since(now));
                let (guard, timeout) = shared
                    .cv
                    .wait_timeout(st, wait)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if wake.is_none()
                    && timeout.timed_out()
                    && !st.dirty()
                    && !st.load
                    && st.flush_done >= st.flush_requested
                {
                    st.thread_running = false;
                    shared.cv.notify_all();
                    return;
                }
            }
        };
        run_cycle(&shared, batch);
    }
}

struct WriteWorker {
    shared: Arc<Shared>,
    idle_timeout: Duration,
    session_debounce: Duration,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WriteWorker {
    fn new(
        data_dir: PathBuf,
        idle_timeout: Duration,
        session_debounce: Duration,
        read_only: bool,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                data_dir,
                read_only,
                state: Mutex::new(WorkerState::default()),
                cv: Condvar::new(),
                history: Mutex::new(HistorySlot::default()),
                history_cv: Condvar::new(),
            }),
            idle_timeout,
            session_debounce,
            handle: Mutex::new(None),
        }
    }

    /// Adds work. Returns whether [`Self::spawn_thread`] must be called, which the caller
    /// does after releasing the history lock.
    #[must_use]
    fn submit(&self, add: impl FnOnce(&mut WorkerState)) -> bool {
        let mut st = lock(&self.shared.state);
        if st.shutting_down {
            return false;
        }
        add(&mut st);
        st.retry_at = None;
        let spawn = !st.thread_running;
        st.thread_running = true;
        self.shared.cv.notify_all();
        spawn
    }

    fn enqueue(&self, add: impl FnOnce(&mut WorkerState)) {
        if self.submit(add) {
            self.spawn_thread();
        }
    }

    fn is_running(&self) -> bool {
        lock(&self.shared.state).thread_running
    }

    /// Attempts every pending write now and waits for that attempt until `deadline`.
    /// Returns `true` when nothing is left unsaved.
    fn flush_until(&self, deadline: Instant) -> bool {
        let (target, spawn) = {
            let mut st = lock(&self.shared.state);
            if !st.dirty() && !st.busy && !st.load {
                return true;
            }
            st.flush_requested += 1;
            let spawn = !st.thread_running;
            st.thread_running = true;
            self.shared.cv.notify_all();
            (st.flush_requested, spawn)
        };
        if spawn {
            self.spawn_thread();
        }
        let mut st = lock(&self.shared.state);
        while st.flush_done < target && st.thread_running {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = self
                .shared
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        !st.dirty()
    }

    /// Final flush with retries, never waiting much longer than [`FLUSH_TIMEOUT`].
    fn shutdown(&self) {
        if lock(&self.shared.state).shutting_down {
            return;
        }
        let deadline = Instant::now() + FLUSH_TIMEOUT;
        while !self.flush_until(deadline) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        {
            let mut st = lock(&self.shared.state);
            st.shutting_down = true;
            self.shared.cv.notify_all();
            while st.thread_running {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    // Stuck in a slow disk operation: leave the thread behind.
                    return;
                }
                st = self
                    .shared
                    .cv
                    .wait_timeout(st, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        if let Some(handle) = lock(&self.handle).take() {
            let _ = handle.join();
        }
    }

    fn spawn_thread(&self) {
        let mut slot = lock(&self.handle);
        if let Some(old) = slot.take() {
            // Previous thread exited on idle; join it to free OS thread handle cleanly.
            let _ = old.join();
        }

        let shared = Arc::clone(&self.shared);
        let idle_timeout = self.idle_timeout;
        let spawned = thread::Builder::new()
            .name("sb-store-writer".to_string())
            .spawn(move || worker_loop(shared, idle_timeout));

        match spawned {
            Ok(h) => *slot = Some(h),
            Err(_) => {
                // Fallback if OS thread creation fails: run one cycle here so no data is lost.
                let batch = {
                    let mut st = lock(&self.shared.state);
                    st.thread_running = false;
                    take_batch(&mut st, true, self.shared.read_only)
                };
                run_cycle(&self.shared, batch);
            }
        }
    }
}

/// Main persistence facade for Phase 5 (history, suggestions, bookmarks, session).
pub struct Store {
    data_dir: PathBuf,
    bookmarks: Mutex<Option<BookmarkCache>>,
    bookmark_retry: Duration,
    last_session: Mutex<Option<Session>>,
    worker: WriteWorker,
}

impl Store {
    /// Creates a new store pointing at `data_dir` without loading history or spawning threads.
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_timings(
            data_dir,
            DEFAULT_WORKER_IDLE_TIMEOUT,
            DEFAULT_SESSION_DEBOUNCE,
        )
    }

    /// Creates a store with custom idle-exit and session-debounce durations (used in tests).
    #[allow(dead_code)] // Used by unit tests and benchmarks.
    pub fn with_timings(
        data_dir: PathBuf,
        worker_idle_timeout: Duration,
        session_debounce: Duration,
    ) -> Self {
        Self::with_timings_and_mode(
            data_dir,
            worker_idle_timeout,
            session_debounce,
            PROCESS_READ_ONLY.load(Ordering::Acquire),
        )
    }

    #[cfg(test)]
    pub(crate) fn new_read_only(data_dir: PathBuf) -> Self {
        Self::with_timings_and_mode(
            data_dir,
            DEFAULT_WORKER_IDLE_TIMEOUT,
            DEFAULT_SESSION_DEBOUNCE,
            true,
        )
    }

    fn with_timings_and_mode(
        data_dir: PathBuf,
        worker_idle_timeout: Duration,
        session_debounce: Duration,
        read_only: bool,
    ) -> Self {
        Self {
            worker: WriteWorker::new(
                data_dir.clone(),
                worker_idle_timeout,
                session_debounce,
                read_only,
            ),
            data_dir,
            bookmarks: Mutex::new(None),
            bookmark_retry: BOOKMARK_READ_RETRY,
            last_session: Mutex::new(None),
        }
    }

    #[allow(dead_code)] // Used by tests / diagnostics.
    pub fn history_path(&self) -> PathBuf {
        self.data_dir.join("history.jsonl")
    }

    pub fn bookmarks_path(&self) -> PathBuf {
        self.data_dir.join("bookmarks.json")
    }

    pub fn session_path(&self) -> PathBuf {
        self.data_dir.join("session.json")
    }

    #[allow(dead_code)] // Used by tests / diagnostics.
    pub fn is_worker_running(&self) -> bool {
        self.worker.is_running()
    }

    /// Latest failure to read or write a data file (Swedish text), until that file works again.
    #[allow(dead_code)] // Used by GLUE to tell the user that e.g. clearing failed.
    pub fn last_error(&self) -> Option<String> {
        lock(&self.worker.shared.state)
            .errors
            .iter()
            .flatten()
            .next()
            .cloned()
    }

    /// `callback` runs on the worker thread when a file starts failing.
    pub fn set_error_callback(&self, callback: impl Fn(String) + Send + Sync + 'static) {
        lock(&self.worker.shared.state).on_error = Some(Arc::new(callback));
    }

    fn history(&self) -> MutexGuard<'_, HistorySlot> {
        lock(&self.worker.shared.history)
    }

    #[allow(dead_code)] // Used by tests / GLUE diagnostics.
    pub fn is_history_loaded(&self) -> bool {
        self.history().loaded
    }

    /// Returns the number of in-memory history entries if loaded, without triggering disk I/O.
    pub fn loaded_history_count(&self) -> Option<usize> {
        let slot = self.history();
        slot.loaded.then(|| slot.cache.entries.len())
    }

    /// Returns the number of in-memory bookmarks if loaded, without triggering disk I/O.
    pub fn loaded_bookmark_count(&self) -> Option<usize> {
        lock(&self.bookmarks).as_ref().map(|c| c.items.len())
    }

    /// Asks the worker to load the history, unless it already is. Returns the attempt count
    /// to wait on, or `None` when loaded (in which case `callback` has been called).
    fn start_history_load(&self, callback: Option<LoadCallback>) -> Option<u64> {
        let (attempts, spawn) = {
            let mut slot = self.history();
            if slot.loaded {
                drop(slot);
                if let Some(callback) = callback {
                    callback(true);
                }
                return None;
            }
            slot.wanted = true;
            slot.callbacks.extend(callback);
            (slot.attempts, self.worker.submit(|st| st.load = true))
        };
        if spawn {
            self.worker.spawn_thread();
        }
        Some(attempts)
    }

    /// Starts loading the history in the background; poll [`Self::is_history_loaded`].
    #[allow(dead_code)] // Part of Phase 5 DATA contract API; GLUE uses load_history_async.
    pub fn request_history_load(&self) {
        self.start_history_load(None);
    }

    /// Like [`Self::request_history_load`], calling `callback` (usually on the worker thread)
    /// with `false` if the history could not be read.
    #[allow(dead_code)] // Used by GLUE for the history page.
    pub fn load_history_async(&self, callback: impl FnOnce(bool) + Send + 'static) {
        self.start_history_load(Some(Box::new(callback)));
    }

    /// Loads `history.jsonl` into memory and waits for it. Prefer the async variants on the
    /// UI thread.
    pub fn ensure_history_loaded(&self) {
        let Some(attempts) = self.start_history_load(None) else {
            return;
        };
        let deadline = Instant::now() + LOAD_WAIT;
        let mut slot = self.history();
        while !slot.loaded && slot.attempts == attempts {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            slot = self
                .worker
                .shared
                .history_cv
                .wait_timeout(slot, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Drops the in-memory history cache to reclaim RAM when neither the address bar
    /// nor the history page is open.
    pub fn unload_history(&self) {
        let mut slot = self.history();
        slot.cache = HistoryCache::default();
        slot.wanted = false;
        slot.loaded = false;
    }

    /// Records a page visit (only `http://` and `https://`; strips userinfo; caps title/URL).
    /// Does NOT load history into RAM if it is currently unloaded — only appends to `history.jsonl`.
    pub fn record_visit(&self, url: &str, title: &str) -> bool {
        self.record_visit_at(url, title, now_unix_secs())
    }

    /// Records a visit with an explicit Unix timestamp (seconds). Useful for deterministic tests.
    pub fn record_visit_at(&self, url: &str, title: &str, ts_unix: i64) -> bool {
        let Some(clean_url) = sanitize_http_url(url) else {
            return false;
        };
        let clean_title = sanitize_title(title, &clean_url);

        let record = HistoryLogRecord::Visit {
            url: clean_url.clone(),
            title: clean_title.clone(),
            ts: ts_unix,
            visits: 1,
        };
        let Ok(line) = serde_json::to_string(&record) else {
            return false;
        };

        let spawn = {
            let mut slot = self.history();
            if slot.wanted {
                slot.cache.upsert_visit(clean_url, clean_title, ts_unix, 1);
                if slot.cache.entries.len() > MAX_HISTORY_URLS {
                    slot.cache.prune(ts_unix);
                }
            }
            self.worker.submit(|st| st.appends.push(line))
        };
        if spawn {
            self.worker.spawn_thread();
        }
        true
    }

    /// Updates the title of an already-recorded URL without incrementing its visit count.
    /// Does NOT load history into RAM if unloaded — only appends a title update record.
    pub fn update_title(&self, url: &str, title: &str) -> bool {
        let Some(clean_url) = sanitize_http_url(url) else {
            return false;
        };
        let trimmed_title = title.trim();
        if trimmed_title.is_empty() {
            return false;
        }
        let clean_title = sanitize_title(trimmed_title, &clean_url);
        let record = HistoryLogRecord::Title {
            url: clean_url.clone(),
            title: clean_title.clone(),
            ts: now_unix_secs(),
        };
        let Ok(line) = serde_json::to_string(&record) else {
            return false;
        };
        let spawn = {
            let mut slot = self.history();
            // While loading, the replay of the pending records covers older entries.
            if slot.wanted && !slot.cache.update_title(&clean_url, clean_title) && slot.loaded {
                return false;
            }
            self.worker.submit(|st| st.appends.push(line))
        };
        if spawn {
            self.worker.spawn_thread();
        }
        true
    }

    /// Applies a deletion in memory, logs it, and has the file rewritten without the data.
    fn delete_records(
        &self,
        record: &HistoryLogRecord,
        apply: impl FnOnce(&mut HistoryCache) -> usize,
    ) -> usize {
        let Ok(line) = serde_json::to_string(record) else {
            return 0;
        };
        let (removed, spawn) = {
            let mut slot = self.history();
            let removed = apply(&mut slot.cache);
            let spawn = self.worker.submit(|st| {
                st.appends.push(line);
                st.rewrite = Some(now_unix_secs());
            });
            (removed, spawn)
        };
        if spawn {
            self.worker.spawn_thread();
        }
        removed
    }

    /// Deletes a single URL from history (normalizes/strips userinfo first).
    pub fn delete_url(&self, url: &str) -> bool {
        let Some(clean_url) = sanitize_http_url(url) else {
            return false;
        };
        let record = HistoryLogRecord::DeleteUrl {
            url: clean_url.clone(),
            ts: now_unix_secs(),
        };
        self.delete_records(&record, |c| usize::from(c.delete_url(&clean_url))) > 0
    }

    /// Deletes all history entries matching `host` (case-insensitive, exact host match).
    #[allow(dead_code)] // Part of Phase 5 DATA contract API and unit tests.
    pub fn delete_host(&self, host: &str) -> usize {
        let clean_host = normalize_host_arg(host);
        if clean_host.is_empty() {
            return 0;
        }
        let record = HistoryLogRecord::DeleteHost {
            host: clean_host.clone(),
            ts: now_unix_secs(),
        };
        self.delete_records(&record, |c| c.delete_host(&clean_host))
    }

    /// Clears history entries visited at or after `since`, or clears ALL history when `since` is `None`.
    pub fn clear_since(&self, since: Option<i64>) -> usize {
        if since.is_some() {
            let record = HistoryLogRecord::ClearSince { since };
            return self.delete_records(&record, |c| c.clear_since(since));
        }
        let (removed, spawn) = {
            let mut slot = self.history();
            let removed = slot.cache.clear_since(None);
            let spawn = self.worker.submit(|st| {
                st.wipe = true;
                st.wipe_epoch += 1;
                st.appends.clear();
                st.rewrite = None;
            });
            (removed, spawn)
        };
        if spawn {
            self.worker.spawn_thread();
        }
        removed
    }

    /// Forces a compaction of `history.jsonl` (pruning > 90 days, capping at 5000 URLs,
    /// and replacing the append log atomically with deduplicated live entries).
    #[allow(dead_code)] // Part of Phase 5 DATA contract API and unit tests.
    pub fn compact_history(&self) {
        self.compact_history_at(now_unix_secs());
    }

    #[allow(dead_code)] // Part of Phase 5 DATA contract API and unit tests.
    pub fn compact_history_at(&self, now_unix: i64) {
        self.history().cache.prune(now_unix);
        self.worker.enqueue(|st| st.rewrite = Some(now_unix));
    }

    /// Returns history entries sorted newest-first, optionally filtered by a Unicode case-insensitive query.
    /// Waits for the history to load; see [`Self::history_entries_if_loaded`].
    pub fn history_entries(&self, query: Option<&str>) -> Vec<HistoryEntry> {
        self.ensure_history_loaded();
        filter_history(&self.history().cache, query)
    }

    /// Non-blocking [`Self::history_entries`]: `None` until the history has been loaded.
    #[allow(dead_code)] // Used by GLUE for the history page.
    pub fn history_entries_if_loaded(&self, query: Option<&str>) -> Option<Vec<HistoryEntry>> {
        let slot = self.history();
        slot.loaded.then(|| filter_history(&slot.cache, query))
    }

    /// Generates up to `limit` ranked address-bar suggestions (Bookmarks, History, Search).
    /// Matches on host prefix, path, and title words; ranked by frequency and recency.
    /// Never waits for the history: it starts the load and uses what is in memory.
    #[allow(dead_code)] // Used by fas5_preview and unit tests.
    pub fn suggest(&self, query: &str, limit: usize) -> Vec<Suggestion> {
        self.suggest_with_search(query, limit, "https://www.google.com/search?q=%s")
    }

    /// Like [`Self::suggest`], using the configured search engine URL template (`https://...%s`).
    pub fn suggest_with_search(
        &self,
        query: &str,
        limit: usize,
        search_template: &str,
    ) -> Vec<Suggestion> {
        if limit > 0 {
            self.start_history_load(None);
        }
        self.suggest_loaded(query, limit, now_unix_secs(), search_template)
    }

    /// Deterministic version of [`Self::suggest`] with explicit `now_unix` timestamp that
    /// waits for the history (for tests/benchmarks).
    #[allow(dead_code)]
    pub fn suggest_at(&self, query: &str, limit: usize, now_unix: i64) -> Vec<Suggestion> {
        if limit > 0 {
            self.ensure_history_loaded();
        }
        self.suggest_loaded(
            query,
            limit,
            now_unix,
            "https://www.google.com/search?q=%s",
        )
    }

    fn suggest_loaded(
        &self,
        query: &str,
        limit: usize,
        now_unix: i64,
        search_template: &str,
    ) -> Vec<Suggestion> {
        if limit == 0 {
            return Vec::new();
        }
        self.ensure_bookmarks_loaded();

        let trimmed = query.trim();
        let tokens = tokenize_query(trimmed);

        let bm_guard = lock(&self.bookmarks);
        let hist_guard = self.history();

        let bm_urls: &HashSet<String> = bm_guard
            .as_ref()
            .map(|b| &b.urls)
            .expect("bookmarks loaded");
        let bm_items: &[Bookmark] = bm_guard
            .as_ref()
            .map(|b| b.items.as_slice())
            .unwrap_or(&[]);

        // Reserve 1 slot for the Search suggestion when query is non-empty.
        let max_nav = if trimmed.is_empty() {
            limit
        } else {
            limit.saturating_sub(1)
        };

        // Keep top candidates in a small sorted Vec of size <= max_nav (O(N * log K) with K <= 7, zero full sort!).
        let mut top: Vec<Suggestion> = Vec::with_capacity(max_nav + 1);

        if max_nav > 0 {
            {
                for item in &hist_guard.cache.entries {
                    let match_score = if tokens.is_empty() {
                        10.0
                    } else {
                        match score_match(&tokens, &item.url, &item.title_lower) {
                            Some(s) => s,
                            None => continue,
                        }
                    };

                    let is_bm = bm_urls.contains(&item.entry.url);
                    let frecency = frecency_score(item.entry.visits, item.entry.last_visit, now_unix);
                    let total = match_score + frecency + if is_bm { 35.0 } else { 0.0 };

                    if top.len() == max_nav && total <= top[max_nav - 1].score {
                        continue;
                    }

                    let kind = if is_bm {
                        SuggestionKind::Bookmark
                    } else {
                        SuggestionKind::History
                    };
                    let title = if is_bm && item.entry.title.is_empty() {
                        bookmark_fallback_title(&item.entry.url)
                    } else {
                        item.entry.title.clone()
                    };
                    insert_top_k(
                        &mut top,
                        max_nav,
                        Suggestion {
                            kind,
                            url: item.entry.url.clone(),
                            title,
                            score: total,
                        },
                    );
                }
            }

            // Also check bookmarks that are not already in `top` (max_nav <= 7, linear scan is O(1)).
            for bm in bm_items {
                if top.iter().any(|s| s.url == bm.url) {
                    continue;
                }
                let url = UrlKeys::new(&bm.url);
                let title_lower = bm.title.to_lowercase();
                let match_score = if tokens.is_empty() {
                    15.0
                } else {
                    match score_match(&tokens, &url, &title_lower) {
                        Some(s) => s,
                        None => continue,
                    }
                };
                // Unvisited bookmark still gets a meaningful baseline + bookmark bonus.
                let total = match_score + 45.0;
                if top.len() == max_nav && total <= top[max_nav - 1].score {
                    continue;
                }
                insert_top_k(
                    &mut top,
                    max_nav,
                    Suggestion {
                        kind: SuggestionKind::Bookmark,
                        url: bm.url.clone(),
                        title: if bm.title.is_empty() {
                            bookmark_fallback_title(&bm.url)
                        } else {
                            bm.title.clone()
                        },
                        score: total,
                    },
                );
            }
        }

        if !trimmed.is_empty() && top.len() < limit {
            top.push(Suggestion {
                kind: SuggestionKind::Search,
                url: search_url_from_template(search_template, trimmed),
                title: trimmed.to_string(),
                score: 0.0,
            });
        }

        top
    }

    // ------------------------------------------------------------------------
    // Bookmarks
    // ------------------------------------------------------------------------

    /// Loads the bookmarks. If the file exists but cannot be read, an empty, unsaved list is
    /// used; reading is retried on later calls and additions made meanwhile are merged in.
    fn ensure_bookmarks_loaded(&self) {
        let merged = {
            let mut guard = lock(&self.bookmarks);
            if guard.as_ref().is_some_and(|c| {
                c.read_failed
                    .is_none_or(|at| at.elapsed() < self.bookmark_retry)
            }) {
                return;
            }
            match load_bookmarks_from_disk(&self.bookmarks_path()) {
                Ok(file) => {
                    let mut cache = BookmarkCache::from_file(file);
                    let pending = guard.take().map(|c| c.items).unwrap_or_default();
                    let changed = cache.merge(pending);
                    lock(&self.worker.shared.state).errors[FileKind::Bookmarks as usize] = None;
                    let snapshot = changed.then(|| cache.to_file());
                    *guard = Some(cache);
                    snapshot
                }
                Err(error) => {
                    let cache = guard.get_or_insert_with(|| BookmarkCache {
                        next_id: UNREAD_BOOKMARK_ID,
                        ..BookmarkCache::default()
                    });
                    cache.read_failed = Some(Instant::now());
                    lock(&self.worker.shared.state).errors[FileKind::Bookmarks as usize] =
                        Some(FileKind::Bookmarks.message(&error));
                    None
                }
            }
        };
        self.save_bookmarks(merged);
    }

    fn save_bookmarks(&self, snapshot: Option<BookmarksFile>) {
        if let Some(file) = snapshot {
            self.worker.enqueue(|st| st.bookmarks = Some(file));
        }
    }

    pub fn bookmarks(&self) -> Vec<Bookmark> {
        self.ensure_bookmarks_loaded();
        self.bookmarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.items.clone())
            .unwrap_or_default()
    }

    pub fn is_bookmarked(&self, url: &str) -> bool {
        let Some(clean_url) = sanitize_http_url(url) else {
            return false;
        };
        self.ensure_bookmarks_loaded();
        self.bookmarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|c| c.urls.contains(&clean_url))
    }

    pub fn add_bookmark(&self, title: &str, url: &str) -> Option<Bookmark> {
        let clean_url = sanitize_http_url(url)?;
        let clean_title = sanitize_title(title, &clean_url);
        self.ensure_bookmarks_loaded();

        let (result, snapshot) = {
            let mut guard = self.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
            let cache = guard.as_mut()?;
            if let Some(existing) = cache.items.iter().find(|b| b.url == clean_url) {
                return Some(existing.clone());
            }
            let id = cache.next_id;
            cache.next_id = cache.next_id.saturating_add(1);
            let bm = Bookmark {
                id,
                title: clean_title,
                url: clean_url.clone(),
            };
            cache.urls.insert(clean_url);
            cache.items.push(bm.clone());
            (bm, cache.snapshot())
        };

        self.save_bookmarks(snapshot);
        Some(result)
    }

    pub fn remove_bookmark(&self, id: u64) -> bool {
        self.ensure_bookmarks_loaded();
        let snapshot = {
            let mut guard = self.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cache) = guard.as_mut() else {
                return false;
            };
            let Some(pos) = cache.items.iter().position(|b| b.id == id) else {
                return false;
            };
            let removed = cache.items.remove(pos);
            cache.urls.remove(&removed.url);
            cache.snapshot()
        };
        self.save_bookmarks(snapshot);
        true
    }

    /// Convenience helper for toggling the address-bar star button off.
    #[allow(dead_code)] // Used by GLUE star button toggle.
    pub fn remove_bookmark_by_url(&self, url: &str) -> bool {
        let Some(clean_url) = sanitize_http_url(url) else {
            return false;
        };
        self.ensure_bookmarks_loaded();
        let snapshot = {
            let mut guard = self.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cache) = guard.as_mut() else {
                return false;
            };
            let Some(pos) = cache.items.iter().position(|b| b.url == clean_url) else {
                return false;
            };
            cache.items.remove(pos);
            cache.urls.remove(&clean_url);
            cache.snapshot()
        };
        self.save_bookmarks(snapshot);
        true
    }

    pub fn rename_bookmark(&self, id: u64, new_title: &str) -> bool {
        self.ensure_bookmarks_loaded();
        let snapshot = {
            let mut guard = self.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cache) = guard.as_mut() else {
                return false;
            };
            let Some(bm) = cache.items.iter_mut().find(|b| b.id == id) else {
                return false;
            };
            let cleaned = sanitize_optional_title(new_title);
            if bm.title == cleaned {
                return true;
            }
            bm.title = cleaned;
            cache.snapshot()
        };
        self.save_bookmarks(snapshot);
        true
    }

    pub fn move_bookmark(&self, id: u64, new_index: usize) -> bool {
        self.ensure_bookmarks_loaded();
        let snapshot = {
            let mut guard = self.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cache) = guard.as_mut() else {
                return false;
            };
            let Some(old_pos) = cache.items.iter().position(|b| b.id == id) else {
                return false;
            };
            if cache.items.len() <= 1 {
                return true;
            }
            let target = new_index.min(cache.items.len() - 1);
            if old_pos == target {
                return true;
            }
            let bm = cache.items.remove(old_pos);
            cache.items.insert(target, bm);
            cache.snapshot()
        };
        self.save_bookmarks(snapshot);
        true
    }

    // ------------------------------------------------------------------------
    // Session restore
    // ------------------------------------------------------------------------

    /// Loads `session.json` if present and valid; returns `None` on missing/corrupt data.
    pub fn load_session(&self) -> Option<Session> {
        let path = self.session_path();
        let raw = match read_file(&path) {
            Ok(raw) => raw?,
            Err(error) => {
                let mut st = lock(&self.worker.shared.state);
                st.session_unread = true;
                st.errors[FileKind::Session as usize] = Some(FileKind::Session.message(&error));
                return None;
            }
        };
        lock(&self.worker.shared.state).session_unread = false;
        let Some((mut parsed, damaged)) = parse_session(&raw) else {
            lock(&self.worker.shared.state).session_unread = true;
            return None;
        };
        // What was left out is kept in a backup before the first write.
        if damaged {
            lock(&self.worker.shared.state).session_unread = true;
        }
        sanitize_session(&mut parsed);
        if parsed.tabs.is_empty() {
            return None;
        }
        *lock(&self.last_session) = Some(parsed.clone());
        Some(parsed)
    }

    /// Schedules a debounced (~2 s) write of `session.json`, skipping work if unchanged.
    pub fn save_session(&self, mut session: Session) {
        sanitize_session(&mut session);
        {
            let mut last = lock(&self.last_session);
            if last.as_ref() == Some(&session) {
                // An unsaved copy stays with the worker, which retries it.
                return;
            }
            *last = Some(session.clone());
        }
        let new_deadline = Instant::now() + self.worker.session_debounce;
        self.worker.enqueue(|st| {
            let deadline = st.session.as_ref().map_or(new_deadline, |(_, d)| *d);
            st.session = Some((session, deadline));
        });
    }

    /// Writes all pending history, bookmark and debounced session data, waiting at most ~1 s.
    /// Failures are reported by [`Self::last_error`] and retried.
    pub fn flush(&self) {
        if lock(&self.worker.shared.state).shutting_down {
            return;
        }
        self.retry_unread_bookmarks();
        self.worker.flush_until(Instant::now() + FLUSH_TIMEOUT);
    }

    /// Additions held back by an unreadable file get one more chance to be merged and saved.
    fn retry_unread_bookmarks(&self) {
        let unsaved_bookmarks = {
            let mut guard = lock(&self.bookmarks);
            match guard.as_mut() {
                Some(cache) if cache.read_failed.is_some() && !cache.items.is_empty() => {
                    cache.read_failed = Instant::now().checked_sub(self.bookmark_retry);
                    true
                }
                _ => false,
            }
        };
        if unsaved_bookmarks {
            self.ensure_bookmarks_loaded();
        }
    }

    /// Flushes pending writes and cleanly stops/joins the background worker thread.
    /// Call explicitly during app shutdown so the worker thread is never joined inside a TLS destructor.
    pub fn shutdown(&self) {
        if lock(&self.worker.shared.state).shutting_down {
            return;
        }
        self.retry_unread_bookmarks();
        self.worker.shutdown();
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ============================================================================
// Scoring & Matching Helpers
// ============================================================================

/// Lowercases and splits the query; scheme, `www.`, percent- and punycode escapes are removed
/// so that typed or pasted addresses match.
fn tokenize_query(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter_map(|word| {
            let lower = word.to_lowercase();
            let mut tok = lower.as_str();
            if tok.len() >= 5 && ("http://".starts_with(tok) || "https://".starts_with(tok)) {
                return None;
            }
            tok = tok
                .strip_prefix("https://")
                .or_else(|| tok.strip_prefix("http://"))
                .unwrap_or(tok);
            tok = tok.strip_prefix("www.").unwrap_or(tok);
            if tok.is_empty() {
                return None;
            }
            let decoded = percent_decode(tok).to_lowercase();
            Some(if decoded.contains("xn--") {
                let end = decoded.find('/').unwrap_or(decoded.len());
                unicode_host(&decoded[..end]) + &decoded[end..]
            } else {
                decoded
            })
        })
        .collect()
}

/// Best score of `tok` in `text`: `boundary` if any occurrence starts a word, else `inside`.
fn occurrence_score(
    text: &str,
    tok: &str,
    is_boundary: fn(&str, usize) -> bool,
    boundary: f64,
    inside: f64,
) -> f64 {
    let mut best = 0.0;
    for (pos, _) in text.match_indices(tok) {
        if pos == 0 || is_boundary(text, pos) {
            return boundary;
        }
        best = inside;
    }
    best
}

fn score_match(tokens: &[String], url: &UrlKeys, title_lower: &str) -> Option<f64> {
    let mut total = 0.0;
    for tok in tokens {
        let tok = tok.as_str();
        // 1. Host prefix / subdomain label prefix
        let mut best = if url.host.starts_with(tok) || url.host_no_www().starts_with(tok) {
            if url.host == tok || url.host_no_www() == tok {
                160.0
            } else {
                120.0
            }
        } else {
            occurrence_score(&url.host, tok, is_label_boundary_before, 80.0, 50.0)
        };
        // Typed address with a path: prefix of host + path.
        if tok.contains('/') && url.location.starts_with(tok) {
            best = f64::max(best, if url.location == tok { 160.0 } else { 130.0 });
        }

        // 2. Title word prefix or substring
        best = best.max(occurrence_score(
            title_lower,
            tok,
            is_word_boundary_before,
            68.0,
            36.0,
        ));

        // 3. Path segment prefix or substring
        best = best.max(occurrence_score(
            &url.path,
            tok,
            is_path_boundary_before,
            55.0,
            25.0,
        ));

        if best == 0.0 {
            return None;
        }
        total += best;
    }
    Some(total)
}

fn is_label_boundary_before(s: &str, byte_pos: usize) -> bool {
    s[..byte_pos].ends_with('.')
}

fn is_word_boundary_before(s: &str, byte_pos: usize) -> bool {
    s[..byte_pos]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric())
}

fn is_path_boundary_before(s: &str, byte_pos: usize) -> bool {
    matches!(
        s.as_bytes().get(byte_pos.saturating_sub(1)),
        Some(b'/' | b'-' | b'_' | b'?' | b'&' | b'=' | b'.')
    )
}

fn filter_history(cache: &HistoryCache, query: Option<&str>) -> Vec<HistoryEntry> {
    let tokens = tokenize_query(query.unwrap_or(""));
    let mut results: Vec<HistoryEntry> = cache
        .entries
        .iter()
        .filter(|item| {
            tokens.iter().all(|tok| {
                item.url.host.contains(tok.as_str())
                    || item.url.path.contains(tok.as_str())
                    || item.title_lower.contains(tok.as_str())
                    || (tok.contains('/') && item.url.location.contains(tok.as_str()))
            })
        })
        .map(|i| i.entry.clone())
        .collect();
    results.sort_unstable_by(|a, b| {
        b.last_visit
            .cmp(&a.last_visit)
            .then_with(|| b.visits.cmp(&a.visits))
    });
    results
}

fn frecency_score(visits: u32, last_visit: i64, now_unix: i64) -> f64 {
    let freq = f64::from(visits.max(1)).ln_1p() * 18.0;
    let age_secs = now_unix.saturating_sub(last_visit).max(0);
    let recency = if age_secs <= 86_400 {
        45.0
    } else if age_secs <= 7 * 86_400 {
        30.0
    } else if age_secs <= 30 * 86_400 {
        15.0
    } else if age_secs <= HISTORY_RETENTION_SECS {
        5.0
    } else {
        0.0
    };
    freq + recency
}

fn insert_top_k(top: &mut Vec<Suggestion>, k: usize, item: Suggestion) {
    let pos = top
        .iter()
        .position(|existing| item.score > existing.score)
        .unwrap_or(top.len());
    if pos < k {
        top.insert(pos, item);
        if top.len() > k {
            top.pop();
        }
    }
}

// ============================================================================
// URL & Text Sanitization
// ============================================================================

/// Validates and canonicalizes an `http://` or `https://` URL:
/// - Rejects all other schemes (`about:`, `data:`, `javascript:`, `file:`, `simple:`, etc.).
/// - Strips userinfo (`user:pass@` / `user@`) from the authority.
/// - Rejects control characters or missing host.
/// - Caps length at [`MAX_URL_CHARS`] characters.
pub fn sanitize_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }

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
    let tail = &rest[auth_end..];

    if authority.is_empty() || authority.contains('\\') || authority.chars().any(char::is_whitespace) {
        return None;
    }

    // Strip userinfo (`user:pass@` or `user@`) from authority ONLY (never touches `@` in path/query).
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }

    // Verify non-empty host portion before optional `:port`.
    let host_only = extract_host_from_host_port(host_port);
    if host_only.is_empty() {
        return None;
    }

    let normalized_host_port = normalize_host_port_case(host_port);
    let mut rebuilt = String::with_capacity(scheme.len() + 3 + normalized_host_port.len() + tail.len());
    rebuilt.push_str(scheme);
    rebuilt.push_str("://");
    rebuilt.push_str(&normalized_host_port);
    rebuilt.push_str(tail);

    Some(truncate_chars(&rebuilt, MAX_URL_CHARS))
}

fn extract_host_from_host_port(host_port: &str) -> &str {
    if let Some(after_open) = host_port.strip_prefix('[') {
        after_open.split_once(']').map(|(h, _)| h).unwrap_or("")
    } else if let Some((h, port)) = host_port.rsplit_once(':') {
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            ""
        }
    } else {
        host_port
    }
}

fn normalize_host_port_case(host_port: &str) -> String {
    host_port.to_ascii_lowercase()
}

fn normalize_host_arg(host: &str) -> String {
    let trimmed = host.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    extract_host_from_host_port(host_port).to_lowercase()
}

/// Host and tail (path, query, fragment) of a URL, as stored (ASCII case already folded).
fn split_url(url: &str) -> (&str, &str) {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    (extract_host_from_host_port(host_port), &rest[auth_end..])
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex(hi), hex(lo))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Decodes one punycode label without its `xn--` prefix (RFC 3492).
fn punycode_decode(input: &str) -> Option<String> {
    if !input.is_ascii() || input.len() > 63 {
        return None;
    }
    let (basic, encoded) = input.rsplit_once('-').unwrap_or(("", input));
    let mut out: Vec<char> = basic.chars().collect();
    let (mut n, mut i, mut bias) = (128u32, 0u32, 72u32);
    let mut digits = encoded.bytes().peekable();
    while digits.peek().is_some() {
        let old_i = i;
        let (mut weight, mut k) = (1u32, 36u32);
        loop {
            let digit = match digits.next()? {
                c @ b'a'..=b'z' => u32::from(c - b'a'),
                c @ b'A'..=b'Z' => u32::from(c - b'A'),
                c @ b'0'..=b'9' => u32::from(c - b'0') + 26,
                _ => return None,
            };
            i = i.checked_add(digit.checked_mul(weight)?)?;
            let threshold = k.saturating_sub(bias).clamp(1, 26);
            if digit < threshold {
                break;
            }
            weight = weight.checked_mul(36 - threshold)?;
            k += 36;
        }
        let len = out.len() as u32 + 1;
        let mut delta = (i - old_i) / if old_i == 0 { 700 } else { 2 };
        delta += delta / len;
        let mut shift = 0;
        while delta > 455 {
            delta /= 35;
            shift += 36;
        }
        bias = shift + 36 * delta / (delta + 38);
        n = n.checked_add(i / len)?;
        i %= len;
        out.insert(i as usize, char::from_u32(n)?);
        i += 1;
    }
    Some(out.into_iter().collect())
}

/// Lowercase Unicode form of a host (`xn--` labels decoded).
fn unicode_host(host: &str) -> String {
    let lower = host.to_lowercase();
    if !lower.contains("xn--") {
        return lower;
    }
    lower
        .split('.')
        .map(|label| {
            label
                .strip_prefix("xn--")
                .and_then(punycode_decode)
                .map_or_else(|| label.to_string(), |d| d.to_lowercase())
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn sanitize_optional_title(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, MAX_TITLE_CHARS)
}

fn sanitize_title(raw: &str, fallback_url: &str) -> String {
    let cleaned = sanitize_optional_title(raw);
    if cleaned.is_empty() {
        let host = unicode_host(split_url(fallback_url).0);
        truncate_chars(&host, MAX_TITLE_CHARS)
    } else {
        cleaned
    }
}

fn bookmark_fallback_title(url: &str) -> String {
    let host = unicode_host(split_url(url).0);
    if host.is_empty() {
        truncate_chars(url, MAX_TITLE_CHARS)
    } else {
        truncate_chars(&host, MAX_TITLE_CHARS)
    }
}

fn sanitize_session(session: &mut Session) {
    sanitize_tabs(&mut session.tabs, &mut session.active);
    if session.windows.is_empty() {
        session.last_active = 0;
        return;
    }
    let mut last_active = 0;
    let mut kept = Vec::with_capacity(session.windows.len());
    for (index, mut window) in session.windows.drain(..).enumerate() {
        sanitize_tabs(&mut window.tabs, &mut window.active);
        if window.tabs.is_empty() {
            continue;
        }
        if index == session.last_active {
            last_active = kept.len();
        }
        kept.push(window);
    }
    session.windows = kept;
    session.last_active = last_active;
    if session.windows.is_empty() {
        session.tabs.clear();
        session.active = 0;
    }
    session.copy_last_active();
}

fn sanitize_tabs(tabs: &mut Vec<SessionTab>, active_index: &mut usize) {
    let mut clean_tabs = Vec::with_capacity(tabs.len());
    // Index of the active tab among the ones that are kept.
    let mut active = 0;
    for (index, tab) in tabs.drain(..).enumerate() {
        let trimmed_url = tab.url.trim();
        let url = if trimmed_url.is_empty() {
            String::new()
        } else if let Some(http) = sanitize_http_url(trimmed_url) {
            http
        } else if is_allowed_internal_session_url(trimmed_url) {
            truncate_chars(trimmed_url, MAX_URL_CHARS)
        } else {
            continue;
        };
        let title = if tab.title.trim().is_empty() && url.is_empty() {
            "Ny flik".to_string()
        } else {
            sanitize_title(&tab.title, if url.is_empty() { "Ny flik" } else { &url })
        };
        clean_tabs.push(SessionTab {
            url,
            title,
            native: tab.native,
        });
        if index < *active_index {
            active += 1;
        }
    }
    *tabs = clean_tabs;
    *active_index = active.min(tabs.len().saturating_sub(1));
}

fn is_allowed_internal_session_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower == "simple://newtab"
        || lower == "simple://historik"
        || lower == "simple://bokmarken"
        || lower == "simple://installningar"
        || lower == "simple://nedladdningar"
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

fn search_url_from_template(template: &str, query: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(query.len() * 2);
    for &b in query.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(b >> 4) as usize] as char);
            encoded.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    let trimmed = template.trim();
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
        format!("https://www.google.com/search?q={encoded}")
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ============================================================================
// Disk I/O (Atomic Replace + Resilient Readers; Zero Personal Data Logged)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Read,
    Write,
    PartialAppend,
}

#[cfg(test)]
static FAULTS: Mutex<Vec<(PathBuf, Fault)>> = Mutex::new(Vec::new());

/// Lets the unit tests simulate disk failures; does nothing in the application.
fn injected_fault(path: &Path, fault: Fault) -> io::Result<()> {
    #[cfg(test)]
    if FAULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(p, f)| p == path && *f == fault)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let _ = (path, fault);
    Ok(())
}

/// Reads a whole file. Only a missing file is `Ok(None)`; other errors are retried briefly.
fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut delays = READ_RETRY_DELAYS.iter();
    loop {
        match injected_fault(path, Fault::Read).and_then(|()| fs::read(path)) {
            Ok(data) => return Ok(Some(data)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => match delays.next() {
                Some(delay) => thread::sleep(*delay),
                None => return Err(e),
            },
        }
    }
}

/// Returns the history and whether the file should be compacted.
fn load_history_from_disk(path: &Path, now_unix: i64) -> io::Result<(HistoryCache, bool)> {
    let mut cache = HistoryCache::default();
    let Some(raw_bytes) = read_file(path)? else {
        return Ok((cache, false));
    };

    let mut had_corrupt_lines = false;
    let mut log_lines = 0usize;
    for raw_line in raw_bytes.split(|&b| b == b'\n') {
        let line = trim_ascii_whitespace(raw_line);
        if line.is_empty() {
            continue;
        }
        log_lines += 1;
        had_corrupt_lines |= !cache.apply_line(line);
        // A deletion whose rewrite never ran: its data is still in the file.
        had_corrupt_lines |= is_delete_record(line);
    }

    let pruned = cache.prune(now_unix);
    let live = cache.entries.len();
    let bloated = log_lines > live.saturating_add(COMPACT_EXTRA_OPS_THRESHOLD)
        && log_lines > live.saturating_mul(2);
    Ok((cache, had_corrupt_lines || pruned || bloated))
}

/// Replaces the log with its live entries. Writes nothing if it cannot be read.
fn rewrite_history(path: &Path, now_unix: i64) -> io::Result<u64> {
    let (cache, _) = load_history_from_disk(path, now_unix)?;
    let dir = path.parent().unwrap_or(Path::new(""));
    write_compacted_history_atomic(dir, &cache.snapshot_entries_sorted())
}

/// Records are written with the `op` tag first.
fn is_delete_record(line: &[u8]) -> bool {
    line.starts_with(b"{\"op\":\"d") || line.starts_with(b"{\"op\":\"cs\"")
}

fn trim_ascii_whitespace(mut slice: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = slice.split_last() {
        if last.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}

#[derive(Deserialize)]
struct StoredBookmark {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    title: String,
    url: String,
}

/// Parses entry by entry. `None` if the file as a whole is unusable; the flag is set when
/// some entries had to be dropped.
fn parse_bookmarks(raw: &[u8]) -> Option<(BookmarksFile, bool)> {
    let raw = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
    let value: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let object = value.as_object()?;
    let list = match object.get("bookmarks") {
        Some(list) => list.as_array()?.as_slice(),
        None => &[],
    };
    let mut file = BookmarksFile {
        next_id: object.get("next_id").and_then(|v| v.as_u64()).unwrap_or(1),
        ..BookmarksFile::default()
    };
    let mut dropped = false;
    for entry in list {
        match StoredBookmark::deserialize(entry) {
            Ok(b) if sanitize_http_url(&b.url).is_some() => file.bookmarks.push(Bookmark {
                id: b.id,
                title: b.title,
                url: b.url,
            }),
            _ => dropped = true,
        }
    }
    Some((file, dropped))
}

/// An error means the file must be left alone: unreadable, or damaged and not backed up.
fn load_bookmarks_from_disk(path: &Path) -> io::Result<BookmarksFile> {
    let Some(raw) = read_file(path)? else {
        return Ok(BookmarksFile::default());
    };
    let parsed = parse_bookmarks(&raw);
    if parsed.as_ref().is_none_or(|(_, dropped)| *dropped) {
        backup_file(path)?;
    }
    Ok(parsed.map(|(file, _)| file).unwrap_or_default())
}

fn backup_paths(path: &Path) -> [PathBuf; MAX_BACKUPS] {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    std::array::from_fn(|n| match n {
        0 => path.with_file_name(format!("{name}.bak")),
        n => path.with_file_name(format!("{name}.bak.{}", n + 1)),
    })
}

/// Copies `path` to a free `.bak` name; an existing one is never overwritten. Fails with
/// `AlreadyExists` when all [`MAX_BACKUPS`] hold other data. Not synced here, as this may run
/// on the UI thread: see [`sync_backups`].
fn backup_file(path: &Path) -> io::Result<()> {
    let Some(data) = read_file(path)? else {
        return Ok(());
    };
    let slots = backup_paths(path);
    if slots.iter().any(|s| fs::read(s).is_ok_and(|d| d == data)) {
        return Ok(());
    }
    let target = slots
        .iter()
        .find(|s| !s.exists())
        .ok_or(io::ErrorKind::AlreadyExists)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?
        .write_all(&data)
}

/// Makes the backups durable before the worker overwrites the original.
fn sync_backups(path: &Path) -> io::Result<()> {
    for backup in backup_paths(path).iter().filter(|p| p.exists()) {
        OpenOptions::new().write(true).open(backup)?.sync_all()?;
    }
    Ok(())
}

/// Before the first write over a session file that was unreadable or damaged at start. A
/// session is not worth blocking all later saves for when the backup names are taken.
fn preserve_unread_session(path: &Path) -> io::Result<()> {
    match backup_file(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result.and_then(|()| sync_backups(path)),
    }
}

/// Removes temp files left behind by interrupted writes of the three data files.
fn remove_tmp_files(data_dir: &Path) {
    for (name, path) in data_files(data_dir) {
        if ["history.jsonl.tmp.", "bookmarks.json.tmp.", "session.json.tmp."]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            let _ = fs::remove_file(path);
        }
    }
}

fn remove_history_backups(data_dir: &Path) -> io::Result<()> {
    let mut result = Ok(());
    for (name, path) in data_files(data_dir) {
        if name.starts_with("history.")
            && name.contains(".bak")
            && let Err(e) = fs::remove_file(path)
        {
            result = Err(e);
        }
    }
    result
}

fn data_files(data_dir: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    fs::read_dir(data_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
}

/// Appends whole lines, returning the file size before and after. A partial line left by an
/// earlier crash is terminated first; a failed write is truncated away.
fn append_history_lines(data_dir: &Path, lines: &[String]) -> io::Result<(u64, u64)> {
    if !data_dir.as_os_str().is_empty() {
        fs::create_dir_all(data_dir)?;
    }
    let path = data_dir.join("history.jsonl");
    injected_fault(&path, Fault::Write)?;
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    let before = file.metadata()?.len();
    let mut buf = Vec::new();
    if before > 0 {
        let mut last = [0u8];
        file.seek(SeekFrom::Start(before - 1))?;
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            buf.push(b'\n');
        }
    }
    for line in lines {
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
    }
    let written = match injected_fault(&path, Fault::PartialAppend) {
        Ok(()) => file.write_all(&buf),
        Err(e) => file.write_all(&buf[..buf.len() / 2]).and(Err(e)),
    };
    if let Err(error) = written {
        // An append-only handle may not truncate, so use a second one.
        drop(file);
        if let Ok(file) = OpenOptions::new().write(true).open(&path) {
            let _ = file.set_len(before);
        }
        return Err(error);
    }
    Ok((before, before + buf.len() as u64))
}

fn write_compacted_history_atomic(data_dir: &Path, entries: &[HistoryEntry]) -> io::Result<u64> {
    let mut buf = Vec::with_capacity(entries.len() * 96);
    for entry in entries {
        let rec = HistoryLogRecord::Visit {
            url: entry.url.clone(),
            title: entry.title.clone(),
            ts: entry.last_visit,
            visits: entry.visits.max(1),
        };
        if serde_json::to_writer(&mut buf, &rec).is_ok() {
            buf.push(b'\n');
        }
    }
    write_file_atomic(&data_dir.join("history.jsonl"), &buf)?;
    Ok(buf.len() as u64)
}

fn write_bookmarks_atomic(data_dir: &Path, bm_file: &BookmarksFile) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(bm_file)?;
    write_file_atomic(&data_dir.join("bookmarks.json"), &data)
}

fn write_session_atomic(data_dir: &Path, session: &Session) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(session)?;
    write_file_atomic(&data_dir.join("session.json"), &data)
}

/// Atomically writes `data` to `path` via a unique temp file in the same directory + `sync_all` + `rename`.
fn write_file_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("store.dat");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = parent.join(format!("{file_name}.tmp.{pid}.{seq}"));

    let res = (|| -> io::Result<()> {
        injected_fault(path, Fault::Write)?;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

// ============================================================================
// Unit Tests & 5000-Entry Suggest Benchmark
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "sb_store_test_{label}_{}_{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sanitizes_urls_strips_userinfo_and_caps_lengths() {
        assert_eq!(
            sanitize_http_url("https://alice:secret@Example.COM:8443/path?email=a@b.com"),
            Some("https://example.com:8443/path?email=a@b.com".to_string())
        );
        assert_eq!(
            sanitize_http_url("http://user@localhost:3000/test"),
            Some("http://localhost:3000/test".to_string())
        );
        assert_eq!(
            sanitize_http_url("https://example.com/@username/post"),
            Some("https://example.com/@username/post".to_string())
        );

        // Forbidden schemes rejected
        assert_eq!(sanitize_http_url("about:blank"), None);
        assert_eq!(sanitize_http_url("data:text/html,<h1>hi</h1>"), None);
        assert_eq!(sanitize_http_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_http_url("file:///C:/secret.txt"), None);
        assert_eq!(sanitize_http_url("simple://historik"), None);
        assert_eq!(sanitize_http_url("https://"), None);
        assert_eq!(sanitize_http_url("https://example.com/a\nb"), None);

        // Length caps (URL <= 2000 chars, title <= 200 chars, Unicode-safe)
        let long_path = "ä".repeat(2_500);
        let long_url = format!("https://example.com/{long_path}");
        let clean_u = sanitize_http_url(&long_url).unwrap();
        assert_eq!(clean_u.chars().count(), MAX_URL_CHARS);

        let long_title = "ÅÄÖ ".repeat(100);
        let clean_t = sanitize_title(&long_title, "https://example.com");
        assert!(clean_t.chars().count() <= MAX_TITLE_CHARS);
    }

    #[test]
    fn handles_corrupt_history_and_mid_write_crash_lines() {
        let tmp = TempDir::new("corrupt_history");
        let now = now_unix_secs();
        let path = tmp.0.join("history.jsonl");

        // Mix valid lines, garbage JSON, invalid UTF-8 bytes, and a truncated final line (crash mid-write).
        let mut raw = Vec::new();
        raw.extend_from_slice(
            format!(
                "{{\"op\":\"v\",\"url\":\"https://svt.se/nyheter\",\"title\":\"SVT Nyheter\",\"ts\":{}}}\n",
                now - 100
            )
            .as_bytes(),
        );
        raw.extend_from_slice(b"{corrupt json line!!!\n");
        raw.extend_from_slice(b"\xFF\xFE\x80invalid utf8 line\n");
        raw.extend_from_slice(
            format!(
                "{{\"op\":\"v\",\"url\":\"https://user:pass@dn.se/\",\"title\":\"Dagens Nyheter\",\"ts\":{}}}\n",
                now - 50
            )
            .as_bytes(),
        );
        // Simulate crash mid-write without trailing newline
        raw.extend_from_slice(b"{\"op\":\"v\",\"url\":\"https://broken.example");
        fs::write(&path, raw).unwrap();

        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(80),
            Duration::from_millis(50),
        );
        assert!(!store.is_history_loaded());
        let entries = store.history_entries(None);
        assert!(store.is_history_loaded());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].url, "https://dn.se/");
        assert_eq!(entries[1].url, "https://svt.se/nyheter");

        // Unloading frees memory cache.
        store.unload_history();
        assert!(!store.is_history_loaded());
    }

    #[test]
    fn corrupt_bookmarks_creates_bak_and_leftover_tmp_ignored() {
        let tmp = TempDir::new("corrupt_bookmarks");
        let bm_path = tmp.0.join("bookmarks.json");
        let corrupt_bytes = b"{not valid json for bookmarks";
        fs::write(&bm_path, corrupt_bytes).unwrap();
        // Also simulate a leftover crash temp file
        fs::write(tmp.0.join("bookmarks.json.tmp.9999.1"), b"partial").unwrap();

        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(80),
            Duration::from_millis(50),
        );
        assert!(store.bookmarks().is_empty());

        let bak_path = tmp.0.join("bookmarks.json.bak");
        assert!(bak_path.is_file(), "corrupt bookmarks.json must be backed up to .bak");
        assert_eq!(fs::read(&bak_path).unwrap(), corrupt_bytes);

        // Adding a new bookmark writes a valid file atomically.
        let added = store
            .add_bookmark("Rust", "https://user:pw@www.rust-lang.org/")
            .unwrap();
        assert_eq!(added.url, "https://www.rust-lang.org/");
        assert!(store.is_bookmarked("https://www.rust-lang.org/"));
        assert!(store.is_bookmarked("https://someone@www.rust-lang.org/"));
        store.flush();

        // Reload in fresh Store
        let store2 = Store::new(tmp.0.clone());
        let loaded = store2.bookmarks();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Rust");
        assert_eq!(loaded[0].url, "https://www.rust-lang.org/");
    }

    #[test]
    fn unicode_swedish_matching_in_suggest_and_history() {
        let tmp = TempDir::new("unicode_sv");
        let now = now_unix_secs();
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(80),
            Duration::from_millis(50),
        );

        store.record_visit_at(
            "https://www.gp.se/nyheter/goteborg",
            "Göteborgs-Posten — Äpplen och Åar i Örebro",
            now - 60,
        );
        store.record_visit_at(
            "https://sv.wikipedia.org/wiki/%C3%85ngstr%C3%B6m",
            "Ångström — Wikipedia",
            now - 120,
        );
        store.add_bookmark("Öresundsbron trafik", "https://www.oresundsbron.com/sv");
        store.flush();

        // Case-insensitive å/ä/ö matching
        let s1 = store.suggest_at("äpplen", 7, now);
        assert!(s1.iter().any(|s| s.url == "https://www.gp.se/nyheter/goteborg"));

        let s2 = store.suggest_at("ÅNGSTRÖM", 7, now);
        assert!(s2.iter().any(|s| s.title.contains("Ångström")));

        let s3 = store.suggest_at("öresund", 7, now);
        assert_eq!(s3[0].kind, SuggestionKind::Bookmark);
        assert_eq!(s3[0].url, "https://www.oresundsbron.com/sv");

        // History search also supports åäö
        let h = store.history_entries(Some("göteborg"));
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].url, "https://www.gp.se/nyheter/goteborg");
    }

    #[test]
    fn delete_url_delete_host_clear_since_and_compaction() {
        let tmp = TempDir::new("compaction");
        let now = now_unix_secs();
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(80),
            Duration::from_millis(50),
        );

        // Record old (> 90 days) entry + recent entries + duplicates
        store.record_visit_at(
            "https://expired.example.com/",
            "Expired",
            now - HISTORY_RETENTION_SECS - 10,
        );
        store.record_visit_at("https://keep.example.com/a", "Keep A", now - 7_200);
        store.record_visit_at("https://keep.example.com/a", "Keep A Updated", now - 3_600);
        store.record_visit_at("https://remove-one.example.com/x", "Remove One", now - 1_800);
        store.record_visit_at("https://drop-host.se/1", "Drop 1", now - 900);
        store.record_visit_at("https://drop-host.se/2", "Drop 2", now - 600);
        store.record_visit_at("https://recent.example.com/now", "Very Recent", now - 30);

        store.delete_url("https://user@remove-one.example.com/x");
        store.delete_host("DROP-HOST.SE");
        store.clear_since(Some(now - 300)); // removes "Very Recent"
        store.compact_history_at(now);
        store.flush();

        // Reload in a brand new Store instance and verify compacted file contents
        let raw = fs::read_to_string(store.history_path()).unwrap();
        let line_count = raw.lines().count();
        assert_eq!(line_count, 1, "compacted history.jsonl should have exactly 1 live line");

        let store2 = Store::new(tmp.0.clone());
        store2.ensure_history_loaded();
        let entries = store2.history_entries(None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://keep.example.com/a");
        assert_eq!(entries[0].title, "Keep A Updated");
        assert_eq!(entries[0].visits, 2);

        // Clear all wipes disk file cleanly
        store2.clear_since(None);
        store2.flush();
        let raw_after = fs::read_to_string(store2.history_path()).unwrap();
        assert!(raw_after.trim().is_empty());
    }

    #[test]
    fn bookmarks_crud_and_ordering() {
        let tmp = TempDir::new("bookmarks_crud");
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(80),
            Duration::from_millis(50),
        );

        let a = store.add_bookmark("A", "https://a.example.com").unwrap();
        let b = store.add_bookmark("B", "https://b.example.com").unwrap();
        let c = store.add_bookmark("C", "https://c.example.com").unwrap();
        // Duplicate URL returns existing without duplicating
        assert_eq!(
            store.add_bookmark("A2", "https://a.example.com").unwrap().id,
            a.id
        );

        assert!(store.rename_bookmark(b.id, "B Renamed"));
        assert!(store.move_bookmark(c.id, 0)); // [C, A, B Renamed]
        assert!(store.remove_bookmark(a.id)); // [C, B Renamed]
        store.flush();

        let store2 = Store::new(tmp.0.clone());
        let list = store2.bookmarks();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].title, "C");
        assert_eq!(list[1].title, "B Renamed");
        assert!(!store2.is_bookmarked("https://a.example.com"));
        assert!(store2.is_bookmarked("https://b.example.com"));
    }

    #[test]
    fn bookmarks_keep_empty_title_after_rename_and_reload() {
        let tmp = TempDir::new("bookmarks_empty_title");
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(80),
            Duration::from_millis(50),
        );

        let a = store.add_bookmark("Keep Me", "https://keep.example.com").unwrap();
        let b = store.add_bookmark("Clear Me", "https://clear.example.com").unwrap();
        let c = store.add_bookmark("Whitespace", "https://space.example.com").unwrap();

        assert!(store.rename_bookmark(b.id, ""));
        assert!(store.rename_bookmark(c.id, "   \t  "));
        store.flush();

        let store2 = Store::new(tmp.0.clone());
        let list = store2.bookmarks();
        assert_eq!(list.len(), 3);
        assert_eq!(list.iter().find(|bm| bm.id == a.id).unwrap().title, "Keep Me");
        assert_eq!(list.iter().find(|bm| bm.id == b.id).unwrap().title, "");
        assert_eq!(list.iter().find(|bm| bm.id == c.id).unwrap().title, "");

        let suggestions = store2.suggest_at("clear.example", 5, 1_700_000_000);
        let hit = suggestions
            .iter()
            .find(|s| s.url == b.url)
            .expect("unnamed bookmark should remain searchable");
        assert_eq!(hit.kind, SuggestionKind::Bookmark);
        assert_eq!(hit.title, "clear.example.com");
    }

    #[test]
    fn session_debounce_unchanged_skip_and_final_flush_on_drop() {
        let tmp = TempDir::new("session_lifecycle");
        let session_path = tmp.0.join("session.json");

        {
            let store = Store::with_timings(
                tmp.0.clone(),
                Duration::from_millis(120),
                Duration::from_secs(30), // long debounce to prove Drop flushes immediately!
            );
            assert!(!store.is_worker_running(), "no worker thread at startup");
            assert_eq!(store.load_session(), None);

            let s1 = Session {
                tabs: vec![
                    SessionTab {
                        url: "https://user:pw@example.com/one".into(),
                        title: "One".into(),
                        native: false,
                    },
                    SessionTab {
                        url: "https://www.twitch.tv/gamesdonequick".into(),
                        title: "GDQ".into(),
                        native: true,
                    },
                ],
                active: 1,
                ..Default::default()
            };
            store.save_session(s1.clone());
            // Calling save_session again with identical data is a no-op
            store.save_session(s1);
            // File should NOT be written yet due to 30s debounce
            assert!(!session_path.exists());
            // Drop happens here -> must flush immediately!
        }

        assert!(session_path.exists(), "Drop must flush debounced session");
        let store2 = Store::new(tmp.0.clone());
        let loaded = store2.load_session().unwrap();
        assert_eq!(loaded.active, 1);
        assert_eq!(loaded.tabs.len(), 2);
        assert_eq!(loaded.tabs[0].url, "https://example.com/one");
        assert!(loaded.tabs[1].native);
    }

    #[test]
    fn read_only_worker_goes_idle_instead_of_spinning() {
        let tmp = TempDir::new("read_only_idle");
        let store = Store::with_timings_and_mode(
            tmp.0.clone(),
            Duration::from_millis(100),
            Duration::from_millis(50),
            true,
        );
        // Wakes the worker without `flush`, like opening the address field does.
        store.request_history_load();
        store.save_session(Session::default());
        let start = Instant::now();
        while store.is_worker_running() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!store.is_worker_running(), "read-only worker must go idle");
        assert_eq!(fs::read_dir(&tmp.0).map_or(0, |d| d.count()), 0);
    }

    #[test]
    fn worker_thread_exits_when_idle_and_restarts_on_next_write() {
        let tmp = TempDir::new("worker_idle");
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(100),
            Duration::from_millis(50),
        );
        assert!(!store.is_worker_running());

        store.record_visit("https://example.com/1", "One");
        store.flush();

        // Wait briefly past the 100ms idle timeout for worker to exit cleanly.
        let start = Instant::now();
        while store.is_worker_running() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !store.is_worker_running(),
            "worker thread must exit when idle"
        );

        // Next write transparently respawns worker and persists cleanly.
        store.record_visit("https://example.com/2", "Two");
        store.flush();

        let store2 = Store::new(tmp.0.clone());
        assert_eq!(store2.history_entries(None).len(), 2);
    }

    #[test]
    fn benchmark_suggest_5000_entries_under_2ms() {
        let tmp = TempDir::new("bench_5000");
        let now = now_unix_secs();
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_millis(100),
            Duration::from_millis(50),
        );

        // Populate 5000 realistic history entries directly in compacted history.jsonl so setup is fast.
        let hosts = [
            "docs.rs",
            "github.com",
            "www.rust-lang.org",
            "sv.wikipedia.org",
            "www.svt.se",
            "www.dn.se",
            "www.twitch.tv",
            "www.youtube.com",
            "www.reddit.com",
            "stackoverflow.com",
            "www.expressen.se",
            "www.aftonbladet.se",
            "crates.io",
            "news.ycombinator.com",
            "developer.mozilla.org",
        ];
        let topics = [
            "rust-slint-guider",
            "webbläsare-prestanda",
            "nyheter-sverige-göteborg",
            "programmering-minneshantering",
            "öppna-källkod-projekt",
            "livestream-chatt-spel",
            "dokumentation-api-referens",
            "verktyg-kompilering-windows",
        ];

        let mut entries = Vec::with_capacity(MAX_HISTORY_URLS);
        for i in 0..MAX_HISTORY_URLS {
            let host = hosts[i % hosts.len()];
            let topic = topics[(i / hosts.len()) % topics.len()];
            entries.push(HistoryEntry {
                url: format!("https://{host}/{topic}/artikel-{i}"),
                title: format!("Artikel {i} — {topic} på {host} (ÅÄÖ test)"),
                last_visit: now - ((i as i64) * 900),
                visits: ((i % 40) as u32) + 1,
            });
        }
        write_compacted_history_atomic(&tmp.0, &entries).unwrap();

        for i in 0..40 {
            let _ = store.add_bookmark(
                &format!("Bokmärke {i} — Rust & ÅÄÖ"),
                &format!("https://docs.rs/crate-{i}/latest"),
            );
        }
        store.flush();

        // Load once (simulating address bar focus)
        store.ensure_history_loaded();
        assert_eq!(store.history_entries(None).len(), MAX_HISTORY_URLS);

        let queries = ["rust", "docs.rs", "göteborg", "nyheter svt", "åäö", "zzznotfound"];
        let mut worst_us = 0u128;
        let mut total_us = 0u128;
        let runs_per_query = 10;

        for q in queries {
            for _ in 0..runs_per_query {
                let t0 = Instant::now();
                let res = store.suggest_at(q, 7, now);
                let dt_us = t0.elapsed().as_micros();
                worst_us = worst_us.max(dt_us);
                total_us += dt_us;
                assert!(!res.is_empty() && res.len() <= 7);
            }
        }

        let avg_us = total_us / ((queries.len() * runs_per_query) as u128);
        println!(
            "[BENCH] suggest(5000 entries): avg={:.3} ms ({avg_us} us), worst={:.3} ms ({worst_us} us)",
            avg_us as f64 / 1000.0,
            worst_us as f64 / 1000.0
        );

        // Enforce strict < 2 ms requirement in release builds (debug builds are ~5-10x slower).
        #[cfg(not(debug_assertions))]
        assert!(
            avg_us < 2_000,
            "suggest average {avg_us} us exceeded 2000 us budget"
        );
    }

    #[test]
    fn update_title_preserves_visit_count_and_persists_across_reload() {
        let dir = TempDir::new("update_title");
        let now = now_unix_secs();
        {
            let store = Store::with_timings(
                dir.0.clone(),
                Duration::from_millis(50),
                Duration::from_millis(50),
            );
            assert!(store.record_visit_at("https://example.com/article", "example.com", now));
            assert!(store.update_title("https://example.com/article", "Riktig titel på svenska"));
            store.flush();
            let entries = store.history_entries(None);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].visits, 1);
            assert_eq!(entries[0].title, "Riktig titel på svenska");
        }
        // Reload from disk and verify visit count is still 1 and title persisted.
        let store2 = Store::with_timings(
            dir.0.clone(),
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        let entries = store2.history_entries(None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].visits, 1);
        assert_eq!(entries[0].title, "Riktig titel på svenska");
    }

    // ------------------------------------------------------------------------
    // Failure handling and matching
    // ------------------------------------------------------------------------

    /// Simulated disk failure for one path; lifted when dropped.
    struct Failing(PathBuf, Fault);

    impl Failing {
        fn new(path: PathBuf, fault: Fault) -> Self {
            FAULTS.lock().unwrap().push((path.clone(), fault));
            Self(path, fault)
        }
    }

    impl Drop for Failing {
        fn drop(&mut self) {
            FAULTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(p, f)| !(*p == self.0 && *f == self.1));
        }
    }

    fn store_in(dir: &TempDir) -> Store {
        Store::with_timings(dir.0.clone(), Duration::from_secs(1), Duration::from_millis(20))
    }

    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while !done() {
            if start.elapsed() > Duration::from_secs(5) {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn one_tab(url: &str) -> Session {
        Session {
            tabs: vec![SessionTab {
                url: url.into(),
                title: "t".into(),
                native: false,
            }],
            active: 0,
            ..Default::default()
        }
    }

    #[test]
    fn unreadable_history_is_never_compacted_over_and_additions_are_merged() {
        let tmp = TempDir::new("unread_history");
        let store = store_in(&tmp);
        store.record_visit("https://old.example.com/", "Old");
        store.flush();

        let failing = Failing::new(store.history_path(), Fault::Read);
        assert!(store.history_entries(None).is_empty());
        assert!(!store.is_history_loaded());
        assert!(store.last_error().is_some());
        store.record_visit("https://new.example.com/", "New");
        store.compact_history();
        store.flush();
        assert!(fs::read_to_string(store.history_path()).unwrap().contains("old.example.com"));

        drop(failing);
        assert_eq!(store.history_entries(None).len(), 2);
        store.flush();
        assert_eq!(store_in(&tmp).history_entries(None).len(), 2);
        assert_eq!(store.last_error(), None);
    }

    #[test]
    fn unreadable_bookmarks_are_kept_and_additions_merged() {
        let tmp = TempDir::new("unread_bookmarks");
        let first = store_in(&tmp);
        first.add_bookmark("Old", "https://old.example.com/");
        first.flush();
        let before = fs::read(first.bookmarks_path()).unwrap();

        let mut store = store_in(&tmp);
        store.bookmark_retry = Duration::ZERO;
        let failing = Failing::new(store.bookmarks_path(), Fault::Read);
        assert!(store.add_bookmark("New", "https://new.example.com/").is_some());
        store.flush();
        assert_eq!(fs::read(store.bookmarks_path()).unwrap(), before);
        assert!(store.last_error().is_some());

        drop(failing);
        assert_eq!(store.bookmarks().len(), 2);
        store.flush();
        assert_eq!(store_in(&tmp).bookmarks().len(), 2);
        assert_eq!(store.last_error(), None);
    }

    #[test]
    fn unreadable_session_is_left_alone_until_readable() {
        let tmp = TempDir::new("unread_session");
        let path = tmp.0.join("session.json");
        let original = serde_json::to_vec(&one_tab("https://old.example.com/")).unwrap();
        fs::write(&path, &original).unwrap();

        let store = store_in(&tmp);
        let failing = Failing::new(path.clone(), Fault::Read);
        assert_eq!(store.load_session(), None);
        store.save_session(one_tab("https://new.example.com/"));
        store.flush();
        assert_eq!(fs::read(&path).unwrap(), original);

        drop(failing);
        store.flush();
        assert!(fs::read_to_string(&path).unwrap().contains("new.example.com"));
        assert_eq!(fs::read(tmp.0.join("session.json.bak")).unwrap(), original);
    }

    #[test]
    fn bookmarks_parse_per_entry_and_backups_are_never_overwritten() {
        let tmp = TempDir::new("bak_limit");
        let path = tmp.0.join("bookmarks.json");
        fs::write(
            &path,
            r#"{"bookmarks":[{"id":1,"url":"https://a.example.com/"},{"id":"x"},7]}"#,
        )
        .unwrap();
        assert_eq!(store_in(&tmp).bookmarks().len(), 1);
        let first = fs::read(tmp.0.join("bookmarks.json.bak")).unwrap();

        for text in ["broken 2", "broken 3"] {
            fs::write(&path, text).unwrap();
            assert!(store_in(&tmp).bookmarks().is_empty());
        }
        fs::write(&path, "broken 4").unwrap();
        let store = store_in(&tmp);
        store.add_bookmark("New", "https://new.example.com/");
        store.flush();

        assert_eq!(fs::read_to_string(&path).unwrap(), "broken 4");
        assert_eq!(fs::read(tmp.0.join("bookmarks.json.bak")).unwrap(), first);
        assert_eq!(fs::read_to_string(tmp.0.join("bookmarks.json.bak.2")).unwrap(), "broken 2");
        assert_eq!(fs::read_to_string(tmp.0.join("bookmarks.json.bak.3")).unwrap(), "broken 3");
        assert!(store.last_error().is_some());
    }

    #[test]
    fn deletions_remove_data_from_disk() {
        let tmp = TempDir::new("delete_disk");
        let store = store_in(&tmp);
        let on_disk = || fs::read_to_string(store.history_path()).unwrap();
        store.record_visit("https://secret.example.com/", "Hemlig");
        store.record_visit("https://host.example.org/a", "Värd");
        store.record_visit("https://keep.example.net/", "Kvar");
        fs::write(tmp.0.join("history.jsonl.tmp.1.1"), "secret").unwrap();
        fs::write(tmp.0.join("history.jsonl.bak"), "secret").unwrap();

        // None of these needs the history in memory.
        store.delete_url("https://secret.example.com/");
        store.delete_host("host.example.org");
        store.flush();
        assert!(!on_disk().contains("secret") && !on_disk().contains("host.example.org"));
        assert!(on_disk().contains("keep.example.net"));
        assert!(!tmp.0.join("history.jsonl.tmp.1.1").exists());
        assert!(tmp.0.join("history.jsonl.bak").exists());

        store.clear_since(Some(now_unix_secs() - 60));
        store.flush();
        assert!(on_disk().is_empty());

        store.clear_since(None);
        store.flush();
        assert!(!tmp.0.join("history.jsonl.bak").exists());
    }

    #[test]
    fn deletion_left_in_log_is_compacted_at_next_load() {
        let tmp = TempDir::new("delete_leftover");
        let now = now_unix_secs();
        let path = tmp.0.join("history.jsonl");
        fs::write(
            &path,
            format!(
                "{{\"op\":\"v\",\"url\":\"https://secret.example.com/\",\"title\":\"s\",\"ts\":{now}}}\n\
                 {{\"op\":\"du\",\"url\":\"https://secret.example.com/\",\"ts\":{now}}}\n"
            ),
        )
        .unwrap();
        let store = store_in(&tmp);
        assert!(store.history_entries(None).is_empty());
        store.flush();
        assert!(wait_for(|| fs::read(&path).unwrap().is_empty()));
    }

    #[test]
    fn failed_writes_stay_pending_and_are_retried() {
        let tmp = TempDir::new("write_retry");
        let store = store_in(&tmp);
        let reported = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reported);
        store.set_error_callback(move |message| sink.lock().unwrap().push(message));
        let failing: Vec<Failing> = [
            store.history_path(),
            store.bookmarks_path(),
            store.session_path(),
        ]
        .into_iter()
        .map(|p| Failing::new(p, Fault::Write))
        .collect();

        store.record_visit("https://example.com/", "E");
        store.add_bookmark("E", "https://example.com/");
        store.save_session(one_tab("https://example.com/"));
        store.flush();
        // Unchanged, but not yet saved.
        store.save_session(one_tab("https://example.com/"));
        assert!(!store.session_path().exists());
        assert!(store.last_error().is_some());
        assert!(wait_for(|| reported.lock().unwrap().len() == 3));

        drop(failing);
        assert!(wait_for(|| store.session_path().exists()
            && store.bookmarks_path().exists()
            && store.history_path().exists()
            && store.last_error().is_none()));
    }

    #[test]
    fn exit_flush_is_bounded_when_writes_keep_failing() {
        let tmp = TempDir::new("exit_bounded");
        let store = store_in(&tmp);
        let _failing = Failing::new(store.history_path(), Fault::Write);
        store.record_visit("https://example.com/", "E");
        let start = Instant::now();
        store.shutdown();
        drop(store);
        assert!(start.elapsed() < Duration::from_millis(1_500), "{:?}", start.elapsed());
    }

    #[test]
    fn append_repairs_partial_line_and_truncates_failed_write() {
        let tmp = TempDir::new("append");
        let path = tmp.0.join("history.jsonl");
        fs::write(&path, "partial").unwrap();
        let lines = ["whole".to_string()];
        {
            let _failing = Failing::new(path.clone(), Fault::PartialAppend);
            assert!(append_history_lines(&tmp.0, &lines).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "partial");
        }
        append_history_lines(&tmp.0, &lines).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "partial\nwhole\n");
    }

    #[test]
    fn typed_addresses_match_with_and_without_scheme() {
        let tmp = TempDir::new("typed");
        let store = store_in(&tmp);
        store.record_visit("https://www.svt.se/nyheter/inrikes", "Inrikes");
        let now = now_unix_secs();
        for query in ["svt.se/nyheter", "https://svt.se", "www.svt.se/ny", "https://www.svt.se/"] {
            assert_eq!(store.suggest_at(query, 7, now)[0].kind, SuggestionKind::History, "{query}");
            assert_eq!(store.history_entries(Some(query)).len(), 1, "{query}");
        }
    }

    #[test]
    fn suggest_does_not_wait_and_async_load_reports() {
        let tmp = TempDir::new("async_load");
        let store = store_in(&tmp);
        store.record_visit("https://example.com/", "Exempel");
        store.flush();
        // Returns at once with whatever is loaded, and starts the load.
        assert!(!store.suggest("exempel", 7).is_empty());
        let (tx, rx) = std::sync::mpsc::channel();
        store.load_history_async(move |ok| tx.send(ok).unwrap());
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert_eq!(store.history_entries_if_loaded(None).unwrap().len(), 1);
        assert_eq!(store.loaded_history_count(), Some(1));
    }

    #[test]
    fn compaction_follows_growth_since_last_compaction() {
        let tmp = TempDir::new("growth");
        let store = store_in(&tmp);
        let url = format!("https://example.com/{}", "a".repeat(1_900));
        for _ in 0..400 {
            store.record_visit(&url, "Samma");
        }
        store.flush();
        assert!(wait_for(|| {
            fs::metadata(store.history_path()).is_ok_and(|m| m.len() < COMPACT_GROWTH_BYTES)
        }));
    }

    #[test]
    fn active_tab_is_remapped_when_tabs_are_dropped() {
        let tab = |url: &str| one_tab(url).tabs.remove(0);
        let mut session = Session {
            tabs: vec![
                tab("about:blank"),
                tab("https://a.example.com/"),
                tab("data:text/plain,x"),
                tab("https://b.example.com/"),
            ],
            active: 3,
            ..Default::default()
        };
        sanitize_session(&mut session);
        assert_eq!((session.tabs.len(), session.active), (2, 1));
    }

    #[test]
    fn encoded_paths_punycode_hosts_and_later_word_boundaries_match() {
        let tmp = TempDir::new("decoded");
        let store = store_in(&tmp);
        let now = now_unix_secs();
        store.record_visit("https://xn--rksmrgs-5wao1o.se/%C3%B6l", "Meny");
        for query in ["räksmörgås", "RÄKSMÖRGÅS.se/öl", "xn--rksmrgs-5wao1o.se", "öl"] {
            assert_eq!(store.suggest_at(query, 7, now)[0].kind, SuggestionKind::History, "{query}");
        }
        // The first occurrence is inside a word, the second starts one.
        let score = occurrence_score("smörgås gås", "gås", is_word_boundary_before, 2.0, 1.0);
        assert_eq!(score, 2.0);
    }

    #[test]
    fn save_session_keeps_existing_deadline_under_continuous_updates() {
        let tmp = TempDir::new("session_no_starve");
        let store = Store::with_timings(
            tmp.0.clone(),
            Duration::from_secs(1),
            Duration::from_millis(120),
        );
        let start = Instant::now();
        let mut wrote_during_stream = false;
        for i in 0..12 {
            let mut s = one_tab("https://ticking.example.com/");
            s.tabs[0].title = format!("Tick {i}");
            store.save_session(s);
            thread::sleep(Duration::from_millis(30));
            if store.session_path().exists() {
                wrote_during_stream = true;
                break;
            }
        }
        assert!(
            wrote_during_stream,
            "session.json must be written without starving when updates arrive faster than debounce ({:?})",
            start.elapsed()
        );
        store.flush();
        let loaded = store_in(&tmp).load_session().unwrap();
        assert_eq!(loaded.tabs[0].url, "https://ticking.example.com/");
    }

    fn saved_tab(url: &str) -> SessionTab {
        SessionTab {
            url: url.to_string(),
            title: "t".to_string(),
            native: false,
        }
    }

    fn saved_window(url: &str, x: i32) -> SessionWindow {
        SessionWindow {
            tabs: vec![saved_tab(url)],
            active: 0,
            place: Some(WindowPlace {
                x,
                y: 10,
                width: 800,
                height: 600,
            }),
            maximized: false,
        }
    }

    #[test]
    fn session_keeps_all_windows_and_old_fields_hold_the_last_active_one() {
        let session = Session::from_windows(
            vec![
                saved_window("https://a.example/", 1),
                saved_window("https://b.example/", 2),
            ],
            1,
        );
        let raw = serde_json::to_vec(&session).unwrap();
        let (read, damaged) = parse_session(&raw).unwrap();
        assert!(!damaged);
        assert_eq!(read, session);

        // What 0.2.x reads.
        #[derive(Deserialize)]
        struct Old {
            tabs: Vec<SessionTab>,
            active: usize,
        }
        let old: Old = serde_json::from_slice(&raw).unwrap();
        assert_eq!(old.tabs[old.active].url, "https://b.example/");

        let urls: Vec<String> = read
            .into_windows()
            .into_iter()
            .map(|w| w.tabs[0].url.clone())
            .collect();
        assert_eq!(urls, ["https://b.example/", "https://a.example/"]);
    }

    #[test]
    fn session_from_0_2_loads_as_one_window() {
        let raw = br#"{"tabs":[{"url":"https://a.example/","title":"A","native":false},
            {"url":"https://b.example/","title":"B","native":false}],"active":1}"#;
        let (session, damaged) = parse_session(raw).unwrap();
        assert!(!damaged);
        let windows = session.into_windows();
        assert_eq!(windows.len(), 1);
        assert_eq!((windows[0].tabs.len(), windows[0].active), (2, 1));
        assert_eq!(windows[0].place, None);
    }

    #[test]
    fn damaged_session_keeps_what_can_be_read() {
        assert!(parse_session(b"{\"tabs\":[").is_none());
        assert!(parse_session(b"[1]").is_none());

        let raw = br#"{"tabs":[],"active":0,"last_active":9,"windows":[
            {"tabs":"no"},
            {"tabs":[{"url":"https://a.example/","title":"A","native":false}],"place":{"x":"left"}}]}"#;
        let (session, damaged) = parse_session(raw).unwrap();
        assert!(damaged);
        assert_eq!(session.windows.len(), 1);
        assert_eq!(session.windows[0].place, None);
        assert_eq!(session.tabs[0].url, "https://a.example/");

        let raw = br#"{"tabs":[{"url":"https://a.example/","title":"A","native":false}],
            "active":0,"windows":7}"#;
        let (session, damaged) = parse_session(raw).unwrap();
        assert!(damaged);
        assert_eq!(session.into_windows().len(), 1);
    }

    #[test]
    fn damaged_window_is_backed_up_before_the_next_write() {
        let tmp = TempDir::new("damaged_window");
        let path = tmp.0.join("session.json");
        let original = br#"{"tabs":[],"active":0,"windows":[{"tabs":7},
            {"tabs":[{"url":"https://a.example/","title":"A","native":false}]}]}"#;
        fs::write(&path, original).unwrap();
        {
            let store = store_in(&tmp);
            assert!(store.load_session().is_some());
            store.save_session(one_tab("https://new.example.com/"));
        }
        assert_eq!(fs::read(tmp.0.join("session.json.bak")).unwrap(), original);
    }

    #[test]
    fn sanitizing_drops_empty_windows_and_follows_the_last_active_one() {
        let mut session = Session::from_windows(
            vec![
                saved_window("javascript:alert(1)", 1),
                saved_window("https://a.example/", 2),
                saved_window("https://b.example/", 3),
            ],
            2,
        );
        sanitize_session(&mut session);
        assert_eq!((session.windows.len(), session.last_active), (2, 1));
        assert_eq!(session.tabs[0].url, "https://b.example/");
    }
}

