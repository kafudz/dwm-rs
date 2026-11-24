//! Per-monitor state: geometry, tag selection, layout and focus stack.

use x11rb::protocol::xproto::Window;

use crate::layout::LayoutKind;
use crate::util::{Rect, ALL_TAGS};

pub struct Monitor {
    pub num: usize,
    /// Screen area in root coordinates (excluding the bar).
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
    pub previous_tags: u32,
    pub layout: LayoutKind,
    pub master_count: usize,
    pub master_factor: f32,
    pub status_text: String,
}

impl Monitor {
    pub fn new(num: usize, geometry: Rect, bar_window: Window) -> Self {
        Self {
            num,
            geometry,
            bar_window,
            bar_created: false,
            bar_width: geometry.w,
            bar_y: geometry.y,
            showbar: true,
            clients: Vec::new(),
            stack: Vec::new(),
            selected_tags: ALL_TAGS,
            previous_tags: ALL_TAGS,
            layout: LayoutKind::Tile,
            master_count: 1,
            master_factor: 0.50,
            status_text: String::new(),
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
}
