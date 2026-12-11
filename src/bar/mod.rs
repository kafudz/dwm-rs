//! Bar drawing with Xft-equivalent TrueType rendering in pure Rust.
//!
//! Upstream dwm rasterises text with Xft/FreeType. This module loads the same
//! Fontconfig pattern with `fontdb`, rasterises glyphs with `fontdue`, and
//! uploads the finished bar as a 24-bit `PutImage`. No C code or unsafe FFI is
//! involved.
//!
//! CPU-stability notes:
//! * The pixel scratch buffer and the X upload image are reused across
//!   redraws, so a bar redraw allocates nothing while the size is unchanged.
//! * `write_pixels` writes whole scanlines in the server's native byte order
//!   with the order decision hoisted out of the per-pixel loop.
//! * There is deliberately **no** "skip redraw if unchanged" cache here: the
//!   bar is repainted from `Expose` events, and skipping those would leave a
//!   damaged region blank forever.

use std::cell::RefCell;

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::{BitsPerPixel, Image, ImageOrder};
use x11rb::protocol::xproto::{
    AtomEnum, BackingStore, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::clock::{
    clock_text_parts, CAPS_ICON, CAPS_ICON_SIZE, CLOCK_ICON, CLOCK_ICON_GAP, CLOCK_ICON_SIZE,
    LAUNCHER_GAP, LAUNCHER_ICON_SIZE, LAUNCHER_LABEL, LAUNCHER_NETWORK_GAP,
};
use crate::config::Config;
use crate::font::{dpi_scale, FontSet};
use crate::modules::{
    layout_modules_with_priority_and_centering, Alignment, ModulePlacement, ModuleValue,
};
use crate::monitor::Monitor;
use crate::network::{status_label_foreground, status_label_kind, StatusIcon};
use crate::present;

/// `WM_CLASS` advertised by every bar window.
pub const BAR_WM_CLASS: &[u8] = b"dwm-rs\0dwm-rs\0";
/// Upstream `STATUSGAP` from `dwm.c`.
pub const STATUS_GAP: u32 = 7;
/// Horizontal gap between independently rendered status modules.
pub const MODULE_GAP: u32 = 5;

/// Horizontal inset inside each textual status control at 96 DPI.
const STATUS_LABEL_PAD_X: u32 = 5;
/// Spacing between adjacent textual status controls at 96 DPI.
const STATUS_LABEL_GAP: u32 = 8;
/// Small leading inset before the status-label cluster at 96 DPI.
const STATUS_LABEL_LEFT_PAD: u32 = 2;
/// Right inset after the final status label (the bar's right padding), at 96 DPI.
const STATUS_LABEL_RIGHT_PAD: u32 = 9;
/// Accent line drawn at the top of the bar above the active popup label.
const POPUP_OVERLINE_HEIGHT: u32 = 2;
/// Vertical inset of that accent line; it hugs the bar's top edge.
const POPUP_OVERLINE_Y: i32 = 0;

/// Which bar control opened the active popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupAnchor {
    Clock,
    Launcher,
    Status(StatusIcon),
}

/// Shared geometry for the dynamic center group. `clock_span` is the clock's
/// clickable/rendered box; `tray_clock_right` is the visible clock edge used
/// to place the tray. It is `None` when the tray cannot fit without overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CenterModuleLayout {
    /// Optional Caps Lock icon cell, placed before the clock as part of the
    /// same dynamically centred group.
    pub caps_span: Option<(i32, u32)>,
    /// Clickable/rendered clock box.
    pub clock_span: (i32, u32),
    /// Visible right edge of the clock content, used to anchor the tray.
    pub tray_clock_right: Option<i32>,
}

mod draw;
mod layout;

use self::layout::*;

pub struct Bar {
    pub gc: Gcontext,
    /// Main font, used for the clock/status text and the bar height.
    pub font: FontSet,
    /// Optional separate font for workspace/tag numbers. `None` means the
    /// labels share `font`, as in upstream.
    workspace_font: Option<FontSet>,
    /// Optional separate font for the layout icons. `None` inherits `font`.
    layout_font: Option<FontSet>,
    /// Effective display DPI (96.0 = 1.0x).
    pub dpi: f32,
    /// Combined DPI and configured-bar-height scale for bar dimensions.
    scale: f32,
    pub height: u32,
    /// Advance width of `M`, kept for callers that need a single-cell width.
    pub char_width: u32,
    depth: u8,
    /// Scratch frame reused across redraws so drawing a bar does not allocate
    /// a fresh multi-kilobyte buffer every time.
    pixel_buf: RefCell<Vec<u32>>,
    /// Upload buffer, reused while the bar keeps the same dimensions.
    image: RefCell<Option<Image<'static>>>,
}

