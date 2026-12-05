# st-rust

A Rust-native terminal emulator foundation ported from the supplied customized
suckless `st` tree. The application source in `src/` is Rust only and the crate
forbids unsafe Rust in its own code (`#![forbid(unsafe_code)]`). Window-system
and PTY implementation details are delegated to maintained Rust crates.

This is an incremental port, not a feature-identical replacement for the
original C/X11 implementation. It provides the terminal core, PTY lifecycle,
software-rendered window, common keyboard and mouse input, scrollback viewing,
and a bounded VT parser. The
feature table below is intentionally explicit about the remaining gaps.

## Preserved defaults

- 80 columns × 24 rows, `/bin/sh` fallback, and `st-rust-256color` as `$TERM`.
- Midnight Slate colors and the `#121314` background from the provided
  `config.h`.
- JetBrainsMono Nerd Font Mono is the default primary font and is installed as
  a package dependency on Arch. `ST_RUST_FONT` overrides it; otherwise the
  bounded fallback chain tries VictorMono Nerd Font and then DejaVu Sans Mono.
  Additional Nerd Font and Powerline faces supply private-use glyphs before
  generic Noto/DejaVu symbols. Mono variants are preferred for icon fallback.
- 14 px default font size, 10 px window border, and 8-column tab stops. Runtime font zoom uses Ctrl+= / Ctrl+Plus and Ctrl+-; Ctrl+0 restores 14 px.

Set `ST_RUST_FONT=/absolute/path/to/MonoNerdFont-Regular.ttf` to select a
primary font supported by fontdue (TrueType outlines). The first installed candidate in `src/config.rs`
is otherwise used; JetBrainsMono Nerd Font Mono is first. Set `ST_RUST_FALLBACK_FONTS` to a platform-separated list of
additional `.ttf`/`.otf` font files when you want to choose the icon fallback
chain explicitly (colon-separated on Linux), for example:

```sh
ST_RUST_FONT="$HOME/.local/share/fonts/JetBrainsMonoNerdFontMono-Regular.ttf" \
ST_RUST_FALLBACK_FONTS="$HOME/.local/share/fonts/0xProtoNerdFont-Regular.ttf" \
  st-rust
```

Set `ST_RUST_CJK_FONT=/absolute/path/to/NotoSansCJK-Regular.ttc` to override the
optional CJK fallback. The renderer checks the Arch `noto-fonts-cjk` collection,
region-specific Adobe Source Han Sans OTF files, and the compact WenQuanYi
Micro Hei collection. On Arch, install one of these options:

```sh
# Full Pan-CJK coverage (large package, about 299 MiB installed)
sudo pacman -S noto-fonts-cjk

# Or install only the regional Source Han face you need:
sudo pacman -S adobe-source-han-sans-cn-fonts  # Simplified Chinese
# adobe-source-han-sans-jp-fonts               # Japanese
# adobe-source-han-sans-kr-fonts               # Korean
# adobe-source-han-sans-tw-fonts               # Traditional Chinese (Taiwan)
# adobe-source-han-sans-hk-fonts               # Traditional Chinese (Hong Kong)

fc-cache -f
```

`ST_RUST_CJK_REGION=jp|kr|sc|tc|hk` selects Japanese, Korean, Simplified Chinese,
Traditional Chinese (Taiwan), or Hong Kong forms from the Noto collection and
prioritizes the matching Source Han regional subset. When unset, `LC_ALL`,
`LC_CTYPE`, and `LANG` are checked; non-CJK locales default to SC. The application
prints the selected primary and CJK font paths at startup, or a clear warning if
no CJK fallback font is available. If the glyph style is not appropriate for
one locale, set the matching `ST_RUST_CJK_REGION` explicitly. CJK fonts are loaded separately from Fontdue
and rasterized lazily through Swash so the large TTC glyph table is not eagerly
expanded. Their glyphs use the primary font baseline and are horizontally
scaled from the font's advance to fill the existing one- or two-cell span. This
keeps CJK glyphs visually proportional to the JetBrainsMono cell grid without
changing ASCII cell metrics, cursor, selection, or wrap geometry. A separate CJK glyph cache is
capped at 256 entries / 4 MiB.

