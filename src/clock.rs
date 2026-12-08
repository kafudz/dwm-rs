//! Clock formatting, status icons, background ticker, and DPI scaling helpers.

use std::process::Command;
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as ProtoConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::font::dpi_scale;
use crate::network::{output_with_timeout, status_text};

pub const CLOCK_ICON: &str = "\u{f0150}";
pub const CAPS_ICON: &str = "\u{f141e}";
pub const CAPS_UNLOCK_ICON: &str = "\u{f09c}";

/// Preferred square layout/hit-test cell for the centered clock icon at 96 DPI.
pub const CLOCK_ICON_SIZE: u32 = 14;
pub const CLOCK_ICON_GAP: u32 = 8;
pub const CAPS_ICON_SIZE: u32 = 14;
/// Visible space between the launcher icon and the first status label, which
/// is drawn to its right.
pub const LAUNCHER_NETWORK_GAP: u32 = 15;

/// Application launcher button (nf-md-magnify, a search icon), just right of
/// the Caps Lock status icon.
pub const LAUNCHER_ICON: &str = "\u{f0349}";
/// Text label drawn for the launcher button instead of an icon.
pub const LAUNCHER_LABEL: &str = "MENU";
/// Minimum layout/hit-test width of the launcher button at 96 DPI.
pub const LAUNCHER_ICON_SIZE: u32 = 14;
/// Visible space between the tray and launcher in the default layout; when
/// the tray is hidden, this is the direct gap between Caps Lock and MENU.
pub const LAUNCHER_GAP: u32 = 20;

const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// Network, audio, Bluetooth and battery icons do not need process-spawning
/// service queries every second. Keep those queries off the clock heartbeat.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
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

/// Parse the output of `date +%z` (`+0700`, `-0530`, `+07:00`, `+07`) into
/// seconds east of UTC.
pub fn parse_utc_offset(text: &str) -> Option<i64> {
    let text = text.trim();
    let sign = match text.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = text[1..].chars().filter(|&c| c != ':').collect();
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes): (i64, i64) = match digits.len() {
        2 => (digits.parse().ok()?, 0),
        4 => (digits[..2].parse().ok()?, digits[2..].parse().ok()?),
        _ => return None,
    };
    if hours > 14 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// How long a looked-up UTC offset is trusted. Daylight-saving changes and
/// `timedatectl set-timezone` are picked up within this time.
const OFFSET_REFRESH: Duration = Duration::from_secs(300);

/// The last offset `date` reported and when.
static OFFSET_CACHE: Mutex<Option<(Instant, i64)>> = Mutex::new(None);

fn read_utc_offset() -> Option<i64> {
    let out = output_with_timeout(Command::new("date").arg("+%z"), DATE_CMD_TIMEOUT).ok()?;
    if !out.status.success() {
        return None;
    }
    parse_utc_offset(&String::from_utf8(out.stdout).ok()?)
}

/// Seconds the local time zone is ahead of UTC. `date(1)` knows the system
/// time zone (`TZ`, `/etc/localtime`), so no time-zone database is needed here.
/// The answer is cached; when `date` is unavailable the last known offset is
/// kept, and UTC is used only if there never was one.
fn local_offset_secs() -> i64 {
    let cached = *OFFSET_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, offset)) = cached {
        if at.elapsed() < OFFSET_REFRESH {
            return offset;
        }
    }
    let offset = read_utc_offset()
        .or(cached.map(|(_, offset)| offset))
        .unwrap_or(0);
    *OFFSET_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), offset));
    offset
}

fn format_clock_and_date() -> (String, String) {
    format_local(unix_seconds() as i64 + local_offset_secs())
}

