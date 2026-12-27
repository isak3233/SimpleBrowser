//! Moving a tab between windows: everything a window keeps for one tab is taken out as a
//! [`TabBundle`] and put into the other window. Nothing is reloaded or restarted.

use super::*;

/// What a window holds for one tab.
struct TabBundle {
    entry: TabEntry,
    web: Option<Rc<WebTab>>,
    video: Option<Rc<MpvPlayer>>,
    twitch: Option<crate::twitch::TwitchTabState>,
    video_url: Option<String>,
    /// The search typed on a history, bookmarks or downloads page.
    page_query: Option<String>,
    favicon: Option<Image>,
    hidden_since: Option<Instant>,
    suspend_pending: bool,
    suspend_retry_after: Option<Instant>,
    title_write: Option<TabTitleWriteState>,
    spa_visit: Option<PendingSpaVisit>,
}

impl SharedApp {
    /// Moves a tab to `index` in the window `target_id` and shows it there. The window it left
    /// is closed if that was its only tab.
    pub fn move_tab(self: &Rc<Self>, tab_id: i32, target_id: WindowId, index: usize) -> bool {
        let (Some(source), Some(target)) =
            (self.window_owning_tab(tab_id), self.window_by_id(target_id))
        else {
            return false;
        };
        if source.window_id == target.window_id {
            source.cmd_move_tab(tab_id, index);
            return true;
        }
        if source.closing.get() || target.closing.get() || !source.can_move_tab(tab_id) {
            return false;
        }
        let Some(target_hwnd) = target.parent_hwnd.get() else {
            return false;
        };

        source.hide_popup();
        target.hide_popup();
        source.exit_all_fullscreen();
        self.account.put_away_chat(source.window_id, tab_id);
        let was_active = source.tabs.borrow().active_id() == tab_id;
        let Some(bundle) = source.take_tab_state(tab_id) else {
            return false;
        };
        self.mark_window_active(target_id);
        target.insert_tab_state(index, bundle, target_hwnd);
        source.twitch.release_if_unused();

        let (left, next_active) = {
            let tabs = source.tabs.borrow();
            (tabs.tabs().len(), tabs.active_id())
        };
        if left == 0 {
            source.close_window();
        } else if was_active {
            source.activate_tab_views(next_active, true);
            source.relayout(true, None);
        } else {
            source.sync_ui(false);
        }

        target.activate_tab_views(tab_id, true);
        target.relayout(true, None);
        target.schedule_chrome_rects_refresh(None);
        self.mark_window_active(target_id);
        window_ops::bring_to_front(target_hwnd, self.cfg.no_activate);
        self.save_session_from_last_active();
        true
    }

    /// Moves a tab into a window of its own, at `position` (physical screen pixels) or cascaded
    /// from the window it leaves. A window's only tab stays unless a position is given, and then
    /// the window itself moves there.
    pub fn move_tab_to_new_window(
        self: &Rc<Self>,
        tab_id: i32,
        position: Option<(i32, i32)>,
    ) -> bool {
        let Some(source) = self.window_owning_tab(tab_id) else {
            return false;
        };
        if self.exiting.get() || source.closing.get() || !source.can_move_tab(tab_id) {
            return false;
        }
        if source.tabs.borrow().tabs().len() == 1 {
            return match (position, source.window.borrow().as_ref()) {
                (Some((x, y)), Some(window)) => {
                    window
                        .window()
                        .set_position(slint::PhysicalPosition::new(x, y));
                    true
                }
                _ => false,
            };
        }

        let (cascaded, size) = source.new_window_placement();
        self.open_window_for_tab(tab_id, (position.or(cascaded), size), false)
    }

    /// Opens a window at `placement` and moves the tab into it. `cloaked` keeps the empty
    /// window from showing before the tab is there.
    pub(super) fn open_window_for_tab(
        self: &Rc<Self>,
        tab_id: i32,
        placement: WindowPlacement,
        cloaked: bool,
    ) -> bool {
        let before = self.windows_snapshot();
        crate::open_browser_window(
            self,
            crate::MainWindowPlacement {
                pos: placement.0,
                size: placement.1,
                no_activate: self.cfg.no_activate,
                cloaked,
            },
            false,
        );
        let Some(target) = self
            .windows_snapshot()
            .into_iter()
            .find(|w| !before.iter().any(|b| b.window_id == w.window_id))
        else {
            return false;
        };
        target.adopt_tab.set(Some(tab_id));
        target.uncover.set(cloaked);
        // A window opened from a running event loop usually gets its HWND a turn later.
        target.finish_adoption();
        true
    }
}

