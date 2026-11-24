use anyhow::Result;
use slab::Slab;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use crate::atoms::Atoms;
use crate::bar::{self, BAR_HEIGHT};
use crate::client::Client;
use crate::config::{Config, CAPS_LOCK, MODKEY, NUM_LOCK, SHIFT};
use crate::event;
use crate::layout::{self, LayoutContext};
use crate::monitor::{Monitor, NUM_TAGS};
use crate::util::Rect;

pub const CLEANMASK: u16 = 0x7F & !(NUM_LOCK | CAPS_LOCK);

pub struct Wm {
    pub conn: RustConnection,
    #[allow(dead_code)]
    pub screen_num: usize,
    pub root: Window,
    pub screen_w: u16,
    pub screen_h: u16,
    pub clients: Slab<Client>,
    pub monitors: Vec<Monitor>,
    pub focused_monitor: usize,
    pub focused_client: Option<usize>,
    pub atoms: Atoms,
    pub config: Config,
    pub keymap: Vec<u32>,
    pub keysyms_per_code: u8,
    pub min_keycode: u8,
    pub running: bool,
    pub bar_gc: Gcontext,
    #[cfg(feature = "systray")]
    pub systray: Option<crate::systray::Systray>,
}

impl Wm {
    pub fn new(config: Config) -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let screen_w = screen.width_in_pixels;
        let screen_h = screen.height_in_pixels;

        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::BUTTON_PRESS
                    | EventMask::ENTER_WINDOW
                    | EventMask::PROPERTY_CHANGE,
            ),
        )?;
        conn.flush()?;

        let atoms = Atoms::new(&conn)?;

        // Keyboard map
        let setup = conn.setup();
        let min_keycode = setup.min_keycode;
        let max_keycode = setup.max_keycode;
        let count = max_keycode - min_keycode + 1;
        let reply = conn.get_keyboard_mapping(min_keycode, count)?.reply()?;
        let keysyms_per_code = reply.keysyms_per_keycode;
        let keymap: Vec<u32> = reply.keysyms.iter().map(|&k| u32::from(k)).collect();

        // Bar
        let bar_win = conn.generate_id()?;
        let bar_gc = conn.generate_id()?;
        let geom = Rect::new(0, 0, screen_w as u32, screen_h as u32);
        bar::create_bar(&conn, bar_win, root, geom, config.colors.bar_bg)?;
        conn.create_gc(
            bar_gc,
            bar_win,
            &CreateGCAux::new().foreground(config.colors.fg_normal),
        )?;
        conn.map_window(bar_win)?;

        let mut wm = Self {
            conn,
            screen_num,
            root,
            screen_w,
            screen_h,
            clients: Slab::new(),
            monitors: vec![Monitor::new(0, geom, bar_win)],
            focused_monitor: 0,
            focused_client: None,
            atoms,
            config,
            keymap,
            keysyms_per_code,
            min_keycode,
            running: true,
            bar_gc,
            #[cfg(feature = "systray")]
            systray: None,
        };

        wm.grab_keys()?;
        wm.claim_systray()?;
        Ok(wm)
    }

    fn grab_keys(&mut self) -> Result<()> {
        for binding in self.config.keys {
            let Some(keycode) = self.find_keycode(binding.key) else {
                tracing::warn!("keysym {:#x} not found", binding.key);
                continue;
            };
            for locked in [0u16, NUM_LOCK, CAPS_LOCK, NUM_LOCK | CAPS_LOCK] {
                let mods = binding.mods | locked;
                let _ = self.conn.grab_key(
                    true,
                    self.root,
                    mods,
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                );
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    fn claim_systray(&mut self) -> Result<()> {
        #[cfg(feature = "systray")]
        {
            match crate::systray::Systray::start(&self.conn, self.screen_num) {
                Ok(s) => self.systray = Some(s),
                Err(e) => tracing::warn!("systray init failed: {}", e),
            }
        }
        Ok(())
    }

    pub fn keysym_for_keycode(&self, keycode: u8) -> u32 {
        if keycode < self.min_keycode {
            return 0;
        }
        let idx = (keycode - self.min_keycode) as usize * self.keysyms_per_code as usize;
        self.keymap.get(idx).copied().unwrap_or(0)
    }

    pub fn find_keycode(&self, keysym: u32) -> Option<u8> {
        let per = self.keysyms_per_code as usize;
        if per == 0 {
            return None;
        }
        let count = self.keymap.len() / per;
        for i in 0..count {
            if self.keymap.get(i * per).copied() == Some(keysym) {
                return Some(self.min_keycode + i as u8);
            }
        }
        None
    }

    pub fn client_key_by_window(&self, window: Window) -> Option<usize> {
        self.clients
            .iter()
            .find(|(_, c)| c.window == window)
            .map(|(k, _)| k)
    }

    pub fn run(&mut self) -> Result<()> {
        self.scan()?;
        while self.running {
            let event = match self.conn.wait_for_event() {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("wait_for_event: {}", e);
                    continue;
                }
            };
            event::dispatch(self, event);
            let _ = self.conn.flush();
        }
        Ok(())
    }

    fn scan(&mut self) -> Result<()> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        for win in children {
            let attrs = match self.conn.get_window_attributes(win)?.reply() {
                Ok(a) => a,
                Err(_) => continue,
            };
            if attrs.override_redirect || attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let _ = self.manage(win);
        }
        Ok(())
    }

    pub fn manage(&mut self, window: Window) -> Result<usize> {
        let attrs = self.conn.get_window_attributes(window)?.reply()?;
        if attrs.override_redirect {
            return Err(anyhow::anyhow!("override_redirect"));
        }
        if self.client_key_by_window(window).is_some() {
            return Err(anyhow::anyhow!("already managed"));
        }

        let geom = self.conn.get_geometry(window)?.reply()?;
        let rect = Rect::new(
            geom.x as i32,
            geom.y as i32,
            geom.width as u32,
            geom.height as u32,
        );

        let (tags, floating) = crate::rules::apply(
            self.config.rules,
            &self.conn,
            window,
            self.atoms.net_wm_window_type,
            self.atoms.utf8_string,
        );

        let mon_idx = self.focused_monitor;
        let key = self
            .clients
            .insert(Client::new(window, mon_idx, tags, floating, rect));

        self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::ENTER_WINDOW
                    | EventMask::FOCUS_CHANGE
                    | EventMask::PROPERTY_CHANGE
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        )?;
        self.conn.configure_window(
            window,
            &ConfigureWindowAux::new().border_width(self.config.border_px as u32),
        )?;
        self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new()
                .border_pixel(self.config.colors.border_unfocused),
        )?;

        self.monitors[mon_idx].clients.insert(0, key);
        self.conn.map_window(window)?;
        if let Some(c) = self.clients.get_mut(key) {
            c.is_mapped = true;
        }

        self.arrange(mon_idx);
        self.focus(key);
        Ok(key)
    }

    pub fn unmanage(&mut self, window: Window) {
        let Some(key) = self.client_key_by_window(window) else {
            return;
        };
        let client = self.clients.remove(key);
        let mon_idx = client.monitor;

        if let Some(mon) = self.monitors.get_mut(mon_idx) {
            mon.clients.retain(|&k| k != key);
        }

        if self.focused_client == Some(key) {
            self.focused_client = self
                .monitors
                .get(mon_idx)
                .and_then(|m| m.clients.first().copied());
        }

        self.arrange(mon_idx);
    }

    pub fn focus(&mut self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let win = client.window;
        let mon_idx = client.monitor;

        let _ = self
            .conn
            .set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
        let _ = self.conn.change_window_attributes(
            win,
            &ChangeWindowAttributesAux::new()
                .border_pixel(self.config.colors.border_focused),
        );

        if let Some(old_key) = self.focused_client {
            if old_key != key {
                if let Some(old) = self.clients.get(old_key) {
                    let _ = self.conn.change_window_attributes(
                        old.window,
                        &ChangeWindowAttributesAux::new()
                            .border_pixel(self.config.colors.border_unfocused),
                    );
                }
            }
        }

        let mon = &mut self.monitors[mon_idx];
        if let Some(pos) = mon.clients.iter().position(|&k| k == key) {
            mon.clients.remove(pos);
        }
        mon.clients.insert(0, key);

        self.focused_client = Some(key);
        let _ = self.conn.flush();
    }

    pub fn arrange(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let layout_id = mon.layout;

        let ctx = LayoutContext {
            monitor: mon,
            clients: &self.clients,
            bar_height: BAR_HEIGHT,
            border_px: self.config.border_px,
            gaps: self.config.gaps,
        };
        let layout = layout::layout_by_id(layout_id);
        let rects = layout.arrange(&ctx);

        for (key, rect) in rects {
            if let Some(c) = self.clients.get_mut(key) {
                let _ = self.conn.configure_window(
                    c.window,
                    &ConfigureWindowAux::new()
                        .x(rect.x)
                        .y(rect.y)
                        .width(rect.w)
                        .height(rect.h)
                        .border_width(self.config.border_px as u32),
                );
                c.geom = rect;
            }
        }

        let keys: Vec<usize> = self.clients.iter().map(|(k, _)| k).collect();
        for k in keys {
            if let Some(c) = self.clients.get(k) {
                if c.monitor != mon_idx {
                    continue;
                }
                let should_show = c.is_visible_on(selected);
                if should_show && !c.is_mapped {
                    let _ = self.conn.map_window(c.window);
                    if let Some(cm) = self.clients.get_mut(k) {
                        cm.is_mapped = true;
                    }
                } else if !should_show && c.is_mapped {
                    let _ = self.conn.unmap_window(c.window);
                    if let Some(cm) = self.clients.get_mut(k) {
                        cm.is_mapped = false;
                    }
                }
            }
        }

        let _ = self.conn.flush();
        self.draw_bar(mon_idx);
    }

    pub fn draw_bar(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let bar_win = mon.bar_window;
        let selected = mon.selected_tags;
        let layout_start = self.screen_w / 2;

        let tag_w: u32 = 24;
        for i in 0..NUM_TAGS {
            let color = if selected & (1u32 << i) != 0 {
                self.config.colors.bg_selected
            } else {
                self.config.colors.bg_normal
            };
            let _ = self
                .conn
                .change_gc(self.bar_gc, &ChangeGCAux::new().foreground(color));
            let _ = self.conn.poly_fill_rectangle(
                bar_win,
                self.bar_gc,
                &[Rectangle {
                    x: (i as u32 * tag_w) as i16,
                    y: 0,
                    width: tag_w as u16,
                    height: BAR_HEIGHT as u16,
                }],
            );
        }

        let _ = self.conn.change_gc(
            self.bar_gc,
            &ChangeGCAux::new().foreground(self.config.colors.bg_selected),
        );
        let _ = self.conn.poly_fill_rectangle(
            bar_win,
            self.bar_gc,
            &[Rectangle {
                x: layout_start as i16,
                y: 0,
                width: 30,
                height: BAR_HEIGHT as u16,
            }],
        );

        let _ = self.conn.flush();
    }

    pub fn next_layout(&mut self) {
        let idx = self.focused_monitor;
        self.monitors[idx].layout = layout::next_layout(self.monitors[idx].layout);
        self.arrange(idx);
    }

    pub fn set_layout(&mut self, id: layout::LayoutId) {
        let idx = self.focused_monitor;
        self.monitors[idx].layout = id;
        self.arrange(idx);
    }

    pub fn view_tag(&mut self, tag: usize) {
        let bit = 1u32 << tag;
        let idx = self.focused_monitor;
        let mon = &mut self.monitors[idx];
        mon.previous_tags = mon.selected_tags;
        mon.selected_tags = bit;
        self.focus_first_visible();
        self.arrange(idx);
    }

    pub fn send_to_tag(&mut self, tag: usize) {
        let bit = 1u32 << tag;
        let Some(key) = self.focused_client else {
            return;
        };
        if let Some(c) = self.clients.get_mut(key) {
            c.tags = bit;
        }
        self.arrange(self.focused_monitor);
        self.focus_first_visible();
    }

    fn focus_first_visible(&mut self) {
        let idx = self.focused_monitor;
        let selected = self.monitors[idx].selected_tags;
        let next = self.monitors[idx]
            .clients
            .iter()
            .copied()
            .find(|&k| {
                self.clients
                    .get(k)
                    .map_or(false, |c| c.is_visible_on(selected))
            });
        if let Some(k) = next {
            self.focus(k);
        }
    }

    pub fn focus_next(&mut self) {
        let idx = self.focused_monitor;
        let mon = &self.monitors[idx];
        if mon.clients.is_empty() {
            return;
        }
        let mut list = mon.clients.clone();
        list.rotate_left(1);
        let selected = mon.selected_tags;
        if let Some(&k) = list.iter().find(|&&k| {
            self.clients
                .get(k)
                .map_or(false, |c| c.is_visible_on(selected))
        }) {
            self.focus(k);
        }
    }

    pub fn focus_prev(&mut self) {
        let idx = self.focused_monitor;
        let mon = &self.monitors[idx];
        if mon.clients.is_empty() {
            return;
        }
        let mut list = mon.clients.clone();
        list.rotate_right(1);
        let selected = mon.selected_tags;
        if let Some(&k) = list.iter().find(|&&k| {
            self.clients
                .get(k)
                .map_or(false, |c| c.is_visible_on(selected))
        }) {
            self.focus(k);
        }
    }

    pub fn inc_master(&mut self) {
        let idx = self.focused_monitor;
        self.monitors[idx].master_count += 1;
        self.arrange(idx);
    }

    pub fn dec_master(&mut self) {
        let idx = self.focused_monitor;
        if self.monitors[idx].master_count > 1 {
            self.monitors[idx].master_count -= 1;
            self.arrange(idx);
        }
    }

    pub fn toggle_floating(&mut self) {
        let Some(key) = self.focused_client else {
            return;
        };
        let mon_idx;
        if let Some(c) = self.clients.get_mut(key) {
            c.is_floating = !c.is_floating;
            mon_idx = c.monitor;
        } else {
            return;
        }
        self.arrange(mon_idx);
    }

    pub fn toggle_fullscreen(&mut self) {
        let Some(key) = self.focused_client else {
            return;
        };
        let mut target = None;
        if let Some(c) = self.clients.get_mut(key) {
            c.is_fullscreen = !c.is_fullscreen;
            if c.is_fullscreen {
                let _ = self.conn.configure_window(
                    c.window,
                    &ConfigureWindowAux::new()
                        .x(0)
                        .y(0)
                        .width(self.screen_w as u32)
                        .height(self.screen_h as u32)
                        .border_width(0),
                );
            }
            target = Some(c.monitor);
        }
        if let Some(idx) = target {
            self.arrange(idx);
        }
    }

    pub fn kill_client(&mut self) {
        let Some(key) = self.focused_client else {
            return;
        };
        if let Some(c) = self.clients.get(key) {
            let _ = self.conn.kill_client(c.window);
        }
    }

    pub fn quit(&mut self) {
        self.running = false;
    }
}