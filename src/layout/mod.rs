//! Layout algorithms. Geometry calculation is pure and independently testable.

pub mod fibonacci;
pub mod floating;
pub mod monocle;

use slab::Slab;

use crate::client::Client;
use crate::monitor::Monitor;
use crate::util::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    /// Nerd Font glyph plus `S` — Fibonacci spiral: every window takes a share
    /// of the space left by the previous one, turning a quarter each time.
    Spiral,
    /// Nerd Font glyph plus `F` — clients keep their own geometry.
    Floating,
    /// Nerd Font glyph plus `M` — one maximised client at a time.
    Monocle,
}

impl LayoutKind {
    /// Symbols from upstream `config.h`, including the Nerd Font glyphs.
    /// NOTE: restore your original glyph codepoints here; upload stripped them.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Spiral => "  S",
            Self::Floating => "  F",
            Self::Monocle => "  M",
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
    let count = visible.len();
    let rects = match ctx.monitor.layout() {
        // Tiled rectangles describe the available area; the border is part of
        // the client window's X geometry, so it is subtracted here.
        LayoutKind::Spiral => fibonacci::spiral_rects(area, count, ctx.monitor.master_factor)
            .into_iter()
            .map(|r| r.inset_border(ctx.border_px))
            .collect(),
        LayoutKind::Monocle => {
            vec![monocle::monocle_rect(area).inset_border(ctx.border_px); count]
        }
        // Floating rectangles restore the size from before tiling, so every
        // window keeps its original dimensions when this layout is selected.
        LayoutKind::Floating => floating::floating_rects(area, &visible, ctx.clients),
    };

    // The rects are paired with `visible` positionally below. Every layout
    // must return exactly one rect per visible client, otherwise geometry
    // would be applied to the wrong windows. Catch a regression in tests
    // instead of silently mis-mapping.
    debug_assert_eq!(
        rects.len(),
        count,
        "layout returned {} rects for {} visible clients",
        rects.len(),
        count
    );
    visible.into_iter().zip(rects).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbols_match_upstream() {
        assert_eq!(LayoutKind::Spiral.symbol(), "  S");
        assert_eq!(LayoutKind::Floating.symbol(), "  F");
        assert_eq!(LayoutKind::Monocle.symbol(), "  M");
    }

    #[test]
    fn floating_layout_restores_original_size() {
        let mut monitor = Monitor::new(0, Rect::new(0, 20, 1000, 700), 0);
        monitor.set_layout_kind(LayoutKind::Floating);
        let mut client = Client::test(1, Rect::new(100, 100, 320, 240));
        client.geom = Rect::new(0, 20, 500, 680);
        let mut clients = Slab::new();
        let key = clients.insert(client);
        monitor.clients.push(key);
        let ctx = LayoutContext {
            monitor: &monitor,
            clients: &clients,
            border_px: 1,
        };
        assert_eq!(arrange(&ctx), vec![(key, Rect::new(100, 100, 320, 240))]);
    }
}
