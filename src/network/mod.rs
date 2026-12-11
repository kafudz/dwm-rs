//! Network status for the bar and the network popup opened by clicking it.
//!
//! Status comes from NetworkManager's `nmcli`, with a `/sys/class/net`
//! fallback when it is missing. `nmcli` can block (for example while
//! NetworkManager restarts), so the bar never calls it from the event loop:
//! the clock/network ticker thread polls it and publishes the label on the
//! root window. Each textual status label opens the same popup as its former
//! icon, a short-lived child like the menu and the calendar: `dwm-rs --network`
//! (status, Wi-Fi, connection editor, Bluetooth), `--volume` and `--system`
//! (brightness, battery and the power and session buttons).

use std::borrow::Cow;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output as ProcessOutput, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{kill_process_group, Pid, Signal};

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
    exit_when_orphaned, keymap, keysym_to_char, mix, relay_click_to_wm, round_corners,
    PopupSession, WorkspaceWatch,
};
use crate::present;
use crate::util::{wait_for_x_input, Rect};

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
        // Isolate the helper and any descendants so timeout cleanup never
        // signals the window manager or another desktop application.
        .process_group(0)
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
            // The command exited, but a descendant still owns the pipe. Kill
            // the isolated process group before returning so it cannot leak.
            terminate_child_group(&child);
            let _ = child.wait();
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
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let deadline = Instant::now() + timeout;
    let mut delay = Duration::from_millis(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                // Back off: quick commands are noticed within a few ms, slow
                // ones cost at most 20 wake-ups a second.
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(50));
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

/// Kill the private process group created for a timed helper command.
///
/// All callers must set `Command::process_group(0)` before spawning. The
/// direct-child kill in `stop_child` remains as a fallback for commands that
/// deliberately leave their original process group.
fn terminate_child_group(child: &Child) {
    let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
        return;
    };
    if let Err(error) = kill_process_group(group, Signal::KILL) {
        if error != rustix::io::Errno::SRCH {
            tracing::debug!(pid = child.id(), %error, "could not terminate helper process group");
        }
    }
}

fn stop_child(child: &mut Child) -> io::Result<()> {
    terminate_child_group(child);
    match child.kill() {
        Ok(()) => {}
        // The process may already have exited (and been observed by
        // `try_wait`) while a descendant still remains in its process group.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
        Err(error) => {
            tracing::debug!(pid = child.id(), %error, "direct child kill fallback failed");
        }
    }
    child.wait().map(|_| ())
}

