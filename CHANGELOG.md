# Changelog

## Unreleased — 0.2.8 erase/delete correctness and CPU

- Fix stray underlines, strike-through, overlines, solid reverse-video blocks
  and blink/invisible state appearing on cells blanked by EL/ED/ECH/DCH/ICH,
  line scrolling and wide-pair repair. Blank cells now inherit only the current
  background colour (xterm/st BCE behaviour) via `erase_style`.
- Scroll/insert/delete-line fills now use the same background-only erase style
  instead of a hard-coded default blank, so DL/IL and scrolling match EL/ED.
- `delete_chars`/`insert_chars` shift the row in place with `rotate_left/right`
  (O(cols)) instead of one `Vec::remove/insert` per count (O(cols × count)),
  clamp huge counts, and clear the pending-wrap flag like xterm.
- `clear_cell_range` repairs only the two range boundaries for split wide
  pairs rather than rescanning the whole line.
- Scrolling without history (alternate screen, scroll regions, IL/DL) recycles
  the removed line allocation instead of freeing and allocating a row per line.
- Renderer skips repainting default-background cells that the frame pre-fill
  already covers; faint text now dims toward the cell background.
- Ctrl+Backspace sends ^H; Ctrl/Shift/Alt+Delete use xterm modifier encoding
  (`CSI 3;<mod> ~`) instead of a plain Delete.
- Add eight regression tests. Not compiled in the review environment (no Rust
  toolchain); run `cargo fmt && cargo clippy --all-targets && cargo test`.

## 0.2.7 renderer profiling and bounded-cache eviction

- Add the opt-in `renderer-profile` Cargo feature. Profile builds report frame
  render average/maximum time, logical cells and shaped/fallback runs, cache hit
  rates, cache evictions, and current cache entry/byte occupancy every 300
  rendered frames and at shutdown. Normal builds compile out the timers and
  counters entirely.
- Replace whole-cache flushes with bounded FIFO eviction for the monochrome
  glyph, CJK glyph, color glyph, grapheme-shaping, adjacent-run shaping, and
  color-emoji shaping caches. A lookup hit does not scan or mutate the FIFO,
  keeping the hot cache path O(1) average.
- Add an explicit 8 MiB byte budget and 128 × 128 raster-dimension bound to the
  Fontdue glyph cache, in addition to its 4,096-entry bound. Invalid or
  unexpectedly oversized raster output is not retained as bitmap data.
- Preserve byte accounting while evicting CJK and color glyph images, and use
  FIFO negative-cache eviction for missing CJK glyphs. Font-size changes clear
  both cache contents and eviction indexes.
- Reserve bounded cache indexes at initialization to avoid repeated growth and
  rehashing as caches warm. Add regression tests for FIFO eviction, bitmap
  dimension validation, and cache memory limits. The suite should contain 119
  tests (114 from 0.2.6 plus five new renderer-cache tests).
- Keep normal package builds free of profiling overhead. Build a local
  instrumented binary with `cargo build --release --features renderer-profile`
  when collecting renderer measurements. Cargo/PKGBUILD versions are updated
  together to 0.2.7-1.

## 0.2.6-2 CJK fallback borrow-checker fix

- Resolve CJK glyphs at the renderer call sites before requesting the ordinary
  Fontdue glyph fallback. The generic `glyph` helper now exclusively populates
  and returns entries from the Fontdue glyph cache; it no longer calls the
  mutable CJK lookup and then attempts to borrow the primary cache and font
  list while a reference into the CJK cache is still live.
- Keep CJK glyph cache entries borrowed in place, avoiding a per-draw bitmap
  clone or additional allocation. Both normal cell rendering and IME preedit
  already try `cjk_glyph` before the generic fallback, so rendering order and
  terminal cell geometry are unchanged.
- Bump the Arch package release to `0.2.6-2`. The application/Cargo version
  remains `0.2.6`; this is a packaging rebuild for the compile fix.

## Unreleased — 0.2.6 development

### CJK fallback and visual consistency

