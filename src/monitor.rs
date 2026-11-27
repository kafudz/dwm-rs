//! Per-monitor state: geometry, tag selection, layouts and focus stack.

use x11rb::protocol::xproto::Window;

use crate::layout::LayoutKind;
use crate::util::{Rect, NUM_TAGS, TAGMASK};

/// `(has_arrange, raised client, tiled order, bar window, bar visibility)`
pub(crate) type RestackSignature = (bool, Option<usize>, Vec<usize>, Window, bool);

/// Settings every workspace (tag) keeps for itself, as in dwm's `pertag` patch.
/// The matching fields on [`Monitor`] always hold the active workspace's
/// values; they are saved here when leaving it and restored when entering one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TagSettings {
    pub master_count: usize,
    pub master_factor: f32,
    pub layout_slots: [LayoutKind; 2],
    pub selected_layout: usize,
    pub showbar: bool,
}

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
    /// Last bar geometry and map state actually applied to X, so repeated
    /// layout/tag passes do not generate another Configure/MapNotify storm.
    pub(crate) bar_applied: Option<(Rect, bool)>,
    /// Last stacking order actually applied to X. Repeating the same order on
    /// every layout pass generated a ConfigureNotify storm.
    pub(crate) restack_applied: Option<RestackSignature>,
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
    /// Saved settings per workspace. Slot `0` is the "all tags" view and slot
    /// `n` is tag `n` (see [`Monitor::tag_slot`]).
    pub pertag: [TagSettings; NUM_TAGS + 1],
    /// Slot whose settings are currently live in the fields above.
    pub current_tag: usize,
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
            bar_applied: None,
            restack_applied: None,
            showbar: true,
            clients: Vec::new(),
            stack: Vec::new(),
            selected_tags: 1,
            previous_tags: 1,
            selected_tagset: 0,
            layout_slots: [LayoutKind::Clockwise, LayoutKind::Monocle],
            selected_layout: 0,
            master_count: 1,
            master_factor: 0.50,
            pertag: [TagSettings {
                master_count: 1,
                master_factor: 0.50,
                layout_slots: [LayoutKind::Clockwise, LayoutKind::Monocle],
                selected_layout: 0,
                showbar: true,
            }; NUM_TAGS + 1],
            current_tag: 1,
            status_text: String::new(),
        }
    }

    /// The live per-workspace settings.
    fn settings(&self) -> TagSettings {
        TagSettings {
            master_count: self.master_count,
            master_factor: self.master_factor,
            layout_slots: self.layout_slots,
            selected_layout: self.selected_layout,
            showbar: self.showbar,
        }
    }

    /// Start every workspace from the monitor's current settings. Call once
    /// after the configured defaults have been applied.
    pub fn init_per_tag(&mut self) {
        self.pertag = [self.settings(); NUM_TAGS + 1];
        self.current_tag = Self::tag_slot(self.selected_tags);
    }

    /// Which saved slot a tag selection belongs to: `0` for all tags, otherwise
    /// the lowest selected tag (1-based), like upstream `pertag->curtag`.
    pub fn tag_slot(mask: u32) -> usize {
        let mask = mask & TAGMASK;
        if mask == 0 || mask == TAGMASK {
            0
        } else {
            mask.trailing_zeros() as usize + 1
        }
    }

    /// Call after `selected_tags` changed. Saves the settings of the workspace
    /// being left and loads those of the one being entered. Returns `true` when
    /// the bar visibility differs, so the caller must re-place the bar.
    pub fn switch_tag_settings(&mut self) -> bool {
        let next = Self::tag_slot(self.selected_tags);
        if next == self.current_tag {
            return false;
        }
        self.pertag[self.current_tag] = self.settings();
        let was_visible = self.showbar;
        self.current_tag = next;
        let saved = self.pertag[next];
        self.master_count = saved.master_count;
        self.master_factor = saved.master_factor;
        self.layout_slots = saved.layout_slots;
        self.selected_layout = saved.selected_layout;
        self.showbar = saved.showbar;
        was_visible != self.showbar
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
            // Safety clamp: prevent underflow if bar_height > monitor height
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
    fn tag_slots_follow_the_lowest_selected_tag() {
        assert_eq!(Monitor::tag_slot(0b1), 1);
        assert_eq!(Monitor::tag_slot(0b100), 3);
        assert_eq!(Monitor::tag_slot(0b110), 2);
        assert_eq!(Monitor::tag_slot(TAGMASK), 0);
    }

    #[test]
    fn every_workspace_keeps_its_own_settings() {
        let mut m = Monitor::new(0, Rect::new(0, 0, 800, 600), 1);
        m.init_per_tag();
        // Tag 1: three masters, monocle.
        m.master_count = 3;
        m.set_layout_kind(LayoutKind::Monocle);
        // Tag 2 starts from the defaults, untouched by tag 1.
        m.selected_tags = 1 << 1;
        m.switch_tag_settings();
        assert_eq!(m.master_count, 1);
        assert_eq!(m.layout(), LayoutKind::Clockwise);
        m.master_factor = 0.7;
        m.showbar = false;
        // Back on tag 1 everything is as it was left, including the bar.
        m.selected_tags = 1;
        assert!(m.switch_tag_settings());
        assert_eq!(m.master_count, 3);
        assert_eq!(m.layout(), LayoutKind::Monocle);
        assert!((m.master_factor - 0.5).abs() < 1e-6);
        assert!(m.showbar);
        m.selected_tags = 1 << 1;
        assert!(m.switch_tag_settings());
        assert!((m.master_factor - 0.7).abs() < 1e-6);
        assert!(!m.showbar);
    }

    #[test]
    fn adding_a_tag_to_the_view_keeps_the_same_settings() {
        let mut m = Monitor::new(0, Rect::new(0, 0, 800, 600), 1);
        m.init_per_tag();
        m.master_count = 2;
        m.selected_tags = 0b11;
        assert!(!m.switch_tag_settings());
        assert_eq!(m.master_count, 2);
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
