use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::env;
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use libloading::Library;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BLACK_BRUSH, CreateRectRgn, DCX_CACHE, DCX_CLIPSIBLINGS, DeleteObject, FillRect, GetDCEx,
    GetStockObject, HBRUSH, ReleaseDC, ScreenToClient, SetWindowRgn, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetCapture, GetDoubleClickTime, IsWindowEnabled, ReleaseCapture, SetCapture,
    SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CS_HREDRAW, CS_OWNDC, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GA_ROOT, GW_CHILD, GW_HWNDNEXT, GW_HWNDPREV, GWL_STYLE, GetAncestor, GetClientRect,
    GetCursorPos, GetForegroundWindow, GetParent, GetWindow, GetWindowLongW, GetWindowRect,
    HCURSOR, HTCLIENT, HWND_TOP, IDC_ARROW, IDC_HAND, IsIconic, IsWindowVisible, KillTimer,
    LoadCursorW, MSG, SWP_NOMOVE, SWP_NOSIZE, WS_VISIBLE,
    MsgWaitForMultipleObjects, PM_NOREMOVE, PM_QS_SENDMESSAGE, PeekMessageW, PostMessageW,
    QS_SENDMESSAGE, RegisterClassW, SW_HIDE, SW_SHOWNA, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetCursor, SetTimer,
    SetParent, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED,
    WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PARENTNOTIFY, WM_SETCURSOR, WM_SHOWWINDOW,
    WM_SIZE, WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
};
use windows::core::w;

use crate::address::validate_mpv_stream_url;
use crate::adblock::trim_process_memory;
use crate::memory;
pub use crate::player_overlay::{OverlayAction, OverlayState};
use crate::player_overlay::{
    CaptureCommand, CursorState, OverlayController, OverlayOutput, OverlayViewport, RenderDelta,
    TimerCommand,
};
use crate::web::PhysicalBounds;

pub const DEFAULT_VIDEO_URL: &str = "https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8";

const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_COMMAND_REPLY: c_int = 5;
const MPV_EVENT_START_FILE: c_int = 6;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;
const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;
const MPV_FORMAT_STRING: c_int = 1;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_NODE_MAP: c_int = 8;
const MPV_END_FILE_REASON_EOF: c_int = 0;
const MPV_END_FILE_REASON_ERROR: c_int = 4;

const OVERLAY_ID: i64 = 1;
const OVERLAY_Z_ORDER: i64 = 10;
const OVERLAY_REPLY_USERDATA: u64 = 0x4F56_4C59; // "OVLY"
/// Tagged command replies for [`MpvPlayer::load_standby`]; low 32 bits hold the load generation.
const LOAD_REPLY_BASE: u64 = 0x5342_4C44_0000_0000; // "SBLD"
const OVERLAY_HIDE_TIMER_ID: usize = 0x5342_4F56; // "SBOV"
const WM_DPICHANGED_AFTERPARENT: u32 = 0x02E3;
/// Posted to the host window itself: deliver the queued [`OverlayAction`]s.
const WM_OVERLAY_ACTIONS: u32 = WM_APP + 0x51;

/// Properties mirrored through `mpv_observe_property`, so that reading them never waits for the
/// mpv core. The index is used as the observe id (plus one).
const OBSERVED: [&str; 15] = [
    "eof-reached",
    "idle-active",
    "core-idle",
    "video-params/w",
    "video-params/h",
    "current-vo",
    "hwdec-current",
    "video-codec",
    "frame-drop-count",
    "decoder-frame-drop-count",
    "vo-delayed-frame-count",
    "demuxer-cache-duration",
    "demuxer-cache-state/total-bytes",
    "demuxer-cache-state/fw-bytes",
    "time-pos",
];

#[repr(C)]
struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

/// Only the leading fields of `mpv_event_end_file`.
#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
}

#[repr(C)]
union MpvNodeValue {
    string: *const c_char,
    int64: i64,
    double_: c_double,
    list: *mut MpvNodeList,
    raw: *mut c_void,
}

#[repr(C)]
struct MpvNode {
    u: MpvNodeValue,
    format: c_int,
}

#[repr(C)]
struct MpvNodeList {
    num: c_int,
    values: *mut MpvNode,
    keys: *mut *const c_char,
}

type MpvCreateFn = unsafe extern "C" fn() -> *mut MpvHandle;
type MpvSetOptionStringFn =
    unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type MpvObservePropertyFn =
    unsafe extern "C" fn(*mut MpvHandle, u64, *const c_char, c_int) -> c_int;
type MpvInitializeFn = unsafe extern "C" fn(*mut MpvHandle) -> c_int;
type MpvCommandAsyncFn = unsafe extern "C" fn(*mut MpvHandle, u64, *const *const c_char) -> c_int;
type MpvCommandNodeAsyncFn = unsafe extern "C" fn(*mut MpvHandle, u64, *mut MpvNode) -> c_int;
type MpvWaitEventFn = unsafe extern "C" fn(*mut MpvHandle, c_double) -> *const MpvEvent;
type MpvTerminateDestroyFn = unsafe extern "C" fn(*mut MpvHandle);
type MpvErrorStringFn = unsafe extern "C" fn(c_int) -> *const c_char;

struct MpvApi {
    _lib: Library,
    create: MpvCreateFn,
    set_option_string: MpvSetOptionStringFn,
    observe_property: MpvObservePropertyFn,
    initialize: MpvInitializeFn,
    command_async: MpvCommandAsyncFn,
    command_node_async: MpvCommandNodeAsyncFn,
    wait_event: MpvWaitEventFn,
    terminate_destroy: MpvTerminateDestroyFn,
    error_string: Option<MpvErrorStringFn>,
}

impl MpvApi {
    fn load() -> Result<Self, String> {
        let dll_path = find_libmpv_path()?;
        // SAFETY: We are loading the trusted libmpv-2.dll binary from our known search paths.
        let lib = unsafe { Library::new(&dll_path) }
            .map_err(|e| format!("Kunde inte ladda {}: {e}", dll_path.display()))?;

        // SAFETY: Symbol signatures match the stable libmpv C API (<mpv/client.h>).
        unsafe {
            let create = *lib
                .get::<MpvCreateFn>(b"mpv_create\0")
                .map_err(|e| format!("Missing symbol mpv_create: {e}"))?;
            let set_option_string = *lib
                .get::<MpvSetOptionStringFn>(b"mpv_set_option_string\0")
                .map_err(|e| format!("Missing symbol mpv_set_option_string: {e}"))?;
            let observe_property = *lib
                .get::<MpvObservePropertyFn>(b"mpv_observe_property\0")
                .map_err(|e| format!("Missing symbol mpv_observe_property: {e}"))?;
            let initialize = *lib
                .get::<MpvInitializeFn>(b"mpv_initialize\0")
                .map_err(|e| format!("Missing symbol mpv_initialize: {e}"))?;
            let command_async = *lib
                .get::<MpvCommandAsyncFn>(b"mpv_command_async\0")
                .map_err(|e| format!("Missing symbol mpv_command_async: {e}"))?;
            let command_node_async = *lib
                .get::<MpvCommandNodeAsyncFn>(b"mpv_command_node_async\0")
                .map_err(|e| format!("Missing symbol mpv_command_node_async: {e}"))?;
            let wait_event = *lib
                .get::<MpvWaitEventFn>(b"mpv_wait_event\0")
                .map_err(|e| format!("Missing symbol mpv_wait_event: {e}"))?;
            let terminate_destroy = *lib
                .get::<MpvTerminateDestroyFn>(b"mpv_terminate_destroy\0")
                .map_err(|e| format!("Missing symbol mpv_terminate_destroy: {e}"))?;
            let error_string = lib
                .get::<MpvErrorStringFn>(b"mpv_error_string\0")
                .ok()
                .map(|s| *s);

            Ok(Self {
                _lib: lib,
                create,
                set_option_string,
                observe_property,
                initialize,
                command_async,
                command_node_async,
                wait_event,
                terminate_destroy,
                error_string,
            })
        }
    }

    fn format_error(&self, code: c_int) -> String {
        if let Some(err_fn) = self.error_string {
            let ptr = unsafe { err_fn(code) };
            if !ptr.is_null() {
                let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                return format!("{text} ({code})");
            }
        }
        format!("mpv error {code}")
    }

    fn set_option(&self, handle: *mut MpvHandle, name: &str, value: &str) -> Result<(), String> {
        let c_name = CString::new(name).map_err(|e| format!("Invalid option name {name}: {e}"))?;
        let c_val = CString::new(value).map_err(|e| format!("Invalid option value {value}: {e}"))?;
        let rc = unsafe { (self.set_option_string)(handle, c_name.as_ptr(), c_val.as_ptr()) };
        if rc < 0 {
            Err(format!(
                "mpv_set_option_string({name}={value}) failed: {}",
                self.format_error(rc)
            ))
        } else {
            Ok(())
        }
    }
}

