//! Quiet Modern surfaces and independent signals for the normal GPUI editor listing.
//! No GPUI objects here: palette/contrast and role precedence are testable
//! without starting a native window or changing the Neovim highlight state.

use crate::design_tokens::{color, geometry};
use fyler_core::{
    editor::{EditorSnapshot, Mode},
    gitstatus::GitBadge,
    grid::{Grid, GridColors},
};
use fyler_gui::tree_view::INDENT_UNIT_PX;

// Shared by the native listing and the independent GPUI pickers and dialogs.
pub(crate) const NATIVE_TEXT: u32 = color::TEXT;

const STOCK_FOREGROUND: u32 = 0xe0e2ea;
const STOCK_BACKGROUND: u32 = 0x14161b;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowSignal {
    Plain,
    Cursor,
    Mark,
    CursorAndMark,
}

impl RowSignal {
    pub(crate) const fn new(cursor: bool, marked: bool) -> Self {
        match (cursor, marked) {
            (false, false) => Self::Plain,
            (true, false) => Self::Cursor,
            (false, true) => Self::Mark,
            (true, true) => Self::CursorAndMark,
        }
    }

    pub(crate) const fn has_cursor(self) -> bool {
        matches!(self, Self::Cursor | Self::CursorAndMark)
    }

    pub(crate) const fn has_mark(self) -> bool {
        matches!(self, Self::Mark | Self::CursorAndMark)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub canvas: u32,
    pub workspace: u32,
    pub header: u32,
    pub tab: u32,
    pub border: u32,
    pub structure: u32,
    pub text: u32,
    pub muted: u32,
    numbers: u32,
    current_detail: u32,
    pub focus: u32,
    pub mark: u32,
    cursor_row: u32,
    marked_row: u32,
}

impl Palette {
    const DARK: Self = Self {
        canvas: color::CANVAS,
        workspace: color::WORKSPACE,
        header: color::WORKSPACE,
        tab: color::TAB,
        border: color::BORDER,
        structure: color::STRUCTURE,
        text: NATIVE_TEXT,
        muted: color::MUTED,
        numbers: color::NUMBER_TEXT,
        current_detail: color::CURRENT_DETAIL,
        focus: color::FOCUS,
        mark: color::MARK,
        cursor_row: color::CURSOR_ROW,
        marked_row: color::MARKED_ROW,
    };

    const LIGHT: Self = Self {
        canvas: 0xf2f0eb,
        workspace: 0xfbf9f5,
        header: 0xfbf9f5,
        tab: 0xe4e2dc,
        border: 0xcecbc5,
        structure: 0xb8b5b0,
        text: 0x24272a,
        muted: 0x5a6064,
        numbers: 0x5a6064,
        current_detail: 0x47565e,
        focus: color::LIGHT_FOCUS,
        mark: 0x87491f,
        cursor_row: color::LIGHT_CURSOR_ROW,
        marked_row: 0xf5ece1,
    };

    pub(crate) fn for_grid(defaults: GridColors) -> Self {
        let light = defaults.background.is_some_and(|bg| luminance(bg) > 0.45);
        let base = if light { Self::LIGHT } else { Self::DARK };
        let stock = matches!(
            (defaults.foreground, defaults.background),
            (Some(STOCK_FOREGROUND), Some(STOCK_BACKGROUND))
                | (Some(STOCK_BACKGROUND), Some(STOCK_FOREGROUND))
        );
        if stock {
            return base;
        }
        let Some(bg) = defaults.background else {
            return if let Some(text) = defaults.foreground {
                Self {
                    text,
                    muted: readable_muted(text, base.workspace),
                    numbers: readable_text(mix(text, base.workspace, 0.34), text, base.workspace),
                    current_detail: readable_muted(text, base.cursor_row),
                    ..base
                }
            } else {
                base
            };
        };
        let text = defaults.foreground.unwrap_or(base.text);
        // A custom editor theme retains its own breadcrumb surface; blend the
        // title and command strip with the matching base chrome.
        let header = bg;
        let focus = role_contrast(
            base.focus,
            header,
            if light {
                color::LIGHT_FOCUS_FALLBACK
            } else {
                color::DARK_FOCUS_FALLBACK
            },
        );
        let mark = role_contrast(base.mark, bg, if light { 0x6c3815 } else { 0xffc998 });
        Self {
            canvas: mix(bg, base.canvas, 0.72),
            workspace: bg,
            header,
            tab: mix(bg, base.tab, 0.72),
            border: mix(bg, base.border, 0.72),
            structure: mix(bg, base.structure, 0.72),
            text,
            muted: readable_muted(text, bg),
            numbers: readable_text(mix(text, bg, 0.34), text, bg),
            current_detail: readable_muted(text, mix(bg, focus, 0.09)),
            focus,
            mark,
            cursor_row: mix(bg, focus, 0.09),
            marked_row: mix(bg, mark, 0.09),
        }
    }

    pub(crate) fn chrome_text(self, active: bool) -> u32 {
        let preferred = if active { self.text } else { self.muted };
        readable_text(preferred, self.text, self.canvas)
    }

    pub(crate) fn breadcrumb_text(self, active: bool) -> u32 {
        let preferred = if active { self.text } else { self.muted };
        readable_text(preferred, self.text, self.header)
    }

    pub(crate) fn tab_text(self) -> u32 {
        if contrast(self.text, self.tab) >= 4.5 {
            self.text
        } else {
            contrasting_gray(self.tab)
        }
    }

    pub(crate) fn canvas_text(self, active: bool) -> u32 {
        let preferred = if active { self.focus } else { self.muted };
        if contrast(preferred, self.canvas) >= 4.5 {
            preferred
        } else {
            contrasting_gray(self.canvas)
        }
    }

    /// The tab label stays neutral; the underline carries selection.
    pub(crate) fn tab_label(self, selected: bool) -> u32 {
        readable_text(
            if selected { self.text } else { self.muted },
            self.text,
            self.canvas,
        )
    }

