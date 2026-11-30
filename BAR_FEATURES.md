# Polybar-inspired dwm-rs bar modules

The bar remains part of dwm-rs and uses its existing Rust/X11 renderer. No
Polybar executable, C++ runtime, shell polling loop, or new crate dependency
is required.

## Current built-in modules

- **Workspaces and layout**: the existing dwm tag and layout indicators.
- **Clock/date**: the existing centred clock and calendar interaction.
- **System tray**: the existing XEmbed tray implementation.
- **Network and audio**: the existing status icon cluster and popup controls.
- **CPU**: utilization sampled from `/proc/stat` using deltas between samples.
- **Memory**: used memory calculated from `MemTotal` and `MemAvailable` in
  `/proc/meminfo`.
- **Battery**: percentage and charging state read from
  `/sys/class/power_supply` when battery hardware is present.

CPU, memory, and battery text is appended to the normal root-window status
string. Existing `xsetroot -name` and `_NET_WM_NAME` status scripts continue to
work. Module snapshots are sampled by the background ticker every two seconds
and published through `_DWM_RS_SYSTEM_STATUS`; X11 property notifications
cause the bar to redraw only when the snapshot changes.

Missing procfs/sysfs data omits the corresponding module. Sampling performs no
external command execution and never runs in the X11 event loop.
