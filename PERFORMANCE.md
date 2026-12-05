# Performance profiling

Do not infer performance from a successful build or test run. Record measurements
on the target machine before and after renderer or PTY changes.

## Build symbols

Use a local profiling build so stack traces retain useful symbols:

```sh
CARGO_PROFILE_RELEASE_STRIP=none RUSTFLAGS="-C debuginfo=2" \
  cargo build --release --features renderer-profile
```

## CPU profile

Profile a representative interactive workload (for example, a full-screen
TUI, rapid scrolling, and sustained output):

```sh
perf record -F 99 -g -- st-rust
perf report
```

For a non-interactive PTY throughput test, run a bounded output producer inside
the terminal and record elapsed time as well as CPU utilization. Keep the same
producer, terminal dimensions, font, and machine state for each comparison.

## System counters

```sh
perf stat -r 5 -e task-clock,cycles,instructions,cache-misses,context-switches \
  -- st-rust
```

`perf stat` measures the whole terminal process tree only when configured to
inherit child counters; use the platform's supported `--all-user` /
inherit options as appropriate. Record the exact command and kernel perf
permissions alongside the results.

## Workloads to keep separate

- **PTY throughput:** sustained output, short fragmented writes, and large
  bursts that exercise the bounded output queue and back-pressure.
- **Parser throughput:** ASCII-heavy output, escape-sequence-heavy output, and
  multi-byte UTF-8 split across read boundaries.
- **Renderer throughput:** mostly static screen, full-screen changes, fallback
  glyph-heavy text, wide graphemes, and selection overlays.
- **Idle behavior:** CPU time while no output, cursor blink, selection drag, or
  other timed activity is pending.

Report median and spread across repeated runs. Do not optimize from one noisy
sample. Keep queue bounds, scrollback limits, and glyph-cache bounds unchanged
unless measurements and memory tests justify a deliberate change.

## Adjacent-cell shaping comparison

The renderer collects each candidate run into a fixed 64-byte stack buffer,
then reuses the bounded shaping cache on subsequent frames. Compare cache-warm
and cache-cold workloads separately, including rows with frequent style and
selection boundaries. The run glyph scaler performs clipped nearest-neighbor
sampling directly from cached source bitmaps and does not allocate resized
bitmaps.

For shaping changes, compare a mostly-static ASCII screen, long Latin text with
ligatures enabled by the selected font, and Arabic/Indic text on a face that
contains the required glyphs. Keep terminal dimensions, font, font size, and
workload constant. Record frame time, CPU utilization, and allocation behavior.
Runs are capped at 64 UTF-8 bytes and 64 glyphs; grapheme and run caches share
a 512-entry budget. Confirm both warm-cache and cold-cache behavior.


## Color emoji cache profiling (0.2.4)

Color emoji rasterization uses a dedicated Swash `ScaleContext` and a separate cache capped at 256 entries / 4 MiB. Font input is limited to 32 MiB per face and 48 MiB aggregate. Profile repeated emoji output and font zoom changes with the same test workload used for the monochrome glyph cache; verify the color cache returns to an empty state after a font-size change.


## CJK fallback profiling (0.2.6)

The CJK font is loaded separately from Fontdue and only one TTC/OTF face is
retained. Outlines are rasterized lazily through the shared Swash scale context.
The dedicated cache is capped at 256 entries / 4 MiB and individual images at
128 × 128 pixels. Compare cold and warm runs with Han, Kana, Hangul, CJK
punctuation, and mixed Latin/CJK rows. Keep `ST_RUST_CJK_REGION`, font size,
terminal geometry, and output producer fixed. Verify font zoom clears the CJK
cache and that scrolling through unique ideographs remains within the cache cap.


## Renderer profile feature (0.2.7)

The default build compiles out renderer timing and cache counters. To collect
instrumented numbers without changing the normal package build:

```sh
CARGO_PROFILE_RELEASE_STRIP=none RUSTFLAGS="-C debuginfo=2" \
  cargo build --release --features renderer-profile
./target/release/st-rust
```

The instrumented renderer reports cumulative frame average and maximum render
time, logical cells rendered, shaped and fallback runs, cache hit rates,
eviction totals, and current cache occupancy every 300 rendered frames. It
prints a final partial report when the renderer shuts down. The profiling
feature adds a monotonic clock read per frame and counter increments at cache
lookups, so compare profile builds with other profile builds; do not compare
their timings directly with the uninstrumented release binary.

Use repeatable workloads and record median/spread with external tools:

```sh
perf stat -r 5 -e task-clock,cycles,instructions,cache-misses,context-switches \
  -- ./target/release/st-rust
perf record -F 99 -g -- ./target/release/st-rust
```

Keep terminal dimensions, font, font size, CJK region, emoji font, output
producer, and compositor state fixed. Exercise (1) static mostly-ASCII screens,
(2) full-screen updates, (3) repeated Latin runs, (4) CJK-heavy output, and
(5) repeated emoji. Compare cold-start and warm-cache behavior. The renderer
uses FIFO bounded eviction for hot bitmap and shaping caches; FIFO does not
promote hits, but avoids clearing every retained entry on a single capacity
miss. Hit ratios and eviction counts in the report should guide whether a
future CLOCK/LRU policy is justified.