/// Format a time given as seconds since the epoch *already shifted to local
/// time*, as `("HH:MM", "Wed, Nov 25, 2026")`.
fn format_local(local_secs: i64) -> (String, String) {
    let days = local_secs.div_euclid(86_400);
    let tod = local_secs.rem_euclid(86_400);
    let hour = (tod / 3_600) % 24;
    let minute = (tod % 3_600) / 60;
    let (year, month, day, weekday) = civil_from_days(days);

    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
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

/// Returns formatted clock time (without date or status icons) for the bar.
pub fn clock_text(caps_lock: bool) -> String {
    let (time_str, _) = format_clock_and_date();
    let caps = if caps_lock { "  [CAPS]" } else { "" };
    format!("{time_str}{caps}")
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
    system_status: u32,
    utf8_string: u32,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("dwm-rs-clock-ticker".into())
        .spawn(move || {
            let Ok((conn, _)) = RustConnection::connect(None) else {
                return;
            };

            // Keep potentially slow nmcli/bluetoothctl/pactl calls off this
            // thread. Otherwise one slow service delays the 1 Hz clock
            // heartbeat and therefore makes the bar clock visibly stutter.
            let (status_tx, status_rx) = mpsc::channel();
            let _status_worker = match thread::Builder::new()
                .name("dwm-rs-status-poller".into())
                .spawn(move || loop {
                    if status_tx.send(status_text()).is_err() {
                        break;
                    }
                    thread::sleep(STATUS_REFRESH_INTERVAL);
                }) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    tracing::warn!("could not start status poller: {error}");
                    None
                }
            };

            // Module collectors (especially user scripts) must never run on
            // the clock/X-property heartbeat. Keep only the newest snapshot
            // in a one-slot channel so a slow sampler cannot build a backlog.
            let (module_tx, module_rx) = mpsc::sync_channel(1);
            let _module_worker = if crate::modules::has_enabled_modules() {
                match thread::Builder::new()
                    .name("dwm-rs-module-poller".into())
                    .spawn(move || {
                        let mut sampler = crate::modules::Sampler::default();
                        loop {
                            let snapshot = sampler.sample_wire();
                            match module_tx.try_send(snapshot) {
                                Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                                Err(mpsc::TrySendError::Disconnected(_)) => break,
                            }
                            thread::sleep(Duration::from_secs(1));
                        }
                    }) {
                    Ok(worker) => Some(worker),
                    Err(error) => {
                        tracing::warn!("could not start module poller: {error}");
                        None
                    }
                }
            } else {
                // Drop the sender so the receiver is immediately disconnected;
                // the ticker then skips module updates without waking a sampler.
                drop(module_tx);
                None
            };

            let mut tick_counter: u32 = 0;
            let mut last_minute: Option<u64> = None;
            let mut last_network_text: Option<String> = None;
            let mut last_system_text: Option<String> = None;
            loop {
                thread::sleep(TICK_INTERVAL);
                tick_counter = tick_counter.wrapping_add(1);
                let mut latest_system_text = None;
                while let Ok(text) = module_rx.try_recv() {
                    latest_system_text = Some(text);
                }
                if let Some(text) = latest_system_text {
                    if last_system_text.as_ref() != Some(&text) {
                        let _ = ProtoConnectionExt::change_property(
                            &conn,
                            PropMode::REPLACE,
                            root,
                            system_status,
                            utf8_string,
                            8,
                            text.len() as u32,
                            text.as_bytes(),
                        );
                        last_system_text = Some(text);
                    }
                }

                // Drain the channel and retain only the newest completed
                // snapshot. Publish only when its value changes; this avoids
                // needless X property notifications and bar redraws.
                let mut latest_network_text = None;
                while let Ok(text) = status_rx.try_recv() {
                    latest_network_text = Some(text);
                }
                if let Some(net) = latest_network_text {
                    if last_network_text.as_ref() != Some(&net) {
                        let _ = ProtoConnectionExt::change_property(
                            &conn,
                            PropMode::REPLACE,
                            root,
                            network_status,
                            utf8_string,
                            8,
                            net.len() as u32,
                            net.as_bytes(),
                        );
                        last_network_text = Some(net);
                    }
                }

                // The bar clock shows HH:MM, so wake the window manager only
                // when the minute changes (once a minute, not once a second).
                // Status and module snapshots above are published on change.
                let minute = unix_seconds() / 60;
                if last_minute != Some(minute) {
                    last_minute = Some(minute);
                    let _ = WrapperConnectionExt::change_property32(
                        &conn,
                        PropMode::REPLACE,
                        root,
                        clock_tick,
                        utf8_string,
                        &[tick_counter],
                    );
                }
                if conn.flush().is_err() {
                    break;
                }
            }
        })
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
    fn parses_utc_offsets_from_date() {
        assert_eq!(parse_utc_offset("+0700\n"), Some(7 * 3_600));
        assert_eq!(parse_utc_offset("-0530"), Some(-(5 * 3_600 + 30 * 60)));
        assert_eq!(parse_utc_offset("+05:45"), Some(5 * 3_600 + 45 * 60));
        assert_eq!(parse_utc_offset("+00"), Some(0));
        assert_eq!(parse_utc_offset("+1400"), Some(14 * 3_600));
        assert_eq!(parse_utc_offset("+1500"), None);
        assert_eq!(parse_utc_offset("+0775"), None);
        assert_eq!(parse_utc_offset("0700"), None);
        assert_eq!(parse_utc_offset("Wed"), None);
        assert_eq!(parse_utc_offset(""), None);
    }

    #[test]
    fn local_time_shifts_the_clock_and_can_change_the_date() {
        // 2026-11-25 23:30 UTC.
        let utc: i64 = 1_795_649_400;
        let (time, date) = format_local(utc);
        assert_eq!(time, "23:30");
        assert_eq!(date, "Wed, Nov 25, 2026");
        // UTC+7 is already past midnight, on the next day.
        let (time, date) = format_local(utc + 7 * 3_600);
        assert_eq!(time, "06:30");
        assert_eq!(date, "Thu, Nov 26, 2026");
        // UTC-8 is still earlier the same day.
        let (time, date) = format_local(utc - 8 * 3_600);
        assert_eq!(time, "15:30");
        assert_eq!(date, "Wed, Nov 25, 2026");
        // Before the epoch (negative local seconds) does not panic.
        assert_eq!(format_local(-60).0, "23:59");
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
