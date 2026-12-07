# Dynamic center-module layout

`dynamic_center_module` in `src/config.rs` is enabled by default.

When enabled, center-aligned status modules are positioned dynamically in the
status-module area. The clock/tray group follows a separate, left-biased rule:
it is anchored to the actual monitor midpoint, not the midpoint of the leftover
corridor after removing the occupied workspace/layout prefix. That old corridor
calculation could move the clock/tray group too far to the right.

When `systray_centered` is also enabled, the clock and active XEmbed tray are
measured as one group. The clock remains before the tray, using the configured
`systray_network_gap`. If right-side controls encroach on the group, it shifts
left just enough to avoid them. It never shifts right to compensate for a wider
workspace/layout prefix. If the complete group cannot fit, the tray is hidden;
the clock remains at its monitor-centered position with the same left-only
collision correction when possible. If the clock itself cannot fit, it is not
drawn rather than overlapping another control.

Centered status modules continue to use priority-based overflow, and hidden
modules do not retain click hitboxes. The same measured geometry drives
rendering, tray placement, and click hit-testing.

Set `dynamic_center_module: false` to restore the legacy fixed-midpoint behavior
without left-only collision correction. The legacy systray placement options
remain available through `systray_centered` and `systray_before_network`.

Layout is recomputed from current text and tray widths during normal bar
refreshes; no polling thread or additional background work is introduced.
