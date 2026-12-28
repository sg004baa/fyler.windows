//! FYLER's native GPUI design tokens (logical pixels, not physical DPI pixels).
//! Fixed values preserve the accepted Quiet Modern UI. Dynamic grid colors,
//! native icons and measured editor geometry are not theme constants.

pub(crate) mod space {
    // GPUI's numbered spacing helpers use the same four-pixel ramp at the
    // default rem size. Use the named roles below for measured pixel geometry.
    pub const XS: f32 = 2.;
    pub const SM: f32 = 4.;
    pub const MD: f32 = 8.;
    pub const LG: f32 = 12.;
    pub const XL: f32 = 16.;
    pub const XXL: f32 = 20.;
    pub const XXXL: f32 = 24.;
}

pub(crate) mod typography {
    pub const UI_FAMILY: &str = "Segoe UI";
    pub const MONO_FALLBACK: &str = "Consolas";
    pub const CAPTION_GLYPH_FAMILY: &str = "Segoe MDL2 Assets";
    pub const CAPTION_GLYPH: f32 = 10.;
    pub const REVIEW_LABEL: f32 = 13.;
    pub const METADATA: f32 = 12.;
    pub const COMPACT_BODY: f32 = 13.;
    pub const BODY: f32 = 14.;
    pub const DIALOG_HEADING: f32 = 15.;
    // Also used for measured cell advance and the command-line IME shaping.
    pub const GRID: f32 = 15.;
}

pub(crate) mod radius {
    pub const CONTROL: f32 = 8.;
    pub const DIALOG: f32 = 16.;
    // Dense row and cursor rail are intentionally less rounded than controls.
    pub const ROW: f32 = 5.;
    pub const RAIL: f32 = 1.;
}

pub(crate) mod geometry {
    use super::space;

    pub const TITLEBAR_HEIGHT: f32 = 34.;
    pub const CAPTION_CONTROL_WIDTH: f32 = 46.;
    pub const TITLEBAR_DRAG_WIDTH: f32 = space::XXXL;
    pub const WINDOW_MIN_WIDTH: f32 = 260.;
    pub const WINDOW_MIN_HEIGHT: f32 = 96.;
    pub const WINDOW_INITIAL_WIDTH: f32 = 1120.;
    pub const WINDOW_INITIAL_HEIGHT: f32 = 760.;
    pub const TAB_LEFT_INSET: f32 = space::MD;
    pub const TAB_MAX_WIDTH: f32 = 240.;
    pub const RAIL_WIDTH: f32 = space::XS;
    pub const RAIL_INSET_Y: f32 = 5.;
    pub const INSERT_CARET_WIDTH: f32 = 1.5;
    pub const INDENT_GUIDE_WIDTH: f32 = 1.;
    // Compact path: one full text line and enough room for the pane focus stripe.
    pub const BREADCRUMB_HEIGHT: f32 = 26.;
    pub const BREADCRUMB_MIN_CURRENT_WIDTH: f32 = 38.;
    pub const BREADCRUMB_SEGMENT_MAX_FRACTION: f32 = 0.22;
    pub const PANE_HEADER_DETAIL_MAX_FRACTION: f32 = 0.34;
    pub const TERMINAL_MODE_MAX_FRACTION: f32 = 0.36;
    pub const PANE_FOCUS_WIDTH: f32 = 28.;
    pub const ROW_HEIGHT: f32 = 28.;
    pub const GRID_TEXT_HEIGHT: f32 = 22.;
    pub const LIST_ICON_SLOT: f32 = space::XXXL + space::LG;
    pub const LIST_ICON_SIZE: f32 = 22.;
    pub const NUMBER_GUTTER_MIN: f32 = space::XXXL + space::XL;
    pub const NUMBER_GUTTER_PADDING: f32 = space::XL;
    pub const LIST_EDGE_PADDING: f32 = space::MD;
    pub const MARK_SIZE: f32 = space::SM;
    pub const MARK_END_INSET: f32 = 1.;
    // Match the titlebar in every mode, while reserving the complete command
    // surface (22px) inside the 4px vertical insets and the one-pixel divider.
    pub const FOOTER_HEIGHT: f32 = TITLEBAR_HEIGHT;
    pub const DETAIL_DATE_WIDTH: f32 = 136.;
    pub const DETAIL_CELL_INSET: f32 = space::MD;
    pub const DETAIL_KIND_WIDTH: f32 = 88.;
    pub const DETAIL_SIZE_WIDTH: f32 = 88.;
    // Compact siblings keep all three roles. The date drops time only; kind
    // and size retain their own cells. Reserve the actual editor cell advance.
    pub const DETAIL_COMPACT_DATE_WIDTH: f32 = 88.;
    pub const DETAIL_COMPACT_KIND_WIDTH: f32 = 56.;
    pub const DETAIL_COMPACT_SIZE_WIDTH: f32 = 80.;
    pub const DETAIL_COMPACT_CELL_INSET: f32 = space::SM;
    pub const GRID_MIN_COLUMNS: u16 = 12;
    pub const DETAIL_FULL_NAME_COLUMNS: u16 = 24;
    pub const ANCHOR_FRACTION: f32 = 0.20;
    pub const ANCHOR_MAX_FRACTION: f32 = 0.35;
    pub const ANCHOR_ICON: f32 = space::XL;
    // Original monochrome navigation glyphs and pending folder fallback.
    pub const LOCATION_ICON_STROKE: f32 = 1.4;
    pub const FALLBACK_FILE_WIDTH: f32 = 10.;
    pub const FALLBACK_FILE_HEIGHT: f32 = 13.;
    pub const DIALOG_WIDTH: f32 = 680.;
    pub const INDEX_WIDTH: f32 = 720.;
    pub const RECYCLE_WIDTH: f32 = 940.;
    pub const MODAL_MAX_HEIGHT_FRACTION: f32 = 0.95;
    pub const HELP_MAX_HEIGHT: f32 = 640.;
    pub const HELP_MARGIN: f32 = space::LG;
    pub const HELP_ROW_STEP: f32 = ROW_HEIGHT;
    pub const HELP_CARET_HEIGHT: f32 = space::XXL;
    pub const HELP_QUERY_MAX_FRACTION: f32 = 0.76;
    pub const HELP_KEY_COLUMN_FRACTION: f32 = 0.5;
    pub const INDEX_CARET_HEIGHT: f32 = 21.;
    pub const PICKER_CARET_HEIGHT: f32 = 22.;
    pub const REVIEW_LABEL_WIDTH: f32 = 72.;
    pub const RESULT_NAME_FRACTION: f32 = 0.5;
    pub const RESULT_MARK_WIDTH: f32 = space::XL;
    pub const RECYCLE_RESULTS_MAX_HEIGHT: f32 = 450.;
    pub const MENU_MARGIN: f32 = space::SM;
    pub const MENU_MAX_WIDTH: f32 = 260.;
    pub const MENU_MAX_HEIGHT: f32 = 560.;
    pub const PREVIEW_MAX_WIDTH_FRACTION: f32 = 0.8;
    pub const PREVIEW_MAX_HEIGHT_FRACTION: f32 = 0.85;
}