fn find_libmpv_path() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();

    if let Ok(exe) = env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("libmpv-2.dll"));
    }

    candidates.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("third_party")
            .join("mpv")
            .join("libmpv-2.dll"),
    );

    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join("third_party").join("mpv").join("libmpv-2.dll"));
    }

    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }

    let searched: Vec<String> = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    Err(format!(
        "Kunde inte hitta libmpv-2.dll. Kör .\\scripts\\fetch-mpv.ps1 först. Sökte i: {}",
        searched.join(", ")
    ))
}

/// libmpv loaded ahead of a player. Loading the DLL takes well over 100 ms.
static PRELOADED: Mutex<Option<Arc<MpvApi>>> = Mutex::new(None);

/// Loads libmpv ahead of the next [`MpvPlayer::new`]. For worker threads: it blocks.
pub fn preload_library() {
    // Held while loading, so that a player created meanwhile waits instead of loading twice.
    let mut slot = PRELOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.is_none() {
        // An error is reported by `MpvPlayer::new`, which tries again.
        *slot = MpvApi::load().ok().map(Arc::new);
    }
}

/// Unloads a preloaded library that no player took.
pub fn release_preloaded_library() {
    // Never waits: a load in progress keeps its result for the next player.
    if let Ok(mut slot) = PRELOADED.try_lock() {
        slot.take();
    }
}

fn library() -> Result<Arc<MpvApi>, String> {
    let preloaded = PRELOADED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    match preloaded {
        Some(api) => Ok(api),
        None => MpvApi::load().map(Arc::new),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LoadPhase {
    #[default]
    Ready,
    AwaitingReply(u32),
    AwaitingStartFile,
}

/// Filters libmpv playback events when reusing an existing player for a new stream so that
/// late events from the previous stream or `stop` never count as the new stream's first frame
/// or failure.
#[derive(Clone, Copy, Debug, Default)]
struct LoadGate {
    generation: u32,
    phase: LoadPhase,
    started: bool,
    end_file: bool,
}

impl LoadGate {
    fn begin_load(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        self.phase = LoadPhase::AwaitingReply(self.generation);
        self.started = false;
        self.end_file = false;
        LOAD_REPLY_BASE | u64::from(self.generation)
    }

    fn cancel_load(&mut self) {
        self.phase = LoadPhase::Ready;
        self.started = false;
        self.end_file = false;
    }

    fn on_command_reply(&mut self, userdata: u64, error: c_int) {
        if let LoadPhase::AwaitingReply(expected) = self.phase
            && userdata == (LOAD_REPLY_BASE | u64::from(expected))
        {
            if error < 0 {
                self.phase = LoadPhase::Ready;
                self.end_file = true;
            } else {
                self.phase = LoadPhase::AwaitingStartFile;
            }
        }
    }

    /// Returns `true` when the new file has started and stale video dimensions should be cleared.
    fn on_start_file(&mut self) -> bool {
        if self.phase == LoadPhase::AwaitingStartFile {
            self.phase = LoadPhase::Ready;
            self.started = false;
            self.end_file = false;
            true
        } else {
            false
        }
    }

    fn on_playback_restart(&mut self) {
        if self.phase == LoadPhase::Ready {
            self.started = true;
        }
    }

    fn on_end_file(&mut self, reason: c_int) {
        // STOP and REDIRECT are our own `loadfile replace` and `stop`.
        if self.phase == LoadPhase::Ready
            && (reason == MPV_END_FILE_REASON_EOF || reason == MPV_END_FILE_REASON_ERROR)
        {
            self.end_file = true;
        }
    }

    fn take_end_file(&mut self) -> bool {
        std::mem::replace(&mut self.end_file, false)
    }

    fn has_first_frame(&self, audio_only: bool, has_video_width: bool) -> bool {
        self.phase == LoadPhase::Ready && self.started && (audio_only || has_video_width)
    }
}

/// Shared UI-thread handle and property mirror for an active [`MpvPlayer`].
/// `handle` is cleared to null in [`MpvPlayer::drop`] before moving ownership to the teardown thread.
struct MpvCore {
    handle: Cell<*mut MpvHandle>,
    hwnd: HWND,
    api: Arc<MpvApi>,
    values: RefCell<[Option<String>; OBSERVED.len()]>,
    load: Cell<LoadGate>,
}

impl MpvCore {
    fn clear_video_size(&self) {
        let mut values = self.values.borrow_mut();
        for name in ["video-params/w", "video-params/h"] {
            if let Some(idx) = OBSERVED.iter().position(|n| *n == name) {
                values[idx] = None;
            }
        }
    }

    fn pump_events(&self) {
        let handle = self.handle.get();
        if handle.is_null() {
            return;
        }
        let mut vo_appeared = false;
        for _ in 0..256 {
            // SAFETY: only the UI thread calls wait_event on the handle; timeout 0 does not block.
            let ev_ptr = unsafe { (self.api.wait_event)(handle, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            // SAFETY: libmpv keeps the event valid until the next wait_event call.
            let event = unsafe { &*ev_ptr };
            match event.event_id {
                MPV_EVENT_NONE => break,
                MPV_EVENT_COMMAND_REPLY => {
                    if event.reply_userdata == OVERLAY_REPLY_USERDATA {
                        if event.error < 0 {
                            let msg = format!(
                                "[mpv] osd-overlay reply error: {}",
                                self.api.format_error(event.error)
                            );
                            eprintln!("{msg}");
                            memory::log_ram_line(&msg);
                        }
                    } else {
                        let mut load = self.load.get();
                        load.on_command_reply(event.reply_userdata, event.error);
                        self.load.set(load);
                    }
                }
                MPV_EVENT_START_FILE => {
                    let mut load = self.load.get();
                    let clear_size = load.on_start_file();
                    self.load.set(load);
                    if clear_size {
                        self.clear_video_size();
                    }
                }
                MPV_EVENT_PLAYBACK_RESTART => {
                    let mut load = self.load.get();
                    load.on_playback_restart();
                    self.load.set(load);
                }
                MPV_EVENT_END_FILE if !event.data.is_null() => {
                    // SAFETY: the data of an end-file event is mpv_event_end_file.
                    let end = unsafe { &*event.data.cast::<MpvEventEndFile>() };
                    let mut load = self.load.get();
                    load.on_end_file(end.reason);
                    self.load.set(load);
                }
                MPV_EVENT_PROPERTY_CHANGE if !event.data.is_null() => {
                    // SAFETY: the data of a property-change event is mpv_event_property.
                    let prop = unsafe { &*event.data.cast::<MpvEventProperty>() };
                    // SAFETY: with format STRING, data points to a C string pointer.
                    let value = (prop.format == MPV_FORMAT_STRING && !prop.data.is_null())
                        .then(|| unsafe { *prop.data.cast::<*const c_char>() })
                        .filter(|s| !s.is_null())
                        .map(|s| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned());
                    let idx = (event.reply_userdata as usize).wrapping_sub(1);
                    if let Some(slot) = self.values.borrow_mut().get_mut(idx) {
                        if OBSERVED.get(idx) == Some(&"current-vo") && value.is_some() {
                            vo_appeared = true;
                        }
                        *slot = value;
                    }
                }
                _ => {}
            }
        }
        if vo_appeared {
            disable_mpv_child_input(self.hwnd);
        }
    }

    fn command_async(&self, args: &[&str]) -> Result<(), String> {
        self.command_async_with_userdata(0, args)
    }

    fn command_async_with_userdata(&self, userdata: u64, args: &[&str]) -> Result<(), String> {
        let handle = self.handle.get();
        if handle.is_null() {
            return Err("mpv handle already closed".to_string());
        }
        let c_args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|e| format!("Invalid mpv command arg {a}: {e}")))
            .collect::<Result<_, _>>()?;
        let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(ptr::null());

        // Replies share the event queue: keep it drained also for players nobody polls.
        self.pump_events();
        // SAFETY: NULL-terminated argument array that outlives the call.
        let rc = unsafe { (self.api.command_async)(handle, userdata, ptrs.as_ptr()) };
        if rc < 0 {
            Err(format!(
                "mpv_command_async({args:?}) failed: {}",
                self.api.format_error(rc)
            ))
        } else {
            Ok(())
        }
    }

    fn send_osd_overlay(&self, delta: &RenderDelta) {
        let handle = self.handle.get();
        if handle.is_null() {
            return;
        }
        match delta {
            RenderDelta::Unchanged => {}
            RenderDelta::Clear => {
                if let Err(err) = self.send_osd_overlay_node(handle, "none", "", None) {
                    eprintln!("[mpv] {err}");
                    memory::log_ram_line(&format!("[mpv] {err}"));
                }
            }
            RenderDelta::Draw {
                res_x,
                res_y,
                ass_data,
            } => {
                if let Err(err) = self.send_osd_overlay_node(
                    handle,
                    "ass-events",
                    ass_data,
                    Some((*res_x, *res_y)),
                ) {
                    eprintln!("[mpv] {err}");
                    memory::log_ram_line(&format!("[mpv] {err}"));
                }
            }
        }
    }

    fn send_osd_overlay_node(
        &self,
        handle: *mut MpvHandle,
        format: &str,
        data: &str,
        res: Option<(i32, i32)>,
    ) -> Result<(), String> {
        let k_name = c"_name".as_ptr();
        let k_id = c"id".as_ptr();
        let k_format = c"format".as_ptr();
        let k_data = c"data".as_ptr();
        let k_res_x = c"res_x".as_ptr();
        let k_res_y = c"res_y".as_ptr();
        let k_z = c"z".as_ptr();

        let v_name = c"osd-overlay".as_ptr();
        let c_format = CString::new(format).map_err(|e| format!("Invalid overlay format: {e}"))?;
        let c_data = CString::new(data).map_err(|e| format!("Invalid overlay data: {e}"))?;

        let mut keys = Vec::with_capacity(7);
        let mut values = Vec::with_capacity(7);

        let push_str = |keys: &mut Vec<*const c_char>,
                        values: &mut Vec<MpvNode>,
                        k: *const c_char,
                        v: *const c_char| {
            keys.push(k);
            values.push(MpvNode {
                u: MpvNodeValue { string: v },
                format: MPV_FORMAT_STRING,
            });
        };
        let push_i64 = |keys: &mut Vec<*const c_char>,
                        values: &mut Vec<MpvNode>,
                        k: *const c_char,
                        v: i64| {
            keys.push(k);
            values.push(MpvNode {
                u: MpvNodeValue { int64: v },
                format: MPV_FORMAT_INT64,
            });
        };

        push_str(&mut keys, &mut values, k_name, v_name);
        push_i64(&mut keys, &mut values, k_id, OVERLAY_ID);
        push_str(&mut keys, &mut values, k_format, c_format.as_ptr());
        push_str(&mut keys, &mut values, k_data, c_data.as_ptr());
        if let Some((rx, ry)) = res {
            push_i64(&mut keys, &mut values, k_res_x, i64::from(rx.max(1)));
            push_i64(&mut keys, &mut values, k_res_y, i64::from(ry.max(1)));
            push_i64(&mut keys, &mut values, k_z, OVERLAY_Z_ORDER);
        }

        let mut list = MpvNodeList {
            num: keys.len() as c_int,
            values: values.as_mut_ptr(),
            keys: keys.as_mut_ptr(),
        };
        let mut root = MpvNode {
            u: MpvNodeValue {
                list: &raw mut list,
            },
            format: MPV_FORMAT_NODE_MAP,
        };

        // Drain replies before posting so the async event queue never grows unboundedly.
        self.pump_events();
        // SAFETY: `mpv_command_node_async` copies `root` synchronously before returning;
        // all backing CStrings and vectors outlive this call.
        let rc = unsafe {
            (self.api.command_node_async)(handle, OVERLAY_REPLY_USERDATA, &raw mut root)
        };
        if rc < 0 {
            Err(format!(
                "mpv_command_node_async(osd-overlay) failed: {}",
                self.api.format_error(rc)
            ))
        } else {
            Ok(())
        }
    }
}

type OverlayActionCb = Rc<dyn Fn(OverlayAction)>;
type DoubleClickCb = Rc<dyn Fn()>;

struct MpvHostState {
    core: Weak<MpvCore>,
    overlay: OverlayController,
    dpi_override: Option<f32>,
    tracking_mouse_leave: bool,
    on_double_click: Option<DoubleClickCb>,
    on_overlay_action: Option<OverlayActionCb>,
    /// Actions waiting for [`WM_OVERLAY_ACTIONS`].
    pending_actions: VecDeque<OverlayAction>,
    last_child_click: Option<(Instant, i16, i16)>,
}

struct HostDispatch {
    output: OverlayOutput,
    core: Option<Rc<MpvCore>>,
    post_actions: bool,
    on_double_click: Option<DoubleClickCb>,
}

thread_local! {
    static MPV_HOST_CBS: RefCell<HashMap<isize, MpvHostState>> = RefCell::new(HashMap::new());
}

fn read_viewport(hwnd: HWND, dpi_override: Option<f32>) -> OverlayViewport {
    let mut rect = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rect) };
    let width = (rect.right - rect.left).max(0);
    let height = (rect.bottom - rect.top).max(0);
    let dpi_scale = dpi_override.unwrap_or_else(|| {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        dpi as f32 / 96.0
    });
    OverlayViewport {
        width,
        height,
        dpi_scale,
    }
}

