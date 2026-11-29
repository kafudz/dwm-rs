//! Network status for the bar and the network popup opened by clicking it.
//!
//! Status comes from NetworkManager's `nmcli`, with a `/sys/class/net`
//! fallback when it is missing. `nmcli` can block (for example while
//! NetworkManager restarts), so the bar never calls it from the event loop:
//! the clock/network ticker thread polls it and publishes the label on the
//! root window (see `clock::spawn_ticker`). Each status icon opens its own
//! popup, a short-lived child like the menu and the calendar:
//! `dwm-rs --network` (status, Wi-Fi, connection editor), `--volume`,
//! `--brightness`, and `--system` (battery and power buttons).

use std::borrow::Cow;
use std::fs;
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output as ProcessOutput, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, Screen, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::bluetooth::{self, BtDevice, BtState, PendingOp};
use crate::calendar::{parse_args, CalendarInvocation};
use crate::config::DEFAULT_CONFIG;
use crate::font::{FontSet, POPUP_ICON_SIZE};
use crate::keys::{KeyMap, CLEANMASK, CONTROL, LOCK, MOD4, SHIFT};
use crate::menu::{
    exit_when_orphaned, keymap, keysym_to_char, mix, round_corners, PopupSession, WorkspaceWatch,
};
use crate::util::Rect;

const NET_WM_CLASS: &[u8] = b"dwm-rs-network\0dwm-rs-network\0";
const NET_TITLE: &[u8] = b"dwm-rs network";

const XK_ESCAPE: u32 = 0xff1b;
const ASCII_Q: u32 = 0x0071;
const ASCII_U: u32 = 0x0075;
const XK_BACKSPACE: u32 = 0xff08;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;

const PAD: u32 = 12;
/// Outer top and bottom padding; horizontal padding remains `PAD`.
const PAD_Y: u32 = 16;
/// Vertical breathing room inside ordinary text rows (above and below text).
const ROW_VERTICAL_PADDING: u32 = 6;
/// Vertical space inserted above every section after the first. The hairline
/// separator is centred in this gap, so sections breathe instead of touching.
const SECTION_GAP: u32 = 14;
/// Extra height for rows that draw a slider or the battery track, so the bar
/// is not cramped against the row above and below.
const TRACK_ROW_EXTRA: u32 = 6;
/// Inset of a slider track from the popup's horizontal padding.
const TRACK_INSET: u32 = 7;
/// Raise interactive volume and brightness tracks (and their handles) by one
/// pixel for optical alignment. The battery indicator remains row-centered.
const SLIDER_VERTICAL_OFFSET: i32 = 1;
/// Extra height for the standalone footer action, giving it a button-like feel.
const ACTION_ROW_EXTRA: u32 = 4;
/// Two-column power buttons at the bottom of the system popup.
const POWER_BUTTON_GAP: u32 = 10;
const POWER_BUTTON_VERTICAL_INSET: u32 = 8;
const POWER_BUTTON_HEIGHT_EXTRA: u32 = 18;
const POWER_BUTTON_TEXT_GAP: u32 = 8;
const POWER_BUTTON_COLS: u32 = 2;
const POWER_BUTTON_ROWS: u32 = 2;
/// Tint used while confirming a destructive session action.
const DANGER: u32 = 0x00d0_5050;
/// Width of the symbol column at the left of every popup row. It is wider than
/// the glyphs on purpose: the slack is the gap between symbol and text.
/// Size of the Bluetooth on/off switch drawn at the right of its heading.
const SWITCH_W: u32 = 38;
const SWITCH_H: u32 = 20;
/// Time for NetworkManager to publish scan results after the radio comes on.
const WIFI_TOGGLE_SETTLE: Duration = Duration::from_millis(600);
const BT_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const ICON_COL: u32 = 34;
/// Space kept between the left-hand text and the right-aligned detail.
const DETAIL_GAP: u32 = 12;
const EDGE_GAP: u32 = 4;
/// Popup width follows its content, bounded so it stays visually compact.
const MIN_WIDTH: u32 = 240;
const MAX_WIDTH: u32 = 520;
const TRACK_MIN_WIDTH: u32 = 240;
const POWER_BUTTON_HORIZONTAL_INSET: u32 = 12;
const FONT_PX: f32 = 13.0;
const MAX_APS: usize = 8;
/// Volume change per mouse-wheel notch, in percent.
const WHEEL_STEP: i32 = 5;
/// How often the system popup re-reads sysfs so battery percentage stays live.
const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const BATTERY_POLL_TICK: Duration = Duration::from_millis(100);
const EDITOR: &str = "nm-connection-editor";
/// Hardware/service queries must not keep a just-opened popup waiting forever.
const READ_COMMAND_TIMEOUT: Duration = Duration::from_millis(1800);
/// A status helper should never be able to exhaust the WM's memory by writing
/// an unexpectedly large response (for example, a broken command wrapper).
const MAX_COMMAND_OUTPUT_BYTES: usize = 256 * 1024;
/// Do not wait indefinitely for stdout EOF if a child leaves a pipe inherited
/// by a helper process after the command itself has exited.
const COMMAND_OUTPUT_CLOSE_GRACE: Duration = Duration::from_millis(250);
/// Explicit user-requested changes get a little longer, but still must finish.
pub(crate) const ACTION_COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

/// Capture a small command's output without allowing a stalled desktop service
/// (NetworkManager, PulseAudio, etc.) to block a popup indefinitely.
pub(crate) fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<ProcessOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other("command stdout pipe was not created"));
    };
    // Read stdout independently so a full pipe cannot deadlock child.wait.
    // The `take` cap bounds memory even if a command emits runaway output.
    // A channel lets us impose a short EOF grace period after the child exits;
    // a descendant that inherited stdout must never freeze the WM in join().
    let (output_tx, output_rx) = mpsc::sync_channel(1);
    let reader = match thread::Builder::new()
        .name("dwm-rs-command-stdout".into())
        .spawn(move || {
            let mut bytes = Vec::with_capacity(4096);
            let mut stdout = stdout.take((MAX_COMMAND_OUTPUT_BYTES + 1) as u64);
            let result = stdout.read_to_end(&mut bytes).map(|_| bytes);
            let _ = output_tx.send(result);
        }) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = stop_child(&mut child);
            return Err(error);
        }
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = stop_child(&mut child);
                // Detach the bounded reader rather than risking a blocking
                // join if a grandchild inherited the pipe.
                drop(output_rx);
                drop(reader);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("command exceeded {} ms", timeout.as_millis()),
                ));
            }
            Err(error) => {
                let _ = stop_child(&mut child);
                drop(output_rx);
                drop(reader);
                return Err(error);
            }
        }
    };
    let stdout = match output_rx.recv_timeout(COMMAND_OUTPUT_CLOSE_GRACE) {
        Ok(Ok(stdout)) => stdout,
        Ok(Err(error)) => {
            drop(reader);
            return Err(error);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            drop(reader);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "command stdout pipe stayed open after the command exited",
            ));
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            drop(reader);
            return Err(io::Error::other(
                "command stdout reader stopped unexpectedly",
            ));
        }
    };
    drop(reader);
    if stdout.len() > MAX_COMMAND_OUTPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("command output exceeded {MAX_COMMAND_OUTPUT_BYTES} bytes"),
        ));
    }
    Ok(ProcessOutput {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

/// Wait for a quiet command with a hard deadline, killing it if it stalls.
fn status_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<ExitStatus> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = stop_child(&mut child);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("command exceeded {} ms", timeout.as_millis()),
                ));
            }
            Err(error) => {
                let _ = stop_child(&mut child);
                return Err(error);
            }
        }
    }
}

fn stop_child(child: &mut Child) -> io::Result<()> {
    match child.kill() {
        Ok(()) => child.wait().map(|_| ()),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => child.wait().map(|_| ()),
        Err(error) => Err(error),
    }
}

// Bar icons: Nerd Font v3 Material Design network glyphs (nf-md-*).
/// Connected over Wi-Fi (nf-md-wifi).
pub const ICON_WIFI: &str = "\u{f05a9}";
/// Connected over Ethernet (nf-md-ethernet).
pub const ICON_WIRED: &str = "\u{f0200}";
/// A connection is being set up (nf-md-wifi_sync).
pub const ICON_CONNECTING: &str = "\u{f16c0}";
/// No connection (nf-md-wifi_off).
pub const ICON_OFFLINE: &str = "\u{f05aa}";
// Volume icons (nf-md-volume_*), shown after the network icon in the bar.
pub const ICON_VOL_OFF: &str = "\u{f075f}";
pub const ICON_VOL_LOW: &str = "\u{f057f}";
pub const ICON_VOL_MID: &str = "\u{f0580}";
pub const ICON_VOL_HIGH: &str = "\u{f057e}";
/// Brightness (nf-md-white_balance_sunny).
pub const ICON_BRIGHT: &str = "\u{f05a8}";
/// Power/session button (nf-md-power), always the last icon in the bar cluster.
pub const ICON_POWER: &str = "\u{f0425}";
// Battery icons (nf-md-battery_*), shown after the volume icon in the bar.
const BATTERY_LEVELS: [&str; 10] = [
    "\u{f008e}", // outline (0-9%)
    "\u{f007a}", // 10%
    "\u{f007b}",
    "\u{f007c}",
    "\u{f007d}",
    "\u{f007e}",
    "\u{f007f}",
    "\u{f0080}",
    "\u{f0081}",
    "\u{f0082}", // 90%
];
const BATTERY_FULL: &str = "\u{f0079}";
const BATTERY_CHARGING: [&str; 10] = [
    "\u{f089f}", // charging outline (0-9%)
    "\u{f089c}", // 10%
    "\u{f0086}",
    "\u{f0087}",
    "\u{f0088}",
    "\u{f089d}",
    "\u{f0089}",
    "\u{f089e}",
    "\u{f008a}",
    "\u{f008b}", // 90%
];
const BATTERY_CHARGING_FULL: &str = "\u{f0085}";
// Popup-only symbols.
const ICON_GLOBE: &str = "\u{f0ac}";
const ICON_LOCK: &str = "\u{f023}";
const ICON_UNLOCK: &str = "\u{f09c}";
const ICON_CHECK: &str = "\u{f00c}";
const ICON_COG: &str = "\u{f013}";
/// Microphone input (nf-fa-microphone), shown in the volume popup.
const ICON_HEADPHONES: &str = "\u{f025}";
const ICON_SPEAKER: &str = "\u{f028}";
const ICON_SEARCH: &str = "\u{f002}";
const ICON_MIC: &str = "\u{f130}";
/// Muted microphone input (nf-fa-microphone_slash).
const ICON_MIC_OFF: &str = "\u{f131}";

// ------------------------------------------------------------ nmcli parsing

/// One network device from `nmcli device status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub kind: String,
    pub state: String,
    pub connection: String,
}

/// One Wi-Fi access point from `nmcli device wifi list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPoint {
    pub in_use: bool,
    pub ssid: String,
    pub signal: u32,
    pub security: String,
}

/// Split one line of `nmcli -t` output: fields are separated by `:` and a
/// literal `:` or `\` inside a field is escaped with a backslash.
pub fn split_terse(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ':' => fields.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    fields.push(current);
    fields
}

/// Parse `nmcli -t -f DEVICE,TYPE,STATE,CONNECTION device status`. Loopback
/// and Wi-Fi P2P pseudo devices are dropped.
pub fn parse_devices(text: &str) -> Vec<Device> {
    text.lines()
        .filter_map(|line| {
            let f = split_terse(line);
            if f.len() < 3 || f[0].is_empty() {
                return None;
            }
            let kind = f[1].clone();
            if kind == "loopback" || kind == "wifi-p2p" {
                return None;
            }
            Some(Device {
                name: f[0].clone(),
                kind,
                state: f[2].clone(),
                connection: f.get(3).cloned().unwrap_or_default(),
            })
        })
        .collect()
}

/// Parse `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY device wifi list`: hidden
/// networks are dropped, duplicates (several APs per SSID) keep the active or
/// strongest one, and the result is ordered active first, then by signal.
pub fn parse_access_points(text: &str) -> Vec<AccessPoint> {
    let mut aps: Vec<AccessPoint> = text
        .lines()
        .filter_map(|line| {
            let f = split_terse(line);
            if f.len() < 3 || f[1].is_empty() {
                return None;
            }
            Some(AccessPoint {
                in_use: f[0].trim() == "*",
                ssid: f[1].clone(),
                signal: f[2].trim().parse().unwrap_or(0),
                security: f.get(3).cloned().unwrap_or_default(),
            })
        })
        .collect();
    aps.sort_by(|a, b| b.in_use.cmp(&a.in_use).then(b.signal.cmp(&a.signal)));
    let mut seen = std::collections::HashSet::new();
    aps.retain(|ap| seen.insert(ap.ssid.clone()));
    aps.truncate(MAX_APS);
    aps
}

/// Shorten `text` to at most `max` characters, ending in `...` when cut.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let keep = max.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// The bar icon for the current state: Wi-Fi beats Ethernet, which beats
/// "connecting"; anything else is offline.
pub fn summarize(devices: &[Device]) -> &'static str {
    let relevant = |d: &&Device| d.kind == "wifi" || d.kind == "ethernet";
    let connected = |d: &&Device| d.state.starts_with("connected");
    let mut wired = false;
    let mut connecting = false;
    for d in devices.iter().filter(relevant) {
        if connected(&d) {
            if d.kind == "wifi" {
                return ICON_WIFI;
            }
            wired = true;
        } else if d.state.starts_with("connecting") {
            connecting = true;
        }
    }
    if wired {
        ICON_WIRED
    } else if connecting {
        ICON_CONNECTING
    } else {
        ICON_OFFLINE
    }
}

fn nmcli(args: &[&str]) -> Option<String> {
    output_with_timeout(Command::new("nmcli").args(args), READ_COMMAND_TIMEOUT)
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
}

/// NetworkManager's software Wi-Fi radio state (`enabled` or `disabled`).
fn parse_wifi_radio_state(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "enabled" | "yes" | "on" => Some(true),
        "disabled" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn read_wifi_enabled() -> Option<bool> {
    parse_wifi_radio_state(&nmcli(&["-t", "radio", "wifi"])?)
}

fn wifi_interface(devices: Option<&[Device]>) -> Option<&str> {
    // Unwrap the optional slice once. Calling `.iter()` on `Option<&[Device]>`
    // iterates the option itself (yielding `&&[Device]`), not its devices.
    let devices = devices?;

    devices
        .iter()
        .find(|device| device.kind == "wifi" && device.state.starts_with("connected"))
        .or_else(|| {
            devices
                .iter()
                .find(|device| device.kind == "wifi" && device.state != "unavailable")
        })
        .map(|device| device.name.as_str())
}

/// Icon used when `nmcli` is not installed: look at the kernel's view.
fn sysfs_summary() -> &'static str {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return ICON_OFFLINE;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "lo" {
            continue;
        }
        let path = entry.path();
        let up = fs::read_to_string(path.join("operstate"))
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        if up {
            return if path.join("wireless").exists() {
                ICON_WIFI
            } else {
                ICON_WIRED
            };
        }
    }
    ICON_OFFLINE
}

// ------------------------------------------------------------------ volume

/// Default sink volume as reported by PulseAudio / PipeWire (`pactl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    pub percent: u32,
    pub muted: bool,
}

/// Parse `pactl get-sink-volume` and `pactl get-sink-mute` output.
pub fn parse_volume(volume_out: &str, mute_out: &str) -> Option<Volume> {
    let percent = volume_out
        .split_whitespace()
        .find_map(|t| t.strip_suffix('%')?.parse::<u32>().ok())?;
    let muted = mute_out.split_whitespace().any(|t| t == "yes");
    Some(Volume { percent, muted })
}

/// Bar / popup icon for a volume level.
pub fn volume_icon(v: Volume) -> &'static str {
    if v.muted || v.percent == 0 {
        ICON_VOL_OFF
    } else if v.percent < 34 {
        ICON_VOL_LOW
    } else if v.percent < 67 {
        ICON_VOL_MID
    } else {
        ICON_VOL_HIGH
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    output_with_timeout(
        Command::new("pactl").args(args).env("LC_ALL", "C"),
        READ_COMMAND_TIMEOUT,
    )
    .ok()
    .filter(|out| out.status.success())
    .and_then(|out| String::from_utf8(out.stdout).ok())
}

/// Read one `pactl` sink/source level and its mute flag concurrently.
fn read_pactl_level(get_volume: &str, get_mute: &str, object: &str) -> Option<Volume> {
    let (volume, mute) = thread::scope(|scope| {
        let volume = scope.spawn(|| pactl(&[get_volume, object]));
        let mute = scope.spawn(|| pactl(&[get_mute, object]));
        (
            volume.join().ok().flatten(),
            mute.join().ok().flatten().unwrap_or_default(),
        )
    });
    let volume = volume?;
    parse_volume(&volume, &mute)
}

/// Current default-sink volume, or `None` when `pactl` is unavailable.
pub fn read_volume() -> Option<Volume> {
    read_pactl_level("get-sink-volume", "get-sink-mute", "@DEFAULT_SINK@")
}

/// Current default-source (microphone) input level.
pub fn read_microphone() -> Option<Volume> {
    read_pactl_level("get-source-volume", "get-source-mute", "@DEFAULT_SOURCE@")
}

