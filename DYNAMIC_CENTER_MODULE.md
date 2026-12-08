# Dynamic centre-module layout

`dynamic_center_module` and `systray_centered` are enabled by default, and
`systray_after_caps_lock` is disabled. The centre is therefore laid out as one
dynamically measured group:

`Caps Lock -> Clock -> System tray`

The group is anchored to the actual monitor midpoint, not the midpoint of the
remaining corridor after removing occupied workspace/layout labels. If
right-side controls (MENU and status labels) encroach, the complete group
shifts left just enough to avoid them. It never shifts right to compensate for
a wider workspace/layout prefix.

The gaps are measured between visible edges. The Caps Lock-to-clock gap,
clock-to-tray gap, and tray-to-MENU clearance use the configured
`systray_network_gap`. The system tray's internal icon spacing remains
controlled independently by `systray_spacing`.

If the tray does not fit, Caps Lock and clock remain centred and the tray is
hidden for that layout. If even the Caps Lock + clock pair cannot fit, the
clock remains as the fallback where possible. If the clock itself cannot fit
without overlapping the workspace/layout prefix or right-side controls, it is
not drawn. Hidden controls do not retain click hitboxes.

The same measured layout drives bar rendering, clock click hit-testing, Caps
Lock placement, and XEmbed tray placement. As the clock text, status labels,
monitor geometry, or tray icon widths change, the group is recomputed during
normal bar refresh; no polling thread or additional background work is used.

Set `systray_after_caps_lock: true` to restore the legacy right-side
`Caps Lock -> System tray -> MENU` arrangement. Set `dynamic_center_module:
false` to restore the legacy fixed-midpoint clock behavior.
