//! Dark-themed Win32 GUI for installing, upgrading and uninstalling SimpleBrowser.

use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DT_CENTER, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_SINGLELINE,
    DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, EndPaint, FF_DONTCARE,
    FW_NORMAL, FW_SEMIBOLD, FillRect, GetMonitorInfoW, HDC, HFONT, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MoveToEx, LineTo,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, PROCESS_PER_MONITOR_DPI_AWARE,
    SetProcessDpiAwareness,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
    VK_RETURN, VK_SPACE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW,
    DrawIconEx, GWL_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    HICON, IDC_ARROW, IDC_HAND, IMAGE_ICON, LR_DEFAULTCOLOR, LoadCursorW, LoadImageW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL,
    SetCursor, SetWindowLongPtrW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WNDCLASSW,
    WS_CAPTION, WS_MINIMIZEBOX, WS_SYSMENU,
};
use windows_core::{BOOL, HSTRING, PCWSTR, w};

use crate::manifest::Manifest;
use crate::paths::Folders;
use crate::payload::Payload;
use crate::registry::Root;
use crate::{APP_EXE, APP_NAME, APP_VERSION, Error, exit, install, process, selfdelete, uninstall};

const WIN_W: i32 = 520;
const WIN_H: i32 = 340;

const WM_PROGRESS: u32 = WM_APP + 1;
const WM_WORKER_DONE: u32 = WM_APP + 2;
const WM_CLOSE_APP_DONE: u32 = WM_APP + 3;

// Palette matching crates/app/ui/theme.slint (0x00BBGGRR for Win32 COLORREF).
const COL_BG: COLORREF = rgb(0x1e, 0x1f, 0x22);
const COL_SURFACE: COLORREF = rgb(0x2b, 0x2d, 0x31);
const COL_SURFACE_HOVER: COLORREF = rgb(0x35, 0x38, 0x3f);
const COL_SURFACE_PRESS: COLORREF = rgb(0x3f, 0x43, 0x4c);
const COL_BORDER: COLORREF = rgb(0x3c, 0x40, 0x49);
const COL_BORDER_STRONG: COLORREF = rgb(0x52, 0x57, 0x64);
const COL_ACCENT: COLORREF = rgb(0xfb, 0x54, 0x2b);
const COL_ACCENT_HOVER: COLORREF = rgb(0xff, 0x69, 0x44);
const COL_ACCENT_PRESS: COLORREF = rgb(0xdc, 0x43, 0x1e);
const COL_TEXT_PRIMARY: COLORREF = rgb(0xf2, 0xf3, 0xf5);
const COL_TEXT_SECONDARY: COLORREF = rgb(0xb5, 0xba, 0xc1);
const COL_TEXT_MUTED: COLORREF = rgb(0x80, 0x84, 0x8e);
const COL_TRACK: COLORREF = rgb(0x2b, 0x2d, 0x31);

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlId {
    Checkbox,
    Primary,
    Secondary,
    Tertiary,
}

#[derive(Debug, Clone, Copy)]
struct ButtonSpec {
    id: ControlId,
    label: &'static str,
    primary: bool,
    rect: RECT,
}

#[derive(Debug, Clone, Copy)]
struct CheckboxSpec {
    label: &'static str,
    checked: bool,
    rect: RECT,
    box_rect: RECT,
}

#[derive(Debug, Clone)]
pub enum Mode {
    Install {
        dir: PathBuf,
        register: bool,
        upgrade: bool,
        desktop_default: bool,
        payload_path: PathBuf,
    },
    Uninstall {
        dir: PathBuf,
        no_register: bool,
        own_exe: PathBuf,
        user_data: PathBuf,
    },
    Fatal(Error),
}

enum Screen {
    Confirm,
    AppRunning { retry_note: bool },
    ClosingApp,
    Working { progress: u32, status: &'static str },
    Done,
    Error(Error),
}

enum WorkerOutcome {
    Ok,
    Err(Error),
}

struct State {
    mode: Mode,
    screen: Screen,
    checkbox_checked: bool,
    exit_code: i32,
    schedule_self_delete: bool,
    dpi: u32,
    hovered: Option<ControlId>,
    pressed: Option<ControlId>,
    tracking_mouse: bool,
    icon: HICON,
    outcome: Arc<Mutex<Option<WorkerOutcome>>>,
    close_ok: Arc<Mutex<Option<bool>>>,
    buttons: Vec<ButtonSpec>,
    checkbox: Option<CheckboxSpec>,
}

impl State {
    fn new(mode: Mode, dpi: u32, icon: HICON) -> Self {
        let (screen, checkbox_checked, exit_code) = match &mode {
            Mode::Install {
                desktop_default, ..
            } => (Screen::Confirm, *desktop_default, exit::CANCELLED),
            Mode::Uninstall { .. } => (Screen::Confirm, false, exit::CANCELLED),
            Mode::Fatal(err) => (
                Screen::Error(Error::new(err.code, err.message.clone())),
                false,
                err.code,
            ),
        };
        Self {
            mode,
            screen,
            checkbox_checked,
            exit_code,
            schedule_self_delete: false,
            dpi,
            hovered: None,
            pressed: None,
            tracking_mouse: false,
            icon,
            outcome: Arc::new(Mutex::new(None)),
            close_ok: Arc::new(Mutex::new(None)),
            buttons: Vec::new(),
            checkbox: None,
        }
    }

