# DWM-RS native Polybar-style modules — integration candidate

This increment connects structured module snapshots to the real Rust/X11 bar
renderer and button event dispatcher. It does not run Polybar or add a C++
runtime. The existing `xsetroot -name` / `_NET_WM_NAME` status path remains
separate and is drawn before the structured modules.

## Integrated behavior

- CPU, memory and battery values are sampled off the X11 event loop.
- The ticker publishes a versioned module snapshot through the existing
  `_DWM_RS_SYSTEM_STATUS` property. The property contains module names and
  display strings; colors, alignment and actions are resolved from the local
  static module configuration rather than trusted from an X property.
- `bar.rs` renders each module as its own colored segment using its configured
  foreground and background colors. Left, center and right groups are laid out
  independently within the status slot.
- The external `xsetroot -name` text remains visible and is reserved before the
  module group, so legacy status scripts do not need to change.
- The same `Bar::status_module_placements()` function supplies measured
  rectangles to both drawing and event dispatch. It accounts for the tag and
  layout prefix, the status gap, external status text and right-side tray width.
- Per-module clicks match both X11 button and cleaned modifier mask. Actions
  use the existing `Wm::execute()` path and can invoke built-in DWM actions
  (`Calendar`, `Network`, `Volume`, `Battery`, `ToggleBar`, `Menu`, etc.) or a
  literal `Action::Spawn(&[program, arg, ...])` argv vector. No shell parsing is
  used. Child processes go through the existing tracked child lifecycle.
- Older plain-text module property values remain readable as legacy status text.

## Configure modules

Edit `src/modules.rs` and the `MODULES` static. Each `ModuleSpec` defines
`alignment`, `foreground`, `background`, sampling interval, collector and an
optional `ModuleClick`. For example, a left click that opens the volume popup:

```rust
click: Some(ModuleClick {
    button: 1,
    modifiers: 0,
    action: Action::Volume,
})
```

For a custom command, use `action: Action::Spawn(&["/usr/bin/notify-send",
"clicked"])`. Arguments are passed directly to the executable; do not add shell
syntax such as pipes, redirects or command substitution. Modifier values use
the X11 masks documented in `src/keys.rs` (`SHIFT`, `CONTROL`, `MODKEY`, etc.).

## Validation required on a Rust build host

The archive was checked for ZIP integrity. This environment does not have
`cargo`, `rustc` or `rustfmt`, so the integration has **not** been compiled or
executed here. Before treating it as a release, run:

```sh
cargo fmt --check
cargo test --all-features
cargo build --release
```

Then test under DWM/X11: verify left/center/right placement, module colors,
module clicks with and without modifiers, status-script compatibility,
systray overlap, multi-monitor focus changes, and narrow-screen overflow.
If a module group cannot fit without overlap, the renderer deliberately omits
that group layout rather than generating incorrect hitboxes.

### Structured status input hardening

The versioned root-property decoder now accepts each locally configured module at most once and ignores unknown module names. It continues to take colors, alignment, and click actions exclusively from the local compile-time module configuration; the X property supplies display text only. This prevents duplicate records from creating duplicate visual modules or ambiguous click targets.


### Per-module enable/disable switch

Each `ModuleSpec` now has an `enabled` boolean. Set it to `false` to disable a
module while preserving its configuration for later. Disabled modules are
skipped by the sampler and ignored by the structured root-property decoder,
so they cannot be reintroduced by an external X11 property writer.


## Network rates and state-colored status icons

- Added a native Linux `/proc/net/dev` network module with receive/transmit rates.
- The default aggregates non-loopback interfaces; configurations can pin sampling to a named interface.
- Network sampling uses counter deltas and elapsed time, with saturating arithmetic for counter resets.
- Existing compact status icons now receive state-aware foreground colors: offline network red, connecting amber, muted audio gray, low battery red, medium battery amber, and charging/full battery green.
- Icon geometry and click hit-testing are unchanged.
- Added tests for rate formatting and status-icon color selection.


## Configurable module layout and visibility

- Added an explicit `order` value to each module; modules sort by left/center/right
  alignment, then by ascending order. Ties preserve declaration order.
- Added compile-time formatting templates with `{name}`, `{icon}`, and `{value}`
  substitutions. Collector output is sanitized before it is inserted.
