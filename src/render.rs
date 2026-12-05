use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "renderer-profile")]
use std::time::Instant;

use fontdue::{Font, FontSettings};
use swash::scale::{image::{Content as SwashContent, Image as SwashImage}, Render as SwashRender, ScaleContext, Source as SwashSource, StrikeWith};
use swash::{CacheKey as SwashCacheKey, FontRef as SwashFontRef};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config;
use crate::terminal::{Cell, CursorShape, Rgb, Selection, Style, Terminal, UnderlineStyle};

const MAX_SHAPED_CLUSTER_BYTES: usize = (1 + config::MAX_GRAPHEME_EXTENSIONS_PER_CELL) * 4;
const MAX_SHAPED_GLYPHS_PER_CLUSTER: usize = 32;
const MAX_SHAPED_RUN_BYTES: usize = 64;
const MAX_SHAPED_GLYPHS_PER_RUN: usize = 64;
const MAX_SHAPED_CACHE_ENTRIES: usize = 512;
const MAX_COLOR_SHAPED_CACHE_ENTRIES: usize = 128;
const MAX_GLYPH_CACHE_ENTRIES: usize = 4_096;
const MAX_GLYPH_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_GLYPH_BITMAP_DIMENSION: usize = 128;

#[cfg(feature = "renderer-profile")]
const PROFILE_REPORT_INTERVAL_FRAMES: u64 = 300;

const MAX_COLOR_EMOJI_CLUSTER_BYTES: usize = MAX_SHAPED_CLUSTER_BYTES;
const MAX_COLOR_EMOJI_GLYPHS: usize = 32;

#[derive(Clone)]
struct GlyphBitmap {
    xmin: i32,
    ymin: i32,
    advance_width: f32,
    width: usize,
    height: usize,
    bitmap: Vec<u8>,
}

struct FontFace {
    path: PathBuf,
    font: Font,
    data: Arc<[u8]>,
}

struct ColorEmojiFace {
    data: Arc<[u8]>,
    offset: u32,
    key: SwashCacheKey,
    units_per_em: u16,
}

impl ColorEmojiFace {
    fn font_ref(&self) -> SwashFontRef<'_> {
        SwashFontRef {
            data: self.data.as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }
}

struct CjkFontFace {
    path: PathBuf,
    data: Arc<[u8]>,
    offset: u32,
    key: SwashCacheKey,
    collection_index: u32,
    units_per_em: u16,
}

impl CjkFontFace {
    fn font_ref(&self) -> SwashFontRef<'_> {
        SwashFontRef {
            data: self.data.as_ref(),
            offset: self.offset,
            key: self.key,
        }
    }
}

#[derive(Clone)]
struct ColorGlyphBitmap {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    rgba: Vec<u8>,
    premultiplied: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShapedGlyph {
    glyph_id: u16,
    x_advance: i32,
    x_offset: i32,
    y_offset: i32,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum GlyphCacheKey {
    Scalar(char),
    Indexed { face_index: usize, glyph_id: u16 },
}

struct CellRenderTarget<'a> {
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    selected: bool,
    blink_on: bool,
}

#[derive(Clone, Copy)]
struct GlyphBounds {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

#[derive(Clone, Copy)]
struct GlyphDrawStyle {
    color: Rgb,
    italic: bool,
    clip_left: usize,
    clip_right: usize,
    clip_top: usize,
    clip_bottom: usize,
}

struct ShapedRenderTarget<'a> {
    bounds: GlyphBounds,
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    color: Rgb,
    italic: bool,
    bold: bool,
    baseline_offset: usize,
}

struct RowRenderTarget<'a> {
    line: &'a [Cell],
    row: usize,
    cols: usize,
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    selection: Option<Selection>,
    blink_on: bool,
}

struct FallbackRangeTarget<'a> {
    line: &'a [Cell],
    start_col: usize,
    end_col: usize,
    row: usize,
    y: usize,
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    selection: Option<Selection>,
    blink_on: bool,
}

struct ShapedRunTarget<'a> {
    line: &'a [Cell],
    start_col: usize,
    end_col: usize,
    text: &'a str,
    y: usize,
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    selected: bool,
}

struct ShapedRunText {
    bytes: [u8; MAX_SHAPED_RUN_BYTES],
    len: usize,
}

