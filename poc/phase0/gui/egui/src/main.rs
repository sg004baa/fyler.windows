use eframe::egui::{self, Align2, Color32, Event, FontId, ImeEvent, Rect, Vec2};
use phase0_grid::{
    CELL_WIDTH, Editor, FONT, FONT_SIZE, ROW_HEIGHT, SCRIPT, fixture, key, literal, ms,
};
use std::time::Instant;

struct View {
    editor: Editor,
    entries: Vec<String>,
    list: bool,
    marked: String,
    start: Instant,
    rendered: u64,
    draw_count: u64,
    script: Option<(usize, Instant)>,
    status: String,
    second_open: bool,
    tab_in_second: bool,
    focus_editor: bool,
    smoke: bool,
    list_smoke: bool,
    show_sidebar: bool,
    show_preview: bool,
    selected_file: Option<usize>,
}

fn rgb(color: u32) -> Color32 {
    Color32::from_rgb((color >> 16) as u8, (color >> 8) as u8, color as u8)
}

impl eframe::App for View {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let second = egui::ViewportId::from_hash_of("phase0-second");
        ui.horizontal_wrapped(|ui| {
            if ui.button("Open second window").clicked() {
                self.second_open = true;
            }
            if self.tab_in_second && ui.button("Move tab here").clicked() {
                self.move_tab(false, ui.ctx());
            }
            ui.menu_button("Display", |ui| {
                ui.checkbox(&mut self.show_sidebar, "Sidebar");
                ui.checkbox(&mut self.show_preview, "Preview");
                if ui.button("Neovim").clicked() {
                    self.list = false;
                    ui.close();
                }
                if ui.button("Files").clicked() {
                    self.list = true;
                    ui.close();
                }
            });
        });
        if self.second_open {
            ui.ctx().show_viewport_immediate(
                second,
                egui::ViewportBuilder::default()
                    .with_title("Phase 0 · egui · second window")
                    .with_inner_size([720.0, 480.0]),
                |ui, class| {
                    if ui.input(|input| input.viewport().close_requested()) {
                        self.second_open = false;
                        self.move_tab(false, ui.ctx());
                        return;
                    }
                    if class == egui::ViewportClass::EmbeddedWindow {
                        ui.label("Embedded viewport");
                    }
                    if !self.tab_in_second && ui.button("Move tab here").clicked() {
                        self.move_tab(true, ui.ctx());
                    }
                    if self.tab_in_second {
                        self.adaptive_content(ui);
                    }
                },
            );
        }
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(!self.list, "Neovim").clicked() {
                self.list = false;
            }
            if ui
                .selectable_label(self.list, format!("Files ({})", self.entries.len()))
                .clicked()
            {
                self.list = true;
            }
            if ui.button("Run input sequence").clicked() {
                self.list = false;
                self.script = Some((0, Instant::now()));
                ui.ctx().request_repaint();
            }
        });
        #[cfg(windows)]
        ui.horizontal_wrapped(|ui| {
            let drag = ui.add(egui::Label::new("Drag fixture file").sense(egui::Sense::drag()));
            if drag.drag_started_by(egui::PointerButton::Primary) {
                self.status = phase0_grid::native::drag_out(frame);
            }
            for &(action, label) in phase0_grid::native::ACTIONS {
                if ui.button(label).clicked() {
                    self.status = phase0_grid::native::perform(frame, action);
                }
            }
        });
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        #[cfg(windows)]
        {
            let paths: Vec<_> = ui.input(|input| {
                input
                    .raw
                    .dropped_files
                    .iter()
                    .filter_map(|file| file.path.clone())
                    .collect()
            });
            if !paths.is_empty() {
                self.status = phase0_grid::native::transfer_drop(&paths);
            }
        }
        if !self.tab_in_second {
            self.adaptive_content(ui);
        }
    }
}