fn set_volume(percent: u32) -> bool {
    let arg = format!("{}%", percent.min(100));
    status_with_timeout(
        Command::new("pactl").args(["set-sink-volume", "@DEFAULT_SINK@", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn set_microphone(percent: u32) -> bool {
    let arg = format!("{}%", percent.min(100));
    status_with_timeout(
        Command::new("pactl").args(["set-source-volume", "@DEFAULT_SOURCE@", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn toggle_mute() -> bool {
    status_with_timeout(
        Command::new("pactl").args(["set-sink-mute", "@DEFAULT_SINK@", "toggle"]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn toggle_microphone_mute() -> bool {
    status_with_timeout(
        Command::new("pactl").args(["set-source-mute", "@DEFAULT_SOURCE@", "toggle"]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

/// Volume for an x coordinate on the slider track, 0..=100.
fn slider_percent(x: i32, x0: i32, x1: i32) -> u32 {
    if x1 <= x0 {
        return 0;
    }
    let span = i64::from(x1 - x0);
    let pos = i64::from(x - x0).clamp(0, span);
    (pos * 100 / span) as u32
}

// ----------------------------------------------------------------- battery

/// Battery charge from `/sys/class/power_supply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    pub percent: u32,
    pub charging: bool,
    /// Human-readable sysfs state, e.g. "Discharging".
    pub state: &'static str,
    /// Kernel estimate in seconds until the battery is empty.
    pub time_to_empty: Option<u32>,
    /// Kernel estimate in seconds until the battery is full.
    pub time_to_full: Option<u32>,
}

/// Parse a sysfs `capacity` value and `status` string.
pub fn parse_battery(capacity: &str, status: &str) -> Option<Battery> {
    parse_battery_with_estimates(capacity, status, None, None)
}

/// Battery parser including the optional runtime estimates. Sysfs reports
/// either `time_to_*_now` directly or the charge/energy counters used by
/// [`battery_estimates_from_counters`].
pub fn parse_battery_with_estimates(
    capacity: &str,
    status: &str,
    time_to_empty: Option<u32>,
    time_to_full: Option<u32>,
) -> Option<Battery> {
    let percent: u32 = capacity.trim().parse().ok()?;
    let status = status.trim();
    let state = match status {
        "Charging" => "Charging",
        "Discharging" => "Discharging",
        "Full" => "Full",
        "Not charging" => "Not charging",
        _ => "Unknown",
    };
    Some(Battery {
        percent: percent.min(100),
        charging: status == "Charging" || status == "Full",
        state,
        time_to_empty,
        time_to_full,
    })
}

/// Turn `charge_now`/`current_now` or `energy_now`/`power_now` into the same
/// seconds-to-empty / seconds-to-full estimates the kernel exposes directly.
/// A negative current is a valid discharging direction, so only its magnitude
/// matters here. `None` means the driver did not expose usable counters.
fn battery_estimates_from_counters(
    now: Option<u64>,
    full: Option<u64>,
    rate: Option<i64>,
    charging: bool,
) -> (Option<u32>, Option<u32>) {
    let (Some(now), Some(full), Some(rate)) = (now, full, rate) else {
        return (None, None);
    };
    let rate = rate.unsigned_abs();
    if rate == 0 || full == 0 {
        return (None, None);
    }
    let seconds = |units: u64| u32::try_from(units.saturating_mul(3600) / rate).ok();
    if charging {
        (None, seconds(full.saturating_sub(now.min(full))))
    } else {
        (seconds(now.min(full)), None)
    }
}

/// Bar / popup icon for a battery level.
pub fn battery_icon(b: Battery) -> &'static str {
    let step = (b.percent / 10).min(10) as usize;
    match (b.charging, step) {
        (false, 10) => BATTERY_FULL,
        (true, 10) => BATTERY_CHARGING_FULL,
        (false, s) => BATTERY_LEVELS[s],
        (true, s) => BATTERY_CHARGING[s],
    }
}

/// Header detail for the battery section.
fn battery_detail(b: Battery) -> String {
    format!("{}% \u{b7} {}", b.percent, b.state)
}

/// Compact duration used under the battery slider. Round up to whole minutes
/// so a nearly-empty estimate never reads `0m`.
fn format_battery_duration(secs: u32) -> String {
    let minutes = secs.div_ceil(60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    if hours == 0 {
        format!("~{minutes}m")
    } else {
        format!("~{hours}h {minutes}m")
    }
}

/// Caption below the battery slider, kept live from the panel while the popup
/// is open. Charging shows time-to-full; discharging shows time-to-empty.
pub fn battery_estimate(b: Battery) -> String {
    if b.state == "Full" || (!b.charging && b.percent == 100) {
        return "Fully charged".to_owned();
    }
    let (estimate, suffix) = if b.charging {
        (b.time_to_full, "until full")
    } else {
        (b.time_to_empty, "until empty")
    };
    match estimate {
        Some(secs) if secs > 0 => format!("{} {suffix}", format_battery_duration(secs)),
        _ => "Estimate unavailable".to_owned(),
    }
}

/// Width reserved for the estimate caption so the popup does not resize as
/// the number counts down.
const BATTERY_ESTIMATE_RESERVED: &str = "~99h 59m until empty";

/// Read an unsigned sysfs number, or `None` when the attribute is absent or
/// malformed.
fn read_sysfs_u64(dir: &std::path::Path, name: &str) -> Option<u64> {
    fs::read_to_string(dir.join(name))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Read a signed sysfs number. Some drivers report a negative `current_now`
/// while discharging; the magnitude is what matters for an estimate.
fn read_sysfs_i64(dir: &std::path::Path, name: &str) -> Option<i64> {
    fs::read_to_string(dir.join(name))
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()
}

/// Sysfs time attributes are seconds; values <= 0 mean "unknown" on drivers
/// that expose them.
fn read_sysfs_seconds(dir: &std::path::Path, name: &str) -> Option<u32> {
    let secs = read_sysfs_i64(dir, name)?;
    u32::try_from(secs).ok().filter(|&secs| secs > 0)
}

/// First battery found (`BAT0`, `BAT1`, ...), or `None` on machines without one.
pub fn read_battery() -> Option<Battery> {
    let mut dirs: Vec<_> = fs::read_dir("/sys/class/power_supply")
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("BAT"))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    let dir = dirs.into_iter().next()?;
    let capacity = fs::read_to_string(dir.join("capacity")).ok()?;
    let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
    let charging = status.trim() == "Charging" || status.trim() == "Full";

    let mut empty = read_sysfs_seconds(&dir, "time_to_empty_now")
        .or_else(|| read_sysfs_seconds(&dir, "time_to_empty"));
    let mut full = read_sysfs_seconds(&dir, "time_to_full_now")
        .or_else(|| read_sysfs_seconds(&dir, "time_to_full"));
    if empty.is_none() || full.is_none() {
        let energy = battery_estimates_from_counters(
            read_sysfs_u64(&dir, "energy_now"),
            read_sysfs_u64(&dir, "energy_full"),
            read_sysfs_i64(&dir, "power_now"),
            charging,
        );
        empty = empty.or(energy.0);
        full = full.or(energy.1);
    }
    if empty.is_none() || full.is_none() {
        let charge = battery_estimates_from_counters(
            read_sysfs_u64(&dir, "charge_now"),
            read_sysfs_u64(&dir, "charge_full"),
            read_sysfs_i64(&dir, "current_now"),
            charging,
        );
        empty = empty.or(charge.0);
        full = full.or(charge.1);
    }

    parse_battery_with_estimates(&capacity, &status, empty, full)
}

// -------------------------------------------------------------- brightness

/// Parse `brightnessctl -m` output: `name,class,current,percent%,max`.
pub fn parse_brightness(out: &str) -> Option<u32> {
    out.lines()
        .next()?
        .split(',')
        .nth(3)?
        .trim()
        .strip_suffix('%')?
        .parse()
        .ok()
}

/// Backlight level in percent, or `None` when there is no backlight or
/// `brightnessctl` is not installed.
pub fn read_brightness() -> Option<u32> {
    output_with_timeout(
        Command::new("brightnessctl").arg("-m"),
        READ_COMMAND_TIMEOUT,
    )
    .ok()
    .filter(|out| out.status.success())
    .and_then(|out| String::from_utf8(out.stdout).ok())
    .and_then(|text| parse_brightness(&text))
}

fn set_brightness(percent: u32) -> bool {
    let arg = format!("{percent}%");
    status_with_timeout(
        Command::new("brightnessctl").args(["set", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

/// Current network icon, then the volume icon, for the bar. One label, one
/// click target. May block: call it off the WM thread.
pub fn status_text() -> String {
    let icon = match nmcli(&[
        "-t",
        "-f",
        "DEVICE,TYPE,STATE,CONNECTION",
        "device",
        "status",
    ]) {
        Some(text) => summarize(&parse_devices(&text)),
        None => sysfs_summary(),
    };
    // Bluetooth sits to the left of the network icon; no adapter, no icon.
    let mut text = String::new();
    if let Some(bt) = bluetooth::status_icon() {
        text.push_str(bt);
        text.push_str("  ");
    }
    text.push_str(icon);
    if let Some(volume) = read_volume() {
        text.push_str("  ");
        text.push_str(volume_icon(volume));
    }
    if read_brightness().is_some() {
        text.push_str("  ");
        text.push_str(ICON_BRIGHT);
    }
    if let Some(battery) = read_battery() {
        text.push_str("  ");
        text.push_str(battery_icon(battery));
    }
    // The power/session button is the last icon in the cluster. The bar tints
    // it differently and hit-tests the final cell as `Click::Power`.
    text.push_str("  ");
    text.push_str(ICON_POWER);
    text
}

// ------------------------------------------------------------------ popup

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Section title: symbol, name, and a value at the right edge.
    Header,
    /// Wi-Fi radio heading; clicking it toggles the NetworkManager radio.
    WifiHeader,
    /// Power/session section title.
    PowerHeader,
    /// Container row for the two-by-two power button grid.
    PowerButtons,
    /// Header of the volume section (clicking its symbol mutes).
    VolumeHeader,
    /// Header of the microphone input section (clicking its symbol mutes).
    MicrophoneHeader,
    /// Header of the battery section.
    BatteryHeader,
    /// Header of the brightness section.
    BrightnessHeader,
    Normal,
    /// Connected Wi-Fi network: highlighted, clickable row.
    Active,
    /// Available Wi-Fi network: clickable row.
    WifiAccessPoint,
    Dim,
    Action,
    VolumeSlider,
    MicrophoneSlider,
    BrightnessSlider,
    /// Read-only battery level bar.
    BatteryBar,
    /// Live time-to-empty / time-to-full caption under the battery bar.
    BatteryEstimate,
    /// Header of the audio output (speakers / headphones) section.
    OutputHeader,
    /// Selectable audio output: clicking it switches the output.
    Output,
    /// Audio output currently in use: highlighted row.
    OutputActive,
    /// Bluetooth heading with an on/off switch at its right edge; clicking it
    /// toggles the adapter. The detail text is `On` or `Off`.
    BluetoothHeader,
    /// Paired or nearby Bluetooth device: click connects, disconnects or pairs.
    BtDevice,
    /// Connected Bluetooth device: highlighted row.
    BtDeviceActive,
}

/// Session actions shown at the bottom of the system popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Power {
    Lock,
    Logout,
    Reboot,
    Shutdown,
}

impl Power {
    /// Grid order: Lock / Log out on the first row, Reboot / Shut down below.
    const ALL: [Power; 4] = [Power::Lock, Power::Logout, Power::Reboot, Power::Shutdown];

    fn label(self) -> &'static str {
        match self {
            Power::Lock => "Lock",
            Power::Logout => "Log out",
            Power::Reboot => "Reboot",
            Power::Shutdown => "Shut down",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Power::Lock => "\u{f023}",
            Power::Logout => "\u{f08b}",
            Power::Reboot => "\u{f021}",
            Power::Shutdown => "\u{f0425}",
        }
    }

    /// Destructive actions need a second click to confirm.
    fn destructive(self) -> bool {
        !matches!(self, Power::Lock)
    }
}

/// Run a session action after the popup has released its X11 grabs.
fn run_power(action: Power) -> Result<()> {
    if action == Power::Lock {
        return Command::new("i3lock")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| anyhow!("could not start i3lock: {err}"));
    }

    let mut cmd = match action {
        Power::Lock => unreachable!("Lock is handled above"),
        Power::Logout => {
            let mut cmd = Command::new("loginctl");
            match std::env::var("XDG_SESSION_ID") {
                Ok(id) if !id.is_empty() => cmd.args(["terminate-session", &id]),
                _ => {
                    let user = std::env::var("USER").unwrap_or_default();
                    if user.is_empty() {
                        return Err(anyhow!(
                            "USER is not set; cannot determine which session to log out"
                        ));
                    }
                    cmd.args(["terminate-user", &user])
                }
            };
            cmd
        }
        Power::Reboot => {
            let mut cmd = Command::new("systemctl");
            cmd.arg("reboot");
            cmd
        }
        Power::Shutdown => {
            let mut cmd = Command::new("systemctl");
            cmd.arg("poweroff");
            cmd
        }
    };
    let status = status_with_timeout(&mut cmd, ACTION_COMMAND_TIMEOUT)
        .map_err(|err| anyhow!("{} did not complete: {err}", action.label()))?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("{} failed with status {status}", action.label()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PopupAction {
    EditConnections,
    ToggleWifi(bool),
    ConnectWifi(String),
    DisconnectWifi {
        device: Option<String>,
        ssid: String,
    },
    Power(Power),
    /// Switch audio output; the string is an `Output::id`.
    SetOutput(String),
    /// Turn the Bluetooth adapter on or off.
    BluetoothToggle(bool),
    /// Scan for nearby Bluetooth devices.
    BluetoothScan,
    /// Connect, disconnect or pair the device with this address.
    BluetoothDevice(String),
    /// Forget (unpair) the device with this address.
    BluetoothForget(String),
    /// The data behind the popup (Bluetooth devices, Wi-Fi networks) changed
    /// while it was open: rebuild and redraw it.
    Refresh,
}

fn wifi_action_for_row(
    row: &Line,
    access_points: &[AccessPoint],
    devices: Option<&[Device]>,
) -> Option<PopupAction> {
    if !matches!(row.kind, Kind::WifiAccessPoint | Kind::Active) {
        return None;
    }
    let ap = access_points.iter().find(|ap| ap.ssid == row.text)?;
    if ap.in_use {
        Some(PopupAction::DisconnectWifi {
            device: wifi_interface(devices).map(str::to_owned),
            ssid: ap.ssid.clone(),
        })
    } else {
        Some(PopupAction::ConnectWifi(ap.ssid.clone()))
    }
}

fn checked_command(program: &str, args: &[&str]) -> Result<()> {
    let status = status_with_timeout(Command::new(program).args(args), ACTION_COMMAND_TIMEOUT)
        .map_err(|err| anyhow!("{program} did not complete: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("{program} exited with status {status}"))
    }
}

/// Ask NetworkManager for a fresh scan without waiting for it; results show
/// up in the next refresh of the popup.
fn start_wifi_rescan() {
    let _ = Command::new("nmcli")
        .args(["device", "wifi", "rescan"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|mut child| thread::spawn(move || child.wait()));
}

fn run_wifi_toggle(enabled: bool) -> Result<()> {
    checked_command(
        "nmcli",
        &["radio", "wifi", if enabled { "on" } else { "off" }],
    )
}

fn run_wifi_disconnect(device: Option<&str>, ssid: &str) -> Result<()> {
    if let Some(device) = device {
        checked_command("nmcli", &["device", "disconnect", device])
    } else {
        checked_command("nmcli", &["connection", "down", "id", ssid])
    }
}

/// Try to join a network without asking for anything: an open network or a
/// saved profile. `Ok(false)` means NetworkManager refused, which for a secured
/// network usually means it needs a passphrase (the caller then shows the
/// password popup).
fn try_wifi_connect(ssid: &str) -> Result<bool> {
    match status_with_timeout(
        Command::new("nmcli").args(["device", "wifi", "connect", ssid]),
        ACTION_COMMAND_TIMEOUT,
    ) {
        Ok(status) => Ok(status.success()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(anyhow!(
            "nmcli is not installed; Wi-Fi controls require NetworkManager"
        )),
        Err(err) if err.kind() == io::ErrorKind::TimedOut => Err(anyhow!(
            "NetworkManager did not respond before the Wi-Fi connection timed out"
        )),
        Err(err) => Err(anyhow!("could not run nmcli: {err}")),
    }
}

fn saved_profile_exists(ssid: &str) -> bool {
    nmcli(&["-t", "-f", "NAME", "connection", "show"]).is_some_and(|text| {
        text.lines()
            .any(|line| split_terse(line).first().map(String::as_str) == Some(ssid))
    })
}

/// Join a secured network with a typed passphrase. The passphrase goes to
/// `nmcli --ask` on stdin, never on the command line where `ps` would show it.
fn connect_with_password(ssid: &str, password: &str) -> Result<()> {
    use std::io::Write;
    let existed = saved_profile_exists(ssid);
    let mut child = Command::new("nmcli")
        .args(["--ask", "device", "wifi", "connect", ssid])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                anyhow!("nmcli is not installed; Wi-Fi controls require NetworkManager")
            } else {
                anyhow!("could not start nmcli: {err}")
            }
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{password}");
    }
    let deadline = Instant::now() + PASSWORD_CONNECT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow!("connecting to {ssid} timed out"));
            }
            Err(err) => return Err(anyhow!("could not wait for nmcli: {err}")),
        }
    };
    if status.success() {
        return Ok(());
    }
    // A failed attempt leaves a half-made profile with the wrong key behind;
    // remove it so the next try starts clean. A profile that existed before is
    // the user's and is left alone.
    if !existed {
        let _ = checked_command("nmcli", &["connection", "delete", "id", ssid]);
    }
    Err(anyhow!("could not connect to {ssid}; check the password"))
}

pub(crate) fn report_action_error(action: &str, error: anyhow::Error) {
    let message = error.to_string();
    if Command::new("notify-send")
        .args(["-a", "dwm-rs", action, message.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_err()
    {
        eprintln!("dwm-rs: {action}: {message}");
    }
}

/// Live values shown in the popup's top sections. `None` hides a section.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Panel {
    vol: Option<Volume>,
    mic: Option<Volume>,
    bright: Option<u32>,
    battery: Option<Battery>,
    /// `None` means NetworkManager could not report the radio state.
    wifi_enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Volume,
    Microphone,
    Brightness,
}

/// Which slider a row belongs to (for clicks, drags and the mouse wheel).
fn slider_target(kind: Kind) -> Option<Target> {
    match kind {
        Kind::VolumeHeader | Kind::VolumeSlider => Some(Target::Volume),
        Kind::MicrophoneHeader | Kind::MicrophoneSlider => Some(Target::Microphone),
        Kind::BrightnessHeader | Kind::BrightnessSlider => Some(Target::Brightness),
        _ => None,
    }
}

/// One popup row: a Nerd Font symbol in a fixed left column, then text, and an
/// optional dimmed detail aligned to the right edge.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    icon: &'static str,
    text: String,
    detail: String,
    kind: Kind,
    /// Opaque payload for clickable rows (audio output id).
    id: String,
}

fn line(kind: Kind, icon: &'static str, text: impl Into<String>) -> Line {
    Line {
        icon,
        text: text.into(),
        detail: String::new(),
        kind,
        id: String::new(),
    }
}

fn line_detail(
    kind: Kind,
    icon: &'static str,
    text: impl Into<String>,
    detail: impl Into<String>,
) -> Line {
    Line {
        detail: detail.into(),
        ..line(kind, icon, text)
    }
}

/// Header percentage for volume. Keep the number visible even when muted so
/// wheel and drag actions still show their effect.
fn volume_detail(v: Volume) -> String {
    if v.muted {
        format!("{}% \u{b7} Muted", v.percent)
    } else {
        format!("{}%", v.percent)
    }
}

/// Header percentage for microphone input.
fn microphone_detail(v: Volume) -> String {
    if v.muted {
        format!("{}% \u{b7} Muted", v.percent)
    } else {
        format!("{}%", v.percent)
    }
}

/// Header percentage for brightness.
fn brightness_detail(percent: u32) -> String {
    format!("{percent}%")
}

/// Icon for the microphone input level.
pub fn microphone_icon(v: Volume) -> &'static str {
    if v.muted || v.percent == 0 {
        ICON_MIC_OFF
    } else {
        ICON_MIC
    }
}

/// Icon for a header whose state can change while the popup is open.
fn live_icon(l: &Line, panel: &Panel) -> &'static str {
    match l.kind {
        Kind::VolumeHeader => panel.vol.map_or(l.icon, volume_icon),
        Kind::MicrophoneHeader => panel.mic.map_or(l.icon, microphone_icon),
        Kind::BatteryHeader => panel.battery.map_or(l.icon, battery_icon),
        _ => l.icon,
    }
}

/// Detail text for a header, read from live panel state instead of the frozen
/// popup line so percentages update without reopening the popup.
fn live_detail<'a>(l: &'a Line, panel: &Panel) -> Cow<'a, str> {
    match l.kind {
        Kind::VolumeHeader => panel
            .vol
            .map(volume_detail)
            .map_or_else(|| Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        Kind::MicrophoneHeader => panel
            .mic
            .map(microphone_detail)
            .map_or_else(|| Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        Kind::BatteryHeader => panel
            .battery
            .map(battery_detail)
            .map_or_else(|| Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        Kind::BrightnessHeader => panel
            .bright
            .map(brightness_detail)
            .map_or_else(|| Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        _ => Cow::Borrowed(&l.detail),
    }
}

/// Row text that changes while the popup is open. The battery caption follows
/// the same live panel state as the header percentages.
fn live_text<'a>(l: &'a Line, panel: &Panel) -> Cow<'a, str> {
    match l.kind {
        Kind::BatteryEstimate => panel
            .battery
            .map(battery_estimate)
            .map_or_else(|| Cow::Borrowed(l.text.as_str()), Cow::Owned),
        _ => Cow::Borrowed(l.text.as_str()),
    }
}

/// Reserve enough width for the longest detail a header can show.
fn reserved_detail(l: &Line) -> &str {
    match l.kind {
        Kind::VolumeHeader | Kind::MicrophoneHeader => "100% \u{b7} Muted",
        Kind::BatteryHeader => "100% \u{b7} Not charging",
        Kind::BrightnessHeader => "100%",
        _ => &l.detail,
    }
}

/// Reserve enough width for text that changes while the popup is open.
fn reserved_text(l: &Line) -> &str {
    match l.kind {
        Kind::BatteryEstimate => BATTERY_ESTIMATE_RESERVED,
        _ => &l.text,
    }
}

/// `nmcli` states carry detail in parentheses; the popup shows the first word.
fn short_state(state: &str) -> &str {
    state.split(' ').next().unwrap_or(state)
}

/// Which popup the bar icon opens. Every popup is the same short-lived child
/// process (`dwm-rs --network | --volume | --brightness | --system`), so each
/// icon gets a small window with only its own controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupMode {
    /// Network status, Wi-Fi networks and the connection editor.
    Network,
    /// Speaker and microphone input sliders.
    Volume,
    /// Brightness slider.
    Brightness,
    /// Battery level and the power/session buttons.
    System,
    /// Bluetooth adapter switch, paired and nearby devices.
    Bluetooth,
}

fn push_volume(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(v) = panel.vol {
        lines.push(line_detail(
            Kind::VolumeHeader,
            volume_icon(v),
            "Volume",
            volume_detail(v),
        ));
        lines.push(line(Kind::VolumeSlider, "", ""));
    }
}

fn push_microphone(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(v) = panel.mic {
        lines.push(line_detail(
            Kind::MicrophoneHeader,
            microphone_icon(v),
            "Microphone",
            microphone_detail(v),
        ));
        lines.push(line(Kind::MicrophoneSlider, "", ""));
    }
}

/// One selectable audio output: a port of the default sink or a whole sink.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Output {
    /// `port:<sink>\t<port>` or `sink:<name>`.
    id: String,
    label: String,
    headphones: bool,
    active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SinkPort {
    name: String,
    description: String,
    available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SinkInfo {
    name: String,
    description: String,
    ports: Vec<SinkPort>,
    active_port: Option<String>,
}

/// Parse `pactl list sinks` (run with `LC_ALL=C`).
fn parse_sinks(text: &str) -> Vec<SinkInfo> {
    let mut sinks: Vec<SinkInfo> = Vec::new();
    let mut in_ports = false;
    for raw in text.lines() {
        let l = raw.trim();
        if l.starts_with("Sink #") {
            sinks.push(SinkInfo::default());
            in_ports = false;
            continue;
        }
        let Some(sink) = sinks.last_mut() else {
            continue;
        };
        if let Some(v) = l.strip_prefix("Name: ") {
            sink.name = v.trim().to_owned();
        } else if let Some(v) = l.strip_prefix("Description: ") {
            sink.description = v.trim().to_owned();
        } else if l == "Ports:" {
            in_ports = true;
        } else if let Some(v) = l.strip_prefix("Active Port: ") {
            sink.active_port = Some(v.trim().to_owned());
            in_ports = false;
        } else if in_ports {
            if let Some((name, rest)) = l.split_once(": ") {
                let description = rest.split(" (type:").next().unwrap_or(rest).trim();
                sink.ports.push(SinkPort {
                    name: name.trim().to_owned(),
                    description: description.to_owned(),
                    available: !rest.contains("not available"),
                });
            } else {
                in_ports = false;
            }
        }
    }
    sinks.retain(|s| !s.name.is_empty());
    sinks
}

fn compact_words(text: &str, max_words: usize, max_chars: usize) -> String {
    let short: String = text
        .split_whitespace()
        .take(max_words)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect();
    let mut chars = short.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => short,
    }
}

/// Short label for a sink or port. `pactl` repeats the chipset description on
/// every port ("500 Series Chipset Family..."), so prefer the port suffix in
/// the ALSA name and keep the row to a couple of words.
fn compact_output_label(name: &str, description: &str) -> String {
    let description = description
        .trim()
        .trim_start_matches("[Out] ")
        .trim_start_matches("[In] ");
    if !description.is_empty() && description.chars().count() <= 16 {
        return description.to_owned();
    }
    let stem = name.strip_suffix("__sink").unwrap_or(name);
    let raw = stem
        .rsplit_once("__")
        .map_or(stem, |(_, value)| value)
        .rsplit('.')
        .next()
        .unwrap_or(stem)
        .replace(['_', '-'], " ");
    let mut words: Vec<&str> = raw.split_whitespace().collect();
    if words
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("analog"))
    {
        words.remove(0);
    }
    let label = compact_words(&words.join(" "), 2, 14);
    if label.is_empty() || label.chars().all(|c| c.is_ascii_digit()) {
        let fallback = compact_words(description, 2, 14);
        if !fallback.is_empty() {
            return fallback;
        }
    }
    if label.is_empty() {
        "Output".to_owned()
    } else {
        label
    }
}

fn looks_like_headphones(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "headphone",
        "headset",
        "earphone",
        "earbud",
        "bluez",
        "a2dp",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// Outputs to offer. With two or more usable ports on the default sink the
/// ports are the choices (Speakers / Headphones); otherwise the sinks are.
fn build_outputs(sinks: &[SinkInfo], default_sink: &str) -> Vec<Output> {
    if let Some(sink) = sinks.iter().find(|s| s.name == default_sink) {
        let usable: Vec<&SinkPort> = sink
            .ports
            .iter()
            .filter(|p| p.available || sink.active_port.as_deref() == Some(p.name.as_str()))
            .collect();
        if usable.len() >= 2 {
            return usable
                .into_iter()
                .map(|p| Output {
                    id: format!("port:{}\t{}", sink.name, p.name),
                    label: compact_output_label(&p.name, &p.description),
                    headphones: looks_like_headphones(&format!("{} {}", p.name, p.description)),
                    active: sink.active_port.as_deref() == Some(p.name.as_str()),
                })
                .collect();
        }
    }
    sinks
        .iter()
        .map(|s| Output {
            id: format!("sink:{}", s.name),
            label: compact_output_label(&s.name, &s.description),
            headphones: looks_like_headphones(&format!("{} {}", s.name, s.description)),
            active: s.name == default_sink,
        })
        .collect()
}

fn read_outputs() -> Vec<Output> {
    let Some(text) = pactl(&["list", "sinks"]) else {
        return Vec::new();
    };
    let default_sink = pactl(&["get-default-sink"]).unwrap_or_default();
    build_outputs(&parse_sinks(&text), default_sink.trim())
}

fn push_outputs(lines: &mut Vec<Line>, outputs: &[Output]) {
    if outputs.is_empty() {
        return;
    }
    let headphones_active = outputs.iter().any(|o| o.active && o.headphones);
    lines.push(line_detail(
        Kind::OutputHeader,
        if headphones_active {
            ICON_HEADPHONES
        } else {
            ICON_SPEAKER
        },
        "Output",
        if headphones_active { "Headphones" } else { "" },
    ));
    for o in outputs {
        let (kind, icon) = (
            if o.active {
                Kind::OutputActive
            } else {
                Kind::Output
            },
            if o.headphones {
                ICON_HEADPHONES
            } else {
                ICON_SPEAKER
            },
        );
        let mut l = line(kind, icon, o.label.clone());
        l.id = o.id.clone();
        lines.push(l);
    }
}

/// Switch audio output. Ports change the active port of the default sink;
/// sinks become the default and existing streams follow them.
fn run_set_output(id: &str) -> Result<()> {
    if let Some(rest) = id.strip_prefix("port:") {
        let (sink, port) = rest
            .split_once('\t')
            .ok_or_else(|| anyhow!("malformed output id"))?;
        return checked_command("pactl", &["set-sink-port", sink, port]);
    }
    let sink = id
        .strip_prefix("sink:")
        .ok_or_else(|| anyhow!("malformed output id"))?;
    checked_command("pactl", &["set-default-sink", sink])?;
    if let Some(list) = pactl(&["list", "short", "sink-inputs"]) {
        for input in list.lines().filter_map(|l| l.split_whitespace().next()) {
            // A stream that cannot move (e.g. it just ended) is not an error.
            let _ = checked_command("pactl", &["move-sink-input", input, sink]);
        }
    }
    Ok(())
}

fn push_brightness(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(p) = panel.bright {
        lines.push(line_detail(
            Kind::BrightnessHeader,
            ICON_BRIGHT,
            "Brightness",
            brightness_detail(p),
        ));
        lines.push(line(Kind::BrightnessSlider, "", ""));
    }
}

fn push_battery(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(b) = panel.battery {
        lines.push(line_detail(
            Kind::BatteryHeader,
            battery_icon(b),
            "Battery",
            battery_detail(b),
        ));
        lines.push(line(Kind::BatteryBar, "", ""));
        lines.push(line(Kind::BatteryEstimate, "", battery_estimate(b)));
    }
}

fn push_power(lines: &mut Vec<Line>) {
    lines.push(line(Kind::PowerHeader, ICON_POWER, "Power"));
    lines.push(line(Kind::PowerButtons, "", ""));
}

/// Network status is the parent section. Device rows describe the active
/// link, and the Wi-Fi subsection always follows it, then the Options section.
/// The Wi-Fi heading remains visible even when a scan returns no access
/// points. `devices` is `None` when `nmcli` is unavailable.
fn push_network(
    lines: &mut Vec<Line>,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
) {
    lines.push(line(Kind::Header, ICON_GLOBE, "Network"));
    match devices {
        None => lines.push(line(
            Kind::Dim,
            "",
            "nmcli (NetworkManager) is not available",
        )),
        Some(devices) => {
            let mut any = false;
            for d in devices {
                let connected = d.state.starts_with("connected");
                if !connected && !d.state.starts_with("connecting") {
                    continue;
                }
                let named = !d.connection.is_empty() && d.connection != "--";
                let what = if connected && named {
                    d.connection.clone()
                } else {
                    short_state(&d.state).to_owned()
                };
                lines.push(line(
                    Kind::Normal,
                    "",
                    format!("{} \u{b7} {}", d.name, what),
                ));
                any = true;
            }
            if !any {
                lines.push(line(Kind::Dim, "", "Not connected"));
            }
        }
    }

    let (wifi_icon, wifi_detail) = match panel.wifi_enabled {
        Some(true) => (
            ICON_WIFI,
            format!(
                "On \u{b7} {} {} \u{b7} click to disable",
                aps.len(),
                if aps.len() == 1 {
                    "network"
                } else {
                    "networks"
                }
            ),
        ),
        Some(false) => (ICON_OFFLINE, "Off \u{b7} click to enable".to_owned()),
        None => (ICON_WIFI, format!("{} networks", aps.len())),
    };
    lines.push(line_detail(
        Kind::WifiHeader,
        wifi_icon,
        "Wi-Fi",
        wifi_detail,
    ));
    if panel.wifi_enabled == Some(false) {
        lines.push(line(Kind::Dim, "", "Wi-Fi is disabled"));
    } else if aps.is_empty() {
        let message = if devices.is_some() {
            "No Wi-Fi networks found"
        } else {
            "Wi-Fi scan unavailable"
        };
        lines.push(line(Kind::Dim, "", message));
    } else {
        for ap in aps {
            let open = ap.security.is_empty() || ap.security == "--";
            let (kind, icon, action) = if ap.in_use {
                (Kind::Active, ICON_CHECK, "Disconnect")
            } else if open {
                (Kind::WifiAccessPoint, ICON_UNLOCK, "Connect")
            } else {
                (Kind::WifiAccessPoint, ICON_LOCK, "Connect")
            };
            lines.push(line_detail(
                kind,
                icon,
                ap.ssid.clone(),
                format!("{action} \u{b7} {}%", ap.signal),
            ));
        }
    }

    // Connection management sits underneath the Network/Wi-Fi hierarchy.
    lines.push(line(Kind::Header, ICON_COG, "Options"));
    lines.push(line(Kind::Action, "", "Edit connections"));
}

/// The rows of one popup. A missing data source (no `pactl`, no backlight, no
/// battery) leaves a one-line explanation instead of an empty window.
fn build_popup(
    mode: PopupMode,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
    outputs: &[Output],
) -> Vec<Line> {
    let mut lines = Vec::new();
    match mode {
        PopupMode::Network => push_network(&mut lines, devices, aps, panel),
        PopupMode::Volume => {
            push_volume(&mut lines, panel);
            push_microphone(&mut lines, panel);
            push_outputs(&mut lines, outputs);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "Volume control unavailable (pactl)"));
            }
        }
        PopupMode::Brightness => {
            push_brightness(&mut lines, panel);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "No backlight found (brightnessctl)"));
            }
        }
        // Built from live adapter state by `run_bluetooth`.
        PopupMode::Bluetooth => {
            lines.push(line(Kind::Dim, "", "Bluetooth unavailable"));
        }
        PopupMode::System => {
            push_battery(&mut lines, panel);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "No battery found"));
            }
            push_power(&mut lines);
        }
    }
    lines
}

