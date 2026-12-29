//! Live libmpv + Win32 verification harness for `player.rs` + `player_overlay.rs`.
//!
//! Runs strictly on the secondary monitor (x=2560, y=139), muted, without activating or stealing
//! focus, uses `PostMessageW` to our own child HWND (never global input), and captures pictures
//! strictly via mpv's own `screenshot-to-file ... window`.

#[path = "../src/address.rs"]
#[allow(dead_code)]
mod address;
#[path = "../src/player.rs"]
#[allow(dead_code)]
mod player;
#[path = "../src/player_overlay.rs"]
#[allow(dead_code)]
mod player_overlay;

mod adblock {
    pub fn trim_process_memory() {}
    pub fn release_free_heap_memory() {}
}

mod memory {
    pub fn log_ram_line(line: &str) {
        eprintln!("{line}");
    }
}

mod web {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PhysicalBounds {
        pub x: i32,
        pub y: i32,
        pub width: i32,
        pub height: i32,
    }
}

use std::cell::RefCell;
use std::env;
use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, CreateSolidBrush};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GW_CHILD, GetWindow, MSG,
    PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOZORDER, SetWindowPos, ShowWindow, TranslateMessage, WS_EX_NOACTIVATE, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WNDCLASSW,
    WS_CLIPCHILDREN, WS_POPUP,
};
use windows::core::w;

use crate::player::{
    DEFAULT_VIDEO_URL, MpvPlayer, OverlayAction, OverlayState, wait_for_teardowns,
};
use crate::player_overlay::{OverlayLayout, OverlayViewport};
use crate::web::PhysicalBounds;

const MONITOR2_X: i32 = 2560;
const MONITOR2_Y: i32 = 139;

fn sample_memory_mb() -> (f64, f64) {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut pmc).cast(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        )
    };
    if ok.is_ok() {
        (
            pmc.PrivateWorkingSetSize as f64 / (1024.0 * 1024.0),
            pmc.PrivateUsage as f64 / (1024.0 * 1024.0),
        )
    } else {
        (0.0, 0.0)
    }
}

unsafe extern "system" fn host_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_test_host_window(x: i32, y: i32, w: i32, h: i32) -> Result<HWND, String> {
    let hmod = unsafe { GetModuleHandleW(None) }.map_err(|e| format!("GetModuleHandleW: {e}"))?;
    let hinstance: HINSTANCE = hmod.into();
    let brush = unsafe { CreateSolidBrush(COLORREF(0x0010_0E0E)) };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(host_wndproc),
        hInstance: hinstance,
        hbrBackground: brush,
        lpszClassName: w!("SimpleBrowserOverlayTestHost"),
        ..Default::default()
    };
    let _ = unsafe { RegisterClassW(&wc) };

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("SimpleBrowserOverlayTestHost"),
            w!("OverlayTestHost"),
            WS_POPUP | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW: {e}"))?;
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    Ok(hwnd)
}

fn pump_win32_for(dur: Duration, player: &MpvPlayer) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        player.pump_events();
        thread::sleep(Duration::from_millis(12));
    }
}

fn make_lparam(x: i32, y: i32) -> LPARAM {
    let lx = (x as i16 as u16) as isize;
    let ly = ((y as i16 as u16) as isize) << 16;
    LPARAM(lx | ly)
}

fn post_move(hwnd: HWND, x: f32, y: f32) {
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_MOUSEMOVE,
            WPARAM(0),
            make_lparam(x.round() as i32, y.round() as i32),
        );
    }
}

fn post_down(hwnd: HWND, x: f32, y: f32) {
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_LBUTTONDOWN,
            WPARAM(1),
            make_lparam(x.round() as i32, y.round() as i32),
        );
    }
}

fn post_up(hwnd: HWND, x: f32, y: f32) {
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_LBUTTONUP,
            WPARAM(0),
            make_lparam(x.round() as i32, y.round() as i32),
        );
    }
}

fn post_dblclk(hwnd: HWND, x: f32, y: f32) {
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            WM_LBUTTONDBLCLK,
            WPARAM(1),
            make_lparam(x.round() as i32, y.round() as i32),
        );
    }
}

fn post_leave(hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_MOUSELEAVE, WPARAM(0), LPARAM(0));
    }
}