    pub(crate) fn number_text(self, signal: RowSignal) -> u32 {
        readable_text(
            if signal.has_cursor() {
                self.focus
            } else {
                self.numbers
            },
            self.text,
            self.row(signal),
        )
    }

    pub(crate) fn detail_text(self, signal: RowSignal) -> u32 {
        readable_text(
            if signal.has_cursor() {
                self.current_detail
            } else {
                self.muted
            },
            self.text,
            self.row(signal),
        )
    }

    /// Git letters retain their semantic tone on light and dark backgrounds.
    /// The symbol itself remains meaningful even on a custom theme that
    /// requires the neutral contrast fallback.
    pub(crate) fn git_text(self, badge: GitBadge, signal: RowSignal) -> u32 {
        let (dark, light) = match badge {
            GitBadge::Modified | GitBadge::Renamed => {
                (color::GIT_CHANGED, color::GIT_CHANGED_LIGHT)
            }
            GitBadge::Added => (color::GIT_ADDED, color::GIT_ADDED_LIGHT),
            GitBadge::Deleted | GitBadge::Conflicted => {
                (color::GIT_DELETED, color::GIT_DELETED_LIGHT)
            }
            GitBadge::Untracked => (color::GIT_OTHER, color::GIT_OTHER_LIGHT),
        };
        let bg = self.row(signal);
        readable_text(dark, light, bg)
    }

    pub(crate) fn row(self, signal: RowSignal) -> u32 {
        match signal {
            RowSignal::Plain => self.workspace,
            RowSignal::Cursor => self.cursor_row,
            // Marks remain independent of the cursor. The cursor indicator on a
            // marked row is the accent rail and the block, never a competing tint.
            RowSignal::Mark | RowSignal::CursorAndMark => self.marked_row,
        }
    }

    pub(crate) fn cell(
        self,
        attributes: GridColors,
        row: RowSignal,
        pane_focused: bool,
        block_cursor: bool,
    ) -> (u32, u32) {
        if block_cursor && pane_focused && row.has_cursor() && attributes == GridColors::default() {
            return (contrasting_gray(self.focus), self.focus);
        }
        let mut fg =
            attributes
                .foreground
                .unwrap_or(if pane_focused { self.text } else { self.muted });
        // Never paint over Neovim's explicit highlights (search, Visual,
        // diagnostics, etc.). A reversed semantic cell likewise keeps its
        // normal background before the existing inversion.
        let proposed = self.row(row);
        let mut bg = attributes.background.unwrap_or_else(|| {
            if !attributes.reverse
                && (proposed == self.workspace
                    || contrast(fg, proposed) >= contrast(fg, self.workspace).min(4.5))
            {
                proposed
            } else {
                self.workspace
            }
        });
        if attributes.reverse ^ block_cursor {
            std::mem::swap(&mut fg, &mut bg);
        }
        (fg, bg)
    }
}

/// The startup Neovim line grid uses ordinary 8-cell tabs. If a view does
/// not attest to this shape (e.g. user tabstop, list mode or scroll), keep
/// its native cells and cursor positions instead of guessing.
const NATIVE_TAB: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GridIndent {
    pub depth: usize,
    pub editor_cells: usize,
}

impl GridIndent {
    pub(crate) fn for_row(row: &[fyler_core::grid::GridCell], raw: &str) -> Self {
        let line = fyler_gui::conceal::conceal_line(raw);
        if line.depth == 0 || line.display.is_empty() {
            return Self::default();
        }
        // Neovim's tabs still expand from the raw virtual column, including
        // the concealed ID. Every complete tab stop in that prefix adds a
        // visible block of spaces before the first real glyph.
        let id_cells = fyler_core::grammar::id_prefix_len(raw);
        let editor_cells = (id_cells / NATIVE_TAB)
            .saturating_add(line.depth)
            .saturating_mul(NATIVE_TAB);
        // Also recognize the physical width with the concealed prefix
        // subtracted. Some redraws retain only the remainder of the first
        // tab stop. In either form the actual name must begin exactly
        // after the expected blank cells, including any leading name spaces.
        [editor_cells, editor_cells.saturating_sub(id_cells)]
            .into_iter()
            .filter(|&width| width > 0)
            .find(|&width| {
                row.split_at_checked(width)
                    .is_some_and(|(indent, drawn_name)| {
                        indent.iter().all(|cell| cell.text.as_ref() == " ")
                            && shows_name_prefix(drawn_name, line.display)
                    })
            })
            .map_or_else(Self::default, |editor_cells| Self {
                depth: line.depth,
                editor_cells,
            })
    }

    pub(crate) fn for_insert_row(
        row: &[fyler_core::grid::GridCell],
        raw: &str,
        byte_col: usize,
        grid_col: usize,
    ) -> Self {
        // A tab-only draft has no name glyph yet to attest its indent:
        // require the raw Insert cursor and the expanded grid end to agree.
        if !raw.is_empty()
            && raw.bytes().all(|byte| byte == b'\t')
            && byte_col == raw.len()
            && grid_col == raw.len().saturating_mul(NATIVE_TAB)
            && grid_col < row.len()
            && row.iter().all(|cell| cell.text.as_ref() == " ")
        {
            Self {
                depth: raw.len(),
                editor_cells: grid_col,
            }
        } else {
            Self::for_row(row, raw)
        }
    }

    pub(crate) fn indent_cell_width(self) -> f32 {
        if self.editor_cells == 0 {
            0.
        } else {
            self.depth as f32 * INDENT_UNIT_PX / self.editor_cells as f32
        }
    }

    pub(crate) fn guide_x(level: usize) -> f32 {
        (level as f32 + 0.5) * INDENT_UNIT_PX
    }

