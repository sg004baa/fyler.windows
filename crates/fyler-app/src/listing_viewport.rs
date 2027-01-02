//! Logical-pixel geometry and wheel quantization for the GPUI file list.

use crate::design_tokens::{geometry, space};
pub(crate) const ROW_HEIGHT: f32 = geometry::ROW_HEIGHT;
pub(crate) const TEXT_HEIGHT: f32 = geometry::GRID_TEXT_HEIGHT;
const MAX_ROWS: u16 = 256;

/// Slightly separate selected rows without changing their hitboxes or
/// shrinking the painted highlight below the full text/IME height.
pub(crate) fn selection_inset(row_height: f32) -> f32 {
    ((row_height - TEXT_HEIGHT) / 2.).clamp(0., space::XS)
}

/// The measured list is already bounded by its header and status/command bar.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ListingViewport {
    full_rows: u16,
    bottom_height: f32,
    pub(crate) edge_inset: f32,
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
            // Only share unused row space, never the empty rows of a short directory.
            edge_inset: (remaining - bottom_height) / 2.,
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
    fn selection_inset_respects_the_last_complete_text_box() {
        assert_eq!(selection_inset(ROW_HEIGHT), space::XS);
        assert_eq!(selection_inset(TEXT_HEIGHT), 0.);
        assert_eq!(selection_inset(TEXT_HEIGHT + 1.), 0.5);
        for height in [TEXT_HEIGHT, TEXT_HEIGHT + 1., 26., ROW_HEIGHT] {
            assert!(height - 2. * selection_inset(height) >= TEXT_HEIGHT);
        }
    }

    #[test]
    fn file_rows_and_breadcrumb_share_only_unusable_tail_space() {
        // Fractional logical heights can occur with DPI scaling and split panes.
        for quarter in 0..4096 {
            let height = quarter as f32 / 4.;
            let list = ListingViewport::for_height(height);
            let used: f32 = (0..usize::from(list.visible_rows()))
                .map(|row| list.row_height(row))
                .sum();
            assert_eq!(height - list.edge_inset - used, list.edge_inset);
            assert!(list.edge_inset < TEXT_HEIGHT / 2.);
            // The input hitbox measures the listing below the shifted header;
            // it must resize Neovim to the very same grid we draw.
            let hitbox = ListingViewport::for_height(height - list.edge_inset);
            assert_eq!(hitbox.grid_rows(), list.grid_rows());
            assert_eq!(list.row_at(used), None);
            if list.visible_rows() > 0 {
                assert_eq!(
                    list.row_at(used - 0.25),
                    Some(usize::from(list.visible_rows()) - 1)
                );
            }
        }
        assert_eq!(ListingViewport::for_height(244.).edge_inset, 10.);
        assert_eq!(ListingViewport::for_height(250.).edge_inset, 0.);
    }

    #[test]
    fn measured_tail_only_adds_a_complete_file_and_stays_above_command_line() {
        let list = ListingViewport::for_height(250.); // 8 * 28 + 26
        assert_eq!(list.visible_rows(), 9);
        assert_eq!(list.grid_rows(), 9);
        assert_eq!(list.row_height(7), ROW_HEIGHT);
        assert_eq!(list.row_height(8), 26.);
        assert_eq!(list.row_at(224.), Some(8));
        assert_eq!(list.row_at(249.99), Some(8));
        assert_eq!(list.row_at(250.), None);

        let list = ListingViewport::for_height(244.); // text does not fit in the remaining 20px
        assert_eq!(list.visible_rows(), 8);
        assert_eq!(list.row_at(224.), None);
        assert_eq!(ListingViewport::for_height(224.).grid_rows(), 8);
    }

    #[test]
    fn compact_breadcrumb_fits_one_more_row_at_the_default_window_height() {
        let pane_height =
            geometry::WINDOW_INITIAL_HEIGHT - geometry::TITLEBAR_HEIGHT - geometry::FOOTER_HEIGHT;
        let old = ListingViewport::for_height(pane_height - 42.);
        let new = ListingViewport::for_height(pane_height - geometry::BREADCRUMB_HEIGHT);
        assert_eq!(old.visible_rows(), 23);
        assert_eq!(new.visible_rows(), 24);
        assert_eq!(new.row_height(23), 24.);
        assert_eq!(new.row_at(pane_height - geometry::BREADCRUMB_HEIGHT), None);
    }

    #[test]
    fn split_panes_fit_each_independent_listing_without_synthetic_rows() {
        let upper = ListingViewport::for_height(107.);
        let lower = ListingViewport::for_height(76.);
        assert_eq!((upper.grid_rows(), lower.grid_rows()), (4, 2));
        assert_eq!(upper.row_height(3), 23.);
        assert_eq!(upper.row_at(106.9), Some(3));
        assert_eq!(lower.row_at(76.), None);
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
