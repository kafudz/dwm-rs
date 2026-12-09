//! Temporary diagnostic: paint a bright marker into an existing window's
//! backing pixmap. Used to test whether the compositor's settle repaints make a
//! client redraw stale content after a tiling resize.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

fn main() {
    let mut args = std::env::args().skip(1);
    let window: Window = args
        .next()
        .expect("window id")
        .trim_start_matches("0x")
        .parse::<u32>()
        .map(Window::from)
        .expect("hex window id");
    let (conn, _screen) = RustConnection::connect(None).unwrap();
    let n = conn.setup().roots[0].root;
    let kids = conn.query_tree(n).unwrap().reply().unwrap().children;
    println!("display env={:?} root={n:#x} children={} has={}", std::env::var("DISPLAY"), kids.len(), kids.contains(&window));
    let g = conn.get_geometry(window).unwrap().reply().unwrap();
    println!("window {window:#x}: {}x{} at {},{}+{}", g.width, g.height, g.x, g.y, g.border_width);
    let gc = conn.generate_id().unwrap();
    conn.create_gc(gc, window, &CreateGCAux::new().foreground(0x0000_ff00))
        .unwrap()
        .check()
        .unwrap();
    conn.poly_fill_rectangle(
        window,
        gc,
        &[Rectangle {
            x: 200,
            y: 200,
            width: 400,
            height: 2,
        }],
    )
    .unwrap()
    .check()
    .unwrap();
    conn.free_gc(gc).unwrap().check().unwrap();
    conn.flush().unwrap();
    let _ = conn.get_input_focus().unwrap().reply().unwrap();
    println!("injected into {window:#x}");
}
