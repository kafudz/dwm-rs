//! Layout algorithms. Geometry calculation is pure and independently testable.

pub mod clockwise;
pub mod floating;
pub mod monocle;

use slab::Slab;

use crate::client::Client;
use crate::monitor::Monitor;
use crate::util::Rect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutKind {
    /// Tiling Nerd Font glyph plus `C` — two columns filled clockwise: left,
    /// right, below right, below left, and so on.
    Clockwise,
    /// Floating Nerd Font glyph plus `F` — clients keep their own geometry.
    Floating,
    /// Monocle Nerd Font glyph plus `M` — one maximised client at a time.
    Monocle,
    /// Grid Nerd Font glyph plus `G` — the clockwise tiling layout with
    /// [`WINDOW_GAP_PX`] pixels between windows and around the screen edge.
    ClockwiseGaps,
}

/// Space between tiled windows, and between windows and the screen edge, in
/// the gapped tiling layout.
pub const WINDOW_GAP_PX: u32 = 12;

impl LayoutKind {
    /// Symbols from upstream `config.h`, including the Nerd Font glyphs.
    /// Escapes keep the codepoints intact when the source is copied through
    /// tools that strip literal private-use characters.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Clockwise => "\u{e62a}  C",
            Self::Floating => "\u{f2d2}  F",
            Self::Monocle => "\u{eb7f}  M",
            Self::ClockwiseGaps => "\u{f00a}  G",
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
        LayoutKind::Clockwise => clockwise::clockwise_rects(area, count, ctx.monitor.master_factor)
            .into_iter()
            .map(|r| r.inset_border(ctx.border_px))
            .collect(),
        LayoutKind::ClockwiseGaps => {
            clockwise::gapped_clockwise_rects(area, count, ctx.monitor.master_factor, WINDOW_GAP_PX)
                .into_iter()
                .map(|r| r.inset_border(ctx.border_px))
                .collect()
        }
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
        assert_eq!(LayoutKind::Clockwise.symbol(), "\u{e62a}  C");
        assert_eq!(LayoutKind::Floating.symbol(), "\u{f2d2}  F");
        assert_eq!(LayoutKind::Monocle.symbol(), "\u{eb7f}  M");
        assert_eq!(LayoutKind::ClockwiseGaps.symbol(), "\u{f00a}  G");
        for symbol in [
            LayoutKind::Clockwise.symbol(),
            LayoutKind::Floating.symbol(),
            LayoutKind::Monocle.symbol(),
            LayoutKind::ClockwiseGaps.symbol(),
        ] {
            assert!(symbol
                .chars()
                .next()
                .is_some_and(|c| ('\u{e000}'..='\u{f8ff}').contains(&c)));
            assert!(symbol.ends_with(|c: char| c.is_ascii_uppercase()));
        }
    }

    #[test]
    fn gapped_layout_is_tiling_with_twelve_pixel_gaps() {
        assert_eq!(WINDOW_GAP_PX, 12);
        assert!(LayoutKind::ClockwiseGaps.has_arrange());
        let mut monitor = Monitor::new(0, Rect::new(0, 20, 1000, 700), 0);
        monitor.set_layout_kind(LayoutKind::ClockwiseGaps);
        let mut clients = Slab::new();
        for id in [1, 2] {
            let key = clients.insert(Client::test(id, Rect::new(0, 0, 100, 100)));
            monitor.clients.push(key);
        }
        let ctx = LayoutContext {
            monitor: &monitor,
            clients: &clients,
            border_px: 1,
        };
        let placed = arrange(&ctx);
        assert_eq!(placed.len(), 2);
        let (a, b) = (placed[0].1, placed[1].1);
        // The outer edges include the 1 px border: 12 px gap measured between
        // the bordered windows, so the window gaps differ from the geometry
        // by exactly the border on each side.
        let a_outer_right = a.x + a.w as i32 + 2;
        assert_eq!(b.x - a_outer_right, 12);
        assert_eq!(a.x, 12);
        assert_eq!(a.y, 20 + 12);
        // Plain tiling touches: no gap at all between its windows.
        monitor.set_layout_kind(LayoutKind::Clockwise);
        let plain = arrange(&LayoutContext {
            monitor: &monitor,
            clients: &clients,
            border_px: 1,
        });
        let (pa, pb) = (plain[0].1, plain[1].1);
        assert_eq!(pb.x - (pa.x + pa.w as i32 + 2), 0);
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
