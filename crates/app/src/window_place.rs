//! Where restored windows go. The calculations are pure; rectangles are physical screen pixels.

use crate::store::WindowPlace;
use crate::tab_drag::Rect;

/// Width of the resize frame at the sides and bottom; exact enough to judge what is on screen.
const FRAME: i32 = 8;
/// How much of a window's width must be on a work area for it to be taken hold of.
const MIN_VISIBLE_WIDTH: i32 = 120;
/// Height of the tab strip, which must be on the work area.
const STRIP: i32 = 40;

fn overlap_width(place: &WindowPlace, work: &Rect) -> i32 {
    let left = place.x.saturating_add(FRAME);
    let right = left.saturating_add(to_i32(place.width));
    right.min(work.right).saturating_sub(left.max(work.left))
}

fn to_i32(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

/// True if the tab strip of a window at `place` can be seen and grabbed on one of the work areas.
fn reachable(place: &WindowPlace, works: &[Rect]) -> bool {
    works.iter().any(|work| {
        overlap_width(place, work) >= MIN_VISIBLE_WIDTH.min(to_i32(place.width))
            && place.y >= work.top.saturating_sub(FRAME)
            && place.y <= work.bottom.saturating_sub(STRIP)
    })
}

/// Squared distance from the window's middle to the nearest point of the work area.
fn distance(place: &WindowPlace, work: &Rect) -> i64 {
    let x = i64::from(place.x) + i64::from(place.width / 2);
    let y = i64::from(place.y) + i64::from(place.height / 2);
    let dx = x - x.clamp(i64::from(work.left), i64::from(work.right.max(work.left)));
    let dy = y - y.clamp(i64::from(work.top), i64::from(work.bottom.max(work.top)));
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
}

/// Shrinks a window to the work area and moves all of it inside.
fn move_inside(place: WindowPlace, work: &Rect) -> WindowPlace {
    let max_width = (work.right - work.left - 2 * FRAME).max(1);
    let max_height = (work.bottom - work.top - FRAME).max(1);
    let width = to_i32(place.width).clamp(1, max_width);
    let height = to_i32(place.height).clamp(1, max_height);
    let x = place
        .x
        .min(work.right - width - FRAME)
        .max(work.left - FRAME);
    let y = place.y.min(work.bottom - height - FRAME).max(work.top);
    WindowPlace {
        x,
        y,
        width: width as u32,
        height: height as u32,
    }
}

/// `place` as it is if the window can be reached there, otherwise inside the nearest work area.
/// A window may well extend past an edge of the screen.
pub fn make_reachable(place: WindowPlace, works: &[Rect]) -> WindowPlace {
    if reachable(&place, works) {
        return place;
    }
    match works.iter().min_by_key(|work| distance(&place, work)) {
        Some(work) => move_inside(place, work),
        None => place,
    }
}

/// The place `steps` times `offset` right and down of `base`, inside the work area `base` is on.
pub fn cascade(base: WindowPlace, steps: usize, offset: i32, works: &[Rect]) -> WindowPlace {
    let shift = offset.saturating_mul(i32::try_from(steps).unwrap_or(i32::MAX));
    let moved = WindowPlace {
        x: base.x.saturating_add(shift),
        y: base.y.saturating_add(shift),
        ..base
    };
    match works.iter().min_by_key(|work| distance(&base, work)) {
        Some(work) => move_inside(moved, work),
        None => moved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1392,
    };
    const SECOND: Rect = Rect {
        left: 2560,
        top: 139,
        right: 4480,
        bottom: 1171,
    };

    fn place(x: i32, y: i32, width: u32, height: u32) -> WindowPlace {
        WindowPlace {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_reachable_window_is_left_where_it_is() {
        for p in [
            place(2660, 239, 1000, 700),
            // Hanging out over the right and bottom edges.
            place(4300, 1100, 1000, 700),
            place(-8, 0, 2560, 1384),
        ] {
            assert_eq!(make_reachable(p, &[PRIMARY, SECOND]), p);
        }
    }

    #[test]
    fn a_window_of_a_gone_monitor_is_moved_into_the_nearest_work_area() {
        let moved = make_reachable(place(3000, 300, 1000, 700), &[PRIMARY]);
        assert_eq!(moved, place(1552, 300, 1000, 700));
    }

    #[test]
    fn a_window_that_cannot_be_grabbed_is_moved_inside() {
        // Only a sliver on screen, the strip below the taskbar, the strip above the screen.
        for p in [
            place(4400, 300, 1000, 700),
            place(2700, 1160, 1000, 700),
            place(2700, -400, 1000, 700),
        ] {
            let moved = make_reachable(p, &[PRIMARY, SECOND]);
            assert!(reachable(&moved, &[SECOND]), "{p:?} -> {moved:?}");
        }
        let huge = make_reachable(place(9000, 9000, 5000, 4000), &[PRIMARY]);
        assert_eq!(huge, place(8, 0, 2544, 1384));
    }

    #[test]
    fn cascaded_windows_step_down_and_stay_on_the_screen_of_the_first() {
        let base = place(2660, 239, 1600, 900);
        let second = cascade(base, 1, 32, &[PRIMARY, SECOND]);
        assert_eq!(second, place(2692, 263, 1600, 900));
        let far = cascade(base, 40, 32, &[PRIMARY, SECOND]);
        assert_eq!(far, place(2872, 263, 1600, 900));
    }
}
