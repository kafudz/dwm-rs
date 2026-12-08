# Present refresh pacing and client-render synchronization

The built-in compositor redirects application windows with Composite, paints
their named pixmaps into full-screen buffers with Render, then presents those
buffers through X Present. Present requests are submitted without the
asynchronous option, so they are synchronized to an eligible display refresh.
A zero `target_msc` by itself is not an asynchronous tearing request.

The frame path uses two distinct synchronization barriers when X Sync 3.1 or
newer is available:

1. **Client-to-compositor barrier, before sampling windows.** Each output
   buffer owns a screen-scoped X Sync fence. Before any window pixmap is
   composited, the compositor resets and triggers that fence, then issues
   `AwaitFence`. The X Sync protocol guarantees that `TriggerFence` becomes
   signaled only after previously dispatched rendering requests affecting that
   screen have completed, including requests from other clients. `AwaitFence`
   prevents the compositor connection from processing the subsequent Render
   requests until that signal occurs. This prevents the compositor from
   sampling client surfaces in the middle of already-dispatched drawing.
2. **Compositor-to-Present barrier, after painting.** After the compositor has
   queued its own Render work, it resets and triggers the same fence again and
   passes it as Present's `wait_fence`. Present therefore cannot consume the
   output pixmap before the compositor's rendering has completed.

Fences are created initially triggered so the first `ResetFence` is valid.
The `AwaitFence` between each trigger and the next reset is important: X Sync
allows the trigger's state change to be deferred until rendering completes.

When X Sync fences are unavailable, the compositor falls back to a 1x1
readback of its output pixmap. That orders the compositor's own output
rendering before presentation, but cannot provide the same screen-wide
client-render barrier. The compositor logs this fallback at startup.

The compositor also:

- subscribes to Present `CompleteNotify` and `IdleNotify`;
- obtains an initial MSC notification before the first frame;
- allows at most one outstanding Present request, avoiding a queue of stale
  frames;
- asks Present for the next vertical blank with `target_msc = 0`, a zero
  divisor/remainder, and no asynchronous option. The driver may complete the
  request as a flip or a copy; the compositor checks the reported completion
  mode and switches to damage-limited copy mode when policy permits;
- paces interactive move/resize from Present completion rather than a
  wall-clock sleep;
- waits for `IdleNotify` before reusing a submitted pixmap. `CompleteNotify`
  alone does not guarantee that the server has stopped reading the pixmap;
- ignores damage from windows parked entirely off-screen, so hidden clients
  that keep animating cannot schedule a full render every refresh;
- keeps page flipping enabled by default when the driver and CRTC layout allow
  it. Present can fall back to a synchronized copy when the driver cannot flip;
- offers `DWM_PRESENT_FORCE_COPY=1` to force `PresentOption::COPY` for
  diagnostics. Damage-limited copy mode can reduce the work for small updates,
  but large copies may still miss the vertical blank;
- caches the root child list and screen geometry from structure events, so a
  normal frame paints without `QueryTree` or `GetGeometry` round trips.

Tear-free output still depends on the X server, driver, GPU scheduling, and
display hardware. The two fences address the ordering between client drawing,
compositor drawing, and Present; they cannot compensate for a driver that
reports a flip but performs an in-place copy incorrectly.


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

## Tearing after suspend/resume

Causes found: a render error right after resume permanently disabled the
compositor (direct drawing, tearing, until restart); the resume path kept stale
pending frames and buffers; the event loop could not fire the watchdog without
an X event; frames presented while the driver was re-initialising fell back to
copies.

Changes: resume now clears the pending frame and recreates the buffers; frames
are held 250 ms after a resume or RandR change; a compositor that stopped on an
error is restarted with 1 s..30 s backoff; while the compositor is active the
event loop wakes at least once a second to check the monotonic/realtime clock
divergence, so a resume is noticed even when the server sends no RandR event and
no input arrives. It no longer blocks indefinitely in `wait_for_event`.

## Responsiveness under heavy load

A busy client can produce DamageNotify events faster than the WM dispatches
them. Two paths made that worse:

- copy mode performed a synchronous `DamageSubtract` + `XFixesFetchRegion`
  round trip inside every DamageNotify handler, and
- the event loop built a frame after every single dispatched event.

Damage objects are now coalesced. The handler only marks the object dirty and
queues it; `present_if_dirty` subtracts it (and, in copy mode, fetches the exact
region) once per object per frame. While a frame is in flight, new damage keeps
accumulating without touching the server.

The event loop also dispatches a bounded batch of up to 64 already-queued events
before presenting, so input that arrived during a damage burst is handled before
the next composite. A wait that becomes readable for input dispatches that input
before building a frame. Together these bound input latency when the system is
compiling, copying, or otherwise saturating the CPU.

## Flip mode repaints only what changed

A page flip alternates two back buffers. Previously the compositor kept one
damage list, so it had to repaint the entire 1920x1080 target on every flip;
otherwise the buffer that had been out of use for one frame would show its old
contents. A 10x10 clock update therefore cost a full-screen composite.

Each back buffer now owns its own damage list. Damage is recorded into both
buffers, and a buffer consumes only its own list when it is drawn. Because that
list contains everything that changed since the buffer's previous frame, a
partial update is still complete: the untouched part of the buffer is exactly
what it showed last time. A freshly created buffer is marked invalid and its
first frame is painted in full.

The same change makes the off-screen filter effective again. Damage from a
window parked outside the screen no longer schedules a frame, and when a target
does receive only off-screen damage it is skipped without clearing the other
buffer's pending work.

A skipped Present or a frame that never completed forces a full repaint: the
server may never have displayed that frame, so the screen cannot be assumed to
match any buffer's contents.

Inherited-child adoption is also called exactly once at startup. `Wm::new` used
to repeat it, which spawned a second waiter thread for every inherited process
and a second `/proc` janitor.


## Copies were not synchronised to the vertical blank

Every PresentPixmap request used `target_msc = 0, divisor = 0`. For Present
that means "as soon as possible". A page flip still waits for the next vblank
(the hardware only flips then), but a COPY is executed immediately, while the
display is being scanned out. Wherever the driver refuses to flip (a pixmap that
cannot be scanned out, several CRTCs under one overlay, Intel/modesetting
after a resume) every frame was therefore an unsynchronised copy, which is
the tear line seen at any copy size.

All requests now use `divisor = 1`: the server picks the first vblank after the
request, atomically, and holds the copy until then. Flips behave as before.

The journal now says which path the server really takes:

* `Present is page-flipping frames (tear-free path confirmed)`
* `Present is copying frames at the vertical blank (copy mode)`
* `Present is copying frames: the driver did not page-flip them`

If tearing remains, send these lines. Server-side, `Option "TearFree"` for the
modesetting driver exists only in newer X servers; `man modesetting` lists it
when available.

## Fullscreen windows bypass the compositor (picom's `unredir-if-possible`)

The page-flip path is unreliable for buffers the compositor allocates, but a
fullscreen application (video player, game, browser fullscreen) allocates its
own scanout-capable buffers and page-flips them itself, if nothing sits between
it and the display. While one opaque window covers the whole screen and is the
topmost viewable window for 0.4 s, the compositor now unmaps its overlay and
releases the redirection, exactly as picom does. The moment another window
maps above it, or it leaves fullscreen, compositing resumes and every window is
repainted from new pixmaps.

* Journal: `fullscreen window found; compositing paused ...` and
  `fullscreen window gone; compositing resumed`.
* Disable with `DWM_UNREDIRECT=0` in the environment.
* Only a window that spans the whole root counts, so on a multi-monitor desktop
  a window fullscreen on one output is still composited.
