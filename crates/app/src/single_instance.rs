//! Single-instance enforcement per data folder using a Win32 named mutex and a same-user
//! named pipe for forwarding URLs or "new window" launches to the running instance.
//!
//! Design goals:
//! - One writable instance per canonical data directory (different `SIMPLEBROWSER_DATA_DIR`
//!   values run completely independently side by side for tests).
//! - Same-user security enforced by the Windows kernel via an explicit SDDL DACL granting access
//!   only to the current user's SID, `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`,
//!   and `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`.
//! - Strict server-side payload validation: only `http://`, `https://`, or safe plain text
//!   (resolved via `resolve_address` to `http://`/`https://`), with 32 KB per-URL and 256 KB
//!   total payload caps; rejected payloads still raise the running window and report to stderr.
//! - Lifecycle state machine (`Starting` / `Running` / `Closing`) with an atomic claim ticket so
//!   every launch is handled by at most one side and a normal primary shutdown hands off cleanly
//!   to the next instance as writable primary instead of read-only mode.
//! - Overlapped, `stop_event`-interruptible pipe I/O with bounded waits (no `FlushFileBuffers`),
//!   so a suspended client never blocks the server or delays `InstanceGuard::stop()` beyond ~1 s.
//! - Minimal overhead: one 64 KB stack thread blocked on `WaitForMultipleObjects` (0% idle CPU).

use std::env;
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    GetLastError, HANDLE, HLOCAL, LocalFree, WAIT_ABANDONED, WAIT_EVENT, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, PeekNamedPipe,
    WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, INFINITE, OpenProcessToken, ReleaseMutex,
    ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows_core::{HSTRING, PWSTR};

use crate::address::{AddressAction, is_dangerous_scheme, is_simple_scheme, resolve_address};

pub const MAX_IPC_PAYLOAD_BYTES: usize = 256 * 1024;
pub const MAX_FORWARDED_ITEMS: usize = 16;
pub const MAX_FORWARDED_ITEM_BYTES: usize = 32 * 1024;
/// Wait budget when the primary is NOT answering on the pipe (e.g. suspended/deadlocked).
pub const FORWARD_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Wait budget for the UI dispatch reply once the primary IS alive and answered on the pipe.
pub const FORWARD_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Wait budget for the primary UI thread to claim a launch (slightly shorter than client response
/// timeout so the server cleanly cancels the claim ticket and replies `TIMEOUT` before client gives up).
pub const IPC_UI_DISPATCH_TIMEOUT: Duration = Duration::from_millis(4500);
/// Wait budget for retrying mutex acquisition while an exiting primary finishes `shutdown()`.
pub const CLOSING_RETRY_TIMEOUT: Duration = Duration::from_secs(10);

const PIPE_IO_SERVER_TIMEOUT_MS: u32 = 500;
const PIPE_CLIENT_DRAIN_TIMEOUT_MS: u32 = 300;
const PIPE_BUFFER_SIZE: u32 = 16 * 1024;
const PIPE_FIRST_INSTANCE_RETRIES: usize = 6;
const PIPE_FIRST_INSTANCE_RETRY_DELAY: Duration = Duration::from_millis(15);

/// A validated launch request forwarded from a secondary process to the running primary instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedLaunch {
    /// Validated `http://` / `https://` URLs. Empty means "new window / new tab".
    pub urls: Vec<String>,
}

/// Request delivered from the IPC pipe server to the primary instance dispatcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcRequest {
    /// Early probe before reading the client payload: return `Closing` if shutting down,
    /// `Accepted` otherwise.
    Probe,
    /// Validated launch payload to open in the primary window.
    Launch(ForwardedLaunch),
    /// Payload was rejected by validation; still raise the primary window without opening tabs.
    RaiseOnly,
}

/// Outcome of dispatching an [`IpcRequest`] to the primary UI thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchResult {
    /// Primary accepted and handled the request.
    Accepted,
    /// Primary is shutting down; client should retry acquiring the mutex and start as primary.
    Closing,
    /// Primary UI did not respond in time; launch was cancelled so the client may open read-only.
    TimedOut,
}

/// Lifecycle phase of the primary instance's UI event loop for IPC dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcPhase {
    Starting,
    Running,
    Closing,
}

const CLAIM_PENDING: u8 = 0;
const CLAIM_UI: u8 = 1;
const CLAIM_CANCELLED: u8 = 2;
const CLAIM_CLOSING: u8 = 3;

/// Shared handoff ticket between the IPC pipe thread and the UI thread.
///
/// An atomic claim state guarantees that a launch is handled by AT MOST ONE side:
/// either the primary UI thread claims and runs it, or the IPC thread cancels it on
/// timeout (allowing the secondary process to open it in read-only mode) or shutdown.
pub struct LaunchTicket {
    claim: AtomicU8,
    done: Mutex<Option<DispatchResult>>,
    cvar: Condvar,
    request: Mutex<Option<IpcRequest>>,
}

impl LaunchTicket {
    pub fn new(request: IpcRequest) -> Arc<Self> {
        Arc::new(Self {
            claim: AtomicU8::new(CLAIM_PENDING),
            done: Mutex::new(None),
            cvar: Condvar::new(),
            request: Mutex::new(Some(request)),
        })
    }

    /// Attempts to claim the launch on the UI thread. Returns `Some(request)` iff this call
    /// won the atomic transition `PENDING -> CLAIM_UI`; returns `None` if already timed out
    /// or cancelled due to shutdown.
    pub fn try_claim_by_ui(&self) -> Option<IpcRequest> {
        if self
            .claim
            .compare_exchange(
                CLAIM_PENDING,
                CLAIM_UI,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            self.request
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        } else {
            None
        }
    }

    /// Marks a UI-claimed launch as actually handled and wakes the waiting IPC thread.
    pub fn finish_ui(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if done.is_none() {
            *done = Some(DispatchResult::Accepted);
        }
        self.cvar.notify_all();
    }

    /// Attempts to cancel an unclaimed launch on timeout (`PENDING -> CLAIM_CANCELLED`).
    /// Returns `true` if cancelled (UI will never execute it), or `false` if UI already
    /// claimed it or shutdown already closed it.
    pub fn cancel_timeout(&self) -> bool {
        if self
            .claim
            .compare_exchange(
                CLAIM_PENDING,
                CLAIM_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            let _ = self
                .request
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
            if done.is_none() {
                *done = Some(DispatchResult::TimedOut);
            }
            self.cvar.notify_all();
            true
        } else {
            false
        }
    }