    pub(crate) fn caret_x(self, column: usize, text_cell_width: f32, gutter: f32) -> f32 {
        if column < self.editor_cells {
            column as f32 * self.indent_cell_width()
        } else {
            self.depth as f32 * INDENT_UNIT_PX
                + gutter
                + (column - self.editor_cells) as f32 * text_cell_width
        }
    }
}

fn shows_name_prefix(cells: &[fyler_core::grid::GridCell], mut name: &str) -> bool {
    let mut described_name = false;
    for cell in cells {
        let part = cell.text.as_ref();
        if name.is_empty() {
            // A shifted/copied neighbor is not an authority; require full
            // equality plus ordinary end-of-row blanks when it fits.
            if !part.is_empty() && part != " " {
                return false;
            }
        } else if let Some(rest) = name.strip_prefix(part) {
            described_name |= part.chars().any(|ch| ch != ' ');
            name = rest;
        } else {
            return false;
        }
    }
    // A genuine right clip can still show part of the name, but a blank row
    // or a left-clipped suffix must not become an independent decoration.
    described_name
}

/// Pane-local presentation only; never adds rows to the transfer selection.
#[derive(Default)]
pub(crate) struct ListingMarks {
    drawn_rows: Vec<usize>,
    summary_count: Option<usize>,
}

impl ListingMarks {
    pub(crate) fn for_grid(grid: &Grid, snapshot: &EditorSnapshot) -> Self {
        if snapshot.dirty
            || snapshot.mode != Mode::Normal
            || grid.changedtick != Some(snapshot.changedtick)
        {
            return Self::default();
        }
        let Some(marks) = grid.listed_marks.as_ref().filter(|marks| {
            marks.changedtick == snapshot.changedtick
                && marks.lines.binary_search(&snapshot.cursor.line).is_ok()
                && marks
                    .lines
                    .last()
                    .is_some_and(|&row| row < snapshot.lines.len())
        }) else {
            return Self::default();
        };
        // Only inspect visible grid rows, never collect or scan offscreen names.
        let mut drawn_rows = Vec::new();
        if let (Some(visible_marks), Some(viewport)) = (
            grid.visible_listed_marks(snapshot.changedtick),
            grid.visible_lines.as_ref(),
        ) {
            for (y, row) in grid.rows.iter().enumerate() {
                if visible_marks.contains(y)
                    && snapshot
                        .lines
                        .get(viewport.start + y)
                        .is_some_and(|line| draws_exact_name(row, &line.text))
                {
                    drawn_rows.push(y);
                }
            }
        }
        // If any confirmed mark cannot be placed safely, put the total in
        // the header rather than guessing which painted row should get it.
        let summary_count = (drawn_rows.len() < marks.lines.len()).then_some(marks.lines.len());
        Self {
            drawn_rows,
            summary_count,
        }
    }

    pub(crate) fn contains(&self, row: usize) -> bool {
        self.drawn_rows.binary_search(&row).is_ok()
    }

    pub(crate) fn summary_count(&self) -> Option<usize> {
        self.summary_count
    }
}

/// Screen-to-buffer offsets can be misleading after local folds or a
/// horizontal scroll. A marker is safe only beside the exact drawn name.
fn draws_exact_name(cells: &[fyler_core::grid::GridCell], line: &str) -> bool {
    let fyler_core::grammar::PrefixParse::WithId { rest, .. } =
        fyler_core::grammar::split_id_prefix(line)
    else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let shown: String = cells.iter().map(|cell| cell.text.as_ref()).collect();
    shown
        .trim_start_matches(' ')
        .strip_prefix(rest)
        .is_some_and(|tail| tail.bytes().all(|b| b == b' '))
}

/// Decoration outside the Neovim grid. Choose a single row-wide layout from
/// the measured pane width and editor font. All three details are present in
/// both full and compact modes. Only panes that cannot accommodate a usable
/// name grid and the compact columns hide metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DetailColumns {
    #[default]
    None,
    Compact,
    All,
}

impl DetailColumns {
    pub(crate) fn for_width(width: f32, fixed: f32, cell_width: f32) -> Self {
        // `fixed` includes numbers, icons, Git space, and the trailing pad.
        // Keep the same minimum actual editor columns used by grid resize.
        if !width.is_finite() || !fixed.is_finite() || !cell_width.is_finite() || cell_width <= 0. {
            return Self::None;
        }
        let remaining = (width - fixed).max(0.);
        if remaining
            >= Self::All.width() + f32::from(geometry::DETAIL_FULL_NAME_COLUMNS) * cell_width
        {
            Self::All
        } else if remaining
            >= Self::Compact.width() + f32::from(geometry::GRID_MIN_COLUMNS) * cell_width
        {
            Self::Compact
        } else {
            Self::None
        }
    }

    pub(crate) fn widths(self) -> [f32; 3] {
        match self {
            Self::None => [0.; 3],
            Self::Compact => [
                geometry::DETAIL_COMPACT_DATE_WIDTH,
                geometry::DETAIL_COMPACT_KIND_WIDTH,
                geometry::DETAIL_COMPACT_SIZE_WIDTH,
            ],
            Self::All => [
                geometry::DETAIL_DATE_WIDTH,
                geometry::DETAIL_KIND_WIDTH,
                geometry::DETAIL_SIZE_WIDTH,
            ],
        }
    }

    pub(crate) fn width(self) -> f32 {
        self.widths().iter().sum()
    }

    pub(crate) fn modified(self, value: &str) -> &str {
        // The OS scanner already produces YYYY-MM-DD HH:mm. Keep the
        // calendar date in a compact pane, not a clipped timestamp.
        if self == Self::Compact {
            value.split_once(' ').map_or(value, |(date, _)| date)
        } else {
            value
        }
    }
}

pub(crate) fn listing_number(line: usize, cursor: usize) -> usize {
    if line == cursor {
        line.saturating_add(1)
    } else {
        line.abs_diff(cursor)
    }
}