impl Bar {
    pub fn create(conn: &RustConnection, screen_num: usize, config: &Config) -> Result<Self> {
        let dpi = if config.dpi.is_finite() && config.dpi > 0.0 {
            config.dpi
        } else {
            crate::config::DEFAULT_DPI
        };
        let bar_scale = config.bar_scale();
        // Every bar font follows the same ratio as the configured bar height.
        let scale = dpi_scale(dpi) * bar_scale;

        let font = FontSet::load_with_dpi(
            config.font,
            Some(scaled_font_size(config.font, None, bar_scale)),
            dpi,
            false,
        )?;

        // Workspace numbers can use a different face and/or size. An empty
        // pattern inherits the main face, which is the upstream behaviour.
        let workspace_pattern = if config.workspace_font.is_empty() {
            config.font
        } else {
            config.workspace_font
        };
        let workspace_font =
            if workspace_pattern == config.font && config.workspace_font_size.is_none() {
                None
            } else {
                Some(FontSet::load_with_dpi(
                    workspace_pattern,
                    Some(scaled_font_size(
                        workspace_pattern,
                        config.workspace_font_size,
                        bar_scale,
                    )),
                    dpi,
                    false,
                )?)
            };
        let layout_font = if config.layout_font.is_empty() || config.layout_font == config.font {
            None
        } else {
            Some(FontSet::load_with_dpi(
                config.layout_font,
                Some(scaled_font_size(config.layout_font, None, bar_scale)),
                dpi,
                false,
            )?)
        };

        // Upstream uses the configured height verbatim (scaled by DPI); zero
        // requests the font-derived height (`lrpad + 2`).
        let height = if config.bar_height > 0 {
            ((config.bar_height as f32) * dpi_scale(dpi))
                .round()
                .max(1.0) as u32
        } else {
            font.height + 2
        };
        let char_width = font.text_width("M").max(1);

        // No indexing panic on a bad screen number.
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;

        let gc = conn.generate_id()?;
        // One GC for every bar window. It is created against the root so that
        // adding a second monitor does not re-create the same GC id (which the
        // server rejects with BadIDChoice). Bar windows copy the root's depth.
        conn.create_gc(gc, screen.root, &CreateGCAux::new())?;
        let depth = screen.root_depth;

        Ok(Self {
            gc,
            font,
            workspace_font,
            layout_font,
            dpi,
            scale,
            height,
            char_width,
            depth,
            pixel_buf: RefCell::new(Vec::new()),
            image: RefCell::new(None),
        })
    }

    /// Scale a baseline bar dimension by DPI and configured bar height.
    pub(crate) fn scaled_px(&self, base_px: u32) -> u32 {
        if base_px == 0 {
            return 0;
        }
        ((base_px as f32) * self.scale).round().max(1.0) as u32
    }

    /// Font used for the workspace/tag numbers.
    fn workspace_font(&self) -> &FontSet {
        self.workspace_font.as_ref().unwrap_or(&self.font)
    }

    /// Upstream `lrpad`: the font height used for text padding and `TEXTW()`.
    pub fn lrpad(&self) -> u32 {
        self.font.height
    }

    /// Padding for workspace/tag labels, which may use their own size.
    pub fn workspace_lrpad(&self) -> u32 {
        self.workspace_font().height
    }

    pub fn text_width(&self, text: &str) -> u32 {
        self.font.text_width(text)
    }

    /// Compute the exact module rectangles used by both drawing and X11
    /// button dispatch. Widths include the same horizontal padding as the
    /// renderer, preventing visual/hitbox drift.
    pub(crate) fn module_gap(&self) -> u32 {
        self.scaled_px(MODULE_GAP)
    }

    pub fn status_module_placements(
        &self,
        modules: &[ModuleValue],
        left: i32,
        right: i32,
    ) -> Option<Vec<ModulePlacement>> {
        self.status_module_placements_with_centering(modules, left, right, true)
    }

    /// Calculate status-module rectangles with the configured center policy.
    /// The mouse dispatcher uses the same method and flag as the renderer.
    pub fn status_module_placements_with_centering(
        &self,
        modules: &[ModuleValue],
        left: i32,
        right: i32,
        dynamic_center: bool,
    ) -> Option<Vec<ModulePlacement>> {
        let widths: Vec<u32> = modules
            .iter()
            .map(|module| self.text_width(&module.text).saturating_add(self.lrpad()))
            .collect();
        let alignments: Vec<Alignment> = modules.iter().map(|module| module.alignment).collect();
        let priorities: Vec<u8> = modules.iter().map(|module| module.priority).collect();
        layout_modules_with_priority_and_centering(
            &widths,
            &alignments,
            &priorities,
            left,
            right,
            self.module_gap(),
            dynamic_center,
        )
    }

    /// Width of workspace/tag text, honouring the workspace font size.
    pub fn workspace_text_width(&self, text: &str) -> u32 {
        self.workspace_font().text_width(text)
    }

    /// Font used for the tile/float/monocle layout icons.
    fn layout_font(&self) -> &FontSet {
        self.layout_font.as_ref().unwrap_or(&self.font)
    }

    /// Width of layout icon text, honouring the layout font.
    pub fn layout_text_width(&self, text: &str) -> u32 {
        self.layout_font().text_width(text)
    }

    /// Padding for layout icons, which may use their own size.
    pub fn layout_lrpad(&self) -> u32 {
        self.layout_font().height
    }

