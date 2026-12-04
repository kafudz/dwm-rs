# Present refresh pacing and tear reduction

The built-in compositor presents its full-screen back buffer through the X11
Present extension. Present requests are submitted without the asynchronous
presentation option, so the server is asked to synchronize presentation to an
eligible display refresh. A zero `target_msc` by itself is not an asynchronous
tearing request; asynchronous presentation is controlled by the Present async
option.

The compositor now:

- subscribes to Present `CompleteNotify` and `IdleNotify`;
- obtains an initial MSC notification before the first frame;
- allows at most one outstanding Present request, avoiding a queue of stale
  frames;
- asks Present for the next vertical blank with `target_msc = 0` and an empty
  option mask. The server calculates the target from its own current clock, so
  the request is always in the future and is executed as a driver page flip
  rather than being downgraded to an in-place copy;
- reads one pixel back from the completed back buffer before submitting it.
  Composition is queued to the GPU; the server flips the buffer at the next
  blank without waiting for that work. The read forces the queued rendering to
  finish, so the flipped buffer is whole and the previous frame cannot show
  through as a horizontal seam. The reply is discarded;
- paces interactive move/resize from Present completion rather than a
  wall-clock sleep. Applying the next geometry immediately after a frame
  completes keeps submissions on the refresh cadence instead of drifting
  relative to the vblank;
- waits for `IdleNotify` before reusing a submitted pixmap;
- ignores damage from windows parked entirely off-screen, so hidden clients
  that keep animating cannot schedule a full render and flip every refresh;
- keeps page flipping enabled by default. A flip swaps the scan-out buffer
  atomically at the vertical blank, which is the only presentation mode that is
  guaranteed tear-free. Present still falls back to a synchronized copy when
  the driver cannot flip a given pixmap;
- offers `DWM_PRESENT_FORCE_COPY=1` to force `PresentOption::COPY` for
  diagnostics. A full-screen copy has to finish inside the vertical blank;
  when it does not, the scan-out catches up with the copy and the seam appears
  near the top of the screen;
- caches the root child list and screen geometry from structure events, so a
  normal frame paints without `QueryTree` or `GetGeometry` round trips;
- does not block on a per-frame X Sync fence. That fence only ordered this
  client's own requests, not other clients' GPU rendering, so it added latency
  without preventing mid-update sampling. The one-pixel readback above is a
  round trip to the same connection, but it is the point where the server has to
  finish the composition that the flip will display.

Tear-free presentation still depends on the X server and driver. Composition
itself guarantees that a frame is complete before it is handed to Present.

## Test

```sh
cargo fmt -- --check
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```

Then test fast window movement, a video with a fast-moving vertical edge, text
scrolling, resizing, workspace switching, and multi-monitor operation. Compare
with the compositor disabled to isolate X server/driver-specific behavior. If a
seam remains, `DWM_PRESENT_FORCE_COPY=1` isolates the copy fallback from the
flip path.

## Damage-limited copy mode (when a page flip is impossible)

Present can page-flip a window only when that window matches one CRTC exactly
and nothing clips it. The compositor presents to the overlay window, which
spans the whole screen, so on a multi-monitor desktop a flip is never possible
and every frame was a **full-screen copy**. A full-screen copy cannot finish
inside the vertical blank, so the scan-out overtakes it and the screen tears.
Some drivers also downgrade flips to copies on a single monitor.

The compositor now switches to *copy mode* automatically when

- RandR reports more than one distinct active CRTC rectangle (also re-checked
  when the screen size changes), or
- a completed frame reports `COPY`/`SUBOPTIMAL_COPY` although a flip was
  requested.

In copy mode it keeps one persistent back buffer, accumulates the bounding box
of what changed (Damage events, window moves/resizes, map/unmap, bar redraws),
repaints only that rectangle (picture clip), and presents it with
`PresentOption::Copy` and an XFixes update region. A small update (clock tick,
cursor, a moving window's old+new rectangles) is copied well inside the blank.
Large updates, such as full-screen video, can still tear in this mode; only a
real flip avoids that.

`DWM_PRESENT_MODE` overrides the choice: `flip` (never switch),
`damage-copy` (always copy), anything else is automatic. The log line
`Present damage-limited copy mode enabled: <reason>` tells you which mode is
running.

## Artifact fix: exact damage and border changes (copy mode)

- A Damage event's `area` only covers what was damaged when the event was
  generated; subtracting the whole damage afterwards discarded anything a
  client painted in between, so a dragged window left stale blocks behind it.
  Copy mode now subtracts into an XFixes region and fetches the exact
  rectangles, so no damaged pixel is lost.
- Border colour changes (focus in/out) produce no Damage event. The WM now
  tells the compositor to repaint that window.

## Artifact fix: keep the old window image while a resize settles

When a window is resized (dragging a tiled window out into floating mode makes
the others re-tile), the compositor used to free the window's image and name a
fresh one. That fresh pixmap is blank until the client repaints, so the
wallpaper (or garbage) showed through the window, most visibly for transparent
terminals. It also composited the window at its new size from the old pixmap,
which left black or transparent bands.

Now the previous image stays on screen until the client repaints (a Damage
event) or 150 ms have passed, and every window is drawn at the exact size of
its pixmap, which is read back from the server when it is named.
