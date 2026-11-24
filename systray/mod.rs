pub mod protocol;
#[allow(unsafe_code)]
mod xcb_bridge;

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use crate::atoms::Atoms;

pub struct Systray {
    pub bar_window: Window,
    pub connection: xcb_bridge::Connection,
}

impl Systray {
    pub fn start(conn: &RustConnection, screen_num: usize) -> Result<Self> {
        let root = conn.setup().roots[screen_num].root;
        let atoms = Atoms::new(conn)?;

        // Try to own _NET_SYSTEM_TRAY_S0
        let _ = conn.set_selection_owner(atoms.net_system_tray_s0, root, x11rb::CURRENT_TIME);

        // Create dummy bar window (simplified)
        let bar_window = conn.generate_id()?;

        let connection = xcb_bridge::Connection::connect()?;

        Ok(Self { bar_window, connection })
    }
}