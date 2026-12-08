# Terminal and compositor resume recovery

## Default terminal

`DEFAULT_TERMINAL` in `src/config.rs` is the single source of truth for the
terminal executable. `Mod+Return` and freedesktop desktop entries with
`Terminal=true` both launch `st-rust`; terminal desktop entries use the
st-compatible `-e` command separator.

## Suspend/resume detection

On Linux, `src/power.rs` compares elapsed `CLOCK_BOOTTIME` and
`CLOCK_MONOTONIC` values. `CLOCK_BOOTTIME` advances during suspend while
`CLOCK_MONOTONIC` pauses. A delta of at least 500 ms indicates that the machine
was suspended. This avoids wall-clock/NTP adjustments and adds no worker thread
or periodic timer. The check runs only when the WM is already awake to process
an X11 event (or its existing popup-child timeout).

When resume is detected, `Wm` shuts down the old compositor and releases its
Composite overlay, Present buffers, Render pictures, Damage objects, and Sync
fences. It then refreshes root and RandR geometry, updates lock/time/status
state, refreshes systray placement, and creates a new compositor pipeline.
If recreation fails, the WM keeps running with direct rendering rather than
reusing potentially stale GPU resources.

## Verification

Run locally on the target Xorg/Intel system:

```sh
cargo fmt -- --check
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```

Then suspend/resume the laptop, wait for the desktop to wake, and verify that
window transparency, shadows/opacity, video playback, screen updates, and
floating-window movement recover without manually restarting dwm-rs.