    fn scale(&self, px: i32) -> i32 {
        (px * self.dpi as i32 + 48) / 96
    }

    fn is_busy(&self) -> bool {
        matches!(self.screen, Screen::Working { .. } | Screen::ClosingApp)
    }

    fn target_dir(&self) -> Option<&Path> {
        match &self.mode {
            Mode::Install { dir, .. } | Mode::Uninstall { dir, .. } => Some(dir),
            Mode::Fatal(_) => None,
        }
    }

    fn heading(&self) -> &'static str {
        match (&self.mode, &self.screen) {
            (_, Screen::Error(_)) => "Något gick fel",
            (_, Screen::AppRunning { .. } | Screen::ClosingApp) => "SimpleBrowser körs",
            (Mode::Install { upgrade: true, .. }, Screen::Confirm) => "Uppdatera SimpleBrowser",
            (Mode::Install { upgrade: false, .. }, Screen::Confirm) => "Installera SimpleBrowser",
            (Mode::Install { upgrade: true, .. }, Screen::Working { .. }) => {
                "Uppdaterar SimpleBrowser..."
            }
            (Mode::Install { upgrade: false, .. }, Screen::Working { .. }) => {
                "Installerar SimpleBrowser..."
            }
            (Mode::Install { upgrade: true, .. }, Screen::Done) => "SimpleBrowser är uppdaterat",
            (Mode::Install { upgrade: false, .. }, Screen::Done) => "SimpleBrowser är installerat",
            (Mode::Uninstall { .. }, Screen::Confirm) => "Avinstallera SimpleBrowser",
            (Mode::Uninstall { .. }, Screen::Working { .. }) => "Avinstallerar SimpleBrowser...",
            (Mode::Uninstall { .. }, Screen::Done) => "SimpleBrowser har tagits bort",
            (Mode::Fatal(_), _) => "Något gick fel",
        }
    }

    fn body(&self) -> String {
        match (&self.mode, &self.screen) {
            (_, Screen::Error(err)) => err.message.clone(),
            (_, Screen::AppRunning { retry_note: false }) => {
                "SimpleBrowser behöver stängas innan installationen kan fortsätta. Dina flikar och uppgifter sparas."
                    .into()
            }
            (_, Screen::AppRunning { retry_note: true }) => {
                "SimpleBrowser körs fortfarande. Stäng webbläsarfönstret manuellt och försök igen."
                    .into()
            }
            (_, Screen::ClosingApp) => "Ber SimpleBrowser att stänga...".into(),
            (Mode::Install { upgrade: true, .. }, Screen::Confirm) => {
                "En ny version av SimpleBrowser installeras i befintlig mapp. Dina bokmärken, inställningar och flikar behålls."
                    .into()
            }
            (Mode::Install { upgrade: false, .. }, Screen::Confirm) => {
                "Installerar SimpleBrowser för ditt användarkonto utan administratörsrättigheter och lägger till en genväg i startmenyn."
                    .into()
            }
            (_, Screen::Working { status, .. }) => (*status).into(),
            (
                Mode::Install {
                    register: true, ..
                },
                Screen::Done,
            ) => "SimpleBrowser är klart att använda och finns i startmenyn. Du kan välja den som standardwebbläsare i Windows-inställningarna.".into(),
            (
                Mode::Install {
                    register: false, ..
                },
                Screen::Done,
            ) => "SimpleBrowser är klart att använda.".into(),
            (Mode::Uninstall { .. }, Screen::Confirm) => {
                "SimpleBrowser tas bort från datorn. Dina bokmärken, inställningar och din historik sparas om du inte kryssar i rutan nedan."
                    .into()
            }
            (Mode::Uninstall { .. }, Screen::Done) => {
                if self.checkbox_checked {
                    "SimpleBrowser och dina sparade användaruppgifter har tagits bort från datorn."
                        .into()
                } else {
                    "SimpleBrowser har tagits bort från datorn. Dina sparade uppgifter finns kvar."
                        .into()
                }
            }
            (Mode::Fatal(err), _) => err.message.clone(),
        }
    }

