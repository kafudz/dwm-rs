# Porting notes: `st` → `st-rust`

## Source layout translated

| Original `st` responsibility | Rust module | Port approach |
| --- | --- | --- |
| `st.c` terminal state and screen operations | `src/terminal.rs` | Owned cell grid, primary/alternate screens, cursor shapes/blink policy, scroll regions, tab stops, origin/autowrap modes, alternate-screen/cursor modes 47/1047/1048/1049, bounded scrollback, SGR colors/attributes, bounded combining marks |
| `st.c` escape-sequence handling | `src/parser.rs` | Streaming byte parser with UTF-8 continuation across PTY reads; bounded CSI parameters and OSC strings; DEC G0/G1 designation and SO/SI shifts |
| `x.c` window, event loop, keyboard and mouse handling | `src/app.rs` | `winit` application handler; redraw only on events; maps common keys and Xterm mouse events to terminal input; provides a scrollback viewport |
| `x.c` font rendering and drawing | `src/render.rs` | `fontdue` glyph rasterization, bounded fallback faces, and procedural terminal glyphs into a `softbuffer` software surface |
| `forkpty` / child process lifecycle | `src/pty.rs` | `portable-pty`, owned PTY handles, dedicated reader/writer/wait threads, bounded queues and explicit child termination |
| `config.h` | `src/config.rs` | 80×24 defaults, palette, font candidates, border, tab width and hard resource limits |
| terminal capabilities | `st-rust.info` | Local terminfo entry for the implemented subset; compiled and checked with `tic` |

## Rust safety boundary

The application crate starts with `#![forbid(unsafe_code)]`. There are no C source files, `build.rs` scripts, handwritten FFI declarations, or direct Xlib/Xft/Fontconfig/FreeType calls in this project. Operating-system windowing and PTY details are provided by Rust dependencies; their internal implementation is outside this crate's `unsafe_code` lint boundary.

## Resource limits

- Grid: at most 512 columns × 256 rows, on both primary and alternate screens.
- Scrollback: at most 10,000 lines and 1,000,000 stored cells.
- CSI: at most 32 parameters, each clamped to `u16`.
- OSC: at most 64 KiB payload bytes; over-limit content is ignored until BEL or ST. OSC 52 decoded text is capped at 48 KiB minus framing headroom, with at most eight queued clipboard requests.
- PTY input: 16 KiB chunks and a 64-entry synchronous writer queue.
- PTY output: a back-pressured 1 MiB queue; small reads are coalesced into at most 8 KiB chunks to bound per-allocation overhead; one event-loop wake represents queued output.
- Font input: 64 MiB maximum per file, 64 MiB maximum aggregate bytes read (including invalid optional candidates), and at most eight loaded faces; runtime font size is clamped to 8–32 px.
- Glyph cache: at most 4,096 glyphs.
- Unicode text: up to eight bounded trailing scalars per grapheme cell; no per-cell heap allocation.

## Port status

This is a working-architecture port, not a feature-complete drop-in replacement for upstream `st`. The README lists implemented terminal operations and remaining gaps, including complete DEC/Xterm behavior, full bidirectional layout, and unsupported color-font formats. Mouse reporting, bounded scrollback navigation, word/line selection gestures, drag auto-scroll, bracketed paste, and opt-in OSC 52 clipboard handling are implemented. Wide-cell pairs are normalized after edits and resizing so the grid cannot retain orphan continuation cells. DECSCUSR controls block/underline/bar cursors and blinking; font zoom reloads the active font transactionally. Grapheme clusters are retained in a fixed-size inline cell buffer. OpenType shaping is supported for bounded graphemes and adjacent same-style runs; color emoji use an optional Swash-backed renderer for COLRv0 and embedded bitmap formats. Full bidirectional layout and COLRv1 paint graphs remain out of scope.

The maintainer confirmed 0.1.3 with 51 passing tests and 0.1.4 with 60 passing tests plus successful Arch packaging and installation. This 0.1.5 revision adds seven regression tests (67 total) and has not been compiled in this preparation environment because `rustc` and `cargo` are unavailable. The terminfo source compiles with `tic -x`. Run `cargo fmt`, `cargo test --all-targets`, Clippy, and `cargo build --release` on the target Arch system before installing.


## Unicode grapheme handling (0.1.9)

Cells store one grapheme cluster as a base scalar plus a fixed-size tail of at most eight additional scalars. The parser continues to stream Unicode scalar values, while the terminal uses `unicode-segmentation` to decide whether each scalar extends the preceding cell. A stack-backed UTF-8 buffer keeps this check allocation-free. Width is stored on the lead cell and may grow from one to two columns for emoji presentation sequences; a wide dummy cell is created only when the adjacent column is available. Selection copies the exact scalar sequence. The 0.1.9 renderer ignored standalone format-control bitmaps and did not provide OpenType shaping; 0.2.2 added grapheme-local shaping, 0.2.3 added bounded adjacent-cell run shaping, 0.2.4 adds optional Swash-backed color emoji rendering for supported COLRv0 and embedded bitmap fonts, and 0.2.5 fixes the Swash loader borrow and makes JetBrainsMono Nerd Font Mono the default primary candidate.


## OpenType shaping boundaries

The renderer shapes supported multi-scalar graphemes and bounded adjacent-cell
text runs. A run cannot cross a style or selection boundary, procedural
box/block/Powerline glyph, or ZWJ/variation-selector/tag control; it is capped at
64 UTF-8 bytes and 64 output glyphs. A rejected run falls back across that whole
bounded range rather than retrying each suffix. The terminal cell grid remains
the source of truth for cursor motion, line wrapping, selection, and wide-cell
continuation. This does not implement Unicode Bidirectional Algorithm reordering or
shaping across style and selection boundaries.


JetBrainsMono Nerd Font Mono Regular is the first automatic primary face; the
Arch package `ttf-jetbrains-mono-nerd` provides it. `ST_RUST_FONT` overrides the
default and missing JetBrainsMono fonts fall back to Victor Mono Nerd Font and
then ordinary monospace faces. CJK glyphs use one optional Swash-backed outline face. The loader prefers Arch's
Noto CJK TTC, then the matching Source Han regional subset, then WenQuanYi Micro
Hei; `ST_RUST_CJK_FONT` overrides the search. The face is selected by
`ST_RUST_CJK_REGION` or the active locale and used for CJK scalars before the
generic outline chain, keeping localized Han glyphs consistent. If the selected
CJK face lacks a rare scalar or cannot rasterize it, the ordinary outline chain
remains the final fallback. The CJK collection is not loaded by Fontdue. Its
cache is capped at 256 glyphs / 4 MiB and each raster is limited to
128 × 128 pixels. Color emoji are handled by a separate
Swash-backed optional font chain. This avoids asking Fontdue to parse bitmap-only color faces as ordinary outline fallbacks. The first increment renders COLRv0/CPAL layered outlines and embedded color bitmap strikes (CBDT/CBLC and sbix) when the installed font exposes them. Images are clipped to the grapheme's terminal-cell span; the cursor, selection, line wrap and grid remain cell-based. COLR v1 paint graphs are not implemented by this Swash integration and will fall back to monochrome rendering.