Set `ST_RUST_COLOR_EMOJI_FONT=/absolute/path/to/NotoColorEmoji.ttf` to override the optional color-emoji face. The default lookup checks common Noto Color Emoji locations; install `noto-fonts-emoji` on Arch for bitmap emoji coverage. Color rendering supports COLRv0/CPAL layered glyphs and embedded bitmap strikes where provided by the font. COLR v1 paint graphs remain unsupported.

When no explicit fallback list is supplied, the renderer scans common Linux
font directories and per-user font directories for filenames containing `Nerd`, `Powerline`, or the legacy `Meslo NF` naming. Discovery is shallow and capped at 1,024 directory entries and
64 discovered candidates; candidate ordering prefers mono and regular/medium
faces, then loads at most three automatically discovered icon faces. The full
candidate path list is capped at 96 and invalid optional font files are skipped
while searching for up to eight usable faces. Font-file symlinks are
canonicalized, but symlinked child directories are not followed. Up to eight faces
are loaded; each file is capped at 64 MiB and aggregate font input is capped at
64 MiB. The first face sets monospace cell metrics and the shared text baseline,
while later faces supply missing codepoints by cmap coverage. Scalar fallback
glyphs use their own bearings and advance metrics and are clipped to their cell;
shaped runs are clipped to the span of their participating cells. No
Fontconfig process, C binding, or FFI is used. Unsupported optional font formats
are skipped. Unicode grapheme boundaries
are tracked with a fixed-size cell tail; multi-scalar graphemes receive bounded
OpenType shaping inside their existing cell. Eligible adjacent text cells with
matching style and selection state can also be shaped as bounded runs for
contextual forms and ligatures. Runs stop at selection/style and procedural-glyph
boundaries; ZWJ/variation-selector clusters remain grapheme-local. Full Unicode
bidirectional layout and exact ZWJ emoji composition on fonts without sequence
support remain unsupported. Color emoji rendering is handled by the optional Swash font chain for supported COLRv0/CPAL and embedded bitmap formats; COLR v1 paint graphs remain unsupported.

## Renderer profiling

Normal builds have no renderer profiling timers or cache counters. To build a
local diagnostic binary, use:

```bash
CARGO_PROFILE_RELEASE_STRIP=none RUSTFLAGS="-C debuginfo=2" \
  cargo build --release --features renderer-profile
./target/release/st-rust
```

The instrumented renderer reports frame timing, glyph/shaping cache hit rates,
evictions, and cache memory occupancy every 300 frames and at shutdown. See
`PERFORMANCE.md` for repeatable workloads and `perf` commands. Do not use the
instrumented binary when measuring normal release overhead.

## Build

Install a recent stable Rust toolchain, then run. This source archive does not
include a generated `Cargo.lock` because Cargo was unavailable during preparation;
run `cargo generate-lockfile` on the build host and preserve that file with your
release/package source so dependency resolution remains reproducible.

```sh
cargo build --release
cargo test
cargo run --release

# Install the provided terminal description for ncurses applications:
tic -sx -o "$HOME/.terminfo" st-rust.info
```

Run a specific command inside the terminal with:

```sh
st-rust -e htop

# Allow terminal applications to write the desktop clipboard via OSC 52:
ST_RUST_OSC52=write st-rust

# Also allow applications to read clipboard text (more permissive):
ST_RUST_OSC52=read-write st-rust
```

`winit` and `softbuffer` provide X11/Wayland window integration. Depending on
your distribution and enabled display backends, the corresponding development
packages for X11, Wayland, and xkbcommon may also be required. There is no C
source file, `build.rs`, hand-written FFI, Xlib, Xft, Fontconfig, or FreeType
binding in this project. The external platform crates encapsulate platform
interfaces internally.

## Implemented in this first port

- Separate `app`, `pty`, `parser`, `terminal`, `render`, and `config` modules.
- PTY child creation, asynchronous reads/writes, child exit reporting, explicit
  termination on close, and terminal resize propagation.
