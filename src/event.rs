//! X11 event dispatch. All policy lives on `Wm`; this module only routes.

use x11rb::protocol::xproto::{Atom, ConfigureWindowAux, ConnectionExt, Window};
use x11rb::protocol::Event;

use crate::keys::{Click, CLEANMASK, SHIFT};
use crate::wm::Wm;

pub fn dispatch(wm: &mut Wm, event: Event) {
    match event {
        Event::MapRequest(e) => {
            let _ = wm.manage(e.window);
        }
        Event::UnmapNotify(e) => {
            if wm.is_dwmstatus_panel_window(e.window) {
                wm.on_status_window_change(e.window);
                return;
            }
            if wm.is_dwmstatus_popup_window(e.window) {
                wm.on_status_window_change(e.window);
            }
            // Our own hide-on-tag-change unmaps have `event == root`; those
            // clients are already marked unmapped and must not be freed.
            if e.event == wm.root {
                if wm
                    .client_key(e.window)
                    .is_some_and(|k| wm.clients[k].is_mapped)
                {
                    wm.unmanage(e.window);
                }
            } else if let Some(k) = wm.client_key(e.window) {
                if wm.clients[k].is_mapped {
                    wm.unmanage(e.window);
                }
            }
        }
        Event::DestroyNotify(e) => {
            if let Some(tray) = wm.systray.as_mut() {
                tray.undock(e.window);
            }
            wm.unmanage(e.window);
        }
        Event::ConfigureRequest(e) => {
            if let Some(key) = wm.client_key(e.window) {
                let mon = wm.clients[key].monitor;
                wm.arrange(mon);
                return;
            }
            let mask = u16::from(e.value_mask);
            let mut aux = ConfigureWindowAux::new();
            if mask & 1 << 0 != 0 {
                aux = aux.x(e.x as i32);
            }
            if mask & 1 << 1 != 0 {
                aux = aux.y(e.y as i32);
            }
            if mask & 1 << 2 != 0 {
                aux = aux.width(e.width as u32);
            }
            if mask & 1 << 3 != 0 {
                aux = aux.height(e.height as u32);
            }
            if mask & 1 << 4 != 0 {
                aux = aux.border_width(e.border_width as u32);
            }
            if mask & 1 << 5 != 0 {
                aux = aux.sibling(e.sibling);
            }
            if mask & 1 << 6 != 0 {
                aux = aux.stack_mode(e.stack_mode);
            }
            wm.conn.configure_window(e.window, &aux).ok();
        }
        Event::EnterNotify(e) => {
            if !wm.config.focus_follows_mouse || !cfg!(feature = "mouse") {
                return;
            }
            if let Some(key) = wm.client_key(e.event) {
                if wm.focused_client() != Some(key) {
                    wm.focus(key);
                }
            } else if let Some(idx) = wm.monitors.iter().position(|m| {
                m.bar_window == e.event || m.geometry.contains(e.root_x as i32, e.root_y as i32)
            }) {
                if idx != wm.focused_monitor {
                    wm.focused_monitor = idx;
                    wm.focus_visible();
                    wm.draw_all_bars();
                }
            }
        }
        Event::KeyPress(e) => {
            let state = u16::from(e.state);
            let mods = state & CLEANMASK;
            let base = wm.keysym_for(e.detail, state);
            // A shift-modified binding is written with the unshifted keysym in
            // config.def.h, so try both the shifted and unshifted symbols.
            let alternate = if state & SHIFT != 0 {
                wm.keymap.lookup(e.detail, 0).unwrap_or(0)
            } else {
                0
            };
            let action = wm
                .config
                .keys
                .iter()
                .find(|b| {
                    b.mods == mods && (b.key == base || (alternate != 0 && b.key == alternate))
                })
                .map(|b| b.action);
            if let Some(action) = action {
                wm.execute(action);
            }
        }
        Event::ButtonPress(e) => {
            handle_button(wm, e.event, e.detail, u16::from(e.state), e.event_x as i32);
        }
        Event::ClientMessage(e) => {
            let data = e.data.as_data32();
            if e.type_ == wm.atoms.net_system_tray_opcode {
                let _ = wm.handle_tray_message(e.window, data);
            } else if e.type_ == wm.atoms.net_active_window {
                if let Some(key) = wm.client_key(data[0]) {
                    wm.focus(key);
                }
            } else if e.type_ == wm.atoms.wm_change_state && data[0] == 1 {
                // IconicState: hide the client on its current monitor.
                if let Some(key) = wm.client_key(e.window) {
                    let mon = wm.clients[key].monitor;
                    wm.clients[key].tags = 0;
                    wm.arrange(mon);
                }
            }
        }
        Event::PropertyNotify(e) => {
            handle_property(wm, e.window, e.atom);
        }
        Event::Expose(e) => {
            if let Some(idx) = wm.monitors.iter().position(|m| m.bar_window == e.window) {
                wm.draw_bar(idx);
            }
            if let Some(tray) = wm.systray.as_ref() {
                if tray.window == e.window {
                    let _ = wm.refresh_systray();
                }
            }
        }
        Event::MapNotify(e) => {
            wm.on_status_window_change(e.window);
        }
        Event::ConfigureNotify(e) => {
            if e.window == wm.root {
                wm.refresh();
            } else {
                wm.on_status_window_change(e.window);
            }
        }
        Event::MappingNotify(_) => {
            if let Err(err) = wm.reload_keymap() {
                tracing::warn!("failed to reload keymap: {err}");
            }
        }
        Event::MotionNotify(_)
        | Event::ButtonRelease(_)
        | Event::FocusIn(_)
        | Event::FocusOut(_) => {}
        _ => {}
    }
}

