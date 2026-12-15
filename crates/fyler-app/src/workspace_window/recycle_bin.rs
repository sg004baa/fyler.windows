use crate::recycle_listing::{self, Sort};
use crate::save_host::recycle::{Action, Plan};
use fyler_fsops::recycle::RecycleEntry;
use gpui::{div, prelude::*, px, rgb};
use std::collections::BTreeSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const MAX_VISIBLE_ROWS: usize = 24;

pub enum State {
    Loading,
    Ready(Vec<RecycleEntry>),
    Failed(String),
    Running {
        cancel: Arc<AtomicBool>,
        completed: usize,
        total: usize,
    },
    Report(Vec<String>),
}

pub enum Key {
    Consume,
    Refresh,
    Close,
    Execute(Plan, Arc<AtomicBool>),
}

pub struct View {
    pub drive: Option<char>,
    pub query: u64,
    pub state: State,
    pub filter: String,
    pub selected: usize,
    matches: Vec<usize>,
    sort: Sort,
    reverse: bool,
    filter_error: Option<String>,
    editing: bool,
    marked: BTreeSet<usize>,
    confirmation: Option<Plan>,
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
            sort: Sort::default(),
            reverse: false,
            filter_error: None,
            editing: false,
            marked: BTreeSet::new(),
            confirmation: None,
        }
    }

    pub fn load_result(&mut self, result: anyhow::Result<Vec<RecycleEntry>>) {
        self.marked.clear();
        self.confirmation = None;
        self.state = match result {
            Ok(entries) => State::Ready(entries),
            Err(error) => State::Failed(format!("Could not read Recycle Bin contents: {error:#}")),
        };
        self.recompute_matches();
    }

    pub fn key(&mut self, stroke: &gpui::Keystroke) -> Key {
        let key = stroke.key.as_str();
        let ctrl = stroke.modifiers.control && stroke.modifiers.number_of_modifiers() == 1;
        if let State::Running { cancel, .. } = &self.state {
            if key == "escape" {
                cancel.store(true, Ordering::Relaxed);
            }
            return Key::Consume;
        }
        if let Some(plan) = self.confirmation.take() {
            if ctrl && key == "y" {
                let cancel = Arc::new(AtomicBool::new(false));
                self.state = State::Running {
                    cancel: cancel.clone(),
                    completed: 0,
                    total: plan.review().count(),
                };
                return Key::Execute(plan, cancel);
            }
            if key != "escape" && key != "n" {
                self.confirmation = Some(plan);
            }
            return Key::Consume;
        }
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
            if !stroke.modifiers.control
                && !stroke.modifiers.alt
                && !stroke.modifiers.platform
                && let Some(value) = stroke.key_char.as_deref().filter(|value| !value.is_empty())
            {
                self.filter.push_str(value);
                self.recompute_matches();
            }
            return Key::Consume;
        }
        if let State::Ready(entries) = &self.state {
            let current = self.matches.get(self.selected).copied();
            if key == "space" && !stroke.modifiers.modified() {
                if let Some(i) = current
                    && !self.marked.insert(i)
                {
                    self.marked.remove(&i);
                }
                return Key::Consume;
            }
            if ctrl {
                if self.filter_error.is_some() {
                    return Key::Consume;
                }
                let action = match key {
                    "d" => Action::Delete,
                    "e" => Action::Empty,
                    "r" => Action::Restore,
                    "a" => {
                        self.marked = self.matches.iter().copied().collect();
                        return Key::Consume;
                    }
                    _ => return Key::Consume,
                };
                let selected: Vec<_> = if self.marked.is_empty() {
                    current.into_iter().collect()
                } else {
                    self.marked.iter().copied().collect()
                };
                match Plan::freeze(action, entries, &selected) {
                    Ok(plan) => self.confirmation = Some(plan),
                    Err(e) => self.state = State::Failed(e.to_string()),
                }
                return Key::Consume;
            }
            if matches!(key, "o" | "s") && !stroke.modifiers.modified() {
                if key == "o" {
                    self.sort = self.sort.next();
                    self.reverse = false;
                } else {
                    self.reverse = !self.reverse;
                }
                self.recompute_matches();
                // Keep the same Shell item focused, not just the same index.
                if let Some(ordinal) = current
                    && let Some(i) = self.matches.iter().position(|&n| n == ordinal)
                {
                    self.selected = i;
                }
                return Key::Consume;
            }
        } else if key != "r" {
            return Key::Consume;
        }
        match key {
            "/" => {
                self.marked.clear();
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
        self.filter_error = None;
        self.matches.clear();
        if let State::Ready(entries) = &self.state {
            match recycle_listing::visible(entries, &self.filter, self.sort, self.reverse) {
                Ok(matches) => self.matches = matches,
                Err(e) => self.filter_error = Some(e.to_string()),
            }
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
                            "finish search"
                        } else {
                            "close"
                        }
                    )),
            );
        if let Some(plan) = &self.confirmation {
            return panel
                .child(div().text_color(rgb(0xffc273)).child(plan.confirmation()))
                .child("Ctrl+Y approve this exact list · Esc cancel")
                .children(plan.review().map(|s| div().child(s)))
                .into_any_element();
        }
        match &self.state {
            State::Running {
                cancel,
                completed,
                total,
            } => {
                panel = panel.child(format!(
                    "{completed} / {total} completed · {}",
                    if cancel.load(Ordering::Relaxed) {
                        "Stopping after current item…"
                    } else {
                        "Esc stop after current item"
                    }
                ));
            }
            State::Report(lines) => {
                panel = panel
                    .child("r refresh · Esc close")
                    .children(lines.iter().map(|line| div().child(line.clone())));
            }
            State::Loading => panel = panel.child("Loading Recycle Bin contents…"),
            State::Failed(error) => {
                panel = panel.child(div().text_color(rgb(0xff8585)).child(error.clone()))
            }
            State::Ready(entries) => {
                panel = panel.child(div().text_sm().child(format!(
                    "o sort: {:?}{} · s reverse · name: path: kind: deleted: size:",
                    self.sort,
                    if self.reverse { " (reversed)" } else { "" }
                )));
                if let Some(error) = &self.filter_error {
                    return panel
                        .child(div().text_color(rgb(0xff8585)).child(error.clone()))
                        .into_any_element();
                }
                panel=panel.child(div().text_sm().mb_2().child(format!(
                    "Space mark ({}) · Ctrl+A mark visible · Ctrl+R restore · Ctrl+D delete · Ctrl+E empty ALL",
                    self.marked.len()
                )));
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
                                .child(div().w(px(190.)).overflow_hidden().child(
                                    if self.marked.contains(&self.matches[match_index]) {
                                        format!("✓ {}", entry.name)
                                    } else {
                                        entry.name.clone()
                                    },
                                ))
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
