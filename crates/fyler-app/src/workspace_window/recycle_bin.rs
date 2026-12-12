use fyler_fsops::recycle::RecycleEntry;
use gpui::{div, prelude::*, px, rgb};

const MAX_VISIBLE_ROWS: usize = 24;

pub enum State {
    Loading,
    Ready(Vec<RecycleEntry>),
    Failed(String),
}

pub enum Key {
    Consume,
    Refresh,
    Close,
}

pub struct View {
    pub drive: Option<char>,
    pub query: u64,
    pub state: State,
    pub filter: String,
    pub selected: usize,
    matches: Vec<usize>,
    editing: bool,
}

impl View {
    pub fn new(drive: Option<char>, query: u64) -> Self {
        Self {
            drive,
            query,
            state: State::Loading,
            filter: String::new(),
            selected: 0,
            matches: Vec::new(),
            editing: false,
        }
    }

    pub fn load_result(&mut self, result: anyhow::Result<Vec<RecycleEntry>>) {
        self.state = match result {
            Ok(entries) => State::Ready(entries),
            Err(error) => State::Failed(format!("Could not read Recycle Bin contents: {error:#}")),
        };
        self.recompute_matches();
    }

    pub fn key(&mut self, stroke: &gpui::Keystroke) -> Key {
        let key = stroke.key.as_str();
        if key == "escape" {
            if self.editing {
                self.editing = false;
                return Key::Consume;
            }
            return Key::Close;
        }
        if self.editing {
            if key == "enter" {
                self.editing = false;
                return Key::Consume;
            }
            if key == "backspace" {
                if self.filter.pop().is_some() {
                    self.recompute_matches();
                }
                return Key::Consume;
            }
            if !stroke.modifiers.control && !stroke.modifiers.alt && !stroke.modifiers.platform {
                if let Some(value) = stroke.key_char.as_deref().filter(|value| !value.is_empty()) {
                    self.filter.push_str(value);
                    self.recompute_matches();
                }
            }
            return Key::Consume;
        }
        match key {
            "/" => {
                self.editing = true;
                self.filter.clear();
                self.recompute_matches();
                Key::Consume
            }
            "r" => Key::Refresh,
            "j" | "down" => {
                self.move_selection(1);
                Key::Consume
            }
            "k" | "up" => {
                self.move_selection(-1);
                Key::Consume
            }
            _ => Key::Consume,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.matches.len() - 1);
    }

    fn recompute_matches(&mut self) {
        let filter = self.filter.to_lowercase();
        self.matches.clear();
        if let State::Ready(entries) = &self.state {
            self.matches
                .extend(entries.iter().enumerate().filter_map(|(index, entry)| {
                    (filter.is_empty()
                        || entry.name.to_lowercase().contains(&filter)
                        || entry
                            .original_parent
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&filter))
                    .then_some(index)
                }));
        }
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
    }

    pub fn render(&self) -> gpui::AnyElement {
        let title = self.drive.map_or_else(
            || "Recycle Bin — all drives".to_owned(),
            |d| format!("Recycle Bin — {d}:"),
        );
        let mut panel = div()
            .id("recycle-bin-view")
            .w(px(940.))
            .max_h(px(700.))
            .overflow_y_scroll()
            .p_5()
            .rounded_lg()
            .bg(rgb(0x18242e))
            .text_color(rgb(0xe8eff5))
            .border_1()
            .border_color(rgb(0x405365))
            .child(div().text_xl().mb_2().child(title))
            .child(
                div()
                    .text_sm()
                    .mb_3()
                    .text_color(rgb(0xaab8c4))
                    .child(format!(
                        "Find: {}{}   ·   / filter · j/k or arrows · r refresh · Esc {}",
                        if self.filter.is_empty() {
                            "(none)"
                        } else {
                            &self.filter
                        },
                        if self.editing { "  [editing]" } else { "" },
                        if self.editing {
                            "cancel search"
                        } else {
                            "close"
                        }
                    )),
            );
        match &self.state {
            State::Loading => panel = panel.child("Loading Recycle Bin contents…"),
            State::Failed(error) => {
                panel = panel.child(div().text_color(rgb(0xff8585)).child(error.clone()))
            }
            State::Ready(entries) => {
                if entries.is_empty() {
                    panel = panel.child("The Recycle Bin is empty.");
                } else if self.matches.is_empty() {
                    panel = panel.child("No items match this search.");
                } else {
                    let start = self
                        .selected
                        .saturating_sub(MAX_VISIBLE_ROWS / 2)
                        .min(self.matches.len().saturating_sub(MAX_VISIBLE_ROWS));
                    let end = (start + MAX_VISIBLE_ROWS).min(self.matches.len());
                    panel = panel.child(
                        div()
                            .flex()
                            .text_xs()
                            .text_color(rgb(0xaab8c4))
                            .child(div().w(px(190.)).child("Name"))
                            .child(div().w(px(270.)).child("Original location"))
                            .child(div().w(px(170.)).child("Deleted"))
                            .child(div().w(px(110.)).child("Size"))
                            .child(div().flex_1().child("Type")),
                    );
                    for match_index in start..end {
                        let entry = &entries[self.matches[match_index]];
                        let text =
                            div()
                                .flex()
                                .child(
                                    div()
                                        .w(px(190.))
                                        .overflow_hidden()
                                        .child(entry.name.clone()),
                                )
                                .child(
                                    div()
                                        .w(px(270.))
                                        .overflow_hidden()
                                        .child(entry.original_parent.display().to_string()),
                                )
                                .child(
                                    div().w(px(170.)).overflow_hidden().child(
                                        entry
                                            .deleted_at
                                            .as_deref()
                                            .unwrap_or("Unavailable")
                                            .to_owned(),
                                    ),
                                )
                                .child(
                                    div().w(px(110.)).child(
                                        entry
                                            .size_bytes
                                            .map(|size| format!("{size} bytes"))
                                            .unwrap_or_else(|| "Unavailable".into()),
                                    ),
                                )
                                .child(div().flex_1().overflow_hidden().child(
                                    entry.kind.as_deref().unwrap_or("Unavailable").to_owned(),
                                ));
                        panel = panel.child(
                            div()
                                .py_1()
                                .px_2()
                                .bg(rgb(if match_index == self.selected {
                                    0x30485b
                                } else {
                                    0x18242e
                                }))
                                .child(text),
                        );
                    }
                }
            }
        }
        panel.into_any_element()
    }
}