fn post_wheel(hwnd: HWND, client_x: f32, client_y: f32, delta: i16) {
    let mut pt = POINT {
        x: client_x.round() as i32,
        y: client_y.round() as i32,
    };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
        let wp = WPARAM(((delta as u16) as usize) << 16);
        let _ = PostMessageW(Some(hwnd), WM_MOUSEWHEEL, wp, make_lparam(pt.x, pt.y));
    }
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.metadata().is_ok_and(|m| m.len() > 256) {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    false
}

fn capture(player: &MpvPlayer, dir: &Path, name: &str) -> Result<(), String> {
    let path = dir.join(name);
    let _ = fs::remove_file(&path);
    pump_win32_for(Duration::from_millis(260), player);
    player.screenshot_window(&path)?;
    pump_win32_for(Duration::from_millis(400), player);
    if !wait_for_file(&path, Duration::from_secs(5)) {
        return Err(format!("Screenshot was not created: {}", path.display()));
    }
    println!("  saved {}", path.display());
    Ok(())
}

fn base_state() -> OverlayState {
    OverlayState {
        playing: true,
        muted: false,
        volume: 0.72,
        qualities: vec![
            ("auto".into(), "Automatiskt".into()),
            ("1080p60".into(), "1080p60 (Källa)".into()),
            ("720p60".into(), "720p60".into()),
            ("480p".into(), "480p".into()),
            ("360p".into(), "360p".into()),
        ],
        quality_id: "1080p60".into(),
        fullscreen: false,
        theater: false,
        live: true,
        title: "Kvällsström med hög bildfrekvens".into(),
        channel: "NordiskKanal".into(),
        viewers: "12 430 tittare".into(),
        ..OverlayState::default()
    }
}