- Add one optional CJK outline face, preferring Arch's `noto-fonts-cjk`
  `NotoSansCJK-Regular.ttc` collection, then the matching regional Source Han
  Sans subset, then WenQuanYi Micro Hei. `ST_RUST_CJK_FONT` can override it.
- Select the Noto collection face and prioritize the matching Source Han subset
  using `ST_RUST_CJK_REGION=jp|kr|sc|tc|hk` or the `LC_ALL` / `LC_CTYPE` / `LANG`
  locale; unknown/non-CJK locales default to Simplified Chinese (SC).
- Rasterize CJK outlines lazily through the existing Swash `ScaleContext`,
  rather than adding the large CJK collection to Fontdue's eager glyph table.
  Prefer the selected regional CJK face for CJK scalars, align glyphs to the
  primary baseline, scale advances to the fixed one/two-cell span, and clip to
  that span; ordinary font faces remain the final fallback for missing glyphs.
- Scale CJK advances to the one/two-cell terminal span while preserving the
  shared baseline; add bounded positive and negative glyph caches (256 images /
  4 MiB and 512 misses), 128 × 128 maximum raster dimensions, 48 MiB font input
  limit, validated units-per-em, and a bounded `ST_RUST_CJK_FONT` path override.
  Font zoom invalidates both CJK caches.
- Print the selected primary and CJK font paths at startup, or a clear warning
  when no CJK font is installed. This makes missing fallback installation
  distinguishable from a glyph-rasterization failure.
- Keep JetBrainsMono Nerd Font Mono as the primary default; CJK fallback is
  optional and does not change ASCII cell metrics or the primary monospace face.
- Update Cargo and Arch package metadata together to 0.2.6-1; list Noto CJK,
  Source Han regional subsets, and WenQuanYi as optional font dependencies while
  keeping JetBrainsMono Nerd Font as the required primary font.

## 0.2.5 development

### Color emoji loader fix and default font

- Fix the Swash font-loader ownership error by copying validated face metadata
  while `SwashFontRef` borrows the shared byte buffer, then moving the `Arc` only
  after the borrow ends. The font bytes are not cloned and remain one bounded
  allocation per loaded color face.
- Make `JetBrainsMonoNerdFontMono-Regular.ttf` the first automatic primary-font
  candidate. The proportional JetBrainsMono Nerd Font face is second; Victor
  Mono Nerd Font and plain monospace fonts remain available as fallbacks.
- Keep `ST_RUST_FONT` as an explicit override and add a regression test proving
  JetBrainsMono Nerd Font Mono is the default candidate.
- Correct the Arch optional dependency to `ttf-jetbrains-mono-nerd`, which
  provides the packaged JetBrains Mono Nerd Font files. Keep it optional so a
  missing font does not prevent installation; DejaVu remains the guaranteed
  fallback. Update Cargo and PKGBUILD versions together to 0.2.5-1.

## 0.2.4 color emoji rasterization

- Added Swash 0.2.10 as a pure-Rust color glyph rasterizer, separate from the Fontdue outline fallback chain so bitmap-only emoji fonts can be loaded safely.
- Added optional `ST_RUST_COLOR_EMOJI_FONT` override and bounded discovery of common Noto Color Emoji locations.
- Added color glyph rendering for COLRv0/CPAL layered outlines and embedded color bitmap strikes (CBDT/CBLC and sbix), preserving the terminal cell grid and clipping every image to its grapheme cell span.
- Added bounded color-font input (32 MiB per face / 48 MiB aggregate), 128 × 128 per-glyph dimensions, a 256-entry / 4 MiB image cache, and at most 32 shaped glyphs per emoji cluster.
- Added straight-alpha bitmap and premultiplied COLR compositing, including faint-text opacity, plus regression tests for format conversion, clipping limits, OpenType font metrics, Arch font discovery and source alpha semantics. The suite is expected to contain 106 tests; run Cargo tests and strict Clippy on the target Arch system before release.
- COLR v1 paint graphs and unsupported fonts still fall back to the existing monochrome renderer.

## Unreleased — 0.2.3 development

