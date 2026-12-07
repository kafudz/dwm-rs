# Polybar-inspired native dwm-rs bar

The bar remains part of dwm-rs and uses its existing Rust/X11 renderer. It does
not launch Polybar or require a C++ runtime.

## Existing DWM bar features

- Workspaces/tags and layout indicator.
- Centered clock and calendar popup.
- XEmbed system tray.
- Network, audio, and battery status glyphs and popup controls.
- Bluetooth device controls remain available inside the network popup; no
  Bluetooth status glyph is drawn in the bar.
- Caps Lock indicator and application launcher.

## Structured status modules

`src/modules.rs` retains CPU, memory, battery-text and network-throughput
collectors plus optional script modules. The built-in metric modules are
currently disabled by default; set their `enabled` field to `true` to restore
them. Each module has a name, icon/label, refresh interval, left /
center / right alignment, RGB foreground/background colors, and an optional
mouse action. Optional warning/critical thresholds can change foreground color
based on a parsed percentage; CPU/memory use high-is-worse thresholds, while
battery uses low-is-worse thresholds. Script commands use a literal executable and argument vector,
run off the X11 event loop, have a bounded timeout, and have their output
sanitized and capped.

The live bar renderer draws each module as a separate colored segment.
Left-aligned modules start at the module area's left edge, right-aligned
modules are anchored to the right edge, and center-aligned modules are centered
in the *remaining corridor between those side groups*. If either side group
changes width, the center group moves to keep the visible left and right gaps
balanced. The exact same measured rectangles are used for click hit-testing.
A module click may invoke a built-in DWM action or a custom `Action::Spawn`
argv vector; button and modifier masks must match.

The existing `xsetroot -name` / `_NET_WM_NAME` status path is preserved and is
rendered before the module group. Dynamic colors are selected from local
configuration using bounded percentage values; the X11 property cannot provide
arbitrary colors or actions. Existing tag, layout, clock, network,
launcher and systray interactions remain in place.

See `src/BAR_RELEASE_NOTES.md` for configuration examples and validation steps.


## Configurable status module manager

Status modules are configured centrally in `src/modules.rs`. Each module has
left/center/right alignment, explicit order within its group, its own refresh
interval, a `{name}` / `{icon}` / `{value}` display template, an enable switch,
and a `hide_when_empty` policy. Lower order values appear first. Unavailable
modules are hidden by default, or can show `--` when configured otherwise.
The bar renderer and click dispatcher share the same measured module placements.

The default `dynamic_center_module: true` dynamically positions center-aligned
status modules. When `systray_centered` is enabled, the clock and XEmbed tray are
measured as one group anchored to the actual monitor midpoint. The group shifts
left only when right-side controls encroach; a wide workspace/layout prefix
never pushes it right. The layout measures live clock text and tray width on
refresh. If the clock/tray group no longer fits, the tray is hidden rather than
covering another control; the clock remains at the monitor midpoint with a
left-only correction for right-side collisions. Set the option to `false` to
restore fixed monitor-midpoint placement without dynamic collision correction.


### Priority-based responsive overflow

Each module has a `priority` (0–255); higher values are retained longer when
the available bar width is insufficient. The layout drops the lowest-priority
modules first, and on equal priorities drops later-declared modules first.
Hidden modules are automatically restored as width becomes available. Drawing
and click dispatch use the same surviving placements, so hidden modules have
no stale or invisible hitboxes. When enabled, the configured priorities favor battery (100), network (70),
memory (30), then CPU (20).


## Status modules and profiles (moved from README)

### Configurable status modules

The Polybar-inspired status collector is configured in `src/modules.rs` via
`MODULES`. Each `ModuleSpec` has an `enabled` switch, stable name, display icon/label, explicit
`order`, a responsive `priority`, a formatting `format` template, an alignment
group (`Left`, `Center`, or `Right`), refresh interval, empty-state policy,
and module kind. Higher priority values are retained longer when the bar is
narrow; hidden modules automatically return when space becomes available. Built-in CPU, memory, battery-text, and network-throughput collectors read `/proc`
and `/sys` directly, but all four are disabled by default to keep the bar minimal.
Set a module's `enabled` field to `true` to display it. The separate battery glyph
and connectivity glyph are independent of these text modules. `Script`
modules accept an executable plus a literal argv list (no shell expansion), a
bounded timeout, and a 4 KiB stdout cap. For example:

