//! Managed-client state. No X11 calls live here; this is policy data.

use x11rb::protocol::xproto::Window;

use crate::util::Rect;

/// The subset of `WM_NORMAL_HINTS` dwm honours when sizing tiled clients.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeHints {
    pub min_w: u32,
    pub min_h: u32,
    pub max_w: u32,
    pub max_h: u32,
    pub base_w: u32,
    pub base_h: u32,
    pub width_inc: u32,
    pub height_inc: u32,
}

impl Default for SizeHints {
    fn default() -> Self {
        Self {
            min_w: 0,
            min_h: 0,
            max_w: u32::MAX,
            max_h: u32::MAX,
            base_w: 0,
            base_h: 0,
            width_inc: 0,
            height_inc: 0,
        }
    }
}

impl SizeHints {
    /// Clamp a proposed geometry to the client's size hints, as dwm's
    /// `applysizehints()` does. `interact` is true for interactive move/resize.
    pub fn apply(&self, r: Rect, interact: bool) -> Rect {
        let mut w = r.w.max(1);
        let mut h = r.h.max(1);

        w = w.max(self.min_w).min(self.max_w);
        h = h.max(self.min_h).min(self.max_h);

        if !interact {
            if self.width_inc > 1 {
                let base = self.base_w;
                if w > base {
                    w = base + (w - base + self.width_inc / 2) / self.width_inc * self.width_inc;
                }
            }
            if self.height_inc > 1 {
                let base = self.base_h;
                if h > base {
                    h = base + (h - base + self.height_inc / 2) / self.height_inc * self.height_inc;
                }
            }
        }
        w = w.max(self.min_w).min(self.max_w);
        h = h.max(self.min_h).min(self.max_h);
        Rect::new(r.x, r.y, w, h)
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    pub window: Window,
    /// Current X geometry, border included.
    pub geom: Rect,
    /// Geometry to restore after leaving fullscreen.
    pub restore_geom: Option<Rect>,
    pub tags: u32,
    pub monitor: usize,
    pub hints: SizeHints,
    pub is_floating: bool,
    pub is_fixed: bool,
    pub is_fullscreen: bool,
    pub is_urgent: bool,
    pub is_mapped: bool,
    /// The `dwmstatus` panel itself. It is override-redirect and never managed.
    pub is_status_panel: bool,
    /// A `dwmstatus-popup` client: floated, but placed by its owner.
    pub is_status_popup: bool,
    pub never_focus: bool,
    pub title: String,
}

impl Client {
    pub fn new(window: Window, monitor: usize, tags: u32, geom: Rect) -> Self {
        Self {
            window,
            geom,
            restore_geom: None,
            tags,
            monitor,
            hints: SizeHints::default(),
            is_floating: false,
            is_fixed: false,
            is_fullscreen: false,
            is_urgent: false,
            is_mapped: false,
            is_status_panel: false,
            is_status_popup: false,
            never_focus: false,
            title: String::new(),
        }
    }

    pub fn is_visible_on(&self, selected_tags: u32) -> bool {
        self.tags & selected_tags != 0
    }

    #[cfg(test)]
    pub(crate) fn test(window: Window, geom: Rect) -> Self {
        Self::new(window, 0, 1, geom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_max_and_increment_hints() {
        let h = SizeHints {
            min_w: 100,
            min_h: 50,
            max_w: 400,
            max_h: 300,
            base_w: 10,
            base_h: 10,
            width_inc: 20,
            height_inc: 15,
        };
        // 100 is not on the increment grid (base 10, step 20), so it rounds
        // up to 110; 50 rounds up to 55 for the same reason.
        assert_eq!(
            h.apply(Rect::new(0, 0, 20, 20), false),
            Rect::new(0, 0, 110, 55)
        );
        let capped = h.apply(Rect::new(0, 0, 500, 500), false);
        assert_eq!(capped.w, 400);
        assert!(capped.h <= 300);
        // Interactive resizes ignore increments but still respect min/max.
        assert_eq!(
            h.apply(Rect::new(0, 0, 123, 123), true),
            Rect::new(0, 0, 123, 123)
        );
    }
}
