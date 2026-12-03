# Compositor top-edge flicker diagnostics

The compositor keeps synchronized Present as its default. It does **not** enable asynchronous presentation.

Two opt-in environment switches are available for controlled A/B testing:

- `DWM_PRESENT_FORCE_COPY=1` forces Present's synchronized copy mode instead of letting the server choose a flip when possible.
- `DWM_DISABLE_CLIENT_SYNC_FENCE=1` disables the optional X Sync client-render barrier.

Run the normal build first to establish the default behavior:

```sh
./target/release/dwm-rs
```

Compare the copy path:

```sh
DWM_PRESENT_FORCE_COPY=1 ./target/release/dwm-rs
```

Compare without the client-render fence:

```sh
DWM_DISABLE_CLIENT_SYNC_FENCE=1 ./target/release/dwm-rs
```

Compare both diagnostic switches together:

```sh
DWM_PRESENT_FORCE_COPY=1 DWM_DISABLE_CLIENT_SYNC_FENCE=1 ./target/release/dwm-rs
```

Present completion events log their mode at debug level (`COPY`, `FLIP`, `SKIP`, or `SUBOPTIMAL_COPY`). A skipped frame now marks the compositor dirty so the latest frame is rendered again.

Interpretation:

- Flicker disappears only in forced-copy mode: likely driver/page-flip/scanout path.
- Flicker disappears only when the Sync fence is disabled: likely client-render fence interaction or unnecessary synchronization on this driver.
- Flicker remains in both tests: investigate bar/window painting, overlay geometry, and driver output scanout rather than the Present flip path alone.

These switches are diagnostic; the normal default path remains unchanged except for retrying skipped frames and logging Present modes when debug logging is enabled.