impl AppController {
    /// Moves the tab this window was opened for into it, in place of the empty new-tab page.
    pub(super) fn finish_adoption(self: &Rc<Self>) {
        if self.parent_hwnd.get().is_none() {
            return;
        }
        let Some(tab_id) = self.adopt_tab.take() else {
            return;
        };
        let placeholder = self.tabs.borrow().active_id();
        if !self.shared.move_tab(tab_id, self.window_id, 0) {
            self.close_window();
            return;
        }
        // The page the window was born with has no views of its own.
        self.tabs.borrow_mut().take_tab(placeholder);
        self.sync_ui(false);
        if self.uncover.replace(false)
            && let Some(hwnd) = self.parent_hwnd.get()
        {
            // One frame later, when the strip and the page are drawn.
            Timer::single_shot(Duration::from_millis(60), move || {
                window_ops::set_cloaked(hwnd, false);
            });
        }
        self.shared.save_session_from_last_active();
    }

    fn can_move_tab(&self, tab_id: i32) -> bool {
        self.tabs
            .borrow()
            .get(tab_id)
            .is_some()
    }

    fn take_tab_state(&self, tab_id: i32) -> Option<TabBundle> {
        let entry = self.tabs.borrow_mut().take_tab(tab_id)?;
        let page_query = self
            .page_query(entry.kind)
            .map(|query| query.borrow().clone());
        let next_is_twitch = self
            .tabs
            .borrow()
            .active_tab()
            .is_some_and(|t| t.kind.is_twitch());
        let twitch = self.twitch.take_tab_state(tab_id, next_is_twitch);
        Some(TabBundle {
            entry,
            twitch,
            web: self.web_tabs.borrow_mut().remove(&tab_id),
            video: self.video_tabs.borrow_mut().remove(&tab_id),
            video_url: self.video_urls.borrow_mut().remove(&tab_id),
            page_query,
            favicon: self.favicons.borrow_mut().remove(&tab_id),
            hidden_since: self.hidden_since.borrow_mut().remove(&tab_id),
            suspend_pending: self.suspend_pending.borrow_mut().remove(&tab_id),
            suspend_retry_after: self.suspend_retry_after.borrow_mut().remove(&tab_id),
            title_write: self.title_writes.borrow_mut().tabs.remove(&tab_id),
            spa_visit: self.spa_visits.borrow_mut().pending.remove(&tab_id),
        })
    }

    /// Puts a tab taken from another window into this one and makes it the active tab. Its
    /// views are moved under `hwnd`; [`Self::activate_tab_views`] shows and places them.
    fn insert_tab_state(self: &Rc<Self>, index: usize, bundle: TabBundle, hwnd: isize) {
        let tab_id = bundle.entry.id;
        let previous = self.tabs.borrow().active_id();
        let next_twitch = bundle.entry.kind.is_twitch();
        if let (Some(typed), Some(query)) = (bundle.page_query, self.page_query(bundle.entry.kind)) {
            *query.borrow_mut() = typed;
        }
        self.tabs.borrow_mut().insert_tab_at(index, bundle.entry);
        self.hide_tab_view(previous, next_twitch);

        if let Some(icon) = bundle.favicon {
            self.favicons.borrow_mut().insert(tab_id, icon);
        }
        if let Some(since) = bundle.hidden_since {
            self.hidden_since.borrow_mut().insert(tab_id, since);
        }
        if bundle.suspend_pending {
            self.suspend_pending.borrow_mut().insert(tab_id);
        }
        if let Some(at) = bundle.suspend_retry_after {
            self.suspend_retry_after.borrow_mut().insert(tab_id, at);
        }
        if let Some(state) = bundle.title_write {
            self.title_writes.borrow_mut().tabs.insert(tab_id, state);
            self.arm_title_flush_timer();
        }
        if let Some(visit) = bundle.spa_visit {
            self.spa_visits.borrow_mut().pending.insert(tab_id, visit);
            self.arm_spa_visit_timer();
        }
        if let Some(view) = bundle.web {
            self.web_tabs.borrow_mut().insert(tab_id, Rc::clone(&view));
            view.set_fullscreen_flag(Rc::clone(&self.is_fullscreen_flag));
            if let Err(e) = view.reparent(hwnd) {
                memory::log_ram_line(&format!("[web] {e}"));
            }
            view.notify_parent_position_changed();
        }
        if let Some(state) = bundle.twitch {
            self.twitch.insert_tab_state(tab_id, state, hwnd);
        }
        if let Some(url) = bundle.video_url {
            self.video_urls.borrow_mut().insert(tab_id, url);
        }
        if let Some(player) = bundle.video {
            self.video_tabs.borrow_mut().insert(tab_id, Rc::clone(&player));
            if let Err(e) = player.reparent(hwnd) {
                memory::log_ram_line(&format!("[mpv] {e}"));
            }
        }
    }

    fn page_query(&self, kind: TabKind) -> Option<&RefCell<String>> {
        match kind {
            TabKind::History => Some(&self.history_query),
            TabKind::Bookmarks => Some(&self.bookmarks_query),
            TabKind::Downloads => Some(&self.downloads_query),
            _ => None,
        }
    }
}
