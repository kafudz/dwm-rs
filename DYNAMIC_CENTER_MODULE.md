# Dynamic center-module layout

`dynamic_center_module` in `src/config.rs` is enabled by default.

When enabled, center-aligned status modules are positioned in the free corridor
between the occupied left and right module groups. The centered group is not
pinned to the raw monitor midpoint: its position is recalculated from the live
widths of both side groups and its own measured text width. This keeps the gaps
on both sides balanced as values change.

When `systray_centered` is also enabled, the clock and active XEmbed tray are
measured as one center group. The clock remains before the tray, using the
configured `systray_network_gap`, and the whole group is balanced between the
workspace/layout area and the right-side Caps Lock, launcher, and status
controls. A growing or shrinking tray moves the clock by the corresponding
half-width change so the combined group remains centered.

If the full clock/tray group cannot fit, the clock remains centered by itself
and the tray is hidden. This avoids overlapping existing controls. Centered
status modules continue to use priority-based overflow, and hidden modules do
not retain click hitboxes.

Set `dynamic_center_module: false` to restore absolute monitor-midpoint
placement for center-aligned status modules and the clock. The legacy systray
placement options remain available through `systray_centered` and
`systray_before_network`.

The same measured geometry drives drawing and click hit-testing. Layout is
recomputed from current text and tray widths during normal bar refreshes; no
polling thread or additional background work is introduced.
