//! RandR monitor discovery and geometry updates. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    /// Return the geometry of every active RandR monitor.
    ///
    /// RandR 1.5's `GetMonitors` is preferred: it already collapses cloned
    /// outputs into one logical monitor. Servers without that request are
    /// handled by walking connected outputs and resolving their CRTC, which
    /// avoids treating disabled CRTCs and disconnected outputs as screens.
    /// An empty result tells the caller to fall back to the root window.
    pub(crate) fn randr_monitor_rects(&self) -> Vec<Rect> {
        if !self.randr {
            return Vec::new();
        }
        let mut rects = Vec::new();
        if let Ok(cookie) = self.conn.randr_get_monitors(self.root, true) {
            if let Ok(reply) = cookie.reply() {
                for mon in reply.monitors {
                    if mon.width > 0 && mon.height > 0 {
                        rects.push(Rect::new(
                            mon.x as i32,
                            mon.y as i32,
                            mon.width as u32,
                            mon.height as u32,
                        ));
                    }
                }
            }
        }
        if rects.is_empty() {
            if let Ok(cookie) = self.conn.randr_get_screen_resources_current(self.root) {
                if let Ok(resources) = cookie.reply() {
                    let mut seen_crtcs = Vec::new();
                    for output in resources.outputs {
                        let Ok(cookie) =
                            self.conn.randr_get_output_info(output, x11rb::CURRENT_TIME)
                        else {
                            continue;
                        };
                        let Ok(info) = cookie.reply() else {
                            continue;
                        };
                        if info.connection != x11rb::protocol::randr::Connection::CONNECTED
                            || info.crtc == 0
                            || seen_crtcs.contains(&info.crtc)
                        {
                            continue;
                        }
                        seen_crtcs.push(info.crtc);
                        let Ok(cookie) = self
                            .conn
                            .randr_get_crtc_info(info.crtc, x11rb::CURRENT_TIME)
                        else {
                            continue;
                        };
                        let Ok(crtc) = cookie.reply() else {
                            continue;
                        };
                        if crtc.width > 0 && crtc.height > 0 {
                            rects.push(Rect::new(
                                crtc.x as i32,
                                crtc.y as i32,
                                crtc.width as u32,
                                crtc.height as u32,
                            ));
                        }
                    }
                }
            }
        }
        normalize_rects(rects)
    }

    /// Detect active RandR monitors and rebuild our monitors when the geometry
    /// changes. Falls back to a single monitor when RandR is unavailable.
    pub fn update_geometry(&mut self) -> Result<()> {
        let mut rects = self.randr_monitor_rects();
        if rects.is_empty() {
            rects.push(self.screen_rect);
        }
        if rects.len() == self.monitors.len()
            && rects
                .iter()
                .zip(&self.monitors)
                .all(|(a, m)| *a == m.full_geometry)
        {
            return Ok(());
        }

        // Preserve all per-monitor state across hotplug. Upstream's
        // updategeom() keeps the same Monitor objects; rebuilding them from
        // scratch here would silently reset tags, layouts and the focus stack.
        let old_monitors = std::mem::take(&mut self.monitors);
        let last = old_monitors.len().saturating_sub(1);
        let mut monitors = Vec::with_capacity(rects.len());
        for (i, rect) in rects.into_iter().enumerate() {
            let old = old_monitors.get(i).or_else(|| old_monitors.get(last));
            let win = if i < old_monitors.len() {
                old_monitors[i].bar_window
            } else {
                self.conn.generate_id()?
            };
            let mut mon = Monitor::new(i, rect, win);
            if let Some(old) = old {
                mon.bar_created = i < old_monitors.len() && old.bar_created;
                mon.master_count = old.master_count;
                mon.master_factor = old.master_factor;
                mon.layout_slots = old.layout_slots;
                mon.selected_layout = old.selected_layout;
                mon.selected_tags = old.selected_tags;
                mon.previous_tags = old.previous_tags;
                mon.selected_tagset = old.selected_tagset;
                mon.pertag = old.pertag;
                mon.current_tag = old.current_tag;
                mon.status_text = old.status_text.clone();
                mon.showbar = old.showbar;
                if old.full_geometry == rect {
                    // An unchanged output keeps its applied caches; otherwise
                    // the first arrange after hotplug would reconfigure it.
                    mon.bar_applied = old.bar_applied;
                    mon.restack_applied = old.restack_applied.clone();
                }
            }
            monitors.push(mon);
        }

        // Release bar windows belonging to outputs that disappeared.
        for old in old_monitors.iter().skip(monitors.len()) {
            if old.bar_created {
                self.conn.destroy_window(old.bar_window).ok();
            }
        }

        // Remap client monitor indices and rebuild insertion/focus order.
        let new_last = monitors.len().saturating_sub(1);
        for (_, client) in self.clients.iter_mut() {
            client.monitor = client.monitor.min(new_last);
        }
        for (new_idx, mon) in monitors.iter_mut().enumerate() {
            if let Some(old) = old_monitors.get(new_idx) {
                mon.clients = old
                    .clients
                    .iter()
                    .copied()
                    .filter(|k| self.clients.contains(*k))
                    .collect();
                mon.stack = old
                    .stack
                    .iter()
                    .copied()
                    .filter(|k| self.clients.contains(*k))
                    .collect();
            }
        }
        // Clients from removed outputs move to the last output. Iterate in
        // reverse so the old head stays at the head of the merged stack.
        for old_idx in (0..old_monitors.len()).rev() {
            if old_idx < monitors.len() {
                continue;
            }
            let target = new_last;
            for &k in old_monitors[old_idx].clients.iter().rev() {
                if self.clients.contains(k) && !monitors[target].clients.contains(&k) {
                    monitors[target].clients.push(k);
                }
            }
            for &k in old_monitors[old_idx].stack.iter().rev() {
                if self.clients.contains(k) {
                    monitors[target].attach(k);
                }
            }
        }

        let old_count = old_monitors.len();
        self.monitors = monitors;
        self.focused_monitor = self.focused_monitor.min(new_last);

        // Preserve each monitor's `showbar` state; `create_bar_windows()` would
        // reset a user-toggled bar back to the config default.
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.sync_geometry(bar_height, self.config.top_bar);
        }
        self.place_bar_windows()?;
        if old_count != self.monitors.len() {
            self.focus_visible();
        }
        let count = self.monitors.len();
        for i in 0..count {
            self.arrange(i);
        }
        self.update_focus()?;
        Ok(())
    }

    // -------------------------------------------------------------- systray
}
