//! Bluetooth control through BlueZ's `bluetoothctl`.
//!
//! This module holds everything that is not drawing: parsing `bluetoothctl`
//! output, reading the adapter and device state, and the actions behind the
//! popup (power, scan, connect, disconnect, forget, and pairing).
//!
//! Pairing runs one interactive `bluetoothctl` session on pipes with a
//! `NoInputNoOutput` agent ("just works"), which is what headphones, speakers,
//! keyboards and mice use. A device that insists on a passkey is reported as a
//! failed pairing instead of being confirmed blindly.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

use crate::network::{output_with_timeout, report_action_error, ACTION_COMMAND_TIMEOUT};

/// nf-md-bluetooth, nf-md-bluetooth_connect, nf-md-bluetooth_off.
pub const ICON_BT: &str = "\u{f00af}";
pub const ICON_BT_CONNECTED: &str = "\u{f00b1}";
pub const ICON_BT_OFF: &str = "\u{f00b2}";

/// Lightweight adapter state used by the bar ticker. Unlike `read_state`,
/// this deliberately avoids querying every paired/nearby device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarStatus {
    PoweredOff,
    Idle,
    Connected,
}

impl BarStatus {
    pub const fn icon(self) -> &'static str {
        match self {
            Self::PoweredOff => ICON_BT_OFF,
            Self::Idle => ICON_BT,
            Self::Connected => ICON_BT_CONNECTED,
        }
    }
}

/// Reads are cheap local D-Bus round trips, but never let a wedged `bluetoothd`
/// freeze the bar or a popup.
const READ_TIMEOUT: Duration = Duration::from_millis(1800);
/// A scan stops by itself, so a forgotten popup cannot leave the radio busy.
const SCAN_SECONDS: &str = "20";
/// Pairing waits for the remote device, which may need a moment to answer.
const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const AGENT_TIMEOUT: Duration = Duration::from_secs(4);
/// Devices past this count are ignored: a crowded room must not make the
/// popup taller than the screen or slow its refresh.
const MAX_DEVICES: usize = 24;
/// Limit concurrent D-Bus device lookups so a busy Bluetooth cache cannot
/// create dozens of helper processes and threads at once.
const MAX_CONCURRENT_DEVICE_QUERIES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtDevice {
    pub addr: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    /// BlueZ icon name, for example `audio-headset` or `input-keyboard`.
    pub icon: String,
    /// Battery percentage when the device reports one.
    pub battery: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BtState {
    pub powered: bool,
    pub discovering: bool,
    pub devices: Vec<BtDevice>,
}

/// The one operation that is in flight (pairing and connecting take seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOp {
    pub addr: String,
    pub label: &'static str,
}

pub type Pending = Arc<Mutex<Option<PendingOp>>>;

pub fn pending_op(pending: &Pending) -> Option<PendingOp> {
    pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

// ---------------------------------------------------------------- parsing

/// True for `AA:BB:CC:DD:EE:FF`. Addresses end up as command arguments, so
/// anything else is rejected rather than passed on.
pub fn is_addr(text: &str) -> bool {
    let parts: Vec<&str> = text.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Remove terminal colour escapes and other control characters that
/// `bluetoothctl` mixes into its output.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else if !c.is_control() || c == '\t' || c == '\n' {
            out.push(c);
        }
    }
    out
}

/// `(powered, discovering)` from `bluetoothctl show`, or `None` when there is
/// no adapter (the command then prints "No default controller available").
pub fn parse_show(text: &str) -> Option<(bool, bool)> {
    let text = strip_ansi(text);
    if !text
        .lines()
        .any(|l| l.trim_start().starts_with("Controller "))
    {
        return None;
    }
    let flag = |key: &str| {
        text.lines()
            .filter_map(|l| l.trim().strip_prefix(key))
            .any(|v| v.trim() == "yes")
    };
    Some((flag("Powered:"), flag("Discovering:")))
}

