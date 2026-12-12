//! Bar rendering: `Bar::draw` and its pixel helpers.

use super::*;
use crate::util::{clamp_u16, Rect};

/// Everything `Bar::draw` needs besides the bar itself. The bar issues no
/// property requests while drawing (the old per-draw `_NET_WM_NAME` delete
/// was a redundant round-trip), so no `Atoms` are passed.
pub struct BarDraw<'a> {
    pub conn: &'a RustConnection,
    pub monitor: &'a Monitor,
    pub config: &'a Config,
    pub occupied: u32,
    pub urgent: u32,
    pub hide_vacant: bool,
    pub urgent_visible: bool,
    pub focused_tags: u32,
    pub systray_width: u32,
    pub status_width: u32,
    pub modules: &'a [ModuleValue],
    pub is_selected: bool,
    pub clock_text: &'a str,
    pub network_text: &'a str,
    pub network_span: Option<(i32, u32)>,
    pub active_popup: Option<PopupAnchor>,
}

impl Bar {
    /// Draw a complete bar frame. `focused_tags` is the selected client's tag
    /// mask, used for the filled occupancy squares.
    pub fn draw(&self, ctx: BarDraw) -> Result<()> {
        let BarDraw {
            conn,
            monitor,
            config,
            occupied,
            urgent,
            hide_vacant,
            urgent_visible,
            focused_tags,
            systray_width,
            status_width,
            modules,
            is_selected,
            clock_text,
            network_text,
            network_span,
            active_popup,
        } = ctx;
        if !monitor.showbar {
            return Ok(());
        }
        let c = config.colors;
        let lrpad = self.lrpad();
        let full_width = monitor.bar_width;
        let tray = systray_width.min(full_width);
        // Legacy far-right placement excludes the tray from the bar window;
        // after-Caps, clock-following, and before-status layouts overlay a
        // full-width bar window beneath the separately managed XEmbed tray.
        let width = if config.systray_after_caps_lock_active()
            || config.systray_centered
            || config.systray_before_network
        {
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
            FontSet::fill_rect(Canvas::new(pixels, width, height), x, 0, w, height, box_bg);
            font.draw_text(
                Canvas::new(pixels, width, height),
                TextPlacement {
                    x,
                    y: 0,
                    width: w,
                    lpad: pad / 2,
                },
                text,
                box_fg,
            );
        };

        let mut x = 0i32;
        for (i, &label) in config.tags.iter().enumerate() {
            let w = self.workspace_text_width(label) + wlrpad;
            let mask = 1u32 << i;
            let selected = monitor.selected_tags & mask != 0;
            if hide_vacant && occupied & mask == 0 && !selected {
                continue;
            }
            let (fg, bg) = if selected {
                (c.sel_fg, c.sel_bg)
            } else {
                (c.norm_fg, c.norm_bg)
            };
            // Urgent tags blink: the caller flips `urgent_visible` once a
            // second, so an urgent tag alternates inverted/normal.
            let invert = urgent_visible && urgent & mask != 0;
            text_box(&mut pixels, x, w, label, fg, bg, invert, wfont, wlrpad);

            if occupied & mask != 0 {
                let boxs = (wlrpad / 9).max(1) as i32;
                let boxw = (wlrpad / 6 + 2).max(2);
                let color = if invert { bg } else { fg };
                let sx = x + boxs;
                let sy = boxs;
                let filled = is_selected && focused_tags & mask != 0;
                if filled {
                    FontSet::fill_rect(
                        Canvas::new(&mut pixels, width, height),
                        sx,
                        sy,
                        boxw,
                        boxw,
                        color,
                    );
                } else {
                    FontSet::fill_rect(
                        Canvas::new(&mut pixels, width, height),
                        sx,
                        sy,
                        boxw,
                        1,
                        color,
                    );
                    FontSet::fill_rect(
                        Canvas::new(&mut pixels, width, height),
                        sx,
                        sy + boxw as i32 - 1,
                        boxw,
                        1,
                        color,
                    );
                    FontSet::fill_rect(
                        Canvas::new(&mut pixels, width, height),
                        sx,
                        sy,
                        1,
                        boxw,
                        color,
                    );
                    FontSet::fill_rect(
                        Canvas::new(&mut pixels, width, height),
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

        // No window title: clear everything up to the status slot. The tray
        // overlays its clock-adjacent slot in a separate X window.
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
                Canvas::new(&mut pixels, width, height),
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
                crate::util::effective_status_width(self.text_width(&monitor.status_text), lrpad)
            };
            if external_width > 0 {
                let lpad = (lrpad / 2).saturating_sub(2);
                self.font.draw_text(
                    Canvas::new(&mut pixels, width, height),
                    TextPlacement {
                        x: status_x,
                        y: 0,
                        width: external_width,
                        lpad,
                    },
                    &monitor.status_text,
                    c.norm_fg,
                );
            }
            let module_left = status_x
                .saturating_add(external_width as i32)
                .saturating_add(if external_width > 0 && !modules.is_empty() {
                    self.module_gap() as i32
                } else {
                    0
                });
            let module_right = (width as i32 - gap).max(module_left);
            if let Some(placements) = self.status_module_placements_with_centering(
                modules,
                module_left,
                module_right,
                config.dynamic_center_module,
            ) {
                for placement in placements {
                    if let Some(module) = modules.get(placement.index) {
                        text_box(
                            &mut pixels,
                            placement.x,
                            placement.width,
                            &module.text,
                            module.foreground,
                            module.background,
                            false,
                            &self.font,
                            lrpad,
                        );
                    }
                }
            }
        }

        // Compact status labels are right-aligned immediately left of the
        // status area. In dynamic-centre mode Caps Lock joins the clock/tray
        // group; otherwise it remains in the launcher/status control cluster.
        let mut right_limit = status_x;
        let net = network_span.filter(|&(nx, _)| nx >= x);
        let network_left = net.map(|(nx, nw)| {
            FontSet::fill_rect(
                Canvas::new(&mut pixels, width, height),
                nx,
                0,
                nw,
                height,
                c.norm_bg,
            );
            self.draw_status_labels(
                Canvas::new(&mut pixels, width, height),
                nx,
                network_text,
                c.norm_fg,
            );
            right_limit = right_limit.min(nx);
            nx
        });
        let status_overline = match (active_popup, net) {
            (Some(PopupAnchor::Status(icon)), Some(span)) => {
                status_label_index_for(network_text, icon)
                    .and_then(|index| self.status_label_span(span, network_text, index))
            }
            _ => None,
        };

        // The launcher remains in the right-side control cluster. Caps Lock is
        // drawn here only in legacy layouts; in the default layout its measured
        // cell is supplied by the dynamic Caps/clock/tray centre group.
        let center_caps = config.caps_lock_centered_with_clock();
        let caps_left = {
            let caps_lock = clock_text_parts(clock_text).is_some_and(|(_, caps)| caps);
            let (caps, launcher) =
                self.status_icon_prefix_spans(net, status_x, tray, config, caps_lock);
            let (caps_x, caps_sz) = caps;
            if !center_caps && caps_lock && caps_x >= x {
                let glyph_color = c.sel_bg;
                if let Some(glyph) = CAPS_ICON.chars().next() {
                    self.font.draw_icon_at_baseline(
                        Canvas::new(&mut pixels, width, height),
                        Rect::new(caps_x, self.font.baseline_y(height), caps_sz, caps_sz),
                        glyph,
                        glyph_color,
                    );
                }
            }
            let (launcher_x, launcher_sz) = launcher;
            if launcher_x >= x {
                self.font.draw_text(
                    Canvas::new(&mut pixels, width, height),
                    TextPlacement {
                        x: launcher_x,
                        y: 0,
                        width: launcher_sz,
                        lpad: 0,
                    },
                    LAUNCHER_LABEL,
                    c.norm_fg,
                );
            }
            let right_control_x = if center_caps { launcher_x } else { caps_x };
            right_limit = right_limit.min(right_control_x.max(0));
            (!center_caps).then_some(caps_x)
        };

        // Legacy dynamic mode anchors the clock/tray group to the full bar
        // midpoint. In after-Caps mode the tray is part of the right-side
        // controls, so the clock is balanced independently.
        // Preserve the old reserved-space behavior only for legacy modes.
        if tray > 1
            && !config.systray_after_caps_lock_active()
            && !config.systray_centered
            && config.systray_before_network
        {
            let gap = self
                .scaled_px(config.systray_network_gap)
                .min(i32::MAX as u32) as i32;
            let anchor = caps_left.or(network_left).unwrap_or(status_x);
            let tray_left = anchor
                .saturating_sub(tray.min(i32::MAX as u32) as i32)
                .saturating_sub(gap);
            right_limit = right_limit.min(tray_left.saturating_sub(gap).max(0));
        }

        // The dynamic center module anchors the clock (and in legacy mode its
        // tray) to the monitor midpoint. In after-Caps mode, the separate tray
        // is accounted for by the right-side control cluster. Drawing and click
        // handling share the same measured geometry.
        let dynamic_center = config.dynamic_center_module && config.systray_centered;
        let dynamic_layout = if dynamic_center {
            let active_tray = if config.show_systray && !config.systray_after_caps_lock_active() {
                tray
            } else {
                0
            };
            let tray_gap = if active_tray > 1 {
                self.scaled_px(config.systray_network_gap)
            } else {
                0
            };
            if center_caps {
                self.center_module_layout_with_caps(
                    CenterCapsInput {
                        left: x,
                        right: right_limit,
                        full_width: width,
                        tray_width: active_tray,
                        tray_gap,
                        caps_width: self.caps_icon_size(),
                        caps_gap: self.scaled_px(config.systray_network_gap),
                    },
                    clock_text,
                )
            } else {
                self.center_module_layout(x, right_limit, width, clock_text, active_tray, tray_gap)
            }
        } else {
            None
        };
        let clock_span = if dynamic_center {
            dynamic_layout.map(|layout| layout.clock_span)
        } else {
            self.clock_span(full_width, clock_text).filter(|(cx, cw)| {
                *cx >= x
                    && cx.saturating_add(*cw as i32) <= right_limit
                    && cx.saturating_add(*cw as i32) <= width as i32
            })
        };
        if let Some((caps_x, caps_sz)) = dynamic_layout.and_then(|layout| layout.caps_span) {
            if caps_x >= x {
                // The centre layout only reports a Caps span while Caps
                // Lock is active, so this is always the locked indicator.
                let glyph_color = c.sel_bg;
                if let Some(glyph) = CAPS_ICON.chars().next() {
                    self.font.draw_icon_at_baseline(
                        Canvas::new(&mut pixels, width, height),
                        Rect::new(caps_x, self.font.baseline_y(height), caps_sz, caps_sz),
                        glyph,
                        glyph_color,
                    );
                }
            }
        }

        let mut clock_overline = None;
        if let Some((cx, cw)) = clock_span {
            let left_pad = wlrpad / 2;
            let clock_sz = self.clock_icon_size();
            let clock_gap = self.clock_icon_gap();
            if let Some((tail, _)) = clock_text_parts(clock_text) {
                let icon_x = cx.saturating_add(left_pad as i32);
                if let Some(icon) = CLOCK_ICON.chars().next() {
                    // Centre the icon's visible pixels on the text's cap-height
                    // centre. Matching only the baseline made the clock glyph
                    // look visually low beside the time on some icon fonts.
                    wfont.draw_icon_centered_on_cap(
                        Canvas::new(&mut pixels, width, height),
                        Rect::new(icon_x, 0, clock_sz, clock_sz),
                        icon,
                        c.sel_fg,
                    );
                }
                let text_x = icon_x
                    .saturating_add(clock_sz as i32)
                    .saturating_add(clock_gap as i32);
                let tail_width = self.workspace_text_width(tail);
                clock_overline = Some((
                    icon_x,
                    clock_overline_width_scaled(tail_width, clock_sz, clock_gap),
                ));
                wfont.draw_text(
                    Canvas::new(&mut pixels, width, height),
                    TextPlacement {
                        x: text_x,
                        y: 0,
                        width: tail_width.saturating_add(2),
                        lpad: 0,
                    },
                    tail,
                    c.sel_fg,
                );
            } else {
                clock_overline = Some((
                    cx.saturating_add(left_pad.min(i32::MAX as u32) as i32),
                    self.workspace_text_width(clock_text),
                ));
                wfont.draw_text(
                    Canvas::new(&mut pixels, width, height),
                    TextPlacement {
                        x: cx,
                        y: 0,
                        width: cw,
                        lpad: left_pad,
                    },
                    clock_text,
                    c.sel_fg,
                );
            }
        }

        let launcher_overline = {
            let caps_active = clock_text_parts(clock_text).is_some_and(|(_, caps)| caps);
            let (_, launcher) =
                self.status_icon_prefix_spans(net, status_x, tray, config, caps_active);
            (launcher.0 >= x).then_some(launcher)
        };
        let overline = popup_overline_span(
            active_popup,
            clock_overline,
            launcher_overline,
            status_overline,
        );
        if let Some((ox, ow)) = overline {
            FontSet::fill_rect(
                Canvas::new(&mut pixels, width, height),
                ox,
                POPUP_OVERLINE_Y,
                ow,
                self.scaled_px(POPUP_OVERLINE_HEIGHT),
                c.sel_bg,
            );
        }

        let mut image = self.image.borrow_mut();
        let needs_buffer = image.as_ref().is_none_or(|img| {
            img.width() != clamp_u16(width as i64) || img.height() != clamp_u16(height as i64)
        });
        if needs_buffer {
            *image = Some(Image::allocate_native(
                clamp_u16(width as i64),
                clamp_u16(height as i64),
                self.depth,
                conn.setup(),
            )?);
        }
        let Some(image) = image.as_mut() else {
            return Err(anyhow!("bar image buffer is unavailable"));
        };
        write_pixels(image, pixels.as_slice());
        present::put_image(conn, monitor.bar_window, self.gc, self.depth, image)?;
        Ok(())
    }
}
