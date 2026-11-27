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
}
