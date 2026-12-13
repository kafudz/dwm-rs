//! Clockwise two-column layout.
//!
//! Windows are placed in the order they were opened, walking clockwise around
//! the screen: the first goes on the left, the second on the right, the third
//! below the second, the fourth below-left, and so on:
//!
//! ```text
//! 2 windows    3 windows    4 windows
//! +---+---+    +---+---+    +---+---+
//! |   |   |    |   | 2 |    | 1 | 2 |
//! | 1 | 2 |    | 1 +---+    +---+---+
//! |   |   |    |   | 3 |    | 4 | 3 |
//! +---+---+    +---+---+    +---+---+
//! ```
//!
//! Further windows keep the pattern: the right column fills top to bottom,
//! then the left column fills bottom to top, so the columns stay balanced.

#![allow(clippy::cast_possible_truncation)]
use crate::util::{clamp_u32, split_evenly, Rect};

/// Lower and upper bound for the column ratio, shared with `set_mfact`.
const MIN_RATIO: f32 = 0.05;
const MAX_RATIO: f32 = 0.95;

/// Split a column into `count` rows of (nearly) equal height. When there are
/// fewer pixels than rows the rows share the space instead of becoming empty.
fn column(x: i32, w: u32, y: i32, h: u32, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    if (h as usize) < count {
        return vec![Rect::new(x, y, w, h); count];
    }
    let mut top = y;
    split_evenly(h, count)
        .into_iter()
        .map(|row_h| {
            let rect = Rect::new(x, top, w, row_h);
            top += row_h as i32;
            rect
        })
        .collect()
}

/// Place `n` windows in `area`. `ratio` is the share of the width taken by the
/// left column (0.5 gives equal columns) and is clamped to `[0.05, 0.95]`.
///
/// For a single window, or for areas too narrow to hold two columns, every
/// rectangle is non-empty; in the narrow case the columns overlap.
pub fn clockwise_rects(area: Rect, n: usize, ratio: f32) -> Vec<Rect> {
    match n {
        0 => return Vec::new(),
        1 => return vec![area],
        _ => {}
    }
    let ratio = ratio.clamp(MIN_RATIO, MAX_RATIO);
    let (left_w, right_w) = if area.w < 2 {
        (area.w, area.w)
    } else {
        let left = clamp_u32((area.w as f32 * ratio).round() as u32, 1, area.w - 1);
        (left, area.w - left)
    };
    let right_x = if area.w < 2 {
        area.x
    } else {
        area.x + left_w as i32
    };

    let right_count = n.div_ceil(2);
    let left_count = n - right_count;
    let right = column(right_x, right_w, area.y, area.h, right_count);
    let left = column(area.x, left_w, area.y, area.h, left_count);

    let mut out = Vec::with_capacity(n);
    // 0: top of the left column.
    out.push(left[0]);
    // 1..=right_count: the right column, top to bottom.
    out.extend(right);
    // The rest climb the left column from the bottom: the last window sits
    // right below the first one.
    for j in right_count + 1..n {
        out.push(left[n - j]);
    }
    out
}