- Shape bounded text runs across adjacent terminal cells when all participating
  cells share the same style and selection state. This exposes neighboring
  characters to Rustybuzz for contextual forms and OpenType ligatures without
  changing terminal cell storage, cursor coordinates, selection coordinates, or
  line wrapping.
- Stop shaping at style, selection, procedural-glyph, and grapheme-format-control
  boundaries. ZWJ sequences and variation selectors stay on the existing
  grapheme-local shaping path instead of being merged into adjacent text runs.
- Limit each adjacent-cell run to 64 UTF-8 bytes and 64 shaped glyphs. Run text
  is collected into a fixed-size stack buffer, avoiding a temporary heap
  allocation during row traversal. Grapheme and run shaping use separate caches
  with one shared 512-entry budget; glyph-cache eviction clears both caches.
- Map shaped advances and x offsets into the run's fixed cell span using bounded
  horizontal bitmap scaling (0.5×–2×), without allocating resized glyph images.
  Glyph drawing remains clipped to the run, and underline/overline/strike
  decorations remain cell-based.
- Add regression coverage for adjacent-cell run shaping, style/selection/special
  boundaries, run-size caps, and horizontally scaled glyph clipping. The expected
  suite count is 99 tests; run Cargo tests and strict Clippy on the Arch host
  before treating this development build as release-ready.

## 0.2.2

- Correct the shaped-grapheme rasterization regression test to detect visible
  anti-aliased coverage instead of requiring an exactly opaque foreground pixel.
  Fontdue coverage is alpha-blended, so a valid glyph may contain no pixel whose
  RGB value exactly matches the requested foreground color.
- Add Rustybuzz OpenType shaping for bounded grapheme clusters stored in a
  terminal cell. Shaping selects the first loaded face that returns a complete
  non-.notdef glyph run, then rasterizes the shaped glyph IDs through fontdue.
- Apply horizontal OpenType advances and x/y glyph offsets while retaining the
  primary font's shared baseline, fallback-face bearings, cell clipping, and fixed
  one- or two-cell terminal geometry.
- Use the same bounded shaping path for multi-scalar IME preedit graphemes.
- Keep shaping strictly inside an existing cell: this first increment does not
  reshape text across adjacent cells, change line breaking, or change terminal
  cursor/selection geometry. Color-font bitmap painting is not yet implemented.
- Bound the shaping cache to 512 entries, each grapheme to 36 UTF-8 bytes and 32
  output glyphs, and share font source bytes with Rustybuzz using reference-counted
  storage. The existing aggregate font input limit remains 64 MiB.
- Add regression tests for design-unit offset conversion, invalid metric
  rejection, shaping with an installed face, and indexed glyph rasterization.
  Run the full Cargo test and strict Clippy suites on the target Arch toolchain
  before packaging this development build.

## Unreleased — 0.2.1 development

- Align glyphs from all fallback faces to one baseline derived from the primary
  font's horizontal line metrics. Fallback glyphs now use fontdue's `xmin`,
  `ymin`, and advance-width metrics rather than vertically centering each bitmap
  independently in its terminal cell.
- Center fallback advances within the fixed terminal cell while preserving
  glyph side bearings, and clip glyph bitmaps to their own cell bounds so
  negative bearings, descenders, and italic overhangs cannot paint neighboring
  cells.
- Keep the terminal grid geometry independent from font metrics: cell width is
  still determined by the primary monospace face, while fallback faces only
  provide glyph outlines and per-glyph placement data.
- Add renderer tests for baseline calculations, fallback side-bearing placement,
  negative glyph bearings, and per-cell bitmap clipping.
- OpenType shaping, ligatures, complete ZWJ emoji composition, and color emoji
  are still not implemented; this release improves scalar glyph placement only.

## 0.2.0

- Add platform IME activation and bounded transient preedit rendering. Composition
  text is displayed as an underlined overlay and is sent to the PTY only when the
  input method commits it; disabled/focus-lost composition state is cleared.
- Keep IME preedit storage capped at 4 KiB, committed IME payloads capped at
  the existing 512 KiB paste limit, and rendering capped at 128 grapheme clusters
  per frame. The overlay is clipped to the current terminal row.
