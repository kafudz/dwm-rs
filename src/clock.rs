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
pub const CLOCK_ICON_SIZE: u32 = 16;

/// Current local time as bar text, e.g. ` 16:51`. Empty when `date` is
/// unavailable, in which case the bar simply shows no clock.
pub fn clock_text() -> String {
    let time = date_output(CLOCK_FORMAT);
    if time.is_empty() {
        time
    } else {
        format!("{CLOCK_ICON}  {time}")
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
/// its own X connection and exits quietly if that connection dies.
///
/// * Every [`POLL_SECS`] it polls the network status (this may block on
///   `nmcli`, which is why it does not run on the WM thread) and, when the
///   label changed, publishes it as a UTF-8 property `network_atom` on the
///   root window.
/// * At every minute boundary, and once at start, it touches `tick_atom`.
///
/// The WM already selects `PropertyChange` on the root, so either property
/// notification wakes its blocking event loop.
pub fn spawn_ticker(root: Window, tick_atom: Atom, network_atom: Atom, utf8_atom: Atom) {
    let spawned = std::thread::Builder::new()
        .name("dwm-rs-ticker".into())
        .spawn(move || {
            let Ok((conn, _)) = RustConnection::connect(None) else {
                return;
            };
            let mut last_network: Option<String> = None;
            let mut minute_tick = true;
            loop {
                let network = crate::network::status_text();
                if last_network.as_deref() != Some(network.as_str()) {
                    let sent = conn
                        .change_property8(
                            PropMode::REPLACE,
                            root,
                            network_atom,
                            utf8_atom,
                            network.as_bytes(),
                        )
                        .is_ok();
                    if !sent {
                        return;
                    }
                    last_network = Some(network);
                }
                if minute_tick {
                    let sent = conn
                        .change_property32(
                            PropMode::REPLACE,
                            root,
                            tick_atom,
                            AtomEnum::CARDINAL,
                            &[0],
                        )
                        .is_ok();
                    if !sent {
                        return;
                    }
                }
                if conn.flush().is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(seconds_to_next_poll(unix_secs())));
                minute_tick = unix_secs() % 60 < POLL_SECS;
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
    fn clock_icon_is_a_single_glyph_rendered_at_sixteen_pixels() {
        assert_eq!(CLOCK_ICON.chars().count(), 1);
        assert_eq!(CLOCK_ICON_SIZE, 16);
        assert_eq!(CLOCK_FORMAT, "+%H:%M");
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
