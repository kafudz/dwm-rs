//! Geometry helpers for the `dwmstatus` panel and its popups.
//!
//! `dwmstatus` draws an override-redirect window over the bar. dwm cannot
//! manage that window, but it must still reserve space for it so the systray
//! and the bar's own status text do not paint underneath it. Popups are normal
//! clients: they are floated and keep the geometry they request.

/// The subset of `XGetWindowAttributes` needed to reserve bar space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelWindow {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub viewable: bool,
    pub override_redirect: bool,
}

/// `WM_CLASS.res_class` values owned by the `dwmstatus` patch set.
pub fn is_panel_class(class: &str) -> bool {
    class == "dwmstatus"
}

pub fn is_popup_class(class: &str) -> bool {
    class == "dwmstatus-popup"
}

/// Width of the right-most viewable panel that overlaps the bar vertically.
///
/// This mirrors upstream `statuspanelwidth()`: several panels may be stacked
/// (for example one per monitor), and the one extending furthest to the right
/// determines how much of the bar is covered.
pub fn panel_width(bar_y: i32, bar_height: u32, panels: &[PanelWindow]) -> u32 {
    let bar_bottom = bar_y + bar_height as i32;
    let mut width = 0;
    let mut right = -1i32;
    for panel in panels {
        if !panel.viewable || !panel.override_redirect {
            continue;
        }
        if panel.y >= bar_bottom || panel.y + panel.height as i32 <= bar_y {
            continue;
        }
        let panel_right = panel.x + panel.width as i32;
        if panel_right > right {
            right = panel_right;
            width = panel.width;
        }
    }
    width
}

/// Effective status width: the panel width when present, otherwise the width
/// of the root-window status text including its padding.
pub fn effective_status_width(text_width: u32, char_width: u32, panel_width: u32) -> u32 {
    if panel_width > 0 {
        return panel_width;
    }
    text_width.saturating_sub(char_width / 2).saturating_add(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(x: i32, y: i32, width: u32, height: u32) -> PanelWindow {
        PanelWindow {
            x,
            y,
            width,
            height,
            viewable: true,
            override_redirect: true,
        }
    }

    #[test]
    fn class_detection() {
        assert!(is_panel_class("dwmstatus"));
        assert!(!is_panel_class("dwmstatus-popup"));
        assert!(is_popup_class("dwmstatus-popup"));
    }

    #[test]
    fn selects_rightmost_overlapping_panel() {
        let panels = [
            panel(700, 0, 100, 20),
            panel(600, 0, 300, 20),
            panel(0, 100, 500, 20), // below the bar
        ];
        assert_eq!(panel_width(0, 20, &panels), 300);
    }

    #[test]
    fn ignores_non_override_redirect_windows() {
        let mut not_a_panel = panel(600, 0, 300, 20);
        not_a_panel.override_redirect = false;
        assert_eq!(panel_width(0, 20, &[not_a_panel]), 0);
    }

    #[test]
    fn panel_width_wins_over_text_width() {
        assert_eq!(effective_status_width(400, 8, 260), 260);
        assert_eq!(effective_status_width(400, 8, 0), 398);
    }
}
