//! Configurable, Polybar-inspired status modules.
//!
//! The module list is compile-time configurable in `MODULES` below. Built-in
//! collectors read procfs/sysfs; script modules execute an argv vector (never a
//! shell command) with a bounded runtime. All sampling happens on the ticker
//! worker, not in the X11 event loop. No unsafe Rust is used.

use std::fs;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy)]
pub enum ModuleKind {
    Cpu,
    Memory,
    Battery,
    /// Run a program without a shell. Arguments are passed literally.
    Script { argv: &'static [&'static str], timeout_ms: u64 },
}

#[derive(Debug, Clone, Copy)]
pub struct ModuleSpec {
    pub name: &'static str,
    pub icon: &'static str,
    pub alignment: Alignment,
    pub interval: Duration,
    pub kind: ModuleKind,
}

/// Edit this list to configure the bar's modules, their icons, placement and
/// refresh intervals. Script examples use absolute executable paths and argv.
pub const MODULES: &[ModuleSpec] = &[
    ModuleSpec { name: "cpu", icon: "CPU", alignment: Alignment::Right, interval: Duration::from_secs(2), kind: ModuleKind::Cpu },
    ModuleSpec { name: "memory", icon: "MEM", alignment: Alignment::Right, interval: Duration::from_secs(2), kind: ModuleKind::Memory },
    ModuleSpec { name: "battery", icon: "BAT", alignment: Alignment::Right, interval: Duration::from_secs(10), kind: ModuleKind::Battery },
    // Example custom module; uncomment and edit to enable:
    // ModuleSpec { name: "volume", icon: "VOL", alignment: Alignment::Right, interval: Duration::from_secs(3), kind: ModuleKind::Script { argv: &["/usr/bin/wpctl", "get-volume", "@DEFAULT_AUDIO_SINK@"], timeout_ms: 700 } },
];

#[derive(Default)]
pub struct Sampler {
    previous_cpu: Option<(u64, u64)>,
    last_sample: Vec<Option<Instant>>,
    last_values: Vec<String>,
}

impl Sampler {
    /// Sample due modules and return their current display string. Modules are
    /// grouped in left/center/right order; groups are separated by a small gap.
    pub fn sample(&mut self) -> String {
        if self.last_sample.len() != MODULES.len() {
            self.last_sample = vec![None; MODULES.len()];
            self.last_values = vec![String::new(); MODULES.len()];
        }
        let now = Instant::now();
        for (index, module) in MODULES.iter().enumerate() {
            let due = self.last_sample[index]
                .map(|last| now.saturating_duration_since(last) >= module.interval)
                .unwrap_or(true);
            if !due { continue; }
            let value = match module.kind {
                ModuleKind::Cpu => self.cpu_percent().map(|v| format!("{v:>2}%")),
                ModuleKind::Memory => memory_percent().map(|v| format!("{v:>2}%")),
                ModuleKind::Battery => battery_percent().map(|(v, charging)| format!("{v:>2}%{}", if charging { "+" } else { "" })),
                ModuleKind::Script { argv, timeout_ms } => run_script(argv, timeout_ms),
            };
            if let Some(value) = value {
                let value = sanitize_display_value(&value);
                self.last_values[index] = if value.is_empty() { String::new() } else { format!("{} {value}", module.icon) };
            } else {
                self.last_values[index].clear();
            }
            self.last_sample[index] = Some(now);
        }

        let mut groups: [Vec<&str>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for (module, value) in MODULES.iter().zip(self.last_values.iter()) {
            if value.is_empty() { continue; }
            let slot = match module.alignment { Alignment::Left => 0, Alignment::Center => 1, Alignment::Right => 2 };
            groups[slot].push(value.as_str());
        }
        groups.iter().map(|group| group.join("  ")).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("     ")
    }

    fn cpu_percent(&mut self) -> Option<u8> {
        let line = fs::read_to_string("/proc/stat").ok()?;
        let first = line.lines().find(|line| line.starts_with("cpu "))?;
        let mut values = first.split_whitespace().skip(1).map(str::parse::<u64>);
        let user = values.next()?.ok()?;
        let nice = values.next()?.ok()?;
        let system = values.next()?.ok()?;
        let idle = values.next()?.ok()?;
        let iowait = values.next().and_then(Result::ok).unwrap_or(0);
        let irq = values.next().and_then(Result::ok).unwrap_or(0);
        let softirq = values.next().and_then(Result::ok).unwrap_or(0);
        let steal = values.next().and_then(Result::ok).unwrap_or(0);
        let idle_all = idle.saturating_add(iowait);
        let total = user.saturating_add(nice).saturating_add(system).saturating_add(idle_all)
            .saturating_add(irq).saturating_add(softirq).saturating_add(steal);
        let current = (total, idle_all);
        let result = self.previous_cpu.and_then(|(old_total, old_idle)| {
            let total_delta = total.checked_sub(old_total)?;
            let idle_delta = idle_all.checked_sub(old_idle)?;
            (total_delta > 0).then(|| (((total_delta.saturating_sub(idle_delta)) as f64 / total_delta as f64) * 100.0).round().clamp(0.0, 100.0) as u8)
        });
        self.previous_cpu = Some(current);
        result
    }
}

/// Keep arbitrary script output safe and predictable for a single-line bar.
/// Control characters (including embedded newlines and terminal escapes) are
/// discarded, whitespace is collapsed, and output is bounded by Unicode chars.
fn sanitize_display_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(128)
        .collect()
}

