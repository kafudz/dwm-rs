# Compositor health, RandR events and runtime checks

## Automatic recovery
The compositor now tracks its own health (`Health` in `src/compositor.rs`):

- 3 Present frames in a row that never complete: the output path is dead.
- 4 frames in a row sent with a window surface that could not be named: stale
  Composite state.
- more than 6 output-buffer allocations within 10 s: runaway allocation.
- any render error.

Each of these tears the compositor down and flags it. The WM
(`supervise_compositor`) rebuilds it after 0.5 s, doubling the delay up to 10 s,
and gives up after 8 consecutive failures; a compositor that ran for 60 s resets
the back-off. Direct rendering keeps the screen usable in between. Another
compositor taking over the selection is not a failure and is never restarted.

## RandR
CRTC and output change events (not only screen-size changes) now reach
`update_geometry`, so plugging, unplugging or changing a monitor is picked up
without restarting. Per-monitor state was already preserved across hotplug.

## Runtime checks
`contrib/runtime-checks.sh` exercises zombie cleanup, repeated window resizing,
a RandR re-apply, and tells you how to verify suspend recovery. Unit tests cover
the failure thresholds and the back-off.

## Not done: configuration hot reload
Configuration is compile-time (`DEFAULT_CONFIG`); there is no config file to
reload. It needs a decision on file format and location first.