/// Do not attach info to a folded neighbor, a left-scrolled suffix, edited
/// display or to a Vim window that has its own number/sign/status columns.
pub(crate) fn displayed_entry<'a>(
    row: &[fyler_core::grid::GridCell],
    raw: &'a str,
    indent: GridIndent,
) -> Option<(fyler_core::EntryId, &'a str, bool)> {
    use fyler_core::grammar::{self, PrefixParse};
    let PrefixParse::WithId { id, rest } = grammar::split_id_prefix(raw) else {
        return None;
    };
    let (depth, display) = grammar::split_indent(rest);
    if depth != indent.depth || !shows_name_prefix(row.get(indent.editor_cells..)?, display) {
        return None;
    }
    let (name, directory) = grammar::split_dir_suffix(display);
    Some((id, name, directory))
}

pub(crate) fn listing_kind(name: &str, directory: bool) -> String {
    if directory {
        return "Folder".into();
    }
    // An extension is a filename classification, not a shell-registered type.
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "File".into(), |e| e.to_uppercase())
}

fn mix(a: u32, b: u32, weight: f64) -> u32 {
    [16, 8, 0].into_iter().fold(0, |rgb, shift| {
        let channel = |color: u32| f64::from((color >> shift) & 0xff);
        let amount = (channel(a) * (1.0 - weight) + channel(b) * weight).round() as u32;
        rgb | (amount << shift)
    })
}

fn luminance(color: u32) -> f64 {
    [16, 8, 0]
        .into_iter()
        .zip([0.2126, 0.7152, 0.0722])
        .map(|(shift, weight)| {
            let v = f64::from((color >> shift) & 0xff) / 255.0;
            weight
                * if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
        })
        .sum()
}

