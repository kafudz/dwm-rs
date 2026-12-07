//! Xft-like text rendering in pure Rust.
//!
//! Upstream dwm renders the bar with Xft/FreeType. `x11rb` speaks only the core
//! X protocol, so this module loads the configured font with `fontdb`,
//! rasterises glyphs with `fontdue`, and blits the resulting 24-bit image with
//! `PutImage`. The public surface mirrors the small part of Xft that dwm uses:
//! text extents, a font height, and aligned text drawing.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use fontdb::{Database, Family, Query};
use fontdue::{Font, FontSettings, Metrics};

/// Reference display DPI (1.0x UI scale).
pub const DEFAULT_DPI: f32 = 96.0;
const POINTS_PER_INCH: f32 = 72.0;

/// Scale factor relative to a 96 DPI baseline.
pub fn dpi_scale(dpi: f32) -> f32 {
    let clean = if dpi.is_finite() && dpi > 0.0 {
        dpi
    } else {
        DEFAULT_DPI
    };
    clean / DEFAULT_DPI
}

/// Convert typographic points to pixels at `dpi` (`pt * dpi / 72.0`).
pub fn points_to_px(points: f32, dpi: f32) -> f32 {
    let clean_dpi = if dpi.is_finite() && dpi > 0.0 {
        dpi
    } else {
        DEFAULT_DPI
    };
    points * (clean_dpi / POINTS_PER_INCH)
}

/// Parsed Xft-style pattern: family name and size.
pub fn parse_pattern(pattern: &str) -> (String, f32) {
    let mut family = String::new();
    let mut size = 12.0f32;
    for field in pattern.split(':') {
        if let Some(value) = field.strip_prefix("size=") {
            if let Ok(parsed) = value.parse::<f32>() {
                if parsed.is_finite() && parsed > 0.0 {
                    size = parsed;
                }
            }
        } else if family.is_empty() && !field.is_empty() {
            family = field.to_string();
        }
    }
    (family, size)
}

struct Glyph {
    metrics: Metrics,
    pixels: Vec<u8>,
}

/// Cache key for a fitted icon: glyph, cell width and cell height.
type IconKey = (char, u32, u32);
/// Cached glyph bitmaps. `None` records a glyph that is missing from the face.
type GlyphCache = HashMap<char, Option<Rc<Glyph>>>;
type IconCache = HashMap<IconKey, Option<Rc<Glyph>>>;

/// Upper bound on cached glyphs. Titles and status text can contain arbitrary
/// Unicode, so an unbounded cache would be a slow memory leak in a long-running
/// window manager. Cleared wholesale when the limit is reached.
const MAX_CACHED_GLYPHS: usize = 4096;

/// Fixed size of glyphs drawn as icons inside every popup window.
pub const POPUP_ICON_SIZE: u32 = 12;

/// A small font set: the requested face plus fallbacks for missing glyphs.
pub struct FontSet {
    /// The primary face, followed by fallback faces loaded on demand.
    fonts: RefCell<Vec<Font>>,
    /// Faces that have not been parsed yet. Fallbacks are only loaded when a
    /// glyph is missing from every font already in memory, so popups do not
    /// pay the (large) cost of parsing every candidate face at startup.
    fallbacks: RefCell<VecDeque<fontdb::ID>>,
    /// Keeps the face metadata/data alive for lazy fallback loading.
    db: Database,
    px: f32,
    /// Equivalent of Xft's `font->height`, used for padding and bar metrics.
    pub height: u32,
    /// Equivalent of Xft's `font->ascent`, used for the baseline.
    pub ascent: i32,
    /// Height of the primary face's uppercase ink, used to size bar icons to
    /// the visible text rather than to the larger line box.
    pub cap_height: u32,
    /// Vertical offset of the uppercase ink above its baseline (fontdue y-axis).
    cap_ymin: i32,
    /// Shared glyphs: cache hits must not copy the rasterised bitmap.
    cache: RefCell<GlyphCache>,
    /// Scaled icon bitmaps keyed by glyph and target cell size. Status icons
    /// are redrawn on every bar frame, so rasterising them each time would
    /// waste CPU; this keeps the scaled versions hot.
    icon_cache: RefCell<IconCache>,
}

/// Parse one face from the font database at `px` pixels.
fn load_face(db: &Database, id: fontdb::ID, px: f32) -> Option<Font> {
    db.with_face_data(id, |data, index| {
        Font::from_bytes(
            data,
            FontSettings {
                collection_index: index,
                scale: px,
                load_substitutions: false,
            },
        )
        .ok()
    })
    .flatten()
}