fn handle_button(wm: &mut Wm, window: Window, button: u8, state: u16, x: i32) {
    let mods = state & CLEANMASK;
    let bar_idx = wm.monitors.iter().position(|m| m.bar_window == window);

    if let Some(idx) = bar_idx {
        wm.focused_monitor = idx;
        let mut cursor = 0i32;
        let mut tag_mask = 0u32;
        let mut region = Click::LayoutSymbol;
        for (i, label) in wm.config.tags.iter().enumerate() {
            let w = wm.bar.text_width(label) + wm.bar.char_width;
            if x >= cursor && x < cursor + w as i32 {
                region = Click::TagBar;
                tag_mask = 1 << i;
                break;
            }
            cursor += w as i32;
        }
        if region == Click::LayoutSymbol {
            let symbol = wm.monitors[idx].layout.symbol();
            let sw = (wm.bar.text_width(symbol) + wm.bar.char_width) as i32;
            if x < cursor + sw {
                region = Click::LayoutSymbol;
            } else {
                region = Click::StatusText;
            }
        }
        let action = wm
            .config
            .buttons
            .iter()
            .find(|b| b.click == region && b.button == button && b.mods == mods)
            .map(|b| b.action);
        if let Some(action) = action {
            let action = match region {
                Click::TagBar => match action {
                    crate::keys::Action::ViewTag(_) => crate::keys::Action::ViewTag(tag_mask),
                    crate::keys::Action::ToggleViewTag(_) => {
                        crate::keys::Action::ToggleViewTag(tag_mask)
                    }
                    crate::keys::Action::Tag(_) => crate::keys::Action::Tag(tag_mask),
                    crate::keys::Action::ToggleTag(_) => crate::keys::Action::ToggleTag(tag_mask),
                    other => other,
                },
                _ => action,
            };
            wm.execute(action);
        }
        return;
    }

    if let Some(key) = wm.client_key(window) {
        let action = wm
            .config
            .buttons
            .iter()
            .find(|b| b.click == Click::ClientWin && b.button == button && b.mods == mods)
            .map(|b| b.action);
        if let Some(action) = action {
            wm.focus(key);
            wm.execute(action);
        }
    }
}

fn handle_property(wm: &mut Wm, window: Window, atom: Atom) {
    if window == wm.root {
        if atom == wm.atoms.wm_name || atom == wm.atoms.net_wm_name {
            wm.update_status();
        }
        return;
    }

    if let Some(tray) = wm.systray.as_mut() {
        if tray.is_icon(window) && atom == wm.atoms.xembed_info {
            tray.dirty = true;
            let _ = wm.refresh_systray();
        }
    }

    let Some(key) = wm.client_key(window) else {
        return;
    };
    if atom == wm.atoms.wm_name || atom == wm.atoms.net_wm_name {
        let title = wm.atoms.get_text(&wm.conn, window, wm.atoms.net_wm_name);
        let title = if title.is_empty() {
            wm.atoms.get_text(&wm.conn, window, wm.atoms.wm_name)
        } else {
            title
        };
        wm.clients[key].title = title;
    } else if atom == wm.atoms.wm_hints {
        let hints = wm.atoms.get_u32(&wm.conn, window, wm.atoms.wm_hints);
        // XWMHints: flags(0), input(1), initial_state(2), icon_pixmap(3),
        // icon_window(4), icon_x(5), icon_y(6), icon_mask(7), window_group(8).
        if hints.first().is_some_and(|&f| f & (1 << 8) != 0) {
            let urgent =
                hints.get(1).copied().unwrap_or(0) != 0 && hints.get(2).copied().unwrap_or(0) == 1;
            wm.set_urgent(key, urgent);
        }
    } else if atom == wm.atoms.wm_normal_hints {
        wm.clients[key].hints = crate::wm::read_size_hints(&wm.atoms, &wm.conn, window);
    } else if atom == wm.atoms.net_wm_state {
        let fullscreen = wm
            .atoms
            .get_u32(&wm.conn, window, wm.atoms.net_wm_state)
            .contains(&wm.atoms.net_wm_state_fullscreen);
        if fullscreen != wm.clients[key].is_fullscreen {
            wm.set_fullscreen(key, fullscreen);
        }
    }
}
