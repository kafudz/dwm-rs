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


### Dynamic module colors

Modules now support optional warning and critical percentage thresholds. CPU
and memory use `HigherIsWorse`; battery uses `LowerIsWorse`. The sampler keeps
the metric alongside the cached display value, and the structured status
decoder derives colors from the local module configuration and the bounded
percentage in the displayed value. The root property still cannot supply
arbitrary RGB colors or actions. Script modules may participate when their
output includes a parseable percentage such as `42%`.

Default thresholds are CPU 70/90%, memory 75/90%, and battery 30/15% (warning /
critical). Set both thresholds to `None` for a fixed color.


## Network rates and state-colored status icons

- Added a native Linux `/proc/net/dev` network module with receive/transmit rates.
- The default aggregates non-loopback interfaces; configurations can pin sampling to a named interface.
- Network sampling uses counter deltas and elapsed time, with saturating arithmetic for counter resets.
- Existing compact status icons now receive state-aware foreground colors: offline network red, connecting amber, muted audio gray, low battery red, medium battery amber, and charging/full battery green.
- Icon geometry and click hit-testing are unchanged.
- Added tests for rate formatting and status-icon color selection.

## Bluetooth status icon and peripheral battery warnings

- Added a compact Bluetooth status glyph to the existing right-side status
  cluster. It distinguishes powered-off, powered-on/idle, and connected states.
- The bar ticker uses a lightweight two-command BlueZ probe; it does not run
  the popup's full per-device discovery or battery-query workload.
- The Bluetooth glyph opens the existing network/Bluetooth popup and is
  anchored to its own icon. The default left-click binding is configured.
- The popup already lists paired and nearby device names; connected device
  battery percentages are now emphasized, and any reported peripheral battery
  at or below 20% receives a red low-battery warning. Connect/disconnect and
  right-click forget actions remain available on warning rows.
- Added unit coverage for icon states, connected-device parsing, and the
  peripheral low-battery threshold.

## Configurable status icon cluster

The compact network/volume/battery/Bluetooth icon cluster now has one
compile-time configuration table in `src/network.rs`:

- `enabled` hides an individual icon without changing the other icons.
- `glyph` optionally replaces that category's glyph with one single Nerd Font
  character. Keep custom glyphs unique so hit testing continues to identify
  the intended popup. `None` retains the state-specific built-in glyphs.
- `foreground`, `warning_foreground`, `critical_foreground`,
  `healthy_foreground`, and `muted_foreground` control its state palette.
- Existing click actions remain independently configurable in
  `src/config.rs` through `DEFAULT_CONFIG.buttons`; hiding or changing a glyph
  does not change the action associated with that icon category.

Optional text labels are not part of this iteration: the current status cluster
uses fixed-size icon cells, and labels need variable-width drawing and matching
hit-test geometry. The text-based status modules remain available for labeled
items in the meantime.
