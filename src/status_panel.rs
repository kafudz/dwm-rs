//! Geometry helpers for the `dwmstatus` panel and its popups.
//!
//! `dwmstatus` draws an override-redirect window over the bar. dwm cannot
//! manage that window, but it must still reserve space for it so the systray
//! and the bar's own status text do not paint underneath it. Popups are normal
//! clients: they are floated and keep the geometry they request.

/// The subset of `XGetWindowAttributes` needed to reserve bar space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelWindow {
    /// X window id. Kept so callers can restack or identify a panel from the
    /// cached snapshot without another `QueryTree`/`GetWMClass` round-trip.
    pub window: u32,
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
    if bar_height == 0 {
        return 0;
    }
    let bar_top = bar_y as i64;
    let bar_bottom = bar_top + bar_height as i64;
    let mut width = 0u32;
    let mut best_right: Option<i64> = None;
    for panel in panels {
        if !panel.viewable || !panel.override_redirect || panel.width == 0 || panel.height == 0 {
            continue;
        }
        let panel_top = panel.y as i64;
        let panel_bottom = panel_top + panel.height as i64;
        if panel_top >= bar_bottom || panel_bottom <= bar_top {
            continue;
        }
        let panel_right = panel.x as i64 + panel.width as i64;
        if best_right.is_none_or(|r| panel_right > r) {
            best_right = Some(panel_right);
            width = panel.width;
        }
    }
    width
}

/// Space reserved for the status text or panel.
///
/// Upstream `statuswidth()` returns the panel width when present, otherwise
/// `TEXTW(stext) - lrpad / 2 + 2`. Since `TEXTW` is text width plus `lrpad`,
/// this is `text_width + lrpad / 2 + 2` for visible text. An empty status
/// string reserves no slot, avoiding a blank gutter at the bar's right edge.
pub fn effective_status_width(text_width: u32, lrpad: u32, panel_width: u32) -> u32 {
    if panel_width > 0 {
        return panel_width;
    }
    // An empty status string has no visible slot to reserve. Returning a font
    // padding width here leaves an unexplained blank gutter at the bar's right.
    if text_width == 0 {
        return 0;
    }
    text_width.saturating_add(lrpad / 2).saturating_add(2)
}

/// Resolve the status text drawn on the bar.
///
/// `WM_NAME` is the status contract shared with dwmstatus and takes priority.
/// A present-but-blank value (dwmstatus writes a single space) deliberately
/// suppresses dwm-rs's fallback label; only a missing `WM_NAME` falls through
/// to `_NET_WM_NAME` and then to the built-in label.
pub fn resolve_status_text(
    wm_name: Option<&str>,
    net_wm_name: Option<&str>,
    fallback: &str,
) -> String {
    match wm_name {
        Some(name) => name.trim().to_string(),
        None => net_wm_name.unwrap_or(fallback).trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(x: i32, y: i32, width: u32, height: u32) -> PanelWindow {
        PanelWindow {
            window: 0,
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
    fn zero_height_bar_reserves_nothing() {
        assert_eq!(panel_width(0, 0, &[panel(0, 0, 300, 20)]), 0);
    }

    #[test]
    fn touching_edges_do_not_overlap() {
        // Panel starts exactly where the bar ends, and vice versa.
        assert_eq!(panel_width(0, 20, &[panel(0, 20, 300, 20)]), 0);
        assert_eq!(panel_width(20, 20, &[panel(0, 0, 300, 20)]), 0);
    }

    #[test]
    fn panel_width_wins_over_text_width() {
        assert_eq!(effective_status_width(400, 16, 260), 260);
        assert_eq!(effective_status_width(400, 16, 0), 410);
        assert_eq!(effective_status_width(0, 16, 0), 0);
        assert_eq!(effective_status_width(0, 16, 260), 260);
    }

    #[test]
    fn status_width_saturates() {
        assert_eq!(effective_status_width(u32::MAX, 16, 0), u32::MAX);
    }

    #[test]
    fn blank_root_name_suppresses_fallback() {
        assert_eq!(resolve_status_text(Some(" "), Some("other"), "dwm-rs"), "");
    }

    #[test]
    fn net_name_is_only_a_fallback_for_a_missing_wm_name() {
        assert_eq!(
            resolve_status_text(Some("root"), Some("other"), "dwm-rs"),
            "root"
        );
        assert_eq!(resolve_status_text(None, Some("other"), "dwm-rs"), "other");
    }

    #[test]
    fn fallback_is_used_when_no_status_property_exists() {
        assert_eq!(resolve_status_text(None, None, "dwm-rs"), "dwm-rs");
    }
}