/// Fontconfig lookup timeout. `fc-match` is local, but a broken cache must not
/// stall startup.
const FONT_MATCH_TIMEOUT: Duration = Duration::from_millis(1500);

/// A fontconfig answer: the selected file and its primary family name.
type FontMatch = Option<(PathBuf, String)>;
/// Cache `fc-match` answers. The bar creates three font sets and they all ask
/// for the same fallback families, so resolve each family once per process.
static FONT_MATCH_CACHE: OnceLock<Mutex<HashMap<String, FontMatch>>> = OnceLock::new();

/// Parse `fc-match -f '%{file}\t%{family}\n'` output into the selected file
/// and its primary family name.
fn parse_fc_match(text: &str) -> Option<(PathBuf, String)> {
    let line = text.lines().next()?;
    let (path, families) = line.split_once('\t')?;
    let family = families.split(',').next()?.trim();
    if path.is_empty() || family.is_empty() {
        return None;
    }
    Some((PathBuf::from(path), family.to_owned()))
}

/// Resolve a family name to a font file through fontconfig.
///
/// Loading the whole system font database mapped every font on the machine
/// (billions of bytes on systems with large CJK collections) and parsed
/// thousands of faces just to pick a handful. Fontconfig already maintains
/// that index, so ask it for the concrete files and load only those.
fn resolve_font_file(family: &str) -> Option<(PathBuf, String)> {
    let cache = FONT_MATCH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(family)
    {
        return cached.clone();
    }
    let mut command = Command::new("fc-match");
    command.args(["-f", "%{file}\t%{family}\n", family]);
    let resolved = crate::network::output_with_timeout(&mut command, FONT_MATCH_TIMEOUT)
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| parse_fc_match(&text));
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(family.to_owned(), resolved.clone());
    resolved
}

impl FontSet {
    /// Load `pattern` from the system font database. Falls back to a generic
    /// sans-serif face so the WM never dies just because a font is missing.
    pub fn load(pattern: &str) -> Result<Self> {
        Self::load_sized(pattern, None)
    }

    /// Load `pattern` with explicit `dpi` (96.0 baseline). When `xft_points` is
    /// `true`, `size` / pattern `size=` is treated as typographic points and
    /// converted to pixels (`pt * dpi / 72.0`). Otherwise `size` is scaled by
    /// `dpi / 96.0`.
    pub fn load_with_dpi(
        pattern: &str,
        size: Option<f32>,
        dpi: f32,
        xft_points: bool,
    ) -> Result<Self> {
        let (_, raw_size) = parse_pattern(pattern);
        let requested = size.unwrap_or(raw_size);
        let scaled = if xft_points {
            points_to_px(requested, dpi)
        } else {
            requested * dpi_scale(dpi)
        };
        let px = if scaled.is_finite() && scaled > 0.0 {
            scaled.round().max(1.0)
        } else {
            12.0
        };
        Self::load_sized(pattern, Some(px))
    }

