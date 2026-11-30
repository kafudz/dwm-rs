//! Network status for the bar and the network popup opened by clicking it.
//!
//! Status comes from NetworkManager's `nmcli`, with a `/sys/class/net`
//! fallback when it is missing. `nmcli` can block (for example while
//! NetworkManager restarts), so the bar never calls it from the event loop:
//! the clock/network ticker thread polls it and publishes the label on the
//! root window. Each status icon opens its own popup, a short-lived child like
//! the menu and the calendar: `dwm-rs --network` (status, Wi-Fi, connection
//! editor, Bluetooth), `--volume` and `--system` (brightness, battery and the
//! power and session buttons).

use std::borrow::Cow;
use std::fs;
use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Output as ProcessOutput, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};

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
use crate::clock::{scale_font_px, scale_px};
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
/// Size of the Bluetooth on/off switch drawn at the right of its heading.
const SWITCH_W: u32 = 38;
const SWITCH_H: u32 = 20;
/// Time for NetworkManager to publish scan results after the radio comes on.
const WIFI_TOGGLE_SETTLE: Duration = Duration::from_millis(600);
const BT_POLL_INTERVAL: Duration = Duration::from_millis(1500);
/// Width of the symbol column at the left of every popup row. It is wider than
/// the glyphs on purpose: the slack is the gap between symbol and text.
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
/// Input poll interval for popups that also wait for periodic state refreshes.
/// Shorter than the battery tick so clicks and keys stay responsive.
const EVENT_POLL_TICK: Duration = Duration::from_millis(25);
const EDITOR: &str = "nm-connection-editor";
/// Hardware/service queries must not keep a just-opened popup waiting forever.
const READ_COMMAND_TIMEOUT: Duration = Duration::from_millis(1800);
/// A status helper should never be able to exhaust the WM's memory by writing
/// an unexpectedly large response (for example, a broken command wrapper).
const MAX_COMMAND_OUTPUT_BYTES: usize = 256 * 1024;
/// Do not wait indefinitely for stdout EOF if a child leaves a pipe inherited
/// by a helper process after the command itself has exited.
const COMMAND_OUTPUT_CLOSE_GRACE: Duration = Duration::from_millis(250);
/// Poll child stdout frequently enough to keep command timeouts responsive,
/// without a worker thread blocked in `read`.
const COMMAND_POLL_INTERVAL: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 10_000_000,
};
/// Explicit user-requested changes get a little longer, but still must finish.
pub(crate) const ACTION_COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

const PROMPT_WIDTH: u32 = 340;
const PROMPT_MIN_WIDTH: u32 = 260;
const PROMPT_GAP: u32 = 6;
const FIELD_PAD: u32 = 10;
const MAX_PASSWORD_LEN: usize = 128;
const PASSWORD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const TRACK_THICKNESS: u32 = 4;
const SLIDER_HANDLE_WIDTH: u32 = 1;
const SLIDER_HANDLE_HEIGHT: u32 = 11;

#[inline]
fn ui_px(base: u32) -> u32 {
    scale_px(base, DEFAULT_CONFIG.dpi)
}

#[inline]
fn ui_font_px(base: f32) -> f32 {
    scale_font_px(base, DEFAULT_CONFIG.dpi)
}

// Capture a small command's output without allowing a stalled desktop service
// (NetworkManager, PulseAudio, etc.) to block a popup indefinitely.
pub(crate) fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<ProcessOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = stop_child(&mut child);
        return Err(io::Error::other("command stdout pipe was not created"));
    };

    // Read the pipe on this thread. `poll` guarantees that a read is ready
    // before we call it, so a command that closes stdout early or leaves the
    // pipe inherited by a helper cannot strand a detached blocking reader.
    let deadline = Instant::now() + timeout;
    let mut output = Vec::with_capacity(4096);
    let mut child_status = None;
    let mut stdout_closed = false;
    let mut stdout_close_deadline = None;
    let mut buffer = [0_u8; 8192];

    loop {
        if child_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    child_status = Some(status);
                    stdout_close_deadline = Some(Instant::now() + COMMAND_OUTPUT_CLOSE_GRACE);
                }
                Ok(None) if Instant::now() < deadline => {}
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

        if stdout_closed {
            if child_status.is_some() {
                break;
            }
            // A command may close stdout and continue working. Avoid a tight
            // loop while still checking its exit status promptly.
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        if stdout_close_deadline.is_some_and(|close_deadline| Instant::now() >= close_deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "command stdout pipe stayed open after the command exited",
            ));
        }

        let ready = {
            let mut fds = [PollFd::new(&stdout, PollFlags::IN)];
            match poll(&mut fds, Some(&COMMAND_POLL_INTERVAL)) {
                Ok(0) => false,
                Ok(_) => true,
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => {
                    let _ = stop_child(&mut child);
                    return Err(error.into());
                }
            }
        };
        if !ready {
            continue;
        }

        match stdout.read(&mut buffer) {
            Ok(0) => stdout_closed = true,
            Ok(read) => {
                if output.len().saturating_add(read) > MAX_COMMAND_OUTPUT_BYTES {
                    let _ = stop_child(&mut child);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("command output exceeded {MAX_COMMAND_OUTPUT_BYTES} bytes"),
                    ));
                }
                output.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => {
                let _ = stop_child(&mut child);
                return Err(error);
            }
        }
    }

    let status = child_status.ok_or_else(|| {
        io::Error::other("command stdout closed before the child exit status was observed")
    })?;
    Ok(ProcessOutput {
        status,
        stdout: output,
        stderr: Vec::new(),
    })
}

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
pub const ICON_WIFI: &str = "\u{f05a9}";
pub const ICON_WIRED: &str = "\u{f0200}";
pub const ICON_CONNECTING: &str = "\u{f16c0}";
pub const ICON_OFFLINE: &str = "\u{f05aa}";
pub const ICON_VOL_OFF: &str = "\u{f075f}";
pub const ICON_VOL_LOW: &str = "\u{f057f}";
pub const ICON_VOL_MID: &str = "\u{f0580}";
pub const ICON_VOL_HIGH: &str = "\u{f057e}";
pub const ICON_BRIGHT: &str = "\u{f05a8}";
pub const ICON_POWER: &str = "\u{f0425}";

/// Compile-time customization for one compact status icon. Set `glyph` to a
/// single Nerd Font/private-use character to override the built-in glyph; use
/// `None` to retain the state-specific default glyph. Keep custom glyphs
/// unique so mouse hit-testing can identify the correct popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusIconOptions {
    pub enabled: bool,
    pub glyph: Option<&'static str>,
    /// Optional short text rendered immediately to the right of the glyph.
    pub label: Option<&'static str>,
    /// Show the live value after the optional label.
    pub show_value: bool,
    pub foreground: u32,
    pub warning_foreground: u32,
    pub critical_foreground: u32,
    pub healthy_foreground: u32,
    pub muted_foreground: u32,
}

