//! The session of all windows: what is written to `session.json`, and bringing windows back.

use super::*;
use crate::store::{SessionWindow, WindowPlace};
use crate::window_place::{cascade, make_reachable};

/// How long after the last move or resize the session is written.
const LAYOUT_SAVE_DELAY: Duration = Duration::from_millis(500);
/// For a saved window without a size when it has to be cascaded.
const DEFAULT_SIZE: (u32, u32) = (1440, 900);

/// A window about to be restored; [`SharedApp::create_window`] takes it.
pub(super) struct RestoreWindow {
    window: SessionWindow,
    /// Where to put it once it has an HWND; `None` leaves it where it was opened.
    target: Option<WindowPlace>,
    maximized: bool,
    allow_active_load: bool,
}

/// What is left to do for a restored window when its HWND arrives.
pub(super) struct PendingRestore {
    pub target: Option<WindowPlace>,
    pub maximized: bool,
    pub load_active: bool,
    /// The window that stays in front of this one.
    pub behind: Option<isize>,
}

impl RestoreWindow {
    fn placement(&self, cfg: &AppConfig, no_activate: bool) -> crate::MainWindowPlacement {
        crate::MainWindowPlacement {
            pos: cfg.window_pos.or(self.target.map(|p| (p.x, p.y))),
            size: cfg.window_size.or(self.target.map(|p| (p.width, p.height))),
            no_activate,
            cloaked: false,
        }
    }
}

impl SharedApp {
    /// Reads the session to restore at startup, if there is one to restore. Returns where the
    /// first window is to be created, so that it does not show up anywhere else first.
    pub fn plan_startup_restore(&self) -> Option<crate::MainWindowPlacement> {
        // After an update the tabs come back whatever the startup mode is.
        let after_update = std::env::args_os().any(|a| a == sb_setup::RESTORE_ARG);
        let continues = !self.cfg.no_restore
            && self.settings.borrow().startup_mode == StartupMode::Continue;
        if !after_update && !continues {
            return None;
        }
        let windows = self.store.load_session()?.into_windows();
        // Nothing is restored if the last session was only new-tab page(s).
        let has_real_tab = windows.iter().flat_map(|w| &w.tabs).any(|t| {
            let u = t.url.trim();
            !u.is_empty() && !u.eq_ignore_ascii_case("simple://newtab")
        });
        if !has_real_tab {
            return None;
        }

        let mut allow_active_load = true;
        if !self.cfg.read_only {
            let data_dir = memory::app_data_dir();
            let prev_guard = load_restore_guard(&data_dir);
            let (allow_restore, next_guard) = evaluate_restore_guard(prev_guard, now_unix_secs());
            save_restore_guard(&data_dir, &next_guard);
            if !allow_restore {
                memory::log_ram_line(
                    "[session] crash-loop guard: restoring all tabs unloaded with new-tab active",
                );
                allow_active_load = false;
            }
        }

        let works = window_ops::work_areas();
        let mut base = None;
        let mut planned = Vec::with_capacity(windows.len());
        for (index, window) in windows.into_iter().enumerate() {
            let size = self
                .cfg
                .window_size
                .or(window.place.map(|p| (p.width, p.height)))
                .unwrap_or(DEFAULT_SIZE);
            let target = match self.cfg.window_pos {
                // The given place wins; more windows are cascaded from it.
                Some((x, y)) => {
                    let base = *base.get_or_insert(WindowPlace {
                        x,
                        y,
                        width: size.0,
                        height: size.1,
                    });
                    (index > 0).then(|| {
                        let own = WindowPlace {
                            width: size.0,
                            height: size.1,
                            ..base
                        };
                        cascade(own, index, window_ops::NEW_WINDOW_CASCADE_PX, &works)
                    })
                }
                None => window.place.map(|place| {
                    make_reachable(
                        WindowPlace {
                            width: size.0,
                            height: size.1,
                            ..place
                        },
                        &works,
                    )
                }),
            };
            let maximized = window.maximized
                && self.cfg.window_pos.is_none()
                && self.cfg.window_size.is_none();
            planned.push(RestoreWindow {
                window,
                target,
                maximized,
                allow_active_load,
            });
        }

        let mut planned = planned.into_iter();
        let first = planned.next()?;
        let placement = first.placement(&self.cfg, self.cfg.no_activate);
        *self.next_window.borrow_mut() = Some(first);
        *self.windows_to_restore.borrow_mut() = planned.collect();
        Some(placement)
    }

