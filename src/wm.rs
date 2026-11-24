//! Window-manager lifecycle and commands.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use slab::Slab;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrConnectionExt;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, EventMask, GrabMode, InputFocus,
    MapState, ModMask, StackMode, Window,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::bar::Bar;
use crate::client::{Client, SizeHints};
use crate::config::Config;
use crate::event;
use crate::keys::{Action, KeyMap, CLEANMASK, LOCK, MOD2};
use crate::layout::{self, LayoutKind};
use crate::monitor::Monitor;
use crate::rules;
use crate::status_panel::{self, PanelWindow};
use crate::systray::Systray;
use crate::util::{normalise_tags, Rect};

pub struct Wm {
    pub conn: RustConnection,
    pub root: Window,
    pub screen_num: usize,
    pub screen_rect: Rect,
    pub atoms: Atoms,
    pub config: &'static Config,
    pub clients: Slab<Client>,
    pub monitors: Vec<Monitor>,
    pub focused_monitor: usize,
    pub bar: Bar,
    pub keymap: KeyMap,
    pub systray: Option<Systray>,
    pub wm_check: Window,
    pub running: bool,
    /// Child processes spawned by key bindings; reaped by the event loop.
    children: Vec<Child>,
}

impl Wm {
    pub fn new(config: &'static Config) -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;
        let screen_rect = Rect::new(
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
        );

        // WM selection handshake: claiming SUBSTRUCTURE_REDIRECT fails if
        // another WM already owns it.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()
        .map_err(|_| anyhow!("another window manager is already running"))?;

        let atoms = Atoms::new(&conn)?;
        let wm_check = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            wm_check,
            root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &x11rb::protocol::xproto::CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::STRUCTURE_NOTIFY),
        )?;

        let supported = [
            atoms.net_supported,
            atoms.net_client_list,
            atoms.net_client_list_stacking,
            atoms.net_active_window,
            atoms.net_current_desktop,
            atoms.net_number_of_desktops,
            atoms.net_desktop_names,
            atoms.net_workarea,
            atoms.net_wm_name,
            atoms.net_wm_state,
            atoms.net_wm_state_fullscreen,
            atoms.net_wm_state_hidden,
            atoms.net_wm_state_demands_attention,
            atoms.net_wm_window_type,
            atoms.net_wm_desktop,
            atoms.net_supporting_wm_check,
        ];
        atoms.set_u32(&conn, root, atoms.net_supported, &supported)?;
        atoms.set_u32(&conn, root, atoms.net_number_of_desktops, &[1])?;
        atoms.set_u32(&conn, root, atoms.net_current_desktop, &[0])?;
        atoms.set_utf8(&conn, root, atoms.net_desktop_names, config.tags[0])?;
        for win in [root, wm_check] {
            atoms.set_u32(&conn, win, atoms.net_supporting_wm_check, &[wm_check])?;
        }
        atoms.set_utf8(&conn, wm_check, atoms.net_wm_name, "dwm-rs")?;

        let bar = Bar::create(&conn, config)?;
        let keymap = conn
            .get_keyboard_mapping(
                conn.setup().min_keycode,
                conn.setup().max_keycode - conn.setup().min_keycode + 1,
            )?
            .reply()?;
        let keymap = KeyMap::new(
            conn.setup().min_keycode,
            keymap.keysyms_per_keycode,
            keymap.keysyms.clone(),
        );

        let bar_win = conn.generate_id()?;
        let mut monitor = Monitor::new(0, screen_rect, bar_win);
        monitor.master_count = config.master_count;
        monitor.master_factor = config.master_factor;
        monitor.showbar = config.show_bar;
        let mut wm = Self {
            conn,
            root,
            screen_num,
            screen_rect,
            atoms,
            config,
            clients: Slab::new(),
            monitors: vec![monitor],
            focused_monitor: 0,
            bar,
            keymap,
            systray: None,
            wm_check,
            running: true,
            children: Vec::new(),
        };

        wm.create_bar_windows()?;
        wm.grab_keys()?;
        wm.update_geometry()?;
        wm.systray = if cfg!(feature = "systray") {
            Systray::start(&wm.conn, &wm.atoms, wm.root, config)?
        } else {
            None
        };
        wm.scan()?;
        wm.update_client_list()?;
        wm.update_focus()?;
        wm.update_status();
        wm.raise_status_panels();
        wm.conn.flush()?;
        Ok(wm)
    }

    // ---------------------------------------------------------------- setup

    fn create_bar_windows(&mut self) -> Result<()> {
        let showbar = self.config.show_bar;
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.showbar = showbar;
            let y = if self.config.top_bar {
                mon.geometry.y
            } else {
                mon.geometry.y + mon.geometry.h as i32 - bar_height as i32
            };
            mon.bar_y = y;
            if !mon.bar_created {
                self.bar.create_window(
                    &self.conn,
                    mon.bar_window,
                    self.root,
                    mon.geometry.w,
                    mon.geometry.x,
                    y,
                    self.config.colors.norm_bg,
                )?;
                mon.bar_created = true;
            } else {
                self.conn.configure_window(
                    mon.bar_window,
                    &ConfigureWindowAux::new()
                        .x(mon.geometry.x)
                        .y(y)
                        .width(mon.geometry.w)
                        .height(bar_height),
                )?;
            }
            if showbar {
                self.conn.map_window(mon.bar_window)?;
            }
            if self.config.top_bar {
                mon.geometry.y += bar_height as i32;
            }
            mon.geometry.h = mon.geometry.h.saturating_sub(bar_height);
        }
        Ok(())
    }

    fn grab_keys(&mut self) -> Result<()> {
        // Clear previous grabs so MappingNotify can safely re-grab.
        self.conn.ungrab_key(0u8, self.root, ModMask::from(0u16))?;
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

    pub fn grab_buttons(&self, key: usize, _focused: bool) -> Result<()> {
        let Some(client) = self.clients.get(key) else {
            return Ok(());
        };
        for binding in self.config.buttons {
            if binding.click != crate::keys::Click::ClientWin {
                continue;
            }
            self.conn.grab_button(
                false,
                client.window,
                EventMask::NO_EVENT,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                x11rb::NONE,
                binding.button.into(),
                ModMask::from(binding.mods),
            )?;
        }
        Ok(())
    }

    fn scan(&mut self) -> Result<()> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        let mut candidates = Vec::new();
        for window in children {
            let attrs = self
                .conn
                .get_window_attributes(window)
                .ok()
                .and_then(|c| c.reply().ok());
            if let Some(attrs) = attrs {
                if !attrs.override_redirect {
                    candidates.push(window);
                }
            }
        }
        for window in candidates {
            let _ = self.manage(window);
        }
        Ok(())
    }

    // ----------------------------------------------------------- event loop

    pub fn run(&mut self) -> Result<()> {
        while self.running {
            let evt = self.conn.wait_for_event()?;
            event::dispatch(self, evt);
            self.reap_children();
            let _ = self.conn.flush();
        }
        Ok(())
    }

    fn reap_children(&mut self) {
        self.children.retain_mut(|child| match child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => false,
        });
    }

    // ---------------------------------------------------------- EWMH state

    pub fn update_client_list(&self) -> Result<()> {
        let windows: Vec<u32> = self.clients.iter().map(|(_, c)| c.window).collect();
        let mut stacking = Vec::new();
        for mon in &self.monitors {
            for &k in &mon.stack {
                if let Some(c) = self.clients.get(k) {
                    stacking.push(c.window);
                }
            }
        }
        self.atoms
            .set_u32(&self.conn, self.root, self.atoms.net_client_list, &windows)?;
        self.atoms.set_u32(
            &self.conn,
            self.root,
            self.atoms.net_client_list_stacking,
            &stacking,
        )?;
        Ok(())
    }

    pub fn update_focus(&self) -> Result<()> {
        let active = self
            .focused_client()
            .and_then(|k| self.clients.get(k))
            .map(|c| c.window)
            .unwrap_or(0);
        self.atoms.set_u32(
            &self.conn,
            self.root,
            self.atoms.net_active_window,
            &[active],
        )?;
        self.atoms
            .set_u32(&self.conn, self.root, self.atoms.net_current_desktop, &[0])?;
        let workareas: Vec<u32> = self
            .monitors
            .iter()
            .flat_map(|m| {
                [
                    m.geometry.x as u32,
                    m.geometry.y as u32,
                    m.geometry.w,
                    m.geometry.h,
                ]
            })
            .collect();
        self.atoms
            .set_u32(&self.conn, self.root, self.atoms.net_workarea, &workareas)?;
        Ok(())
    }

    // ------------------------------------------------------------- clients

    pub fn client_key(&self, window: Window) -> Option<usize> {
        self.clients
            .iter()
            .find(|(_, c)| c.window == window)
            .map(|(k, _)| k)
    }

    pub fn focused_client(&self) -> Option<usize> {
        self.monitors
            .get(self.focused_monitor)?
            .stack
            .first()
            .copied()
    }

    pub fn manage(&mut self, window: Window) -> Result<usize> {
        let attrs = self.conn.get_window_attributes(window)?.reply()?;
        if attrs.override_redirect
            || attrs.class == x11rb::protocol::xproto::WindowClass::INPUT_ONLY
            || self.client_key(window).is_some()
            || window == self.wm_check
            || self.systray.as_ref().is_some_and(|s| s.window == window)
        {
            return Err(anyhow!("window is not manageable"));
        }

        let geom = self.conn.get_geometry(window)?.reply()?;
        let mut rect = Rect::new(
            geom.x as i32,
            geom.y as i32,
            geom.width as u32,
            geom.height as u32,
        );
        let (_, class) = self.atoms.get_wm_class(&self.conn, window);
        if cfg!(feature = "dwmstatus") && status_panel::is_panel_class(&class) {
            // The panel is override-redirect and paints itself over the bar.
            return Err(anyhow!("dwmstatus panel is not managed by the WM"));
        }
        let is_status_popup = cfg!(feature = "dwmstatus") && status_panel::is_popup_class(&class);
        let result = if cfg!(feature = "rules") {
            rules::apply(self.config.rules, &self.atoms, &self.conn, window)
        } else {
            rules::RuleResult::default()
        };

        // Transient windows inherit the tag and monitor of their parent.
        let trans = self
            .atoms
            .get_first_u32(&self.conn, window, self.atoms.wm_transient_for);
        let (mon_idx, tags) = if let Some(parent) = trans.and_then(|w| self.client_key(w)) {
            let parent = &self.clients[parent];
            (parent.monitor, parent.tags)
        } else {
            (
                result.monitor.unwrap_or(self.focused_monitor),
                normalise_tags(result.tags),
            )
        };

        let is_dock = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_window_type)
            .contains(&self.atoms.net_wm_window_type_dock);

        if mon_idx < self.monitors.len() {
            let mon = &self.monitors[mon_idx];
            let area = mon.geometry;
            if rect.x + rect.w as i32 > area.x + area.w as i32 {
                rect.x = (area.x + area.w as i32 - rect.w as i32).max(area.x);
            }
            if rect.y + rect.h as i32 > area.y + area.h as i32 {
                rect.y = (area.y + area.h as i32 - rect.h as i32).max(area.y);
            }
        }

        let key = self
            .clients
            .insert(Client::new(window, mon_idx, tags, rect));
        let client = &mut self.clients[key];
        client.is_floating = result.floating || trans.is_some() || is_dock;
        client.is_status_panel = false;
        client.is_status_popup = is_status_popup;
        client.never_focus = is_dock;
        client.hints = read_size_hints(&self.atoms, &self.conn, window);
        client.is_fixed =
            client.hints.min_w == client.hints.max_w && client.hints.min_h == client.hints.max_h;
        client.title = self
            .atoms
            .get_text(&self.conn, window, self.atoms.net_wm_name);
        if client.title.is_empty() {
            client.title = self.atoms.get_text(&self.conn, window, self.atoms.wm_name);
        }
        client.is_fullscreen = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_state)
            .contains(&self.atoms.net_wm_state_fullscreen);
        if client.is_fullscreen {
            client.restore_geom = Some(rect);
        }
        let is_fixed = client.is_fixed;
        client.is_floating |= is_fixed;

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
            &ChangeWindowAttributesAux::new().border_pixel(self.config.colors.norm_border),
        )?;
        self.grab_buttons(key, false)?;
        if mon_idx < self.monitors.len() {
            self.monitors[mon_idx].attach(key);
        }
        self.conn.map_window(window)?;
        self.clients[key].is_mapped = true;
        self.arrange(mon_idx);
        self.focus(key);
        self.update_client_list()?;
        Ok(key)
    }

    pub fn unmanage(&mut self, window: Window) {
        let Some(key) = self.client_key(window) else {
            return;
        };
        let client = self.clients.remove(key);
        let mon_idx = client.monitor;
        let was_focused = self.focused_client() == Some(key);
        if let Some(mon) = self.monitors.get_mut(mon_idx) {
            mon.detach(key);
        }
        self.arrange(mon_idx);
        if was_focused {
            self.focus_visible();
        }
        let _ = self.update_client_list();
        let _ = self.update_focus();
    }

    pub fn set_urgent(&mut self, key: usize, urgent: bool) {
        let Some(client) = self.clients.get_mut(key) else {
            return;
        };
        if client.is_urgent == urgent {
            return;
        }
        client.is_urgent = urgent;
        let (window, mon, fullscreen) = (client.window, client.monitor, client.is_fullscreen);
        let mut states = Vec::new();
        if fullscreen {
            states.push(self.atoms.net_wm_state_fullscreen);
        }
        if urgent {
            states.push(self.atoms.net_wm_state_demands_attention);
        }
        if states.is_empty() {
            self.atoms
                .delete(&self.conn, window, self.atoms.net_wm_state)
                .ok();
        } else {
            self.atoms
                .set_u32(&self.conn, window, self.atoms.net_wm_state, &states)
                .ok();
        }
        self.draw_bar(mon);
    }

    // --------------------------------------------------------------- focus

    pub fn focus(&mut self, key: usize) {
        if self.clients.get(key).is_none_or(|c| c.never_focus) {
            return;
        }
        let (window, mon_idx) = match self.clients.get(key) {
            Some(c) => (c.window, c.monitor),
            None => return,
        };
        // Capture the previously focused client *before* changing the stack:
        // raising `key` makes it the new head of the focus stack.
        let previous = self
            .focused_client()
            .filter(|&k| k != key)
            .and_then(|k| self.clients.get(k).map(|c| c.window));
        if mon_idx < self.monitors.len() {
            self.focused_monitor = mon_idx;
            self.monitors[mon_idx].raise(key);
        }
        if let Some(old_win) = previous {
            self.conn
                .change_window_attributes(
                    old_win,
                    &ChangeWindowAttributesAux::new().border_pixel(self.config.colors.norm_border),
                )
                .ok();
        }
        if let Some(client) = self.clients.get_mut(key) {
            if client.is_urgent {
                client.is_urgent = false;
            }
        }
        self.conn
            .set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
            .ok();
        self.conn
            .change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().border_pixel(self.config.colors.sel_border),
            )
            .ok();
        self.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .ok();
        self.grab_buttons(key, true).ok();
        let _ = self.update_focus();
        let _ = self.update_client_list();
        self.draw_bar(mon_idx);
    }

    pub fn focus_stack(&mut self, dir: i32) {
        let idx = self.focused_monitor;
        let selected = self.monitors[idx].selected_tags;
        let stack = self.monitors[idx].stack.clone();
        if stack.is_empty() {
            return;
        }
        let current = self.focused_client();
        let pos = current
            .and_then(|k| stack.iter().position(|&s| s == k))
            .unwrap_or(0);
        let n = stack.len() as i32;
        for step in 1..=n {
            let i = (pos as i32 + dir * step).rem_euclid(n) as usize;
            let key = stack[i];
            if self
                .clients
                .get(key)
                .is_some_and(|c| c.is_visible_on(selected) && !c.is_status_panel)
            {
                self.focus(key);
                return;
            }
        }
    }

    pub fn focus_visible(&mut self) {
        let idx = self.focused_monitor;
        let selected = self.monitors[idx].selected_tags;
        let next = self.monitors[idx].stack.iter().copied().find(|&k| {
            self.clients
                .get(k)
                .is_some_and(|c| c.is_visible_on(selected))
                && !self.clients.get(k).is_some_and(|c| c.never_focus)
        });
        if let Some(k) = next {
            self.focus(k);
        } else {
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, self.root, x11rb::CURRENT_TIME)
                .ok();
            let _ = self.update_focus();
            self.draw_bar(idx);
        }
    }

    pub fn focus_mon(&mut self, dir: i32) {
        if self.monitors.len() < 2 {
            return;
        }
        let n = self.monitors.len() as i32;
        self.focused_monitor = (self.focused_monitor as i32 + dir).rem_euclid(n) as usize;
        self.focus_visible();
        self.draw_all_bars();
        let _ = self.update_focus();
    }

    pub fn tag_mon(&mut self, dir: i32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        if self.monitors.len() < 2 {
            return;
        }
        let n = self.monitors.len() as i32;
        let old = self.clients[key].monitor;
        let new = (old as i32 + dir).rem_euclid(n) as usize;
        self.monitors[old].detach(key);
        self.monitors[new].attach(key);
        self.clients[key].monitor = new;
        self.focused_monitor = new;
        self.arrange(old);
        self.arrange(new);
        self.focus_visible();
    }

    // ---------------------------------------------------------------- tags

    pub fn view(&mut self, mask: u32) {
        let idx = self.focused_monitor;
        let mon = &mut self.monitors[idx];
        if mask == 0 {
            std::mem::swap(&mut mon.selected_tags, &mut mon.previous_tags);
        } else {
            mon.previous_tags = mon.selected_tags;
            mon.selected_tags = normalise_tags(mask);
        }
        self.focus_visible();
        self.arrange(idx);
        self.draw_all_bars();
    }

    pub fn toggle_view(&mut self, mask: u32) {
        let idx = self.focused_monitor;
        let mon = &mut self.monitors[idx];
        mon.previous_tags = mon.selected_tags;
        mon.selected_tags ^= normalise_tags(mask);
        self.focus_visible();
        self.arrange(idx);
        self.draw_all_bars();
    }

    pub fn tag(&mut self, mask: u32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        self.clients[key].tags = normalise_tags(mask);
        let mon = self.clients[key].monitor;
        self.focus_visible();
        self.arrange(mon);
    }

    pub fn toggle_tag(&mut self, mask: u32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        self.clients[key].tags ^= normalise_tags(mask);
        let mon = self.clients[key].monitor;
        self.arrange(mon);
    }

    // ------------------------------------------------------------- layouts

    pub fn set_layout(&mut self, index: usize) {
        let Some(kind) = self.config.layouts.get(index).copied() else {
            return;
        };
        let idx = self.focused_monitor;
        self.monitors[idx].layout = kind;
        self.arrange(idx);
    }

    pub fn next_layout(&mut self) {
        let idx = self.focused_monitor;
        let current = self.monitors[idx].layout;
        let pos = self
            .config
            .layouts
            .iter()
            .position(|&l| l == current)
            .unwrap_or(0);
        let next = (pos + 1) % self.config.layouts.len().max(1);
        self.set_layout(next);
    }

    pub fn inc_nmaster(&mut self, delta: i32) {
        let idx = self.focused_monitor;
        let count = self.monitors[idx].master_count as i32 + delta;
        self.monitors[idx].master_count = count.clamp(1, 100) as usize;
        self.arrange(idx);
    }

    pub fn set_mfact(&mut self, delta: f32) {
        let idx = self.focused_monitor;
        let factor = (self.monitors[idx].master_factor + delta).clamp(0.05, 0.95);
        self.monitors[idx].master_factor = factor;
        self.arrange(idx);
    }

    pub fn zoom(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let idx = self.focused_monitor;
        let first = self.monitors[idx].stack.iter().copied().find(|&k| {
            k != key
                && self.clients.get(k).is_some_and(|c| {
                    !c.is_floating && c.is_visible_on(self.monitors[idx].selected_tags)
                })
        });
        let Some(other) = first else { return };
        let mon = &mut self.monitors[idx];
        let a = mon.stack.iter().position(|&k| k == key).unwrap();
        let b = mon.stack.iter().position(|&k| k == other).unwrap();
        mon.stack.swap(a, b);
        self.arrange(idx);
    }

    pub fn toggle_floating(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let client = &mut self.clients[key];
        client.is_floating = !client.is_floating;
        if client.is_floating && client.restore_geom.is_none() {
            client.restore_geom = Some(client.geom);
        }
        let mon = client.monitor;
        self.arrange(mon);
    }

    pub fn set_fullscreen(&mut self, key: usize, enabled: bool) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        if client.is_fullscreen == enabled {
            return;
        }
        let window = client.window;
        let mon_idx = client.monitor;
        let area = self.monitors[mon_idx].geometry;
        if enabled {
            self.clients[key].restore_geom = Some(client.geom);
            self.atoms
                .set_u32(
                    &self.conn,
                    window,
                    self.atoms.net_wm_state,
                    &[self.atoms.net_wm_state_fullscreen],
                )
                .ok();
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(area.x)
                        .y(area.y)
                        .width(area.w)
                        .height(area.h)
                        .border_width(0),
                )
                .ok();
            self.clients[key].geom = area;
            self.conn.map_window(window).ok();
            self.clients[key].is_mapped = true;
            if self.config.lock_fullscreen {
                self.focus(key);
            }
        } else {
            self.atoms
                .delete(&self.conn, window, self.atoms.net_wm_state)
                .ok();
            let restore = self.clients[key].restore_geom.take().unwrap_or(area);
            let bw = self.config.border_px as u32;
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(restore.x)
                        .y(restore.y)
                        .width(restore.w)
                        .height(restore.h)
                        .border_width(bw),
                )
                .ok();
            self.clients[key].geom = restore;
        }
        self.arrange(mon_idx);
    }

    pub fn toggle_fullscreen(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let enabled = self.clients[key].is_fullscreen;
        self.set_fullscreen(key, !enabled);
    }

    // -------------------------------------------------------------- layout

    pub fn arrange(&mut self, mon_idx: usize) {
        if self.monitors.get(mon_idx).is_none() {
            return;
        }
        let ctx = layout::LayoutContext {
            monitor: &self.monitors[mon_idx],
            clients: &self.clients,
            bar_height: if self.monitors[mon_idx].showbar {
                self.bar.height
            } else {
                0
            },
            border_px: self.config.border_px,
        };
        let rects = layout::arrange(&ctx);
        for (key, rect) in rects {
            if let Some(client) = self.clients.get_mut(key) {
                self.conn
                    .configure_window(
                        client.window,
                        &ConfigureWindowAux::new()
                            .x(rect.x)
                            .y(rect.y)
                            .width(rect.w)
                            .height(rect.h)
                            .border_width(self.config.border_px as u32),
                    )
                    .ok();
                client.geom = rect;
            }
        }
        // Fullscreen clients override any layout geometry.
        let fullscreens: Vec<usize> = self.monitors[mon_idx]
            .stack
            .iter()
            .copied()
            .filter(|&k| {
                self.clients
                    .get(k)
                    .is_some_and(|c| c.is_fullscreen && c.monitor == mon_idx)
            })
            .collect();
        let area = self.monitors[mon_idx].geometry;
        for key in fullscreens {
            if let Some(c) = self.clients.get_mut(key) {
                self.conn
                    .configure_window(
                        c.window,
                        &ConfigureWindowAux::new()
                            .x(area.x)
                            .y(area.y)
                            .width(area.w)
                            .height(area.h)
                            .border_width(0),
                    )
                    .ok();
                c.geom = area;
            }
        }
        self.show_hide(mon_idx);
        self.draw_bar(mon_idx);
    }

    fn show_hide(&mut self, mon_idx: usize) {
        let selected = self.monitors[mon_idx].selected_tags;
        let keys: Vec<usize> = self.clients.iter().map(|(k, _)| k).collect();
        for key in keys {
            if self.clients.get(key).is_some_and(|c| c.monitor != mon_idx) {
                continue;
            }
            let visible = self
                .clients
                .get(key)
                .is_some_and(|c| c.is_visible_on(selected));
            let mapped = self.clients.get(key).is_some_and(|c| c.is_mapped);
            if visible && !mapped {
                let win = self.clients[key].window;
                self.conn.map_window(win).ok();
                self.clients[key].is_mapped = true;
            } else if !visible && mapped {
                let win = self.clients[key].window;
                self.conn.unmap_window(win).ok();
                self.clients[key].is_mapped = false;
                self.atoms
                    .set_u32(
                        &self.conn,
                        win,
                        self.atoms.net_wm_state,
                        &[self.atoms.net_wm_state_hidden],
                    )
                    .ok();
            }
        }
    }

    pub fn draw_bar(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        if !mon.showbar {
            return;
        }
        let mut occupied = 0u32;
        let mut urgent = 0u32;
        for &k in &mon.clients {
            if let Some(c) = self.clients.get(k) {
                occupied |= c.tags;
                if c.is_urgent {
                    urgent |= c.tags;
                }
            }
        }
        let systray_width = if cfg!(feature = "systray") {
            self.systray.as_ref().map_or(0, |s| s.width(self.config))
        } else {
            0
        };
        let status_width = self.status_width(mon_idx);
        let conn = &self.conn;
        let atoms = &self.atoms;
        let bar = &self.bar;
        let config = self.config;
        let mon = &self.monitors[mon_idx];
        let _ = bar.draw(
            conn,
            atoms,
            mon,
            config,
            occupied,
            urgent,
            systray_width,
            status_width,
            mon_idx == self.focused_monitor,
        );
        // Keep the bar stacked above normal windows.
        self.conn
            .configure_window(
                mon.bar_window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .ok();
    }

    pub fn draw_all_bars(&mut self) {
        let count = self.monitors.len();
        for i in 0..count {
            self.draw_bar(i);
        }
    }

    pub fn toggle_bar(&mut self) {
        let show = !self.monitors[self.focused_monitor].showbar;
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.showbar = show;
            if show {
                mon.bar_y = if self.config.top_bar {
                    mon.geometry.y
                } else {
                    mon.geometry.y + mon.geometry.h as i32 - bar_height as i32
                };
                if !mon.bar_created {
                    self.bar
                        .create_window(
                            &self.conn,
                            mon.bar_window,
                            self.root,
                            mon.geometry.w,
                            mon.geometry.x,
                            mon.bar_y,
                            self.config.colors.norm_bg,
                        )
                        .ok();
                    mon.bar_created = true;
                } else {
                    self.conn
                        .configure_window(
                            mon.bar_window,
                            &ConfigureWindowAux::new()
                                .x(mon.geometry.x)
                                .y(mon.bar_y)
                                .width(mon.geometry.w)
                                .height(bar_height),
                        )
                        .ok();
                }
                self.conn.map_window(mon.bar_window).ok();
                if self.config.top_bar {
                    mon.geometry.y += bar_height as i32;
                }
                mon.geometry.h = mon.geometry.h.saturating_sub(bar_height);
            } else {
                self.conn.unmap_window(mon.bar_window).ok();
                if self.config.top_bar {
                    mon.geometry.y -= bar_height as i32;
                }
                mon.geometry.h += bar_height;
            }
        }
        let count = self.monitors.len();
        for i in 0..count {
            self.arrange(i);
        }
        self.refresh_systray().ok();
    }

    // ------------------------------------------------------------ lifecycle

    pub fn kill_client(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let window = self.clients[key].window;
        let supports_delete = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.wm_protocols)
            .contains(&self.atoms.wm_delete_window);
        if supports_delete {
            let event = crate::systray::client_message_bytes(
                window,
                self.atoms.wm_protocols,
                [self.atoms.wm_delete_window, 0, 0, 0, 0],
            );
            self.conn
                .send_event(false, window, EventMask::NO_EVENT, event)
                .ok();
            self.conn.flush().ok();
        } else {
            self.conn.kill_client(window).ok();
        }
    }

    pub fn quit(&mut self) {
        self.running = false;
    }

    pub fn restart(&mut self) -> Result<()> {
        let err = std::os::unix::process::CommandExt::exec(&mut Command::new("/proc/self/exe"));
        Err(anyhow!("failed to restart dwm-rs: {err}"))
    }

    pub fn refresh(&mut self) {
        self.update_geometry().ok();
        let count = self.monitors.len();
        for i in 0..count {
            self.arrange(i);
        }
        self.update_status();
        self.refresh_systray().ok();
        self.raise_status_panels();
        self.conn.flush().ok();
    }

    // ------------------------------------------------------------ dwmstatus

    /// Root children with `WM_CLASS=dwmstatus` that are viewable and
    /// override-redirect, as upstream's `isstatuspanel()` expects.
    fn status_panel_windows(&self) -> Vec<PanelWindow> {
        if !cfg!(feature = "dwmstatus") {
            return Vec::new();
        }
        let Ok(reply) = self.conn.query_tree(self.root) else {
            return Vec::new();
        };
        let Ok(tree) = reply.reply() else {
            return Vec::new();
        };
        let mut panels = Vec::new();
        for window in tree.children {
            let Ok(attrs_cookie) = self.conn.get_window_attributes(window) else {
                continue;
            };
            let Ok(attrs) = attrs_cookie.reply() else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE || !attrs.override_redirect {
                continue;
            }
            let (_, class) = self.atoms.get_wm_class(&self.conn, window);
            if !status_panel::is_panel_class(&class) {
                continue;
            }
            let Ok(geom_cookie) = self.conn.get_geometry(window) else {
                continue;
            };
            let Ok(geom) = geom_cookie.reply() else {
                continue;
            };
            panels.push(PanelWindow {
                x: geom.x as i32,
                y: geom.y as i32,
                width: geom.width as u32,
                height: geom.height as u32,
                viewable: true,
                override_redirect: true,
            });
        }
        panels
    }

    /// Width of the dwmstatus panel covering this monitor's bar.
    pub fn status_panel_width(&self, mon_idx: usize) -> u32 {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return 0;
        };
        if !mon.showbar {
            return 0;
        }
        status_panel::panel_width(mon.bar_y, self.bar.height, &self.status_panel_windows())
    }

    /// Space reserved for status text/panel before the systray.
    pub fn status_width(&self, mon_idx: usize) -> u32 {
        let text = self
            .monitors
            .get(mon_idx)
            .map(|m| m.status_text.as_str())
            .unwrap_or("");
        let panel = if cfg!(feature = "dwmstatus") {
            self.status_panel_width(mon_idx)
        } else {
            0
        };
        status_panel::effective_status_width(self.bar.text_width(text), self.bar.char_width, panel)
    }

    /// Read the root window name, falling back to a fixed label.
    pub fn update_status(&mut self) {
        if !cfg!(feature = "dwmstatus") {
            return;
        }
        let wm_name = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.wm_name);
        let net_wm_name = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.net_wm_name);
        let fallback = format!("dwm-rs {}", env!("CARGO_PKG_VERSION"));
        let text = status_panel::resolve_status_text(
            wm_name.as_deref(),
            net_wm_name.as_deref(),
            &fallback,
        );
        for mon in &mut self.monitors {
            mon.status_text = text.clone();
        }
        self.refresh_systray().ok();
        self.draw_all_bars();
    }

    fn dwmstatus_class(&self, window: Window) -> Option<&'static str> {
        if !cfg!(feature = "dwmstatus") || window == self.root {
            return None;
        }
        let (_, class) = self.atoms.get_wm_class(&self.conn, window);
        if status_panel::is_panel_class(&class) {
            Some("panel")
        } else if status_panel::is_popup_class(&class) {
            Some("popup")
        } else {
            None
        }
    }

    pub fn is_dwmstatus_panel_window(&self, window: Window) -> bool {
        self.dwmstatus_class(window) == Some("panel")
    }

    pub fn is_dwmstatus_popup_window(&self, window: Window) -> bool {
        self.dwmstatus_class(window) == Some("popup")
    }

    pub fn is_dwmstatus_window(&self, window: Window) -> bool {
        self.dwmstatus_class(window).is_some()
    }

    /// Map/ConfigureNotify re-layout hook for the dwmstatus panel and popups.
    pub fn on_status_window_change(&mut self, window: Window) {
        if !self.is_dwmstatus_window(window) {
            return;
        }
        self.update_status();
        self.raise_status_panels();
    }

    /// Lift existing panels above freshly mapped bars, e.g. after a restart.
    pub fn raise_status_panels(&self) {
        if !cfg!(feature = "dwmstatus") {
            return;
        }
        let Ok(reply) = self.conn.query_tree(self.root) else {
            return;
        };
        let Ok(tree) = reply.reply() else {
            return;
        };
        for window in tree.children {
            let Ok(attrs_cookie) = self.conn.get_window_attributes(window) else {
                continue;
            };
            let Ok(attrs) = attrs_cookie.reply() else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE || !attrs.override_redirect {
                continue;
            }
            let (_, class) = self.atoms.get_wm_class(&self.conn, window);
            if status_panel::is_panel_class(&class) {
                self.conn
                    .configure_window(
                        window,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    )
                    .ok();
            }
        }
        self.conn.flush().ok();
    }

    pub fn spawn(&mut self, argv: &[&str]) {
        if argv.is_empty() {
            return;
        }
        match Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => self.children.push(child),
            Err(e) => tracing::warn!("spawn {}: {e}", argv[0]),
        }
    }

    pub fn spawn_dmenu(&mut self) {
        let monitor = self.focused_monitor.to_string();
        let argv = [
            "dmenu_run",
            "-m",
            &monitor,
            "-fn",
            "monospace:size=10",
            "-nb",
            "#222222",
            "-nf",
            "#bbbbbb",
            "-sb",
            "#005577",
            "-sf",
            "#eeeeee",
        ];
        self.spawn(&argv);
    }

    pub fn execute(&mut self, action: Action) {
        match action {
            Action::Spawn(argv) => self.spawn(argv),
            Action::SpawnDmenu => self.spawn_dmenu(),
            Action::ToggleBar => self.toggle_bar(),
            Action::FocusStack(dir) => self.focus_stack(dir),
            Action::IncNmMaster(d) => self.inc_nmaster(d),
            Action::SetMFact(d) => self.set_mfact(d),
            Action::Zoom => self.zoom(),
            Action::MoveMouse => {
                if cfg!(feature = "mouse") {
                    self.move_mouse();
                }
            }
            Action::ResizeMouse => {
                if cfg!(feature = "mouse") {
                    self.resize_mouse();
                }
            }
            Action::ViewTag(mask) => self.view(mask),
            Action::ToggleViewTag(mask) => self.toggle_view(mask),
            Action::Tag(mask) => self.tag(mask),
            Action::ToggleTag(mask) => self.toggle_tag(mask),
            Action::KillClient => self.kill_client(),
            Action::SetLayout(i) => self.set_layout(i),
            Action::NextLayout => self.next_layout(),
            Action::ToggleFloating => self.toggle_floating(),
            Action::FocusMon(d) => self.focus_mon(d),
            Action::TagMon(d) => self.tag_mon(d),
            Action::Refresh => self.refresh(),
            Action::Restart => {
                if let Err(e) = self.restart() {
                    tracing::error!("{e}");
                }
            }
            Action::Quit => self.quit(),
        }
    }

    // --------------------------------------------------------- randr / bars

    /// Detect active RandR outputs and rebuild monitors when the geometry
    /// changes. Falls back to a single monitor when RandR is unavailable.
    pub fn update_geometry(&mut self) -> Result<()> {
        let mut rects = Vec::new();
        if cfg!(feature = "multi-monitor") && self.conn.query_extension(b"RANDR")?.reply()?.present
        {
            if let Ok(resources) = self
                .conn
                .randr_get_screen_resources_current(self.root)?
                .reply()
            {
                for crtc in resources.crtcs {
                    if let Ok(info) = self
                        .conn
                        .randr_get_crtc_info(crtc, x11rb::CURRENT_TIME)?
                        .reply()
                    {
                        if info.width > 0 && info.height > 0 {
                            rects.push(Rect::new(
                                info.x as i32,
                                info.y as i32,
                                info.width as u32,
                                info.height as u32,
                            ));
                        }
                    }
                }
            }
        }
        if rects.is_empty() {
            rects.push(self.screen_rect);
        }
        rects.sort_by_key(|r| (r.y, r.x));

        if rects.len() == self.monitors.len()
            && rects.iter().zip(&self.monitors).all(|(a, m)| {
                *a == m
                    .geometry
                    .union_bar(self.bar.height, self.config.top_bar, m.showbar)
            })
        {
            return Ok(());
        }

        let old_count = self.monitors.len();
        let master_counts: Vec<usize> = self.monitors.iter().map(|m| m.master_count).collect();
        let factors: Vec<f32> = self.monitors.iter().map(|m| m.master_factor).collect();
        let layouts: Vec<LayoutKind> = self.monitors.iter().map(|m| m.layout).collect();

        // Move clients to monitors that still exist before rebuilding.
        for (_, client) in self.clients.iter_mut() {
            client.monitor = client.monitor.min(rects.len() - 1);
        }
        let mut monitors = Vec::with_capacity(rects.len());
        for (i, rect) in rects.into_iter().enumerate() {
            let mut created = false;
            let win = if let Some(old) = self.monitors.get(i) {
                created = old.bar_created;
                old.bar_window
            } else {
                self.conn.generate_id()?
            };
            let mut mon = Monitor::new(i, rect, win);
            mon.bar_created = created;
            mon.master_count = *master_counts.get(i).unwrap_or(&self.config.master_count);
            mon.master_factor = *factors.get(i).unwrap_or(&self.config.master_factor);
            mon.layout = *layouts.get(i).unwrap_or(&LayoutKind::Tile);
            mon.showbar = self.config.show_bar;
            monitors.push(mon);
        }
        // Release bar windows belonging to outputs that disappeared.
        for old in self.monitors.iter().skip(monitors.len()) {
            if old.bar_created {
                self.conn.destroy_window(old.bar_window).ok();
            }
        }
        self.monitors = monitors;
        let focused = self.focused_monitor.min(self.monitors.len() - 1);
        self.focused_monitor = focused;
        for (key, _) in self.clients.iter() {
            let idx = self.clients[key].monitor.min(self.monitors.len() - 1);
            self.monitors[idx].attach(key);
        }
        // Create/reposition bar windows and subtract the bar from each
        // monitor's work area.
        self.create_bar_windows()?;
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

    pub fn refresh_systray(&mut self) -> Result<()> {
        if !cfg!(feature = "systray") {
            return Ok(());
        }
        let status_width = self
            .systray
            .as_ref()
            .and_then(|tray| {
                tray.target_monitor(&self.monitors, self.focused_monitor, self.config)
                    .map(|mon| self.status_width(mon.num))
            })
            .unwrap_or_else(|| self.status_width(self.focused_monitor));
        if let Some(tray) = self.systray.as_mut() {
            tray.refresh(
                &self.conn,
                &self.monitors,
                self.focused_monitor,
                self.config,
                self.bar.height,
                status_width,
            )?;
        }
        Ok(())
    }

    pub fn handle_tray_message(&mut self, window: Window, data: [u32; 5]) -> Result<()> {
        let Some(tray) = self.systray.as_mut() else {
            return Ok(());
        };
        if tray.window != window {
            return Ok(());
        }
        let atoms = self.atoms.clone();
        match data[1] {
            0 => tray.handle_dock_request(&self.conn, &atoms, data[2], self.root, self.config)?,
            1 => {} // BEGIN_MESSAGE: icons render their own bubbles.
            2 => {} // CANCEL_MESSAGE.
            _ => {}
        }
        Ok(())
    }

    // ------------------------------------------------------- mouse support

    fn move_mouse(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let (win, start, mon_idx) = {
            let c = &self.clients[key];
            (c.window, c.geom, c.monitor)
        };
        let area = self.monitors[mon_idx].geometry;
        let Some(ptr) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let (px, py) = (ptr.root_x as i32, ptr.root_y as i32);
        if self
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
            .is_err()
        {
            return;
        }
        let mut last = Instant::now();
        let interval = if cfg!(feature = "refresh-rate") {
            Duration::from_millis(1000 / self.config.refresh_rate.max(1) as u64)
        } else {
            Duration::ZERO
        };
        while let Ok(evt) = self.conn.wait_for_event() {
            match evt {
                x11rb::protocol::Event::MotionNotify(e) => {
                    if last.elapsed() < interval {
                        continue;
                    }
                    last = Instant::now();
                    let mut x = start.x + (e.root_x as i32 - px);
                    let mut y = start.y + (e.root_y as i32 - py);
                    // Snap to the monitor edge and to other visible windows.
                    if (x - area.x).abs() < self.config.snap {
                        x = area.x;
                    }
                    if (y - area.y).abs() < self.config.snap {
                        y = area.y;
                    }
                    self.conn
                        .configure_window(win, &ConfigureWindowAux::new().x(x).y(y))
                        .ok();
                    self.clients[key].geom.x = x;
                    self.clients[key].geom.y = y;
                }
                x11rb::protocol::Event::ButtonRelease(_) => break,
                _ => {}
            }
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        let _ = self.conn.flush();
    }

    fn resize_mouse(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let (win, start) = {
            let c = &self.clients[key];
            (c.window, c.geom)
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
        }
        let hints = self.clients[key].hints;
        if self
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
            .is_err()
        {
            return;
        }
        let mut last = Instant::now();
        let interval = if cfg!(feature = "refresh-rate") {
            Duration::from_millis(1000 / self.config.refresh_rate.max(1) as u64)
        } else {
            Duration::ZERO
        };
        while let Ok(evt) = self.conn.wait_for_event() {
            match evt {
                x11rb::protocol::Event::MotionNotify(e) => {
                    if last.elapsed() < interval {
                        continue;
                    }
                    last = Instant::now();
                    let w = (start.w as i32 + (e.root_x as i32 - px)).max(1) as u32;
                    let h = (start.h as i32 + (e.root_y as i32 - py)).max(1) as u32;
                    let proposed = Rect::new(start.x, start.y, w, h);
                    let rect = if self.config.resize_hints {
                        hints.apply(proposed, true)
                    } else {
                        proposed
                    };
                    self.conn
                        .configure_window(
                            win,
                            &ConfigureWindowAux::new().width(rect.w).height(rect.h),
                        )
                        .ok();
                    self.clients[key].geom.w = rect.w;
                    self.clients[key].geom.h = rect.h;
                }
                x11rb::protocol::Event::ButtonRelease(_) => break,
                _ => {}
            }
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        let _ = self.conn.flush();
    }

    /// Resolve the keysym selected by the event's shift state.
    pub fn keysym_for(&self, keycode: u8, state: u16) -> u32 {
        let level = if state & CLEANMASK & crate::keys::SHIFT != 0 {
            1
        } else {
            0
        };
        self.keymap
            .lookup(keycode, level)
            .or_else(|| self.keymap.lookup(keycode, 0))
            .unwrap_or(0)
    }

    pub fn mods_for(&self, state: u16) -> u16 {
        state & CLEANMASK
    }

    pub fn reload_keymap(&mut self) -> Result<()> {
        let reply = self
            .conn
            .get_keyboard_mapping(
                self.conn.setup().min_keycode,
                self.conn.setup().max_keycode - self.conn.setup().min_keycode + 1,
            )?
            .reply()?;
        self.keymap = KeyMap::new(
            self.conn.setup().min_keycode,
            reply.keysyms_per_keycode,
            reply.keysyms.clone(),
        );
        self.grab_keys()
    }
}

/// Read the fields of `WM_NORMAL_HINTS` we honour.
pub(crate) fn read_size_hints(atoms: &Atoms, conn: &RustConnection, window: Window) -> SizeHints {
    let values = atoms.get_u32(conn, window, atoms.wm_normal_hints);
    let get = |i: usize| values.get(i).copied().unwrap_or(0);
    let flags = get(0);
    let mut hints = SizeHints::default();
    if flags & (1 << 0) != 0 {
        hints.min_w = get(5);
        hints.min_h = get(6);
    }
    if flags & (1 << 1) != 0 && get(7) > 0 && get(8) > 0 {
        hints.max_w = get(7);
        hints.max_h = get(8);
    }
    if flags & (1 << 3) != 0 {
        hints.width_inc = get(13);
        hints.height_inc = get(14);
    }
    if flags & (1 << 6) != 0 {
        hints.base_w = get(9);
        hints.base_h = get(10);
    }
    hints
}

impl Rect {
    /// Reconstruct the full monitor rectangle (bar included) for change
    /// detection in `update_geometry`.
    fn union_bar(self, bar_height: u32, top_bar: bool, showbar: bool) -> Self {
        if !showbar {
            return self;
        }
        if top_bar {
            Rect::new(
                self.x,
                self.y - bar_height as i32,
                self.w,
                self.h + bar_height,
            )
        } else {
            Rect::new(self.x, self.y, self.w, self.h + bar_height)
        }
    }
}
