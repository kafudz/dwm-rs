//! Interactive move/resize drag loops. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    pub(crate) fn move_mouse(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let (win, mut start, mon_idx) = {
            let c = &self.clients[key];
            (c.window, c.geom, c.monitor)
        };
        let Some(ptr) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let (px, py) = (ptr.root_x as i32, ptr.root_y as i32);
        if self.clients[key].is_fullscreen {
            self.set_fullscreen(key, false);
            if let Some(c) = self.clients.get(key) {
                start = c.geom;
            }
        }
        let floating = self.clients[key].is_floating
            || self.monitors[mon_idx].layout() == LayoutKind::Floating;

        // A failed grab (e.g. `AlreadyGrabbed`) must not enter the nested loop:
        // no ButtonRelease would ever arrive and the WM would hang.
        let grabbed = self
            .conn
            .grab_pointer(
                false,
                win,
                EventMask::BUTTON_MOTION | EventMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if !grabbed {
            return;
        }

        let frame_interval = Some(mouse_frame_interval(self.config.refresh_rate));
        let mut last_frame = Instant::now();

        // Smooth dragging: coalesce queued motion events and let Present's
        // completion notification pace geometry updates. Applying the window
        // move immediately after a frame completes keeps the next request a
        // full refresh away from the vblank; a wall-clock sleep can instead
        // land the request just before it, where the server may fall back to
        // an unsynchronized copy. The final position is applied on release.
        let mut applied = (start.x, start.y);
        let mut released = false;
        while !released {
            let Ok(first) = self.conn.wait_for_event() else {
                break;
            };
            let mut motion = None;
            let mut next = Some(first);
            while let Some(evt) = next.take() {
                self.check_for_resume();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.observe(&self.conn, &evt);
                }
                match evt {
                    x11rb::protocol::Event::MotionNotify(e) => motion = Some(e),
                    x11rb::protocol::Event::ButtonRelease(_) => released = true,
                    other => self.deferred_events.push_back(other),
                }
                if released {
                    break;
                }
                next = self.conn.poll_for_event().ok().flatten();
            }
            if let Some(e) = motion {
                let Some(c) = self.clients.get_mut(key) else {
                    break;
                };
                let x = start.x + (e.root_x as i32 - px);
                let y = start.y + (e.root_y as i32 - py);
                if x != c.geom.x || y != c.geom.y {
                    c.geom.x = x;
                    c.geom.y = y;
                    if floating {
                        c.remember_floating_geom();
                    }
                }
            }
            let desired = match self.clients.get(key) {
                Some(client) => (client.geom.x, client.geom.y),
                None => break,
            };
            // Wait for the compositor to accept another frame before moving
            // the real window. With a compositor, Present completion is the
            // pacing clock and no wall-clock sleep is needed. Without one, the
            // refresh-rate cap still protects direct rendering.
            let compositor_active = self.compositor.as_ref().is_some_and(Compositor::is_active);
            let ready =
                !compositor_active || self.compositor.as_ref().is_some_and(Compositor::ready);
            if ready && desired != applied {
                self.conn
                    .configure_window(win, &ConfigureWindowAux::new().x(desired.0).y(desired.1))
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.move_window(win, desired.0, desired.1);
                }
                applied = desired;
            }
            self.present_compositor();
            let _ = self.conn.flush();
            if !released && !compositor_active {
                pace_mouse_frame(frame_interval, &mut last_frame);
            }
        }

        // Apply the final position even if a frame was still in flight when
        // the button was released.
        if let Some(client) = self.clients.get(key) {
            let desired = (client.geom.x, client.geom.y);
            if desired != applied {
                self.conn
                    .configure_window(win, &ConfigureWindowAux::new().x(desired.0).y(desired.1))
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.move_window(win, desired.0, desired.1);
                }
            }
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        // ICCCM: tell the client its final geometry (the resize path already
        // does this; the move path must too).
        self.send_configure_notify(key);
        self.present_compositor();
        let _ = self.conn.flush();
    }

    pub(crate) fn resize_mouse(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let (win, mut start, mon_idx) = {
            let c = &self.clients[key];
            (c.window, c.geom, c.monitor)
        };
        let Some(ptr) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let (px, py) = (ptr.root_x as i32, ptr.root_y as i32);
        if self.clients[key].is_fullscreen {
            self.set_fullscreen(key, false);
            if let Some(c) = self.clients.get(key) {
                start = c.geom;
            }
        }
        let floating = self.clients[key].is_floating
            || self.monitors[mon_idx].layout() == LayoutKind::Floating;
        let hints = self.clients[key].hints;

        // A failed grab must not enter the nested loop: no ButtonRelease would
        // ever arrive and the WM would hang.
        let grabbed = self
            .conn
            .grab_pointer(
                false,
                win,
                EventMask::BUTTON_MOTION | EventMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if !grabbed {
            return;
        }

        let frame_interval = Some(mouse_frame_interval(self.config.refresh_rate));
        let mut last_frame = Instant::now();

        // Smooth resizing: coalesce queued motion events and let Present's
        // completion notification pace geometry updates. The final size is
        // applied on release, even if a frame was still in flight.
        let mut applied = (start.w, start.h);
        let mut released = false;
        // Keep the real X border for the whole drag. BitForget gravity is
        // re-armed before every size change, so the server never retains
        // the old backing pixmap (border included) in the resized one.
        let border = self
            .clients
            .get(key)
            .map_or(self.config.border_px, |c| c.border_width);
        while !released {
            let Ok(first) = self.conn.wait_for_event() else {
                break;
            };
            let mut motion = None;
            let mut next = Some(first);
            while let Some(evt) = next.take() {
                self.check_for_resume();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.observe(&self.conn, &evt);
                }
                match evt {
                    x11rb::protocol::Event::MotionNotify(e) => motion = Some(e),
                    x11rb::protocol::Event::ButtonRelease(_) => released = true,
                    other => self.deferred_events.push_back(other),
                }
                if released {
                    break;
                }
                next = self.conn.poll_for_event().ok().flatten();
            }
            if let Some(e) = motion {
                let Some(c) = self.clients.get_mut(key) else {
                    break;
                };
                let w = (start.w as i32 + (e.root_x as i32 - px)).max(1) as u32;
                let h = (start.h as i32 + (e.root_y as i32 - py)).max(1) as u32;
                let proposed = Rect::new(start.x, start.y, w, h);
                let rect = if self.config.resize_hints {
                    hints.apply(proposed, true, self.bar.height)
                } else {
                    proposed
                };
                if rect.w != c.geom.w || rect.h != c.geom.h {
                    c.geom.w = rect.w;
                    c.geom.h = rect.h;
                    if floating {
                        c.remember_floating_geom();
                    }
                }
            }
            let desired = match self.clients.get(key) {
                Some(client) => (client.geom.w, client.geom.h),
                None => break,
            };
            let compositor_active = self.compositor.as_ref().is_some_and(Compositor::is_active);
            let ready =
                !compositor_active || self.compositor.as_ref().is_some_and(Compositor::ready);
            if ready && desired != applied {
                if desired.0 != applied.0 || desired.1 != applied.1 {
                    self.prepare_client_resize(win);
                }
                self.conn
                    .configure_window(
                        win,
                        &ConfigureWindowAux::new().width(desired.0).height(desired.1),
                    )
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.resize_window(
                        &self.conn,
                        win,
                        desired.0.min(u32::from(u16::MAX)) as u16,
                        desired.1.min(u32::from(u16::MAX)) as u16,
                        border,
                    );
                }
                applied = desired;
            }
            self.present_compositor();
            let _ = self.conn.flush();
            if !released && !compositor_active {
                pace_mouse_frame(frame_interval, &mut last_frame);
            }
        }

        // Apply the final size even if a frame was still in flight when the
        // button was released.
        if let Some(client) = self.clients.get(key) {
            let desired = (client.geom.w, client.geom.h);
            if desired != applied {
                if desired.0 != applied.0 || desired.1 != applied.1 {
                    self.prepare_client_resize(win);
                }
                self.conn
                    .configure_window(
                        win,
                        &ConfigureWindowAux::new().width(desired.0).height(desired.1),
                    )
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.resize_window(
                        &self.conn,
                        win,
                        desired.0.min(u32::from(u16::MAX)) as u16,
                        desired.1.min(u32::from(u16::MAX)) as u16,
                        border,
                    );
                }
            }
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        self.send_configure_notify(key);
        self.present_compositor();
        let _ = self.conn.flush();
    }
}
