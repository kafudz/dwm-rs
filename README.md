# dwm-rs

A small dwm port in safe Rust for X11 (`x11rb`, `fontdue`). Based on
[kafudz/dwm-rs](https://codeberg.org/kafudz/dwm-rs).

## Build

```sh
cargo build --release
```

Run it from `~/.xinitrc` with `exec dwm-rs`. The display-manager session
(`contrib/dwm-rs-session`, installed as `dwm-rs-session` by the PKGBUILD)
runs `~/.xinitrc` when present and falls back to starting `dwm-rs` directly.

## Configure

Edit `src/config.rs` and rebuild. Keybindings, colours, fonts, rules and
layouts all live there. `Mod` is `Alt`; `Mod+Return` opens `st-rs` (also used for
`.desktop` entries with `Terminal=true`), `Mod+p` opens the menu, and
`Mod+Shift+q` quits.

Layouts: `Mod+t` tiling, `Mod+f` floating, `Mod+m` monocle, `Mod+g` tiling with 12 px
window gaps (press again to go back to plain tiling), `Mod+Space` cycles all four.
`Mod+v` toggles hiding vacant tags in the bar; urgent tags blink once a second.

`Mod+grave` toggles a scratchpad terminal: spawned floating on first use, then
shown/hidden in place on the current tag (command and title in `src/config.rs`).
`Mod+arrows` focuses by direction, and `Mod+Tab` / `Mod+Shift+Tab` cycle
workspaces. The calendar popup's wttr.in weather lookup is off by default;
enable it with `weather_enabled` in `src/config.rs` or `DWM_RS_WEATHER=1`.

MIT licence.
