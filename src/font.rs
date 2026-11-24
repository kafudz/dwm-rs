//! Xft-like text rendering in pure Rust.
//!
//! Upstream dwm renders the bar with Xft/FreeType. `x11rb` speaks only the core
//! X protocol, so this module loads the configured font with `fontdb`,
//! rasterises glyphs with `fontdue`, and blits the resulting 24-bit image with
//! `PutImage`. The public surface mirrors the small part of Xft that dwm uses:
//! text extents, a font height, and aligned text drawing.

use std::cell::RefCell;
use std::collections::HashMap;

use anyhow::{anyhow, Result};
use fontdb::{Database, Family, Query};
use fontdue::{Font, FontSettings, Metrics};

/// Parsed Xft-style pattern: family name and pixel size.
pub fn parse_pattern(pattern: &str) -> (String, f32) {
    let mut family = String::new();
    let mut size = 12.0f32;
    for field in pattern.split(':') {
        if let Some(value) = field.strip_prefix("size=") {
            if let Ok(parsed) = value.parse::<f32>() {
                if parsed > 0.0 {
                    size = parsed;
                }
            }
        } else if family.is_empty() && !field.is_empty() {
            family = field.to_string();
        }
    }
    (family, size)
}

#[derive(Clone)]
struct Glyph {
    metrics: Metrics,
    pixels: Vec<u8>,
}

/// A small font set: the requested face plus fallbacks for missing glyphs.
pub struct FontSet {
    fonts: Vec<Font>,
    px: f32,
    /// Equivalent of Xft's `font->height`, used for padding and bar metrics.
    pub height: u32,
    /// Equivalent of Xft's `font->ascent`, used for the baseline.
    pub ascent: i32,
    cache: RefCell<HashMap<char, Option<Glyph>>>,
}

impl FontSet {
    /// Load `pattern` from the system font database. Falls back to a generic
    /// sans-serif face so the WM never dies just because a font is missing.
    pub fn load(pattern: &str) -> Result<Self> {
        let (family, px) = parse_pattern(pattern);
        let mut db = Database::new();
        db.load_system_fonts();

        let mut candidates = vec![family.clone()];
        if !family.is_empty() && !family.contains("Mono") {
            candidates.push(format!("{family} Mono"));
        }
        candidates.extend([
            "JetBrainsMono Nerd Font".to_string(),
            "VictorMono Nerd Font".to_string(),
            "monospace".to_string(),
            "sans-serif".to_string(),
            "DejaVu Sans".to_string(),
        ]);

        let mut ids = Vec::new();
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

        let fonts: Vec<Font> = ids
            .into_iter()
            .filter_map(|id| {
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
            })
            .collect();
        if fonts.is_empty() {
            return Err(anyhow!("failed to rasterise font {pattern:?}"));
        }

        // Derive the same three numbers Xft exposes: ascent, descent and the
        // line height used by `drw->fonts->h` in upstream's bar code.
        let sample = "Hxg123";
        let mut ascent = 0i32;
        let mut descent = 0i32;
        for c in sample.chars() {
            let m = fonts[0].metrics(c, px);
            if m.width == 0 {
                continue;
            }
            ascent = ascent.max(m.ymin + m.height as i32);
            descent = descent.max(-m.ymin);
        }
        let height = (ascent + descent + 1).max(px.ceil() as i32).max(1) as u32;
        Ok(Self {
            fonts,
            px,
            height,
            ascent: ascent.max(1),
            cache: RefCell::new(HashMap::new()),
        })
    }

    fn glyph(&self, c: char) -> Option<Glyph> {
        if let Some(g) = self.cache.borrow().get(&c) {
            return g.clone();
        }
        let found = self.fonts.iter().find_map(|font| {
            if font.lookup_glyph_index(c) == 0 {
                return None;
            }
            let (metrics, pixels) = font.rasterize(c, self.px);
            Some(Glyph { metrics, pixels })
        });
        self.cache.borrow_mut().insert(c, found.clone());
        found
    }

    /// Rounded advance width of a single codepoint.
    pub fn advance(&self, c: char) -> u32 {
        match self.glyph(c) {
            Some(g) => g.metrics.advance_width.round().max(0.0) as u32,
            None => (self.px * 0.6).round().max(1.0) as u32,
        }
    }

    /// Width of `text` in pixels, matching Xft's rounded `xOff` extents.
    pub fn text_width(&self, text: &str) -> u32 {
        text.chars().map(|c| self.advance(c)).sum()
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
        for dy in 0..h as i32 {
            let py = y + dy;
            if py < 0 || py >= img_h as i32 {
                continue;
            }
            for dx in 0..w as i32 {
                let px = x + dx;
                if px < 0 || px >= img_w as i32 {
                    continue;
                }
                buf[py as usize * img_w as usize + px as usize] = color & 0x00ff_ffff;
            }
        }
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
        let right = x + width as i32;
        let mut cx = x + lpad as i32;
        let baseline = y + (img_h as i32 - self.height as i32) / 2 + self.ascent;
        let fg = fg & 0x00ff_ffff;

        for c in text.chars() {
            let advance = self.advance(c) as i32;
            if cx + advance > right {
                // Upstream replaces the overflowing tail with an ellipsis.
                for e in "...".chars() {
                    let ea = self.advance(e) as i32;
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
        right
    }

    fn blit(
        &self,
        buf: &mut [u32],
        img_w: u32,
        img_h: u32,
        x: i32,
        baseline: i32,
        c: char,
        fg: u32,
    ) {
        let Some(glyph) = self.glyph(c) else { return };
        let m = &glyph.metrics;
        let left = x + m.xmin;
        let top = baseline + m.ymin - m.height as i32;
        for row in 0..m.height {
            let py = top + row as i32;
            if py < 0 || py >= img_h as i32 {
                continue;
            }
            for col in 0..m.width {
                let px = left + col as i32;
                if px < 0 || px >= img_w as i32 {
                    continue;
                }
                let alpha = glyph.pixels[row * m.width + col] as u32;
                if alpha == 0 {
                    continue;
                }
                let idx = py as usize * img_w as usize + px as usize;
                if alpha == 255 {
                    buf[idx] = fg;
                    continue;
                }
                let dst = buf[idx];
                let inv = 255 - alpha;
                let mix = |shift: u32| {
                    (((fg >> shift) & 0xff) * alpha + ((dst >> shift) & 0xff) * inv) / 255
                };
                buf[idx] = (mix(16) << 16) | (mix(8) << 8) | mix(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xft_pattern() {
        assert_eq!(
            parse_pattern("JetBrainsMono Nerd Font:size=12"),
            ("JetBrainsMono Nerd Font".to_string(), 12.0)
        );
        assert_eq!(parse_pattern("fixed"), ("fixed".to_string(), 12.0));
    }

    #[test]
    fn loads_nerd_font_and_measures_glyphs() {
        if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=12") {
            assert!(font.height > 0);
            let plain = font.text_width("T");
            let glyph = font.text_width("");
            assert!(plain > 0 && glyph > 0);
            assert!(font.text_width("TT") > plain);
        }
    }
}
