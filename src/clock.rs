//! Clock formatting, status icons, background ticker, and DPI scaling helpers.

use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::font::dpi_scale;
use crate::network::status_text;

pub const CLOCK_ICON: &str = "\u{f0150}";
pub const CAPS_ICON: &str = "\u{f141e}";
pub const CAPS_UNLOCK_ICON: &str = "\u{f09c}";

pub const CLOCK_ICON_SIZE: u32 = 14;
pub const CLOCK_ICON_GAP: u32 = 6;
pub const CAPS_ICON_SIZE: u32 = 14;
pub const CAPS_ICON_GAP: u32 = 6;

const TICK_INTERVAL: Duration = Duration::from_secs(1);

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

/// Returns `(time_part, date_part)` for bar rendering.
pub fn clock_text_parts(_caps_lock: bool) -> (String, String) {
    format_clock_and_date()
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

/// Returns formatted current date output for calendar/status callers.
pub fn date_output() -> String {
    let (_, date_str) = format_clock_and_date();
    date_str
}

/// Spawns a background ticker thread that periodically wakes or updates status.
pub fn spawn_ticker<F>(mut on_tick: F) -> thread::JoinHandle<()>
where
    F: FnMut() + Send + 'static,
{
    thread::Builder::new()
        .name("dwm-rs-clock-ticker".into())
        .spawn(move || loop {
            thread::sleep(TICK_INTERVAL);
            on_tick();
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
        let (t, d) = clock_text_parts(false);
        assert!(!t.is_empty());
        assert!(!d.is_empty());
        assert_eq!(date_output(), d);
    }
}