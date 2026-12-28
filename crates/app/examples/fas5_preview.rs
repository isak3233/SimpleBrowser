//! Phase 5 preview & verification harness:
//! - Mode `popup`: proves the owned top-level `PopupWindow` over a real native Win32 child HWND
//!   (WebView2 stand-in), verifies NO_ACTIVATE, move/resize/minimize following, lazy creation,
//!   10s idle destruction + RAM measurements, and saves `suggestions.png` & `menu.png`.
//! - Mode `pages`: previews `HistoryPage`, `BookmarksPage`, and `BookmarkBar` inside realistic
//!   browser chrome backed by a real temporary `Store`, and saves `history.png` & `bookmarks.png`.
//! - All GUI windows strictly obey the secondary monitor contract (x=2560, y=139, 950x1000, NO_ACTIVATE).

#[path = "../src/chrome.rs"]
#[allow(dead_code)]
mod chrome;
#[path = "../src/popup.rs"]
#[allow(dead_code)]
mod popup;
#[path = "../src/store.rs"]
#[allow(dead_code)]
mod store;

use std::cell::{Cell, RefCell};
use std::env;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::BufWriter;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::dpi::{PhysicalPosition, PhysicalSize};
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{BackendSelector, ComponentHandle, Timer, TimerMode, VecModel};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection,
    CreateFontW, CreatePen, CreateSolidBrush, DIB_RGB_COLORS, DT_NOPREFIX, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, GetDC, PAINTSTRUCT, PS_SOLID, Rectangle, ReleaseDC, RoundRect, SRCCOPY,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_OWNER, GWL_EXSTYLE, GWL_STYLE,
    GetClientRect, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect, IsWindow,
    IsWindowVisible, RegisterClassW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_ERASEBKGND, WM_PAINT,
    WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_VISIBLE,
};
use windows_core::PCWSTR;

use crate::popup::{PopupAlign, PopupAnchor, PopupController, make_suggestion_item};
use crate::store::{HistoryEntry, Store, SuggestionKind as StoreSuggestionKind};

slint::include_modules!();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Popup,
    Pages,
}

#[derive(Debug, Clone, Copy, Default)]
struct MemSample {
    pws_bytes: u64,
    commit_bytes: u64,
}

fn sample_own_mem() -> MemSample {
    let handle = unsafe { GetCurrentProcess() };
    let mut ex2 = PROCESS_MEMORY_COUNTERS_EX2 {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
        ..Default::default()
    };
    let ptr_ex2 = (&mut ex2 as *mut PROCESS_MEMORY_COUNTERS_EX2).cast::<PROCESS_MEMORY_COUNTERS>();
    if unsafe { GetProcessMemoryInfo(handle, ptr_ex2, ex2.cb) }.is_ok() {
        return MemSample {
            pws_bytes: ex2.PrivateWorkingSetSize as u64,
            commit_bytes: ex2.PrivateUsage as u64,
        };
    }
    let mut ex = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let ptr_ex = (&mut ex as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>();
    if unsafe { GetProcessMemoryInfo(handle, ptr_ex, ex.cb) }.is_ok() {
        return MemSample {
            pws_bytes: 0,
            commit_bytes: ex.PrivateUsage as u64,
        };
    }
    MemSample::default()
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn write_rgba_png(out_path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }
    let file = File::create(out_path).map_err(|e| format!("create png failed: {e}"))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| format!("png header failed: {e}"))?;
    writer
        .write_image_data(rgba)
        .map_err(|e| format!("png write failed: {e}"))?;
    Ok(())
}

/// Stand-in native Win32 child HWND representing WebView2 covering the content area.
fn create_webview_standin_child(parent_hwnd: isize, x: i32, y: i32, w: i32, h: i32) -> isize {
    let parent = HWND(parent_hwnd as *mut c_void);
    let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let class_name = to_wide("SimpleBrowserWebViewStandinV2");

    let wc = WNDCLASSW {
        lpfnWndProc: Some(standin_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
        let style = GetWindowLongPtrW(parent, GWL_STYLE);
        let _ = SetWindowLongPtrW(parent, GWL_STYLE, style | (WS_CLIPCHILDREN.0 as isize));

        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
            x,
            y,
            w.max(1),
            h.max(1),
            Some(parent),
            None,
            Some(hinstance.into()),
            None,
        )
        .expect("CreateWindowExW for WebView2 stand-in child failed");
        hwnd.0 as isize
    }
}