    /// Cancels an unfinished launch because the UI is closing.
    ///
    /// Applies both to unclaimed launches (`PENDING -> CLAIM_CLOSING`) AND to launches that
    /// were accepted by the UI callback right before `ui.run()` exited without finishing them.
    pub fn cancel_closing(&self) -> bool {
        let _ = self.claim.compare_exchange(
            CLAIM_PENDING,
            CLAIM_CLOSING,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = self
            .request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if done.is_none() {
            *done = Some(DispatchResult::Closing);
            self.cvar.notify_all();
            true
        } else {
            false
        }
    }

    /// Waits until the UI finishes, shutdown closes the gate, or `deadline` expires.
    pub fn wait_until(&self, deadline: Instant) -> DispatchResult {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(res) = *done {
                return res;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(done);
                if self.cancel_timeout() {
                    return DispatchResult::TimedOut;
                }
                // Lost the race: UI just claimed it or shutdown closed it. Wait briefly for `done`.
                let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
                let grace = Instant::now() + Duration::from_millis(250);
                while done.is_none() {
                    let left = grace.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return match self.claim.load(Ordering::Acquire) {
                            CLAIM_CLOSING => DispatchResult::Closing,
                            CLAIM_UI => DispatchResult::Accepted,
                            _ => DispatchResult::TimedOut,
                        };
                    }
                    done = self
                        .cvar
                        .wait_timeout(done, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                return done.unwrap_or(DispatchResult::TimedOut);
            }
            done = self
                .cvar
                .wait_timeout(done, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

struct IpcGateInner {
    phase: IpcPhase,
    /// Tickets arrived during `Starting`, waiting for the UI event loop to start.
    pending: Vec<Arc<LaunchTicket>>,
    /// Tickets posted to the UI event loop during `Running`, still awaiting completion.
    in_flight: Vec<Arc<LaunchTicket>>,
}

/// Single-mutex IPC lifecycle gate (`Starting` -> `Running` -> `Closing`) holding queued and
/// in-flight launch tickets so state transitions and queue draining are atomic.
pub struct IpcGate {
    inner: Mutex<IpcGateInner>,
}

impl IpcGate {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(IpcGateInner {
                phase: IpcPhase::Starting,
                pending: Vec::new(),
                in_flight: Vec::new(),
            }),
        }
    }

    pub fn phase(&self) -> IpcPhase {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    /// Transitions atomically from `Starting` to `Running` under the gate mutex, moves any
    /// early arrivals to `in_flight`, and posts each ticket to the UI event loop.
    pub fn mark_running<P>(&self, mut post_to_ui: P)
    where
        P: FnMut(Arc<LaunchTicket>) -> bool,
    {
        let queued = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.phase != IpcPhase::Starting {
                return;
            }
            inner.phase = IpcPhase::Running;
            let queued = std::mem::take(&mut inner.pending);
            inner.in_flight.extend(queued.iter().cloned());
            queued
        };

        for ticket in queued {
            if !post_to_ui(Arc::clone(&ticket)) {
                ticket.cancel_closing();
                self.remove_in_flight(&ticket);
            }
        }
    }

    /// Transitions atomically to `Closing` and cancels every queued (`Starting`) and
    /// unfinished (`in_flight`) ticket with [`DispatchResult::Closing`].
    pub fn mark_closing(&self) {
        let to_cancel = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.phase = IpcPhase::Closing;
            let mut all = std::mem::take(&mut inner.pending);
            all.append(&mut inner.in_flight);
            all
        };
        for ticket in to_cancel {
            ticket.cancel_closing();
        }
    }

    /// Dispatches an incoming [`IpcRequest`] from the pipe server thread.
    pub fn dispatch<P>(
        &self,
        request: IpcRequest,
        timeout: Duration,
        post_to_ui: P,
    ) -> DispatchResult
    where
        P: FnOnce(Arc<LaunchTicket>) -> bool,
    {
        if matches!(request, IpcRequest::Probe) {
            return if self.phase() == IpcPhase::Closing {
                DispatchResult::Closing
            } else {
                DispatchResult::Accepted
            };
        }

        let (phase, ticket) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match inner.phase {
                IpcPhase::Closing => return DispatchResult::Closing,
                IpcPhase::Starting => {
                    let ticket = LaunchTicket::new(request);
                    inner.pending.push(Arc::clone(&ticket));
                    (IpcPhase::Starting, ticket)
                }
                IpcPhase::Running => {
                    let ticket = LaunchTicket::new(request);
                    inner.in_flight.push(Arc::clone(&ticket));
                    (IpcPhase::Running, ticket)
                }
            }
        };

        if phase == IpcPhase::Running && !post_to_ui(Arc::clone(&ticket)) {
            ticket.cancel_closing();
            self.remove_ticket(&ticket);
            return DispatchResult::Closing;
        }

        let result = ticket.wait_until(Instant::now() + timeout);
        self.remove_ticket(&ticket);
        result
    }

    fn remove_in_flight(&self, ticket: &Arc<LaunchTicket>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.in_flight.retain(|t| !Arc::ptr_eq(t, ticket));
    }

    fn remove_ticket(&self, ticket: &Arc<LaunchTicket>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending.retain(|t| !Arc::ptr_eq(t, ticket));
        inner.in_flight.retain(|t| !Arc::ptr_eq(t, ticket));
    }
}

/// Outcome of attempting to acquire the single-instance lock for a data folder.
pub enum AcquireOutcome {
    /// This process owns the data folder mutex and runs the IPC pipe server.
    Primary(InstanceGuard),
    /// An already-running primary instance received and handled the forwarded launch -> exit.
    Forwarded,
    /// Another instance holds the mutex but did not respond within the timeout.
    TimedOut { message: String },
}

/// Keeps the named mutex and IPC pipe server alive for the lifetime of the primary instance.
pub struct InstanceGuard {
    mutex_handle: isize,
    stop_event: isize,
    server_thread: Option<JoinHandle<()>>,
}

impl InstanceGuard {
    /// Stops the IPC pipe server thread (always within ~1 s) and releases the named mutex cleanly.
    pub fn stop(&mut self) {
        if self.stop_event != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event as *mut c_void));
            }
        }
        if let Some(handle) = self.server_thread.take() {
            let _ = handle.join();
        }
        if self.stop_event != 0 {
            let ev = std::mem::replace(&mut self.stop_event, 0);
            unsafe {
                let _ = CloseHandle(HANDLE(ev as *mut c_void));
            }
        }
        if self.mutex_handle != 0 {
            let mtx = std::mem::replace(&mut self.mutex_handle, 0);
            let h = HANDLE(mtx as *mut c_void);
            unsafe {
                let _ = ReleaseMutex(h);
                let _ = CloseHandle(h);
            }
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct WirePayload {
    kind: String,
    #[serde(default)]
    items: Vec<String>,
}

/// Computes a stable canonical key for `data_dir` (case-insensitive normalized Windows path).
pub fn canonical_data_dir_key(data_dir: &Path) -> String {
    let _ = fs::create_dir_all(data_dir);
    let abs = fs::canonicalize(data_dir).unwrap_or_else(|_| {
        if data_dir.is_absolute() {
            data_dir.to_path_buf()
        } else {
            env::current_dir()
                .map(|cwd| cwd.join(data_dir))
                .unwrap_or_else(|_| data_dir.to_path_buf())
        }
    });
    normalize_path_key(&abs.to_string_lossy())
}

fn normalize_path_key(raw: &str) -> String {
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(verbatim) = raw.strip_prefix(r"\\?\") {
        verbatim.to_string()
    } else {
        raw.to_string()
    };
    let mut normalized = stripped.replace('/', "\\").to_lowercase();
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    normalized
}

/// Deterministic 128-bit FNV-1a hash formatted as 32 lowercase hex digits.
pub fn hash_key_hex(key: &str) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for &b in key.as_bytes() {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

pub fn mutex_name_for_dir(data_dir: &Path) -> String {
    let hash = hash_key_hex(&canonical_data_dir_key(data_dir));
    format!("Local\\SimpleBrowser-Mutex-{hash}")
}

pub fn pipe_name_for_dir(data_dir: &Path) -> String {
    let hash = hash_key_hex(&canonical_data_dir_key(data_dir));
    format!(r"\\.\pipe\SimpleBrowser-IPC-{hash}")
}

fn no_activate_env_enabled() -> bool {
    env::var("SIMPLEBROWSER_NO_ACTIVATE")
        .ok()
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Validates a single forwarded URL or plain-text search/domain argument.
/// Accepts ONLY `http://`, `https://`, or safe plain text that resolves to `http://`/`https://`,
/// with a 32 KB length cap and rejection of control characters, local paths, and other schemes.
pub fn validate_forwarded_item(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FORWARDED_ITEM_BYTES {
        return None;
    }
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    if is_simple_scheme(trimmed) || is_dangerous_scheme(trimmed) {
        return None;
    }

    // Reject Windows drive paths (`C:\...`, `C:/...`), UNC paths (`\\...`), and leading slashes.
    let bytes = trimmed.as_bytes();
    if trimmed.starts_with('\\') || trimmed.starts_with('/') {
        return None;
    }
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).is_some_and(|&c| c == b'\\' || c == b'/')
    {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        if trimmed.chars().any(char::is_whitespace) {
            return None;
        }
        let (_, rest) = trimmed.split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('\\') {
            return None;
        }
        return Some(trimmed.to_string());
    }

    // Reject any other explicit `scheme://...`.
    if trimmed.contains("://") {
        return None;
    }

    // Reject disallowed `scheme:...` prefixes even without `//`.
    const DISALLOWED_PREFIXES: &[&str] = &[
        "file:",
        "about:",
        "data:",
        "blob:",
        "mailto:",
        "ftp:",
        "edge:",
        "chrome:",
        "view-source:",
        "shell:",
        "ms-",
        "javascript:",
        "vbscript:",
        "simple:",
    ];
    if DISALLOWED_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return None;
    }

    // Also reject any single-token `scheme:something` unless it is a valid `host:port` (or IPv6).
    if !trimmed.chars().any(char::is_whitespace)
        && !trimmed.starts_with('[')
        && let Some((before_colon, after_colon)) = trimmed.split_once(':')
    {
        let port_part = after_colon.split(['/', '?', '#']).next().unwrap_or("");
        let is_port = !port_part.is_empty()
            && port_part.bytes().all(|b| b.is_ascii_digit())
            && port_part.parse::<u16>().is_ok_and(|p| p > 0);
        if !is_port
            && !before_colon.is_empty()
            && before_colon
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return None;
        }
    }

    match resolve_address(trimmed) {
        AddressAction::Web(resolved)
            if resolved.starts_with("http://") || resolved.starts_with("https://") =>
        {
            Some(resolved)
        }
        _ => None,
    }
}