    /// Horizontal padding inside each status text label.
    fn status_label_pad_x(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_PAD_X)
            .min(self.height.max(1) / 2)
    }

    /// Gap between adjacent status labels.
    fn status_label_gap(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_GAP).min(self.height.max(1) / 2)
    }

    /// Small leading inset before the status-label cluster.
    fn status_label_left_pad(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_LEFT_PAD)
    }

    /// Trailing inset after the last status label.
    fn status_label_right_pad(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_RIGHT_PAD)
    }

    fn clock_icon_size(&self) -> u32 {
        fit_icon_cell_size(
            self.scaled_px(CLOCK_ICON_SIZE),
            self.height,
            self.scaled_px(6),
        )
    }

    fn clock_icon_gap(&self) -> u32 {
        self.scaled_px(CLOCK_ICON_GAP)
    }

    /// Width of the "MENU" launcher button: the measured label in the bar
    /// font (never narrower than the legacy icon cell). Drawing and mouse
    /// hit-testing both use this width.
    fn launcher_label_width(&self) -> u32 {
        self.font
            .text_width(LAUNCHER_LABEL)
            .max(self.scaled_px(LAUNCHER_ICON_SIZE))
    }

    pub(crate) fn caps_icon_size(&self) -> u32 {
        fit_icon_cell_size(
            self.scaled_px(CAPS_ICON_SIZE),
            self.height,
            self.scaled_px(6),
        )
    }

    /// Boxes for legacy Caps Lock and launcher controls before the status-label
    /// cluster. Drawing and click hit-testing share these exact spans.
    fn status_icon_prefix_spans(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
        systray_width: u32,
        config: &Config,
        caps_active: bool,
    ) -> ((i32, u32), (i32, u32)) {
        let tray_width = if config.systray_after_caps_lock_active() {
            systray_width
        } else {
            0
        };
        // Hidden while Caps Lock is inactive: zero width, so the span
        // collapses to its right edge and the launcher keeps its place.
        let caps_size = if caps_active {
            self.caps_icon_size()
        } else {
            0
        };
        status_icon_prefix_spans_for(
            network_span.map(|(nx, _)| nx),
            status_x,
            self.status_label_left_pad(),
            self.scaled_px(LAUNCHER_GAP),
            self.scaled_px(LAUNCHER_NETWORK_GAP),
            caps_size,
            self.launcher_label_width(),
            tray_width,
            self.scaled_px(config.systray_network_gap),
            self.scaled_px(LAUNCHER_GAP),
        )
    }

    /// Box `(x, width)` of the Caps Lock indicator, left of the optional tray.
    pub fn caps_span(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
        systray_width: u32,
        config: &Config,
        caps_active: bool,
    ) -> (i32, u32) {
        self.status_icon_prefix_spans(network_span, status_x, systray_width, config, caps_active)
            .0
    }

    /// Box `(x, width)` of the launcher button, right of the optional tray and
    /// left of the first status label. `None` when text rendering is disabled.
    pub fn launcher_span_for_status(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
        systray_width: u32,
        config: &Config,
        caps_active: bool,
    ) -> Option<(i32, u32)> {
        Some(
            self.status_icon_prefix_spans(
                network_span,
                status_x,
                systray_width,
                config,
                caps_active,
            )
            .1,
        )
    }

    /// Width of the right-aligned status-label cluster. Measurements use the
    /// main bar font so the visible text and clickable cells stay in lockstep.
    pub fn status_labels_width(&self, text: &str) -> u32 {
        let content = status_labels_width_for(
            text,
            self.status_label_pad_x(),
            self.status_label_gap(),
            |label| self.font.text_width(label),
        );
        if content == 0 {
            0
        } else {
            content
                .saturating_add(self.status_label_left_pad())
                .saturating_add(self.status_label_right_pad())
        }
    }

    /// Right-aligned span `(x, width)` of the status-label cluster.
    pub fn network_span(&self, right: i32, text: &str) -> Option<(i32, u32)> {
        let w = self.status_labels_width(text);
        if w == 0 {
            return None;
        }
        let x = right.saturating_sub(w.min(i32::MAX as u32) as i32);
        (x >= 0).then_some((x, w))
    }

    /// Box `(x, width)` of the `index`-th status label.
    pub fn status_label_span(
        &self,
        span: (i32, u32),
        text: &str,
        index: usize,
    ) -> Option<(i32, u32)> {
        status_label_span_for(
            span,
            text,
            index,
            self.status_label_pad_x(),
            self.status_label_gap(),
            self.status_label_left_pad(),
            |label| self.font.text_width(label),
        )
    }

    /// Index of the status label nearest to `x`.
    pub fn status_label_index_at(&self, span: (i32, u32), text: &str, x: i32) -> Option<usize> {
        status_label_index_at_for(
            span,
            text,
            x,
            self.status_label_pad_x(),
            self.status_label_gap(),
            self.status_label_left_pad(),
            |label| self.font.text_width(label),
        )
    }

    /// Draw status labels using the same font metrics as the bar's other text.
    /// Each label is padded, baseline-aligned, and measured by `text_width`.
    #[allow(clippy::too_many_arguments)]
    fn draw_status_labels(
        &self,
        pixels: &mut [u32],
        width: u32,
        height: u32,
        x: i32,
        text: &str,
        fg: u32,
    ) {
        let pad_x = self.status_label_pad_x();
        let gap = self.status_label_gap();
        let font = &self.font;
        let mut cx = x.saturating_add(self.status_label_left_pad() as i32);
        for label in text.split_whitespace() {
            let label_width = font.text_width(label);
            let cell_width = label_width.saturating_add(pad_x.saturating_mul(2));
            let color = status_label_foreground(label, fg);
            font.draw_text(
                pixels, width, height, cx, 0, cell_width, pad_x, label, color,
            );
            cx = cx
                .saturating_add(cell_width.min(i32::MAX as u32) as i32)
                .saturating_add(gap.min(i32::MAX as u32) as i32);
        }
    }

    /// Horizontal span `(x, width)` of the clock box, centred on a bar of
    /// `full_width` pixels. `None` when there is no clock text. The box is the
    /// rendered clock content plus `lrpad`, like every other bar label.
    fn clock_span_width(&self, text: &str) -> Option<u32> {
        if text.is_empty() {
            return None;
        }
        let content_width = match clock_text_parts(text) {
            Some((tail, _)) => clock_overline_width_scaled(
                self.workspace_text_width(tail),
                self.clock_icon_size(),
                self.clock_icon_gap(),
            ),
            None => self.workspace_text_width(text),
        };
        Some(content_width.saturating_add(self.workspace_lrpad()))
    }

    /// Horizontal clock span centered inside an available bar interval. The
    /// renderer and click handler use this same geometry so the clock remains
    /// clickable after the centered system tray takes the monitor midpoint.
    pub fn clock_span_in_region(&self, left: i32, right: i32, text: &str) -> Option<(i32, u32)> {
        centered_span(self.clock_span_width(text)?, left, right)
    }

    /// Horizontal span of the clock centered on the full bar. Kept for callers
    /// that do not need to reserve another centered element.
    pub fn clock_span(&self, full_width: u32, text: &str) -> Option<(i32, u32)> {
        self.clock_span_in_region(0, full_width.min(i32::MAX as u32) as i32, text)
    }

    /// Position the clock and (when active) its tray as one dynamically sized
    /// center module. It is anchored to the full bar midpoint and shifts left
    /// only when right-side controls encroach. All callers (drawing, tray
    /// placement, and mouse hit-testing) use this same geometry.
    pub fn center_module_layout(
        &self,
        left: i32,
        right: i32,
        full_width: u32,
        text: &str,
        tray_width: u32,
        tray_gap: u32,
    ) -> Option<CenterModuleLayout> {
        center_module_layout_for(
            self.clock_span_width(text)?,
            self.workspace_lrpad(),
            left,
            right,
            full_width,
            tray_width,
            tray_gap,
        )
    }

    /// Position Caps Lock, clock and systray as one dynamic centred group.
    /// `caps_gap` is the visible gap from the Caps cell to the clock content.
    pub fn center_module_layout_with_caps(
        &self,
        left: i32,
        right: i32,
        full_width: u32,
        text: &str,
        tray_width: u32,
        tray_gap: u32,
        caps_width: u32,
        caps_gap: u32,
    ) -> Option<CenterModuleLayout> {
        // The Caps Lock cell only exists while Caps Lock is active; with
        // width zero the group layout drops it (and its gap) entirely, so
        // the clock centres in the space the indicator would have taken.
        let caps_width = if clock_text_parts(text).is_some_and(|(_, caps)| caps) {
            caps_width
        } else {
            0
        };
        center_module_layout_for_group(
            self.clock_span_width(text)?,
            self.workspace_lrpad(),
            left,
            right,
            full_width,
            tray_width,
            tray_gap,
            caps_width,
            caps_gap,
        )
    }

    /// Right edge of visible clock text for an already-resolved clickable span.
    pub fn clock_text_right_for_span(&self, span: (i32, u32)) -> i32 {
        let box_right = span.0.saturating_add(span.1.min(i32::MAX as u32) as i32);
        clock_visible_right(box_right, self.workspace_lrpad())
    }

    /// Right edge of the visible clock content, excluding the trailing half of
    /// the workspace-font padding. The systray uses this anchor so its configured
    /// gap is measured from the clock text rather than the wider click box.
    pub fn clock_text_right(&self, full_width: u32, text: &str) -> Option<i32> {
        Some(self.clock_text_right_for_span(self.clock_span(full_width, text)?))
    }

    pub fn create_window(
        &self,
        conn: &RustConnection,
        window: Window,
        root: Window,
        width: u32,
        x: i32,
        y: i32,
        bg: u32,
    ) -> Result<()> {
        let w_u16 = width.min(u16::MAX as u32) as u16;
        let h_u16 = self.height.min(u16::MAX as u32) as u16;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            w_u16,
            h_u16,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            // Like upstream, the bar is override-redirect: it must never be
            // picked up by `scan()` and managed (tiled) as a normal client.
            &CreateWindowAux::new()
                .background_pixel(bg)
                // Keep the finished frame in the server when the bar is
                // briefly covered, so an Expose restores it instead of
                // flashing the background before the next Present.
                .backing_store(BackingStore::ALWAYS)
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
        )?;
        // Keep the class hint byte-for-byte compatible with upstream's
        // `dwm`/`dwm` bar windows.
        conn.change_property(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            8,
            u32::try_from(BAR_WM_CLASS.len()).unwrap_or(0),
            BAR_WM_CLASS,
        )?;
        Ok(())
    }
}

