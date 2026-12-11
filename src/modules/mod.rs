//! Configurable, Polybar-inspired status modules.
//!
//! The module list is compile-time configurable in `MODULES` below. Built-in
//! collectors read procfs/sysfs; script modules execute an argv vector (never a
//! shell command) with a bounded runtime. All sampling happens on the ticker
//! worker, not in the X11 event loop. No unsafe Rust is used.

use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::keys::Action;
use rustix::process::{kill_process_group, Pid, Signal};

mod sampler;

pub use self::sampler::Sampler;
use self::sampler::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    Left,
    Center,
    Right,
}

/// Built-in module presets. Select one with `DWM_RS_BAR_PROFILE` at startup:
/// `compact`, `balanced` (default), or `dashboard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarProfile {
    Compact,
    Balanced,
    Dashboard,
}

impl BarProfile {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "balanced" => Some(Self::Balanced),
            "dashboard" | "full" => Some(Self::Dashboard),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Balanced => "balanced",
            Self::Dashboard => "dashboard",
        }
    }
}

static ACTIVE_PROFILE: OnceLock<BarProfile> = OnceLock::new();

/// Resolve the profile once per process so the sampler and X11 renderer use
/// exactly the same settings for the lifetime of DWM. Invalid values safely
/// fall back to the balanced preset.
pub fn active_profile() -> BarProfile {
    *ACTIVE_PROFILE.get_or_init(|| {
        std::env::var("DWM_RS_BAR_PROFILE")
            .ok()
            .and_then(|value| BarProfile::parse(&value))
            .unwrap_or(BarProfile::Balanced)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveModuleSettings {
    pub enabled: bool,
    pub alignment: Alignment,
    pub order: u16,
    pub priority: u8,
    pub interval: Duration,
}

/// Apply a profile without duplicating the module collector or renderer
/// configuration. User-defined modules not named by a preset retain their
/// normal `ModuleSpec` settings.
pub fn settings_for_profile(profile: BarProfile, spec: &ModuleSpec) -> EffectiveModuleSettings {
    let mut settings = EffectiveModuleSettings {
        enabled: spec.enabled,
        alignment: spec.alignment,
        order: spec.order,
        priority: spec.priority,
        interval: spec.interval,
    };

    match (profile, spec.name) {
        (BarProfile::Compact, "cpu" | "memory") => settings.enabled = false,
        (BarProfile::Compact, "battery") => {
            settings.alignment = Alignment::Right;
            settings.order = 10;
            settings.priority = 100;
            settings.interval = Duration::from_secs(15);
        }
        (BarProfile::Compact, "network") => {
            settings.alignment = Alignment::Right;
            settings.order = 20;
            settings.priority = 90;
            settings.interval = Duration::from_secs(3);
        }
        (BarProfile::Dashboard, "cpu") => {
            settings.alignment = Alignment::Left;
            settings.order = 10;
            settings.priority = 80;
            settings.interval = Duration::from_secs(1);
        }
        (BarProfile::Dashboard, "memory") => {
            settings.alignment = Alignment::Center;
            settings.order = 10;
            settings.priority = 60;
            settings.interval = Duration::from_secs(2);
        }
        (BarProfile::Dashboard, "battery") => {
            settings.alignment = Alignment::Right;
            settings.order = 10;
            settings.priority = 100;
            settings.interval = Duration::from_secs(10);
        }
        (BarProfile::Dashboard, "network") => {
            settings.alignment = Alignment::Right;
            settings.order = 20;
            settings.priority = 90;
            settings.interval = Duration::from_secs(1);
        }
        _ => {}
    }

    settings.enabled &= spec.enabled;
    settings
}

fn effective_settings(spec: &ModuleSpec) -> EffectiveModuleSettings {
    settings_for_profile(active_profile(), spec)
}

#[derive(Debug, Clone, Copy)]
pub enum ModuleKind {
    Cpu,
    Memory,
    Battery,
    /// Read receive/transmit byte counters from /proc/net/dev. `None` aggregates
    /// all non-loopback interfaces; `Some(name)` selects one interface.
    Network {
        interface: Option<&'static str>,
    },
    /// Run a program without a shell. Arguments are passed literally.
    Script {
        argv: &'static [&'static str],
        timeout_ms: u64,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum ThresholdDirection {
    HigherIsWorse,
    LowerIsWorse,
}

#[derive(Debug, Clone, Copy)]
pub struct ModuleSpec {
    /// Whether this module is active and published to the bar.
    pub enabled: bool,
    pub name: &'static str,
    pub icon: &'static str,
    /// Explicit order within the selected alignment group (lower comes first).
    pub order: u16,
    /// Retention priority when the bar is too narrow (higher is kept longer).
    pub priority: u8,
    /// Display template. Supported tokens: `{name}`, `{icon}`, and `{value}`.
    pub format: &'static str,
    /// If false, render `--` when the collector has no current value.
    pub hide_when_empty: bool,
    pub alignment: Alignment,
    pub interval: Duration,
    pub kind: ModuleKind,
    /// RGB foreground and background colors (0xRRGGBB).
    pub foreground: u32,
    pub background: u32,
    /// Optional metric thresholds for automatic foreground color changes.
    /// `warning_at` is evaluated before `critical_at`; set both to None to
    /// keep the static foreground color.
    pub warning_at: Option<u8>,
    pub critical_at: Option<u8>,
    pub warning_foreground: u32,
    pub critical_foreground: u32,
    pub threshold_direction: ThresholdDirection,
    /// Optional built-in or external action for this module's mouse binding.
    pub click: Option<ModuleClick>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModuleClick {
    /// X11 button number: 1=left, 2=middle, 3=right.
    pub button: u8,
    /// X11 modifier mask (for example ShiftMask=1, ControlMask=4).
    pub modifiers: u16,
    pub action: Action,
}

/// One independently styled status item produced by the sampler.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleValue {
    pub name: &'static str,
    pub text: String,
    /// Explicit ordering within the selected alignment group.
    pub order: u16,
    /// Retention priority used by responsive overflow layout.
    pub priority: u8,
    pub alignment: Alignment,
    pub foreground: u32,
    pub background: u32,
    pub click: Option<ModuleClick>,
}

/// Horizontal placement calculated from the exact text widths used by the
/// renderer. The caller can use these rectangles for drawing and hit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModulePlacement {
    pub index: usize,
    pub x: i32,
    pub width: u32,
}

/// Return the index of the module occupying `x` using the same half-open
/// interval convention as X11 drawing (`[x, x + width)`). Gaps between modules
/// deliberately belong to no module.
pub fn hit_test_module(placements: &[ModulePlacement], x: i32) -> Option<usize> {
    placements.iter().find_map(|placement| {
        let end = placement
            .x
            .checked_add(i32::try_from(placement.width).ok()?)?;
        (x >= placement.x && x < end).then_some(placement.index)
    })
}

/// Resolve a module's configured mouse action at a pointer coordinate. The
/// placement indices refer to the corresponding `modules` slice; the same
/// placement list must be used by the renderer and event dispatcher.
pub fn module_click_at(
    modules: &[ModuleValue],
    placements: &[ModulePlacement],
    x: i32,
    button: u8,
    modifiers: u16,
) -> Option<ModuleClick> {
    let index = hit_test_module(placements, x)?;
    let module = modules.get(index)?;
    let click = module.click?;
    (click.button == button && click.modifiers == modifiers).then_some(click)
}

/// Return the module whose rendered rectangle contains `x`.
///
/// The caller must pass the same placements used by the renderer. Rectangles
/// are half-open (`[x, x + width)`), matching X11 pointer coordinates and
/// preventing adjacent modules from both claiming a boundary pixel.
pub fn module_at_x(placements: &[ModulePlacement], x: i32) -> Option<usize> {
    placements.iter().find_map(|placement| {
        let end = placement
            .x
            .saturating_add(placement.width.min(i32::MAX as u32) as i32);
        (x >= placement.x && x < end).then_some(placement.index)
    })
}

/// Resolve a module's built-in or external action for an X11 button and
/// modifier mask. External commands are represented as argv, never shell text.
pub fn module_click_action(module: &ModuleValue, button: u8, modifiers: u16) -> Option<Action> {
    module
        .click
        .filter(|binding| binding.button == button && binding.modifiers == modifiers)
        .map(|binding| binding.action)
}

/// Lay out three independent groups inside `[left, right)`. Center modules are
/// centred as a group in the *free corridor* between the occupied left and
/// right groups. This dynamically balances the two visible gaps when either
/// side changes width, while side groups retain their natural order. If the
/// groups cannot fit, return no placements rather than overlapping hitboxes.
pub fn layout_modules(
    widths: &[u32],
    alignments: &[Alignment],
    left: i32,
    right: i32,
    gap: u32,
) -> Option<Vec<ModulePlacement>> {
    layout_modules_with_centering(widths, alignments, left, right, gap, true)
}

/// Variant used by the bar renderer when dynamic center balancing is disabled.
/// The public `layout_modules` keeps the balanced behavior as its default.
pub fn layout_modules_with_centering(
    widths: &[u32],
    alignments: &[Alignment],
    left: i32,
    right: i32,
    gap: u32,
    dynamic_center: bool,
) -> Option<Vec<ModulePlacement>> {
    if widths.len() != alignments.len() || right < left {
        return None;
    }
    let mut groups: [Vec<usize>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (index, alignment) in alignments.iter().enumerate() {
        let group = match alignment {
            Alignment::Left => 0,
            Alignment::Center => 1,
            Alignment::Right => 2,
        };
        groups[group].push(index);
    }
    let group_width = |indices: &[usize]| -> u64 {
        indices
            .iter()
            .fold(0u64, |sum, &i| sum.saturating_add(widths[i] as u64))
            .saturating_add((indices.len().saturating_sub(1) as u64).saturating_mul(gap as u64))
    };
    let left_w = group_width(&groups[0]);
    let center_w = group_width(&groups[1]);
    let right_w = group_width(&groups[2]);
    let available = (right as i64 - left as i64) as u64;
    if left_w
        .saturating_add(center_w)
        .saturating_add(right_w)
        .saturating_add(if !groups[0].is_empty() && !groups[1].is_empty() {
            gap as u64
        } else {
            0
        })
        .saturating_add(if !groups[1].is_empty() && !groups[2].is_empty() {
            gap as u64
        } else {
            0
        })
        > available
    {
        return None;
    }
    let left_end = left as i64 + left_w as i64;
    let right_start = right as i64 - right_w as i64;
    let center_start = if groups[1].is_empty() {
        left_end
    } else if dynamic_center {
        // Centre the group between the *edges of the side groups*, not on the
        // absolute monitor midpoint. If one side grows, the center group moves
        // into the remaining free space so both surrounding gaps stay equal.
        let center_left = if groups[0].is_empty() {
            left as i64
        } else {
            left_end + gap as i64
        };
        let center_right = if groups[2].is_empty() {
            right as i64
        } else {
            right_start - gap as i64
        };
        let center_available = center_right.saturating_sub(center_left);
        if center_available < 0 || center_w as i64 > center_available {
            return None;
        }
        center_left + (center_available - center_w as i64) / 2
    } else {
        left as i64 + ((available as i64 - center_w as i64) / 2)
    };
    if dynamic_center {
        if groups[1].is_empty()
            && !groups[0].is_empty()
            && !groups[2].is_empty()
            && left_end + gap as i64 > right_start
        {
            return None;
        }
    } else {
        let center_end = center_start + center_w as i64;
        if (!groups[0].is_empty() && !groups[1].is_empty() && left_end + gap as i64 > center_start)
            || (!groups[1].is_empty()
                && !groups[2].is_empty()
                && center_end + gap as i64 > right_start)
            || (groups[1].is_empty()
                && !groups[0].is_empty()
                && !groups[2].is_empty()
                && left_end + gap as i64 > right_start)
        {
            return None;
        }
    }
    let mut result = Vec::with_capacity(widths.len());
    let mut x = left as i64;
    for &index in &groups[0] {
        result.push(ModulePlacement {
            index,
            x: x as i32,
            width: widths[index],
        });
        x += widths[index] as i64 + gap as i64;
    }
    x = center_start;
    for &index in &groups[1] {
        result.push(ModulePlacement {
            index,
            x: x as i32,
            width: widths[index],
        });
        x += widths[index] as i64 + gap as i64;
    }
    x = right as i64 - right_w as i64;
    for &index in &groups[2] {
        result.push(ModulePlacement {
            index,
            x: x as i32,
            width: widths[index],
        });
        x += widths[index] as i64 + gap as i64;
    }
    result.sort_by_key(|placement| placement.index);
    Some(result)
}

/// Lay out modules while dropping the lowest-priority entries until the
/// remaining groups fit. Higher priority values are retained. Equal-priority
/// ties drop later entries first, preserving the earlier configured modules.
/// Returned placement indices always refer to the original `widths`/module
/// slice, so rendering and hit-testing can use the same source collection.
pub fn layout_modules_with_priority(
    widths: &[u32],
    alignments: &[Alignment],
    priorities: &[u8],
    left: i32,
    right: i32,
    gap: u32,
) -> Option<Vec<ModulePlacement>> {
    layout_modules_with_priority_and_centering(
        widths, alignments, priorities, left, right, gap, true,
    )
}

/// Priority-based layout with an explicit center-placement policy. The same
/// option is passed by both drawing and hit-testing so module actions cannot
/// drift from their visible rectangles.
pub fn layout_modules_with_priority_and_centering(
    widths: &[u32],
    alignments: &[Alignment],
    priorities: &[u8],
    left: i32,
    right: i32,
    gap: u32,
    dynamic_center: bool,
) -> Option<Vec<ModulePlacement>> {
    if widths.len() != alignments.len() || widths.len() != priorities.len() || right < left {
        return None;
    }

    let mut retained: Vec<usize> = (0..widths.len()).collect();
    loop {
        let retained_widths: Vec<u32> = retained.iter().map(|&index| widths[index]).collect();
        let retained_alignments: Vec<Alignment> =
            retained.iter().map(|&index| alignments[index]).collect();
        if let Some(placements) = layout_modules_with_centering(
            &retained_widths,
            &retained_alignments,
            left,
            right,
            gap,
            dynamic_center,
        ) {
            let mut mapped: Vec<ModulePlacement> = placements
                .into_iter()
                .map(|placement| ModulePlacement {
                    index: retained[placement.index],
                    x: placement.x,
                    width: placement.width,
                })
                .collect();
            mapped.sort_by_key(|placement| placement.index);
            return Some(mapped);
        }

        if retained.is_empty() {
            return Some(Vec::new());
        }
        let mut drop_at = 0usize;
        for position in 1..retained.len() {
            let candidate = retained[position];
            let current = retained[drop_at];
            if priorities[candidate] < priorities[current]
                || (priorities[candidate] == priorities[current] && candidate > current)
            {
                drop_at = position;
            }
        }
        retained.remove(drop_at);
    }
}

/// Edit this list to configure the bar's modules, their icons, placement and
/// refresh intervals. Built-in CPU, memory, battery and network-throughput
/// indicators are disabled by default to keep the bar minimal and avoid
/// unnecessary sampling. Set `enabled: true` for any indicator you want back.
/// Script examples use absolute executable paths and argv.
pub const MODULES: &[ModuleSpec] = &[
    ModuleSpec {
        enabled: false,
        name: "cpu",
        icon: "CPU",
        order: 10,
        priority: 20,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(2),
        kind: ModuleKind::Cpu,
        foreground: 0x00d7af,
        background: 0x202020,
        warning_at: Some(70),
        critical_at: Some(90),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
    },
    ModuleSpec {
        enabled: false,
        name: "memory",
        icon: "MEM",
        order: 20,
        priority: 30,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(2),
        kind: ModuleKind::Memory,
        foreground: 0x87afff,
        background: 0x202020,
        warning_at: Some(75),
        critical_at: Some(90),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
    },
    ModuleSpec {
        enabled: false,
        name: "battery",
        icon: "BAT",
        order: 30,
        priority: 100,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(10),
        kind: ModuleKind::Battery,
        foreground: 0xd7af5f,
        background: 0x202020,
        warning_at: Some(30),
        critical_at: Some(15),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::LowerIsWorse,
        click: None,
    },
    ModuleSpec {
        enabled: false,
        name: "network",
        icon: "",
        order: 40,
        priority: 70,
        format: "{value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(2),
        kind: ModuleKind::Network { interface: None },
        foreground: 0x5fafff,
        background: 0x202020,
        warning_at: None,
        critical_at: None,
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
    },
    // Example script module with a custom click action (no shell):
    // ModuleSpec { enabled: true, name: "volume", icon: "VOL", order: 50, priority: 50, format: "{icon} {value}", hide_when_empty: true, alignment: Alignment::Right, interval: Duration::from_secs(3),
    //     kind: ModuleKind::Script { argv: &["/usr/bin/wpctl", "get-volume", "@DEFAULT_AUDIO_SINK@"], timeout_ms: 700 },
    //     foreground: 0xffffff, background: 0x303030,
    //     warning_at: None, critical_at: None, warning_foreground: 0xffd75f,
    //     critical_foreground: 0xff5f5f, threshold_direction: ThresholdDirection::HigherIsWorse,
    //     click: Some(ModuleClick { button: 1, modifiers: 0, action: Action::Volume }) },
    // Built-in actions include Calendar, Network, Volume, Battery, ToggleBar and Menu(...).
    // Use Action::Spawn(&["/path/to/program", "arg"]) for a custom command.
];

/// Whether the configured bar has any active metric/script modules. The clock
/// ticker uses this to avoid creating an idle sampler thread when all modules
/// are disabled.
pub fn has_enabled_modules() -> bool {
    MODULES
        .iter()
        .any(|module| effective_settings(module).enabled)
}

/// Encode a structured module snapshot for the existing root-window property
/// transport. Module names select immutable local configuration; only display
/// text crosses the X property boundary. Control characters are removed by
/// the sampler, so each record is one tab-delimited line.
pub fn encode_modules(modules: &[ModuleValue]) -> String {
    let mut wire = String::from("@dwm-modules-v1\n");
    for module in modules {
        wire.push_str(module.name);
        wire.push('\t');
        wire.push_str(&module.text);
        wire.push('\n');
    }
    wire
}

/// Decode a module snapshot using the local static configuration. Unknown
/// module names and malformed records are ignored rather than trusted.
pub fn decode_modules(wire: &str) -> Option<Vec<ModuleValue>> {
    let body = wire.strip_prefix("@dwm-modules-v1\n")?;
    let mut values = Vec::with_capacity(MODULES.len());
    // The root-window property is readable and writable by other X clients.
    // Treat it as untrusted input: accept each locally configured module at
    // most once, ignore unknown names, and never let the property redefine
    // colors, placement, or click actions.
    let mut seen = vec![false; MODULES.len()];
    for line in body.lines().take(MODULES.len().saturating_mul(2)) {
        let Some((name, text)) = line.split_once('\t') else {
            continue;
        };
        let Some((index, spec)) = MODULES
            .iter()
            .enumerate()
            .find(|(_, spec)| spec.name == name)
        else {
            continue;
        };
        let settings = effective_settings(spec);
        if !settings.enabled || seen[index] {
            continue;
        }
        let text = sanitize_display_value(text);
        if text.is_empty() {
            continue;
        }
        seen[index] = true;
        let metric = parse_percent_metric(&text);
        values.push(ModuleValue {
            name: spec.name,
            text,
            order: settings.order,
            priority: settings.priority,
            alignment: settings.alignment,
            foreground: module_foreground(spec, metric) & 0x00ff_ffff,
            background: spec.background & 0x00ff_ffff,
            click: spec.click,
        });
    }
    sort_configured_modules(&mut values);
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_names_parse_and_invalid_names_are_rejected() {
        assert_eq!(BarProfile::parse("compact"), Some(BarProfile::Compact));
        assert_eq!(BarProfile::parse("BALANCED"), Some(BarProfile::Balanced));
        assert_eq!(BarProfile::parse("dashboard"), Some(BarProfile::Dashboard));
        assert_eq!(BarProfile::parse("full"), Some(BarProfile::Dashboard));
        assert_eq!(BarProfile::parse("unknown"), None);
    }

    #[test]
    fn all_builtin_metric_modules_stay_hidden_in_every_profile() {
        for profile in [
            BarProfile::Compact,
            BarProfile::Balanced,
            BarProfile::Dashboard,
        ] {
            for spec in MODULES {
                assert!(
                    !settings_for_profile(profile, spec).enabled,
                    "{} must stay disabled in the {} profile",
                    spec.name,
                    profile.name(),
                );
            }
        }
    }

    #[test]
    fn no_builtin_sampler_thread_is_needed_when_all_modules_are_disabled() {
        assert!(!has_enabled_modules());
        assert!(Sampler::default().sample_modules().is_empty());
    }

    #[test]
    fn balanced_profile_preserves_module_defaults() {
        for spec in MODULES {
            let settings = settings_for_profile(BarProfile::Balanced, spec);
            assert_eq!(settings.enabled, spec.enabled);
            assert_eq!(settings.alignment, spec.alignment);
            assert_eq!(settings.order, spec.order);
            assert_eq!(settings.priority, spec.priority);
            assert_eq!(settings.interval, spec.interval);
        }
    }

    #[test]
    fn profile_cannot_reenable_a_module_disabled_in_local_config() {
        let disabled = ModuleSpec {
            enabled: false,
            ..MODULES[2]
        };
        assert!(!settings_for_profile(BarProfile::Dashboard, &disabled).enabled);
        assert!(!settings_for_profile(BarProfile::Balanced, &disabled).enabled);
    }

    #[test]
    fn module_templates_support_name_icon_and_value_tokens() {
        let spec = ModuleSpec {
            format: "[{name}] {icon}={value}",
            ..MODULES[0]
        };
        assert_eq!(format_module_text(&spec, "42%"), "[cpu] CPU=42%");
    }

    #[test]
    fn network_throughput_module_is_disabled_by_default() {
        let network = MODULES
            .iter()
            .find(|module| module.name == "network")
            .unwrap();
        assert!(!effective_settings(network).enabled);
        assert_eq!(network.icon, "");
        assert_eq!(
            render_module_value(network, Some("↓10 KiB/s ↑2 KiB/s")).as_deref(),
            Some("↓10 KiB/s ↑2 KiB/s"),
        );
    }

    #[test]
    fn unavailable_module_is_hidden_or_shows_configured_placeholder() {
        let hidden = MODULES[0];
        assert_eq!(render_module_value(&hidden, None), None);
        let visible = ModuleSpec {
            hide_when_empty: false,
            ..hidden
        };
        assert_eq!(
            render_module_value(&visible, None).as_deref(),
            Some("CPU --")
        );
        assert_eq!(
            render_module_value(&visible, Some("42%")).as_deref(),
            Some("CPU 42%")
        );
    }

    #[test]
    fn configured_module_sort_uses_alignment_then_order() {
        let mut values = vec![
            ModuleValue {
                name: "network",
                text: "NET".into(),
                order: 40,
                priority: 70,
                alignment: Alignment::Right,
                foreground: 0,
                background: 0,
                click: None,
            },
            ModuleValue {
                name: "battery",
                text: "BAT".into(),
                order: 30,
                priority: 100,
                alignment: Alignment::Right,
                foreground: 0,
                background: 0,
                click: None,
            },
            ModuleValue {
                name: "cpu",
                text: "CPU".into(),
                order: 10,
                priority: 20,
                alignment: Alignment::Right,
                foreground: 0,
                background: 0,
                click: None,
            },
        ];
        sort_configured_modules(&mut values);
        assert_eq!(
            values.iter().map(|value| value.name).collect::<Vec<_>>(),
            vec!["cpu", "battery", "network"]
        );
    }

    #[test]
    fn dynamic_colors_follow_high_and_low_threshold_directions() {
        let cpu = &MODULES[0];
        assert_eq!(module_foreground(cpu, Some(40)), cpu.foreground);
        assert_eq!(module_foreground(cpu, Some(75)), cpu.warning_foreground);
        assert_eq!(module_foreground(cpu, Some(95)), cpu.critical_foreground);
        let battery = &MODULES[2];
        assert_eq!(module_foreground(battery, Some(80)), battery.foreground);
        assert_eq!(
            module_foreground(battery, Some(25)),
            battery.warning_foreground
        );
        assert_eq!(
            module_foreground(battery, Some(10)),
            battery.critical_foreground
        );
        assert_eq!(module_foreground(cpu, None), cpu.foreground);
    }

    #[test]
    fn script_percentage_metric_parser_is_bounded() {
        assert_eq!(parse_percent_metric("Volume 42%"), Some(42));
        assert_eq!(parse_percent_metric("99%"), Some(99));
        assert_eq!(parse_percent_metric("101%"), None);
        assert_eq!(parse_percent_metric("no metric"), None);
    }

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
    fn priority_overflow_hides_low_priority_modules_first_and_restores_them() {
        let widths = [40, 40, 40];
        let alignments = [Alignment::Right, Alignment::Right, Alignment::Right];
        let priorities = [20, 70, 100]; // CPU, network, battery

        let narrow =
            layout_modules_with_priority(&widths, &alignments, &priorities, 0, 90, 4).unwrap();
        assert_eq!(
            narrow.iter().map(|p| p.index).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(narrow[0].x, 6);
        assert_eq!(narrow[1].x, 50);

        let wide =
            layout_modules_with_priority(&widths, &alignments, &priorities, 0, 140, 4).unwrap();
        assert_eq!(
            wide.iter().map(|p| p.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn priority_hidden_modules_have_no_click_hitbox() {
        let cpu_click = ModuleClick {
            button: 1,
            modifiers: 0,
            action: Action::Volume,
        };
        let battery_click = ModuleClick {
            button: 1,
            modifiers: 0,
            action: Action::Battery,
        };
        let modules = [
            ModuleValue {
                name: "cpu",
                text: "CPU".into(),
                order: 10,
                priority: 10,
                alignment: Alignment::Right,
                foreground: 0,
                background: 0,
                click: Some(cpu_click),
            },
            ModuleValue {
                name: "battery",
                text: "BAT".into(),
                order: 30,
                priority: 100,
                alignment: Alignment::Right,
                foreground: 0,
                background: 0,
                click: Some(battery_click),
            },
        ];
        let widths = [60, 60];
        let alignments = [Alignment::Right, Alignment::Right];
        let priorities = [10, 100];
        let placements =
            layout_modules_with_priority(&widths, &alignments, &priorities, 0, 70, 4).unwrap();
        assert_eq!(
            placements.iter().map(|p| p.index).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            module_click_at(&modules, &placements, 10, 1, 0),
            Some(battery_click)
        );
        assert_eq!(
            module_click_at(&modules, &placements, 20, 1, 0),
            Some(battery_click)
        );
    }

    #[test]
    fn priority_overflow_preserves_earlier_module_on_equal_priority() {
        let widths = [50, 50, 50];
        let alignments = [Alignment::Left, Alignment::Left, Alignment::Left];
        let priorities = [10, 10, 10];
        let placements =
            layout_modules_with_priority(&widths, &alignments, &priorities, 0, 105, 4).unwrap();
        assert_eq!(
            placements.iter().map(|p| p.index).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn priority_layout_rejects_mismatched_priority_slice() {
        assert_eq!(
            layout_modules_with_priority(&[10], &[Alignment::Left], &[], 0, 20, 0),
            None
        );
    }

    #[test]
    fn module_layout_keeps_centered_and_right_groups_disjoint() {
        let widths = [20, 30, 25];
        let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
        let placements = layout_modules(&widths, &alignments, 10, 210, 5).unwrap();
        assert_eq!(
            placements[0],
            ModulePlacement {
                index: 0,
                x: 10,
                width: 20
            }
        );
        // Center is dynamically balanced between left_end + gap (35) and
        // right_start - gap (180), not blindly fixed to the bar midpoint.
        assert_eq!(
            placements[1],
            ModulePlacement {
                index: 1,
                x: 92,
                width: 30
            }
        );
        assert_eq!(
            placements[2],
            ModulePlacement {
                index: 2,
                x: 185,
                width: 25
            }
        );
    }

    #[test]
    fn module_layout_rejects_overflow_instead_of_overlapping_hitboxes() {
        let widths = [60, 60, 60];
        let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
        assert_eq!(layout_modules(&widths, &alignments, 0, 100, 4), None);
    }

    #[test]
    fn center_group_rebalances_between_unequal_side_groups() {
        let widths = [40, 50, 80];
        let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
        let placements = layout_modules(&widths, &alignments, 0, 300, 10).unwrap();
        assert_eq!(placements[0].x, 0);
        assert_eq!(placements[1].x, 105);
        assert_eq!(placements[2].x, 220);
        let left_gap = placements[1].x - (placements[0].x + placements[0].width as i32);
        let right_gap = placements[2].x - (placements[1].x + placements[1].width as i32);
        assert_eq!(left_gap, right_gap);
    }

    #[test]
    fn center_group_stays_balanced_when_its_text_width_changes() {
        let widths = [20, 40, 25];
        let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
        let narrow = layout_modules(&widths, &alignments, 0, 220, 5).unwrap();
        let wider_widths = [20, 70, 25];
        let wider = layout_modules(&wider_widths, &alignments, 0, 220, 5).unwrap();
        let narrow_center = narrow[1].x + (narrow[1].width / 2) as i32;
        let wider_center = wider[1].x + (wider[1].width / 2) as i32;
        assert_eq!(narrow_center, wider_center);
    }

    #[test]
    fn fixed_center_mode_preserves_absolute_bar_midpoint() {
        let widths = [20, 30, 25];
        let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
        let placements =
            layout_modules_with_centering(&widths, &alignments, 10, 210, 5, false).unwrap();
        assert_eq!(placements[1].x, 95);
    }

    #[test]
    fn module_layout_rejects_mismatched_inputs() {
        assert_eq!(layout_modules(&[10], &[], 0, 100, 2), None);
    }

    #[test]
    fn module_layout_handles_empty_center_group() {
        let widths = [20, 25];
        let alignments = [Alignment::Left, Alignment::Right];
        let placements = layout_modules(&widths, &alignments, 5, 105, 4).unwrap();
        assert_eq!(placements[0].x, 5);
        assert_eq!(placements[1].x, 80);
    }

    #[test]
    fn module_layout_rejects_invalid_bounds() {
        assert_eq!(layout_modules(&[10], &[Alignment::Left], 10, 9, 0), None);
    }

    #[test]
    fn module_hit_testing_uses_half_open_rendered_rectangles() {
        let placements = [
            ModulePlacement {
                index: 2,
                x: 10,
                width: 20,
            },
            ModulePlacement {
                index: 0,
                x: 35,
                width: 12,
            },
        ];
        assert_eq!(module_at_x(&placements, 9), None);
        assert_eq!(module_at_x(&placements, 10), Some(2));
        assert_eq!(module_at_x(&placements, 29), Some(2));
        assert_eq!(module_at_x(&placements, 30), None);
        assert_eq!(module_at_x(&placements, 35), Some(0));
        assert_eq!(module_at_x(&placements, 47), None);
    }

    #[test]
    fn module_click_binding_requires_exact_button_and_modifiers() {
        static CLICK_ARGV: &[&str] = &["/usr/bin/notify-send", "module clicked"];
        let module = ModuleValue {
            name: "test",
            text: "TEST".into(),
            order: 10,
            priority: 50,
            alignment: Alignment::Left,
            foreground: 0xffffff,
            background: 0,
            click: Some(ModuleClick {
                button: 1,
                modifiers: 4,
                action: Action::Spawn(CLICK_ARGV),
            }),
        };
        assert_eq!(
            module_click_action(&module, 1, 4),
            Some(Action::Spawn(CLICK_ARGV))
        );
        assert_eq!(module_click_action(&module, 1, 0), None);
        assert_eq!(module_click_action(&module, 3, 4), None);
        assert_eq!(module_click_action(&module, 3, 0), None);
        let builtin = ModuleValue {
            click: Some(ModuleClick {
                button: 1,
                modifiers: 0,
                action: Action::Volume,
            }),
            ..module.clone()
        };
        assert_eq!(module_click_action(&builtin, 1, 0), Some(Action::Volume));
    }

    #[test]
    fn module_hit_testing_uses_half_open_rectangles_and_ignores_gaps() {
        let placements = [
            ModulePlacement {
                index: 0,
                x: 10,
                width: 20,
            },
            ModulePlacement {
                index: 1,
                x: 35,
                width: 10,
            },
        ];
        assert_eq!(hit_test_module(&placements, 9), None);
        assert_eq!(hit_test_module(&placements, 10), Some(0));
        assert_eq!(hit_test_module(&placements, 29), Some(0));
        assert_eq!(hit_test_module(&placements, 30), None);
        assert_eq!(hit_test_module(&placements, 34), None);
        assert_eq!(hit_test_module(&placements, 35), Some(1));
        assert_eq!(hit_test_module(&placements, 45), None);
    }

    #[test]
    fn module_click_dispatch_requires_exact_button_and_modifiers() {
        let click = ModuleClick {
            button: 1,
            modifiers: 4,
            action: Action::Spawn(&["/usr/bin/true"]),
        };
        let modules = [ModuleValue {
            name: "test",
            text: "test".into(),
            order: 10,
            priority: 50,
            alignment: Alignment::Left,
            foreground: 0xffffff,
            background: 0,
            click: Some(click),
        }];
        let placements = [ModulePlacement {
            index: 0,
            x: 20,
            width: 30,
        }];
        assert_eq!(
            module_click_at(&modules, &placements, 20, 1, 4),
            Some(click)
        );
        assert_eq!(
            module_click_at(&modules, &placements, 49, 1, 4),
            Some(click)
        );
        assert_eq!(module_click_at(&modules, &placements, 50, 1, 4), None);
        assert_eq!(module_click_at(&modules, &placements, 25, 3, 4), None);
        assert_eq!(module_click_at(&modules, &placements, 25, 1, 0), None);
    }

    #[test]
    fn module_click_dispatch_rejects_stale_or_out_of_range_indices() {
        let modules = [ModuleValue {
            name: "test",
            text: "test".into(),
            order: 10,
            priority: 50,
            alignment: Alignment::Left,
            foreground: 0xffffff,
            background: 0,
            click: Some(ModuleClick {
                button: 1,
                modifiers: 0,
                action: Action::Spawn(&["/usr/bin/true"]),
            }),
        }];
        let placements = [ModulePlacement {
            index: 5,
            x: 0,
            width: 10,
        }];
        assert_eq!(module_click_at(&modules, &placements, 1, 1, 0), None);
    }

    #[test]
    fn structured_wire_rejects_disabled_metric_modules() {
        let source = ModuleValue {
            name: MODULES[0].name,
            text: "CPU 42%".into(),
            order: 10,
            priority: MODULES[0].priority,
            alignment: MODULES[0].alignment,
            foreground: MODULES[0].foreground,
            background: MODULES[0].background,
            click: MODULES[0].click,
        };
        let wire = encode_modules(&[source]);
        assert!(decode_modules(&wire).unwrap().is_empty());
        assert_eq!(decode_modules("legacy status"), None);
    }

    #[test]
    fn structured_wire_ignores_disabled_duplicate_and_unconfigured_records() {
        let name = MODULES[0].name;
        let wire =
            format!("@dwm-modules-v1\n{name}\tfirst\n{name}\tsecond\nnot-configured\tignored\n");
        assert!(decode_modules(&wire).unwrap().is_empty());
    }

    #[test]
    fn structured_wire_does_not_reenable_disabled_metric_modules() {
        let cpu = &MODULES[0];
        for value in ["CPU 75%", "CPU 95%", "CPU 999%"] {
            let wire = format!("@dwm-modules-v1\n{}\t{value}\n", cpu.name);
            assert!(decode_modules(&wire).unwrap().is_empty());
        }
    }

    #[test]
    fn network_rate_formatting_uses_binary_units() {
        assert_eq!(format_rate(512.0), "512B");
        assert_eq!(format_rate(1536.0), "1.5K");
        assert_eq!(format_rate(2.0 * 1024.0 * 1024.0), "2.0M");
    }

    #[test]
    fn network_counter_reader_can_sample_procfs() {
        // The loopback interface is intentionally excluded from aggregate mode.
        let (rx, tx) =
            network_counters(None).expect("Linux procfs network counters should be readable");
        assert!(rx > 0 || tx > 0 || network_counters(Some("lo")).is_none());
        assert!(network_counters(Some("dwm-rs-no-such-interface")).is_none());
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
    fn script_modules_kill_background_descendants_after_parent_exits() {
        // The background sleep inherits stdout. Without process-group cleanup,
        // joining the reader blocks until the descendant exits (five seconds).
        let started = Instant::now();
        let output = run_script(&["/bin/sh", "-c", "printf ok; sleep 5 & exit 0"], 500);
        assert_eq!(output.as_deref(), Some("ok"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn script_modules_enforce_the_runtime_limit() {
        let started = Instant::now();
        assert_eq!(run_script(&["/bin/sleep", "2"], 100), None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
