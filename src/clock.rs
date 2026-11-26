//! Bar clock: formatted local time plus a once-a-minute wake-up tick.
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

/// `strftime` format shown in the bar, e.g. `Thu 26 Nov  16:51`.
const CLOCK_FORMAT: &str = "+%a %d %b  %H:%M";

/// Current local time as bar text. Empty when `date` is unavailable, in which
/// case the bar simply shows no clock.
pub fn clock_text() -> String {
    date_output(CLOCK_FORMAT)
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

/// Seconds to sleep so the next wake-up lands on a minute boundary.
pub fn seconds_to_next_minute(unix_secs: u64) -> u64 {
    60 - unix_secs % 60
}

/// Start a detached thread that touches `atom` on the root window at every
/// minute boundary. The WM already selects `PropertyChange` on the root, so
/// the property notification wakes its blocking event loop. The thread owns
/// its own X connection and exits quietly if that connection dies.
pub fn spawn_ticker(root: Window, atom: Atom) {
    let spawned = std::thread::Builder::new()
        .name("dwm-rs-clock".into())
        .spawn(move || {
            let Ok((conn, _)) = RustConnection::connect(None) else {
                return;
            };
            loop {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                std::thread::sleep(Duration::from_secs(seconds_to_next_minute(now)));
                let sent = conn
                    .change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &[0])
                    .is_ok();
                if !sent || conn.flush().is_err() {
                    return;
                }
            }
        });
    if let Err(err) = spawned {
        tracing::warn!("clock ticker not started: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_minute_is_always_between_one_and_sixty_seconds() {
        assert_eq!(seconds_to_next_minute(0), 60);
        assert_eq!(seconds_to_next_minute(59), 1);
        assert_eq!(seconds_to_next_minute(61), 59);
        for s in 0..300 {
            assert!((1..=60).contains(&seconds_to_next_minute(s)));
        }
    }
}
