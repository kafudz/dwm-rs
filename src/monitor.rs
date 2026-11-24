//! Per-monitor state: geometry, tag selection, layouts and focus stack.

use x11rb::protocol::xproto::Window;

use crate::layout::LayoutKind;
use crate::util::Rect;

pub struct Monitor {
    pub num: usize,
    /// Full output rectangle, including the bar.
    pub full_geometry: Rect,
    /// Work area in root coordinates (excluding the bar when shown).
    pub geometry: Rect,
    pub bar_window: Window,
    /// Whether `CreateWindow` has already been issued for `bar_window`.
    pub bar_created: bool,
    pub bar_width: u32,
    pub bar_y: i32,
    pub showbar: bool,
    /// Every client assigned to this monitor, in insertion order.
    pub clients: Vec<usize>,
    /// Focus order, most recently focused first.
    pub stack: Vec<usize>,
    pub selected_tags: u32,
    /// The inactive tag set, i.e. upstream `tagset[seltags ^ 1]`.
    pub previous_tags: u32,
    /// Which of the two tag slots is active (`seltags` upstream).
    pub selected_tagset: usize,
    /// The two layouts remembered per monitor, as upstream's `lt[2]`.
    pub layout_slots: [LayoutKind; 2],
    pub selected_layout: usize,
    pub master_count: usize,
    pub master_factor: f32,
    pub status_text: String,
}

impl Monitor {
    pub fn new(num: usize, geometry: Rect, bar_window: Window) -> Self {
        Self {
            num,
            full_geometry: geometry,
            geometry,
            bar_window,
            bar_created: false,
            bar_width: geometry.w,
            bar_y: geometry.y,
            showbar: true,
            clients: Vec::new(),
            stack: Vec::new(),
            selected_tags: 1,
            previous_tags: 1,
            selected_tagset: 0,
            layout_slots: [LayoutKind::Tile, LayoutKind::Monocle],
            selected_layout: 0,
            master_count: 1,
            master_factor: 0.50,
            status_text: String::new(),
        }
    }

    /// The layout currently in use on this monitor.
    pub fn layout(&self) -> LayoutKind {
        self.layout_slots[self.selected_layout.min(1)]
    }

    /// Upstream `setlayout()`: choose a slot, switching slots when the
    /// requested layout is not already selected.
    pub fn set_layout_kind(&mut self, kind: LayoutKind) {
        self.selected_layout = self.selected_layout.min(1);
        if self.layout() != kind {
            self.selected_layout ^= 1;
        }
        self.layout_slots[self.selected_layout.min(1)] = kind;
    }

    /// Upstream `setlayout(NULL)`: switch to the other remembered layout.
    pub fn toggle_layout_slot(&mut self) {
        self.selected_layout = (self.selected_layout.min(1)) ^ 1;
    }

    /// Recompute the work area from the full output geometry. This is
    /// idempotent, unlike incrementally adding/removing the bar height.
    pub fn sync_geometry(&mut self, bar_height: u32, top_bar: bool) {
        self.bar_width = self.full_geometry.w;
        let full_y = self.full_geometry.y as i64;
        let full_h = self.full_geometry.h as i64;
        let bh = bar_height as i64;
        let bar_y = if top_bar {
            full_y
        } else {
            full_y + full_h - bh
        };
        self.bar_y = bar_y.clamp(i32::MIN as i64, i32::MAX as i64) as i32;

        self.geometry = self.full_geometry;
        if self.showbar {
            if top_bar {
                let next_y = full_y + bh;
                self.geometry.y = next_y.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            }
            self.geometry.h = self.geometry.h.saturating_sub(bar_height);
        }
    }

    pub fn attach(&mut self, key: usize) {
        if !self.clients.contains(&key) {
            self.clients.push(key);
        }
        self.detach_stack(key);
        self.stack.insert(0, key);
    }

    pub fn detach(&mut self, key: usize) {
        self.clients.retain(|&k| k != key);
        self.detach_stack(key);
    }

    pub fn detach_stack(&mut self, key: usize) {
        self.stack.retain(|&k| k != key);
    }

    /// Raise `key` to the head of the focus stack.
    pub fn raise(&mut self, key: usize) {
        self.detach_stack(key);
        self.stack.insert(0, key);
    }

    pub fn visible_clients(&self) -> impl Iterator<Item = usize> + '_ {
        self.stack.iter().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_stack_operations() {
        let mut m = Monitor::new(0, Rect::new(0, 0, 800, 600), 1);
        m.attach(1);
        m.attach(2);
        m.attach(3);
        assert_eq!(m.stack, vec![3, 2, 1]);
        m.raise(1);
        assert_eq!(m.stack, vec![1, 3, 2]);
        m.detach(3);
        assert_eq!(m.stack, vec![1, 2]);
        assert_eq!(m.clients, vec![1, 2]);
    }

    #[test]
    fn geometry_sync_is_idempotent() {
        let mut m = Monitor::new(0, Rect::new(0, 0, 800, 600), 1);
        m.sync_geometry(29, true);
        assert_eq!(m.geometry, Rect::new(0, 29, 800, 571));
        m.sync_geometry(29, true);
        assert_eq!(m.geometry, Rect::new(0, 29, 800, 571));
        m.showbar = false;
        m.sync_geometry(29, true);
        assert_eq!(m.geometry, Rect::new(0, 0, 800, 600));
    }
}