fn resize_standin_child(child_hwnd: isize, x: i32, y: i32, w: i32, h: i32) {
    if child_hwnd == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            HWND(child_hwnd as *mut c_void),
            None,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

unsafe extern "system" fn standin_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rc) };
            let width = (rc.right - rc.left).max(1);
            let height = (rc.bottom - rc.top).max(1);

            unsafe {
                // Render into a 32-bit DIBSection and force alpha=0xFF on every pixel before BitBlt
                // so DWM composites the stand-in child HWND 100% opaquely over the desktop.
                let mem_dc = CreateCompatibleDC(Some(hdc));
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits_ptr: *mut c_void = std::ptr::null_mut();
                let hbm = CreateDIBSection(
                    Some(mem_dc),
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut bits_ptr,
                    None,
                    0,
                );
                let (draw_dc, old_bm, dib_hbm) = match hbm {
                    Ok(bm) if !bm.is_invalid() && !bits_ptr.is_null() => {
                        let old = SelectObject(mem_dc, bm.into());
                        (mem_dc, Some(old), Some(bm))
                    }
                    _ => (hdc, None, None),
                };

                let bg_pen = CreatePen(PS_SOLID, 1, COLORREF(0x001D_1917));
                let bg_brush = CreateSolidBrush(COLORREF(0x001D_1917));
                let old_pen = SelectObject(draw_dc, bg_pen.into());
                let old_brush = SelectObject(draw_dc, bg_brush.into());
                let _ = Rectangle(draw_dc, 0, 0, width, height);

                // Simulated website top hero banner
                let hero_pen = CreatePen(PS_SOLID, 1, COLORREF(0x002B_2521));
                let hero_brush = CreateSolidBrush(COLORREF(0x002B_2521));
                let _ = SelectObject(draw_dc, hero_pen.into());
                let _ = SelectObject(draw_dc, hero_brush.into());
                let _ = Rectangle(draw_dc, 0, 0, width, 136);

                // Subtle accent divider under simulated website header
                let acc_pen = CreatePen(PS_SOLID, 1, COLORREF(0x002B_54FB)); // #fb542b
                let acc_brush = CreateSolidBrush(COLORREF(0x002B_54FB));
                let _ = SelectObject(draw_dc, acc_pen.into());
                let _ = SelectObject(draw_dc, acc_brush.into());
                let _ = Rectangle(draw_dc, 0, 134, width, 137);

                // Simulated webpage article cards
                let card_pen = CreatePen(PS_SOLID, 1, COLORREF(0x0041_3936));
                let card_brush = CreateSolidBrush(COLORREF(0x002B_2724));
                let _ = SelectObject(draw_dc, card_pen.into());
                let _ = SelectObject(draw_dc, card_brush.into());
                let margin = 36;
                let card_w = (width - margin * 2).max(200);
                let _ = RoundRect(draw_dc, margin, 170, margin + card_w, 336, 12, 12);
                let _ = RoundRect(draw_dc, margin, 362, margin + card_w, 528, 12, 12);
                let _ = RoundRect(draw_dc, margin, 554, margin + card_w, 720, 12, 12);

                let _ = SelectObject(draw_dc, old_pen);
                let _ = SelectObject(draw_dc, old_brush);
                let _ = DeleteObject(bg_pen.into());
                let _ = DeleteObject(bg_brush.into());
                let _ = DeleteObject(hero_pen.into());
                let _ = DeleteObject(hero_brush.into());
                let _ = DeleteObject(acc_pen.into());
                let _ = DeleteObject(acc_brush.into());
                let _ = DeleteObject(card_pen.into());
                let _ = DeleteObject(card_brush.into());

                let _ = SetBkMode(draw_dc, TRANSPARENT);
                let font_name = to_wide("Segoe UI");
                let title_font = CreateFontW(
                    26,
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    0,
                    PCWSTR(font_name.as_ptr()),
                );
                let body_font = CreateFontW(
                    16,
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    0,
                    PCWSTR(font_name.as_ptr()),
                );
                let card_title_font = CreateFontW(
                    19,
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    0,
                    PCWSTR(font_name.as_ptr()),
                );

                let old_font = SelectObject(draw_dc, title_font.into());
                let _ = SetTextColor(draw_dc, COLORREF(0x00F2_F3F5));
                let mut t_rc = RECT {
                    left: 36,
                    top: 30,
                    right: width - 36,
                    bottom: 68,
                };
                let mut title: Vec<u16> = "Rust Programming Language — Dokumentation"
                    .encode_utf16()
                    .collect();
                let _ = DrawTextW(draw_dc, &mut title, &mut t_rc, DT_NOPREFIX);

                let _ = SelectObject(draw_dc, body_font.into());
                let _ = SetTextColor(draw_dc, COLORREF(0x00B5_BAC1));
                let mut b_rc = RECT {
                    left: 36,
                    top: 74,
                    right: width - 36,
                    bottom: 118,
                };
                let mut subtitle: Vec<u16> =
                    "Native Win32 child HWND (WebView2-platshållare) — popup-fönstret ritas ovanpå med DWM-skugga och rundade hörn."
                        .encode_utf16()
                        .collect();
                let _ = DrawTextW(draw_dc, &mut subtitle, &mut b_rc, DT_NOPREFIX);

                let cards = [
                    (
                        196,
                        "Kom igång med Rust & Slint",
                        "Snabb, minnessnål GUI med mjukvarurendering och WebView2-innehållsyta.",
                    ),
                    (
                        388,
                        "Prestanda och minnesbudget",
                        "Popup-fönster skapas först vid behov och förstörs automatiskt efter 10 s dolt läge.",
                    ),
                    (
                        580,
                        "Lokal lagring på datorn",
                        "Historik, bokmärken och sessioner sparas atomiskt i lokal datamapp utan bakgrundstrådar i vila.",
                    ),
                ];

                for (top, heading, desc) in cards {
                    let _ = SelectObject(draw_dc, card_title_font.into());
                    let _ = SetTextColor(draw_dc, COLORREF(0x00F2_F3F5));
                    let mut h_rc = RECT {
                        left: 56,
                        top,
                        right: width - 56,
                        bottom: top + 30,
                    };
                    let mut h_txt: Vec<u16> = heading.encode_utf16().collect();
                    let _ = DrawTextW(draw_dc, &mut h_txt, &mut h_rc, DT_NOPREFIX);

                    let _ = SelectObject(draw_dc, body_font.into());
                    let _ = SetTextColor(draw_dc, COLORREF(0x009E_A4AE));
                    let mut d_rc = RECT {
                        left: 56,
                        top: top + 36,
                        right: width - 56,
                        bottom: top + 90,
                    };
                    let mut d_txt: Vec<u16> = desc.encode_utf16().collect();
                    let _ = DrawTextW(draw_dc, &mut d_txt, &mut d_rc, DT_NOPREFIX);
                }

                let _ = SelectObject(draw_dc, old_font);
                let _ = DeleteObject(title_font.into());
                let _ = DeleteObject(body_font.into());
                let _ = DeleteObject(card_title_font.into());

                if let (Some(old), Some(bm)) = (old_bm, dib_hbm) {
                    let count = (width as usize) * (height as usize);
                    let pixels = std::slice::from_raw_parts_mut(bits_ptr.cast::<u8>(), count * 4);
                    for px in pixels.as_chunks_mut::<4>().0 {
                        px[3] = 255;
                    }
                    let _ = BitBlt(hdc, 0, 0, width, height, Some(mem_dc), 0, 0, SRCCOPY);
                    let _ = SelectObject(mem_dc, old);
                    let _ = DeleteObject(bm.into());
                }
                if !mem_dc.is_invalid() {
                    let _ = DeleteDC(mem_dc);
                }
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Captures the composited desktop image at `hwnd`'s screen rect (includes child HWNDs and owned popups + DWM shadow).
fn capture_desktop_window_png(hwnd_raw: isize, out_path: &Path) -> Result<(u32, u32), String> {
    let h = HWND(hwnd_raw as *mut c_void);
    let mut rect = RECT::default();
    let got_dwm = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !got_dwm {
        unsafe { GetWindowRect(h, &mut rect) }.map_err(|e| format!("GetWindowRect failed: {e}"))?;
    }
    let width = (rect.right - rect.left).max(1) as u32;
    let height = (rect.bottom - rect.top).max(1) as u32;

    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return Err("GetDC(None) failed".into());
    }
    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if mem_dc.is_invalid() {
        unsafe {
            let _ = ReleaseDC(None, screen_dc);
        }
        return Err("CreateCompatibleDC failed".into());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut c_void = std::ptr::null_mut();
    let hbm = match unsafe {
        CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
    } {
        Ok(b) if !b.is_invalid() && !bits_ptr.is_null() => b,
        _ => {
            unsafe {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
            }
            return Err("CreateDIBSection failed".into());
        }
    };

    let old_obj = unsafe { SelectObject(mem_dc, hbm.into()) };
    let ok = unsafe {
        BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            Some(screen_dc),
            rect.left,
            rect.top,
            SRCCOPY,
        )
    }
    .is_ok();

    let pixel_count = (width as usize) * (height as usize);
    let mut rgba = vec![0u8; pixel_count * 4];
    if ok {
        let src = unsafe { std::slice::from_raw_parts(bits_ptr.cast::<u8>(), pixel_count * 4) };
        for i in 0..pixel_count {
            let off = i * 4;
            rgba[off] = src[off + 2];
            rgba[off + 1] = src[off + 1];
            rgba[off + 2] = src[off];
            rgba[off + 3] = 255;
        }
    }

    unsafe {
        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(hbm.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }

    if !ok {
        return Err("BitBlt failed".into());
    }

    write_rgba_png(out_path, width, height, &rgba)?;
    Ok((width, height))
}

fn capture_slint_snapshot_png(win: &slint::Window, out_path: &Path) -> Result<(u32, u32), String> {
    let buf = win
        .take_snapshot()
        .map_err(|e| format!("take_snapshot failed: {e}"))?;
    let w = buf.width();
    let h = buf.height();
    write_rgba_png(out_path, w, h, buf.as_bytes())?;
    Ok((w, h))
}

fn seed_demo_store(store: &Store, now: i64) {
    // Seed realistic Swedish + international bookmarks (enough to exercise ellipsis & overflow on 30px bar)
    let bookmarks = [
        ("Rust Dokumentation", "https://www.rust-lang.org/learn"),
        ("Slint UI Toolkit", "https://docs.rs/slint/latest/slint/"),
        ("SVT Nyheter", "https://www.svt.se/nyheter"),
        ("Göteborgs-Posten", "https://www.gp.se/"),
        ("GitHub — SimpleBrowser", "https://github.com/rust-lang/rust"),
        ("Wikipedia på svenska", "https://sv.wikipedia.org/wiki/Webbl%C3%A4sare"),
        ("Twitch — GamesDoneQuick", "https://www.twitch.tv/gamesdonequick"),
        ("SMHI Väderprognos för hela landet", "https://www.smhi.se/vader"),
        ("Crates.io — Rust-paket", "https://crates.io/"),
        ("MDN Web Docs — CSS & HTML", "https://developer.mozilla.org/en-US/"),
    ];
    for (title, url) in bookmarks {
        let _ = store.add_bookmark(title, url);
    }

    // Seed realistic multi-day history (Today, Yesterday, 2 days ago)
    let visits = [
        ("https://www.rust-lang.org/learn", "Rust Programming Language — Lär dig Rust", now - 300),
        ("https://docs.rs/slint/latest/slint/", "slint - Rust dokumentation och komponenter", now - 900),
        ("https://github.com/rust-lang/rust/issues", "GitHub — rust-lang/rust: Issues & Pull Requests", now - 1_800),
        ("https://sv.wikipedia.org/wiki/Rust_(programspr%C3%A5k)", "Rust (programspråk) — Wikipedia på svenska", now - 3_200),
        ("https://www.svt.se/nyheter/inrikes", "Inrikes — SVT Nyheter", now - 5_400),
        ("https://www.reddit.com/r/rust/", "r/rust — Nyheter och diskussioner kring Rust", now - 7_800),
        ("https://www.gp.se/nyheter/goteborg", "Göteborgs-Posten — Senaste nytt från västkusten", now - 86_400 - 1_200),
        ("https://crates.io/crates/windows", "windows — Rust bindings for Windows APIs", now - 86_400 - 4_500),
        ("https://www.twitch.tv/gamesdonequick", "GamesDoneQuick — Twitch", now - 86_400 - 9_600),
        ("https://www.smhi.se/vader/prognoser", "SMHI — 10-dygnsprognos för Sverige", now - 2 * 86_400 - 2_400),
        ("https://developer.mozilla.org/en-US/docs/Web/HTTP", "HTTP — MDN Web Docs", now - 2 * 86_400 - 6_100),
        ("https://www.dn.se/ekonomi/", "Dagens Nyheter — Ekonomi och teknik", now - 2 * 86_400 - 11_400),
    ];
    for (url, title, ts) in visits {
        store.record_visit_at(url, title, ts);
    }
    // Extra visits to boost frecency on top Rust pages
    store.record_visit_at("https://www.rust-lang.org/learn", "Rust Programming Language — Lär dig Rust", now - 180);
    store.record_visit_at("https://docs.rs/slint/latest/slint/", "slint - Rust dokumentation och komponenter", now - 420);
    store.flush();
}

fn display_url(url: &str) -> String {
    let s = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    s.strip_suffix('/').unwrap_or(s).to_string()
}

fn build_history_rows(entries: &[HistoryEntry], now: i64) -> Vec<HistoryRow> {
    let mut rows = Vec::with_capacity(entries.len() + 6);
    let mut current_bucket: Option<i64> = None;

    for e in entries {
        let age_days = (now.saturating_sub(e.last_visit)) / 86_400;
        if current_bucket != Some(age_days) {
            current_bucket = Some(age_days);
            let label = match age_days {
                0 => "Idag".to_string(),
                1 => "Igår".to_string(),
                2 => "För 2 dagar sedan".to_string(),
                d => format!("För {d} dagar sedan"),
            };
            rows.push(HistoryRow {
                is_header: true,
                day_label: label.into(),
                time_text: "".into(),
                title: "".into(),
                url: "".into(),
                display_url: "".into(),
            });
        }
        let secs_in_day = e.last_visit.rem_euclid(86_400);
        let hour = (secs_in_day / 3600) % 24;
        let min = (secs_in_day % 3600) / 60;
        rows.push(HistoryRow {
            is_header: false,
            day_label: "".into(),
            time_text: format!("{hour:02}:{min:02}").into(),
            title: e.title.as_str().into(),
            url: e.url.as_str().into(),
            display_url: display_url(&e.url).into(),
        });
    }
    rows
}

fn store_suggestions_to_slint(store: &Store, query: &str, now: i64) -> Vec<SuggestionItem> {
    store
        .suggest_at(query, 7, now)
        .into_iter()
        .map(|s| {
            let (kind, deletable) = match s.kind {
                StoreSuggestionKind::Bookmark => (SuggestionKind::Bookmark, false),
                StoreSuggestionKind::History => (SuggestionKind::History, true),
                StoreSuggestionKind::Search => (SuggestionKind::Search, false),
            };
            make_suggestion_item(kind, &s.url, &s.title, query, deletable)
        })
        .collect()
}

fn address_anchor(ui: &MainWindow) -> PopupAnchor {
    let win_w = ui.window().size().width as f32 / ui.window().scale_factor().max(0.5);
    // Exact alignment with Toolbar pill address bar (nav buttons ~108px left, RAM badge ~84px right).
    let left = 108.0_f32;
    let width = (win_w - left - 84.0).clamp(280.0, 760.0);
    PopupAnchor {
        x: left,
        y: ui.get_tab_strip_height() + 6.0,
        width,
        height: 31.0,
        align: PopupAlign::Left,
    }
}

fn menu_anchor(ui: &MainWindow) -> PopupAnchor {
    let win_w = ui.window().size().width as f32 / ui.window().scale_factor().max(0.5);
    PopupAnchor {
        x: (win_w - 40.0).max(16.0),
        y: ui.get_tab_strip_height() + 6.0,
        width: 30.0,
        height: 30.0,
        align: PopupAlign::Right,
    }
}

fn run_popup_preview(screenshot_dir: PathBuf, idle_destroy_secs: u64, store: Rc<Store>, now: i64) {
    let init_pos = (2560_i32, 139_i32);
    let init_size = (950_u32, 1000_u32);

    let selector = BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(move |attrs| {
            if popup::is_popup_window(&attrs) {
                return popup::apply_popup_window_attributes(attrs);
            }
            attrs
                .with_position(PhysicalPosition::new(init_pos.0, init_pos.1))
                .with_inner_size(PhysicalSize::new(init_size.0, init_size.1))
                .with_active(false)
        });

    selector
        .select()
        .expect("Failed to initialize Slint winit+software backend");

    let ui = MainWindow::new().expect("Failed to create MainWindow");
    let tab_model = Rc::new(VecModel::from(vec![
        TabInfo {
            id: 1,
            title: "Rust Programming Language — Dokumentation".into(),
            favicon: Default::default(),
            has_favicon: false,
            loading: false,
            audible: false,
            muted: false,
            native: false,
        },
        TabInfo {
            id: 2,
            title: "Twitch — GamesDoneQuick".into(),
            favicon: Default::default(),
            has_favicon: false,
            loading: false,
            audible: true,
            muted: false,
            native: true,
        },
        TabInfo {
            id: 3,
            title: "Ny flik".into(),
            favicon: Default::default(),
            has_favicon: false,
            loading: false,
            audible: false,
            muted: false,
            native: false,
        },
    ]));
    ui.set_tabs(tab_model.into());
    ui.set_active_tab_id(1);
    ui.set_page_kind(PageKind::Web);
    ui.set_address_text("rust".into());
    ui.set_preview_address_focused(true);
    ui.set_secure(false);
    ui.set_can_go_back(true);
    ui.set_ram_text("42 MB".into());

    let main_hwnd_cell = Rc::new(Cell::new(0isize));
    let child_hwnd_cell = Rc::new(Cell::new(0isize));
    let popup_ctrl = PopupController::new(0);
    popup_ctrl.set_idle_destroy_delay(Duration::from_secs(idle_destroy_secs));

    popup_ctrl.on_suggestion_activate(|url| {
        println!("[popup] suggestion activated: {url}");
    });
    popup_ctrl.on_suggestion_delete(|url| {
        println!("[popup] suggestion deleted: {url}");
    });
    popup_ctrl.on_menu_action(|act| {
        println!("[popup] menu action: {act:?}");
    });

    {
        let ui_weak = ui.as_weak();
        let main_hwnd_cell = Rc::clone(&main_hwnd_cell);
        let child_hwnd_cell = Rc::clone(&child_hwnd_cell);
        let popup_ctrl = popup_ctrl.clone();
        ui.window().on_winit_window_event(move |_winit_win, event| {
            if matches!(
                event,
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. }
            ) && let Some(ui) = ui_weak.upgrade()
            {
                let main_h = main_hwnd_cell.get();
                let child_h = child_hwnd_cell.get();
                if main_h != 0 && child_h != 0 {
                    let mut rc = RECT::default();
                    let _ = unsafe { GetClientRect(HWND(main_h as *mut c_void), &mut rc) };
                    let scale = ui.window().scale_factor().max(0.5);
                    let chrome_h = (ui.get_chrome_height() * scale).round() as i32;
                    resize_standin_child(
                        child_h,
                        0,
                        chrome_h,
                        rc.right - rc.left,
                        (rc.bottom - rc.top - chrome_h).max(1),
                    );
                }
                if popup_ctrl.is_visible() {
                    match popup_ctrl.mode() {
                        Some(PopupMode::Suggestions) => {
                            popup_ctrl.update_anchor(address_anchor(&ui))
                        }
                        Some(PopupMode::Menu) => popup_ctrl.update_anchor(menu_anchor(&ui)),
                        None => {}
                    }
                }
            }
            EventResult::Propagate
        });
    }

    let timers: Rc<RefCell<Vec<Timer>>> = Rc::new(RefCell::new(Vec::new()));
    let old_popup_hwnd_cell = Rc::new(Cell::new(0isize));
    let destroyed_flag = Rc::new(Cell::new(false));
    {
        let destroyed_flag = Rc::clone(&destroyed_flag);
        popup_ctrl.on_destroyed(move || {
            destroyed_flag.set(true);
            println!("[popup] idle destroy callback fired");
        });
    }

    {
        let ui_weak = ui.as_weak();
        let main_hwnd_cell = Rc::clone(&main_hwnd_cell);
        let child_hwnd_cell = Rc::clone(&child_hwnd_cell);
        let popup_ctrl = popup_ctrl.clone();
        let timers = Rc::clone(&timers);
        let old_popup_hwnd_cell = Rc::clone(&old_popup_hwnd_cell);
        let destroyed_flag = Rc::clone(&destroyed_flag);
        let screenshot_dir = screenshot_dir.clone();
        let store = Rc::clone(&store);

        slint::spawn_local(async move {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(winit_win) = ui.window().winit_window().await else {
                let _ = slint::quit_event_loop();
                return;
            };
            let _ = winit_win.request_inner_size(PhysicalSize::new(init_size.0, init_size.1));
            winit_win.set_outer_position(PhysicalPosition::new(init_pos.0, init_pos.1));

            let main_hwnd = match winit_win.window_handle() {
                Ok(h) => match h.as_raw() {
                    RawWindowHandle::Win32(w) => w.hwnd.get(),
                    _ => return,
                },
                Err(_) => return,
            };
            drop(winit_win);

            main_hwnd_cell.set(main_hwnd);
            let _ = chrome::install(main_hwnd);

            let mut rc = RECT::default();
            let _ = unsafe { GetClientRect(HWND(main_hwnd as *mut c_void), &mut rc) };
            let scale = ui.window().scale_factor().max(0.5);
            let chrome_h = (ui.get_chrome_height() * scale).round() as i32;
            let child_hwnd = create_webview_standin_child(
                main_hwnd,
                0,
                chrome_h,
                rc.right - rc.left,
                (rc.bottom - rc.top - chrome_h).max(1),
            );
            child_hwnd_cell.set(child_hwnd);
            popup_ctrl.set_owner_hwnd(main_hwnd);

            let schedule = |delay_ms: u64, f: Box<dyn FnOnce()>| {
                let t = Timer::default();
                let cell = RefCell::new(Some(f));
                t.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(delay_ms),
                    move || {
                        if let Some(cb) = cell.borrow_mut().take() {
                            cb();
                        }
                    },
                );
                timers.borrow_mut().push(t);
            };

            let fg_before_cell = Rc::new(Cell::new(0isize));

            // Step 1 (400ms): Baseline RAM + show suggestions driven by real Store::suggest
            {
                let popup_ctrl = popup_ctrl.clone();
                let ui_weak = ui.as_weak();
                let fg_before_cell = Rc::clone(&fg_before_cell);
                let store = Rc::clone(&store);
                schedule(
                    400,
                    Box::new(move || {
                        let mem = sample_own_mem();
                        assert!(!popup_ctrl.is_window_alive(), "popup must be created lazily");
                        println!(
                            "[RAM] baseline (before first popup): PWS={:.2} MB, Commit={:.2} MB",
                            mb(mem.pws_bytes),
                            mb(mem.commit_bytes)
                        );
                        let fg_before = unsafe { GetForegroundWindow() };
                        fg_before_cell.set(fg_before.0 as isize);
                        let items = store_suggestions_to_slint(&store, "rust", now);
                        if let Some(ui) = ui_weak.upgrade() {
                            popup_ctrl.show_suggestions(address_anchor(&ui), items, 1);
                        }
                    }),
                );
            }

            // Step 2 (1000ms): Verify HWND/owner/NO_ACTIVATE, measure visible RAM, capture suggestions.png, test move
            {
                let screenshot_dir = screenshot_dir.clone();
                let popup_ctrl = popup_ctrl.clone();
                let fg_before_cell = Rc::clone(&fg_before_cell);
                schedule(
                    1000,
                    Box::new(move || {
                        let fg_after = unsafe { GetForegroundWindow() };
                        let p_hwnd = popup_ctrl.popup_hwnd().unwrap_or(0);
                        assert!(p_hwnd != 0, "popup HWND must exist after show_suggestions");
                        assert_ne!(fg_after.0 as isize, p_hwnd, "popup MUST NEVER activate");
                        assert_eq!(fg_before_cell.get(), fg_after.0 as isize);

                        let p_win = HWND(p_hwnd as *mut c_void);
                        let owner = unsafe { GetWindow(p_win, GW_OWNER).unwrap_or_default() };
                        assert_eq!(owner.0 as isize, main_hwnd);

                        let ex = unsafe { GetWindowLongPtrW(p_win, GWL_EXSTYLE) } as u32;
                        assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
                        assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0);
                        assert_eq!(ex & WS_EX_APPWINDOW.0, 0);
                        assert!(unsafe { IsWindowVisible(p_win).as_bool() });
                        assert!(unsafe { IsWindowVisible(HWND(child_hwnd as *mut c_void)).as_bool() });
                        println!("[OK] popup created lazily (hwnd=0x{p_hwnd:X}), owned by main, NO_ACTIVATE verified");

                        let mem = sample_own_mem();
                        println!(
                            "[RAM] popup visible (suggestions): PWS={:.2} MB, Commit={:.2} MB",
                            mb(mem.pws_bytes),
                            mb(mem.commit_bytes)
                        );
                        let out = screenshot_dir.join("suggestions.png");
                        match capture_desktop_window_png(main_hwnd, &out) {
                            Ok((w, h)) => println!("[SHOT] saved {} ({w}x{h})", out.display()),
                            Err(e) => eprintln!("[SHOT] suggestions failed: {e}"),
                        }

                        // Move main window (+40, +30) on secondary monitor and verify popup follows synchronously
                        let mut before_p = RECT::default();
                        let _ = unsafe { GetWindowRect(p_win, &mut before_p) };
                        let mut main_r = RECT::default();
                        let _ = unsafe { GetWindowRect(HWND(main_hwnd as *mut c_void), &mut main_r) };
                        unsafe {
                            let _ = SetWindowPos(
                                HWND(main_hwnd as *mut c_void),
                                None,
                                main_r.left + 40,
                                main_r.top + 30,
                                0,
                                0,
                                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                            );
                        }
                        let mut after_p = RECT::default();
                        let _ = unsafe { GetWindowRect(p_win, &mut after_p) };
                        assert_eq!(
                            (after_p.left - before_p.left, after_p.top - before_p.top),
                            (40, 30)
                        );
                        println!("[OK] popup followed main window move (+40, +30) synchronously");

                        unsafe {
                            let _ = SetWindowPos(
                                HWND(main_hwnd as *mut c_void),
                                None,
                                main_r.left,
                                main_r.top,
                                0,
                                0,
                                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                            );
                        }
                    }),
                );
            }

            // Step 3 (1500ms): Switch to menu popup + capture menu.png
            {
                let popup_ctrl = popup_ctrl.clone();
                let ui_weak = ui.as_weak();
                schedule(
                    1500,
                    Box::new(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_preview_address_focused(false);
                            ui.set_address_text("https://www.rust-lang.org/learn".into());
                            ui.set_secure(true);
                            popup_ctrl.show_menu(
                                menu_anchor(&ui),
                                MenuState {
                                    update_ready: false,
                                    bookmark_bar_visible: true,
                                    is_web_tab: true,
                                    zoom_percent: 110,
                                },
                            );
                        }
                    }),
                );
            }

            {
                let screenshot_dir = screenshot_dir.clone();
                let popup_ctrl = popup_ctrl.clone();
                let old_popup_hwnd_cell = Rc::clone(&old_popup_hwnd_cell);
                schedule(
                    2000,
                    Box::new(move || {
                        let out = screenshot_dir.join("menu.png");
                        match capture_desktop_window_png(main_hwnd, &out) {
                            Ok((w, h)) => println!("[SHOT] saved {} ({w}x{h})", out.display()),
                            Err(e) => eprintln!("[SHOT] menu failed: {e}"),
                        }

                        // Test minimize without stealing focus -> popup auto-hides
                        let p_hwnd = popup_ctrl.popup_hwnd().unwrap();
                        old_popup_hwnd_cell.set(p_hwnd);
                        unsafe {
                            let _ = ShowWindow(HWND(main_hwnd as *mut c_void), SW_SHOWMINNOACTIVE);
                        }
                        assert!(!popup_ctrl.is_visible());
                        println!("[OK] popup auto-hid on main window minimize");
                        unsafe {
                            let _ = ShowWindow(HWND(main_hwnd as *mut c_void), SW_SHOWNOACTIVATE);
                        }
                    }),
                );
            }

            // Step 4: Verify idle destroy + RAM after destroy + recreate
            let after_destroy_ms = 2000 + idle_destroy_secs * 1000 + 600;
            {
                let popup_ctrl = popup_ctrl.clone();
                let old_popup_hwnd_cell = Rc::clone(&old_popup_hwnd_cell);
                let destroyed_flag = Rc::clone(&destroyed_flag);
                let ui_weak = ui.as_weak();
                let store = Rc::clone(&store);
                schedule(
                    after_destroy_ms,
                    Box::new(move || {
                        assert!(destroyed_flag.get());
                        assert!(!popup_ctrl.is_window_alive());
                        let old_h = old_popup_hwnd_cell.get();
                        let still_exists =
                            unsafe { IsWindow(Some(HWND(old_h as *mut c_void))).as_bool() };
                        assert!(!still_exists, "destroyed popup HWND must no longer exist");
                        println!(
                            "[OK] after {idle_destroy_secs}s hidden: is_window_alive=false, old_hwnd_is_window={still_exists}"
                        );
                        let mem = sample_own_mem();
                        println!(
                            "[RAM] after destroy: PWS={:.2} MB, Commit={:.2} MB",
                            mb(mem.pws_bytes),
                            mb(mem.commit_bytes)
                        );

                        if let Some(ui) = ui_weak.upgrade() {
                            let items = store_suggestions_to_slint(&store, "slint", now);
                            popup_ctrl.show_suggestions(address_anchor(&ui), items, 0);
                        }
                    }),
                );
            }

            {
                let popup_ctrl = popup_ctrl.clone();
                schedule(
                    after_destroy_ms + 300,
                    Box::new(move || {
                        let new_h = popup_ctrl.popup_hwnd().unwrap_or(0);
                        assert!(new_h != 0 && popup_ctrl.is_visible());
                        println!("[OK] popup cleanly recreated after idle destroy (new hwnd=0x{new_h:X})");
                        popup_ctrl.destroy_now();
                    }),
                );
            }

            {
                let ui_weak = ui.as_weak();
                let child_hwnd_cell = Rc::clone(&child_hwnd_cell);
                schedule(
                    after_destroy_ms + 500,
                    Box::new(move || {
                        let ch = child_hwnd_cell.get();
                        if ch != 0 {
                            let _ = unsafe { DestroyWindow(HWND(ch as *mut c_void)) };
                        }
                        if let Some(ui) = ui_weak.upgrade() {
                            let _ = ui.hide();
                        }
                        let _ = slint::quit_event_loop();
                    }),
                );
            }
        })
        .expect("spawn_local failed");
    }

    let _ = ui.run();
    timers.borrow().iter().for_each(|t| t.stop());
}

