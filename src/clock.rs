//! Bar clock text, plus the background ticker that wakes the WM once a minute
//! (clock) and every few seconds (network status).
//!
//! The crate has no libc/chrono dependency (and no `unsafe`), so the local
//! time zone is resolved by `date(1)`. It runs at most once per minute, never
//! per bar redraw: the result is cached in `Wm::clock_text`.

use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt;

/// `strftime` format shown in the bar, e.g. `16:51`. Day, month and date are
/// deliberately not shown; the calendar popup has them.
const CLOCK_FORMAT: &str = "+%H:%M";

/// Nerd Font clock symbol (nf-fa-clock_o) shown before the time.
pub const CLOCK_ICON: &str = "\u{f017}";
/// Fixed pixel size of the clock glyph in the bar.
pub const CLOCK_ICON_SIZE: u32 = 14;
/// Gap between the clock glyph and the time text.
pub const CLOCK_ICON_GAP: u32 = 10;
/// Nerd Font padlock (nf-fa-lock) shown after the time while Caps Lock is on.
pub const CAPS_ICON: &str = "\u{f023}";
/// Nerd Font open padlock (nf-fa-unlock) shown after the time while Caps Lock
/// is off. The indicator is always on the right of the clock.
pub const CAPS_UNLOCK_ICON: &str = "\u{f09c}";
/// Fixed pixel size of the Caps Lock glyph in the bar.
pub const CAPS_ICON_SIZE: u32 = 14;
/// Gap between the time text and the Caps Lock glyph.
pub const CAPS_ICON_GAP: u32 = 10;

/// Current local time as bar text, e.g. `16:51`. The bar draws explicit 10 px
/// gaps around the time, so the string itself carries no separator spaces. A
/// lock or unlocked-padlock glyph always follows the time on the right, so the
/// Caps Lock state stays visible. Empty when `date` is unavailable, in which
/// case the bar simply shows no clock.
pub fn clock_text(caps_lock: bool) -> String {
    with_clock_icon(&date_output(CLOCK_FORMAT), caps_lock)
}

/// Join the clock glyph, time and Caps Lock state glyph. Spacing is left to the
/// bar renderer so both gaps are exact pixels rather than font-dependent space
/// characters.
fn with_clock_icon(time: &str, caps_lock: bool) -> String {
    if time.is_empty() {
        return String::new();
    }
    let state = if caps_lock {
        CAPS_ICON
    } else {
        CAPS_UNLOCK_ICON
    };
    format!("{CLOCK_ICON}{time}{state}")
}

/// Split the bar clock text into its time tail and Caps Lock state. The bool is
/// `true` for the locked glyph and `false` for the unlocked one. The bar
/// renderer uses the tail for ordinary text and draws both icons as fitted
/// glyphs, so the whole layout stays measured by [`super::bar::Bar::clock_span`].
pub fn clock_text_parts(text: &str) -> Option<(&str, bool)> {
    let tail = text.strip_prefix(CLOCK_ICON)?;
    if let Some(time) = tail.strip_suffix(CAPS_ICON) {
        Some((time, true))
    } else {
        tail.strip_suffix(CAPS_UNLOCK_ICON)
            .map(|time| (time, false))
    }
}