fn contrast(a: u32, b: u32) -> f64 {
    let a = luminance(a);
    let b = luminance(b);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn contrasting_gray(bg: u32) -> u32 {
    if contrast(0xffffff, bg) > contrast(0, bg) {
        0xffffff
    } else {
        0
    }
}

fn role_contrast(color: u32, bg: u32, alternate: u32) -> u32 {
    if contrast(color, bg) >= 3.0 {
        color
    } else if contrast(alternate, bg) >= 3.0 {
        alternate
    } else {
        contrasting_gray(bg)
    }
}

fn readable_text(preferred: u32, fallback: u32, bg: u32) -> u32 {
    if contrast(preferred, bg) >= 4.5 {
        preferred
    } else if contrast(fallback, bg) >= 4.5 {
        fallback
    } else {
        contrasting_gray(bg)
    }
}

fn readable_muted(text: u32, bg: u32) -> u32 {
    readable_text(mix(text, bg, 0.24), text, bg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_dialog_and_preview_colors_meet_text_contrast() {
        assert_eq!(
            (color::PANEL, color::TEXT, color::FOCUS),
            (0x202020, 0xececec, 0xa8b5b7)
        );
        for foreground in [
            color::TEXT,
            color::MUTED,
            color::INFO,
            color::SUCCESS,
            color::WARNING,
            color::ERROR,
            color::FOCUS,
            color::SYNTAX_COMMENT,
            color::SYNTAX_KEYWORD,
            color::SYNTAX_STRING,
            color::SYNTAX_NUMBER,
        ] {
            assert!(contrast(foreground, color::PANEL) >= 4.5, "{foreground:#x}");
        }
        for background in [
            color::PRIMARY,
            color::PRIMARY_HOVER,
            color::HOVER,
            color::SELECTION,
        ] {
            assert!(contrast(color::TEXT, background) >= 4.5);
        }
        // Muted metadata can appear within a selected/hovered picker row.
        for background in [color::HOVER, color::SELECTION] {
            assert!(contrast(color::MUTED, background) >= 4.5);
        }
        assert!(contrast(color::FOCUS, color::SELECTION) >= 3.0);
        for background in [color::PANEL, color::SELECTION, color::HOVER] {
            assert!(contrast(color::MARK, background) >= 4.5);
        }
        for foreground in [color::IME_TEXT, color::HELP_IME_TEXT] {
            assert!(contrast(foreground, color::IME_BACKGROUND) >= 4.5);
        }
        assert!(contrast(color::CAPTION_CLOSE_TEXT, color::CAPTION_CLOSE_HOVER) >= 4.5);
    }

    #[test]
    fn stock_dark_uses_neutral_charcoal_and_independent_mark_role() {
        let p = Palette::for_grid(GridColors {
            foreground: Some(STOCK_FOREGROUND),
            background: Some(STOCK_BACKGROUND),
            reverse: false,
        });
        assert_eq!(
            (p.canvas, p.workspace, p.header, p.border),
            (0x202020, 0x1b1b1b, 0x1b1b1b, 0x303030)
        );
        assert_eq!((p.focus, p.mark), (0xa8b5b7, 0xe8b17b));
        assert_eq!(p.chrome_text(false), 0xbcbcbc);
        assert_eq!(p.tab, 0x333333);
        assert!(contrast(p.tab_text(), p.tab) >= 4.5);
        assert_ne!(p.canvas_text(true), p.canvas_text(false));
        for active in [true, false] {
            assert!(contrast(p.canvas_text(active), p.canvas) >= 4.5);
        }
        let cursor = RowSignal::new(true, false);
        let mark = RowSignal::new(false, true);
        let both = RowSignal::new(true, true);
        assert_ne!(
            p.cell(GridColors::default(), cursor, true, false),
            p.cell(GridColors::default(), mark, true, false)
        );
        assert_eq!(p.row(cursor), 0x333333);
        assert_eq!(
            p.cell(GridColors::default(), cursor, true, false),
            (p.text, p.row(cursor))
        );
        assert_ne!(p.row(cursor), p.row(RowSignal::Plain));
        assert!(contrast(p.focus, p.row(cursor)) >= 4.5);
        assert_eq!(p.number_text(cursor), p.focus);
        assert_eq!(p.number_text(RowSignal::Plain), 0x9e9e9e);
        assert_eq!(p.detail_text(RowSignal::Plain), 0xbcbcbc);
        assert_eq!(p.detail_text(cursor), 0xd0d0d0);
        assert_eq!(p.tab_label(true), p.text);
        for signal in [RowSignal::Plain, cursor, mark, both] {
            assert!(contrast(p.number_text(signal), p.row(signal)) >= 4.5);
            assert!(contrast(p.detail_text(signal), p.row(signal)) >= 4.5);
            assert!(contrast(p.text, p.row(signal)) >= 4.5);
        }
        assert!(contrast(p.tab_label(false), p.canvas) >= 4.5);
        assert_eq!(p.row(mark), p.row(both));
        assert_eq!(p.cell(GridColors::default(), both, true, true).1, p.focus);
        assert!(!cursor.has_mark() && !mark.has_cursor() && both.has_cursor() && both.has_mark());
        assert!(contrast(p.focus, p.header) >= 3.0);
        assert!(contrast(p.mark, p.row(both)) >= 3.0);
        assert!(contrast(p.muted, p.workspace) >= 4.5);
    }

    #[test]
    fn breadcrumb_matches_listing_in_default_light_and_custom_palettes() {
        for p in [
            Palette::DARK,
            Palette::LIGHT,
            Palette::for_grid(GridColors {
                foreground: Some(0xbfc9b2),
                background: Some(0x202920),
                reverse: false,
            }),
        ] {
            assert_eq!(p.header, p.workspace);
            for active in [true, false] {
                assert!(contrast(p.breadcrumb_text(active), p.workspace) >= 4.5);
                assert!(contrast(p.chrome_text(active), p.canvas) >= 4.5);
            }
        }
    }

    #[test]
    fn git_symbols_keep_readable_contrast_in_every_listing_state() {
        for p in [
            Palette::DARK,
            Palette::LIGHT,
            Palette::for_grid(GridColors {
                foreground: Some(0x222222),
                background: Some(0x999999),
                reverse: false,
            }),
        ] {
            for signal in [
                RowSignal::Plain,
                RowSignal::Cursor,
                RowSignal::Mark,
                RowSignal::CursorAndMark,
            ] {
                for badge in [
                    GitBadge::Modified,
                    GitBadge::Added,
                    GitBadge::Deleted,
                    GitBadge::Renamed,
                    GitBadge::Untracked,
                    GitBadge::Conflicted,
                ] {
                    assert!(contrast(p.git_text(badge, signal), p.row(signal)) >= 4.5);
                }
            }
        }
        assert_ne!(
            Palette::LIGHT.git_text(GitBadge::Added, RowSignal::Plain),
            Palette::LIGHT.git_text(GitBadge::Deleted, RowSignal::Plain)
        );
    }

    #[test]
    fn listing_details_match_the_visible_entry_and_survive_narrow_splits() {
        assert_eq!(
            (0..5).map(|n| listing_number(n, 2)).collect::<Vec<_>>(),
            [2, 1, 3, 1, 2]
        );
        assert_eq!(listing_number(10002, 10000), 2);
        // Default 1120px side-by-side and Anchor-open 448px panes
        // both retain date, type and size after the actual grid gutters.
        let fixed = 102.;
        let cell = 8.5;
        assert_eq!(
            DetailColumns::for_width(559., fixed, cell),
            DetailColumns::Compact
        );
        assert_eq!(
            DetailColumns::for_width(447., fixed, cell),
            DetailColumns::Compact
        );
        assert_eq!(
            DetailColumns::for_width(900., fixed, cell),
            DetailColumns::All
        );
        assert_eq!(
            DetailColumns::for_width(350., fixed, cell),
            DetailColumns::None
        );
        let min =
            fixed + DetailColumns::Compact.width() + f32::from(geometry::GRID_MIN_COLUMNS) * cell;
        assert_eq!(
            DetailColumns::for_width(min - 0.01, fixed, cell),
            DetailColumns::None
        );
        assert_eq!(
            DetailColumns::for_width(min, fixed, cell),
            DetailColumns::Compact
        );
        assert_eq!(DetailColumns::Compact.widths(), [88., 56., 80.]);
        assert_eq!(DetailColumns::All.width(), 312.);
        assert_eq!(
            DetailColumns::Compact.modified("2026-12-27 12:34"),
            "2026-12-27"
        );
        assert_eq!(
            DetailColumns::All.modified("2026-12-27 12:34"),
            "2026-12-27 12:34"
        );
        // Larger custom fonts must not reserve columns at the expense of the
        // minimum real Neovim grid.
        assert_eq!(
            DetailColumns::for_width(447., fixed, 14.),
            DetailColumns::None
        );
        let cells = |s: &str| {
            s.chars()
                .map(|c| fyler_core::grid::GridCell {
                    text: c.to_string().into(),
                    highlight: 0,
                })
                .collect::<Vec<_>>()
        };
        let raw = "/7 \tchild.txt";
        let row = cells("        child.txt   ");
        let (_, name, dir) = displayed_entry(&row, raw, GridIndent::for_row(&row, raw)).unwrap();
        assert_eq!(listing_kind(name, dir), "TXT");
        assert_eq!(listing_kind("FOLDER.rs", true), "Folder");
        assert_eq!(listing_kind(".gitignore", false), "File");
        assert!(displayed_entry(&cells(" 2 other"), "/7 other", GridIndent::default()).is_none());
        assert!(displayed_entry(&cells("child.txt"), raw, GridIndent::default()).is_none());
        assert!(displayed_entry(&cells("other"), "unsaved", GridIndent::default()).is_none());
    }

    #[test]
    fn fold_indent_moves_icons_text_and_caret_by_twenty_per_level() {
        use fyler_core::grid::GridCell;
        let cells = |name: &str| {
            name.chars()
                .flat_map(|ch| {
                    let mut glyphs = vec![GridCell {
                        text: ch.to_string().into(),
                        highlight: 0,
                    }];
                    if ch == '確' || ch == '認' {
                        glyphs.push(GridCell {
                            text: "".into(),
                            highlight: 0,
                        });
                    }
                    glyphs
                })
                .collect::<Vec<_>>()
        };
        let nested = cells("                 確認.txt  ");
        let mapped = GridIndent::for_row(&nested, "/4999 \t\t 確認.txt");
        assert_eq!(
            mapped,
            GridIndent {
                depth: 2,
                editor_cells: 16
            }
        );
        assert_eq!(mapped.indent_cell_width() * 16., 40.);
        assert_eq!(GridIndent::guide_x(0), 10.);
        assert_eq!(GridIndent::guide_x(1), 30.);
        assert_eq!(mapped.caret_x(16, 9., 22.), 62.);
        assert_eq!(mapped.caret_x(18, 9., 22.), 80.);
        assert_eq!(mapped.caret_x(8, 9., 22.), 20.);
        assert_eq!(
            GridIndent::for_row(&cells("        確認"), "/4 \t確認-long.txt").depth,
            1
        );
        for row in [
            "    確認.txt",
            "        other.txt",
            "                 ",
            "  確認.txt",
        ] {
            assert_eq!(
                GridIndent::for_row(&cells(row), "/1 \t確認.txt"),
                GridIndent::default()
            );
        }
        let concealed_long_id = "/123456789 \t\tthird.txt";
        let wide_indent = cells(&format!("{}third.txt", " ".repeat(24)));
        let mapped = GridIndent::for_row(&wide_indent, concealed_long_id);
        assert_eq!(
            mapped,
            GridIndent {
                depth: 2,
                editor_cells: 24
            }
        );
        assert!((mapped.indent_cell_width() * 24. - 40.).abs() < 0.001);
        assert!(displayed_entry(&wide_indent, concealed_long_id, mapped).is_some());
        assert_eq!(
            GridIndent::for_row(
                &cells("                        wrong.txt"),
                concealed_long_id
            ),
            GridIndent::default()
        );
        for (raw, width) in [("/77 \tchild/", 4), ("/77 \t\t test.yaml", 12)] {
            let row = cells(&format!(
                "{}{}",
                " ".repeat(width),
                fyler_gui::conceal::conceal_line(raw).display
            ));
            let mapped = GridIndent::for_row(&row, raw);
            assert_eq!(mapped.editor_cells, width);
            assert!(displayed_entry(&row, raw, mapped).is_some());
        }
        let ordinary = GridIndent::for_row(&cells("ordinary.txt"), "/1 ordinary.txt");
        assert_eq!(ordinary, GridIndent::default());
        assert_eq!(ordinary.caret_x(2, 9., 22.), 40.);
    }

    #[test]
    fn verifies_real_drawn_name_before_painting_a_mark() {
        let visible = [fyler_core::grid::GridCell {
            text: " 確認.txt  ".into(),
            highlight: 0,
        }];
        assert!(draws_exact_name(&visible, "/7 確認.txt"));
        assert!(!draws_exact_name(&visible, "/8 folded-neighbor.txt"));
        assert!(!draws_exact_name(&visible, "/9 確認"));
        assert!(!draws_exact_name(&visible, "確認.txt"));
    }

    #[test]
    fn clipped_or_offscreen_marks_use_pane_count_without_marking_a_neighbor() {
        use fyler_core::{
            editor::{Cursor, EditorLine},
            grid::{GridCell, ListedMarks},
        };
        let display_row = |name: &str| {
            vec![GridCell {
                text: name.into(),
                highlight: 0,
            }]
        };
        let mut snapshot = EditorSnapshot {
            changedtick: 7,
            lines: [
                EditorLine::new("/1 a-long-filename.txt"),
                EditorLine::new("/2 neighbor.txt"),
                EditorLine::new("/3 確認-long-filename.txt"),
            ]
            .into(),
            cursor: Cursor { line: 2, col: 0 },
            ..EditorSnapshot::empty()
        };
        let mut grid = Grid {
            changedtick: Some(7),
            visible_lines: Some(0..3),
            listed_marks: Some(
                ListedMarks {
                    changedtick: 7,
                    lines: vec![0, 2],
                }
                .into(),
            ),
            rows: vec![
                display_row("a-long-filename.txt"),
                // Even if a neighbor draws an identical name, it is not selected.
                display_row("a-long-filename.txt"),
                display_row("確認-long-filename.txt"),
            ],
            ..Grid::default()
        };
        let wide = ListingMarks::for_grid(&grid, &snapshot);
        assert!(wide.contains(0) && wide.contains(2) && !wide.contains(1));
        assert_eq!(wide.summary_count(), None);

        grid.rows[0] = display_row("a-long-file");
        let mixed = ListingMarks::for_grid(&grid, &snapshot);
        assert!(mixed.contains(2) && !mixed.contains(0) && !mixed.contains(1));
        assert_eq!(mixed.summary_count(), Some(2));

        grid.rows[2] = display_row("確認-long");
        let narrow = ListingMarks::for_grid(&grid, &snapshot);
        assert!((0..3).all(|row| !narrow.contains(row)));
        assert_eq!(narrow.summary_count(), Some(2));

        grid.rows = vec![
            display_row("neighbor.txt"),
            display_row("確認-long-filename.txt"),
        ];
        grid.visible_lines = Some(1..3);
        let offscreen = ListingMarks::for_grid(&grid, &snapshot);
        assert!(!offscreen.contains(0) && offscreen.contains(1));
        assert_eq!(offscreen.summary_count(), Some(2));
        grid.wrapped_rows = vec![true];
        let no_row_link = ListingMarks::for_grid(&grid, &snapshot);
        assert!(!no_row_link.contains(1));
        assert_eq!(no_row_link.summary_count(), Some(2));

        snapshot.cursor.line = 1;
        assert_eq!(
            ListingMarks::for_grid(&grid, &snapshot).summary_count(),
            None
        );
        snapshot.cursor.line = 2;
        snapshot.dirty = true;
        assert_eq!(
            ListingMarks::for_grid(&grid, &snapshot).summary_count(),
            None
        );
        snapshot.dirty = false;
        snapshot.mode = Mode::VisualLine;
        assert_eq!(
            ListingMarks::for_grid(&grid, &snapshot).summary_count(),
            None
        );
        snapshot.mode = Mode::Normal;
        snapshot.changedtick += 1;
        assert_eq!(
            ListingMarks::for_grid(&grid, &snapshot).summary_count(),
            None
        );
        snapshot.changedtick = 7;
        grid.listed_marks = None;
        assert_eq!(
            ListingMarks::for_grid(&grid, &snapshot).summary_count(),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires Neovim; exercises the GPUI editor entry point without a native window"]
    async fn real_grid_narrow_split_keeps_the_exact_selection_visible_as_a_count()
    -> anyhow::Result<()> {
        use anyhow::Context as _;
        use fyler_core::{
            editor::{EditorCommand, EditorEngine, EditorEvent, EditorLine, Key, KeyInput},
            keymap::EditorAction,
        };
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;

        let fixture = tempfile::tempdir()?;
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let (engine, mut events) =
            NvimEngine::start_with_grid(NvimConfig::new(exe, fixture.path().into()), 40, 8).await?;
        let ascii = "a-long-filename.txt";
        let unicode = "確認-long-filename.txt";
        engine.set_initial_lines(vec![
            EditorLine::new(format!("/1 {ascii}")),
            EditorLine::new("/2 neighbor.txt"),
            EditorLine::new(format!("/3 {unicode}")),
        ])?;
        let tick = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = engine.snapshot();
                if snapshot.lines.len() == 3 {
                    break snapshot.changedtick;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("fixture listing")?;
        engine.send(EditorCommand::SelectFiles(vec![
            (2, unicode.into()),
            (0, ascii.into()),
        ]))?;
        let at_width = |columns| {
            let engine = engine.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let snapshot = engine.snapshot();
                        if let Some(grid) = engine.grid()
                            && grid.rows.first().is_some_and(|row| row.len() == columns)
                            && snapshot.cursor.line == 2
                            && grid.visible_listed_marks(tick).is_some()
                        {
                            break ListingMarks::for_grid(&grid, &snapshot);
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
            }
        };
        let wide = at_width(40).await.context("wide grid")?;
        assert!(wide.contains(0) && !wide.contains(1) && wide.contains(2));
        assert_eq!(wide.summary_count(), None);

        engine.send(EditorCommand::ResizeGrid {
            columns: 12,
            rows: 8,
        })?;
        let narrow = at_width(12).await.context("narrow grid")?;
        assert!((0..3).all(|row| !narrow.contains(row)));
        assert_eq!(narrow.summary_count(), Some(2));
        for key in ['g', 'c'] {
            engine.send(EditorCommand::Key(KeyInput {
                key: Key::Char(key),
                mods: Default::default(),
            }))?;
        }
        // Observe read-only editor intent; never deliver it to a Host or clipboard.
        let (lines, action_tick) = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(event) = events.recv().await {
                if let EditorEvent::SelectedFiles {
                    action: EditorAction::TransferCopy,
                    lines,
                    changedtick,
                } = event
                {
                    return Some((lines, changedtick));
                }
            }
            None
        })
        .await?
        .context("checked sparse transfer intent")?;
        assert_eq!(lines, [0, 2]);
        assert_eq!(action_tick, tick);

        engine.send(EditorCommand::ResizeGrid {
            columns: 40,
            rows: 8,
        })?;
        let expanded = at_width(40).await.context("expanded grid")?;
        assert!(expanded.contains(0) && !expanded.contains(1) && expanded.contains(2));
        assert_eq!(expanded.summary_count(), None);
        assert_eq!(engine.snapshot().changedtick, tick);
        assert!(!engine.snapshot().dirty);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires compatible Neovim"]
    async fn real_neovim_keeps_expanded_rows_attested_after_pane_resize() -> anyhow::Result<()> {
        use anyhow::Context;
        use fyler_core::{EditorCommand, EditorEngine, EditorLine};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;
        let exe = std::env::var_os("FYLER_NVIM_EXE").context("FYLER_NVIM_EXE")?;
        let (engine, _) = NvimEngine::start_with_grid(
            NvimConfig::new(exe.into(), std::env::current_dir()?),
            70,
            8,
        )
        .await?;
        let listing = [
            "/5 expanded/",
            "/4 \tshort/",
            "/71 \t leading/",
            "/728 \tchild/",
            "/9821 \t\t日本語.txt",
            "/53245 \t\tfile.txt",
            "/717001 \t\tsix_digits.txt",
            "/123456789 \t\tthird.txt",
            "/39 end",
        ];
        engine.set_initial_lines(listing.into_iter().map(EditorLine::new).collect())?;
        for columns in [70u16, 36, 70] {
            engine.send(EditorCommand::ResizeGrid { columns, rows: 12 })?;
            let grid = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let snapshot = engine.snapshot();
                    if let Some(grid) = engine.grid()
                        && grid
                            .rows
                            .first()
                            .is_some_and(|r| r.len() == usize::from(columns))
                        && snapshot.lines.len() == listing.len()
                        && grid
                            .visible_lines
                            .as_ref()
                            .is_some_and(|lines| lines.start == 0 && lines.end >= listing.len())
                    {
                        break grid;
                    }
                    engine.acknowledge_grid_update();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .context("listing viewport")?;
            for (raw, row) in listing.into_iter().zip(&grid.rows) {
                let indent = GridIndent::for_row(row, raw);
                let drawn = row
                    .iter()
                    .map(|cell| cell.text.as_ref())
                    .collect::<String>();
                assert!(
                    displayed_entry(row, raw, indent).is_some(),
                    "{columns}: {raw:?} as {drawn:?}, {indent:?}"
                );
            }
            engine.acknowledge_grid_update();
        }
        Ok(())
    }

    #[test]
    fn insert_indent_requires_matching_raw_and_painted_cursor_columns() {
        let blank = fyler_core::grid::GridCell {
            text: " ".into(),
            highlight: 0,
        };
        let mut row = vec![blank; 24];
        let first_name_x = GridIndent::for_insert_row(&row, "\t\t", 2, 16);
        assert_eq!(
            first_name_x,
            GridIndent {
                depth: 2,
                editor_cells: 16
            }
        );
        assert_eq!(first_name_x.caret_x(16, 9., 38.), 78.);
        assert_eq!(
            GridIndent::for_insert_row(&row, "\t\t", 1, 16),
            GridIndent::default()
        );
        assert_eq!(
            GridIndent::for_insert_row(&row, "\t\t", 2, 8),
            GridIndent::default()
        );
        row[17].text = "x".into();
        assert_eq!(
            GridIndent::for_insert_row(&row, "\t\t", 2, 16),
            GridIndent::default()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires compatible Neovim"]
    async fn real_insert_caret_starts_at_the_nested_name_column_before_typing() -> anyhow::Result<()>
    {
        use anyhow::Context;
        use fyler_core::editor::{Key, KeyInput, Mode};
        use fyler_core::{EditorCommand, EditorEngine, EditorLine};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;

        let exe = std::env::var_os("FYLER_NVIM_EXE").context("FYLER_NVIM_EXE")?;
        let (engine, _) = NvimEngine::start_with_grid(
            NvimConfig::new(exe.into(), std::env::current_dir()?),
            70,
            8,
        )
        .await?;
        let initial = ["/1 top/", "/2 \tnested/", "/3 \t\texisting.txt"]
            .into_iter()
            .map(EditorLine::new)
            .collect::<Vec<_>>();
        engine.set_initial_lines(initial.clone())?;
        let key = |key| {
            engine.send(EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            }))
        };
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, async {
            while engine.snapshot().lines.as_ref() != initial {
                engine.acknowledge_grid_update();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        key(Key::Char('j'))?;
        key(Key::Char('o'))?;
        let (snap, grid) = tokio::time::timeout(wait, async {
            loop {
                let snap = engine.snapshot();
                if snap.mode == Mode::Insert
                    && snap.cursor.line == 2
                    && snap
                        .lines
                        .get(2)
                        .is_some_and(|line| line.text.as_ref() == "\t\t")
                    && let Some(grid) = engine.grid()
                    && grid.changedtick == Some(snap.changedtick)
                    && grid.cursor.0 == 2
                    && grid
                        .visible_lines
                        .as_ref()
                        .is_some_and(|area| area.start == 0)
                {
                    break (snap, grid);
                }
                engine.acknowledge_grid_update();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("tab-only draft in the visible grid")?;
        let indent =
            GridIndent::for_insert_row(&grid.rows[2], "\t\t", snap.cursor.col, grid.cursor.1);
        assert_eq!(
            indent,
            GridIndent {
                depth: 2,
                editor_cells: 16
            },
            "raw cursor: {:?}; grid cursor: {:?}",
            snap.cursor,
            grid.cursor
        );
        assert_eq!(indent.caret_x(grid.cursor.1, 9., 38.), 78.);
        Ok(())
    }

    #[test]
    fn editor_colors_win_over_tints_and_a_light_override_is_readable() {
        let custom = GridColors {
            foreground: Some(0x21252b),
            background: Some(0xf8fcfb),
            reverse: false,
        };
        let p = Palette::for_grid(custom);
        assert_eq!(p.workspace, 0xf8fcfb);
        assert_eq!(
            p.cell(GridColors::default(), RowSignal::Plain, true, false),
            (0x21252b, 0xf8fcfb)
        );
        let semantic = GridColors {
            foreground: Some(0x101020),
            background: Some(0xedc645),
            reverse: false,
        };
        assert_eq!(
            p.cell(semantic, RowSignal::CursorAndMark, false, false),
            (0x101020, 0xedc645)
        );
        assert_eq!(
            p.cell(semantic, RowSignal::CursorAndMark, true, true),
            (0xedc645, 0x101020)
        );
        assert!(contrast(p.breadcrumb_text(true), p.header) >= 4.5);
        for active in [true, false] {
            assert!(contrast(p.canvas_text(active), p.canvas) >= 4.5);
        }
        assert!(contrast(p.focus, p.header) >= 3.0);
        assert!(contrast(p.mark, p.workspace) >= 3.0);
        assert_ne!(p.row(RowSignal::Cursor), p.workspace);
        assert_eq!(p.row(RowSignal::Mark), p.row(RowSignal::CursorAndMark));
        for signal in [
            RowSignal::Plain,
            RowSignal::Cursor,
            RowSignal::Mark,
            RowSignal::CursorAndMark,
        ] {
            assert!(contrast(p.number_text(signal), p.row(signal)) >= 4.5);
            assert!(contrast(p.detail_text(signal), p.row(signal)) >= 4.5);
        }
        assert!(contrast(p.tab_label(true), p.canvas) >= 4.5);
    }

    #[test]
    fn custom_dark_grid_retains_user_colors_and_readable_details() {
        let p = Palette::for_grid(GridColors {
            foreground: Some(0xbfc9b2),
            background: Some(0x202920),
            reverse: false,
        });
        assert_eq!(p.workspace, 0x202920);
        assert_eq!(p.header, p.workspace);
        assert_eq!(
            p.cell(GridColors::default(), RowSignal::Plain, true, false),
            (0xbfc9b2, 0x202920)
        );
        for signal in [
            RowSignal::Plain,
            RowSignal::Cursor,
            RowSignal::Mark,
            RowSignal::CursorAndMark,
        ] {
            assert!(contrast(p.number_text(signal), p.row(signal)) >= 4.5);
            assert!(contrast(p.detail_text(signal), p.row(signal)) >= 4.5);
        }
        assert_ne!(p.row(RowSignal::Cursor), p.row(RowSignal::Mark));
        assert!(contrast(p.tab_label(true), p.canvas) >= 4.5);
    }
}
