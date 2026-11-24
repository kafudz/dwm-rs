use super::{Layout, LayoutContext};
use crate::util::Rect;

pub struct FloatingLayout;

impl Layout for FloatingLayout {
    fn symbol(&self) -> &'static str {
        "><>"
    }

    fn arrange(&self, ctx: &LayoutContext) -> Vec<(usize, Rect)> {
        ctx.monitor
            .clients
            .iter()
            .copied()
            .filter(|&k| {
                ctx.clients
                    .get(k)
                    .map_or(false, |c| c.is_visible_on(ctx.monitor.selected_tags))
            })
            .map(|k| (k, ctx.clients[k].geom))
            .collect()
    }
}