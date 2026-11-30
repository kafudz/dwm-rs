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
    AtomEnum, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext, PropMode, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::clock::{
    clock_text_parts, CAPS_ICON, CAPS_ICON_SIZE, CAPS_UNLOCK_ICON, CLOCK_ICON, CLOCK_ICON_GAP,
    CLOCK_ICON_SIZE, LAUNCHER_GAP, LAUNCHER_ICON, LAUNCHER_ICON_SIZE, LAUNCHER_NETWORK_GAP,
};
use crate::config::Config;
use crate::font::{dpi_scale, FontSet};
use crate::monitor::Monitor;
use crate::modules::{layout_modules, Alignment, ModulePlacement, ModuleValue};
use crate::network::{status_icon_foreground, status_icon_kind, status_icon_label, status_icon_value_enabled, StatusIcon, StatusValues};

/// `WM_CLASS` advertised by every bar window, identical to upstream's so
/// scripts and rules that match the bar keep working.
pub const BAR_WM_CLASS: &[u8] = b"dwm\0dwm\0";
/// Upstream `STATUSGAP` from `dwm.c`.
pub const STATUS_GAP: u32 = 6;
/// Horizontal gap between independently rendered status modules.
pub const MODULE_GAP: u32 = 4;

/// Side length of one compact status icon cell at 96 DPI, in pixels.
const STATUS_ICON_BOX: u32 = 14;
/// Spacing between adjacent status/system icon cells at 96 DPI.
const STATUS_ICON_GAP: u32 = 20;
/// Small leading inset before the status/system icon cluster at 96 DPI.
const STATUS_ICON_LEFT_PAD: u32 = 2;
/// Right inset after the last icon in the cluster (the bar's right padding), at 96 DPI.
const STATUS_ICON_RIGHT_PAD: u32 = 15;
/// Gap between a status glyph and its optional text label, at 96 DPI.
const STATUS_ICON_LABEL_GAP: u32 = 4;
/// Space between the optional category label and its live value.
const STATUS_ICON_VALUE_GAP: u32 = 5;
/// Accent line drawn at the top of the bar above the active popup icon.
const POPUP_OVERLINE_HEIGHT: u32 = 2;
/// Vertical inset of that accent line; it hugs the bar's top edge.
const POPUP_OVERLINE_Y: i32 = 0;

/// Which bar icon opened the active popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupAnchor {
    Clock,
    Status(StatusIcon),
}

/// Top edge of a square icon cell centred vertically in the bar.
/// If the bar is shorter than the icon, clamp to its top edge rather than
/// underflowing the coordinate calculation.
fn centered_icon_y(bar_height: u32, icon_size: u32) -> i32 {
    (bar_height.saturating_sub(icon_size) / 2) as i32
}

/// Lift a bar icon slightly above the geometric centre of its cell.
/// The offset is visual-only and clamps at the top edge for short bars, so
/// no icon can acquire a negative drawing coordinate.
fn bar_icon_y(bar_height: u32, icon_size: u32) -> i32 {
    centered_icon_y(bar_height, icon_size)
        .saturating_sub(2)
        .max(0)
}

/// Clock glyph uses the same vertical alignment as the other bar icons.
fn clock_icon_y(bar_height: u32, clock_icon_size: u32) -> i32 {
    bar_icon_y(bar_height, clock_icon_size)
}

/// Total width of variable-width status cells with a fixed gap between cells.
fn status_icons_width_for(cell_widths: &[u32], gap: u32) -> u32 {
    if cell_widths.is_empty() {
        return 0;
    }
    cell_widths.iter().copied().fold(0u32, u32::saturating_add)
        .saturating_add((cell_widths.len() as u32).saturating_sub(1).saturating_mul(gap))
}

/// Index of the first status icon of `icon` in the cluster text.
fn status_icon_index_for(text: &str, icon: StatusIcon) -> Option<usize> {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .position(|c| status_icon_kind(c) == Some(icon))
}

/// Box `(x, width)` of the `index`-th status cell in a right-aligned cluster.
fn icon_span_for(
    span: (i32, u32),
    index: usize,
    cell_widths: &[u32],
    gap: u32,
    pad: u32,
) -> Option<(i32, u32)> {
    let width = *cell_widths.get(index)?;
    let offset = cell_widths.iter().take(index).copied()
        .fold(0u32, u32::saturating_add)
        .saturating_add((index as u32).saturating_mul(gap));
    let x = span.0.saturating_add(pad.min(i32::MAX as u32) as i32)
        .saturating_add(offset.min(i32::MAX as u32) as i32);
    Some((x, width))
}