/// Every section in one list: volume, brightness, battery, network, power.
/// Only the tests use it; the popups show one section each.
#[cfg(test)]
fn build_lines(devices: Option<&[Device]>, aps: &[AccessPoint], panel: Panel) -> Vec<Line> {
    let mut lines = Vec::new();
    push_volume(&mut lines, panel);
    push_microphone(&mut lines, panel);
    push_brightness(&mut lines, panel);
    push_battery(&mut lines, panel);
    push_network(&mut lines, devices, aps, panel);
    push_power(&mut lines);
    lines
}

/// The bar's status icons, told apart by their glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusIcon {
    Bluetooth,
    Network,
    Volume,
    Brightness,
    Battery,
    Power,
}

/// Which status icon a bar glyph is. `None` for any other character.
pub fn status_icon_kind(c: char) -> Option<StatusIcon> {
    let is = |icon: &str| icon.starts_with(c);
    if [
        bluetooth::ICON_BT,
        bluetooth::ICON_BT_CONNECTED,
        bluetooth::ICON_BT_OFF,
    ]
    .iter()
    .any(|i| is(i))
    {
        Some(StatusIcon::Bluetooth)
    } else if [ICON_WIFI, ICON_WIRED, ICON_CONNECTING, ICON_OFFLINE]
        .iter()
        .any(|i| is(i))
    {
        Some(StatusIcon::Network)
    } else if [ICON_VOL_OFF, ICON_VOL_LOW, ICON_VOL_MID, ICON_VOL_HIGH]
        .iter()
        .any(|i| is(i))
    {
        Some(StatusIcon::Volume)
    } else if is(ICON_BRIGHT) {
        Some(StatusIcon::Brightness)
    } else if BATTERY_LEVELS
        .iter()
        .chain(BATTERY_CHARGING.iter())
        .chain([BATTERY_FULL, BATTERY_CHARGING_FULL].iter())
        .any(|i| is(i))
    {
        Some(StatusIcon::Battery)
    } else if is(ICON_POWER) {
        Some(StatusIcon::Power)
    } else {
        None
    }
}

struct Metrics {
    width: u32,
    height: u32,
    /// Vertical span of every popup row, parallel to the `lines` slice.
    rows: Vec<RowSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowSpan {
    top: u32,
    height: u32,
}

/// Section headings get space above them and a separator line. The action
/// button sits directly under its Options heading.
fn is_section_start(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Header
            | Kind::WifiHeader
            | Kind::VolumeHeader
            | Kind::MicrophoneHeader
            | Kind::BatteryHeader
            | Kind::BrightnessHeader
            | Kind::OutputHeader
            | Kind::BluetoothHeader
            | Kind::PowerHeader
    )
}

/// Rows whose content is a horizontal track rather than text.
fn is_track(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider | Kind::BatteryBar
    )
}

/// Vertical center used to draw a track. Interactive volume, microphone and
/// brightness tracks are lifted with their handles; the non-interactive battery
/// bar stays at the center of its row.
fn track_center(kind: Kind, row_mid: i32) -> i32 {
    if matches!(
        kind,
        Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider
    ) {
        row_mid.saturating_sub(SLIDER_VERTICAL_OFFSET)
    } else {
        row_mid
    }
}

impl Metrics {
    fn new(font: &FontSet, lines: &[Line], available_width: u32) -> Self {
        let base = font.height + ROW_VERTICAL_PADDING * 2;
        let mut rows = Vec::with_capacity(lines.len());
        let mut y = PAD_Y;
        for (i, l) in lines.iter().enumerate() {
            if i > 0 && is_section_start(l.kind) {
                y = y.saturating_add(SECTION_GAP);
            }
            let height = if is_track(l.kind) {
                base.saturating_add(TRACK_ROW_EXTRA)
            } else if l.kind == Kind::Action {
                base.saturating_add(ACTION_ROW_EXTRA)
            } else if l.kind == Kind::PowerButtons {
                (font.height + POWER_BUTTON_HEIGHT_EXTRA) * POWER_BUTTON_ROWS
                    + POWER_BUTTON_GAP * (POWER_BUTTON_ROWS - 1)
                    + POWER_BUTTON_VERTICAL_INSET * 2
            } else {
                base
            };
            rows.push(RowSpan { top: y, height });
            y = y.saturating_add(height);
        }
        let height = if rows.is_empty() {
            PAD_Y * 2
        } else {
            y + PAD_Y
        };
        let width = Self::content_width(font, lines)
            .clamp(MIN_WIDTH, MAX_WIDTH)
            .min(available_width.max(1));
        Self {
            width,
            height,
            rows,
        }
    }

    /// Calculate the width required by the widest text/detail row and by the
    /// two-column power controls. This makes the window content-driven rather
    /// than leaving a fixed-width blank gutter on short system configurations.
    fn content_width(font: &FontSet, lines: &[Line]) -> u32 {
        let row_width = lines.iter().fold(0u32, |widest, l| {
            let text_x = if l.kind == Kind::BatteryEstimate {
                PAD.saturating_add(TRACK_INSET)
            } else if l.icon.is_empty() {
                PAD
            } else {
                PAD.saturating_add(ICON_COL)
            };
            let detail = reserved_detail(l);
            let detail_width = if detail.is_empty() {
                0
            } else {
                font.text_width(detail).saturating_add(DETAIL_GAP)
            };
            let required = text_x
                .saturating_add(font.text_width(reserved_text(l)))
                .saturating_add(detail_width)
                .saturating_add(PAD);
            widest.max(required)
        });
        if !lines.iter().any(|l| l.kind == Kind::PowerButtons) {
            return row_width.max(TRACK_MIN_WIDTH);
        }
        let power_label = Power::ALL.iter().fold(0u32, |widest, action| {
            let width = font
                .text_width(action.icon())
                .saturating_add(POWER_BUTTON_TEXT_GAP)
                .saturating_add(font.text_width(action.label()));
            widest.max(width)
        });
        let button_grid = power_label
            .saturating_add(POWER_BUTTON_HORIZONTAL_INSET.saturating_mul(2))
            .saturating_mul(POWER_BUTTON_COLS)
            .saturating_add(POWER_BUTTON_GAP * (POWER_BUTTON_COLS - 1))
            .saturating_add(PAD * 2);
        row_width.max(button_grid).max(TRACK_MIN_WIDTH)
    }