/// Ensures mpv's internal VO child HWND (`WS_CHILD`) does not swallow mouse messages meant for
/// `SimpleBrowserMpvHost`, while keeping D3D11/DXGI video presentation intact.
fn disable_mpv_child_input(host_hwnd: HWND) {
    unsafe {
        let Ok(mut child) = GetWindow(host_hwnd, GW_CHILD) else {
            return;
        };
        while !child.0.is_null() {
            if IsWindowEnabled(child).as_bool() {
                let _ = EnableWindow(child, false);
            }
            match GetWindow(child, GW_HWNDNEXT) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
}

fn is_root_foreground(hwnd: HWND) -> bool {
    unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        let fg = GetForegroundWindow();
        !root.0.is_null() && root == fg
    }
}

fn cursor_is_over_client(hwnd: HWND) -> bool {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return false;
    }
    if !unsafe { ScreenToClient(hwnd, &mut pt).as_bool() } {
        return false;
    }
    let mut rect = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    pt.x >= rect.left && pt.x < rect.right && pt.y >= rect.top && pt.y < rect.bottom
}

fn load_system_cursor(cursor_id: windows::core::PCWSTR) -> Option<HCURSOR> {
    unsafe { LoadCursorW(None, cursor_id).ok() }
}

fn apply_cursor(hwnd: HWND, state: CursorState, force_if_inside: bool) {
    match state {
        CursorState::Hidden => {
            if is_root_foreground(hwnd) && cursor_is_over_client(hwnd) {
                unsafe {
                    let _ = SetCursor(None);
                }
            }
        }
        CursorState::Hand => {
            if (force_if_inside || cursor_is_over_client(hwnd))
                && let Some(cur) = load_system_cursor(IDC_HAND)
            {
                unsafe {
                    let _ = SetCursor(Some(cur));
                }
            }
        }
        CursorState::Arrow => {
            if (force_if_inside || cursor_is_over_client(hwnd))
                && let Some(cur) = load_system_cursor(IDC_ARROW)
            {
                unsafe {
                    let _ = SetCursor(Some(cur));
                }
            }
        }
    }
}

fn apply_host_dispatch(hwnd: HWND, dispatch: HostDispatch) {
    // 1. Non-blocking mpv osd-overlay command (only on actual visual delta). First, because a
    // nested dispatch from the capture calls below must not be overwritten by this older picture.
    if let Some(core) = dispatch.core {
        core.send_osd_overlay(&dispatch.output.render);
    }

    // 2. Capture updates (outside any RefCell borrow since ReleaseCapture sends WM_CAPTURECHANGED).
    match dispatch.output.capture {
        CaptureCommand::Keep => {}
        CaptureCommand::Acquire => unsafe {
            let _ = SetCapture(hwnd);
        },
        CaptureCommand::Release => unsafe {
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
        },
    }

    // 3. One-shot hide timer (0 timers when hidden).
    match dispatch.output.timer {
        TimerCommand::Keep => {}
        TimerCommand::Start(dur) => {
            let ms = dur.as_millis().clamp(50, u128::from(u32::MAX)) as u32;
            unsafe {
                let _ = SetTimer(Some(hwnd), OVERLAY_HIDE_TIMER_ID, ms, None);
            }
        }
        TimerCommand::Stop => unsafe {
            let _ = KillTimer(Some(hwnd), OVERLAY_HIDE_TIMER_ID);
        },
    }

    // 4. Cursor update (using SetCursor only — never alters global ShowCursor refcount).
    apply_cursor(hwnd, dispatch.output.cursor, false);

    // 5. Actions go through the message queue: this may run inside an app call (`set_visible`,
    // `set_bounds`, ...) whose caller still holds its own borrows.
    if dispatch.post_actions {
        // SAFETY: our own window; a plain posted message.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_OVERLAY_ACTIONS, WPARAM(0), LPARAM(0));
        }
    }

    // 6. Overlay disabled: the double click behaves as it always has.
    if dispatch.output.trigger_legacy_double_click
        && let Some(cb) = dispatch.on_double_click.as_ref()
    {
        cb();
    }
}

/// Calls the action callback for everything queued, one at a time with no borrow held.
fn deliver_overlay_actions(key: isize) {
    loop {
        // Looked up again each round: a callback may drop the player.
        let next = MPV_HOST_CBS.with(|map| {
            let mut map = map.borrow_mut();
            let entry = map.get_mut(&key)?;
            let action = entry.pending_actions.pop_front()?;
            Some((
                action,
                entry.on_overlay_action.clone(),
                entry.on_double_click.clone(),
            ))
        });
        let Some((action, on_action, on_double_click)) = next else {
            return;
        };
        if let Some(cb) = on_action {
            cb(action);
        } else if action == OverlayAction::ToggleFullscreen
            && let Some(cb) = on_double_click
        {
            cb();
        }
    }
}

