//! System tray / XEmbed support, implemented with `x11rb` (no unsafe FFI).
//!
//! Stability rules enforced here:
//! * A tray that failed to acquire the selection owns **no X resources** and
//!   never issues requests (the old code kept a destroyed window id and
//!   unmapped it on every refresh).
//! * Docking is transactional: a failure rolls the icon back out instead of
//!   leaving a half-docked entry that errors on every layout pass.
//! * Icons that fight the tray by repeatedly unmapping themselves are
//!   deactivated after a bounded number of retries, so a misbehaving app
//!   cannot pin the WM at 100% CPU.

use std::time::{Duration, Instant};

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

/// Self-unmap retries before the tray stops re-mapping a fighting icon.
const UNMAP_STRIKE_LIMIT: u8 = 3;
/// Strikes older than this decay, so a legitimate hide much later still works.
const UNMAP_STRIKE_WINDOW: Duration = Duration::from_secs(2);

/// Scale tray metrics from 96-DPI units and the configured bar-height ratio.
fn tray_scaled_px(config: &Config, base: u32) -> u32 {
    if base == 0 {
        return 0;
    }
    let scale = crate::font::dpi_scale(config.dpi) * config.bar_scale();
    ((base as f32) * scale).round().max(1.0) as u32
}

/// Keep tray icons inside the bar's vertical content area. A zero `bar_height`
/// means the main bar derives its height from the font, so retain the preferred
/// icon size and let the final bar geometry constrain placement.
fn tray_icon_limit(config: &Config) -> u32 {
    let preferred = tray_scaled_px(config, config.systray_icon_size);
    if config.bar_height == 0 {
        return preferred;
    }
    let dpi = if config.dpi.is_finite() && config.dpi > 0.0 {
        config.dpi
    } else {
        crate::config::DEFAULT_DPI
    };
    let bar_height = ((config.bar_height as f32) * crate::font::dpi_scale(dpi))
        .round()
        .max(1.0) as u32;
    let inset = tray_scaled_px(config, 6);
    preferred.min(bar_height.saturating_sub(inset).max(1))
}

fn tray_spacing(config: &Config) -> u32 {
    tray_scaled_px(config, config.systray_spacing)
}

/// The after-Caps and legacy centered-clock modes measure their outer gap to
/// the first visible icon, so neither adds another leading inset. Far-right
/// legacy placement retains the original left-hand tray padding.
fn tray_leading_spacing(config: &Config) -> u32 {
    if config.systray_after_caps_lock_active() || config.systray_centered {
        0
    } else {
        tray_spacing(config)
    }
}

fn tray_network_gap(config: &Config) -> u32 {
    tray_scaled_px(config, config.systray_network_gap)
}
/// Left edge of the tray window in screen coordinates. In centred mode,
/// `network_left` is the first right-side control's left edge (normally MENU),
/// so the tray is kept clear of the whole control cluster. In legacy mode it
/// retains its historical meaning: the status-label cluster's left edge.
fn tray_x(
    mon: Rect,
    total: u32,
    status_width: u32,
    network_left: Option<i32>,
    caps_right: Option<i32>,
    clock_text_right: Option<i32>,
    config: &Config,
) -> Option<i32> {
    let total = total.min(mon.w);
    if config.systray_after_caps_lock_active() {
        let caps_right = caps_right?;
        let gap = tray_network_gap(config).min(i32::MAX as u32) as i32;
        // `caps_right` is relative to the bar, while the tray window is
        // configured in root-window coordinates. Convert only after checking
        // that the complete slot fits the target monitor.
        let local_x = caps_right.saturating_add(gap);
        let local_right = local_x.saturating_add(total.min(i32::MAX as u32) as i32);
        if local_x < 0 || local_right > mon.w.min(i32::MAX as u32) as i32 {
            return None;
        }
        return Some(mon.x.saturating_add(local_x));
    }
    if config.systray_centered {
        let monitor_width = mon.w.min(i32::MAX as u32) as i32;
        let tray_width = total.min(i32::MAX as u32) as i32;
        let gap = tray_network_gap(config).min(i32::MAX as u32) as i32;
        // A centred tray must have a valid clock anchor from the shared
        // Caps/clock/tray layout. `None` means the combined group did not fit;
        // hiding the tray is safer than guessing a midpoint and overlapping.
        let clock_right = clock_text_right?;
        let left = clock_right.saturating_add(gap);
        let controls_left = network_left
            .unwrap_or(monitor_width)
            .clamp(0, monitor_width);
        let right = controls_left.saturating_sub(gap);

        // Do not let the overlay tray cover the clock or clickable status
        // controls on narrower monitors. It is hidden until the full icon
        // strip fits in the interval to the clock's right.
        if left < 0 || left.saturating_add(tray_width) > right {
            return None;
        }
        return Some(mon.x.saturating_add(left));
    }
    let right = mon
        .x
        .saturating_add(mon.w.min(i32::MAX as u32) as i32)
        .saturating_sub(total.min(i32::MAX as u32) as i32);
    if !config.systray_before_network {
        return Some(right.max(mon.x));
    }
    let gap = tray_network_gap(config).min(i32::MAX as u32) as i32;
    let total = total.min(i32::MAX as u32) as i32;
    let status_width = status_width.min(mon.w) as i32;
    let status_gap = if status_width > 0 {
        tray_scaled_px(config, config.status_gap).min(mon.w) as i32
    } else {
        0
    };
    let fallback = right - status_width - status_gap - gap;
    let before_network = network_left
        .map(|left| mon.x + left - total - gap)
        .unwrap_or(fallback);
    Some(before_network.clamp(mon.x, right.max(mon.x)))
}

