# Native status modules: implementation notes

This build keeps the bar native to dwm-rs. It does not launch Polybar and does
not add a C++ runtime.

## Implemented in this source tree

- CPU utilisation sampled from `/proc/stat`.
- Memory utilisation sampled from `/proc/meminfo` (`MemAvailable`).
- Battery capacity and charging state sampled from `/sys/class/power_supply`.
- Optional custom script modules. Configure an executable and literal argv in
  `src/modules.rs`; commands are never interpreted by a shell.
- Per-module refresh intervals and left/center/right grouping in the sampler.
- Structured `ModuleValue` snapshots now retain module name, text, alignment,
  foreground/background RGB values, and optional button/modifier/argv action
  metadata. The legacy `sample()` string API remains available.
- A shared `layout_modules()` geometry helper calculates segment rectangles for
  left, centered, and right groups. It rejects layouts that would overlap
  rather than returning misleading hitboxes. Tests cover centered placement,
  right alignment, empty groups, invalid bounds, and overflow.
- Script execution has a bounded timeout and retained output limit. Output is
  drained after the retention limit to avoid filling the child's stdout pipe.
- Script output is normalized to one line: control characters are removed,
  whitespace is collapsed, Unicode is preserved, and visible output is capped
  at 128 characters so scripts cannot inject terminal escapes or multiline
  layouts into the bar. Regression tests cover these rules.
- Module collection runs on its own worker thread and publishes snapshots over
  a one-slot channel. Slow custom scripts therefore do not block the 1 Hz X11
  clock/property heartbeat or the window-manager event loop.
- The legacy root-window status path remains intact: `xsetroot -name` continues
  to set the external status text.

## Still required before full Polybar-style release

The structured snapshot and geometry API are groundwork, not a fully connected
renderer. The current X11 drawing/event path still consumes a flattened status
string. Per-module colored drawing, live left/center/right placement in the bar,
shared render/hitbox rectangles, and per-module mouse action dispatch are **not
implemented yet**. The optional click metadata is declarative only; no click
handler invokes it yet. Existing DWM click bindings and built-in
launcher/network/volume/battery interactions remain separate and unchanged.

The remaining integration must pass structured snapshots to the X11 thread,
render each segment with its own colors, persist the exact rectangles used for
rendering, and dispatch only matching button/modifier actions through the
existing child-process lifecycle manager. It must also avoid overlap with tags,
layout, clock, status icons, and systray.

## Verification status

This source change has not been compiled or test-run in this environment
because `cargo`, `rustc`, and `rustfmt` are unavailable. Run `cargo fmt --check`,
`cargo test --all-features`, and `cargo build --release` with Rust 1.82+ before
deploying. Treat this archive as a release candidate, not a certified release.

## Latest interaction-foundation increment

- Added `module_at_x()`, a shared half-open rectangle hit-test helper. It maps a
  pointer coordinate to the exact module index from `layout_modules()` output;
  adjacent segments cannot both own a boundary pixel.
- Added `module_click_argv()`, which resolves a binding only when both the X11
  button number and modifier mask match exactly. It returns a literal argv
  vector, never a shell string.
- Added regression tests for rectangle boundaries, gaps, out-of-range pointer
  coordinates, and exact button/modifier matching.

These helpers are unit-testable foundations. They are not yet wired into
`event.rs` or the live bar renderer; the limitations above still apply.