impl ShapedRunText {
    fn new() -> Self {
        Self { bytes: [0; MAX_SHAPED_RUN_BYTES], len: 0 }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn push_char(&mut self, ch: char) -> bool {
        let mut encoded = [0_u8; 4];
        let bytes = ch.encode_utf8(&mut encoded).as_bytes();
        let Some(end) = self.len.checked_add(bytes.len()) else { return false; };
        let Some(destination) = self.bytes.get_mut(self.len..end) else { return false; };
        destination.copy_from_slice(bytes);
        self.len = end;
        true
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
struct ScaledGlyphDrawStyle {
    draw: GlyphDrawStyle,
    x_scale: f32,
}

struct ColorEmojiRenderTarget<'a> {
    bounds: GlyphBounds,
    pixels: &'a mut [u32],
    width: usize,
    height: usize,
    opacity: u8,
}

#[cfg(feature = "renderer-profile")]
#[derive(Clone, Copy, Default)]
struct RendererProfile {
    frames: u64,
    render_ns_total: u64,
    render_ns_max: u64,
    rendered_cells: u64,
    shaped_runs: u64,
    fallback_runs: u64,
    glyph_hits: u64,
    glyph_misses: u64,
    glyph_evictions: u64,
    shaped_hits: u64,
    shaped_misses: u64,
    shaped_evictions: u64,
    cjk_hits: u64,
    cjk_misses: u64,
    cjk_negative_hits: u64,
    cjk_evictions: u64,
    color_glyph_hits: u64,
    color_glyph_misses: u64,
    color_glyph_evictions: u64,
    color_shape_hits: u64,
    color_shape_misses: u64,
    color_shape_evictions: u64,
}

#[cfg(feature = "renderer-profile")]
impl RendererProfile {
    fn report(&self, reason: &str) {
        let frames = self.frames.max(1);
        let average_us = self.render_ns_total / frames / 1_000;
        let max_us = self.render_ns_max / 1_000;
        let glyph_lookups = self.glyph_hits.saturating_add(self.glyph_misses).max(1);
        let shaped_lookups = self.shaped_hits.saturating_add(self.shaped_misses).max(1);
        let cjk_lookups = self.cjk_hits.saturating_add(self.cjk_misses).max(1);
        let color_lookups = self.color_glyph_hits.saturating_add(self.color_glyph_misses).max(1);
        eprintln!(
            "st-rust profile ({reason}): frames={frames}, render_avg={average_us}us, render_max={max_us}us, cells={}, shaped_runs={}, fallback_runs={}",
            self.rendered_cells, self.shaped_runs, self.fallback_runs
        );
        eprintln!(
            "st-rust profile caches: glyph_hit={:.1}% ({}/{}), shaped_hit={:.1}% ({}/{}), CJK_hit={:.1}% ({}/{}), color_glyph_hit={:.1}% ({}/{}), color_shape_hit={:.1}% ({}/{}), evictions glyph={} shaped={} CJK={} color={}",
            self.glyph_hits as f64 * 100.0 / glyph_lookups as f64,
            self.glyph_hits, glyph_lookups,
            self.shaped_hits as f64 * 100.0 / shaped_lookups as f64,
            self.shaped_hits, shaped_lookups,
            self.cjk_hits as f64 * 100.0 / cjk_lookups as f64,
            self.cjk_hits, cjk_lookups,
            self.color_glyph_hits as f64 * 100.0 / color_lookups as f64,
            self.color_glyph_hits, color_lookups,
            self.color_shape_hits as f64 * 100.0 / self.color_shape_hits.saturating_add(self.color_shape_misses).max(1) as f64,
            self.color_shape_hits, self.color_shape_hits.saturating_add(self.color_shape_misses),
            self.glyph_evictions, self.shaped_evictions, self.cjk_evictions,
            self.color_glyph_evictions.saturating_add(self.color_shape_evictions)
        );
        if self.cjk_negative_hits > 0 {
            eprintln!("st-rust profile CJK negative-cache hits={}", self.cjk_negative_hits);
        }
    }
}

/// CPU rasterizer with bounded glyph, grapheme, and text-run shaping caches.
pub struct Renderer {
    fonts: Vec<FontFace>,
    color_emoji_fonts: Vec<ColorEmojiFace>,
    cjk_font: Option<CjkFontFace>,
    cjk_glyph_cache: HashMap<char, GlyphBitmap>,
    cjk_glyph_cache_order: VecDeque<char>,
    cjk_glyph_cache_bytes: usize,
    cjk_missing_glyphs: HashSet<char>,
    cjk_missing_glyph_order: VecDeque<char>,
    swash_context: ScaleContext,
    color_glyph_cache: HashMap<(usize, u16), Option<ColorGlyphBitmap>>,
    color_glyph_cache_order: VecDeque<(usize, u16)>,
    color_glyph_cache_bytes: usize,
    color_shaped_cache: HashMap<String, Option<(usize, Arc<[ShapedGlyph]>)>>,
    color_shaped_cache_order: VecDeque<String>,
    font_size: f32,
    cell_width: usize,
    cell_height: usize,
    baseline_offset: usize,
    glyph_cache: HashMap<GlyphCacheKey, GlyphBitmap>,
    glyph_cache_order: VecDeque<GlyphCacheKey>,
    glyph_cache_bytes: usize,
    shaped_cache_order: VecDeque<(bool, String)>,
    shaped_cache: HashMap<String, Option<(usize, Arc<[ShapedGlyph]>)>>,
    shaped_run_cache: HashMap<String, Option<(usize, Arc<[ShapedGlyph]>)>>,
    #[cfg(feature = "renderer-profile")]
    profile: RendererProfile,
}

impl Renderer {
    pub fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let font_paths = find_fonts();
        if font_paths.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No supported TTF font found. Install JetBrainsMono Nerd Font, DejaVu Sans Mono, or set ST_RUST_FONT.",
            ).into());
        }
        let (fonts, cell_width, cell_height, baseline_offset) =
            load_fonts(&font_paths, config::FONT_SIZE)?;

        if let Some(primary) = fonts.first() {
            eprintln!("st-rust: primary font: {}", primary.path.display());
        }

        let color_emoji_fonts = load_color_emoji_fonts(&find_color_emoji_fonts());
        let cjk_region = selected_cjk_collection_index();
        let cjk_font = load_cjk_font(&find_cjk_font_paths(cjk_region), cjk_region);

        if let Some(face) = cjk_font.as_ref() {
            eprintln!("st-rust: CJK fallback font: {}", face.path.display());
        } else {
            eprintln!(
                "st-rust: CJK fallback font not found; install noto-fonts-cjk, a Source Han CJK regional font, or set ST_RUST_CJK_FONT"
            );
        }

        Ok(Self {
            fonts,
            color_emoji_fonts,
            cjk_font,
            cjk_glyph_cache: HashMap::with_capacity(config::MAX_CJK_GLYPH_CACHE_ENTRIES),
            cjk_glyph_cache_order: VecDeque::with_capacity(config::MAX_CJK_GLYPH_CACHE_ENTRIES),
            cjk_glyph_cache_bytes: 0,
            cjk_missing_glyphs: HashSet::with_capacity(config::MAX_CJK_GLYPH_MISS_ENTRIES),
            cjk_missing_glyph_order: VecDeque::with_capacity(config::MAX_CJK_GLYPH_MISS_ENTRIES),
            swash_context: ScaleContext::new(),
            color_glyph_cache: HashMap::with_capacity(config::MAX_COLOR_GLYPH_CACHE_ENTRIES),
            color_glyph_cache_order: VecDeque::with_capacity(config::MAX_COLOR_GLYPH_CACHE_ENTRIES),
            color_glyph_cache_bytes: 0,
            color_shaped_cache: HashMap::with_capacity(MAX_COLOR_SHAPED_CACHE_ENTRIES),
            color_shaped_cache_order: VecDeque::with_capacity(MAX_COLOR_SHAPED_CACHE_ENTRIES),
            font_size: config::FONT_SIZE,
            cell_width,
            cell_height,
            baseline_offset,
            glyph_cache: HashMap::with_capacity(MAX_GLYPH_CACHE_ENTRIES),
            glyph_cache_order: VecDeque::with_capacity(MAX_GLYPH_CACHE_ENTRIES),
            glyph_cache_bytes: 0,
            shaped_cache_order: VecDeque::with_capacity(MAX_SHAPED_CACHE_ENTRIES),
            shaped_cache: HashMap::with_capacity(MAX_SHAPED_CACHE_ENTRIES / 2),
            shaped_run_cache: HashMap::with_capacity(MAX_SHAPED_CACHE_ENTRIES / 2),
            #[cfg(feature = "renderer-profile")]
            profile: RendererProfile::default(),
        })
    }

    pub fn cell_size(&self) -> (usize, usize) { (self.cell_width, self.cell_height) }
    pub fn font_size(&self) -> f32 { self.font_size }

    pub fn set_font_size(&mut self, requested: f32) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let Some(size) = normalize_font_size(requested) else { return Ok(false); };
        if (size - self.font_size).abs() < f32::EPSILON { return Ok(false); }

        let paths: Vec<PathBuf> = self.fonts.iter().map(|face| face.path.clone()).collect();
        let (fonts, cell_width, cell_height, baseline_offset) = load_fonts(&paths, size)?;

        self.fonts = fonts;
        self.font_size = size;
        self.cell_width = cell_width;
        self.cell_height = cell_height;
        self.baseline_offset = baseline_offset;

        self.glyph_cache.clear();
        self.glyph_cache_order.clear();
        self.glyph_cache_bytes = 0;
        self.cjk_glyph_cache.clear();
        self.cjk_glyph_cache_order.clear();
        self.cjk_glyph_cache_bytes = 0;
        self.cjk_missing_glyphs.clear();
        self.cjk_missing_glyph_order.clear();
        self.shaped_cache.clear();
        self.shaped_run_cache.clear();
        self.shaped_cache_order.clear();
        self.color_glyph_cache.clear();
        self.color_glyph_cache_order.clear();
        self.color_glyph_cache_bytes = 0;
        self.color_shaped_cache.clear();
        self.color_shaped_cache_order.clear();

        Ok(true)
    }

    #[cfg(feature = "renderer-profile")]
    fn report_renderer_profile(&self, reason: &str) {
        self.profile.report(reason);
        eprintln!(
            "st-rust profile cache occupancy: glyph={}/{} entries, {}/{} bytes; shaped={}/{} entries; CJK={}/{} entries, {}/{} bytes; color={}/{} entries, {}/{} bytes; color_shapes={}/{} entries",
            self.glyph_cache.len(), MAX_GLYPH_CACHE_ENTRIES,
            self.glyph_cache_bytes, MAX_GLYPH_CACHE_BYTES,
            self.shaped_cache.len().saturating_add(self.shaped_run_cache.len()), MAX_SHAPED_CACHE_ENTRIES,
            self.cjk_glyph_cache.len(), config::MAX_CJK_GLYPH_CACHE_ENTRIES,
            self.cjk_glyph_cache_bytes, config::MAX_CJK_GLYPH_CACHE_BYTES,
            self.color_glyph_cache.len(), config::MAX_COLOR_GLYPH_CACHE_ENTRIES,
            self.color_glyph_cache_bytes, config::MAX_COLOR_GLYPH_CACHE_BYTES,
            self.color_shaped_cache.len(), MAX_COLOR_SHAPED_CACHE_ENTRIES
        );
    }

    pub fn render(
        &mut self,
        terminal: &Terminal,
        pixels: &mut [u32],
        width: usize,
        height: usize,
        selection: Option<Selection>,
        cursor_blink_on: bool,
    ) {
        #[cfg(feature = "renderer-profile")]
        let render_started = Instant::now();

        let background = Rgb::new(config::BACKGROUND.0, config::BACKGROUND.1, config::BACKGROUND.2);
        pixels.fill(background.packed());

        let border = config::BORDER_PX;
        for row in 0..terminal.rows() {
            let Some(line) = terminal.display_line(row) else { continue; };
            let y = border.saturating_add(row.saturating_mul(self.cell_height));
            if y >= height { break; }
            self.render_line(RowRenderTarget {
                line,
                row,
                cols: terminal.cols(),
                pixels,
                width,
                height,
                selection,
                blink_on: cursor_blink_on,
            });
        }

        if terminal.cursor_visible()
            && terminal.view_offset() == 0
            && (!terminal.cursor_blinking() || cursor_blink_on)
        {
            let (mut col, row) = terminal.cursor();
            let line = terminal.line(row);
            if line.and_then(|line| line.get(col)).map(|cell| cell.wide_dummy).unwrap_or(false) {
                col = col.saturating_sub(1);
            }
            let span = line
                .and_then(|line| line.get(col))
                .filter(|cell| !cell.wide_dummy && cell.display_width() > 1)
                .map(|_| self.cell_width.saturating_mul(2))
                .unwrap_or(self.cell_width);
            let x = border.saturating_add(col.saturating_mul(self.cell_width));
            let y = border.saturating_add(row.saturating_mul(self.cell_height));
            let cursor = Rgb::new(config::CURSOR.0, config::CURSOR.1, config::CURSOR.2);

            match terminal.cursor_shape() {
                CursorShape::Block => draw_cursor_block(pixels, width, height, x, y, span, self.cell_height, cursor),
                CursorShape::Underline => draw_rect(
                    pixels, width, height, x, y.saturating_add(self.cell_height.saturating_sub(2)),
                    span, 2, cursor,
                ),
                CursorShape::Bar => draw_rect(pixels, width, height, x, y, 2, self.cell_height, cursor),
            }
        }

        #[cfg(feature = "renderer-profile")]
        {
            let elapsed_ns = render_started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
            self.profile.frames = self.profile.frames.saturating_add(1);
            self.profile.render_ns_total = self.profile.render_ns_total.saturating_add(elapsed_ns);
            self.profile.render_ns_max = self.profile.render_ns_max.max(elapsed_ns);
            if self.profile.frames % PROFILE_REPORT_INTERVAL_FRAMES == 0 {
                self.report_renderer_profile("interval");
            }
        }
    }

    fn render_line(&mut self, target: RowRenderTarget<'_>) {
        let RowRenderTarget {
            line,
            row,
            cols,
            pixels,
            width,
            height,
            selection,
            blink_on,
        } = target;
        let limit = cols.min(line.len());
        let border = config::BORDER_PX;
        let y = border.saturating_add(row.saturating_mul(self.cell_height));
        let mut col = 0_usize;

        while col < limit {
            let cell = &line[col];
            if cell.wide_dummy {
                col = col.saturating_add(1);
                continue;
            }
            let x = border.saturating_add(col.saturating_mul(self.cell_width));
            if x >= width {
                break;
            }
            let selected = cell_is_selected(selection, row, col, cell);

            if !cell.style.invisible && (!cell.style.blink || blink_on) {
                if let Some((end_col, text)) = collect_shaped_run(
                    line,
                    limit,
                    row,
                    col,
                    cell.style,
                    selected,
                    selection,
                ) {
                    if end_col.saturating_sub(col) > 1 {
                        let run_text = text.as_str();
                        let rendered = self.shape_run(run_text).is_some()
                            && self.render_shaped_run(ShapedRunTarget {
                                line,
                                start_col: col,
                                end_col,
                                text: run_text,
                                y,
                                pixels: &mut *pixels,
                                width,
                                height,
                                selected,
                            });
                        if rendered {
                            #[cfg(feature = "renderer-profile")]
                            {
                                self.profile.shaped_runs = self.profile.shaped_runs.saturating_add(1);
                                self.profile.rendered_cells = self.profile.rendered_cells.saturating_add(end_col.saturating_sub(col) as u64);
                            }
                            col = end_col;
                            continue;
                        }
                        #[cfg(feature = "renderer-profile")]
                        {
                            self.profile.fallback_runs = self.profile.fallback_runs.saturating_add(1);
                            self.profile.rendered_cells = self.profile.rendered_cells.saturating_add(end_col.saturating_sub(col) as u64);
                        }
                        self.render_fallback_range(FallbackRangeTarget {
                            line,
                            start_col: col,
                            end_col,
                            row,
                            y,
                            pixels: &mut *pixels,
                            width,
                            height,
                            selection,
                            blink_on,
                        });
                        col = end_col;
                        continue;
                    }
                }
            }

            #[cfg(feature = "renderer-profile")]
            {
                self.profile.rendered_cells = self.profile.rendered_cells.saturating_add(cell.display_width().clamp(1, 2) as u64);
            }

            self.render_cell(
                cell,
                CellRenderTarget {
                    pixels: &mut *pixels,
                    width,
                    height,
                    x,
                    y,
                    selected,
                    blink_on,
                },
            );
            col = col.saturating_add(cell.display_width().clamp(1, 2));
        }
    }

    fn render_fallback_range(&mut self, target: FallbackRangeTarget<'_>) {
        let FallbackRangeTarget {
            line,
            start_col,
            end_col,
            row,
            y,
            pixels,
            width,
            height,
            selection,
            blink_on,
        } = target;
        let mut col = start_col;
        while col < end_col {
            let Some(cell) = line.get(col) else { break; };
            if cell.wide_dummy {
                col = col.saturating_add(1);
                continue;
            }
            let x = config::BORDER_PX.saturating_add(col.saturating_mul(self.cell_width));
            if x >= width {
                break;
            }
            self.render_cell(
                cell,
                CellRenderTarget {
                    pixels: &mut *pixels,
                    width,
                    height,
                    x,
                    y,
                    selected: cell_is_selected(selection, row, col, cell),
                    blink_on,
                },
            );
            col = col.saturating_add(cell.display_width().clamp(1, 2));
        }
    }

    fn render_shaped_run(&mut self, target: ShapedRunTarget<'_>) -> bool {
        let ShapedRunTarget {
            line,
            start_col,
            end_col,
            text,
            y,
            pixels,
            width,
            height,
            selected,
        } = target;
        let Some(first) = line.get(start_col) else { return false; };
        let style = first.style;
        let cell_width = self.cell_width;
        let cell_height = self.cell_height;
        let baseline_offset = self.baseline_offset;
        let x = config::BORDER_PX.saturating_add(start_col.saturating_mul(cell_width));
        let run_columns = end_col.saturating_sub(start_col);
        let span = run_columns.saturating_mul(cell_width);

        if span == 0 || x >= width || y >= height {
            return false;
        }

        let (foreground, background) = Self::resolve_style(style);
        let foreground = if selected {
            Rgb::new(0xf5, 0xf7, 0xfa)
        } else {
            foreground
        };
        let background = if selected {
            Rgb::new(0x3b, 0x5b, 0x7a)
        } else {
            background
        };

        draw_rect(pixels, width, height, x, y, span, cell_height, background);

        let bounds = GlyphBounds { x, y, width: span, height: cell_height };
        let rendered = self.draw_shaped_run(
            text,
            ShapedRenderTarget {
                bounds,
                pixels: &mut *pixels,
                width,
                height,
                color: foreground,
                italic: style.italic,
                bold: style.bold,
                baseline_offset,
            },
        );
        if !rendered {
            return false;
        }

        let mut col = start_col;
        while col < end_col {
            let Some(cell) = line.get(col) else { break; };
            let cell_columns = cell.display_width().clamp(1, 2);
            let cell_x = config::BORDER_PX.saturating_add(col.saturating_mul(cell_width));
            let cell_span = cell_columns.saturating_mul(cell_width);
            let underline_color = style
                .underline_color
                .map(Terminal::resolve_color)
                .unwrap_or(foreground);

            draw_underline(
                pixels,
                width,
                height,
                GlyphBounds { x: cell_x, y, width: cell_span, height: cell_height },
                underline_color,
                style.underline,
            );
            if style.overline {
                draw_rect(pixels, width, height, cell_x, y.saturating_add(1), cell_span, 1, foreground);
            }
            if style.strike {
                draw_rect(
                    pixels,
                    width,
                    height,
                    cell_x,
                    y.saturating_add(cell_height / 2),
                    cell_span,
                    1,
                    foreground,
                );
            }
            col = col.saturating_add(cell_columns);
        }
        true
    }

    fn render_cell(&mut self, cell: &Cell, target: CellRenderTarget<'_>) {
        let CellRenderTarget { pixels, width, height, x, y, selected, blink_on } = target;
        let style = cell.style;
        let cell_height = self.cell_height;
        let baseline_offset = self.baseline_offset;
        let (mut fg, mut bg) = Self::resolve_style(style);
        if selected {
            fg = Rgb::new(0xf5, 0xf7, 0xfa);
            bg = Rgb::new(0x3b, 0x5b, 0x7a);
        }
        let span = if cell.display_width() > 1 { self.cell_width.saturating_mul(2) } else { self.cell_width };

        // The frame was pre-filled with the default background, so repainting
        // identical blank cells is wasted memory bandwidth on every frame.
        let default_bg = Rgb::new(config::BACKGROUND.0, config::BACKGROUND.1, config::BACKGROUND.2);
        if selected || bg.packed() != default_bg.packed() {
            draw_rect(pixels, width, height, x, y, span, cell_height, bg);
        }

        let text_visible = !style.invisible && (!style.blink || blink_on);
        if text_visible {
            let bounds = GlyphBounds { x, y, width: span, height: cell_height };
            let special_rendered = !cell.ch.is_whitespace()
                && render_special_glyph(cell.ch, pixels, width, height, bounds, fg);

            let color_emoji_rendered = if !special_rendered
                && is_color_emoji_candidate(cell.ch, cell.grapheme_tail())
            {
                let mut cluster = String::with_capacity(
                    cell.ch.len_utf8()
                        .saturating_add(cell.grapheme_tail().len().saturating_mul(4)),
                );
                cluster.push(cell.ch);
                cluster.extend(cell.grapheme_tail().iter().copied());
                self.draw_color_emoji_cluster(
                    &cluster,
                    ColorEmojiRenderTarget {
                        bounds,
                        pixels: &mut *pixels,
                        width,
                        height,
                        opacity: if style.faint { 128 } else { 255 },
                    },
                )
            } else {
                false
            };

            if !special_rendered && !color_emoji_rendered {
                let shaped = if cell.grapheme_tail().is_empty() {
                    false
                } else {
                    let mut cluster = String::with_capacity(
                        cell.ch.len_utf8()
                            .saturating_add(cell.grapheme_tail().len().saturating_mul(4)),
                    );
                    cluster.push(cell.ch);
                    cluster.extend(cell.grapheme_tail().iter().copied());
                    self.draw_shaped_cluster(
                        &cluster,
                        ShapedRenderTarget {
                            bounds,
                            pixels: &mut *pixels,
                            width,
                            height,
                            color: fg,
                            italic: style.italic,
                            bold: style.bold,
                            baseline_offset,
                        },
                    )
                };

                if !shaped {
                    if !cell.ch.is_whitespace() {
                        let glyph_style = GlyphDrawStyle {
                            color: fg,
                            italic: style.italic,
                            clip_left: x,
                            clip_right: x.saturating_add(span),
                            clip_top: y,
                            clip_bottom: y.saturating_add(cell_height),
                        };
                        if let Some(glyph) = self.cjk_glyph(cell.ch) {
                            let x_scale = cjk_cell_x_scale(span, glyph.advance_width);
                            let gx = glyph_origin_x_scaled(x, span, glyph, x_scale);
                            let gy = glyph_origin_y(y, baseline_offset, glyph);
                            draw_bitmap_scaled_x(
                                pixels,
                                width,
                                height,
                                gx,
                                gy,
                                glyph,
                                ScaledGlyphDrawStyle { draw: glyph_style, x_scale },
                            );
                            if style.bold {
                                draw_bitmap_scaled_x(
                                    pixels,
                                    width,
                                    height,
                                    gx.saturating_add(1),
                                    gy,
                                    glyph,
                                    ScaledGlyphDrawStyle { draw: glyph_style, x_scale },
                                );
                            }
                        } else {
                            let glyph = self.glyph(cell.ch);
                            let gx = glyph_origin_x(x, span, glyph);
                            let gy = glyph_origin_y(y, baseline_offset, glyph);
                            draw_bitmap(pixels, width, height, gx, gy, glyph, glyph_style);
                            if style.bold {
                                draw_bitmap(pixels, width, height, gx.saturating_add(1), gy, glyph, glyph_style);
                            }
                        }
                    }
                    for mark in cell.grapheme_tail() {
                        if is_grapheme_format_control(*mark)
                            || UnicodeWidthChar::width(*mark).unwrap_or(1) > 0
                        {
                            continue;
                        }
                        let mark_glyph = self.glyph(*mark);
                        let slant_width = if style.italic { mark_glyph.height.saturating_sub(1) / 4 } else { 0 };
                        let mark_width = mark_glyph.width.saturating_add(slant_width);
                        let mark_x = x.saturating_add(span.saturating_sub(mark_width.min(span)) / 2);
                        let mark_y = y.saturating_add(cell_height / 6);
                        draw_bitmap(
                            pixels, width, height, mark_x as isize, mark_y as isize, mark_glyph,
                            GlyphDrawStyle {
                                color: fg,
                                italic: style.italic,
                                clip_left: x,
                                clip_right: x.saturating_add(span),
                                clip_top: y,
                                clip_bottom: y.saturating_add(cell_height),
                            },
                        );
                    }
                }
            }

            let underline_color = style.underline_color
                .map(Terminal::resolve_color)
                .unwrap_or(fg);
            draw_underline(
                pixels,
                width,
                height,
                GlyphBounds { x, y, width: span, height: cell_height },
                underline_color,
                style.underline,
            );
            if style.overline {
                draw_rect(pixels, width, height, x, y.saturating_add(1), span, 1, fg);
            }
            if style.strike {
                draw_rect(pixels, width, height, x, y.saturating_add(cell_height / 2), span, 1, fg);
            }
        }
    }

    pub fn render_preedit(
        &mut self,
        terminal: &Terminal,
        text: &str,
        pixels: &mut [u32],
        width: usize,
        height: usize,
    ) {
        if text.is_empty() || terminal.view_offset() != 0 {
            return;
        }
        const MAX_PREEDIT_GRAPHEMES: usize = 128;
        let (cursor_col, row) = terminal.cursor();
        if row >= terminal.rows() || cursor_col >= terminal.cols() {
            return;
        }
        let border = config::BORDER_PX;
        let y = border.saturating_add(row.saturating_mul(self.cell_height));
        if y >= height {
            return;
        }
        let mut col = cursor_col;
        let cell_height = self.cell_height;
        let baseline_offset = self.baseline_offset;
        let underline = Rgb::new(config::CURSOR.0, config::CURSOR.1, config::CURSOR.2);
        let foreground = Rgb::new(
            config::FOREGROUND.0,
            config::FOREGROUND.1,
            config::FOREGROUND.2,
        );

        for grapheme in text.graphemes(true).take(MAX_PREEDIT_GRAPHEMES) {
            if col >= terminal.cols() {
                break;
            }
            let cell_span = UnicodeWidthStr::width(grapheme).clamp(1, 2);
            let span = self.cell_width.saturating_mul(cell_span);
            let x = border.saturating_add(col.saturating_mul(self.cell_width));
            if x >= width {
                break;
            }

            if let Some(base) = grapheme.chars().find(|ch| {
                UnicodeWidthChar::width(*ch).unwrap_or(0) > 0
                    && !is_grapheme_format_control(*ch)
            }) {
                let bounds = GlyphBounds { x, y, width: span, height: cell_height };
                let shaped = grapheme.chars().count() > 1 && self.draw_shaped_cluster(
                    grapheme,
                    ShapedRenderTarget {
                        bounds,
                        pixels: &mut *pixels,
                        width,
                        height,
                        color: foreground,
                        italic: false,
                        bold: false,
                        baseline_offset,
                    },
                );

                if !shaped {
                    if !render_special_glyph(base, pixels, width, height, bounds, foreground) {
                        let glyph_style = GlyphDrawStyle {
                            color: foreground,
                            italic: false,
                            clip_left: x,
                            clip_right: x.saturating_add(span),
                            clip_top: y,
                            clip_bottom: y.saturating_add(cell_height),
                        };
                        if let Some(glyph) = self.cjk_glyph(base) {
                            let x_scale = cjk_cell_x_scale(span, glyph.advance_width);
                            let gx = glyph_origin_x_scaled(x, span, glyph, x_scale);
                            let gy = glyph_origin_y(y, baseline_offset, glyph);
                            draw_bitmap_scaled_x(
                                pixels,
                                width,
                                height,
                                gx,
                                gy,
                                glyph,
                                ScaledGlyphDrawStyle { draw: glyph_style, x_scale },
                            );
                        } else {
                            let glyph = self.glyph(base);
                            let gx = glyph_origin_x(x, span, glyph);
                            let gy = glyph_origin_y(y, baseline_offset, glyph);
                            draw_bitmap(pixels, width, height, gx, gy, glyph, glyph_style);
                        }
                    }
                    for mark in grapheme.chars().filter(|ch| {
                        UnicodeWidthChar::width(*ch) == Some(0)
                            && !is_grapheme_format_control(*ch)
                    }) {
                        let glyph = self.glyph(mark);
                        let gx = x.saturating_add(span.saturating_sub(glyph.width.min(span)) / 2);
                        let gy = y.saturating_add(cell_height / 6);
                        draw_bitmap(
                            pixels,
                            width,
                            height,
                            gx as isize,
                            gy as isize,
                            glyph,
                            GlyphDrawStyle {
                                color: foreground,
                                italic: false,
                                clip_left: x,
                                clip_right: x.saturating_add(span),
                                clip_top: y,
                                clip_bottom: y.saturating_add(cell_height),
                            },
                        );
                    }
                }
            }

            let underline_y = y.saturating_add(self.cell_height.saturating_sub(2));
            draw_rect(
                pixels,
                width,
                height,
                x,
                underline_y,
                span,
                1,
                underline,
            );
            col = col.saturating_add(cell_span);
        }
    }

    fn resolve_style(style: Style) -> (Rgb, Rgb) {
        let mut fg = Terminal::resolve_color(style.fg);
        let mut bg = Terminal::resolve_color(style.bg);
        if style.reverse { std::mem::swap(&mut fg, &mut bg); }
        if style.faint {
            // Dim toward the cell background rather than toward black, so
            // faint text stays legible on non-black and reversed cells.
            let mid = |a: u8, b: u8| -> u8 { ((u16::from(a) + u16::from(b)) / 2) as u8 };
            fg = Rgb::new(mid(fg.r, bg.r), mid(fg.g, bg.g), mid(fg.b, bg.b));
        }
        (fg, bg)
    }

    fn shape_cluster(&mut self, text: &str) -> Option<(usize, Arc<[ShapedGlyph]>)> {
        self.shape_text(text, MAX_SHAPED_CLUSTER_BYTES, MAX_SHAPED_GLYPHS_PER_CLUSTER, false)
    }

    fn shape_run(&mut self, text: &str) -> Option<(usize, Arc<[ShapedGlyph]>)> {
        self.shape_text(text, MAX_SHAPED_RUN_BYTES, MAX_SHAPED_GLYPHS_PER_RUN, true)
    }

    fn shape_text(
        &mut self,
        text: &str,
        max_bytes: usize,
        max_glyphs: usize,
        run_cache: bool,
    ) -> Option<(usize, Arc<[ShapedGlyph]>)> {
        if text.is_empty() || text.len() > max_bytes || text.chars().count() < 2 {
            return None;
        }

        let cached = if run_cache {
            self.shaped_run_cache.get(text)
        } else {
            self.shaped_cache.get(text)
        };
        if let Some(cached) = cached {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.shaped_hits = self.profile.shaped_hits.saturating_add(1);
            }
            return cached
                .as_ref()
                .map(|(face_index, glyphs)| (*face_index, Arc::clone(glyphs)));
        }

        #[cfg(feature = "renderer-profile")]
        {
            self.profile.shaped_misses = self.profile.shaped_misses.saturating_add(1);
        }

        for face_index in 0..self.fonts.len() {
            let data = Arc::clone(&self.fonts[face_index].data);
            let Some(face) = rustybuzz::Face::from_slice(&data, 0) else {
                continue;
            };
            let units_per_em = face.units_per_em();
            if units_per_em <= 0 {
                continue;
            }
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(text);
            buffer.guess_segment_properties();
            let shaped = rustybuzz::shape(&face, &[], buffer);
            let infos = shaped.glyph_infos();
            let positions = shaped.glyph_positions();
            if infos.is_empty()
                || infos.len() != positions.len()
                || infos.len() > max_glyphs
                || infos.iter().any(|info| info.glyph_id == 0)
            {
                continue;
            }
            let mut glyphs = Vec::with_capacity(infos.len());
            for (info, position) in infos.iter().zip(positions.iter()) {
                let Ok(glyph_id) = u16::try_from(info.glyph_id) else {
                    glyphs.clear();
                    break;
                };
                glyphs.push(ShapedGlyph {
                    glyph_id,
                    x_advance: position.x_advance,
                    x_offset: position.x_offset,
                    y_offset: position.y_offset,
                });
            }
            if glyphs.is_empty() || glyphs.len() != infos.len() {
                continue;
            }
            let glyphs: Arc<[ShapedGlyph]> = Arc::from(glyphs.into_boxed_slice());
            self.insert_shaped_cache(
                text,
                Some((face_index, Arc::clone(&glyphs))),
                run_cache,
            );
            return Some((face_index, glyphs));
        }
        self.insert_shaped_cache(text, None, run_cache);
        None
    }

    fn insert_shaped_cache(
        &mut self,
        text: &str,
        value: Option<(usize, Arc<[ShapedGlyph]>)>,
        run_cache: bool,
    ) {
        self.make_shaped_cache_room();
        let key = text.to_owned();
        let queue_key = key.clone();
        let cache = if run_cache {
            &mut self.shaped_run_cache
        } else {
            &mut self.shaped_cache
        };
        cache.insert(key, value);
        self.shaped_cache_order.push_back((run_cache, queue_key));
    }

    fn make_shaped_cache_room(&mut self) {
        while self.shaped_cache.len().saturating_add(self.shaped_run_cache.len())
            >= MAX_SHAPED_CACHE_ENTRIES
        {
            let Some((run_cache, key)) = self.shaped_cache_order.pop_front() else {
                self.shaped_cache.clear();
                self.shaped_run_cache.clear();
                break;
            };
            let removed = if run_cache {
                self.shaped_run_cache.remove(&key).is_some()
            } else {
                self.shaped_cache.remove(&key).is_some()
            };
            #[cfg(feature = "renderer-profile")]
            if removed {
                self.profile.shaped_evictions = self.profile.shaped_evictions.saturating_add(1);
            }
            #[cfg(not(feature = "renderer-profile"))]
            let _ = removed;
        }
    }

    fn draw_shaped_cluster(&mut self, text: &str, target: ShapedRenderTarget<'_>) -> bool {
        self.draw_shaped_text(text, target, false)
    }

    fn draw_shaped_run(&mut self, text: &str, target: ShapedRenderTarget<'_>) -> bool {
        self.draw_shaped_text(text, target, true)
    }

    fn draw_shaped_text(
        &mut self,
        text: &str,
        target: ShapedRenderTarget<'_>,
        run_cache: bool,
    ) -> bool {
        let ShapedRenderTarget {
            bounds,
            pixels,
            width,
            height,
            color,
            italic,
            bold,
            baseline_offset,
        } = target;

        let shaped = if run_cache {
            self.shape_run(text)
        } else {
            self.shape_cluster(text)
        };
        let Some((face_index, glyphs)) = shaped else {
            return false;
        };
        let Some(face) = self.fonts.get(face_index) else {
            return false;
        };
        let units_per_em = face.font.units_per_em();
        if !units_per_em.is_finite() || units_per_em <= 0.0 {
            return false;
        }
        let scale = self.font_size / units_per_em;
        if !scale.is_finite() || scale <= 0.0 {
            return false;
        }

        let total_advance = glyphs.iter().fold(0_i64, |sum, glyph| {
            sum.saturating_add(i64::from(glyph.x_advance))
        });
        let total_advance_px = total_advance as f32 * scale;
        let natural_width = total_advance_px.abs();
        if !total_advance_px.is_finite() || !natural_width.is_finite() || natural_width <= f32::EPSILON {
            return false;
        }

        let x_scale = (bounds.width as f32 / natural_width).clamp(0.5, 2.0);
        if !x_scale.is_finite() || x_scale <= 0.0 {
            return false;
        }

        let scaled_advance = natural_width * x_scale;
        let mut pen_x = if total_advance_px < 0.0 { scaled_advance } else { 0.0 };
        let baseline = bounds.y as f32 + baseline_offset as f32;
        let clip_right = bounds.x.saturating_add(bounds.width);
        let clip_bottom = bounds.y.saturating_add(bounds.height);

        for shaped_glyph in glyphs.iter() {
            let glyph = self.glyph_index(face_index, shaped_glyph.glyph_id);
            let Some((gx, gy)) = shaped_glyph_origin(
                bounds,
                baseline,
                scale,
                x_scale,
                pen_x,
                *shaped_glyph,
                glyph,
            ) else {
                return false;
            };
            let draw_style = GlyphDrawStyle {
                color,
                italic,
                clip_left: bounds.x,
                clip_right,
                clip_top: bounds.y,
                clip_bottom,
            };
            draw_bitmap_scaled_x(
                pixels,
                width,
                height,
                gx,
                gy,
                glyph,
                ScaledGlyphDrawStyle { draw: draw_style, x_scale },
            );
            if bold {
                draw_bitmap_scaled_x(
                    pixels,
                    width,
                    height,
                    gx.saturating_add(1),
                    gy,
                    glyph,
                    ScaledGlyphDrawStyle { draw: draw_style, x_scale },
                );
            }
            pen_x += shaped_glyph.x_advance as f32 * scale * x_scale;
        }
        true
    }

    fn shape_color_emoji(&mut self, text: &str) -> Option<(usize, Arc<[ShapedGlyph]>)> {
        if text.is_empty()
            || text.len() > MAX_COLOR_EMOJI_CLUSTER_BYTES
            || !is_color_emoji_candidate_text(text)
        {
            return None;
        }
        if let Some(cached) = self.color_shaped_cache.get(text) {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.color_shape_hits = self.profile.color_shape_hits.saturating_add(1);
            }
            return cached
                .as_ref()
                .map(|(face_index, glyphs)| (*face_index, Arc::clone(glyphs)));
        }

        #[cfg(feature = "renderer-profile")]
        {
            self.profile.color_shape_misses = self.profile.color_shape_misses.saturating_add(1);
        }

        let mut result = None;
        for face_index in 0..self.color_emoji_fonts.len() {
            let data = Arc::clone(&self.color_emoji_fonts[face_index].data);
            let Some(face) = rustybuzz::Face::from_slice(&data, 0) else {
                continue;
            };
            let units_per_em = face.units_per_em();
            if units_per_em == 0 {
                continue;
            }
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(text);
            buffer.guess_segment_properties();
            let shaped = rustybuzz::shape(&face, &[], buffer);
            let infos = shaped.glyph_infos();
            let positions = shaped.glyph_positions();
            if infos.is_empty()
                || infos.len() != positions.len()
                || infos.len() > MAX_COLOR_EMOJI_GLYPHS
                || infos.iter().any(|info| info.glyph_id == 0)
            {
                continue;
            }
            let mut glyphs = Vec::with_capacity(infos.len());
            for (info, position) in infos.iter().zip(positions.iter()) {
                let Ok(glyph_id) = u16::try_from(info.glyph_id) else {
                    glyphs.clear();
                    break;
                };
                glyphs.push(ShapedGlyph {
                    glyph_id,
                    x_advance: position.x_advance,
                    x_offset: position.x_offset,
                    y_offset: position.y_offset,
                });
            }
            if glyphs.len() == infos.len() && !glyphs.is_empty() {
                result = Some((face_index, Arc::from(glyphs.into_boxed_slice())));
                break;
            }
        }

        self.make_color_shaped_cache_room();
        let key = text.to_owned();
        self.color_shaped_cache.insert(key.clone(), result.clone());
        self.color_shaped_cache_order.push_back(key);
        result
    }

    fn make_color_shaped_cache_room(&mut self) {
        while self.color_shaped_cache.len() >= MAX_COLOR_SHAPED_CACHE_ENTRIES {
            let Some(key) = self.color_shaped_cache_order.pop_front() else {
                self.color_shaped_cache.clear();
                break;
            };
            let removed = self.color_shaped_cache.remove(&key).is_some();
            #[cfg(feature = "renderer-profile")]
            if removed {
                self.profile.color_shape_evictions = self.profile.color_shape_evictions.saturating_add(1);
            }
            #[cfg(not(feature = "renderer-profile"))]
            let _ = removed;
        }
    }

    fn rasterize_color_glyph(
        &mut self,
        face_index: usize,
        glyph_id: u16,
    ) -> Option<ColorGlyphBitmap> {
        let face = self.color_emoji_fonts.get(face_index)?;
        let font_ref = face.font_ref();
        let mut scaler = self
            .swash_context
            .builder(font_ref)
            .size(self.font_size)
            .hint(true)
            .build();
        let image = SwashRender::new(&[
            SwashSource::ColorOutline(0),
            SwashSource::ColorBitmap(StrikeWith::BestFit),
        ])
        .render(&mut scaler, glyph_id)?;
        color_glyph_bitmap_from_image(image)
    }

    fn color_glyph(&mut self, face_index: usize, glyph_id: u16) -> Option<&ColorGlyphBitmap> {
        let key = (face_index, glyph_id);
        if self.color_glyph_cache.contains_key(&key) {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.color_glyph_hits = self.profile.color_glyph_hits.saturating_add(1);
            }
        } else {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.color_glyph_misses = self.profile.color_glyph_misses.saturating_add(1);
            }
            let bitmap = self.rasterize_color_glyph(face_index, glyph_id);
            let bytes = bitmap.as_ref().map_or(0, |glyph| glyph.rgba.len());
            let cache_bytes = if bytes <= config::MAX_COLOR_GLYPH_CACHE_BYTES { bytes } else { 0 };
            self.make_color_glyph_cache_room(cache_bytes);
            if bytes > config::MAX_COLOR_GLYPH_CACHE_BYTES {
                self.color_glyph_cache.insert(key, None);
            } else {
                self.color_glyph_cache_bytes = self.color_glyph_cache_bytes.saturating_add(bytes);
                self.color_glyph_cache.insert(key, bitmap);
            }
            self.color_glyph_cache_order.push_back(key);
        }
        self.color_glyph_cache.get(&key).and_then(Option::as_ref)
    }

    fn make_color_glyph_cache_room(&mut self, additional_bytes: usize) {
        while self.color_glyph_cache.len() >= config::MAX_COLOR_GLYPH_CACHE_ENTRIES
            || self.color_glyph_cache_bytes.saturating_add(additional_bytes)
                > config::MAX_COLOR_GLYPH_CACHE_BYTES
        {
            let Some(key) = self.color_glyph_cache_order.pop_front() else {
                self.color_glyph_cache.clear();
                self.color_glyph_cache_bytes = 0;
                break;
            };
            if let Some(removed) = self.color_glyph_cache.remove(&key) {
                if let Some(bitmap) = removed {
                    self.color_glyph_cache_bytes = self
                        .color_glyph_cache_bytes
                        .saturating_sub(bitmap.rgba.len());
                }
                #[cfg(feature = "renderer-profile")]
                {
                    self.profile.color_glyph_evictions = self.profile.color_glyph_evictions.saturating_add(1);
                }
            }
        }
    }

    fn draw_color_emoji_cluster(
        &mut self,
        text: &str,
        target: ColorEmojiRenderTarget<'_>,
    ) -> bool {
        let ColorEmojiRenderTarget { bounds, pixels, width, height, opacity } = target;
        let Some((face_index, glyphs)) = self.shape_color_emoji(text) else {
            return false;
        };
        let Some(face) = self.color_emoji_fonts.get(face_index) else {
            return false;
        };
        let units_per_em = f32::from(face.units_per_em);
        if !units_per_em.is_finite() || units_per_em <= 0.0 {
            return false;
        }
        let scale = self.font_size / units_per_em;
        if !scale.is_finite() || scale <= 0.0 {
            return false;
        }

        for glyph in glyphs.iter() {
            if self.color_glyph(face_index, glyph.glyph_id).is_none() {
                return false;
            }
        }

        let total_advance = glyphs.iter().fold(0_i64, |sum, glyph| {
            sum.saturating_add(i64::from(glyph.x_advance))
        });
        let advance_px = total_advance as f32 * scale;
        if !advance_px.is_finite() || advance_px.abs() <= f32::EPSILON {
            return false;
        }
        let x_scale = (bounds.width as f32 / advance_px.abs()).clamp(0.5, 2.0);
        if !x_scale.is_finite() || x_scale <= 0.0 {
            return false;
        }
        let mut pen_x = if advance_px < 0.0 {
            advance_px.abs() * x_scale
        } else {
            0.0
        };
        let baseline = bounds.y as f32 + self.baseline_offset as f32;

        let mut placements = Vec::with_capacity(glyphs.len());
        for shaped_glyph in glyphs.iter() {
            let Some(bitmap) = self
                .color_glyph_cache
                .get(&(face_index, shaped_glyph.glyph_id))
                .and_then(Option::as_ref)
            else {
                return false;
            };
            let x = bounds.x as f32
                + pen_x
                + shaped_glyph.x_offset as f32 * scale
                + bitmap.left as f32 * x_scale;
            let y = baseline
                - shaped_glyph.y_offset as f32 * scale
                - bitmap.top as f32;
            if !x.is_finite() || !y.is_finite() {
                return false;
            }
            placements.push((shaped_glyph.glyph_id, x.round() as isize, y.round() as isize));
            pen_x += shaped_glyph.x_advance as f32 * scale * x_scale;
        }

        for (glyph_id, x, y) in placements {
            let Some(bitmap) = self
                .color_glyph_cache
                .get(&(face_index, glyph_id))
                .and_then(Option::as_ref)
            else {
                return false;
            };
            draw_color_glyph_bitmap(
                pixels,
                width,
                height,
                bounds,
                x,
                y,
                bitmap,
                x_scale,
                opacity,
            );
        }
        true
    }

    fn rasterize_cjk_glyph(&mut self, ch: char) -> Option<GlyphBitmap> {
        let (font_ref, collection_index, units_per_em) = {
            let face = self.cjk_font.as_ref()?;
            (face.font_ref(), face.collection_index, face.units_per_em)
        };
        if !valid_cjk_units_per_em(units_per_em) {
            return None;
        }
        let (glyph_id, advance_width) = {
            let face = rustybuzz::Face::from_slice(font_ref.data, collection_index)?;
            let glyph_id = face.glyph_index(ch)?;
            if glyph_id.0 == 0 {
                return None;
            }
            let advance_units = face.glyph_hor_advance(glyph_id).unwrap_or(units_per_em);
            let advance = f32::from(advance_units)
                * self.font_size
                / f32::from(units_per_em);
            if !advance.is_finite() || advance < 0.0 {
                return None;
            }
            (glyph_id.0, advance)
        };

        let mut scaler = self.swash_context
            .builder(font_ref)
            .size(self.font_size)
            .hint(true)
            .build();
        let image = SwashRender::new(&[SwashSource::Outline])
            .render(&mut scaler, glyph_id)?;
        if image.content != SwashContent::Mask {
            return None;
        }
        let width = usize::try_from(image.placement.width).ok()?;
        let height = usize::try_from(image.placement.height).ok()?;
        if width == 0
            || height == 0
            || width > config::MAX_CJK_GLYPH_DIMENSION
            || height > config::MAX_CJK_GLYPH_DIMENSION
        {
            return None;
        }
        let expected_len = width.checked_mul(height)?;
        if image.data.len() != expected_len
            || expected_len > config::MAX_CJK_GLYPH_CACHE_BYTES
        {
            return None;
        }
        let height_i32 = i32::try_from(height).ok()?;
        let ymin = image.placement.top.checked_sub(height_i32)?;
        Some(GlyphBitmap {
            xmin: image.placement.left,
            ymin,
            advance_width,
            width,
            height,
            bitmap: image.data,
        })
    }

    fn cache_cjk_glyph(&mut self, ch: char, glyph: GlyphBitmap) {
        let bytes = glyph.bitmap.len();
        if bytes == 0 || bytes > config::MAX_CJK_GLYPH_CACHE_BYTES {
            return;
        }
        self.make_cjk_glyph_cache_room(bytes);
        self.cjk_glyph_cache_bytes = self.cjk_glyph_cache_bytes.saturating_add(bytes);
        self.cjk_glyph_cache.insert(ch, glyph);
        self.cjk_glyph_cache_order.push_back(ch);
    }

    fn make_cjk_glyph_cache_room(&mut self, additional_bytes: usize) {
        while self.cjk_glyph_cache.len() >= config::MAX_CJK_GLYPH_CACHE_ENTRIES
            || self.cjk_glyph_cache_bytes.saturating_add(additional_bytes)
                > config::MAX_CJK_GLYPH_CACHE_BYTES
        {
            let Some(oldest) = self.cjk_glyph_cache_order.pop_front() else {
                self.cjk_glyph_cache.clear();
                self.cjk_glyph_cache_bytes = 0;
                break;
            };
            if let Some(glyph) = self.cjk_glyph_cache.remove(&oldest) {
                self.cjk_glyph_cache_bytes = self
                    .cjk_glyph_cache_bytes
                    .saturating_sub(glyph.bitmap.len());
                #[cfg(feature = "renderer-profile")]
                {
                    self.profile.cjk_evictions = self.profile.cjk_evictions.saturating_add(1);
                }
            }
        }
    }

    fn remember_cjk_miss(&mut self, ch: char) {
        if self.cjk_missing_glyphs.contains(&ch) {
            return;
        }
        while self.cjk_missing_glyphs.len() >= config::MAX_CJK_GLYPH_MISS_ENTRIES {
            let Some(oldest) = self.cjk_missing_glyph_order.pop_front() else {
                self.cjk_missing_glyphs.clear();
                break;
            };
            self.cjk_missing_glyphs.remove(&oldest);
        }
        self.cjk_missing_glyphs.insert(ch);
        self.cjk_missing_glyph_order.push_back(ch);
    }

    fn cjk_glyph(&mut self, ch: char) -> Option<&GlyphBitmap> {
        if !is_cjk_scalar(ch) {
            return None;
        }
        if self.cjk_glyph_cache.contains_key(&ch) {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.cjk_hits = self.profile.cjk_hits.saturating_add(1);
            }
            return self.cjk_glyph_cache.get(&ch);
        }

        #[cfg(feature = "renderer-profile")]
        {
            self.profile.cjk_misses = self.profile.cjk_misses.saturating_add(1);
        }

        if self.cjk_font.is_none() || self.cjk_missing_glyphs.contains(&ch) {
            #[cfg(feature = "renderer-profile")]
            if self.cjk_missing_glyphs.contains(&ch) {
                self.profile.cjk_negative_hits = self.profile.cjk_negative_hits.saturating_add(1);
            }
            return None;
        }

        let bitmap = self.rasterize_cjk_glyph(ch);
        if let Some(bitmap) = bitmap {
            self.cache_cjk_glyph(ch, bitmap);
        } else {
            self.remember_cjk_miss(ch);
        }
        self.cjk_glyph_cache.get(&ch)
    }

    fn glyph(&mut self, ch: char) -> &GlyphBitmap {
        let key = GlyphCacheKey::Scalar(ch);
        if self.glyph_cache.contains_key(&key) {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.glyph_hits = self.profile.glyph_hits.saturating_add(1);
            }
        } else {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.glyph_misses = self.profile.glyph_misses.saturating_add(1);
            }
            let face_index = self
                .fonts
                .iter()
                .position(|face| face.font.has_glyph(ch))
                .unwrap_or(0);
            let font_size = self.font_size;
            let (metrics, bitmap) = self.fonts[face_index].font.rasterize(ch, font_size);
            let glyph = bounded_fontdue_glyph(metrics, bitmap);
            self.make_glyph_cache_room(glyph.bitmap.len());
            self.glyph_cache_bytes = self.glyph_cache_bytes.saturating_add(glyph.bitmap.len());
            self.glyph_cache.insert(key, glyph);
            self.glyph_cache_order.push_back(key);
        }
        self.glyph_cache
            .get(&key)
            .expect("glyph cache entry inserted")
    }

    fn glyph_index(&mut self, face_index: usize, glyph_id: u16) -> &GlyphBitmap {
        let key = GlyphCacheKey::Indexed { face_index, glyph_id };
        if self.glyph_cache.contains_key(&key) {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.glyph_hits = self.profile.glyph_hits.saturating_add(1);
            }
        } else {
            #[cfg(feature = "renderer-profile")]
            {
                self.profile.glyph_misses = self.profile.glyph_misses.saturating_add(1);
            }
            let face_index = face_index.min(self.fonts.len().saturating_sub(1));
            let font_size = self.font_size;
            let (metrics, bitmap) = self.fonts[face_index]
                .font
                .rasterize_indexed(glyph_id, font_size);
            let glyph = bounded_fontdue_glyph(metrics, bitmap);
            self.make_glyph_cache_room(glyph.bitmap.len());
            self.glyph_cache_bytes = self.glyph_cache_bytes.saturating_add(glyph.bitmap.len());
            self.glyph_cache.insert(key, glyph);
            self.glyph_cache_order.push_back(key);
        }
        self.glyph_cache.get(&key).expect("indexed glyph cache entry inserted")
    }

    fn make_glyph_cache_room(&mut self, additional_bytes: usize) {
        while self.glyph_cache.len() >= MAX_GLYPH_CACHE_ENTRIES
            || self.glyph_cache_bytes.saturating_add(additional_bytes) > MAX_GLYPH_CACHE_BYTES
        {
            let Some(oldest) = self.glyph_cache_order.pop_front() else {
                self.glyph_cache.clear();
                self.glyph_cache_bytes = 0;
                break;
            };
            if let Some(glyph) = self.glyph_cache.remove(&oldest) {
                self.glyph_cache_bytes = self.glyph_cache_bytes.saturating_sub(glyph.bitmap.len());
                #[cfg(feature = "renderer-profile")]
                {
                    self.profile.glyph_evictions = self.profile.glyph_evictions.saturating_add(1);
                }
            }
        }
    }
}