/// Customize the compact status cluster here. Click actions remain in
/// `config.rs` (`DEFAULT_CONFIG.buttons`), so appearance never changes the
/// established mouse-binding behavior.
pub const STATUS_ICON_CONFIG: [StatusIconOptions; 4] = [
    // Network
    StatusIconOptions { enabled: true, glyph: None, label: Some("NET"), show_value: true, foreground: 0x5fafff, warning_foreground: 0xffd75f, critical_foreground: 0xff5f5f, healthy_foreground: 0x00d7af, muted_foreground: 0x808080 },
    // Volume
    StatusIconOptions { enabled: true, glyph: None, label: Some("VOL"), show_value: true, foreground: 0xd7d7d7, warning_foreground: 0xffd75f, critical_foreground: 0xff5f5f, healthy_foreground: 0x00d7af, muted_foreground: 0x808080 },
    // Battery
    StatusIconOptions { enabled: true, glyph: None, label: Some("BAT"), show_value: true, foreground: 0xd7af5f, warning_foreground: 0xffd75f, critical_foreground: 0xff5f5f, healthy_foreground: 0x00d7af, muted_foreground: 0x808080 },
    // Bluetooth
    StatusIconOptions { enabled: true, glyph: None, label: Some("BT"), show_value: true, foreground: 0x87afff, warning_foreground: 0xffd75f, critical_foreground: 0xff5f5f, healthy_foreground: 0x00d7af, muted_foreground: 0x808080 },
];

const fn status_icon_config(kind: StatusIcon) -> &'static StatusIconOptions {
    &STATUS_ICON_CONFIG[kind as usize]
}

/// Optional text label configured for a status icon. Empty labels are treated
/// as absent by the renderer.
pub fn status_icon_label(kind: StatusIcon) -> Option<&'static str> {
    let options = status_icon_config(kind);
    if options.enabled {
        options.label.filter(|label| !label.is_empty())
    } else {
        None
    }
}

pub fn status_icon_value_enabled(kind: StatusIcon) -> bool {
    let options = status_icon_config(kind);
    options.enabled && options.show_value
}

fn single_glyph(value: Option<&str>) -> Option<char> {
    let mut chars = value?.chars();
    let glyph = chars.next()?;
    if chars.next().is_some() { None } else { Some(glyph) }
}

fn configured_glyph(kind: StatusIcon) -> Option<char> {
    single_glyph(status_icon_config(kind).glyph)
}

fn push_status_icon(text: &mut String, kind: StatusIcon, default_glyph: &str) {
    let options = status_icon_config(kind);
    if !options.enabled {
        return;
    }
    if !text.is_empty() {
        text.push_str("  ");
    }
    text.push_str(if configured_glyph(kind).is_some() {
        options.glyph.unwrap_or(default_glyph)
    } else {
        default_glyph
    });
}
const BATTERY_LEVELS: [&str; 10] = [
    "\u{f008e}",
    "\u{f007a}",
    "\u{f007b}",
    "\u{f007c}",
    "\u{f007d}",
    "\u{f007e}",
    "\u{f007f}",
    "\u{f0080}",
    "\u{f0081}",
    "\u{f0082}",
];
const BATTERY_FULL: &str = "\u{f0079}";
const BATTERY_CHARGING: [&str; 10] = [
    "\u{f089f}",
    "\u{f089c}",
    "\u{f0086}",
    "\u{f0087}",
    "\u{f0088}",
    "\u{f089d}",
    "\u{f0089}",
    "\u{f089e}",
    "\u{f008a}",
    "\u{f008b}",
];
const BATTERY_CHARGING_FULL: &str = "\u{f0085}";
const ICON_GLOBE: &str = "\u{f0ac}";
const ICON_LOCK: &str = "\u{f023}";
const ICON_UNLOCK: &str = "\u{f09c}";
const ICON_CHECK: &str = "\u{f00c}";
const ICON_COG: &str = "\u{f013}";
const ICON_HEADPHONES: &str = "\u{f025}";
const ICON_SPEAKER: &str = "\u{f028}";
const ICON_SEARCH: &str = "\u{f002}";
const ICON_MIC: &str = "\u{f130}";
const ICON_MIC_OFF: &str = "\u{f131}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub kind: String,
    pub state: String,
    pub connection: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPoint {
    pub in_use: bool,
    pub ssid: String,
    pub signal: u32,
    pub security: String,
}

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

pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let keep = max.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    pub percent: u32,
    pub muted: bool,
}

pub fn parse_volume(volume_out: &str, mute_out: &str) -> Option<Volume> {
    let percent = volume_out
        .split_whitespace()
        .find_map(|t| t.strip_suffix('%')?.parse::<u32>().ok())?;
    let muted = mute_out.split_whitespace().any(|t| t == "yes");
    Some(Volume { percent, muted })
}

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

pub fn read_volume() -> Option<Volume> {
    read_pactl_level("get-sink-volume", "get-sink-mute", "@DEFAULT_SINK@")
}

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

fn slider_percent(x: i32, x0: i32, x1: i32) -> u32 {
    if x1 <= x0 {
        return 0;
    }
    let span = i64::from(x1 - x0);
    let pos = i64::from(x - x0).clamp(0, span);
    (pos * 100 / span) as u32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    pub percent: u32,
    pub charging: bool,
    pub state: &'static str,
    pub time_to_empty: Option<u32>,
    pub time_to_full: Option<u32>,
}

pub fn parse_battery(capacity: &str, status: &str) -> Option<Battery> {
    parse_battery_with_estimates(capacity, status, None, None)
}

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

pub fn battery_icon(b: Battery) -> &'static str {
    let step = (b.percent / 10).min(10) as usize;
    match (b.charging, step) {
        (false, 10) => BATTERY_FULL,
        (true, 10) => BATTERY_CHARGING_FULL,
        (false, s) => BATTERY_LEVELS[s],
        (true, s) => BATTERY_CHARGING[s],
    }
}

fn battery_detail(b: Battery) -> String {
    format!("{}% \u{b7} {}", b.percent, b.state)
}

fn format_battery_duration(secs: u32) -> String {
    let minutes = secs.div_ceil(60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    if hours == 0 {
        format!("~{minutes}m")
    } else {
        format!("~{hours}h {minutes}m")
    }
}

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

const BATTERY_ESTIMATE_RESERVED: &str = "~99h 59m until empty";

fn read_sysfs_u64(dir: &std::path::Path, name: &str) -> Option<u64> {
    fs::read_to_string(dir.join(name))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn read_sysfs_i64(dir: &std::path::Path, name: &str) -> Option<i64> {
    fs::read_to_string(dir.join(name))
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()
}

fn read_sysfs_seconds(dir: &std::path::Path, name: &str) -> Option<u32> {
    let secs = read_sysfs_i64(dir, name)?;
    u32::try_from(secs).ok().filter(|&secs| secs > 0)
}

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

/// Values shown beside the compact status icons. The order is fixed to the
/// `StatusIcon` discriminants so rendering and hit-testing share one source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusValues {
    pub network: Option<String>,
    pub volume: Option<String>,
    pub battery: Option<String>,
    pub bluetooth: Option<String>,
}

impl StatusValues {
    pub fn get(&self, kind: StatusIcon) -> Option<&str> {
        match kind {
            StatusIcon::Network => self.network.as_deref(),
            StatusIcon::Volume => self.volume.as_deref(),
            StatusIcon::Battery => self.battery.as_deref(),
            StatusIcon::Bluetooth => self.bluetooth.as_deref(),
        }
    }
}

const STATUS_VALUES_PREFIX: &str = "@dwm-status-values-v1\n";

fn clean_status_value(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).take(28).collect()
}

