# Build and validation notes

## 0.2.7 renderer profiling and cache eviction

- The default build does not enable profiling. Use the `renderer-profile`
  feature only for local measurements; it adds a monotonic-clock sample per
  render and counters on cache operations, then reports every 300 frames and
  when the renderer is dropped.
- Cache eviction is FIFO rather than clearing the entire cache at capacity.
  The FIFO index is updated only on insertion/eviction, not on every hit, so
  lookup remains average O(1). This is a bounded FIFO policy, not LRU.
- The Fontdue glyph cache now has both an entry cap (4,096) and byte cap
  (8 MiB), with each cached bitmap bounded to 128 × 128 pixels. The CJK and
  color caches retain their previous independent byte and entry budgets.
- Build and test on the target Arch host with formatting, all-feature Clippy,
  and both normal/profile feature builds before publishing a package. The
  expected suite count is 119 tests (114 baseline plus five new cache tests).

## 0.2.6-2 CJK fallback borrow-checker fix

- Keep CJK cache references out of the generic Fontdue `glyph` method. Normal
  terminal-cell and IME-preedit call sites already probe `cjk_glyph` first;
  the generic helper now handles only the primary/fallback Fontdue cache.
- Avoid cloning CJK bitmaps or adding unsafe code. The two rasterizer caches
  remain separate and bounded, and all CJK glyphs still use the same shared
  baseline and cell clipping path.
- Set `PKGBUILD` `pkgrel=2`; Cargo/application version remains `0.2.6`.

# Build fixes

## 0.2.6 CJK fallback

- The earlier renderer loaded the primary JetBrainsMono Nerd Font plus ordinary
  monospace and symbol faces. Those faces do not guarantee Han/Kana/Hangul
  coverage, so unsupported CJK scalars were drawn as `.notdef` boxes.
- A separate optional CJK font is now loaded through Swash. It is not parsed by
  Fontdue, avoiding eager glyph-table expansion for the large Noto CJK TTC.
  The candidate list now includes Noto CJK, region-specific Adobe Source Han
  Sans OTF files, and WenQuanYi Micro Hei so an installed regional font is not
  ignored just because the Noto collection is absent.
- Install Arch's `noto-fonts-cjk`, refresh the font cache, and select the
  appropriate collection region with `ST_RUST_CJK_REGION` if needed.
- CJK glyphs are rasterized lazily, aligned to the primary baseline, centered
  using their own advance, and clipped to the existing one/two-cell span.

This revision addresses the compiler diagnostics reported against the previous `st-rust` archive:

- `main` returns `Result<(), Box<dyn Error + Send + Sync>>`, matching the error types returned by `Renderer::new` and `PtySession::spawn`.
- `softbuffer::Context::new` is the exception: `SoftBufferError` may contain platform display handles that are not `Send` or `Sync`. At the UI-thread initialization boundary, that error is converted to an owned `std::io::Error` using its display message. This avoids weakening the error bounds for the rest of the application and does not use unsafe code.
- The `softbuffer::Surface` is mutable before its initial `resize` call.
- Unused `portable-pty` imports were removed.
- The renderer now uses `Terminal::cols()` to bound the number of cells it draws.
- The full-screen scrolling test now sends CR+LF when expecting column-zero text, matching terminal semantics. A separate test verifies that LF alone preserves the current column. The scroll test also checks that the displaced line enters history.

The source has been statically edited, but compilation and tests still need to be run on a machine with the Rust toolchain and project dependencies available.

Verify with:

```sh
cargo fmt -- --check
cargo test
cargo build --release
```

## Terminal compatibility hardening

- Implemented mutable tab stops: default eight-column stops, ESC `H` (HTS), CSI `g` (TBC), and CSI `Z` (CBT).
- Implemented DEC origin mode (`?6`) and autowrap mode (`?7`), including cursor addressing relative to the active scroll margins.
- Added wide-cell normalization after line edits, erases, and resizes to prevent orphan wide-character lead/continuation cells.
- Added regression tests for tab stops, origin mode, autowrap disabling, and wide-cell integrity.
- Alternate-screen handling now distinguishes mode 47 (preserve), 1047 (clear), 1048 (cursor save/restore), and 1049 (clear plus primary cursor save/restore).
- PTY output now coalesces adjacent short reads into bounded 8 KiB chunks. The 1 MiB payload limit therefore also has a predictable upper bound on queued chunk allocations.