fn run_script(argv: &[&str], timeout_ms: u64) -> Option<String> {
    let (program, args) = argv.split_first()?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout concurrently so a script cannot deadlock by filling its
    // pipe. Bound retained output to 4 KiB regardless of what it prints.
    let stdout = child.stdout.take()?;
    let reader = thread::Builder::new()
        .name("dwm-rs-module-output".into())
        .spawn(move || {
            let mut stdout = stdout;
            // Continue draining after the display limit. Stopping at 4 KiB
            // would close the pipe early and could block a verbose child until
            // its timeout while it is still writing stdout.
            let mut bytes = Vec::with_capacity(4096);
            let mut chunk = [0u8; 1024];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let remaining = 4096usize.saturating_sub(bytes.len());
                        bytes.extend_from_slice(&chunk[..count.min(remaining)]);
                    }
                }
            }
            String::from_utf8_lossy(&bytes).trim().to_owned()
        });
    let Ok(reader) = reader else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 5_000));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let text = reader.join().ok()?;
                return (status.success() && !text.is_empty()).then_some(text);
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

fn memory_percent() -> Option<u8> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = None;
    let mut available = None;
    for line in contents.lines() {
        if let Some(value) = line.strip_prefix("MemTotal:") { total = value.split_whitespace().next()?.parse::<u64>().ok(); }
        else if let Some(value) = line.strip_prefix("MemAvailable:") { available = value.split_whitespace().next()?.parse::<u64>().ok(); }
    }
    let total = total?;
    let used = total.saturating_sub(available?);
    (total > 0).then(|| ((used as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u8)
}

fn battery_percent() -> Option<(u8, bool)> {
    let entries = fs::read_dir("/sys/class/power_supply").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = fs::read_to_string(path.join("type")) else { continue };
        if kind.trim() != "Battery" { continue; }
        let Ok(capacity_text) = fs::read_to_string(path.join("capacity")) else { continue };
        let Ok(capacity) = capacity_text.trim().parse::<u8>() else { continue };
        let status = fs::read_to_string(path.join("status")).unwrap_or_default();
        return Some((capacity.min(100), status.trim().eq_ignore_ascii_case("charging")));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_values_are_single_line_and_bounded() {
        let input = format!("  ready\n\x1b[31mred\x1b[0m\t{}  ", "x".repeat(200));
        let output = sanitize_display_value(&input);
        assert!(!output.chars().any(char::is_control));
        assert!(output.chars().count() <= 128);
        assert!(output.starts_with("ready[31mred[0m"));
    }

    #[test]
    fn display_values_collapse_whitespace_and_preserve_unicode() {
        assert_eq!(sanitize_display_value("  café  \n 世界  "), "café 世界");
    }

    #[test]
    fn script_modules_pass_arguments_without_shell_interpretation() {
        let output = run_script(&["/bin/printf", "%s", "hello world"], 500);
        assert_eq!(output.as_deref(), Some("hello world"));
    }

    #[test]
    fn script_modules_reject_empty_or_invalid_commands() {
        assert_eq!(run_script(&[], 500), None);
        assert_eq!(run_script(&["/definitely/not/a/real/program"], 500), None);
    }

    #[test]
    fn script_modules_enforce_the_runtime_limit() {
        let started = Instant::now();
        assert_eq!(run_script(&["/bin/sleep", "2"], 100), None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
