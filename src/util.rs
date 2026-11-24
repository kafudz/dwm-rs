//! Geometry and tag helpers shared by layouts and the window manager.

/// A rectangle in root-window coordinates. `w`/`h` are always >= 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// Shrink by `border_px` on every side. X11 geometry includes the border,
    /// while layout areas describe the full area available to a client.
    pub const fn inset_border(self, border_px: u16) -> Self {
        let b = border_px as u32 * 2;
        Self {
            x: self.x,
            y: self.y,
            w: self.w.saturating_sub(b),
            h: self.h.saturating_sub(b),
        }
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        let x64 = x as i64;
        let y64 = y as i64;
        let rx = self.x as i64;
        let ry = self.y as i64;
        x64 >= rx && y64 >= ry && x64 < rx + self.w as i64 && y64 < ry + self.h as i64
    }
}

pub const NUM_TAGS: usize = 9;
pub const TAGMASK: u32 = (1u32 << NUM_TAGS) - 1;
/// The tag mask used by `view`/`tag` with argument 0: "all tags".
pub const ALL_TAGS: u32 = TAGMASK;

/// Normalise a tag mask: 0 means "all tags", unknown bits are discarded.
pub const fn normalise_tags(mask: u32) -> u32 {
    if mask == 0 {
        ALL_TAGS
    } else {
        mask & TAGMASK
    }
}

pub const fn clamp_u32(v: u32, lo: u32, hi: u32) -> u32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

pub fn clamp_i32(v: i32, lo: i32, hi: i32) -> i32 {
    v.clamp(lo, hi)
}

/// Split `area` into `n` columns of at most `count` pixels each.
/// Used by tests and by the tile layout to avoid rounding drift.
pub fn split_evenly(total: u32, n: usize) -> Vec<u32> {
    if n == 0 {
        return Vec::new();
    }
    let n_u32 = n.min(u32::MAX as usize) as u32;
    let base = total / n_u32;
    let rem = total % n_u32;
    (0..n).map(|i| base + u32::from((i as u32) < rem)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_normalisation() {
        assert_eq!(normalise_tags(0), ALL_TAGS);
        assert_eq!(normalise_tags(1), 1);
        assert_eq!(normalise_tags(1 << 8), 1 << 8);
        assert_eq!(normalise_tags(!0), ALL_TAGS);
    }

    #[test]
    fn inset_never_underflows() {
        assert_eq!(
            Rect::new(10, 20, 100, 50).inset_border(2),
            Rect::new(10, 20, 96, 46)
        );
        assert_eq!(Rect::new(0, 0, 1, 1).inset_border(4), Rect::new(0, 0, 0, 0));
    }

    #[test]
    fn even_split_is_lossless() {
        for total in 0..40 {
            for n in 1..8 {
                let parts = split_evenly(total, n);
                assert_eq!(parts.len(), n);
                assert_eq!(parts.iter().sum::<u32>(), total);
            }
        }
    }

    #[test]
    fn rect_contains() {
        let r = Rect::new(5, 5, 10, 10);
        assert!(r.contains(5, 5));
        assert!(r.contains(14, 14));
        assert!(!r.contains(15, 14));
        assert!(!r.contains(4, 6));
    }
}