#[cfg(feature = "renderer-profile")]
impl Drop for Renderer {
    fn drop(&mut self) {
        if self.profile.frames > 0
            && self.profile.frames % PROFILE_REPORT_INTERVAL_FRAMES != 0
        {
            self.report_renderer_profile("shutdown");
        }
    }
}

fn bounded_fontdue_glyph(metrics: fontdue::Metrics, bitmap: Vec<u8>) -> GlyphBitmap {
    let expected_len = metrics.width.checked_mul(metrics.height);
    let valid = metrics.width > 0
        && metrics.height > 0
        && metrics.width <= MAX_GLYPH_BITMAP_DIMENSION
        && metrics.height <= MAX_GLYPH_BITMAP_DIMENSION
        && expected_len == Some(bitmap.len())
        && bitmap.len() <= MAX_GLYPH_CACHE_BYTES
        && metrics.advance_width.is_finite();
    if valid {
        GlyphBitmap {
            xmin: metrics.xmin,
            ymin: metrics.ymin,
            advance_width: metrics.advance_width,
            width: metrics.width,
            height: metrics.height,
            bitmap,
        }
    } else {
        GlyphBitmap {
            xmin: metrics.xmin,
            ymin: metrics.ymin,
            advance_width: if metrics.advance_width.is_finite() {
                metrics.advance_width
            } else {
                0.0
            },
            width: 0,
            height: 0,
            bitmap: Vec::new(),
        }
    }
}