impl View {
    fn move_tab(&mut self, second: bool, ctx: &egui::Context) {
        self.marked.clear();
        self.tab_in_second = second;
        self.focus_editor = true;
        self.rendered = 0;
        println!(
            "move_tab,pane=fixture,nvim_pid={},second={second},pixels_per_point={}",
            self.editor.pid(),
            ctx.pixels_per_point()
        );
        ctx.request_repaint();
    }

    fn adaptive_content(&mut self, ui: &mut egui::Ui) {
        if ui.available_width() < 880.0 || self.smoke || self.list_smoke {
            self.content(ui);
            return;
        }
        let height = ui.available_height();
        let side_width = if self.show_sidebar { 136.0 } else { 0.0 };
        let preview_width = if self.show_preview { 180.0 } else { 0.0 };
        let main_width = ui.available_width() - side_width - preview_width - 24.0;
        let layout = egui::Layout::top_down(egui::Align::Min);
        ui.horizontal_top(|ui| {
            if self.show_sidebar {
                ui.allocate_ui_with_layout(Vec2::new(side_width, height), layout, |ui| {
                    if ui.selectable_label(!self.list, "Neovim").clicked() {
                        self.list = false;
                    }
                    if ui.selectable_label(self.list, "Files").clicked() {
                        self.list = true;
                    }
                });
            }
            ui.allocate_ui_with_layout(Vec2::new(main_width, height), layout, |ui| {
                ui.set_max_width(main_width);
                self.content(ui);
            });
            if self.show_preview {
                ui.allocate_ui_with_layout(Vec2::new(preview_width, height), layout, |ui| {
                    ui.label("Preview");
                    if let Some(name) = self.selected_file.and_then(|index| self.entries.get(index))
                    {
                        ui.label(name);
                    }
                });
            }
        });
    }