    fn rebuild_layout(&mut self, width: i32, height: i32) {
        self.buttons.clear();
        self.checkbox = None;

        let pad = self.scale(28);
        let btn_h = self.scale(34);
        let btn_gap = self.scale(10);
        let bottom_y = height - pad - btn_h;

        // Checkbox on confirm screen.
        if matches!(self.screen, Screen::Confirm) {
            let label = match &self.mode {
                Mode::Install { register: true, .. } => Some("Skapa genväg på skrivbordet"),
                Mode::Uninstall { .. } => {
                    Some("Ta även bort mina uppgifter (historik, bokmärken och inställningar)")
                }
                _ => None,
            };
            if let Some(label) = label {
                let y = bottom_y - self.scale(40);
                let box_sz = self.scale(18);
                let row_h = self.scale(24);
                let box_y = y + (row_h - box_sz) / 2;
                self.checkbox = Some(CheckboxSpec {
                    label,
                    checked: self.checkbox_checked,
                    rect: RECT {
                        left: pad,
                        top: y,
                        right: width - pad,
                        bottom: y + row_h,
                    },
                    box_rect: RECT {
                        left: pad,
                        top: box_y,
                        right: pad + box_sz,
                        bottom: box_y + box_sz,
                    },
                });
            }
        }

        // Bottom-row buttons laid out right-to-left.
        let specs: Vec<(ControlId, &'static str, bool, i32)> = match (&self.mode, &self.screen) {
            (Mode::Install { upgrade, .. }, Screen::Confirm) => vec![
                (
                    ControlId::Primary,
                    if *upgrade { "Uppdatera" } else { "Installera" },
                    true,
                    118,
                ),
                (ControlId::Secondary, "Avbryt", false, 92),
            ],
            (Mode::Uninstall { .. }, Screen::Confirm) => vec![
                (ControlId::Primary, "Avinstallera", true, 124),
                (ControlId::Secondary, "Avbryt", false, 92),
            ],
            (_, Screen::AppRunning { .. }) => vec![
                (
                    ControlId::Primary,
                    "Stäng SimpleBrowser och fortsätt",
                    true,
                    236,
                ),
                (ControlId::Secondary, "Avbryt", false, 92),
            ],
            (_, Screen::ClosingApp | Screen::Working { .. }) => Vec::new(),
            (Mode::Install { register, .. }, Screen::Done) => {
                let mut v = vec![(ControlId::Primary, "Starta SimpleBrowser", true, 168)];
                if *register {
                    v.push((ControlId::Tertiary, "Standardwebbläsare", false, 152));
                }
                v.push((ControlId::Secondary, "Stäng", false, 84));
                v
            }
            (Mode::Uninstall { .. }, Screen::Done) | (_, Screen::Error(_)) => {
                vec![(ControlId::Primary, "Stäng", true, 100)]
            }
            (Mode::Fatal(_), _) => vec![(ControlId::Primary, "Stäng", true, 100)],
        };

        let mut right = width - pad;
        for (id, label, primary, w_dip) in specs {
            let w = self.scale(w_dip);
            let left = right - w;
            self.buttons.push(ButtonSpec {
                id,
                label,
                primary,
                rect: RECT {
                    left,
                    top: bottom_y,
                    right,
                    bottom: bottom_y + btn_h,
                },
            });
            right = left - btn_gap;
        }
    }

    fn hit_test(&self, x: i32, y: i32) -> Option<ControlId> {
        if let Some(cb) = &self.checkbox
            && pt_in_rect(cb.rect, x, y)
        {
            return Some(ControlId::Checkbox);
        }
        for b in &self.buttons {
            if pt_in_rect(b.rect, x, y) {
                return Some(b.id);
            }
        }
        None
    }

    fn start_action(&mut self, hwnd: HWND) {
        let Some(dir) = self.target_dir().map(Path::to_path_buf) else {
            return;
        };
        if !process::running_from(&dir).is_empty() {
            self.screen = Screen::AppRunning { retry_note: false };
            self.refresh(hwnd);
            return;
        }
        self.spawn_worker(hwnd);
    }

