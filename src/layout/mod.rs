//! Layout algorithms. Geometry calculation is pure and independently testable.

pub mod floating;
pub mod monocle;
pub mod tile;

use slab::Slab;

use crate::client::Client;
use crate::monitor::Monitor;
use crate::util::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    /// `[]=` — master/stack layout.
    Tile,
    /// `><>` — clients keep their own geometry.
    Floating,
    /// `[M]` — one maximised client at a time.
    Monocle,
}

impl LayoutKind {
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Tile => "[]=",
            Self::Floating => "><>",
            Self::Monocle => "[M]",
        }
    }
}

pub struct LayoutContext<'a> {
    pub monitor: &'a Monitor,
    pub clients: &'a Slab<Client>,
    pub bar_height: u32,
    pub border_px: u16,
}

/// Return the geometry for every visible, tiled client on `ctx.monitor`.
/// Floating and fullscreen clients are deliberately omitted: `Wm::arrange`
/// handles them separately.
pub fn arrange(ctx: &LayoutContext<'_>) -> Vec<(usize, Rect)> {
    let visible: Vec<usize> = ctx
        .monitor
        .stack
        .iter()
        .copied()
        .filter(|&k| {
            ctx.clients.get(k).is_some_and(|c| {
                !c.is_floating && !c.is_fullscreen && c.is_visible_on(ctx.monitor.selected_tags)
            })
        })
        .collect();

    if visible.is_empty() {
        return Vec::new();
    }

    let area = Rect::new(
        ctx.monitor.geometry.x,
        ctx.monitor.geometry.y + ctx.bar_height as i32,
        ctx.monitor.geometry.w,
        ctx.monitor.geometry.h.saturating_sub(ctx.bar_height),
    );

    let rects = match ctx.monitor.layout {
        // Tiled rectangles describe the available area; the border is part of
        // the client window's X geometry, so it is subtracted here.
        LayoutKind::Tile => tile::tile_rects(
            area,
            visible.len(),
            ctx.monitor.master_count,
            ctx.monitor.master_factor,
        )
        .into_iter()
        .map(|r| r.inset_border(ctx.border_px))
        .collect(),
        LayoutKind::Monocle => {
            vec![monocle::monocle_rect(area).inset_border(ctx.border_px); visible.len()]
        }
        // Floating rectangles come straight from the client's stored X
        // geometry, which already includes its border.
        LayoutKind::Floating => floating::floating_rects(area, &visible, ctx.clients),
    };

    visible.into_iter().zip(rects).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_match_upstream() {
        assert_eq!(LayoutKind::Tile.symbol(), "[]=");
        assert_eq!(LayoutKind::Floating.symbol(), "><>");
        assert_eq!(LayoutKind::Monocle.symbol(), "[M]");
    }
}
