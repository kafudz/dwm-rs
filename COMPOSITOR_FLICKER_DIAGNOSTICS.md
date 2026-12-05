# Compositor presentation diagnostics

The built-in compositor submits synchronous Present requests (`options = 0`,
`target_msc = 0`). Asynchronous presentation is never enabled. The server may
complete a request as a page flip or a copy; the compositor logs the actual
completion mode and can switch to damage-limited copy mode when policy allows.

When X Sync 3.1 or newer is available, each output buffer has a screen-scoped
fence that is used twice per frame:

1. Before painting, `ResetFence` + `TriggerFence` + `AwaitFence` waits for
   already-dispatched rendering operations from clients on that X screen. This
   prevents the compositor from sampling a client pixmap while those operations
   are still being executed.
2. After painting, `ResetFence` + `TriggerFence` marks completion of the
   compositor's own queued Render operations. The same fence is passed to
   Present as `wait_fence`, so the output pixmap is not consumed before it is
   ready.

If X Sync fences are unavailable, the compositor reads one pixel from its
output pixmap before Present. That fallback orders the compositor's own output
rendering, but it cannot provide the screen-wide client-render barrier. Startup
logs explicitly report whether the X Sync path is active.

A synchronized copy can be selected as a diagnostic path:

```sh
DWM_PRESENT_FORCE_COPY=1 ./target/release/dwm-rs
```

Interpretation:

- Default mode is smooth: the normal presentation path is working.
- Only `DWM_PRESENT_FORCE_COPY=1` tears: the copy path is missing the vertical
  blank on this driver, not the page-flip path.
- Both paths show a moving wave through window contents: investigate client
  rendering synchronization and the X server's screen-scoped Sync fence
  support, as well as the driver scan-out path.

Present completion events log their mode at debug level (`COPY`, `FLIP`, `SKIP`,
or `SUBOPTIMAL_COPY`). A skipped frame marks the compositor dirty so the latest
state is rendered again. A flip that the server silently downgrades to a copy is
warned about once.

The compositor keeps its own root child list up to date from structure and
stacking events, so ordinary frames do not issue a `QueryTree` or
`GetGeometry` round trip before rendering. Damage from windows parked entirely
off-screen is still subtracted, but it no longer schedules a full render, so
hidden clients that keep animating cannot force a flip every refresh.
