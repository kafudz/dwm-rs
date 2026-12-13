//! Geometry and tag helpers shared by layouts and the window manager.

#![allow(clippy::cast_possible_truncation)]
use std::time::Duration;

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use x11rb::rust_connection::RustConnection;

/// Sleep in the kernel until the X11 socket is readable or `timeout` expires.
///
/// Popups that also need a periodic refresh use this instead of
/// `poll_for_event` plus `thread::sleep`, which woke the CPU 10-40 times a
/// second while a popup sat idle. Input now wakes the process immediately and
/// an idle popup wakes only when its next refresh is actually due.
pub(crate) fn wait_for_x_input(conn: &RustConnection, timeout: Duration) -> rustix::io::Result<()> {
    let limit = Timespec {
        tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let mut fds = [PollFd::new(conn.stream(), PollFlags::IN)];
    match poll(&mut fds, Some(&limit)) {
        Ok(_) => Ok(()),
        // A signal interrupted the wait; treat it like a completed timeout so
        // callers re-check their own state and X events.
        Err(rustix::io::Errno::INTR) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Log-and-drop a `Result` whose failure must not abort the caller but
/// must not vanish silently either (tray refresh, focus/list property
/// writes, stopping a helper child). Teardown discards — flush, kill,
/// free on a possibly dead connection or reaped child — deliberately
/// stay `let _ =` at their sites: the next loop iteration surfaces a
/// dead connection as a hard error.
pub(crate) fn discard_logged<T, E: std::fmt::Display>(result: Result<T, E>, what: &str) {
    if let Err(error) = result {
        tracing::debug!(operation = what, %error, "discarding failed operation");
    }
}

/// A rectangle in root-window coordinates. `w`/`h` are always >= 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// Shrink by `border_px` on every side. X11 geometry includes the border,
    /// while layout areas describe the full area available to a client.
    pub const fn inset_border(self, border_px: u16) -> Self {
        let b = border_px as u32 * 2;
        Self {
            x: self.x,
            y: self.y,
            w: self.w.saturating_sub(b),
            h: self.h.saturating_sub(b),
        }
    }

    /// Shrink by `by` pixels on every side, never below 1x1: when the rectangle
    /// is too small the margin shrinks instead of the rectangle vanishing.
    pub const fn shrink(self, by: u32) -> Self {
        let bx = if by < self.w.saturating_sub(1) / 2 {
            by
        } else {
            self.w.saturating_sub(1) / 2
        };
        let by_ = if by < self.h.saturating_sub(1) / 2 {
            by
        } else {
            self.h.saturating_sub(1) / 2
        };
        Self {
            x: self.x + bx as i32,
            y: self.y + by_ as i32,
            w: self.w - 2 * bx,
            h: self.h - 2 * by_,
        }
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        let x64 = x as i64;
        let y64 = y as i64;
        let rx = self.x as i64;
        let ry = self.y as i64;
        x64 >= rx && y64 >= ry && x64 < rx + self.w as i64 && y64 < ry + self.h as i64
    }
}

pub const NUM_TAGS: usize = 9;
pub const TAGMASK: u32 = (1u32 << NUM_TAGS) - 1;

/// The tag mask used by `view`/`tag` with argument 0: "all tags".
pub const ALL_TAGS: u32 = TAGMASK;

/// Normalise a tag mask: 0 means "all tags", unknown bits are discarded.
pub const fn normalise_tags(mask: u32) -> u32 {
    if mask == 0 {
        ALL_TAGS
    } else {
        mask & TAGMASK
    }
}

/// Clamp without panicking. If `lo > hi` the upper bound wins; callers should
/// still pass ordered bounds, but a misconfiguration must never crash the WM.
pub const fn clamp_u32(v: u32, lo: u32, hi: u32) -> u32 {
    let v = if v < lo { lo } else { v };
    if v > hi {
        hi
    } else {
        v
    }
}

/// Same contract as [`clamp_u32`]; `i32::clamp` panics on inverted bounds.
pub const fn clamp_i32(v: i32, lo: i32, hi: i32) -> i32 {
    let v = if v < lo { lo } else { v };
    if v > hi {
        hi
    } else {
        v
    }
}

/// Clamp an integer to the `u16` range. X11 geometry fields are `u16`
/// while layout math runs in wider types; clamping at the cast site keeps
/// oversized values saturating instead of wrapping.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn clamp_u16(value: i64) -> u16 {
    value.clamp(0, i64::from(u16::MAX)) as u16
}

/// Clamp an integer to the `i16` range (signed X11 geometry fields).
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn clamp_i16(value: i64) -> i16 {
    value.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16
}

/// Split `total` into `n` parts that differ by at most 1 and sum to `total`.
/// Handy for layouts that need to avoid rounding drift.
///
/// The distribution is computed in `u64` so it stays lossless even for
/// `n > u32::MAX` (the old `n.min(u32::MAX)` cast broke the sum invariant).
pub fn split_evenly(total: u32, n: usize) -> Vec<u32> {
    if n == 0 {
        return Vec::new();
    }
    let n64 = n as u64;
    let base = u64::from(total) / n64;
    let rem = u64::from(total) % n64;
    (0..n)
        .map(|i| (base + u64::from((i as u64) < rem)) as u32)
        .collect()
}

/// Width reserved for the root-window status text.
///
/// `statuswidth()` is `TEXTW(stext) - lrpad / 2 + 2`; since `TEXTW`
/// is the text width plus `lrpad`, this is `text_width + lrpad / 2 + 2` for
/// visible text. An empty status string reserves nothing, so no blank gutter
/// is left at the bar's right edge.
pub fn effective_status_width(text_width: u32, lrpad: u32) -> u32 {
    if text_width == 0 {
        return 0;
    }
    text_width.saturating_add(lrpad / 2).saturating_add(2)
}

/// Resolve the status text drawn on the bar from the root window's names.
///
/// `WM_NAME` (what `xsetroot -name` sets) takes priority; `_NET_WM_NAME` is
/// only consulted when `WM_NAME` is missing entirely.
pub fn resolve_status_text(wm_name: Option<&str>, net_wm_name: Option<&str>) -> String {
    wm_name
        .or(net_wm_name)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Run `f`, converting a panic into an `Err` carrying the panic payload.
///
/// The WM event loop wraps each step in this so one bad handler (for
/// example a slice index that slipped a bounds check) is logged and the
/// offending event dropped, instead of aborting the whole X session.
/// The closure may capture `&mut` state freely; unwinding leaves that
/// state wherever the panic struck, which is still preferable to death
/// and is healed by the next full refresh.
pub(crate) fn catch_panic<F, R>(f: F) -> Result<R, Box<dyn std::any::Any + Send>>
where
    F: FnOnce() -> R,
{
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
}

/// Human-readable message from a caught panic payload.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_normalisation() {
        assert_eq!(normalise_tags(0), ALL_TAGS);
        assert_eq!(normalise_tags(1), 1);
        assert_eq!(normalise_tags(1 << 8), 1 << 8);
        assert_eq!(normalise_tags(!0), ALL_TAGS);
    }

    #[test]
    fn inset_never_underflows() {
        assert_eq!(
            Rect::new(10, 20, 100, 50).inset_border(2),
            Rect::new(10, 20, 96, 46)
        );
        assert_eq!(Rect::new(0, 0, 1, 1).inset_border(4), Rect::new(0, 0, 0, 0));
    }

    #[test]
    fn even_split_is_lossless() {
        for total in 0..40 {
            for n in 1..8 {
                let parts = split_evenly(total, n);
                assert_eq!(parts.len(), n);
                assert_eq!(parts.iter().sum::<u32>(), total);
            }
        }
    }

    #[test]
    fn even_split_more_parts_than_pixels() {
        let parts = split_evenly(3, 10);
        assert_eq!(parts.iter().sum::<u32>(), 3);
        assert!(parts.iter().all(|&p| p <= 1));
    }

    #[test]
    fn clamps_never_panic_on_inverted_bounds() {
        assert_eq!(clamp_u32(5, 10, 2), 2);
        assert_eq!(clamp_i32(5, 10, 2), 2);
        assert_eq!(clamp_i32(-5, -10, 10), -5);
    }

    #[test]
    fn rect_contains() {
        let r = Rect::new(5, 5, 10, 10);
        assert!(r.contains(5, 5));
        assert!(r.contains(14, 14));
        assert!(!r.contains(15, 14));
        assert!(!r.contains(4, 6));
    }

    #[test]
    fn status_width_reserves_text_plus_padding() {
        assert_eq!(effective_status_width(400, 16), 410);
        assert_eq!(effective_status_width(0, 16), 0);
        assert_eq!(effective_status_width(u32::MAX, 16), u32::MAX);
    }

    #[test]
    fn root_name_beats_net_name() {
        assert_eq!(resolve_status_text(Some(" root "), Some("other")), "root");
        assert_eq!(resolve_status_text(Some(" "), Some("other")), "");
        assert_eq!(resolve_status_text(None, Some("other")), "other");
        assert_eq!(resolve_status_text(None, None), "");
    }

    #[test]
    fn clamp_helpers_saturate_to_target_range() {
        assert_eq!(super::clamp_u16(-1), 0);
        assert_eq!(super::clamp_u16(42), 42);
        assert_eq!(super::clamp_u16(70_000), u16::MAX);
        assert_eq!(super::clamp_i16(-70_000), i16::MIN);
        assert_eq!(super::clamp_i16(-12), -12);
        assert_eq!(super::clamp_i16(40_000), i16::MAX);
    }

    #[test]
    fn discard_logged_swallows_ok_and_err_without_panicking() {
        discard_logged(Ok::<(), &str>(()), "test op");
        discard_logged(Err::<(), &str>("boom"), "test op");
        discard_logged(Ok::<u32, &str>(42), "test op");
    }

    #[test]
    fn catch_panic_passes_values_through_and_catches_panics() {
        assert_eq!(catch_panic(|| 42).ok(), Some(42));
        let payload = catch_panic(|| panic!("boom {}", 7)).expect_err("panic must be caught");
        assert_eq!(panic_message(&*payload), "boom 7");
        let payload =
            catch_panic(|| std::panic::panic_any(13u32)).expect_err("panic must be caught");
        assert_eq!(panic_message(&*payload), "non-string panic payload");
    }

    #[test]
    fn shrink_insets_every_side_and_never_empties_the_rect() {
        assert_eq!(
            Rect::new(10, 20, 100, 50).shrink(6),
            Rect::new(16, 26, 88, 38)
        );
        assert_eq!(
            Rect::new(10, 20, 100, 50).shrink(0),
            Rect::new(10, 20, 100, 50)
        );
        // Too small for the margin: it shrinks to what fits, leaving 1 px.
        let r = Rect::new(0, 0, 5, 3).shrink(100);
        assert!(r.w >= 1 && r.h >= 1);
        assert_eq!(Rect::new(0, 0, 1, 1).shrink(5), Rect::new(0, 0, 1, 1));
        assert_eq!(Rect::new(0, 0, 0, 0).shrink(5).w, 0);
    }
}
