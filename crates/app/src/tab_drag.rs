//! What dragging a tab means, without any window: the pointer and the tab strips go in as
//! screen positions in physical pixels, and what to show or do comes out.

/// How far above or below its strip (logical px) a tab can be pulled before it comes loose.
pub const LOOSE_MARGIN: f64 = 24.0;
/// Sideways travel (logical px) that turns a press into a reorder, as in `tab_strip.slint`.
pub const REORDER_THRESHOLD: f64 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn contains_within(&self, p: Point, margin: i32) -> bool {
        p.x >= self.left - margin
            && p.x < self.right + margin
            && p.y >= self.top - margin
            && p.y < self.bottom + margin
    }
}

/// The tab strip of one window, as it is on the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Strip {
    pub window: u64,
    /// The whole top row of the window.
    pub rect: Rect,
    /// Screen x of the first tab.
    pub tabs_left: f64,
    pub tab_width: f64,
    pub tab_count: usize,
    pub scale: f64,
}

impl Strip {
    /// Where a tab from another window goes: before the tab whose first half is under `x`.
    pub fn insertion_index(&self, x: i32) -> usize {
        if self.tab_width <= 0.0 {
            return self.tab_count;
        }
        let at = ((f64::from(x) - self.tabs_left) / self.tab_width).round();
        (at.max(0.0) as usize).min(self.tab_count)
    }

