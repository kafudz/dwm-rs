# Compositor presentation diagnostics

The built-in compositor uses Present's **synchronized copy** by default. The
server updates the Composite overlay during the vertical blank without relying
on a driver page flip, which is the path that produced the top-edge tearing on
the i915/modesetting machine this compositor was developed on. Asynchronous
presentation is never enabled.

Page flipping is available as an explicit opt-in for hardware or drivers where
it is known to be tear-free:

```sh
DWM_PRESENT_ALLOW_FLIP=1 ./target/release/dwm-rs
```

Run the normal build first to establish the default behavior:

```sh
./target/release/dwm-rs
```

Interpretation:

- Default (copy) is smooth: keep the default. Page flipping was the tearing
  path on this driver.
- Only `DWM_PRESENT_ALLOW_FLIP=1` tears: the driver's flip/scanout path is at
  fault; leave the opt-in unused.
- Copy also tears: investigate bar/window painting, overlay geometry, or the
  driver's synchronized-copy implementation rather than the flip path alone.

Present completion events log their mode at debug level (`COPY`, `FLIP`, `SKIP`,
or `SUBOPTIMAL_COPY`). A skipped frame marks the compositor dirty so the latest
state is rendered again.

The compositor keeps its own root child list up to date from structure and
stacking events, so ordinary frames do not issue a `QueryTree` or
`GetGeometry` round trip before rendering.