#[derive(Debug, Clone)]
pub struct Icon {
    pub window: Window,
    pub width: u32,
    pub height: u32,
    /// XEmbed's mapped flag: an inactive icon is kept in the tray window but
    /// is unmapped and excluded from the reserved bar width.
    pub active: bool,
    /// Consecutive self-unmaps inside `UNMAP_STRIKE_WINDOW`. Bounds the
    /// map/unmap ping-pong some apps produce instead of updating `_XEMBED_INFO`.
    unmap_strikes: u8,
    last_unmap: Option<Instant>,
}

type AppliedLayout = (
    usize,
    Rect,
    u32,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    i32,
    Vec<(Window, u32, u32, bool)>,
);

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

/// Scale an icon to fit `max_size` height, preserving aspect ratio.
/// Pure integer math in `u64`: no floating point, no overflow, deterministic.
fn compute_icon_size(geom_w: u16, geom_h: u16, max_size: u32) -> (u32, u32) {
    let gw = u64::from(geom_w).max(1);
    let gh = u64::from(geom_h).max(1);
    let h = max_size.max(1).min(gh as u32);
    let w = ((u64::from(h) * gw + gh / 2) / gh).clamp(1, u64::from(u16::MAX)) as u32;
    (w, h)
}

/// Position an embedded tray icon around the main font's visible cap-height
/// centre. This aligns image-based tray symbols with the actual text ink rather
/// than the larger font line box.
fn tray_icon_y(bar_height: u32, icon_height: u32, text_center_y: i32) -> i32 {
    let max_y = bar_height.saturating_sub(icon_height) as i64;
    let desired = text_center_y as i64 - (icon_height as i64 / 2);
    desired.clamp(0, max_y).min(i32::MAX as i64) as i32
}

/// Upper bound on docked tray icons. Any X client can send dock requests, so
/// an unbounded list would let a misbehaving program grow memory and make
/// every tray refresh issue more X requests.
const MAX_TRAY_ICONS: usize = 64;

impl Systray {
    /// A tray that owns nothing and will never touch the X server.
    fn failed() -> Self {
        Self {
            window: 0,
            icons: Vec::new(),
            failed: true,
            dirty: false,
            applied: None,
        }
    }

