# Polybar-inspired native dwm-rs bar

The bar remains part of dwm-rs and uses its existing Rust/X11 renderer. It does
not launch Polybar or require a C++ runtime.

## Existing DWM bar features

- Workspaces/tags and layout indicator.
- Centered clock and calendar popup.
- XEmbed system tray.
- Network, audio, battery status icons and popup controls.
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


### Bluetooth status indicator

When a BlueZ controller is available, the compact bar status cluster shows Bluetooth off, powered-idle, or connected state. The connected icon uses the healthy accent and the powered-off icon uses the critical accent. Clicking it opens the existing Bluetooth section in the network popup; connected devices show battery percentage when their firmware and BlueZ expose it.
