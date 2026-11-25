//! System tray / XEmbed support, implemented with `x11rb` (no unsafe FFI).

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    PropMode, SetMode, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::config::Config;
use crate::monitor::Monitor;
use crate::util::Rect;

pub const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
pub const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
pub const XEMBED_WINDOW_ACTIVATE: u32 = 1;
pub const XEMBED_WINDOW_DEACTIVATE: u32 = 2;
pub const XEMBED_FOCUS_IN: u32 = 4;
pub const XEMBED_VERSION: u32 = 0;
pub const XEMBED_MAPPED: u32 = 1;

#[derive(Debug, Clone)]
pub struct Icon {
    pub window: Window,
    pub width: u32,
    pub height: u32,
    /// XEmbed's mapped flag: an inactive icon is kept in the tray window but
    /// is unmapped and excluded from the reserved bar width.
    pub active: bool,
}

type AppliedLayout = (usize, Rect, u32, Vec<(Window, u32, u32, bool)>);

#[derive(Debug)]
pub struct Systray {
    pub window: Window,
    pub icons: Vec<Icon>,
    pub failed: bool,
    /// Set when a dock request arrives and icons need re-laying out.
    pub dirty: bool,
    /// Last geometry/icon set applied to X, so refresh after a layout or tag
    /// change does not generate another Configure/MapNotify storm.
    applied: Option<AppliedLayout>,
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

fn send_xembed(
    conn: &RustConnection,
    atoms: &Atoms,
    icon: Window,
    code: u32,
    tray: Window,
) -> Result<()> {
    let event = client_message_bytes(
        icon,
        atoms.xembed,
        [x11rb::CURRENT_TIME, code, 0, tray, XEMBED_VERSION],
    );
    conn.send_event(false, icon, EventMask::NO_EVENT, event)?;
    Ok(())
}

fn set_icon_state(conn: &RustConnection, atoms: &Atoms, icon: Window, active: bool) -> Result<()> {
    // WM_STATE: NormalState (1) or WithdrawnState (0), icon window None.
    atoms.set_u32_as(
        conn,
        icon,
        atoms.wm_state,
        atoms.wm_state,
        &[u32::from(active), 0],
    )
}

fn xembed_flags(atoms: &Atoms, conn: &RustConnection, window: Window) -> Option<u32> {
    let values = atoms.get_u32(conn, window, atoms.xembed_info);
    if values.len() >= 2 {
        Some(values[1])
    } else {
        None
    }
}

fn compute_icon_size(geom_w: u16, geom_h: u16, max_size: u32) -> (u32, u32) {
    let h = max_size.max(1).min(u32::from(geom_h).max(1));
    let ratio = if geom_h > 0 {
        f64::from(geom_w) / f64::from(geom_h)
    } else {
        1.0
    };
    let w = ((f64::from(h) * ratio).round() as u32).clamp(1, u16::MAX as u32);
    (w, h)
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
                .event_mask(EventMask::BUTTON_PRESS | EventMask::EXPOSURE),
        )?;
        conn.change_property(
            PropMode::REPLACE,
            window,
            atoms.net_system_tray_orientation,
            atoms.cardinal,
            32,
            1,
            &0u32.to_ne_bytes(),
        )?;
        conn.map_window(window)?;
        // x11rb's generated signature is (owner, selection, time). Reversing
        // owner and selection makes X reply BadWindow and silently disables
        // the tray.
        conn.set_selection_owner(window, atoms.net_system_tray_s0, x11rb::CURRENT_TIME)?;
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
                applied: None,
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
            applied: None,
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
        // Only same-screen InputOutput windows can be safely reparented.
        // x11rb's `GetWindowAttributesReply` omits `root`, so ask the server
        // for the window's top-level ancestor instead.
        let attrs = conn.get_window_attributes(window)?.reply()?;
        let tree = conn.query_tree(window)?.reply()?;
        if tree.root != root || attrs.class == WindowClass::INPUT_ONLY {
            return Ok(());
        }
        let geom = conn.get_geometry(window)?.reply()?;
        let (w, h) = compute_icon_size(geom.width, geom.height, config.systray_icon_size);
        let active =
            xembed_flags(atoms, conn, window).is_none_or(|flags| flags & XEMBED_MAPPED != 0);
        self.icons.insert(
            0,
            Icon {
                window,
                width: w,
                height: h,
                active,
            },
        );