- Avoid flushing the PTY writer after every input chunk; `write_all` is sufficient
  for the stream and avoids an unnecessary per-message operation.
- Preedit rendering uses the existing glyph fallback chain and preserves
  combining-mark overlays. Exact ZWJ composition, shaping, and color emoji
  remain dependent on a future shaping/color-font backend.
- The target Arch build log supplied for 0.2.0 reports 89 passing unit tests,
  successful package creation, and successful pacman installation.

## 0.1.9

- Add Unicode grapheme-boundary detection with `unicode-segmentation`; grapheme extensions are checked in a fixed stack buffer so ordinary terminal output does not allocate a temporary `String` per scalar.
- Preserve up to eight trailing scalars per cell, covering combining sequences, Hangul syllable sequences, regional-indicator flags, emoji modifiers, variation selectors, emoji tag sequences, and ZWJ sequences.
- Track display width on the lead cell so emoji-presentation selectors can widen a text-presentation base when the adjacent cell is available, while preserving cursor and wide-dummy invariants.
- Preserve all cluster scalars in selected/copied text; paint non-spacing marks as overlays while skipping format controls and spacing components that require a shaping engine.
- Keep cell storage fixed-size and bounded; full OpenType shaping, exact ZWJ emoji ligatures, and color emoji remain unsupported by the software rasterizer.
- Add eight regression tests for family ZWJ sequences, regional-indicator pairs, variation-selector width changes and right-margin behavior, Hangul Jamo clusters, non-extending boundaries, format controls, PTY chunk boundaries, and bounded cluster storage. The suite now contains 89 tests; execute it on the target Rust toolchain before packaging.


## 0.1.8

- Remove a redundant `PathBuf` import from the nested font-discovery test module; the parent module import remains available through `use super::*`, eliminating the reported unused-import warning without changing font discovery behavior.
- Prefer Nerd Font Mono faces as primary candidates when installed, while preserving the configured VictorMono/JetBrains/DejaVu fallback order for ordinary terminal text.
- Discover Nerd Font and classic Powerline `.ttf`/`.otf` files in common system and per-user font directories without invoking Fontconfig or adding dependencies.
- Bound discovery to 1,024 directory entries, a depth of two, and 64 discovered candidates; load at most three auto-discovered icon faces, skip symlinked child directories, canonicalize font-file aliases, cap the candidate list at 96 paths, and keep the loaded chain at eight faces / 64 MiB aggregate input. Invalid optional faces are skipped without consuming a usable-face slot.
- Prefer Nerd Font faces before classic Powerline symbol faces, and prefer mono/regular/medium variants within each group; exact font cmap coverage chooses the first fallback that contains a requested glyph.
- Add `ST_RUST_FALLBACK_FONTS` so users can supply a platform-separated list of icon fallback fonts independently from `ST_RUST_FONT`.
- Add procedural fallback rendering for the Powerline branch emblem (U+E0A0) and extend regression coverage to all four standard separators (U+E0B0–U+E0B3).
- Add five tests for Nerd/Powerline filename filtering, mono-face ordering, nested user-font discovery, fallback candidate configuration, and Powerline branch cell clipping. The suite now contains 81 tests; run them on the target Arch host before packaging.

## 0.1.7

- Remove obsolete `dispatch_csi` and `sgr` compatibility wrappers; route tests through the full subparameter-aware CSI dispatcher and parser so production builds remain warning-free without lint suppression.
- Preserve bounded colon-form CSI subparameters while keeping ordinary semicolon CSI parsing allocation-light.
- Implement colon-form SGR underline styles: curly (`4:3`), dotted (`4:4`), dashed (`4:5`), and explicit reset (`4:0`), in addition to single and double underline.
- Implement colon-form indexed and RGB foreground, background, and underline colors, including the optional empty/zero color-space field for RGB.
- Render curly, dotted, and dashed underlines procedurally and clip all drawing to the pixel surface.
- Add procedural eight-dot Braille pattern rendering for U+2800–U+28FF using the standard Unicode dot-bit ordering.
- Add five regression tests for colon-form styles/colors, malformed subparameter bounds, Braille masks, underline patterns, and clipping. The suite now contains 76 tests; execute it on the target Rust toolchain before packaging.

