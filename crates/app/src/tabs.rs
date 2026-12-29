use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::hash::Hash;
use std::rc::Rc;

use crate::store::SessionWindow;

pub const MAX_CLOSED_HISTORY: usize = 10;
pub const MAX_TAB_HISTORY: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    NewTab,
    Web,
    Video,
    Error,
    TwitchChannel,
    TwitchHome,
    History,
    Bookmarks,
    Settings,
    Downloads,
    Extensions,
}

impl TabKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NewTab => "new-tab",
            Self::Web => "web",
            Self::Video => "video",
            Self::Error => "error",
            Self::TwitchChannel => "twitch-channel",
            Self::TwitchHome => "twitch-home",
            Self::History => "history",
            Self::Bookmarks => "bookmarks",
            Self::Settings => "settings",
            Self::Downloads => "downloads",
            Self::Extensions => "extensions",
        }
    }

    pub fn is_native(self) -> bool {
        self != Self::Web
    }

    pub fn is_twitch(self) -> bool {
        matches!(self, Self::TwitchChannel | Self::TwitchHome)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryMode {
    Native,
    Web,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub mode: HistoryMode,
}

/// App-level per-tab navigation history (capped at [`MAX_TAB_HISTORY`] entries) used when
/// navigating across view kinds (web <-> native, native <-> native).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabHistory {
    entries: Vec<HistoryEntry>,
    index: Option<usize>,
}

