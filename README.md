# dwm-rs

A small dwm port in safe Rust for X11 (`x11rb`, `fontdue`). Based on
[kafudz/dwm](https://codeberg.org/kafudz/dwm).

## Build

```sh
cargo build --release
```

Run it from `~/.xinitrc` with `exec dwm-rs`.

## Configure

Edit `src/config.rs` and rebuild. Keybindings, colours, fonts, rules and
layouts all live there. `Mod` is `Alt`; `Mod+Return` opens `st-rust` (also used for
`.desktop` entries with `Terminal=true`), `Mod+p` opens the menu, and
`Mod+Shift+q` quits.

Layouts: `Mod+t` tiling, `Mod+f` floating, `Mod+m` monocle, `Mod+g` tiling with 12 px
window gaps (press again to go back to plain tiling), `Mod+Space` cycles all four.

## More

Bar details and status modules: [BAR_FEATURES.md](BAR_FEATURES.md).

MIT licence.