fn host_dispatch(entry: &mut MpvHostState, mut output: OverlayOutput) -> HostDispatch {
    let post_actions = !output.actions.is_empty();
    entry.pending_actions.extend(output.actions.drain(..));
    HostDispatch {
        output,
        core: entry.core.upgrade(),
        post_actions,
        on_double_click: entry.on_double_click.clone(),
    }
}

fn with_host_dispatch(hwnd: HWND, f: impl FnOnce(&mut MpvHostState) -> OverlayOutput) {
    let key = hwnd.0 as isize;
    let dispatch = MPV_HOST_CBS.with(|map| {
        let mut map = map.borrow_mut();
        let entry = map.get_mut(&key)?;
        let output = f(entry);
        Some(host_dispatch(entry, output))
    });
    if let Some(dispatch) = dispatch {
        apply_host_dispatch(hwnd, dispatch);
    }
}

fn request_mouse_leave_tracking(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

fn client_coords_from_lparam(lparam: LPARAM) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

static MPV_CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

unsafe extern "system" fn mpv_host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_XBUTTONDOWN, WM_XBUTTONUP};
    if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP) {
        if let Ok(parent) = unsafe { GetParent(hwnd) } {
            let _ = unsafe { PostMessageW(Some(parent), msg, wparam, LPARAM(0)) };
        }
        return LRESULT(1);
    }
    let key = hwnd.0 as isize;
    match msg {
        WM_SIZE | WM_DPICHANGED_AFTERPARENT => {
            disable_mpv_child_input(hwnd);
            with_host_dispatch(hwnd, |entry| {
                let vp = read_viewport(hwnd, entry.dpi_override);
                entry.overlay.set_viewport(vp)
            });
        }
        WM_SHOWWINDOW => {
            let visible = wparam.0 != 0;
            with_host_dispatch(hwnd, |entry| {
                if !visible {
                    entry.tracking_mouse_leave = false;
                }
                entry.overlay.set_window_visible(visible)
            });
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_coords_from_lparam(lparam);
            if cursor_is_over_client(hwnd) {
                let need_track = MPV_HOST_CBS.with(|map| {
                    if let Some(entry) = map.borrow_mut().get_mut(&key)
                        && !entry.tracking_mouse_leave
                    {
                        entry.tracking_mouse_leave = true;
                        return true;
                    }
                    false
                });
                if need_track {
                    request_mouse_leave_tracking(hwnd);
                }
            }
            with_host_dispatch(hwnd, |entry| entry.overlay.on_mouse_move(x, y));
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            with_host_dispatch(hwnd, |entry| {
                entry.tracking_mouse_leave = false;
                entry.overlay.on_mouse_leave()
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            // Return keyboard focus to the host window so Esc / F / M shortcuts work immediately.
            if let Ok(parent) = unsafe { GetParent(hwnd) }
                && !parent.0.is_null()
            {
                let _ = unsafe { SetFocus(Some(parent)) };
            }
            let (x, y) = client_coords_from_lparam(lparam);
            with_host_dispatch(hwnd, |entry| entry.overlay.on_left_down(x, y));
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = client_coords_from_lparam(lparam);
            with_host_dispatch(hwnd, |entry| entry.overlay.on_left_up(x, y));
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = client_coords_from_lparam(lparam);
            with_host_dispatch(hwnd, |entry| entry.overlay.on_left_double_click(x, y));
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = unsafe { ScreenToClient(hwnd, &mut pt) };
            let notches = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            let dispatched = MPV_HOST_CBS.with(|map| {
                let mut map = map.borrow_mut();
                let entry = map.get_mut(&key)?;
                let (handled, output) =
                    entry
                        .overlay
                        .on_mouse_wheel(pt.x as f32, pt.y as f32, notches);
                handled.then(|| host_dispatch(entry, output))
            });
            if let Some(dispatch) = dispatched {
                apply_host_dispatch(hwnd, dispatch);
                return LRESULT(0);
            }
            let delta = i32::from((wparam.0 >> 16) as i16);
            MPV_HOST_CBS.with(|map| {
                if let Some(entry) = map.borrow_mut().get_mut(&key) {
                    entry.pending_actions.push_back(OverlayAction::ScrollPage(delta));
                }
            });
            // SAFETY: our own window; a plain posted message.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_OVERLAY_ACTIONS, WPARAM(0), LPARAM(0));
            }
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                let state = MPV_HOST_CBS.with(|map| {
                    let mut map = map.borrow_mut();
                    let Some(entry) = map.get_mut(&key) else {
                        return CursorState::Arrow;
                    };
                    let mut cur = entry.overlay.cursor_state();
                    // If another window became foreground, never keep the cursor hidden.
                    if cur == CursorState::Hidden && !is_root_foreground(hwnd) {
                        entry.overlay.restore_cursor();
                        cur = entry.overlay.cursor_state();
                    }
                    cur
                });
                apply_cursor(hwnd, state, true);
                return LRESULT(1);
            }
        }
        WM_TIMER if wparam.0 == OVERLAY_HIDE_TIMER_ID => {
            with_host_dispatch(hwnd, |entry| entry.overlay.on_hide_timer());
            return LRESULT(0);
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with_host_dispatch(hwnd, |entry| entry.overlay.on_capture_lost());
        }
        WM_OVERLAY_ACTIONS => {
            deliver_overlay_actions(key);
            return LRESULT(0);
        }
        WM_PARENTNOTIFY => {
            // Fallback in case mpv's internal child HWND intercepts clicks before EnableWindow(FALSE).
            disable_mpv_child_input(hwnd);
            let event = (wparam.0 & 0xFFFF) as u32;
            if event == WM_LBUTTONDOWN {
                if let Ok(parent) = unsafe { GetParent(hwnd) }
                    && !parent.0.is_null()
                {
                    let _ = unsafe { SetFocus(Some(parent)) };
                }
                let x = (lparam.0 & 0xFFFF) as i16;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16;
                let now = Instant::now();
                let dbl_ms = u64::from(unsafe { GetDoubleClickTime() }).clamp(200, 1000);
                let is_dbl = MPV_HOST_CBS.with(|map| {
                    let mut map = map.borrow_mut();
                    let Some(entry) = map.get_mut(&key) else {
                        return false;
                    };
                    let matched = entry.last_child_click.is_some_and(|(prev, px, py)| {
                        now.duration_since(prev) <= Duration::from_millis(dbl_ms)
                            && (x - px).abs() <= 6
                            && (y - py).abs() <= 6
                    });
                    if matched {
                        entry.last_child_click = None;
                    } else {
                        entry.last_child_click = Some((now, x, y));
                    }
                    matched
                });
                if is_dbl {
                    with_host_dispatch(hwnd, |entry| {
                        entry.overlay.on_left_double_click(f32::from(x), f32::from(y))
                    });
                }
            }
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), OVERLAY_HIDE_TIMER_ID);
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
            apply_cursor(hwnd, CursorState::Arrow, false);
        }
        WM_NCDESTROY => {
            remove_host_state(key);
            // The parent window can die before the mpv worker is done: forget the handle.
            let _ = TEARDOWNS.try_with(|list| {
                if let Ok(mut list) = list.try_borrow_mut() {
                    for pending in list.iter_mut().filter(|p| p.hwnd == key) {
                        pending.hwnd = 0;
                    }
                }
            });
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Forgets a host window. The state is dropped after the borrow: its callbacks own app values.
fn remove_host_state(key: isize) {
    let removed = MPV_HOST_CBS.try_with(|map| map.try_borrow_mut().ok()?.remove(&key));
    drop(removed);
}

fn ensure_mpv_window_class(hinstance: HINSTANCE) -> Result<(), String> {
    MPV_CLASS_REGISTERED
        .get_or_init(|| {
            // Pure black wherever mpv's child window does not cover the host (`WS_CLIPCHILDREN`
            // keeps the erase off the video, so a resize does not flicker).
            let brush = HBRUSH(unsafe { GetStockObject(BLACK_BRUSH) }.0);
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW | CS_OWNDC | CS_DBLCLKS,
                lpfnWndProc: Some(mpv_host_wndproc),
                hInstance: hinstance,
                hCursor: HCURSOR::default(),
                hbrBackground: brush,
                lpszClassName: w!("SimpleBrowserMpvHost"),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                return Err("RegisterClassW failed for SimpleBrowserMpvHost".to_string());
            }
            Ok(())
        })
        .clone()
}

fn create_child_hwnd(
    parent_hwnd: isize,
    bounds: PhysicalBounds,
    show: bool,
) -> Result<HWND, String> {
    let hmodule =
        unsafe { GetModuleHandleW(None) }.map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
    let hinstance: HINSTANCE = hmodule.into();
    ensure_mpv_window_class(hinstance)?;

    let parent = HWND(parent_hwnd as *mut c_void);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("SimpleBrowserMpvHost"),
            w!("SimpleBrowserMpv"),
            WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            bounds.x,
            bounds.y,
            bounds.width.max(1),
            bounds.height.max(1),
            Some(parent),
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW failed for mpv child window: {e}"))?;

    // Painted now: mpv's start-up blocks this thread before the first WM_PAINT would arrive.
    if show {
        // SAFETY: the window just created by this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            let _ = UpdateWindow(hwnd);
        }
    }

    Ok(hwnd)
}