/// `(address, name)` pairs from `bluetoothctl devices`.
pub fn parse_device_list(text: &str) -> Vec<(String, String)> {
    strip_ansi(text)
        .lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("Device ")?;
            let (addr, name) = rest.split_once(' ').unwrap_or((rest, ""));
            is_addr(addr).then(|| (addr.to_owned(), name.trim().to_owned()))
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub icon: String,
    pub battery: Option<u8>,
}

/// Fields of `bluetoothctl info <addr>`.
pub fn parse_info(text: &str) -> DeviceInfo {
    let text = strip_ansi(text);
    let mut info = DeviceInfo::default();
    let mut alias = String::new();
    let mut name = String::new();
    for l in text.lines() {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("Alias:") {
            alias = v.trim().to_owned();
        } else if let Some(v) = l.strip_prefix("Name:") {
            name = v.trim().to_owned();
        } else if let Some(v) = l.strip_prefix("Paired:") {
            info.paired = v.trim() == "yes";
        } else if let Some(v) = l.strip_prefix("Connected:") {
            info.connected = v.trim() == "yes";
        } else if let Some(v) = l.strip_prefix("Icon:") {
            info.icon = v.trim().to_owned();
        } else if let Some(v) = l.strip_prefix("Battery Percentage:") {
            // `0x55 (85)`
            info.battery = v
                .rsplit('(')
                .next()
                .and_then(|n| n.trim_end_matches(')').trim().parse::<u8>().ok())
                .filter(|p| *p <= 100);
        }
    }
    info.name = if alias.is_empty() { name } else { alias };
    info
}

/// BlueZ names an unnamed device after its address with dashes.
fn is_placeholder_name(name: &str, addr: &str) -> bool {
    name.is_empty() || name == addr.replace(':', "-") || name == addr
}

/// Paired devices first (connected ahead of the rest), then nearby ones, each
/// group alphabetical.
fn sort_devices(devices: &mut [BtDevice]) {
    devices.sort_by(|a, b| {
        (!a.paired, !a.connected, a.name.to_lowercase()).cmp(&(
            !b.paired,
            !b.connected,
            b.name.to_lowercase(),
        ))
    });
}

// ------------------------------------------------------------------ reads

fn bluetoothctl(args: &[&str]) -> Option<String> {
    output_with_timeout(Command::new("bluetoothctl").args(args), READ_TIMEOUT)
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
}

/// Cheap status probe for the always-on bar. `devices Connected` avoids the
/// per-device `info` calls used by the full popup and therefore keeps the
/// five-second status refresh bounded to two short BlueZ commands.
/// Return the first connected device's friendly name for the compact bar.
/// This remains a bounded BlueZ query and is called only by the background status worker.
pub fn read_bar_device_name() -> Option<String> {
    let text = bluetoothctl(&["devices", "Connected"])?;
    parse_device_list(&text).into_iter().next().map(|(_, name)| {
        let name = name.chars().filter(|c| !c.is_control()).take(18).collect::<String>();
        if name.is_empty() { "Connected".to_owned() } else { name }
    })
}

pub fn read_bar_status() -> Option<BarStatus> {
    let (powered, _) = parse_show(&bluetoothctl(&["show"])?)?;
    if !powered {
        return Some(BarStatus::PoweredOff);
    }
    let connected = bluetoothctl(&["devices", "Connected"])
        .map(|text| !parse_device_list(&text).is_empty())
        .unwrap_or(false);
    Some(if connected {
        BarStatus::Connected
    } else {
        BarStatus::Idle
    })
}

