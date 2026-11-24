use x11rb::protocol::xproto::Window;
use crate::layout::LayoutId;
use crate::util::Rect;

pub const NUM_TAGS: usize = 9;
pub const TAGMASK: u32 = (1u32 << NUM_TAGS) - 1;

pub struct Monitor {
    pub num: usize,
    pub geometry: Rect,
    pub clients: Vec<usize>,
    pub selected_tags: u32,
    pub previous_tags: u32,
    pub layout: LayoutId,
    pub master_count: usize,
    pub master_factor: f32,
    pub bar_window: Window,
}

impl Monitor {
    pub fn new(num: usize, geometry: Rect, bar_window: Window) -> Self {
        Self {
            num,
            geometry,
            clients: Vec::new(),
            selected_tags: 1,
            previous_tags: 1,
            layout: LayoutId::Tile,
            master_count: 1,
            master_factor: 0.55,
            bar_window,
        }
    }
}          bar_window,
            status_text: String::new(),
        }
    }
}