/// Parses and validates a raw IPC payload sent over the named pipe.
pub fn parse_and_validate_payload(bytes: &[u8]) -> Result<ForwardedLaunch, String> {
    if bytes.is_empty() || bytes.len() > MAX_IPC_PAYLOAD_BYTES {
        return Err("IPC payload size out of bounds".into());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "IPC payload is not valid UTF-8".to_string())?
        .trim();
    let payload: WirePayload =
        serde_json::from_str(text).map_err(|e| format!("Invalid IPC JSON: {e}"))?;

    if payload.items.len() > MAX_FORWARDED_ITEMS {
        return Err("Too many forwarded items".into());
    }

    match payload.kind.as_str() {
        "new_window" => Ok(ForwardedLaunch { urls: Vec::new() }),
        "raise_rejected" => Err("Client payload exceeded total IPC size limit".into()),
        "open" => {
            if payload.items.is_empty() {
                return Ok(ForwardedLaunch { urls: Vec::new() });
            }
            let mut valid = Vec::with_capacity(payload.items.len());
            let mut rejected_count = 0usize;
            for item in &payload.items {
                if let Some(url) = validate_forwarded_item(item) {
                    valid.push(url);
                } else {
                    rejected_count += 1;
                }
            }
            if valid.is_empty() {
                return Err(format!(
                    "All {rejected_count} forwarded URL(s) were rejected by validation"
                ));
            }
            if rejected_count > 0 {
                eprintln!(
                    "[single_instance] avvisade {rejected_count} ogiltig(a) eller för lång(a) adress(er); öppnar {} giltig(a).",
                    valid.len()
                );
            }
            Ok(ForwardedLaunch { urls: valid })
        }
        other => Err(format!("Unknown IPC launch kind '{other}'")),
    }
}

fn encode_launch_payload(initial_urls: &[String]) -> Vec<u8> {
    if initial_urls.len() > MAX_FORWARDED_ITEMS {
        eprintln!(
            "SimpleBrowser: fler än {MAX_FORWARDED_ITEMS} adresser skickades; bara de första {MAX_FORWARDED_ITEMS} tas med."
        );
    }
    let payload = if initial_urls.is_empty() {
        WirePayload {
            kind: "new_window".to_string(),
            items: Vec::new(),
        }
    } else {
        WirePayload {
            kind: "open".to_string(),
            items: initial_urls
                .iter()
                .take(MAX_FORWARDED_ITEMS)
                .cloned()
                .collect(),
        }
    };
    let mut bytes =
        serde_json::to_vec(&payload).unwrap_or_else(|_| b"{\"kind\":\"new_window\"}".to_vec());
    bytes.push(b'\n');
    if bytes.len() > MAX_IPC_PAYLOAD_BYTES {
        eprintln!(
            "SimpleBrowser: vidarebefordrade adresser överskred maxgränsen ({MAX_IPC_PAYLOAD_BYTES} byte); höjer befintligt fönster."
        );
        return b"{\"kind\":\"raise_rejected\"}\n".to_vec();
    }
    bytes
}

/// Acquires the single-instance lock for `data_dir` or forwards `initial_urls` to the running
/// primary instance.
pub fn acquire_or_forward<F>(
    data_dir: &Path,
    initial_urls: &[String],
    on_launch: F,
) -> AcquireOutcome
where
    F: Fn(IpcRequest) -> DispatchResult + Send + Sync + 'static,
{
    acquire_or_forward_with_timeouts(
        data_dir,
        initial_urls,
        FORWARD_CONNECT_TIMEOUT,
        FORWARD_RESPONSE_TIMEOUT,
        CLOSING_RETRY_TIMEOUT,
        on_launch,
    )
}

#[cfg(test)]
pub fn acquire_or_forward_with_timeout<F>(
    data_dir: &Path,
    initial_urls: &[String],
    timeout: Duration,
    on_launch: F,
) -> AcquireOutcome
where
    F: Fn(IpcRequest) -> DispatchResult + Send + Sync + 'static,
{
    acquire_or_forward_with_timeouts(data_dir, initial_urls, timeout, timeout, timeout, on_launch)
}

pub fn acquire_or_forward_with_timeouts<F>(
    data_dir: &Path,
    initial_urls: &[String],
    connect_timeout: Duration,
    response_timeout: Duration,
    closing_retry_timeout: Duration,
    on_launch: F,
) -> AcquireOutcome
where
    F: Fn(IpcRequest) -> DispatchResult + Send + Sync + 'static,
{
    let mutex_name = mutex_name_for_dir(data_dir);
    let pipe_name = pipe_name_for_dir(data_dir);

    let sd = match SameUserSecurityDescriptor::for_current_user() {
        Ok(sd) => sd,
        Err(err) => {
            return AcquireOutcome::TimedOut {
                message: format!(
                    "Kunde inte skapa säkerhetsdeskriptor för eninstanslås ({err}); startar utan att spara data."
                ),
            };
        }
    };
    let sa = sd.as_security_attributes();

    let h_mutex = match unsafe { CreateMutexW(Some(&sa), true, &HSTRING::from(&mutex_name)) } {
        Ok(h) => h,
        Err(err) => {
            return AcquireOutcome::TimedOut {
                message: format!(
                    "Kunde inte skapa eninstansmutex ({err}); startar utan att spara data."
                ),
            };
        }
    };

    struct MutexHandleGuard(Option<HANDLE>);
    impl MutexHandleGuard {
        fn take(&mut self) -> HANDLE {
            self.0.take().expect("mutex handle already taken")
        }
    }
    impl Drop for MutexHandleGuard {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
    }
    let mut mutex_guard = MutexHandleGuard(Some(h_mutex));

    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let mut owns_mutex = if !already_exists {
        true
    } else {
        let wait = unsafe { WaitForSingleObject(h_mutex, 0) };
        wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED
    };

    if !owns_mutex {
        let payload = encode_launch_payload(initial_urls);
        let first_status = forward_via_pipe(
            &pipe_name,
            &payload,
            h_mutex,
            connect_timeout,
            response_timeout,
        );
        match first_status {
            ForwardStatus::AcquiredMutex => {
                owns_mutex = true;
            }
            ForwardStatus::Accepted => return AcquireOutcome::Forwarded,
            ForwardStatus::Rejected => {
                eprintln!(
                    "SimpleBrowser: avvisade ogiltig eller för lång adress som skickades till körande instans."
                );
                return AcquireOutcome::Forwarded;
            }
            ForwardStatus::Closing => {
                let closing_deadline = Instant::now() + closing_retry_timeout;
                loop {
                    let Some(rem) = closing_deadline.checked_duration_since(Instant::now()) else {
                        return AcquireOutcome::TimedOut {
                            message: format!(
                                "En annan instans av SimpleBrowser avslutades inte inom {:.1} s. Startar i skrivskyddat läge utan att spara historik, bokmärken eller session.",
                                closing_retry_timeout.as_secs_f32()
                            ),
                        };
                    };
                    let slice_ms = rem.as_millis().clamp(1, 75) as u32;
                    let wait = unsafe { WaitForSingleObject(h_mutex, slice_ms) };
                    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                        owns_mutex = true;
                        break;
                    }

                    // Re-probe the pipe in case another waiting instance became the new primary.
                    let probe_connect = rem.min(Duration::from_millis(200));
                    match forward_via_pipe(
                        &pipe_name,
                        &payload,
                        h_mutex,
                        probe_connect,
                        // Never shorter than the primary's own dispatch wait: giving up while the
                        // primary may still claim the launch would open the URL twice.
                        response_timeout,
                    ) {
                        ForwardStatus::AcquiredMutex => {
                            owns_mutex = true;
                            break;
                        }
                        ForwardStatus::Accepted => return AcquireOutcome::Forwarded,
                        ForwardStatus::Rejected => {
                            eprintln!(
                                "SimpleBrowser: avvisade ogiltig eller för lång adress som skickades till körande instans."
                            );
                            return AcquireOutcome::Forwarded;
                        }
                        ForwardStatus::Closing => continue,
                        ForwardStatus::TimedOut(reason) => {
                            if Instant::now() >= closing_deadline {
                                return AcquireOutcome::TimedOut {
                                    message: format!(
                                        "En annan instans av SimpleBrowser svarar inte inom {:.1} s ({reason}). Startar i skrivskyddat läge utan att spara historik, bokmärken eller session.",
                                        closing_retry_timeout.as_secs_f32()
                                    ),
                                };
                            }
                        }
                    }
                }
            }
            ForwardStatus::TimedOut(reason) => {
                // The primary may have died or been killed while we waited.
                if !try_own_mutex(h_mutex, 100) {
                    return AcquireOutcome::TimedOut {
                        message: format!(
                            "En annan instans av SimpleBrowser med samma datakatalog svarar inte ({reason}). Startar i skrivskyddat läge utan att spara historik, bokmärken eller session."
                        ),
                    };
                }
                owns_mutex = true;
            }
        }
    }

    debug_assert!(owns_mutex);
    let owned_mutex = mutex_guard.take();
    let guard = match start_primary_server(owned_mutex, pipe_name, sd, Arc::new(on_launch)) {
        Ok(g) => g,
        Err(err) => {
            // Pipe name taken by another process or pipe creation failed: keep the mutex and
            // continue normally as primary without IPC rather than crashing.
            eprintln!("[single_instance] IPC-pipe kunde inte startas: {err}");
            InstanceGuard {
                mutex_handle: owned_mutex.0 as isize,
                stop_event: 0,
                server_thread: None,
            }
        }
    };
    AcquireOutcome::Primary(guard)
}

