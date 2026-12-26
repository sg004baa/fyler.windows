//! Shared logical titlebar geometry (GPUI scales the hitboxes for Windows DPI).
use crate::design_tokens::geometry;
pub(crate) const HEIGHT: f32 = geometry::TITLEBAR_HEIGHT;
pub(crate) const CONTROL_WIDTH: f32 = geometry::CAPTION_CONTROL_WIDTH;
pub(crate) const CONTROL_COUNT: f32 = 3.;
pub(crate) const DRAG_WIDTH: f32 = geometry::TITLEBAR_DRAG_WIDTH;
pub(crate) const MIN_WIDTH: f32 = geometry::WINDOW_MIN_WIDTH;

pub(crate) fn tab_width(width: f32) -> f32 {
    (width - CONTROL_WIDTH * CONTROL_COUNT - DRAG_WIDTH).max(0.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_slot_is_for_tabs_only_after_reserving_native_controls_and_drag() {
        assert_eq!(HEIGHT, 34.);
        assert_eq!(MIN_WIDTH, 260.);
        let reserved = CONTROL_WIDTH * CONTROL_COUNT + DRAG_WIDTH;
        assert_eq!(tab_width(1436.) + reserved, 1436.);
        assert_eq!(tab_width(MIN_WIDTH) + reserved, MIN_WIDTH);
        assert!(tab_width(MIN_WIDTH) > 0.);
        assert_eq!(tab_width(reserved - 1.), 0.);
    }
}
