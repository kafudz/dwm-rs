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
- waits for `IdleNotify` before reusing a submitted pixmap;
- does not force `PresentOption::COPY`, allowing the X server/driver to use a
  page flip when the overlay target and driver support it, with synchronized
  copying as the fallback;
- waits on the X Sync screen fence before sampling client window pixmaps, then
  queues fence reset/trigger/await in protocol order with a single blocking
  synchronization point.

The driver may still choose a copy path. Whether a flip is available depends on
the X server, driver, overlay target, display topology, and pixmap compatibility.
This change therefore enables a tear-reduction path; it cannot guarantee that
every X11 driver will expose page flipping for the Composite overlay.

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