    /// Row index under a y coordinate inside the popup. Gaps between sections
    /// and the padding bands return `None`.
    fn row_at(&self, y: i32) -> Option<usize> {
        if y < PAD_Y as i32 {
            return None;
        }
        let y = y as u32;
        self.rows
            .iter()
            .position(|r| y >= r.top && y < r.top.saturating_add(r.height))
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32
    }
}

/// Left and right x of a slider track (the knob stays inside the popup).
fn track_bounds(m: &Metrics) -> (i32, i32) {
    (
        (PAD + TRACK_INSET) as i32,
        (m.width - PAD - TRACK_INSET) as i32,
    )
}

fn current_percent(panel: &Panel, target: Target) -> Option<u32> {
    match target {
        Target::Volume => panel.vol.map(|v| v.percent),
        Target::Microphone => panel.mic.map(|v| v.percent),
        Target::Brightness => panel.bright,
    }
}

/// Apply a new slider value (no-op when unchanged or the source is missing).
fn apply_target(panel: &mut Panel, target: Target, percent: u32) {
    match target {
        Target::Volume => {
            if let Some(v) = panel.vol.as_mut() {
                let percent = percent.min(100);
                if v.percent != percent {
                    if set_volume(percent) {
                        v.percent = percent;
                    } else if let Some(actual) = read_volume() {
                        *v = actual;
                    }
                }
            }
        }
        Target::Microphone => {
            if let Some(v) = panel.mic.as_mut() {
                let percent = percent.min(100);
                if v.percent != percent {
                    if set_microphone(percent) {
                        v.percent = percent;
                    } else if let Some(actual) = read_microphone() {
                        *v = actual;
                    }
                }
            }
        }
        Target::Brightness => {
            if let Some(b) = panel.bright.as_mut() {
                // Never let the slider black out the screen.
                let percent = percent.clamp(5, 100);
                if *b != percent {
                    if set_brightness(percent) {
                        *b = percent;
                    } else if let Some(actual) = read_brightness() {
                        *b = actual;
                    }
                }
            }
        }
    }
}

/// Top-left corner. With an anchor the popup is centred on the bar icon's
/// centre, so it hangs exactly below (or, for a bottom bar, above) the icon;
/// without one it sits at the bar's left end. Always kept on screen, so an
/// icon near the screen edge pushes the popup flush against that edge.
fn popup_origin(
    area: Rect,
    bottom: bool,
    anchor_center: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    let x = match anchor_center {
        Some(centre) => centre.saturating_sub((m.width / 2) as i32),
        None => area.x.saturating_add(EDGE_GAP as i32),
    };
    let y = if bottom {
        area.y
            .saturating_add(area.h as i32)
            .saturating_sub((m.height + EDGE_GAP) as i32)
    } else {
        area.y.saturating_add(EDGE_GAP as i32)
    };
    let max_x = screen_w.saturating_sub(m.width) as i32;
    let max_y = screen_h.saturating_sub(m.height) as i32;
    (
        x.clamp(0, max_x).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y.clamp(0, max_y).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
    )
}

/// Interactive and read-only tracks are rendered as crisp four-pixel bands.
/// The volume/brightness handle is a tall, one-pixel-wide vertical marker.
const TRACK_THICKNESS: u32 = 4;
const SLIDER_HANDLE_WIDTH: u32 = 1;
const SLIDER_HANDLE_HEIGHT: u32 = 11;

/// Draw a four-pixel horizontal track from `x0` to `x1`, filled up to `percent`,
/// with an optional 1px-wide, 11px-tall vertical handle at the fill endpoint.
#[allow(clippy::too_many_arguments)]
fn draw_track(
    pixels: &mut [u32],
    w: u32,
    h: u32,
    (x0, x1): (i32, i32),
    mid: i32,
    percent: u32,
    fill: u32,
    empty: u32,
    knob: Option<u32>,
) {
    let len = (x1 - x0).max(1);
    // Centre the band on `mid` with the same rule used for the handle below:
    // an even thickness grows upward, so the old 1px centreline stays covered.
    let track_top = mid.saturating_sub((TRACK_THICKNESS / 2) as i32);
    FontSet::fill_rect(
        pixels,
        w,
        h,
        x0,
        track_top,
        len as u32,
        TRACK_THICKNESS,
        empty,
    );
    let end = x0 + (i64::from(len) * i64::from(percent.min(100)) / 100) as i32;
    let filled = (end - x0).max(0) as u32;
    if filled > 0 {
        FontSet::fill_rect(pixels, w, h, x0, track_top, filled, TRACK_THICKNESS, fill);
    }
    if let Some(color) = knob {
        let handle_top = mid.saturating_sub((SLIDER_HANDLE_HEIGHT / 2) as i32);
        FontSet::fill_rect(
            pixels,
            w,
            h,
            end,
            handle_top,
            SLIDER_HANDLE_WIDTH,
            SLIDER_HANDLE_HEIGHT,
            color,
        );
    }
}

/// Rectangle of one power button inside the `PowerButtons` row.
fn power_button_rect(
    m: &Metrics,
    row_index: usize,
    index: usize,
    font_height: u32,
) -> Option<(i32, i32, u32, u32)> {
    let row = *m.rows.get(row_index)?;
    let col = index as u32 % POWER_BUTTON_COLS;
    let button_row = index as u32 / POWER_BUTTON_COLS;
    let gap = POWER_BUTTON_GAP * (POWER_BUTTON_COLS - 1);
    let button_w = m.width.saturating_sub(PAD * 2 + gap) / POWER_BUTTON_COLS;
    let button_h = font_height + POWER_BUTTON_HEIGHT_EXTRA;
    let x = PAD + col * (button_w + POWER_BUTTON_GAP);
    let y = row.top + POWER_BUTTON_VERTICAL_INSET + button_row * (button_h + POWER_BUTTON_GAP);
    Some((x as i32, y as i32, button_w, button_h))
}

/// Power action under the pointer, if it is inside one of the four buttons.
fn power_action_at(
    m: &Metrics,
    row_index: usize,
    x: i32,
    y: i32,
    font_height: u32,
) -> Option<Power> {
    Power::ALL.iter().enumerate().find_map(|(i, action)| {
        let (bx, by, bw, bh) = power_button_rect(m, row_index, i, font_height)?;
        (x >= bx && x < bx + bw as i32 && y >= by && y < by + bh as i32).then_some(*action)
    })
}

#[allow(clippy::too_many_arguments)]
fn draw(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    m: &Metrics,
    lines: &[Line],
    panel: Panel,
    pending_power: Option<Power>,
    root_depth: u8,
) -> Result<()> {
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let rule = mix(bg, colors.norm_fg, 0.18);
    let action_bg = mix(bg, colors.norm_fg, 0.09);
    let empty = mix(bg, colors.norm_fg, 0.22);
    let bright_fill = mix(accent, colors.sel_fg, 0.5);
    let (w, h) = (m.width, m.height);

    let mut pixels = vec![bg; w as usize * h as usize];
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, h as i32 - 1, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, 1, h, border);
    FontSet::fill_rect(&mut pixels, w, h, w as i32 - 1, 0, 1, h, border);

    let text_x = (PAD + ICON_COL) as i32;
    let right_edge = (w - PAD) as i32;
    let bounds = track_bounds(m);
    for (i, l) in lines.iter().enumerate() {
        let Some(row) = m.rows.get(i) else {
            continue;
        };
        let top = row.top as i32;
        let row_h = row.height;
        let mid = top + row_h as i32 / 2;
        let fg = match l.kind {
            Kind::Header
            | Kind::WifiHeader
            | Kind::PowerHeader
            | Kind::VolumeHeader
            | Kind::MicrophoneHeader
            | Kind::BatteryHeader
            | Kind::BrightnessHeader
            | Kind::OutputHeader
            | Kind::OutputActive
            | Kind::BluetoothHeader
            | Kind::BtDeviceActive
            | Kind::Active => colors.sel_fg,
            Kind::Dim | Kind::BatteryEstimate => dim,
            Kind::Action => colors.sel_fg,
            _ => colors.norm_fg,
        };
        // A hairline separates sections; it sits in the middle of the vertical
        // gap reserved above the section heading.
        if i > 0 && is_section_start(l.kind) {
            let sep_y = top - (SECTION_GAP as i32 / 2);
            FontSet::fill_rect(&mut pixels, w, h, PAD as i32, sep_y, w - 2 * PAD, 1, rule);
        }

        let track = match l.kind {
            Kind::VolumeSlider => {
                let v = panel.vol.unwrap_or(Volume {
                    percent: 0,
                    muted: false,
                });
                let fill = if v.muted { dim } else { bright_fill };
                Some((v.percent, fill, true))
            }
            Kind::MicrophoneSlider => {
                let v = panel.mic.unwrap_or(Volume {
                    percent: 0,
                    muted: false,
                });
                let fill = if v.muted { dim } else { bright_fill };
                Some((v.percent, fill, true))
            }
            Kind::BrightnessSlider => Some((panel.bright.unwrap_or(0), bright_fill, true)),
            Kind::BatteryBar => {
                let b = panel.battery.unwrap_or(Battery {
                    percent: 0,
                    charging: false,
                    state: "",
                    time_to_empty: None,
                    time_to_full: None,
                });
                // Charging: green. Low and discharging: red.
                let fill = if b.charging {
                    0x0050_b070
                } else if b.percent <= 15 {
                    0x00d0_5050
                } else {
                    bright_fill
                };
                Some((b.percent, fill, false))
            }
            _ => None,
        };
        if let Some((percent, fill, knob)) = track {
            let knob = knob.then_some(colors.sel_fg);
            // The track and handle share one adjusted center so they cannot
            // become visually misaligned.
            let track_mid = track_center(l.kind, mid);
            draw_track(
                &mut pixels,
                w,
                h,
                bounds,
                track_mid,
                percent,
                fill,
                empty,
                knob,
            );
            continue;
        }

        if l.kind == Kind::PowerButtons {
            for (button_index, action) in Power::ALL.iter().enumerate() {
                let Some((bx, by, bw, bh)) = power_button_rect(m, i, button_index, font.height)
                else {
                    continue;
                };
                let active = pending_power == Some(*action);
                let button_bg = if active {
                    mix(bg, DANGER, 0.45)
                } else {
                    action_bg
                };
                FontSet::fill_rect(&mut pixels, w, h, bx, by, bw, bh, button_bg);
                round_corners(&mut pixels, w, h, bx, by, bw, bh, bg);
                let fg = if active { 0x00ff_ffff } else { colors.sel_fg };
                let label = if active { "Confirm?" } else { action.label() };
                let icon_w = font.text_width(action.icon());
                let label_w = font.text_width(label);
                let total = icon_w + POWER_BUTTON_TEXT_GAP + label_w;
                let start = bx + (bw.saturating_sub(total) / 2) as i32;
                let ty = by + (bh.saturating_sub(font.height) / 2) as i32;
                font.draw_text_at(
                    &mut pixels,
                    w,
                    h,
                    start,
                    ty,
                    icon_w + 2,
                    0,
                    action.icon(),
                    fg,
                );
                font.draw_text_at(
                    &mut pixels,
                    w,
                    h,
                    start + icon_w as i32 + POWER_BUTTON_TEXT_GAP as i32,
                    ty,
                    label_w + 2,
                    0,
                    label,
                    fg,
                );
            }
            continue;
        }

        if matches!(
            l.kind,
            Kind::Active | Kind::OutputActive | Kind::BtDeviceActive
        ) {
            let row_w = w - 2 * (PAD / 2);
            let rh = row_h.saturating_sub(2);
            let rx = (PAD / 2) as i32;
            FontSet::fill_rect(&mut pixels, w, h, rx, top, row_w, rh, accent);
            round_corners(&mut pixels, w, h, rx, top, row_w, rh, bg);
        } else if matches!(
            l.kind,
            Kind::Action | Kind::WifiAccessPoint | Kind::Output | Kind::BtDevice
        ) {
            // Soft rounded backgrounds make the editor and Wi-Fi rows read as
            // controls rather than decorative status text.
            let row_w = w - 2 * (PAD / 2);
            let rh = row_h.saturating_sub(6);
            let rx = (PAD / 2) as i32;
            let ry = top + 3;
            FontSet::fill_rect(&mut pixels, w, h, rx, ry, row_w, rh, action_bg);
            round_corners(&mut pixels, w, h, rx, ry, row_w, rh, bg);
        }
        let y = top + (row_h.saturating_sub(font.height) / 2) as i32 - 1;
        let icon = live_icon(l, &panel);
        if let Some(glyph) = icon.chars().next() {
            let icon_y = top + (row_h.saturating_sub(POPUP_ICON_SIZE) / 2) as i32;
            font.draw_icon_fitted(
                &mut pixels,
                w,
                h,
                PAD as i32,
                icon_y,
                POPUP_ICON_SIZE,
                POPUP_ICON_SIZE,
                glyph,
                fg,
            );
        }
        // The battery caption lines up with the slider; other icon-less rows
        // (text under a header) start at the outer left padding.
        let x = if l.kind == Kind::BatteryEstimate {
            bounds.0
        } else if icon.is_empty() {
            PAD as i32
        } else {
            text_x
        };
        let text = live_text(l, &panel);
        // Bluetooth and Wi-Fi headings carry an on/off switch; Wi-Fi falls
        // back to its text when NetworkManager cannot report the radio state.
        let is_switch = l.kind == Kind::BluetoothHeader
            || (l.kind == Kind::WifiHeader && panel.wifi_enabled.is_some());
        let detail = if is_switch {
            Cow::Borrowed("")
        } else {
            live_detail(l, &panel)
        };
        let detail_w = if detail.is_empty() {
            0
        } else {
            font.text_width(&detail) + DETAIL_GAP
        };
        if is_switch {
            let on = if l.kind == Kind::WifiHeader {
                panel.wifi_enabled == Some(true)
            } else {
                l.detail == "On"
            };
            let (sx, sy) = (
                right_edge - SWITCH_W as i32,
                top + (row_h.saturating_sub(SWITCH_H) / 2) as i32,
            );
            let track = if on {
                accent
            } else {
                mix(bg, colors.norm_fg, 0.3)
            };
            FontSet::fill_rect(&mut pixels, w, h, sx, sy, SWITCH_W, SWITCH_H, track);
            round_corners(&mut pixels, w, h, sx, sy, SWITCH_W, SWITCH_H, bg);
            let knob = SWITCH_H - 6;
            let kx = if on {
                sx + (SWITCH_W - knob - 3) as i32
            } else {
                sx + 3
            };
            FontSet::fill_rect(&mut pixels, w, h, kx, sy + 3, knob, knob, colors.sel_fg);
        }
        let reserved = if is_switch { SWITCH_W + DETAIL_GAP } else { 0 };
        let text_w = (right_edge - x - reserved as i32).max(0) as u32;
        font.draw_text_at(
            &mut pixels,
            w,
            h,
            x,
            y,
            text_w.saturating_sub(detail_w),
            0,
            &text,
            fg,
        );
        if !detail.is_empty() {
            let dw = font.text_width(&detail);
            let detail_fg = if matches!(
                l.kind,
                Kind::Active | Kind::OutputActive | Kind::BtDeviceActive
            ) {
                mix(accent, colors.sel_fg, 0.75)
            } else {
                dim
            };
            font.draw_text_at(
                &mut pixels,
                w,
                h,
                right_edge - dw as i32,
                y,
                dw,
                0,
                &detail,
                detail_fg,
            );
        }
    }

    let mut image = Image::allocate_native(w as u16, h as u16, root_depth, conn.setup())?;
    write_pixels(&mut image, &pixels);
    image.put(conn, window, gc, 0, 0)?;
    Ok(())
}

/// Return the selected control action; commands run after X11 grabs are released.
#[allow(clippy::too_many_arguments)]
fn popup_loop(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    map: &KeyMap,
    m: &Metrics,
    mode: PopupMode,
    lines: &[Line],
    access_points: &[AccessPoint],
    devices: Option<&[Device]>,
    panel: &mut Panel,
    root_depth: u8,
    mut watch: Option<WorkspaceWatch>,
    refresh_check: Option<&dyn Fn() -> bool>,
) -> Result<Option<PopupAction>> {
    let (tx0, tx1) = track_bounds(m);
    let icon_edge = (PAD + ICON_COL) as i32;
    let mut dragging: Option<Target> = None;
    let mut pending_power: Option<Power> = None;
    let mut last_battery_poll = Instant::now();
    let mut last_bt_poll = Instant::now();
    loop {
        draw(
            conn,
            gc,
            window,
            font,
            m,
            lines,
            *panel,
            pending_power,
            root_depth,
        )?;
        conn.flush()?;
        // The system popup has no controls that change the battery, so a
        // blocking wait would freeze its percentage while the charger is
        // plugged or unplugged. Poll sysfs between X events instead.
        let event = if refresh_check.is_some() {
            // Devices appear and connections finish while the popup is open;
            // poll between X events and rebuild when something changed.
            loop {
                if let Some(event) = conn.poll_for_event()? {
                    break Some(event);
                }
                if last_bt_poll.elapsed() >= BT_POLL_INTERVAL {
                    last_bt_poll = Instant::now();
                    if refresh_check.is_some_and(|changed| changed()) {
                        return Ok(Some(PopupAction::Refresh));
                    }
                }
                thread::sleep(BATTERY_POLL_TICK);
            }
        } else if mode == PopupMode::System {
            loop {
                if let Some(event) = conn.poll_for_event()? {
                    break Some(event);
                }
                if last_battery_poll.elapsed() >= BATTERY_POLL_INTERVAL {
                    if let Some(battery) = read_battery() {
                        panel.battery = Some(battery);
                    }
                    last_battery_poll = Instant::now();
                    break None;
                }
                thread::sleep(BATTERY_POLL_TICK);
            }
        } else {
            Some(conn.wait_for_event()?)
        };
        let Some(event) = event else {
            continue;
        };
        if watch
            .as_mut()
            .is_some_and(|watch| watch.changed(conn, &event))
        {
            return Ok(None);
        }
        match event {
            Event::MotionNotify(e) => {
                if let Some(target) = dragging {
                    apply_target(
                        panel,
                        target,
                        slider_percent(i32::from(e.event_x), tx0, tx1),
                    );
                }
            }
            Event::ButtonRelease(_) => dragging = None,
            Event::KeyPress(e) => {
                if matches!(map.lookup(e.detail, 0), Some(XK_ESCAPE | ASCII_Q)) {
                    return Ok(None);
                }
            }
            Event::ButtonPress(e) => {
                let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                if e.event != window || !m.contains(x, y) {
                    return Ok(None);
                }
                let row_index = m.row_at(y).filter(|&row| row < lines.len());
                let kind = row_index.and_then(|row| lines.get(row)).map(|l| l.kind);
                match e.detail {
                    1 => match kind {
                        Some(Kind::Action) if mode == PopupMode::Bluetooth => {
                            return Ok(Some(PopupAction::BluetoothScan))
                        }
                        Some(Kind::Action) => return Ok(Some(PopupAction::EditConnections)),
                        Some(Kind::WifiHeader) => {
                            if let Some(enabled) = panel.wifi_enabled {
                                return Ok(Some(PopupAction::ToggleWifi(!enabled)));
                            }
                        }
                        Some(Kind::WifiAccessPoint | Kind::Active) => {
                            if let Some(action) = row_index
                                .and_then(|row| lines.get(row))
                                .and_then(|line| wifi_action_for_row(line, access_points, devices))
                            {
                                return Ok(Some(action));
                            }
                        }
                        Some(Kind::BluetoothHeader) => {
                            let on = row_index
                                .and_then(|row| lines.get(row))
                                .is_some_and(|line| line.detail == "On");
                            return Ok(Some(PopupAction::BluetoothToggle(!on)));
                        }
                        Some(Kind::BtDevice | Kind::BtDeviceActive) => {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::BluetoothDevice(line.id.clone())));
                            }
                        }
                        Some(Kind::Output) => {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::SetOutput(line.id.clone())));
                            }
                        }
                        Some(Kind::PowerButtons) => {
                            if let Some(action) =
                                row_index.and_then(|row| power_action_at(m, row, x, y, font.height))
                            {
                                if !action.destructive() || pending_power == Some(action) {
                                    return Ok(Some(PopupAction::Power(action)));
                                }
                                pending_power = Some(action);
                            } else {
                                pending_power = None;
                            }
                        }
                        Some(Kind::VolumeHeader) if x < icon_edge => {
                            pending_power = None;
                            // Click on the speaker symbol: mute. Keep the
                            // displayed percentage in sync with the backend.
                            if let Some(v) = panel.vol.as_mut() {
                                if toggle_mute() {
                                    v.muted = !v.muted;
                                } else if let Some(actual) = read_volume() {
                                    *v = actual;
                                }
                            }
                        }
                        Some(Kind::MicrophoneHeader) if x < icon_edge => {
                            pending_power = None;
                            // Click on the microphone symbol: mute input.
                            if let Some(v) = panel.mic.as_mut() {
                                if toggle_microphone_mute() {
                                    v.muted = !v.muted;
                                } else if let Some(actual) = read_microphone() {
                                    *v = actual;
                                }
                            }
                        }
                        Some(
                            k @ (Kind::VolumeSlider
                            | Kind::MicrophoneSlider
                            | Kind::BrightnessSlider),
                        ) => {
                            pending_power = None;
                            if let Some(target) = slider_target(k) {
                                dragging = Some(target);
                                apply_target(panel, target, slider_percent(x, tx0, tx1));
                            }
                        }
                        _ => pending_power = None,
                    },
                    3 => {
                        pending_power = None;
                        if matches!(kind, Some(Kind::BtDevice | Kind::BtDeviceActive)) {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::BluetoothForget(line.id.clone())));
                            }
                        }
                    }
                    4 | 5 => {
                        pending_power = None;
                        if let Some(target) = kind.and_then(slider_target) {
                            if let Some(now) = current_percent(panel, target) {
                                let delta = if e.detail == 4 {
                                    WHEEL_STEP
                                } else {
                                    -WHEEL_STEP
                                };
                                let next = (now as i32 + delta).clamp(0, 100) as u32;
                                apply_target(panel, target, next);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => return Ok(None),
            Event::DestroyNotify(e) if e.window == window => return Ok(None),
            _ => {}
        }
    }
}