    fn try_close_app(&mut self, hwnd: HWND) {
        let Some(dir) = self.target_dir().map(Path::to_path_buf) else {
            return;
        };
        self.screen = Screen::ClosingApp;
        self.refresh(hwnd);
        let slot = Arc::clone(&self.close_ok);
        let raw_hwnd = hwnd.0 as usize;
        thread::spawn(move || {
            let running = process::running_from(&dir);
            let closed = running.is_empty() || process::close(&running, Duration::from_secs(10));
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(closed);
            }
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(raw_hwnd as *mut c_void)),
                    WM_CLOSE_APP_DONE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        });
    }

    fn spawn_worker(&mut self, hwnd: HWND) {
        let raw_hwnd = hwnd.0 as usize;
        let outcome = Arc::clone(&self.outcome);
        match &self.mode {
            Mode::Install {
                dir,
                register,
                payload_path,
                ..
            } => {
                let dir = dir.clone();
                let register = *register;
                let desktop = self.checkbox_checked;
                let payload_path = payload_path.clone();
                self.screen = Screen::Working {
                    progress: 0,
                    status: "Packar upp och verifierar filer...",
                };
                self.refresh(hwnd);
                thread::spawn(move || {
                    let res = (|| -> crate::Result<()> {
                        let payload = Payload::open(&payload_path)?.ok_or_else(|| {
                            Error::new(
                                exit::BAD_PAYLOAD,
                                "Installationsfilen saknar programfiler.",
                            )
                        })?;
                        let plan = install::Plan {
                            dir,
                            register,
                            desktop,
                        };
                        let root = Root::current_user();
                        let mut last = u32::MAX;
                        install::install(&plan, &payload, &root, &mut |pct| {
                            if pct != last {
                                last = pct;
                                let _ = unsafe {
                                    PostMessageW(
                                        Some(HWND(raw_hwnd as *mut c_void)),
                                        WM_PROGRESS,
                                        WPARAM(pct as usize),
                                        LPARAM(0),
                                    )
                                };
                            }
                        })
                    })();
                    if let Ok(mut g) = outcome.lock() {
                        *g = Some(match res {
                            Ok(()) => WorkerOutcome::Ok,
                            Err(e) => WorkerOutcome::Err(e),
                        });
                    }
                    let _ = unsafe {
                        PostMessageW(
                            Some(HWND(raw_hwnd as *mut c_void)),
                            WM_WORKER_DONE,
                            WPARAM(0),
                            LPARAM(0),
                        )
                    };
                });
            }
            Mode::Uninstall {
                dir,
                no_register,
                own_exe,
                user_data,
            } => {
                let dir = dir.clone();
                let no_register = *no_register;
                let own_exe = own_exe.clone();
                let delete_data = self.checkbox_checked.then(|| user_data.clone());
                self.screen = Screen::Working {
                    progress: 35,
                    status: "Tar bort filer och genvägar...",
                };
                self.refresh(hwnd);
                thread::spawn(move || {
                    let res = (|| -> crate::Result<()> {
                        let folders = Folders::current()?;
                        let root = Root::current_user();
                        let plan = uninstall::Plan {
                            dir,
                            no_register,
                            delete_data,
                        };
                        uninstall::uninstall(&plan, &own_exe, &root, &folders)
                    })();
                    if let Ok(mut g) = outcome.lock() {
                        *g = Some(match res {
                            Ok(()) => WorkerOutcome::Ok,
                            Err(e) => WorkerOutcome::Err(e),
                        });
                    }
                    let _ = unsafe {
                        PostMessageW(
                            Some(HWND(raw_hwnd as *mut c_void)),
                            WM_WORKER_DONE,
                            WPARAM(0),
                            LPARAM(0),
                        )
                    };
                });
            }
            Mode::Fatal(_) => {}
        }
    }

    fn activate(&mut self, hwnd: HWND, id: ControlId) {
        match id {
            ControlId::Checkbox => {
                self.checkbox_checked = !self.checkbox_checked;
                self.refresh(hwnd);
            }
            ControlId::Primary => match &self.screen {
                Screen::Confirm => self.start_action(hwnd),
                Screen::AppRunning { .. } => self.try_close_app(hwnd),
                Screen::Done => {
                    if let Mode::Install { dir, .. } = &self.mode {
                        let _ = Command::new(dir.join(APP_EXE)).current_dir(dir).spawn();
                    }
                    self.exit_code = exit::OK;
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                Screen::Error(err) => {
                    self.exit_code = err.code;
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                Screen::ClosingApp | Screen::Working { .. } => {}
            },
            ControlId::Secondary => {
                if matches!(self.screen, Screen::Done) {
                    self.exit_code = exit::OK;
                } else {
                    self.exit_code = exit::CANCELLED;
                }
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            ControlId::Tertiary => {
                // Opens Windows' Default Apps page without attempting to hijack defaults.
                unsafe {
                    ShellExecuteW(
                        Some(hwnd),
                        w!("open"),
                        w!("ms-settings:defaultapps"),
                        None,
                        None,
                        SW_SHOWNORMAL,
                    );
                }
            }
        }
    }

    fn refresh(&mut self, hwnd: HWND) {
        let mut rc = RECT::default();
        let _ = unsafe { GetClientRect(hwnd, &mut rc) };
        self.rebuild_layout(rc.right - rc.left, rc.bottom - rc.top);
        let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
    }
}

pub struct RunResult {
    pub exit_code: i32,
    pub schedule_self_delete: Option<PathBuf>,
}

/// Shows the setup window and runs its message loop until closed.
pub fn run(mode: Mode) -> RunResult {
    let _ = unsafe { SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE) };

    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .map(Into::into)
        .unwrap_or_default();

    let class_name = w!("SimpleBrowserSetupWindow");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        lpszClassName: class_name,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        ..Default::default()
    };
    unsafe { RegisterClassW(&wc) };

    let icon = load_icon(hinst, 48);
    let title = match &mode {
        Mode::Uninstall { .. } => HSTRING::from(format!("{APP_NAME} – Avinstallation")),
        _ => HSTRING::from(format!("{APP_NAME} – Installation")),
    };

    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let initial_dpi = 96u32;
    let mut state = Box::new(State::new(mode, initial_dpi, icon));
    let state_ptr: *mut State = &mut *state;

    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_name,
            &title,
            style,
            0,
            0,
            WIN_W,
            WIN_H,
            None,
            None,
            Some(hinst),
            Some(state_ptr as *const c_void),
        )
    };
    let Ok(hwnd) = hwnd else {
        destroy_icon(icon);
        return RunResult {
            exit_code: exit::FAILED,
            schedule_self_delete: None,
        };
    };

    // Enable dark title bar on Windows 10/11.
    let dark = BOOL(1);
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &raw const dark as *const c_void,
            size_of::<BOOL>() as u32,
        )
    };

    // Set window icon for taskbar and title bar.
    let small_icon = load_icon(hinst, 16);
    if !icon.is_invalid() {
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::WM_SETICON,
                Some(WPARAM(windows::Win32::UI::WindowsAndMessaging::ICON_BIG as usize)),
                Some(LPARAM(icon.0 as isize)),
            )
        };
    }
    if !small_icon.is_invalid() {
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::WM_SETICON,
                Some(WPARAM(windows::Win32::UI::WindowsAndMessaging::ICON_SMALL as usize)),
                Some(LPARAM(small_icon.0 as isize)),
            )
        };
    }

    // Resize for actual monitor DPI and position cleanly.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    state.dpi = dpi;
    let (win_w, win_h) = window_size_for_client(WIN_W, WIN_H, style, dpi);
    let (pos_x, pos_y) = choose_window_pos(win_w, win_h);
    let _ = unsafe {
        windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            pos_x,
            pos_y,
            win_w,
            win_h,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        )
    };
    state.refresh(hwnd);

    let no_activate = std::env::var("SIMPLEBROWSER_NO_ACTIVATE").as_deref() == Ok("1");
    let _ = unsafe {
        ShowWindow(
            hwnd,
            if no_activate {
                SW_SHOWNOACTIVATE
            } else {
                SW_SHOWNORMAL
            },
        )
    };

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }

    destroy_icon(icon);
    destroy_icon(small_icon);

    let schedule_self_delete = if state.schedule_self_delete {
        match &state.mode {
            Mode::Uninstall { dir, own_exe, .. } if uninstall::runs_from(own_exe, dir) => {
                Some(dir.clone())
            }
            _ => None,
        }
    } else {
        None
    };

    if let Some(dir) = &schedule_self_delete {
        let _ = selfdelete::schedule(dir);
    }

    RunResult {
        exit_code: state.exit_code,
        schedule_self_delete,
    }
}