fn cjk_collection_index_from_region(region: &str) -> Option<u32> {
    // Accept both POSIX (`zh_CN`) and BCP-47 (`zh-CN`) separators.
    match region.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "jp" | "ja" | "ja-jp" => Some(0),
        "kr" | "ko" | "ko-kr" => Some(1),
        "sc" | "cn" | "sg" | "zh-cn" | "zh-sg" | "hans" => Some(2),
        "tc" | "tw" | "zh-tw" | "hant" => Some(3),
        "hk" | "zh-hk" => Some(4),
        _ => None,
    }
}

fn cjk_collection_index_for_locale(locale: &str) -> u32 {
    // POSIX uses `_` (ja_JP); BCP-47 uses `-` (ja-JP). Normalize BOTH.
    let normalized = locale
        .split(['.', '@'])
        .next()
        .unwrap_or_default()
        .replace(['-', '_'], " ")
        .to_ascii_lowercase();
    let mut parts = normalized.split_whitespace();
    let language = parts.next().unwrap_or_default();
    let region = parts.next().unwrap_or_default();
    match language {
        "ja" => 0,
        "ko" => 1,
        "zh" if region == "hk" || region == "mo" => 4,
        "zh" if region == "tw" || region == "hant" => 3,
        "zh" => 2,
        _ => 2,
    }
}

fn selected_cjk_collection_index() -> u32 {
    if let Some(region) = std::env::var_os("ST_RUST_CJK_REGION") {
        if let Some(index) = region.to_str().and_then(cjk_collection_index_from_region) {
            return index;
        }
    }
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|locale| !locale.trim().is_empty())
        .map(|locale| cjk_collection_index_for_locale(&locale))
        .unwrap_or(2)
}

fn find_cjk_font_paths(region_index: u32) -> Vec<PathBuf> {
    let source_han_count = config::SOURCE_HAN_CJK_FONT_CANDIDATES
        .iter()
        .map(|paths| paths.len())
        .sum::<usize>();
    let mut candidates = Vec::with_capacity(
        config::CJK_FONT_CANDIDATES
            .len()
            .saturating_add(source_han_count)
            .saturating_add(1),
    );

    if let Some(path) = std::env::var_os("ST_RUST_CJK_FONT") {
        let path = PathBuf::from(path);
        if path.as_os_str().as_encoded_bytes().len() <= config::MAX_CJK_FONT_PATH_BYTES {
            candidates.push(path);
        }
    }

    candidates.extend(
        config::CJK_FONT_CANDIDATES
            .iter()
            .take(5)
            .map(PathBuf::from),
    );
    let selected = usize::try_from(region_index)
        .ok()
        .filter(|index| *index < config::SOURCE_HAN_CJK_FONT_CANDIDATES.len())
        .unwrap_or(2);
    candidates.extend(
        config::SOURCE_HAN_CJK_FONT_CANDIDATES[selected]
            .iter()
            .map(PathBuf::from),
    );
    candidates.extend(
        config::CJK_FONT_CANDIDATES
            .iter()
            .skip(5)
            .map(PathBuf::from),
    );
    for (index, paths) in config::SOURCE_HAN_CJK_FONT_CANDIDATES.iter().enumerate() {
        if index != selected {
            candidates.extend(paths.iter().map(PathBuf::from));
        }
    }

    let mut result = Vec::with_capacity(candidates.len());
    for path in candidates {
        let Ok(path) = path.canonicalize() else { continue; };
        if path.is_file() && !result.contains(&path) {
            result.push(path);
        }
    }
    result
}

fn valid_cjk_units_per_em(units_per_em: u16) -> bool {
    (config::MIN_CJK_UNITS_PER_EM..=config::MAX_CJK_UNITS_PER_EM)
        .contains(&units_per_em)
}

fn is_font_collection(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(extension.to_ascii_lowercase().as_str(), "ttc" | "otc")
        })
}

// FIX: replaced `?` inside the for-loop body with `continue` so that a
// failed usize::try_from on one collection index does not abort the
// entire function; it now tries the remaining indices.
fn load_cjk_font(paths: &[PathBuf], preferred_index: u32) -> Option<CjkFontFace> {
    for path in paths {
        let Ok(metadata) = fs::metadata(path) else { continue; };
        let file_len = metadata.len();
        if !metadata.is_file()
            || file_len == 0
            || file_len > config::MAX_CJK_FONT_BYTES
        {
            continue;
        }
        let Ok(file) = fs::File::open(path) else { continue; };
        let read_limit = config::MAX_CJK_FONT_BYTES.saturating_add(1);
        let capacity = file_len.min(config::MAX_CJK_FONT_BYTES) as usize;
        let mut bytes = Vec::with_capacity(capacity);
        if file.take(read_limit).read_to_end(&mut bytes).is_err()
            || bytes.is_empty()
            || bytes.len() as u64 > config::MAX_CJK_FONT_BYTES
        {
            continue;
        }
        let data: Arc<[u8]> = Arc::from(bytes.into_boxed_slice());
        let mut indices = Vec::with_capacity(5);
        indices.push(preferred_index);
        if is_font_collection(path) {
            for index in 0..5_u32 {
                if !indices.contains(&index) {
                    indices.push(index);
                }
            }
        } else if preferred_index != 0 {
            indices.push(0);
        }

        for collection_index in indices {
            let Ok(collection_index_usize) = usize::try_from(collection_index) else {
                continue; // FIX: was `?` which exited the entire function
            };
            let (offset, key, units_per_em, glyph_count) = {
                let Some(font) = SwashFontRef::from_index(
                    data.as_ref(),
                    collection_index_usize,
                ) else {
                    continue;
                };
                let metrics = font.metrics(&[]);
                (font.offset, font.key, metrics.units_per_em, metrics.glyph_count)
            };
            if !valid_cjk_units_per_em(units_per_em) || glyph_count == 0 {
                continue;
            }
            let Some(face) = rustybuzz::Face::from_slice(data.as_ref(), collection_index) else {
                continue;
            };
            if face.glyph_index('漢').is_none() {
                continue;
            }
            return Some(CjkFontFace {
                path: path.clone(),
                data: Arc::clone(&data),
                offset,
                key,
                collection_index,
                units_per_em,
            });
        }
    }
    None
}

fn is_cjk_scalar(ch: char) -> bool {
    matches!(ch as u32,
        0x2e80..=0x2eff |
        0x2f00..=0x2fdf |
        0x3000..=0x303f |
        0x3040..=0x30ff |
        0x3100..=0x312f |
        0x3130..=0x318f |
        0x31a0..=0x31bf |
        0x31c0..=0x31ef |
        0x31f0..=0x31ff |
        0x3200..=0x32ff |
        0x3300..=0x33ff |
        0x3400..=0x4dbf |
        0x4e00..=0x9fff |
        0xa960..=0xa97f |
        0xac00..=0xd7af |
        0xd7b0..=0xd7ff |
        0xf900..=0xfaff |
        0xfe30..=0xfe4f |
        0xff00..=0xffef |
        0x1aff0..=0x1afff |
        0x1b000..=0x1b16f |
        0x20000..=0x2a6df |
        0x2a700..=0x2b73f |
        0x2b740..=0x2b81f |
        0x2b820..=0x2ceaf |
        0x2ceb0..=0x2ebef |
        0x2ebf0..=0x2ee5d |
        0x2f800..=0x2fa1f |
        0x30000..=0x3134f |
        0x31350..=0x323af)
}

fn find_color_emoji_fonts() -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(config::MAX_COLOR_EMOJI_FONTS + 1);
    if let Some(path) = std::env::var_os("ST_RUST_COLOR_EMOJI_FONT") {
        let path = PathBuf::from(path);
        if path.as_os_str().as_encoded_bytes().len() <= config::MAX_COLOR_EMOJI_FONT_PATH_BYTES {
            candidates.push(path);
        }
    }
    candidates.extend(config::COLOR_EMOJI_FONT_CANDIDATES.iter().map(PathBuf::from));

    let mut result = Vec::new();
    for path in candidates {
        if result.len() >= config::MAX_COLOR_EMOJI_FONTS {
            break;
        }
        let Ok(path) = path.canonicalize() else { continue; };
        if path.is_file() && !result.contains(&path) {
            result.push(path);
        }
    }
    result
}

fn valid_color_emoji_units_per_em(units_per_em: u16) -> bool {
    (config::MIN_COLOR_EMOJI_UNITS_PER_EM..=config::MAX_COLOR_EMOJI_UNITS_PER_EM)
        .contains(&units_per_em)
}

fn load_color_emoji_fonts(paths: &[PathBuf]) -> Vec<ColorEmojiFace> {
    let mut fonts = Vec::with_capacity(paths.len().min(config::MAX_COLOR_EMOJI_FONTS));
    let mut total_bytes = 0_u64;

    for path in paths {
        if fonts.len() >= config::MAX_COLOR_EMOJI_FONTS {
            break;
        }
        let Ok(metadata) = fs::metadata(path) else { continue; };
        let file_len = metadata.len();
        if !metadata.is_file()
            || file_len == 0
            || file_len > config::MAX_COLOR_EMOJI_FONT_BYTES
            || file_len > config::MAX_TOTAL_COLOR_EMOJI_FONT_BYTES.saturating_sub(total_bytes)
        {
            continue;
        }
        let Ok(file) = fs::File::open(path) else { continue; };
        let limit = file_len.min(config::MAX_COLOR_EMOJI_FONT_BYTES);
        let mut bytes = Vec::with_capacity(limit as usize);
        if file.take(limit).read_to_end(&mut bytes).is_err() {
            continue;
        }
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        if bytes.is_empty() {
            continue;
        }
        let data: Arc<[u8]> = Arc::from(bytes.into_boxed_slice());
        let (offset, key, units_per_em, glyph_count) = {
            let Some(font) = SwashFontRef::from_index(data.as_ref(), 0) else {
                continue;
            };
            let metrics = font.metrics(&[]);
            (font.offset, font.key, metrics.units_per_em, metrics.glyph_count)
        };
        if !valid_color_emoji_units_per_em(units_per_em) || glyph_count == 0 {
            continue;
        }
        fonts.push(ColorEmojiFace {
            data,
            offset,
            key,
            units_per_em,
        });
    }
    fonts
}

fn color_glyph_bitmap_from_image(image: SwashImage) -> Option<ColorGlyphBitmap> {
    if image.content != SwashContent::Color {
        return None;
    }
    let width = usize::try_from(image.placement.width).ok()?;
    let height = usize::try_from(image.placement.height).ok()?;
    if width == 0
        || height == 0
        || width > config::MAX_COLOR_GLYPH_DIMENSION
        || height > config::MAX_COLOR_GLYPH_DIMENSION
    {
        return None;
    }
    let expected_len = width.checked_mul(height)?.checked_mul(4)?;
    if image.data.len() != expected_len || expected_len > config::MAX_COLOR_GLYPH_CACHE_BYTES {
        return None;
    }
    let premultiplied = matches!(image.source, SwashSource::ColorOutline(_));
    Some(ColorGlyphBitmap {
        left: image.placement.left,
        top: image.placement.top,
        width,
        height,
        rgba: image.data,
        premultiplied,
    })
}

fn is_color_emoji_candidate(base: char, tail: &[char]) -> bool {
    let mut chars = std::iter::once(base).chain(tail.iter().copied());
    if chars.clone().any(|ch| ch == '\u{fe0e}') {
        return false;
    }
    let is_keycap = tail.contains(&'\u{20e3}')
        && (base.is_ascii_digit() || matches!(base, '#' | '*'));
    chars.any(is_color_emoji_scalar) || tail.contains(&'\u{fe0f}') || is_keycap
}

fn is_color_emoji_candidate_text(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(base) = chars.next() else { return false; };
    is_color_emoji_candidate(base, &chars.collect::<Vec<_>>())
}

fn is_color_emoji_scalar(ch: char) -> bool {
    matches!(ch as u32,
        0x2300..=0x23ff |
        0x2600..=0x27ff |
        0x2b00..=0x2bff |
        0x1f000..=0x1faff |
        0x1fc00..=0x1fffd |
        0x3297..=0x3299)
}

fn draw_color_glyph_bitmap(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    x: isize,
    y: isize,
    glyph: &ColorGlyphBitmap,
    x_scale: f32,
    opacity: u8,
) {
    if width == 0
        || height == 0
        || glyph.width == 0
        || glyph.height == 0
        || !x_scale.is_finite()
        || x_scale <= 0.0
    {
        return;
    }
    let clip_left = bounds.x.min(width);
    let clip_right = bounds.x.saturating_add(bounds.width).min(width);
    let clip_top = bounds.y.min(height);
    let clip_bottom = bounds.y.saturating_add(bounds.height).min(height);
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }
    let scaled_width_f = glyph.width as f32 * x_scale.clamp(0.5, 2.0);
    if !scaled_width_f.is_finite() || scaled_width_f <= 0.0 {
        return;
    }
    let scaled_width = scaled_width_f.ceil().min(usize::MAX as f32) as usize;
    let x_scale = x_scale.clamp(0.5, 2.0);

    for dy in 0..glyph.height {
        let py = y.saturating_add(isize::try_from(dy).unwrap_or(isize::MAX));
        if py < 0 { continue; }
        let Ok(py) = usize::try_from(py) else { continue; };
        if py >= clip_bottom { break; }
        if py < clip_top { continue; }

        for dx in 0..scaled_width {
            let px = x.saturating_add(isize::try_from(dx).unwrap_or(isize::MAX));
            if px < 0 { continue; }
            let Ok(px) = usize::try_from(px) else { continue; };
            if px >= clip_right { break; }
            if px < clip_left { continue; }

            // FIX: use saturating_sub to guard against glyph.width == 0
            // (already checked above, but defense-in-depth).
            let source_x = ((dx as f32 / x_scale).floor() as usize)
                .min(glyph.width.saturating_sub(1));
            let Some(source_index) = dy
                .checked_mul(glyph.width)
                .and_then(|row| row.checked_add(source_x))
                .and_then(|pixel| pixel.checked_mul(4))
            else { continue; };
            let Some(rgba) = glyph.rgba.get(source_index..source_index.saturating_add(4)) else {
                continue;
            };
            let Some(index) = py.checked_mul(width).and_then(|row| row.checked_add(px)) else {
                continue;
            };
            if let Some(pixel) = pixels.get_mut(index) {
                *pixel = blend_color_rgba(
                    *pixel,
                    [rgba[0], rgba[1], rgba[2], rgba[3]],
                    glyph.premultiplied,
                    opacity,
                );
            }
        }
    }
}