// -------------------------------------------------------- password prompt

const PROMPT_WIDTH: u32 = 340;
const PROMPT_MIN_WIDTH: u32 = 260;
/// Vertical gap between the prompt's four rows.
const PROMPT_GAP: u32 = 6;
/// Inner padding of the password field.
const FIELD_PAD: u32 = 10;
/// Longest passphrase the field accepts (WPA allows 63 characters).
const MAX_PASSWORD_LEN: usize = 128;
/// A password attempt may include the radio handshake, so it gets longer than
/// an ordinary action.
const PASSWORD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Geometry of the Wi-Fi password popup: title, field, hint, buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PromptLayout {
    width: u32,
    height: u32,
    row_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptHit {
    Connect,
    Cancel,
    Nothing,
}

impl PromptLayout {
    fn new(font_height: u32, available_width: u32) -> Self {
        let row_h = font_height + 2 * ROW_VERTICAL_PADDING;
        Self {
            width: PROMPT_WIDTH.min(available_width).max(PROMPT_MIN_WIDTH),
            height: 2 * PAD_Y + 4 * row_h + 3 * PROMPT_GAP,
            row_h,
        }
    }

    /// Top y of row `index` (0 title, 1 field, 2 hint, 3 buttons).
    fn row_top(&self, index: u32) -> i32 {
        (PAD_Y + index * (self.row_h + PROMPT_GAP)) as i32
    }

    /// `(x, width)` of the Connect and Cancel buttons.
    fn buttons(&self) -> [(i32, u32); 2] {
        let inner = self.width.saturating_sub(2 * PAD);
        let bw = inner.saturating_sub(PROMPT_GAP) / 2;
        [(PAD as i32, bw), ((PAD + bw + PROMPT_GAP) as i32, bw)]
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32
    }

    fn hit(&self, x: i32, y: i32) -> PromptHit {
        let top = self.row_top(3);
        if y < top || y >= top + self.row_h as i32 {
            return PromptHit::Nothing;
        }
        let [(cx, cw), (px, pw)] = self.buttons();
        if x >= cx && x < cx + cw as i32 {
            PromptHit::Connect
        } else if x >= px && x < px + pw as i32 {
            PromptHit::Cancel
        } else {
            PromptHit::Nothing
        }
    }
}

/// One bullet per typed character, never more than fit in the field.
fn masked(text: &str, capacity: usize) -> String {
    "\u{2022}".repeat(text.chars().count().min(capacity))
}

#[allow(clippy::too_many_arguments)]
fn draw_prompt(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    layout: &PromptLayout,
    ssid: &str,
    text: &str,
    root_depth: u8,
) -> Result<()> {
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let action_bg = mix(bg, colors.norm_fg, 0.09);
    let field_bg = mix(bg, 0x0000_0000, 0.35);
    let (w, h) = (layout.width, layout.height);

    let mut pixels = vec![bg; w as usize * h as usize];
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, h as i32 - 1, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, 1, h, border);
    FontSet::fill_rect(&mut pixels, w, h, w as i32 - 1, 0, 1, h, border);

    let text_y = |top: i32| top + (layout.row_h.saturating_sub(font.height) / 2) as i32 - 1;
    let text_x = (PAD + ICON_COL) as i32;

    // Title.
    let top = layout.row_top(0);
    let icon_y = top + (layout.row_h.saturating_sub(POPUP_ICON_SIZE) / 2) as i32;
    font.draw_icon_fitted(
        &mut pixels,
        w,
        h,
        PAD as i32,
        icon_y,
        POPUP_ICON_SIZE,
        POPUP_ICON_SIZE,
        ICON_LOCK.chars().next().unwrap_or(' '),
        colors.sel_fg,
    );
    font.draw_text_at(
        &mut pixels,
        w,
        h,
        text_x,
        text_y(top),
        (w - PAD).saturating_sub(text_x as u32),
        0,
        &format!("Connect to {ssid}"),
        colors.sel_fg,
    );

    // Password field.
    let top = layout.row_top(1);
    let field_w = w - 2 * PAD;
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        PAD as i32,
        top,
        field_w,
        layout.row_h,
        accent,
    );
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        PAD as i32 + 1,
        top + 1,
        field_w - 2,
        layout.row_h - 2,
        field_bg,
    );
    let inner_w = field_w.saturating_sub(2 * FIELD_PAD);
    let bullet_w = font.text_width("\u{2022}").max(1);
    let capacity = (inner_w.saturating_sub(4) / bullet_w) as usize;
    let shown = masked(text, capacity);
    let field_x = (PAD + FIELD_PAD) as i32;
    let caret_x = if text.is_empty() {
        font.draw_text_at(
            &mut pixels,
            w,
            h,
            field_x + 4,
            text_y(top),
            inner_w,
            0,
            "Password",
            dim,
        );
        field_x
    } else {
        font.draw_text_at(
            &mut pixels,
            w,
            h,
            field_x,
            text_y(top),
            inner_w,
            0,
            &shown,
            colors.sel_fg,
        );
        field_x + font.text_width(&shown) as i32 + 1
    };
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        caret_x,
        top + 4,
        1,
        layout.row_h.saturating_sub(8),
        colors.sel_fg,
    );

    // Hint.
    let top = layout.row_top(2);
    font.draw_text_at(
        &mut pixels,
        w,
        h,
        PAD as i32,
        text_y(top),
        w - 2 * PAD,
        0,
        "Enter to connect \u{b7} Esc to cancel",
        dim,
    );

    // Buttons.
    let top = layout.row_top(3);
    let ready = !text.is_empty();
    for (i, (bx, bw)) in layout.buttons().into_iter().enumerate() {
        let (label, face, fg) = if i == 0 {
            if ready {
                ("Connect", accent, colors.sel_fg)
            } else {
                ("Connect", action_bg, dim)
            }
        } else {
            ("Cancel", action_bg, colors.norm_fg)
        };
        FontSet::fill_rect(&mut pixels, w, h, bx, top, bw, layout.row_h, face);
        round_corners(&mut pixels, w, h, bx, top, bw, layout.row_h, bg);
        let tw = font.text_width(label);
        let tx = bx + (bw.saturating_sub(tw) / 2) as i32;
        font.draw_text_at(&mut pixels, w, h, tx, text_y(top), tw + 2, 0, label, fg);
    }

    let mut image = Image::allocate_native(w as u16, h as u16, root_depth, conn.setup())?;
    write_pixels(&mut image, &pixels);
    image.put(conn, window, gc, 0, 0)?;
    Ok(())
}

