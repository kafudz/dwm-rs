//! Temporary probe: how does the X server (Composite) treat border pixels when
//! a redirected window is resized under different bit-gravity settings?

use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

fn pixel(conn: &RustConnection, pixmap: Pixmap, x: i16, y: i16) -> u32 {
    let reply = conn
        .get_image(ImageFormat::Z_PIXMAP, pixmap, x, y, 1, 1, !0)
        .unwrap()
        .reply()
        .unwrap();
    let d = &reply.data;
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}

fn name(conn: &RustConnection, window: Window) -> Pixmap {
    let pixmap = conn.generate_id().unwrap();
    conn.composite_name_window_pixmap(window, pixmap)
        .unwrap()
        .check()
        .unwrap();
    // Force a round trip so the name completes.
    let _ = conn.get_geometry(pixmap).unwrap().reply().unwrap();
    pixmap
}

fn main() {
    let (conn, screen_num) = RustConnection::connect(None).unwrap();
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let (w, h, bw) = (120u16, 90u16, 5u16);

    let window = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        window,
        root,
        -500,
        -500,
        w,
        h,
        bw,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(0x00ff_ffff)
            .border_pixel(0x00ff_0000)
            .override_redirect(1),
    )
    .unwrap();
    conn.map_window(window).unwrap();
    conn.composite_redirect_window(window, Redirect::AUTOMATIC).unwrap();
    let _ = conn.get_geometry(window).unwrap().reply().unwrap();
    // Drain map/configure events.
    while let Ok(Some(_)) = conn.poll_for_event() {}
    let _ = matches!(conn.poll_for_event(), Ok(_));

    let pm = name(&conn, window);
    println!("initial pixmap {}x{}", conn.get_geometry(pm).unwrap().reply().unwrap().width, conn.get_geometry(pm).unwrap().reply().unwrap().height);
    println!(
        "initial border px(0,0)={:#010x} interior(5,5)={:#010x} right-border({},{})={:#010x}",
        pixel(&conn, pm, 0, 0),
        pixel(&conn, pm, 5, 5),
        w + 2 * bw - 1,
        h / 2,
        pixel(&conn, pm, (w + 2 * bw - 1) as i16, (h / 2) as i16)
    );
    conn.free_pixmap(pm).unwrap();

    // Case A: resize keeping the border, default gravity / BIT_FORGET.
    conn.change_window_attributes(
        window,
        &ChangeWindowAttributesAux::new().bit_gravity(Gravity::BIT_FORGET),
    )
    .unwrap();
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().width(u32::from(w) + 20),
    )
    .unwrap();
    let _ = conn.get_geometry(window).unwrap().reply().unwrap();
    while let Ok(Some(_)) = conn.poll_for_event() {}
    let pm = name(&conn, window);
    let geom = conn.get_geometry(pm).unwrap().reply().unwrap();
    println!(
        "A after grow+forget: pixmap {}x{} old-right-inside({},{})={:#010x} interior(5,5)={:#010x}",
        geom.width,
        geom.height,
        (w - 1) as i16,
        (h / 2) as i16,
        pixel(&conn, pm, (w - 1) as i16, (h / 2) as i16),
        pixel(&conn, pm, 5, 5)
    );
    conn.free_pixmap(pm).unwrap();

    // Case B: remove the border (separate configure), then resize with border.
    conn.change_window_attributes(
        window,
        &ChangeWindowAttributesAux::new().bit_gravity(Gravity::BIT_FORGET),
    )
    .unwrap();
    conn.configure_window(window, &ConfigureWindowAux::new().border_width(0))
        .unwrap();
    let _ = conn.get_geometry(window).unwrap().reply().unwrap();
    while let Ok(Some(_)) = conn.poll_for_event() {}
    let pm = name(&conn, window);
    let geom = conn.get_geometry(pm).unwrap().reply().unwrap();
    println!(
        "B after strip: pixmap {}x{} (0,0)={:#010x} interior(5,5)={:#010x}",
        geom.width,
        geom.height,
        pixel(&conn, pm, 0, 0),
        pixel(&conn, pm, 5, 5)
    );
    conn.free_pixmap(pm).unwrap();

    conn.change_window_attributes(
        window,
        &ChangeWindowAttributesAux::new().bit_gravity(Gravity::BIT_FORGET),
    )
    .unwrap();
    conn.configure_window(
        window,
        &ConfigureWindowAux::new()
            .width(u32::from(w) + 40)
            .border_width(u32::from(bw)),
    )
    .unwrap();
    let _ = conn.get_geometry(window).unwrap().reply().unwrap();
    while let Ok(Some(_)) = conn.poll_for_event() {}
    let pm = name(&conn, window);
    let geom = conn.get_geometry(pm).unwrap().reply().unwrap();
    println!(
        "B after restore+grow: pixmap {}x{} interior(5,5)={:#010x} (w+?)={:#010x}",
        geom.width,
        geom.height,
        pixel(&conn, pm, 5, 5),
        pixel(&conn, pm, (w + 20) as i16, (h / 2) as i16),
    );
    conn.free_pixmap(pm).unwrap();

    conn.destroy_window(window).unwrap();
    loop {
        match conn.poll_for_event() {
            Ok(Some(Event::DestroyNotify(_))) => break,
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    conn.flush().unwrap();
}