#[inline(always)]
fn blend_color_rgba(destination: u32, rgba: [u8; 4], premultiplied: bool, opacity: u8) -> u32 {
    let alpha = (u16::from(rgba[3]) * u16::from(opacity) + 127) / 255;
    if alpha == 0 {
        return destination;
    }
    let inverse = 255 - alpha;
    let dst = [
        ((destination >> 16) & 0xff) as u16,
        ((destination >> 8) & 0xff) as u16,
        (destination & 0xff) as u16,
    ];
    let mut out = [0_u8; 3];
    for index in 0..3 {
        let mut source = u16::from(rgba[index]);
        if !premultiplied {
            source = (source * u16::from(rgba[3]) + 127) / 255;
        }
        source = (source * u16::from(opacity) + 127) / 255;
        let channel = source + (dst[index] * inverse + 127) / 255;
        out[index] = channel.min(255) as u8;
    }
    Rgb::new(out[0], out[1], out[2]).packed()
}

fn cell_is_selected(selection: Option<Selection>, row: usize, col: usize, cell: &Cell) -> bool {
    selection
        .map(|range| {
            range.contains(row, col)
                || (cell.display_width() > 1 && range.contains(row, col.saturating_add(1)))
        })
        .unwrap_or(false)
}

fn collect_shaped_run(
    line: &[Cell],
    limit: usize,
    row: usize,
    start_col: usize,
    style: Style,
    selected: bool,
    selection: Option<Selection>,
) -> Option<(usize, ShapedRunText)> {
    if start_col >= limit {
        return None;
    }
    let mut text = ShapedRunText::new();
    let mut col = start_col;
    let mut cell_count = 0_usize;

    while col < limit {
        let cell = line.get(col)?;
        if cell.wide_dummy
            || cell.style != style
            || cell_is_selected(selection, row, col, cell) != selected
            || classify_special_glyph(cell.ch).is_some()
            || is_grapheme_format_control(cell.ch)
            || cell.grapheme_tail().iter().any(|ch| is_grapheme_format_control(*ch))
        {
            break;
        }
        let additional_bytes = cell
            .ch
            .len_utf8()
            .saturating_add(cell.grapheme_tail().iter().map(|ch| ch.len_utf8()).sum::<usize>());
        if text.len().saturating_add(additional_bytes) > MAX_SHAPED_RUN_BYTES {
            break;
        }
        if !text.push_char(cell.ch)
            || !cell.grapheme_tail().iter().all(|ch| text.push_char(*ch))
        {
            break;
        }
        cell_count = cell_count.saturating_add(1);
        col = col.saturating_add(cell.display_width().clamp(1, 2));
    }
    (cell_count >= 2 && text.as_str().chars().count() >= 2).then_some((col, text))
}

fn is_grapheme_format_control(ch: char) -> bool {
    matches!(ch as u32,
        0x200c..=0x200d |
        0xfe00..=0xfe0f |
        0xe0020..=0xe007f |
        0xe0100..=0xe01ef)
}

fn normalize_font_size(requested: f32) -> Option<f32> {
    if requested.is_finite() {
        Some(requested.round().clamp(config::MIN_FONT_SIZE, config::MAX_FONT_SIZE))
    } else {
        None
    }
}

fn load_fonts(
    paths: &[PathBuf],
    size: f32,
) -> Result<(Vec<FontFace>, usize, usize, usize), Box<dyn std::error::Error + Send + Sync>> {
    let mut fonts = Vec::with_capacity(paths.len().min(config::MAX_FONT_FACES));
    let mut total_bytes_read = 0_u64;

    for path in paths {
        if fonts.len() >= config::MAX_FONT_FACES {
            break;
        }
        let metadata = match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => continue,
        };
        let file_len = metadata.len();
        if file_len == 0 || file_len > config::MAX_FONT_BYTES {
            continue;
        }
        let remaining_budget = config::MAX_TOTAL_FONT_BYTES.saturating_sub(total_bytes_read);
        if remaining_budget == 0 {
            break;
        }
        if file_len > remaining_budget {
            continue;
        }
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if fonts.is_empty() => return Err(error.into()),
            Err(_) => continue,
        };
        let read_limit = file_len.min(config::MAX_FONT_BYTES).min(remaining_budget);
        let mut bytes = Vec::with_capacity(read_limit as usize);
        let read_result = file.take(read_limit).read_to_end(&mut bytes);
        total_bytes_read = total_bytes_read.saturating_add(bytes.len() as u64);
        if let Err(error) = read_result {
            if fonts.is_empty() {
                return Err(error.into());
            }
            continue;
        }
        if bytes.is_empty() {
            continue;
        }
        let data: Arc<[u8]> = Arc::from(bytes.into_boxed_slice());
        let font = match Font::from_bytes(Arc::clone(&data), FontSettings::default()) {
            Ok(font) => font,
            Err(_) if fonts.is_empty() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("primary font could not be parsed: {}", path.display()),
                ).into());
            }
            Err(_) => continue,
        };
        fonts.push(FontFace { path: path.clone(), font, data });
    }

    let Some(primary) = fonts.first() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No usable TrueType font could be loaded",
        ).into());
    };

    let metrics = primary.font.metrics('M', size);
    let advance_width = if metrics.advance_width.is_finite() {
        metrics.advance_width
    } else {
        8.0
    };
    let cell_width = advance_width.ceil().clamp(8.0, 64.0) as usize;

    let (ascent, descent) = primary
        .font
        .horizontal_line_metrics(size)
        .filter(|line| {
            line.ascent.is_finite()
                && line.descent.is_finite()
                && line.ascent > 0.0
                && line.descent <= 0.0
        })
        .map(|line| (line.ascent, line.descent))
        .unwrap_or((size * 0.8, -(size * 0.2)));

    let natural_height = (ascent - descent).max(1.0);
    let cell_height = (size * 1.38)
        .ceil()
        .max(natural_height.ceil())
        .clamp(16.0, 64.0) as usize;
    let baseline_offset = calculate_baseline_offset(cell_height, ascent, descent);

    Ok((fonts, cell_width, cell_height, baseline_offset))
}

fn find_fonts() -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    let explicit_primary = std::env::var_os("ST_RUST_FONT").map(PathBuf::from);
    if let Some(path) = explicit_primary.filter(|path| path.is_file()) {
        candidates.push(path);
    } else if let Some(path) = config::PRIMARY_FONT_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
    {
        candidates.push(path);
    }

    if let Some(paths) = std::env::var_os("ST_RUST_FALLBACK_FONTS") {
        candidates.extend(
            std::env::split_paths(&paths).take(config::MAX_DISCOVERED_FONT_CANDIDATES),
        );
    }

    let mut search_dirs: Vec<PathBuf> = config::FONT_SEARCH_DIRS
        .iter()
        .map(PathBuf::from)
        .collect();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        search_dirs.push(home.join(".local/share/fonts"));
        search_dirs.push(home.join(".fonts"));
    }

    candidates.extend(
        discover_nerd_fonts(&search_dirs)
            .into_iter()
            .take(config::MAX_AUTO_NERD_FONT_FACES),
    );
    candidates.extend(config::MONOSPACE_FALLBACK_CANDIDATES.iter().map(PathBuf::from));
    candidates.extend(config::SYMBOL_FONT_CANDIDATES.iter().map(PathBuf::from));

    let mut fonts = Vec::with_capacity(config::MAX_FONT_PATH_CANDIDATES);
    for path in candidates {
        if fonts.len() >= config::MAX_FONT_PATH_CANDIDATES {
            break;
        }
        let Ok(path) = path.canonicalize() else { continue; };
        if path.is_file() && !fonts.contains(&path) {
            fonts.push(path);
        }
    }
    fonts
}

fn discover_nerd_fonts(directories: &[PathBuf]) -> Vec<PathBuf> {
    let mut pending = VecDeque::new();
    let mut visited = Vec::new();

    for directory in directories {
        let Ok(path) = directory.canonicalize() else { continue; };
        if path.is_dir() && !visited.contains(&path) {
            visited.push(path.clone());
            pending.push_back((path, 0_usize));
        }
    }

    let mut scanned_entries = 0_usize;
    let mut found = Vec::new();

    while let Some((directory, depth)) = pending.pop_front() {
        let Ok(entries) = fs::read_dir(&directory) else { continue; };
        let mut children = Vec::new();
        for entry in entries {
            if scanned_entries >= config::MAX_FONT_DISCOVERY_ENTRIES {
                break;
            }
            scanned_entries = scanned_entries.saturating_add(1);
            let Ok(entry) = entry else { continue; };
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else { continue; };
            children.push((path, file_type));
        }
        children.sort_by_cached_key(|entry| entry.0.file_name().map(|name| name.to_os_string()));

        for (path, file_type) in children {
            if file_type.is_dir() {
                if depth < config::MAX_FONT_SEARCH_DEPTH {
                    if let Ok(canonical) = path.canonicalize() {
                        if canonical.is_dir() && !visited.contains(&canonical) {
                            visited.push(canonical.clone());
                            pending.push_back((canonical, depth.saturating_add(1)));
                        }
                    }
                }
            } else if (file_type.is_file() || (file_type.is_symlink() && path.is_file()))
                && is_nerd_or_powerline_font_path(&path)
            {
                found.push(path);
            }
        }
        if scanned_entries >= config::MAX_FONT_DISCOVERY_ENTRIES {
            break;
        }
    }
    found.sort_by_key(|path| font_path_preference(path));
    found.truncate(config::MAX_DISCOVERED_FONT_CANDIDATES);
    found
}

