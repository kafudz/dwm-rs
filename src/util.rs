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
}n inset(&self, top: u32, all: u32) -> Self {
        Self {
            x: self.x + all as i32,
            y: self.y + top as i32,
            w: self.w.saturating_sub(all * 2),
            h: self.h.saturating_sub(top + all),
        }
    }

    pub fn inset_border(&self, bw: u16) -> Self {
        let b = bw as u32 * 2;
        Self {
            x: self.x,
            y: self.y,
            w: self.w.saturating_sub(b),
            h: self.h.saturating_sub(b),
        }
    }
}

pub fn clamp_u32(v: u32, lo: u32, hi: u32) -> u32 {
    v.max(lo).min(hi)
}