/// Adapter and device state. `None` when there is no adapter or no
/// `bluetoothctl`. Devices are only listed while the adapter is powered.
pub fn read_state() -> Option<BtState> {
    let (powered, discovering) = parse_show(&bluetoothctl(&["show"])?)?;
    let mut state = BtState {
        powered,
        discovering,
        devices: Vec::new(),
    };
    if !powered {
        return Some(state);
    }
    let list = parse_device_list(&bluetoothctl(&["devices"]).unwrap_or_default());
    let tasks: VecDeque<_> = list
        .into_iter()
        .take(MAX_DEVICES)
        .enumerate()
        .map(|(index, (addr, name))| (index, addr, name))
        .collect();
    let worker_count = tasks.len().min(MAX_CONCURRENT_DEVICE_QUERIES);
    let mut infos: Vec<(usize, String, String, DeviceInfo)> = thread::scope(|scope| {
        let tasks = Arc::new(Mutex::new(tasks));
        let (tx, rx) = mpsc::channel();
        let mut workers = Vec::with_capacity(worker_count);
        for worker_index in 0..worker_count {
            let tasks = Arc::clone(&tasks);
            let tx = tx.clone();
            let worker = thread::Builder::new()
                .name(format!("dwm-rs-bt-info-{worker_index}"))
                .spawn_scoped(scope, move || loop {
                    let task = tasks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop_front();
                    let Some((index, addr, name)) = task else {
                        break;
                    };
                    let info = bluetoothctl(&["info", &addr])
                        .map(|text| parse_info(&text))
                        .unwrap_or_default();
                    if tx.send((index, addr, name, info)).is_err() {
                        break;
                    }
                });
            match worker {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    tracing::warn!("could not start Bluetooth info worker: {error}");
                }
            }
        }
        drop(tx);
        let infos = rx.into_iter().collect();
        for worker in workers {
            let _ = worker.join();
        }
        infos
    });
    // Worker completion order varies with D-Bus response time. Restore the
    // original discovery order before the stable user-facing sort below.
    infos.sort_unstable_by_key(|(index, _, _, _)| *index);
    for (_, addr, list_name, info) in infos {
        let name = if info.name.is_empty() {
            list_name
        } else {
            info.name
        };
        // Anonymous LE advertisers are noise unless the user paired them.
        if !info.paired && is_placeholder_name(&name, &addr) {
            continue;
        }
        let name = if name.is_empty() { addr.clone() } else { name };
        state.devices.push(BtDevice {
            addr,
            name,
            paired: info.paired,
            connected: info.connected,
            icon: info.icon,
            battery: info.battery,
        });
    }
    sort_devices(&mut state.devices);
    state.devices.truncate(MAX_DEVICES);
    Some(state)
}

// ---------------------------------------------------------------- actions

fn check_output(args: &[&str], ok_marker: &str, what: &str) -> Result<()> {
    let out = output_with_timeout(
        Command::new("bluetoothctl").args(args),
        ACTION_COMMAND_TIMEOUT + Duration::from_secs(12),
    )
    .map_err(|err| anyhow!("bluetoothctl did not complete: {err}"))?;
    let text = strip_ansi(&String::from_utf8_lossy(&out.stdout));
    if text.contains(ok_marker) {
        return Ok(());
    }
    let detail = text
        .lines()
        .rev()
        .find(|l| l.contains("Failed") || l.contains("Error") || l.contains("not available"))
        .map(|l| l.trim().to_owned())
        .unwrap_or_else(|| format!("{what} failed"));
    Err(anyhow!("{detail}"))
}

