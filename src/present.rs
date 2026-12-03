//! Tear-free frame presentation through the X11 Present extension.
//!
//! Frames used to be uploaded straight into the visible window with
//! `PutImage`. A wide bar is larger than one X request, so the upload is split
//! into several requests and the server may scan out a half-updated frame;
//! that is the tearing (and, together with the lack of backing store, the
//! flicker) seen without a compositor.
//!
//! This module stages each finished frame in an off-screen pixmap and hands it
//! to the Present extension, which copies or flips it at the next vertical
//! blank. Present keeps its own reference to the pixmap until the frame is on
//! screen, so the client can free its reference immediately; every frame gets
//! a fresh pixmap, which also avoids the "pixmap still in use" hazards of a
//! hand-rolled double buffer.
//!
//! Nothing here needs a compositor. Present is provided by the X server itself
//! and works both on a bare Xorg screen and under a compositor such as picom.
//! When the extension is unavailable the caller silently keeps the old
//! `PutImage` path, so minimal X servers still work.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::image::Image;
use x11rb::protocol::present::ConnectionExt as PresentConnectionExt;
use x11rb::protocol::xproto::{ConnectionExt as XprotoConnectionExt, Gcontext, Window};
use x11rb::rust_connection::RustConnection;

/// Upload `image` to `window`, synchronized to the vertical blank when the
/// server supports Present.
///
/// `depth` must be the depth of `window` (the image was allocated with it).
/// Falls back to `PutImage` if Present is missing or rejects the request.
pub fn put_image(
    conn: &RustConnection,
    window: Window,
    gc: Gcontext,
    depth: u8,
    image: &Image<'_>,
) -> Result<()> {
    if !available(conn) {
        image.put(conn, window, gc, 0, 0)?;
        return Ok(());
    }

    let pixmap = conn.generate_id()?;
    conn.create_pixmap(depth, pixmap, window, image.width(), image.height())?;
    if let Err(err) = image.put(conn, pixmap, gc, 0, 0) {
        let _ = conn.free_pixmap(pixmap);
        return Err(err.into());
    }

    // `valid`/`update` of None mean "the whole pixmap", `target_crtc` None
    // lets the server pick the CRTC, and empty options means "wait for the
    // next vertical blank" rather than the tearing async modes.
    let presented = conn.present_pixmap(window, pixmap, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, &[]);
    // Present holds a reference until the frame is displayed, so dropping the
    // client's reference here is safe and keeps at most one pixmap alive.
    let _ = conn.free_pixmap(pixmap);

    if let Err(err) = presented {
        // Remember the failure: retrying Present on every frame would only
        // spam the log and add a round trip to an already broken path.
        PRESENT_FAILED.store(true, Ordering::Relaxed);
        tracing::warn!("Present unavailable, falling back to PutImage: {err}");
        image.put(conn, window, gc, 0, 0)?;
    }
    Ok(())
}

/// Set once a Present request has been rejected; later frames go straight to
/// `PutImage` instead of retrying a broken extension.
static PRESENT_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether the connected server advertises the Present extension.
///
/// `x11rb` caches the extension query process-wide for the connection, so
/// this is a cheap lookup after the first call.
pub fn available(conn: &RustConnection) -> bool {
    !PRESENT_FAILED.load(Ordering::Relaxed)
        && matches!(
            conn.extension_information(x11rb::protocol::present::X11_EXTENSION_NAME),
            Ok(Some(_))
        )
}