/// Copy a 24-bit frame into an X11 `Image` in the server's native layout.
///
/// `Image::put_pixel` recomputes the stride and re-checks the `Cow` on every
/// call; writing whole rows in bulk is measurably cheaper for a full-width
/// bar. The common 32/24-bpp layouts are written per row with the byte order
/// decided once per row (not per pixel); anything else falls back to the
/// correctness-first path. Rows are bounds-checked individually so a
/// malformed image skips instead of panicking the WM.
pub(crate) fn write_pixels(image: &mut Image<'_>, pixels: &[u32]) {
    let width = image.width() as usize;
    let height = image.height() as usize;
    if width == 0 || height == 0 || pixels.len() < width * height {
        return;
    }
    let row_bytes = image.data().len() / height;
    let lsb = matches!(image.byte_order(), ImageOrder::LsbFirst);
    match image.bits_per_pixel() {
        BitsPerPixel::B32 => {
            let data = image.data_mut();
            for y in 0..height {
                let src = &pixels[y * width..(y + 1) * width];
                let start = y * row_bytes;
                let Some(row) = data.get_mut(start..start + width * 4) else {
                    continue;
                };
                if lsb {
                    for (dst, &pixel) in row.chunks_exact_mut(4).zip(src) {
                        dst.copy_from_slice(&pixel.to_le_bytes());
                    }
                } else {
                    for (dst, &pixel) in row.chunks_exact_mut(4).zip(src) {
                        dst.copy_from_slice(&pixel.to_be_bytes());
                    }
                }
            }
        }
        BitsPerPixel::B24 => {
            let data = image.data_mut();
            for y in 0..height {
                let src = &pixels[y * width..(y + 1) * width];
                let start = y * row_bytes;
                let Some(row) = data.get_mut(start..start + width * 3) else {
                    continue;
                };
                if lsb {
                    for (dst, &pixel) in row.chunks_exact_mut(3).zip(src) {
                        dst.copy_from_slice(&[
                            pixel as u8,
                            (pixel >> 8) as u8,
                            (pixel >> 16) as u8,
                        ]);
                    }
                } else {
                    for (dst, &pixel) in row.chunks_exact_mut(3).zip(src) {
                        dst.copy_from_slice(&[
                            (pixel >> 16) as u8,
                            (pixel >> 8) as u8,
                            pixel as u8,
                        ]);
                    }
                }
            }
        }
        _ => {
            for y in 0..height {
                let src = &pixels[y * width..(y + 1) * width];
                for (x, &pixel) in src.iter().enumerate() {
                    image.put_pixel(x as u16, y as u16, pixel);
                }
            }
        }
    }
}