## Mouse reporting and scrollback viewport

- Added DEC private mouse modes 9, 1000, 1002, 1003 and SGR encoding mode 1006.
- Mouse presses/releases, button-held motion, any-motion, modifier bits and wheel
  buttons are encoded in legacy X10 or SGR form. X10 coordinates are one-based,
  and the legacy representation is clamped to its 223-position coordinate range.
- Added wheel-based history navigation and Shift+PageUp/PageDown/Home/End.
  The viewport stays anchored as new output enters history, and is reset when
  returning to the live screen or entering the alternate screen.
- Added `kmous` and ncurses `XM` terminfo capabilities for the supported SGR
  normal mouse protocol. The updated entry compiles with `tic -x`.
- Added regression tests for viewport anchoring, alternate-screen behavior,
  legacy/SGR mouse encoding, coordinate clamping and parsed DEC mouse modes.

## Selection, clipboard and bracketed paste

- Added viewport-relative linear text selections with an inverted selection highlight. Copy extraction works across rows, trims inter-row trailing blanks, and skips wide-character continuation cells.
- Completing a mouse drag publishes the selected text to Linux PRIMARY. Middle-click and Shift+Insert paste PRIMARY; Ctrl+Shift+C copies to the standard CLIPBOARD, and Ctrl+Shift+V pastes it.
- Added `arboard` 3.7.0 with its Wayland data-control feature enabled. The clipboard object is kept in the application state so selection ownership remains available while the terminal is running. PRIMARY selection may be unavailable on Wayland compositors that do not expose the required data-control protocol; failures are non-fatal.
- Implemented DEC private mode 2004. Paste payloads are capped at 512 KiB, truncated only at a UTF-8 character boundary, and wrapped with `ESC [ 200 ~` / `ESC [ 201 ~` only while bracketed paste mode is enabled.
- Added tests for DEC mode 2004 enable/disable/reset, direction-independent selection bounds, wide-cell-aware text extraction, bracketed-paste wrappers, and UTF-8-safe paste truncation.

The latest source archive was not compiled in this environment because `rustc` and `cargo` are not installed. Run `cargo fmt`, `cargo test --all-targets`, and `cargo clippy --all-targets --all-features -- -D warnings` on the target Linux system before treating this revision as build-verified.

## Word/line selection, drag auto-scroll, and OSC 52

- Mouse click counting now selects characters on a single click, a Unicode-aware word run on a double click, and the row on a triple click. Dragging from either direction keeps the anchor semantics consistent.
- Dragging beyond the top or bottom viewport edge activates a 50 ms event-loop timer. The timer runs only during an active selection drag; normal idle behavior remains `ControlFlow::Wait`.
- OSC 52 supports `c` (CLIPBOARD) and `p` (PRIMARY) targets and is advertised through the terminfo `Ms` extension. Base64 decoding is strict, invalid UTF-8 and malformed padding are rejected, clipboard actions are capped at eight queued requests, and decoded text is capped below 48 KiB to leave OSC framing headroom.
- OSC 52 is disabled by default. `ST_RUST_OSC52=write` enables child-to-clipboard writes; `ST_RUST_OSC52=read-write` additionally permits clipboard reads. Read permission is explicit because it exposes desktop clipboard contents to programs running inside the terminal.
- Added tests for Unicode word bounds, both drag directions, full-line selection, OSC 52 set/query parsing, malformed base64 rejection, response encoding, policy gating, and request queue bounds.
- Project version was advanced to 0.1.3. The previous 0.1.2 package build and 40 tests were reported successful by the maintainer; this revision still needs `cargo test`, Clippy, and a package build on the target Arch system.


## 0.1.4 Unicode, cursor and font work

