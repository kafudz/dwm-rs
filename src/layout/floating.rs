//! Floating layout: honour the client's stored geometry, but keep it reachable.

use slab::Slab;

use crate::client::Client;
use crate::util::{clamp_i32, Rect};

pub fn floating_rects(area: Rect, keys: &[usize], clients: &Slab<Client>) -> Vec<Rect> {
    keys.iter()
        .map(|&k| {
            let g = clients[k].geom;
            let w = g.w.min(area.w).max(1);
            let h = g.h.min(area.h).max(1);
            Rect::new(
                clamp_i32(g.x, area.x, area.x + area.w as i32 - w as i32),
                clamp_i32(g.y, area.y, area.y + area.h as i32 - h as i32),
                w,
                h,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_offscreen_geometry() {
        let area = Rect::new(0, 20, 1000, 700);
        let mut clients = Slab::new();
        let k = clients.insert(Client::test(1, Rect::new(-500, 9000, 2000, 2000)));
        assert_eq!(
            floating_rects(area, &[k], &clients),
            vec![Rect::new(0, 20, 1000, 700)]
        );
    }
}