- Event-driven redraw wakeups. The event loop waits while idle rather than
  polling continuously.
- UTF-8 decoding across arbitrary PTY read boundaries, bounded CSI parameter
  parsing, bounded OSC title strings, and bounded OSC/CSI storage.
- Basic cursor movement, screen/line erasure, scrolling regions, insert/delete
  characters and lines, alternate screen, SGR attributes, 16/256/truecolor,
  device attributes, and device status reports.
- SGR italic rendering, event-driven blinking text (codes 5/6), single/double/
  curly/dotted/dashed underlines (4, 4:1 through 4:5, and 21), overline (53/55),
  and semicolon- or colon-form indexed/truecolor foreground, background, and
  underline colors. SGR 21 remains distinct from bold/faint reset (22).
- Custom horizontal tab stops (`ESC H`, `CSI 0 g`, `CSI 3 g`) and backward tab
  (`CSI Z`), with default eight-column stops.
- DEC origin mode (`CSI ? 6 h/l`) and autowrap mode (`CSI ? 7 h/l`), including
  cursor addressing constrained to the active scroll region.
- Alternate-screen modes 47/1047/1049 and cursor save/restore mode 1048; mode 47
  preserves its alternate buffer, while 1047/1049 start with a cleared buffer.
- Wide-cell integrity repair after overwrites, character edits, erases, and
  screen resizes.
- Common text, navigation, function, and control key input.
- Transient IME preedit overlays with bounded composition storage and
  grapheme-level OpenType shaping; committed composition text is forwarded to
  the PTY without inserting preedit text into the terminal grid.
- Bounded scrollback viewport with mouse-wheel navigation when applications
  have not enabled mouse reporting, plus Shift+PageUp/PageDown/Home/End.
- Mouse text selection with a visible highlight: single-click character
  selection, double-click Unicode-aware word selection, triple-click line
  selection, reverse-direction dragging, and edge-triggered drag auto-scroll.
  Selection text extraction is wide-cell-aware and owns the Linux PRIMARY
  selection after a drag is completed.
- Clipboard copy/paste shortcuts (Ctrl+Shift+C / Ctrl+Shift+V), Shift+Insert and
  middle-click PRIMARY paste using the native Linux clipboard selections.
- DEC bracketed paste mode (private mode 2004) with bounded 512 KiB paste payloads.
- OSC 52 clipboard requests for the standard CLIPBOARD (`c`) and PRIMARY (`p`)
  targets, advertised to terminfo-aware applications through the `Ms` extended
  capability. OSC 52 is disabled by default; `ST_RUST_OSC52=write` permits child
  applications to set clipboard contents, while `ST_RUST_OSC52=read-write`
  also permits them to read clipboard text. Only enable read access for trusted
  child applications: a program running in the terminal can otherwise retrieve
  copied passwords or other clipboard data. Decoded payloads and generated
  responses are bounded, malformed base64 is rejected, and clipboard requests
  are queued with a fixed limit.
- X10, normal, button-event, and any-event mouse tracking modes; legacy X10
  and SGR mouse encodings with modifier and wheel reporting.
- Unicode grapheme clustering using the Unicode grapheme-break algorithm, with up to eight bounded trailing scalars per cell. Combining sequences, Hangul syllable sequences, regional-indicator flags, variation selectors, emoji modifiers, and ZWJ sequences remain a single selectable terminal grapheme. Emoji-presentation selectors can widen a cell when the following grid cell is available; multi-scalar graphemes use OpenType shaping when one loaded face supports the complete cluster, and eligible adjacent cells can be shaped together when their style and selection state match. Optional Swash color-font rendering handles supported COLRv0/CPAL and embedded color bitmap glyphs; unsupported clusters keep the bounded scalar-overlay fallback. Full bidi layout and COLR v1 paint graphs remain unsupported.
- DEC G0/G1 character-set designation (`ESC ( 0`, `ESC ) 0`) with SO/SI shifts, including VT100 Special Graphics mapping.
- Procedural software rendering for common light/heavy/double box lines, diagonals, block elements, shades, quadrants, Braille patterns, Powerline branch emblem, and the four standard Powerline separators. Nerd Font/Powerline font discovery supplies the wider private-use icon set (for example Devicons, Seti, Codicons, Octicons, Font Awesome, Material Design Icons, and other installed patched glyphs) through exact font cmap coverage when those glyphs are present in a selected face.
- DECSCUSR cursor shape and blink modes (block, underline, bar; blinking or steady), with event-driven blink scheduling while focused.
- Runtime font zoom from 8–32 px using Ctrl+= / Ctrl+Plus, Ctrl+-, and Ctrl+0; font reloads are transactional and clear the glyph cache only after successful loading.
- Maximum grid dimensions of 512 × 256 and scrollback bounded by both 10,000
  lines and 1,000,000 total stored cells.