    fn content(&mut self, ui: &mut egui::Ui) {
        if self.list {
            let mut observed = None;
            egui::ScrollArea::vertical().show_rows(
                ui,
                ROW_HEIGHT - ui.spacing().item_spacing.y,
                self.entries.len(),
                |ui, range| {
                    observed = Some(range.clone());
                    for i in range {
                        let name = egui::RichText::new(&self.entries[i])
                            .monospace()
                            .size(FONT_SIZE);
                        if ui
                            .selectable_label(self.selected_file == Some(i), name)
                            .clicked()
                        {
                            self.selected_file = Some(i);
                        }
                    }
                },
            );
            if self.list_smoke
                && let Some(range) = observed
            {
                println!(
                    "list_visible,{},{},{},{:.3}",
                    range.start,
                    range.end,
                    self.entries.len(),
                    ms(self.start)
                );
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        let grid = self.editor.snapshot();
        if let Some(error) = &grid.error {
            ui.colored_label(Color32::LIGHT_RED, error);
        }
        let width = grid.cells.first().map_or(0, Vec::len);
        let (rect, response) = ui.allocate_exact_size(
            Vec2::new(
                width as f32 * CELL_WIDTH,
                grid.cells.len() as f32 * ROW_HEIGHT,
            ),
            egui::Sense::click(),
        );
        if response.clicked() || self.focus_editor && grid.flushes > 0 {
            response.request_focus();
            self.focus_editor = false;
        }
        let cell_rect = |row, col| {
            Rect::from_min_size(
                rect.min + Vec2::new(col as f32 * CELL_WIDTH, row as f32 * ROW_HEIGHT),
                Vec2::new(CELL_WIDTH, ROW_HEIGHT),
            )
        };
        if response.has_focus() {
            ui.ctx().output_mut(|output| {
                output.ime = Some(egui::output::IMEOutput {
                    rect,
                    cursor_rect: cell_rect(grid.cursor.0, grid.cursor.1),
                    should_interrupt_composition: false,
                });
            });
            let events = ui.input(|input| input.events.clone());
            let mut commit = None;
            for event in events {
                match event {
                    Event::Ime(ImeEvent::Preedit { text, .. }) => self.marked = text,
                    Event::Ime(ImeEvent::Commit(text)) => {
                        self.marked.clear();
                        self.editor.input(&literal(&text));
                        commit = Some(text);
                    }
                    Event::WindowFocused(false) => self.marked.clear(),
                    Event::Text(text)
                        if self.marked.is_empty() && commit.as_ref() != Some(&text) =>
                    {
                        self.editor.input(&literal(&text))
                    }
                    Event::Key {
                        key: pressed_key,
                        pressed: true,
                        modifiers,
                        ..
                    } if self.marked.is_empty() => {
                        self.editor.input(&key(
                            &pressed_key.name().to_lowercase(),
                            modifiers.ctrl,
                            modifiers.alt,
                        ));
                    }
                    _ => {}
                }
            }
        } else {
            self.marked.clear();
        }
        let painter = ui.painter_at(rect);
        let font = FontId::monospace(FONT_SIZE);
        for (row, cells) in grid.cells.iter().enumerate() {
            for (col, cell) in cells.iter().enumerate() {
                let colors = grid.colors(cell.hl, (row, col) == grid.cursor);
                let position = cell_rect(row, col);
                painter.rect_filled(position, 0.0, rgb(colors.background));
                if !cell.text.trim().is_empty() {
                    painter.text(
                        position.left_center(),
                        Align2::LEFT_CENTER,
                        &cell.text,
                        font.clone(),
                        rgb(colors.foreground),
                    );
                }
            }
        }
        if !self.marked.is_empty() {
            let caret = cell_rect(grid.cursor.0, grid.cursor.1);
            let label = painter.layout_no_wrap(self.marked.clone(), font, Color32::BLACK);
            painter.rect_filled(
                Rect::from_min_size(caret.min, label.size()),
                0.0,
                Color32::LIGHT_BLUE,
            );
            painter.galley(caret.min, label, Color32::BLACK);
        }
        self.draw_count += 1;
        if grid.flushes != self.rendered {
            println!(
                "grid_painted,{},{:.3},{}",
                grid.flushes,
                ms(self.start),
                self.draw_count
            );
            self.rendered = grid.flushes;
        }
        if let Some((step, due)) = self.script {
            if grid.flushes > 0 {
                let now = Instant::now();
                if now < due {
                    ui.ctx().request_repaint_after(due - now);
                    return;
                }
                if let Some(keys) = SCRIPT.get(step) {
                    self.editor.input(keys);
                    self.script = Some((
                        step + 1,
                        Instant::now() + std::time::Duration::from_millis(200),
                    ));
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(200));
                } else {
                    self.script = None;
                    if self.smoke {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let entries = fixture()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Phase 0 · egui",
        options,
        Box::new(move |cc| {
            let test = std::env::var("FYLER_PHASE0_GUI_SMOKE").unwrap_or_default();
            let smoke = test == "1";
            let list_smoke = test == "list";
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("fixture".into(), egui::FontData::from_static(FONT).into());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "fixture".into());
            cc.egui_ctx.set_fonts(fonts);
            let egui = cc.egui_ctx.clone();
            let second = egui::ViewportId::from_hash_of("phase0-second");
            let editor = Editor::launch(start, move || {
                egui.request_repaint_of(egui::ViewportId::ROOT);
                egui.request_repaint_of(second);
            })?;
            Ok(Box::new(View {
                editor,
                entries,
                list: list_smoke,
                marked: String::new(),
                start,
                rendered: 0,
                draw_count: 0,
                script: smoke.then(|| (0, Instant::now())),
                status: String::new(),
                second_open: false,
                tab_in_second: false,
                focus_editor: true,
                smoke,
                list_smoke,
                show_sidebar: true,
                show_preview: true,
                selected_file: None,
            }))
        }),
    )?;
    Ok(())
}
