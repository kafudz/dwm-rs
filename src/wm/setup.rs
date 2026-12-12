//! Bar-window creation, key/button grabs and the startup scan. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    pub(crate) fn create_bar_windows(&mut self) -> Result<()> {
        let showbar = self.config.show_bar;
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.showbar = showbar;
            mon.sync_geometry(bar_height, self.config.top_bar);
        }
        self.place_bar_windows()
    }

    /// Create/configure and map/unmap bar windows from each monitor's current
    /// `showbar` state. Geometry is derived from `full_geometry`, so repeated
    /// calls are idempotent.
    pub(crate) fn place_bar_windows(&mut self) -> Result<()> {
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            let (x, y, width) = (mon.full_geometry.x, mon.bar_y, mon.bar_width);
            let geometry = Rect::new(x, y, width, bar_height);
            if mon.bar_applied == Some((geometry, mon.showbar)) {
                continue;
            }
            if !mon.bar_created {
                self.bar.create_window(crate::bar::BarWindowSpec {
                    conn: &self.conn,
                    window: mon.bar_window,
                    root: self.root,
                    width,
                    x,
                    y,
                    bg: self.config.colors.norm_bg,
                })?;
                mon.bar_created = true;
            } else {
                self.conn.configure_window(
                    mon.bar_window,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(width)
                        .height(bar_height),
                )?;
            }
            if mon.showbar {
                self.conn.map_window(mon.bar_window)?;
            } else {
                self.conn.unmap_window(mon.bar_window)?;
            }
            mon.bar_applied = Some((geometry, mon.showbar));
        }
        Ok(())
    }

    pub(crate) fn grab_keys(&mut self) -> Result<()> {
        // Clear previous grabs so MappingNotify can safely re-grab. Button
        // grabs matter too: a stale root ANY/ANY grab can preempt every
        // client's click-to-focus grab after an exec-style restart.
        self.conn.ungrab_key(0u8, self.root, ModMask::ANY)?;
        self.conn
            .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)?;

        let locks = [0u16, LOCK, MOD2, LOCK | MOD2];
        for binding in self.config.keys {
            for keycode in self.keymap.codes_for(binding.key) {
                for &lock in &locks {
                    self.conn.grab_key(
                        true,
                        self.root,
                        ModMask::from(binding.mods | lock),
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?;
                }
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn grab_buttons(&self, key: usize, focused: bool) -> Result<()> {
        let Some(client) = self.clients.get(key) else {
            return Ok(());
        };
        let locks = [0u16, LOCK, MOD2, LOCK | MOD2];
        self.conn
            .ungrab_button(ButtonIndex::ANY, client.window, ModMask::ANY)?;
        if !focused {
            // Click-to-focus: freeze the pointer
            // on any click in an unfocused client; the button handler focuses
            // it and replays the click to the application.
            self.conn.grab_button(
                false,
                client.window,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                GrabMode::SYNC,
                GrabMode::SYNC,
                x11rb::NONE,
                x11rb::NONE,
                ButtonIndex::ANY,
                ModMask::ANY,
            )?;
        }
        for binding in self.config.buttons {
            if binding.click != crate::keys::Click::ClientWin {
                continue;
            }
            for &lock in &locks {
                self.conn.grab_button(
                    false,
                    client.window,
                    EventMask::NO_EVENT,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    self.root,
                    x11rb::NONE,
                    binding.button.into(),
                    ModMask::from(binding.mods | lock),
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn scan(&mut self) -> Result<()> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        let mut candidates = Vec::new();
        for window in children {
            let attrs = self
                .conn
                .get_window_attributes(window)
                .ok()
                .and_then(|c| c.reply().ok());
            if let Some(attrs) = attrs {
                if !attrs.override_redirect
                    && attrs.map_state == MapState::VIEWABLE
                    && !self.monitors.iter().any(|m| m.bar_window == window)
                {
                    candidates.push(window);
                }
            }
        }
        for window in candidates {
            if let Err(error) = self.manage(window) {
                tracing::debug!(window, %error, "scan could not manage window");
            }
        }
        Ok(())
    }

    // ----------------------------------------------------------- event loop
}
