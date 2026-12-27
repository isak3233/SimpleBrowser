//! The small card (icon and title) that follows the pointer while a tab is loose: a layered
//! window of its own that never takes focus or mouse input, drawn once with GDI per DPI.

use std::ffi::c_void;

use slint::{Rgba8Pixel, SharedPixelBuffer};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BI_RGB, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, FW_NORMAL, FillRect, FrameRect, GetDC, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_TOPMOST, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE,
    SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_core::w;

use crate::tab_drag::Point;

const WIDTH: f64 = 200.0;
const HEIGHT: f64 = 36.0;
/// Where the pointer is in the card, logical px from its top left corner.
const HOLD: (f64, f64) = (24.0, 18.0);

/// DPI of the monitor at `p`.
pub fn dpi_at(p: Point) -> u32 {
    let (mut x, mut y) = (96, 96);
    // SAFETY: plain queries with valid out pointers.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: p.x, y: p.y }, MONITOR_DEFAULTTONEAREST);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
    }
    x.max(96)
}

/// Work area of the monitor at `p`.
pub fn work_area_at(p: Point) -> Option<crate::tab_drag::Rect> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries with a valid out pointer.
    let found = unsafe {
        let monitor = MonitorFromPoint(POINT { x: p.x, y: p.y }, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info).as_bool()
    };
    found.then_some(crate::tab_drag::Rect {
        left: info.rcWork.left,
        top: info.rcWork.top,
        right: info.rcWork.right,
        bottom: info.rcWork.bottom,
    })
}

pub struct Preview {
    hwnd: isize,
    title: String,
    icon: Option<SharedPixelBuffer<Rgba8Pixel>>,
    dpi: u32,
}

impl Preview {
    pub fn new(title: &str, icon: Option<SharedPixelBuffer<Rgba8Pixel>>, at: Point) -> Option<Self> {
        // SAFETY: a window of a system class that is destroyed in `Drop`, on the same thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                at.x,
                at.y,
                1,
                1,
                None,
                None,
                None,
                None,
            )
        }
        .ok()?;
        let mut preview = Self {
            hwnd: hwnd.0 as isize,
            title: title.to_string(),
            icon,
            dpi: 0,
        };
        preview.move_to(at);
        // SAFETY: our own window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        Some(preview)
    }

    /// The card as it is drawn, as width, height and RGBA pixels, for test pictures: the
    /// window itself cannot be asked for them.
    pub fn picture(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.draw(None, f64::from(self.dpi) / 96.0)
    }

    pub fn move_to(&mut self, p: Point) {
        let dpi = dpi_at(p);
        let scale = f64::from(dpi) / 96.0;
        let x = p.x - (HOLD.0 * scale).round() as i32;
        let y = p.y - (HOLD.1 * scale).round() as i32;
        if dpi != self.dpi {
            self.dpi = dpi;
            self.draw(Some((x, y)), scale);
        }
        // SAFETY: our own window.
        unsafe {
            let _ = SetWindowPos(
                HWND(self.hwnd as *mut c_void),
                Some(HWND_TOPMOST),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Draws the card. With `show` it goes on the screen there, without it is returned.
    fn draw(&self, show: Option<(i32, i32)>, scale: f64) -> Option<(u32, u32, Vec<u8>)> {
        let mut picture = None;
        let px = |v: f64| (v * scale).round() as i32;
        let (width, height) = (px(WIDTH), px(HEIGHT));
        let info = BITMAPINFO {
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
        // SAFETY: every GDI object made here is selected out and deleted before returning, and
        // the pixel slice covers exactly the bitmap just created.
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let mut bits: *mut c_void = std::ptr::null_mut();
            if let Ok(bitmap) =
                CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                && !bits.is_null()
            {
                let old_bitmap = SelectObject(dc, bitmap.into());
                let all = RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                };
                for (color, frame) in [(0x0031_2d2b, false), (0x005d_4d49, true)] {
                    let brush = CreateSolidBrush(COLORREF(color));
                    if frame {
                        FrameRect(dc, &all, brush);
                    } else {
                        FillRect(dc, &all, brush);
                    }
                    let _ = DeleteObject(brush.into());
                }

                let font = CreateFontW(
                    -px(12.0),
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                let old_font = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0x00f5_f3f2));
                let mut text: Vec<u16> = self.title.encode_utf16().collect();
                let mut at = RECT {
                    left: px(34.0),
                    top: 0,
                    right: width - px(10.0),
                    bottom: height,
                };
                if !text.is_empty() {
                    DrawTextW(
                        dc,
                        &mut text,
                        &mut at,
                        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
                SelectObject(dc, old_font);
                let _ = DeleteObject(font.into());

                if let Some(icon) = &self.icon {
                    let pixels = std::slice::from_raw_parts_mut(
                        bits.cast::<u8>(),
                        width as usize * height as usize * 4,
                    );
                    let size = px(16.0);
                    draw_icon(pixels, width, icon, (px(11.0), (height - size) / 2), size);
                }

                if let Some((x, y)) = show {
                    if let Err(e) = UpdateLayeredWindow(
                        HWND(self.hwnd as *mut c_void),
                        None,
                        Some(&POINT { x, y }),
                        Some(&SIZE {
                            cx: width,
                            cy: height,
                        }),
                        Some(dc),
                        Some(&POINT { x: 0, y: 0 }),
                        COLORREF(0),
                        Some(&BLENDFUNCTION {
                            BlendOp: AC_SRC_OVER as u8,
                            BlendFlags: 0,
                            SourceConstantAlpha: 235,
                            AlphaFormat: 0,
                        }),
                        ULW_ALPHA,
                    ) {
                        eprintln!("drag preview: {e}");
                    }
                } else {
                    let bgra = std::slice::from_raw_parts(
                        bits.cast::<u8>(),
                        width as usize * height as usize * 4,
                    );
                    let rgba = bgra
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|p| [p[2], p[1], p[0], 255])
                        .collect();
                    picture = Some((width as u32, height as u32, rgba));
                }
                SelectObject(dc, old_bitmap);
                let _ = DeleteObject(bitmap.into());
            }
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
        }
        picture
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        // SAFETY: our own window, destroyed once.
        unsafe {
            let _ = DestroyWindow(HWND(self.hwnd as *mut c_void));
        }
    }
}

/// Blends an RGBA image, scaled to `size` pixels square, over the BGRA canvas at `at`.
fn draw_icon(
    canvas: &mut [u8],
    canvas_width: i32,
    icon: &SharedPixelBuffer<Rgba8Pixel>,
    at: (i32, i32),
    size: i32,
) {
    let (width, height) = (icon.width(), icon.height());
    if width == 0 || height == 0 || size <= 0 {
        return;
    }
    let source = icon.as_slice();
    for y in 0..size {
        for x in 0..size {
            let from_x = x as u32 * width / size as u32;
            let from_y = y as u32 * height / size as u32;
            let pixel = source[(from_y * width + from_x) as usize];
            let offset = (((at.1 + y) * canvas_width + at.0 + x) * 4) as usize;
            let Some(target) = canvas.get_mut(offset..offset + 3) else {
                continue;
            };
            let alpha = u32::from(pixel.a);
            for (channel, value) in target.iter_mut().zip([pixel.b, pixel.g, pixel.r]) {
                *channel = ((u32::from(value) * alpha + u32::from(*channel) * (255 - alpha)) / 255)
                    as u8;
            }
        }
    }
}