/// Checks whether a folder already holds a SimpleBrowser installation.
pub fn is_upgrade(dir: &Path) -> Option<Manifest> {
    Manifest::read(dir)
}

fn load_icon(hinst: HINSTANCE, size: i32) -> HICON {
    unsafe {
        LoadImageW(
            Some(hinst),
            PCWSTR(std::ptr::without_provenance::<u16>(1)),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
    }
    .map(|h| HICON(h.0))
    .unwrap_or_default()
}

fn destroy_icon(icon: HICON) {
    if !icon.is_invalid() {
        let _ = unsafe { DestroyIcon(icon) };
    }
}

fn window_size_for_client(
    logical_w: i32,
    logical_h: i32,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
    dpi: u32,
) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: (logical_w * dpi as i32 + 48) / 96,
        bottom: (logical_h * dpi as i32 + 48) / 96,
    };
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rc, style, false, WINDOW_EX_STYLE(0), dpi) };
    (rc.right - rc.left, rc.bottom - rc.top)
}

fn choose_window_pos(win_w: i32, win_h: i32) -> (i32, i32) {
    if let Ok(raw) = std::env::var("SIMPLEBROWSER_WINDOW_POS")
        && let Some((x, y)) = raw.split_once(',')
        && let (Ok(x), Ok(y)) = (x.trim().parse::<i32>(), y.trim().parse::<i32>())
    {
        return (x, y);
    }
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let mon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(mon, &mut info) }.as_bool() {
        let work = info.rcWork;
        let x = work.left + ((work.right - work.left) - win_w) / 2;
        let y = work.top + ((work.bottom - work.top) - win_h) / 2;
        return (x, y);
    }
    (200, 200)
}

