//! Logical-pixel geometry and wheel quantization for the GPUI file list.

pub(crate) const ROW_HEIGHT: f32 = 36.;
pub(crate) const TEXT_HEIGHT: f32 = 22.;
const MAX_ROWS: u16 = 256;

/// The measured list is already bounded by its header and status/command bar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ListingViewport {
    full_rows: u16,
    bottom_height: f32,
}

impl ListingViewport {
    pub(crate) fn for_height(height: f32) -> Self {
        let height = if height.is_finite() {
            height.clamp(0., f32::from(MAX_ROWS) * ROW_HEIGHT)
        } else {
            0.
        };
        let full_rows = (height / ROW_HEIGHT).floor() as u16;
        let remaining = height - f32::from(full_rows) * ROW_HEIGHT;
        // Spend the last strip on another file when the complete text, icon
        // and caret fit. Only the vertical padding of that one row changes.
        let bottom_height = if remaining >= TEXT_HEIGHT {
            remaining
        } else {
            0.
        };
        Self {
            full_rows,
            bottom_height,
        }
    }

    pub(crate) fn visible_rows(self) -> u16 {
        self.full_rows + u16::from(self.bottom_height > 0.)
    }

    pub(crate) fn grid_rows(self) -> u16 {
        self.visible_rows().max(1)
    }

    pub(crate) fn row_height(self, row: usize) -> f32 {
        if row == usize::from(self.full_rows) && self.bottom_height > 0. {
            self.bottom_height
        } else {
            ROW_HEIGHT
        }
    }

    pub(crate) fn row_at(self, offset: f32) -> Option<usize> {
        if offset < 0.
            || !offset.is_finite()
            || offset >= f32::from(self.full_rows) * ROW_HEIGHT + self.bottom_height
        {
            return None;
        }
        Some((offset / ROW_HEIGHT).floor() as usize)
    }
}

#[derive(Clone, Default)]
pub(crate) struct WheelRemainder(f32);

impl WheelRemainder {
    /// GPUI scroll deltas translate content (positive is toward the start),
    /// while the editor command expresses viewport travel (positive is down).
    pub(crate) fn push(&mut self, logical_pixels: f32) -> i16 {
        use fyler_core::editor::MAX_VIEWPORT_SCROLL_LINES;

        if !logical_pixels.is_finite() {
            return 0;
        }
        let max = f32::from(MAX_VIEWPORT_SCROLL_LINES);
        let rows = (self.0 - logical_pixels / ROW_HEIGHT).clamp(-max, max);
        let whole = rows.trunc() as i16;
        self.0 = rows - f32::from(whole);
        whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_tail_only_adds_a_complete_file_and_stays_above_command_line() {
        let list = ListingViewport::for_height(314.); // 8 * 36 + 26
        assert_eq!(list.visible_rows(), 9);
        assert_eq!(list.grid_rows(), 9);
        assert_eq!(list.row_height(7), ROW_HEIGHT);
        assert_eq!(list.row_height(8), 26.);
        assert_eq!(list.row_at(288.), Some(8));
        assert_eq!(list.row_at(313.99), Some(8));
        assert_eq!(list.row_at(314.), None);

        let list = ListingViewport::for_height(308.); // text does not fit in the remaining 20px
        assert_eq!(list.visible_rows(), 8);
        assert_eq!(list.row_at(288.), None);
        assert_eq!(ListingViewport::for_height(288.).grid_rows(), 8);
    }

    #[test]
    fn split_panes_fit_each_independent_listing_without_synthetic_rows() {
        let upper = ListingViewport::for_height(131.);
        let lower = ListingViewport::for_height(83.);
        assert_eq!((upper.grid_rows(), lower.grid_rows()), (4, 2));
        assert_eq!(upper.row_height(3), 23.);
        assert_eq!(upper.row_at(130.9), Some(3));
        assert_eq!(lower.row_at(80.), None);
        assert_eq!(ListingViewport::for_height(21.).visible_rows(), 0);
        assert_eq!(ListingViewport::for_height(21.).grid_rows(), 1);
        assert_eq!(ListingViewport::for_height(22.).grid_rows(), 1);
        assert_eq!(ListingViewport::for_height(20000.).grid_rows(), MAX_ROWS);
    }

    #[test]
    fn wheel_accumulates_fractional_device_input_in_each_pane_and_caps_a_burst() {
        let mut left = WheelRemainder::default();
        let mut right = WheelRemainder::default();
        assert_eq!(left.push(-ROW_HEIGHT / 2.), 0);
        assert_eq!(right.push(ROW_HEIGHT / 2.), 0);
        assert_eq!(left.push(-ROW_HEIGHT / 2.), 1);
        assert_eq!(right.push(ROW_HEIGHT / 2.), -1);
        assert_eq!(left.push(ROW_HEIGHT * 3.), -3);
        assert_eq!(right.push(-ROW_HEIGHT * 3.), 3);
        assert_eq!(left.push(0.), 0);
        assert_eq!(left.push(f32::NAN), 0);
        assert_eq!(
            right.push(-100_000.),
            fyler_core::editor::MAX_VIEWPORT_SCROLL_LINES
        );
        assert_eq!(right.push(-1.), 0);
    }
}