enum ForwardStatus {
    Accepted,
    Rejected,
    Closing,
    AcquiredMutex,
    TimedOut(String),
}

/// RAII wrapper holding a `PSECURITY_DESCRIPTOR` allocated by Windows (`LocalFree` on drop).
struct SameUserSecurityDescriptor {
    sd: PSECURITY_DESCRIPTOR,
}

// SAFETY: The underlying self-relative Win32 security descriptor is immutable after creation and
// freed once in `Drop`.
unsafe impl Send for SameUserSecurityDescriptor {}
unsafe impl Sync for SameUserSecurityDescriptor {}

impl SameUserSecurityDescriptor {
    fn for_current_user() -> Result<Self, String> {
        let sid_str = current_user_sid_string()?;
        // Protected DACL granting Generic All ONLY to the current user's SID.
        let sddl = format!("D:P(A;;GA;;;{sid_str})");
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(&sddl),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(|e| format!("ConvertStringSecurityDescriptorToSecurityDescriptorW: {e}"))?;
        if sd.0.is_null() {
            return Err("Null security descriptor".into());
        }
        Ok(Self { sd })
    }

    fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SameUserSecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.sd.0)));
            }
            self.sd = PSECURITY_DESCRIPTOR::default();
        }
    }
}

fn current_user_sid_string() -> Result<String, String> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| format!("OpenProcessToken: {e}"))?;

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = TokenGuard(token);

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 {
        return Err("GetTokenInformation returned 0 length".into());
    }
    let mut buf = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        )
    }
    .map_err(|e| format!("GetTokenInformation(TokenUser): {e}"))?;

    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let mut sid_pwstr = PWSTR::null();
    unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr) }
        .map_err(|e| format!("ConvertSidToStringSidW: {e}"))?;
    let sid_string = unsafe { sid_pwstr.to_string() }
        .map_err(|e| format!("Invalid UTF-16 SID string: {e}"))?;
    if !sid_pwstr.0.is_null() {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sid_pwstr.0.cast::<c_void>())));
        }
    }
    Ok(sid_string)
}

fn create_ipc_pipe_instance(
    pipe_name: &str,
    sd: &SameUserSecurityDescriptor,
) -> Result<HANDLE, String> {
    let sa = sd.as_security_attributes();
    let wide = HSTRING::from(pipe_name);
    for attempt in 0..PIPE_FIRST_INSTANCE_RETRIES {
        let handle = unsafe {
            CreateNamedPipeW(
                &wide,
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                0,
                Some(&sa),
            )
        };
        if !handle.is_invalid() {
            return Ok(handle);
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_ACCESS_DENIED && attempt + 1 < PIPE_FIRST_INSTANCE_RETRIES {
            // Brief retry in case a departing client handle from an exiting primary is mid-close.
            thread::sleep(PIPE_FIRST_INSTANCE_RETRY_DELAY);
            continue;
        }
        return Err(format!("CreateNamedPipeW failed: {err:?}"));
    }
    Err("CreateNamedPipeW exhausted retries".into())
}

fn start_primary_server(
    mutex_handle: HANDLE,
    pipe_name: String,
    sd: SameUserSecurityDescriptor,
    on_launch: Arc<dyn Fn(IpcRequest) -> DispatchResult + Send + Sync>,
) -> Result<InstanceGuard, String> {
    // Create the first pipe instance synchronously before spawning the background thread so
    // any secondary instance launched right away sees the pipe immediately.
    let initial_pipe = create_ipc_pipe_instance(&pipe_name, &sd)?;
    let stop_event = unsafe { CreateEventW(None, true, false, None) }
        .map_err(|e| {
            unsafe {
                let _ = CloseHandle(initial_pipe);
            }
            format!("CreateEventW failed: {e}")
        })?;

    let pipe_raw = initial_pipe.0 as isize;
    let stop_raw = stop_event.0 as isize;

    let server_thread = thread::Builder::new()
        .name("sb-ipc-pipe".to_string())
        .stack_size(64 * 1024)
        .spawn(move || {
            let _sd = sd;
            run_pipe_server_loop(
                HANDLE(pipe_raw as *mut c_void),
                HANDLE(stop_raw as *mut c_void),
                on_launch,
            );
        })
        .map_err(|e| {
            unsafe {
                let _ = CloseHandle(initial_pipe);
                let _ = CloseHandle(stop_event);
            }
            format!("Failed to spawn IPC pipe thread: {e}")
        })?;

    Ok(InstanceGuard {
        mutex_handle: mutex_handle.0 as isize,
        stop_event: stop_raw,
        server_thread: Some(server_thread),
    })
}

fn is_event_set(event: HANDLE) -> bool {
    unsafe { WaitForSingleObject(event, 0) == WAIT_OBJECT_0 }
}

enum OverlappedWaitErr {
    Stopped,
    TimedOut,
    Io,
}

unsafe fn wait_overlapped(
    pipe: HANDLE,
    overlapped: &OVERLAPPED,
    io_event: HANDLE,
    stop_event: Option<HANDLE>,
    timeout_ms: u32,
) -> Result<usize, OverlappedWaitErr> {
    if let Some(stop) = stop_event {
        let wait = unsafe { WaitForMultipleObjects(&[stop, io_event], false, timeout_ms) };
        if wait == WAIT_OBJECT_0 {
            unsafe {
                let _ = CancelIoEx(pipe, Some(overlapped));
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(pipe, overlapped, &mut transferred, true);
            }
            return Err(OverlappedWaitErr::Stopped);
        }
        if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            let mut transferred = 0u32;
            return match unsafe { GetOverlappedResult(pipe, overlapped, &mut transferred, false) } {
                Ok(()) => Ok(transferred as usize),
                Err(_) => Err(OverlappedWaitErr::Io),
            };
        }
        unsafe {
            let _ = CancelIoEx(pipe, Some(overlapped));
            let mut transferred = 0u32;
            let _ = GetOverlappedResult(pipe, overlapped, &mut transferred, true);
        }
        Err(OverlappedWaitErr::TimedOut)
    } else {
        let wait = unsafe { WaitForSingleObject(io_event, timeout_ms) };
        if wait == WAIT_OBJECT_0 {
            let mut transferred = 0u32;
            return match unsafe { GetOverlappedResult(pipe, overlapped, &mut transferred, false) } {
                Ok(()) => Ok(transferred as usize),
                Err(_) => Err(OverlappedWaitErr::Io),
            };
        }
        unsafe {
            let _ = CancelIoEx(pipe, Some(overlapped));
            let mut transferred = 0u32;
            let _ = GetOverlappedResult(pipe, overlapped, &mut transferred, true);
        }
        Err(OverlappedWaitErr::TimedOut)
    }
}