fn pt_in_rect(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn cursor_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_NCCREATE {
        let cs = unsafe {
            &*(lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW)
        };
        unsafe { SetWindowLongPtrW(hwnd, GWL_USERDATA, cs.lpCreateParams as isize) };
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }

    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWL_USERDATA) } as *mut State;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd, state);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if !state.tracking_mouse {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = unsafe { TrackMouseEvent(&mut tme) };
                state.tracking_mouse = true;
            }
            let (x, y) = cursor_xy(lparam);
            let hit = state.hit_test(x, y);
            if hit != state.hovered {
                state.hovered = hit;
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse = false;
            if state.hovered.is_some() {
                state.hovered = None;
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if state.hovered.is_some()
                && let Ok(hand) = unsafe { LoadCursorW(None, IDC_HAND) }
            {
                unsafe { SetCursor(Some(hand)) };
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_LBUTTONDOWN => {
            let (x, y) = cursor_xy(lparam);
            state.pressed = state.hit_test(x, y);
            if state.pressed.is_some() {
                unsafe { SetCapture(hwnd) };
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let pressed = state.pressed.take();
            let _ = unsafe { ReleaseCapture() };
            let (x, y) = cursor_xy(lparam);
            let hit = state.hit_test(x, y);
            state.hovered = hit;
            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            if let Some(id) = pressed
                && Some(id) == hit
            {
                state.activate(hwnd, id);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 && !state.is_busy() {
                if state.buttons.iter().any(|b| b.id == ControlId::Primary) {
                    state.activate(hwnd, ControlId::Primary);
                }
            } else if vk == VK_ESCAPE.0 && !state.is_busy() {
                if state.buttons.iter().any(|b| b.id == ControlId::Secondary) {
                    state.activate(hwnd, ControlId::Secondary);
                } else if state.buttons.iter().any(|b| b.id == ControlId::Primary) {
                    state.activate(hwnd, ControlId::Primary);
                }
            } else if vk == VK_SPACE.0 && state.checkbox.is_some() {
                state.activate(hwnd, ControlId::Checkbox);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xffff) as u32;
            state.dpi = new_dpi.max(96);
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            let _ = unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
                )
            };
            state.refresh(hwnd);
            LRESULT(0)
        }
        WM_PROGRESS => {
            if let Screen::Working { progress, .. } = &mut state.screen {
                *progress = (wparam.0 as u32).min(100);
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            }
            LRESULT(0)
        }
        WM_CLOSE_APP_DONE => {
            let closed = state
                .close_ok
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .unwrap_or(false);
            if closed {
                state.spawn_worker(hwnd);
            } else {
                state.screen = Screen::AppRunning { retry_note: true };
                state.refresh(hwnd);
            }
            LRESULT(0)
        }
        WM_WORKER_DONE => {
            let result = state.outcome.lock().ok().and_then(|mut g| g.take());
            match result {
                Some(WorkerOutcome::Ok) => {
                    state.exit_code = exit::OK;
                    if matches!(state.mode, Mode::Uninstall { .. }) {
                        state.schedule_self_delete = true;
                    }
                    state.screen = Screen::Done;
                }
                Some(WorkerOutcome::Err(err)) => {
                    state.exit_code = err.code;
                    state.screen = Screen::Error(err);
                }
                None => {
                    state.exit_code = exit::FAILED;
                    state.screen = Screen::Error(Error::failed("Okänt fel under arbetet."));
                }
            }
            state.refresh(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            if state.is_busy() {
                return LRESULT(0);
            }
            if matches!(state.screen, Screen::Done) {
                state.exit_code = exit::OK;
            }
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_font(height_px: i32, semibold: bool) -> HFONT {
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            if semibold { FW_SEMIBOLD.0 } else { FW_NORMAL.0 } as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            w!("Segoe UI"),
        )
    }
}

fn fill_round_rect(hdc: HDC, r: RECT, radius: i32, fill: COLORREF, border: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_brush = SelectObject(hdc, brush.into());
        let old_pen = SelectObject(hdc, pen.into());
        let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(pen.into());
    }
}

fn draw_text(hdc: HDC, font: HFONT, color: COLORREF, text: &str, mut r: RECT, flags: u32) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, color);
        let _ = DrawTextW(
            hdc,
            &mut wide,
            &mut r,
            windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(flags),
        );
        SelectObject(hdc, old);
    }
}