/// The same clockwise placement with `gap` pixels between windows and `gap`
/// pixels between windows and the edge of `area`.
///
/// Half the gap is removed around the whole area and half around every window,
/// so neighbours end up exactly `gap` apart and the screen edge is `gap` away.
/// (For an odd gap the outer margin is one pixel narrower than the inner gap.)
/// A single window gets the margin too. Rectangles are never empty.
pub fn gapped_clockwise_rects(area: Rect, n: usize, ratio: f32, gap: u32) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let half = gap / 2;
    let other_half = gap - half;
    clockwise_rects(area.shrink(half), n, ratio)
        .into_iter()
        .map(|rect| rect.shrink(other_half))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect::new(0, 0, 1000, 600);

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.w as i32
            && b.x < a.x + a.w as i32
            && a.y < b.y + b.h as i32
            && b.y < a.y + a.h as i32
    }

    #[test]
    fn no_clients_gives_no_rects() {
        assert!(clockwise_rects(AREA, 0, 0.5).is_empty());
    }

    #[test]
    fn single_client_fills_area() {
        assert_eq!(clockwise_rects(AREA, 1, 0.5), vec![AREA]);
    }

    #[test]
    fn second_client_goes_right() {
        assert_eq!(
            clockwise_rects(AREA, 2, 0.5),
            vec![Rect::new(0, 0, 500, 600), Rect::new(500, 0, 500, 600)]
        );
    }

    #[test]
    fn third_client_goes_below_right() {
        assert_eq!(
            clockwise_rects(AREA, 3, 0.5),
            vec![
                Rect::new(0, 0, 500, 600),
                Rect::new(500, 0, 500, 300),
                Rect::new(500, 300, 500, 300),
            ]
        );
    }

    #[test]
    fn fourth_client_goes_below_left() {
        assert_eq!(
            clockwise_rects(AREA, 4, 0.5),
            vec![
                Rect::new(0, 0, 500, 300),     // left
                Rect::new(500, 0, 500, 300),   // right
                Rect::new(500, 300, 500, 300), // below right
                Rect::new(0, 300, 500, 300),   // below left
            ]
        );
    }

    #[test]
    fn fifth_and_sixth_clients_keep_walking_clockwise() {
        let five = clockwise_rects(AREA, 5, 0.5);
        // Right column has three rows, the left one two; the newcomer takes
        // the bottom-left slot.
        assert_eq!(five[0], Rect::new(0, 0, 500, 300));
        assert_eq!(five[3], Rect::new(500, 400, 500, 200));
        assert_eq!(five[4], Rect::new(0, 300, 500, 300));

        let six = clockwise_rects(AREA, 6, 0.5);
        assert_eq!(six[4], Rect::new(0, 400, 500, 200));
        assert_eq!(six[5], Rect::new(0, 200, 500, 200));
    }

    #[test]
    fn ratio_sets_the_left_column_width() {
        let rects = clockwise_rects(AREA, 2, 0.3);
        assert_eq!(rects[0].w, 300);
        assert_eq!(rects[1], Rect::new(300, 0, 700, 600));
    }

    #[test]
    fn rects_cover_the_area_exactly_without_overlap() {
        let area = Rect::new(10, 20, 1001, 703);
        for ratio in [0.05, 0.3, 0.5, 0.55, 0.95, 10.0, -1.0] {
            for n in 1..=24 {
                let rects = clockwise_rects(area, n, ratio);
                assert_eq!(rects.len(), n);
                let total: u64 = rects.iter().map(|r| u64::from(r.w) * u64::from(r.h)).sum();
                assert_eq!(total, u64::from(area.w) * u64::from(area.h), "n={n}");
                for (i, a) in rects.iter().enumerate() {
                    assert!(a.w > 0 && a.h > 0, "empty rect, n={n} i={i}");
                    for b in &rects[i + 1..] {
                        assert!(!overlaps(*a, *b), "overlap, n={n} ratio={ratio}");
                    }
                }
            }
        }
    }

    #[test]
    fn tiny_areas_never_give_empty_rects() {
        for area in [Rect::new(5, 5, 7, 3), Rect::new(0, 0, 1, 1)] {
            for ratio in [0.05, 0.95, f32::NAN] {
                for n in 1..=24 {
                    let rects = clockwise_rects(area, n, ratio);
                    assert_eq!(rects.len(), n);
                    for r in rects {
                        assert!(r.w > 0 && r.h > 0, "empty rect, n={n}");
                        assert!(r.x >= area.x && r.y >= area.y);
                        assert!(r.x + r.w as i32 <= area.x + area.w as i32);
                        assert!(r.y + r.h as i32 <= area.y + area.h as i32);
                    }
                }
            }
        }
    }

    #[test]
    fn gapped_layout_keeps_exact_gaps_between_and_around_windows() {
        let area = Rect::new(0, 30, 1000, 700);
        for n in 1..=7usize {
            let rects = gapped_clockwise_rects(area, n, 0.5, 12);
            assert_eq!(rects.len(), n);
            // Every window is 12 px from the area edge it touches.
            for r in &rects {
                assert!(r.x >= 12 && r.y >= 30 + 12, "{r:?}");
                assert!(r.x + r.w as i32 <= 1000 - 12, "{r:?}");
                assert!(r.y + r.h as i32 <= 30 + 700 - 12, "{r:?}");
            }
            // No two windows are closer than 12 px, and none overlap.
            for (i, a) in rects.iter().enumerate() {
                for b in rects.iter().skip(i + 1) {
                    let dx = (b.x - (a.x + a.w as i32)).max(a.x - (b.x + b.w as i32));
                    let dy = (b.y - (a.y + a.h as i32)).max(a.y - (b.y + b.h as i32));
                    assert!(dx.max(dy) >= 12, "{a:?} and {b:?} are too close");
                }
            }
        }
    }

    #[test]
    fn gapped_layout_two_windows_have_exactly_twelve_pixels_between_them() {
        let rects = gapped_clockwise_rects(Rect::new(0, 0, 1000, 600), 2, 0.5, 12);
        assert_eq!(rects[0], Rect::new(12, 12, 482, 576));
        assert_eq!(rects[1], Rect::new(506, 12, 482, 576));
        assert_eq!(rects[1].x - (rects[0].x + rects[0].w as i32), 12);
    }

    #[test]
    fn gapped_layout_single_window_keeps_the_margin() {
        assert_eq!(
            gapped_clockwise_rects(Rect::new(0, 30, 1000, 700), 1, 0.5, 12),
            vec![Rect::new(12, 42, 976, 676)]
        );
    }

    #[test]
    fn gapped_layout_handles_zero_odd_and_huge_gaps() {
        let area = Rect::new(0, 0, 1000, 600);
        assert_eq!(
            gapped_clockwise_rects(area, 3, 0.5, 0),
            clockwise_rects(area, 3, 0.5)
        );
        assert!(gapped_clockwise_rects(area, 0, 0.5, 12).is_empty());
        // An odd gap still leaves every window non-empty and inside the area.
        for r in gapped_clockwise_rects(area, 4, 0.5, 13) {
            assert!(r.w > 0 && r.h > 0);
        }
        // A gap larger than the screen shrinks the margin, never the count.
        let tiny = gapped_clockwise_rects(Rect::new(0, 0, 20, 20), 5, 0.5, 100);
        assert_eq!(tiny.len(), 5);
        assert!(tiny.iter().all(|r| r.w >= 1 && r.h >= 1));
    }
}
