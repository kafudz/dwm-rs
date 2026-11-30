# dwm-rs

A pure-Rust port of the [kafudz/dwm](https://codeberg.org/kafudz/dwm) patch set for X11. 
Written entirely in safe Rust (`#![deny(unsafe_code)]`) using `x11rb` and `fontdue`.

## Configuration

Like upstream dwm, configuration is done by editing the source code and recompiling.
Edit `src/config.rs` to change keybindings, colors, rules, fonts, and layouts.

## Building

```sh
cargo build --release
```

The compiled binary will be at `target/release/dwm-rs`.

## Running

Add the following to your `~/.xinitrc`:

```sh
exec dwm-rs
```

Start your session with `startx` or via your display manager.

## Features

* **Layouts:** Clockwise (default), Monocle, Floating, with `pertag` support. The clockwise layout places windows in the order they open: left, right, below right, below left, and so on. `Mod+h` / `Mod+l` change the column width.
* **Multi-monitor:** RandR hotplug and per-monitor tags.
* **Systray:** Native XEmbed system tray.
* **Menu:** Built-in application/command launcher (no `dmenu` required).
* **Status bar:** Built-in clock, calendar, network and volume popups, and a battery popup that also holds brightness and the power/session buttons. A Bluetooth status icon distinguishes powered-off, idle and connected states; clicking it opens the Bluetooth section in the network popup. That section lists device names and reported battery levels, warns in red at 20% or below, and can power the adapter, scan, pair, connect, disconnect and forget devices (needs `bluetoothctl` from BlueZ). The root window name (`xsetroot -name`) is still drawn at the right edge.
* **Input load control:** Interactive move/resize coalesces pointer events and caps X11 geometry updates at `Config::refresh_rate` (default 60 Hz, maximum 240 Hz).

## Default Keybindings

`Mod` is `Alt` by default.

* `Mod + Return` : Open terminal (`st`)
* `Mod + p`      : Open application menu
* `Mod + o`      : Open command menu
* `Mod + q`      : Kill focused window
* `Mod + Shift + q` : Quit dwm-rs
* `Mod + Shift + r` : Restart dwm-rs

See `src/config.rs` for the complete list of bindings and mouse actions.

## Cargo Features

Optional patches can be toggled in `Cargo.toml`. All are enabled by default:
`systray`, `text`, `multi-monitor`, `mouse`, `rules`, `refresh-rate`.

To build a minimal version:
```sh
cargo build --release --no-default-features
```

## Licence

MIT — see [LICENSE](LICENSE).

### Configurable status modules

The Polybar-inspired status collector is configured in `src/modules.rs` via
`MODULES`. Each `ModuleSpec` has an `enabled` switch, stable name, display icon/label, explicit
`order`, a responsive `priority`, a formatting `format` template, an alignment
group (`Left`, `Center`, or `Right`), refresh interval, empty-state policy,
and module kind. Higher priority values are retained longer when the bar is
narrow; hidden modules automatically return when space becomes available. Built-in
CPU, memory, and battery collectors read `/proc` and `/sys` directly. `Script`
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

The native status bar includes configurable CPU, memory, battery, and network-rate modules. The network module aggregates non-loopback interfaces by default; set `ModuleKind::Network { interface: Some("wlan0") }` to pin it to one interface. Existing network, volume, battery, and Bluetooth status icons also use state colors (offline/connecting, muted audio, low battery, charging/full, Bluetooth off, and connected). The Bluetooth bar probe is deliberately lightweight; full per-device names and battery readings are loaded by the popup, not by the bar heartbeat.

### Status module layout and formatting

All layout and sampling options live in the `MODULES` array in `src/modules.rs`;
no renderer edits are needed to rearrange modules. `alignment` chooses the left,
center, or right group. `order` sorts modules within that group (lower values
first; equal values retain declaration order). Each module keeps its own
`interval`, so fast-changing metrics can refresh more often than battery or
Bluetooth data.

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

- **compact**: keeps battery and network, hides CPU and memory, and slows the
  remaining refresh intervals to reduce clutter and sampling work.
- **balanced**: default; preserves the individual settings in `MODULES`.
- **dashboard**: places CPU on the left, memory in the center, and battery plus
  network on the right, with faster refresh for live metrics. `full` is an
  accepted alias for `dashboard`.

Profiles override module visibility, alignment, ordering, overflow priority,
and sampling cadence. They reuse the existing module collectors, formatting,
colors, and click actions. A module explicitly disabled in `MODULES` stays
disabled in every profile. Unknown profile names fall back to `balanced`.
The selected profile is read once at startup; restart DWM with a different
`DWM_BAR_PROFILE` value to switch profiles. Put the desired command in your
`.xinitrc` or display-manager session startup entry.
