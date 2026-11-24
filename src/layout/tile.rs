use super::{Layout, LayoutContext};
use crate::util::Rect;

pub struct TileLayout;

impl Layout for TileLayout {
    fn symbol(&self) -> &'static str {
        "[]="
    }

    fn arrange(&self, ctx: &LayoutContext) -> Vec<(usize, Rect)> {
        let visible: Vec<usize> = ctx
            .monitor
            .clients
            .iter()
            .copied()
            .filter(|&k| {
                ctx.clients.get(k).map_or(false, |c| {
                    !c.is_floating
                        && !c.is_fullscreen
                        && c.is_visible_on(ctx.monitor.selected_tags)
                })
            })
            .collect();

        let n = visible.len();
        if n == 0 {
            return Vec::new();
        }

        let bw = ctx.border_px as u32 * 2;
        let area = Rect::new(
            ctx.monitor.geometry.x + ctx.gaps.outer_h as i32,
            ctx.monitor.geometry.y + ctx.bar_height as i32 + ctx.gaps.outer_v as i32,
            ctx.monitor.geometry.w.saturating_sub(ctx.gaps.outer_h * 2),
            ctx.monitor
                .geometry
                .h
                .saturating_sub(ctx.bar_height + ctx.gaps.outer_v * 2),
        );

        if n == 1 {
            return vec![(
                visible[0],
                Rect::new(area.x, area.y, area.w.saturating_sub(bw), area.h.saturating_sub(bw)),
            )];
        }

        let m = ctx.monitor.master_count.min(n);
        let mfact = ctx.monitor.master_factor.clamp(0.05, 0.95);
        let master_w = (area.w as f32 * mfact) as u32;
        let stack_w = area.w - master_w;

        let mut out = Vec::with_capacity(n);

        for (i, &k) in visible[..m].iter().enumerate() {
            let h = area.h / m as u32;
            out.push((
                k,
                Rect::new(
                    area.x,
                    area.y + (i as u32 * h) as i32,
                    master_w.saturating_sub(bw),
                    h.saturating_sub(bw),
                ),
            ));
        }

        let s = n - m;
        for (i, &k) in visible[m..].iter().enumerate() {
            let h = area.h / s as u32;
            out.push((
                k,
                Rect::new(
                    area.x + master_w as i32,
                    area.y + (i as u32 * h) as i32,
                    stack_w.saturating_sub(bw),
                    h.saturating_sub(bw),
                ),
            ));
        }

        out
    }
}