//! Fibonacci (golden-spiral) layout.
//!
//! The first client takes the left part of the screen. Each following client
//! takes a part of whatever is left, turning a quarter each time: left, top,
//! right, bottom, left, ... The last client gets all the space that remains,
//! so the windows wind inwards like a spiral.

use crate::util::{clamp_u32, Rect};

/// Lower and upper bound for the split ratio, shared with `set_mfact`.
const MIN_RATIO: f32 = 0.05;
const MAX_RATIO: f32 = 0.95;

/// Size of the part cut off a side of length `len`. Never zero unless `len`
/// is, and never larger than `len`.
fn cut(len: u32, ratio: f32) -> u32 {
    let part = (len as f32 * ratio).round() as u32;
    clamp_u32(part, 1, len.saturating_sub(1).max(1)).min(len)
}

/// Split `area` into `n` rectangles that tile it exactly once.
///
/// `ratio` is the share of the remaining space every new window takes
/// (0.5 gives the classic halving spiral); it is clamped to `[0.05, 0.95]`.
pub fn spiral_rects(area: Rect, n: usize, ratio: f32) -> Vec<Rect> {
    let ratio = ratio.clamp(MIN_RATIO, MAX_RATIO);
    let mut rest = area;
    let mut out = Vec::with_capacity(n);

    for i in 0..n {
        if i + 1 == n {
            out.push(rest);
            break;
        }
        match i % 4 {
            // Left of what remains.
            0 => {
                let w = cut(rest.w, ratio);
                out.push(Rect::new(rest.x, rest.y, w, rest.h));
                rest = Rect::new(rest.x + w as i32, rest.y, rest.w - w, rest.h);
            }
            // Top.
            1 => {
                let h = cut(rest.h, ratio);
                out.push(Rect::new(rest.x, rest.y, rest.w, h));
                rest = Rect::new(rest.x, rest.y + h as i32, rest.w, rest.h - h);
            }
            // Right.
            2 => {
                let w = cut(rest.w, ratio);
                out.push(Rect::new(rest.x + (rest.w - w) as i32, rest.y, w, rest.h));
                rest = Rect::new(rest.x, rest.y, rest.w - w, rest.h);
            }
            // Bottom.
            _ => {
                let h = cut(rest.h, ratio);
                out.push(Rect::new(rest.x, rest.y + (rest.h - h) as i32, rest.w, h));
                rest = Rect::new(rest.x, rest.y, rest.w, rest.h - h);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlaps(a: Rect, b: Rect) -> bool {
        a.x < b.x + b.w as i32
            && b.x < a.x + a.w as i32
            && a.y < b.y + b.h as i32
            && b.y < a.y + a.h as i32
    }

    #[test]
    fn no_clients_gives_no_rects() {
        assert!(spiral_rects(Rect::new(0, 0, 100, 100), 0, 0.5).is_empty());
    }

    #[test]
    fn single_client_fills_area() {
        let area = Rect::new(0, 20, 1000, 700);
        assert_eq!(spiral_rects(area, 1, 0.5), vec![area]);
    }

    #[test]
    fn two_clients_split_left_and_right() {
        let rects = spiral_rects(Rect::new(0, 0, 1000, 600), 2, 0.5);
        assert_eq!(
            rects,
            vec![Rect::new(0, 0, 500, 600), Rect::new(500, 0, 500, 600)]
        );
    }

    #[test]
    fn four_clients_wind_clockwise_inwards() {
        let rects = spiral_rects(Rect::new(0, 0, 1000, 600), 4, 0.5);
        assert_eq!(
            rects,
            vec![
                Rect::new(0, 0, 500, 600),     // left half
                Rect::new(500, 0, 500, 300),   // top of the right half
                Rect::new(750, 300, 250, 300), // right of the bottom quarter
                Rect::new(500, 300, 250, 300), // what is left
            ]
        );
    }

    #[test]
    fn fifth_client_goes_below_the_fourth_turn() {
        let rects = spiral_rects(Rect::new(0, 0, 1000, 600), 5, 0.5);
        assert_eq!(rects[3], Rect::new(500, 450, 250, 150));
        assert_eq!(rects[4], Rect::new(500, 300, 250, 150));
    }

    #[test]
    fn rects_cover_the_area_exactly_without_overlap() {
        let area = Rect::new(10, 20, 1001, 703);
        for ratio in [0.05, 0.3, 0.5, 0.55, 0.95, 10.0, -1.0] {
            for n in 1..=16 {
                let rects = spiral_rects(area, n, ratio);
                assert_eq!(rects.len(), n);
                let total: u64 = rects.iter().map(|r| u64::from(r.w) * u64::from(r.h)).sum();
                assert_eq!(total, u64::from(area.w) * u64::from(area.h), "n={n}");
                for (i, a) in rects.iter().enumerate() {
                    assert!(a.w > 0 && a.h > 0, "empty rect, n={n} i={i}");
                    assert!(a.x >= area.x && a.y >= area.y);
                    assert!(a.x + a.w as i32 <= area.x + area.w as i32);
                    assert!(a.y + a.h as i32 <= area.y + area.h as i32);
                    for b in &rects[i + 1..] {
                        assert!(!overlaps(*a, *b), "overlap, n={n} ratio={ratio}");
                    }
                }
            }
        }
    }
}
