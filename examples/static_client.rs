//! A deliberately lazy top-level client: paints its interior once and never
//! redraws on Expose. Used to see whether the server copies old border pixels
//! into the resized backing pixmap.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

fn main() {
    let (conn, screen_num) = RustConnection::connect(None).unwrap();
    let screen = &conn.setup().roots[screen_num];
    let window = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        0,
        0,
        600,
        400,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(0x0000_0000)
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::EXPOSURE),
    )
    .unwrap();
    conn.map_window(window).unwrap();
    conn.flush().unwrap();
    // Let the WM finish managing and tiling the window first, then paint a
    // solid green interior exactly once.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let green = conn.generate_id().unwrap();
    conn.create_gc(
        green,
        window,
        &CreateGCAux::new().foreground(0x0000_ff00),
    )
    .unwrap();
    conn.poly_fill_rectangle(
        window,
        green,
        &[Rectangle {
            x: 0,
            y: 0,
            width: 600,
            height: 400,
        }],
    )
    .unwrap();
    conn.flush().unwrap();
    // Keep the connection alive but never repaint.
    loop {
        match conn.wait_for_event() {
            Ok(_) => {}
            Err(_) => break,
        }
    }
}