/// Paints the whole host black, also underneath mpv's child window, whose pixels are whatever
/// was last on screen there until mpv has drawn a frame.
fn blacken_under_video(hwnd: HWND) {
    let mut rect = RECT::default();
    // SAFETY: our own window; the cache DC is released before returning. Without
    // `DCX_CLIPCHILDREN` it also covers child windows.
    unsafe {
        if GetClientRect(hwnd, &mut rect).is_err() {
            return;
        }
        let hdc = GetDCEx(Some(hwnd), None, DCX_CACHE | DCX_CLIPSIBLINGS);
        if !hdc.is_invalid() {
            FillRect(hdc, &rect, HBRUSH(GetStockObject(BLACK_BRUSH).0));
            ReleaseDC(Some(hwnd), hdc);
        }
    }
}

fn init_mpv_instance(
    api: &MpvApi,
    hwnd: HWND,
    vo: &str,
    muted: bool,
    extra_opts: &[(String, String)],
) -> Result<*mut MpvHandle, String> {
    let handle = unsafe { (api.create)() };
    if handle.is_null() {
        return Err("mpv_create returned null".to_string());
    }

    let wid = (hwnd.0 as isize).to_string();
    let setup = || -> Result<(), String> {
        api.set_option(handle, "wid", &wid)?;
        // Pin D3D11 + D3D11VA zero-copy hardware decoding (avoids Vulkan's ~300 MB extra RAM/VRAM).
        api.set_option(handle, "hwdec", "d3d11va")?;
        api.set_option(handle, "vo", vo)?;
        api.set_option(handle, "gpu-api", "d3d11")?;
        api.set_option(handle, "keep-open", "yes")?;
        api.set_option(handle, "profile", "low-latency")?;
        api.set_option(handle, "idle", "yes")?;
        api.set_option(handle, "osc", "no")?;
        // Black bars around the picture; already mpv's default, older builds lack the second.
        let _ = api.set_option(handle, "background-color", "#000000");
        let _ = api.set_option(handle, "border-background", "color");

        // Use a real Windows system font so libass/DirectWrite resolves directly without scanning
        // all system fonts when the first osd-overlay is drawn.
        let _ = api.set_option(handle, "osd-font", crate::player_overlay::OVERLAY_FONT);
        let _ = api.set_option(handle, "sub-font", crate::player_overlay::OVERLAY_FONT);
        let _ = api.set_option(handle, "osd-border-size", "0");
        let _ = api.set_option(handle, "osd-shadow-offset", "0");

        // Keep input routed to the browser host instead of mpv's built-in shortcuts/cursor.
        let _ = api.set_option(handle, "input-default-bindings", "no");
        let _ = api.set_option(handle, "input-vo-keyboard", "no");
        let _ = api.set_option(handle, "input-cursor", "no");
        let _ = api.set_option(handle, "network-timeout", "10");

        // Cap demuxer cache (default 150 MiB forward + 50 MiB back buffered ~223 s / ~200 MB of 1080p HLS).
        api.set_option(handle, "demuxer-max-bytes", "8MiB")?;
        api.set_option(handle, "demuxer-max-back-bytes", "1MiB")?;
        api.set_option(handle, "cache-secs", "5")?;
        api.set_option(handle, "demuxer-readahead-secs", "3")?;

        // Keep GPU/decoder frame pools compact (~12 MB less dedicated VRAM, 0 dropped frames).
        api.set_option(handle, "swapchain-depth", "2")?;
        api.set_option(handle, "hwdec-extra-frames", "2")?;
        api.set_option(handle, "vd-lavc-threads", "2")?;

        // Disable external config, ytdl, and built-in Lua scripts: disabling stats + console keeps
        // osd/libass dormant until an overlay is actually displayed.
        api.set_option(handle, "config", "no")?;
        api.set_option(handle, "load-scripts", "no")?;
        api.set_option(handle, "ytdl", "no")?;
        api.set_option(handle, "load-stats-overlay", "no")?;
        api.set_option(handle, "load-console", "no")?;
        api.set_option(handle, "load-auto-profiles", "no")?;
        api.set_option(handle, "load-select", "no")?;
        api.set_option(handle, "load-positioning", "no")?;
        api.set_option(handle, "load-commands", "no")?;

        // Restrict mpv to safe network streaming protocols only (no local/UNC/SMB/playlist escapes)
        // while keeping HLS (.m3u8 + http/https/tls/crypto segments) working.
        api.set_option(handle, "load-unsafe-playlists", "no")?;
        api.set_option(handle, "autoload-files", "no")?;
        api.set_option(handle, "autocreate-playlist", "no")?;
        api.set_option(handle, "sub-auto", "no")?;
        api.set_option(handle, "audio-file-auto", "no")?;
        api.set_option(
            handle,
            "demuxer-lavf-o",
            "protocol_whitelist=\"http,https,tcp,tls,crypto,hls\"",
        )?;
        api.set_option(
            handle,
            "stream-lavf-o",
            "protocol_whitelist=\"http,https,tcp,tls,crypto,hls\"",
        )?;

        if muted {
            api.set_option(handle, "mute", "yes")?;
        }

        for (key, value) in extra_opts {
            if let Err(err) = api.set_option(handle, key, value) {
                let msg = format!("[mpv] rejected option {key}={value}: {err}");
                eprintln!("{msg}");
                memory::log_ram_line(&msg);
            }
        }

        let rc = unsafe { (api.initialize)(handle) };
        if rc < 0 {
            return Err(format!(
                "mpv_initialize (vo={vo}) failed: {}",
                api.format_error(rc)
            ));
        }
        Ok(())
    };

    if let Err(err) = setup() {
        unsafe { (api.terminate_destroy)(handle) };
        return Err(err);
    }

    Ok(handle)
}

pub fn parse_mpv_opts(raw: &str) -> Vec<(String, String)> {
    let mut opts = Vec::new();
    for entry in raw.split(';') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key.is_empty() {
                let msg = format!("[mpv] rejected malformed option '{trimmed}'");
                eprintln!("{msg}");
                memory::log_ram_line(&msg);
            } else {
                opts.push((key.to_string(), val.to_string()));
            }
        } else {
            let msg = format!("[mpv] rejected option without '=': '{trimmed}'");
            eprintln!("{msg}");
            memory::log_ram_line(&msg);
        }
    }
    opts
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MpvPlaybackState {
    pub eof_reached: bool,
    pub idle_active: bool,
    pub core_idle: bool,
    pub width: u32,
    pub height: u32,
    pub end_file_seen: bool,
}

/// An mpv core whose `mpv_terminate_destroy` runs on a worker thread.
struct PendingTeardown {
    /// Host window to destroy once the core is gone, or 0 if Windows already destroyed it.
    hwnd: isize,
    done: Arc<AtomicBool>,
}

thread_local! {
    static TEARDOWNS: RefCell<Vec<PendingTeardown>> = const { RefCell::new(Vec::new()) };
    static TRIM_WANTED: Cell<bool> = const { Cell::new(false) };
    static RELEASE_WANTED: Cell<bool> = const { Cell::new(false) };
}

/// Like [`trim_after_teardowns`] for a player that went away while another one plays on.
pub fn release_memory_after_teardowns() {
    RELEASE_WANTED.with(|w| w.set(true));
}

/// Asks for the memory to be trimmed again once the cores being destroyed are gone.
pub fn trim_after_teardowns() {
    if TEARDOWNS.with(|list| !list.borrow().is_empty()) {
        TRIM_WANTED.with(|w| w.set(true));
    }
}

/// Destroys the host windows of finished teardowns. Returns how many are still running.
pub fn reap_teardowns() -> usize {
    let (finished, running) = TEARDOWNS.with(|list| {
        let mut list = list.borrow_mut();
        let mut finished = Vec::new();
        list.retain(|p| {
            let done = p.done.load(Ordering::Acquire);
            if done {
                finished.push(p.hwnd);
            }
            !done
        });
        (finished, list.len())
    });
    for &hwnd in finished.iter().filter(|&&h| h != 0) {
        // SAFETY: a window created by this thread; WM_NCDESTROY would have cleared the handle.
        unsafe {
            let _ = DestroyWindow(HWND(hwnd as *mut c_void));
        }
    }
    if !finished.is_empty() && running == 0 && TRIM_WANTED.with(|w| w.replace(false)) {
        memory::log_ram_line("[mpv] all players freed");
        trim_process_memory();
    }
    if !finished.is_empty() && running == 0 && RELEASE_WANTED.with(|w| w.replace(false)) {
        crate::adblock::release_free_heap_memory();
    }
    running
}

