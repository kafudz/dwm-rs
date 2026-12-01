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

The default `dynamic_center_module: true` balances center-aligned status
modules between the occupied left and right groups, rather than pinning them to
the raw monitor midpoint. It also balances the clock and XEmbed tray as one
measured center group when `systray_centered` is enabled. The layout measures
the live tag/layout prefix, right-side controls, clock text, and active tray
width on refresh. As content changes width, the center group repositions while
keeping its surrounding gaps balanced. If the clock/tray group no longer fits,
the clock remains centered by itself and the tray is hidden rather than
covering another control. Set the option to `false` to restore absolute
monitor-center placement for center modules and the clock.


### Priority-based responsive overflow

Each module has a `priority` (0–255); higher values are retained longer when
the available bar width is insufficient. The layout drops the lowest-priority
modules first, and on equal priorities drops later-declared modules first.
Hidden modules are automatically restored as width becomes available. Drawing
and click dispatch use the same surviving placements, so hidden modules have
no stale or invisible hitboxes. When enabled, the configured priorities favor battery (100), network (70),
memory (30), then CPU (20).
