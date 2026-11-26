# dwm-rs

A safe, pure-Rust port of the [kafudz/dwm](https://github.com/kafudz/dwm)
patch set for X11, developed at [Codeberg](https://codeberg.org/kafudz/dwm).
The window-manager logic is Rust; the X11 protocol layer is
[x11rb](https://github.com/rust-x11rb/x11rb). There is no C code and no
`unsafe` in this crate (`#![deny(unsafe_code)]`).

## Status

This is a complete, compiling port of the upstream C fork. Window-manager
semantics, appearance, key/button bindings, rules, bar drawing and `dwmstatus`
interoperability mirror `config.h`/`dwm.c`; configuration stays compile-time in
`src/config.rs`, just as upstream keeps it in `config.h`.

## Implemented

- WM selection handshake (refuses to start if another WM owns
  `SUBSTRUCTURE_REDIRECT`), EWMH root properties, `_NET_SUPPORTING_WM_CHECK`
- Window manage/unmanage, size hints, transients, fixed-size and dock windows
- Nine tags with per-monitor selection, focus stack, and all four tag
  operations (view, toggle-view, tag, toggle-tag)
- Tile / floating / monocle layouts with `nmaster`, `mfact`, and zoom; `NextLayout`
  cycles through all three configured layouts. Floating restores each window's
  original size, and moves/resizes made while floating are remembered
- Focus-follows-mouse, keyboard focus navigation, urgency hints
- Fullscreen with EWMH state and geometry restore, floating toggle, kill client
- Bar: clickable tag blocks with occupancy/urgency indicators, layout symbol,
  root-window status text, top/bottom toggle, systray area reservation
- Clock in the centre of the bar (refreshed once a minute); a left click opens
  a native system popup (`dwm-rs --calendar`) with a weather strip above the
  month calendar. Weather comes from `wttr.in` via `curl` (3 s timeout, cached
  for 15 minutes); the calendar opens from cache immediately and refreshes the
  weather asynchronously, so a slow network never delays the window. Arrows/
  PageUp/PageDown change month, Up/Down year, Home/`t` today, Escape or a click
  outside closes
- Compact status icons at the right of the 32 px bar, immediately after the
  systray and before the status text: network (Wi-Fi, wired, connecting or
  offline), volume, brightness, battery and a red power button. They are drawn
  in uniform 16 px square cells with 16 px gaps. The leading inset is 2 px;
  the systray-to-system-icon gap is 10 px and status-text separation is 6 px.
  Systray icons use 14 px internal/edge spacing. The clock glyph is rendered
  separately at 16 px. Clock, network, volume, brightness, battery and power
  glyphs, including embedded systray icons, are raised 2 px above their
  centred positions, with a zero top-edge clamp for short bars. Clock time
  and workspace labels both use a 16 px
  font by default. The network glyph is
  polled every 5 s off the WM thread; the ticker reconnects after X-connection
  failures and republishes a heartbeat so a restarted WM can recover the bar
  state. The previous icon sequence is loaded from the root property at startup
  to keep the status area visible and clickable immediately. A failed systray
  selection acquisition is retried on those heartbeats. Clicking the network or
  power icon opens the same popup with devices,
  nearby Wi-Fi networks and an "Edit connections" action
  (`nm-connection-editor`). Only one built-in modal popup (calendar or system)
  runs at a time: clicking its active bar item toggles it closed, while opening
  the other popup replaces it. Keyboard and pointer grabs are acquired as one
  session and released on every exit path. Network/audio/brightness reads run
  concurrently with bounded timeouts, so a stalled desktop service cannot
  leave the system popup waiting indefinitely. Click the Wi-Fi heading to
  enable/disable the NetworkManager radio; click an access point to connect,
  or click the active
  access point to disconnect. Secured networks use `nmcli --ask` in `st`,
  `x-terminal-emulator` or `xterm` so the passphrase is entered in a terminal,
  not stored in the command line. The bottom of that popup contains Lock
  (`i3lock`), Log out (`loginctl terminate-session`), Reboot (`systemctl reboot`)
  and Shut down (`systemctl poweroff`); destructive actions require a second
  click to confirm. Action failures are reported with `notify-send` when
  available. Needs NetworkManager's `nmcli`; without it the label falls back
  to `/sys/class/net`
- System popup volume and brightness sliders use a one-pixel horizontal track
  with a 1px-wide, 11px-tall vertical handle; the battery indicator uses the
  same one-pixel track without a handle. The wider rows remain clickable for
  comfortable pointer interaction.
- Systray/XEmbed: `_NET_SYSTEM_TRAY_S0` ownership, `MANAGER` announcement,
  XEmbed dock requests, icon reparenting/layout, pinning/spacing/icon-size
  options. By default the tray sits immediately before the right-side network
  icon cluster; set `systray_before_network = false` to pin it to the far right.
- Multi-monitor via RandR (active-monitor discovery with connected-output/CRTC
  fallback, cloned-output de-duplication, hotplug, per-monitor tags)
- Mouse move/resize with snap; each drag drains the event queue and applies only
  the newest pointer position per frame, so the window tracks the cursor with no
  backlog and no sleeps
- `dwmstatus`: panel geometry reservation, root status text, popup floating with
  self-placed geometry, and re-raise after restart
- Media keys (brightness/volume), native dynamic application menu (dmenu
  replacement), terminal, refresh, restart, quit
- Per-workspace settings (dwm `pertag`): every tag remembers its own layout,
  master count, master size and bar visibility
- Config mirrors upstream `config.h`: rules, key/button tables, colours, fonts
- Xft-style Nerd Font text rendered in pure Rust (`fontdb` + `fontdue`), with
  `TEXTW()`-equivalent hit testing and bar layout

## Cargo features

All features are enabled by default. Each one maps to a concrete behaviour;
`--no-default-features` still compiles as a reduced WM.

| Feature | Alias | What it enables |
| --- | --- | --- |
| systray | xembed | System-tray selection owner and XEmbed icons |
| text | — | Bar text drawing and status-text measurement |
| multi-monitor | — | RandR output discovery and per-monitor state |
| mouse | — | Mouse move/resize and focus-follows-mouse |
| rules | — | WM_CLASS / title window rules |
| dwmstatus | dwmstatus-panel | Panel reservation, popups, root status text |
| refresh-rate | refresh_rate | Move/resize tuning flag; dragging currently coalesces motion events rather than rate-limiting |

## dwmstatus interoperability

The WM and `dwmstatus` share three X11 contracts:

- bar windows advertise `WM_CLASS=dwm/dwm`, so the panel can find the bar and
  adopt its geometry and height;
- panels advertise `WM_CLASS=dwmstatus`, so dwm reserves status space and keeps
  them above the bar; popups use `dwmstatus-popup` and stay outside that
  reservation;
- a root `WM_NAME` — including the single blank space `dwmstatus` writes —
  suppresses dwm-rs's fallback status text instead of being treated as missing.

## Application menu

`Alt+P` opens the built-in application menu and `Alt+O` the PATH-command menu.
Neither needs `dmenu` to be installed. The menu is a short-lived child of the
WM, so the WM keeps servicing X events while the menu owns the keyboard.

The window is 400 px wide and centered on the focused monitor. Its height
follows the number of matching entries, up to the available screen height.
Entries are rebuilt on every launch from XDG `.desktop` files or `PATH`
executables, with vertical padding and blank space between rows. The mode-aware
prompt is a clean editable text field with a visible caret and no divider line:
type to filter, use Left/Right and Home/End to move inside the prompt,
Backspace/Delete/Ctrl+U/Ctrl+K/Ctrl+W to edit it, and Up/Down, Page Up/Down,
Tab or Ctrl+N/P to move through results. Clicking a row launches it directly.
Executables are started with `Command`, never through a shell.

It can also be invoked manually:

    dwm-rs --menu apps
    dwm-rs --menu commands --geometry 0,30,1920,1050

## Configuration

There is deliberately no runtime `config.toml`: upstream is configured by
editing `config.h` and recompiling, so this port mirrors that model in
`src/config.rs`. The default face is `VictorMono Nerd Font`: the main/status
font is 12 px, workspace labels (and clock text) use `workspace_font` at 16 px,
and tile/float/monocle layout icons use `layout_font` at 14 px. Leave either
specialised font empty to inherit the main `font`. If VictorMono Nerd Font is
not installed, the renderer tries its configured fallback faces. Alt+Shift+R
restarts the WM, matching upstream.

## Build

    cargo build --release
    cargo test
    cargo clippy --all-targets -- -D warnings
    cargo fmt --all -- --check
    cargo check --no-default-features

The release profile uses LTO, one codegen unit, panic=abort and stripping.

## Run

    DISPLAY=:0 ./target/release/dwm-rs

Start it from `.xinitrc` (alongside `dwmstatus`, if you use it):

    dwmstatus &
    exec dwm-rs

Default modifier is Mod1 / Alt, matching upstream `config.h`.
`Mod+Shift+Q` quits, `Mod+Shift+R` re-execs, `Mod+R` refreshes geometry.

## Architecture

    src/
      main.rs      binary entry point (CLI parsing, menu child, WM startup)
      lib.rs       crate root, #![deny(unsafe_code)], module exports
      atom.rs      atom interning + typed X11 property access
      bar.rs       bar geometry and Xft-equivalent bar drawing
      client.rs    client state, size-hint application
      calendar.rs  month-calendar popup child process
      clock.rs     bar clock text and the once-a-minute tick
      config.rs    compile-time configuration (mirrors config.h)
      event.rs     event routing
      font.rs      pure-Rust font discovery, measurement and rasterisation
      keys.rs      key/button bindings, keysym map, actions
      layout/      pure tiling algorithms + unit tests
      monitor.rs   per-monitor state, focus stack
      network.rs   network status icon and the network popup
      rules.rs     window rules (WM_CLASS / title matching)
      status_panel.rs  dwmstatus panel/popup geometry helpers
      systray.rs   systray ownership and XEmbed docking
      util.rs      geometry and tag helpers
      wm.rs        lifecycle, EWMH, RandR, mouse operations, commands

Window-manager policy is deliberately separated from protocol calls so the
layout, tag, hint, RandR geometry and configuration logic can be unit tested
without an X server. These layers are covered by unit tests that run without a
display (a few font tests only need a face installed on disk).

## Licence

MIT — see [LICENSE](LICENSE).