- Added fixed-size inline storage for up to four zero-width combining scalars per cell. This preserves Copy semantics for terminal cells, avoids per-cell heap allocation, and keeps the additional cell memory bounded. Leading marks use a dotted-circle base; selection extraction preserves stored marks.
- Added rendering overlays for combining marks. This is a pragmatic terminal-cell improvement, not a replacement for shaping engines: full grapheme clustering, ZWJ sequences, ligatures and color emoji are still unsupported.
- Implemented DECSCUSR (`CSI Ps SP q`) modes 0–6, mapping to blinking/steady block, underline and bar cursors. Cursor blink wakeups share the existing event loop timer and are scheduled only while the window is focused and the cursor is visible.
- Added runtime font zoom. The active font file is reloaded with a bounded 8–32 px size; font state changes only after a successful parse, and the glyph cache is cleared after the new font is installed.
- Added terminfo `Ss` and `Se` cursor-style capabilities. `tic -sx` successfully compiled both `st-rust` entries and `infocmp -x` showed `Ss`, `Se`, `Ms` and `XM`.
- The 0.1.3 baseline was reported by the maintainer as passing all 51 tests and installing via pacman. This revision still requires Rust compilation, tests, Clippy and runtime verification on the target host.


## Clippy cleanup for 0.1.4

- Changed the CSI parser's in-progress numeric parameter to `u32`, then clamps it to the configured `MAX_CSI_VALUE` before converting to the stored `u16` parameter. The configured upper bound is now meaningful, rather than duplicating the natural maximum of `u16`.
- Grouped the framebuffer slice, dimensions, pixel origin and selection flag into `CellRenderTarget`, reducing `render_cell`'s argument count without suppressing Clippy.
- Replaced indexed tab-stop growth with `iter_mut().enumerate().skip(old_tab_len)`.
- Added a parser regression test proving very long CSI numeric parameters saturate at the configured limit.

These source changes address the three Clippy diagnostics supplied for 0.1.4. They have not been run through Cargo in this environment because `cargo`, `rustc` and `rustfmt` are unavailable here. Re-run `cargo fmt`, `cargo test --all-targets`, and `cargo clippy --all-targets --all-features -- -D warnings` on the Arch build host.


## 0.1.5 DEC graphics and font fallback

- Added DEC G0/G1 designation with SO/SI shifts and RIS reset. The parser maps the VT100 Special Graphics set to Unicode before placing characters in the terminal grid.
- Added bounded procedural software glyphs for common light/heavy/double box lines, diagonals, block elements, shades, quadrant blocks and Powerline separators.
- Added up to eight font faces. The primary face defines cell metrics; later faces are selected by Unicode codepoint coverage. Input is capped at 64 MiB per font and 64 MiB total across loaded font files.
- Optional fallback font read failures and invalid fallback faces are skipped; a bad primary face still produces an explicit error. If one fallback exceeds the remaining aggregate byte budget, later smaller candidates are still considered.
- Added seven regression tests. The 0.1.5 suite contains 67 tests; only the previous 0.1.4 suite of 60 tests has been confirmed by the maintainer in this conversation.
- The updated `st-rust.info` compiles with `tic -x`; `infocmp -x` confirms the `acsc` Special Graphics mapping and the existing cursor-style and clipboard capabilities.

The 0.1.5 Rust code has not been compiled in this preparation environment because `rustc`, `cargo` and `rustfmt` are unavailable. The target Arch host should run:

```sh
cargo fmt
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
```


## 0.1.7 dead-code warning cleanup

- Removed the obsolete `Terminal::dispatch_csi` wrapper. All production CSI input already uses `dispatch_csi_with_subparams`, which is required for colon-form SGR support. Unit tests now call the same complete dispatcher.
- Removed the obsolete `Terminal::sgr` wrapper. SGR is dispatched through `dispatch_csi_with_subparams` into `sgr_with_subparams`; the truecolor clamp test now exercises the byte parser end to end.
- No `dead_code` lint suppression was added, and the package version remains 0.1.7 because this is a maintenance correction to that release.


## 0.1.8 Nerd Font and Powerline fallback

