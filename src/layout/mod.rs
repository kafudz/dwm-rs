pub mod floating;
pub mod monocle;
pub mod tile;

use slab::Slab;

use crate::client::Client;
use crate::config::Gaps;
use crate::monitor::Monitor;
use crate::util::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutId {
    Tile,
    Monocle,
    Floating,
}

pub struct LayoutContext<'a> {
    pub monitor: &'a Monitor,
    pub clients: &'a Slab<Client>,
    pub bar_height: u32,
    pub border_px: u16,
    pub gaps: Gaps,
}

pub trait Layout {
    fn symbol(&self) -> &'static str;
    fn arrange(&self, ctx: &LayoutContext) -> Vec<(usize, Rect)>;
}

pub fn layout_by_id(id: LayoutId) -> &'static dyn Layout {
    match id {
        LayoutId::Tile     => &tile::TileLayout,
        LayoutId::Monocle  => &monocle::MonocleLayout,
        LayoutId::Floating => &floating::FloatingLayout,
    }
}

pub fn next_layout(id: LayoutId) -> LayoutId {
    match id {
        LayoutId::Tile     => LayoutId::Monocle,
        LayoutId::Monocle  => LayoutId::Floating,
        LayoutId::Floating => LayoutId::Tile,
    }
}