//! Systray subsystem. Safe public API; unsafe bridge in `xcb_bridge`.

pub mod protocol;
mod xcb_bridge;

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use crate::atoms::Atoms;

pub struct Systray {
    pub owner_window: Window,
    pub bridge: xcb_bridge::Connection,
}

impl Systray {
    pub fn start(conn: &RustConnection, screen_num: usize) -> Result<Self> {
        let root = conn.setup().roots[screen_num].root;
        let atoms = Atoms::new(conn)?;

        let owner_window = conn.generate_id()?;

        let _ = conn.set_selection_owner(
            atoms.net_system_tray_s0,
            owner_window,
            x11rb::CURRENT_TIME,
        );

        let bridge = xcb_bridge::Connection::connect()
            .map_err(|e| anyhow::anyhow!("xcb_bridge: {}", e))?;

        Ok(Self { owner_window, bridge })
    }
}