/// Run `date <format>` and return its trimmed stdout, or an empty string.
pub fn date_output(format: &str) -> String {
    Command::new("date")
        .arg(format)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// The ticker wakes on every multiple of this many seconds.
const POLL_SECS: u64 = 5;

/// Seconds to sleep so the next wake-up lands on a [`POLL_SECS`] boundary.
/// Minute boundaries are such boundaries, so the clock is never late.
pub fn seconds_to_next_poll(unix_secs: u64) -> u64 {
    POLL_SECS - unix_secs % POLL_SECS
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Start a detached thread that drives the bar's periodic updates. It owns
/// its own X connection and reconnects if the X server or connection restarts.
///
/// * Every [`POLL_SECS`] it polls the network status off the WM thread and
///   republishes the value on the root window. Publishing even an unchanged
///   value acts as a heartbeat: a WM that has just restarted can resynchronise
///   its bar from the cached property, and a previously failed tray can retry
///   acquiring the selection.
/// * At every minute boundary, and once at start, it touches `tick_atom`.
///
/// The WM already selects `PropertyChange` on the root, so either property
/// notification wakes its blocking event loop. Connection failures are
/// retried with bounded backoff instead of silently killing the ticker thread.
pub fn spawn_ticker(root: Window, tick_atom: Atom, network_atom: Atom, utf8_atom: Atom) {
    let spawned = std::thread::Builder::new()
        .name("dwm-rs-ticker".into())
        .spawn(move || {
            let mut conn: Option<RustConnection> = None;
            let mut reconnect_delay = Duration::from_millis(250);
            let mut last_clock_minute: Option<u64> = None;

            loop {
                if conn.is_none() {
                    match RustConnection::connect(None) {
                        Ok((connection, _)) => {
                            conn = Some(connection);
                            reconnect_delay = Duration::from_millis(250);
                        }
                        Err(error) => {
                            tracing::warn!("status ticker could not connect to X: {error}");
                            std::thread::sleep(reconnect_delay);
                            reconnect_delay = reconnect_delay
                                .saturating_mul(2)
                                .min(Duration::from_secs(5));
                            continue;
                        }
                    }
                }

                // Never let status queries block the WM event loop. Their
                // command helpers have deadlines and fallbacks of their own.
                let network = crate::network::status_text();
                let now = unix_secs();
                let minute = now / 60;
                let tick_due = last_clock_minute != Some(minute);

                let send_ok = if let Some(connection) = conn.as_ref() {
                    let network_ok = connection
                        .change_property8(
                            PropMode::REPLACE,
                            root,
                            network_atom,
                            utf8_atom,
                            network.as_bytes(),
                        )
                        .is_ok();
                    let tick_ok = !tick_due
                        || connection
                            .change_property32(
                                PropMode::REPLACE,
                                root,
                                tick_atom,
                                AtomEnum::CARDINAL,
                                &[0],
                            )
                            .is_ok();
                    network_ok && tick_ok && connection.flush().is_ok()
                } else {
                    false
                };

                if !send_ok {
                    tracing::warn!("status ticker lost its X connection; reconnecting");
                    conn = None;
                    std::thread::sleep(reconnect_delay);
                    reconnect_delay = reconnect_delay
                        .saturating_mul(2)
                        .min(Duration::from_secs(5));
                    continue;
                }

                if tick_due {
                    last_clock_minute = Some(minute);
                }
                std::thread::sleep(Duration::from_secs(seconds_to_next_poll(unix_secs())));
            }
        });
    if let Err(err) = spawned {
        tracing::warn!("ticker thread not started: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_icon_is_a_single_glyph_rendered_at_fourteen_pixels() {
        assert_eq!(CLOCK_ICON.chars().count(), 1);
        assert_eq!(CLOCK_ICON_SIZE, 14);
        assert_eq!(CLOCK_ICON_GAP, 10);
        assert_eq!(CAPS_ICON.chars().count(), 1);
        assert_eq!(CAPS_UNLOCK_ICON.chars().count(), 1);
        assert_ne!(CAPS_ICON, CAPS_UNLOCK_ICON);
        assert_eq!(CAPS_ICON_SIZE, 14);
        assert_eq!(CAPS_ICON_GAP, 10);
        assert_eq!(CLOCK_FORMAT, "+%H:%M");
    }

    #[test]
    fn clock_icon_does_not_embed_a_space_before_time() {
        assert_eq!(
            with_clock_icon("21:45", false),
            format!("{CLOCK_ICON}21:45{CAPS_UNLOCK_ICON}")
        );
        assert!(with_clock_icon("", false).is_empty());
        assert!(with_clock_icon("", true).is_empty());
    }

    #[test]
    fn caps_lock_state_icon_is_always_appended_after_the_time() {
        let unlocked = with_clock_icon("21:45", false);
        let locked = with_clock_icon("21:45", true);
        assert_eq!(unlocked, format!("{CLOCK_ICON}21:45{CAPS_UNLOCK_ICON}"));
        assert_eq!(locked, format!("{CLOCK_ICON}21:45{CAPS_ICON}"));
        assert_eq!(clock_text_parts(&unlocked), Some(("21:45", false)));
        assert_eq!(clock_text_parts(&locked), Some(("21:45", true)));
        assert_eq!(clock_text_parts(""), None);
        assert_eq!(clock_text_parts(&format!("{CLOCK_ICON}21:45")), None);
    }

    #[test]
    fn next_poll_is_always_between_one_and_five_seconds() {
        assert_eq!(seconds_to_next_poll(0), 5);
        assert_eq!(seconds_to_next_poll(4), 1);
        assert_eq!(seconds_to_next_poll(59), 1);
        // Every minute boundary is a poll boundary.
        for minute in 0..5u64 {
            let now = minute * 60 + 55;
            assert_eq!((now + seconds_to_next_poll(now)) % 60, 0);
        }
        for s in 0..300 {
            assert!((1..=POLL_SECS).contains(&seconds_to_next_poll(s)));
        }
    }
}
