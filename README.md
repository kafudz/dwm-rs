# dwm-rs

[![CI](https://codeberg.org/kafudz/dwm-rs/actions/workflows/ci.yml/badge.svg)](https://codeberg.org/kafudz/dwm-rs/actions)

A pure-Rust port of [dwm](https://dwm.suckless.org/), targeting the
`kafudz/dwm` patch set. Zero C dependencies on the hot path. One audited
`unsafe` module for the systray's XImage bridge.

## Status: v0.1

**Working**
- Substructure redirect / WM handshake
- Window management (map, configure, unmap, destroy)
- Tile / Monocle / Floating layouts
- 9-tag model with focus stack per monitor
- Keybindings (Mod4 = Super)
- Focus-follows-mouse
- Colored-block bar with clickable tags
- Kill-client, toggle-floating, toggle-fullscreen
- Systray selection ownership (XEmbed TBD)
- Audited `xcb_bridge` for pixel reads (used in v0.2)

**TBD**
- Xft-free text rendering in bar (fontdue)
- Full XEmbed protocol
- Multi-monitor (RandR)
- Runtime config (`config.toml`)
- Status text via root-window name

## Build
