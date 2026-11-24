//! System tray / XEmbed support, implemented with `x11rb` (no unsafe FFI).

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::config::Config;
use crate::monitor::Monitor;
use crate::util::Rect;

pub const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
pub const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
pub const XEMBED_WINDOW_ACTIVATE: u32 = 1;
pub const XEMBED_VERSION: u32 = 0;
pub const XEMBED_MAPPED: u32 = 1;

#[derive(Debug, Clone)]
pub struct Icon {
    pub window: Window,
    pub width: u32,
    pub height: u32,
    pub mapped: bool,
}

#[derive(Debug)]
pub struct Systray {
    pub window: Window,
    pub icons: Vec<Icon>,
    pub failed: bool,
    /// Set when a dock request arrives and icons need re-laying out.
    pub dirty: bool,
}

/// Serialise a 32-bit `ClientMessage` event for `x11rb::send_event`.
pub fn client_message_bytes(window: Window, message_type: u32, data: [u32; 5]) -> [u8; 32] {
    let mut event = [0u8; 32];
    event[0] = 33; // ClientMessage
    event[1] = 32; // 32-bit format
    event[4..8].copy_from_slice(&window.to_ne_bytes());
    event[8..12].copy_from_slice(&message_type.to_ne_bytes());
    for (i, value) in data.iter().enumerate() {
        event[12 + i * 4..16 + i * 4].copy_from_slice(&value.to_ne_bytes());
    }
    event
}

