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
