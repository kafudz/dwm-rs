//! 96-DPI scaling helpers for bar and popup layout metrics.

/// Scale a 96-DPI integer pixel measurement to `dpi`, keeping at least `1` px
/// whenever `base > 0`.
pub fn scale_px(base: u32, dpi: f32) -> u32 {
    if base == 0 {
        return 0;
    }
    let scale = crate::font::dpi_scale(dpi);
    ((base as f32) * scale).round().max(1.0) as u32
}

/// Scale a 96-DPI font pixel size to `dpi`.
pub fn scale_font_px(base: f32, dpi: f32) -> f32 {
    let clean_base = if base.is_finite() && base > 0.0 {
        base
    } else {
        12.0
    };
    (clean_base * crate::font::dpi_scale(dpi)).round().max(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_px_preserves_96_dpi_and_zero() {
        assert_eq!(scale_px(0, 96.0), 0);
        assert_eq!(scale_px(0, 144.0), 0);
        assert_eq!(scale_px(14, 96.0), 14);
        assert_eq!(scale_px(10, 96.0), 10);
        assert_eq!(scale_px(14, 144.0), 21);
    }

    #[test]
    fn scale_font_px_handles_invalid_and_scaled_dpi() {
        assert_eq!(scale_font_px(13.0, 96.0), 13.0);
        assert_eq!(scale_font_px(13.0, 192.0), 26.0);
        assert_eq!(scale_font_px(f32::NAN, 96.0), 12.0);
    }
}
