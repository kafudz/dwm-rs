# Resize border artifact fix

## Symptoms addressed

A stale or mismatched line along a window edge while an interactive resize is
in progress can occur when the compositor renders a newly allocated Composite
pixmap using cached window dimensions from a previous ConfigureNotify event.

## Source changes

`src/compositor.rs` now:

- stores the actual width and height reported by the named Composite pixmap;
- queries the named pixmap geometry when creating a new surface;
- composites using those server-reported dimensions instead of recomputing
  `window_width + 2 * border_width` from potentially stale cached values;
- reconciles the cached interior width/height from the pixmap dimensions;
- discards and retries the frame with full-screen damage when the cached
  geometry changed during surface creation, preventing a clip calculated for
  the previous size from being presented;
- clears the cached pixmap dimensions when the old surface is released; and
- cleans up the named pixmap if geometry lookup or Picture creation fails.

The implementation remains Rust-only and uses the existing safe `x11rb`
connection API. No new polling loop, thread, dependency, or unsafe block was
added.

## Validation

Archive integrity and patch applicability were checked. Rust compilation,
Clippy, unit tests, and runtime resize testing were not run in this environment
because `cargo` and `rustc` are unavailable.

Run locally:

```sh
cargo fmt -- --check
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```

Then resize floating windows slowly and quickly, especially with a visible
one-pixel border and with applications that redraw slowly after ConfigureNotify.

## Settle repaints (follow-up)

A client repaints its new backing pixmap some time after the resize, and its
Damage report can cover only part of what it drew, so a strip along the edge
(border or unpainted terminal padding, as with st-rust) could stay stale.

Every resize (the WM's own `resize_window` and any real size change seen in
`ConfigureNotify`) now schedules three repaints at +24 ms, +84 ms and +234 ms.
Each one drops the named pixmap (it may be an intermediate size), re-names it
from the server's current one, and repaints the whole outer rectangle. The
event loop sleeps until the next due repaint via `poll(2)`; nothing runs when no
window was resized.

## Client redraw request (second follow-up)

If a line survived the repaints, the stale pixels are inside the client's own
window pixmap (for example the strip beside a terminal's cell grid that the
client does not draw after a resize), so no compositor repaint can remove it.
From the second settle step on, the compositor now also sends the window a
synthetic `Expose` for its whole interior. Clients redraw on Expose, exactly as
they would on a server that does not composite. The event changes no pixels.

## Trail of old borders (root cause)

The photographed artifact, many thin lines in the border colour spread over the
window and growing denser toward its far corner, is a trail of old right and
bottom borders. The Composite backing pixmap includes the border, and the
default NorthWest bit gravity makes the server copy the old pixmap into the
resized one, so every drag step leaves one border strip inside the interior.
Terminals draw only changed cells and never overwrite them.

Managed windows now get `BitForget` gravity before WM-driven border/size
changes, when the compositor discovers their surfaces, and again on resize
settle. The startup-order correction below also covers clients scanned before
the compositor is created; synthetic `Expose` requests ask clients to redraw
their full interiors.


## Startup-order correction (border-trail follow-up)

The WM's startup order scans and manages already-viewable clients before
`start_compositor()` constructs the compositor. The old manage-time guard
checked `self.compositor.is_active()`, which is false for every window in that
initial scan. Those restored windows therefore retained the default
NorthWest bit gravity and could keep copying old right/bottom border pixels
into each newly resized backing pixmap.

The follow-up correction now:

- assigns `BitForget` to new clients whenever compositor support is configured,
  before changing their border width;
- assigns `BitForget` to every existing managed client when the compositor is
  successfully started;
- sends a full-window synthetic `Expose` to those existing clients so border
  trails already present in their current pixmaps can be repainted;
- applies `BitForget` when the compositor discovers additional top-level
  windows itself, including override-redirect windows; and
- checks the X11 attribute-change request instead of silently discarding its
  result.

This closes the startup-order hole that left restored windows with the old
NorthWest gravity. The change does not add polling, threads, or per-frame
synchronization work.

## Border removed during the resize itself (real fix for the trail)

Bit gravity did not stop the trail: the Composite server copies the old backing
pixmap, border included, into the resized one regardless of gravity, so each
resize step left one old border strip inside the interior.

Now no border exists at the moment of the copy:

- Interactive resize: the border is dropped when the drag starts (the window
  moves by the border width so its interior stays put) and restored together
  with the final geometry in one request on release.
- Layout, float toggle, fullscreen exit and client ConfigureRequest resizes:
  `strip_border_before_resize` sends `border_width(0)` immediately before the
  ConfigureWindow that already sets the border again (the ConfigureRequest path
  now sets it explicitly).

The border is therefore not drawn while dragging a resize; it returns on release.

## Border kept visible while dragging

While a resize drag has the real X border removed, the compositor draws the
border itself (selected-border colour, same width) around the window, so it no
longer disappears during the drag. It is removed again when the real border is
restored on release.
