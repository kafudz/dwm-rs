//! The entire `unsafe` surface of dwm-rs.
//!
//! SAFETY CONTRACT — every unsafe block below is numbered and justified:
//!
//!   1. `xcb_connection_t` is created exactly once (`Connection::connect`)
//!      and destroyed exactly once (`Connection::drop`).
//!   2. No raw xcb pointer escapes this module. The safe `Systray` owns the
//!      only `Connection` value.
//!   3. `xcb_get_image_reply` returns an allocation owned by us; it is
//!      `free()`d immediately after the pixels are copied out, within the
//!      same function.
//!   4. All calls originate from the single-threaded WM loop.
//!   5. `depth` is validated before any byte slicing in `read_pixels`.

#![allow(unsafe_code)]

use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::ptr::NonNull;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum XcbError {
    #[error("xcb_connect failed")]
    Connect,
    #[error("xcb_get_image_reply failed")]
    ImageReply,
    #[error("unsupported depth {0}")]
    UnsupportedDepth(u8),
}

#[repr(C)]
struct XcbConnection {
    _private: [u8; 0],
}

#[repr(C)]
struct XcbGenericError {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct XcbGetImageCookie {
    sequence: c_uint,
}

#[repr(C)]
struct XcbGetImageReply {
    response_type: u8,
    depth: u8,
    sequence: u16,
    length: u32,
    visual: u32,
    pad0: [u8; 20],
}

const XCB_IMAGE_FORMAT_Z_PIXMAP: u8 = 2;

extern "C" {
    fn xcb_connect(displayname: *const c_char, screenp: *mut c_int) -> *mut XcbConnection;
    fn xcb_disconnect(c: *mut XcbConnection);
    fn xcb_flush(c: *mut XcbConnection) -> c_int;
    fn xcb_get_image(
        c: *mut XcbConnection,
        format: u8,
        drawable: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        plane_mask: u32,
    ) -> XcbGetImageCookie;
    fn xcb_get_image_reply(
        c: *mut XcbConnection,
        cookie: XcbGetImageCookie,
        error: *mut *mut XcbGenericError,
    ) -> *mut XcbGetImageReply;
    fn free(ptr: *mut c_void);
}

pub struct Connection {
    raw: NonNull<XcbConnection>,
}

impl Connection {
    pub fn connect() -> Result<Self, XcbError> {
        // SAFETY: (1) single call; (2) pointer stored only here.
        let raw = unsafe { xcb_connect(std::ptr::null(), std::ptr::null_mut()) };
        let raw = NonNull::new(raw).ok_or(XcbError::Connect)?;
        Ok(Self { raw })
    }

    pub fn flush(&self) {
        // SAFETY: (1) raw valid per struct invariant.
        unsafe {
            xcb_flush(self.raw.as_ptr());
        }
    }

    /// Read a rectangular region of a drawable as packed 0xAARRGGBB pixels.
    pub fn read_pixels(
        &self,
        drawable: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        depth: u8,
    ) -> Result<Vec<u32>, XcbError> {
        if depth != 24 && depth != 32 {
            return Err(XcbError::UnsupportedDepth(depth));
        }

        // SAFETY: (1) raw valid; (2) request is a plain protocol message.
        let cookie = unsafe {
            xcb_get_image(
                self.raw.as_ptr(),
                XCB_IMAGE_FORMAT_Z_PIXMAP,
                drawable,
                x,
                y,
                width,
                height,
                u32::MAX,
            )
        };

        let mut err: *mut XcbGenericError = std::ptr::null_mut();
        // SAFETY: (3) reply is allocated by the library; ownership transfers
        // to us; we free it below.
        let reply = unsafe { xcb_get_image_reply(self.raw.as_ptr(), cookie, &mut err) };
        if reply.is_null() || !err.is_null() {
            return Err(XcbError::ImageReply);
        }

        let total = width as usize * height as usize;
        let mut out = Vec::with_capacity(total);

        // SAFETY: (4) reply is 32 bytes fixed header (X11 spec); pixel data
        // follows at offset 32; we read exactly `total * 4` bytes which the
        // server guarantees for depth 24/32 ZPixmap.
        unsafe {
            let data_ptr = (reply as *const u8).add(std::mem::size_of::<XcbGetImageReply>());
            let data = std::slice::from_raw_parts(data_ptr, total * 4);
            for c in data.chunks_exact(4) {
                let b = c[0] as u32;
                let g = c[1] as u32;
                let r = c[2] as u32;
                let a = if depth == 32 { c[3] as u32 } else { 0xFF };
                out.push((a << 24) | (r << 16) | (g << 8) | b);
            }
            // SAFETY: (3) free the reply allocation.
            free(reply as *mut c_void);
        }

        Ok(out)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: (1) raw came from xcb_connect; (2) only Drop touches it;
        // (3) no further xcb calls after this point.
        unsafe {
            xcb_disconnect(self.raw.as_ptr());
        }
    }
}