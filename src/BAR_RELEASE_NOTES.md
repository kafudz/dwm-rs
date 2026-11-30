# DWM-RS Polybar-style bar — development candidate

This candidate retains the existing DWM bar and root-window status property path.
It adds a configurable status-module model (`modules.rs`) with left/center/right
alignment, per-module RGB colors, safe argv-based script modules, bounded output,
and a pure layout helper.

## Module interaction groundwork

`hit_test_module` maps pointer X coordinates to the same half-open rectangles
returned by `layout_modules`. `module_click_at` resolves a module's configured
button/modifier binding against those rectangles. The intended integration rule
is important: the renderer and X11 event handler must share the exact same
`ModulePlacement` list for a frame. Recomputing widths independently can cause
click targets to drift from the visible modules.

## Not yet integrated

The structured module values and geometry helpers are not yet wired into the
live `bar.rs` drawing path or `event.rs` button dispatcher. The current visible
bar still uses its existing single status string. The configured module
foreground/background values therefore are not yet displayed as independent
colored blocks, and module click actions are not yet launched from X11 events.

## Validation

Added unit tests cover module hit-test boundaries, gaps, exact button/modifier
matching, and invalid/stale module indices. Run on a machine with Rust 1.82+:

```sh
cargo fmt --check
cargo test
cargo build --release
```

This archive was packaged and its ZIP integrity checked in the build workspace.
The Rust toolchain was not available here, so compilation and test execution are
not claimed.
