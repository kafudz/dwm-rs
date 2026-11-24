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
    /// Nerd Font glyph plus `T` — master/stack layout.
    Tile,
    /// Nerd Font glyph plus `F` — clients keep their own geometry.
    Floating,
    /// Nerd Font glyph plus `M` — one maximised client at a time.
    Monocle,
}

impl LayoutKind {
    /// Symbols from upstream `config.h`, including the Nerd Font glyphs.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Tile => "  T",
            Self::Floating => "  F",
            Self::Monocle => "  M",
        }
    }

    /// Upstream's floating layout has a null `arrange` callback.
    pub const fn has_arrange(self) -> bool {
        !matches!(self, Self::Floating)
    }
}

pub struct LayoutContext<'a> {
    pub monitor: &'a Monitor,
    pub clients: &'a Slab<Client>,
    pub border_px: u16,
}

/// Return the geometry for every visible, tiled client on `ctx.monitor`.
/// Floating and fullscreen clients are deliberately omitted: `Wm::arrange`
/// handles them separately.
pub fn arrange(ctx: &LayoutContext<'_>) -> Vec<(usize, Rect)> {
    // Upstream tiles clients in `m->clients` order (the focus stack is a
    // separate list used only by focusstack).
    let visible: Vec<usize> = ctx
        .monitor
        .clients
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

    // `Monitor::geometry` is already the work area: the bar has been reserved
    // by `sync_geometry`, so subtracting it again would shrink every layout.
    let area = ctx.monitor.geometry;

    let rects = match ctx.monitor.layout() {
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
        assert_eq!(LayoutKind::Tile.symbol(), "  T");
        assert_eq!(LayoutKind::Floating.symbol(), "  F");
        assert_eq!(LayoutKind::Monocle.symbol(), "  M");
    }
}