## 0.1.6

- Render SGR italic text with a bounded software shear while keeping glyph rasterization and cache entries shared with normal text.
- Render SGR blink (5/6) through the existing event-driven blink phase; the event loop schedules wakeups only while blinking text is visible or the cursor itself is blinking.
- Implement SGR double underline (21) independently of bold/faint reset (22), plus underline reset (24).
- Implement overline (53/55) and indexed/truecolor underline color (58/59).
- Keep underline color separate from foreground color so colored underlines survive style resolution and reverse-video processing.
- Add regression tests for SGR style state, double-underline semantics, visible blinking-text detection, and italic bitmap slanting.

## 0.1.5

- Implement DEC G0/G1 character-set designation with `ESC ( 0` and `ESC ) 0`, and switch the active GL set with SO/SI. Reset (RIS) restores the default ASCII designations.
- Map VT100 DEC Special Graphics characters to Unicode box, control-symbol, and line-drawing characters.
- Render common light, heavy, and double box-drawing junctions procedurally rather than relying on the active font's glyph coverage.
- Add procedural software rendering for diagonal box lines, block elements, fractional blocks, shades, quadrant blocks, and four common Powerline separators.
- Load a bounded font fallback chain using fontdue's glyph coverage lookup; the first face sets monospace cell metrics, later faces supply missing codepoints.
- Bound font fallback to eight faces, 64 MiB per font file, and 64 MiB aggregate bytes read (including malformed optional candidates). Rebuild the full chain transactionally when font size changes.
- Add terminfo `acsc` mappings for DEC Special Graphics.
- Add seven regression tests for G0/G1 designation, SO/SI switching, RIS reset, procedural glyph classification, and software-rendered symbol coverage. The suite now contains 67 tests; the 0.1.5 tests still require execution on the target toolchain.

## 0.1.4

- Keep CSI numeric accumulation in a wider integer and clamp it to `MAX_CSI_VALUE`; this preserves an explicit parser limit without a redundant `u16::MAX` clamp.
- Group per-cell render pixels, dimensions, placement and selection state in `CellRenderTarget`, keeping `render_cell` focused and below Clippy's argument-count threshold.
- Extend tab stops through `iter_mut().enumerate()` rather than indexing a range, satisfying Clippy's iterator guidance.
- Store up to four Unicode combining scalars in each terminal cell and include them in copied/selected text.
- Render combining marks over their base character; use a dotted-circle base for a leading combining mark.
- Implement DECSCUSR (`CSI Ps SP q`) block, underline, and bar cursors with blinking/steady modes.
- Add a focused, event-driven cursor blink timer; the UI continues to wait when no blink or drag timer is active.
- Add runtime font zoom with Ctrl+= / Ctrl+Plus, Ctrl+-, and Ctrl+0; font size remains bounded from 8 to 32 px and failed reloads preserve the current font.
- Add terminfo `Ss` and `Se` cursor-style capabilities.
- Add regression tests for combining marks, cursor modes, and font-size clamping.

## 0.1.3

- Add single/double/triple-click character, word, and line selection.
- Add selection auto-scroll while dragging beyond the viewport edge. Timed wakeups are active only during a drag.
- Add opt-in OSC 52 support for CLIPBOARD (`c`) and PRIMARY (`p`) set/query operations.
- Default-deny OSC 52; enable writes with `ST_RUST_OSC52=write` and reads plus writes with `ST_RUST_OSC52=read-write`.
- Bound OSC payloads, decoded clipboard text, and queued clipboard requests; reject malformed base64 and invalid UTF-8.
- Add regression coverage for selection expansion, OSC 52 parsing/encoding, access policy, and queue limits.


## 0.2.6-3

- Fix scalar glyph-cache borrow ordering: cache misses now perform eviction,
  rasterization, and insertion before returning a reference from the cache.
- Keep the CJK and ordinary glyph caches separate.
- Increment Arch package release to `0.2.6-3`; application version remains
  `0.2.6`.