fn run_pages_preview(screenshot_dir: PathBuf, store: Rc<Store>, now: i64) {
    let init_pos = (2560_i32, 139_i32);
    let init_size = (950_u32, 1000_u32);

    let selector = BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(move |attrs| {
            attrs
                .with_position(PhysicalPosition::new(init_pos.0, init_pos.1))
                .with_inner_size(PhysicalSize::new(init_size.0, init_size.1))
                .with_active(false)
        });

    selector
        .select()
        .expect("Failed to initialize Slint winit+software backend");

    let ui = Fas5PagesPreviewWindow::new().expect("Failed to create Fas5PagesPreviewWindow");

    let tab_model = Rc::new(VecModel::from(vec![
        TabInfo {
            id: 1,
            title: "Historik".into(),
            favicon: Default::default(),
            has_favicon: false,
            loading: false,
            audible: false,
            muted: false,
            native: false,
        },
        TabInfo {
            id: 2,
            title: "Bokmärken".into(),
            favicon: Default::default(),
            has_favicon: false,
            loading: false,
            audible: false,
            muted: false,
            native: false,
        },
        TabInfo {
            id: 3,
            title: "Rust Programming Language".into(),
            favicon: Default::default(),
            has_favicon: false,
            loading: false,
            audible: false,
            muted: false,
            native: false,
        },
    ]));
    ui.set_tabs(tab_model.into());

    let hist_entries = store.history_entries(None);
    let hist_rows = build_history_rows(&hist_entries, now);
    ui.set_history_total(hist_entries.len() as i32);
    ui.set_history_rows(Rc::new(VecModel::from(hist_rows)).into());

    let bm_items: Vec<BookmarkItem> = store
        .bookmarks()
        .into_iter()
        .map(|b| BookmarkItem {
            id: b.id as i32,
            title: b.title.into(),
            display_url: display_url(&b.url).into(),
            url: b.url.into(),
            favicon: slint::Image::default(),
            has_favicon: false,
        })
        .collect();
    ui.set_bar_bookmarks(Rc::new(VecModel::from(bm_items.clone())).into());
    ui.set_page_bookmarks(Rc::new(VecModel::from(bm_items)).into());

    // Start on HistoryPage with the in-page clear-history panel open (showing period choices)
    ui.set_active_tab_id(1);
    ui.set_address_text("simple://historik".into());
    ui.set_show_bookmark_bar(false);
    ui.set_show_history(true);
    ui.set_history_clear_open(true);
    ui.set_history_clear_range(HistoryClearRange::Today);
    ui.set_history_clear_armed(false);

    let timers: Rc<RefCell<Vec<Timer>>> = Rc::new(RefCell::new(Vec::new()));

    {
        let ui_weak = ui.as_weak();
        let timers = Rc::clone(&timers);
        let screenshot_dir = screenshot_dir.clone();

        slint::spawn_local(async move {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let Ok(winit_win) = ui.window().winit_window().await else {
                let _ = slint::quit_event_loop();
                return;
            };
            let _ = winit_win.request_inner_size(PhysicalSize::new(init_size.0, init_size.1));
            winit_win.set_outer_position(PhysicalPosition::new(init_pos.0, init_pos.1));

            let hwnd = match winit_win.window_handle() {
                Ok(h) => match h.as_raw() {
                    RawWindowHandle::Win32(w) => w.hwnd.get(),
                    _ => return,
                },
                Err(_) => return,
            };
            drop(winit_win);
            let _ = chrome::install(hwnd);

            let schedule = |delay_ms: u64, f: Box<dyn FnOnce()>| {
                let t = Timer::default();
                let cell = RefCell::new(Some(f));
                t.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(delay_ms),
                    move || {
                        if let Some(cb) = cell.borrow_mut().take() {
                            cb();
                        }
                    },
                );
                timers.borrow_mut().push(t);
            };

            // Step 1 (500ms): Capture history.png (HistoryPage with day groups + in-page clear panel)
            {
                let ui_weak = ui.as_weak();
                let screenshot_dir = screenshot_dir.clone();
                schedule(
                    500,
                    Box::new(move || {
                        let Some(ui) = ui_weak.upgrade() else {
                            return;
                        };
                        let out = screenshot_dir.join("history.png");
                        match capture_slint_snapshot_png(ui.window(), &out) {
                            Ok((w, h)) => println!("[SHOT] saved {} ({w}x{h})", out.display()),
                            Err(e) => eprintln!("[SHOT] history failed: {e}"),
                        }

                        // Switch to BookmarksPage + 30px BookmarkBar (with row #2 in inline rename preview)
                        ui.set_active_tab_id(2);
                        ui.set_address_text("simple://bokmarken".into());
                        ui.set_show_bookmark_bar(true);
                        ui.set_show_history(false);
                        ui.set_bookmarks_editing_id(2);
                    }),
                );
            }

            // Step 2 (1000ms): Capture bookmarks.png (BookmarksPage + 30px BookmarkBar)
            {
                let ui_weak = ui.as_weak();
                let screenshot_dir = screenshot_dir.clone();
                schedule(
                    1000,
                    Box::new(move || {
                        let Some(ui) = ui_weak.upgrade() else {
                            return;
                        };
                        let out = screenshot_dir.join("bookmarks.png");
                        match capture_slint_snapshot_png(ui.window(), &out) {
                            Ok((w, h)) => println!("[SHOT] saved {} ({w}x{h})", out.display()),
                            Err(e) => eprintln!("[SHOT] bookmarks failed: {e}"),
                        }
                        let _ = ui.hide();
                        let _ = slint::quit_event_loop();
                    }),
                );
            }
        })
        .expect("spawn_local failed");
    }

    let _ = ui.run();
    timers.borrow().iter().for_each(|t| t.stop());
}