impl Systray {
    /// Acquire `_NET_SYSTEM_TRAY_S0`. Returns `None` if disabled or unavailable.
    pub fn start(
        conn: &RustConnection,
        atoms: &Atoms,
        root: Window,
        config: &Config,
    ) -> Result<Option<Self>> {
        if !config.show_systray {
            return Ok(None);
        }
        let window = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(config.colors.norm_bg)
                .override_redirect(1)
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::EXPOSURE),
        )?;
        conn.change_property(
            x11rb::protocol::xproto::PropMode::REPLACE,
            window,
            atoms.net_system_tray_orientation,
            atoms.cardinal,
            32,
            1,
            &0u32.to_ne_bytes(),
        )?;

        conn.set_selection_owner(atoms.net_system_tray_s0, window, x11rb::CURRENT_TIME)?;
        conn.flush()?;
        let owner = conn
            .get_selection_owner(atoms.net_system_tray_s0)?
            .reply()?
            .owner;
        if owner != window {
            conn.destroy_window(window)?;
            return Ok(Some(Self {
                window,
                icons: Vec::new(),
                failed: true,
                dirty: false,
            }));
        }

        // Announce the manager, as the freedesktop systray spec requires.
        let event = client_message_bytes(
            root,
            atoms.manager,
            [x11rb::CURRENT_TIME, atoms.net_system_tray_s0, window, 0, 0],
        );
        conn.send_event(false, root, EventMask::STRUCTURE_NOTIFY, event)?;
        conn.flush()?;
        Ok(Some(Self {
            window,
            icons: Vec::new(),
            failed: false,
            dirty: true,
        }))
    }

    pub fn is_icon(&self, window: Window) -> bool {
        self.icons.iter().any(|i| i.window == window)
    }

    pub fn handle_dock_request(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
        root: Window,
        config: &Config,
    ) -> Result<()> {
        if self.failed
            || window == 0
            || window == root
            || window == self.window
            || self.is_icon(window)
        {
            return Ok(());
        }
        if conn.get_window_attributes(window)?.reply().is_err() {
            return Ok(());
        }
        let geom = conn.get_geometry(window)?.reply()?;
        let ratio = if geom.height > 0 {
            geom.width as f32 / geom.height as f32
        } else {
            1.0
        };
        let h = config.systray_icon_size.min(u32::from(geom.height).max(1));
        let w = ((h as f32 * ratio).round() as u32).max(1);
        self.icons.push(Icon {
            window,
            width: w,
            height: h,
            mapped: true,
        });

        // XEmbed: hand the icon its new parent and tell it we are ready.
        conn.reparent_window(window, self.window, 0, 0)?;
        atoms.set_u32(
            conn,
            window,
            atoms.xembed_info,
            &[XEMBED_VERSION, XEMBED_MAPPED],
        )?;
        let event = client_message_bytes(
            window,
            atoms.xembed,
            [0, XEMBED_EMBEDDED_NOTIFY, 0, self.window, XEMBED_VERSION],
        );
        conn.send_event(false, window, EventMask::NO_EVENT, event)?;
        self.dirty = true;
        conn.flush()?;
        Ok(())
    }

    pub fn undock(&mut self, window: Window) {
        self.icons.retain(|i| i.window != window);
        self.dirty = true;
    }

    /// Width reserved in the bar for the tray, including trailing spacing.
    pub fn width(&self, config: &Config) -> u32 {
        if self.failed || self.icons.is_empty() {
            return 0;
        }
        let mut w = 0;
        for icon in &self.icons {
            w += icon.width;
            w += config.systray_spacing;
        }
        w.max(config.systray_spacing)
    }

    /// Pick the monitor index the tray belongs to (pinning or selected).
    pub fn target_monitor_index(
        &self,
        monitors: &[Monitor],
        focused: usize,
        config: &Config,
    ) -> Option<usize> {
        if self.failed || !config.show_systray || monitors.is_empty() {
            return None;
        }
        Some(match config.systray_pinning {
            Some(pinned) if pinned < monitors.len() => pinned,
            Some(_) => {
                if config.systray_pinning_fail_first {
                    0
                } else {
                    monitors.len() - 1
                }
            }
            None => focused.min(monitors.len() - 1),
        })
    }

    /// Pick the monitor the tray belongs to (pinning or selected monitor).
    pub fn target_monitor<'a>(
        &self,
        monitors: &'a [Monitor],
        focused: usize,
        config: &Config,
    ) -> Option<&'a Monitor> {
        self.target_monitor_index(monitors, focused, config)
            .and_then(|idx| monitors.get(idx))
    }

    /// Re-position the tray and every icon after a geometry or icon change.
    pub fn refresh(
        &mut self,
        conn: &RustConnection,
        monitors: &[Monitor],
        focused: usize,
        config: &Config,
        bar_height: u32,
        status_width: u32,
    ) -> Result<()> {
        if self.failed {
            return Ok(());
        }
        if self.icons.is_empty() {
            conn.unmap_window(self.window)?;
            self.dirty = false;
            return Ok(());
        }
        let target_idx = self.target_monitor_index(monitors, focused, config);
        let Some(mon) = target_idx
            .and_then(|idx| monitors.get(idx))
            .map(|m| Rect::new(m.geometry.x, m.bar_y, m.bar_width, bar_height))
        else {
            return Ok(());
        };
        let is_selected = target_idx == Some(focused);

        let total = self.width(config).min(mon.w);
        let mut x = mon.x + mon.w as i32 - total as i32;
        if config.systray_on_left && is_selected {
            // systrayonleft means "left of the dwmstatus panel", not left of
            // the monitor. Reserve the panel/text width before the tray.
            x -= status_width.min(mon.w) as i32;
            x = x.max(mon.x);
        }
        conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(x)
                .y(mon.y)
                .width(total)
                .height(mon.h),
        )?;
        conn.map_window(self.window)?;

        let mut cursor = if config.systray_on_left {
            x
        } else {
            x + config.systray_spacing as i32
        };
        for icon in &self.icons {
            let h = icon.height.min(mon.h).max(1);
            let w = icon.width.min(mon.w).max(1);
            conn.configure_window(
                icon.window,
                &ConfigureWindowAux::new()
                    .x(cursor - x)
                    .y(0)
                    .width(w)
                    .height(h),
            )?;
            conn.map_window(icon.window)?;
            cursor += w as i32 + config.systray_spacing as i32;
        }
        conn.flush()?;
        self.dirty = false;
        Ok(())
    }

    /// Send a XEmbed message to every embedded icon.
    pub fn broadcast(&self, conn: &RustConnection, atoms: &Atoms, message: u32) -> Result<()> {
        for icon in &self.icons {
            let event = client_message_bytes(icon.window, atoms.xembed, [0, message, 0, 0, 0]);
            conn.send_event(false, icon.window, EventMask::NO_EVENT, event)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_message_layout() {
        let bytes = client_message_bytes(0x1234, 0x99, [1, 2, 3, 4, 5]);
        assert_eq!(bytes[0], 33);
        assert_eq!(bytes[1], 32);
        assert_eq!(u32::from_ne_bytes(bytes[4..8].try_into().unwrap()), 0x1234);
        assert_eq!(u32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 0x99);
        assert_eq!(u32::from_ne_bytes(bytes[12..16].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(bytes[28..32].try_into().unwrap()), 5);
    }
}