fn run_pipe_server_loop(
    pipe: HANDLE,
    stop_event: HANDLE,
    on_launch: Arc<dyn Fn(IpcRequest) -> DispatchResult + Send + Sync>,
) {
    let Ok(io_event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        unsafe {
            let _ = CloseHandle(pipe);
        }
        return;
    };

    loop {
        if is_event_set(stop_event) {
            break;
        }

        let _ = unsafe { ResetEvent(io_event) };
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let connect_res = unsafe { ConnectNamedPipe(pipe, Some(&mut overlapped)) };
        let connected = match connect_res {
            Ok(()) => true,
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_CONNECTED {
                    true
                } else if err == ERROR_IO_PENDING {
                    match unsafe {
                        wait_overlapped(pipe, &overlapped, io_event, Some(stop_event), INFINITE)
                    } {
                        Ok(_) => true,
                        Err(OverlappedWaitErr::Stopped) => break,
                        Err(_) => false,
                    }
                } else {
                    false
                }
            }
        };

        if connected {
            handle_pipe_client(pipe, io_event, stop_event, &on_launch);
        }
        // Also after a failed connect: a client that came and went before `ConnectNamedPipe`
        // leaves the pipe in a state where every later connect fails (`ERROR_NO_DATA`).
        unsafe {
            let _ = DisconnectNamedPipe(pipe);
        }

        if is_event_set(stop_event) {
            break;
        }
        if !connected {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    unsafe {
        let _ = CloseHandle(io_event);
        let _ = CloseHandle(pipe);
    }
}

fn send_reply_and_drain(pipe: HANDLE, io_event: HANDLE, stop_event: HANDLE, reply: &[u8]) {
    if write_pipe_all(
        pipe,
        io_event,
        Some(stop_event),
        reply,
        PIPE_IO_SERVER_TIMEOUT_MS,
    ) {
        wait_client_close_bounded(pipe, io_event, stop_event, PIPE_CLIENT_DRAIN_TIMEOUT_MS);
    }
}

/// Waits boundedly for the client to close the pipe after reading the reply (replacing blocking
/// `FlushFileBuffers`), while waking immediately if `stop_event` is signaled.
fn wait_client_close_bounded(pipe: HANDLE, io_event: HANDLE, stop_event: HANDLE, timeout_ms: u32) {
    if is_event_set(stop_event) {
        return;
    }
    let mut byte = [0u8; 1];
    let _ = unsafe { ResetEvent(io_event) };
    let mut overlapped = OVERLAPPED {
        hEvent: io_event,
        ..Default::default()
    };
    let mut read_now = 0u32;
    let res = unsafe {
        ReadFile(
            pipe,
            Some(&mut byte),
            Some(&mut read_now),
            Some(&mut overlapped),
        )
    };
    if res.is_err() && unsafe { GetLastError() } == ERROR_IO_PENDING {
        let _ = unsafe {
            wait_overlapped(pipe, &overlapped, io_event, Some(stop_event), timeout_ms)
        };
    }
}

fn is_pipe_client_connected(pipe: HANDLE) -> bool {
    let mut avail = 0u32;
    unsafe { PeekNamedPipe(pipe, None, 0, None, Some(&mut avail), None) }.is_ok()
}

fn handle_pipe_client(
    pipe: HANDLE,
    io_event: HANDLE,
    stop_event: HANDLE,
    on_launch: &Arc<dyn Fn(IpcRequest) -> DispatchResult + Send + Sync>,
) {
    // 1. Check whether the primary is already closing before reading the payload.
    if on_launch(IpcRequest::Probe) == DispatchResult::Closing {
        send_reply_and_drain(pipe, io_event, stop_event, b"CLOSING\n");
        return;
    }

    // 2. Send greeting so the client knows the primary is alive and answering on the pipe
    //    before sending its payload (prevents stale buffered payloads after process suspension).
    if !write_pipe_all(
        pipe,
        io_event,
        Some(stop_event),
        b"READY\n",
        PIPE_IO_SERVER_TIMEOUT_MS,
    ) {
        return;
    }

    // 3. Read client payload with strict size & time bounds (interruptible by `stop_event`).
    let Some(bytes) = read_pipe_bounded(
        pipe,
        io_event,
        Some(stop_event),
        MAX_IPC_PAYLOAD_BYTES + 1,
        PIPE_IO_SERVER_TIMEOUT_MS,
    ) else {
        return;
    };

    // 4. Verify the client has not already timed out and closed the pipe while we were suspended.
    if !is_pipe_client_connected(pipe) {
        return;
    }

    // 5. Validate payload and dispatch to the primary UI.
    match parse_and_validate_payload(&bytes) {
        Ok(launch) => match on_launch(IpcRequest::Launch(launch)) {
            DispatchResult::Accepted => {
                send_reply_and_drain(pipe, io_event, stop_event, b"OK\n");
            }
            DispatchResult::Closing => {
                send_reply_and_drain(pipe, io_event, stop_event, b"CLOSING\n");
            }
            DispatchResult::TimedOut => {
                send_reply_and_drain(pipe, io_event, stop_event, b"TIMEOUT\n");
            }
        },
        Err(reason) => {
            eprintln!("[single_instance] avvisade IPC-förfrågan: {reason}");
            let _ = on_launch(IpcRequest::RaiseOnly);
            send_reply_and_drain(pipe, io_event, stop_event, b"REJECTED\n");
        }
    }
}

fn read_pipe_bounded(
    pipe: HANDLE,
    io_event: HANDLE,
    stop_event: Option<HANDLE>,
    max_bytes: usize,
    timeout_ms: u32,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        if stop_event.is_some_and(is_event_set) {
            return None;
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .map(|d| d.as_millis().min(u128::from(u32::MAX)) as u32)
            .unwrap_or(0);
        if remaining == 0 {
            return None;
        }

        let _ = unsafe { ResetEvent(io_event) };
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let mut read_now = 0u32;
        let res = unsafe {
            ReadFile(
                pipe,
                Some(&mut chunk),
                Some(&mut read_now),
                Some(&mut overlapped),
            )
        };
        let n = match res {
            Ok(()) => read_now as usize,
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    match unsafe {
                        wait_overlapped(pipe, &overlapped, io_event, stop_event, remaining)
                    } {
                        Ok(n) => n,
                        Err(OverlappedWaitErr::Stopped) => return None,
                        Err(_) => {
                            return if !out.is_empty() { Some(out) } else { None };
                        }
                    }
                } else {
                    break;
                }
            }
        };

        if n == 0 {
            break;
        }
        let room = max_bytes.saturating_sub(out.len());
        let take = n.min(room);
        out.extend_from_slice(&chunk[..take]);
        if out.contains(&b'\n') || out.len() >= max_bytes {
            break;
        }
    }

    if out.is_empty() { None } else { Some(out) }
}

fn write_pipe_all(
    pipe: HANDLE,
    io_event: HANDLE,
    stop_event: Option<HANDLE>,
    mut data: &[u8],
    timeout_ms: u32,
) -> bool {
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    while !data.is_empty() {
        if stop_event.is_some_and(is_event_set) {
            return false;
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .map(|d| d.as_millis().min(u128::from(u32::MAX)) as u32)
            .unwrap_or(0);
        if remaining == 0 {
            return false;
        }
        let _ = unsafe { ResetEvent(io_event) };
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let mut written = 0u32;
        let res = unsafe {
            WriteFile(
                pipe,
                Some(data),
                Some(&mut written),
                Some(&mut overlapped),
            )
        };
        let n = match res {
            Ok(()) => written as usize,
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    match unsafe {
                        wait_overlapped(pipe, &overlapped, io_event, stop_event, remaining)
                    } {
                        Ok(n) => n,
                        Err(_) => return false,
                    }
                } else {
                    return false;
                }
            }
        };
        if n == 0 {
            return false;
        }
        data = &data[n..];
    }
    true
}

fn allow_pipe_server_foreground(pipe: HANDLE) {
    if no_activate_env_enabled() {
        return;
    }
    let mut server_pid = 0u32;
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) }.is_ok() && server_pid != 0 {
        let _ = unsafe { AllowSetForegroundWindow(server_pid) };
    }
}

/// Waits up to `wait_ms` for the instance mutex; `true` means this thread now owns it.
fn try_own_mutex(h_mutex: HANDLE, wait_ms: u32) -> bool {
    let wait = unsafe { WaitForSingleObject(h_mutex, wait_ms) };
    wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED
}