impl TabHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, url: String, mode: HistoryMode) {
        if url.is_empty() {
            return;
        }
        let next = HistoryEntry { url, mode };
        if let Some(idx) = self.index {
            if self.entries.get(idx) == Some(&next) {
                return;
            }
            self.entries.truncate(idx + 1);
        } else {
            self.entries.clear();
        }
        self.entries.push(next);
        if self.entries.len() > MAX_TAB_HISTORY {
            let excess = self.entries.len() - MAX_TAB_HISTORY;
            self.entries.drain(0..excess);
        }
        self.index = Some(self.entries.len() - 1);
    }

    /// Replaces the current entry and drops the forward ones. Used for redirects: going back to
    /// the replaced page would only redirect again.
    pub fn replace_current(&mut self, url: String, mode: HistoryMode) {
        if url.is_empty() {
            return;
        }
        if let Some(idx) = self.index {
            self.entries.truncate(idx);
            self.index = idx.checked_sub(1);
        }
        self.push(url, mode);
    }

    /// Updates the URL of the current entry if it matches `mode` (e.g. while staying inside
    /// a WebView2 whose own internal history handles in-web back/forward).
    pub fn update_current_url(&mut self, mode: HistoryMode, url: &str) {
        if url.is_empty() {
            return;
        }
        if let Some(idx) = self.index
            && let Some(entry) = self.entries.get_mut(idx)
            && entry.mode == mode
        {
            entry.url = url.to_string();
        } else if self.index.is_none() {
            self.push(url.to_string(), mode);
        }
    }

    /// Truncates forward app-level entries when a new navigation occurs inside WebView2.
    pub fn truncate_forward(&mut self) {
        if let Some(idx) = self.index {
            self.entries.truncate(idx + 1);
        }
    }

    pub fn can_go_back(&self) -> bool {
        self.index.is_some_and(|i| i > 0)
    }

    pub fn can_go_forward(&self) -> bool {
        self.index
            .is_some_and(|i| i + 1 < self.entries.len())
    }

    pub fn go_back(&mut self) -> Option<HistoryEntry> {
        let idx = self.index?;
        if idx == 0 {
            return None;
        }
        let next = idx - 1;
        self.index = Some(next);
        self.entries.get(next).cloned()
    }

    pub fn go_forward(&mut self) -> Option<HistoryEntry> {
        let idx = self.index?;
        if idx + 1 >= self.entries.len() {
            return None;
        }
        let next = idx + 1;
        self.index = Some(next);
        self.entries.get(next).cloned()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEntry {
    pub id: i32,
    pub kind: TabKind,
    pub url: String,
    pub committed_url: Option<String>,
    pub last_good_url: Option<String>,
    pub last_recorded_url: Option<String>,
    pub error_in_history: bool,
    pub title: String,
    pub loading: bool,
    pub audible: bool,
    pub muted: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub web_can_go_back: bool,
    pub web_can_go_forward: bool,
    pub history: TabHistory,
    pub twitch_force_web: bool,
    pub suspended: bool,
    pub unloaded: bool,
    pub zoom_percent: i32,
    pub error_text: String,
    pub has_favicon: bool,
    pub opener_id: Option<i32>,
}

impl TabEntry {
    pub fn new(id: i32, kind: TabKind, url: String, title: String, opener_id: Option<i32>) -> Self {
        let mut history = TabHistory::new();
        if kind == TabKind::NewTab {
            history.push("simple://newtab".into(), HistoryMode::Native);
        }
        Self {
            id,
            kind,
            url,
            committed_url: None,
            last_good_url: None,
            last_recorded_url: None,
            error_in_history: false,
            title,
            loading: false,
            audible: false,
            muted: false,
            can_go_back: false,
            can_go_forward: false,
            web_can_go_back: false,
            web_can_go_forward: false,
            history,
            twitch_force_web: false,
            suspended: false,
            unloaded: false,
            zoom_percent: 100,
            error_text: String::new(),
            has_favicon: false,
            opener_id,
        }
    }

    pub fn refresh_nav_flags(&mut self) {
        self.can_go_back = self.web_can_go_back || self.history.can_go_back();
        self.can_go_forward = self.web_can_go_forward || self.history.can_go_forward();
    }

    pub fn is_native(&self) -> bool {
        self.kind.is_native()
    }

    /// Lock is shown for a committed `https://` web page or a native HTTPS Twitch view.
    pub fn is_secure(&self) -> bool {
        if self.kind.is_twitch() {
            return true;
        }
        self.kind == TabKind::Web
            && self.committed_url.as_deref().is_some_and(|u| {
                u.len() >= 8 && u.as_bytes()[..8].eq_ignore_ascii_case(b"https://")
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelDiffOp<T> {
    Remove(usize),
    Move { from: usize, to: usize },
    Insert(usize, T),
    Update(usize, T),
}

/// Computes minimal row operations (`Remove`, `Move`, `Insert`, `Update`) to reconcile
/// `current` into `desired` keyed by `key` so a persistent `VecModel` never rebuilds unchanged items.
pub fn diff_rows<T, K, FKey, FEq>(
    current: &[T],
    desired: &[T],
    key: FKey,
    eq: FEq,
) -> Vec<ModelDiffOp<T>>
where
    T: Clone,
    K: Copy + Eq + Hash,
    FKey: Fn(&T) -> K,
    FEq: Fn(&T, &T) -> bool,
{
    let mut working: Vec<T> = current.to_vec();
    let mut ops: Vec<ModelDiffOp<T>> = Vec::new();
    let desired_keys: HashSet<K> = desired.iter().map(&key).collect();

    // 1. Remove deleted rows (back-to-front so earlier indices stay valid).
    for idx in (0..working.len()).rev() {
        if !desired_keys.contains(&key(&working[idx])) {
            working.remove(idx);
            ops.push(ModelDiffOp::Remove(idx));
        }
    }

    // 2. Reorder surviving rows to match their relative order in `desired`.
    let cur_keys: HashSet<K> = working.iter().map(&key).collect();
    let desired_common_keys: Vec<K> = desired
        .iter()
        .map(&key)
        .filter(|k| cur_keys.contains(k))
        .collect();
    let cur_keys_vec: Vec<K> = working.iter().map(&key).collect();

    if cur_keys_vec != desired_common_keys {
        if let Some((from, to)) = find_single_move(&cur_keys_vec, &desired_common_keys) {
            let item = working.remove(from);
            working.insert(to, item);
            ops.push(ModelDiffOp::Move { from, to });
        } else {
            for (target_idx, &want_key) in desired_common_keys.iter().enumerate() {
                if key(&working[target_idx]) != want_key
                    && let Some(rel) = working[target_idx + 1..]
                        .iter()
                        .position(|item| key(item) == want_key)
                {
                    let from = target_idx + 1 + rel;
                    let item = working.remove(from);
                    working.insert(target_idx, item);
                    ops.push(ModelDiffOp::Move {
                        from,
                        to: target_idx,
                    });
                }
            }
        }
    }

    // 3. Insert new rows and update changed existing rows.
    for (idx, want) in desired.iter().enumerate() {
        if idx < working.len() && key(&working[idx]) == key(want) {
            if !eq(&working[idx], want) {
                working[idx] = want.clone();
                ops.push(ModelDiffOp::Update(idx, want.clone()));
            }
        } else {
            working.insert(idx, want.clone());
            ops.push(ModelDiffOp::Insert(idx, want.clone()));
        }
    }

    ops
}

fn find_single_move<K: Eq>(cur: &[K], want: &[K]) -> Option<(usize, usize)> {
    if cur.len() != want.len() || cur.len() < 2 {
        return None;
    }
    let first = cur.iter().zip(want).position(|(a, b)| a != b)?;
    let last = cur
        .iter()
        .zip(want)
        .rposition(|(a, b)| a != b)?;
    if first == last {
        return None;
    }
    // Single element moved right: cur[first] -> want[last].
    if cur[first] == want[last] && cur[first + 1..=last] == want[first..last] {
        return Some((first, last));
    }
    // Single element moved left: cur[last] -> want[first].
    if cur[last] == want[first] && cur[first..last] == want[first + 1..=last] {
        return Some((last, first));
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedTab {
    pub url: String,
    pub kind: TabKind,
    pub title: String,
    pub original_index: usize,
}

/// What `Ctrl+Shift+T` can bring back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closed {
    Tab(ClosedTab),
    /// A window that was closed while others stayed open.
    Window(SessionWindow),
}

/// The closed tabs and windows, newest last; one list for all windows.
pub type ClosedList = Rc<RefCell<VecDeque<Closed>>>;

pub fn remember_closed(list: &ClosedList, closed: Closed) {
    let mut list = list.borrow_mut();
    if list.len() >= MAX_CLOSED_HISTORY {
        list.pop_front();
    }
    list.push_back(closed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenPosition {
    End,
    NextTo(i32),
    At(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseOutcome {
    pub closed: TabEntry,
    pub replacement_new_tab: Option<i32>,
    pub new_active_id: i32,
}

#[derive(Debug)]
pub struct TabStore {
    next_id: Rc<Cell<i32>>,
    tabs: Vec<TabEntry>,
    active_id: i32,
    closed_history: ClosedList,
}

impl Default for TabStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TabStore {
    pub fn new() -> Self {
        Self::with_id_counter(Rc::new(Cell::new(1)))
    }

    pub fn with_id_counter(next_id: Rc<Cell<i32>>) -> Self {
        Self::with_shared(next_id, ClosedList::default())
    }

    /// The store of one window of several: ids and the closed list are common to all of them.
    pub fn with_shared(next_id: Rc<Cell<i32>>, closed_history: ClosedList) -> Self {
        let initial_id = alloc_tab_id(&next_id);
        let initial = TabEntry::new(
            initial_id,
            TabKind::NewTab,
            String::new(),
            "Ny flik".to_string(),
            None,
        );
        Self {
            next_id,
            tabs: vec![initial],
            active_id: initial_id,
            closed_history,
        }
    }

    pub fn tabs(&self) -> &[TabEntry] {
        &self.tabs
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn active_id(&self) -> i32 {
        self.active_id
    }

    pub fn active_index(&self) -> Option<usize> {
        self.index_of(self.active_id)
    }

    pub fn active_tab(&self) -> Option<&TabEntry> {
        self.get(self.active_id)
    }

    #[cfg(test)]
    pub fn active_tab_mut(&mut self) -> Option<&mut TabEntry> {
        self.get_mut(self.active_id)
    }

    pub fn index_of(&self, id: i32) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub fn id_at(&self, index: usize) -> Option<i32> {
        self.tabs.get(index).map(|t| t.id)
    }

    pub fn get(&self, id: i32) -> Option<&TabEntry> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn get_mut(&mut self, id: i32) -> Option<&mut TabEntry> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    #[cfg(test)]
    pub fn has_web_tabs(&self) -> bool {
        self.tabs.iter().any(|t| t.kind == TabKind::Web)
    }

    pub fn has_loaded_web_tabs(&self) -> bool {
        self.tabs
            .iter()
            .any(|t| t.kind == TabKind::Web && !t.unloaded)
    }

    /// Replaces the current tab list with restored tabs (called at startup before any views exist).
    /// Returns the ID of the active restored tab.
    pub fn restore_tabs(
        &mut self,
        restored: Vec<(TabKind, String, String, bool)>,
        active_index: usize,
    ) -> Option<i32> {
        if restored.is_empty() {
            return None;
        }
        self.tabs.clear();
        for (kind, url, title, unloaded) in restored {
            let id = self.alloc_id();
            let mut entry = TabEntry::new(id, kind, url, title, None);
            entry.unloaded = unloaded;
            self.tabs.push(entry);
        }
        let clamped = active_index.min(self.tabs.len() - 1);
        let active_id = self.tabs[clamped].id;
        self.active_id = active_id;
        Some(active_id)
    }

    pub fn web_tab_ids(&self) -> Vec<i32> {
        self.tabs
            .iter()
            .filter(|t| t.kind == TabKind::Web)
            .map(|t| t.id)
            .collect()
    }

    #[cfg(test)]
    pub fn closed_history(&self) -> std::cell::Ref<'_, VecDeque<Closed>> {
        self.closed_history.borrow()
    }

    pub fn open_tab(
        &mut self,
        kind: TabKind,
        url: String,
        title: String,
        position: OpenPosition,
        activate: bool,
    ) -> i32 {
        let id = self.alloc_id();
        let (insert_at, opener_id) = match position {
            OpenPosition::End => (self.tabs.len(), None),
            OpenPosition::NextTo(opener) => {
                let idx = self
                    .index_of(opener)
                    .map(|i| i + 1)
                    .unwrap_or(self.tabs.len());
                (idx, Some(opener))
            }
            OpenPosition::At(index) => (index.min(self.tabs.len()), None),
        };

        let entry = TabEntry::new(id, kind, url, title, opener_id);
        self.tabs.insert(insert_at, entry);
        if activate {
            self.active_id = id;
        }
        id
    }

    pub fn open_new_tab(&mut self, position: OpenPosition, activate: bool) -> i32 {
        self.open_tab(
            TabKind::NewTab,
            String::new(),
            "Ny flik".to_string(),
            position,
            activate,
        )
    }

    /// A new tab that navigates to a page at once (link, duplicate, launch, menu): unlike a new
    /// tab page the user has seen, it has nothing to go back to.
    pub fn open_tab_for_page(&mut self, position: OpenPosition, activate: bool) -> i32 {
        let id = self.open_new_tab(position, activate);
        if let Some(tab) = self.get_mut(id) {
            tab.history = TabHistory::new();
        }
        id
    }

    pub fn close_tab(&mut self, id: i32) -> Option<CloseOutcome> {
        let idx = self.index_of(id)?;
        let closed = self.tabs.remove(idx);

        // Remember closed tabs that had a navigable URL (keep the last MAX_CLOSED_HISTORY).
        if !closed.url.is_empty() {
            remember_closed(
                &self.closed_history,
                Closed::Tab(ClosedTab {
                    url: closed.url.clone(),
                    kind: closed.kind,
                    title: closed.title.clone(),
                    original_index: idx,
                }),
            );
        }

        if self.tabs.is_empty() {
            // Closing the last tab opens a fresh NewTab instead of quitting.
            let replacement_id = self.open_new_tab(OpenPosition::End, true);
            return Some(CloseOutcome {
                closed,
                replacement_new_tab: Some(replacement_id),
                new_active_id: replacement_id,
            });
        }

        if self.active_id == id {
            // Activate right neighbour if available, otherwise left neighbour.
            let next_idx = if idx < self.tabs.len() { idx } else { idx - 1 };
            self.active_id = self.tabs[next_idx].id;
        }

        Some(CloseOutcome {
            closed,
            replacement_new_tab: None,
            new_active_id: self.active_id,
        })
    }

    /// Removes a tab so that it can live on in another window: nothing is added to the closed
    /// history, and the store is left empty if this was its only tab (the caller then closes
    /// the window). Picks the next active tab the same way [`Self::close_tab`] does.
    pub fn take_tab(&mut self, id: i32) -> Option<TabEntry> {
        let idx = self.index_of(id)?;
        let mut entry = self.tabs.remove(idx);
        // Opener relations never reach across windows.
        entry.opener_id = None;
        for tab in &mut self.tabs {
            if tab.opener_id == Some(id) {
                tab.opener_id = None;
            }
        }
        if self.active_id == id {
            self.active_id = self
                .tabs
                .get(idx)
                .or_else(|| self.tabs.last())
                .map_or(0, |t| t.id);
        }
        Some(entry)
    }

    /// Adds a tab taken from another store (the id is unique in the whole process) and
    /// activates it.
    pub fn insert_tab_at(&mut self, index: usize, entry: TabEntry) {
        self.active_id = entry.id;
        self.tabs.insert(index.min(self.tabs.len()), entry);
    }

    pub fn activate_tab(&mut self, id: i32) -> bool {
        if self.index_of(id).is_some() {
            self.active_id = id;
            true
        } else {
            false
        }
    }

    pub fn activate_index(&mut self, index: usize) -> Option<i32> {
        let id = self.tabs.get(index)?.id;
        self.active_id = id;
        Some(id)
    }

    pub fn activate_last(&mut self) -> i32 {
        if let Some(last) = self.tabs.last() {
            self.active_id = last.id;
        }
        self.active_id
    }

    pub fn move_tab(&mut self, id: i32, new_index: usize) -> bool {
        let Some(old_idx) = self.index_of(id) else {
            return false;
        };
        let target = new_index.min(self.tabs.len().saturating_sub(1));
        if old_idx == target {
            return false;
        }
        let tab = self.tabs.remove(old_idx);
        self.tabs.insert(target, tab);
        true
    }

    pub fn pop_last_closed(&mut self) -> Option<Closed> {
        self.closed_history.borrow_mut().pop_back()
    }

    pub fn cycle_next(&mut self) -> i32 {
        if self.tabs.len() <= 1 {
            return self.active_id;
        }
        let idx = self.active_index().unwrap_or(0);
        let next = (idx + 1) % self.tabs.len();
        self.active_id = self.tabs[next].id;
        self.active_id
    }

    pub fn cycle_prev(&mut self) -> i32 {
        if self.tabs.len() <= 1 {
            return self.active_id;
        }
        let idx = self.active_index().unwrap_or(0);
        let prev = (idx + self.tabs.len() - 1) % self.tabs.len();
        self.active_id = self.tabs[prev].id;
        self.active_id
    }

    fn alloc_id(&mut self) -> i32 {
        alloc_tab_id(&self.next_id)
    }
}

fn alloc_tab_id(counter: &Cell<i32>) -> i32 {
    let id = counter.get().max(1);
    counter.set(id.saturating_add(1));
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_shown_new_tab_page_is_part_of_history() {
        let mut store = TabStore::new();
        let shown = store.open_new_tab(OpenPosition::End, true);
        let direct = store.open_tab_for_page(OpenPosition::End, true);
        for id in [shown, direct] {
            let tab = store.get_mut(id).unwrap();
            tab.history
                .push("https://example.com/".into(), HistoryMode::Web);
        }
        assert!(store.get(shown).unwrap().history.can_go_back());
        assert!(!store.get(direct).unwrap().history.can_go_back());
    }

    #[test]
    fn replace_current_drops_the_redirecting_page() {
        let mut history = TabHistory::new();
        history.replace_current("https://a.test/".into(), HistoryMode::Web);
        assert_eq!(history.len(), 1);
        history.push("https://b.test/short".into(), HistoryMode::Web);
        history.replace_current("https://c.test/".into(), HistoryMode::Native);
        assert_eq!(history.len(), 2);
        assert_eq!(history.go_back().unwrap().url, "https://a.test/");
        assert_eq!(history.go_forward().unwrap().url, "https://c.test/");

        // Redirecting to the previous entry leaves it there once.
        history.replace_current("https://a.test/".into(), HistoryMode::Web);
        assert_eq!(history.len(), 1);
        assert!(!history.can_go_back());
    }

    #[test]
    fn starts_with_single_new_tab() {
        let store = TabStore::new();
        assert_eq!(store.len(), 1);
        assert_eq!(store.active_id(), 1);
        let tab = store.active_tab().unwrap();
        assert_eq!(tab.kind, TabKind::NewTab);
        assert!(tab.is_native());
        assert!(!store.has_web_tabs());
    }

    #[test]
    fn open_next_to_opener_places_right_after_opener() {
        let mut store = TabStore::new();
        let t2 = store.open_tab(
            TabKind::Web,
            "https://a.test".into(),
            "A".into(),
            OpenPosition::End,
            true,
        );
        let t3 = store.open_tab(
            TabKind::Web,
            "https://c.test".into(),
            "C".into(),
            OpenPosition::End,
            false,
        );
        let popup = store.open_tab(
            TabKind::Web,
            "https://b.test".into(),
            "B".into(),
            OpenPosition::NextTo(t2),
            true,
        );

        let ids: Vec<i32> = store.tabs().iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, t2, popup, t3]);
        assert_eq!(store.active_id(), popup);
        assert_eq!(store.get(popup).unwrap().opener_id, Some(t2));
    }

    #[test]
    fn close_activates_right_neighbour_otherwise_left() {
        let mut store = TabStore::new();
        let t2 = store.open_tab(
            TabKind::Web,
            "https://a.test".into(),
            "A".into(),
            OpenPosition::End,
            true,
        );
        let t3 = store.open_tab(
            TabKind::Web,
            "https://b.test".into(),
            "B".into(),
            OpenPosition::End,
            false,
        );

        // Tabs: [1, t2 (active), t3] -> closing t2 activates right neighbour t3.
        let out = store.close_tab(t2).unwrap();
        assert_eq!(out.new_active_id, t3);
        assert_eq!(store.active_id(), t3);
        assert!(out.replacement_new_tab.is_none());

        // Tabs: [1, t3 (active)] -> closing rightmost t3 activates left neighbour 1.
        let out2 = store.close_tab(t3).unwrap();
        assert_eq!(out2.new_active_id, 1);
        assert_eq!(store.active_id(), 1);
    }

    #[test]
    fn closing_last_tab_opens_new_tab() {
        let mut store = TabStore::new();
        let tab = store.active_tab_mut().unwrap();
        tab.kind = TabKind::Web;
        tab.url = "https://example.com".into();

        let out = store.close_tab(1).unwrap();
        assert_eq!(out.closed.id, 1);
        assert!(out.replacement_new_tab.is_some());
        assert_eq!(store.len(), 1);
        assert_eq!(store.active_id(), out.replacement_new_tab.unwrap());
        assert_eq!(store.active_tab().unwrap().kind, TabKind::NewTab);
        assert!(!store.has_web_tabs());
    }

    #[test]
    fn closing_inactive_tab_keeps_active_tab() {
        let mut store = TabStore::new();
        let t2 = store.open_new_tab(OpenPosition::End, true);
        let t3 = store.open_new_tab(OpenPosition::End, false);
        assert_eq!(store.active_id(), t2);

        let out = store.close_tab(t3).unwrap();
        assert_eq!(out.new_active_id, t2);
        assert_eq!(store.active_id(), t2);
    }

    #[test]
    fn take_tab_picks_the_neighbour_and_keeps_no_closed_history() {
        let mut store = TabStore::new();
        let a = store.active_id();
        let b = store.open_tab_for_page(OpenPosition::End, true);
        let c = store.open_tab_for_page(OpenPosition::End, false);
        store.get_mut(b).unwrap().url = "https://b.example/".into();

        let taken = store.take_tab(b).unwrap();
        assert_eq!(taken.id, b);
        assert_eq!(store.active_id(), c);
        assert!(store.closed_history().is_empty());

        store.take_tab(c).unwrap();
        assert_eq!(store.active_id(), a);
        assert!(store.take_tab(c).is_none());

        store.take_tab(a).unwrap();
        assert_eq!(store.len(), 0);
        assert!(store.active_tab().is_none());
    }

    #[test]
    fn take_inactive_tab_keeps_the_active_one() {
        let mut store = TabStore::new();
        let a = store.active_id();
        let b = store.open_tab_for_page(OpenPosition::End, false);
        store.take_tab(b).unwrap();
        assert_eq!(store.active_id(), a);
    }

    #[test]
    fn moved_tab_is_inserted_active_and_without_opener_relations() {
        let counter = Rc::new(Cell::new(1));
        let mut source = TabStore::with_id_counter(counter.clone());
        let mut target = TabStore::with_id_counter(counter);
        let first = source.active_id();
        let child = source.open_tab_for_page(OpenPosition::NextTo(first), true);
        let grandchild = source.open_tab_for_page(OpenPosition::NextTo(child), false);

        let taken = source.take_tab(child).unwrap();
        assert_eq!(taken.opener_id, None);
        assert_eq!(source.get(grandchild).unwrap().opener_id, None);

        let other = target.active_id();
        target.insert_tab_at(99, taken);
        assert_eq!(target.active_id(), child);
        assert_eq!(target.tabs().iter().map(|t| t.id).collect::<Vec<_>>(), [other, child]);

        let taken = target.take_tab(child).unwrap();
        source.insert_tab_at(0, taken);
        assert_eq!(source.id_at(0), Some(child));
        assert_eq!(source.len(), 3);
    }

    #[test]
    fn move_tab_reorders_and_clamps() {
        let mut store = TabStore::new();
        let t2 = store.open_new_tab(OpenPosition::End, false);
        let t3 = store.open_new_tab(OpenPosition::End, false);

        assert!(store.move_tab(t3, 0));
        let ids: Vec<i32> = store.tabs().iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![t3, 1, t2]);

        assert!(store.move_tab(t3, 99));
        let ids: Vec<i32> = store.tabs().iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, t2, t3]);

        assert!(!store.move_tab(t3, 2));
        assert!(!store.move_tab(999, 0));
    }

    #[test]
    fn reopen_history_keeps_last_10_urls_lifo() {
        let mut store = TabStore::new();
        for i in 1..=12 {
            let id = store.open_tab(
                TabKind::Web,
                format!("https://site{i}.test"),
                format!("Site {i}"),
                OpenPosition::End,
                true,
            );
            store.close_tab(id);
        }

        // Empty NewTab closes should not pollute history.
        let empty = store.open_new_tab(OpenPosition::End, false);
        store.close_tab(empty);

        assert_eq!(store.closed_history().len(), MAX_CLOSED_HISTORY);
        for expected in (3..=12).rev() {
            let Some(Closed::Tab(popped)) = store.pop_last_closed() else {
                panic!("expected a closed tab");
            };
            assert_eq!(popped.url, format!("https://site{expected}.test"));
        }
        assert!(store.pop_last_closed().is_none());
    }

    #[test]
    fn cycle_wraps_both_directions() {
        let mut store = TabStore::new();
        let t2 = store.open_new_tab(OpenPosition::End, false);
        let t3 = store.open_new_tab(OpenPosition::End, false);

        assert_eq!(store.active_id(), 1);
        assert_eq!(store.cycle_next(), t2);
        assert_eq!(store.cycle_next(), t3);
        assert_eq!(store.cycle_next(), 1);
        assert_eq!(store.cycle_prev(), t3);
        assert_eq!(store.cycle_prev(), t2);
        assert_eq!(store.cycle_prev(), 1);
    }

    #[test]
    fn activate_index_and_last() {
        let mut store = TabStore::new();
        let t2 = store.open_new_tab(OpenPosition::End, false);
        let t3 = store.open_new_tab(OpenPosition::End, false);

        assert_eq!(store.activate_index(1), Some(t2));
        assert_eq!(store.activate_index(5), None);
        assert_eq!(store.active_id(), t2);
        assert_eq!(store.activate_last(), t3);
        assert_eq!(store.active_id(), t3);
    }

    #[test]
    fn is_secure_requires_committed_https_web_tab() {
        let mut tab = TabEntry::new(
            1,
            TabKind::Web,
            "https://bank.example".into(),
            "bank.example".into(),
            None,
        );
        // Pending / typed URL with nothing committed yet -> NO lock!
        assert!(!tab.is_secure());

        // Committed HTTP -> NO lock!
        tab.committed_url = Some("http://evil.example".into());
        assert!(!tab.is_secure());

        // Committed HTTPS -> lock!
        tab.committed_url = Some("https://bank.example/".into());
        assert!(tab.is_secure());

        // Error page even if previously committed HTTPS -> NO lock!
        tab.kind = TabKind::Error;
        assert!(!tab.is_secure());
    }

    fn apply_ops<T: Clone>(rows: &mut Vec<T>, ops: Vec<ModelDiffOp<T>>) {
        for op in ops {
            match op {
                ModelDiffOp::Remove(idx) => {
                    rows.remove(idx);
                }
                ModelDiffOp::Move { from, to } => {
                    let item = rows.remove(from);
                    rows.insert(to, item);
                }
                ModelDiffOp::Insert(idx, item) => {
                    rows.insert(idx, item);
                }
                ModelDiffOp::Update(idx, item) => {
                    rows[idx] = item;
                }
            }
        }
    }

    #[test]
    fn diff_rows_updates_only_changed_and_handles_insert_remove_move() {
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct Row {
            id: i32,
            title: &'static str,
        }

        let r = |id, title| Row { id, title };

        // 1. Unchanged -> 0 ops.
        let base = vec![r(1, "A"), r(2, "B"), r(3, "C")];
        let ops = diff_rows(&base, &base, |x| x.id, |a, b| a == b);
        assert!(ops.is_empty());

        // 2. Single row title change -> 1 Update op.
        let updated = vec![r(1, "A"), r(2, "B2"), r(3, "C")];
        let ops = diff_rows(&base, &updated, |x| x.id, |a, b| a == b);
        assert_eq!(ops, vec![ModelDiffOp::Update(1, r(2, "B2"))]);

        // 3. Drag right (0 -> 2) -> single Move op.
        let dragged_right = vec![r(2, "B"), r(3, "C"), r(1, "A")];
        let ops = diff_rows(&base, &dragged_right, |x| x.id, |a, b| a == b);
        assert_eq!(ops, vec![ModelDiffOp::Move { from: 0, to: 2 }]);
        let mut sim = base.clone();
        apply_ops(&mut sim, ops);
        assert_eq!(sim, dragged_right);

        // 4. Drag left (2 -> 0) -> single Move op.
        let dragged_left = vec![r(3, "C"), r(1, "A"), r(2, "B")];
        let ops = diff_rows(&base, &dragged_left, |x| x.id, |a, b| a == b);
        assert_eq!(ops, vec![ModelDiffOp::Move { from: 2, to: 0 }]);
        let mut sim = base.clone();
        apply_ops(&mut sim, ops);
        assert_eq!(sim, dragged_left);

        // 5. Combined remove + insert + reorder + update.
        let complex = vec![r(3, "C2"), r(4, "D"), r(1, "A")];
        let ops = diff_rows(&base, &complex, |x| x.id, |a, b| a == b);
        let mut sim = base.clone();
        apply_ops(&mut sim, ops);
        assert_eq!(sim, complex);
    }

    #[test]
    fn tab_history_tracks_back_forward_cap_and_truncation() {
        let mut hist = TabHistory::new();
        assert!(!hist.can_go_back());
        assert!(!hist.can_go_forward());

        hist.push("https://www.twitch.tv/".into(), HistoryMode::Native);
        hist.push("https://www.twitch.tv/shroud".into(), HistoryMode::Native);
        // Duplicate of current entry is ignored.
        hist.push("https://www.twitch.tv/shroud".into(), HistoryMode::Native);
        assert_eq!(hist.len(), 2);
        assert!(hist.can_go_back());
        assert!(!hist.can_go_forward());

        // Switching same URL to Web mode is a distinct entry.
        hist.push("https://www.twitch.tv/shroud".into(), HistoryMode::Web);
        assert_eq!(hist.len(), 3);

        let b1 = hist.go_back().unwrap();
        assert_eq!(b1.mode, HistoryMode::Native);
        assert_eq!(b1.url, "https://www.twitch.tv/shroud");
        assert!(hist.can_go_back());
        assert!(hist.can_go_forward());

        let b2 = hist.go_back().unwrap();
        assert_eq!(b2.url, "https://www.twitch.tv/");
        assert!(!hist.can_go_back());
        assert!(hist.can_go_forward());

        let f1 = hist.go_forward().unwrap();
        assert_eq!(f1.url, "https://www.twitch.tv/shroud");
        assert_eq!(f1.mode, HistoryMode::Native);

        // Pushing a new entry truncates forward history.
        hist.push("https://www.twitch.tv/xqc".into(), HistoryMode::Native);
        assert!(!hist.can_go_forward());
        assert_eq!(hist.len(), 3);

        // Cap at MAX_TAB_HISTORY (20).
        for i in 0..30 {
            hist.push(format!("https://www.twitch.tv/ch{i}"), HistoryMode::Native);
        }
        assert_eq!(hist.len(), MAX_TAB_HISTORY);
    }

    #[test]
    fn tab_entry_mute_defaults_false_and_toggles_per_tab() {
        let mut store = TabStore::new();
        let tab_a = store.active_id();
        let tab_b = store.open_new_tab(OpenPosition::End, false);

        assert!(!store.get(tab_a).unwrap().muted);
        assert!(!store.get(tab_b).unwrap().muted);

        store.get_mut(tab_a).unwrap().muted = true;
        assert!(store.get(tab_a).unwrap().muted);
        assert!(!store.get(tab_b).unwrap().muted);

        store.get_mut(tab_a).unwrap().muted = false;
        assert!(!store.get(tab_a).unwrap().muted);
    }

    #[test]
    fn shared_id_counter_keeps_tab_ids_unique_across_windows() {
        let counter = Rc::new(Cell::new(1));
        let mut w1 = TabStore::with_id_counter(Rc::clone(&counter));
        let mut w2 = TabStore::with_id_counter(Rc::clone(&counter));

        assert_eq!(w1.active_id(), 1);
        assert_eq!(w2.active_id(), 2);

        let t3 = w1.open_new_tab(OpenPosition::End, true);
        let t4 = w2.open_new_tab(OpenPosition::End, true);
        let out = w2.close_tab(2).unwrap();
        let out_last = w2.close_tab(t4).unwrap();
        assert_eq!(out.closed.id, 2);
        let t5 = out_last.replacement_new_tab.unwrap();

        let ids: HashSet<i32> = [1, 2, t3, t4, t5].into_iter().collect();
        assert_eq!(ids.len(), 5);
        assert_eq!((t3, t4, t5), (3, 4, 5));
    }
}