    /// Acquire `_NET_SYSTEM_TRAY_S0`. Returns `None` if disabled, or a
    /// `failed` tray (owning no X resources) if the selection is taken.
    pub fn start(
        conn: &RustConnection,
        atoms: &Atoms,
        root: Window,
        config: &Config,
    ) -> Result<Option<Self>> {
        if !config.show_systray {
            return Ok(None);
        }

        // Fail fast before creating anything when another tray owns the
        // selection; avoids a create/map/destroy flicker on every startup.
        let owner = conn
            .get_selection_owner(atoms.net_system_tray_s0)?
            .reply()?
            .owner;
        if owner != x11rb::NONE {
            return Ok(Some(Self::failed()));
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
            // Lost the race. Destroy the window and keep NO handle to it:
            // the old code stored the destroyed id and unmapped it forever.
            conn.destroy_window(window)?;
            conn.flush()?;
            return Ok(Some(Self::failed()));
        }

        // Announce the manager, as the freedesktop systray spec requires.
        let event = client_message_bytes(
            root,
            atoms.manager,
            [x11rb::CURRENT_TIME, atoms.net_system_tray_s0, window, 0, 0],
        );
        conn.send_event(false, root, EventMask::STRUCTURE_NOTIFY, event)?;
        conn.flush()?;

        // Deliberately not mapped here: `refresh` maps it at its real
        // geometry, so no 1x1 artifact flashes at (0,0) during startup.
        let mut tray = Self {
            window,
            icons: Vec::new(),
            failed: false,
            dirty: true,
            applied: None,
        };
        // Adopt icons left behind by a previous WM image (exec restart):
        // when the old tray window died with its connection, its icons were
        // reparented to the root; reclaim the ones carrying _XEMBED_INFO
        // before the WM scan would manage them as ordinary windows.
        if let Some(children) = conn
            .query_tree(root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|tree| tree.children)
        {
            for child in children {
                if child != window && xembed_flags(atoms, conn, child).is_some() {
                    if let Err(err) = tray.handle_dock_request(conn, atoms, child, root, config) {
                        tracing::debug!(window = child, %err, "could not adopt leftover tray icon");
                    }
                }
            }
        }
        Ok(Some(tray))
    }

    pub fn is_icon(&self, window: Window) -> bool {
        self.icons.iter().any(|i| i.window == window)
    }

    /// X requests needed to embed an already-validated icon.
    fn dock_icon(
        &self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
        config: &Config,
        active: bool,
    ) -> Result<()> {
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
        Ok(())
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
            || self.icons.len() >= MAX_TRAY_ICONS
        {
            return Ok(());
        }

        // Only same-screen InputOutput windows can be safely reparented.
        // x11rb's `GetWindowAttributesReply` omits `root`, so ask the server
        // for the window's top-level ancestor instead. A window that died
        // between the dock message and these queries is simply ignored.
        let Some(attrs) = conn
            .get_window_attributes(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return Ok(());
        };
        let Some(tree) = conn.query_tree(window).ok().and_then(|c| c.reply().ok()) else {
            return Ok(());
        };
        if tree.root != root || attrs.class == WindowClass::INPUT_ONLY {
            return Ok(());
        }
        let Some(geom) = conn.get_geometry(window).ok().and_then(|c| c.reply().ok()) else {
            return Ok(());
        };

        let (w, h) = compute_icon_size(geom.width, geom.height, tray_icon_limit(config));
        let active =
            xembed_flags(atoms, conn, window).is_none_or(|flags| flags & XEMBED_MAPPED != 0);

        self.icons.insert(
            0,
            Icon {
                window,
                width: w,
                height: h,
                active,
                unmap_strikes: 0,
                last_unmap: None,
            },
        );

        if let Err(err) = self.dock_icon(conn, atoms, window, config, active) {
            // Roll back. A half-docked entry would be configured on every
            // refresh, producing a protocol-error storm for a dead window.
            self.icons.retain(|i| i.window != window);
            conn.change_save_set(SetMode::DELETE, window).ok();
            conn.reparent_window(window, root, 0, 0).ok();
            conn.flush().ok();
            tracing::warn!("failed to dock tray icon {window:#x}: {err}");
            return Ok(());
        }

        self.dirty = true;
        Ok(())
    }