/// Collect a passphrase. `Some(password)` on Enter or the Connect button,
/// `None` on Escape, Cancel or a click outside the window.
#[allow(clippy::too_many_arguments)]
fn prompt_loop(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    map: &KeyMap,
    layout: &PromptLayout,
    ssid: &str,
    root_depth: u8,
) -> Result<Option<String>> {
    let mut text = String::new();
    loop {
        draw_prompt(conn, gc, window, font, layout, ssid, &text, root_depth)?;
        conn.flush()?;
        match conn.wait_for_event()? {
            Event::KeyPress(e) => {
                let key_state = u16::from(e.state);
                let clean = key_state & CLEANMASK;
                let caps_letter = key_state & LOCK != 0
                    && map
                        .lookup(e.detail, 0)
                        .and_then(char::from_u32)
                        .is_some_and(char::is_alphabetic);
                let level = u8::from(key_state & SHIFT != 0 || caps_letter);
                let sym = map
                    .lookup(e.detail, level)
                    .or_else(|| map.lookup(e.detail, 0))
                    .unwrap_or(0);
                if clean & CONTROL != 0 {
                    match sym {
                        // Ctrl+U clears the field, like a terminal prompt.
                        ASCII_U | 0x0055 => text.clear(),
                        0x0063 | 0x0043 => return Ok(None),
                        _ => {}
                    }
                    continue;
                }
                match sym {
                    XK_ESCAPE => return Ok(None),
                    XK_RETURN | XK_KP_ENTER => {
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    XK_BACKSPACE => {
                        text.pop();
                    }
                    _ => {
                        if clean & MOD4 == 0 {
                            if let Some(c) = keysym_to_char(sym) {
                                if !c.is_control() && text.chars().count() < MAX_PASSWORD_LEN {
                                    text.push(c);
                                }
                            }
                        }
                    }
                }
            }
            Event::ButtonPress(e) => {
                let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                if e.event != window || !layout.contains(x, y) {
                    return Ok(None);
                }
                match layout.hit(x, y) {
                    PromptHit::Connect => {
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    PromptHit::Cancel => return Ok(None),
                    PromptHit::Nothing => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => return Ok(None),
            Event::DestroyNotify(e) if e.window == window => return Ok(None),
            _ => {}
        }
    }
}

/// Show the password popup below the same bar icon as the network popup.
#[allow(clippy::too_many_arguments)]
fn prompt_wifi_password(
    conn: &RustConnection,
    screen: &Screen,
    gc: Gcontext,
    font: &FontSet,
    map: &KeyMap,
    area: Rect,
    invocation: &CalendarInvocation,
    ssid: &str,
) -> Result<Option<String>> {
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let available_width = area.w.saturating_sub(EDGE_GAP.saturating_mul(2));
    let layout = PromptLayout::new(font.height, available_width);
    let m = Metrics {
        width: layout.width,
        height: layout.height,
        rows: Vec::new(),
    };
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );
    let window = open_popup_window(conn, screen, x, y, layout.width, layout.height)?;
    let result = {
        let _session = PopupSession::acquire(
            conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        )?;
        prompt_loop(
            conn,
            gc,
            window,
            font,
            map,
            &layout,
            ssid,
            screen.root_depth,
        )
    };
    let _ = conn.destroy_window(window);
    let _ = conn.flush();
    result
}

/// Create, name, map and raise one override-redirect popup window.
fn open_popup_window(
    conn: &RustConnection,
    screen: &Screen,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
) -> Result<Window> {
    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        width.min(u32::from(u16::MAX)) as u16,
        height.min(u32::from(u16::MAX)) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON1_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        NET_WM_CLASS.len() as u32,
        NET_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        NET_TITLE.len() as u32,
        NET_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;
    Ok(window)
}

/// Row icon for a Bluetooth device, from BlueZ's icon name.
fn bt_device_icon(d: &BtDevice) -> &'static str {
    let i = d.icon.as_str();
    if i.contains("headset") || i.contains("headphone") {
        ICON_HEADPHONES
    } else if i.contains("speaker") || i == "audio-card" {
        ICON_SPEAKER
    } else if i.contains("keyboard") {
        "\u{f030c}"
    } else if i.contains("mouse") {
        "\u{f037d}"
    } else if i.contains("phone") {
        "\u{f10b}"
    } else if i.contains("computer") || i.contains("laptop") {
        "\u{f108}"
    } else {
        bluetooth::ICON_BT
    }
}

fn push_bt_device(lines: &mut Vec<Line>, d: &BtDevice, pending: Option<&PendingOp>) {
    let detail = if let Some(op) = pending.filter(|op| op.addr == d.addr) {
        op.label.to_owned()
    } else if d.connected {
        match d.battery {
            Some(b) => format!("Disconnect \u{b7} {b}%"),
            None => "Disconnect".to_owned(),
        }
    } else if d.paired {
        "Connect".to_owned()
    } else {
        "Pair".to_owned()
    };
    let kind = if d.connected {
        Kind::BtDeviceActive
    } else {
        Kind::BtDevice
    };
    let mut row = line_detail(kind, bt_device_icon(d), d.name.clone(), detail);
    row.id = d.addr.clone();
    lines.push(row);
}

/// Rows of the Bluetooth popup: the adapter switch, paired devices, nearby
/// devices and the scan control. `None` means there is no adapter.
fn build_bluetooth_lines(state: Option<&BtState>, pending: Option<&PendingOp>) -> Vec<Line> {
    let Some(state) = state else {
        return vec![line(
            Kind::Dim,
            bluetooth::ICON_BT_OFF,
            "No Bluetooth adapter found (bluetoothctl)",
        )];
    };
    let mut lines = Vec::new();
    let icon = if !state.powered {
        bluetooth::ICON_BT_OFF
    } else if state.devices.iter().any(|d| d.connected) {
        bluetooth::ICON_BT_CONNECTED
    } else {
        bluetooth::ICON_BT
    };
    lines.push(line_detail(
        Kind::BluetoothHeader,
        icon,
        "Bluetooth",
        if state.powered { "On" } else { "Off" },
    ));
    if !state.powered {
        lines.push(line(Kind::Dim, "", "Bluetooth is off"));
        return lines;
    }
    let paired: Vec<&BtDevice> = state.devices.iter().filter(|d| d.paired).collect();
    let nearby: Vec<&BtDevice> = state.devices.iter().filter(|d| !d.paired).collect();
    if !paired.is_empty() {
        lines.push(line(Kind::Header, bluetooth::ICON_BT, "Paired devices"));
        for d in &paired {
            push_bt_device(&mut lines, d, pending);
        }
    }
    if !nearby.is_empty() {
        lines.push(line(Kind::Header, ICON_SEARCH, "Nearby devices"));
        for d in &nearby {
            push_bt_device(&mut lines, d, pending);
        }
    }
    if paired.is_empty() && nearby.is_empty() {
        lines.push(line(Kind::Dim, "", "No devices found"));
    }
    if state.discovering {
        lines.push(line(Kind::Dim, ICON_SEARCH, "Scanning for devices..."));
    } else {
        lines.push(line(Kind::Action, "", "Scan for devices"));
    }
    if !paired.is_empty() {
        lines.push(line(Kind::Dim, "", "Right-click a device to forget it"));
    }
    lines
}

fn stop_scan(scan: &mut Option<Child>) {
    if let Some(mut child) = scan.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// The Bluetooth popup. Unlike the other popups it stays open while devices
/// connect and pair, and rebuilds itself whenever the adapter state changes.
fn run_bluetooth(invocation: &CalendarInvocation) -> Result<()> {
    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let area = invocation
        .geometry
        .unwrap_or_else(|| Rect::new(0, 0, screen_w, screen_h));
    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX))?;
    let available_width = area.w.saturating_sub(EDGE_GAP.saturating_mul(2));
    let gc = conn.generate_id()?;
    conn.create_gc(gc, screen.root, &CreateGCAux::new())?;
    let map = keymap(&conn)?;

    let pending = bluetooth::Pending::default();
    let mut popup: Option<(Window, PopupSession<'_>)> = None;
    let mut scan: Option<Child> = None;
    let mut state = bluetooth::read_state();
    if state.as_ref().is_some_and(|s| s.powered) {
        // Look for devices as soon as the popup opens; the scan ends by itself.
        scan = bluetooth::start_scan().ok();
    }
    loop {
        let shown_pending = bluetooth::pending_op(&pending);
        let lines = build_bluetooth_lines(state.as_ref(), shown_pending.as_ref());
        let m = Metrics::new(&font, &lines, available_width);
        let (x, y) = popup_origin(
            area,
            invocation.bottom,
            invocation.anchor_center,
            &m,
            screen_w,
            screen_h,
        );
        // One window and one set of grabs live for the whole popup. A rebuild
        // only resizes and redraws it, so refreshing never blinks.
        let window = match popup {
            Some((window, _)) => {
                conn.configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(i32::from(x))
                        .y(i32::from(y))
                        .width(m.width.min(u32::from(u16::MAX)))
                        .height(m.height.min(u32::from(u16::MAX))),
                )?;
                window
            }
            None => {
                let window = open_popup_window(&conn, &screen, x, y, m.width, m.height)?;
                let session = PopupSession::acquire(
                    &conn,
                    window,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION,
                )?;
                popup = Some((window, session));
                window
            }
        };
        let watch = WorkspaceWatch::new(&conn, screen.root);
        let mut panel = Panel::default();
        let changed = || {
            (bluetooth::read_state(), bluetooth::pending_op(&pending))
                != (state.clone(), shown_pending.clone())
        };
        let action = popup_loop(
            &conn,
            gc,
            window,
            &font,
            &map,
            &m,
            PopupMode::Bluetooth,
            &lines,
            &[],
            None,
            &mut panel,
            screen.root_depth,
            watch,
            Some(&changed),
        );
        match action? {
            None => break,
            Some(PopupAction::BluetoothToggle(on)) => {
                stop_scan(&mut scan);
                match bluetooth::set_power(on) {
                    Ok(()) if on => scan = bluetooth::start_scan().ok(),
                    Ok(()) => {}
                    Err(err) => report_action_error("Bluetooth", err),
                }
            }
            Some(PopupAction::BluetoothScan) => {
                stop_scan(&mut scan);
                scan = bluetooth::start_scan().ok();
            }
            Some(PopupAction::BluetoothForget(addr)) => {
                if let Err(err) = bluetooth::forget(&addr) {
                    report_action_error("Forget device", err);
                }
            }
            Some(PopupAction::BluetoothDevice(addr)) => {
                let device = state
                    .as_ref()
                    .and_then(|s| s.devices.iter().find(|d| d.addr == addr))
                    .cloned();
                if let Some(device) = device {
                    // Connecting while a scan runs is unreliable on many
                    // adapters, so the scan stops first.
                    stop_scan(&mut scan);
                    if device.connected {
                        bluetooth::spawn_op(
                            &pending,
                            addr,
                            "Disconnecting...",
                            "Bluetooth disconnect",
                            bluetooth::disconnect,
                        );
                    } else if device.paired {
                        bluetooth::spawn_op(
                            &pending,
                            addr,
                            "Connecting...",
                            "Bluetooth connect",
                            bluetooth::connect,
                        );
                    } else {
                        bluetooth::spawn_op(
                            &pending,
                            addr,
                            "Pairing...",
                            "Bluetooth pairing",
                            bluetooth::pair_and_connect,
                        );
                    }
                }
            }
            Some(_) => {}
        }
        state = bluetooth::read_state();
    }
    stop_scan(&mut scan);
    if let Some((window, session)) = popup {
        drop(session);
        let _ = conn.destroy_window(window);
        let _ = conn.flush();
    }
    Ok(())
}

/// Parse `--network | --volume | --brightness | --system` followed by the
/// usual `[--geometry x,y,w,h] [--bottom] [--anchor-center N]`. `None` means the
/// arguments are not a status-popup invocation.
pub fn parse_cli(args: &[String]) -> Option<Result<(PopupMode, CalendarInvocation)>> {
    let mode = match args.first().map(String::as_str)? {
        "--network" => PopupMode::Network,
        "--volume" => PopupMode::Volume,
        "--brightness" => PopupMode::Brightness,
        "--system" => PopupMode::System,
        "--bluetooth" => PopupMode::Bluetooth,
        _ => return None,
    };
    Some(parse_args(&args[1..]).map(|invocation| (mode, invocation)))
}

pub fn run(mode: PopupMode, invocation: CalendarInvocation) -> Result<()> {
    exit_when_orphaned();
    if mode == PopupMode::Bluetooth {
        return run_bluetooth(&invocation);
    }
    let read_data = || {
        // Query only what this popup shows, concurrently. Every process has a
        // hard timeout, so a wedged NetworkManager or audio daemon cannot make the
        // popup appear frozen before its X window is even created.
        let want_network = mode == PopupMode::Network;
        let want_volume = mode == PopupMode::Volume;
        let want_brightness = mode == PopupMode::Brightness;
        let want_battery = mode == PopupMode::System;
        let (devices, wifi_enabled, mut aps, vol, mic, bright, battery, outputs) =
            thread::scope(|scope| {
                let devices_task = scope.spawn(move || {
                    if !want_network {
                        return None;
                    }
                    nmcli(&[
                        "-t",
                        "-f",
                        "DEVICE,TYPE,STATE,CONNECTION",
                        "device",
                        "status",
                    ])
                    .map(|text| parse_devices(&text))
                });
                let wifi_task = scope.spawn(move || {
                    if want_network {
                        read_wifi_enabled()
                    } else {
                        None
                    }
                });
                let aps_task = scope.spawn(move || {
                    if !want_network {
                        return Vec::new();
                    }
                    nmcli(&[
                        "-t",
                        "-f",
                        "IN-USE,SSID,SIGNAL,SECURITY",
                        "device",
                        "wifi",
                        "list",
                        "--rescan",
                        "no",
                    ])
                    .map(|text| parse_access_points(&text))
                    .unwrap_or_default()
                });
                let volume_task =
                    scope.spawn(move || if want_volume { read_volume() } else { None });
                let microphone_task =
                    scope.spawn(move || if want_volume { read_microphone() } else { None });
                let brightness_task = scope.spawn(move || {
                    if want_brightness {
                        read_brightness()
                    } else {
                        None
                    }
                });
                let battery_task =
                    scope.spawn(move || if want_battery { read_battery() } else { None });
                let outputs_task = scope.spawn(move || {
                    if want_volume {
                        read_outputs()
                    } else {
                        Vec::new()
                    }
                });

                (
                    devices_task.join().ok().flatten(),
                    wifi_task.join().ok().flatten(),
                    aps_task.join().unwrap_or_default(),
                    volume_task.join().ok().flatten(),
                    microphone_task.join().ok().flatten(),
                    brightness_task.join().ok().flatten(),
                    battery_task.join().ok().flatten(),
                    outputs_task.join().unwrap_or_default(),
                )
            });
        if wifi_enabled == Some(false) {
            aps.clear();
        }
        let panel = Panel {
            vol,
            mic,
            bright,
            battery,
            wifi_enabled,
        };
        (devices, aps, panel, outputs)
    };
    let (mut devices, mut aps, mut panel, mut outputs) = read_data();
    if mode == PopupMode::Network && panel.wifi_enabled == Some(true) {
        start_wifi_rescan();
    }
    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let area = invocation
        .geometry
        .unwrap_or_else(|| Rect::new(0, 0, screen_w, screen_h));

    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX))?;
    let mut lines = build_popup(mode, devices.as_deref(), &aps, panel, &outputs);
    let available_width = area.w.saturating_sub(EDGE_GAP.saturating_mul(2));
    let mut m = Metrics::new(&font, &lines, available_width);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );

    let gc = conn.generate_id()?;
    conn.create_gc(gc, screen.root, &CreateGCAux::new())?;

    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        m.width.min(u32::from(u16::MAX)) as u16,
        m.height.min(u32::from(u16::MAX)) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON1_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        NET_WM_CLASS.len() as u32,
        NET_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        NET_TITLE.len() as u32,
        NET_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;

    let map = keymap(&conn)?;
    let session = PopupSession::acquire(
        &conn,
        window,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION,
    )?;
    let result = loop {
        let watch = WorkspaceWatch::new(&conn, screen.root);
        // Networks appear while the popup is open: poll, and redraw in place
        // only when the rows would actually change.
        let changed = || {
            let (d, a, p, o) = read_data();
            build_popup(mode, d.as_deref(), &a, p, &o) != lines
        };
        let outcome = popup_loop(
            &conn,
            gc,
            window,
            &font,
            &map,
            &m,
            mode,
            &lines,
            &aps,
            devices.as_deref(),
            &mut panel,
            screen.root_depth,
            watch,
            (mode == PopupMode::Network).then_some(&changed as &dyn Fn() -> bool),
        );
        // Flipping the Wi-Fi switch keeps the popup: apply it, re-read the
        // state, then resize and redraw the same window (no close and reopen).
        let toggled = match &outcome {
            Ok(Some(PopupAction::ToggleWifi(enabled))) => Some(*enabled),
            _ => None,
        };
        if toggled.is_some() || matches!(&outcome, Ok(Some(PopupAction::Refresh))) {
            if let Some(enabled) = toggled {
                if let Err(err) = run_wifi_toggle(enabled) {
                    report_action_error("Wi-Fi", err);
                }
                if enabled {
                    start_wifi_rescan();
                    thread::sleep(WIFI_TOGGLE_SETTLE);
                }
            }
            (devices, aps, panel, outputs) = read_data();
            lines = build_popup(mode, devices.as_deref(), &aps, panel, &outputs);
            m = Metrics::new(&font, &lines, available_width);
            let (x, y) = popup_origin(
                area,
                invocation.bottom,
                invocation.anchor_center,
                &m,
                screen_w,
                screen_h,
            );
            conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(i32::from(x))
                    .y(i32::from(y))
                    .width(m.width.min(u32::from(u16::MAX)))
                    .height(m.height.min(u32::from(u16::MAX))),
            )?;
            continue;
        }
        break outcome;
    };
    // Release the grabs before running the chosen action.
    drop(session);

    match result? {
        Some(PopupAction::EditConnections) => {
            if let Err(err) = Command::new(EDITOR)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                report_action_error(
                    "Edit connections",
                    anyhow!("could not start {EDITOR}: {err}"),
                );
            }
        }
        Some(PopupAction::ConnectWifi(ssid)) => {
            // Close the network popup first; a password prompt replaces it.
            let _ = conn.destroy_window(window);
            let _ = conn.flush();
            match try_wifi_connect(&ssid) {
                Ok(true) => {}
                Ok(false) => {
                    let secured = aps.iter().any(|ap| {
                        ap.ssid == ssid && !(ap.security.is_empty() || ap.security == "--")
                    });
                    if secured {
                        match prompt_wifi_password(
                            &conn,
                            &screen,
                            gc,
                            &font,
                            &map,
                            area,
                            &invocation,
                            &ssid,
                        ) {
                            Ok(Some(password)) => {
                                if let Err(err) = connect_with_password(&ssid, &password) {
                                    report_action_error("Connect to Wi-Fi", err);
                                }
                            }
                            Ok(None) => {}
                            Err(err) => report_action_error("Connect to Wi-Fi", err),
                        }
                    } else {
                        report_action_error(
                            "Connect to Wi-Fi",
                            anyhow!("could not connect to {ssid}"),
                        );
                    }
                }
                Err(err) => report_action_error("Connect to Wi-Fi", err),
            }
        }
        Some(PopupAction::DisconnectWifi { device, ssid }) => {
            if let Err(err) = run_wifi_disconnect(device.as_deref(), &ssid) {
                report_action_error("Disconnect Wi-Fi", err);
            }
        }
        Some(PopupAction::Power(action)) => {
            if let Err(err) = run_power(action) {
                report_action_error(action.label(), err);
            }
        }
        Some(PopupAction::SetOutput(id)) => {
            if let Err(err) = run_set_output(&id) {
                report_action_error("Audio output", err);
            }
        }
        // Bluetooth actions are handled by `run_bluetooth`, never by this popup.
        Some(
            PopupAction::BluetoothToggle(_)
            | PopupAction::BluetoothScan
            | PopupAction::BluetoothDevice(_)
            | PopupAction::BluetoothForget(_)
            | PopupAction::Refresh
            | PopupAction::ToggleWifi(_),
        )
        | None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, kind: &str, state: &str, conn: &str) -> Device {
        Device {
            name: name.into(),
            kind: kind.into(),
            state: state.into(),
            connection: conn.into(),
        }
    }

    #[test]
    fn command_output_capture_rejects_oversized_responses() {
        let mut command = Command::new("head");
        command.args(["-c", "262145", "/dev/zero"]);
        let error = output_with_timeout(&mut command, Duration::from_secs(2))
            .expect_err("oversized command output must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn wifi_radio_state_parser_handles_nmcli_values() {
        assert_eq!(parse_wifi_radio_state("enabled\n"), Some(true));
        assert_eq!(parse_wifi_radio_state("disabled"), Some(false));
        assert_eq!(parse_wifi_radio_state("yes"), Some(true));
        assert_eq!(parse_wifi_radio_state("unknown"), None);
    }

    #[test]
    fn wifi_interface_prefers_connected_device() {
        let devices = [
            dev("wlan0", "wifi", "disconnected", "--"),
            dev("wlp2s0", "wifi", "connected", "Home"),
        ];
        assert_eq!(wifi_interface(Some(&devices)), Some("wlp2s0"));
        assert_eq!(wifi_interface(Some(&devices[..1])), Some("wlan0"));
        assert_eq!(wifi_interface(None), None);
    }

    #[test]
    fn clicking_available_and_active_wifi_rows_routes_connect_and_disconnect() {
        let devices = [dev("wlan0", "wifi", "connected", "Home")];
        let aps = [
            AccessPoint {
                in_use: true,
                ssid: "Home".into(),
                signal: 80,
                security: "WPA2".into(),
            },
            AccessPoint {
                in_use: false,
                ssid: "Cafe".into(),
                signal: 60,
                security: "WPA2".into(),
            },
        ];
        let lines = build_lines(Some(&devices), &aps, Panel::default());
        let active = lines.iter().find(|line| line.text == "Home").unwrap();
        let available = lines.iter().find(|line| line.text == "Cafe").unwrap();
        assert_eq!(
            wifi_action_for_row(active, &aps, Some(&devices)),
            Some(PopupAction::DisconnectWifi {
                device: Some("wlan0".into()),
                ssid: "Home".into(),
            })
        );
        assert_eq!(
            wifi_action_for_row(available, &aps, Some(&devices)),
            Some(PopupAction::ConnectWifi("Cafe".into()))
        );
        assert_eq!(wifi_action_for_row(&lines[0], &aps, Some(&devices)), None);
    }

    #[test]
    fn wifi_header_exposes_a_toggle_and_access_points_are_clickable_rows() {
        let aps = [AccessPoint {
            in_use: false,
            ssid: "Cafe".into(),
            signal: 65,
            security: "WPA2".into(),
        }];
        let lines = build_lines(
            Some(&[]),
            &aps,
            Panel {
                wifi_enabled: Some(true),
                ..Panel::default()
            },
        );
        assert!(lines.iter().any(|line| {
            line.kind == Kind::WifiHeader
                && line.detail == "On \u{b7} 1 network \u{b7} click to disable"
                && line.icon == ICON_WIFI
        }));
        assert!(lines.iter().any(|line| {
            line.kind == Kind::WifiAccessPoint
                && line.text == "Cafe"
                && line.detail == "Connect \u{b7} 65%"
        }));

        let disabled = build_lines(
            Some(&[]),
            &[],
            Panel {
                wifi_enabled: Some(false),
                ..Panel::default()
            },
        );
        assert!(disabled.iter().any(|line| {
            line.kind == Kind::WifiHeader && line.detail == "Off \u{b7} click to enable"
        }));
        assert!(disabled.iter().any(|line| line.text == "Wi-Fi is disabled"));
    }

    #[test]
    fn terse_fields_honour_escapes() {
        assert_eq!(split_terse("a:b:c"), ["a", "b", "c"]);
        assert_eq!(
            split_terse(r"wlan0:wifi:connected:My\:Net"),
            ["wlan0", "wifi", "connected", "My:Net"]
        );
        assert_eq!(split_terse(r"x\\y:z"), [r"x\y", "z"]);
        assert_eq!(split_terse("a::"), ["a", "", ""]);
        assert_eq!(split_terse(""), [""]);
    }

    #[test]
    fn devices_skip_loopback_and_p2p() {
        let text = "wlan0:wifi:connected:Home\nlo:loopback:unmanaged:--\np2p-dev-wlan0:wifi-p2p:disconnected:--\neth0:ethernet:unavailable:--\n";
        let devices = parse_devices(text);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0], dev("wlan0", "wifi", "connected", "Home"));
        assert_eq!(devices[1].state, "unavailable");
    }

    #[test]
    fn summary_prefers_wifi_then_wired_then_connecting() {
        let wifi = dev("wlan0", "wifi", "connected", "Home");
        let eth = dev("eth0", "ethernet", "connected", "Wired connection 1");
        assert_eq!(summarize(&[eth.clone(), wifi]), ICON_WIFI);
        assert_eq!(summarize(&[eth]), ICON_WIRED);
        let connecting = dev(
            "wlan0",
            "wifi",
            "connecting (getting IP configuration)",
            "Home",
        );
        assert_eq!(summarize(&[connecting]), ICON_CONNECTING);
        assert_eq!(
            summarize(&[dev("wlan0", "wifi", "disconnected", "--")]),
            ICON_OFFLINE
        );
        assert_eq!(summarize(&[]), ICON_OFFLINE);
        assert_eq!(
            summarize(&[dev("docker0", "bridge", "connected", "docker0")]),
            ICON_OFFLINE
        );
    }

    #[test]
    fn icons_are_distinct_single_glyphs() {
        let icons = [
            ICON_WIFI,
            ICON_WIRED,
            ICON_CONNECTING,
            ICON_OFFLINE,
            ICON_VOL_OFF,
            ICON_VOL_LOW,
            ICON_VOL_MID,
            ICON_VOL_HIGH,
            ICON_MIC,
            ICON_MIC_OFF,
            BATTERY_FULL,
            BATTERY_CHARGING_FULL,
            ICON_BRIGHT,
            ICON_POWER,
        ];
        for (i, a) in icons.iter().enumerate() {
            assert_eq!(a.chars().count(), 1);
            for b in &icons[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn parses_pactl_volume_and_mute() {
        let vol = "Volume: front-left: 27525 /  42% / -22.36 dB,   front-right: 27525 /  42% / -22.36 dB\n";
        assert_eq!(
            parse_volume(vol, "Mute: no\n"),
            Some(Volume {
                percent: 42,
                muted: false
            })
        );
        assert_eq!(parse_volume(vol, "Mute: yes").map(|v| v.muted), Some(true));
        assert_eq!(parse_volume("", "Mute: no"), None);
    }

    #[test]
    fn volume_icon_follows_level_and_mute() {
        let v = |percent, muted| Volume { percent, muted };
        assert_eq!(volume_icon(v(80, true)), ICON_VOL_OFF);
        assert_eq!(volume_icon(v(0, false)), ICON_VOL_OFF);
        assert_eq!(volume_icon(v(20, false)), ICON_VOL_LOW);
        assert_eq!(volume_icon(v(50, false)), ICON_VOL_MID);
        assert_eq!(volume_icon(v(90, false)), ICON_VOL_HIGH);
    }

    #[test]
    fn parses_sysfs_battery() {
        assert_eq!(
            parse_battery("87\n", "Discharging\n"),
            Some(Battery {
                percent: 87,
                charging: false,
                state: "Discharging",
                time_to_empty: None,
                time_to_full: None,
            })
        );
        assert_eq!(
            parse_battery("5", "weird").map(|b| b.state),
            Some("Unknown")
        );
        assert_eq!(parse_battery("100", "Full").map(|b| b.charging), Some(true));
        assert_eq!(
            parse_battery("55", "Charging").map(|b| b.charging),
            Some(true)
        );
        assert_eq!(parse_battery("x", "Charging"), None);
    }

    #[test]
    fn battery_estimates_are_parsed_and_formatted_for_each_state() {
        let with_times = |charging, state, empty, full| Battery {
            percent: 50,
            charging,
            state,
            time_to_empty: empty,
            time_to_full: full,
        };
        assert_eq!(
            battery_estimate(with_times(false, "Discharging", Some(5039), Some(1000))),
            "~1h 24m until empty"
        );
        assert_eq!(
            battery_estimate(with_times(true, "Charging", Some(1000), Some(42))),
            "~1m until full"
        );
        assert_eq!(
            battery_estimate(with_times(false, "Not charging", None, None)),
            "Estimate unavailable"
        );
        assert_eq!(
            battery_estimate(with_times(true, "Full", None, Some(30))),
            "Fully charged"
        );
        assert_eq!(
            parse_battery_with_estimates("40", "Discharging", Some(600), None),
            Some(Battery {
                percent: 40,
                charging: false,
                state: "Discharging",
                time_to_empty: Some(600),
                time_to_full: None,
            })
        );
    }

    #[test]
    fn battery_estimates_are_derived_from_charge_or_energy_counters() {
        // 5 Wh at 10 W lasts 30 minutes; charging the missing 5 Wh also takes
        // 30 minutes. Negative current is a valid discharge direction.
        assert_eq!(
            battery_estimates_from_counters(
                Some(5_000_000),
                Some(10_000_000),
                Some(-10_000_000),
                false
            ),
            (Some(1800), None)
        );
        assert_eq!(
            battery_estimates_from_counters(
                Some(5_000_000),
                Some(10_000_000),
                Some(10_000_000),
                true
            ),
            (None, Some(1800))
        );
        assert_eq!(
            battery_estimates_from_counters(Some(5), Some(10), Some(0), false),
            (None, None)
        );
        assert_eq!(
            battery_estimates_from_counters(None, Some(10), Some(5), false),
            (None, None)
        );
    }

    #[test]
    fn battery_icon_follows_level_and_charging() {
        let b = |percent, charging| Battery {
            percent,
            charging,
            state: "",
            time_to_empty: None,
            time_to_full: None,
        };
        assert_eq!(battery_icon(b(5, false)), BATTERY_LEVELS[0]);
        assert_eq!(battery_icon(b(55, false)), BATTERY_LEVELS[5]);
        assert_eq!(battery_icon(b(99, false)), BATTERY_LEVELS[9]);
        assert_eq!(battery_icon(b(100, false)), BATTERY_FULL);
        assert_eq!(battery_icon(b(40, true)), BATTERY_CHARGING[4]);
        assert_eq!(battery_icon(b(100, true)), BATTERY_CHARGING_FULL);
    }

    #[test]
    fn popup_has_a_battery_row_only_with_a_battery() {
        let battery = Some(Battery {
            percent: 50,
            charging: false,
            state: "Discharging",
            time_to_empty: None,
            time_to_full: None,
        });
        let with = build_lines(
            None,
            &[],
            Panel {
                battery,
                ..Panel::default()
            },
        );
        assert!(with.iter().any(|l| l.kind == Kind::BatteryBar));
        assert!(with
            .iter()
            .any(|l| { l.kind == Kind::BatteryEstimate && l.text == "Estimate unavailable" }));
        assert!(with
            .iter()
            .any(|l| l.text == "Battery" && l.detail == "50% \u{b7} Discharging"));
        let without = build_lines(None, &[], Panel::default());
        assert!(!without.iter().any(|l| l.kind == Kind::BatteryBar));
    }

    #[test]
    fn slider_maps_x_to_percent_and_clamps() {
        assert_eq!(slider_percent(44, 44, 272), 0);
        assert_eq!(slider_percent(272, 44, 272), 100);
        assert_eq!(slider_percent(158, 44, 272), 50);
        assert_eq!(slider_percent(0, 44, 272), 0);
        assert_eq!(slider_percent(999, 44, 272), 100);
        assert_eq!(slider_percent(5, 10, 10), 0);
    }

    #[test]
    fn popup_has_a_slider_row_only_with_volume() {
        let vol = Some(Volume {
            percent: 30,
            muted: false,
        });
        let with = build_lines(
            None,
            &[],
            Panel {
                vol,
                ..Panel::default()
            },
        );
        assert!(with.iter().any(|l| l.kind == Kind::VolumeSlider));
        assert!(with
            .iter()
            .any(|l| l.kind == Kind::VolumeHeader && l.detail == "30%"));
        let without = build_lines(None, &[], Panel::default());
        assert!(!without.iter().any(|l| l.kind == Kind::VolumeSlider));
    }

    #[test]
    fn header_percentages_follow_live_panel_state() {
        let volume_line = line_detail(
            Kind::VolumeHeader,
            volume_icon(Volume {
                percent: 30,
                muted: false,
            }),
            "Volume",
            volume_detail(Volume {
                percent: 30,
                muted: false,
            }),
        );
        let panel = Panel {
            vol: Some(Volume {
                percent: 65,
                muted: true,
            }),
            mic: Some(Volume {
                percent: 20,
                muted: true,
            }),
            bright: Some(45),
            battery: Some(Battery {
                percent: 78,
                charging: false,
                state: "Discharging",
                time_to_empty: None,
                time_to_full: None,
            }),
            ..Panel::default()
        };
        assert_eq!(live_detail(&volume_line, &panel), "65% \u{b7} Muted");
        assert_eq!(live_icon(&volume_line, &panel), ICON_VOL_OFF);

        let microphone_line = line_detail(
            Kind::MicrophoneHeader,
            microphone_icon(Volume {
                percent: 90,
                muted: false,
            }),
            "Microphone",
            microphone_detail(Volume {
                percent: 90,
                muted: false,
            }),
        );
        assert_eq!(live_detail(&microphone_line, &panel), "20% \u{b7} Muted");
        assert_eq!(live_icon(&microphone_line, &panel), ICON_MIC_OFF);

        let battery_line = line_detail(
            Kind::BatteryHeader,
            BATTERY_FULL,
            "Battery",
            battery_detail(Battery {
                percent: 100,
                charging: true,
                state: "Full",
                time_to_empty: None,
                time_to_full: None,
            }),
        );
        assert_eq!(live_detail(&battery_line, &panel), "78% \u{b7} Discharging");
        assert_eq!(live_icon(&battery_line, &panel), BATTERY_LEVELS[7]);

        let estimate_line = line(Kind::BatteryEstimate, "", "Estimate unavailable");
        let live_panel = Panel {
            battery: Some(Battery {
                percent: 78,
                charging: false,
                state: "Discharging",
                time_to_empty: Some(1800),
                time_to_full: None,
            }),
            ..panel
        };
        assert_eq!(live_text(&estimate_line, &live_panel), "~30m until empty");
        assert_eq!(reserved_text(&estimate_line), BATTERY_ESTIMATE_RESERVED);

        let brightness_line = line_detail(
            Kind::BrightnessHeader,
            ICON_BRIGHT,
            "Brightness",
            brightness_detail(30),
        );
        assert_eq!(live_detail(&brightness_line, &panel), "45%");
        assert_eq!(reserved_detail(&volume_line), "100% \u{b7} Muted");
        assert_eq!(reserved_detail(&microphone_line), "100% \u{b7} Muted");
        assert_eq!(reserved_detail(&battery_line), "100% \u{b7} Not charging");
        assert_eq!(reserved_detail(&brightness_line), "100%");
    }

    #[test]
    fn microphone_icon_and_detail_follow_input_level() {
        let mic = |percent, muted| Volume { percent, muted };
        assert_eq!(microphone_icon(mic(80, false)), ICON_MIC);
        assert_eq!(microphone_icon(mic(80, true)), ICON_MIC_OFF);
        assert_eq!(microphone_icon(mic(0, false)), ICON_MIC_OFF);
        assert_eq!(microphone_detail(mic(35, false)), "35%");
        assert_eq!(microphone_detail(mic(35, true)), "35% \u{b7} Muted");
    }

    #[test]
    fn muted_volume_detail_keeps_the_percentage_visible() {
        assert_eq!(
            volume_detail(Volume {
                percent: 40,
                muted: true,
            }),
            "40% \u{b7} Muted"
        );
        assert_eq!(
            volume_detail(Volume {
                percent: 40,
                muted: false,
            }),
            "40%"
        );
    }

    #[test]
    fn parses_brightnessctl_machine_output() {
        assert_eq!(
            parse_brightness("intel_backlight,backlight,26880,70%,38400\n"),
            Some(70)
        );
        assert_eq!(parse_brightness(""), None);
        assert_eq!(parse_brightness("a,b,c"), None);
    }

    #[test]
    fn popup_has_a_brightness_section_only_with_a_backlight() {
        let with = build_lines(
            None,
            &[],
            Panel {
                bright: Some(70),
                ..Panel::default()
            },
        );
        assert!(with
            .iter()
            .any(|l| l.kind == Kind::BrightnessHeader && l.detail == "70%"));
        assert!(with.iter().any(|l| l.kind == Kind::BrightnessSlider));
        let without = build_lines(None, &[], Panel::default());
        assert!(!without.iter().any(|l| l.kind == Kind::BrightnessSlider));
    }

    #[test]
    fn volume_and_brightness_tracks_and_handles_share_one_pixel_lift() {
        let row_mid = 40;
        assert_eq!(track_center(Kind::VolumeSlider, row_mid), 39);
        assert_eq!(track_center(Kind::MicrophoneSlider, row_mid), 39);
        assert_eq!(track_center(Kind::BrightnessSlider, row_mid), 39);
        assert_eq!(track_center(Kind::BatteryBar, row_mid), row_mid);
        assert_eq!(track_center(Kind::Header, row_mid), row_mid);
        assert_eq!(track_center(Kind::VolumeSlider, 0), -1);
    }

    #[test]
    fn popup_icons_share_one_twelve_pixel_size() {
        assert_eq!(POPUP_ICON_SIZE, 12);
    }

    #[test]
    fn all_popup_slider_tracks_are_four_pixels_thick() {
        assert_eq!(TRACK_THICKNESS, 4);
        let (w, h) = (24, 11);
        let mid = 5;
        let track_top = mid - (TRACK_THICKNESS / 2) as i32;
        let track_rows: Vec<u32> = (track_top..track_top + TRACK_THICKNESS as i32)
            .map(|y| y as u32)
            .collect();
        let mut interactive = vec![0; (w * h) as usize];
        draw_track(
            &mut interactive,
            w,
            h,
            (2, 21),
            mid,
            50,
            0x11_1111,
            0x22_2222,
            Some(0x33_3333),
        );

        // At 50%, the handle is a 1px-wide vertical marker at x=11. Its
        // 11px height is centred on `mid`, the same centreline the 4px
        // track is anchored to, so every track row stays under the handle.
        for y in 0..h {
            for x in 0..w {
                let is_handle = x == 11 && (0..=10).contains(&y);
                let is_track = track_rows.contains(&y) && (2..21).contains(&x);
                if is_handle {
                    assert_eq!(interactive[(y * w + x) as usize], 0x33_3333);
                } else if is_track {
                    let expected = if x < 11 { 0x11_1111 } else { 0x22_2222 };
                    assert_eq!(interactive[(y * w + x) as usize], expected);
                } else {
                    assert_eq!(interactive[(y * w + x) as usize], 0);
                }
            }
        }
        assert_eq!(SLIDER_HANDLE_WIDTH, 1);
        assert_eq!(SLIDER_HANDLE_HEIGHT, 11);
        for y in track_rows.clone() {
            assert!(interactive[(y * w + 2) as usize..(y * w + 21) as usize]
                .iter()
                .all(|pixel| *pixel != 0));
        }

        // The battery uses the same four-pixel track without an interactive
        // handle, preserving its read-only appearance.
        let mut battery = vec![0; (w * h) as usize];
        draw_track(
            &mut battery,
            w,
            h,
            (2, 21),
            mid,
            75,
            0x44_4444,
            0x55_5555,
            None,
        );
        for y in 0..h {
            for x in 0..w {
                if !track_rows.contains(&y) {
                    assert_eq!(battery[(y * w + x) as usize], 0);
                }
            }
        }
        for y in track_rows {
            assert_eq!(battery[(y * w + 2) as usize], 0x44_4444);
            assert_eq!(battery[(y * w + 20) as usize], 0x55_5555);
        }
    }

    #[test]
    fn sliders_map_rows_to_targets() {
        assert_eq!(slider_target(Kind::VolumeHeader), Some(Target::Volume));
        assert_eq!(slider_target(Kind::VolumeSlider), Some(Target::Volume));
        assert_eq!(
            slider_target(Kind::MicrophoneHeader),
            Some(Target::Microphone)
        );
        assert_eq!(
            slider_target(Kind::MicrophoneSlider),
            Some(Target::Microphone)
        );
        assert_eq!(
            slider_target(Kind::BrightnessSlider),
            Some(Target::Brightness)
        );
        assert_eq!(slider_target(Kind::Header), None);
        assert_eq!(slider_target(Kind::BatteryBar), None);
        assert_eq!(slider_target(Kind::BatteryEstimate), None);
    }

    #[test]
    fn truncation_marks_cut_text() {
        assert_eq!(truncate("short", 16), "short");
        assert_eq!(
            truncate("A very long network name indeed", 16),
            "A very long n..."
        );
        assert_eq!(truncate("abcdef", 3), "...");
    }

    #[test]
    fn access_points_are_deduplicated_and_sorted() {
        let text = " :Cafe:40:WPA2\n*:Home:70:WPA2\n :Home:90:WPA2\n :Strong:95:--\n :: 50:WPA2\n";
        let aps = parse_access_points(text);
        let names: Vec<&str> = aps.iter().map(|a| a.ssid.as_str()).collect();
        assert_eq!(names, ["Home", "Strong", "Cafe"]);
        assert!(aps[0].in_use);
        assert_eq!(aps[0].signal, 70);
    }

    #[test]
    fn access_point_list_is_capped() {
        let text: String = (0..20).map(|i| format!(" :net{i}:{i}:WPA2\n")).collect();
        assert_eq!(parse_access_points(&text).len(), MAX_APS);
    }

    #[test]
    fn popup_text_covers_all_states() {
        let lines = build_lines(None, &[], Panel::default());
        assert_eq!(lines.first().map(|l| l.kind), Some(Kind::Header));
        assert!(lines.iter().any(|l| l.text.contains("not available")));
        assert_eq!(lines.last().map(|l| l.kind), Some(Kind::PowerButtons));
        assert!(lines
            .iter()
            .any(|l| l.kind == Kind::PowerHeader && l.text == "Power"));

        let devices = [dev("wlan0", "wifi", "connected", "Home")];
        let aps = [AccessPoint {
            in_use: true,
            ssid: "Home".into(),
            signal: 70,
            security: "WPA2".into(),
        }];
        let lines = build_lines(Some(&devices), &aps, Panel::default());
        assert!(lines.iter().any(|l| l.text == "wlan0 \u{b7} Home"));
        assert!(lines
            .iter()
            .any(|l| l.kind == Kind::WifiHeader && l.icon == ICON_WIFI && l.text == "Wi-Fi"));
        assert!(lines.iter().any(|l| {
            l.kind == Kind::Active
                && l.icon == ICON_CHECK
                && l.text == "Home"
                && l.detail == "Disconnect \u{b7} 70%"
        }));
        let open = [AccessPoint {
            in_use: false,
            ssid: "Cafe".into(),
            signal: 40,
            security: "--".into(),
        }];
        let lines = build_lines(Some(&devices), &open, Panel::default());
        assert!(lines.iter().any(|l| l.kind == Kind::WifiAccessPoint
            && l.icon == ICON_UNLOCK
            && l.text == "Cafe"
            && l.detail == "Connect \u{b7} 40%"));
        let locked = [AccessPoint {
            in_use: false,
            ssid: "Lab".into(),
            signal: 40,
            security: "WPA2".into(),
        }];
        assert!(build_lines(Some(&devices), &locked, Panel::default())
            .iter()
            .any(|l| l.kind == Kind::WifiAccessPoint && l.icon == ICON_LOCK));
    }

    #[test]
    fn wifi_section_is_kept_below_network_when_scan_is_empty() {
        let lines = build_lines(Some(&[]), &[], Panel::default());
        let network = lines
            .iter()
            .position(|l| l.kind == Kind::Header && l.text == "Network")
            .unwrap();
        let wifi = lines
            .iter()
            .position(|l| l.kind == Kind::WifiHeader && l.text == "Wi-Fi")
            .unwrap();
        let empty = lines
            .iter()
            .position(|l| l.text == "No Wi-Fi networks found")
            .unwrap();
        let options = lines
            .iter()
            .position(|l| l.kind == Kind::Header && l.text == "Options")
            .unwrap();
        assert!(network < wifi && wifi < empty && empty < options);
    }

    #[test]
    fn power_actions_have_distinct_labels_and_icons() {
        let mut labels = Vec::new();
        for action in Power::ALL {
            assert!(!labels.contains(&action.label()));
            labels.push(action.label());
            assert_eq!(action.icon().chars().count(), 1);
        }
        assert!(!Power::Lock.destructive());
        assert!(Power::Logout.destructive());
        assert!(Power::Reboot.destructive());
        assert!(Power::Shutdown.destructive());
    }

    #[test]
    fn power_actions_follow_the_network_and_wifi_sections() {
        let devices = [dev("wlan0", "wifi", "connected", "Home")];
        let aps = [AccessPoint {
            in_use: true,
            ssid: "Home".into(),
            signal: 70,
            security: "WPA2".into(),
        }];
        let lines = build_lines(Some(&devices), &aps, Panel::default());
        let network = lines
            .iter()
            .position(|l| l.kind == Kind::Header && l.text == "Network")
            .unwrap();
        let wifi = lines
            .iter()
            .position(|l| l.kind == Kind::WifiHeader && l.text == "Wi-Fi")
            .unwrap();
        let options = lines
            .iter()
            .position(|l| l.kind == Kind::Header && l.text == "Options")
            .unwrap();
        let edit = lines.iter().position(|l| l.kind == Kind::Action).unwrap();
        let power = lines
            .iter()
            .position(|l| l.kind == Kind::PowerHeader)
            .unwrap();
        let buttons = lines
            .iter()
            .position(|l| l.kind == Kind::PowerButtons)
            .unwrap();
        assert!(
            network < wifi && wifi < options && options < edit && edit < power && power < buttons
        );
        assert_eq!(lines[buttons].text, "");
    }

    #[test]
    fn power_buttons_are_hit_tested_in_a_two_by_two_grid() {
        let m = Metrics {
            width: 320,
            height: 120,
            rows: vec![RowSpan {
                top: PAD_Y,
                height: 88,
            }],
        };
        assert_eq!(power_action_at(&m, 0, 20, 30, 13), Some(Power::Lock));
        assert_eq!(power_action_at(&m, 0, 170, 30, 13), Some(Power::Logout));
        assert_eq!(power_action_at(&m, 0, 20, 75, 13), Some(Power::Reboot));
        assert_eq!(power_action_at(&m, 0, 170, 75, 13), Some(Power::Shutdown));
        assert_eq!(power_action_at(&m, 0, 160, 30, 13), None);

        // Both taller buttons fit inside their row with matching top/bottom inset.
        let (_, first_y, _, first_h) = power_button_rect(&m, 0, 0, 13).unwrap();
        let (_, last_y, _, last_h) = power_button_rect(&m, 0, 2, 13).unwrap();
        assert_eq!(first_y, (PAD_Y + POWER_BUTTON_VERTICAL_INSET) as i32);
        assert_eq!(last_y, first_y + first_h as i32 + POWER_BUTTON_GAP as i32);
        assert!(last_y + last_h as i32 <= (PAD_Y + 88) as i32);
    }

    #[test]
    fn click_rows_and_bounds() {
        let m = Metrics {
            width: 320,
            height: 200,
            rows: vec![
                RowSpan {
                    top: PAD_Y,
                    height: 24,
                },
                RowSpan {
                    top: PAD_Y + 24,
                    height: 24,
                },
            ],
        };
        assert_eq!(m.row_at(PAD_Y as i32 - 1), None);
        assert_eq!(m.row_at(PAD_Y as i32), Some(0));
        assert_eq!(m.row_at(PAD_Y as i32 + 23), Some(0));
        assert_eq!(m.row_at(PAD_Y as i32 + 24), Some(1));
        assert_eq!(m.row_at(PAD_Y as i32 + 48), None);
        assert!(m.contains(0, 0) && !m.contains(320, 10) && !m.contains(10, -1));
    }

    #[test]
    fn section_gaps_and_track_rows_add_vertical_space() {
        let lines = vec![
            line(Kind::VolumeHeader, "", "Volume"),
            line(Kind::VolumeSlider, "", ""),
            line(Kind::Header, "", "Network"),
            line(Kind::Normal, "", "wlan0"),
            line(Kind::Action, "", "Edit connections"),
        ];
        let font = match FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX)) {
            Ok(font) => font,
            Err(_) => return,
        };
        let m = Metrics::new(&font, &lines, MAX_WIDTH);
        assert_eq!(m.rows.len(), lines.len());
        // The first section starts at the outer padding and regular rows include
        // the expanded top/bottom text padding.
        assert_eq!(m.rows[0].top, PAD_Y);
        assert_eq!(m.rows[0].height, font.height + ROW_VERTICAL_PADDING * 2);
        // The slider is taller than a plain text row.
        assert!(m.rows[1].height > m.rows[0].height);
        // The Network header is pushed down by a full section gap.
        assert_eq!(
            m.rows[2].top,
            m.rows[1].top + m.rows[1].height + SECTION_GAP
        );
        // Gaps between sections are not clickable rows.
        assert_eq!(m.row_at(m.rows[2].top as i32 - 1), None);
        // The Edit connections action gets its own button-like row height.
        let action = m.rows.last().expect("action row");
        assert!(action.height > font.height + 8);
        // The popup ends with the outer padding.
        assert_eq!(m.height, action.top + action.height + PAD_Y);
    }

    #[test]
    fn states_are_shortened_to_their_first_word() {
        assert_eq!(short_state("connected (externally)"), "connected");
        assert_eq!(
            short_state("connecting (getting IP configuration)"),
            "connecting"
        );
        assert_eq!(short_state("unavailable"), "unavailable");
    }

    #[test]
    fn popup_width_tracks_content_and_respects_available_screen_width() {
        let font = match FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX)) {
            Ok(font) => font,
            Err(_) => return,
        };
        let short = vec![line(Kind::Header, ICON_GLOBE, "Network")];
        let long = vec![line(
            Kind::Normal,
            "",
            "A very long saved wireless network name that needs more room",
        )];
        let compact = Metrics::new(&font, &short, MAX_WIDTH);
        let wider = Metrics::new(&font, &long, MAX_WIDTH);
        let constrained = Metrics::new(&font, &long, 300);
        assert!(wider.width > compact.width);
        assert_eq!(constrained.width, 300);
        assert!(compact.width >= MIN_WIDTH && compact.width <= MAX_WIDTH);
    }

    #[test]
    fn popup_hangs_below_the_icon_and_stays_on_screen() {
        let m = Metrics {
            width: 320,
            height: 200,
            rows: Vec::new(),
        };
        let area = Rect::new(0, 30, 1920, 1050);
        // Centred on the icon's centre, just under the bar.
        assert_eq!(
            popup_origin(area, false, Some(960), &m, 1920, 1080),
            (800, 34)
        );
        // An odd width rounds the half down, so the icon stays within 1 px of
        // the popup's middle.
        let odd = Metrics {
            width: 321,
            height: 200,
            rows: Vec::new(),
        };
        assert_eq!(
            popup_origin(area, false, Some(960), &odd, 1920, 1080).0,
            800
        );
        // No anchor: left end of the bar.
        assert_eq!(popup_origin(area, false, None, &m, 1920, 1080), (4, 34));
        // Bottom bar: above it.
        assert_eq!(
            popup_origin(area, true, Some(960), &m, 1920, 1080),
            (800, 30 + 1050 - 204)
        );
        // An anchor near the left or beyond the right edge is clamped.
        assert_eq!(popup_origin(area, false, Some(100), &m, 1920, 1080).0, 0);
        assert_eq!(
            popup_origin(area, false, Some(1910), &m, 1920, 1080).0,
            1600
        );
        assert_eq!(
            popup_origin(area, false, Some(5000), &m, 1920, 1080).0,
            1600
        );
        assert_eq!(
            popup_origin(Rect::new(0, 0, 300, 100), false, None, &m, 300, 100),
            (0, 0)
        );
    }

    #[test]
    fn parses_cli() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse_cli(&args(&["--calendar"])).is_none());
        let (mode, inv) = parse_cli(&args(&["--network", "--geometry", "0,30,1920,1050"]))
            .unwrap()
            .unwrap();
        assert_eq!(mode, PopupMode::Network);
        assert_eq!(inv.geometry, Some(Rect::new(0, 30, 1920, 1050)));
        assert!(!inv.bottom);
        assert_eq!(inv.anchor_center, None);
        let (_, inv) = parse_cli(&args(&["--network", "--anchor-center", "1900", "--bottom"]))
            .unwrap()
            .unwrap();
        assert_eq!(inv.anchor_center, Some(1900));
        assert!(inv.bottom);
        assert!(parse_cli(&args(&["--network", "--anchor-center", "x"]))
            .unwrap()
            .is_err());
        for (flag, want) in [
            ("--volume", PopupMode::Volume),
            ("--brightness", PopupMode::Brightness),
            ("--system", PopupMode::System),
        ] {
            let (mode, _) = parse_cli(&args(&[flag, "--bottom"])).unwrap().unwrap();
            assert_eq!(mode, want);
        }
        assert!(parse_cli(&args(&["--bogus"])).is_none());
    }

    fn kinds(lines: &[Line]) -> Vec<Kind> {
        lines.iter().map(|l| l.kind).collect()
    }

    #[test]
    fn each_popup_shows_only_its_own_section() {
        let panel = Panel {
            vol: Some(Volume {
                percent: 40,
                muted: false,
            }),
            mic: Some(Volume {
                percent: 55,
                muted: false,
            }),
            bright: Some(60),
            battery: Some(Battery {
                percent: 80,
                charging: false,
                state: "Discharging",
                time_to_empty: None,
                time_to_full: None,
            }),
            wifi_enabled: Some(true),
        };
        let devices = [dev("wlan0", "wifi", "connected", "Home")];

        let net = kinds(&build_popup(
            PopupMode::Network,
            Some(&devices),
            &[],
            panel,
            &[],
        ));
        assert!(net.contains(&Kind::WifiHeader) && net.contains(&Kind::Action));
        assert!(!net.iter().any(|k| matches!(
            k,
            Kind::VolumeSlider
                | Kind::MicrophoneSlider
                | Kind::BrightnessSlider
                | Kind::BatteryBar
                | Kind::BatteryEstimate
                | Kind::PowerButtons
        )));

        let vol = build_popup(PopupMode::Volume, Some(&devices), &[], panel, &[]);
        assert_eq!(
            kinds(&vol),
            vec![
                Kind::VolumeHeader,
                Kind::VolumeSlider,
                Kind::MicrophoneHeader,
                Kind::MicrophoneSlider
            ]
        );
        assert_eq!(vol[0].detail, "40%");
        assert_eq!(vol[2].detail, "55%");

        let bright = build_popup(PopupMode::Brightness, Some(&devices), &[], panel, &[]);
        assert_eq!(
            kinds(&bright),
            vec![Kind::BrightnessHeader, Kind::BrightnessSlider]
        );
        assert_eq!(bright[0].detail, "60%");

        let sys = kinds(&build_popup(
            PopupMode::System,
            Some(&devices),
            &[],
            panel,
            &[],
        ));
        assert_eq!(
            sys,
            vec![
                Kind::BatteryHeader,
                Kind::BatteryBar,
                Kind::BatteryEstimate,
                Kind::PowerHeader,
                Kind::PowerButtons
            ]
        );
    }

    #[test]
    fn popups_explain_a_missing_data_source() {
        let none = Panel::default();
        let vol = build_popup(PopupMode::Volume, None, &[], none, &[]);
        assert_eq!(kinds(&vol), vec![Kind::Dim]);
        assert!(vol[0].text.contains("pactl"));
        let bright = build_popup(PopupMode::Brightness, None, &[], none, &[]);
        assert_eq!(kinds(&bright), vec![Kind::Dim]);
        assert!(bright[0].text.contains("brightnessctl"));
        let sys = build_popup(PopupMode::System, None, &[], none, &[]);
        assert_eq!(sys[0].text, "No battery found");
        assert!(sys.iter().any(|l| l.kind == Kind::PowerButtons));
    }

    #[test]
    fn single_slider_popups_do_not_inherit_the_power_grid_width() {
        let font = match FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX)) {
            Ok(font) => font,
            Err(_) => return,
        };
        let slider = vec![
            line(Kind::VolumeHeader, ICON_VOL_MID, "Volume"),
            line(Kind::VolumeSlider, "", ""),
        ];
        let with_power = vec![
            line(Kind::PowerHeader, ICON_POWER, "Power"),
            line(Kind::PowerButtons, "", ""),
        ];
        let a = Metrics::new(&font, &slider, MAX_WIDTH);
        let b = Metrics::new(&font, &with_power, MAX_WIDTH);
        assert_eq!(a.width, TRACK_MIN_WIDTH.max(MIN_WIDTH));
        assert!(b.width >= a.width);
    }

    #[test]
    fn bar_glyphs_map_to_their_status_icon() {
        let c = |s: &str| s.chars().next().unwrap();
        assert_eq!(status_icon_kind(c(ICON_WIFI)), Some(StatusIcon::Network));
        assert_eq!(status_icon_kind(c(ICON_WIRED)), Some(StatusIcon::Network));
        assert_eq!(status_icon_kind(c(ICON_OFFLINE)), Some(StatusIcon::Network));
        assert_eq!(status_icon_kind(c(ICON_VOL_OFF)), Some(StatusIcon::Volume));
        assert_eq!(status_icon_kind(c(ICON_VOL_HIGH)), Some(StatusIcon::Volume));
        assert_eq!(
            status_icon_kind(c(ICON_BRIGHT)),
            Some(StatusIcon::Brightness)
        );
        for icon in [
            bluetooth::ICON_BT,
            bluetooth::ICON_BT_CONNECTED,
            bluetooth::ICON_BT_OFF,
        ] {
            assert_eq!(status_icon_kind(c(icon)), Some(StatusIcon::Bluetooth));
        }
        assert_eq!(status_icon_kind(c(BATTERY_FULL)), Some(StatusIcon::Battery));
        assert_eq!(
            status_icon_kind(c(BATTERY_CHARGING[3])),
            Some(StatusIcon::Battery)
        );
        assert_eq!(status_icon_kind(c(ICON_POWER)), Some(StatusIcon::Power));
        assert_eq!(status_icon_kind('x'), None);
        // Every battery level is recognised.
        for level in BATTERY_LEVELS.iter().chain(BATTERY_CHARGING.iter()) {
            assert_eq!(status_icon_kind(c(level)), Some(StatusIcon::Battery));
        }
    }

    const SINKS: &str = "Sink #1
