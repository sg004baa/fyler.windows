//! Single-grid Neovim redraw state, published only at a flush.

use std::{collections::HashMap, sync::Arc};

use rmpv::Value;

#[derive(Clone)]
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

#[derive(Clone, Copy, Default)]
pub struct GridColors {
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    pub reverse: bool,
}

#[derive(Clone, Default)]
pub struct Grid {
    pub rows: Vec<Vec<GridCell>>,
    pub cursor: (usize, usize),
    pub frame: u64,
    colors: HashMap<u64, GridColors>,
    defaults: GridColors,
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

    pub(crate) fn apply(&mut self, redraw: &[Value]) -> Option<Self> {
        let mut frame = None;
        for event in redraw {
            let Some([name, batches @ ..]) = event.as_array().map(Vec::as_slice) else {
                continue;
            };
            if name.as_str() == Some("flush") {
                self.frame += 1;
                frame = Some(self.clone());
            } else if let Some(name) = name.as_str() {
                for args in batches.iter().filter_map(Value::as_array) {
                    self.update(name, args);
                }
            }
        }
        frame
    }

    fn update(&mut self, event: &str, args: &[Value]) {
        match (event, args) {
            ("grid_resize", [grid, width, height]) if index(grid) == 1 => {
                let (width, height) = (index(width), index(height));
                if width <= 512 && height <= 256 {
                    self.rows.resize_with(height, Vec::new);
                    for row in &mut self.rows {
                        row.resize(width, GridCell::default());
                    }
                }
            }
            ("grid_clear", [grid]) if index(grid) == 1 => {
                for row in &mut self.rows {
                    row.fill(GridCell::default());
                }
            }
            ("grid_cursor_goto", [grid, row, col]) if index(grid) == 1 => {
                self.cursor = (index(row), index(col));
            }
            ("default_colors_set", [fg, bg, ..]) => {
                self.defaults.foreground = color(fg);
                self.defaults.background = color(bg);
            }
            ("hl_attr_define", [id, attrs, ..]) => {
                let mut colors = GridColors::default();
                for (key, value) in attrs.as_map().into_iter().flatten() {
                    match key.as_str() {
                        Some("foreground") => colors.foreground = color(value),
                        Some("background") => colors.background = color(value),
                        Some("reverse") => colors.reverse = value.as_bool().unwrap_or(false),
                        _ => {}
                    }
                }
                if let Some(id) = id.as_u64() {
                    self.colors.insert(id, colors);
                }
            }
            ("grid_line", [grid, row, col, cells, ..]) if index(grid) == 1 => {
                let Some(row) = self.rows.get_mut(index(row)) else {
                    return;
                };
                let mut target = row.iter_mut().skip(index(col));
                let mut highlight = 0;
                for cell in cells.as_array().into_iter().flatten() {
                    let Some([text, rest @ ..]) = cell.as_array().map(Vec::as_slice) else {
                        continue;
                    };
                    if let Some(id) = rest.first().and_then(Value::as_u64) {
                        highlight = id;
                    }
                    let cell = GridCell {
                        text: Arc::from(text.as_str().unwrap_or(" ")),
                        highlight,
                    };
                    for slot in target.by_ref().take(rest.get(1).map_or(1, index)) {
                        *slot = cell.clone();
                    }
                }
            }
            ("grid_scroll", [grid, top, bottom, left, right, rows, cols]) if index(grid) == 1 => {
                let Some(first) = self.rows.first() else {
                    return;
                };
                let vertical = index(top).min(self.rows.len())..index(bottom).min(self.rows.len());
                let horizontal = index(left).min(first.len())..index(right).min(first.len());
                let before = self.rows.clone();
                for y in vertical.clone() {
                    for x in horizontal.clone() {
                        let sy = y as i64 + rows.as_i64().unwrap_or(0).clamp(-256, 256);
                        let sx = x as i64 + cols.as_i64().unwrap_or(0).clamp(-512, 512);
                        self.rows[y][x] = if vertical.contains(&(sy as usize))
                            && horizontal.contains(&(sx as usize))
                        {
                            before[sy as usize][sx as usize].clone()
                        } else {
                            GridCell::default()
                        };
                    }
                }
            }
            _ => {}
        }
    }
}

fn index(value: &Value) -> usize {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(usize::MAX)
}

fn color(value: &Value) -> Option<u32> {
    value.as_u64().filter(|n| *n <= 0xff_ffff).map(|n| n as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redraw(name: &str, values: Vec<Value>) -> Value {
        Value::Array(vec![Value::from(name), Value::Array(values)])
    }

    #[test]
    fn publishes_only_flushed_cells_and_scrolls_the_covered_region() {
        let mut grid = Grid::default();
        assert!(
            grid.apply(&[
                redraw("grid_resize", vec![1.into(), 3.into(), 2.into()]),
                redraw(
                    "grid_line",
                    vec![
                        1.into(),
                        1.into(),
                        0.into(),
                        Value::Array(vec![Value::Array(vec!["A".into(), 2.into(), 2.into()]),])
                    ]
                ),
            ])
            .is_none()
        );
        let before = grid.apply(&[redraw("flush", vec![])]).unwrap();
        assert_eq!(before.rows[1][1].text.as_ref(), "A");
        assert_eq!(before.rows[1][1].highlight, 2);
        let after = grid
            .apply(&[
                redraw(
                    "grid_scroll",
                    vec![
                        1.into(),
                        0.into(),
                        2.into(),
                        1.into(),
                        3.into(),
                        1.into(),
                        0.into(),
                    ],
                ),
                redraw("flush", vec![]),
            ])
            .unwrap();
        assert_eq!(after.rows[0][0].text.as_ref(), " ");
        assert_eq!(after.rows[0][1].text.as_ref(), "A");
        assert_eq!(after.rows[1][1].text.as_ref(), " ");
        assert_eq!(after.frame, before.frame + 1);
    }
}
