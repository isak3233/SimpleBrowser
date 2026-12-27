//! Dragging a tab with the mouse: feeds [`crate::tab_drag`] with the pointer and the strips,
//! and carries out what it says. Nothing exists (timer, window, memory) while no tab is held.

use super::*;
use crate::drag_preview::{self, Preview};
use crate::script::DragEnd;
use crate::tab_drag::{self, Action, Drag, Outcome, Phase, Point, Rect, Strip};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetCursorPos, GetSystemMetrics, GetTopWindow,
    GetWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect, HWND_TOP, IsIconic,
    IsWindowVisible, SM_SWAPBUTTON, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos,
    WINDOWPLACEMENT, WS_EX_TRANSPARENT, WindowFromPoint,
};

/// `tab-drag-state` in `tab_strip.slint`.
const STRIP_NORMAL: i32 = 0;
const STRIP_LOOSE: i32 = 1;
const STRIP_CALLED_OFF: i32 = 2;

const TICK: Duration = Duration::from_millis(16);

pub(super) struct DragSession {
    drag: Drag,
    source: WindowId,
    tab_id: i32,
    /// The real button is held: the pointer and the keys are read from the system. Not so for
    /// scripts and posted messages, which must not depend on what the user's mouse is doing.
    real: bool,
    /// Fed by a script: pointer messages are left alone, and nothing else reorders the strip.
    scripted: bool,
    /// Where in the tab it was taken, logical px.
    grab: (f64, f64),
    preview: Option<Preview>,
    /// The window follows the pointer itself: it has no other tab to leave behind.
    window_move: Option<WindowMove>,
    /// The window's only tab.
    only_tab: bool,
    /// Ticks in a row that found the button up without a release message.
    released_ticks: u8,
    _timer: Timer,
}

/// The window of a dragged only tab, as it was before it started to follow the pointer.
#[derive(Clone, Copy)]
struct WindowMove {
    hwnd: isize,
    original: RECT,
    was_maximized: bool,
    /// From the window's top left corner to the pointer, logical px.
    offset: (f64, f64),
}

impl WindowMove {
    /// Takes hold of the window at `press`; a maximized one gets its restored size first.
    fn begin(hwnd: isize, press: Point, scale: f64, no_activate: bool) -> Self {
        let handle = HWND(hwnd as *mut std::ffi::c_void);
        let mut original = RECT::default();
        // SAFETY: valid out pointer.
        let _ = unsafe { GetWindowRect(handle, &mut original) };
        let offset = (
            f64::from(press.x - original.left) / scale,
            f64::from(press.y - original.top) / scale,
        );
        let was_maximized = window_ops::is_maximized(hwnd);
        if was_maximized {
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // SAFETY: valid pointer to a structure of the stated length.
            unsafe {
                if GetWindowPlacement(handle, &mut placement).is_ok() {
                    placement.showCmd = if no_activate {
                        SW_SHOWNOACTIVATE.0 as u32
                    } else {
                        SW_SHOWNORMAL.0 as u32
                    };
                    let _ = SetWindowPlacement(handle, &placement);
                }
            }
        }
        Self {
            hwnd,
            original,
            was_maximized,
            offset,
        }
    }

    fn follow(&self, at: Point) {
        let scale = f64::from(drag_preview::dpi_at(at)) / 96.0;
        let x = at.x - (self.offset.0 * scale).round() as i32;
        let y = at.y - (self.offset.1 * scale).round() as i32;
        self.place(x, y);
    }

    fn put_back(&self) {
        if self.was_maximized {
            window_ops::toggle_maximize(self.hwnd);
        } else {
            self.place(self.original.left, self.original.top);
        }
    }

