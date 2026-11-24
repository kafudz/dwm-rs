use super::{Layout, LayoutContext};
use crate::util::Rect;

pub struct MonocleLayout;

impl Layout for MonocleLayout {
    fn symbol(&self) -> &'static str {
        "[M]"
    }

    fn arrange(&self, ctx: &LayoutContext) -> Vec<(usize, Rect)> {
        let bw = ctx.border_px as u32 * 2;
        let area = Rect::new(
            ctx.monitor.geometry.x,
            ctx.monitor.geometry.y + ctx.bar_height as i32,
            ctx.monitor.geometry.w.saturating_sub(bw),
            ctx.monitor.geometry.h.saturating_sub(ctx.bar_height + bw),
        );

        ctx.monitor
            .clients
            .iter()
            .copied()
            .filter(|&k| {
                ctx.clients.get(k).map_or(false, |c| {
                    !c.is_floating && !c.is_fullscreen && c.is_visible_on(ctx.monitor.selected_tags)
                })
            })
            .map(|k| (k, area))
            .collect()
    }
}