pub fn encode_status_values(values: &StatusValues) -> String {
    let mut out = String::from(STATUS_VALUES_PREFIX);
    for (key, value) in [
        ('N', values.network.as_deref()),
        ('V', values.volume.as_deref()),
        ('B', values.battery.as_deref()),
        ('T', values.bluetooth.as_deref()),
    ] {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            out.push(key);
            out.push('\t');
            out.push_str(&clean_status_value(value));
            out.push('\n');
        }
    }
    out
}

pub fn decode_status_values(text: &str) -> StatusValues {
    let mut values = StatusValues::default();
    let Some(body) = text.strip_prefix(STATUS_VALUES_PREFIX) else { return values; };
    for line in body.lines() {
        let Some((key, value)) = line.split_once('\t') else { continue; };
        let value = clean_status_value(value);
        if value.is_empty() { continue; }
        match key {
            "N" => values.network = Some(value),
            "V" => values.volume = Some(value),
            "B" => values.battery = Some(value),
            "T" => values.bluetooth = Some(value),
            _ => {}
        }
    }
    values
}

#[derive(Debug, Clone, Copy)]
struct NetworkCounters {
    at: Instant,
    rx: u64,
    tx: u64,
}

static NETWORK_COUNTERS: Mutex<Option<NetworkCounters>> = Mutex::new(None);

pub fn parse_network_counters(text: &str) -> Option<(u64, u64)> {
    let mut rx = 0u64;
    let mut tx = 0u64;
    let mut found = false;
    for line in text.lines().skip(2) {
        let Some((name, counters)) = line.split_once(':') else { continue; };
        let name = name.trim();
        if name.is_empty() || name == "lo" { continue; }
        let fields: Vec<u64> = counters.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if fields.len() < 9 { continue; }
        rx = rx.saturating_add(fields[0]);
        tx = tx.saturating_add(fields[8]);
        found = true;
    }
    found.then_some((rx, tx))
}

fn format_rate(bytes_per_sec: u64) -> String {
    const K: f64 = 1024.0;
    let rate = bytes_per_sec as f64;
    if rate >= K * K { format!("{:.1}M", rate / (K * K)) }
    else if rate >= K { format!("{:.0}K", rate / K) }
    else { format!("{}B", bytes_per_sec) }
}

fn read_network_rate() -> Option<String> {
    let text = fs::read_to_string("/proc/net/dev").ok()?;
    let (rx, tx) = parse_network_counters(&text)?;
    let now = Instant::now();
    let mut previous = NETWORK_COUNTERS.lock().unwrap_or_else(|e| e.into_inner());
    let current = NetworkCounters { at: now, rx, tx };
    let result = (*previous).and_then(|old| {
        let elapsed = now.duration_since(old.at).as_secs_f64();
        if elapsed <= 0.0 || rx < old.rx || tx < old.tx { return None; }
        let down = ((rx - old.rx) as f64 / elapsed) as u64;
        let up = ((tx - old.tx) as f64 / elapsed) as u64;
        Some(format!("↓{} ↑{}", format_rate(down), format_rate(up)))
    });
    *previous = Some(current);
    result
}

/// Collect compact values on the status worker, never on the X11 event loop.
pub fn status_values_text() -> String {
    let mut values = StatusValues::default();
    values.network = read_network_rate().or_else(|| {
        let icon = sysfs_summary();
        (icon != ICON_OFFLINE).then(|| "Online".to_owned())
    });
    values.volume = read_volume().map(|v| if v.muted { "Muted".to_owned() } else { format!("{}%", v.percent) });
    values.battery = read_battery().map(|b| format!("{}%{}", b.percent, if b.charging { "+" } else { "" }));
    values.bluetooth = bluetooth::read_bar_device_name().or_else(|| {
        bluetooth::read_bar_status().map(|status| match status {
            bluetooth::BarStatus::PoweredOff => "Off".to_owned(),
            bluetooth::BarStatus::Idle => "On".to_owned(),
            bluetooth::BarStatus::Connected => "Connected".to_owned(),
        })
    });
    encode_status_values(&values)
}

const STATUS_SNAPSHOT_PREFIX: &str = "@dwm-status-snapshot-v1\n";

pub fn encode_status_snapshot(icons: &str, values_wire: &str) -> String {
    let mut out = String::from(STATUS_SNAPSHOT_PREFIX);
    out.push_str(icons);
    out.push('\n');
    out.push_str(values_wire);
    out
}

pub fn decode_status_snapshot(text: &str) -> (String, StatusValues) {
    let Some(body) = text.strip_prefix(STATUS_SNAPSHOT_PREFIX) else {
        return (text.to_owned(), StatusValues::default());
    };
    let Some((icons, values)) = body.split_once('\n') else {
        return (body.to_owned(), StatusValues::default());
    };
    (icons.to_owned(), decode_status_values(values))
}

pub fn status_snapshot_text() -> String {
    let icons = status_text();
    let values = status_values_text();
    encode_status_snapshot(&icons, &values)
}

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
    let mut text = String::new();
    push_status_icon(&mut text, StatusIcon::Network, icon);
    if let Some(volume) = read_volume() {
        push_status_icon(&mut text, StatusIcon::Volume, volume_icon(volume));
    }
    if let Some(battery) = read_battery() {
        push_status_icon(&mut text, StatusIcon::Battery, battery_icon(battery));
    }
    if let Some(bluetooth) = bluetooth::read_bar_status() {
        push_status_icon(&mut text, StatusIcon::Bluetooth, bluetooth.icon());
    }
    text
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Header,
    WifiHeader,
    PowerHeader,
    PowerButtons,
    VolumeHeader,
    MicrophoneHeader,
    BatteryHeader,
    BrightnessHeader,
    Normal,
    Active,
    WifiAccessPoint,
    Dim,
    Action,
    VolumeSlider,
    MicrophoneSlider,
    BrightnessSlider,
    BatteryBar,
    BatteryEstimate,
    OutputHeader,
    Output,
    OutputActive,
    BluetoothHeader,
    BtDevice,
    BtDeviceActive,
    BtDeviceLowBattery,
    BluetoothScan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Power {
    Lock,
    Logout,
    Reboot,
    Shutdown,
}

impl Power {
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

    fn destructive(self) -> bool {
        !matches!(self, Power::Lock)
    }
}

