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
