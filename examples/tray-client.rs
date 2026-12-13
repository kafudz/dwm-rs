//! Test helper for `contrib/smoke-test.sh`: dock one fake 24x24 icon into
//! the WM's system tray, print the tray-owner and icon window ids to
//! stderr as `TRAY_OWNER=0x.. ICON=0x..`, then stay alive until killed.
//! Not installed by the PKGBUILD; built only for the smoke test.

use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageData, ClientMessageEvent, ConnectionExt, CreateWindowAux, WindowClass,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn main() {
    let (conn, screen_num) = RustConnection::connect(None).expect("connect to X server");
    let root = conn.setup().roots[screen_num].root;
    let screen = screen_num;
    let tray_atom = conn
        .intern_atom(false, format!("_NET_SYSTEM_TRAY_S{screen}").as_bytes())
        .expect("intern tray selection atom")
        .reply()
        .expect("tray selection atom reply")
        .atom;
    let tray_owner = conn
        .get_selection_owner(tray_atom)
        .expect("get tray selection owner")
        .reply()
        .expect("selection owner reply")
        .owner;
    assert_ne!(tray_owner, 0, "no system tray owner on this display");
    let opcode_atom = conn
        .intern_atom(false, b"_NET_SYSTEM_TRAY_OPCODE")
        .expect("intern tray opcode atom")
        .reply()
        .expect("opcode atom reply")
        .atom;
    let xembed_info_atom = conn
        .intern_atom(false, b"_XEMBED_INFO")
        .expect("intern _XEMBED_INFO atom")
        .reply()
        .expect("_XEMBED_INFO reply")
        .atom;

    let icon = conn.generate_id().expect("generate icon id");
    // TRAY_CLIENT_SIZE lets the smoke test simulate GtkStatusIcon plugs,
    // which start life at 1x1 (LocalSend's icon became a dot under a
    // tray that never upscales).
    let size: u16 = std::env::var("TRAY_CLIENT_SIZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        icon,
        root,
        0,
        0,
        size,
        size,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().background_pixel(0x0066_6666),
    )
    .expect("create icon window")
    .check()
    .expect("create icon window checked");
    conn.change_property32(
        x11rb::protocol::xproto::PropMode::REPLACE,
        icon,
        xembed_info_atom,
        x11rb::protocol::xproto::AtomEnum::CARDINAL,
        &[0, 1],
    )
    .expect("set _XEMBED_INFO")
    .check()
    .expect("_XEMBED_INFO checked");

    let event = ClientMessageEvent {
        response_type: CLIENT_MESSAGE_EVENT,
        format: 32,
        sequence: 0,
        window: tray_owner,
        type_: opcode_atom,
        data: ClientMessageData::from([0, 0, icon, 0, 0]),
    };
    conn.send_event(
        false,
        tray_owner,
        x11rb::protocol::xproto::EventMask::NO_EVENT,
        event,
    )
    .expect("send dock request")
    .check()
    .expect("dock request checked");
    conn.flush().expect("flush dock request");
    // The tray reparents and maps the icon; map it afterwards like real
    // tray apps do (mapping first would make the WM manage it as a client).
    std::thread::sleep(Duration::from_millis(300));
    conn.map_window(icon)
        .expect("map icon")
        .check()
        .expect("map checked");
    conn.flush().expect("flush map");

    eprintln!("TRAY_OWNER={tray_owner:#x} ICON={icon:#x}");
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}
