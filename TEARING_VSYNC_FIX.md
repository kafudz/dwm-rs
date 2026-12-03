# Present MSC synchronization fix

The built-in compositor previously submitted PresentPixmap with `target_msc = 0`,
which requests presentation as soon as possible rather than scheduling it against
the display's vertical-blank counter.

The compositor now:

- subscribes to Present CompleteNotify and IdleNotify;
- requests an initial asynchronous MSC notification;
- schedules rendered frames for the next MSC instead of two refreshes later;
- allows at most one queued frame, preventing stale frames from accumulating;
- continues to use IdleNotify as the only signal that a back buffer is reusable.

The target is one MSC tick beyond the last completed frame. Render and Present
requests are ordered on the same X11 connection, so the server receives the
render commands before the presentation request. Scheduling two ticks ahead
while allowing only one outstanding frame unnecessarily halves the maximum
frame rate and causes visible judder on scrolling content and window drags.

## Test

```sh
cargo fmt -- --check
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```

Then test scrolling text in a browser/editor, fast floating-window movement,
resizing, workspace switching, and multi-monitor operation. Compare with the
compositor disabled to isolate X server/driver-specific behavior.
