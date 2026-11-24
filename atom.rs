use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Atom;
use x11rb::rust_connection::RustConnection;

pub struct Atoms {
    pub wm_protocols: Atom,
    pub wm_delete: Atom,
    pub utf8_string: Atom,
    pub net_wm_name: Atom,
    pub net_wm_window_type: Atom,
    pub net_system_tray_s0: Atom,
    pub net_system_tray_opcode: Atom,
    pub net_system_tray_orientation: Atom,
    pub manager: Atom,
    pub xembed: Atom,
    pub xembed_info: Atom,
}

impl Atoms {
    pub fn new(conn: &RustConnection) -> Result<Self> {
        Ok(Self {
            wm_protocols: intern(conn, b"WM_PROTOCOLS")?,
            wm_delete: intern(conn, b"WM_DELETE_WINDOW")?,
            utf8_string: intern(conn, b"UTF8_STRING")?,
            net_wm_name: intern(conn, b"_NET_WM_NAME")?,
            net_wm_window_type: intern(conn, b"_NET_WM_WINDOW_TYPE")?,
            net_system_tray_s0: intern(conn, b"_NET_SYSTEM_TRAY_S0")?,
            net_system_tray_opcode: intern(conn, b"_NET_SYSTEM_TRAY_OPCODE")?,
            net_system_tray_orientation: intern(conn, b"_NET_SYSTEM_TRAY_ORIENTATION")?,
            manager: intern(conn, b"MANAGER")?,
            xembed: intern(conn, b"_XEMBED")?,
            xembed_info: intern(conn, b"_XEMBED_INFO")?,
        })
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<Atom> {
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}    net_system_tray_orientation: intern(conn, b"_NET_SYSTEM_TRAY_ORIENTATION")?,
            manager: intern(conn, b"MANAGER")?,
            xembed: intern(conn, b"_XEMBED")?,
            xembed_info: intern(conn, b"_XEMBED_INFO")?,
        })
    }
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<Atom> {
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}