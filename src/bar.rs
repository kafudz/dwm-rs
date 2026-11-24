//! Bar drawing. Text uses the X core font protocol (no Xft, no C code).

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, Font, Gcontext, PropMode, Rectangle,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::config::Config;
use crate::monitor::Monitor;

/// `WM_CLASS` advertised by every bar window. `dwmstatus` discovers the bar
/// through this hint so its panels can inherit the bar height and geometry.
pub const BAR_WM_CLASS: &[u8] = b"dwm\0dwm\0";

pub struct Bar {
    pub gc: Gcontext,
    pub font: Font,
    pub height: u32,
    /// Fixed advance width of the loaded core font, used for text measurement.
    pub char_width: u32,
}

impl Bar {
    pub fn create(conn: &RustConnection, config: &Config) -> Result<Self> {
        let font = conn.generate_id()?;
        conn.open_font(font, config.font.as_bytes())?;
        let info = conn.query_font(font)?.reply()?;
        let height = if config.bar_height > 0 {
            config.bar_height
        } else {
            (info.font_ascent + info.font_descent).max(1) as u32 + 2
        };
        let char_width = info.max_bounds.character_width.max(1) as u32;
        let gc = conn.generate_id()?;
        Ok(Self {
            gc,
            font,
            height,
            char_width,
        })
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
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            x as i16,
            y as i16,
            width as u16,
            self.height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(bg)
                .event_mask(EventMask::EXPOSURE | EventMask::BUTTON_PRESS),
        )?;
        // Keep the class hint byte-for-byte compatible with upstream's
        // `dwm`/`dwm` bar windows; dwmstatus matches on both strings.
        conn.change_property(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            8,
            u32::try_from(BAR_WM_CLASS.len()).unwrap_or(0),
            BAR_WM_CLASS,
        )?;
        conn.create_gc(
            self.gc,
            window,
            &x11rb::protocol::xproto::CreateGCAux::new().font(self.font),
        )?;
        Ok(())
    }

    pub fn text_width(&self, text: &str) -> u32 {
        if !cfg!(feature = "text") {
            return 0;
        }
        text.chars().count() as u32 * self.char_width
    }

    fn set_fg(&self, conn: &RustConnection, color: u32) -> Result<()> {
        conn.change_gc(
            self.gc,
            &x11rb::protocol::xproto::ChangeGCAux::new().foreground(color),
        )?;
        Ok(())
    }

    fn rect(&self, conn: &RustConnection, win: Window, x: i32, w: u32, color: u32) -> Result<()> {
        self.set_fg(conn, color)?;
        conn.poly_fill_rectangle(
            win,
            self.gc,
            &[Rectangle {
                x: x as i16,
                y: 0,
                width: w as u16,
                height: self.height as u16,
            }],
        )?;
        Ok(())
    }

    fn text(
        &self,
        conn: &RustConnection,
        win: Window,
        x: i32,
        text: &str,
        color: u32,
    ) -> Result<()> {
        if !cfg!(feature = "text") {
            return Ok(());
        }
        self.set_fg(conn, color)?;
        conn.poly_text8(
            win,
            self.gc,
            x as i16,
            (self.height - 2) as i16,
            text.as_bytes(),
        )?;
        Ok(())
    }

    /// Draw the whole bar. `occupied`/`urgent` are OR-ed tag masks from the
    /// monitor's clients. `systray_width` and `status_width` are reserved on
    /// the right-hand side; `status_width` may come from the dwmstatus panel.
    pub fn draw(
        &self,
        conn: &RustConnection,
        atoms: &Atoms,
        monitor: &Monitor,
        config: &Config,
        occupied: u32,
        urgent: u32,
        systray_width: u32,
        status_width: u32,
        is_selected: bool,
    ) -> Result<()> {
        if !monitor.showbar {
            return Ok(());
        }
        let c = config.colors;
        let width = monitor.bar_width;
        let height = self.height;
        self.rect(conn, monitor.bar_window, 0, width, c.norm_bg)?;

        let mut x = 0i32;
        for (i, &label) in config.tags.iter().enumerate() {
            let w = self.text_width(label) + self.char_width;
            let selected = monitor.selected_tags & (1 << i) != 0;
            let (fg, bg) = if selected {
                (c.sel_fg, c.sel_bg)
            } else {
                (c.norm_fg, c.norm_bg)
            };
            self.rect(conn, monitor.bar_window, x, w, bg)?;
            self.text(
                conn,
                monitor.bar_window,
                x + self.char_width as i32 / 2,
                label,
                fg,
            )?;
            if occupied & (1 << i) != 0 {
                // Small occupancy square, matching upstream's visual affordance.
                let color = if urgent & (1 << i) != 0 { c.sel_fg } else { fg };
                self.rect(
                    conn,
                    monitor.bar_window,
                    x + self.char_width as i32,
                    (height / 5).max(2),
                    color,
                )?;
            }
            x += w as i32;
        }

        let symbol = monitor.layout.symbol();
        let sw = self.text_width(symbol) + self.char_width;
        let status_reserved = if is_selected {
            status_width.min(width)
        } else {
            0
        };
        let reserved = systray_width + status_reserved + config.status_gap;
        let gap_end = width.saturating_sub(reserved);

        // Clear everything to the right of the tags, then draw the layout
        // symbol into the gap before the reserved status/tray region.
        if gap_end > x as u32 {
            self.rect(conn, monitor.bar_window, x, gap_end - x as u32, c.norm_bg)?;
        }
        self.text(
            conn,
            monitor.bar_window,
            x + self.char_width as i32 / 2,
            symbol,
            c.norm_fg,
        )?;
        x += sw as i32;

        // The status text is right-aligned inside its reserved slot. When a
        // dwmstatus panel is present the panel paints over the slot itself.
        let text_available = status_reserved.min(gap_end.saturating_sub(x as u32));
        if is_selected && !monitor.status_text.is_empty() && text_available > 0 {
            let status = truncate_to_width(
                &monitor.status_text,
                text_available / self.char_width.max(1),
            );
            let end = gap_end + status_reserved;
            let tx = end.saturating_sub(self.text_width(&status)) as i32;
            self.text(conn, monitor.bar_window, tx.max(x), &status, c.norm_fg)?;
        }

        conn.change_gc(
            self.gc,
            &x11rb::protocol::xproto::ChangeGCAux::new().foreground(c.norm_bg),
        )?;
        atoms.delete(conn, monitor.bar_window, atoms.net_wm_name)?;
        conn.flush()?;
        Ok(())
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
    fn bar_class_matches_dwmstatus_contract() {
        assert_eq!(BAR_WM_CLASS, b"dwm\0dwm\0");
    }
}