fn is_nerd_or_powerline_font_path(path: &std::path::Path) -> bool {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    if !extension.eq_ignore_ascii_case("ttf") && !extension.eq_ignore_ascii_case("otf") {
        return false;
    }
    let filename = path
        .file_name()
        .and_then(|filename| filename.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    filename.contains("nerd")
        || filename.contains("powerline")
        || (filename.contains("meslo") && filename.contains("nf"))
}

fn font_path_preference(path: &std::path::Path) -> (u8, u8, u8, String) {
    let filename = path
        .file_name()
        .and_then(|filename| filename.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is_nerd_font = filename.contains("nerd")
        || (filename.contains("meslo") && filename.contains("nf"));
    let family_rank = if is_nerd_font { 0 } else { 1 };
    let mono_variant = filename.contains("nerdfontmono")
        || filename.contains("nerd-font-mono")
        || (filename.contains("meslo") && filename.contains("nf"));
    let width_rank = if mono_variant { 0 } else { 1 };
    let style_rank = if filename.contains("regular") || filename.contains("medium") {
        0
    } else if filename.contains("bold") || filename.contains("italic") {
        2
    } else {
        1
    };
    (family_rank, width_rank, style_rank, filename)
}

const NORTH: u8 = 0b0001;
const EAST: u8 = 0b0010;
const SOUTH: u8 = 0b0100;
const WEST: u8 = 0b1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoxStroke {
    Light,
    Heavy,
    Double,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpecialGlyph {
    Box { connections: u8, stroke: BoxStroke },
    UpperHalf,
    UpperEighth,
    LowerEighths(u8),
    LeftEighths(u8),
    RightHalf,
    RightEighth,
    Shade(u8),
    Quadrants(u8),
    Diagonal { rising: bool },
    PowerlineBranch,
    PowerlineRight { filled: bool },
    PowerlineLeft { filled: bool },
    Braille(u8),
}

fn classify_special_glyph(ch: char) -> Option<SpecialGlyph> {
    let light = match ch {
        '─' => Some(EAST | WEST),
        '│' => Some(NORTH | SOUTH),
        '┌' => Some(SOUTH | EAST),
        '┐' => Some(SOUTH | WEST),
        '└' => Some(NORTH | EAST),
        '┘' => Some(NORTH | WEST),
        '├' => Some(NORTH | EAST | SOUTH),
        '┤' => Some(NORTH | SOUTH | WEST),
        '┬' => Some(EAST | SOUTH | WEST),
        '┴' => Some(NORTH | EAST | WEST),
        '┼' => Some(NORTH | EAST | SOUTH | WEST),
        _ => None,
    };
    if let Some(connections) = light {
        return Some(SpecialGlyph::Box { connections, stroke: BoxStroke::Light });
    }

    let heavy = match ch {
        '━' => Some(EAST | WEST),
        '┃' => Some(NORTH | SOUTH),
        '┏' => Some(SOUTH | EAST),
        '┓' => Some(SOUTH | WEST),
        '┗' => Some(NORTH | EAST),
        '┛' => Some(NORTH | WEST),
        '┣' => Some(NORTH | EAST | SOUTH),
        '┫' => Some(NORTH | SOUTH | WEST),
        '┳' => Some(EAST | SOUTH | WEST),
        '┻' => Some(NORTH | EAST | WEST),
        '╋' => Some(NORTH | EAST | SOUTH | WEST),
        _ => None,
    };
    if let Some(connections) = heavy {
        return Some(SpecialGlyph::Box { connections, stroke: BoxStroke::Heavy });
    }

    let double = match ch {
        '═' => Some(EAST | WEST),
        '║' => Some(NORTH | SOUTH),
        '╔' => Some(SOUTH | EAST),
        '╗' => Some(SOUTH | WEST),
        '╚' => Some(NORTH | EAST),
        '╝' => Some(NORTH | WEST),
        '╠' => Some(NORTH | EAST | SOUTH),
        '╣' => Some(NORTH | SOUTH | WEST),
        '╦' => Some(EAST | SOUTH | WEST),
        '╩' => Some(NORTH | EAST | WEST),
        '╬' => Some(NORTH | EAST | SOUTH | WEST),
        _ => None,
    };
    if let Some(connections) = double {
        return Some(SpecialGlyph::Box { connections, stroke: BoxStroke::Double });
    }

    match ch {
        '\u{2800}'..='\u{28ff}' => Some(SpecialGlyph::Braille((ch as u32 - 0x2800) as u8)),
        '▀' => Some(SpecialGlyph::UpperHalf),
        '▁' => Some(SpecialGlyph::LowerEighths(1)),
        '▂' => Some(SpecialGlyph::LowerEighths(2)),
        '▃' => Some(SpecialGlyph::LowerEighths(3)),
        '▄' => Some(SpecialGlyph::LowerEighths(4)),
        '▅' => Some(SpecialGlyph::LowerEighths(5)),
        '▆' => Some(SpecialGlyph::LowerEighths(6)),
        '▇' => Some(SpecialGlyph::LowerEighths(7)),
        '█' => Some(SpecialGlyph::LowerEighths(8)),
        '▉' => Some(SpecialGlyph::LeftEighths(7)),
        '▊' => Some(SpecialGlyph::LeftEighths(6)),
        '▋' => Some(SpecialGlyph::LeftEighths(5)),
        '▌' => Some(SpecialGlyph::LeftEighths(4)),
        '▍' => Some(SpecialGlyph::LeftEighths(3)),
        '▎' => Some(SpecialGlyph::LeftEighths(2)),
        '▏' => Some(SpecialGlyph::LeftEighths(1)),
        '▐' => Some(SpecialGlyph::RightHalf),
        '░' => Some(SpecialGlyph::Shade(1)),
        '▒' => Some(SpecialGlyph::Shade(2)),
        '▓' => Some(SpecialGlyph::Shade(3)),
        '▔' => Some(SpecialGlyph::UpperEighth),
        '▕' => Some(SpecialGlyph::RightEighth),
        '▖' => Some(SpecialGlyph::Quadrants(0b0100)),
        '▗' => Some(SpecialGlyph::Quadrants(0b1000)),
        '▘' => Some(SpecialGlyph::Quadrants(0b0001)),
        '▙' => Some(SpecialGlyph::Quadrants(0b1101)),
        '▚' => Some(SpecialGlyph::Quadrants(0b1001)),
        '▛' => Some(SpecialGlyph::Quadrants(0b0111)),
        '▜' => Some(SpecialGlyph::Quadrants(0b1011)),
        '▝' => Some(SpecialGlyph::Quadrants(0b0010)),
        '▞' => Some(SpecialGlyph::Quadrants(0b0110)),
        '▟' => Some(SpecialGlyph::Quadrants(0b1110)),
        '╱' => Some(SpecialGlyph::Diagonal { rising: true }),
        '╲' => Some(SpecialGlyph::Diagonal { rising: false }),
        '╳' => Some(SpecialGlyph::Diagonal { rising: true }),
        '\u{e0a0}' => Some(SpecialGlyph::PowerlineBranch),
        '\u{e0b0}' => Some(SpecialGlyph::PowerlineRight { filled: true }),
        '\u{e0b1}' => Some(SpecialGlyph::PowerlineRight { filled: false }),
        '\u{e0b2}' => Some(SpecialGlyph::PowerlineLeft { filled: true }),
        '\u{e0b3}' => Some(SpecialGlyph::PowerlineLeft { filled: false }),
        _ => None,
    }
}

fn render_special_glyph(
    ch: char,
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    color: Rgb,
) -> bool {
    let Some(shape) = classify_special_glyph(ch) else { return false; };
    let GlyphBounds { x, y, width: cell_width, height: cell_height } = bounds;
    if width == 0 || height == 0 || cell_width == 0 || cell_height == 0 { return true; }

    match shape {
        SpecialGlyph::Box { connections, stroke } => {
            let thickness = match stroke {
                BoxStroke::Light => 1,
                BoxStroke::Heavy => (cell_width / 5).clamp(2, 3),
                BoxStroke::Double => 1,
            };
            let offset = if stroke == BoxStroke::Double { 2_isize } else { 0_isize };
            let center_x = x.saturating_add(cell_width / 2);
            let center_y = y.saturating_add(cell_height / 2);

            for direction in [NORTH, EAST, SOUTH, WEST] {
                if connections & direction == 0 { continue; }
                let offsets = if stroke == BoxStroke::Double { [-offset, offset] } else { [0, 0] };
                let offset_count = if stroke == BoxStroke::Double { 2 } else { 1 };

                for &parallel in offsets.iter().take(offset_count) {
                    if direction == NORTH || direction == SOUTH {
                        let stroke_x = center_x.saturating_add_signed(parallel).saturating_sub(thickness / 2);
                        let (stroke_y, stroke_h) = if direction == NORTH {
                            (y, center_y.saturating_sub(y).saturating_add(thickness / 2))
                        } else {
                            (center_y, y.saturating_add(cell_height).saturating_sub(center_y))
                        };
                        draw_rect(pixels, width, height, stroke_x, stroke_y, thickness, stroke_h, color);
                    } else {
                        let stroke_y = center_y.saturating_add_signed(parallel).saturating_sub(thickness / 2);
                        let (stroke_x, stroke_w) = if direction == WEST {
                            (x, center_x.saturating_sub(x).saturating_add(thickness / 2))
                        } else {
                            (center_x, x.saturating_add(cell_width).saturating_sub(center_x))
                        };
                        draw_rect(pixels, width, height, stroke_x, stroke_y, stroke_w, thickness, color);
                    }
                }
            }
        }
        SpecialGlyph::UpperHalf => draw_rect(pixels, width, height, x, y, cell_width, cell_height / 2, color),
        SpecialGlyph::UpperEighth => {
            let block_height = cell_height.div_ceil(8).max(1);
            draw_rect(pixels, width, height, x, y, cell_width, block_height, color);
        }
        SpecialGlyph::LowerEighths(eighths) => {
            let block_height = cell_height.saturating_mul(usize::from(eighths)).div_ceil(8);
            draw_rect(pixels, width, height, x, y.saturating_add(cell_height.saturating_sub(block_height)), cell_width, block_height, color);
        }
        SpecialGlyph::LeftEighths(eighths) => {
            let block_width = cell_width.saturating_mul(usize::from(eighths)).div_ceil(8);
            draw_rect(pixels, width, height, x, y, block_width, cell_height, color);
        }
        SpecialGlyph::RightHalf => draw_rect(pixels, width, height, x.saturating_add(cell_width / 2), y, cell_width - cell_width / 2, cell_height, color),
        SpecialGlyph::RightEighth => {
            let block_width = cell_width.div_ceil(8).max(1);
            draw_rect(pixels, width, height, x.saturating_add(cell_width.saturating_sub(block_width)), y, block_width, cell_height, color);
        }
        SpecialGlyph::Shade(level) => {
            let threshold = match level { 1 => 64, 2 => 128, _ => 192 };
            let right = x.saturating_add(cell_width).min(width);
            let bottom = y.saturating_add(cell_height).min(height);
            let packed = color.packed();
            for py in y.min(height)..bottom {
                let Some(row_start) = py.checked_mul(width) else { continue; };
                for px in x.min(width)..right {
                    let pattern = (px.saturating_mul(3).saturating_add(py.saturating_mul(5)) % 256) as u8;
                    if pattern < threshold {
                        if let Some(index) = row_start.checked_add(px) {
                            if let Some(pixel) = pixels.get_mut(index) {
                                *pixel = packed;
                            }
                        }
                    }
                }
            }
        }
        SpecialGlyph::Quadrants(mask) => {
            let left_width = cell_width.div_ceil(2);
            let right_width = cell_width.saturating_sub(left_width);
            let top_height = cell_height.div_ceil(2);
            let bottom_height = cell_height.saturating_sub(top_height);
            if mask & 0b0001 != 0 { draw_rect(pixels, width, height, x, y, left_width, top_height, color); }
            if mask & 0b0010 != 0 { draw_rect(pixels, width, height, x.saturating_add(left_width), y, right_width, top_height, color); }
            if mask & 0b0100 != 0 { draw_rect(pixels, width, height, x, y.saturating_add(top_height), left_width, bottom_height, color); }
            if mask & 0b1000 != 0 { draw_rect(pixels, width, height, x.saturating_add(left_width), y.saturating_add(top_height), right_width, bottom_height, color); }
        }
        SpecialGlyph::Diagonal { rising } => {
            draw_diagonal(pixels, width, height, bounds, color, rising);
            if ch == '╳' {
                draw_diagonal(pixels, width, height, bounds, color, false);
            }
        }
        SpecialGlyph::PowerlineBranch => {
            draw_powerline_branch(pixels, width, height, bounds, color);
        }
        SpecialGlyph::PowerlineRight { filled } => {
            draw_powerline(pixels, width, height, bounds, color, true, filled);
        }
        SpecialGlyph::PowerlineLeft { filled } => {
            draw_powerline(pixels, width, height, bounds, color, false, filled);
        }
        SpecialGlyph::Braille(mask) => {
            draw_braille(pixels, width, height, bounds, color, mask);
        }
    }
    true
}

fn draw_braille(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    color: Rgb,
    mask: u8,
) {
    let GlyphBounds { x, y, width: cell_width, height: cell_height } = bounds;
    if mask == 0 || cell_width == 0 || cell_height == 0 { return; }

    const DOTS: [(usize, usize); 8] = [
        (0, 0), (0, 1), (0, 2), (1, 0),
        (1, 1), (1, 2), (0, 3), (1, 3),
    ];

    let dot_width = (cell_width / 4).clamp(1, 2);
    let dot_height = (cell_height / 8).clamp(1, 2);

    for (bit, (column, row)) in DOTS.into_iter().enumerate() {
        if mask & (1_u8 << bit) == 0 { continue; }
        let center_x = x.saturating_add(cell_width.saturating_mul(column * 2 + 1) / 4);
        let center_y = y.saturating_add(cell_height.saturating_mul(row * 2 + 1) / 8);
        draw_rect(
            pixels,
            width,
            height,
            center_x.saturating_sub(dot_width / 2),
            center_y.saturating_sub(dot_height / 2),
            dot_width,
            dot_height,
            color,
        );
    }
}

fn draw_diagonal(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    color: Rgb,
    rising: bool,
) {
    let GlyphBounds { x, y, width: cell_width, height: cell_height } = bounds;
    let steps = cell_width.max(cell_height).max(1);
    for step in 0..steps {
        let px = x.saturating_add(cell_width.saturating_mul(step) / steps);
        let vertical = cell_height.saturating_mul(step) / steps;
        let py = if rising {
            y.saturating_add(cell_height.saturating_sub(1).saturating_sub(vertical))
        } else {
            y.saturating_add(vertical)
        };
        draw_rect(pixels, width, height, px, py, 1, 1, color);
    }
}

fn draw_powerline_branch(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    color: Rgb,
) {
    let GlyphBounds { x, y, width: cell_width, height: cell_height } = bounds;
    if cell_width < 3 || cell_height < 5 {
        return;
    }
    let center_x = x.saturating_add(cell_width / 2);
    let top_y = y.saturating_add(cell_height / 4);
    let middle_y = y.saturating_add(cell_height / 2);
    let bottom_y = y.saturating_add(cell_height.saturating_mul(3) / 4);
    let left_x = x.saturating_add(cell_width / 3);
    let node_radius = (cell_width.min(cell_height) / 10).clamp(1, 2);

    draw_rect(
        pixels,
        width,
        height,
        center_x,
        top_y,
        1,
        bottom_y.saturating_sub(top_y).saturating_add(1),
        color,
    );
    draw_rect(
        pixels,
        width,
        height,
        left_x,
        middle_y,
        center_x.saturating_sub(left_x).saturating_add(1),
        1,
        color,
    );
    for (node_x, node_y) in [(center_x, top_y), (left_x, middle_y), (center_x, bottom_y)] {
        let diameter = node_radius.saturating_mul(2).saturating_add(1);
        let node_left = node_x.saturating_sub(node_radius);
        let node_top = node_y.saturating_sub(node_radius);
        for offset_y in 0..diameter {
            for offset_x in 0..diameter {
                let dx = offset_x as isize - node_radius as isize;
                let dy = offset_y as isize - node_radius as isize;
                if dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
                    <= (node_radius as isize).saturating_mul(node_radius as isize)
                {
                    draw_rect(
                        pixels,
                        width,
                        height,
                        node_left.saturating_add(offset_x),
                        node_top.saturating_add(offset_y),
                        1,
                        1,
                        color,
                    );
                }
            }
        }
    }
}

fn draw_powerline(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    color: Rgb,
    points_right: bool,
    filled: bool,
) {
    let GlyphBounds { x, y, width: cell_width, height: cell_height } = bounds;
    if cell_width == 0 || cell_height == 0 { return; }
    let middle = cell_height / 2;

    if filled {
        for row in 0..cell_height {
            let distance = row.abs_diff(middle);
            let row_width = cell_width.saturating_mul(cell_height.saturating_sub(distance.saturating_mul(2))) / cell_height;
            let row_width = row_width.clamp(1, cell_width);
            let row_x = if points_right { x } else { x.saturating_add(cell_width.saturating_sub(row_width)) };
            draw_rect(pixels, width, height, row_x, y.saturating_add(row), row_width, 1, color);
        }
    } else {
        let steps = cell_height.max(cell_width).max(1);
        for step in 0..steps {
            let horizontal = cell_width.saturating_mul(step) / steps;
            let px = if points_right { x.saturating_add(horizontal) } else { x.saturating_add(cell_width.saturating_sub(1).saturating_sub(horizontal)) };
            let vertical = cell_height.saturating_mul(step) / steps;
            draw_rect(pixels, width, height, px, y.saturating_add(vertical), 1, 1, color);
            draw_rect(pixels, width, height, px, y.saturating_add(cell_height.saturating_sub(1).saturating_sub(vertical)), 1, 1, color);
        }
    }
}

fn draw_underline(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    bounds: GlyphBounds,
    color: Rgb,
    style: UnderlineStyle,
) {
    let GlyphBounds { x, y, width: span, height: cell_height } = bounds;
    let base_y = y.saturating_add(cell_height.saturating_sub(2));
    match style {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => draw_rect(pixels, width, height, x, base_y, span, 1, color),
        UnderlineStyle::Double => {
            draw_rect(pixels, width, height, x, base_y, span, 1, color);
            draw_rect(
                pixels,
                width,
                height,
                x,
                y.saturating_add(cell_height.saturating_sub(5)),
                span,
                1,
                color,
            );
        }
        UnderlineStyle::Curly => {
            let lower = base_y;
            let upper = y.saturating_add(cell_height.saturating_sub(4));
            for offset in 0..span {
                let py = if offset % 4 < 2 { lower } else { upper };
                draw_rect(pixels, width, height, x.saturating_add(offset), py, 1, 1, color);
            }
        }
        UnderlineStyle::Dotted => {
            for offset in (0..span).step_by(2) {
                draw_rect(pixels, width, height, x.saturating_add(offset), base_y, 1, 1, color);
            }
        }
        UnderlineStyle::Dashed => {
            for offset in (0..span).step_by(5) {
                draw_rect(
                    pixels,
                    width,
                    height,
                    x.saturating_add(offset),
                    base_y,
                    3.min(span.saturating_sub(offset)),
                    1,
                    color,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn draw_rect(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    rect_width: usize,
    rect_height: usize,
    color: Rgb,
) {
    if width == 0 || height == 0 || rect_width == 0 || rect_height == 0 { return; }
    let right = x.saturating_add(rect_width).min(width);
    let bottom = y.saturating_add(rect_height).min(height);
    if x >= right || y >= bottom { return; }
    let packed = color.packed();
    for py in y..bottom {
        let Some(row_start) = py.checked_mul(width) else { continue; };
        let Some(start) = row_start.checked_add(x) else { continue; };
        let Some(end) = row_start.checked_add(right) else { continue; };
        if let Some(row) = pixels.get_mut(start..end) { row.fill(packed); }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cursor_block(
    pixels: &mut [u32], width: usize, height: usize,
    x: usize, y: usize, rect_width: usize, rect_height: usize, color: Rgb,
) {
    if width == 0 || height == 0 { return; }
    let right = x.saturating_add(rect_width).min(width);
    let bottom = y.saturating_add(rect_height).min(height);
    if x >= right || y >= bottom { return; }
    for py in y..bottom {
        for px in x..right {
            let Some(index) = py.checked_mul(width).and_then(|row| row.checked_add(px)) else { continue; };
            if let Some(pixel) = pixels.get_mut(index) {
                *pixel = blend(*pixel, color, 112);
            }
        }
    }
}

fn calculate_baseline_offset(cell_height: usize, ascent: f32, descent: f32) -> usize {
    if cell_height == 0
        || !ascent.is_finite()
        || !descent.is_finite()
        || ascent <= 0.0
        || descent > 0.0
    {
        return 0;
    }
    let line_height = ascent - descent;
    if !line_height.is_finite() || line_height <= 0.0 {
        return 0;
    }
    let cell_height_f32 = cell_height as f32;
    let leading = (cell_height_f32 - line_height).max(0.0);
    (leading.mul_add(0.5, ascent))
        .round()
        .clamp(0.0, cell_height_f32) as usize
}

fn shaped_glyph_origin(
    bounds: GlyphBounds,
    baseline: f32,
    scale: f32,
    x_scale: f32,
    pen_x: f32,
    position: ShapedGlyph,
    glyph: &GlyphBitmap,
) -> Option<(isize, isize)> {
    if !baseline.is_finite()
        || !scale.is_finite()
        || scale <= 0.0
        || !x_scale.is_finite()
        || x_scale <= 0.0
        || !pen_x.is_finite()
    {
        return None;
    }
    let x = bounds.x as f32
        + pen_x
        + (position.x_offset as f32 * scale + glyph.xmin as f32) * x_scale;
    let y = baseline
        - position.y_offset as f32 * scale
        - glyph.ymin as f32
        - glyph.height as f32;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x.round() as isize, y.round() as isize))
}

fn glyph_origin_x(cell_x: usize, span: usize, glyph: &GlyphBitmap) -> isize {
    let advance = if glyph.advance_width.is_finite() {
        glyph.advance_width.max(0.0).min(span as f32).round() as usize
    } else {
        glyph.width.min(span)
    };
    let centered = span.saturating_sub(advance) / 2;
    isize::try_from(cell_x)
        .unwrap_or(isize::MAX)
        .saturating_add(isize::try_from(centered).unwrap_or(isize::MAX))
        .saturating_add(glyph.xmin as isize)
}

fn cjk_cell_x_scale(span: usize, advance_width: f32) -> f32 {
    if span == 0 || !advance_width.is_finite() || advance_width <= 0.0 {
        return 1.0;
    }
    (span as f32 / advance_width).clamp(0.5, 2.0)
}

fn glyph_origin_x_scaled(
    cell_x: usize,
    span: usize,
    glyph: &GlyphBitmap,
    x_scale: f32,
) -> isize {
    if !x_scale.is_finite() || x_scale <= 0.0 {
        return glyph_origin_x(cell_x, span, glyph);
    }
    let advance = (glyph.advance_width.max(0.0) * x_scale)
        .clamp(0.0, span as f32);
    let centered = ((span as f32 - advance) / 2.0).round() as isize;
    let bearing = (glyph.xmin as f32 * x_scale).round() as isize;
    isize::try_from(cell_x)
        .unwrap_or(isize::MAX)
        .saturating_add(centered)
        .saturating_add(bearing)
}

fn glyph_origin_y(cell_y: usize, baseline_offset: usize, glyph: &GlyphBitmap) -> isize {
    isize::try_from(cell_y)
        .unwrap_or(isize::MAX)
        .saturating_add(isize::try_from(baseline_offset).unwrap_or(isize::MAX))
        .saturating_sub(glyph.ymin as isize)
        .saturating_sub(isize::try_from(glyph.height).unwrap_or(isize::MAX))
}

// CRITICAL FIX: Changed from u16 to u32 arithmetic.
// The old code: dst as u16 * inverse + src as u16 * alpha
// could reach 255*255 + 255*255 = 130,050 which overflows u16::MAX (65,535).
// This caused corrupted pixel colors on every anti-aliased glyph draw.
#[inline(always)]
fn blend(destination: u32, source: Rgb, alpha: u8) -> u32 {
    let inverse = 255_u32 - alpha as u32;
    let alpha = alpha as u32;
    let mix = |dst: u8, src: u8| -> u8 {
        ((dst as u32 * inverse + src as u32 * alpha) / 255) as u8
    };
    let dr = ((destination >> 16) & 0xff) as u8;
    let dg = ((destination >> 8) & 0xff) as u8;
    let db = (destination & 0xff) as u8;
    Rgb::new(mix(dr, source.r), mix(dg, source.g), mix(db, source.b)).packed()
}

fn draw_bitmap(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    x: isize,
    y: isize,
    glyph: &GlyphBitmap,
    style: GlyphDrawStyle,
) {
    if width == 0 || height == 0 { return; }
    let base = style.color;
    let clip_left = style.clip_left.min(width);
    let clip_right = style.clip_right.min(width);
    let clip_top = style.clip_top.min(height);
    let clip_bottom = style.clip_bottom.min(height);
    if clip_left >= clip_right || clip_top >= clip_bottom { return; }

    for gy in 0..glyph.height {
        let py = y.saturating_add(isize::try_from(gy).unwrap_or(isize::MAX));
        if py < 0 { continue; }
        let Ok(py) = usize::try_from(py) else { continue; };
        if py >= clip_bottom { break; }
        if py < clip_top { continue; }

        let slant = if style.italic {
            glyph.height.saturating_sub(1).saturating_sub(gy) / 4
        } else {
            0
        };

        for gx in 0..glyph.width {
            let px = x
                .saturating_add(isize::try_from(slant).unwrap_or(isize::MAX))
                .saturating_add(isize::try_from(gx).unwrap_or(isize::MAX));
            if px < 0 { continue; }
            let Ok(px) = usize::try_from(px) else { continue; };
            if px >= clip_right { break; }
            if px < clip_left { continue; }

            let Some(&coverage) = glyph.bitmap.get(gy.saturating_mul(glyph.width).saturating_add(gx)) else { continue; };
            if coverage == 0 { continue; }

            let Some(index) = py.checked_mul(width).and_then(|row| row.checked_add(px)) else { continue; };
            if let Some(pixel) = pixels.get_mut(index) {
                *pixel = blend(*pixel, base, coverage);
            }
        }
    }
}

fn draw_bitmap_scaled_x(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    x: isize,
    y: isize,
    glyph: &GlyphBitmap,
    scaled_style: ScaledGlyphDrawStyle,
) {
    let ScaledGlyphDrawStyle { draw: style, x_scale } = scaled_style;
    if !x_scale.is_finite() || x_scale <= 0.0 {
        return;
    }
    let x_scale = x_scale.clamp(0.5, 2.0);
    if (x_scale - 1.0).abs() <= f32::EPSILON {
        draw_bitmap(pixels, width, height, x, y, glyph, style);
        return;
    }
    if width == 0 || height == 0 || glyph.width == 0 || glyph.height == 0 {
        return;
    }
    let scaled_width_f = glyph.width as f32 * x_scale;
    if !scaled_width_f.is_finite() || scaled_width_f <= 0.0 {
        return;
    }
    let scaled_width = scaled_width_f.ceil().min(usize::MAX as f32) as usize;
    let clip_left = style.clip_left.min(width);
    let clip_right = style.clip_right.min(width);
    let clip_top = style.clip_top.min(height);
    let clip_bottom = style.clip_bottom.min(height);
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }

    for source_y in 0..glyph.height {
        let py = y.saturating_add(isize::try_from(source_y).unwrap_or(isize::MAX));
        if py < 0 {
            continue;
        }
        let Ok(py) = usize::try_from(py) else { continue; };
        if py >= clip_bottom {
            break;
        }
        if py < clip_top {
            continue;
        }

        let slant = if style.italic {
            ((glyph.height.saturating_sub(1).saturating_sub(source_y) / 4) as f32 * x_scale)
                .round()
                .clamp(0.0, isize::MAX as f32) as isize
        } else {
            0
        };

        for dest_x in 0..scaled_width {
            let px = x
                .saturating_add(slant)
                .saturating_add(isize::try_from(dest_x).unwrap_or(isize::MAX));
            if px < 0 {
                continue;
            }
            let Ok(px) = usize::try_from(px) else { continue; };
            if px >= clip_right {
                break;
            }
            if px < clip_left {
                continue;
            }

            let source_x = ((dest_x as f32) / x_scale)
                .floor()
                .clamp(0.0, glyph.width.saturating_sub(1) as f32) as usize;
            let Some(&coverage) = glyph
                .bitmap
                .get(source_y.saturating_mul(glyph.width).saturating_add(source_x))
            else {
                continue;
            };
            if coverage == 0 {
                continue;
            }

            let Some(index) = py.checked_mul(width).and_then(|row| row.checked_add(px)) else {
                continue;
            };
            if let Some(pixel) = pixels.get_mut(index) {
                *pixel = blend(*pixel, style.color, coverage);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_cache_fifo_eviction_removes_one_old_entry_not_the_whole_cache() {
        let Ok(mut renderer) = Renderer::new() else { return; };
        for index in 0..MAX_GLYPH_CACHE_ENTRIES {
            let ch = char::from_u32(0x1000 + index as u32).expect("valid test scalar");
            let key = GlyphCacheKey::Scalar(ch);
            renderer.glyph_cache.insert(key, GlyphBitmap {
                xmin: 0,
                ymin: 0,
                advance_width: 1.0,
                width: 1,
                height: 1,
                bitmap: vec![255],
            });
            renderer.glyph_cache_order.push_back(key);
            renderer.glyph_cache_bytes = renderer.glyph_cache_bytes.saturating_add(1);
        }
        let oldest = GlyphCacheKey::Scalar(char::from_u32(0x1000).unwrap());
        let newest = GlyphCacheKey::Scalar(
            char::from_u32(0x1000 + (MAX_GLYPH_CACHE_ENTRIES - 1) as u32).unwrap(),
        );
        renderer.make_glyph_cache_room(1);
        assert!(!renderer.glyph_cache.contains_key(&oldest));
        assert!(renderer.glyph_cache.contains_key(&newest));
        assert_eq!(renderer.glyph_cache.len(), MAX_GLYPH_CACHE_ENTRIES - 1);
        assert_eq!(renderer.glyph_cache_bytes, MAX_GLYPH_CACHE_ENTRIES - 1);
    }

    #[test]
    fn shaped_cache_fifo_eviction_preserves_recent_insertions() {
        let Ok(mut renderer) = Renderer::new() else { return; };
        for index in 0..MAX_SHAPED_CACHE_ENTRIES {
            let key = format!("cache-entry-{index}");
            renderer.shaped_cache.insert(key.clone(), None);
            renderer.shaped_cache_order.push_back((false, key));
        }
        renderer.make_shaped_cache_room();
        assert!(!renderer.shaped_cache.contains_key("cache-entry-0"));
        assert!(renderer.shaped_cache.contains_key("cache-entry-511"));
        assert_eq!(renderer.shaped_cache.len(), MAX_SHAPED_CACHE_ENTRIES - 1);
    }

    #[test]
    fn bounded_fontdue_glyph_keeps_valid_raster_dimensions() {
        let paths = find_fonts();
        if paths.is_empty() {
            return;
        }
        let Ok((fonts, _, _, _)) = load_fonts(&paths, config::FONT_SIZE) else {
            return;
        };
        let (metrics, bitmap) = fonts[0].font.rasterize('M', config::FONT_SIZE);
        let expected_len = metrics.width.saturating_mul(metrics.height);
        let glyph = bounded_fontdue_glyph(metrics, bitmap);
        assert!(glyph.width > 0 && glyph.height > 0);
        assert_eq!(glyph.bitmap.len(), expected_len);
    }

    #[test]
    fn bounded_fontdue_glyph_rejects_oversized_raster_dimensions() {
        let paths = find_fonts();
        if paths.is_empty() {
            return;
        }
        let Ok((fonts, _, _, _)) = load_fonts(&paths, config::FONT_SIZE) else {
            return;
        };
        let (mut metrics, bitmap) = fonts[0].font.rasterize('M', config::FONT_SIZE);
        metrics.width = MAX_GLYPH_BITMAP_DIMENSION + 1;
        let glyph = bounded_fontdue_glyph(metrics, bitmap);
        assert_eq!(glyph.width, 0);
        assert_eq!(glyph.height, 0);
        assert!(glyph.bitmap.is_empty());
    }

    #[test]
    fn glyph_cache_bitmap_budget_is_bounded() {
        assert_eq!(MAX_GLYPH_CACHE_ENTRIES, 4_096);
        assert_eq!(MAX_GLYPH_CACHE_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_GLYPH_BITMAP_DIMENSION, 128);
        assert!(MAX_GLYPH_CACHE_BYTES >= MAX_GLYPH_BITMAP_DIMENSION * MAX_GLYPH_BITMAP_DIMENSION);
    }

    #[test]
    fn cjk_region_names_select_expected_noto_collection_faces() {
        assert_eq!(cjk_collection_index_from_region("jp"), Some(0));
        assert_eq!(cjk_collection_index_from_region("kr"), Some(1));
        assert_eq!(cjk_collection_index_from_region("sc"), Some(2));
        assert_eq!(cjk_collection_index_from_region("tc"), Some(3));
        assert_eq!(cjk_collection_index_from_region("hk"), Some(4));
        assert_eq!(cjk_collection_index_from_region("unknown"), None);
    }

    #[test]
    fn cjk_locale_mapping_handles_language_and_region_tags() {
        assert_eq!(cjk_collection_index_for_locale("ja_JP.UTF-8"), 0);
        assert_eq!(cjk_collection_index_for_locale("ko-KR"), 1);
        assert_eq!(cjk_collection_index_for_locale("zh_CN.UTF-8"), 2);
        assert_eq!(cjk_collection_index_for_locale("zh_TW.UTF-8"), 3);
        assert_eq!(cjk_collection_index_for_locale("zh_HK.UTF-8"), 4);
        assert_eq!(cjk_collection_index_for_locale("en_US.UTF-8"), 2);
    }

    #[test]
    fn cjk_font_advance_is_scaled_to_the_terminal_cell_span() {
        assert!((cjk_cell_x_scale(18, 14.0) - (18.0 / 14.0)).abs() < 0.001);
        assert_eq!(cjk_cell_x_scale(18, 0.0), 1.0);
        assert_eq!(cjk_cell_x_scale(18, f32::NAN), 1.0);
        assert_eq!(cjk_cell_x_scale(18, 100.0), 0.5);
        assert_eq!(cjk_cell_x_scale(18, 1.0), 2.0);
    }

    #[test]
    fn scaled_cjk_glyph_origin_scales_the_side_bearing() {
        let glyph = GlyphBitmap {
            xmin: 1,
            ymin: 0,
            advance_width: 14.0,
            width: 12,
            height: 12,
            bitmap: vec![255; 144],
        };
        assert_eq!(glyph_origin_x_scaled(10, 18, &glyph, 1.25), 11);
    }

    #[test]
    fn cjk_scalar_classifier_covers_han_kana_hangul_and_compatibility_forms() {
        for ch in ['漢', 'あ', 'カ', '한', 'ㄱ', '，', 'Ａ', '𠀀', '𪛖', '𱍐'] {
            assert!(is_cjk_scalar(ch), "{ch:?} should use the CJK fallback");
        }
    for ch in ['A', 'é', '🙂', '\u{e0b0}'] {
        assert!(!is_cjk_scalar(ch), "{ch:?} should not use the CJK fallback");
        }
    }

    #[test]
    fn arch_noto_cjk_font_path_is_a_default_candidate() {
        assert!(config::CJK_FONT_CANDIDATES.iter().any(|path| {
            path == &"/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc"
        }));
        assert!(config::MAX_CJK_FONT_BYTES >= 32 * 1024 * 1024);
        assert!(config::SOURCE_HAN_CJK_FONT_CANDIDATES[2]
            .iter()
            .any(|path| path.ends_with("SourceHanSansCN-Regular.otf")));
        assert!(config::CJK_FONT_CANDIDATES
            .iter()
            .any(|path| path.ends_with("wqy-microhei.ttc")));
    }

    #[test]
    fn cjk_font_rasterizes_a_han_glyph_when_optional_font_is_installed() {
        let paths = find_cjk_font_paths(2);
        if paths.is_empty() {
            return;
        }
        let Some(cjk) = load_cjk_font(&paths, 2) else {
            panic!("an installed Noto CJK font should load a supported collection face");
        };
        let (glyph_id, advance_width) = {
            let face = rustybuzz::Face::from_slice(
                cjk.data.as_ref(),
                cjk.collection_index,
            ).expect("validated CJK face should remain parseable");
            let glyph_id = face.glyph_index('漢').expect("CJK font should contain Han glyph");
            let advance = face.glyph_hor_advance(glyph_id).unwrap_or(cjk.units_per_em);
            (glyph_id.0, f32::from(advance) * 14.0 / f32::from(cjk.units_per_em))
        };
        let mut context = ScaleContext::new();
        let mut scaler = context.builder(cjk.font_ref()).size(14.0).hint(true).build();
        let image = SwashRender::new(&[SwashSource::Outline])
            .render(&mut scaler, glyph_id)
            .expect("CJK outline should rasterize");
        assert_eq!(image.content, SwashContent::Mask);
        assert!(image.placement.width > 0 && image.placement.height > 0);
        assert!(advance_width.is_finite() && advance_width > 0.0);
        assert!(image.data.iter().any(|coverage| *coverage > 0));
    }

    #[test]
    fn grapheme_format_controls_are_not_rasterized_as_standalone_glyphs() {
        for control in ['\u{200c}', '\u{200d}', '\u{fe0f}', '\u{e0020}', '\u{e0100}'] {
            assert!(is_grapheme_format_control(control));
        }
        assert!(!is_grapheme_format_control('\u{301}'));
        assert!(!is_grapheme_format_control('🏻'));
        assert!(!is_grapheme_format_control('🇮'));
    }

    #[test]
    fn classifies_dec_and_unicode_box_drawing_glyphs() {
        assert_eq!(classify_special_glyph('─'), Some(SpecialGlyph::Box { connections: EAST | WEST, stroke: BoxStroke::Light }));
        assert_eq!(classify_special_glyph('╬'), Some(SpecialGlyph::Box { connections: NORTH | EAST | SOUTH | WEST, stroke: BoxStroke::Double }));
        assert_eq!(classify_special_glyph('┏'), Some(SpecialGlyph::Box { connections: SOUTH | EAST, stroke: BoxStroke::Heavy }));
        assert_eq!(classify_special_glyph('\u{e0a0}'), Some(SpecialGlyph::PowerlineBranch));
    }

    #[test]
    fn software_renderer_draws_box_lines_without_font_glyphs() {
        let mut pixels = vec![0_u32; 16 * 16];
        let drawn = render_special_glyph('│', &mut pixels, 16, 16, GlyphBounds { x: 4, y: 0, width: 8, height: 16 }, Rgb::new(255, 255, 255));
        assert!(drawn);
        assert!(pixels.contains(&0x00ff_ffff));
        assert_eq!(pixels[8 * 16 + 8], 0x00ff_ffff);
    }

    #[test]
    fn software_renderer_handles_powerline_and_block_glyphs() {
        let color = Rgb::new(20, 40, 60);
        for glyph in ['█', '▌', '▒', '▙', '╱', '╳',
            '\u{e0a0}', '\u{e0b0}', '\u{e0b1}', '\u{e0b2}', '\u{e0b3}']
        {
            let mut pixels = vec![0_u32; 16 * 16];
            assert!(render_special_glyph(glyph, &mut pixels, 16, 16, GlyphBounds { x: 4, y: 0, width: 8, height: 16 }, color));
            assert!(pixels.contains(&color.packed()), "glyph {glyph:?} produced no pixels");
        }
    }

    #[test]
    fn powerline_branch_fallback_stays_inside_its_cell() {
        let color = Rgb::new(90, 180, 230);
        let mut pixels = vec![0_u32; 20 * 24];
        assert!(render_special_glyph(
            '\u{e0a0}',
            &mut pixels,
            20,
            24,
            GlyphBounds { x: 6, y: 3, width: 8, height: 16 },
            color,
        ));
        let mut colored_pixels = 0;
        for (index, pixel) in pixels.iter().enumerate() {
            if *pixel == color.packed() {
                colored_pixels += 1;
                let x = index % 20;
                let y = index / 20;
                assert!((6..14).contains(&x));
                assert!((3..19).contains(&y));
            }
        }
        assert!(colored_pixels > 0);
    }

    #[test]
    fn software_renderer_draws_braille_dot_masks() {
        let color = Rgb::new(80, 160, 240);
        let mut pixels = vec![0_u32; 16 * 20];
        assert_eq!(classify_special_glyph('\u{2801}'), Some(SpecialGlyph::Braille(1)));
        assert_eq!(classify_special_glyph('\u{28ff}'), Some(SpecialGlyph::Braille(255)));
        assert!(render_special_glyph(
            '\u{28ff}',
            &mut pixels,
            16,
            20,
            GlyphBounds { x: 4, y: 2, width: 8, height: 16 },
            color,
        ));
        assert!(pixels.contains(&color.packed()));
        assert!(pixels.iter().filter(|pixel| **pixel == color.packed()).count() >= 8);
        let mut blank = vec![0_u32; 16 * 20];
        assert!(render_special_glyph(
            '\u{2800}',
            &mut blank,
            16,
            20,
            GlyphBounds { x: 4, y: 2, width: 8, height: 16 },
            color,
        ));
        assert!(blank.iter().all(|pixel| *pixel == 0));
    }

    #[test]
    fn underline_styles_render_distinct_patterns_and_clip_to_surface() {
        let color = Rgb::new(240, 200, 80);
        let mut counts = Vec::new();
        for style in [
            UnderlineStyle::Single,
            UnderlineStyle::Double,
            UnderlineStyle::Curly,
            UnderlineStyle::Dotted,
            UnderlineStyle::Dashed,
        ] {
            let mut pixels = vec![0_u32; 12 * 12];
            draw_underline(
                &mut pixels,
                12,
                12,
                GlyphBounds { x: 8, y: 0, width: 20, height: 12 },
                color,
                style,
            );
            let count = pixels.iter().filter(|pixel| **pixel == color.packed()).count();
            assert!(count > 0, "underline style {style:?} drew no pixels");
            counts.push(count);
        }
        counts.sort_unstable();
        counts.dedup();
        assert!(counts.len() >= 3, "underline patterns were not visually distinct");
    }

    #[test]
    fn shade_rendering_clips_to_the_pixel_surface() {
        let mut pixels = vec![0_u32; 8 * 8];
        let color = Rgb::new(10, 20, 30);
        assert!(render_special_glyph(
            '▓',
            &mut pixels,
            8,
            8,
            GlyphBounds { x: 6, y: 6, width: 8, height: 8 },
            color,
        ));
        assert!(pixels.contains(&color.packed()));
        assert_eq!(pixels.len(), 64);
    }

    #[test]
    fn italic_bitmap_slants_upper_rows_without_writing_outside_the_surface() {
        let mut pixels = vec![0_u32; 12 * 12];
        let glyph = GlyphBitmap {
            xmin: 0,
            ymin: 0,
            advance_width: 2.0,
            width: 2,
            height: 8,
            bitmap: vec![255; 16],
        };
        let color = Rgb::new(240, 240, 240);
        draw_bitmap(
            &mut pixels,
            12,
            12,
            2,
            2,
            &glyph,
            GlyphDrawStyle {
                color,
                italic: true,
                clip_left: 0,
                clip_right: 4,
                clip_top: 0,
                clip_bottom: 12,
            },
        );
        assert_eq!(pixels[2 * 12 + 3], color.packed());
        assert_eq!(pixels[9 * 12 + 2], color.packed());
        assert_eq!(pixels[2 * 12 + 2], 0);
        assert_eq!(pixels[2 * 12 + 4], 0);
        assert_eq!(pixels.len(), 144);
    }

    #[test]
    fn nerd_and_powerline_font_discovery_filters_supported_font_files() {
        use std::path::Path;
        assert!(is_nerd_or_powerline_font_path(Path::new(
            "/fonts/JetBrainsMonoNerdFontMono-Regular.ttf"
        )));
        assert!(is_nerd_or_powerline_font_path(Path::new(
            "/fonts/PowerlineSymbols.otf"
        )));
        assert!(is_nerd_or_powerline_font_path(Path::new(
            "/fonts/SymbolsNerdFont-Regular.TTF"
        )));
        assert!(is_nerd_or_powerline_font_path(Path::new(
            "/fonts/MesloLGS NF Regular.ttf"
        )));
        assert!(!is_nerd_or_powerline_font_path(Path::new(
            "/fonts/DejaVuSansMono.ttf"
        )));
        assert!(!is_nerd_or_powerline_font_path(Path::new(
            "/fonts/JetBrainsMonoNerdFont-Regular.pfb"
        )));
    }

    #[test]
    fn jetbrains_mono_nerd_font_is_the_default_primary_face() {
        use std::path::Path;
        let first = config::PRIMARY_FONT_CANDIDATES
            .first()
            .map(|path| Path::new(path).file_name().and_then(|name| name.to_str()));
        assert_eq!(first.flatten(), Some("JetBrainsMonoNerdFontMono-Regular.ttf"));
        assert!(config::PRIMARY_FONT_CANDIDATES
            .iter()
            .any(|path| path.ends_with("JetBrainsMonoNerdFont-Regular.ttf")));
    }

    #[test]
    fn font_fallback_preference_selects_mono_regular_before_proportional_bold() {
        use std::path::Path;
        let preferred = font_path_preference(Path::new(
            "/fonts/JetBrainsMonoNerdFontMono-Regular.ttf"
        ));
        let patched_proportional = font_path_preference(Path::new(
            "/fonts/JetBrainsMonoNerdFont-Regular.ttf"
        ));
        let proportional_bold = font_path_preference(Path::new(
            "/fonts/SomeNerdFont-Bold.ttf"
        ));
        let classic_powerline = font_path_preference(Path::new(
            "/fonts/PowerlineSymbols.otf"
        ));
        assert!(preferred < patched_proportional);
        assert!(patched_proportional < proportional_bold);
        assert!(proportional_bold < classic_powerline);
    }

    #[test]
    fn nerd_font_discovery_finds_nested_user_font_directories() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "st-rust-font-discovery-{}-{nonce}",
            std::process::id()
        ));
        let nested = root.join("patched").join("nerd-fonts");
        assert!(fs::create_dir_all(&nested).is_ok());
        let nerd_font = nested.join("CaskaydiaCoveNerdFontMono-Regular.ttf");
        let ordinary_font = nested.join("DejaVuSansMono.ttf");
        assert!(fs::write(&nerd_font, b"font candidate").is_ok());
        assert!(fs::write(&ordinary_font, b"ordinary font").is_ok());
        let discovered = discover_nerd_fonts(&[root.clone()]);
        assert!(discovered.contains(&nerd_font));
        assert!(!discovered.contains(&ordinary_font));
        fs::remove_dir_all(root).expect("temporary font discovery directory should be removable");
    }

    #[test]
    fn nerd_font_and_powerline_icon_fallbacks_are_prioritized_before_generic_symbols() {
        assert!(config::PRIMARY_FONT_CANDIDATES.iter().any(|path| path.contains("NerdFont")));
        assert!(config::MONOSPACE_FALLBACK_CANDIDATES.iter().any(|path| path.contains("DejaVu")));
        assert!(config::SYMBOL_FONT_CANDIDATES.iter().any(|path| path.contains("Symbols")));
    }

    #[test]
    fn baseline_offset_centers_primary_font_line_metrics_in_the_cell() {
        assert_eq!(calculate_baseline_offset(20, 12.0, -4.0), 14);
        assert_eq!(calculate_baseline_offset(16, 12.0, -4.0), 12);
        assert_eq!(calculate_baseline_offset(20, f32::NAN, f32::INFINITY), 0);
        assert_eq!(calculate_baseline_offset(20, -12.0, -4.0), 0);
        assert_eq!(calculate_baseline_offset(20, 12.0, 4.0), 0);
        assert_eq!(calculate_baseline_offset(0, 12.0, -4.0), 0);
    }

    #[test]
    fn glyph_positions_use_shared_baseline_and_fallback_side_bearings() {
        let glyph = GlyphBitmap {
            xmin: -1,
            ymin: -3,
            advance_width: 8.0,
            width: 5,
            height: 7,
            bitmap: vec![255; 35],
        };
        assert_eq!(glyph_origin_x(10, 12, &glyph), 11);
        assert_eq!(glyph_origin_y(5, 12, &glyph), 13);
    }

    #[test]
    fn glyph_bitmap_clips_to_cell_even_with_negative_font_bearings() {
        let glyph = GlyphBitmap {
            xmin: -2,
            ymin: -2,
            advance_width: 8.0,
            width: 10,
            height: 10,
            bitmap: vec![255; 100],
        };
        let color = Rgb::new(240, 240, 240);
        let mut pixels = vec![0_u32; 12 * 12];
        draw_bitmap(
            &mut pixels,
            12,
            12,
            -2,
            -2,
            &glyph,
            GlyphDrawStyle {
                color,
                italic: false,
                clip_left: 3,
                clip_right: 8,
                clip_top: 4,
                clip_bottom: 9,
            },
        );
        for (index, pixel) in pixels.iter().enumerate() {
            if *pixel == color.packed() {
                let x = index % 12;
                let y = index / 12;
                assert!((3..8).contains(&x));
                assert!((4..9).contains(&y));
            }
        }
        assert!(pixels.iter().any(|pixel| *pixel == color.packed()));
    }

    #[test]
    fn rustybuzz_shapes_and_rasterizes_a_combining_grapheme() {
        let Ok(mut renderer) = Renderer::new() else {
            return;
        };
        let Some((_, glyphs)) = renderer.shape_cluster("e\u{0301}") else {
            panic!("an installed fallback font should shape a base-plus-mark cluster");
        };
        assert!(!glyphs.is_empty());
        assert!(glyphs.iter().all(|glyph| glyph.glyph_id != 0));
        let (cell_width, cell_height) = renderer.cell_size();
        let mut pixels = vec![0_u32; cell_width.saturating_mul(cell_height)];
        let color = Rgb::new(240, 240, 240);
        let baseline_offset = renderer.baseline_offset;
        let rendered = renderer.draw_shaped_cluster(
            "e\u{0301}",
            ShapedRenderTarget {
                bounds: GlyphBounds { x: 0, y: 0, width: cell_width, height: cell_height },
                pixels: &mut pixels,
                width: cell_width,
                height: cell_height,
                color,
                italic: false,
                bold: false,
                baseline_offset,
            },
        );
        assert!(rendered, "the installed font should rasterize the shaped glyph run");
        assert!(
            pixels.iter().any(|pixel| *pixel != 0),
            "the shaped glyph should produce visible pixels"
        );
    }

    #[test]
    fn rustybuzz_shapes_and_rasterizes_a_run_across_adjacent_cells() {
        let Ok(mut renderer) = Renderer::new() else {
            return;
        };
        let Some((_, glyphs)) = renderer.shape_run("office") else {
            panic!("an installed fallback font should shape a bounded text run");
        };
        assert!(!glyphs.is_empty());
        assert!(glyphs.len() <= MAX_SHAPED_GLYPHS_PER_RUN);
        let (cell_width, cell_height) = renderer.cell_size();
        let run_width = cell_width.saturating_mul("office".chars().count());
        let baseline_offset = renderer.baseline_offset;
        let mut pixels = vec![0_u32; run_width.saturating_mul(cell_height)];
        let rendered = renderer.draw_shaped_run(
            "office",
            ShapedRenderTarget {
                bounds: GlyphBounds { x: 0, y: 0, width: run_width, height: cell_height },
                pixels: &mut pixels,
                width: run_width,
                height: cell_height,
                color: Rgb::new(240, 240, 240),
                italic: false,
                bold: false,
                baseline_offset,
            },
        );
        assert!(rendered, "the adjacent-cell run should be rasterized");
        assert!(pixels.iter().any(|pixel| *pixel != 0));
    }

    #[test]
    fn shaped_run_collection_stops_at_style_selection_and_special_boundaries() {
        let mut line = vec![Cell::blank(); 6];
        for (cell, ch) in line.iter_mut().zip("abcdef".chars()) {
            cell.ch = ch;
        }
        let first_style = line[0].style;
        line[3].style.bold = true;
        let run = collect_shaped_run(&line, line.len(), 0, 0, first_style, false, None)
            .expect("the first three cells form a run");
        assert_eq!(run.0, 3);
        assert_eq!(run.1.as_str(), "abc");

        line[3].style = first_style;
        line[3].ch = '─';
        let run = collect_shaped_run(&line, line.len(), 0, 0, first_style, false, None)
            .expect("the text before a box glyph forms a run");
        assert_eq!(run.0, 3);
        assert_eq!(run.1.as_str(), "abc");

        let selected_cell = Selection::new((1, 0), (1, 0));
        assert!(collect_shaped_run(
            &line,
            line.len(),
            0,
            0,
            first_style,
            false,
            Some(selected_cell),
        ).is_none(), "a run must stop before a selection boundary");

        let long_line = vec![Cell::new('x', first_style, false); MAX_SHAPED_RUN_BYTES + 8];
        let bounded = collect_shaped_run(
            &long_line,
            long_line.len(),
            0,
            0,
            first_style,
            false,
            None,
        ).expect("the first bounded portion forms a run");
        assert_eq!(bounded.0, MAX_SHAPED_RUN_BYTES);
        assert_eq!(bounded.1.len(), MAX_SHAPED_RUN_BYTES);

        let multibyte_line = vec![Cell::new('€', first_style, false); MAX_SHAPED_RUN_BYTES];
        let multibyte = collect_shaped_run(
            &multibyte_line,
            multibyte_line.len(),
            0,
            0,
            first_style,
            false,
            None,
        ).expect("multi-byte UTF-8 run should remain valid and bounded");
        assert_eq!(multibyte.0, MAX_SHAPED_RUN_BYTES / 3);
        assert_eq!(multibyte.1.len(), (MAX_SHAPED_RUN_BYTES / 3) * 3);
        assert_eq!(multibyte.1.as_str().chars().count(), MAX_SHAPED_RUN_BYTES / 3);
    }

    #[test]
    fn shaped_bitmap_horizontal_scaling_stays_inside_run_bounds() {
        let glyph = GlyphBitmap {
            xmin: 0,
            ymin: 0,
            advance_width: 4.0,
            width: 4,
            height: 3,
            bitmap: vec![255; 12],
        };
        let mut pixels = vec![0_u32; 12 * 5];
        draw_bitmap_scaled_x(
            &mut pixels,
            12,
            5,
            2,
            1,
            &glyph,
            ScaledGlyphDrawStyle {
                draw: GlyphDrawStyle {
                    color: Rgb::new(240, 240, 240),
                    italic: false,
                    clip_left: 4,
                    clip_right: 9,
                    clip_top: 1,
                    clip_bottom: 4,
                },
                x_scale: 1.5,
            },
        );
        for (index, pixel) in pixels.iter().enumerate() {
            if *pixel != 0 {
                let x = index % 12;
                let y = index / 12;
                assert!((4..9).contains(&x));
                assert!((1..4).contains(&y));
            }
        }
        assert!(pixels.iter().any(|pixel| *pixel != 0));
    }

    #[test]
    fn shaped_glyph_origin_applies_font_offsets_and_shared_baseline() {
        let glyph = GlyphBitmap {
            xmin: -1,
            ymin: -3,
            advance_width: 8.0,
            width: 5,
            height: 7,
            bitmap: vec![255; 35],
        };
        let origin = shaped_glyph_origin(
            GlyphBounds { x: 10, y: 5, width: 16, height: 20 },
            17.0,
            0.01,
            1.0,
            5.0,
            ShapedGlyph {
                glyph_id: 12,
                x_advance: 500,
                x_offset: 50,
                y_offset: 100,
            },
            &glyph,
        );
        assert_eq!(origin, Some((15, 12)));
    }

    #[test]
    fn shaped_glyph_origin_rejects_non_finite_positions() {
        let glyph = GlyphBitmap {
            xmin: 0,
            ymin: 0,
            advance_width: 8.0,
            width: 4,
            height: 4,
            bitmap: vec![255; 16],
        };
        assert_eq!(
            shaped_glyph_origin(
                GlyphBounds { x: 0, y: 0, width: 8, height: 16 },
                10.0,
                f32::NAN,
                1.0,
                0.0,
                ShapedGlyph { glyph_id: 1, x_advance: 1, x_offset: 0, y_offset: 0 },
                &glyph,
            ),
            None,
        );
    }

    #[test]
    fn shaped_cluster_limits_are_derived_from_the_fixed_cell_grapheme_budget() {
        assert_eq!(MAX_SHAPED_CLUSTER_BYTES, 36);
        assert_eq!(MAX_SHAPED_GLYPHS_PER_CLUSTER, 32);
        assert_eq!(MAX_SHAPED_RUN_BYTES, 64);
        assert_eq!(MAX_SHAPED_GLYPHS_PER_RUN, 64);
        assert_eq!(MAX_SHAPED_CACHE_ENTRIES, 512);
    }

    #[test]
    fn emoji_candidate_detection_respects_text_presentation_selector() {
        assert!(is_color_emoji_candidate('🔥', &[]));
        assert!(is_color_emoji_candidate('❤', &['\u{fe0f}']));
        assert!(!is_color_emoji_candidate('❤', &['\u{fe0e}']));
        assert!(is_color_emoji_candidate('7', &['\u{fe0f}', '\u{20e3}']));
        assert!(is_color_emoji_candidate('#', &['\u{20e3}']));
        assert!(!is_color_emoji_candidate('A', &[]));
    }

    #[test]
    fn color_emoji_font_metrics_are_restricted_to_open_type_units_per_em_range() {
        assert!((config::MIN_COLOR_EMOJI_UNITS_PER_EM..=config::MAX_COLOR_EMOJI_UNITS_PER_EM)
            .contains(&2048));
        assert!(!valid_color_emoji_units_per_em(0));
        assert!(!valid_color_emoji_units_per_em(15));
        assert!(valid_color_emoji_units_per_em(16));
        assert!(valid_color_emoji_units_per_em(16_384));
    }

    #[test]
    fn arch_noto_color_emoji_path_is_a_default_candidate() {
        assert!(config::COLOR_EMOJI_FONT_CANDIDATES
            .contains(&"/usr/share/fonts/noto/NotoColorEmoji.ttf"));
        assert!(config::MAX_COLOR_EMOJI_FONTS >= config::COLOR_EMOJI_FONT_CANDIDATES.len());
    }

    #[test]
    fn color_glyph_conversion_rejects_malformed_or_oversized_images() {
        let malformed = SwashImage {
            source: SwashSource::ColorBitmap(StrikeWith::BestFit),
            content: SwashContent::Color,
            placement: swash::zeno::Placement { left: 0, top: 8, width: 2, height: 2 },
            data: vec![255; 15],
        };
        assert!(color_glyph_bitmap_from_image(malformed).is_none());

        let oversized = SwashImage {
            source: SwashSource::ColorBitmap(StrikeWith::BestFit),
            content: SwashContent::Color,
            placement: swash::zeno::Placement {
                left: 0,
                top: 8,
                width: (config::MAX_COLOR_GLYPH_DIMENSION + 1) as u32,
                height: 1,
            },
            data: vec![0; (config::MAX_COLOR_GLYPH_DIMENSION + 1) * 4],
        };
        assert!(color_glyph_bitmap_from_image(oversized).is_none());
    }

    #[test]
    fn color_glyph_conversion_tracks_source_alpha_representation() {
        let bitmap = SwashImage {
            source: SwashSource::ColorBitmap(StrikeWith::BestFit),
            content: SwashContent::Color,
            placement: swash::zeno::Placement { left: -1, top: 9, width: 1, height: 1 },
            data: vec![255, 0, 0, 128],
        };
        let bitmap = color_glyph_bitmap_from_image(bitmap).expect("valid color bitmap");
        assert!(!bitmap.premultiplied);
        assert_eq!((bitmap.left, bitmap.top, bitmap.width, bitmap.height), (-1, 9, 1, 1));

        let outline = SwashImage {
            source: SwashSource::ColorOutline(0),
            content: SwashContent::Color,
            placement: swash::zeno::Placement { left: 0, top: 8, width: 1, height: 1 },
            data: vec![128, 0, 0, 128],
        };
        let outline = color_glyph_bitmap_from_image(outline).expect("valid color outline");
        assert!(outline.premultiplied);
    }

    #[test]
    fn color_alpha_composition_handles_straight_and_premultiplied_pixels() {
        let background = Rgb::new(0, 0, 255).packed();
        let straight = blend_color_rgba(background, [255, 0, 0, 128], false, 255);
        let premultiplied = blend_color_rgba(background, [128, 0, 0, 128], true, 255);
        assert_eq!(straight, premultiplied);
        assert_eq!(straight, Rgb::new(128, 0, 127).packed());
        assert_eq!(blend_color_rgba(background, [255, 0, 0, 255], false, 0), background);
    }

    #[test]
    fn color_emoji_rasterization_uses_installed_optional_font_when_available() {
        let Ok(mut renderer) = Renderer::new() else { return; };
        if renderer.color_emoji_fonts.is_empty() {
            return;
        }
        let text = "🔥";
        let Some((_, glyphs)) = renderer.shape_color_emoji(text) else {
            return;
        };
        assert!(!glyphs.is_empty());
        let (cell_width, cell_height) = renderer.cell_size();
        let span = cell_width.saturating_mul(2);
        let mut pixels = vec![0_u32; span.saturating_mul(cell_height)];
        let rendered = renderer.draw_color_emoji_cluster(
            text,
            ColorEmojiRenderTarget {
                bounds: GlyphBounds { x: 0, y: 0, width: span, height: cell_height },
                pixels: &mut pixels,
                width: span,
                height: cell_height,
                opacity: 255,
            },
        );
        assert!(rendered, "the optional color emoji font should rasterize the fire glyph");
        let colors: std::collections::HashSet<u32> = pixels.iter().copied().filter(|pixel| *pixel != 0).collect();
        assert!(colors.len() > 1, "a color emoji should preserve multiple colors");
    }

    #[test]
    fn font_size_is_rounded_and_clamped() {
        assert_eq!(normalize_font_size(14.4), Some(14.0));
        assert_eq!(normalize_font_size(7.0), Some(config::MIN_FONT_SIZE));
        assert_eq!(normalize_font_size(99.0), Some(config::MAX_FONT_SIZE));
        assert_eq!(normalize_font_size(f32::NAN), None);
        assert_eq!(normalize_font_size(f32::INFINITY), None);
    }

    // NEW TEST: blend() does not overflow with maximum alpha and channel values
    #[test]
    fn blend_does_not_overflow_u16_range() {
        // Old code: 255*255 + 255*255 = 130050 > u16::MAX (65535)
        // This would have produced incorrect results with u16 arithmetic.
        let dst = Rgb::new(255, 255, 255).packed();
        let src = Rgb::new(255, 255, 255);
        let result = blend(dst, src, 255);
        assert_eq!(result, Rgb::new(255, 255, 255).packed());

        let dst = Rgb::new(0, 0, 0).packed();
        let src = Rgb::new(255, 255, 255);
        let result = blend(dst, src, 255);
        assert_eq!(result, Rgb::new(255, 255, 255).packed());

        let dst = Rgb::new(128, 64, 32).packed();
        let src = Rgb::new(200, 100, 50);
        let result = blend(dst, src, 128);
        // Verify no wraparound: result channels should be between min and max of inputs
        let r = (result >> 16) & 0xff;
        let g = (result >> 8) & 0xff;
        let b = result & 0xff;
        assert!(r >= 128 && r <= 200, "r={r} should be between 128 and 200");
        assert!(g >= 64 && g <= 100, "g={g} should be between 64 and 100");
        assert!(b >= 32 && b <= 50, "b={b} should be between 32 and 50");
    }

    // NEW TEST: blend with alpha=0 returns destination unchanged
    #[test]
    fn blend_zero_alpha_returns_destination() {
        let dst = Rgb::new(10, 20, 30).packed();
        let src = Rgb::new(200, 100, 50);
        assert_eq!(blend(dst, src, 0), dst);
    }

    // NEW TEST: blend with alpha=255 returns source color
    #[test]
    fn blend_full_alpha_returns_source() {
        let dst = Rgb::new(10, 20, 30).packed();
        let src = Rgb::new(200, 100, 50);
        assert_eq!(blend(dst, src, 255), src.packed());
    }
    #[test]
    fn cjk_locale_mapping_accepts_posix_underscore_and_bcp47_hyphen() {
        assert_eq!(cjk_collection_index_for_locale("ja_JP.UTF-8"), 0);
        assert_eq!(cjk_collection_index_for_locale("ja-JP"), 0);
        assert_eq!(cjk_collection_index_for_locale("ko_KR.UTF-8"), 1);
        assert_eq!(cjk_collection_index_for_locale("zh_HK.UTF-8"), 4);
        assert_eq!(cjk_collection_index_for_locale("zh_Hant_TW.UTF-8"), 3);
        assert_eq!(cjk_collection_index_for_locale("zh_Hans_CN.UTF-8"), 2);
        assert_eq!(cjk_collection_index_for_locale("ja_JP.eucJP@modifier"), 0);
        assert_eq!(cjk_collection_index_from_region("ja_JP"), Some(0));
        assert_eq!(cjk_collection_index_from_region("zh_TW"), Some(3));
    }
}