fn resize_host_and_player(host: HWND, player: &MpvPlayer, w: i32, h: i32) {
    unsafe {
        let _ = SetWindowPos(host, None, MONITOR2_X, MONITOR2_Y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    let _ = player.set_bounds(PhysicalBounds {
        x: 0,
        y: 0,
        width: w,
        height: h,
    });
    pump_win32_for(Duration::from_millis(300), player);
}

fn main() -> Result<(), String> {
    let out_dir = env::var("OVERLAY_SHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("docs/fas4"));
    fs::create_dir_all(&out_dir).map_err(|e| format!("create_dir_all: {e}"))?;

    let log_dir = env::var("SIMPLEBROWSER_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::temp_dir().join("sb_overlay_test"));
    fs::create_dir_all(&log_dir).map_err(|e| format!("create log_dir: {e}"))?;
    let mpv_log = log_dir.join("mpv_overlay.log");
    let _ = fs::remove_file(&mpv_log);

    let host = create_test_host_window(MONITOR2_X, MONITOR2_Y, 1280, 720)?;
    let mut extra_opts = vec![
        ("log-file".to_string(), mpv_log.display().to_string()),
        ("msg-level".to_string(), "all=v".to_string()),
        ("loop-file".to_string(), "inf".to_string()),
    ];
    if let Ok(raw) = env::var("OVERLAY_EXTRA_OPTS") {
        extra_opts.extend(crate::player::parse_mpv_opts(&raw));
    }

    let player = Rc::new(MpvPlayer::new(
        host.0 as isize,
        PhysicalBounds {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        },
        true,
        &extra_opts,
    )?);

    let stream_url = env::var("OVERLAY_TEST_URL").unwrap_or_else(|_| DEFAULT_VIDEO_URL.to_string());
    player.play(&stream_url)?;

    // Wait for video frames to start decoding and settle before baseline measurement.
    let wait_deadline = Instant::now() + Duration::from_secs(20);
    let mut started = false;
    while Instant::now() < wait_deadline {
        pump_win32_for(Duration::from_millis(200), &player);
        let st = player.poll_state();
        if st.width > 0 && st.height > 0 && !st.core_idle {
            started = true;
            break;
        }
    }
    if !started {
        return Err("Video stream did not start decoding within 20s".into());
    }
    if let Ok(mode) = env::var("OVERLAY_MEASURE") {
        measure(&player, mode != "control");
        drop(player);
        let clean = wait_for_teardowns(Instant::now() + Duration::from_secs(5));
        unsafe {
            let _ = DestroyWindow(host);
        }
        println!("[teardown] clean={clean}");
        report_log(&mpv_log);
        return Ok(());
    }

    // Settle for 8 s with overlay disabled/hidden and verify PWS is steady.
    pump_win32_for(Duration::from_secs(6), &player);
    let (pre_pws, pre_commit) = sample_memory_mb();
    pump_win32_for(Duration::from_secs(3), &player);

    // Check mpv internal child window input routing and monitor DPI.
    let player_hwnd = HWND(player.hwnd() as *mut c_void);
    let monitor_dpi = unsafe { GetDpiForWindow(player_hwnd) }.max(96);
    let base_dpi_scale = monitor_dpi as f32 / 96.0;
    let child_disabled = unsafe {
        GetWindow(player_hwnd, GW_CHILD)
            .ok()
            .filter(|c| !c.0.is_null())
            .map(|c| !IsWindowEnabled(c).as_bool())
    };
    println!(
        "[check] mpv child HWND input disabled: {child_disabled:?}, monitor_dpi={monitor_dpi} ({:.0}%)",
        base_dpi_scale * 100.0
    );

    let (base_pws, base_commit) = sample_memory_mb();
    let base_drops = player.frame_drop_stats();
    println!(
        "[baseline hidden] pre={pre_pws:.2}/{pre_commit:.2} MB -> steady PWS={base_pws:.2} MB, Commit={base_commit:.2} MB, drops={base_drops:?}, diag={:?}",
        player.diagnostics_summary()
    );

    // Wire action recorder with re-entrant `set_overlay_state` (using Weak to avoid Rc cycle).
    let actions = Rc::new(RefCell::new(Vec::<OverlayAction>::new()));
    let state_cell = Rc::new(RefCell::new(base_state()));
    {
        let actions_cb = Rc::clone(&actions);
        let state_cb = Rc::clone(&state_cell);
        let player_weak = Rc::downgrade(&player);
        player.set_on_overlay_action(move |act| {
            actions_cb.borrow_mut().push(act.clone());
            let mut st = state_cb.borrow_mut();
            match act {
                OverlayAction::TogglePause => st.playing = !st.playing,
                OverlayAction::ToggleMute => st.muted = !st.muted,
                OverlayAction::SetVolume(v) => {
                    st.volume = v;
                    if v > 0.001 {
                        st.muted = false;
                    }
                }
                OverlayAction::SelectQuality(id) => st.quality_id = id,
                OverlayAction::ToggleFullscreen => st.fullscreen = !st.fullscreen,
                OverlayAction::ToggleTheater => st.theater = !st.theater,
                OverlayAction::OpenQualityMenu(_)
                | OverlayAction::ScrollPage(_)
                | OverlayAction::ToggleLowLatency
                | OverlayAction::ToggleVideoStats
                | OverlayAction::PopoutPlayer
                | OverlayAction::CreateClip => {}
            }
            let cloned = st.clone();
            drop(st);
            // Deliberately re-entrant call back into MpvPlayer during callback!
            if let Some(p) = player_weak.upgrade() {
                p.set_overlay_state(cloned);
            }
        });
    }

    // Enable overlay & push state, then wake overlay for first time.
    player.set_overlay_enabled(true);
    player.set_overlay_state(state_cell.borrow().clone());
    post_move(player_hwnd, 640.0, 360.0);
    pump_win32_for(Duration::from_secs(2), &player);

    let (shown_pws, shown_commit) = sample_memory_mb();
    let shown_drops = player.frame_drop_stats();
    println!(
        "[overlay shown]   PWS={shown_pws:.2} MB (delta={:+.2} MB), Commit={shown_commit:.2} MB (delta={:+.2} MB), drops={shown_drops:?} (delta=({},{},{}))",
        shown_pws - base_pws,
        shown_commit - base_commit,
        shown_drops.0.saturating_sub(base_drops.0),
        shown_drops.1.saturating_sub(base_drops.1),
        shown_drops.2.saturating_sub(base_drops.2),
    );

    // 1. Default overlay (1280x720, 100% DPI).
    player.set_overlay_dpi_override(Some(1.0));
    post_move(player_hwnd, 640.0, 360.0);
    capture(&player, &out_dir, "overlay_default.png")?;

    // 2. Hover volume button -> expanded volume slider + drag + wheel.
    let layout = OverlayLayout::compute(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: 1.0,
        },
        &state_cell.borrow(),
        true,
        false,
        false,
    );
    let vol_btn = layout.volume_button.expect("volume button");
    post_move(player_hwnd, vol_btn.center_x(), vol_btn.center_y());
    pump_win32_for(Duration::from_millis(180), &player);

    let layout_exp = OverlayLayout::compute(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: 1.0,
        },
        &state_cell.borrow(),
        true,
        true,
        false,
    );
    let track = layout_exp.volume_slider_track.expect("volume track");
    let slider = layout_exp.volume_slider_hit.expect("volume slider");
    post_down(player_hwnd, track.x + track.w * 0.35, slider.center_y());
    post_move(player_hwnd, track.x + track.w * 0.60, slider.center_y());
    post_up(player_hwnd, track.x + track.w * 0.60, slider.center_y());
    pump_win32_for(Duration::from_millis(180), &player);
    // Wheel +2 notches (+10%) -> 0.70.
    post_wheel(player_hwnd, vol_btn.center_x(), vol_btn.center_y(), 240);
    pump_win32_for(Duration::from_millis(180), &player);
    println!(
        "[check] after drag+wheel volume={:.2}, actions={:?}",
        state_cell.borrow().volume,
        actions.borrow()
    );
    assert!(
        (state_cell.borrow().volume - 0.70).abs() < 0.03,
        "expected volume ~0.70 after drag+wheel, got {}",
        state_cell.borrow().volume
    );
    capture(&player, &out_dir, "overlay_volume_expanded.png")?;

    // 3. Open quality menu via cog click.
    let cog = layout.settings.expect("settings cog");
    post_move(player_hwnd, cog.center_x(), cog.center_y());
    post_down(player_hwnd, cog.center_x(), cog.center_y());
    post_up(player_hwnd, cog.center_x(), cog.center_y());
    pump_win32_for(Duration::from_millis(180), &player);

    let layout_menu = OverlayLayout::compute(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: 1.0,
        },
        &state_cell.borrow(),
        true,
        false,
        true,
    );
    let root_qm = layout_menu.quality_menu.expect("settings root menu");
    let q_row = root_qm.rows[0].rect;
    post_down(player_hwnd, q_row.center_x(), q_row.center_y());
    post_up(player_hwnd, q_row.center_x(), q_row.center_y());
    pump_win32_for(Duration::from_millis(120), &player);
    let q_layout = OverlayLayout::compute_view(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: 1.0,
        },
        &state_cell.borrow(),
        true,
        false,
        true,
        player_overlay::SettingsView::Quality,
    );
    let qm = q_layout.quality_menu.expect("quality menu");
    let item_720 = qm.rows[2].rect;
    post_move(player_hwnd, item_720.center_x(), item_720.center_y());
    pump_win32_for(Duration::from_millis(160), &player);
    capture(&player, &out_dir, "overlay_quality_menu.png")?;

    // Click 720p60 item -> verify SelectQuality emitted and menu closed.
    actions.borrow_mut().clear();
    post_down(player_hwnd, item_720.center_x(), item_720.center_y());
    post_up(player_hwnd, item_720.center_x(), item_720.center_y());
    pump_win32_for(Duration::from_millis(160), &player);
    assert!(
        actions
            .borrow()
            .contains(&OverlayAction::SelectQuality("720p60".into())),
        "expected SelectQuality(720p60), got {:?}",
        actions.borrow()
    );

    // 4. Double-click on bare video -> ToggleFullscreen.
    actions.borrow_mut().clear();
    post_down(player_hwnd, 640.0, 300.0);
    post_up(player_hwnd, 640.0, 300.0);
    post_dblclk(player_hwnd, 640.0, 300.0);
    post_up(player_hwnd, 640.0, 300.0);
    pump_win32_for(Duration::from_millis(160), &player);
    assert!(
        actions.borrow().contains(&OverlayAction::ToggleFullscreen),
        "expected ToggleFullscreen on double-click, got {:?}",
        actions.borrow()
    );

    // 5. Fullscreen with hostile untrusted title (1920x1080 on second monitor).
    resize_host_and_player(host, &player, 1920, 1080);
    {
        let mut st = state_cell.borrow_mut();
        st.fullscreen = true;
        st.title = "{\\p1}m 0 0 l 9999 9999{\\p0}\n{\\fs999\\c&H0000FF&}SPOOF\\N\\n\\h \x07\u{202E}Riktig titel med åäö & lång text som ska klippas snyggt utan att spränga rutan".into();
        player.set_overlay_state(st.clone());
    }
    post_move(player_hwnd, 960.0, 540.0);
    pump_win32_for(Duration::from_millis(200), &player);
    capture(&player, &out_dir, "overlay_fullscreen_hostile.png")?;

    // 6. Paused / awaiting play (1280x720) with controls hidden (mouse left) -> big Play icon.
    resize_host_and_player(host, &player, 1280, 720);
    {
        let mut st = state_cell.borrow_mut();
        st.fullscreen = false;
        st.playing = false;
        st.title = "Kvällsström med hög bildfrekvens".into();
        player.set_overlay_state(st.clone());
    }
    let _ = player.set_paused(true);
    post_leave(player_hwnd);
    pump_win32_for(Duration::from_millis(200), &player);
    capture(&player, &out_dir, "overlay_paused.png")?;

    // Click center play icon -> verify TogglePause.
    actions.borrow_mut().clear();
    post_down(player_hwnd, 640.0, 360.0);
    post_up(player_hwnd, 640.0, 360.0);
    pump_win32_for(Duration::from_millis(160), &player);
    assert!(
        actions.borrow().contains(&OverlayAction::TogglePause),
        "expected TogglePause on center play click, got {:?}",
        actions.borrow()
    );
    let _ = player.set_paused(false);

    // 7. Small window (320x200) -> Theatre hidden, core controls fit cleanly.
    resize_host_and_player(host, &player, 320, 200);
    post_move(player_hwnd, 160.0, 100.0);
    pump_win32_for(Duration::from_millis(200), &player);
    capture(&player, &out_dir, "overlay_small_320.png")?;

    // 8. Vertical letterbox container (480x720 playing 16:9 video).
    resize_host_and_player(host, &player, 480, 720);
    post_move(player_hwnd, 240.0, 360.0);
    pump_win32_for(Duration::from_millis(200), &player);
    capture(&player, &out_dir, "overlay_letterbox.png")?;

    // 9. 150% DPI scaling test (1280x720 @ 1.5x, quality menu open).
    resize_host_and_player(host, &player, 1280, 720);
    player.set_overlay_dpi_override(Some(1.5));
    post_move(player_hwnd, 640.0, 360.0);
    pump_win32_for(Duration::from_millis(140), &player);
    let l150 = OverlayLayout::compute(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: 1.5,
        },
        &state_cell.borrow(),
        true,
        false,
        false,
    );
    let cog150 = l150.settings.expect("cog 150%");
    post_down(player_hwnd, cog150.center_x(), cog150.center_y());
    post_up(player_hwnd, cog150.center_x(), cog150.center_y());
    pump_win32_for(Duration::from_millis(180), &player);
    capture(&player, &out_dir, "overlay_dpi_150.png")?;

    // 10. 200% DPI scaling test (1280x720 @ 2.0x, volume expanded).
    post_leave(player_hwnd);
    player.set_overlay_dpi_override(Some(2.0));
    post_move(player_hwnd, 640.0, 360.0);
    pump_win32_for(Duration::from_millis(140), &player);
    let l200 = OverlayLayout::compute(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: 2.0,
        },
        &state_cell.borrow(),
        true,
        false,
        false,
    );
    let vol200 = l200.volume_button.expect("vol 200%");
    post_move(player_hwnd, vol200.center_x(), vol200.center_y());
    pump_win32_for(Duration::from_millis(180), &player);
    capture(&player, &out_dir, "overlay_dpi_200.png")?;
    player.set_overlay_dpi_override(None);

    // Hiding with the quality menu open reports the close from the message loop, never from
    // inside `set_visible` (the caller may hold its own borrows there).
    post_leave(player_hwnd);
    pump_win32_for(Duration::from_millis(100), &player);
    post_move(player_hwnd, 640.0, 360.0);
    pump_win32_for(Duration::from_millis(100), &player);
    let plain = OverlayLayout::compute(
        OverlayViewport {
            width: 1280,
            height: 720,
            dpi_scale: base_dpi_scale,
        },
        &state_cell.borrow(),
        true,
        false,
        false,
    );
    let cog = plain.settings.expect("cog at monitor DPI");
    post_down(player_hwnd, cog.center_x(), cog.center_y());
    post_up(player_hwnd, cog.center_x(), cog.center_y());
    pump_win32_for(Duration::from_millis(160), &player);
    actions.borrow_mut().clear();
    player.set_visible(false);
    assert!(actions.borrow().is_empty(), "callback ran inside set_visible");
    pump_win32_for(Duration::from_millis(100), &player);
    assert_eq!(*actions.borrow(), vec![OverlayAction::OpenQualityMenu(false)]);
    println!("[check] action delivered after set_visible returned");
    player.set_visible(true);

    // 11. Tab switch (window hidden while video keeps playing) -> zero overlay work, then restore.
    player.set_visible(false);
    for i in 0..10 {
        let mut st = state_cell.borrow().clone();
        st.viewers = format!("{} tittare", 12_500 + i);
        player.set_overlay_state(st);
    }
    pump_win32_for(Duration::from_millis(400), &player);
    player.set_visible(true);
    player.show_overlay_for(Duration::from_millis(600));
    pump_win32_for(Duration::from_millis(900), &player);

    // Final measurements & log inspection.
    let (end_pws, end_commit) = sample_memory_mb();
    let end_drops = player.frame_drop_stats();
    println!(
        "[final]           PWS={end_pws:.2} MB (delta vs base={:+.2} MB), Commit={end_commit:.2} MB, drops={end_drops:?}",
        end_pws - base_pws,
    );

    drop(player);
    let clean = wait_for_teardowns(Instant::now() + Duration::from_secs(5));
    unsafe {
        let _ = DestroyWindow(host);
    }
    println!("[teardown] clean={clean}");

    report_log(&mpv_log);

    Ok(())
}

