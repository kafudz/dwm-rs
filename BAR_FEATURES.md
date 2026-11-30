# Polybar-inspired native dwm-rs bar

The bar remains part of dwm-rs and uses its existing Rust/X11 renderer. It does
not launch Polybar or require a C++ runtime.

## Existing DWM bar features

- Workspaces/tags and layout indicator.
- Centered clock and calendar popup.
- XEmbed system tray.
- Network, audio, battery, and Bluetooth status icons and popup controls.
- Bluetooth icon states for powered-off, idle, and connected; click opens the
  existing Bluetooth device controls. Device names appear in the popup, with
  a red low-battery warning for reported peripheral batteries at or below 20%.
- Caps Lock indicator and application launcher.

## Structured status modules

`src/modules.rs` defines CPU, memory and battery collectors plus optional
script modules. Each module has a name, icon/label, refresh interval, left /
center / right alignment, RGB foreground/background colors, and an optional
mouse action. Optional warning/critical thresholds can change foreground color
based on a parsed percentage; CPU/memory use high-is-worse thresholds, while
battery uses low-is-worse thresholds. Script commands use a literal executable and argument vector,
run off the X11 event loop, have a bounded timeout, and have their output
sanitized and capped.

The live bar renderer draws each module as a separate colored segment.
Left-aligned modules start at the module area's left edge, center-aligned
modules are centered as a group, and right-aligned modules are anchored to the
right edge. The exact same measured rectangles are used for click hit-testing.
A module click may invoke a built-in DWM action or a custom `Action::Spawn`
argv vector; button and modifier masks must match.

The existing `xsetroot -name` / `_NET_WM_NAME` status path is preserved and is
rendered before the module group. Dynamic colors are selected from local
configuration using bounded percentage values; the X11 property cannot provide
arbitrary colors or actions. Existing tag, layout, clock, network,
launcher and systray interactions remain in place.

See `src/BAR_RELEASE_NOTES.md` for configuration examples and validation steps.
- Compile-time configurable status icon visibility, custom single-glyph overrides, optional short labels, state palettes, and independent popup click bindings. Label widths are measured and included in the same hitboxes used for mouse dispatch.

### Live status values

The compact status cluster can show live values beside its Network, Volume,
Battery, and Bluetooth icons. Network receive/transmit rates are sampled from
`/proc/net/dev`; volume is read from PulseAudio/PipeWire's `pactl` interface;
battery percentage comes from Linux power-supply sysfs; Bluetooth shows the
first connected device name when BlueZ exposes one. Values are collected by
the background status worker and published through a private root-window
property, never queried from the X11 event loop. When the full value-bearing
cluster would collide with left-hand bar content, the renderer automatically
hides values while preserving icons, configured short labels, and matching
click targets.
