//! Monocle: every client occupies the full screen area.

use crate::util::Rect;

pub fn monocle_rect(area: Rect) -> Rect {
    area
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monocle_is_full_area() {
        assert_eq!(
            monocle_rect(Rect::new(0, 20, 1920, 1060)),
            Rect::new(0, 20, 1920, 1060)
        );
    }
}
