# Compositor presentation diagnostics

The built-in compositor asks Present for a **page flip** (`options = 0`,
`target_msc = 0`). A flip swaps the scan-out buffer atomically at the vertical
blank and is the tear-free presentation mode. Asynchronous presentation is never
enabled.

Rendering itself is queued to the GPU asynchronously, and the X server does not
wait for it before issuing the flip. The compositor therefore reads one pixel
back from the finished back buffer before calling Present. The read forces the
server to complete the queued composition, so the display engine cannot scan out
a half-rendered buffer. The reply is discarded and costs one small round trip
per frame.

A synchronized copy is kept only as a diagnostic path:

```sh
DWM_PRESENT_FORCE_COPY=1 ./target/release/dwm-rs
```

Interpretation:

- Default (flip) is smooth: the normal path is working.
- Only `DWM_PRESENT_FORCE_COPY=1` tears: the full-screen copy is missing the
  vertical blank on this driver, not the flip path.
- Both tear: look at the composited content itself (a client pixmap sampled
  mid-update) or at the driver's scan-out path.

Present completion events log their mode at debug level (`COPY`, `FLIP`, `SKIP`,
or `SUBOPTIMAL_COPY`). A skipped frame marks the compositor dirty so the latest
state is rendered again. A flip that the server silently downgrades to a copy is
warned about once.

The compositor keeps its own root child list up to date from structure and
stacking events, so ordinary frames do not issue a `QueryTree` or
`GetGeometry` round trip before rendering. Damage from windows parked entirely
off-screen is still subtracted, but it no longer schedules a full render, so
hidden clients that keep animating cannot force a flip every refresh.