- Split primary monospace candidates from generic symbol candidates. Installed VictorMono/JetBrains Nerd Mono variants are preferred before plain monospace faces.
- Add bounded discovery of filenames containing `Nerd` or `Powerline` under common system and per-user font directories. Traversal is limited to depth two and 1,024 entries, returns at most 64 candidates, loads at most three automatic icon faces, and keeps the full path list at 96; it does not traverse symlinked child directories.
- Add `ST_RUST_FALLBACK_FONTS` as a platform-separated path list so a user can provide an icon font without replacing their primary monospace face.
- Sort discovered patched faces to prefer Nerd Fonts over classic Powerline symbol files, then mono regular/medium variants within each group. The existing `Font::has_glyph` lookup selects the first font that actually exposes a requested codepoint, covering Nerd Font private-use ranges without hardcoding a single font's cmap.
- Keep the existing eight-usable-face, 64 MiB-per-font, and 64 MiB-total font input limits. Candidate discovery is separately capped at 64 icon files and 96 total candidate paths; invalid optional faces are skipped without consuming a usable-face slot.
- Add procedural Powerline branch fallback glyph U+E0A0 and test the four standard separator glyphs U+E0B0–U+E0B3.
- Added five regression tests. The 0.1.8 source contains 81 tests, but Cargo, rustfmt and Clippy were unavailable in this preparation environment; run all checks on the target Arch host.

## 0.1.8 Clippy maintenance

- Removed the redundant local `std::path::PathBuf` import from `nerd_font_discovery_finds_nested_user_font_directories`; `use super::*` already brings the parent module import into the test module. No lint suppression or behavior change was introduced.


## 0.2.3 adjacent-cell shaping

- Added bounded Rustybuzz shaping for text runs spanning adjacent terminal cells.
  Runs share one style and selection state and stop at procedural glyphs,
  selection/style boundaries, and grapheme format controls.
- Added horizontal glyph bitmap scaling to map OpenType advances into the
  terminal-allocated run span. Scaling is clamped to 0.5x–2.0x and drawing is
  clipped to the run bounds; no resized bitmap allocation is performed.
- Collect run text in a 64-byte stack buffer to avoid a temporary String
  allocation for every candidate during row traversal.
- Preserved cell-based cursor, selection, wrapping, and per-cell decorations.
  This is not full bidirectional layout and does not add color-font compositing.
- Added tests for run shaping, run boundary collection, size caps, and clipping.
  Expected test count: 99. The source has not been compiled in this environment
  because cargo, rustc, and rustfmt are unavailable.


## 0.2.4 color emoji rasterization

- Added a separate optional Swash color-font path so bitmap-only emoji fonts do not need to enter Fontdue's monochrome outline chain.
- Color glyphs are rendered from COLR outline layers or color bitmap strikes, cached in a fixed-size image budget, and alpha-composited into the existing RGB framebuffer.
- Color glyph images are validated for exact RGBA buffer size and capped at 128 × 128 pixels before caching or drawing.
- The Arch package version is advanced to 0.2.4-1; `noto-fonts-emoji` is an optional runtime dependency.
- Cargo tests, Clippy, package build and runtime verification must be completed on the Arch host before release.


## 0.2.5 Swash ownership and default font

- Copy Swash face offset, key, units-per-em, and glyph count into local values
  inside a scope so `SwashFontRef`'s borrow of the `Arc<[u8]>` ends before the
  backing bytes are moved into `ColorEmojiFace`. No extra font-byte clone is
  needed.
- Set JetBrainsMono Nerd Font Mono Regular as the first automatic primary face,
  retain `ST_RUST_FONT` override behavior, and keep Victor Mono / ordinary mono
  faces as fallback candidates.
- Update Cargo.toml and PKGBUILD to 0.2.5, and use Arch's
  `ttf-jetbrains-mono-nerd` package name in optdepends.
- Add a regression test for the configured default font order. Run formatting,
  tests, strict Clippy, and the makepkg check phase on the Arch build host.


## 0.2.6-3 — primary glyph-cache borrow fix

The scalar glyph lookup no longer returns a borrowed cache entry before running
the cache-miss path. It uses `contains_key` for a short-lived existence check,
performs eviction/rasterization/insertion only on a miss, and obtains the
returned reference once at the end. This prevents the immutable `HashMap`
borrow from overlapping mutable cache operations. The font size is copied to a
local before rasterization for the same explicit borrow-ordering discipline.

Validation must include `cargo fmt --check`, release tests, strict Clippy, and
a release build on the target Arch environment.