fn forward_via_pipe(
    pipe_name: &str,
    payload: &[u8],
    h_mutex: HANDLE,
    connect_timeout: Duration,
    response_timeout: Duration,
) -> ForwardStatus {
    let started = Instant::now();
    let mut connect_deadline = started + connect_timeout;
    let wide_name = HSTRING::from(pipe_name);

    let pipe = loop {
        let Some(remaining) = connect_deadline.checked_duration_since(Instant::now()) else {
            return ForwardStatus::TimedOut("pipe-anslutning tog för lång tid".into());
        };
        let open_res = unsafe {
            CreateFileW(
                &wide_name,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match open_res {
            Ok(h) if !h.is_invalid() => break h,
            Ok(_) => {
                return ForwardStatus::TimedOut("ogiltigt pipe-handtag".into());
            }
            Err(_) => {
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_BUSY {
                    // Another launch is being served, which may take a full dispatch wait.
                    connect_deadline = started + connect_timeout + response_timeout;
                    if try_own_mutex(h_mutex, 0) {
                        return ForwardStatus::AcquiredMutex;
                    }
                    let wait_ms = remaining.as_millis().clamp(1, 150) as u32;
                    let _ = unsafe { WaitNamedPipeW(&wide_name, wait_ms) };
                } else if err == ERROR_FILE_NOT_FOUND {
                    // Pipe not yet created (primary starting) or just closed (primary exiting):
                    // wait on the instance mutex so we take ownership immediately if primary exits.
                    let wait_ms = remaining.as_millis().clamp(1, 30) as u32;
                    if try_own_mutex(h_mutex, wait_ms) {
                        return ForwardStatus::AcquiredMutex;
                    }
                } else {
                    return ForwardStatus::TimedOut(format!("pipe-fel {err:?}"));
                }
            }
        }
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _pipe_guard = HandleGuard(pipe);

    let Ok(io_event) = (unsafe { CreateEventW(None, true, false, None) }) else {
        return ForwardStatus::TimedOut("kunde inte skapa I/O-händelse".into());
    };
    let _ev_guard = HandleGuard(io_event);

    // Wait for the server greeting (`READY\n` or `CLOSING\n`) for at most `connect_timeout`.
    // A suspended primary will never send `READY\n`, so we time out without sending the payload.
    let greeting_ms = connect_timeout.as_millis().clamp(1, 60_000) as u32;
    let Some(greeting) = read_pipe_bounded(pipe, io_event, None, 64, greeting_ms) else {
        return ForwardStatus::TimedOut("körande instans svarar inte på IPC-pipe".into());
    };
    let greeting_str = String::from_utf8_lossy(&greeting);
    match greeting_str.trim() {
        "READY" => {}
        "CLOSING" => return ForwardStatus::Closing,
        other => {
            return ForwardStatus::TimedOut(format!("oväntad hälsning '{other}'"));
        }
    }

    // Primary is alive and answering on the pipe: allow it to raise its window before we send
    // the payload (skipped when `SIMPLEBROWSER_NO_ACTIVATE=1`).
    allow_pipe_server_foreground(pipe);

    // Give the live primary up to `response_timeout` (~5 s) to dispatch and acknowledge on the UI.
    let response_deadline = Instant::now() + response_timeout;
    let rem_ms = || {
        response_deadline
            .checked_duration_since(Instant::now())
            .map(|d| d.as_millis().min(u128::from(u32::MAX)) as u32)
            .unwrap_or(0)
    };

    let write_ms = rem_ms();
    if write_ms == 0 || !write_pipe_all(pipe, io_event, None, payload, write_ms) {
        return ForwardStatus::TimedOut("skrivning till körande instans tog för lång tid".into());
    }

    let read_ms = rem_ms();
    if read_ms == 0 {
        return ForwardStatus::TimedOut("svar från körande instans uteblev".into());
    }
    let Some(reply) = read_pipe_bounded(pipe, io_event, None, 64, read_ms) else {
        return ForwardStatus::TimedOut("svar från körande instans uteblev".into());
    };

    let reply_str = String::from_utf8_lossy(&reply);
    match reply_str.trim() {
        "OK" => ForwardStatus::Accepted,
        "REJECTED" => ForwardStatus::Rejected,
        "CLOSING" => ForwardStatus::Closing,
        "TIMEOUT" => ForwardStatus::TimedOut("huvudfönstrets UI svarade inte i tid".into()),
        other => ForwardStatus::TimedOut(format!("oväntat svar '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    fn temp_test_dir(tag: &str) -> std::path::PathBuf {
        let unique = format!(
            "sb_single_inst_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = env::temp_dir().join(unique);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn accept_all(req: IpcRequest) -> DispatchResult {
        match req {
            IpcRequest::Probe | IpcRequest::Launch(_) | IpcRequest::RaiseOnly => {
                DispatchResult::Accepted
            }
        }
    }

    #[test]
    fn canonical_path_hash_normalizes_case_and_separators() {
        let k1 = normalize_path_key(r"\\?\C:\Users\Test\SimpleBrowser\");
        let k2 = normalize_path_key("c:/users/test/simplebrowser");
        assert_eq!(k1, k2);
        assert_eq!(hash_key_hex(&k1), hash_key_hex(&k2));
        assert_eq!(hash_key_hex(&k1).len(), 32);
        assert_ne!(
            hash_key_hex(&k1),
            hash_key_hex(&normalize_path_key("c:/users/test/other"))
        );
    }

    #[test]
    fn validates_forwarded_items_and_32kb_limits() {
        // Accepted: http, https, plain-text domain, plain-text search.
        assert_eq!(
            validate_forwarded_item("https://example.com/path?a=1"),
            Some("https://example.com/path?a=1".into())
        );
        assert_eq!(
            validate_forwarded_item("http://localhost:8080/test"),
            Some("http://localhost:8080/test".into())
        );
        assert_eq!(
            validate_forwarded_item("example.com"),
            Some("https://example.com".into())
        );
        assert_eq!(
            validate_forwarded_item("rust programming"),
            Some("https://www.google.com/search?q=rust%20programming".into())
        );

        // Long URLs up to 32 KB (e.g. OAuth/SAML redirects) must be accepted.
        let prefix = "https://example.com/cb?token=";
        let ok_long = format!("{prefix}{}", "a".repeat(MAX_FORWARDED_ITEM_BYTES - prefix.len()));
        assert_eq!(ok_long.len(), MAX_FORWARDED_ITEM_BYTES);
        assert_eq!(validate_forwarded_item(&ok_long), Some(ok_long));

        // 1 byte over 32 KB is rejected.
        let too_long = format!(
            "{prefix}{}",
            "a".repeat(MAX_FORWARDED_ITEM_BYTES - prefix.len() + 1)
        );
        assert_eq!(too_long.len(), MAX_FORWARDED_ITEM_BYTES + 1);
        assert_eq!(validate_forwarded_item(&too_long), None);

        // Rejected: disallowed schemes, local/UNC paths, control chars.
        assert_eq!(validate_forwarded_item(""), None);
        assert_eq!(validate_forwarded_item("   "), None);
        assert_eq!(validate_forwarded_item("simple://video"), None);
        assert_eq!(validate_forwarded_item("simple://historik"), None);
        assert_eq!(validate_forwarded_item("javascript:alert(1)"), None);
        assert_eq!(validate_forwarded_item("vbscript:msgbox(1)"), None);
        assert_eq!(validate_forwarded_item("file:///C:/Windows/win.ini"), None);
        assert_eq!(validate_forwarded_item(r"C:\Windows\win.ini"), None);
        assert_eq!(validate_forwarded_item(r"\\server\share\file.txt"), None);
        assert_eq!(validate_forwarded_item("data:text/html,<h1>x</h1>"), None);
        assert_eq!(validate_forwarded_item("about:blank"), None);
        assert_eq!(validate_forwarded_item("ftp://example.com/a"), None);
        assert_eq!(validate_forwarded_item("mailto:test@example.com"), None);
        assert_eq!(validate_forwarded_item("https://example.com/\r\nfoo"), None);
    }

    #[test]
    fn parses_and_caps_ipc_payload_to_256kb() {
        let ok_new = parse_and_validate_payload(br#"{"kind":"new_window","items":[]}"#).unwrap();
        assert!(ok_new.urls.is_empty());

        let ok_open = parse_and_validate_payload(
            br#"{"kind":"open","items":["https://example.com","file:///c:/bad","rust lang"]}"#,
        )
        .unwrap();
        assert_eq!(
            ok_open.urls,
            vec![
                "https://example.com".to_string(),
                "https://www.google.com/search?q=rust%20lang".to_string(),
            ]
        );

        // Multiple long URLs fitting within the 256 KB total cap succeed.
        let long_url = format!("https://example.com/{}", "x".repeat(30 * 1024));
        let items: Vec<String> = (0..7).map(|_| long_url.clone()).collect();
        let encoded = encode_launch_payload(&items);
        assert!(encoded.len() <= MAX_IPC_PAYLOAD_BYTES);
        let parsed = parse_and_validate_payload(&encoded).unwrap();
        assert_eq!(parsed.urls.len(), 7);

        // Total payload > 256 KB is rejected.
        let too_many_long: Vec<String> = (0..10).map(|_| long_url.clone()).collect();
        let encoded_over = encode_launch_payload(&too_many_long);
        assert!(parse_and_validate_payload(&encoded_over).is_err());

        assert!(parse_and_validate_payload(
            br#"{"kind":"open","items":["javascript:alert(1)","simple://video"]}"#
        )
        .is_err());

        let oversized = vec![b' '; MAX_IPC_PAYLOAD_BYTES + 1];
        assert!(parse_and_validate_payload(&oversized).is_err());
    }

    #[test]
    fn ipc_gate_state_machine_starting_running_closing() {
        // 1. Starting -> Running drains queued items atomically and delivers them.
        let gate = Arc::new(IpcGate::new());
        assert_eq!(gate.phase(), IpcPhase::Starting);

        let gate_bg = Arc::clone(&gate);
        let t = thread::spawn(move || {
            gate_bg.dispatch(
                IpcRequest::Launch(ForwardedLaunch {
                    urls: vec!["https://example.com/early".into()],
                }),
                Duration::from_secs(2),
                |_| unreachable!("not posted directly during Starting"),
            )
        });

        // Wait until ticket is queued in `Starting`.
        let deadline = Instant::now() + Duration::from_secs(1);
        while gate.inner.lock().unwrap().pending.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        let delivered = Arc::new(Mutex::new(Vec::new()));
        let delivered_ui = Arc::clone(&delivered);
        gate.mark_running(move |ticket| {
            if let Some(req) = ticket.try_claim_by_ui() {
                delivered_ui.lock().unwrap().push(req);
                ticket.finish_ui();
            }
            true
        });
        assert_eq!(gate.phase(), IpcPhase::Running);
        assert_eq!(t.join().unwrap(), DispatchResult::Accepted);
        assert_eq!(delivered.lock().unwrap().len(), 1);

        // 2. Running -> Closing cancels an in-flight ticket that was accepted by UI callback
        //    but not yet finished when `ui.run()` stopped.
        let gate_in_flight = Arc::clone(&gate);
        let (posted_tx, posted_rx) = mpsc::channel();
        let t2 = thread::spawn(move || {
            gate_in_flight.dispatch(
                IpcRequest::Launch(ForwardedLaunch {
                    urls: vec!["https://example.com/inflight".into()],
                }),
                Duration::from_secs(2),
                move |ticket| {
                    // Simulate UI callback claiming it, then ui.run() stopping before finish_ui().
                    let _ = ticket.try_claim_by_ui();
                    let _ = posted_tx.send(());
                    true
                },
            )
        });
        posted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        gate.mark_closing();
        assert_eq!(gate.phase(), IpcPhase::Closing);
        assert_eq!(t2.join().unwrap(), DispatchResult::Closing);

        // 3. Closing rejects new probes and launches immediately.
        assert_eq!(
            gate.dispatch(IpcRequest::Probe, Duration::from_secs(1), |_| true),
            DispatchResult::Closing
        );
        assert_eq!(
            gate.dispatch(
                IpcRequest::Launch(ForwardedLaunch {
                    urls: vec!["https://example.com/after-close".into()],
                }),
                Duration::from_secs(1),
                |_| true,
            ),
            DispatchResult::Closing
        );
    }

    #[test]
    fn ipc_gate_starting_to_closing_wakes_waiter_with_closing() {
        let gate = Arc::new(IpcGate::new());
        let gate_bg = Arc::clone(&gate);
        let t = thread::spawn(move || {
            gate_bg.dispatch(
                IpcRequest::Launch(ForwardedLaunch {
                    urls: vec!["https://example.com/abort-start".into()],
                }),
                Duration::from_secs(5),
                |_| true,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while gate.inner.lock().unwrap().pending.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        gate.mark_closing();
        assert_eq!(t.join().unwrap(), DispatchResult::Closing);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn launch_ticket_atomic_claim_guarantees_single_handler() {
        // Timeout before UI runs -> UI sees None.
        let ticket = LaunchTicket::new(IpcRequest::Launch(ForwardedLaunch {
            urls: vec!["https://example.com/once".into()],
        }));
        assert_eq!(
            ticket.wait_until(Instant::now() + Duration::from_millis(20)),
            DispatchResult::TimedOut
        );
        assert!(ticket.try_claim_by_ui().is_none());

        // Concurrent race between UI claim and IPC timeout: ALWAYS exactly one winner.
        for _ in 0..200 {
            let ticket = LaunchTicket::new(IpcRequest::Launch(ForwardedLaunch {
                urls: vec!["https://example.com/race".into()],
            }));
            let t_ui = Arc::clone(&ticket);
            let ui_wins = Arc::new(AtomicUsize::new(0));
            let ui_wins_bg = Arc::clone(&ui_wins);
            let h = thread::spawn(move || {
                if t_ui.try_claim_by_ui().is_some() {
                    ui_wins_bg.fetch_add(1, Ordering::Relaxed);
                    t_ui.finish_ui();
                }
            });
            let ipc_cancelled = usize::from(ticket.cancel_timeout());
            h.join().unwrap();
            assert_eq!(ui_wins.load(Ordering::Relaxed) + ipc_cancelled, 1);
        }
    }

    #[test]
    fn forwards_url_to_primary_and_allows_distinct_data_folders_side_by_side() {
        let dir_a = temp_test_dir("a");
        let dir_b = temp_test_dir("b");

        let (tx, rx) = mpsc::channel();
        let primary_a = match acquire_or_forward(&dir_a, &[], move |req| match req {
            IpcRequest::Probe => DispatchResult::Accepted,
            IpcRequest::Launch(launch) => {
                let _ = tx.send(launch);
                DispatchResult::Accepted
            }
            IpcRequest::RaiseOnly => DispatchResult::Accepted,
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary for dir_a"),
        };

        let primary_b = match acquire_or_forward(&dir_b, &[], accept_all) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary for dir_b alongside dir_a"),
        };

        let dir_a_clone = dir_a.clone();
        let outcome = thread::spawn(move || {
            let second_url = vec!["https://example.com/forwarded".to_string()];
            acquire_or_forward(&dir_a_clone, &second_url, accept_all)
        })
        .join()
        .unwrap();
        assert!(matches!(outcome, AcquireOutcome::Forwarded));

        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            received.urls,
            vec!["https://example.com/forwarded".to_string()]
        );

        let dir_a_clone2 = dir_a.clone();
        let outcome_new =
            thread::spawn(move || acquire_or_forward(&dir_a_clone2, &[], accept_all))
                .join()
                .unwrap();
        assert!(matches!(outcome_new, AcquireOutcome::Forwarded));
        let received_new = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(received_new.urls.is_empty());

        drop(primary_b);
        drop(primary_a);
        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn rejected_payload_still_raises_primary_window() {
        let dir = temp_test_dir("reject_raise");
        let (tx, rx) = mpsc::channel();
        let primary = match acquire_or_forward(&dir, &[], move |req| match req {
            IpcRequest::Probe => DispatchResult::Accepted,
            IpcRequest::RaiseOnly => {
                let _ = tx.send("raised");
                DispatchResult::Accepted
            }
            IpcRequest::Launch(_) => {
                let _ = tx.send("launched");
                DispatchResult::Accepted
            }
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary"),
        };

        let dir_clone = dir.clone();
        let outcome = thread::spawn(move || {
            acquire_or_forward(
                &dir_clone,
                &["javascript:alert(1)".to_string()],
                accept_all,
            )
        })
        .join()
        .unwrap();
        assert!(matches!(outcome, AcquireOutcome::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "raised");

        drop(primary);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_primary_hands_off_to_secondary_as_primary() {
        let dir = temp_test_dir("closing_handoff");
        let gate = Arc::new(IpcGate::new());
        gate.mark_closing();

        let gate_srv = Arc::clone(&gate);
        let mut primary = match acquire_or_forward(&dir, &[], move |req| {
            gate_srv.dispatch(req, Duration::from_secs(1), |_| true)
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary"),
        };

        let dir_clone = dir.clone();
        let secondary_handle = thread::spawn(move || {
            acquire_or_forward_with_timeouts(
                &dir_clone,
                &["https://example.com/after-close".to_string()],
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                accept_all,
            )
        });

        // Simulate shutdown() taking 350 ms before stopping guard & releasing mutex.
        thread::sleep(Duration::from_millis(350));
        primary.stop();

        let outcome = secondary_handle.join().unwrap();
        match outcome {
            AcquireOutcome::Primary(mut new_guard) => {
                new_guard.stop();
            }
            AcquireOutcome::Forwarded => panic!("Expected secondary to become new Primary, got Forwarded"),
            AcquireOutcome::TimedOut { message } => {
                panic!("Expected secondary to become new Primary, got TimedOut: {message}")
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_waits_while_another_launch_occupies_the_pipe() {
        let dir = temp_test_dir("busy_pipe");
        let (tx, rx) = mpsc::channel();
        let mut primary = match acquire_or_forward(&dir, &[], move |req| {
            if let IpcRequest::Launch(l) = req {
                // Slow UI: longer than the connect timeout below.
                thread::sleep(Duration::from_millis(900));
                let _ = tx.send(l);
            }
            DispatchResult::Accepted
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary"),
        };

        let clients: Vec<_> = (0..3)
            .map(|i| {
                let dir = dir.clone();
                thread::spawn(move || {
                    acquire_or_forward_with_timeouts(
                        &dir,
                        &[format!("https://example.com/{i}")],
                        Duration::from_millis(300),
                        Duration::from_secs(5),
                        Duration::from_secs(5),
                        accept_all,
                    )
                })
            })
            .collect();
        for client in clients {
            assert!(matches!(client.join().unwrap(), AcquireOutcome::Forwarded));
        }
        assert_eq!(rx.try_iter().count(), 3);
        primary.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unresponsive_primary_that_goes_away_is_replaced_not_read_only() {
        let dir = temp_test_dir("dies_while_waiting");
        let mut primary = match acquire_or_forward(&dir, &[], |req| {
            if req == IpcRequest::Probe {
                return DispatchResult::Accepted;
            }
            thread::sleep(Duration::from_millis(600));
            DispatchResult::TimedOut
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary"),
        };
        let dir_clone = dir.clone();
        let client = thread::spawn(move || {
            match acquire_or_forward_with_timeouts(
                &dir_clone,
                &["https://example.com/x".to_string()],
                Duration::from_millis(300),
                Duration::from_secs(5),
                Duration::from_secs(5),
                accept_all,
            ) {
                AcquireOutcome::Primary(mut g) => {
                    g.stop();
                    true
                }
                _ => false,
            }
        });
        thread::sleep(Duration::from_millis(200));
        primary.stop();
        assert!(client.join().unwrap(), "client must take over as primary");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_that_never_reads_reply_does_not_block_server_or_stop() {
        let dir = temp_test_dir("stuck_client");
        let pipe_name = pipe_name_for_dir(&dir);

        let (tx, rx) = mpsc::channel();
        let mut primary = match acquire_or_forward(&dir, &[], move |req| match req {
            IpcRequest::Probe => DispatchResult::Accepted,
            IpcRequest::Launch(l) => {
                let _ = tx.send(l);
                DispatchResult::Accepted
            }
            IpcRequest::RaiseOnly => DispatchResult::Accepted,
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary"),
        };

        // Raw client connects, reads READY, sends a valid launch, then NEVER reads OK and keeps
        // the handle open (simulating a suspended client).
        let wide_name = HSTRING::from(&pipe_name);
        let raw_client = unsafe {
            CreateFileW(
                &wide_name,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }
        .expect("connect raw client");
        let ev = unsafe { CreateEventW(None, true, false, None) }.unwrap();
        let greeting = read_pipe_bounded(raw_client, ev, None, 64, 1000).unwrap();
        assert_eq!(String::from_utf8_lossy(&greeting).trim(), "READY");
        assert!(write_pipe_all(
            raw_client,
            ev,
            None,
            b"{\"kind\":\"open\",\"items\":[\"https://example.com/stuck\"]}\n",
            1000
        ));
        let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(got.urls, vec!["https://example.com/stuck".to_string()]);

        // Do NOT read the reply and do NOT close `raw_client`.
        // Calling stop() must still return well within 1 s!
        let stop_started = Instant::now();
        primary.stop();
        let stop_elapsed = stop_started.elapsed();
        assert!(
            stop_elapsed < Duration::from_secs(1),
            "guard.stop() took too long with stuck client: {stop_elapsed:?}"
        );

        unsafe {
            let _ = CloseHandle(ev);
            let _ = CloseHandle(raw_client);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn taken_pipe_name_continues_without_ipc_instead_of_crashing() {
        let dir = temp_test_dir("taken_pipe");
        let pipe_name = pipe_name_for_dir(&dir);
        let sd = SameUserSecurityDescriptor::for_current_user().unwrap();
        let sa = sd.as_security_attributes();

        // Pre-occupy the pipe name without holding the mutex.
        let squatter = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(&pipe_name),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                0,
                Some(&sa),
            )
        };
        assert!(!squatter.is_invalid());

        let outcome = acquire_or_forward(&dir, &[], accept_all);
        match outcome {
            AcquireOutcome::Primary(mut guard) => {
                assert!(guard.server_thread.is_none(), "Expected no IPC thread when pipe is taken");
                guard.stop();
            }
            _ => panic!("Expected Primary without IPC when pipe name is already taken"),
        }

        unsafe {
            let _ = CloseHandle(squatter);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hung_primary_times_out_within_budget() {
        let dir = temp_test_dir("hung");
        let mutex_name = mutex_name_for_dir(&dir);

        // Hold the mutex directly WITHOUT running a pipe server (simulates a hung primary).
        let sd = SameUserSecurityDescriptor::for_current_user().unwrap();
        let sa = sd.as_security_attributes();
        let h_mutex = unsafe { CreateMutexW(Some(&sa), true, &HSTRING::from(&mutex_name)) }.unwrap();

        let dir_clone = dir.clone();
        let started = Instant::now();
        let outcome = thread::spawn(move || {
            acquire_or_forward_with_timeout(
                &dir_clone,
                &["https://example.com".to_string()],
                Duration::from_millis(350),
                accept_all,
            )
        })
        .join()
        .unwrap();
        let elapsed = started.elapsed();

        assert!(
            matches!(outcome, AcquireOutcome::TimedOut { .. }),
            "Expected TimedOut for hung primary"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "Timed out too slowly: {elapsed:?}"
        );

        unsafe {
            let _ = ReleaseMutex(h_mutex);
            let _ = CloseHandle(h_mutex);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hung_ui_thread_times_out_cleanly() {
        let dir = temp_test_dir("hung_ui");

        let primary = match acquire_or_forward(&dir, &[], |req| match req {
            IpcRequest::Probe => DispatchResult::Accepted,
            _ => DispatchResult::TimedOut,
        }) {
            AcquireOutcome::Primary(g) => g,
            _ => panic!("Expected primary"),
        };

        let dir_clone = dir.clone();
        let started = Instant::now();
        let outcome = thread::spawn(move || {
            acquire_or_forward_with_timeout(
                &dir_clone,
                &["https://example.com".to_string()],
                Duration::from_millis(500),
                accept_all,
            )
        })
        .join()
        .unwrap();
        let elapsed = started.elapsed();

        assert!(
            matches!(outcome, AcquireOutcome::TimedOut { .. }),
            "Expected TimedOut when primary UI thread fails to acknowledge"
        );
        assert!(elapsed < Duration::from_secs(2));

        drop(primary);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_store_never_writes_or_removes_tmp_files() {
        let dir = temp_test_dir("ro_store");
        let history_path = dir.join("history.jsonl");
        let tmp_path = dir.join("history.jsonl.tmp.999");

        // History containing a recent visit + a delete record (which normally triggers
        // compaction/rewrite on load) plus an existing `.tmp` file (normally deleted by cleanup).
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let original = format!(
            "{{\"op\":\"v\",\"url\":\"https://example.com/a\",\"title\":\"A\",\"ts\":{now_unix},\"visits\":1}}\n\
             {{\"op\":\"du\",\"url\":\"https://example.com/b\",\"ts\":{now_unix}}}\n"
        );
        fs::write(&history_path, &original).unwrap();
        fs::write(&tmp_path, b"keep-me").unwrap();

        let store = crate::store::Store::new_read_only(dir.clone());
        let loaded = store.history_entries(None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].url, "https://example.com/a");

        // Even if write methods are called on a read-only store, nothing touches disk.
        let _ = store.record_visit("https://example.com/new", "New");
        store.save_session(crate::store::Session {
            tabs: vec![crate::store::SessionTab {
                url: "https://example.com/new".into(),
                title: "New".into(),
                native: false,
            }],
            active: 0,
            ..Default::default()
        });
        store.flush();
        store.shutdown();

        assert_eq!(fs::read_to_string(&history_path).unwrap(), original);
        assert!(tmp_path.exists(), "read-only store must not remove .tmp files");
        assert!(!dir.join("session.json").exists(), "read-only store must not write session.json");
        assert!(!dir.join("bookmarks.json").exists(), "read-only store must not write bookmarks.json");

        let _ = fs::remove_dir_all(&dir);
    }
}