- Bounded glyph cache (4,096 entries), grapheme and adjacent-run shaping caches
  with a shared 512-entry budget, baseline-aligned font fallback, and checked
  software-buffer drawing. Adjacent runs are capped at 64 UTF-8 bytes / 64 glyphs
  and clipped to their allocated cell span; cursor and selection geometry remain
  cell-based.

## Not yet at upstream `st` parity

- Rectangular selection, semantic word/line drag extensions beyond the current
  linear snapping behavior, and advanced selection gestures. Clipboard integration
  uses the platform clipboard backend rather than a hand-written X11 selection
  protocol.
- Printer mode, window-operation controls, advanced IME cursor/spot
  positioning, and key mapping customization from the original `config.h`.
- Full DEC private-mode coverage, all OSC commands, DCS/APC/PM payload support,
  additional national replacement character sets, sixel graphics, and complete terminal reset semantics.
- Fontconfig-like family matching, full Unicode bidirectional layout, shaping
  across style/selection boundaries or beyond the 64-byte run cap, complete ZWJ
  emoji composition on faces without sequence support, COLR v1 paint graphs and
  color-font formats not covered by the COLRv0/embedded-bitmap renderer, and exact
  coverage of every Unicode box-drawing weight/junction. Current run shaping is
  bounded and uses one loaded face for each run.

These are deliberate port milestones; unsupported escape sequences are ignored
rather than being forwarded to the host shell or interpreted as window actions.
The bundled terminfo description advertises the implemented subset, including
normal-mode SGR mouse support and DEC Special Graphics (`acsc`) mappings.

## Memory and process-safety notes

- The application crate uses `#![forbid(unsafe_code)]`. Clipboard access is provided by the maintained `arboard` Rust crate; Wayland data-control is enabled, but the compositor must support the protocol for PRIMARY selection.
- Terminal dimensions, eight bounded grapheme-extension scalars per cell, CSI parameter count/value
  and per-parameter colon-subparameter count, 64 KiB OSC payload length, OSC 52
  decoded payload size and request count,
  scrollback line and total-cell counts, per-font and aggregate font input sizes,
  fallback face count, font discovery directory-entry/candidate counts, shaped
  cluster bytes, shaped glyph count/cache entries, input chunk size/queue depth,
  output queue bytes, input paste payload bytes, terminal response bytes, and glyph-cache size are capped.
- PTY reads and child waiting happen outside the UI thread. Input uses a
  bounded writer channel; output uses a back-pressured 1 MiB queue, coalesces
  small reads into at most 8 KiB chunks, and uses a single wake event rather
  than allowing an unbounded event backlog.
- Grid indexing uses checked collection access in the renderer and dimension
  clamps before allocation.
- Closing the window requests child termination; PTY handles are owned and
  dropped through RAII.

The maintainer confirmed 0.1.3 with 51 passing tests, 0.1.4 with 60 passing
tests, 0.1.5 with 67 passing tests, and 0.1.6 with 71 passing tests, including
successful Arch packaging and installation. The 0.1.6 suite had 71 passing tests
on the maintainer's Arch host. The 0.1.7 source contains 76 tests; this 0.1.8
revision adds five font-discovery/Powerline tests (81 total) and still requires
Cargo compilation, test, Clippy, and package verification on the target Arch host.

## License

The upstream `st` copyright and license notice is retained in `LICENSE`.