    /// Opens the windows after the first one, behind it and without taking the focus.
    pub(super) fn open_remaining_windows(self: &Rc<Self>, front: &Rc<AppController>) {
        let planned = std::mem::take(&mut *self.windows_to_restore.borrow_mut());
        for restore in planned {
            let placement = restore.placement(
                &AppConfig {
                    window_pos: None,
                    window_size: None,
                    ..self.cfg.clone()
                },
                true,
            );
            let before = self.windows_snapshot();
            *self.next_window.borrow_mut() = Some(restore);
            crate::open_browser_window(self, placement, false);
            // It has the pending restore still, unless it got its HWND at once.
            if let Some(window) = self
                .windows_snapshot()
                .into_iter()
                .find(|w| !before.iter().any(|b| b.window_id == w.window_id))
            {
                if let Some(pending) = window.pending_restore.borrow_mut().as_mut() {
                    pending.behind = front.parent_hwnd.get();
                } else if let (Some(hwnd), Some(front)) =
                    (window.parent_hwnd.get(), front.parent_hwnd.get())
                {
                    window_ops::place_behind(hwnd, front);
                }
            }
        }
        self.mark_window_active(front.window_id);
    }

    /// Brings back a closed window with its tabs.
    pub(super) fn reopen_window(
        self: &Rc<Self>,
        from: &AppController,
        window: SessionWindow,
    ) {
        let works = window_ops::work_areas();
        let target = match (self.cfg.window_pos, from.current_place()) {
            (Some(_), Some((base, _))) => Some(cascade(
                base,
                1,
                window_ops::NEW_WINDOW_CASCADE_PX,
                &works,
            )),
            _ => window.place.map(|p| make_reachable(p, &works)),
        };
        let restore = RestoreWindow {
            maximized: window.maximized && self.cfg.window_pos.is_none(),
            window,
            target,
            allow_active_load: true,
        };
        let placement = crate::MainWindowPlacement {
            pos: target.map(|p| (p.x, p.y)).or(self.cfg.window_pos),
            size: target.map(|p| (p.width, p.height)).or(self.cfg.window_size),
            no_activate: self.cfg.no_activate,
            cloaked: false,
        };
        *self.next_window.borrow_mut() = Some(restore);
        crate::open_browser_window(self, placement, false);
    }

    fn session_snapshot(&self) -> Session {
        let windows = self.windows.borrow();
        let mut ids = Vec::new();
        let mut saved = Vec::new();
        for (id, window) in windows.iter() {
            if let Some(snapshot) = window.session_window() {
                ids.push(id);
                saved.push(snapshot);
            }
        }
        let last_active = windows
            .by_recency()
            .find_map(|id| ids.iter().position(|&saved| saved == id))
            .unwrap_or(0);
        Session::from_windows(saved, last_active)
    }

    /// Saves all windows. The store writes only changes, and not at once.
    pub fn save_session(&self) {
        if self.may_save_session() {
            self.store.save_session(self.session_snapshot());
        }
    }

    fn may_save_session(&self) -> bool {
        // Not before every window is back: a part of the session must not replace it.
        !self.cfg.read_only && self.session_live.get()
    }

    /// A save that no change of tabs asked for. It never empties the file: nothing restored (the
    /// startup setting is another one) and a window moved must not cost the saved tabs.
    fn save_layout(&self) {
        if !self.may_save_session() {
            return;
        }
        let session = self.session_snapshot();
        if !session.windows.is_empty() {
            self.store.save_session(session);
        }
    }

    /// For changes that come in bursts, such as a window being moved.
    pub fn schedule_layout_save(&self) {
        if self.cfg.read_only || self.exiting.get() {
            return;
        }
        self.layout_save_timer
            .borrow()
            .start(TimerMode::SingleShot, LAYOUT_SAVE_DELAY, || {
                if let Some(shared) = current_shared_app() {
                    shared.save_layout();
                }
            });
    }
}