- Added `hide_when_empty`: the default hides modules whose collector has no
  reading; disabling it displays `--` in the configured template.
- Retained per-module `enabled` and `interval` settings, so visibility and refresh
  cadence are controlled in the same `MODULES` table.
- Sorting is applied to both sampled snapshots and decoded X11 module snapshots.
  Rendering and click dispatch continue to consume the same measured placements.
- Added tests for formatting tokens, deterministic ordering, and unavailable-module
  placeholder behavior.


## Priority-based responsive overflow

- Added a `priority` (0–255) to each module; higher values are kept longer
  when the module area becomes too narrow.
- The layout removes the lowest-priority module and retries until the remaining
  left/center/right groups fit without overlap. Equal-priority ties remove the
  later-declared module first for deterministic behavior.
- Modules reappear automatically when the available width grows.
- Placement indices continue to refer to the original module slice, allowing
  the renderer and X11 click dispatcher to share the exact same visible set.
- Default retention order favors battery (100), network (70), memory (30),
  and CPU (20). Configure priorities in `src/modules.rs`.
- Added regression tests for low-priority eviction, restoration at wider sizes,
  deterministic tie-breaking, and invalid input lengths.

Validation: ZIP integrity is checked after packaging. This environment does not
provide Cargo, rustc, or rustfmt, so Rust formatting, compilation, and tests
remain to be run on a Rust build host.

## Configurable bar profiles

- Added three built-in presets selected at DWM startup with `DWM_BAR_PROFILE`:
  `compact`, `balanced` (default), and `dashboard` (`full` is an alias).
- Compact keeps battery and network visible, hides CPU and memory, and uses
  slower refresh intervals to reduce visual noise and sampling work.
- Balanced preserves the per-module settings in `MODULES` and remains the
  default for backwards-compatible behavior.
- Dashboard distributes CPU to the left, memory to the center, and battery plus
  network to the right, with faster refresh intervals for live metrics.
- Profile overrides apply to enabled state, alignment, order, overflow priority,
  and sampling cadence without duplicating collector, color, formatting, or
  click-action definitions.
- Locally disabled modules remain disabled in every profile. Unknown profile
  names safely fall back to balanced.
- The selected profile is resolved once per process, ensuring the sampler,
  renderer, and click dispatcher use a consistent configuration. Switching
  profiles requires restarting DWM with a different environment variable.
- Added regression tests for profile parsing, compact visibility, balanced
  defaults, dashboard placement, and local disable precedence.

Example launch commands:

```sh
DWM_BAR_PROFILE=compact dwm-rs
DWM_BAR_PROFILE=balanced dwm-rs
DWM_BAR_PROFILE=dashboard dwm-rs
```

Validation: ZIP integrity is checked after packaging. Cargo, rustc, and rustfmt
are not installed in this environment, so formatting, compilation, and Rust
tests still need to be run on a Rust build host.


## Clock and launcher icon cells

- Increased the centered clock icon cell from 18 px to 20 px at the 96-DPI,
  36 px reference bar size.
- Increased the launcher icon cell from 18 px to 20 px using the same reference.
- Removed the text cap-height clamp for these two cells so their glyphs can use
  the full fitted cell; the existing baseline alignment is retained.
- Drawing width, clock centering/overline geometry, and launcher mouse hit-testing
  all use the same scaled cell size.
- Cells still shrink on short custom bars to preserve the vertical inset.
- Added regression coverage for 20 px cells and their hitbox dimensions.

Validation: source-level checks only; Cargo, rustc, and rustfmt are unavailable
in this environment. Run formatting, Clippy, and tests on a Rust build host.

## Stable CPU usage and panic-free paths

- Popups with periodic refresh (network/Bluetooth, system/battery) now sleep in
  `poll(2)` on the X11 socket until input arrives or the next refresh is due.
  The old 25 ms / 100 ms `poll_for_event` + `sleep` spin (10-40 wake-ups per
  second while a popup was open) is gone.
- The calendar popup checks the weather channel at 10 Hz instead of 50 Hz and
  wakes immediately on input.
- The clock ticker publishes `_DWM_RS_CLOCK_TICK` once per minute, not once per
  second, so the WM no longer wakes and re-checks the clock every second.
- Child-process wait loops (`status_with_timeout`, module commands) back off
  from 2 ms to 50 ms instead of a fixed 10 ms poll.