/// Truncate to at most `max_chars` characters (ASCII status text by contract).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::LAUNCHER_ICON;

    #[test]
    fn bar_class_matches_dwm_rs_name() {
        assert_eq!(BAR_WM_CLASS, b"dwm-rs\0dwm-rs\0");
    }

    #[test]
    fn loads_nerd_font_for_bar() {
        let config = &crate::config::DEFAULT_CONFIG;
        // No usable font in this environment (bare CI image): skip, like
        // the font.rs tests, instead of failing the suite.
        let Ok(font) = FontSet::load_with_dpi(config.font, None, config.dpi, false) else {
            return;
        };
        assert!(font.height > 0);
        assert!(font.text_width("T") > 0);
        assert!(font.text_width("TT") > font.text_width("T"));
    }

    #[test]
    fn workspace_font_pattern_loads_at_configured_size() {
        let config = &crate::config::DEFAULT_CONFIG;
        let Ok(font) = FontSet::load_with_dpi(
            config.workspace_font,
            config.workspace_font_size,
            config.dpi,
            false,
        ) else {
            return;
        };
        let expected_size =
            (scaled_font_size(config.workspace_font, config.workspace_font_size, 1.0)
                * dpi_scale(config.dpi))
            .round()
            .max(1.0);
        assert!((font.size() - expected_size).abs() < 0.01);
        assert!(font.text_width("1") > 0);
    }

    #[test]
    fn layout_font_pattern_loads_at_configured_size() {
        let config = &crate::config::DEFAULT_CONFIG;
        let Ok(font) = FontSet::load_with_dpi(config.layout_font, None, config.dpi, false) else {
            return;
        };
        let expected_size = (scaled_font_size(config.layout_font, None, 1.0)
            * dpi_scale(config.dpi))
        .round()
        .max(1.0);
        assert!((font.size() - expected_size).abs() < 0.01);
        assert!(font.text_width("T") > 0);
    }

    #[test]
    fn layout_symbols_render_a_glyph_wider_than_the_letter_alone() {
        let config = &crate::config::DEFAULT_CONFIG;
        let Ok(font) = FontSet::load(config.layout_font) else {
            return;
        };
        for kind in [
            crate::layout::LayoutKind::Clockwise,
            crate::layout::LayoutKind::Floating,
            crate::layout::LayoutKind::Monocle,
            crate::layout::LayoutKind::ClockwiseGaps,
        ] {
            let symbol = kind.symbol();
            let letter = &symbol[symbol.chars().next().expect("glyph").len_utf8()..];
            assert!(font.text_width(symbol) > font.text_width(letter));
        }
    }

    #[test]
    fn clock_launcher_and_caps_cells_are_14px_and_shrink_for_short_bars() {
        assert_eq!(fit_icon_cell_size(14, 36, 6), 14);
        assert_eq!(fit_icon_cell_size(14, 24, 6), 14);
        assert_eq!(fit_icon_cell_size(16, 4, 6), 1);
    }

    #[test]
    fn clock_span_centers_on_the_full_bar() {
        assert_eq!(centered_span(120, 0, 1920), Some((900, 120)));
        assert_eq!(centered_span(120, 300, 760), Some((470, 120)));
        assert_eq!(centered_span(120, 200, 300), None);
        assert_eq!(centered_span(120, 760, 300), None);
    }

    #[test]
    fn dynamic_center_module_centres_clock_and_tray_on_monitor_midpoint() {
        // 124 px of visible clock content, a 10 px gap, and a 200 px tray.
        let layout = center_module_layout_for(140, 16, 200, 1600, 1600, 200, 10).unwrap();
        assert_eq!(layout.caps_span, None);
        assert_eq!(layout.clock_span, (625, 140));
        assert_eq!(layout.tray_clock_right, Some(757));
        let tray_left = layout.tray_clock_right.unwrap() + 10;
        let group_left = layout.clock_span.0 + 8;
        let group_right = tray_left + 200;
        assert_eq!((group_left + group_right) / 2, 800);

        // A wider tray moves the clock left by half the width increase, while
        // the combined clock/tray group remains centred on the monitor.
        let wider = center_module_layout_for(140, 16, 200, 1600, 1600, 300, 10).unwrap();
        assert_eq!(wider.clock_span, (575, 140));
        let wider_tray_left = wider.tray_clock_right.unwrap() + 10;
        let wider_group_left = wider.clock_span.0 + 8;
        let wider_group_right = wider_tray_left + 300;
        assert_eq!((wider_group_left + wider_group_right) / 2, 800);
    }

    #[test]
    fn dynamic_center_module_shifts_left_for_right_controls_and_never_right_for_left_prefix() {
        let centered = center_module_layout_for(140, 16, 200, 1600, 1600, 200, 10).unwrap();
        let right_controls_grow =
            center_module_layout_for(140, 16, 200, 900, 1600, 200, 10).unwrap();
        assert!(right_controls_grow.clock_span.0 < centered.clock_span.0);

        // A wider workspace/layout prefix must not shift the center group right.
        // If it blocks the full legacy clock/tray group, hide the tray and
        // keep the clock at its monitor-centered position where possible.
        let wider_left = center_module_layout_for(140, 16, 700, 1600, 1600, 200, 10).unwrap();
        assert_eq!(wider_left.tray_clock_right, None);
        assert_eq!(wider_left.clock_span, (730, 140));
    }

    #[test]
    fn dynamic_center_group_centres_caps_clock_and_tray_together() {
        let layout =
            center_module_layout_for_group(140, 16, 180, 1400, 1600, 200, 10, 14, 10).unwrap();
        let caps = layout
            .caps_span
            .expect("Caps Lock belongs to the centre group");
        let clock_visible_left = layout.clock_span.0 + 8;
        let clock_visible_right = layout.tray_clock_right.unwrap();
        let tray_left = clock_visible_right + 10;
        let group_left = caps.0;
        let group_right = tray_left + 200;
        assert_eq!((group_left + group_right) / 2, 800);
        assert_eq!(caps.0 + caps.1 as i32 + 10, clock_visible_left);
    }

    #[test]
    fn dynamic_center_group_shifts_left_when_right_controls_encroach() {
        let centred =
            center_module_layout_for_group(140, 16, 180, 1400, 1600, 200, 10, 14, 10).unwrap();
        let crowded =
            center_module_layout_for_group(140, 16, 180, 900, 1600, 200, 10, 14, 10).unwrap();

        let centred_caps = centred.caps_span.expect("centred Caps Lock cell");
        let crowded_caps = crowded.caps_span.expect("shifted Caps Lock cell");
        assert!(crowded_caps.0 < centred_caps.0);

        let clock_right = crowded.tray_clock_right.expect("clock tray anchor");
        let tray_left = clock_right + 10;
        let tray_right = tray_left + 200;
        // The dynamic group moves left only far enough to preserve the
        // configured 10 px clearance before the right-side controls.
        assert_eq!(tray_right + 10, 900);
        assert_eq!(crowded.clock_span.0 + 8, crowded_caps.0 + 14 + 10);
    }

    #[test]
    fn dynamic_center_group_keeps_caps_and_clock_when_tray_does_not_fit() {
        let layout =
            center_module_layout_for_group(140, 16, 180, 500, 1600, 260, 10, 14, 10).unwrap();
        assert!(layout.caps_span.is_some());
        assert!(layout.tray_clock_right.is_none());
        assert!(layout.clock_span.0 < 760);
    }

    #[test]
    fn dynamic_center_group_falls_back_to_clock_when_caps_pair_does_not_fit() {
        let layout =
            center_module_layout_for_group(140, 16, 710, 850, 1600, 300, 10, 14, 10).unwrap();
        assert!(layout.caps_span.is_none());
        assert!(layout.tray_clock_right.is_none());
    }

    #[test]
    fn dynamic_center_module_centres_clock_when_tray_is_empty() {
        let layout = center_module_layout_for(140, 16, 200, 1600, 1600, 1, 10).unwrap();
        assert_eq!(layout.clock_span, (730, 140));
        assert_eq!(layout.tray_clock_right, None);
    }

    #[test]
    fn dynamic_center_module_shifts_clock_left_when_controls_encroach() {
        let layout = center_module_layout_for(140, 16, 200, 500, 1600, 200, 10).unwrap();
        assert_eq!(layout.tray_clock_right, None);
        assert_eq!(layout.clock_span, (360, 140));

        // When even the left-shifted clock cannot fit, draw no center module.
        assert_eq!(
            center_module_layout_for(140, 16, 200, 300, 1600, 200, 10),
            None
        );
    }

    #[test]
    fn font_sizes_scale_with_bar_height() {
        assert_eq!(scaled_font_size("Iosevka:size=16", None, 1.0), 16.0);
        assert_eq!(scaled_font_size("Iosevka:size=16", None, 0.75), 12.0);
        assert_eq!(scaled_font_size("Iosevka:size=16", Some(18.0), 1.25), 22.5);
    }

    #[test]
    fn status_label_geometry_matches_compact_bar_spec() {
        assert_eq!(STATUS_LABEL_PAD_X, 5);
        assert_eq!(STATUS_LABEL_GAP, 8);
        assert_eq!(STATUS_LABEL_LEFT_PAD, 2);
        assert_eq!(STATUS_LABEL_RIGHT_PAD, 9);
    }

    #[test]
    fn clock_cell_and_gap_are_exact_at_96_dpi() {
        assert_eq!(CLOCK_ICON_SIZE, 14);
        assert_eq!(CLOCK_ICON_GAP, 8);
        assert_eq!(
            clock_overline_width_scaled(40, CLOCK_ICON_SIZE, CLOCK_ICON_GAP),
            CLOCK_ICON_SIZE + CLOCK_ICON_GAP + 40
        );
        assert_eq!(CAPS_ICON.chars().count(), 1);
    }

    #[test]
    fn clock_text_right_excludes_the_actual_trailing_padding() {
        // Left drawing padding uses floor(lrpad / 2); the visible right edge
        // therefore excludes the complementary half, including odd heights.
        assert_eq!(clock_visible_right(250, 16), 242);
        assert_eq!(clock_visible_right(250, 15), 242);
    }

    #[test]
    fn launcher_is_a_menu_text_label() {
        assert_eq!(LAUNCHER_LABEL, "MENU");
    }

    #[test]
    fn launcher_sits_right_of_caps_with_balanced_gaps() {
        assert_eq!(LAUNCHER_ICON.chars().count(), 1);
        assert_eq!(LAUNCHER_ICON, "\u{f0349}");
        assert_eq!(LAUNCHER_GAP, 20);
        assert_eq!(LAUNCHER_NETWORK_GAP, 15);
        assert_eq!(LAUNCHER_ICON_SIZE, 14);
        assert_eq!(CAPS_ICON_SIZE, 14);

        // Status cluster box at 1700; its first label starts 2 px in. The
        // Without an active tray the Caps Lock-to-launcher gap is 20 px;
        // launcher-to-status remains 15 px.
        let (caps, launcher) = status_icon_prefix_spans_for(
            Some(1700),
            1900,
            STATUS_LABEL_LEFT_PAD,
            LAUNCHER_GAP,
            LAUNCHER_NETWORK_GAP,
            10,
            10,
            0,
            0,
            0,
        );
        assert_eq!(caps, (1647, 10));
        assert_eq!(launcher, (1677, 10));
        assert_eq!(caps.0 + caps.1 as i32 + LAUNCHER_GAP as i32, launcher.0);
        assert_eq!(
            launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
            1700 + STATUS_LABEL_LEFT_PAD as i32
        );

        // Without a network cluster both compact gaps are kept to the status area.
        let (caps, launcher) = status_icon_prefix_spans_for(
            None,
            1900,
            STATUS_LABEL_LEFT_PAD,
            LAUNCHER_GAP,
            LAUNCHER_NETWORK_GAP,
            10,
            10,
            0,
            0,
            0,
        );
        assert_eq!(caps, (1845, 10));
        assert_eq!(launcher, (1875, 10));
        assert_eq!(
            launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
            1900
        );

        // Caps Lock and launcher use matching 14 px cells. Drawing and mouse
        // hit-testing share these exact dimensions.
        let (caps, launcher) = status_icon_prefix_spans_for(
            Some(1700),
            1900,
            STATUS_LABEL_LEFT_PAD,
            LAUNCHER_GAP,
            LAUNCHER_NETWORK_GAP,
            CAPS_ICON_SIZE,
            LAUNCHER_ICON_SIZE,
            0,
            0,
            0,
        );
        assert_eq!(caps, (1639, 14));
        assert_eq!(launcher, (1673, 14));

        // The 14 px cells leave the configured 20/15 px gaps and never overflow.
        let (caps, launcher) = status_icon_prefix_spans_for(
            Some(i32::MIN),
            0,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            0,
            0,
            0,
        );
        assert_eq!(caps.0, i32::MIN);
        assert_eq!(launcher.0, i32::MIN);
        // The clock's width still excludes both leading status controls.
        assert_eq!(clock_overline_width_scaled(40, 10, 5), 10 + 5 + 40);
    }

    #[test]
    fn systray_is_reserved_between_caps_and_launcher() {
        let (caps, launcher) = status_icon_prefix_spans_for(
            Some(1700),
            1900,
            STATUS_LABEL_LEFT_PAD,
            LAUNCHER_GAP,
            LAUNCHER_NETWORK_GAP,
            CAPS_ICON_SIZE,
            LAUNCHER_ICON_SIZE,
            48,
            10,
            LAUNCHER_GAP,
        );
        let tray_left = caps.0 + caps.1 as i32 + 10;
        let tray_right = tray_left + 48;
        assert_eq!(caps.0, 1581);
        assert_eq!(tray_left, 1605);
        assert_eq!(tray_right + LAUNCHER_GAP as i32, launcher.0);
        assert_eq!(launcher.0, 1673);
        assert_eq!(
            launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
            1700 + STATUS_LABEL_LEFT_PAD as i32
        );
    }

    #[test]
    fn status_label_width_uses_measured_text_and_compact_padding() {
        let measure = |label: &str| (label.len() as u32) * 8;
        assert_eq!(status_labels_width_for("", 4, 8, measure), 0);
        assert_eq!(status_labels_width_for("   ", 4, 8, measure), 0);
        assert_eq!(status_labels_width_for("NET", 4, 8, measure), 32);
        assert_eq!(status_labels_width_for("NET VOL", 4, 8, measure), 72);
        assert_eq!(status_labels_width_for("NET  VOL", 4, 8, measure), 72);
        assert_eq!(status_labels_width_for("WIFI VOL PWR", 5, 8, measure), 126);
        assert_eq!(status_labels_width_for("WIFI MUTE PWR", 4, 8, measure), 128);
    }

    #[test]
    fn popup_overline_finds_the_clicked_status_label() {
        assert_eq!((POPUP_OVERLINE_Y, POPUP_OVERLINE_HEIGHT), (0, 2));
        let text = "WIFI VOL";
        assert_eq!(status_label_index_for(text, StatusIcon::Network), Some(0));
        assert_eq!(status_label_index_for(text, StatusIcon::Volume), Some(1));
    }

    #[test]
    fn popup_overline_tracks_the_active_clock_or_status_popup() {
        let clock = Some((400, 74));
        let launcher = Some((720, 32));
        let network = Some((900, 44));
        let volume = Some((956, 36));

        assert_eq!(popup_overline_span(None, clock, launcher, network), None);
        assert_eq!(
            popup_overline_span(Some(PopupAnchor::Clock), clock, launcher, network),
            clock
        );
        assert_eq!(
            popup_overline_span(Some(PopupAnchor::Launcher), clock, launcher, network),
            launcher
        );
        assert_eq!(
            popup_overline_span(
                Some(PopupAnchor::Status(StatusIcon::Network)),
                clock,
                launcher,
                network,
            ),
            network
        );
        assert_eq!(
            popup_overline_span(
                Some(PopupAnchor::Status(StatusIcon::Volume)),
                clock,
                launcher,
                volume,
            ),
            volume
        );
        assert_eq!(
            popup_overline_span(
                Some(PopupAnchor::Status(StatusIcon::Battery)),
                clock,
                launcher,
                None,
            ),
            None
        );
    }

    #[test]
    fn status_label_spans_follow_measured_text_widths() {
        let measure = |label: &str| (label.len() as u32) * 8;
        let span = (100, 139);
        assert_eq!(
            status_label_span_for(span, "WIFI MUTE PWR", 0, 4, 8, 2, measure),
            Some((102, 40))
        );
        assert_eq!(
            status_label_span_for(span, "WIFI MUTE PWR", 1, 4, 8, 2, measure),
            Some((150, 40))
        );
        assert_eq!(
            status_label_span_for(span, "WIFI MUTE PWR", 2, 4, 8, 2, measure),
            Some((198, 32))
        );
        assert_eq!(
            status_label_span_for(span, "NET VOL", 2, 4, 8, 2, measure),
            None
        );
        assert_eq!(
            status_label_span_for((0, 0), "  ", 0, 4, 8, 2, measure),
            None
        );
    }

    #[test]
    fn clicks_pick_the_nearest_status_label_even_in_the_gaps() {
        let measure = |label: &str| (label.len() as u32) * 8;
        let span = (100, 139);
        let at = |x| status_label_index_at_for(span, "WIFI MUTE PWR", x, 4, 8, 2, measure);
        assert_eq!(at(115), Some(0));
        assert_eq!(at(165), Some(1));
        assert_eq!(at(185), Some(1));
        assert_eq!(at(205), Some(2));
        assert_eq!(at(1000), Some(2));
        assert_eq!(at(-50), Some(0));
        assert_eq!(
            status_label_index_at_for(span, "", 110, 4, 8, 2, measure),
            None
        );
    }

    #[test]
    fn writes_pixels_in_native_byte_order() {
        use x11rb::image::ScanlinePad;
        let mut image = Image::allocate(
            2,
            1,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            ImageOrder::LsbFirst,
        );
        write_pixels(&mut image, &[0x0011_2233, 0x00aa_bbcc]);
        assert_eq!(
            image.data(),
            &[0x33, 0x22, 0x11, 0x00, 0xcc, 0xbb, 0xaa, 0x00]
        );
    }

    #[test]
    fn writes_pixels_msb_first() {
        use x11rb::image::ScanlinePad;
        let mut image = Image::allocate(
            1,
            1,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            ImageOrder::MsbFirst,
        );
        write_pixels(&mut image, &[0x0011_2233]);
        assert_eq!(image.data(), &[0x00, 0x11, 0x22, 0x33]);
    }

    #[test]
    fn undersized_pixel_buffer_is_ignored_without_panic() {
        use x11rb::image::ScanlinePad;
        let mut image = Image::allocate(
            2,
            1,
            ScanlinePad::Pad32,
            24,
            BitsPerPixel::B32,
            ImageOrder::LsbFirst,
        );
        write_pixels(&mut image, &[0x0011_2233]);
        assert_eq!(image.data(), &[0u8; 8]);
    }
}