```rust
ModuleSpec {
    enabled: true,
    name: "volume",
    icon: "VOL",
    order: 50, // Lower values appear first within the alignment group.
    priority: 50, // Higher values are retained longer on narrow bars.
    format: "{icon} {value}", // Also supports {name}.
    hide_when_empty: true,
    alignment: Alignment::Right,
    interval: Duration::from_secs(3),
    kind: ModuleKind::Script {
        argv: &["/usr/bin/wpctl", "get-volume", "@DEFAULT_AUDIO_SINK@"],
        timeout_ms: 700,
    },
    foreground: 0xffffff,
    background: 0x303030,
    warning_at: None,
    critical_at: None,
    warning_foreground: 0xffd75f,
    critical_foreground: 0xff5f5f,
    threshold_direction: ThresholdDirection::HigherIsWorse,
    click: Some(ModuleClick { button: 1, modifiers: 0, action: Action::Volume }),
}
```

Set `enabled: false` to temporarily disable a module without deleting its configuration; disabled modules are neither sampled nor accepted from the X11 status property. A complete spec also supplies `foreground` and `background` RGB colors, warning
and critical thresholds/colors, a threshold direction, and an optional `click`
binding. Set both thresholds to `None` to keep a static foreground color. For example, add `click: Some(ModuleClick { button: 1,
modifiers: 0, action: Action::Volume })` to open the built-in volume popup, or
use `Action::Spawn(&["/usr/bin/notify-send", "clicked"])` for a custom
executable. The live X11 bar renders left/center/right groups as independent
colored segments, and uses the same measured rectangles for click hit-testing.
CPU and memory colors change at their configured high-usage thresholds;
battery colors change at low-charge thresholds. Script output ending in a
percentage can use the same threshold coloring. Module polling runs in the
background ticker; it does not block the X11 event loop. The legacy `xsetroot -name` status text remains supported. See
`BAR_RELEASE_NOTES.md` for integration details and release validation steps.

The source retains configurable CPU, memory, battery-text, and network-rate modules, but they are disabled by default. Set the corresponding `ModuleSpec.enabled` field to `true` to restore one. The network module aggregates non-loopback interfaces by default; set `ModuleKind::Network { interface: Some("wlan0") }` to pin it to one interface. Separate network, volume, and battery glyphs remain in the bar; Bluetooth controls remain in the network popup without a Bluetooth bar glyph.

### Status module layout and formatting

All layout and sampling options live in the `MODULES` array in `src/modules.rs`;
no renderer edits are needed to rearrange modules. `alignment` chooses the left,
center, or right group. `order` sorts modules within that group (lower values
first; equal values retain declaration order). Each module keeps its own
`interval`, so fast-changing metrics can refresh more often than battery data.

`format` is a compile-time template supporting `{name}`, `{icon}`, and `{value}`.
For example, `"{icon}: {value}"`, `"{value} ({name})"`, or `"{icon} {value}"`.
`hide_when_empty: true` removes a module when its collector has no value; set it
to `false` to display the configured template with `--` as the value instead.
Disabled modules (`enabled: false`) are never sampled or displayed. The
renderer and mouse dispatcher continue to share the same measured placements,
so changing order, alignment, or formatted text also updates click hitboxes.

Example placement: set a module to `Alignment::Left` with `order: 10`, and
another to `Alignment::Center` with `order: 10`; they are laid out in their
respective groups without modifying bar rendering code.

### Bar profiles

Choose a complete module preset at DWM startup with the `DWM_BAR_PROFILE`
environment variable:

```sh
DWM_BAR_PROFILE=compact dwm-rs
DWM_BAR_PROFILE=balanced dwm-rs
DWM_BAR_PROFILE=dashboard dwm-rs
```

- **compact**: applies compact ordering and slower intervals to enabled modules.
- **balanced**: default; preserves the individual settings in `MODULES`.
- **dashboard**: applies left/center/right placement and faster intervals to
  enabled modules. `full` is an accepted alias for `dashboard`.

The built-in CPU, memory, battery-text, and network-rate modules are disabled
in `MODULES` by default, so changing the profile alone does not make them appear.
Set `enabled: true` on each module you want to display.

Profiles override module visibility, alignment, ordering, overflow priority,
and sampling cadence. They reuse the existing module collectors, formatting,
colors, and click actions. A module explicitly disabled in `MODULES` stays
disabled in every profile. Unknown profile names fall back to `balanced`.
The selected profile is read once at startup; restart DWM with a different
`DWM_BAR_PROFILE` value to switch profiles. Put the desired command in your
`.xinitrc` or display-manager session startup entry.
