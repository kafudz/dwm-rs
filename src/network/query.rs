//! Battery (sysfs) and brightness (brightnessctl) state: parsing,
//! health/estimate formatting and the setters the popups drive.

use super::*;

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
pub(super) fn battery_capacity_uwh(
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

pub(super) fn battery_detail(b: Battery) -> String {
    format!("{}% \u{b7} {}", b.percent, b.state)
}

pub(super) fn format_battery_duration(secs: u32) -> String {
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

pub(super) const BATTERY_ESTIMATE_RESERVED: &str = "~99h 59m until empty";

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

pub(super) fn set_brightness(percent: u32) -> bool {
    let arg = format!("{percent}%");
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.brightness_cmd).args(["set", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}
