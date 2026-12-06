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
}

impl Grid {
    pub fn colors(&self, highlight: u64) -> GridColors {
        let colors = self.colors.get(&highlight).copied().unwrap_or_default();
        GridColors {
            foreground: colors.foreground.or(self.defaults.foreground),
            background: colors.background.or(self.defaults.background),
            reverse: colors.reverse,
        }
    }
}