fn paint(hwnd: HWND, state: &State) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    unsafe {
        let mem = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp.into());
        SetBkMode(mem, TRANSPARENT);

        // Background.
        let bg = CreateSolidBrush(COL_BG);
        let _ = FillRect(mem, &rc, bg);
        let _ = DeleteObject(bg.into());

        let f_title = create_font(state.scale(21), true);
        let f_sub = create_font(state.scale(13), false);
        let f_body = create_font(state.scale(14), false);
        let f_btn = create_font(state.scale(14), true);

        let pad = state.scale(28);
        let icon_sz = state.scale(44);

        // Header: icon + title + version subtitle.
        if !state.icon.is_invalid() {
            let _ = DrawIconEx(
                mem,
                pad,
                pad,
                state.icon,
                icon_sz,
                icon_sz,
                0,
                None,
                DI_NORMAL,
            );
        }
        let text_left = if state.icon.is_invalid() {
            pad
        } else {
            pad + icon_sz + state.scale(14)
        };
        draw_text(
            mem,
            f_title,
            COL_TEXT_PRIMARY,
            state.heading(),
            RECT {
                left: text_left,
                top: pad - state.scale(1),
                right: w - pad,
                bottom: pad + state.scale(28),
            },
            (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX).0,
        );
        let subtitle = format!("{APP_NAME} {APP_VERSION}");
        draw_text(
            mem,
            f_sub,
            COL_TEXT_MUTED,
            &subtitle,
            RECT {
                left: text_left,
                top: pad + state.scale(27),
                right: w - pad,
                bottom: pad + state.scale(48),
            },
            (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX).0,
        );

        // Body text.
        let body_top = pad + icon_sz + state.scale(20);
        let body = state.body();
        draw_text(
            mem,
            f_body,
            COL_TEXT_SECONDARY,
            &body,
            RECT {
                left: pad,
                top: body_top,
                right: w - pad,
                bottom: body_top + state.scale(76),
            },
            (DT_LEFT | DT_WORDBREAK | DT_NOPREFIX).0,
        );

        // Middle area: folder card on Confirm, progress bar on Working / ClosingApp.
        match &state.screen {
            Screen::Confirm => {
                if let Some(dir) = state.target_dir() {
                    let card_top = body_top + state.scale(68);
                    let card_rect = RECT {
                        left: pad,
                        top: card_top,
                        right: w - pad,
                        bottom: card_top + state.scale(54),
                    };
                    fill_round_rect(mem, card_rect, state.scale(8), COL_SURFACE, COL_BORDER);
                    draw_text(
                        mem,
                        f_sub,
                        COL_TEXT_MUTED,
                        "Mapp",
                        RECT {
                            left: card_rect.left + state.scale(14),
                            top: card_rect.top + state.scale(8),
                            right: card_rect.right - state.scale(14),
                            bottom: card_rect.top + state.scale(26),
                        },
                        (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX).0,
                    );
                    draw_text(
                        mem,
                        f_body,
                        COL_TEXT_PRIMARY,
                        &dir.to_string_lossy(),
                        RECT {
                            left: card_rect.left + state.scale(14),
                            top: card_rect.top + state.scale(26),
                            right: card_rect.right - state.scale(14),
                            bottom: card_rect.bottom - state.scale(8),
                        },
                        (DT_LEFT | DT_SINGLELINE | DT_PATH_ELLIPSIS | DT_NOPREFIX).0,
                    );
                }
            }
            Screen::Working { progress, .. } => {
                let bar_top = body_top + state.scale(48);
                let bar_h = state.scale(10);
                let track = RECT {
                    left: pad,
                    top: bar_top,
                    right: w - pad,
                    bottom: bar_top + bar_h,
                };
                fill_round_rect(mem, track, bar_h, COL_TRACK, COL_BORDER);
                let pct = (*progress).min(100) as i32;
                let fill_w = ((track.right - track.left) * pct) / 100;
                if fill_w > 0 {
                    let fill = RECT {
                        left: track.left,
                        top: track.top,
                        right: (track.left + fill_w).max(track.left + bar_h).min(track.right),
                        bottom: track.bottom,
                    };
                    fill_round_rect(mem, fill, bar_h, COL_ACCENT, COL_ACCENT);
                }
                let pct_text = format!("{pct} %");
                draw_text(
                    mem,
                    f_sub,
                    COL_TEXT_MUTED,
                    &pct_text,
                    RECT {
                        left: pad,
                        top: bar_top + bar_h + state.scale(10),
                        right: w - pad,
                        bottom: bar_top + bar_h + state.scale(30),
                    },
                    (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX).0,
                );
            }
            Screen::ClosingApp => {
                let bar_top = body_top + state.scale(48);
                let bar_h = state.scale(10);
                let track = RECT {
                    left: pad,
                    top: bar_top,
                    right: w - pad,
                    bottom: bar_top + bar_h,
                };
                fill_round_rect(mem, track, bar_h, COL_TRACK, COL_BORDER);
            }
            _ => {}
        }

        // Checkbox.
        if let Some(cb) = &state.checkbox {
            let hovered = state.hovered == Some(ControlId::Checkbox);
            let fill = if cb.checked {
                if hovered { COL_ACCENT_HOVER } else { COL_ACCENT }
            } else if hovered {
                COL_SURFACE_HOVER
            } else {
                COL_SURFACE
            };
            let border = if cb.checked {
                fill
            } else if hovered {
                COL_BORDER_STRONG
            } else {
                COL_BORDER
            };
            fill_round_rect(mem, cb.box_rect, state.scale(4), fill, border);
            if cb.checked {
                // Crisp white checkmark inside the box.
                let pen = CreatePen(PS_SOLID, state.scale(2).max(2), COL_TEXT_PRIMARY);
                let old_pen = SelectObject(mem, pen.into());
                let bx = cb.box_rect.left;
                let by = cb.box_rect.top;
                let bs = cb.box_rect.right - cb.box_rect.left;
                let _ = MoveToEx(mem, bx + bs * 24 / 100, by + bs * 52 / 100, None);
                let _ = LineTo(mem, bx + bs * 44 / 100, by + bs * 72 / 100);
                let _ = LineTo(mem, bx + bs * 78 / 100, by + bs * 30 / 100);
                SelectObject(mem, old_pen);
                let _ = DeleteObject(pen.into());
            }
            draw_text(
                mem,
                f_sub,
                COL_TEXT_PRIMARY,
                cb.label,
                RECT {
                    left: cb.box_rect.right + state.scale(10),
                    top: cb.rect.top,
                    right: cb.rect.right,
                    bottom: cb.rect.bottom,
                },
                (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
            );
        }

        // Buttons.
        for btn in &state.buttons {
            let hovered = state.hovered == Some(btn.id);
            let pressed = state.pressed == Some(btn.id) && hovered;
            let (fill, border) = if btn.primary {
                let c = if pressed {
                    COL_ACCENT_PRESS
                } else if hovered {
                    COL_ACCENT_HOVER
                } else {
                    COL_ACCENT
                };
                (c, c)
            } else {
                let f = if pressed {
                    COL_SURFACE_PRESS
                } else if hovered {
                    COL_SURFACE_HOVER
                } else {
                    COL_SURFACE
                };
                let b = if hovered {
                    COL_BORDER_STRONG
                } else {
                    COL_BORDER
                };
                (f, b)
            };
            fill_round_rect(mem, btn.rect, state.scale(7), fill, border);
            draw_text(
                mem,
                f_btn,
                COL_TEXT_PRIMARY,
                btn.label,
                btn.rect,
                (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
            );
        }

        let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);

        let _ = DeleteObject(f_title.into());
        let _ = DeleteObject(f_sub.into());
        let _ = DeleteObject(f_body.into());
        let _ = DeleteObject(f_btn.into());
        SelectObject(mem, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
    }

    let _ = unsafe { EndPaint(hwnd, &ps) };
}