    /// Where the tab at `from` goes when moved `dx` pixels along its own strip.
    pub fn reorder_index(&self, from: usize, dx: i32) -> usize {
        if self.tab_width <= 0.0 || self.tab_count == 0 {
            return from;
        }
        let at = ((from as f64 + 0.5) * self.tab_width + f64::from(dx)) / self.tab_width;
        (at.floor().max(0.0) as usize).min(self.tab_count - 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Pressed,
    Reordering,
    /// Loose, over nothing that takes a tab.
    Loose,
    /// Loose, over another window's strip.
    Over { window: u64, index: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The tab comes loose from its strip.
    Detach,
    /// The tab is back in its strip and reordering goes on.
    Attach,
    /// Move the preview (or, for a window's only tab, the window) with the pointer.
    Follow(Point),
    Mark { window: u64, index: usize },
    Unmark { window: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    Reorder(usize),
    MoveTo { window: u64, index: usize },
    NewWindow(Point),
}

#[derive(Debug, Clone)]
pub struct Drag {
    press: Point,
    last: Point,
    from_index: usize,
    /// The window's only tab: the window itself goes along.
    only_tab: bool,
    phase: Phase,
}

impl Drag {
    pub fn new(press: Point, from_index: usize, only_tab: bool) -> Self {
        Self {
            press,
            last: press,
            from_index,
            only_tab,
            phase: Phase::Pressed,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn is_loose(&self) -> bool {
        matches!(self.phase, Phase::Loose | Phase::Over { .. })
    }

    pub fn press(&self) -> Point {
        self.press
    }

    pub fn last(&self) -> Point {
        self.last
    }

    /// The pointer is at `p`. `source` is the strip the tab is in, `other` the strip of another
    /// window that is under the pointer and on top there.
    pub fn pointer(&mut self, p: Point, source: &Strip, other: Option<&Strip>) -> Vec<Action> {
        self.last = p;
        let margin = (LOOSE_MARGIN * source.scale).round() as i32;
        // A window moved by its only tab takes its strip along, so there is no way back into it.
        let home = !(self.only_tab && self.is_loose()) && source.rect.contains_within(p, margin);
        let next = match other {
            Some(strip) => Phase::Over {
                window: strip.window,
                index: strip.insertion_index(p.x),
            },
            None if home => {
                let travelled = f64::from((p.x - self.press.x).abs());
                if self.phase == Phase::Pressed && travelled <= REORDER_THRESHOLD * source.scale {
                    Phase::Pressed
                } else {
                    Phase::Reordering
                }
            }
            None => Phase::Loose,
        };

        let was_loose = self.is_loose();
        let before = std::mem::replace(&mut self.phase, next);
        let mut actions = Vec::new();
        if let Phase::Over { window, .. } = before
            && !matches!(next, Phase::Over { window: now, .. } if now == window)
        {
            actions.push(Action::Unmark { window });
        }
        match (was_loose, self.is_loose()) {
            (false, true) => actions.push(Action::Detach),
            (true, false) => actions.push(Action::Attach),
            _ => {}
        }
        if self.is_loose() {
            actions.push(Action::Follow(p));
        }
        if let Phase::Over { window, index } = next
            && before != next
        {
            actions.push(Action::Mark { window, index });
        }
        actions
    }

    /// The button came up where the pointer last was.
    pub fn release(&self, source: &Strip) -> Outcome {
        match self.phase {
            Phase::Pressed => Outcome::Nothing,
            Phase::Reordering => Outcome::Reorder(
                source.reorder_index(self.from_index, self.last.x - self.press.x),
            ),
            Phase::Loose if self.only_tab => Outcome::Nothing,
            Phase::Loose => Outcome::NewWindow(self.last),
            Phase::Over { window, index } => Outcome::MoveTo { window, index },
        }
    }

    /// The drag is called off: what has to be taken away again.
    pub fn cancel(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Phase::Over { window, .. } = self.phase {
            actions.push(Action::Unmark { window });
        }
        if self.is_loose() {
            actions.push(Action::Attach);
        }
        self.phase = Phase::Pressed;
        actions
    }
}

/// Outer position and client size of a window made for a dropped tab, so that the tab (grabbed
/// at `grab`, from the window's outer top left corner) is under the pointer. The window's title
/// row stays inside the work area.
pub fn window_for_drop(
    pointer: Point,
    grab: (i32, i32),
    client: (i32, i32),
    frame: (i32, i32),
    strip_height: i32,
    work: Rect,
) -> ((i32, i32), (u32, u32)) {
    let width = client.0.min(work.right - work.left - 2 * frame.0).max(1);
    let height = client.1.min(work.bottom - work.top - frame.1).max(1);
    let x = (pointer.x - grab.0).max(work.left - frame.0);
    let y = (pointer.y - grab.1)
        .min(work.bottom - strip_height)
        .max(work.top);
    ((x, y), (width as u32, height as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(window: u64, left: i32, top: i32, count: usize, scale: f64) -> Strip {
        let px = |v: f64| (v * scale).round() as i32;
        Strip {
            window,
            rect: Rect {
                left,
                top,
                right: left + px(1000.0),
                bottom: top + px(40.0),
            },
            tabs_left: f64::from(left) + 8.0 * scale,
            tab_width: 200.0 * scale,
            tab_count: count,
            scale,
        }
    }

    fn at(x: i32, y: i32) -> Point {
        Point { x, y }
    }

    #[test]
    fn small_movements_stay_a_click_and_larger_ones_reorder() {
        for scale in [1.0, 1.5] {
            let source = strip(1, 0, 100, 3, scale);
            let press = at(100, 120);
            let mut drag = Drag::new(press, 0, false);
            let near = (6.0 * scale) as i32;
            assert!(drag.pointer(at(100 + near, 120), &source, None).is_empty());
            assert_eq!(drag.phase(), Phase::Pressed);
            assert_eq!(drag.release(&source), Outcome::Nothing);
            drag.pointer(at(100 + near + 1, 120), &source, None);
            assert_eq!(drag.phase(), Phase::Reordering);
        }
    }

    #[test]
    fn comes_loose_only_beyond_24_logical_px_outside_the_strip() {
        for scale in [1.0, 1.5] {
            let source = strip(1, 0, 100, 3, scale);
            let margin = (24.0 * scale) as i32;
            let below = source.rect.bottom + margin - 1;
            let above = source.rect.top - margin;
            let mut drag = Drag::new(at(100, 110), 0, false);
            drag.pointer(at(150, below), &source, None);
            assert_eq!(drag.phase(), Phase::Reordering);
            drag.pointer(at(150, above), &source, None);
            assert_eq!(drag.phase(), Phase::Reordering);
            assert_eq!(
                drag.pointer(at(150, below + 1), &source, None),
                [Action::Detach, Action::Follow(at(150, below + 1))]
            );
            assert_eq!(
                drag.release(&source),
                Outcome::NewWindow(at(150, below + 1))
            );
            assert_eq!(drag.pointer(at(150, 110), &source, None), [Action::Attach]);
            assert_eq!(drag.phase(), Phase::Reordering);
        }
    }

    #[test]
    fn insertion_index_at_both_ends() {
        for scale in [1.0, 1.5] {
            let other = strip(2, 2000, 0, 3, scale);
            let slot = |n: f64| (other.tabs_left + n * other.tab_width) as i32;
            assert_eq!(other.insertion_index(other.rect.left), 0);
            assert_eq!(other.insertion_index(slot(0.4)), 0);
            assert_eq!(other.insertion_index(slot(0.6)), 1);
            assert_eq!(other.insertion_index(slot(2.6)), 3);
            assert_eq!(other.insertion_index(other.rect.right - 1), 3);
        }
    }

    #[test]
    fn reorder_index_matches_the_strip_and_stays_in_range() {
        let source = strip(1, 0, 0, 3, 1.0);
        assert_eq!(source.reorder_index(0, 99), 0);
        assert_eq!(source.reorder_index(0, 101), 1);
        assert_eq!(source.reorder_index(2, -101), 1);
        assert_eq!(source.reorder_index(0, 5000), 2);
        assert_eq!(source.reorder_index(2, -5000), 0);
    }

    #[test]
    fn marks_another_strip_and_drops_into_it() {
        let source = strip(1, 0, 0, 3, 1.0);
        let other = strip(2, 0, 500, 2, 1.0);
        let mut drag = Drag::new(at(100, 20), 0, false);
        let p = at(210, 510);
        assert_eq!(
            drag.pointer(p, &source, Some(&other)),
            [
                Action::Detach,
                Action::Follow(p),
                Action::Mark {
                    window: 2,
                    index: 1
                }
            ]
        );
        assert_eq!(
            drag.release(&source),
            Outcome::MoveTo {
                window: 2,
                index: 1
            }
        );
        // The same place again marks nothing anew.
        assert_eq!(drag.pointer(p, &source, Some(&other)), [Action::Follow(p)]);
        let away = at(210, 300);
        assert_eq!(
            drag.pointer(away, &source, None),
            [Action::Unmark { window: 2 }, Action::Follow(away)]
        );
    }

    #[test]
    fn only_tab_never_returns_to_its_own_strip_and_stays_when_dropped() {
        let source = strip(1, 0, 0, 1, 1.0);
        let mut drag = Drag::new(at(100, 20), 0, true);
        drag.pointer(at(100, 200), &source, None);
        assert_eq!(drag.phase(), Phase::Loose);
        drag.pointer(at(100, 20), &source, None);
        assert_eq!(drag.phase(), Phase::Loose);
        assert_eq!(drag.release(&source), Outcome::Nothing);
    }

    #[test]
    fn cancel_takes_marker_and_preview_away() {
        let source = strip(1, 0, 0, 2, 1.0);
        let other = strip(2, 0, 500, 2, 1.0);
        let mut drag = Drag::new(at(100, 20), 0, false);
        drag.pointer(at(100, 510), &source, Some(&other));
        assert_eq!(
            drag.cancel(),
            [Action::Unmark { window: 2 }, Action::Attach]
        );
        assert_eq!(drag.release(&source), Outcome::Nothing);
        assert!(drag.cancel().is_empty());
    }

    #[test]
    fn dropped_window_has_the_tab_under_the_pointer_and_its_title_row_reachable() {
        let work = Rect {
            left: 2560,
            top: 139,
            right: 4480,
            bottom: 1219,
        };
        let (pos, size) =
            window_for_drop(Point { x: 3000, y: 500 }, (60, 20), (900, 500), (8, 8), 40, work);
        assert_eq!((pos, size), ((2940, 480), (900, 500)));
        let (pos, _) =
            window_for_drop(Point { x: 2570, y: 1215 }, (60, 20), (900, 500), (8, 8), 40, work);
        assert_eq!(pos, (2552, 1179));
        let (pos, size) =
            window_for_drop(Point { x: 3000, y: 139 }, (60, 20), (4000, 3000), (8, 8), 40, work);
        assert_eq!((pos.1, size), (139, (1904, 1072)));
    }
}
