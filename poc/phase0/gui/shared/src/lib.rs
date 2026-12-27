#[cfg(windows)]
pub mod native;

use rmpv::Value;
use std::{
    collections::HashMap,
    io::{self, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Instant,
};

pub const COLUMNS: usize = 48;
pub const ROWS: usize = 14;
pub const ROW_HEIGHT: f32 = 20.0;
pub const CELL_WIDTH: f32 = 10.0;
pub const FONT_SIZE: f32 = 15.0;
pub const FONT_FAMILY: &str = "Moralerspace Argon HW";
pub const FONT: &[u8] =
    include_bytes!("../../../../../crates/fyler-gui/assets/fonts/MoralerspaceArgonHW-Regular.ttf");
pub const SCRIPT: &[&str] = &["gg", "<F5>", "u", "gg0<C-v>jj", "<Esc>", "<C-e><C-e>", "G"];

#[derive(Clone, Default)]
pub struct Cell {
    pub text: String,
    pub hl: u64,
}

#[derive(Clone, Copy)]
pub struct Colors {
    pub foreground: u32,
    pub background: u32,
}

#[derive(Clone)]
pub struct Grid {
    pub cells: Vec<Vec<Cell>>,
    pub cursor: (usize, usize),
    pub flushes: u64,
    pub error: Option<String>,
    colors: HashMap<u64, Colors>,
    defaults: Colors,
}

fn index(value: &Value) -> usize {
    value.as_u64().unwrap_or_default() as usize
}

impl Default for Grid {
    fn default() -> Self {
        Self {
            cells: vec![vec![Cell::default(); COLUMNS]; ROWS],
            cursor: (0, 0),
            flushes: 0,
            error: None,
            colors: HashMap::new(),
            defaults: Colors {
                foreground: 0xe5e5e5,
                background: 0x202124,
            },
        }
    }
}

impl Grid {
    pub fn colors(&self, id: u64, cursor: bool) -> Colors {
        let colors = self.colors.get(&id).copied().unwrap_or(self.defaults);
        if cursor {
            Colors {
                foreground: colors.background,
                background: colors.foreground,
            }
        } else {
            colors
        }
    }

    fn update(&mut self, event: &str, args: &[Value]) {
        match (event, args) {
            ("grid_resize", [_, width, height]) => {
                self.cells = vec![vec![Cell::default(); index(width)]; index(height)];
            }
            ("grid_clear", _) => self
                .cells
                .iter_mut()
                .for_each(|row| row.fill(Cell::default())),
            ("grid_cursor_goto", [_, row, col]) => self.cursor = (index(row), index(col)),
            ("default_colors_set", [fg, bg, ..]) => {
                self.defaults = Colors {
                    foreground: fg.as_u64().unwrap_or(0xe5e5e5) as u32,
                    background: bg.as_u64().unwrap_or(0x202124) as u32,
                };
            }
            ("hl_attr_define", [id, attributes, ..]) => {
                let flags = attributes.as_map().map(Vec::as_slice).unwrap_or_default();
                let mut colors = self.defaults;
                let mut reverse = false;
                for (key, value) in flags {
                    match key.as_str() {
                        Some("foreground") => colors.foreground = index(value) as u32,
                        Some("background") => colors.background = index(value) as u32,
                        Some("reverse") => reverse = value.as_bool().unwrap_or_default(),
                        _ => {}
                    }
                }
                if reverse {
                    std::mem::swap(&mut colors.foreground, &mut colors.background);
                }
                self.colors.insert(index(id) as u64, colors);
            }
            ("grid_line", [_, row, col, cells, ..]) => {
                let Some(row) = self.cells.get_mut(index(row)) else {
                    return;
                };
                let mut target = row.iter_mut().skip(index(col));
                let mut hl = 0;
                for cell in cells.as_array().into_iter().flatten() {
                    let Some([text, rest @ ..]) = cell.as_array().map(Vec::as_slice) else {
                        continue;
                    };
                    if let Some(color) = rest.first() {
                        hl = index(color) as u64;
                    }
                    let repeat = rest.get(1).map_or(1, index);
                    for slot in target.by_ref().take(repeat) {
                        *slot = Cell {
                            text: text.as_str().unwrap_or_default().into(),
                            hl,
                        };
                    }
                }
            }
            ("grid_scroll", [_, top, bottom, left, right, rows, columns]) => {
                let previous = self.cells.clone();
                for y in index(top)..index(bottom) {
                    for x in index(left)..index(right) {
                        let sy = y as i64 + rows.as_i64().unwrap_or_default();
                        let sx = x as i64 + columns.as_i64().unwrap_or_default();
                        self.cells[y][x] = if (index(top) as i64..index(bottom) as i64)
                            .contains(&sy)
                            && (index(left) as i64..index(right) as i64).contains(&sx)
                        {
                            previous[sy as usize][sx as usize].clone()
                        } else {
                            Cell::default()
                        };
                    }
                }
            }
            _ => {}
        }
    }
}

pub struct Editor {
    child: Child,
    sender: mpsc::Sender<(String, u64)>,
    pub grid: Arc<Mutex<Grid>>,
    input_id: u64,
    started: Instant,
}

impl Editor {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn launch(started: Instant, wake: impl Fn() + Send + 'static) -> io::Result<Self> {
        let executable = std::env::var_os("FYLER_PHASE0_NVIM").unwrap_or_else(|| "nvim".into());
        let mut command = Command::new(executable);
        command.args([
            "--clean", "-i", "NONE", "--headless", "--embed",
            "-c", "lua vim.o.swapfile=false; vim.o.wrap=false; local lines={}; for i=1,500 do lines[i]=string.format('%06d 日本語 phase0 fixture',i) end; vim.api.nvim_buf_set_lines(0,0,-1,true,lines); vim.keymap.set('n','<F5>','0iFixture <Esc>')",
        ]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        }
        let mut child = command.spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let grid = Arc::new(Mutex::new(Grid::default()));
        let (sender, receiver) = mpsc::channel::<(String, u64)>();
        thread::spawn(move || {
            let attach = Value::Array(vec![
                0.into(),
                0.into(),
                "nvim_ui_attach".into(),
                Value::Array(vec![
                    COLUMNS.into(),
                    ROWS.into(),
                    Value::Map(vec![("ext_linegrid".into(), true.into())]),
                ]),
            ]);
            if rmpv::encode::write_value(&mut stdin, &attach).is_err() {
                return;
            }
            while let Ok((keys, id)) = receiver.recv() {
                let input = Value::Array(vec![
                    0.into(),
                    id.into(),
                    "nvim_input".into(),
                    Value::Array(vec![keys.into()]),
                ]);
                if rmpv::encode::write_value(&mut stdin, &input).is_err() {
                    break;
                }
            }
        });
        let surface = grid.clone();
        thread::spawn(move || {
            let mut latest = Grid::default();
            let mut reader = BufReader::new(stdout);
            while let Ok(value) = rmpv::decode::read_value(&mut reader) {
                match value.as_array().map(Vec::as_slice) {
                    Some([kind, method, groups])
                        if kind.as_u64() == Some(2) && method.as_str() == Some("redraw") =>
                    {
                        for group in groups.as_array().into_iter().flatten() {
                            let Some([name, instances @ ..]) = group.as_array().map(Vec::as_slice)
                            else {
                                continue;
                            };
                            let name = name.as_str().unwrap_or_default();
                            for args in instances.iter().filter_map(Value::as_array) {
                                if name == "flush" {
                                    latest.flushes += 1;
                                    *surface.lock().expect("grid mutex") = latest.clone();
                                    println!(
                                        "flush,{},{:.3},{},{}",
                                        latest.flushes,
                                        ms(started),
                                        latest.cursor.0,
                                        latest.cursor.1
                                    );
                                    wake();
                                } else {
                                    latest.update(name, args);
                                }
                            }
                        }
                    }
                    Some([kind, id, error, _]) if kind.as_u64() == Some(1) && !error.is_nil() => {
                        surface.lock().expect("grid mutex").error =
                            Some(format!("RPC {id}: {error}"));
                        wake();
                    }
                    _ => {}
                }
            }
            surface.lock().expect("grid mutex").error = Some("Neovim disconnected".into());
            wake();
        });
        println!("nvim_spawn,{},{}", child.id(), ms(started));
        Ok(Self {
            child,
            sender,
            grid,
            input_id: 0,
            started,
        })
    }

    pub fn input(&mut self, keys: &str) {
        if keys.is_empty() {
            return;
        }
        self.input_id += 1;
        println!("input,{},{:.3},{keys:?}", self.input_id, ms(self.started));
        if self.sender.send((keys.into(), self.input_id)).is_err() {
            self.grid.lock().expect("grid mutex").error = Some("Neovim input unavailable".into());
        }
    }

    pub fn snapshot(&self) -> Grid {
        self.grid.lock().expect("grid mutex").clone()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

pub fn literal(text: &str) -> String {
    text.replace('<', "<LT>")
}

pub fn key(key: &str, control: bool, alt: bool) -> String {
    match key {
        "escape" => "<Esc>".into(),
        "enter" => "<CR>".into(),
        "backspace" => "<BS>".into(),
        "tab" => "<Tab>".into(),
        "left" | "right" | "up" | "down" | "delete" | "home" | "end" | "f5" => format!("<{key}>"),
        _ if control => format!("<C-{key}>"),
        _ if alt => format!("<A-{key}>"),
        _ => String::new(),
    }
}

pub fn fixture() -> io::Result<Vec<String>> {
    let Some(path) = std::env::args_os().nth(1) else {
        return Ok(Vec::new());
    };
    let start = Instant::now();
    let mut entries = std::fs::read_dir(path)?
        .map(|result| result.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable();
    println!("enumerate,{},{}", entries.len(), ms(start));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the pinned Neovim executable on PATH"]
    fn real_neovim_flush_uses_fixture_and_routes_input() {
        use std::time::Duration;
        let (send, receive) = mpsc::channel();
        let mut editor = Editor::launch(Instant::now(), move || {
            let _ = send.send(());
        })
        .unwrap();
        let await_grid = |editor: &Editor, check: &dyn Fn(&Grid) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let grid = editor.snapshot();
                assert!(grid.error.is_none(), "{:?}", grid.error);
                if grid.flushes > 0 && check(&grid) {
                    return;
                }
                receive
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
            }
        };
        let line = |grid: &Grid| {
            grid.cells[0]
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
        };
        await_grid(&editor, &|grid| line(grid).contains("000001 日本語"));
        editor.input("<F5>");
        await_grid(&editor, &|grid| line(grid).contains("Fixture 000001"));
        editor.input("uG");
        await_grid(&editor, &|grid| {
            grid.cells.iter().any(|cells| {
                cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("000500")
            })
        });
    }

    #[test]
    fn grid_updates_include_repetition_and_signed_scroll() {
        let mut grid = Grid::default();
        grid.update(
            "grid_line",
            &[
                1.into(),
                1.into(),
                2.into(),
                Value::Array(vec![Value::Array(vec!["x".into(), 9.into(), 2.into()])]),
            ],
        );
        grid.update(
            "grid_scroll",
            &[
                1.into(),
                0.into(),
                3.into(),
                0.into(),
                4.into(),
                1.into(),
                0.into(),
            ],
        );
        assert_eq!(grid.cells[0][2].text, "x");
        assert_eq!(grid.cells[0][3].hl, 9);
        assert!(grid.cells[1][2].text.is_empty());
    }
}
