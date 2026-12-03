# Present refresh pacing and tear reduction

The built-in compositor presents its full-screen back buffer through the X11
Present extension. Present requests are submitted without the asynchronous
presentation option, so the server is asked to synchronize presentation to an
eligible display refresh. A zero `target_msc` by itself is not an asynchronous
tearing request; asynchronous presentation is controlled by the Present async
option.

The compositor now:

- subscribes to Present `CompleteNotify` and `IdleNotify`;
- obtains an initial MSC notification and paces later submissions against that
  presentation clock;
- allows at most one outstanding Present request, avoiding a queue of stale
  frames;
- paces interactive move/resize from Present completion rather than a
  wall-clock sleep. Applying the next geometry immediately after a frame
  completes keeps the next request a full refresh away from the vblank instead
  of drifting toward it, where the server can fall back to an unsynchronized
  copy;
- waits for `IdleNotify` before reusing a submitted pixmap;
- forces `PresentOption::COPY` by default, so the server performs a synchronized
  copy into the overlay at the vertical blank instead of a driver page flip
  (page flipping was the tearing path on i915/modesetting and is now opt-in via
  `DWM_PRESENT_ALLOW_FLIP=1`);
- caches the root child list and screen geometry from structure events, so a
  normal frame paints without `QueryTree` or `GetGeometry` round trips;
- does not block on a per-frame X Sync fence. That fence only ordered this
  client's own requests, not other clients' GPU rendering, so it added latency
  without preventing mid-update sampling.

Tear-free presentation still depends on the X server and driver implementing the
synchronized copy correctly. Composition itself guarantees that a frame is
complete before it is handed to Present.

## Test

```sh
cargo fmt -- --check
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```

Then test fast window movement, a video with a fast-moving vertical edge, text
scrolling, resizing, workspace switching, and multi-monitor operation. Compare
with the compositor disabled to isolate X server/driver-specific behavior.