/// Private working set in phases of 10 one-second samples: hidden, shown, hidden, shown, hidden.
/// With `show` false nothing is ever shown, which gives the drift of playback alone.
fn measure(player: &MpvPlayer, show: bool) {
    let hwnd = HWND(player.hwnd() as *mut c_void);
    player.set_overlay_enabled(true);
    // OVERLAY_VARIANT narrows down what costs memory.
    let variant = env::var("OVERLAY_VARIANT").unwrap_or_default();
    let mut state = base_state();
    if variant == "notext" {
        state.live = false;
    }
    if variant == "center" {
        state.playing = false;
    }
    pump_win32_for(Duration::from_secs(30), player);
    if variant != "center" {
        player.set_overlay_state(state.clone());
    }
    let drops_before = player.frame_drop_stats();

    for phase in 0..5 {
        let shown = show && phase % 2 == 1;
        if !shown {
            post_leave(hwnd);
        }
        if variant == "center" {
            // Only the large play icon: no scrim, no controls, no text.
            let mut st = state.clone();
            st.playing = !shown;
            player.set_overlay_state(st);
        }
        let mut samples = Vec::new();
        for i in 0..10 {
            if shown && variant != "center" {
                // A moving pointer keeps the controls up.
                post_move(hwnd, 640.0 + (i % 2) as f32, 360.0);
            }
            pump_win32_for(Duration::from_secs(1), player);
            samples.push(sample_memory_mb().0);
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "[measure] phase {phase} {}: median PWS={:.2} MB (min {:.2}, max {:.2})",
            if shown { "shown " } else { "hidden" },
            (samples[4] + samples[5]) / 2.0,
            samples[0],
            samples[9]
        );
    }
    println!(
        "[measure] drops before={drops_before:?} after={:?}",
        player.frame_drop_stats()
    );
}