fn main() {
    let mut screenshot_dir = PathBuf::from("docs/fas5");
    let mut idle_destroy_secs: u64 = 10;
    let mut mode = PreviewMode::Popup;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mode" => {
                if let Some(v) = args.next() {
                    mode = match v.trim().to_ascii_lowercase().as_str() {
                        "pages" => PreviewMode::Pages,
                        _ => PreviewMode::Popup,
                    };
                }
            }
            "--out-dir" => {
                if let Some(v) = args.next() {
                    screenshot_dir = PathBuf::from(v);
                }
            }
            "--idle-destroy-secs" => {
                if let Some(v) = args.next()
                    && let Ok(s) = v.parse::<u64>()
                {
                    idle_destroy_secs = s.max(1);
                }
            }
            _ => {}
        }
    }

    // Never touch %LOCALAPPDATA%\SimpleBrowser: always use an isolated temp data dir.
    let temp_dir = env::temp_dir().join(format!(
        "simplebrowser_fas5_preview_{}_{:?}",
        std::process::id(),
        mode
    ));
    let _ = fs::remove_dir_all(&temp_dir);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1_798_000_000);

    {
        let store = Rc::new(Store::new(temp_dir.clone()));
        seed_demo_store(&store, now);
        match mode {
            PreviewMode::Popup => run_popup_preview(screenshot_dir, idle_destroy_secs, store, now),
            PreviewMode::Pages => run_pages_preview(screenshot_dir, store, now),
        }
    }

    let _ = fs::remove_dir_all(&temp_dir);
}