        conn.change_save_set(SetMode::INSERT, window)?;
        conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new()
                .background_pixel(config.colors.norm_bg)
                .event_mask(
                    EventMask::STRUCTURE_NOTIFY
                        | EventMask::PROPERTY_CHANGE
                        | EventMask::RESIZE_REDIRECT,
                ),
        )?;
        conn.reparent_window(window, self.window, 0, 0)?;
        send_xembed(conn, atoms, window, XEMBED_EMBEDDED_NOTIFY, self.window)?;
        if active {
            send_xembed(conn, atoms, window, XEMBED_FOCUS_IN, self.window)?;
            send_xembed(conn, atoms, window, XEMBED_WINDOW_ACTIVATE, self.window)?;
        }
        conn.flush()?;
        set_icon_state(conn, atoms, window, active)?;
        self.dirty = true;
        Ok(())
    }

    /// Port of upstream `updatesystrayiconstate()`.
    pub fn update_icon_state(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
    ) -> Result<()> {
        let Some(flags) = xembed_flags(atoms, conn, window) else {
            return Ok(());
        };
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return Ok(());
        };
        let mapped = flags & XEMBED_MAPPED != 0;
        let (code, active) = if mapped && !icon.active {
            (XEMBED_WINDOW_ACTIVATE, true)
        } else if !mapped && icon.active {
            (XEMBED_WINDOW_DEACTIVATE, false)
        } else {
            return Ok(());
        };
        icon.active = active;
        if active {
            conn.map_window(window)?;
        } else {
            conn.unmap_window(window)?;
        }
        set_icon_state(conn, atoms, window, active)?;
        send_xembed(conn, atoms, window, code, self.window)?;
        self.dirty = true;
        conn.flush()?;
        Ok(())
    }

    /// A docked icon re-mapped itself: respect `_XEMBED_INFO` if present and
    /// re-send activation when active.
    pub fn on_icon_map(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
    ) -> Result<()> {
        let should_activate =
            xembed_flags(atoms, conn, window).is_none_or(|flags| flags & XEMBED_MAPPED != 0);
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return Ok(());
        };
        icon.active = should_activate;
        set_icon_state(conn, atoms, window, should_activate)?;
        if should_activate {
            send_xembed(conn, atoms, window, XEMBED_WINDOW_ACTIVATE, self.window)?;
        }
        self.dirty = true;
        conn.flush()?;
        Ok(())
    }

    /// Port of upstream `resizerequest()`/`updatesystrayicongeom()`: icons are
    /// selected with `ResizeRedirect`, so their own resize requests never take
    /// effect unless the tray applies them. Returns true when `window` is a
    /// docked icon whose size was updated.
    pub fn handle_resize_request(
        &mut self,
        window: Window,
        width: u16,
        height: u16,
        config: &Config,
    ) -> bool {
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return false;
        };
        let (w, h) = compute_icon_size(width, height, config.systray_icon_size);
        icon.width = w;
        icon.height = h;
        self.dirty = true;
        true
    }

    /// Upstream's `unmapnotify()` kludge: icons sometimes unmap themselves
    /// without being destroyed. Returns true (and schedules a re-layout, which
    /// maps the icon again) when an icon that should be visible went away.
    pub fn on_icon_unmap(&mut self, window: Window) -> bool {
        match self.icons.iter().find(|i| i.window == window) {
            Some(icon) if icon.active => {
                self.dirty = true;
                true
            }
            _ => false,
        }
    }

    pub fn undock(&mut self, window: Window) {
        self.icons.retain(|i| i.window != window);
        self.dirty = true;
    }

    /// Width reserved in the bar for the tray, including surrounding spacing.
    pub fn width(&self, config: &Config) -> u32 {
        if self.failed || !self.icons.iter().any(|i| i.active) {
            return 1;
        }
        let mut w = 0;
        for icon in &self.icons {
            if icon.active {
                w += icon.width + config.systray_spacing;
            }
        }
        w + config.systray_spacing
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
            // Upstream's systraypinning is one-based.
            Some(pinned) if pinned > 0 && pinned <= monitors.len() => pinned - 1,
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
        if self.failed || !config.show_systray {
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.applied = None;
            return Ok(());
        }
        let target_idx = self.target_monitor_index(monitors, focused, config);
        let Some((bar_window, showbar, mon)) = target_idx.and_then(|idx| {
            monitors.get(idx).map(|m| {
                (
                    m.bar_window,
                    m.showbar,
                    Rect::new(m.full_geometry.x, m.bar_y, m.bar_width, bar_height),
                )
            })
        }) else {
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.applied = None;
            return Ok(());
        };
        if !showbar {
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.applied = None;
            return Ok(());
        }
        let is_selected = target_idx == Some(focused);
        let signature = (
            target_idx.unwrap_or(usize::MAX),
            mon,
            status_width,
            self.icons
                .iter()
                .map(|i| (i.window, i.width, i.height, i.active))
                .collect::<Vec<_>>(),
        );
        if !self.dirty && self.applied.as_ref() == Some(&signature) {
            return Ok(());
        }

        let total = self.width(config).min(mon.w.max(1)).max(1);
        let mut x = mon.x + mon.w as i32 - total as i32;
        if config.systray_on_left && is_selected {
            // `systrayonleft` means left of the dwmstatus panel, not left of
            // the monitor. The volume glyph is the panel's first segment, so
            // the tray ends immediately before the volume status icon.
            x -= status_width.min(mon.w) as i32;
            x = x.max(mon.x);
        }
        conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(x)
                .y(mon.y)
                .width(total)
                .height(mon.h)
                .stack_mode(StackMode::ABOVE)
                .sibling(bar_window),
        )?;
        conn.map_window(self.window)?;

        let mut cursor = x + config.systray_spacing as i32;
        for icon in self.icons.iter().filter(|i| i.active) {
            let h = icon.height.min(mon.h).max(1);
            let w = icon.width.min(mon.w).max(1);
            conn.configure_window(
                icon.window,
                &ConfigureWindowAux::new()
                    .x(cursor - x)
                    .y((mon.h as i32 - h as i32) / 2)
                    .width(w)
                    .height(h),
            )?;
            conn.change_window_attributes(
                icon.window,
                &ChangeWindowAttributesAux::new().background_pixel(config.colors.norm_bg),
            )?;
            conn.map_window(icon.window)?;
            cursor += w as i32 + config.systray_spacing as i32;
        }
        for icon in self.icons.iter().filter(|i| !i.active) {
            conn.unmap_window(icon.window)?;
        }
        conn.flush()?;
        self.dirty = false;
        self.applied = Some(signature);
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

    #[test]
    fn tray_width_includes_trailing_spacing_and_skips_inactive_icons() {
        let config = &crate::config::DEFAULT_CONFIG;
        let tray = Systray {
            window: 1,
            icons: vec![
                Icon {
                    window: 2,
                    width: 16,
                    height: 16,
                    active: true,
                },
                Icon {
                    window: 3,
                    width: 16,
                    height: 16,
                    active: false,
                },
            ],
            failed: false,
            dirty: false,
            applied: None,
        };
        assert_eq!(tray.width(config), 2 * config.systray_spacing + 16);
    }
}