pub(crate) mod color {
    // Neutral charcoal, based on the reference screenshot. The background,
    // text, selection and accent are shared by workspace and modal roles.
    // Custom editor colors still resolve in workspace_palette.rs.
    pub const CANVAS: u32 = 0x202020;
    pub const WORKSPACE: u32 = 0x1b1b1b;
    pub const TAB: u32 = SELECTION;
    pub const BORDER: u32 = 0x303030;
    pub const STRUCTURE: u32 = 0x454545;
    pub const TEXT: u32 = 0xececec;
    pub const MUTED: u32 = 0xbcbcbc;
    pub const NUMBER_TEXT: u32 = 0x9e9e9e;
    pub const CURRENT_DETAIL: u32 = 0xd0d0d0;
    pub const FOCUS: u32 = 0xa8b5b7;
    pub const MARK: u32 = 0xe8b17b;
    pub const CURSOR_ROW: u32 = SELECTION;
    pub const MARKED_ROW: u32 = 0x322d28;
    pub const LIGHT_FOCUS: u32 = 0x2e5c73;
    pub const LIGHT_FOCUS_FALLBACK: u32 = 0x234658;
    pub const DARK_FOCUS_FALLBACK: u32 = 0xd1dcde;
    pub const LIGHT_CURSOR_ROW: u32 = 0xe8eef2;
    pub const PANEL: u32 = CANVAS;
    pub const PANEL_OUTLINE: u32 = 0x454545;
    pub const CONTROL_BORDER: u32 = 0x505050;
    pub const PRIMARY: u32 = SELECTION;
    pub const PRIMARY_HOVER: u32 = 0x404040;
    pub const PRIMARY_BORDER: u32 = 0x788789;
    pub const SELECTION: u32 = 0x333333;
    pub const HOVER: u32 = 0x2b2b2b;
    pub const SCRIM: u32 = 0x1b1b_1b64;
    pub const INFO: u32 = 0x9bbce8;
    pub const SUCCESS: u32 = 0x9bd4b0;
    pub const WARNING: u32 = 0xffce62;
    pub const ERROR: u32 = 0xf0a2a5;
    pub const IME_BACKGROUND: u32 = 0xb8dfff;
    pub const IME_TEXT: u32 = 0x000000;
    pub const HELP_IME_TEXT: u32 = CANVAS;
    pub const CAPTION_CLOSE_HOVER: u32 = 0xc42b1c;
    pub const CAPTION_CLOSE_TEXT: u32 = 0xffffff;
    pub const FALLBACK_FOLDER: u32 = 0xd8bc7a;
    pub const FALLBACK_FILE: u32 = 0x8da5b8;
    pub const GIT_CHANGED: u32 = 0xf2ce75;
    pub const GIT_ADDED: u32 = 0x85e0a3;
    pub const GIT_DELETED: u32 = 0xff7878;
    pub const GIT_OTHER: u32 = 0x95adbd;
    pub const GIT_CHANGED_LIGHT: u32 = 0x80570d;
    pub const GIT_ADDED_LIGHT: u32 = 0x17623b;
    pub const GIT_DELETED_LIGHT: u32 = 0xa52b36;
    pub const GIT_OTHER_LIGHT: u32 = 0x315b72;
    pub const SYNTAX_COMMENT: u32 = 0x89bd92;
    pub const SYNTAX_KEYWORD: u32 = 0x99cffe;
    pub const SYNTAX_STRING: u32 = 0xeac48c;
    pub const SYNTAX_NUMBER: u32 = 0xc9a9fa;
}

#[cfg(test)]
mod tests {
    use super::{geometry, space};

    #[test]
    fn footer_reserves_command_surface_without_clipping() {
        assert_eq!(geometry::FOOTER_HEIGHT, geometry::TITLEBAR_HEIGHT);
        assert_eq!(geometry::FOOTER_HEIGHT, 34.);
        let content = geometry::FOOTER_HEIGHT - 2. * space::SM - 1.;
        assert!(content >= geometry::GRID_TEXT_HEIGHT);
    }
}