/// Index of the status cell whose centre is nearest to `x`, including labels.
fn icon_index_at(
    span: (i32, u32),
    x: i32,
    cell_widths: &[u32],
    gap: u32,
    pad: u32,
) -> Option<usize> {
    (0..cell_widths.len())
        .filter_map(|index| {
            let (left, width) = icon_span_for(span, index, cell_widths, gap, pad)?;
            let centre = left.saturating_add((width / 2).min(i32::MAX as u32) as i32);
            Some((index, x.saturating_sub(centre).saturating_abs()))
        })
        .min_by_key(|&(_, distance)| distance)
        .map(|(index, _)| index)
}

/// Boxes `(caps, launcher)` for the two status icons immediately left of the
/// network cluster. Both gaps are *visible* pixel gaps between icon edges.
///
/// `network_x` is the left edge of the network cluster; its first icon is drawn
/// `left_pad` pixels into that box. Without a network cluster the launcher sits
/// `network_gap` pixels left of `status_x`, the left edge of the status area.
/// The tray anchors to the returned Caps Lock box, the leftmost of the pair.
fn status_icon_prefix_spans_for(
    network_x: Option<i32>,
    status_x: i32,
    left_pad: u32,
    caps_launcher_gap: u32,
    launcher_network_gap: u32,
    caps_size: u32,
    launcher_size: u32,
) -> ((i32, u32), (i32, u32)) {
    let clamp = |v: u32| v.min(i32::MAX as u32) as i32;
    let launcher_right = match network_x {
        Some(nx) => nx.saturating_add(clamp(left_pad)),
        None => status_x,
    }
    .saturating_sub(clamp(launcher_network_gap));
    let launcher_x = launcher_right.saturating_sub(clamp(launcher_size));
    let caps_right = launcher_x.saturating_sub(clamp(caps_launcher_gap));
    let caps_x = caps_right.saturating_sub(clamp(caps_size));
    ((caps_x, caps_size), (launcher_x, launcher_size))
}