fn run_power(action: Power) -> Result<()> {
    if action == Power::Lock {
        return Command::new("i3lock")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(reap_in_background)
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
    SetOutput(String),
    BluetoothToggle(bool),
    BluetoothScan,
    BluetoothDevice(String),
    BluetoothForget(String),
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

/// Wait for a fire-and-forget child on its own thread. A `Child` that is
/// dropped without `wait` stays a zombie until this process exits, and popups
/// stay open for a long time.
pub(crate) fn reap_in_background(mut child: Child) {
    let _ = thread::Builder::new()
        .name("dwm-rs-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn start_wifi_rescan() {
    if let Ok(child) = Command::new("nmcli")
        .args(["device", "wifi", "rescan"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        reap_in_background(child);
    }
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

fn connect_with_password(ssid: &str, password: &str) -> Result<()> {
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
    if !existed {
        let _ = checked_command("nmcli", &["connection", "delete", "id", ssid]);
    }
    Err(anyhow!("could not connect to {ssid}; check the password"))
}

pub(crate) fn report_action_error(action: &str, error: anyhow::Error) {
    let message = error.to_string();
    match Command::new("notify-send")
        .args(["-a", "dwm-rs", action, message.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => reap_in_background(child),
        Err(_) => eprintln!("dwm-rs: {action}: {message}"),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Panel {
    vol: Option<Volume>,
    mic: Option<Volume>,
    bright: Option<u32>,
    battery: Option<Battery>,
    wifi_enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Volume,
    Microphone,
    Brightness,
}

fn slider_target(kind: Kind) -> Option<Target> {
    match kind {
        Kind::VolumeHeader | Kind::VolumeSlider => Some(Target::Volume),
        Kind::MicrophoneHeader | Kind::MicrophoneSlider => Some(Target::Microphone),
        Kind::BrightnessHeader | Kind::BrightnessSlider => Some(Target::Brightness),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    icon: &'static str,
    text: String,
    detail: String,
    kind: Kind,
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

fn volume_detail(v: Volume) -> String {
    if v.muted {
        format!("{}% \u{b7} Muted", v.percent)
    } else {
        format!("{}%", v.percent)
    }
}

fn microphone_detail(v: Volume) -> String {
    if v.muted {
        format!("{}% \u{b7} Muted", v.percent)
    } else {
        format!("{}%", v.percent)
    }
}

fn brightness_detail(percent: u32) -> String {
    format!("{percent}%")
}

pub fn microphone_icon(v: Volume) -> &'static str {
    if v.muted || v.percent == 0 {
        ICON_MIC_OFF
    } else {
        ICON_MIC
    }
}

fn live_icon(l: &Line, panel: &Panel) -> &'static str {
    match l.kind {
        Kind::VolumeHeader => panel.vol.map_or(l.icon, volume_icon),
        Kind::MicrophoneHeader => panel.mic.map_or(l.icon, microphone_icon),
        Kind::BatteryHeader => panel.battery.map_or(l.icon, battery_icon),
        _ => l.icon,
    }
}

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

fn live_text<'a>(l: &'a Line, panel: &Panel) -> Cow<'a, str> {
    match l.kind {
        Kind::BatteryEstimate => panel
            .battery
            .map(battery_estimate)
            .map_or_else(|| Cow::Borrowed(l.text.as_str()), Cow::Owned),
        _ => Cow::Borrowed(l.text.as_str()),
    }
}

fn reserved_detail(l: &Line) -> &str {
    match l.kind {
        Kind::VolumeHeader | Kind::MicrophoneHeader => "100% \u{b7} Muted",
        Kind::BatteryHeader => "100% \u{b7} Not charging",
        Kind::BrightnessHeader => "100%",
        _ => &l.detail,
    }
}

fn reserved_text(l: &Line) -> &str {
    match l.kind {
        Kind::BatteryEstimate => BATTERY_ESTIMATE_RESERVED,
        _ => &l.text,
    }
}

fn short_state(state: &str) -> &str {
    state.split(' ').next().unwrap_or(state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupMode {
    Network,
    Volume,
    /// Brightness, battery and the power/session buttons.
    System,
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct Output {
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

    lines.push(line(Kind::Header, ICON_COG, "Options"));
    lines.push(line(Kind::Action, "", "Edit connections"));
}

fn build_popup(
    mode: PopupMode,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
    outputs: &[Output],
    bluetooth: Option<&BtState>,
    pending: Option<&PendingOp>,
) -> Vec<Line> {
    let mut lines = Vec::new();
    match mode {
        PopupMode::Network => {
            push_network(&mut lines, devices, aps, panel);
            // Bluetooth sits below Wi-Fi and the connection options.
            lines.extend(build_bluetooth_lines(bluetooth, pending));
        }
        PopupMode::Volume => {
            push_volume(&mut lines, panel);
            push_microphone(&mut lines, panel);
            push_outputs(&mut lines, outputs);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "Volume control unavailable (pactl)"));
            }
        }
        PopupMode::System => {
            push_brightness(&mut lines, panel);
            let before_battery = lines.len();
            push_battery(&mut lines, panel);
            if lines.len() == before_battery {
                lines.push(line(Kind::Dim, "", "No battery found"));
            }
            push_power(&mut lines);
        }
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum StatusIcon {
    Network,
    Volume,
    Battery,
    Bluetooth,
}

/// Select an accent color for the compact bar status icons. These colors
/// intentionally communicate state without changing the icon's click target or
/// layout: offline/connecting network, muted audio, and low battery stand out.
pub fn status_icon_foreground(c: char, default: u32) -> u32 {
    let kind = status_icon_kind(c);
    let Some(kind) = kind else { return default; };
    let options = status_icon_config(kind);
    let is = |icon: &str| icon.starts_with(c);
    let state_color = match kind {
        StatusIcon::Network if is(ICON_OFFLINE) => Some(options.critical_foreground),
        StatusIcon::Network if is(ICON_CONNECTING) => Some(options.warning_foreground),
        StatusIcon::Network if is(ICON_WIFI) || is(ICON_WIRED) => Some(options.healthy_foreground),
        StatusIcon::Volume if is(ICON_VOL_OFF) => Some(options.muted_foreground),
        StatusIcon::Volume if is(ICON_VOL_LOW) => Some(options.warning_foreground),
        StatusIcon::Battery if BATTERY_LEVELS[..3].iter().any(|icon| is(icon)) => Some(options.critical_foreground),
        StatusIcon::Battery if BATTERY_LEVELS[3..5].iter().any(|icon| is(icon)) => Some(options.warning_foreground),
        StatusIcon::Battery if BATTERY_CHARGING.iter().any(|icon| is(icon)) || is(BATTERY_CHARGING_FULL) || is(BATTERY_FULL) => Some(options.healthy_foreground),
        StatusIcon::Bluetooth if is(bluetooth::ICON_BT_OFF) => Some(options.critical_foreground),
        StatusIcon::Bluetooth if is(bluetooth::ICON_BT_CONNECTED) => Some(options.healthy_foreground),
        _ => None,
    };
    state_color.unwrap_or(options.foreground)
}

pub fn status_icon_kind(c: char) -> Option<StatusIcon> {
    // Configured glyphs are checked first. They must be unique across kinds.
    for kind in [StatusIcon::Network, StatusIcon::Volume, StatusIcon::Battery, StatusIcon::Bluetooth] {
        if configured_glyph(kind) == Some(c) {
            return Some(kind);
        }
    }
    let is = |icon: &str| icon.starts_with(c);
    if [ICON_WIFI, ICON_WIRED, ICON_CONNECTING, ICON_OFFLINE]
        .iter()
        .any(|i| is(i))
    {
        Some(StatusIcon::Network)
    } else if [ICON_VOL_OFF, ICON_VOL_LOW, ICON_VOL_MID, ICON_VOL_HIGH]
        .iter()
        .any(|i| is(i))
    {
        Some(StatusIcon::Volume)
    } else if [bluetooth::ICON_BT, bluetooth::ICON_BT_CONNECTED, bluetooth::ICON_BT_OFF]
        .iter()
        .any(|i| is(i))
    {
        Some(StatusIcon::Bluetooth)
    } else if BATTERY_LEVELS
        .iter()
        .chain(BATTERY_CHARGING.iter())
        .chain([BATTERY_FULL, BATTERY_CHARGING_FULL].iter())
        .any(|i| is(i))
    {
        Some(StatusIcon::Battery)
    } else {
        None
    }
}

struct Metrics {
    width: u32,
    height: u32,
    rows: Vec<RowSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowSpan {
    top: u32,
    height: u32,
}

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

fn is_track(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider | Kind::BatteryBar
    )
}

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
        let pad_y = ui_px(PAD_Y);
        let row_pad = ui_px(ROW_VERTICAL_PADDING);
        let section_gap = ui_px(SECTION_GAP);
        let track_extra = ui_px(TRACK_ROW_EXTRA);
        let action_extra = ui_px(ACTION_ROW_EXTRA);
        let pbtn_gap = ui_px(POWER_BUTTON_GAP);
        let pbtn_v_inset = ui_px(POWER_BUTTON_VERTICAL_INSET);
        let pbtn_h_extra = ui_px(POWER_BUTTON_HEIGHT_EXTRA);

        let base = font.height + row_pad * 2;
        let mut rows = Vec::with_capacity(lines.len());
        let mut y = pad_y;
        for (i, l) in lines.iter().enumerate() {
            if i > 0 && is_section_start(l.kind) {
                y = y.saturating_add(section_gap);
            }
            let height = if is_track(l.kind) {
                base.saturating_add(track_extra)
            } else if matches!(l.kind, Kind::Action | Kind::BluetoothScan) {
                base.saturating_add(action_extra)
            } else if l.kind == Kind::PowerButtons {
                (font.height + pbtn_h_extra) * POWER_BUTTON_ROWS
                    + pbtn_gap * (POWER_BUTTON_ROWS - 1)
                    + pbtn_v_inset * 2
            } else {
                base
            };
            rows.push(RowSpan { top: y, height });
            y = y.saturating_add(height);
        }
        let height = if rows.is_empty() {
            pad_y * 2
        } else {
            y + pad_y
        };
        let min_w = ui_px(MIN_WIDTH);
        let max_w = ui_px(MAX_WIDTH).max(min_w);
        let width = Self::content_width(font, lines)
            .clamp(min_w, max_w)
            .min(available_width.max(1));
        Self {
            width,
            height,
            rows,
        }
    }

    fn content_width(font: &FontSet, lines: &[Line]) -> u32 {
        let pad = ui_px(PAD);
        let track_inset = ui_px(TRACK_INSET);
        let icon_col = ui_px(ICON_COL);
        let detail_gap = ui_px(DETAIL_GAP);
        let track_min_w = ui_px(TRACK_MIN_WIDTH);

        let row_width = lines.iter().fold(0u32, |widest, l| {
            let text_x = if l.kind == Kind::BatteryEstimate {
                pad.saturating_add(track_inset)
            } else if l.icon.is_empty() {
                pad
            } else {
                pad.saturating_add(icon_col)
            };
            let detail = reserved_detail(l);
            let detail_width = if detail.is_empty() {
                0
            } else {
                font.text_width(detail).saturating_add(detail_gap)
            };
            let required = text_x
                .saturating_add(font.text_width(reserved_text(l)))
                .saturating_add(detail_width)
                .saturating_add(pad);
            widest.max(required)
        });
        if !lines.iter().any(|l| l.kind == Kind::PowerButtons) {
            return row_width.max(track_min_w);
        }
        let pbtn_gap = ui_px(POWER_BUTTON_GAP);
        let pbtn_text_gap = ui_px(POWER_BUTTON_TEXT_GAP);
        let pbtn_h_inset = ui_px(POWER_BUTTON_HORIZONTAL_INSET);
        let power_label = Power::ALL.iter().fold(0u32, |widest, action| {
            let width = font
                .text_width(action.icon())
                .saturating_add(pbtn_text_gap)
                .saturating_add(font.text_width(action.label()));
            widest.max(width)
        });
        let button_grid = power_label
            .saturating_add(pbtn_h_inset.saturating_mul(2))
            .saturating_mul(POWER_BUTTON_COLS)
            .saturating_add(pbtn_gap * (POWER_BUTTON_COLS - 1))
            .saturating_add(pad * 2);
        row_width.max(button_grid).max(track_min_w)
    }

    fn row_at(&self, y: i32) -> Option<usize> {
        let pad_y = ui_px(PAD_Y);
        if y < pad_y as i32 {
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

fn track_bounds(m: &Metrics) -> (i32, i32) {
    let pad = ui_px(PAD);
    let track_inset = ui_px(TRACK_INSET);
    (
        (pad + track_inset) as i32,
        (m.width - pad - track_inset) as i32,
    )
}

fn current_percent(panel: &Panel, target: Target) -> Option<u32> {
    match target {
        Target::Volume => panel.vol.map(|v| v.percent),
        Target::Microphone => panel.mic.map(|v| v.percent),
        Target::Brightness => panel.bright,
    }
}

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

fn popup_origin(
    area: Rect,
    bottom: bool,
    anchor_center: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    let edge_gap = ui_px(EDGE_GAP);
    let x = match anchor_center {
        Some(centre) => centre.saturating_sub((m.width / 2) as i32),
        None => area.x.saturating_add(edge_gap as i32),
    };
    let y = if bottom {
        area.y
            .saturating_add(area.h as i32)
            .saturating_sub((m.height + edge_gap) as i32)
    } else {
        area.y.saturating_add(edge_gap as i32)
    };
    let max_x = screen_w.saturating_sub(m.width) as i32;
    let max_y = screen_h.saturating_sub(m.height) as i32;
    (
        x.clamp(0, max_x).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y.clamp(0, max_y).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
    )
}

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
    let thickness = ui_px(TRACK_THICKNESS);
    let track_top = mid.saturating_sub((thickness / 2) as i32);
    FontSet::fill_rect(pixels, w, h, x0, track_top, len as u32, thickness, empty);
    let end = x0 + (i64::from(len) * i64::from(percent.min(100)) / 100) as i32;
    let filled = (end - x0).max(0) as u32;
    if filled > 0 {
        FontSet::fill_rect(pixels, w, h, x0, track_top, filled, thickness, fill);
    }
    if let Some(color) = knob {
        let handle_h = ui_px(SLIDER_HANDLE_HEIGHT);
        let handle_top = mid.saturating_sub((handle_h / 2) as i32);
        FontSet::fill_rect(
            pixels,
            w,
            h,
            end,
            handle_top,
            SLIDER_HANDLE_WIDTH,
            handle_h,
            color,
        );
    }
}

fn power_button_rect(
    m: &Metrics,
    row_index: usize,
    index: usize,
    font_height: u32,
) -> Option<(i32, i32, u32, u32)> {
    let pad = ui_px(PAD);
    let pbtn_gap = ui_px(POWER_BUTTON_GAP);
    let pbtn_v_inset = ui_px(POWER_BUTTON_VERTICAL_INSET);
    let pbtn_h_extra = ui_px(POWER_BUTTON_HEIGHT_EXTRA);

    let row = *m.rows.get(row_index)?;
    let col = index as u32 % POWER_BUTTON_COLS;
    let button_row = index as u32 / POWER_BUTTON_COLS;
    let gap = pbtn_gap * (POWER_BUTTON_COLS - 1);
    let button_w = m.width.saturating_sub(pad * 2 + gap) / POWER_BUTTON_COLS;
    let button_h = font_height + pbtn_h_extra;
    let x = pad + col * (button_w + pbtn_gap);
    let y = row.top + pbtn_v_inset + button_row * (button_h + pbtn_gap);
    Some((x as i32, y as i32, button_w, button_h))
}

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
    let pad = ui_px(PAD);
    let section_gap = ui_px(SECTION_GAP);
    let icon_col = ui_px(ICON_COL);
    let detail_gap = ui_px(DETAIL_GAP);
    let switch_w = ui_px(SWITCH_W);
    let switch_h = ui_px(SWITCH_H);
    let popup_icon_sz = ui_px(POPUP_ICON_SIZE);
    let pbtn_text_gap = ui_px(POWER_BUTTON_TEXT_GAP);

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

    let text_x = (pad + icon_col) as i32;
    let right_edge = (w - pad) as i32;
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
            Kind::BtDeviceLowBattery => 0xff5f5f,
            Kind::Dim | Kind::BatteryEstimate => dim,
            Kind::Action | Kind::BluetoothScan => colors.sel_fg,
            _ => colors.norm_fg,
        };
        if i > 0 && is_section_start(l.kind) {
            let sep_y = top - (section_gap as i32 / 2);
            FontSet::fill_rect(&mut pixels, w, h, pad as i32, sep_y, w - 2 * pad, 1, rule);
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
                let total = icon_w + pbtn_text_gap + label_w;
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
                    start + icon_w as i32 + pbtn_text_gap as i32,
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
            let row_w = w - 2 * (pad / 2);
            let rh = row_h.saturating_sub(2);
            let rx = (pad / 2) as i32;
            FontSet::fill_rect(&mut pixels, w, h, rx, top, row_w, rh, accent);
            round_corners(&mut pixels, w, h, rx, top, row_w, rh, bg);
        } else if matches!(
            l.kind,
            Kind::Action
                | Kind::BluetoothScan
                | Kind::WifiAccessPoint
                | Kind::Output
                | Kind::BtDevice
                | Kind::BtDeviceLowBattery
        ) {
            let row_w = w - 2 * (pad / 2);
            let rh = row_h.saturating_sub(6);
            let rx = (pad / 2) as i32;
            let ry = top + 3;
            FontSet::fill_rect(&mut pixels, w, h, rx, ry, row_w, rh, action_bg);
            round_corners(&mut pixels, w, h, rx, ry, row_w, rh, bg);
        }
        let y = top + (row_h.saturating_sub(font.height) / 2) as i32 - 1;
        let icon = live_icon(l, &panel);
        if let Some(glyph) = icon.chars().next() {
            let icon_y = top + (row_h.saturating_sub(popup_icon_sz) / 2) as i32;
            font.draw_icon_fitted(
                &mut pixels,
                w,
                h,
                pad as i32,
                icon_y,
                popup_icon_sz,
                popup_icon_sz,
                glyph,
                fg,
            );
        }
        let x = if l.kind == Kind::BatteryEstimate {
            bounds.0
        } else if icon.is_empty() {
            pad as i32
        } else {
            text_x
        };
        let text = live_text(l, &panel);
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
            font.text_width(&detail) + detail_gap
        };
        if is_switch {
            let on = if l.kind == Kind::WifiHeader {
                panel.wifi_enabled == Some(true)
            } else {
                l.detail == "On"
            };
            let (sx, sy) = (
                right_edge - switch_w as i32,
                top + (row_h.saturating_sub(switch_h) / 2) as i32,
            );
            let track = if on {
                accent
            } else {
                mix(bg, colors.norm_fg, 0.3)
            };
            FontSet::fill_rect(&mut pixels, w, h, sx, sy, switch_w, switch_h, track);
            round_corners(&mut pixels, w, h, sx, sy, switch_w, switch_h, bg);
            let inset = ui_px(3).max(1);
            let knob = switch_h.saturating_sub(inset * 2).max(1);
            let kx = if on {
                sx + (switch_w - knob - inset) as i32
            } else {
                sx + inset as i32
            };
            FontSet::fill_rect(
                &mut pixels,
                w,
                h,
                kx,
                sy + inset as i32,
                knob,
                knob,
                colors.sel_fg,
            );
        }
        let reserved = if is_switch { switch_w + detail_gap } else { 0 };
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
    let icon_edge = (ui_px(PAD) + ui_px(ICON_COL)) as i32;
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
        let event = if refresh_check.is_some() {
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
                thread::sleep(EVENT_POLL_TICK);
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
                        Some(Kind::BluetoothScan) => return Ok(Some(PopupAction::BluetoothScan)),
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
                        Some(Kind::BtDevice | Kind::BtDeviceActive | Kind::BtDeviceLowBattery) => {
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
                        if matches!(kind, Some(Kind::BtDevice | Kind::BtDeviceActive | Kind::BtDeviceLowBattery)) {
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
        let pad_y = ui_px(PAD_Y);
        let row_pad = ui_px(ROW_VERTICAL_PADDING);
        let prompt_gap = ui_px(PROMPT_GAP);
        let prompt_w = ui_px(PROMPT_WIDTH);
        let prompt_min_w = ui_px(PROMPT_MIN_WIDTH);
        let row_h = font_height + 2 * row_pad;
        Self {
            width: prompt_w.min(available_width).max(prompt_min_w),
            height: 2 * pad_y + 4 * row_h + 3 * prompt_gap,
            row_h,
        }
    }

    fn row_top(&self, index: u32) -> i32 {
        (ui_px(PAD_Y) + index * (self.row_h + ui_px(PROMPT_GAP))) as i32
    }

    fn buttons(&self) -> [(i32, u32); 2] {
        let pad = ui_px(PAD);
        let prompt_gap = ui_px(PROMPT_GAP);
        let inner = self.width.saturating_sub(2 * pad);
        let bw = inner.saturating_sub(prompt_gap) / 2;
        [(pad as i32, bw), ((pad + bw + prompt_gap) as i32, bw)]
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
    let pad = ui_px(PAD);
    let icon_col = ui_px(ICON_COL);
    let field_pad = ui_px(FIELD_PAD);
    let popup_icon_sz = ui_px(POPUP_ICON_SIZE);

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
    let text_x = (pad + icon_col) as i32;

    let top = layout.row_top(0);
    let icon_y = top + (layout.row_h.saturating_sub(popup_icon_sz) / 2) as i32;
    font.draw_icon_fitted(
        &mut pixels,
        w,
        h,
        pad as i32,
        icon_y,
        popup_icon_sz,
        popup_icon_sz,
        ICON_LOCK.chars().next().unwrap_or(' '),
        colors.sel_fg,
    );
    font.draw_text_at(
        &mut pixels,
        w,
        h,
        text_x,
        text_y(top),
        (w - pad).saturating_sub(text_x as u32),
        0,
        &format!("Connect to {ssid}"),
        colors.sel_fg,
    );

    let top = layout.row_top(1);
    let field_w = w - 2 * pad;
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        pad as i32,
        top,
        field_w,
        layout.row_h,
        accent,
    );
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        pad as i32 + 1,
        top + 1,
        field_w - 2,
        layout.row_h - 2,
        field_bg,
    );
    let inner_w = field_w.saturating_sub(2 * field_pad);
    let bullet_w = font.text_width("\u{2022}").max(1);
    let capacity = (inner_w.saturating_sub(4) / bullet_w) as usize;
    let shown = masked(text, capacity);
    let field_x = (pad + field_pad) as i32;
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

    let top = layout.row_top(2);
    font.draw_text_at(
        &mut pixels,
        w,
        h,
        pad as i32,
        text_y(top),
        w - 2 * pad,
        0,
        "Enter to connect \u{b7} Esc to cancel",
        dim,
    );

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
    let available_width = area.w.saturating_sub(ui_px(EDGE_GAP).saturating_mul(2));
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

const BT_LOW_BATTERY_PERCENT: u8 = 20;

fn bt_battery_is_low(battery: Option<u8>) -> bool {
    battery.is_some_and(|percent| percent <= BT_LOW_BATTERY_PERCENT)
}

fn push_bt_device(lines: &mut Vec<Line>, d: &BtDevice, pending: Option<&PendingOp>) {
    let action = if let Some(op) = pending.filter(|op| op.addr == d.addr) {
        op.label.to_owned()
    } else if d.connected {
        "Disconnect".to_owned()
    } else if d.paired {
        "Connect".to_owned()
    } else {
        "Pair".to_owned()
    };
    let detail = match d.battery {
        Some(b) if bt_battery_is_low(Some(b)) => format!("LOW \u{b7} {b}% \u{b7} {action}"),
        Some(b) if d.connected => format!("{action} \u{b7} {b}%"),
        _ => action,
    };
    let kind = if bt_battery_is_low(d.battery) {
        Kind::BtDeviceLowBattery
    } else if d.connected {
        Kind::BtDeviceActive
    } else {
        Kind::BtDevice
    };
    let mut row = line_detail(kind, bt_device_icon(d), d.name.clone(), detail);
    row.id = d.addr.clone();
    lines.push(row);
}

fn build_bluetooth_lines(state: Option<&BtState>, pending: Option<&PendingOp>) -> Vec<Line> {
    // No adapter: the network popup simply has no Bluetooth section.
    let Some(state) = state else {
        return Vec::new();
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
        lines.push(line(Kind::BluetoothScan, "", "Scan for devices"));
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

pub fn parse_cli(args: &[String]) -> Option<Result<(PopupMode, CalendarInvocation)>> {
    let mode = match args.first().map(String::as_str)? {
        "--network" => PopupMode::Network,
        "--volume" => PopupMode::Volume,
        "--system" => PopupMode::System,
        _ => return None,
    };
    Some(parse_args(&args[1..]).map(|invocation| (mode, invocation)))
}

/// Everything the status popups read from the system in one pass.
type PopupData = (
    Option<Vec<Device>>,
    Vec<AccessPoint>,
    Panel,
    Vec<Output>,
    Option<BtState>,
);

pub fn run(mode: PopupMode, invocation: CalendarInvocation) -> Result<()> {
    exit_when_orphaned();
    let read_data: Arc<dyn Fn() -> PopupData + Send + Sync> = Arc::new(move || {
        let want_network = mode == PopupMode::Network;
        let want_volume = mode == PopupMode::Volume;
        let want_brightness = mode == PopupMode::System;
        let want_battery = mode == PopupMode::System;
        let (devices, wifi_enabled, mut aps, vol, mic, bright, battery, outputs, bt) =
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
                let bluetooth_task = scope.spawn(move || {
                    if want_network {
                        bluetooth::read_state()
                    } else {
                        None
                    }
                });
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
                    bluetooth_task.join().ok().flatten(),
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
        (devices, aps, panel, outputs, bt)
    });
    // Start the (sometimes slow) helper queries while the X connection and
    // font are being prepared. The popup window is mapped before joining this
    // thread, so a slow `nmcli`/`pactl` never hides the popup.
    let data_thread = {
        let read_data = Arc::clone(&read_data);
        thread::Builder::new()
            .name("dwm-rs-popup-data".into())
            .spawn(move || read_data())
            .ok()
    };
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

    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(ui_font_px(FONT_PX)))?;
    let available_width = area.w.saturating_sub(ui_px(EDGE_GAP).saturating_mul(2));
    // Show a small placeholder immediately. The real content replaces it as
    // soon as the background data read finishes.
    let mut lines = vec![line(Kind::Dim, "", "Loading...")];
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
    conn.flush()?;

    // The window is visible now. If the helper thread is still running, paint
    // the placeholder so the user gets immediate feedback instead of a blank
    // box while `nmcli` or `pactl` finishes.
    if data_thread
        .as_ref()
        .is_some_and(|handle| !handle.is_finished())
    {
        let placeholder = Panel {
            vol: None,
            mic: None,
            bright: None,
            battery: None,
            wifi_enabled: None,
        };
        draw(
            &conn,
            gc,
            window,
            &font,
            &m,
            &lines,
            placeholder,
            None,
            screen.root_depth,
        )?;
        conn.flush()?;
    }

    let (mut devices, mut aps, mut panel, mut outputs, mut bt_state) = match data_thread {
        Some(handle) => handle.join().unwrap_or_else(|_| read_data()),
        None => read_data(),
    };
    if mode == PopupMode::Network && panel.wifi_enabled == Some(true) {
        start_wifi_rescan();
    }
    let bt_pending = bluetooth::Pending::default();
    let mut bt_scan: Option<Child> = None;
    lines = build_popup(
        mode,
        devices.as_deref(),
        &aps,
        panel,
        &outputs,
        bt_state.as_ref(),
        None,
    );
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
            .height(m.height.min(u32::from(u16::MAX)))
            .stack_mode(StackMode::ABOVE),
    )?;
    conn.flush()?;

    // Input that arrived while the placeholder was visible was aimed at a
    // window without its real content. Drop it instead of applying it to the
    // buttons/rows that are about to appear under the pointer.
    for _ in 0..64 {
        if conn.poll_for_event()?.is_none() {
            break;
        }
    }

    let map = keymap(&conn)?;
    let session = PopupSession::acquire(
        &conn,
        window,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION,
    )?;
    let result = loop {
        let watch = WorkspaceWatch::new(&conn, screen.root);
        let changed = || {
            let (d, a, p, o, b) = read_data();
            let pending = bluetooth::pending_op(&bt_pending);
            build_popup(mode, d.as_deref(), &a, p, &o, b.as_ref(), pending.as_ref()) != lines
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
        // Everything below keeps the popup open and redraws the same window.
        let rebuild = matches!(
            &outcome,
            Ok(Some(
                PopupAction::ToggleWifi(_)
                    | PopupAction::Refresh
                    | PopupAction::BluetoothToggle(_)
                    | PopupAction::BluetoothScan
                    | PopupAction::BluetoothDevice(_)
                    | PopupAction::BluetoothForget(_)
            ))
        );
        if rebuild {
            if let Ok(Some(action)) = &outcome {
                match action {
                    PopupAction::ToggleWifi(enabled) => {
                        if let Err(err) = run_wifi_toggle(*enabled) {
                            report_action_error("Wi-Fi", err);
                        }
                        if *enabled {
                            start_wifi_rescan();
                            thread::sleep(WIFI_TOGGLE_SETTLE);
                        }
                    }
                    PopupAction::BluetoothToggle(on) => {
                        stop_scan(&mut bt_scan);
                        if let Err(err) = bluetooth::set_power(*on) {
                            report_action_error("Bluetooth", err);
                        }
                    }
                    PopupAction::BluetoothScan => {
                        stop_scan(&mut bt_scan);
                        bt_scan = bluetooth::start_scan().ok();
                    }
                    PopupAction::BluetoothForget(addr) => {
                        if let Err(err) = bluetooth::forget(addr) {
                            report_action_error("Forget device", err);
                        }
                    }
                    PopupAction::BluetoothDevice(addr) => {
                        let device = bt_state
                            .as_ref()
                            .and_then(|s| s.devices.iter().find(|d| d.addr == *addr))
                            .cloned();
                        if let Some(device) = device {
                            // Connecting while a scan runs is unreliable on
                            // many adapters, so the scan stops first.
                            stop_scan(&mut bt_scan);
                            let addr = addr.clone();
                            if device.connected {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Disconnecting...",
                                    "Bluetooth disconnect",
                                    bluetooth::disconnect,
                                );
                            } else if device.paired {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Connecting...",
                                    "Bluetooth connect",
                                    bluetooth::connect,
                                );
                            } else {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Pairing...",
                                    "Bluetooth pairing",
                                    bluetooth::pair_and_connect,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            (devices, aps, panel, outputs, bt_state) = read_data();
            let pending = bluetooth::pending_op(&bt_pending);
            lines = build_popup(
                mode,
                devices.as_deref(),
                &aps,
                panel,
                &outputs,
                bt_state.as_ref(),
                pending.as_ref(),
            );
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
    drop(session);
    stop_scan(&mut bt_scan);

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
mod process_tests {
    use super::output_with_timeout;
    use std::io::ErrorKind;
    use std::process::Command;
    use std::time::Duration;

    #[test]
    fn status_values_wire_round_trips_and_sanitizes_control_text() {
        let values = super::StatusValues {
            network: Some("↓1.2M ↑250K".to_owned()),
            volume: Some("65%".to_owned()),
            battery: Some("82%⚡".to_owned()),
            bluetooth: Some("Headphones\nConnected".to_owned()),
        };
        let encoded = super::encode_status_values(&values);
        let decoded = super::decode_status_values(&encoded);
        assert_eq!(decoded.network.as_deref(), Some("↓1.2M ↑250K"));
        assert_eq!(decoded.volume.as_deref(), Some("65%"));
        assert_eq!(decoded.battery.as_deref(), Some("82%⚡"));
        assert_eq!(decoded.bluetooth.as_deref(), Some("HeadphonesConnected"));
    }

    #[test]
    fn network_counter_parser_ignores_loopback_and_reads_rx_tx_bytes() {
        let sample = "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n lo: 999 1 0 0 0 0 0 0 888 1 0 0 0 0 0 0\n eth0: 1000 2 0 0 0 0 0 0 2000 3 0 0 0 0 0 0\n wlan0: 3000 4 0 0 0 0 0 0 4000 5 0 0 0 0 0 0\n";
        assert_eq!(super::parse_network_counters(sample), Some((4000, 6000)));
        assert_eq!(super::parse_network_counters("header\nheader\n lo: 1 2 3\n"), None);
    }

    #[test]
    fn status_snapshot_keeps_legacy_icon_text_compatible() {
        let wire = super::encode_status_snapshot("abc", &super::encode_status_values(&super::StatusValues {
            volume: Some("50%".to_owned()), ..Default::default()
        }));
        let (icons, values) = super::decode_status_snapshot(&wire);
        assert_eq!(icons, "abc");
        assert_eq!(values.volume.as_deref(), Some("50%"));
        let (legacy, empty) = super::decode_status_snapshot("legacy-icons");
        assert_eq!(legacy, "legacy-icons");
        assert_eq!(empty, super::StatusValues::default());
    }

    #[test]
    fn status_icons_use_stateful_foreground_colors() {
        assert_eq!(super::status_icon_foreground(super::ICON_OFFLINE.chars().next().unwrap(), 0xffffff), 0xff5f5f);
        assert_eq!(super::status_icon_foreground(super::ICON_CONNECTING.chars().next().unwrap(), 0xffffff), 0xffd75f);
        assert_eq!(super::status_icon_foreground(super::ICON_VOL_OFF.chars().next().unwrap(), 0xffffff), 0x808080);
        assert_eq!(super::status_icon_foreground(super::ICON_VOL_LOW.chars().next().unwrap(), 0xffffff), 0xffd75f);
        assert_eq!(super::status_icon_foreground(super::ICON_WIFI.chars().next().unwrap(), 0x123456), super::STATUS_ICON_CONFIG[0].healthy_foreground);
        assert_eq!(super::status_icon_foreground(super::BATTERY_LEVELS[0].chars().next().unwrap(), 0xffffff), 0xff5f5f);
        assert_eq!(super::status_icon_foreground(super::BATTERY_LEVELS[4].chars().next().unwrap(), 0xffffff), 0xffd75f);
        assert_eq!(super::status_icon_foreground(super::BATTERY_CHARGING_FULL.chars().next().unwrap(), 0xffffff), 0x00d7af);
        assert_eq!(super::status_icon_foreground(super::bluetooth::ICON_BT_OFF.chars().next().unwrap(), 0xffffff), 0xff5f5f);
        assert_eq!(super::status_icon_foreground(super::bluetooth::ICON_BT_CONNECTED.chars().next().unwrap(), 0xffffff), 0x00d7af);
        assert_eq!(super::status_icon_kind(super::bluetooth::ICON_BT.chars().next().unwrap()), Some(super::StatusIcon::Bluetooth));
    }

    #[test]
    fn configured_status_glyph_must_be_one_character() {
        assert_eq!(super::single_glyph(Some("X")), Some('X'));
        assert_eq!(super::single_glyph(Some("XY")), None);
        assert_eq!(super::single_glyph(Some("")), None);
        assert_eq!(super::single_glyph(None), None);
    }

    #[test]
    fn status_icon_configuration_keeps_builtin_click_identity() {
        use super::{status_icon_kind, StatusIcon};

        assert_eq!(status_icon_kind(super::ICON_WIFI.chars().next().unwrap()), Some(StatusIcon::Network));
        assert_eq!(status_icon_kind(super::ICON_VOL_MID.chars().next().unwrap()), Some(StatusIcon::Volume));
        assert_eq!(status_icon_kind(super::BATTERY_LEVELS[5].chars().next().unwrap()), Some(StatusIcon::Battery));
        assert_eq!(status_icon_kind(super::bluetooth::ICON_BT.chars().next().unwrap()), Some(StatusIcon::Bluetooth));
        assert!(super::STATUS_ICON_CONFIG.iter().all(|options| options.enabled));
        assert_eq!(super::status_icon_label(StatusIcon::Network), Some("NET"));
        assert_eq!(super::status_icon_label(StatusIcon::Volume), Some("VOL"));
        assert_eq!(super::status_icon_label(StatusIcon::Battery), Some("BAT"));
        assert_eq!(super::status_icon_label(StatusIcon::Bluetooth), Some("BT"));
    }

    #[test]
    fn bluetooth_device_battery_warning_uses_twenty_percent_threshold() {
        assert!(super::bt_battery_is_low(Some(0)));
        assert!(super::bt_battery_is_low(Some(20)));
        assert!(!super::bt_battery_is_low(Some(21)));
        assert!(!super::bt_battery_is_low(None));
    }

    #[test]
    fn command_output_is_captured_without_a_reader_thread() {
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "printf 'dwm-rs'"]),
            Duration::from_secs(2),
        )
        .expect("short command should complete");

        assert!(output.status.success());
        assert_eq!(output.stdout.as_slice(), b"dwm-rs");
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn command_timeout_kills_and_reaps_the_child() {
        let error = output_with_timeout(
            Command::new("sh").args(["-c", "exec sleep 5"]),
            Duration::from_millis(30),
        )
        .expect_err("long-running command should time out");

        assert_eq!(error.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn command_output_is_rejected_after_the_configured_limit() {
        let error = output_with_timeout(
            Command::new("sh").args(["-c", "exec yes x"]),
            Duration::from_secs(2),
        )
        .expect_err("unbounded command output should be rejected");

        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
}
