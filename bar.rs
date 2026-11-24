use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

use crate::util::Rect;

pub const BAR_HEIGHT: u32 = 20;

pub fn create_bar(
    conn: &RustConnection,
    bar_win: Window,
    root: Window,
    geom: Rect,
    bg: u32,
) -> Result<()> {
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        bar_win,
        root,
        0,
        0,
        geom.w as u16,
        BAR_HEIGHT as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(bg)
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
    )?;
    Ok(())
}