//! Immutable rendering data shared by editor engines and their consumers.

use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridCell {
    pub text: Arc<str>,
    pub highlight: u64,
}

impl Default for GridCell {
    fn default() -> Self {
        Self {
            text: Arc::from(" "),
            highlight: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GridColors {
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    pub reverse: bool,
}

/// Sparse rows selected by the editor's exact-file operation, not Vim
/// Visual ranges or the Neovim highlight IDs used to render them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedMarks {
    pub changedtick: u64,
    pub lines: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Grid {
    pub rows: Vec<Vec<GridCell>>,
    pub cursor: (usize, usize),
    pub frame: u64,
    pub changedtick: Option<u64>,
    pub colors: HashMap<u64, GridColors>,
    pub defaults: GridColors,
    pub visible_lines: Option<std::ops::Range<usize>>,
    pub wrapped_rows: Vec<bool>,
    pub listed_marks: Option<Arc<ListedMarks>>,
}

pub struct VisibleListedMarks<'a> {
    lines: &'a [usize],
    first: usize,
    count: usize,
}

impl VisibleListedMarks<'_> {
    pub fn contains(&self, screen_row: usize) -> bool {
        screen_row < self.count && self.lines.binary_search(&(self.first + screen_row)).is_ok()
    }
}

impl Grid {
    pub fn visible_listed_marks(&self, changedtick: u64) -> Option<VisibleListedMarks<'_>> {
        if self.changedtick != Some(changedtick) || self.wrapped_rows.iter().any(|&row| row) {
            return None;
        }
        let marks = self
            .listed_marks
            .as_ref()
            .filter(|marks| marks.changedtick == changedtick)?;
        let rows = self.visible_lines.as_ref()?;
        Some(VisibleListedMarks {
            lines: &marks.lines,
            first: rows.start,
            count: self.rows.len().min(rows.end.saturating_sub(rows.start)),
        })
    }

    pub fn colors(&self, highlight: u64) -> GridColors {
        let colors = self.colors.get(&highlight).copied().unwrap_or_default();
        GridColors {
            foreground: colors.foreground.or(self.defaults.foreground),
            background: colors.background.or(self.defaults.background),
            reverse: colors.reverse,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_marks_map_only_to_verified_visible_unwrapped_rows() {
        let mut grid = Grid {
            rows: vec![vec![GridCell::default()]; 5],
            changedtick: Some(42),
            visible_lines: Some(19..22),
            listed_marks: Some(Arc::new(ListedMarks {
                changedtick: 42,
                lines: vec![19, 21, 23],
            })),
            ..Grid::default()
        };
        let marks = grid.visible_listed_marks(42).unwrap();
        assert!(marks.contains(0) && marks.contains(2));
        assert!(!marks.contains(1) && !marks.contains(4));
        assert!(grid.visible_listed_marks(41).is_none());
        grid.wrapped_rows = vec![true];
        assert!(grid.visible_listed_marks(42).is_none());
    }
}