    fn place(&self, x: i32, y: i32) {
        // SAFETY: a window of ours.
        unsafe {
            let _ = SetWindowPos(
                HWND(self.hwnd as *mut std::ffi::c_void),
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// Puts a window of ours above the others without giving it the focus.
fn raise(hwnd: isize) {
    // SAFETY: a window of ours.
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut std::ffi::c_void),
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// The topmost window at `at` when `skip` is not there: what `WindowFromPoint` would give if the
/// dragged window were not under the pointer.
fn window_below(at: Point, skip: isize) -> Option<isize> {
    // SAFETY: plain queries while walking the z-order; a window that goes away ends the walk.
    unsafe {
        let mut next = GetTopWindow(None).ok();
        while let Some(window) = next {
            let mut rect = RECT::default();
            let mut cloaked = 0u32;
            if window.0 as isize != skip
                && IsWindowVisible(window).as_bool()
                && !IsIconic(window).as_bool()
                && GetWindowLongPtrW(window, GWL_EXSTYLE) & WS_EX_TRANSPARENT.0 as isize == 0
                && GetWindowRect(window, &mut rect).is_ok()
                && (rect.left..rect.right).contains(&at.x)
                && (rect.top..rect.bottom).contains(&at.y)
                && (DwmGetWindowAttribute(
                    window,
                    DWMWA_CLOAKED,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                )
                .is_err()
                    || cloaked == 0)
            {
                return Some(window.0 as isize);
            }
            next = GetWindow(window, GW_HWNDNEXT).ok();
        }
    }
    None
}

fn key_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: plain query.
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

fn primary_button_down() -> bool {
    // SAFETY: plain queries.
    unsafe {
        let key = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        GetAsyncKeyState(i32::from(key.0)) < 0
    }
}

fn cursor_position() -> Option<Point> {
    let mut at = POINT::default();
    // SAFETY: valid out pointer.
    unsafe { GetCursorPos(&mut at) }.ok()?;
    Some(Point { x: at.x, y: at.y })
}

fn client_to_screen(hwnd: isize, x: i32, y: i32) -> Point {
    let mut at = POINT { x, y };
    // SAFETY: valid in and out pointer.
    unsafe {
        let _ = ClientToScreen(HWND(hwnd as *mut std::ffi::c_void), &mut at);
    }
    Point { x: at.x, y: at.y }
}

impl AppController {
    /// This window's tab strip on the screen; none in fullscreen.
    fn strip(&self) -> Option<Strip> {
        if self.fullscreen.borrow().is_active() {
            return None;
        }
        let hwnd = self.parent_hwnd.get()?;
        let ui = self.ui.upgrade()?;
        let scale = f64::from(ui.window().scale_factor()).max(0.5);
        let origin = client_to_screen(hwnd, 0, 0);
        let (width, _) = window_ops::client_size(hwnd);
        let height = (f64::from(ui.get_tab_strip_height()) * scale).round() as i32;
        Some(Strip {
            window: self.window_id,
            rect: Rect {
                left: origin.x,
                top: origin.y,
                right: origin.x + width,
                bottom: origin.y + height,
            },
            tabs_left: f64::from(origin.x) + f64::from(ui.get_tabs_area_left()) * scale,
            tab_width: f64::from(ui.get_tab_slot_width()) * scale,
            tab_count: self.tabs.borrow().tabs().len(),
            scale,
        })
    }

    /// The pointer moved over (or, while a button is held, outside) this window.
    pub fn on_pointer_moved(self: &Rc<Self>, x: f64, y: f64) {
        self.pointer.set((x.round() as i32, y.round() as i32));
        let real = match self.shared.drag.borrow().as_ref() {
            Some(session) if session.source == self.window_id && !session.scripted => {
                session.real
            }
            _ => return,
        };
        let at = if real {
            cursor_position()
        } else {
            self.parent_hwnd
                .get()
                .map(|hwnd| client_to_screen(hwnd, x.round() as i32, y.round() as i32))
        };
        if let Some(at) = at {
            self.shared.drag_move(at);
        }
    }

    /// The left button went down on a tab.
    pub fn on_tab_pressed(self: &Rc<Self>, tab_id: i32) {
        let Some(hwnd) = self.parent_hwnd.get() else {
            return;
        };
        let (x, y) = self.pointer.get();
        let press = client_to_screen(hwnd, x, y);
        self.shared
            .start_drag(self, tab_id, press, primary_button_down());
    }

    /// The left button came up. The strip still has to see the release itself, so what it
    /// leads to happens afterwards.
    pub fn on_pointer_released(self: &Rc<Self>) {
        let ours = self
            .shared
            .drag
            .borrow()
            .as_ref()
            .is_some_and(|session| session.source == self.window_id);
        if ours && let Some(drop) = self.shared.take_drop() {
            let shared = Rc::downgrade(&self.shared);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(shared) = shared.upgrade() {
                    shared.carry_out(drop);
                }
            });
        }
    }

    /// Calls off a tab drag of this window. False if there was none.
    pub fn cancel_tab_drag(self: &Rc<Self>) -> bool {
        let ours = self
            .shared
            .drag
            .borrow()
            .as_ref()
            .is_some_and(|session| session.source == self.window_id);
        if ours {
            self.shared.cancel_drag();
        }
        ours
    }
}

/// What a finished drag asks for.
pub(super) struct PendingDrop {
    tab_id: i32,
    outcome: Outcome,
    grab: (f64, f64),
    scripted: bool,
}

impl SharedApp {
    /// `tabdrag` in a test script: the same as the mouse does, in steps, to a screen position.
    pub(super) fn script_drag(self: &Rc<Self>, tab_id: i32, x: i32, y: i32, end: DragEnd) {
        let held = self.drag.borrow().as_ref().is_some_and(|s| s.tab_id == tab_id);
        if !held {
            let Some(source) = self.window_owning_tab(tab_id) else {
                return;
            };
            let Some(strip) = source.strip() else {
                return;
            };
            let index = source
                .tabs
                .borrow()
                .tabs()
                .iter()
                .position(|t| t.id == tab_id)
                .unwrap_or(0);
            let press = Point {
                x: (strip.tabs_left + index as f64 * strip.tab_width + 40.0 * strip.scale) as i32,
                y: (strip.rect.top + strip.rect.bottom) / 2,
            };
            self.start_drag(&source, tab_id, press, false);
            if let Some(session) = self.drag.borrow_mut().as_mut() {
                session.scripted = true;
            }
        }
        let Some(from) = self.drag.borrow().as_ref().map(|s| s.drag.last()) else {
            return;
        };
        for step in 1..=8 {
            self.drag_move(Point {
                x: from.x + (x - from.x) * step / 8,
                y: from.y + (y - from.y) * step / 8,
            });
        }
        let phase = self.drag.borrow().as_ref().map(|s| s.drag.phase());
        memory::log_ram_line(&format!("[script] tabdrag {tab_id} at {x},{y}: {phase:?}"));
        match end {
            DragEnd::Hold => {}
            DragEnd::Esc => self.cancel_drag(),
            DragEnd::Drop => {
                if let Some(drop) = self.take_drop() {
                    self.carry_out(drop);
                }
            }
        }
    }

    /// `dragshot` in a test script.
    pub(super) fn save_drag_preview(&self, path: &Path) -> Result<(), String> {
        let (width, height, pixels) = self
            .drag
            .borrow()
            .as_ref()
            .and_then(|s| s.preview.as_ref().and_then(Preview::picture))
            .ok_or("no preview")?;
        let file = fs::File::create(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&pixels))
            .map_err(|e| e.to_string())
    }

    fn start_drag(self: &Rc<Self>, source: &Rc<AppController>, tab_id: i32, press: Point, real: bool) {
        self.cancel_drag();
        let Some(strip) = source.strip() else {
            return;
        };
        let (index, count) = {
            let tabs = source.tabs.borrow();
            let index = tabs.tabs().iter().position(|t| t.id == tab_id);
            (index, tabs.tabs().len())
        };
        let Some(index) = index else {
            return;
        };
        let grab = (
            (f64::from(press.x) - strip.tabs_left - index as f64 * strip.tab_width) / strip.scale,
            f64::from(press.y - strip.rect.top) / strip.scale,
        );
        let timer = Timer::default();
        if real {
            let shared = Rc::downgrade(self);
            timer.start(TimerMode::Repeated, TICK, move || {
                if let Some(shared) = shared.upgrade() {
                    shared.drag_tick();
                }
            });
        }
        *self.drag.borrow_mut() = Some(Box::new(DragSession {
            drag: Drag::new(press, index, count == 1),
            source: source.window_id,
            tab_id,
            real,
            scripted: false,
            grab,
            preview: None,
            window_move: None,
            only_tab: count == 1,
            released_ticks: 0,
            _timer: timer,
        }));
    }

    /// The window the dragged tab is in, as long as both still exist.
    fn drag_source(&self) -> Option<(Rc<AppController>, i32)> {
        let (source, tab_id) = self
            .drag
            .borrow()
            .as_ref()
            .map(|session| (session.source, session.tab_id))?;
        let source = self.window_by_id(source)?;
        let alive = !source.closing.get() && source.tabs.borrow().get(tab_id).is_some();
        alive.then_some((source, tab_id))
    }

    fn drag_tick(self: &Rc<Self>) {
        let Some((source, _)) = self.drag_source() else {
            self.cancel_drag();
            return;
        };
        // The focus may be in a web page, so the key messages may never reach us.
        if key_down(VK_ESCAPE) {
            self.cancel_drag();
            return;
        }
        if !primary_button_down() {
            // The release message is normally first; this catches one that never comes.
            let lost = self.drag.borrow_mut().as_mut().is_some_and(|session| {
                session.released_ticks += 1;
                session.released_ticks > 3
            });
            if lost {
                source.on_pointer_released();
            }
            return;
        }
        // SAFETY: plain query of this thread's capture.
        let captured = unsafe { GetCapture() };
        if Some(captured.0 as isize) != source.parent_hwnd.get() {
            self.cancel_drag();
            return;
        }
        if let Some(at) = cursor_position() {
            self.drag_move(at);
        }
    }

    /// The strip of another window of ours that is under `at`, with nothing on top of it there.
    fn strip_under(&self, at: Point, source: WindowId) -> Option<Strip> {
        let moving = self
            .drag
            .borrow()
            .as_ref()
            .and_then(|session| session.window_move.map(|w| w.hwnd));
        let top = match moving {
            Some(dragged) => window_below(at, dragged)?,
            // SAFETY: plain queries; a point over no window gives a null handle.
            None => unsafe {
                let hit = WindowFromPoint(POINT { x: at.x, y: at.y });
                GetAncestor(hit, GA_ROOT).0 as isize
            },
        };
        let window = self.windows_snapshot().into_iter().find(|w| {
            w.window_id != source && !w.closing.get() && w.parent_hwnd.get() == Some(top)
        })?;
        window.strip().filter(|s| s.rect.contains_within(at, 0))
    }

    fn set_drop_marker(&self, window: WindowId, index: i32) {
        if let Some(ui) = self.window_by_id(window).and_then(|w| w.ui.upgrade()) {
            ui.set_drop_marker_index(index);
        }
    }

    fn drag_move(self: &Rc<Self>, at: Point) {
        let Some((source, _)) = self.drag_source() else {
            self.cancel_drag();
            return;
        };
        let Some(strip) = source.strip() else {
            self.cancel_drag();
            return;
        };
        let other = self.strip_under(at, source.window_id);
        let actions = match self.drag.borrow_mut().as_mut() {
            Some(session) if session.drag.last() != at => {
                session.drag.pointer(at, &strip, other.as_ref())
            }
            _ => return,
        };
        for action in actions {
            self.apply_drag_action(&source, action);
        }
    }

    fn apply_drag_action(self: &Rc<Self>, source: &Rc<AppController>, action: Action) {
        match action {
            Action::Detach => {
                source.hide_popup();
                let Some((tab_id, at, press, only_tab)) =
                    self.drag.borrow().as_ref().map(|session| {
                        (
                            session.tab_id,
                            session.drag.last(),
                            session.drag.press(),
                            session.only_tab,
                        )
                    })
                else {
                    return;
                };
                if only_tab {
                    let (Some(hwnd), Some(ui)) = (source.parent_hwnd.get(), source.ui.upgrade())
                    else {
                        return;
                    };
                    let scale = f64::from(ui.window().scale_factor()).max(0.5);
                    let held = WindowMove::begin(hwnd, press, scale, self.cfg.no_activate);
                    source.update_maximized_property();
                    if let Some(session) = self.drag.borrow_mut().as_mut() {
                        session.window_move = Some(held);
                    }
                    return;
                }
                if let Some(ui) = source.ui.upgrade() {
                    ui.set_tab_drag_state(STRIP_LOOSE);
                    ui.set_loose_tab_id(tab_id);
                }
                let preview = source.drag_preview(tab_id, at);
                if let Some(session) = self.drag.borrow_mut().as_mut() {
                    session.preview = preview;
                }
            }
            Action::Attach => {
                source.reset_strip_drag(STRIP_NORMAL);
                let preview = self
                    .drag
                    .borrow_mut()
                    .as_mut()
                    .and_then(|session| session.preview.take());
                drop(preview);
            }
            Action::Follow(at) => {
                // Moving the window re-enters our event handlers: nothing may be borrowed.
                let held = self.drag.borrow().as_ref().and_then(|s| s.window_move);
                if let Some(held) = held {
                    held.follow(at);
                } else if let Some(preview) = self
                    .drag
                    .borrow_mut()
                    .as_mut()
                    .and_then(|session| session.preview.as_mut())
                {
                    preview.move_to(at);
                }
            }
            Action::Mark { window, index } => {
                self.set_drop_marker(window, i32::try_from(index).unwrap_or(-1));
                // The dragged window covers the strip it is held over.
                if self.drag.borrow().as_ref().is_some_and(|s| s.window_move.is_some())
                    && let Some(hwnd) = self.window_by_id(window).and_then(|w| w.parent_hwnd.get())
                {
                    raise(hwnd);
                }
            }
            Action::Unmark { window } => {
                self.set_drop_marker(window, -1);
                if self.drag.borrow().as_ref().is_some_and(|s| s.window_move.is_some())
                    && let Some(hwnd) = source.parent_hwnd.get()
                {
                    raise(hwnd);
                }
            }
        }
    }

    /// Ends the drag where the pointer is. The preview and markers go at once.
    fn take_drop(self: &Rc<Self>) -> Option<PendingDrop> {
        let (source, tab_id) = match self.drag_source() {
            Some(found) => found,
            None => {
                self.cancel_drag();
                return None;
            }
        };
        let strip = source.strip();
        let session = self.drag.borrow_mut().take()?;
        let outcome = strip.map_or(Outcome::Nothing, |strip| session.drag.release(&strip));
        if let Phase::Over { window, .. } = session.drag.phase() {
            self.set_drop_marker(window, -1);
        }
        if session.drag.is_loose()
            && let Some(ui) = source.ui.upgrade()
        {
            // The drag state stays, so that the strip does not take the release as a reorder.
            ui.set_loose_tab_id(-1);
        }
        Some(PendingDrop {
            tab_id,
            outcome,
            grab: session.grab,
            scripted: session.scripted,
        })
    }

    fn carry_out(self: &Rc<Self>, drop: PendingDrop) {
        match drop.outcome {
            // The strip does its own reordering.
            Outcome::Reorder(index) if drop.scripted => {
                if let Some(source) = self.window_owning_tab(drop.tab_id) {
                    source.cmd_move_tab(drop.tab_id, index);
                }
            }
            Outcome::Nothing | Outcome::Reorder(_) => {}
            Outcome::MoveTo { window, index } => {
                self.move_tab(drop.tab_id, window, index);
            }
            Outcome::NewWindow(at) => {
                self.move_tab_to_dropped_window(drop.tab_id, at, drop.grab);
            }
        }
    }

    /// Ends the drag with nothing changed.
    pub(super) fn cancel_drag(self: &Rc<Self>) {
        let Some(mut session) = self.drag.borrow_mut().take() else {
            return;
        };
        let source = self.window_by_id(session.source);
        for action in session.drag.cancel() {
            match action {
                Action::Unmark { window } => self.set_drop_marker(window, -1),
                Action::Attach => {
                    if let Some(source) = &source {
                        source.reset_strip_drag(STRIP_CALLED_OFF);
                    }
                }
                _ => {}
            }
        }
        if let Some(held) = session.window_move {
            held.put_back();
            if let Some(source) = &source {
                source.update_maximized_property();
            }
        }
        // A button still held must not reorder when it comes up.
        if let Some(source) = &source
            && let Some(ui) = source.ui.upgrade()
        {
            ui.set_tab_drag_state(STRIP_CALLED_OFF);
        }
    }

    /// A tab dropped outside every strip: a new window with the tab under the pointer, as large
    /// as the window it comes from (its restored size if that one is maximized).
    fn move_tab_to_dropped_window(self: &Rc<Self>, tab_id: i32, at: Point, grab: (f64, f64)) {
        let Some(source) = self.window_owning_tab(tab_id) else {
            return;
        };
        let (Some(hwnd), Some(ui)) = (source.parent_hwnd.get(), source.ui.upgrade()) else {
            return;
        };
        let source_scale = f64::from(ui.window().scale_factor()).max(0.5);
        let client = window_ops::restored_client_size(hwnd);
        let dpi = drag_preview::dpi_at(at);
        let scale = f64::from(dpi) / 96.0;
        let resize = |v: i32| (f64::from(v) * scale / source_scale).round() as i32;
        let frame = crate::chrome::frame_metrics_for_dpi(dpi);
        let Some(work) = drag_preview::work_area_at(at) else {
            return;
        };
        // The first tab of a window that is not maximized starts 8 logical px in.
        let grab = (
            frame.0 + ((8.0 + grab.0.clamp(8.0, 180.0)) * scale).round() as i32,
            (grab.1 * scale).round() as i32,
        );
        let strip_height = (f64::from(ui.get_tab_strip_height()) * scale).round() as i32;
        let (position, size) = tab_drag::window_for_drop(
            at,
            grab,
            (resize(client.0), resize(client.1)),
            frame,
            strip_height,
            work,
        );
        self.open_window_for_tab(tab_id, (Some(position), Some(size)), true);
    }
}

impl AppController {
    fn reset_strip_drag(&self, state: i32) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_tab_drag_state(state);
            ui.set_loose_tab_id(-1);
        }
    }

    fn drag_preview(&self, tab_id: i32, at: Point) -> Option<Preview> {
        let (title, twitch_home) = {
            let tabs = self.tabs.borrow();
            let tab = tabs.get(tab_id)?;
            (tab.title.clone(), tab.kind == TabKind::TwitchHome)
        };
        let title = if title.is_empty() {
            "Ny flik".to_string()
        } else {
            title
        };
        let icon = self
            .favicons
            .borrow()
            .get(&tab_id)
            .cloned()
            .or_else(|| twitch_home.then(twitch_tab_icon))
            .and_then(|icon| icon.to_rgba8());
        Preview::new(&title, icon, at)
    }
}
