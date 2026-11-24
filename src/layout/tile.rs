//! The classic dwm tile layout: a master column and a stack column.

use crate::util::{clamp_u32, split_evenly, Rect};

/// Split `area` into an optional master column and a stack column.
///
/// `nmaster` is clamped to `n`; `mfact` is clamped to the documented
/// `[0.05, 0.95]` range. The returned rectangles tile `area` exactly once.
pub fn tile_rects(area: Rect, n: usize, nmaster: usize, mfact: f32) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![area];
    }

    // Upstream allows nmaster==0: every tiled client lives in the stack.
    let m = nmaster.min(n);
    let factor = mfact.clamp(0.05, 0.95);
    let master_w = if m == n {
        area.w
    } else if m == 0 {
        0
    } else {
        clamp_u32((area.w as f32 * factor) as u32, 1, area.w.saturating_sub(1))
    };
    let stack_w = area.w - master_w;

    let mut out = Vec::with_capacity(n);
    let mut y = area.y;

    for h in split_evenly(area.h, m) {
        out.push(Rect::new(area.x, y, master_w, h));
        y += h as i32;
    }

    y = area.y;
    for h in split_evenly(area.h, n - m) {
        out.push(Rect::new(area.x + master_w as i32, y, stack_w, h));
        y += h as i32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_client_fills_area() {
        assert_eq!(
            tile_rects(Rect::new(0, 20, 1000, 700), 1, 1, 0.55),
            vec![Rect::new(0, 20, 1000, 700)]
        );
    }

    #[test]
    fn master_and_stack_cover_area_without_gaps() {
        let area = Rect::new(0, 20, 1000, 700);
        for n in 2..12 {
            for nmaster in 1..=n {
                let rects = tile_rects(area, n, nmaster, 0.55);
                assert_eq!(rects.len(), n);
                let master_w = rects[0].w;
                assert!(rects[..nmaster]
                    .iter()
                    .all(|r| r.x == area.x && r.w == master_w));
                assert!(rects[nmaster..]
                    .iter()
                    .all(|r| r.x == area.x + master_w as i32));
                assert_eq!(rects[..nmaster].iter().map(|r| r.h).sum::<u32>(), area.h);
                if nmaster < n {
                    assert_eq!(rects[nmaster..].iter().map(|r| r.h).sum::<u32>(), area.h);
                }
            }
        }
    }

    #[test]
    fn mfact_is_clamped_and_nmaster_capped() {
        let area = Rect::new(0, 0, 1000, 600);
        let wide = tile_rects(area, 2, 1, 10.0);
        assert!(wide[0].w < area.w);
        let narrow = tile_rects(area, 2, 1, -10.0);
        assert!(narrow[0].w >= 50);
        // More masters than clients degrades to "all master"; zero masters
        // is upstream's way of giving every client the stack column.
        assert!(tile_rects(area, 2, 99, 0.55).iter().all(|r| r.w == area.w));
        assert!(tile_rects(area, 2, 0, 0.55)
            .iter()
            .all(|r| r.x == area.x && r.w == area.w));
    }
}
