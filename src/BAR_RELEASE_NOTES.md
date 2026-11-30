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

## Wi-Fi signal and Ethernet link indicators

- Added a Wi-Fi signal module backed by Linux `/proc/net/wireless`; it can auto-select the strongest visible wireless interface or target a configured interface name.
- Signal quality is normalized to 0–100 and rendered as a compact five-level text meter, with the driver's signal level shown in dBm when available.
- Added an Ethernet link module backed by `/sys/class/net`; physical wired devices are detected without treating loopback, wireless, or virtual interfaces as Ethernet.
- Wired link state and negotiated speed are displayed, and a detected disconnected Ethernet link receives the configured critical foreground color.
- Both collectors are sampled by the existing background ticker and do not perform I/O in the X11 event loop.
- Added regression checks for signal-meter levels and interface filtering.

The Wi-Fi and Ethernet modules are enabled in the default `MODULES` list. On systems without a corresponding interface, the module is simply omitted. To pin either collector to one device, edit its `interface` field in `src/modules.rs`.


## Bluetooth status icon integration

- Added a compact Bluetooth icon to the existing right-side status cluster when a BlueZ controller is available.
- The icon distinguishes adapter-off, powered-idle, and connected states; its foreground changes to red when off and green when a device is connected.
- Clicking the Bluetooth icon opens the existing network/Bluetooth popup, anchored to the Bluetooth icon itself.
- The popup already lists paired and nearby devices, connection state, and per-device battery percentage when BlueZ exposes it.
- Bluetooth status polling stays in the existing background status worker; it does not run in the X11 event loop.
- Added state mapping, icon classification, color, and default click-binding regression tests.

Validation for this archive: ZIP integrity checked. Rust formatting, compilation, and tests must be run in an environment with the Rust toolchain.
