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

## Not yet implemented (do not advertise as Polybar parity)

The current drawing/event architecture still receives a single flattened
status string. Consequently this build does **not** yet provide per-module
foreground/background colors, independently positioned left/center/right
rendered blocks, per-module mouse hitboxes, or per-module click actions. The
existing DWM click bindings and built-in launcher/network/volume/battery
interactions remain separate and continue to use their existing hit regions.

Those features require a structured status protocol from the sampler through
`Monitor`, a renderer that measures and draws individual segments, and hitbox
geometry shared by drawing and `ButtonPress` dispatch. They must be implemented
and tested together before claiming a complete Polybar-style bar.

## Verification status

This source change has not been compiled or test-run in this environment
because `cargo`, `rustc`, and `rustfmt` are unavailable. Run `cargo fmt --check`,
`cargo test --all-features`, and `cargo build --release` with the pinned Rust
1.82+ toolchain before deploying. Treat this archive as a release candidate,
not a certified release.