/// Width of the clock's rendered content (the clock icon, its gap and the
/// time), which is also the popup overline. The Caps Lock icon is no longer
/// part of the clock: it sits left of the network icons.
fn clock_overline_width_scaled(text_width: u32, clock_icon_size: u32, clock_icon_gap: u32) -> u32 {
    clock_icon_size
        .saturating_add(clock_icon_gap)
        .saturating_add(text_width)
}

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
        let scale = dpi_scale(dpi);

        let font = FontSet::load_with_dpi(config.font, None, dpi, false)?;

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
                    config.workspace_font_size,
                    dpi,
                    false,
                )?)
            };
        let layout_font = if config.layout_font.is_empty() || config.layout_font == config.font {
            None
        } else {
            Some(FontSet::load_with_dpi(
                config.layout_font,
                None,
                dpi,
                false,
            )?)
        };

        // Upstream uses the configured height verbatim (scaled by DPI); zero
        // requests the font-derived height (`lrpad + 2`).
        let height = if config.bar_height > 0 {
            ((config.bar_height as f32) * scale).round().max(1.0) as u32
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

    /// Scale a 96-DPI pixel dimension to the active DPI, rounded to integer pixels.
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
        if !cfg!(feature = "text") {
            return 0;
        }
        self.font.text_width(text)
    }

    /// Compute the exact module rectangles used by both drawing and X11
    /// button dispatch. Widths include the same horizontal padding as the
    /// renderer, preventing visual/hitbox drift.
    pub fn status_module_placements(
        &self,
        modules: &[ModuleValue],
        left: i32,
        right: i32,
    ) -> Option<Vec<ModulePlacement>> {
        let widths: Vec<u32> = modules.iter()
            .map(|module| self.text_width(&module.text).saturating_add(self.lrpad()))
            .collect();
        let alignments: Vec<Alignment> = modules.iter().map(|module| module.alignment).collect();
        layout_modules(&widths, &alignments, left, right, MODULE_GAP)
    }

    /// Width of workspace/tag text, honouring the workspace font size.
    pub fn workspace_text_width(&self, text: &str) -> u32 {
        if !cfg!(feature = "text") {
            return 0;
        }
        self.workspace_font().text_width(text)
    }

    /// Font used for the tile/float/monocle layout icons.
    fn layout_font(&self) -> &FontSet {
        self.layout_font.as_ref().unwrap_or(&self.font)
    }

    /// Width of layout icon text, honouring the layout font.
    pub fn layout_text_width(&self, text: &str) -> u32 {
        if !cfg!(feature = "text") {
            return 0;
        }
        self.layout_font().text_width(text)
    }

    /// Padding for layout icons, which may use their own size.
    pub fn layout_lrpad(&self) -> u32 {
        self.layout_font().height
    }

    /// Side length of one uniform cell in the compact status icon cluster.
    /// Scaled from [`STATUS_ICON_BOX`], capped by the bar height so a very short
    /// bar cannot clip the icons.
    fn status_icon_box(&self) -> u32 {
        self.scaled_px(STATUS_ICON_BOX).min(self.height.max(1))
    }

    /// Compact gap between adjacent status/system icon cells.
    fn status_icon_gap(&self) -> u32 {
        self.scaled_px(STATUS_ICON_GAP)
    }

    /// Small leading inset before the compact status icon cluster.
    fn status_icon_left_pad(&self) -> u32 {
        self.scaled_px(STATUS_ICON_LEFT_PAD)
            .min(self.status_icon_box())
    }

    /// Trailing inset after the power button, the last icon in the cluster.
    fn status_icon_right_pad(&self) -> u32 {
        self.scaled_px(STATUS_ICON_RIGHT_PAD)
    }

    fn clock_icon_size(&self) -> u32 {
        self.scaled_px(CLOCK_ICON_SIZE).min(self.height.max(1))
    }

    fn clock_icon_gap(&self) -> u32 {
        self.scaled_px(CLOCK_ICON_GAP)
    }

    fn launcher_icon_size(&self) -> u32 {
        self.scaled_px(LAUNCHER_ICON_SIZE).min(self.height.max(1))
    }

    fn caps_icon_size(&self) -> u32 {
        self.scaled_px(CAPS_ICON_SIZE).min(self.height.max(1))
    }

    /// Boxes for the status icons before the network cluster. The launcher is
    /// immediately right of Caps Lock; the tray anchors to Caps Lock. Drawing
    /// and click hit-testing share these spans.
    fn status_icon_prefix_spans(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
    ) -> ((i32, u32), (i32, u32)) {
        status_icon_prefix_spans_for(
            network_span.map(|(nx, _)| nx),
            status_x,
            self.status_icon_left_pad(),
            self.scaled_px(LAUNCHER_GAP),
            self.scaled_px(LAUNCHER_NETWORK_GAP),
            self.caps_icon_size(),
            self.launcher_icon_size(),
        )
    }

    /// Box `(x, width)` of the Caps Lock icon, just left of the launcher.
    pub fn caps_span(&self, network_span: Option<(i32, u32)>, status_x: i32) -> (i32, u32) {
        self.status_icon_prefix_spans(network_span, status_x).0
    }

    /// Box `(x, width)` of the launcher icon, right of Caps Lock and left of
    /// the first network icon. `None` when status icons are disabled.
    pub fn launcher_span_for_status(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
    ) -> Option<(i32, u32)> {
        if !cfg!(feature = "text") {
            return None;
        }
        Some(self.status_icon_prefix_spans(network_span, status_x).1)
    }

    /// Widths of status cells. Values are hidden as a group in compact mode,
    /// ensuring a narrow bar never clips half of a throughput/battery label.
    fn status_icon_cell_widths(&self, text: &str, values: &StatusValues, show_values: bool) -> Vec<u32> {
        let icon_width = self.status_icon_box();
        let label_gap = self.scaled_px(STATUS_ICON_LABEL_GAP);
        let value_gap = self.scaled_px(STATUS_ICON_VALUE_GAP);
        text.chars().filter(|c| !c.is_whitespace()).map(|c| {
            let kind = status_icon_kind(c);
            let label_width = kind.and_then(status_icon_label)
                .map(|label| self.font.text_width(label)).unwrap_or(0);
            let value_width = if show_values {
                kind.filter(|kind| status_icon_value_enabled(*kind))
                    .and_then(|kind| values.get(kind))
                    .map(|value| self.font.text_width(value)).unwrap_or(0)
            } else { 0 };
            icon_width
                .saturating_add(if label_width > 0 { label_gap } else { 0 })
                .saturating_add(label_width)
                .saturating_add(if value_width > 0 { value_gap } else { 0 })
                .saturating_add(value_width)
        }).collect()
    }

    fn status_icons_content_width(&self, text: &str, values: &StatusValues, show_values: bool) -> u32 {
        status_icons_width_for(&self.status_icon_cell_widths(text, values, show_values), self.status_icon_gap())
    }

    /// Width of the full status cluster including configured labels and values.
    pub fn status_icons_width(&self, text: &str, values: &StatusValues) -> u32 {
        if !cfg!(feature = "text") { return 0; }
        let content = self.status_icons_content_width(text, values, true);
        if content == 0 { 0 } else {
            content.saturating_add(self.status_icon_left_pad()).saturating_add(self.status_icon_right_pad())
        }
    }

    fn compact_status_icons_width(&self, text: &str, values: &StatusValues) -> u32 {
        let content = self.status_icons_content_width(text, values, false);
        if content == 0 { 0 } else {
            content.saturating_add(self.status_icon_left_pad()).saturating_add(self.status_icon_right_pad())
        }
    }

    /// Right-aligned span. Dynamic values are automatically omitted when the
    /// full cluster would collide with the bar's left-hand content.
    pub fn network_span(&self, right: i32, text: &str, values: &StatusValues) -> Option<(i32, u32)> {
        let available = right.max(0) as u32;
        let full = self.status_icons_width(text, values);
        let width = if full <= available { full } else { self.compact_status_icons_width(text, values) };
        let x = right.saturating_sub(width as i32);
        (width > 0 && x >= 0).then_some((x, width))
    }

    /// Box `(x, width)` of the `index`-th status cell, including its value when
    /// the full value-bearing cluster fits in the rendered span.
    pub fn status_icon_span(&self, span: (i32, u32), text: &str, values: &StatusValues, index: usize) -> Option<(i32, u32)> {
        let show_values = self.status_icons_width(text, values) <= span.1;
        let widths = self.status_icon_cell_widths(text, values, show_values);
        icon_span_for(span, index, &widths, self.status_icon_gap(), self.status_icon_left_pad())
    }

    /// Index of the status cell nearest to `x`; labels and values share the
    /// icon's click target.
    pub fn status_icon_index_at(&self, span: (i32, u32), text: &str, values: &StatusValues, x: i32) -> Option<usize> {
        let show_values = self.status_icons_width(text, values) <= span.1;
        let widths = self.status_icon_cell_widths(text, values, show_values);
        icon_index_at(span, x, &widths, self.status_icon_gap(), self.status_icon_left_pad())
    }

    /// Draw compact status icons and optional labels in the same variable-width
    /// cells used by `status_icons_width` and mouse hit-testing.
    #[allow(clippy::too_many_arguments)]
    fn draw_status_icons(
        &self,
        pixels: &mut [u32],
        width: u32,
        height: u32,
        x: i32,
        text: &str,
        values: &StatusValues,
        span_width: u32,
        fg: u32,
    ) {
        let show_values = self.status_icons_width(text, values) <= span_width;
        let box_w = self.status_icon_box();
        let gap = self.status_icon_gap();
        let label_gap = self.scaled_px(STATUS_ICON_LABEL_GAP);
        let value_gap = self.scaled_px(STATUS_ICON_VALUE_GAP);
        let y = bar_icon_y(height, box_w);
        let mut cx = x.saturating_add(self.status_icon_left_pad() as i32);
        let mut first = true;
        for c in text.chars() {
            if c.is_whitespace() {
                continue;
            }
            if !first {
                cx = cx.saturating_add(gap as i32);
            }
            let icon_fg = status_icon_foreground(c, fg);
            self.workspace_font()
                .draw_icon_fitted(pixels, width, height, cx, y, box_w, box_w, c, icon_fg);
            let label = status_icon_kind(c).and_then(status_icon_label);
            if let Some(label) = label {
                let label_width = self.font.text_width(label);
                if label_width > 0 {
                    let label_x = cx.saturating_add(box_w as i32).saturating_add(label_gap as i32);
                    self.font.draw_text(
                        pixels, width, height, label_x, 0, label_width, self.lrpad() / 2, label, icon_fg,
                    );
                    cx = label_x.saturating_add(label_width as i32);
                } else {
                    cx = cx.saturating_add(box_w as i32);
                }
            } else {
                cx = cx.saturating_add(box_w as i32);
            }
            if show_values {
                if let Some(value) = status_icon_kind(c)
                    .filter(|kind| status_icon_value_enabled(*kind))
                    .and_then(|kind| values.get(kind)) {
                    let value_width = self.font.text_width(value);
                    if value_width > 0 {
                        let value_x = cx.saturating_add(value_gap as i32);
                        self.font.draw_text(
                            pixels, width, height, value_x, 0, value_width, self.lrpad() / 2, value, icon_fg,
                        );
                        cx = value_x.saturating_add(value_width as i32);
                    }
                }
            }
            first = false;
        }
    }

    /// Horizontal span `(x, width)` of the clock box, centred on a bar of
    /// `full_width` pixels. `None` when there is no clock text. The box is the
    /// rendered clock content plus `lrpad`, like every other bar label.
    pub fn clock_span(&self, full_width: u32, text: &str) -> Option<(i32, u32)> {
        if text.is_empty() || !cfg!(feature = "text") {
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
        let w = content_width.saturating_add(self.workspace_lrpad());
        let x = (full_width.saturating_sub(w) / 2) as i32;
        Some((x, w))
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

    /// Draw a complete bar frame. `focused_tags` is the selected client's tag
    /// mask, used for the filled occupancy squares.
    ///
    /// `_atoms` is retained for API stability with the WM call sites; the bar
    /// itself issues no property requests while drawing (the old per-draw
    /// `_NET_WM_NAME` delete was a redundant round-trip: the bar never sets
    /// that property and nothing in this stack reads it).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        conn: &RustConnection,
        _atoms: &Atoms,
        monitor: &Monitor,
        config: &Config,
        occupied: u32,
        urgent: u32,
        focused_tags: u32,
        systray_width: u32,
        status_width: u32,
        modules: &[ModuleValue],
        is_selected: bool,
        clock_text: &str,
        network_text: &str,
        status_values: &StatusValues,
        network_span: Option<(i32, u32)>,
        active_popup: Option<PopupAnchor>,
    ) -> Result<()> {
        if !monitor.showbar {
            return Ok(());
        }
        let c = config.colors;
        let lrpad = self.lrpad();
        let full_width = monitor.bar_width;
        let tray = systray_width.min(full_width);
        // Upstream's resizebarwin() excludes a right-hand tray from the bar
        // window itself; a left-hand tray is stacked on top of the full bar.
        let width = if config.systray_before_network {
            full_width
        } else {
            full_width.saturating_sub(tray)
        }
        .min(u16::MAX as u32);
        let height = self.height.min(u16::MAX as u32);
        if width == 0 || height == 0 {
            return Ok(());
        }

        let mut pixels = self.pixel_buf.borrow_mut();
        // `resize` alone only fills *new* elements. Without clearing first,
        // text and boxes from the previous frame stay on screen.
        pixels.clear();
        pixels.resize(width as usize * height as usize, c.norm_bg & 0x00ff_ffff);

        // Workspace numbers and layout icons may use their own face/size; the
        // status text keeps the main font. The bar height follows the main font.
        let wfont = self.workspace_font();
        let wlrpad = wfont.height;
        let lfont = self.layout_font();
        let llrpad = lfont.height;

        let text_box = |pixels: &mut Vec<u32>,
                        x: i32,
                        w: u32,
                        text: &str,
                        fg: u32,
                        bg: u32,
                        invert: bool,
                        font: &FontSet,
                        pad: u32| {
            let (box_bg, box_fg) = if invert { (fg, bg) } else { (bg, fg) };
            FontSet::fill_rect(pixels, width, height, x, 0, w, height, box_bg);
            if cfg!(feature = "text") {
                font.draw_text(pixels, width, height, x, 0, w, pad / 2, text, box_fg);
            }
        };

        let mut x = 0i32;
        for (i, &label) in config.tags.iter().enumerate() {
            let w = self.workspace_text_width(label) + wlrpad;
            let mask = 1u32 << i;
            let selected = monitor.selected_tags & mask != 0;
            let (fg, bg) = if selected {
                (c.sel_fg, c.sel_bg)
            } else {
                (c.norm_fg, c.norm_bg)
            };
            let invert = urgent & mask != 0;
            text_box(&mut pixels, x, w, label, fg, bg, invert, wfont, wlrpad);

            if occupied & mask != 0 {
                let boxs = (wlrpad / 9).max(1) as i32;
                let boxw = (wlrpad / 6 + 2).max(2);
                let color = if invert { bg } else { fg };
                let sx = x + boxs;
                let sy = boxs;
                let filled = is_selected && focused_tags & mask != 0;
                if filled {
                    FontSet::fill_rect(&mut pixels, width, height, sx, sy, boxw, boxw, color);
                } else {
                    FontSet::fill_rect(&mut pixels, width, height, sx, sy, boxw, 1, color);
                    FontSet::fill_rect(
                        &mut pixels,
                        width,
                        height,
                        sx,
                        sy + boxw as i32 - 1,
                        boxw,
                        1,
                        color,
                    );
                    FontSet::fill_rect(&mut pixels, width, height, sx, sy, 1, boxw, color);
                    FontSet::fill_rect(
                        &mut pixels,
                        width,
                        height,
                        sx + boxw as i32 - 1,
                        sy,
                        1,
                        boxw,
                        color,
                    );
                }
            }
            x += w as i32;
        }

        let symbol = monitor.layout().symbol();
        let sw = self.layout_text_width(symbol) + llrpad;
        text_box(
            &mut pixels,
            x,
            sw,
            symbol,
            c.norm_fg,
            c.norm_bg,
            false,
            lfont,
            llrpad,
        );
        x += sw as i32;

        // No window title: clear everything up to the status slot. The tray is
        // stacked above this area when it is on the left.
        let status_reserved = if is_selected {
            status_width.min(width)
        } else {
            0
        };
        let gap = if status_reserved > 0 {
            self.scaled_px(config.status_gap).min(width) as i32
        } else {
            0
        };
        let status_x = (width as i32 - status_reserved as i32 - gap).max(x);

        if status_x > x {
            FontSet::fill_rect(
                &mut pixels,
                width,
                height,
                x,
                0,
                (status_x - x) as u32,
                height,
                c.norm_bg,
            );
        }
        if is_selected && status_reserved > 0 {
            let external_width = if monitor.status_text.trim().is_empty() {
                0
            } else {
                crate::util::effective_status_width(
                    self.text_width(&monitor.status_text), lrpad,
                )
            };
            if external_width > 0 {
                let lpad = (lrpad / 2).saturating_sub(2);
                self.font.draw_text(
                    &mut pixels, width, height, status_x, 0, external_width,
                    lpad, &monitor.status_text, c.norm_fg,
                );
            }
            let module_left = status_x.saturating_add(external_width as i32)
                .saturating_add(if external_width > 0 && !modules.is_empty() { MODULE_GAP as i32 } else { 0 });
            let module_right = (width as i32 - gap).max(module_left);
            if let Some(placements) = self.status_module_placements(modules, module_left, module_right) {
                for placement in placements {
                    if let Some(module) = modules.get(placement.index) {
                        text_box(
                            &mut pixels, placement.x, placement.width, &module.text,
                            module.foreground, module.background, false, &self.font, lrpad,
                        );
                    }
                }
            }
        }

        // Compact status icons: right-aligned immediately to the right of the
        // tray and just left of the status area. Each glyph is scaled into the
        // same square cell, so the icons all have the same size regardless of
        // their natural ink bounds.
        let mut right_limit = status_x;
        let mut overline: Option<(i32, u32)> = None;
        let net = network_span.filter(|&(nx, _)| nx >= x);
        let network_left = net.map(|(nx, nw)| {
            FontSet::fill_rect(&mut pixels, width, height, nx, 0, nw, height, c.norm_bg);
            self.draw_status_icons(&mut pixels, width, height, nx, network_text, status_values, nw, c.norm_fg);
            if let Some(PopupAnchor::Status(icon)) = active_popup {
                if let Some(index) = status_icon_index_for(network_text, icon) {
                    overline = self.status_icon_span((nx, nw), network_text, status_values, index);
                }
            }
            right_limit = right_limit.min(nx);
            nx
        });

        // Caps Lock icon and the launcher to its right. Locked uses the
        // accent; unlocked stays dimmer but is always drawn so the state is
        // visible. The state travels in the clock text. The centred clock and
        // the tray stay left of Caps Lock.
        let caps_left = if cfg!(feature = "text") {
            let (caps, launcher) = self.status_icon_prefix_spans(net, status_x);
            let (caps_x, caps_sz) = caps;
            if caps_x >= x {
                let caps_lock = clock_text_parts(clock_text).is_some_and(|(_, caps)| caps);
                let (glyph, glyph_color) = if caps_lock {
                    (CAPS_ICON.chars().next(), c.sel_bg)
                } else {
                    (CAPS_UNLOCK_ICON.chars().next(), c.norm_fg)
                };
                if let Some(glyph) = glyph {
                    wfont.draw_icon_fitted(
                        &mut pixels,
                        width,
                        height,
                        caps_x,
                        clock_icon_y(height, caps_sz),
                        caps_sz,
                        caps_sz,
                        glyph,
                        glyph_color,
                    );
                }
            }
            let (launcher_x, launcher_sz) = launcher;
            if launcher_x >= x {
                if let Some(icon) = LAUNCHER_ICON.chars().next() {
                    wfont.draw_icon_fitted(
                        &mut pixels,
                        width,
                        height,
                        launcher_x,
                        clock_icon_y(height, launcher_sz),
                        launcher_sz,
                        launcher_sz,
                        icon,
                        c.sel_fg,
                    );
                }
            }
            right_limit = right_limit.min(caps_x.max(0));
            Some(caps_x)
        } else {
            None
        };

        // The tray sits immediately before the Caps Lock icon (or the network
        // cluster when there is none). Keep the centred clock to its left so
        // the tray window cannot cover clock text.
        if config.systray_before_network && tray > 0 {
            let anchor = caps_left.or(network_left).unwrap_or(status_x);
            let tray_left = anchor
                .saturating_sub(tray.min(i32::MAX as u32) as i32)
                .saturating_sub(
                    self.scaled_px(config.systray_network_gap)
                        .min(i32::MAX as u32) as i32,
                );
            right_limit = right_limit.min(tray_left.max(0));
        }

        // Clock, centred on the monitor. It is only drawn when it fits between
        // the layout symbol and the network icon / status area; the click
        // hit-test in `event.rs` applies the same rule.
        if let Some((cx, cw)) = self.clock_span(full_width, clock_text) {
            let fits = cx >= x
                && cx.saturating_add(cw as i32) <= right_limit
                && cx.saturating_add(cw as i32) <= width as i32;
            if fits {
                let left_pad = wlrpad / 2;
                let clock_sz = self.clock_icon_size();
                let clock_gap = self.clock_icon_gap();
                if let Some((tail, _)) = clock_text_parts(clock_text) {
                    let icon_x = cx.saturating_add(left_pad as i32);
                    let icon_y = clock_icon_y(height, clock_sz);
                    if let Some(icon) = CLOCK_ICON.chars().next() {
                        wfont.draw_icon_fitted(
                            &mut pixels,
                            width,
                            height,
                            icon_x,
                            icon_y,
                            clock_sz,
                            clock_sz,
                            icon,
                            c.sel_fg,
                        );
                    }
                    let text_x = icon_x
                        .saturating_add(clock_sz as i32)
                        .saturating_add(clock_gap as i32);
                    let tail_width = self.workspace_text_width(tail);
                    if active_popup == Some(PopupAnchor::Clock) {
                        overline = Some((
                            icon_x,
                            clock_overline_width_scaled(tail_width, clock_sz, clock_gap),
                        ));
                    }
                    wfont.draw_text(
                        &mut pixels,
                        width,
                        height,
                        text_x,
                        0,
                        tail_width.saturating_add(2),
                        0,
                        tail,
                        c.sel_fg,
                    );
                } else {
                    wfont.draw_text(
                        &mut pixels,
                        width,
                        height,
                        cx,
                        0,
                        cw,
                        left_pad,
                        clock_text,
                        c.sel_fg,
                    );
                }
            }
        }

        if let Some((ox, ow)) = overline {
            FontSet::fill_rect(
                &mut pixels,
                width,
                height,
                ox,
                POPUP_OVERLINE_Y,
                ow,
                self.scaled_px(POPUP_OVERLINE_HEIGHT),
                c.sel_bg,
            );
        }

        let mut image = self.image.borrow_mut();
        let needs_buffer = image
            .as_ref()
            .is_none_or(|img| img.width() != width as u16 || img.height() != height as u16);
        if needs_buffer {
            *image = Some(Image::allocate_native(
                width as u16,
                height as u16,
                self.depth,
                conn.setup(),
            )?);
        }
        let image = image.as_mut().expect("image buffer was just allocated");
        write_pixels(image, pixels.as_slice());
        let _ = image.put(conn, monitor.bar_window, self.gc, 0, 0)?;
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
pub fn truncate_to_width(text: &str, max_chars: u32) -> String {
    text.chars().take(max_chars as usize).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation() {
        assert_eq!(truncate_to_width("hello", 3), "hel");
        assert_eq!(truncate_to_width("hello", 99), "hello");
        assert_eq!(truncate_to_width("über", 3), "übe");
    }

    #[test]
    fn bar_class_matches_upstream() {
        assert_eq!(BAR_WM_CLASS, b"dwm\0dwm\0");
    }

    #[test]
    fn loads_nerd_font_for_bar() {
        let config = &crate::config::DEFAULT_CONFIG;
        let font = FontSet::load_with_dpi(config.font, None, config.dpi, false)
            .expect("configured font must be loadable");
        assert!(font.height > 0);
        assert!(font.text_width("T") > 0);
        assert!(font.text_width("TT") > font.text_width("T"));
    }

    #[test]
    fn workspace_font_pattern_loads_at_configured_size() {
        let config = &crate::config::DEFAULT_CONFIG;
        let font = FontSet::load_with_dpi(
            config.workspace_font,
            config.workspace_font_size,
            config.dpi,
            false,
        )
        .expect("workspace font must be loadable");
        assert!((font.size() - 16.0).abs() < 0.01);
        assert!(font.text_width("1") > 0);
    }

    #[test]
    fn layout_font_pattern_loads_at_configured_size() {
        let config = &crate::config::DEFAULT_CONFIG;
        let font = FontSet::load_with_dpi(config.layout_font, None, config.dpi, false)
            .expect("layout font must be loadable");
        assert!((font.size() - 16.0).abs() < 0.01);
        assert!(font.text_width("T") > 0);
    }

    #[test]
    fn layout_symbols_render_a_glyph_wider_than_the_letter_alone() {
        let config = &crate::config::DEFAULT_CONFIG;
        let font = FontSet::load(config.layout_font).expect("layout font must be loadable");
        for kind in [
            crate::layout::LayoutKind::Clockwise,
            crate::layout::LayoutKind::Floating,
            crate::layout::LayoutKind::Monocle,
        ] {
            let symbol = kind.symbol();
            let letter = &symbol[symbol.chars().next().expect("glyph").len_utf8()..];
            assert!(font.text_width(symbol) > font.text_width(letter));
        }
    }

    #[test]
    fn all_bar_icons_are_lifted_two_pixels_and_clamped() {
        assert_eq!(centered_icon_y(32, STATUS_ICON_BOX), 9);
        assert_eq!(bar_icon_y(32, STATUS_ICON_BOX), 7);
        assert_eq!(clock_icon_y(32, CLOCK_ICON_SIZE), 7);
        assert_eq!(centered_icon_y(35, STATUS_ICON_BOX), 10);
        assert_eq!(bar_icon_y(35, STATUS_ICON_BOX), 8);
        assert_eq!(clock_icon_y(35, CLOCK_ICON_SIZE), 8);
        assert_eq!(bar_icon_y(33, STATUS_ICON_BOX), 7);
        assert_eq!(bar_icon_y(31, STATUS_ICON_BOX), 6);
        assert_eq!(bar_icon_y(8, 8), 0);
        assert_eq!(bar_icon_y(1, 1), 0);
        assert_eq!(bar_icon_y(0, 1), 0);
    }

    #[test]
    fn status_icon_geometry_matches_compact_bar_spec() {
        assert_eq!(STATUS_ICON_BOX, 14);
        assert_eq!(STATUS_ICON_GAP, 20);
        assert_eq!(STATUS_ICON_LEFT_PAD, 2);
        assert_eq!(STATUS_ICON_RIGHT_PAD, 15);
    }

    #[test]
    fn clock_gaps_are_exact_at_96_dpi() {
        assert_eq!(CLOCK_ICON_GAP, 10);
        assert_eq!(clock_overline_width_scaled(40, 14, 10), 14 + 10 + 40);
        assert_eq!(CAPS_ICON.chars().count(), 1);
        assert_eq!(CAPS_UNLOCK_ICON.chars().count(), 1);
    }

    #[test]
    fn launcher_sits_right_of_caps_with_twenty_pixel_gaps() {
        assert_eq!(LAUNCHER_ICON.chars().count(), 1);
        assert_eq!(LAUNCHER_ICON, "\u{f0349}");
        assert_eq!(LAUNCHER_GAP, 20);
        assert_eq!(LAUNCHER_NETWORK_GAP, 20);
        assert_eq!(LAUNCHER_ICON_SIZE, 14);
        assert_eq!(CAPS_ICON_SIZE, 14);

        // Network cluster box at 1700; its first icon starts 2 px in. Caps is
        // 20 px left of the launcher, which is 20 px left of that first icon.
        let (caps, launcher) = status_icon_prefix_spans_for(Some(1700), 1900, 2, 20, 20, 14, 14);
        assert_eq!(caps, (1634, 14));
        assert_eq!(launcher, (1668, 14));
        assert_eq!(caps.0 + caps.1 as i32 + LAUNCHER_GAP as i32, launcher.0);
        assert_eq!(
            launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
            1700 + 2
        );

        // Without a network cluster both gaps are kept to the status area.
        let (caps, launcher) = status_icon_prefix_spans_for(None, 1900, 2, 20, 20, 14, 14);
        assert_eq!(caps, (1832, 14));
        assert_eq!(launcher, (1866, 14));
        assert_eq!(
            launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
            1900
        );

        // Never overflows.
        let (caps, launcher) = status_icon_prefix_spans_for(
            Some(i32::MIN),
            0,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX,
            u32::MAX,
        );
        assert_eq!(caps.0, i32::MIN);
        assert_eq!(launcher.0, i32::MIN);
        // The clock's width still excludes both status icons.
        assert_eq!(clock_overline_width_scaled(40, 14, 10), 14 + 10 + 40);
    }

    #[test]
    fn status_icon_cells_are_uniform_and_compact() {
        assert_eq!(status_icons_width_for(&[], 5), 0);
        assert_eq!(status_icons_width_for(&[20], 5), 20);
        assert_eq!(status_icons_width_for(&[20, 20], 5), 45);
        assert_eq!(status_icons_width_for(&[20, 20, 20, 20], 5), 95);
        assert_eq!(status_icons_width_for(&[20, 35], 5), 60);
    }

    #[test]
    fn popup_overline_finds_the_clicked_status_icon() {
        use crate::network::{ICON_VOL_MID, ICON_WIFI};

        assert_eq!((POPUP_OVERLINE_Y, POPUP_OVERLINE_HEIGHT), (0, 2));
        let text = format!("{ICON_WIFI} {ICON_VOL_MID}");
        assert_eq!(status_icon_index_for(&text, StatusIcon::Network), Some(0));
        assert_eq!(status_icon_index_for(&text, StatusIcon::Volume), Some(1));
    }

    #[test]
    fn icon_spans_follow_the_cluster_order() {
        let span = (100, 16 * 4 + 16 * 3 + 2);
        let widths = [16, 16, 16, 16];
        for (i, want) in [(0, 102), (1, 134), (2, 166), (3, 198)] {
            assert_eq!(icon_span_for(span, i, &widths, 16, 2), Some((want, 16)));
        }
        assert_eq!(icon_span_for(span, 4, &widths, 16, 2), None);
        assert_eq!(icon_span_for((0, 0), 0, &[], 16, 2), None);
        let labeled = [16, 35, 16];
        assert_eq!(icon_span_for((100, 0), 1, &labeled, 10, 2), Some((128, 35)));
    }

    #[test]
    fn clicks_pick_the_nearest_icon_even_in_the_gaps() {
        let span = (100, 16 * 4 + 16 * 3 + 2);
        let widths = [16, 16, 16, 16];
        let at = |x| icon_index_at(span, x, &widths, 16, 2);
        assert_eq!(at(110), Some(0));
        assert_eq!(at(142), Some(1));
        assert_eq!(at(152), Some(1));
        assert_eq!(at(164), Some(2));
        assert_eq!(at(206), Some(3));
        assert_eq!(at(1000), Some(3));
        assert_eq!(at(-50), Some(0));
        assert_eq!(icon_index_at(span, 110, &[], 16, 2), None);
        let labeled = [16, 35, 16];
        assert_eq!(icon_index_at((100, 0), 150, &labeled, 10, 2), Some(1));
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