- Removed the last `expect`/`unreachable!` sites in non-test code; they return
  errors instead of aborting the WM (`panic = "abort"`).
- The crate still has `#![deny(unsafe_code)]`; no unsafe code was added.

Validation: static review only (rustfmt applied). Run `cargo clippy` and
`cargo test` on a build host.

## Battery popup: size and health

- Two dim rows below the battery slider and time estimate:
  `Size 41.6 Wh (design 45.0 Wh)` and `Health 92% · 312 cycles`.
- Read from `/sys/class/power_supply/BAT*` (`energy_full[_design]`, or
  `charge_full[_design]` converted with `voltage_min_design`, plus
  `cycle_count`). Missing data shows "unavailable"; the cycle count is only
  shown when the driver exposes it.
- Health = full capacity / design capacity, rounded.

## Launcher button label

- The launcher icon is replaced by the text label `MENU`, drawn in the bar font
  with the same colour and popup overline as before.
- The button width is the measured label width (at least the old 14 px cell),
  shared by drawing and click hit-testing; the 15 px launcher-to-status gap is
  unchanged.

## Rendering: linear-light text blending

- Glyph and icon edges are now blended in linear light (sRGB tables, no
  floating point in the per-pixel path) instead of on gamma-encoded values.
  Light-on-dark text keeps consistent stroke weight; opaque and empty pixels
  are unchanged and cost nothing extra.
- Cairo/Pango was evaluated and not adopted: it adds C dependencies (glib,
  harfbuzz, fontconfig), a larger resident set and wake-ups, and unsafe code
  outside this crate's control. The renderer stays pure safe Rust.

## Zombie fix: menu and connection-editor launches

- Applications started from the built-in menu and the network popup's
  "edit connections" button were spawned and the `Child` handle dropped, so
  they stayed `<defunct>` while the launching process lived. Both now hand the
  child to a reaper thread.
- Every other spawn site was audited: window-manager launches go through the
  shared child reaper, command helpers wait or kill-and-wait on timeout, and
  in-place restarts adopt inherited children at startup.

## Audit hardening

- Tray: at most 64 docked icons; further dock requests are ignored.
- Weather cache is written to a temporary file and renamed, so it is never
  read half-written.

- Compositor self-heals after errors and fully resets after resume (see TEARING_VSYNC_FIX.md).


- System tray now sits immediately left of the MENU launcher (`systray_centered: false`).
- Popup overline is in step with the popup window: it appears when the clock/status popup maps and disappears the moment it unmaps. A process descriptor wakes the event loop as soon as the popup process exits, so the 250 ms detection lag is gone.

- Caps Lock indicator now sits with the centred clock, immediately left of the clock icon, and is drawn only while Caps Lock is on. It takes no space when off and is hidden instead of overlapping the workspace/layout prefix on narrow bars.

- Default terminal is `st-rust` (Super+Enter and "run in terminal" menu entries). If `st-rust` is not in `PATH`, the C `st` is started instead.
- Compositor after deep sleep: resume is now detected with CLOCK_BOOTTIME vs CLOCK_MONOTONIC (the wall clock can be stepped by NTP after waking and hide the resume). The restart retry starts at 0.5 s and backs off to 10 s without double-counting, and a missing compositor with nothing scheduled always schedules a retry.

- Freeze after wake from deep sleep: the compositor's client-render barrier no longer uses the server-side `AwaitFence`, which blocks the whole X connection until the GPU finishes (and after resume it may take very long). The fence is now polled, so a late GPU only delays one frame; a barrier outstanding for 2 s restarts the compositor.
- A small `stall-watchdog` thread logs `main loop has been stuck for Ns while compositor (...)` when compositor work does not return for 5 s. It only logs.

- Tearing: Present requests now use a vblank divisor of 1. With 0, copies ran immediately (mid-scanout); flips were unaffected. The journal reports whether frames are flipped or copied.

- Tearing on Intel: the journal reports a likely flip-stride mismatch; INTEL_TEARING.md and contrib/xorg/*.conf describe server-side options (xf86-video-intel TearFree, PSR/FBC kernel parameters).

- Added picom-style unredirect of an opaque fullscreen window (video and games page-flip directly); disable with DWM_UNREDIRECT=0.