    /// Load `pattern`, overriding the size parsed from it when `size` is given.
    ///
    /// Used for the workspace/tag font: it inherits the main (clock/status)
    /// pattern and size unless the configuration asks for a different size.
    pub fn load_sized(pattern: &str, size: Option<f32>) -> Result<Self> {
        let (family, raw_px) = parse_pattern(pattern);
        let requested = size.unwrap_or(raw_px);
        let px = if requested.is_finite() && requested > 0.0 {
            requested
        } else {
            12.0
        };
        let mut candidates = vec![family.clone()];
        if !family.is_empty() && !family.contains("Mono") {
            candidates.push(format!("{family} Mono"));
        }
        candidates.extend([
            "Symbols Nerd Font".to_string(),
            "Symbols Nerd Font Mono".to_string(),
            "VictorMono Nerd Font".to_string(),
            "JetBrainsMono Nerd Font".to_string(),
            "monospace".to_string(),
            "sans-serif".to_string(),
            "DejaVu Sans".to_string(),
        ]);

        // Resolve the candidates through fontconfig and load only those files.
        // `load_system_fonts()` would mmap and parse every installed face,
        // which costs hundreds of milliseconds and tens of megabytes on a
        // system with a large font collection.
        let mut db = Database::new();
        let mut ids = Vec::new();
        let mut loaded = HashSet::new();
        for candidate in &candidates {
            let Some((path, actual_family)) = resolve_font_file(candidate) else {
                continue;
            };
            if loaded.insert(path.clone()) && db.load_font_file(&path).is_err() {
                continue;
            }
            // Generic requests such as `monospace` resolve to a concrete
            // family in `actual_family`; query that name as well so the loaded
            // face is found even though its family is not the request itself.
            let mut found = false;
            for name in [actual_family.as_str(), candidate.as_str()] {
                let query = Query {
                    families: &[Family::Name(name)],
                    ..Default::default()
                };
                if let Some(id) = db.query(&query) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                    found = true;
                    break;
                }
            }
            if !found {
                // The file is usable even if fontconfig and fontdb disagree
                // about its family name (localised or collection faces).
                if let Some(face) = db.faces().last() {
                    if !ids.contains(&face.id) {
                        ids.push(face.id);
                    }
                }
            }
        }
        if ids.is_empty() {
            // No fontconfig, or it returned nothing usable: keep the old
            // exhaustive lookup as the correctness fallback.
            db = Database::new();
            db.load_system_fonts();
            for candidate in &candidates {
                let query = Query {
                    families: &[Family::Name(candidate)],
                    ..Default::default()
                };
                if let Some(id) = db.query(&query) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        if ids.is_empty() {
            let query = Query {
                families: &[Family::SansSerif],
                ..Default::default()
            };
            if let Some(id) = db.query(&query) {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return Err(anyhow!("no usable font found for {pattern:?}"));
        }
        // Parse only the primary face now. Fallbacks are parsed on demand in
        // `font_index_for`, which keeps popup startup fast on systems with many
        // large Nerd Font variants installed.
        let mut remaining = VecDeque::from(ids);
        let mut primary = None;
        while let Some(id) = remaining.pop_front() {
            if let Some(font) = load_face(&db, id, px) {
                primary = Some(font);
                break;
            }
        }
        let Some(primary) = primary else {
            return Err(anyhow!("failed to rasterise font {pattern:?}"));
        };
        let fonts = vec![primary];

        // Derive the same three numbers Xft exposes: ascent, descent and the
        // line height used by `drw->fonts->h` in upstream's bar code.
        // Use standard ASCII with ascenders/descenders since Nerd Font glyphs
        // may be stripped in some environments or missing in fallback fonts.
        let sample = "Hxg123jqpy";
        let mut ascent = 0i64;
        let mut descent = 0i64;
        for c in sample.chars() {
            let m = fonts[0].metrics(c, px);
            if m.width == 0 {
                continue;
            }
            let top_offset = m.ymin as i64 + m.height as i64;
            let bottom_offset = -(m.ymin as i64);
            ascent = ascent.max(top_offset);
            descent = descent.max(bottom_offset);
        }
        let line_h = (ascent + descent + 1)
            .max(px.ceil() as i64)
            .clamp(1, u32::MAX as i64) as u32;
        let ascent_i32 = ascent.max(1).clamp(1, i32::MAX as i64) as i32;
        // A bar icon should match the visible cap-height of text, not the
        // line-height (which also includes ascender/descender leading).
        let cap_metrics = ['H', 'E', 'I', 'T']
            .into_iter()
            .map(|c| fonts[0].metrics(c, px))
            .max_by_key(|metrics| metrics.height)
            .unwrap_or_else(|| fonts[0].metrics('H', px));
        let cap_height = cap_metrics.height.max(1).min(u32::MAX as usize) as u32;
        let cap_ymin = cap_metrics.ymin;
        Ok(Self {
            fonts: RefCell::new(fonts),
            fallbacks: RefCell::new(remaining),
            db,
            px,
            height: line_h,
            ascent: ascent_i32,
            cap_height,
            cap_ymin,
            cache: RefCell::new(HashMap::new()),
            icon_cache: RefCell::new(HashMap::new()),
        })
    }

    /// Pixel size this font set was rasterised at.
    pub fn size(&self) -> f32 {
        self.px
    }

    /// Baseline used by [`Self::draw_text`] for a line vertically centred in
    /// an image of `image_height` pixels.
    pub fn baseline_y(&self, image_height: u32) -> i32 {
        let baseline = (image_height as i64 - self.height as i64) / 2 + self.ascent as i64;
        baseline.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    /// Vertical centre of the primary face's uppercase ink in the same
    /// centred line box used by [`Self::draw_text`]. Useful for image-based
    /// tray icons, which cannot share a text baseline directly.
    pub fn cap_center_y(&self, image_height: u32) -> i32 {
        let top =
            self.baseline_y(image_height) as i64 - self.cap_ymin as i64 - self.cap_height as i64;
        (top + self.cap_height as i64 / 2).clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    /// Index of the first font that has a glyph for `c`. Fallback faces are
    /// parsed lazily, one at a time, and only when the glyph is actually used.
    fn font_index_for(&self, c: char) -> Option<usize> {
        {
            let fonts = self.fonts.borrow();
            if let Some(index) = fonts
                .iter()
                .position(|font| font.lookup_glyph_index(c) != 0)
            {
                return Some(index);
            }
        }
        loop {
            let id = self.fallbacks.borrow_mut().pop_front()?;
            let Some(font) = load_face(&self.db, id, self.px) else {
                continue;
            };
            let has_glyph = font.lookup_glyph_index(c) != 0;
            let mut fonts = self.fonts.borrow_mut();
            fonts.push(font);
            if has_glyph {
                return Some(fonts.len() - 1);
            }
        }
    }

    fn glyph(&self, c: char) -> Option<Rc<Glyph>> {
        if let Some(g) = self.cache.borrow().get(&c) {
            return g.clone();
        }
        let found = self.font_index_for(c).map(|index| {
            let fonts = self.fonts.borrow();
            let (metrics, pixels) = fonts[index].rasterize(c, self.px);
            Rc::new(Glyph { metrics, pixels })
        });
        let mut cache = self.cache.borrow_mut();
        if cache.len() >= MAX_CACHED_GLYPHS {
            cache.clear();
        }
        cache.insert(c, found.clone());
        found
    }

    /// Rounded advance width of a single codepoint.
    /// Uses fontdue's metrics-only path to avoid rasterizing the glyph just to
    /// measure its width, keeping `text_width()` off the CPU-heavy rasterizer.
    pub fn advance(&self, c: char) -> u32 {
        // Fast path: an already-rasterised glyph carries its metrics.
        if let Some(Some(g)) = self.cache.borrow().get(&c) {
            let w = g.metrics.advance_width;
            return if w.is_finite() {
                w.round().max(0.0) as u32
            } else {
                0
            };
        }

        // Cheap path: metrics only, no bitmap allocation.
        let width = self
            .font_index_for(c)
            .map(|index| self.fonts.borrow()[index].metrics(c, self.px).advance_width);

        match width {
            Some(w) if w.is_finite() => w.round().max(0.0) as u32,
            _ => (self.px * 0.6).round().max(1.0) as u32,
        }
    }

    /// Width of `text` in pixels, matching Xft's rounded `xOff` extents.
    pub fn text_width(&self, text: &str) -> u32 {
        text.chars()
            .fold(0u32, |acc, c| acc.saturating_add(self.advance(c)))
    }

    /// Fill a rectangle in a 24-bit ZPixmap buffer.
    pub fn fill_rect(
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        color: u32,
    ) {
        let iw = img_w as i64;
        let ih = img_h as i64;
        let x0 = x as i64;
        let y0 = y as i64;
        let x1 = x0 + w as i64;
        let y1 = y0 + h as i64;
        let pixel = color & 0x00ff_ffff;
        let xs = x0.max(0);
        let xe = x1.min(iw);
        if xe <= xs {
            return;
        }
        let width = img_w as usize;
        for py in y0.max(0)..y1.min(ih) {
            let row_start = py as usize * width;
            let start = row_start + xs as usize;
            let end = row_start + xe as usize;
            if let Some(row) = buf.get_mut(start..end) {
                row.fill(pixel);
            }
        }
    }

    /// Draw `text` with `y` as the top of the line rather than vertically
    /// centring it in the whole image. Used by the standalone application menu,
    /// where every row needs its own baseline.
    pub fn draw_text_at(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        y: i32,
        width: u32,
        lpad: u32,
        text: &str,
        fg: u32,
    ) -> i32 {
        let x64 = x as i64;
        let right = x64 + width as i64;
        let mut cx = x64 + lpad as i64;
        let baseline = y as i64 + self.ascent as i64;
        let fg = fg & 0x00ff_ffff;
        for c in text.chars() {
            let advance = self.advance(c) as i64;
            if cx + advance > right {
                for e in "...".chars() {
                    let ea = self.advance(e) as i64;
                    if cx + ea > right {
                        break;
                    }
                    self.blit(buf, img_w, img_h, cx, baseline, e, fg);
                    cx += ea;
                }
                break;
            }
            self.blit(buf, img_w, img_h, cx, baseline, c, fg);
            cx += advance;
        }
        right.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    /// Draw `text` into a 24-bit ZPixmap buffer, clipped to `width` pixels
    /// starting at `x`. Returns `x + width`, like upstream's `drw_text()`.
    pub fn draw_text(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        y: i32,
        width: u32,
        lpad: u32,
        text: &str,
        fg: u32,
    ) -> i32 {
        let x64 = x as i64;
        let right = x64 + width as i64;
        let mut cx = x64 + lpad as i64;
        let baseline = y as i64 + self.baseline_y(img_h) as i64;
        let fg = fg & 0x00ff_ffff;
        for c in text.chars() {
            let advance = self.advance(c) as i64;
            if cx + advance > right {
                // Upstream replaces the overflowing tail with an ellipsis.
                for e in "...".chars() {
                    let ea = self.advance(e) as i64;
                    if cx + ea > right {
                        break;
                    }
                    self.blit(buf, img_w, img_h, cx, baseline, e, fg);
                    cx += ea;
                }
                break;
            }
            self.blit(buf, img_w, img_h, cx, baseline, c, fg);
            cx += advance;
        }
        right.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    /// Return a cached glyph raster scaled to fit a target cell. The one-pixel
    /// safety margin prevents rasterisation rounding from spilling into
    /// adjacent cells.
    fn fitted_icon_glyph(&self, c: char, box_w: u32, box_h: u32) -> Option<Rc<Glyph>> {
        if box_w == 0 || box_h == 0 {
            return None;
        }
        let key = (c, box_w, box_h);
        if let Some(cached) = self.icon_cache.borrow().get(&key).cloned() {
            return cached;
        }

        let found = self.font_index_for(c).and_then(|index| {
            let fonts = self.fonts.borrow();
            let font = &fonts[index];
            // Probe at a large size: small-size metrics are too coarse for a
            // stable fit and can leave icons visibly undersized.
            let probe = 100.0f32;
            let base = font.metrics(c, probe);
            if base.width == 0 || base.height == 0 {
                return None;
            }
            let target_w = box_w.saturating_sub(1).max(1) as f32;
            let target_h = box_h.saturating_sub(1).max(1) as f32;
            let scale = (target_w / base.width as f32)
                .min(target_h / base.height as f32)
                .max(0.01);
            let px = (probe * scale).max(1.0);
            let (metrics, pixels) = font.rasterize(c, px);
            (metrics.width > 0 && metrics.height > 0).then(|| Rc::new(Glyph { metrics, pixels }))
        });

        let mut cache = self.icon_cache.borrow_mut();
        if cache.len() >= MAX_CACHED_GLYPHS {
            cache.clear();
        }
        cache.insert(key, found.clone());
        found
    }

    /// Draw a single glyph scaled to fit inside a cell and centred in it.
    /// Appropriate for popup controls and standalone icons.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_icon_fitted(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        y: i32,
        box_w: u32,
        box_h: u32,
        c: char,
        fg: u32,
    ) {
        let Some(glyph) = self.fitted_icon_glyph(c, box_w, box_h) else {
            return;
        };
        let m = &glyph.metrics;
        let left = x as i64 + (box_w as i64 - m.width as i64) / 2;
        let top = y as i64 + (box_h as i64 - m.height as i64) / 2;
        Self::blit_bitmap(
            buf,
            img_w,
            img_h,
            left,
            top,
            m.width,
            m.height,
            &glyph.pixels,
            fg,
        );
    }

    /// Draw a fitted bar icon with its visible bottom edge on the same cap
    /// baseline as text rendered by [`Self::draw_text`]. `baseline` must come
    /// from [`Self::baseline_y`]. This removes the line-height-vs-cap-height offset
    /// that made centred icon cells look too low or too high beside text.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_icon_at_baseline(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        baseline: i32,
        box_w: u32,
        box_h: u32,
        c: char,
        fg: u32,
    ) {
        let Some(glyph) = self.fitted_icon_glyph(c, box_w, box_h) else {
            return;
        };
        let m = &glyph.metrics;
        let left = x as i64 + (box_w as i64 - m.width as i64) / 2;
        // Match the visible bottom edge of uppercase text. fontdue's `ymin`
        // is the lower bearing of the cap glyph and is normally zero, but
        // accounting for it keeps less common faces aligned as well.
        let top = baseline as i64 - self.cap_ymin as i64 - m.height as i64;
        Self::blit_bitmap(
            buf,
            img_w,
            img_h,
            left,
            top,
            m.width,
            m.height,
            &glyph.pixels,
            fg,
        );
    }

    /// Draw a fitted icon with its visible ink vertically centred on the
    /// primary font's uppercase cap height. This is preferable for compact
    /// inline controls such as the clock icon, where visual centre alignment
    /// looks more balanced than sharing the text baseline.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_icon_centered_on_cap(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        box_w: u32,
        box_h: u32,
        c: char,
        fg: u32,
    ) {
        let Some(glyph) = self.fitted_icon_glyph(c, box_w, box_h) else {
            return;
        };
        let metrics = &glyph.metrics;
        let left = x as i64 + (box_w as i64 - metrics.width as i64) / 2;
        let top = self.cap_center_y(img_h) as i64 - metrics.height as i64 / 2;
        Self::blit_bitmap(
            buf,
            img_w,
            img_h,
            left,
            top,
            metrics.width,
            metrics.height,
            &glyph.pixels,
            fg,
        );
    }

    /// Cap-height centre of text drawn by [`Self::draw_text_at`] with `y` as
    /// the top of its line box.
    pub fn cap_center_at(&self, y: i32) -> i32 {
        let baseline = y as i64 + self.ascent as i64;
        (baseline - self.cap_ymin as i64 - self.cap_height as i64 / 2)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    /// Draw a fitted icon with its visible ink vertically centred on the cap
    /// height of text drawn at `y` by [`Self::draw_text_at`]. Popup rows use
    /// this so an icon and its label share one optical centre.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_icon_centered_on_text(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        y: i32,
        box_w: u32,
        box_h: u32,
        c: char,
        fg: u32,
    ) {
        let Some(glyph) = self.fitted_icon_glyph(c, box_w, box_h) else {
            return;
        };
        let metrics = &glyph.metrics;
        let left = x as i64 + (box_w as i64 - metrics.width as i64) / 2;
        let top = self.cap_center_at(y) as i64 - metrics.height as i64 / 2;
        Self::blit_bitmap(
            buf,
            img_w,
            img_h,
            left,
            top,
            metrics.width,
            metrics.height,
            &glyph.pixels,
            fg,
        );
    }

    fn blit(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i64,
        baseline: i64,
        c: char,
        fg: u32,
    ) {
        let Some(glyph) = self.glyph(c) else { return };
        let m = &glyph.metrics;
        let left = x + m.xmin as i64;
        // fontdue's y axis points up: the bitmap's bottom edge sits `ymin`
        // above the baseline, so in screen coordinates (y down) it is `- ymin`.
        let top = baseline - m.ymin as i64 - m.height as i64;
        Self::blit_bitmap(
            buf,
            img_w,
            img_h,
            left,
            top,
            m.width,
            m.height,
            &glyph.pixels,
            fg,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_bitmap(
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        left: i64,
        top: i64,
        width: usize,
        height: usize,
        pixels: &[u8],
        fg: u32,
    ) {
        let iw = img_w as i64;
        let ih = img_h as i64;
        let fg = fg & 0x00ff_ffff;
        for row in 0..height {
            let py = top + row as i64;
            if py < 0 || py >= ih {
                continue;
            }
            for col in 0..width {
                let px = left + col as i64;
                if px < 0 || px >= iw {
                    continue;
                }
                let Some(&alpha_u8) = pixels.get(row * width + col) else {
                    continue;
                };
                let alpha = alpha_u8 as u32;
                if alpha == 0 {
                    continue;
                }
                let idx = (py as usize)
                    .saturating_mul(img_w as usize)
                    .saturating_add(px as usize);
                let Some(slot) = buf.get_mut(idx) else {
                    continue;
                };
                if alpha == 255 {
                    *slot = fg;
                    continue;
                }
                *slot = blend_pixel(fg, *slot, alpha);
            }
        }
    }
}

/// sRGB code (0..=255) to linear light scaled to 0..=65535.
fn srgb_to_linear_table() -> &'static [u32; 256] {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (code, slot) in table.iter_mut().enumerate() {
            let c = code as f32 / 255.0;
            let linear = if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
            *slot = (linear * 65535.0).round().clamp(0.0, 65535.0) as u32;
        }
        table
    })
}

/// Nearest sRGB code for a linear-light value in 0..=65535.
fn linear_to_srgb(linear: u32) -> u32 {
    let table = srgb_to_linear_table();
    let above = table.partition_point(|&v| v < linear);
    match above {
        0 => 0,
        256.. => 255,
        i => {
            // Pick whichever neighbouring code is closer in linear light.
            if linear - table[i - 1] <= table[i] - linear {
                (i - 1) as u32
            } else {
                i as u32
            }
        }
    }
}

/// Blend `fg` over `dst` (both 0xRRGGBB) with glyph coverage `alpha` (0..=255).
///
/// Mixing happens in linear light instead of on gamma-encoded values. Plain
/// sRGB blending makes light text on a dark bar look thin and uneven; linear
/// blending keeps stroke weight consistent for every colour pair. Opaque and
/// empty coverage short-circuit, so only antialiased edge pixels pay for it.
fn blend_pixel(fg: u32, dst: u32, alpha: u32) -> u32 {
    let alpha = alpha.min(255);
    if alpha == 0 || fg & 0x00ff_ffff == dst & 0x00ff_ffff {
        return dst & 0x00ff_ffff;
    }
    if alpha == 255 {
        return fg & 0x00ff_ffff;
    }
    let table = srgb_to_linear_table();
    let inv = 255 - alpha;
    let mix = |shift: u32| {
        let f = table[((fg >> shift) & 0xff) as usize];
        let d = table[((dst >> shift) & 0xff) as usize];
        linear_to_srgb((f * alpha + d * inv + 127) / 255)
    };
    (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamma_blend_endpoints_and_identity() {
        assert_eq!(blend_pixel(0xffffff, 0x000000, 0), 0x000000);
        assert_eq!(blend_pixel(0xffffff, 0x000000, 255), 0xffffff);
        assert_eq!(blend_pixel(0x123456, 0x123456, 100), 0x123456);
        // Every sRGB code survives a round trip through linear light.
        for code in 0..=255u32 {
            assert_eq!(linear_to_srgb(srgb_to_linear_table()[code as usize]), code);
        }
    }

    #[test]
    fn gamma_blend_is_monotonic_and_keeps_light_text_weight() {
        let mut last = 0;
        for alpha in 0..=255 {
            let green = (blend_pixel(0xffffff, 0x000000, alpha) >> 8) & 0xff;
            assert!(green >= last);
            last = green;
        }
        // Half coverage of white on black is ~188 in sRGB, not the naive 128.
        let half = blend_pixel(0xffffff, 0x000000, 128) & 0xff;
        assert!((180..=195).contains(&half), "got {half}");
    }

    #[test]
    fn parses_fontconfig_match_output() {
        let (path, family) =
            parse_fc_match("/usr/share/fonts/TTF/DejaVuSans.ttf\tDejaVu Sans,DejaVu Sans Book\n")
                .expect("fc-match output");
        assert_eq!(path, PathBuf::from("/usr/share/fonts/TTF/DejaVuSans.ttf"));
        assert_eq!(family, "DejaVu Sans");
        assert!(parse_fc_match("").is_none());
        assert!(parse_fc_match("no separator").is_none());
        assert!(parse_fc_match("\tDejaVu Sans").is_none());
        assert!(parse_fc_match("/tmp/font.ttf\t").is_none());
    }

    #[test]
    fn dpi_helpers_handle_96_baseline() {
        assert!((dpi_scale(96.0) - 1.0).abs() < f32::EPSILON);
        assert!((dpi_scale(144.0) - 1.5).abs() < f32::EPSILON);
        assert!((dpi_scale(0.0) - 1.0).abs() < f32::EPSILON);
        assert!((dpi_scale(-10.0) - 1.0).abs() < f32::EPSILON);
        assert!((points_to_px(12.0, 96.0) - 16.0).abs() < f32::EPSILON);
    }

    #[test]
    fn parses_xft_pattern() {
        assert_eq!(
            parse_pattern("JetBrainsMono Nerd Font:size=12"),
            ("JetBrainsMono Nerd Font".to_string(), 12.0)
        );
        assert_eq!(parse_pattern("fixed"), ("fixed".to_string(), 12.0));
    }

    #[test]
    fn cap_center_uses_the_same_baseline_as_bar_text() {
        let Ok(font) = FontSet::load("DejaVu Sans:size=14") else {
            // Font availability varies across minimal CI images.
            return;
        };
        let baseline = font.baseline_y(32) as i64;
        let top = baseline - font.cap_ymin as i64 - font.cap_height as i64;
        assert_eq!(
            font.cap_center_y(32) as i64,
            top + font.cap_height as i64 / 2
        );
        assert!(font.cap_height > 0);
    }

    #[test]
    fn inline_icon_is_centered_on_text_cap_height() {
        let Ok(font) = FontSet::load("DejaVu Sans:size=14") else {
            // Font availability varies across minimal CI images.
            return;
        };
        let (width, height) = (40usize, 32usize);
        let mut pixels = vec![0u32; width * height];
        font.draw_icon_centered_on_cap(
            &mut pixels,
            width as u32,
            height as u32,
            8,
            14,
            14,
            'A',
            0x00ff_ffff,
        );

        let mut min_y = height;
        let mut max_y = 0usize;
        for y in 0..height {
            for x in 0..width {
                if pixels[y * width + x] != 0 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(max_y >= min_y, "expected the inline glyph to render");
        let ink_center = (min_y + max_y) as i32 / 2;
        assert!(
            (ink_center - font.cap_center_y(height as u32)).abs() <= 1,
            "icon ink centre {ink_center} should match text cap centre {}",
            font.cap_center_y(height as u32)
        );
    }

    #[test]
    fn popup_icon_aligns_with_the_cap_height_of_its_row_text() {
        let Ok(font) = FontSet::load("DejaVu Sans:size=14") else {
            // Font availability varies across minimal CI images.
            return;
        };
        let (width, height) = (40usize, 40usize);
        let text_top = 7i32;
        let mut pixels = vec![0u32; width * height];
        font.draw_icon_centered_on_text(
            &mut pixels,
            width as u32,
            height as u32,
            8,
            text_top,
            12,
            12,
            'A',
            0x00ff_ffff,
        );

        let mut min_y = height;
        let mut max_y = 0usize;
        for y in 0..height {
            for x in 0..width {
                if pixels[y * width + x] != 0 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(max_y >= min_y, "expected the popup glyph to render");
        let ink_center = (min_y + max_y) as i32 / 2;
        assert!(
            (ink_center - font.cap_center_at(text_top)).abs() <= 1,
            "icon ink centre {ink_center} should match row text cap centre {}",
            font.cap_center_at(text_top)
        );
    }

    #[test]
    fn loads_nerd_font_and_measures_glyphs() {
        if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=12") {
            assert!(font.height > 0);
            let plain = font.text_width("T");
            // Use a standard ASCII character instead of a Nerd Font glyph,
            // which may be stripped during upload or missing in fallback fonts.
            let glyph = font.text_width("g");
            assert!(plain > 0 && glyph > 0);
            assert!(font.text_width("TT") > plain);
        }
    }

    #[test]
    fn sized_load_overrides_pattern_size() {
        if let Ok(font) = FontSet::load_sized("JetBrainsMono Nerd Font:size=12", Some(16.0)) {
            assert!((font.size() - 16.0).abs() < f32::EPSILON);
            assert!(font.height >= 16);
        }
    }

    #[test]
    fn dpi_load_preserves_pixel_size_at_96_dpi() {
        if let Ok(font) =
            FontSet::load_with_dpi("JetBrainsMono Nerd Font:size=16", None, 96.0, false)
        {
            assert!((font.size() - 16.0).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn fitted_icons_fill_their_cell_and_are_cached() {
        if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=14") {
            let (w, h) = (32usize, 32usize);
            let ink = |c: char| {
                let mut buf = vec![0u32; w * h];
                font.draw_icon_fitted(&mut buf, w as u32, h as u32, 6, 6, 20, 20, c, 0x00ff_ffff);
                let mut min = (w, h);
                let mut max = (0usize, 0usize);
                for y in 0..h {
                    for x in 0..w {
                        if buf[y * w + x] != 0 {
                            min = (min.0.min(x), min.1.min(y));
                            max = (max.0.max(x), max.1.max(y));
                        }
                    }
                }
                (max.0 + 1 - min.0, max.1 + 1 - min.1)
            };
            // Two icons with different natural ink heights must both scale up
            // to the same 20px cell.
            for c in ['\u{f05a9}', '\u{f057e}', '\u{f05a8}', '\u{f0079}'] {
                let (iw, ih) = ink(c);
                assert!(
                    iw.max(ih) >= 19 && iw.max(ih) <= 20,
                    "icon {c:?} did not fill its cell: {iw}x{ih}"
                );
            }
            // A second draw of the same glyph reuses the cached bitmap.
            let first = font
                .icon_cache
                .borrow()
                .get(&('\u{f05a9}', 20, 20))
                .cloned()
                .expect("first draw must cache the scaled icon");
            let mut buf = vec![0u32; w * h];
            font.draw_icon_fitted(
                &mut buf,
                w as u32,
                h as u32,
                6,
                6,
                20,
                20,
                '\u{f05a9}',
                0x00ff_ffff,
            );
            let second = font
                .icon_cache
                .borrow()
                .get(&('\u{f05a9}', 20, 20))
                .cloned()
                .expect("second draw must reuse the cache");
            assert!(Rc::ptr_eq(
                first.as_ref().expect("cached icon"),
                second.as_ref().expect("cached icon")
            ));
        }
    }

    #[test]
    fn glyph_cache_hands_out_shared_bitmaps() {
        if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=12") {
            let a = font.glyph('A').expect("A should have a glyph");
            let b = font.glyph('A').expect("A should stay cached");
            assert!(std::rc::Rc::ptr_eq(&a, &b));
        }
    }
}