impl AppController {
    /// Takes the tabs of the window being restored, in place of the new-tab page.
    pub(super) fn take_restore(&self, restore: RestoreWindow) {
        let RestoreWindow {
            window,
            target,
            maximized,
            allow_active_load,
        } = restore;
        self.last_place
            .set(window.place.map(|place| (place, window.maximized)));
        let session = Session {
            tabs: window.tabs,
            active: window.active,
            ..Default::default()
        };
        let Some((entries, active_index)) = plan_session_restore(session, allow_active_load)
        else {
            return;
        };
        if self
            .tabs
            .borrow_mut()
            .restore_tabs(entries, active_index)
            .is_some()
        {
            *self.pending_restore.borrow_mut() = Some(PendingRestore {
                target,
                maximized,
                load_active: allow_active_load,
                behind: None,
            });
        }
    }

    /// Puts a restored window in its place and loads its active tab; the others stay unloaded.
    pub(super) fn finish_restore(self: &Rc<Self>, hwnd: isize, restore: &PendingRestore) {
        if let Some(place) = restore.target {
            window_ops::set_place(hwnd, place);
        }
        if restore.maximized && !window_ops::is_maximized(hwnd) {
            window_ops::toggle_maximize(hwnd);
        }
        if let Some(front) = restore.behind {
            window_ops::place_behind(hwnd, front);
            // Maximizing activates.
            if restore.maximized {
                window_ops::bring_to_front(front, self.shared.cfg.no_activate);
            }
            self.stay_behind.set(true);
        }
        if restore.load_active {
            let active = self.tabs.borrow().active_id();
            self.load_restored_tab(active, true);
        } else {
            // Crash-loop safe mode: active tab is a fresh NewTab and every restored tab stays
            // unloaded so nothing dangerous loads while no tabs are lost.
            self.sync_ui(true);
        }
    }

    /// Where the window is and whether it is maximized. The last answer is kept for when the
    /// window has no HWND to ask.
    pub(super) fn current_place(&self) -> Option<(WindowPlace, bool)> {
        // A window not yet put in its place keeps the saved one.
        if self.pending_restore.borrow().is_none()
            && let Some(hwnd) = self.parent_hwnd.get()
        {
            let fullscreen = self.fullscreen.borrow().saved_placement;
            let now = match fullscreen {
                Some(saved) => window_ops::place_before_fullscreen(hwnd, &saved),
                None => window_ops::window_place(hwnd),
            };
            if now.is_some() {
                self.last_place.set(now);
            }
        }
        self.last_place.get()
    }

    /// This window as it is saved; `None` if it has nothing to restore.
    pub(super) fn session_window(&self) -> Option<SessionWindow> {
        let snapshot = build_session_snapshot(&self.tabs.borrow());
        if snapshot.tabs.is_empty() {
            return None;
        }
        let place = self.current_place();
        Some(SessionWindow {
            tabs: snapshot.tabs,
            active: snapshot.active,
            place: place.map(|(place, _)| place),
            maximized: place.is_some_and(|(_, maximized)| maximized),
        })
    }

    /// After the first window has its tabs: the rest of the session, and saving from now on.
    pub(super) fn complete_startup(self: &Rc<Self>, restored_loading: bool) {
        // Mark restore stable after 10 s alive so a later crash does not look like a restore
        // crash.
        if restored_loading && !self.shared.cfg.read_only {
            self.shared.restore_guard_active.set(true);
            let shared_weak = Rc::downgrade(&self.shared);
            self.shared.restore_guard_timer.borrow().start(
                TimerMode::SingleShot,
                Duration::from_secs(RESTORE_STABLE_SECS),
                move || {
                    if let Some(shared) = shared_weak.upgrade()
                        && shared.restore_guard_active.replace(false)
                    {
                        let mut stable = RestoreGuardState::default();
                        mark_restore_stable(&mut stable);
                        save_restore_guard(&memory::app_data_dir(), &stable);
                    }
                },
            );
        }
        self.shared.open_remaining_windows(self);
        self.shared.session_live.set(true);
    }
}
