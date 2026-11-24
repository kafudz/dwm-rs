use x11rb::protocol::xproto::Window;
use crate::util::Rect;

#[derive(Debug, Clone)]
pub struct Client {
    pub window: Window,
    pub monitor: usize,
    pub tags: u32,
    pub is_floating: bool,
    pub is_fixed: bool,
    pub is_urgent: bool,
    pub is_fullscreen: bool,
    pub is_mapped: bool,
    pub geom: Rect,
    pub old_geom: Rect,
}

impl Client {
    pub fn new(window: Window, monitor: usize, tags: u32, floating: bool, geom: Rect) -> Self {
        Self {
            window,
            monitor,
            tags,
            is_floating: floating,
            is_fixed: false,
            is_urgent: false,
            is_fullscreen: false,
            is_mapped: false,
            geom,
            old_geom: geom,
        }
    }

    pub fn is_visible_on(&self, selected_tags: u32) -> bool {
        (self.tags & selected_tags) != 0
    }
}{
        (self.tags & selected_tags) != 0
    }
}