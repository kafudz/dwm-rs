//! Clock formatting, status icons, background ticker, and DPI scaling helpers.

use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ChangePropertyAux, ConnectionExt, EventMask, PropMode, Window};
use x11rb::rust_connection::RustConnection;

use crate::font::dpi_scale;
use crate::network::{output_with_timeout, status_text};

pub const CLOCK_ICON: &str = "\u{f0150}";
pub const CAPS_ICON: &str = "\u{f141e}";
pub const CAPS_UNLOCK_ICON: &str = "\u{f09c}";

pub const CLOCK_ICON_SIZE: u32 = 14;
pub const CLOCK_ICON_GAP: u32 = 6;
pub const CAPS_ICON_SIZE: u32 = 14;
pub const CAPS_ICON_GAP: u32 = 6;

const TICK_INTERVAL: Duration = Duration::from_secs(1);
const DATE_CMD_TIMEOUT: Duration = Duration::from_millis(1000);

/// Scale a 96-DPI integer pixel measurement to `dpi`, keeping at least `1` px
/// whenever `base > 0`.
pub fn scale_px(base: u32, dpi: f32) -> u32 {
    if base == 0 {
        return 0;
    }
    let scale = dpi_scale(dpi);
    ((base as f32) * scale).round().max(1.0) as u32
}

/// Scale a 96-DPI font pixel size to `dpi`.
pub fn scale_font_px(base: f32, dpi: f32) -> f32 {
    let clean_base = if base.is_finite() && base > 0.0 {
        base
    } else {
        12.0
    };
    (clean_base * dpi_scale(dpi)).round().max(1.0)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn civil_from_days(days_since_epoch: i64) -> (i32, u32, u32, u32) {
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y } as i32;
    // 1970-01-01 was a Thursday (index 3 in Mon=0..Sun=6).
    let weekday = ((days_since_epoch + 3).rem_euclid(7)) as u32;
    (year, m as u32, d as u32, weekday)
}

fn format_clock_and_date() -> (String, String) {
    let secs = unix_seconds();
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let hour = (tod / 3_600) % 24;
    let minute = (tod % 3_600) / 60;
    let (year, month, day, weekday) = civil_from_days(days);

    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun",
        "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let time_str = format!("{hour:02}:{minute:02}");
    let date_str = format!(
        "{}, {} {:02}, {}",
        WEEKDAYS[weekday as usize],
        MONTHS[month.saturating_sub(1) as usize],
        day,
        year
    );
    (time_str, date_str)
}

/// Splits combined clock/status text into `(tail_without_caps, caps_lock_active)`.
pub fn clock_text_parts(text: &str) -> Option<(&str, bool)> {
    const CAPS_SUFFIX: &str = "  [CAPS]";
    if let Some(stripped) = text.strip_suffix(CAPS_SUFFIX) {
        Some((stripped, true))
    } else if text.contains("  |  ") || text.contains(':') {
        Some((text, false))
    } else {
        None
    }
}

/// Returns formatted status/clock text for the bar.
pub fn clock_text(caps_lock: bool) -> String {
    let (time_str, date_str) = format_clock_and_date();
    let status = status_text();
    let caps = if caps_lock { "  [CAPS]" } else { "" };
    if status.is_empty() {
        format!("{date_str}  {time_str}{caps}")
    } else {
        format!("{status}  |  {date_str}  {time_str}{caps}")
    }
}

/// Formats date/time using `date` if given a strftime format (e.g. `"+%Y-%m-%d"`).
pub fn date_output(fmt: &str) -> String {
    if !fmt.is_empty() {
        if let Ok(out) = output_with_timeout(Command::new("date").arg(fmt), DATE_CMD_TIMEOUT) {
            if out.status.success() {
                if let Ok(s) = String::from_utf8(out.stdout) {
                    let trimmed = s.trim_end_matches(&['\r', '\n'][..]).to_owned();
                    if !trimmed.is_empty() {
                        return trimmed;
                    }
                }
            }
        }
    }
    let (_, date_str) = format_clock_and_date();
    date_str
}

/// Spawns a background ticker thread that periodically updates root properties
/// for clock and network status on X11.
pub fn spawn_ticker(
    root: Window,
    clock_tick: u32,
    network_status: u32,
    utf8_string: u32,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("dwm-rs-clock-ticker".into())
        .spawn(move || {
            let Ok((conn, _)) = RustConnection::connect(None) else {
                return;
            };
            loop {
                thread::sleep(TICK_INTERVAL);
                let net = status_text();
                let _ = conn.change_property32(
                    PropMode::REPLACE,
                    root,
                    network_status,
                    utf8_string,
                    &[],
                );
                let _ = conn.change_property(
                    PropMode::REPLACE,
                    root,
                    network_status,
                    utf8_string,
                    8,
                    net.len() as u32,
                    net.as_bytes(),
                );
                let _ = conn.send_event(
                    false,
                    root,
                    EventMask::PROPERTY_CHANGE,
                    ChangePropertyAux {
                        window: root,
                        atom: clock_tick,
                        time: 0,
                        mode: PropMode::REPLACE,
                    },
                );
                let _ = conn.flush();
            }
        })
        .expect("failed to spawn clock ticker thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_px_preserves_96_dpi_and_zero() {
        assert_eq!(scale_px(0, 96.0), 0);
        assert_eq!(scale_px(0, 144.0), 0);
        assert_eq!(scale_px(14, 96.0), 14);
        assert_eq!(scale_px(10, 96.0), 10);
        assert_eq!(scale_px(14, 144.0), 21);
    }

    #[test]
    fn scale_font_px_handles_invalid_and_scaled_dpi() {
        assert_eq!(scale_font_px(13.0, 96.0), 13.0);
        assert_eq!(scale_font_px(13.0, 192.0), 26.0);
        assert_eq!(scale_font_px(f32::NAN, 96.0), 12.0);
    }

    #[test]
    fn clock_parts_and_date_are_non_empty() {
        let sample = clock_text(true);
        let (tail, caps) = clock_text_parts(&sample).expect("expected clock text parts");
        assert!(caps);
        assert!(!tail.is_empty());
        assert!(!date_output("+%Y-%m-%d").is_empty());
    }
}