/// Switch the adapter on or off. Switching on first lifts a software rfkill
/// block, the usual reason `power on` fails on laptops.
pub fn set_power(on: bool) -> Result<()> {
    if on {
        let _ = Command::new("rfkill")
            .args(["unblock", "bluetooth"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    check_output(
        &["power", if on { "on" } else { "off" }],
        if on {
            "power on succeeded"
        } else {
            "power off succeeded"
        },
        "power",
    )
}

/// Discover nearby devices for a bounded time. The returned child is the scan;
/// killing it stops discovery.
pub fn start_scan() -> std::io::Result<Child> {
    Command::new("bluetoothctl")
        .args(["--timeout", SCAN_SECONDS, "scan", "on"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

pub fn connect(addr: &str) -> Result<()> {
    require_addr(addr)?;
    check_output(&["connect", addr], "Connection successful", "connect")
}

pub fn disconnect(addr: &str) -> Result<()> {
    require_addr(addr)?;
    check_output(
        &["disconnect", addr],
        "Successful disconnected",
        "disconnect",
    )
}

/// Forget a device: unpair it and drop it from BlueZ's cache.
pub fn forget(addr: &str) -> Result<()> {
    require_addr(addr)?;
    check_output(&["remove", addr], "Device has been removed", "remove")
}

fn require_addr(addr: &str) -> Result<()> {
    if is_addr(addr) {
        Ok(())
    } else {
        Err(anyhow!("invalid Bluetooth address"))
    }
}

/// Run `job` on a worker thread while `pending` shows what is happening. Only
/// one operation runs at a time; a second request is ignored.
pub fn spawn_op(
    pending: &Pending,
    addr: String,
    label: &'static str,
    what: &'static str,
    job: impl FnOnce(&str) -> Result<()> + Send + 'static,
) {
    {
        let mut slot = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return;
        }
        *slot = Some(PendingOp {
            addr: addr.clone(),
            label,
        });
    }
    let pending = Arc::clone(pending);
    thread::spawn(move || {
        let result = job(&addr);
        *pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        if let Err(err) = result {
            report_action_error(what, err);
        }
    });
}

// ---------------------------------------------------------------- pairing

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairEvent {
    AgentReady,
    Paired,
    PairFailed(String),
    Connected,
    ConnectFailed(String),
}

/// Interpret one line of interactive `bluetoothctl` output.
pub fn classify_line(line: &str) -> Option<PairEvent> {
    let l = strip_ansi(line);
    let l = l.trim();
    if l.contains("Agent registered") || l.contains("Agent is already registered") {
        Some(PairEvent::AgentReady)
    } else if l.contains("Pairing successful") {
        Some(PairEvent::Paired)
    } else if let Some(pos) = l.find("Failed to pair") {
        // A device that is already paired is not a failure.
        if l.contains("AlreadyExists") {
            Some(PairEvent::Paired)
        } else {
            Some(PairEvent::PairFailed(failure_text(&l[pos..])))
        }
    } else if l.contains("Connection successful") {
        Some(PairEvent::Connected)
    } else {
        l.find("Failed to connect")
            .map(|pos| PairEvent::ConnectFailed(failure_text(&l[pos..])))
    }
}

/// `Failed to pair: org.bluez.Error.AuthenticationFailed` becomes a short
/// sentence for a notification.
fn failure_text(l: &str) -> String {
    let reason = l.split_once(": ").map_or(l, |(_, r)| r);
    let reason = reason.rsplit('.').next().unwrap_or(reason).trim();
    match reason {
        "AuthenticationFailed" | "AuthenticationRejected" | "AuthenticationCanceled" => {
            "pairing was rejected (the device may need a passkey)".to_owned()
        }
        "AuthenticationTimeout" | "ConnectionAttemptFailed" | "Timeout" => {
            "the device did not answer; put it in pairing mode and try again".to_owned()
        }
        "" => "pairing failed".to_owned(),
        other => other.to_owned(),
    }
}

/// Wait for the first line that `pick` accepts, up to `timeout`.
fn wait_event<T>(
    rx: &Receiver<String>,
    timeout: Duration,
    pick: impl Fn(PairEvent) -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                if let Some(found) = classify_line(&line).and_then(&pick) {
                    return Some(found);
                }
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn send(stdin: &mut ChildStdin, command: &str) -> Result<()> {
    writeln!(stdin, "{command}")
        .and_then(|()| stdin.flush())
        .map_err(|err| anyhow!("lost the bluetoothctl session: {err}"))
}

fn drive_pairing(stdin: &mut ChildStdin, rx: &Receiver<String>, addr: &str) -> Result<()> {
    send(stdin, "agent NoInputNoOutput")?;
    // Proceed after the timeout too: some versions stay quiet.
    let _ = wait_event(rx, AGENT_TIMEOUT, |e| {
        (e == PairEvent::AgentReady).then_some(())
    });
    send(stdin, "default-agent")?;
    send(stdin, &format!("pair {addr}"))?;
    let paired = wait_event(rx, PAIR_TIMEOUT, |e| match e {
        PairEvent::Paired => Some(Ok(())),
        PairEvent::PairFailed(reason) => Some(Err(reason)),
        _ => None,
    });
    match paired {
        Some(Ok(())) => {}
        Some(Err(reason)) => return Err(anyhow!("{reason}")),
        None => return Err(anyhow!("pairing timed out")),
    }
    send(stdin, &format!("trust {addr}"))?;
    send(stdin, &format!("connect {addr}"))?;
    let connected = wait_event(rx, CONNECT_TIMEOUT, |e| match e {
        PairEvent::Connected => Some(Ok(())),
        PairEvent::ConnectFailed(reason) => Some(Err(reason)),
        _ => None,
    });
    match connected {
        Some(Ok(())) => Ok(()),
        // Paired and trusted is still progress; say what is left to do.
        Some(Err(reason)) => Err(anyhow!("paired, but could not connect: {reason}")),
        None => Err(anyhow!("paired, but connecting timed out")),
    }
}

/// Pair, trust and connect a device that is currently in BlueZ's cache.
pub fn pair_and_connect(addr: &str) -> Result<()> {
    require_addr(addr)?;
    let mut child = Command::new("bluetoothctl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| anyhow!("could not start bluetoothctl: {err}"))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(anyhow!("bluetoothctl pipes were not created"));
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let result = drive_pairing(&mut stdin, &rx, addr);
    // Ask for a clean exit, then make sure the session cannot linger.
    let _ = send(&mut stdin, "quit");
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return result;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_validation_rejects_anything_but_a_mac() {
        assert!(is_addr("AA:BB:CC:DD:EE:0f"));
        assert!(!is_addr("AA:BB:CC:DD:EE"));
        assert!(!is_addr("AA:BB:CC:DD:EE:GG"));
        assert!(!is_addr("--help"));
        assert!(!is_addr("AA:BB:CC:DD:EE:FF; reboot"));
    }

    #[test]
    fn ansi_and_control_characters_are_removed() {
        assert_eq!(
            strip_ansi("\u{1b}[0;94m[CHG]\u{1b}[0m Device\u{1}x\r"),
            "[CHG] Devicex"
        );
    }

    #[test]
    fn show_parser_reads_power_and_scan_state() {
        let on = "Controller AA:BB:CC:DD:EE:FF (public)\n\tName: laptop\n\tPowered: yes\n\tDiscovering: no\n";
        assert_eq!(parse_show(on), Some((true, false)));
        let scanning =
            "Controller AA:BB:CC:DD:EE:FF (public)\n\tPowered: yes\n\tDiscovering: yes\n";
        assert_eq!(parse_show(scanning), Some((true, true)));
        let off = "Controller AA:BB:CC:DD:EE:FF (public)\n\tPowered: no\n";
        assert_eq!(parse_show(off), Some((false, false)));
        assert_eq!(parse_show("No default controller available\n"), None);
    }

    #[test]
    fn bar_status_uses_distinct_icons_for_adapter_states() {
        assert_ne!(BarStatus::PoweredOff.icon(), BarStatus::Idle.icon());
        assert_ne!(BarStatus::Idle.icon(), BarStatus::Connected.icon());
        assert_eq!(BarStatus::PoweredOff.icon(), ICON_BT_OFF);
        assert_eq!(BarStatus::Connected.icon(), ICON_BT_CONNECTED);
    }

    #[test]
    fn connected_device_filter_output_uses_the_existing_device_parser() {
        let text = "Device AA:BB:CC:DD:EE:01 Headphones\n";
        assert_eq!(parse_device_list(text).len(), 1);
        assert!(parse_device_list("\n").is_empty());
    }

    #[test]
    fn device_list_parser_keeps_names_with_spaces() {
        let text = "Device AA:BB:CC:DD:EE:01 WH-1000XM4\nDevice 11:22:33:44:55:66 My Phone 2\nbogus\nDevice zz Not a mac\n";
        assert_eq!(
            parse_device_list(text),
            vec![
                ("AA:BB:CC:DD:EE:01".to_owned(), "WH-1000XM4".to_owned()),
                ("11:22:33:44:55:66".to_owned(), "My Phone 2".to_owned()),
            ]
        );
    }

    #[test]
    fn info_parser_reads_state_icon_and_battery() {
        let text = "Device AA:BB:CC:DD:EE:01 (public)\n\tName: WH-1000XM4\n\tAlias: Headphones\n\tIcon: audio-headset\n\tPaired: yes\n\tTrusted: yes\n\tConnected: yes\n\tBattery Percentage: 0x55 (85)\n";
        let info = parse_info(text);
        assert_eq!(info.name, "Headphones");
        assert!(info.paired && info.connected);
        assert_eq!(info.icon, "audio-headset");
        assert_eq!(info.battery, Some(85));
        assert_eq!(parse_info("Name: x\n").battery, None);
    }

    #[test]
    fn unnamed_advertisers_are_placeholders() {
        assert!(is_placeholder_name("", "AA:BB:CC:DD:EE:01"));
        assert!(is_placeholder_name(
            "AA-BB-CC-DD-EE-01",
            "AA:BB:CC:DD:EE:01"
        ));
        assert!(!is_placeholder_name("Mouse", "AA:BB:CC:DD:EE:01"));
    }

    #[test]
    fn devices_sort_connected_then_paired_then_nearby() {
        let d = |name: &str, paired, connected| BtDevice {
            addr: "AA:BB:CC:DD:EE:01".into(),
            name: name.into(),
            paired,
            connected,
            icon: String::new(),
            battery: None,
        };
        let mut list = vec![
            d("zeta", false, false),
            d("beta", true, false),
            d("alpha", false, false),
            d("gamma", true, true),
        ];
        sort_devices(&mut list);
        let names: Vec<&str> = list.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["gamma", "beta", "alpha", "zeta"]);
    }

    #[test]
    fn pairing_output_is_classified() {
        assert_eq!(
            classify_line("\u{1b}[0;92m[bluetooth]\u{1b}[0m# Pairing successful"),
            Some(PairEvent::Paired)
        );
        assert_eq!(
            classify_line("Failed to pair: org.bluez.Error.AlreadyExists"),
            Some(PairEvent::Paired)
        );
        assert!(matches!(
            classify_line("Failed to pair: org.bluez.Error.AuthenticationFailed"),
            Some(PairEvent::PairFailed(reason)) if reason.contains("passkey")
        ));
        assert_eq!(
            classify_line("Connection successful"),
            Some(PairEvent::Connected)
        );
        assert!(matches!(
            classify_line("Failed to connect: org.bluez.Error.Failed"),
            Some(PairEvent::ConnectFailed(_))
        ));
        assert_eq!(
            classify_line("Agent registered"),
            Some(PairEvent::AgentReady)
        );
        assert_eq!(classify_line("[CHG] Device AA RSSI: -50"), None);
    }

    #[test]
    fn only_one_operation_runs_at_a_time() {
        let pending: Pending = Arc::default();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        spawn_op(
            &pending,
            "AA:BB:CC:DD:EE:01".into(),
            "Pairing",
            "test",
            move |_| {
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(())
            },
        );
        assert_eq!(pending_op(&pending).map(|p| p.label), Some("Pairing"));
        // A second request while busy must not replace the first.
        spawn_op(
            &pending,
            "11:22:33:44:55:66".into(),
            "Other",
            "test",
            |_| Ok(()),
        );
        assert_eq!(
            pending_op(&pending).map(|p| p.addr),
            Some("AA:BB:CC:DD:EE:01".to_owned())
        );
        let _ = release_tx.send(());
        for _ in 0..100 {
            if pending_op(&pending).is_none() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("operation never finished");
    }
}
