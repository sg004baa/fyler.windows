//! Shared logical titlebar geometry (GPUI scales the hitboxes for Windows DPI).
pub(crate) const HEIGHT: f32 = 34.;
pub(crate) const ANCHOR_WIDTH: f32 = 40.;
pub(crate) const ADD_WIDTH: f32 = 33.;
pub(crate) const CONTROL_WIDTH: f32 = 46.;
pub(crate) const CONTROL_COUNT: f32 = 3.;
pub(crate) const DRAG_WIDTH: f32 = 24.;
pub(crate) const MIN_WIDTH: f32 = 260.;

pub(crate) fn tab_width(width: f32, add: bool) -> f32 {
    (width
        - ANCHOR_WIDTH
        - CONTROL_WIDTH * CONTROL_COUNT
        - DRAG_WIDTH
        - if add { ADD_WIDTH } else { 0. })
    .max(0.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_slot_is_for_tabs_only_after_reserving_native_controls_and_drag() {
        assert_eq!(HEIGHT, 34.);
        assert_eq!(MIN_WIDTH, 260.);
        let reserved = ANCHOR_WIDTH + ADD_WIDTH + CONTROL_WIDTH * CONTROL_COUNT + DRAG_WIDTH;
        assert_eq!(tab_width(1436., true) + reserved, 1436.);
        assert_eq!(tab_width(MIN_WIDTH, true) + reserved, MIN_WIDTH);
        assert!(tab_width(MIN_WIDTH, true) > 0.);
        assert_eq!(tab_width(200., true), 0.);
        assert_eq!(tab_width(400., false) - tab_width(400., true), ADD_WIDTH);
    }
}