// Popup headings and other in-popup controls still use Nerd Font glyphs.
// The bar's network/volume/power status controls are rendered as text labels.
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
    output_with_timeout(
        Command::new(DEFAULT_CONFIG.nmcli_cmd).args(args),
        READ_COMMAND_TIMEOUT,
    )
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
        Command::new(DEFAULT_CONFIG.pactl_cmd)
            .args(args)
            .env("LC_ALL", "C"),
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
        Command::new(DEFAULT_CONFIG.pactl_cmd).args(["set-sink-volume", "@DEFAULT_SINK@", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn set_microphone(percent: u32) -> bool {
    let arg = format!("{}%", percent.min(100));
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args([
            "set-source-volume",
            "@DEFAULT_SOURCE@",
            &arg,
        ]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn toggle_mute() -> bool {
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args(["set-sink-mute", "@DEFAULT_SINK@", "toggle"]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn toggle_microphone_mute() -> bool {
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args([
            "set-source-mute",
            "@DEFAULT_SOURCE@",
            "toggle",
        ]),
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
    /// Energy the battery holds when full today, in micro-watt-hours.
    pub full_uwh: Option<u64>,
    /// Energy it held when new (design capacity), in micro-watt-hours.
    pub design_uwh: Option<u64>,
    /// Charge cycles reported by the kernel, when the driver exposes them.
    pub cycles: Option<u32>,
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
        full_uwh: None,
        design_uwh: None,
        cycles: None,
    })
}

/// Size and wear data from `power_supply` counters, as
/// `(full µWh, design µWh)`. Some drivers report energy (µWh), others charge
/// (µAh); charge is converted with the design voltage.
fn battery_capacity_uwh(
    energy_full: Option<u64>,
    energy_design: Option<u64>,
    charge_full: Option<u64>,
    charge_design: Option<u64>,
    voltage_design_uv: Option<u64>,
) -> (Option<u64>, Option<u64>) {
    let positive = |v: Option<u64>| v.filter(|&v| v > 0);
    if positive(energy_full).is_some() || positive(energy_design).is_some() {
        return (positive(energy_full), positive(energy_design));
    }
    let Some(volts) = positive(voltage_design_uv) else {
        return (None, None);
    };
    let convert =
        |charge: Option<u64>| positive(charge).map(|c| c.saturating_mul(volts) / 1_000_000);
    (convert(charge_full), convert(charge_design))
}

/// Battery health: current full capacity as a percentage of design capacity.
pub fn battery_health_percent(b: Battery) -> Option<u32> {
    let (full, design) = (b.full_uwh?, b.design_uwh?);
    if design == 0 {
        return None;
    }
    let percent = full.saturating_mul(100).saturating_add(design / 2) / design;
    u32::try_from(percent).ok()
}

fn format_wh(uwh: u64) -> String {
    let tenths = (uwh + 50_000) / 100_000;
    format!("{}.{} Wh", tenths / 10, tenths % 10)
}

/// "Size" row: today's full capacity, with the design capacity when known.
pub fn battery_size_text(b: Battery) -> String {
    match (b.full_uwh, b.design_uwh) {
        (Some(full), Some(design)) => {
            format!("Size {} (design {})", format_wh(full), format_wh(design))
        }
        (Some(full), None) => format!("Size {}", format_wh(full)),
        (None, Some(design)) => format!("Size {} (design)", format_wh(design)),
        (None, None) => "Size unavailable".to_owned(),
    }
}

/// "Health" row: wear as a percentage, plus the cycle count when exposed.
pub fn battery_health_text(b: Battery) -> String {
    let mut text = match battery_health_percent(b) {
        Some(percent) => format!("Health {percent}%"),
        None => "Health unavailable".to_owned(),
    };
    if let Some(cycles) = b.cycles.filter(|&c| c > 0) {
        text.push_str(&format!(" \u{b7} {cycles} cycles"));
    }
    text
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

    let mut battery = parse_battery_with_estimates(&capacity, &status, empty, full)?;
    let (full_uwh, design_uwh) = battery_capacity_uwh(
        read_sysfs_u64(&dir, "energy_full"),
        read_sysfs_u64(&dir, "energy_full_design"),
        read_sysfs_u64(&dir, "charge_full"),
        read_sysfs_u64(&dir, "charge_full_design"),
        read_sysfs_u64(&dir, "voltage_min_design"),
    );
    battery.full_uwh = full_uwh;
    battery.design_uwh = design_uwh;
    battery.cycles = read_sysfs_u64(&dir, "cycle_count").and_then(|c| u32::try_from(c).ok());
    Some(battery)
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
        Command::new(DEFAULT_CONFIG.brightness_cmd).arg("-m"),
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
        Command::new(DEFAULT_CONFIG.brightness_cmd).args(["set", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn network_status_label(icon: &str) -> &'static str {
    if icon == ICON_WIFI {
        "WIFI"
    } else if icon == ICON_WIRED {
        "LAN"
    } else if icon == ICON_CONNECTING {
        "WAIT"
    } else {
        "OFF"
    }
}

pub fn status_text() -> String {
    let network_icon = match nmcli(&[
        "-t",
        "-f",
        "DEVICE,TYPE,STATE,CONNECTION",
        "device",
        "status",
    ]) {
        Some(text) => summarize(&parse_devices(&text)),
        None => sysfs_summary(),
    };
    let mut text = network_status_label(network_icon).to_owned();
    if let Some(volume) = read_volume() {
        text.push_str(if volume.muted { " MUTE" } else { " VOL" });
    }
    if read_battery().is_some() {
        // `PWR` deliberately avoids bringing back the old `BAT` label or a
        // percentage field; the same system popup remains attached to it.
        text.push_str(" PWR");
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
    BatteryInfo,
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
        return Command::new(DEFAULT_CONFIG.lock_cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(reap_in_background)
            .map_err(|err| anyhow!("could not start {}: {err}", DEFAULT_CONFIG.lock_cmd));
    }

    let mut cmd = match action {
        Power::Lock => return Err(anyhow!("lock is started before this point")),
        Power::Logout => {
            let mut cmd = Command::new(DEFAULT_CONFIG.loginctl_cmd);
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
            let mut cmd = Command::new(DEFAULT_CONFIG.systemctl_cmd);
            cmd.arg("reboot");
            cmd
        }
        Power::Shutdown => {
            let mut cmd = Command::new(DEFAULT_CONFIG.systemctl_cmd);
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

/// Transfer a fire-and-forget child to the process-wide child reaper. A
/// dropped `Child` alone is not waited, so every detached helper must pass
/// through this function.
pub(crate) fn reap_in_background(child: Child) {
    crate::children::reap(child);
}

fn start_wifi_rescan() {
    if let Ok(child) = Command::new(DEFAULT_CONFIG.nmcli_cmd)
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
        DEFAULT_CONFIG.nmcli_cmd,
        &["radio", "wifi", if enabled { "on" } else { "off" }],
    )
}

fn run_wifi_disconnect(device: Option<&str>, ssid: &str) -> Result<()> {
    if let Some(device) = device {
        checked_command(DEFAULT_CONFIG.nmcli_cmd, &["device", "disconnect", device])
    } else {
        checked_command(
            DEFAULT_CONFIG.nmcli_cmd,
            &["connection", "down", "id", ssid],
        )
    }
}

fn try_wifi_connect(ssid: &str) -> Result<bool> {
    match status_with_timeout(
        Command::new(DEFAULT_CONFIG.nmcli_cmd).args(["device", "wifi", "connect", ssid]),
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

fn connect_with_password(ssid: &str, password: &[u8]) -> Result<()> {
    let existed = saved_profile_exists(ssid);
    let mut child = Command::new(DEFAULT_CONFIG.nmcli_cmd)
        .args(["--ask", "device", "wifi", "connect", ssid])
        .process_group(0)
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
        let _ = stdin.write_all(password);
        let _ = stdin.write_all(b"\n");
    }
    let deadline = Instant::now() + PASSWORD_CONNECT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = stop_child(&mut child);
                return Err(anyhow!("connecting to {ssid} timed out"));
            }
            Err(err) => {
                let _ = stop_child(&mut child);
                return Err(anyhow!("could not wait for nmcli: {err}"));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    if !existed {
        let _ = checked_command(
            DEFAULT_CONFIG.nmcli_cmd,
            &["connection", "delete", "id", ssid],
        );
    }
    Err(anyhow!("could not connect to {ssid}; check the password"))
}

pub(crate) fn report_action_error(action: &str, error: anyhow::Error) {
    let message = error.to_string();
    match Command::new(DEFAULT_CONFIG.notify_cmd)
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

mod popup;

#[cfg(test)]
pub(crate) use self::popup::{bt_battery_is_low, draw_bordered_box};
pub use self::popup::{parse_cli, run, status_label_foreground, status_label_kind, StatusIcon};

#[cfg(test)]
mod process_tests {
    use super::{draw_bordered_box, output_with_timeout};
    use std::io::ErrorKind;
    use std::process::Command;
    use std::time::Duration;

    #[test]
    fn textual_status_labels_keep_their_popup_actions_and_state_colors() {
        use super::{status_label_foreground, status_label_kind, StatusIcon};

        assert_eq!(status_label_kind("WIFI"), Some(StatusIcon::Network));
        assert_eq!(status_label_kind("LAN"), Some(StatusIcon::Network));
        assert_eq!(status_label_kind("WAIT"), Some(StatusIcon::Network));
        assert_eq!(status_label_kind("OFF"), Some(StatusIcon::Network));
        assert_eq!(status_label_kind("VOL"), Some(StatusIcon::Volume));
        assert_eq!(status_label_kind("MUTE"), Some(StatusIcon::Volume));
        assert_eq!(status_label_kind("PWR"), Some(StatusIcon::Battery));
        assert_eq!(status_label_kind("BT"), Some(StatusIcon::Bluetooth));
        assert_eq!(status_label_kind("CPU"), None);
        assert_eq!(status_label_foreground("OFF", 0xffffff), 0xff5f5f);
        assert_eq!(status_label_foreground("WAIT", 0xffffff), 0xffd75f);
        assert_eq!(status_label_foreground("MUTE", 0xffffff), 0x808080);
        assert_eq!(status_label_foreground("WIFI", 0x123456), 0x123456);
    }

    #[test]
    fn network_states_are_converted_to_readable_labels() {
        use super::{network_status_label, ICON_CONNECTING, ICON_OFFLINE, ICON_WIFI, ICON_WIRED};

        assert_eq!(network_status_label(ICON_WIFI), "WIFI");
        assert_eq!(network_status_label(ICON_WIRED), "LAN");
        assert_eq!(network_status_label(ICON_CONNECTING), "WAIT");
        assert_eq!(network_status_label(ICON_OFFLINE), "OFF");
    }

    #[test]
    fn battery_capacity_prefers_energy_and_converts_charge() {
        use super::battery_capacity_uwh as cap;
        assert_eq!(
            cap(Some(41_600_000), Some(45_000_000), None, None, None),
            (Some(41_600_000), Some(45_000_000))
        );
        // 3 000 000 µAh at 11.4 V = 34.2 Wh.
        assert_eq!(
            cap(
                None,
                None,
                Some(3_000_000),
                Some(3_500_000),
                Some(11_400_000)
            ),
            (Some(34_200_000), Some(39_900_000))
        );
        assert_eq!(cap(None, None, Some(3_000_000), None, None), (None, None));
        assert_eq!(cap(Some(0), Some(0), None, None, None), (None, None));
    }

    #[test]
    fn battery_health_and_size_text() {
        let mut b = super::parse_battery("80", "Discharging").expect("battery");
        assert_eq!(super::battery_health_text(b), "Health unavailable");
        assert_eq!(super::battery_size_text(b), "Size unavailable");
        b.full_uwh = Some(41_600_000);
        b.design_uwh = Some(45_000_000);
        b.cycles = Some(312);
        assert_eq!(super::battery_health_percent(b), Some(92));
        assert_eq!(
            super::battery_health_text(b),
            "Health 92% \u{b7} 312 cycles"
        );
        assert_eq!(super::battery_size_text(b), "Size 41.6 Wh (design 45.0 Wh)");
        b.design_uwh = Some(0);
        assert_eq!(super::battery_health_percent(b), None);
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

    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let end = stat.rfind(')')?;
        stat[end + 1..].split_whitespace().next()?.chars().next()
    }

    #[test]
    fn exited_helper_cannot_leave_a_descendant_holding_stdout_open() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_nanos();
        let pid_file = std::env::temp_dir().join(format!(
            "dwm-rs-command-descendant-{}-{nonce}.pid",
            std::process::id()
        ));
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "sleep 30 & echo $! > \"$DWM_RS_TEST_CHILD_PID_FILE\"; exit 0",
            ])
            .env("DWM_RS_TEST_CHILD_PID_FILE", &pid_file);

        let error = output_with_timeout(&mut command, Duration::from_secs(2))
            .expect_err("an inherited pipe should be closed after its grace period");
        assert_eq!(error.kind(), ErrorKind::TimedOut);

        let pid_text = std::fs::read_to_string(&pid_file).expect("child PID was recorded");
        let child_pid = pid_text.trim().parse::<u32>().expect("valid child PID");
        let _ = std::fs::remove_file(&pid_file);

        // A killed grandchild may briefly remain as a zombie until the system
        // reaper adopts it. It must not remain runnable after this call.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match proc_state(child_pid) {
                None | Some('Z') => break,
                Some(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Some(state) => {
                    panic!("helper descendant {child_pid} is still running (state {state})");
                }
            }
        }
    }

    #[test]
    fn bordered_box_has_an_outline_a_face_and_cut_corners() {
        const BG: u32 = 0x0010_1010;
        const EDGE: u32 = 0x00aa_aaaa;
        const FACE: u32 = 0x0033_3333;
        let (w, h) = (24u32, 20u32);
        let mut px = vec![BG; (w * h) as usize];
        draw_bordered_box(&mut px, w, h, (2, 2, 20, 16), 1, FACE, EDGE, BG);
        let at = |x: u32, y: u32| px[(y * w + x) as usize];
        // Outline on all four sides, face inside, background outside.
        assert_eq!(at(12, 2), EDGE, "top edge");
        assert_eq!(at(12, 17), EDGE, "bottom edge");
        assert_eq!(at(2, 10), EDGE, "left edge");
        assert_eq!(at(21, 10), EDGE, "right edge");
        assert_eq!(at(12, 10), FACE, "face");
        assert_eq!(at(1, 10), BG, "outside left");
        assert_eq!(at(12, 1), BG, "outside above");
        // The outer corner pixel is cut to the background.
        assert_eq!(at(2, 2), BG, "corner");
        // The face does not reach the outline.
        assert_eq!(at(3, 3), EDGE, "inner corner blends into the outline");
        // A thicker outline grows inward.
        let mut px = vec![BG; (w * h) as usize];
        draw_bordered_box(&mut px, w, h, (2, 2, 20, 16), 2, FACE, EDGE, BG);
        assert_eq!(px[(3 * w + 12) as usize], EDGE);
        assert_eq!(px[(4 * w + 12) as usize], FACE);
    }

    #[test]
    fn bordered_box_survives_tiny_sizes() {
        let (w, h) = (8u32, 8u32);
        let mut px = vec![0u32; (w * h) as usize];
        // Thicker than the box: everything becomes outline, nothing panics.
        draw_bordered_box(&mut px, w, h, (1, 1, 3, 3), 5, 1, 2, 0);
        draw_bordered_box(&mut px, w, h, (6, 6, 5, 5), 1, 1, 2, 0);
        draw_bordered_box(&mut px, w, h, (-3, -3, 4, 4), 1, 1, 2, 0);
        // A 3 px box has a 1 px outline around a single face pixel.
        assert_eq!(px[(w + 1) as usize], 2);
        assert_eq!(px[(2 * w + 2) as usize], 1);
    }
}
