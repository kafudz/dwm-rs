use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;

use crate::keys::Action;
use crate::wm::{Wm, CLEANMASK};

pub fn dispatch(wm: &mut Wm, event: Event) {
    match event {
        Event::MapRequest(e) => handle_map_request(wm, e),
        Event::ConfigureRequest(e) => handle_configure_request(wm, e),
        Event::UnmapNotify(e) => handle_unmap_notify(wm, e),
        Event::DestroyNotify(e) => handle_destroy_notify(wm, e),
        Event::EnterNotify(e) => handle_enter_notify(wm, e),
        Event::KeyPress(e) => handle_key_press(wm, e),
        Event::ButtonPress(e) => handle_button_press(wm, e),
        Event::ClientMessage(e) => handle_client_message(wm, e),
        Event::PropertyNotify(e) => handle_property_notify(wm, e),
        Event::Expose(e) => handle_expose(wm, e),
        _ => {}
    }
}

fn handle_map_request(wm: &mut Wm, e: MapRequestEvent) {
    let _ = wm.manage(e.window);
}

fn handle_configure_request(wm: &mut Wm, e: ConfigureRequestEvent) {
    if let Some(key) = wm.client_key_by_window(e.window) {
        let idx = wm.clients.get(key).map(|c| c.monitor).unwrap_or(0);
        wm.arrange(idx);
        return;
    }

    let mut aux = ConfigureWindowAux::new()
        .x(e.x as i32)
        .y(e.y as i32)
        .width(e.width as u32)
        .height(e.height as u32)
        .border_width(e.border_width as u32);

    let mask = e.value_mask.0;
    if mask & (1 << 5) != 0 {
        aux = aux.sibling(e.sibling);
    }
    if mask & (1 << 6) != 0 {
        aux = aux.stack_mode(e.stack_mode);
    }
    let _ = wm.conn.configure_window(e.window, &aux);
}

fn handle_unmap_notify(wm: &mut Wm, e: UnmapNotifyEvent) {
    if e.event == wm.root {
        wm.unmanage(e.window);
    }
}

fn handle_destroy_notify(wm: &mut Wm, e: DestroyNotifyEvent) {
    wm.unmanage(e.window);
}

fn handle_enter_notify(wm: &mut Wm, e: EnterNotifyEvent) {
    if e.event == wm.root {
        return;
    }
    if let Some(k) = wm.client_key_by_window(e.event) {
        if wm.focused_client != Some(k) {
            wm.focus(k);
        }
    }
}

fn handle_key_press(wm: &mut Wm, e: KeyPressEvent) {
    let mods = e.state.0 & CLEANMASK;
    let keysym = wm.keysym_for_keycode(e.detail);

    for binding in wm.config.keys {
        if binding.mods == mods && binding.key == keysym {
            execute(wm, binding.action);
            return;
        }
    }
}

fn handle_button_press(wm: &mut Wm, e: ButtonPressEvent) {
    for (i, mon) in wm.monitors.iter().enumerate() {
        if e.event == mon.bar_window {
            let tag_w: u32 = 24;
            let x = e.event_x.max(0) as u32;
            let tag_idx = (x / tag_w) as usize;
            if tag_idx < crate::monitor::NUM_TAGS {
                wm.focused_monitor = i;
                wm.view_tag(tag_idx);
            }
            return;
        }
    }
}

fn handle_client_message(_wm: &mut Wm, _e: ClientMessageEvent) {
    // XEmbed / systray docking messages handled in v0.2
}

fn handle_property_notify(_wm: &mut Wm, _e: PropertyNotifyEvent) {
    // Root-window status update handled in v0.2
}

fn handle_expose(wm: &mut Wm, e: ExposeEvent) {
    for (i, mon) in wm.monitors.iter().enumerate() {
        if e.window == mon.bar_window {
            wm.draw_bar(i);
            return;
        }
    }
}

fn execute(wm: &mut Wm, action: Action) {
    match action {
        Action::SetLayout(id) => wm.set_layout(id),
        Action::NextLayout => wm.next_layout(),
        Action::FocusNext => wm.focus_next(),
        Action::FocusPrev => wm.focus_prev(),
        Action::IncMaster => wm.inc_master(),
        Action::DecMaster => wm.dec_master(),
        Action::ViewTag(t) => wm.view_tag(t),
        Action::SendToTag(t) => wm.send_to_tag(t),
        Action::ToggleFloating => wm.toggle_floating(),
        Action::ToggleFullscreen => wm.toggle_fullscreen(),
        Action::KillClient => wm.kill_client(),
        Action::Quit => wm.quit(),
    }
}),
        Action::IncMaster => wm.inc_master(),
        Action::DecMaster => wm.dec_master(),
        Action::ViewTag(t) => wm.view_tag(t),
        Action::SendToTag(t) => wm.send_to_tag(t),
        Action::ToggleFloating => wm.toggle_floating(),
        Action::ToggleFullscreen => wm.toggle_fullscreen(),
        Action::KillClient => wm.kill_client(),
        Action::Quit => wm.quit(),
    }
}