    /// `updatesystrayiconstate()`.
    pub fn update_icon_state(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
    ) -> Result<bool> {
        let Some(flags) = xembed_flags(atoms, conn, window) else {
            return Ok(false);
        };
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return Ok(false);
        };
        let mapped = flags & XEMBED_MAPPED != 0;
        let (code, active) = if mapped && !icon.active {
            (XEMBED_WINDOW_ACTIVATE, true)
        } else if !mapped && icon.active {
            (XEMBED_WINDOW_DEACTIVATE, false)
        } else {
            return Ok(false);
        };
        icon.active = active;
        if active {
            // An explicit `_XEMBED_INFO` change is the app cooperating again:
            // forgive previous self-unmap strikes.
            icon.unmap_strikes = 0;
            icon.last_unmap = None;
            conn.map_window(window)?;
        } else {
            conn.unmap_window(window)?;
        }
        set_icon_state(conn, atoms, window, active)?;
        send_xembed(conn, atoms, window, code, self.window)?;
        self.dirty = true;
        conn.flush()?;
        Ok(true)
    }

    /// A docked icon re-mapped itself: respect `_XEMBED_INFO` if present and
    /// re-send activation when active. Strikes are *not* cleared here — our
    /// own refresh also produces MapNotify, and clearing would defeat the
    /// ping-pong guard in `on_icon_unmap`.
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
        } else {
            // The app mapped itself while _XEMBED_INFO says "hidden".
            // Honor the flag so it is not painted without reserved space.
            conn.unmap_window(window)?;
        }
        self.dirty = true;
        conn.flush()?;
        Ok(())
    }

    /// `resizerequest()`/`updatesystrayicongeom()`: icons are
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
        let (w, h) = compute_icon_size(width, height, tray_icon_limit(config));
        icon.width = w;
        icon.height = h;
        self.dirty = true;
        true
    }

    /// The `unmapnotify()` kludge, made CPU-safe: icons sometimes unmap
    /// themselves without being destroyed, and the tray maps them again. An
    /// app that keeps doing this is deactivated after `UNMAP_STRIKE_LIMIT`
    /// retries inside `UNMAP_STRIKE_WINDOW` instead of spinning forever.
    /// Returns true when a re-layout (which re-maps the icon) was scheduled.
    pub fn on_icon_unmap(&mut self, window: Window) -> bool {
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return false;
        };
        if !icon.active {
            return false;
        }
        let now = Instant::now();
        let decayed = icon
            .last_unmap
            .is_none_or(|t| now.duration_since(t) > UNMAP_STRIKE_WINDOW);
        icon.last_unmap = Some(now);
        icon.unmap_strikes = if decayed {
            1
        } else {
            icon.unmap_strikes.saturating_add(1)
        };
        if icon.unmap_strikes > UNMAP_STRIKE_LIMIT {
            tracing::warn!("tray icon {window:#x} keeps unmapping itself; deactivating it");
            icon.active = false;
            self.dirty = true;
            return false;
        }
        self.dirty = true;
        true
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
        let mut icon_width = 0u32;
        let mut active_count = 0u32;
        for icon in &self.icons {
            if icon.active {
                icon_width = icon_width.saturating_add(icon.width);
                active_count = active_count.saturating_add(1);
            }
        }
        if active_count == 0 {
            return 1;
        }

        let spacing = tray_spacing(config);
        let internal_gaps = spacing.saturating_mul(active_count.saturating_sub(1));
        let leading = tray_leading_spacing(config);
        icon_width
            .saturating_add(internal_gaps)
            .saturating_add(leading)
            .saturating_add(spacing)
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
            // The systraypinning is one-based.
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

    /// Re-position the tray and every icon after a geometry or icon change.
    pub fn refresh(
        &mut self,
        conn: &RustConnection,
        monitors: &[Monitor],
        focused: usize,
        config: &Config,
        bar_height: u32,
        text_center_y: i32,
        status_width: u32,
        controls_left: Option<i32>,
        caps_right: Option<i32>,
        clock_text_right: Option<i32>,
    ) -> Result<()> {
        if self.failed {
            // Owns no X resources; issuing requests here would target a
            // destroyed (or zero) window on every single refresh.
            self.applied = None;
            return Ok(());
        }
        if !config.show_systray {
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

        let placement_status_width =
            if config.systray_centered || config.systray_after_caps_lock_active() {
                0
            } else {
                status_width
            };
        // In centred mode the right edge of the available tray slot depends on
        // the launcher/status controls; in legacy modes it depends on Caps Lock
        // or the status cluster. Keep the anchor in the signature so changes
        // trigger a layout refresh.
        let placement_controls_left = controls_left;
        let total = self.width(config).min(mon.w.max(1)).max(1);
        let x = tray_x(
            mon,
            total,
            status_width,
            controls_left,
            caps_right,
            clock_text_right,
            config,
        );
        let signature = (
            target_idx.unwrap_or(usize::MAX),
            mon,
            placement_status_width,
            placement_controls_left,
            caps_right,
            clock_text_right,
            text_center_y,
            self.icons
                .iter()
                .map(|i| (i.window, i.width, i.height, i.active))
                .collect::<Vec<_>>(),
        );
        if !self.dirty && self.applied.as_ref() == Some(&signature) {
            return Ok(());
        }

        let Some(x) = x else {
            // On a narrow monitor there may be no room between the requested
            // tray anchor and adjacent controls. Keep X resources docked but
            // hide the tray instead of obscuring the clock or launcher.
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.dirty = false;
            self.applied = Some(signature);
            return Ok(());
        };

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

        let spacing = tray_spacing(config).min(i32::MAX as u32) as i32;
        let leading_spacing = tray_leading_spacing(config).min(i32::MAX as u32) as i32;
        let mut cursor = x.saturating_add(leading_spacing);
        for icon in self.icons.iter().filter(|i| i.active) {
            let h = icon.height.min(mon.h).max(1);
            let w = icon.width.min(mon.w).max(1);
            // One dead icon (DestroyNotify still in flight) must not abort
            // the whole layout pass and force a retry on every event.
            if let Err(err) = conn.configure_window(
                icon.window,
                &ConfigureWindowAux::new()
                    .x(cursor.saturating_sub(x))
                    .y(tray_icon_y(mon.h, h, text_center_y))
                    .width(w)
                    .height(h),
            ) {
                tracing::warn!("tray icon {:#x} configure failed: {err}", icon.window);
                continue;
            }
            conn.change_window_attributes(
                icon.window,
                &ChangeWindowAttributesAux::new().background_pixel(config.colors.norm_bg),
            )
            .ok();
            conn.map_window(icon.window).ok();
            cursor = cursor
                .saturating_add(w.min(i32::MAX as u32) as i32)
                .saturating_add(spacing);
        }
        for icon in self.icons.iter().filter(|i| !i.active) {
            conn.unmap_window(icon.window).ok();
        }
        conn.flush()?;
        self.dirty = false;
        self.applied = Some(signature);
        Ok(())
    }

    /// Send a XEmbed message to every embedded icon.
    pub fn broadcast(&self, conn: &RustConnection, atoms: &Atoms, message: u32) -> Result<()> {
        if self.failed {
            return Ok(());
        }
        for icon in &self.icons {
            let event = client_message_bytes(
                icon.window,
                atoms.xembed,
                [x11rb::CURRENT_TIME, message, 0, 0, 0],
            );
            conn.send_event(false, icon.window, EventMask::NO_EVENT, event)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn icon(window: Window, active: bool) -> Icon {
        Icon {
            window,
            width: 16,
            height: 16,
            active,
            unmap_strikes: 0,
            last_unmap: None,
        }
    }

    fn tray(icons: Vec<Icon>) -> Systray {
        Systray {
            window: 1,
            icons,
            failed: false,
            dirty: false,
            applied: None,
        }
    }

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
        let tray = tray(vec![icon(2, true), icon(3, false)]);
        assert_eq!(tray.width(config), config.systray_spacing + 16);
    }

    #[test]
    fn centered_tray_gap_is_measured_to_first_icon_and_keeps_internal_spacing() {
        let mut config = crate::config::DEFAULT_CONFIG;
        // Isolate the centered-clock mode: the default config also enables
        // after-Caps placement, which independently suppresses leading inset.
        config.systray_after_caps_lock = false;
        let two_icons = tray(vec![icon(2, true), icon(3, true)]);

        assert_eq!(tray_leading_spacing(&config), 0);
        assert_eq!(tray_spacing(&config), 12);
        // Two icon widths + one internal gap + one trailing inset.
        assert_eq!(two_icons.width(&config), 2 * 16 + 2 * 12);

        config.systray_centered = false;
        assert_eq!(tray_leading_spacing(&config), 12);
        // Legacy layout retains both outer insets.
        assert_eq!(two_icons.width(&config), 2 * 16 + 3 * 12);
    }

    #[test]
    fn after_caps_lock_tray_has_no_leading_spacing_without_centering() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = true;
        config.systray_centered = false;

        assert!(config.systray_after_caps_lock_active());
        assert_eq!(tray_leading_spacing(&config), 0);
        let two_icons = tray(vec![icon(2, true), icon(3, true)]);
        assert_eq!(two_icons.width(&config), 2 * 16 + 2 * 12);
    }

    #[test]
    fn failed_tray_reserves_minimum_width() {
        let mut t = tray(vec![]);
        t.failed = true;
        assert_eq!(t.width(&crate::config::DEFAULT_CONFIG), 1);
    }

    #[test]
    fn network_gap_is_independent_of_internal_tray_spacing() {
        let config = &crate::config::DEFAULT_CONFIG;
        assert_eq!(tray_network_gap(config), 10);
        assert_eq!(tray_spacing(config), 12);
    }

    #[test]
    fn tray_metrics_scale_with_dpi_and_respect_bar_height() {
        let mut config = crate::config::DEFAULT_CONFIG;
        assert_eq!(tray_icon_limit(&config), 14);
        assert_eq!(tray_spacing(&config), 12);
        config.dpi = 144.0;
        assert_eq!(tray_icon_limit(&config), 21);
        assert_eq!(tray_spacing(&config), 18);
        config.dpi = 96.0;
        config.bar_height = 16;
        assert_eq!(tray_icon_limit(&config), 7);
    }

    #[test]
    fn tray_follows_the_centered_clock_and_stays_before_status_controls() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = false;
        let mon = Rect::new(0, 0, 1920, 32);
        assert_eq!(
            tray_x(mon, 64, 40, Some(1200), None, Some(1020), &config),
            Some(1030)
        );

        let offset_monitor = Rect::new(100, 0, 1001, 32);
        assert_eq!(
            tray_x(offset_monitor, 64, 40, Some(800), None, Some(560), &config),
            Some(670)
        );
    }

    #[test]
    fn centered_tray_stays_before_the_launcher_control_cluster() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = false;
        config.systray_centered = true;
        let mon = Rect::new(0, 0, 1600, 32);
        // Clock content ends at 769; the first tray pixel starts after 10 px.
        // A 200 px tray leaves the same 10 px gap before MENU at x=989.
        assert_eq!(
            tray_x(mon, 200, 0, Some(989), None, Some(769), &config),
            Some(779)
        );
        assert_eq!(
            tray_x(mon, 201, 0, Some(989), None, Some(769), &config),
            None
        );
    }

    #[test]
    fn tray_is_hidden_instead_of_overlapping_when_clock_interval_is_too_narrow() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = false;
        let mon = Rect::new(0, 0, 1920, 32);
        assert_eq!(
            tray_x(mon, 150, 40, Some(1030), None, Some(1020), &config),
            None
        );
        assert_eq!(tray_x(mon, 64, 40, Some(1200), None, None, &config), None);
    }

    #[test]
    fn tray_is_placed_immediately_after_caps_lock_anchor() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = true;
        config.systray_centered = false;
        let mon = Rect::new(0, 0, 1920, 32);
        assert_eq!(
            tray_x(mon, 64, 40, None, Some(1600), None, &config),
            Some(1610)
        );
        assert_eq!(tray_x(mon, 420, 40, None, Some(1500), None, &config), None);

        let offset_monitor = Rect::new(100, 0, 1000, 32);
        assert_eq!(
            tray_x(offset_monitor, 64, 40, None, Some(800), None, &config),
            Some(910)
        );
    }

    #[test]
    fn tray_keeps_legacy_before_status_placement_when_centering_is_disabled() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = false;
        config.systray_centered = false;
        let mon = Rect::new(0, 0, 1920, 32);
        assert_eq!(
            tray_x(mon, 64, 40, Some(1200), None, None, &config),
            Some(1200 - 64 - config.systray_network_gap as i32)
        );
        assert_eq!(
            tray_x(mon, 64, 40, None, None, None, &config),
            Some(1920 - 64 - 40 - config.status_gap as i32 - config.systray_network_gap as i32)
        );
        assert_eq!(tray_x(mon, 64, 40, Some(10), None, None, &config), Some(0));
    }

    #[test]
    fn tray_stays_at_the_far_right_when_before_network_is_disabled() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = false;
        config.systray_centered = false;
        config.systray_before_network = false;
        let mon = Rect::new(100, 0, 1000, 32);
        assert_eq!(
            tray_x(mon, 50, 30, Some(450), None, None, &config),
            Some(100 + 1000 - 50)
        );
    }

    #[test]
    fn centered_tray_never_overlaps_clock_or_controls_across_layouts() {
        let mut config = crate::config::DEFAULT_CONFIG;
        config.systray_after_caps_lock = false;
        let gap = config.systray_network_gap as i32;
        for mon_w in [800i32, 1280, 1600, 1920, 2560] {
            let mon = Rect::new(0, 0, mon_w as u32, 32);
            for clock_right in [mon_w / 4, mon_w / 2, mon_w * 3 / 4] {
                for controls_left in [clock_right + 120, mon_w] {
                    for total in [26u32, 64, 150, 300, 600] {
                        if let Some(x) = tray_x(
                            mon,
                            total,
                            40,
                            Some(controls_left),
                            None,
                            Some(clock_right),
                            &config,
                        ) {
                            assert!(
                                x >= clock_right + gap,
                                "tray at {x} overlaps clock ending {clock_right}"
                            );
                            assert!(
                                x + total as i32 <= controls_left - gap,
                                "tray at {x} (+{total}) overlaps controls at {controls_left}"
                            );
                            assert!(x >= 0 && x + total as i32 <= mon_w);
                        }
                    }
                }
            }
        }
        // After-CapsLock mode: tray follows the caps anchor inside the bar.
        config.systray_after_caps_lock = true;
        config.systray_centered = false;
        for mon_w in [800i32, 1280, 1920] {
            let mon = Rect::new(0, 0, mon_w as u32, 32);
            for caps_right in [0, mon_w / 2, mon_w - 100] {
                for total in [26u32, 64, 200] {
                    if let Some(x) = tray_x(mon, total, 40, None, Some(caps_right), None, &config) {
                        assert_eq!(x, caps_right + gap);
                        assert!(x + total as i32 <= mon_w);
                    }
                }
            }
        }
    }

    #[test]
    fn tray_icons_follow_the_text_cap_line_and_stay_clamped() {
        // Align image-based tray icons with the visible uppercase text ink,
        // which sits above the geometric centre of the full line box.
        assert_eq!(tray_icon_y(32, 12, 14), 8);
        assert_eq!(tray_icon_y(33, 12, 14), 8);
        assert_eq!(tray_icon_y(31, 12, 14), 8);
        assert_eq!(tray_icon_y(8, 8, 4), 0);
        assert_eq!(tray_icon_y(1, 1, 0), 0);
        assert_eq!(tray_icon_y(0, 1, 0), 0);
    }

    #[test]
    fn icon_size_is_exact_integer_scaling() {
        assert_eq!(compute_icon_size(16, 16, 16), (16, 16));
        assert_eq!(compute_icon_size(32, 16, 16), (32, 16));
        assert_eq!(compute_icon_size(16, 32, 16), (8, 16));
        assert_eq!(compute_icon_size(0, 0, 16), (1, 1));
        assert_eq!(compute_icon_size(65535, 1, 16), (65535, 1));
    }

    #[test]
    fn self_unmap_ping_pong_is_bounded() {
        let mut t = tray(vec![icon(2, true)]);
        for _ in 0..UNMAP_STRIKE_LIMIT {
            assert!(t.on_icon_unmap(2), "within the limit the tray re-maps");
        }
        assert!(!t.on_icon_unmap(2), "past the limit it stops fighting");
        assert!(!t.icons[0].active);
    }

    #[test]
    fn inactive_icon_unmap_is_ignored() {
        let mut t = tray(vec![icon(2, false)]);
        assert!(!t.on_icon_unmap(2));
        assert!(!t.dirty);
    }
}
