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
* **Status bar:** Built-in clock, calendar, network and volume popups, and a battery popup that also holds brightness and the power/session buttons. The network popup has a Bluetooth section below Wi-Fi that switches the adapter on and off, scans, pairs, connects and forgets devices (needs `bluetoothctl` from BlueZ); the root window name (`xsetroot -name`) is still drawn at the right edge.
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
`MODULES`. Each `ModuleSpec` has an `enabled` switch, stable name, display icon/label, alignment
group (`Left`, `Center`, or `Right`), refresh interval, and module kind. Built-in
CPU, memory, and battery collectors read `/proc` and `/sys` directly. `Script`
modules accept an executable plus a literal argv list (no shell expansion), a
bounded timeout, and a 4 KiB stdout cap. For example:

```rust
ModuleSpec {
    enabled: true,
    name: "volume",
    icon: "VOL",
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

The native status bar includes configurable CPU, memory, battery, and network-rate modules. The network module aggregates non-loopback interfaces by default; set `ModuleKind::Network { interface: Some("wlan0") }` to pin it to one interface. `ModuleKind::WifiSignal { interface: None }` reads Linux `/proc/net/wireless`, selects the strongest detected Wi-Fi interface, and displays a five-level signal meter plus dBm when available; set `Some("wlan0")` to pin it. `ModuleKind::EthernetLink { interface: None }` detects physical wired interfaces through sysfs and displays link state and negotiated Mbps; it shows `DOWN` in the critical color when a detected wired interface has no carrier. These collectors only read procfs/sysfs and run on the background sampler. Existing network, volume, and battery status icons also use state colors (offline/connecting, muted audio, low battery, and charging/full).


The compact status cluster also includes a Bluetooth indicator when a BlueZ controller is available. It distinguishes powered-off, idle and connected states; clicking it opens the existing Bluetooth device controls, including per-device battery readings when supported.
