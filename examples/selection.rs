//! Temporary diagnostic: own `_NET_WM_CM_Sn` and stay alive so the built-in
//! compositor refuses to start. Used to check tiling rendering without a
//! compositor while `config.compositor` is still true.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

fn main() {
    let (conn, screen_num) = RustConnection::connect(None).unwrap();
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let win = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    let atom = conn
        .intern_atom(false, format!("_NET_WM_CM_S{screen_num}").as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    if std::env::args().any(|arg| arg == "query") {
        let owner = conn.get_selection_owner(atom).unwrap().reply().unwrap().owner;
        println!("_NET_WM_CM_{screen_num} owner={owner:#x}");
        return;
    }
    conn.set_selection_owner(win, atom, x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
    let owner = conn.get_selection_owner(atom).unwrap().reply().unwrap().owner;
    println!("owning _NET_WM_CM_{screen_num}: {owner:#x} window {win:#x}");
    loop {
        let _ = conn.get_input_focus().unwrap().reply();
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}