\tState: RUNNING
\tName: alsa_output.pci.analog-stereo
\tDescription: Built-in Audio Analog Stereo
\tProperties:
\t\tdevice.description = \"Built-in Audio\"
\tPorts:
\t\tanalog-output-speaker: Speakers (type: Speaker, priority: 10000, availability group: Legacy 1, not available)
\t\tanalog-output-headphones: Headphones (type: Headphones, priority: 9900, availability group: Legacy 1, available)
\tActive Port: analog-output-headphones
Sink #2
\tName: bluez_output.AA.1
\tDescription: WH-1000XM4
\tPorts:
\t\theadset-output: Headset (type: Headset, priority: 0, availability unknown)
\tActive Port: headset-output
";

    #[test]
    fn output_labels_drop_the_chipset_prefix() {
        let long = "500 Series Chipset Family On-Package High Definition Audio (HD Audio)";
        assert_eq!(
            compact_output_label(
                "alsa_output.pci-0000_00_1f.3-platform-skl_hda_dsp_generic.HiFi__Headphones__sink",
                long
            ),
            "Headphones"
        );
        assert_eq!(
            compact_output_label(
                "alsa_output.pci-0000_00_1f.3-platform-skl_hda_dsp_generic.HiFi__HDMI3__sink",
                long
            ),
            "HDMI3"
        );
        assert_eq!(
            compact_output_label(
                "alsa_output.pci.analog-stereo",
                "Built-in Audio Analog Stereo"
            ),
            "Stereo"
        );
        assert_eq!(
            compact_output_label("bluez_output.AA.1", "WH-1000XM4"),
            "WH-1000XM4"
        );
        assert_eq!(
            compact_output_label("sink", "[Out] Headphones"),
            "Headphones"
        );
    }

    #[test]
    fn sink_parser_reads_ports_and_availability() {
        let sinks = parse_sinks(SINKS);
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0].name, "alsa_output.pci.analog-stereo");
        assert_eq!(sinks[0].ports.len(), 2);
        assert!(!sinks[0].ports[0].available);
        assert!(sinks[0].ports[1].available);
        assert_eq!(sinks[0].ports[1].description, "Headphones");
        assert_eq!(sinks[1].active_port.as_deref(), Some("headset-output"));
    }

    #[test]
    fn outputs_use_ports_when_two_are_usable() {
        let mut sinks = parse_sinks(SINKS);
        sinks[0].ports[0].available = true;
        let out = build_outputs(&sinks, "alsa_output.pci.analog-stereo");
        assert_eq!(out.len(), 2);
        assert!(out[1].active && out[1].headphones && !out[0].headphones);
        assert!(out[0].id.starts_with("port:"));
        assert_eq!(out[0].label, "Speakers");
        assert_eq!(out[1].label, "Headphones");
    }

    #[test]
    fn outputs_fall_back_to_sinks() {
        let sinks = parse_sinks(SINKS);
        let out = build_outputs(&sinks, "bluez_output.AA.1");
        assert_eq!(out.len(), 2);
        assert!(out[1].active && out[1].headphones);
        assert_eq!(out[1].id, "sink:bluez_output.AA.1");
        assert_eq!(out[0].label, "Stereo");
        assert_eq!(out[1].label, "WH-1000XM4");
    }

    #[test]
    fn volume_popup_lists_outputs() {
        let out = build_outputs(&parse_sinks(SINKS), "bluez_output.AA.1");
        let mut lines = Vec::new();
        push_outputs(&mut lines, &out);
        assert_eq!(lines[0].kind, Kind::OutputHeader);
        assert_eq!(lines[0].icon, ICON_HEADPHONES);
        assert_eq!(lines[1].kind, Kind::Output);
        assert_eq!(lines[2].kind, Kind::OutputActive);
    }

    #[test]
    fn password_prompt_layout_is_compact_and_hit_tests_buttons() {
        let layout = PromptLayout::new(16, 1920);
        assert_eq!(layout.width, PROMPT_WIDTH);
        assert_eq!(layout.row_h, 16 + 2 * ROW_VERTICAL_PADDING);
        assert_eq!(layout.height, 2 * PAD_Y + 4 * layout.row_h + 3 * PROMPT_GAP);
        // Rows stack top to bottom without overlapping.
        for i in 0..3 {
            assert_eq!(
                layout.row_top(i + 1) - layout.row_top(i),
                (layout.row_h + PROMPT_GAP) as i32
            );
        }
        let [(cx, cw), (px, pw)] = layout.buttons();
        assert_eq!(cx, PAD as i32);
        assert_eq!(cw, pw);
        assert_eq!(px, cx + cw as i32 + PROMPT_GAP as i32);
        assert_eq!(px + pw as i32, (layout.width - PAD) as i32);
        let y = layout.row_top(3) + 2;
        assert_eq!(layout.hit(cx + 3, y), PromptHit::Connect);
        assert_eq!(layout.hit(px + 3, y), PromptHit::Cancel);
        assert_eq!(layout.hit(cx + cw as i32 + 1, y), PromptHit::Nothing);
        assert_eq!(
            layout.hit(cx + 3, layout.row_top(1) + 2),
            PromptHit::Nothing
        );
        assert!(layout.contains(0, 0));
        assert!(!layout.contains(layout.width as i32, 0));
        // A narrow screen shrinks the popup but never below the minimum.
        assert_eq!(PromptLayout::new(16, 100).width, PROMPT_MIN_WIDTH);
        assert_eq!(PromptLayout::new(16, 300).width, 300);
    }

    #[test]
    fn password_field_shows_bullets_never_the_text() {
        assert_eq!(masked("", 10), "");
        assert_eq!(masked("secret", 10), "\u{2022}".repeat(6));
        assert_eq!(masked("secret", 4), "\u{2022}".repeat(4));
        assert!(!masked("secret", 10).contains('s'));
        // Multi-byte characters count once each.
        assert_eq!(masked("p\u{e4}ss", 10).chars().count(), 4);
    }

    #[test]
    fn bluetooth_popup_has_switch_devices_and_scan() {
        let dev = |addr: &str, name: &str, paired, connected| BtDevice {
            addr: addr.into(),
            name: name.into(),
            paired,
            connected,
            icon: "audio-headset".into(),
            battery: Some(80),
        };
        let state = BtState {
            powered: true,
            discovering: false,
            devices: vec![
                dev("AA:BB:CC:DD:EE:01", "Headphones", true, true),
                dev("AA:BB:CC:DD:EE:02", "Speaker", true, false),
                dev("AA:BB:CC:DD:EE:03", "New mouse", false, false),
            ],
        };
        let lines = build_bluetooth_lines(Some(&state), None);
        assert_eq!(lines[0].kind, Kind::BluetoothHeader);
        assert_eq!(lines[0].detail, "On");
        assert_eq!(lines[0].icon, bluetooth::ICON_BT_CONNECTED);
        let connected = lines.iter().find(|l| l.text == "Headphones").unwrap();
        assert_eq!(connected.kind, Kind::BtDeviceActive);
        assert_eq!(connected.detail, "Disconnect \u{b7} 80%");
        assert_eq!(connected.id, "AA:BB:CC:DD:EE:01");
        let paired = lines.iter().find(|l| l.text == "Speaker").unwrap();
        assert_eq!(
            (paired.kind, paired.detail.as_str()),
            (Kind::BtDevice, "Connect")
        );
        let nearby = lines.iter().find(|l| l.text == "New mouse").unwrap();
        assert_eq!(nearby.detail, "Pair");
        assert!(lines.iter().any(|l| l.kind == Kind::Action));
    }

    #[test]
    fn bluetooth_popup_shows_progress_scanning_and_off_states() {
        let state = BtState {
            powered: true,
            discovering: true,
            devices: vec![BtDevice {
                addr: "AA:BB:CC:DD:EE:03".into(),
                name: "New mouse".into(),
                paired: false,
                connected: false,
                icon: "input-mouse".into(),
                battery: None,
            }],
        };
        let op = PendingOp {
            addr: "AA:BB:CC:DD:EE:03".into(),
            label: "Pairing...",
        };
        let lines = build_bluetooth_lines(Some(&state), Some(&op));
        let row = lines.iter().find(|l| l.text == "New mouse").unwrap();
        assert_eq!(row.detail, "Pairing...");
        assert!(!lines.iter().any(|l| l.kind == Kind::Action));

        let off = BtState::default();
        let lines = build_bluetooth_lines(Some(&off), None);
        assert_eq!(lines[0].detail, "Off");
        assert_eq!(lines[0].icon, bluetooth::ICON_BT_OFF);
        assert_eq!(lines.len(), 2);

        let none = build_bluetooth_lines(None, None);
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].kind, Kind::Dim);
    }
}
