# Polybar-style bar roadmap

The current module collector publishes a plain status string through the root-window
property. This preserves compatibility with existing dwm status scripts, but does
not encode independent section geometry, module colors, or per-module click
targets. Those capabilities require a structured protocol and matching hit-test
coordinates in the X11 bar event path.

## Planned structured status protocol

- **Segments:** each segment carries text, foreground/background, alignment,
  and optional action identifier.
- **Rendering:** reserve left/center/right geometry independently and clip
  without overlapping the tray, clock, or workspace area.
- **Mouse:** map pointer coordinates to rendered segment bounds; dispatch only
  configured actions, with modifier/button validation.
- **Compatibility:** plain `_NET_WM_NAME` and existing `xsetroot` text remains
  the fallback for external status sources.
- **Safety:** actions use executable plus argv (no shell string), bounded
  timeouts, output limits, and child reaping.

The current source implements the collector and script timeout/output safety.
The structured renderer and per-module mouse dispatch are not yet connected.