fn report_log(mpv_log: &Path) {
    if let Ok(log_text) = fs::read_to_string(mpv_log) {
        let libass_lines: Vec<&str> = log_text
            .lines()
            .filter(|l| l.contains("osd/libass"))
            .collect();
        // Find timestamp of first osd/libass init (e.g. "[  10.123]").
        let first_ass_ts: f64 = libass_lines
            .first()
            .and_then(|l| l.strip_prefix('['))
            .and_then(|s| s.split(']').next())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.0);
        let parse_ts = |l: &str| -> f64 {
            l.strip_prefix('[')
                .and_then(|s| s.split(']').next())
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(-1.0)
        };
        let audio_underruns_after: Vec<&str> = log_text
            .lines()
            .filter(|l| {
                let low = l.to_ascii_lowercase();
                low.contains("underrun") && !low.contains("render queue underrun") && parse_ts(l) >= first_ass_ts - 0.1
            })
            .collect();
        let all_underruns_near_init: Vec<&str> = log_text
            .lines()
            .filter(|l| {
                let low = l.to_ascii_lowercase();
                let ts = parse_ts(l);
                low.contains("underrun") && ts >= first_ass_ts - 0.5 && ts <= first_ass_ts + 3.0
            })
            .collect();
        println!(
            "[mpv log] first_ass_ts={first_ass_ts:.3}s, audio_underruns_after={}, all_underruns_near_init={}, osd/libass lines={}",
            audio_underruns_after.len(),
            all_underruns_near_init.len(),
            libass_lines.len()
        );
        for line in &libass_lines {
            println!("  {line}");
        }
        for line in all_underruns_near_init.iter().take(10) {
            println!("  UNDERRUN: {line}");
        }
    }
}