/// Waits for the running teardowns at shutdown, at most until `deadline`. Returns whether all
/// finished. Only sent messages are dispatched: mpv's video thread destroys its child window,
/// which needs this thread to answer.
pub fn wait_for_teardowns(deadline: Instant) -> bool {
    loop {
        if reap_teardowns() == 0 {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        let mut msg = MSG::default();
        // SAFETY: plain Win32 message wait on the current thread.
        unsafe {
            let _ = MsgWaitForMultipleObjects(None, false, 10, QS_SENDMESSAGE);
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
        }
    }
}

/// Cores created and not yet destroyed, for `dump`.
static LIVE_PLAYERS: AtomicUsize = AtomicUsize::new(0);

pub fn live_player_count() -> usize {
    LIVE_PLAYERS.load(Ordering::Acquire)
}

struct SendHandle(*mut MpvHandle);
// SAFETY: libmpv handles may be used from any thread; ownership moves to the teardown worker.
unsafe impl Send for SendHandle {}

impl SendHandle {
    fn get(&self) -> *mut MpvHandle {
        self.0
    }
}

pub struct MpvPlayer {
    core: Rc<MpvCore>,
    hwnd: HWND,
    /// The window region in use: clipped rows and size, `None` while the whole window shows.
    clip: Cell<Option<(i32, i32, i32)>>,
}

impl MpvPlayer {
    pub fn new(
        parent_hwnd: isize,
        bounds: PhysicalBounds,
        muted: bool,
        extra_opts: &[(String, String)],
    ) -> Result<Self, String> {
        Self::create(parent_hwnd, bounds, muted, extra_opts, true)
    }

    /// A muted player that will take over from `current`: its window is not shown and lies
    /// directly below, so that [`Self::show_below`] changes nothing the user sees.
    pub fn new_standby(
        current: &MpvPlayer,
        extra_opts: &[(String, String)],
    ) -> Result<Self, String> {
        // SAFETY: our own child window.
        let parent_hwnd = unsafe { GetParent(current.hwnd) }
            .map_err(|e| format!("The video window has no parent: {e}"))?
            .0 as isize;
        let bounds = current.window_bounds();
        let player = Self::create(parent_hwnd, bounds, true, extra_opts, false)?;
        // SAFETY: two of our own sibling windows.
        let _ = unsafe {
            SetWindowPos(
                player.hwnd,
                Some(current.hwnd),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        player.follow(current);
        Ok(player)
    }

    fn create(
        parent_hwnd: isize,
        bounds: PhysicalBounds,
        muted: bool,
        extra_opts: &[(String, String)],
        show: bool,
    ) -> Result<Self, String> {
        let started = Instant::now();
        let api = library()?;
        let loaded = started.elapsed();
        let hwnd = create_child_hwnd(parent_hwnd, bounds, show)?;

        let handle = match init_mpv_instance(&api, hwnd, "gpu-next,gpu", muted, extra_opts) {
            Ok(h) => h,
            Err(first_err) => match init_mpv_instance(&api, hwnd, "gpu", muted, extra_opts) {
                Ok(h) => h,
                Err(second_err) => {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return Err(format!(
                        "Kunde inte initiera libmpv (gpu-next,gpu: {first_err}; gpu: {second_err})"
                    ));
                }
            },
        };

        for (index, name) in OBSERVED.iter().enumerate() {
            let c_name = CString::new(*name).expect("property names have no NUL");
            // SAFETY: valid handle and NUL-terminated name; the call does not block.
            unsafe {
                (api.observe_property)(handle, index as u64 + 1, c_name.as_ptr(), MPV_FORMAT_STRING)
            };
        }

        let core = Rc::new(MpvCore {
            handle: Cell::new(handle),
            hwnd,
            api,
            values: RefCell::default(),
            load: Cell::new(LoadGate::default()),
        });
        LIVE_PLAYERS.fetch_add(1, Ordering::AcqRel);

        let viewport = read_viewport(hwnd, None);
        let key = hwnd.0 as isize;
        MPV_HOST_CBS.with(|map| {
            map.borrow_mut().insert(
                key,
                MpvHostState {
                    core: Rc::downgrade(&core),
                    overlay: OverlayController::new(viewport),
                    dpi_override: None,
                    tracking_mouse_leave: false,
                    on_double_click: None,
                    on_overlay_action: None,
                    pending_actions: VecDeque::new(),
                    last_child_click: None,
                },
            );
        });

        TRIM_WANTED.with(|w| w.set(false));
        memory::log_ram_line(&format!(
            "[mpv] new player on UI thread: {} ms (library load {} ms)",
            started.elapsed().as_millis(),
            loaded.as_millis()
        ));

        Ok(Self {
            core,
            hwnd,
            clip: Cell::new(None),
        })
    }

    #[allow(dead_code)]
    pub fn hwnd(&self) -> isize {
        self.hwnd.0 as isize
    }

    #[allow(dead_code)]
    pub fn set_on_double_click(&self, cb: Box<dyn Fn()>) {
        let key = self.hwnd.0 as isize;
        let cb: DoubleClickCb = Rc::from(cb);
        MPV_HOST_CBS.with(|map| {
            if let Some(entry) = map.borrow_mut().get_mut(&key) {
                entry.on_double_click = Some(cb);
            }
        });
    }

    /// Enables or disables the in-video `osd-overlay` controls for this player (off by default).
    #[allow(dead_code)]
    pub fn set_overlay_enabled(&self, enabled: bool) {
        with_host_dispatch(self.hwnd, |entry| entry.overlay.set_enabled(enabled));
    }

    #[allow(dead_code)]
    pub fn is_overlay_enabled(&self) -> bool {
        let key = self.hwnd.0 as isize;
        MPV_HOST_CBS.with(|map| {
            map.borrow()
                .get(&key)
                .is_some_and(|e| e.overlay.is_enabled())
        })
    }

    /// Updates the player overlay state. Does zero mpv work while the overlay or window is hidden.
    #[allow(dead_code)]
    pub fn set_overlay_state(&self, state: OverlayState) {
        with_host_dispatch(self.hwnd, |entry| entry.overlay.set_state(state));
    }

    /// Registers the UI-thread callback for every [`OverlayAction`]. It is called from the message
    /// loop, never from inside a call into this player, with no borrow of ours held. Hold the
    /// player weakly in it.
    #[allow(dead_code)]
    pub fn set_on_overlay_action(&self, cb: impl Fn(OverlayAction) + 'static) {
        let key = self.hwnd.0 as isize;
        let cb: OverlayActionCb = Rc::new(cb);
        MPV_HOST_CBS.with(|map| {
            if let Some(entry) = map.borrow_mut().get_mut(&key) {
                entry.on_overlay_action = Some(cb);
            }
        });
    }

    /// Briefly displays the overlay controls for `duration` (e.g. after a keyboard shortcut).
    #[allow(dead_code)]
    pub fn show_overlay_for(&self, duration: Duration) {
        with_host_dispatch(self.hwnd, |entry| entry.overlay.show_for(duration));
    }

    /// Overrides the DPI scale used for overlay layout (or `None` to track `GetDpiForWindow`).
    #[allow(dead_code)]
    pub fn set_overlay_dpi_override(&self, scale: Option<f32>) {
        with_host_dispatch(self.hwnd, |entry| {
            entry.dpi_override = scale;
            let vp = read_viewport(self.hwnd, entry.dpi_override);
            entry.overlay.set_viewport(vp)
        });
    }

    /// Captures video + OSD overlay via mpv's own `screenshot-to-file <path> window` (non-blocking).
    #[allow(dead_code)]
    pub fn screenshot_window(&self, path: &Path) -> Result<(), String> {
        let path_str = path
            .to_str()
            .ok_or_else(|| "Screenshot path is not valid UTF-8".to_string())?;
        self.core
            .command_async(&["screenshot-to-file", path_str, "window"])
    }

    /// Drains the pending libmpv events into the property mirror. Never blocks.
    pub fn pump_events(&self) {
        self.core.pump_events();
    }

    fn value(&self, name: &str) -> Option<String> {
        let index = OBSERVED.iter().position(|n| *n == name)?;
        self.core.values.borrow()[index].clone()
    }

    /// Returns `(frame-drop-count, decoder-frame-drop-count, vo-delayed-frame-count)`.
    #[allow(dead_code)]
    pub fn frame_drop_stats(&self) -> (u64, u64, u64) {
        self.pump_events();
        let num = |name: &str| self.value(name).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        (
            num("frame-drop-count"),
            num("decoder-frame-drop-count"),
            num("vo-delayed-frame-count"),
        )
    }

    pub fn diagnostics_summary(&self) -> Option<String> {
        self.pump_events();
        let w = self.value("video-params/w")?;
        let h = self.value("video-params/h")?;
        let or = |name: &str, fallback: &str| self.value(name).unwrap_or_else(|| fallback.into());
        let vo = or("current-vo", "?");
        let hwdec = or("hwdec-current", "no");
        let codec = or("video-codec", "?");
        let drops = or("frame-drop-count", "0");
        let dec_drops = or("decoder-frame-drop-count", "0");
        let vo_delayed = or("vo-delayed-frame-count", "0");
        let cache_dur = or("demuxer-cache-duration", "0");
        let cache_total = or("demuxer-cache-state/total-bytes", "0");
        let cache_fw = or("demuxer-cache-state/fw-bytes", "0");
        let pos = or("time-pos", "0");
        Some(format!(
            "[mpv] {w}x{h} vo={vo} hwdec={hwdec} codec=\"{codec}\" pos={pos}s drops={drops}/{dec_drops} vo_delayed={vo_delayed} cache_dur={cache_dur}s cache_total={cache_total}B cache_fw={cache_fw}B"
        ))
    }

    /// Reads already-observed mpv properties for the in-player video statistics HUD.
    pub fn video_stats(&self) -> crate::player_overlay::VideoStats {
        self.pump_events();
        let resolution = match (self.value("video-params/w"), self.value("video-params/h")) {
            (Some(w), Some(h)) => format!("{w}×{h}"),
            _ => "-".to_string(),
        };
        let codec = self.value("video-codec").unwrap_or_else(|| "-".to_string());
        let hwdec = self
            .value("hwdec-current")
            .unwrap_or_else(|| "no".to_string());
        let buffer_secs = self
            .value("demuxer-cache-duration")
            .and_then(|s| s.parse::<f64>().ok())
            .map(|v| format!("{v:.1} s"))
            .unwrap_or_else(|| "-".to_string());
        let dropped_frames = self
            .value("frame-drop-count")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        crate::player_overlay::VideoStats {
            resolution,
            codec,
            hwdec,
            buffer_secs,
            dropped_frames,
        }
    }

    /// Tunes mpv's cache target for low-latency live playback versus smoother buffering.
    pub fn set_low_latency(&self, enabled: bool) {
        let _ = self
            .core
            .command_async(&["set", "cache-secs", if enabled { "1.5" } else { "6.0" }]);
    }

    /// The playback status as of the latest events. Never waits for the mpv core.
    pub fn poll_state(&self) -> MpvPlaybackState {
        self.pump_events();
        let flag = |name: &str| self.value(name).is_some_and(|v| v == "yes");
        let number = |name: &str| self.value(name).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let mut load = self.core.load.get();
        let end_file_seen = load.take_end_file();
        self.core.load.set(load);
        MpvPlaybackState {
            eof_reached: flag("eof-reached"),
            idle_active: flag("idle-active"),
            core_idle: flag("core-idle"),
            width: number("video-params/w"),
            height: number("video-params/h"),
            end_file_seen,
        }
    }

    pub fn play(&self, url: &str) -> Result<(), String> {
        let validated = validate_mpv_stream_url(url)?;
        self.set_visible(true);
        let _ = self.set_paused(false);
        self.core.command_async(&["loadfile", &validated, "replace"])
    }

    /// Loads a validated HTTP(S) stream URL without altering window visibility.
    pub fn load_url(&self, url: &str) -> Result<(), String> {
        let validated = validate_mpv_stream_url(url)?;
        let _ = self.set_paused(false);
        self.core.command_async(&["loadfile", &validated, "replace"])
    }

    /// Loads a stream into a standby player and gates [`Self::has_first_frame`] / `end_file_seen`
    /// until libmpv has processed this load and started the new file.
    pub fn load_standby(&self, url: &str) -> Result<(), String> {
        let validated = validate_mpv_stream_url(url)?;
        let _ = self.set_paused(false);
        self.pump_events();
        let mut load = self.core.load.get();
        let userdata = load.begin_load();
        self.core.load.set(load);
        self.core.clear_video_size();
        let res = self
            .core
            .command_async_with_userdata(userdata, &["loadfile", &validated, "replace"]);
        if res.is_err() {
            let mut load = self.core.load.get();
            load.cancel_load();
            self.core.load.set(load);
        }
        res
    }

    /// Places a kept idle player directly below `current`, hidden and muted, ready for
    /// [`Self::load_standby`].
    pub fn prepare_standby(&self, current: &MpvPlayer) {
        // SAFETY: our own child windows.
        if let Ok(target_parent) = unsafe { GetParent(current.hwnd) }
            && unsafe { GetParent(self.hwnd) }.ok() != Some(target_parent)
        {
            let _ = self.reparent(target_parent.0 as isize);
        }
        self.show_below(false);
        // SAFETY: two of our own sibling windows.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                Some(current.hwnd),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        self.follow(current);
        let _ = self.set_mute(true);
        let _ = self.set_video_enabled(true);
        let _ = self.set_paused(false);
    }

    /// Stops playback and hides the window so the player core stays idle and ready to reuse
    /// without keeping decoder or video output buffers allocated.
    pub fn park_standby(&self) {
        let key = self.hwnd.0 as isize;
        MPV_HOST_CBS.with(|map| {
            if let Some(entry) = map.borrow_mut().get_mut(&key) {
                entry.tracking_mouse_leave = false;
                entry.pending_actions.clear();
            }
        });
        // SAFETY: our own child window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), OVERLAY_HIDE_TIMER_ID);
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
        self.show_below(false);
        let _ = self.set_mute(true);
        self.core.send_osd_overlay(&RenderDelta::Clear);
        let mut load = self.core.load.get();
        load.cancel_load();
        self.core.load.set(load);
        self.stop();
    }

    /// Whether libmpv reports `idle-active=yes` (playback stopped and buffers released).
    pub fn is_idle(&self) -> bool {
        self.pump_events();
        self.value("idle-active").is_some_and(|v| v == "yes")
    }

    pub fn stop(&self) {
        let _ = self.core.command_async(&["stop"]);
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.core
            .command_async(&["set", "pause", if paused { "yes" } else { "no" }])
    }

    pub fn set_volume(&self, volume_0_to_1: f32) -> Result<(), String> {
        let pct = (volume_0_to_1.clamp(0.0, 1.0) * 100.0).round() as u32;
        let val = pct.to_string();
        self.core.command_async(&["set", "volume", &val])
    }

    pub fn set_mute(&self, muted: bool) -> Result<(), String> {
        self.core
            .command_async(&["set", "mute", if muted { "yes" } else { "no" }])
    }

    pub fn set_video_enabled(&self, enabled: bool) -> Result<(), String> {
        self.core
            .command_async(&["set", "vid", if enabled { "auto" } else { "no" }])
    }

    pub fn set_visible(&self, visible: bool) {
        let appearing = visible && !unsafe { IsWindowVisible(self.hwnd) }.as_bool();
        unsafe {
            let _ = ShowWindow(
                self.hwnd,
                if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
            );
        }
        if appearing {
            self.pump_events();
            // Never black over a picture: a paused one would not necessarily be drawn again.
            if self.value("video-params/w").is_none() {
                blacken_under_video(self.hwnd);
            }
            // SAFETY: our own window; paints the invalid area now, not after queued messages.
            let _ = unsafe { UpdateWindow(self.hwnd) };
        }
        with_host_dispatch(self.hwnd, |entry| {
            if !visible {
                entry.tracking_mouse_leave = false;
            }
            entry.overlay.set_window_visible(visible)
        });
    }

    pub fn hide_and_pause(&self) {
        let _ = self.set_paused(true);
        self.set_visible(false);
    }

    pub fn show_and_resume(&self, bounds: PhysicalBounds) {
        let _ = self.set_bounds(bounds);
        self.set_visible(true);
        let _ = self.set_paused(false);
    }

    pub fn reload(&self, url: &str) -> Result<(), String> {
        self.play(url)
    }

    /// Moves the video window, overlay included, under another top-level window. Playback goes
    /// on; the caller places it.
    pub fn reparent(&self, parent_hwnd: isize) -> Result<(), String> {
        let parent = HWND(parent_hwnd as *mut c_void);
        // SAFETY: our own child window and a live window of this process.
        unsafe { SetParent(self.hwnd, Some(parent)) }
            .map_err(|e| format!("Failed to move the video window: {e}"))?;
        // Another monitor's scale sends no WM_SIZE of its own.
        with_host_dispatch(self.hwnd, |entry| {
            let viewport = read_viewport(self.hwnd, entry.dpi_override);
            entry.overlay.set_viewport(viewport)
        });
        Ok(())
    }

    /// Moves the video to `bounds` and leaves its top `rows` pixels unshown, for a video that has
    /// partly scrolled out of its page. The picture keeps its size.
    pub fn place(&self, bounds: PhysicalBounds, rows: i32) -> Result<(), String> {
        let clip = (rows > 0).then_some((rows, bounds.width, bounds.height));
        let hides_more = rows > self.clip.get().map_or(0, |c| c.0);
        // The order keeps the window inside the page in between the two calls.
        if hides_more {
            self.set_clip(clip);
            self.set_bounds(bounds)
        } else {
            let res = self.set_bounds(bounds);
            self.set_clip(clip);
            res
        }
    }

    fn set_clip(&self, clip: Option<(i32, i32, i32)>) {
        if self.clip.replace(clip) == clip {
            return;
        }
        // SAFETY: our own window; the system owns the region once it is set.
        unsafe {
            let region = clip.map(|(rows, width, height)| {
                CreateRectRgn(0, rows.min(height), width, height)
            });
            if SetWindowRgn(self.hwnd, region, true) == 0
                && let Some(region) = region
            {
                let _ = DeleteObject(region.into());
            }
        }
    }

    /// Whether the first frame has been decoded, and there is a picture unless `audio_only`.
    pub fn has_first_frame(&self, audio_only: bool) -> bool {
        self.pump_events();
        self.core
            .load
            .get()
            .has_first_frame(audio_only, self.value("video-params/w").is_some())
    }

    /// Whether this player's window is meant to be seen (its own flag, not its parents').
    pub fn is_shown(&self) -> bool {
        // SAFETY: our own window.
        let style = unsafe { GetWindowLongW(self.hwnd, GWL_STYLE) };
        style as u32 & WS_VISIBLE.0 != 0
    }

    pub fn window_minimized(&self) -> bool {
        // SAFETY: our own window and its top-level ancestor.
        unsafe { IsIconic(GetAncestor(self.hwnd, GA_ROOT)).as_bool() }
    }

    /// The window's rectangle in its parent's client pixels.
    fn window_bounds(&self) -> PhysicalBounds {
        let mut rect = RECT::default();
        // SAFETY: our own window and its parent.
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut rect);
            if let Ok(parent) = GetParent(self.hwnd) {
                let mut corner = POINT {
                    x: rect.left,
                    y: rect.top,
                };
                let _ = ScreenToClient(parent, &mut corner);
                rect = RECT {
                    left: corner.x,
                    top: corner.y,
                    right: corner.x + (rect.right - rect.left),
                    bottom: corner.y + (rect.bottom - rect.top),
                };
            }
        }
        PhysicalBounds {
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        }
    }

    /// Takes the place, size and scroll clip of `other`.
    pub fn follow(&self, other: &MpvPlayer) {
        let bounds = other.window_bounds();
        let rows = other.clip.get().map_or(0, |c| c.0);
        if bounds != self.window_bounds() || rows != self.clip.get().map_or(0, |c| c.0) {
            let _ = self.place(bounds, rows);
        }
    }

    /// Shows the window where it lies in the z-order, without the black fill of
    /// [`Self::set_visible`]: it is covered by the player it follows.
    pub fn show_below(&self, visible: bool) {
        if visible == self.is_shown() {
            return;
        }
        // SAFETY: our own window.
        unsafe {
            let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    /// Takes over from `old`, which lies above: comes in front of it and takes its overlay with
    /// the visibility, hover and open menu it has.
    pub fn take_over_from(&self, old: &MpvPlayer) {
        self.follow(old);
        let visible = old.is_shown();
        // SAFETY: our own sibling windows. The window above `old` (if any) is the one to go
        // under, so that the new one gets exactly the place of the old one in front of it.
        unsafe {
            let above = GetWindow(old.hwnd, GW_HWNDPREV)
                .ok()
                .filter(|w| !w.0.is_null() && *w != self.hwnd)
                .unwrap_or(HWND_TOP);
            let _ = SetWindowPos(
                self.hwnd,
                Some(above),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        self.show_below(visible);

        let from = old.hwnd.0 as isize;
        let viewport = read_viewport(self.hwnd, None);
        let moved = MPV_HOST_CBS.with(|map| {
            let mut map = map.borrow_mut();
            let entry = map.get_mut(&from)?;
            let overlay = std::mem::replace(&mut entry.overlay, OverlayController::new(viewport));
            let actions = std::mem::take(&mut entry.pending_actions);
            Some((overlay, actions))
        });
        if let Some((overlay, actions)) = moved {
            with_host_dispatch(self.hwnd, |entry| {
                entry.overlay = overlay;
                entry.pending_actions.extend(actions);
                let mut output = entry.overlay.moved_to_new_window(viewport, visible);
                if !entry.pending_actions.is_empty() {
                    // SAFETY: our own window; a plain posted message.
                    let _ = unsafe {
                        PostMessageW(Some(self.hwnd), WM_OVERLAY_ACTIONS, WPARAM(0), LPARAM(0))
                    };
                }
                output.actions.clear();
                output
            });
        }
    }

    pub fn set_bounds(&self, bounds: PhysicalBounds) -> Result<(), String> {
        let res = unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                bounds.x,
                bounds.y,
                bounds.width.max(0),
                bounds.height.max(0),
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
        }
        .map_err(|e| format!("SetWindowPos failed for mpv host: {e}"));
        if res.is_ok() {
            // SAFETY: our own window; exposed areas turn black at once.
            let _ = unsafe { UpdateWindow(self.hwnd) };
            disable_mpv_child_input(self.hwnd);
            with_host_dispatch(self.hwnd, |entry| {
                let vp = read_viewport(self.hwnd, entry.dpi_override);
                entry.overlay.set_viewport(vp)
            });
        }
        res
    }
}

impl Drop for MpvPlayer {
    /// Hides and silences at once; `mpv_terminate_destroy`, which waits for the core, runs on a
    /// worker thread and the host window is destroyed afterwards on this thread.
    fn drop(&mut self) {
        let hwnd = self.hwnd.0 as isize;
        remove_host_state(hwnd);
        // SAFETY: our own child window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), OVERLAY_HIDE_TIMER_ID);
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        apply_cursor(self.hwnd, CursorState::Arrow, false);
        let _ = self.set_mute(true);
        self.stop();

        let done = Arc::new(AtomicBool::new(false));
        let _ = TEARDOWNS.try_with(|list| {
            if let Ok(mut list) = list.try_borrow_mut() {
                list.push(PendingTeardown {
                    hwnd,
                    done: Arc::clone(&done),
                });
            }
        });

        let handle = SendHandle(self.core.handle.replace(ptr::null_mut()));
        let api = Arc::clone(&self.core.api);
        let worker_done = Arc::clone(&done);
        let spawned = thread::Builder::new()
            .name("sb-mpv-close".to_string())
            .spawn(move || {
                // SAFETY: the player gave up the handle; nothing else uses it any more.
                unsafe { (api.terminate_destroy)(handle.get()) };
                drop(api);
                LIVE_PLAYERS.fetch_sub(1, Ordering::AcqRel);
                worker_done.store(true, Ordering::Release);
                let _ = slint::invoke_from_event_loop(|| {
                    reap_teardowns();
                });
            });
        if spawned.is_err() {
            // The closure and the handle in it are gone: the core leaks until exit, but the
            // window can still be destroyed.
            done.store(true, Ordering::Release);
            reap_teardowns();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_gate_ignores_stale_events_until_reply_and_start_file() {
        let mut gate = LoadGate::default();
        // Simulate a previously playing player.
        gate.on_playback_restart();
        assert!(gate.has_first_frame(false, true));

        let tag = gate.begin_load();
        assert!(!gate.has_first_frame(false, true));
        assert!(!gate.has_first_frame(true, false));

        // Stale events from the old stream or previous stop must be ignored.
        gate.on_playback_restart();
        gate.on_end_file(MPV_END_FILE_REASON_ERROR);
        assert!(!gate.on_start_file());
        assert!(!gate.has_first_frame(true, true));
        assert!(!gate.take_end_file());

        // Unrelated command replies are ignored.
        gate.on_command_reply(0, 0);
        gate.on_command_reply(tag + 1, 0);
        assert!(!gate.on_start_file());

        // Matching reply moves to AwaitingStartFile; events before START_FILE still ignored.
        gate.on_command_reply(tag, 0);
        gate.on_playback_restart();
        gate.on_end_file(MPV_END_FILE_REASON_EOF);
        assert!(!gate.has_first_frame(true, true));
        assert!(!gate.take_end_file());

        // START_FILE activates the gate and requests clearing stale video dimensions.
        assert!(gate.on_start_file());
        assert!(!gate.has_first_frame(false, true));
        gate.on_playback_restart();
        assert!(!gate.has_first_frame(false, false));
        assert!(gate.has_first_frame(false, true));
        assert!(gate.has_first_frame(true, false));
    }

    #[test]
    fn load_gate_reports_command_error_and_broken_stream_end_file() {
        let mut gate = LoadGate::default();
        let tag1 = gate.begin_load();
        gate.on_command_reply(tag1, -1);
        assert!(gate.take_end_file());
        assert!(!gate.take_end_file());

        // A cancelled load followed by a new load ignores the earlier generation's reply.
        let tag2 = gate.begin_load();
        gate.cancel_load();
        let tag3 = gate.begin_load();
        assert_ne!(tag2, tag3);
        gate.on_command_reply(tag2, -1);
        assert!(!gate.take_end_file());

        gate.on_command_reply(tag3, 0);
        assert!(gate.on_start_file());
        gate.on_end_file(MPV_END_FILE_REASON_ERROR);
        assert!(gate.take_end_file());
    }
}
