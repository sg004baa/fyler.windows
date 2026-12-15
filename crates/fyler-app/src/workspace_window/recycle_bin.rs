use super::preview::Snapshot;
use crate::preview::Freshness;
use crate::recycle_listing::{self, Refresh, Sort};
use crate::save_host::recycle::{Action, Plan};
use fyler_fsops::recycle::{RecycleEntry, purge::PurgeTarget};
use gpui::{ScrollHandle, Window, div, prelude::*, px, rgb};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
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
    Preview(String, Option<Box<PurgeTarget>>),
    ClosePreview,
}

struct FilePreview {
    serial: u64,
    name: String,
    cancelled: Arc<AtomicBool>,
    content: Option<(Freshness, Snapshot)>,
    failed: bool,
    scroll: ScrollHandle,
}

impl Drop for FilePreview {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

pub struct View {
    pub drive: Option<char>,
    pub query: u64,
    pub refresh: Refresh,
    pub cancelled: Arc<AtomicBool>,
    pub watch: Option<fyler_fsops::recycle::watch::Watch>,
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
    preview: Option<FilePreview>,
    preview_serial: u64,
    after_report: Option<(Instant, anyhow::Result<Vec<RecycleEntry>>)>,
}

impl View {
    pub fn new(drive: Option<char>, query: u64) -> Self {
        Self {
            drive,
            query,
            refresh: Refresh::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            watch: None,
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
            preview: None,
            preview_serial: 0,
            after_report: None,
        }
    }

    fn read_notice(&mut self, now: Instant) -> bool {
        if self.watch.as_ref().is_some_and(|watch| watch.take_change()) {
            self.refresh.invalidate(now, false);
            true
        } else {
            false
        }
    }

    pub fn live_read(&mut self, now: Instant) -> (bool, bool) {
        let invalidated = self.read_notice(now);
        (
            invalidated,
            self.refresh.begin(
                now,
                self.confirmation.is_some()
                    || matches!(self.state, State::Running { .. })
                    || self.editing,
            ),
        )
    }

    pub fn manual_refresh(&mut self, now: Instant) {
        if matches!(self.state, State::Report(_)) {
            self.state = State::Loading;
            if let Some((at, listing)) = self.after_report.take()
                && !self.refresh.stale()
                && now.saturating_duration_since(at) < Duration::from_secs(3)
            {
                self.install_listing(listing);
                return;
            }
        }
        self.refresh.invalidate(now, true);
    }

    pub fn finish_job(&mut self, report: anyhow::Result<Vec<String>>, now: Instant) {
        if !matches!(self.state, State::Running { .. }) {
            return;
        }
        self.state = State::Report(match report {
            Ok(lines) => lines,
            Err(error) => vec![
                format!("Operation outcome unavailable: {error:#}"),
                "Review recovery before any retry.".into(),
            ],
        });
        self.after_report = None;
        self.refresh.invalidate(now, true);
    }

    pub fn load_result(&mut self, result: anyhow::Result<Vec<RecycleEntry>>) {
        self.read_notice(Instant::now());
        if !self.refresh.finish() {
            return;
        }
        if matches!(self.state, State::Report(_)) {
            self.after_report = Some((Instant::now(), result));
            return;
        }
        self.install_listing(result);
    }

    fn install_listing(&mut self, result: anyhow::Result<Vec<RecycleEntry>>) {
        let old = if let State::Ready(rows) = &self.state {
            Some(rows)
        } else {
            None
        };
        let matching = result.as_ref().ok().and_then(|new| {
            old.map(|previous| {
                recycle_listing::remap(
                    previous,
                    new,
                    self.matches.get(self.selected).copied(),
                    &self.marked,
                )
            })
        });
        self.marked.clear();
        self.state = match result {
            Ok(entries) => State::Ready(entries),
            Err(error) => State::Failed(format!("Could not read Recycle Bin contents: {error:#}")),
        };
        self.recompute_matches();
        if let Some((current, marked)) = matching {
            self.marked = marked;
            self.selected = current
                .and_then(|row| self.matches.iter().position(|&i| i == row))
                .unwrap_or(usize::MAX);
        }
    }

    pub fn begin_preview(&mut self, name: String, available: bool) -> (u64, Arc<AtomicBool>) {
        self.preview_serial = self.preview_serial.wrapping_add(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.preview = Some(FilePreview {
            serial: self.preview_serial,
            name,
            cancelled: cancelled.clone(),
            content: None,
            failed: !available,
            scroll: ScrollHandle::new(),
        });
        (self.preview_serial, cancelled)
    }

    pub fn preview_current(&self, serial: u64) -> bool {
        !self.refresh.stale()
            && self
                .preview
                .as_ref()
                .is_some_and(|p| p.serial == serial && !p.failed)
    }

    pub fn publish_preview(
        &mut self,
        proof: Freshness,
        doc: Option<fyler_fsops::preview::Document>,
        window: &mut Window,
    ) -> bool {
        self.read_notice(Instant::now());
        if !self.preview_current(proof.serial) {
            return false;
        }
        let data = doc
            .filter(|_| proof.valid(Instant::now()))
            .and_then(Snapshot::from_doc)
            .filter(|_| proof.valid(Instant::now()));
        let Some(p) = &mut self.preview else {
            return false;
        };
        if let Some((_, old)) = p.content.take() {
            old.clear(window);
        }
        p.failed = data.is_none();
        p.content = data.map(|content| (proof, content));
        !p.failed
    }

    pub fn close_preview(&mut self, window: &mut Window) {
        if let Some(mut p) = self.preview.take()
            && let Some((_, snapshot)) = p.content.take()
        {
            snapshot.clear(window);
        }
    }

    pub fn update_preview(&mut self, window: &mut Window) -> bool {
        if self.refresh.stale() && self.preview.is_some() {
            self.close_preview(window);
            true
        } else if let Some(p) = &mut self.preview
            && p.content
                .as_ref()
                .is_some_and(|(proof, _)| !proof.valid(Instant::now()))
        {
            if let Some((_, snapshot)) = p.content.take() {
                snapshot.clear(window);
            }
            true
        } else {
            false
        }
    }

    pub fn key(&mut self, stroke: &gpui::Keystroke) -> Key {
        self.read_notice(Instant::now());
        let key = stroke.key.as_str();
        let ctrl = stroke.modifiers.control && stroke.modifiers.number_of_modifiers() == 1;
        if let Some(preview) = &mut self.preview {
            let mut offset = preview.scroll.offset();
            match key {
                "escape" | "q" | "p" => return Key::ClosePreview,
                "j" | "down" => offset.y -= px(60.),
                "k" | "up" => offset.y += px(60.),
                _ => {}
            }
            preview.scroll.set_offset(offset);
            return Key::Consume;
        }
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
        // Once invalidated, a newly requested operation cannot start from
        // an old listing. An already frozen confirmation is intentionally
        // handled above and is revalidated by the Host, never enlarged.
        if self.refresh.stale() && key != "r" {
            return Key::Consume;
        }
        if let State::Ready(entries) = &self.state {
            let current = self.matches.get(self.selected).copied();
            if key == "p" && !stroke.modifiers.modified() {
                if let Some(row) = current.and_then(|i| entries.get(i)) {
                    return Key::Preview(row.name.clone(), row.target.clone().map(Box::new));
                }
                return Key::Consume;
            }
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
                if action != Action::Empty && selected.is_empty() {
                    return Key::Consume;
                }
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
        if self.selected >= self.matches.len() {
            self.selected = if delta < 0 { self.matches.len() - 1 } else { 0 };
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

    pub fn render(
        &self,
        mut lookup: impl FnMut(fyler_core::shell_menu::ShellIcon) -> Option<Arc<gpui::RenderImage>>,
    ) -> gpui::AnyElement {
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
        if let Some(view) = &self.preview
            && !self.refresh.stale()
        {
            let content = match &view.content {
                Some((proof, snapshot)) if proof.valid(Instant::now()) => snapshot.draw(),
                _ if view.failed => div()
                    .child("Preview unavailable · access, format, item changed or timed out")
                    .into_any_element(),
                _ => div().child("Checking file…").into_any_element(),
            };
            return panel
                .child(div().child(format!("{} · preview · j/k scroll · Esc back", view.name)))
                .child(
                    div()
                        .id("recycle-preview")
                        .track_scroll(&view.scroll)
                        .max_h(px(450.))
                        .overflow_y_scroll()
                        .child(content),
                )
                .into_any_element();
        }
        if let Some(plan) = &self.confirmation {
            return panel
                .child(div().text_color(rgb(0xffc273)).child(plan.confirmation()))
                .child("Ctrl+Y approve this exact list · Esc cancel")
                .children(plan.review().map(|s| div().child(s)))
                .into_any_element();
        }
        if self.refresh.stale() && !matches!(self.state, State::Running { .. } | State::Report(_)) {
            return panel
                .child("Checking current Recycle Bin contents…")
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
                    .child(if self.refresh.stale() {
                        "Checking current contents · r return to list · Esc close"
                    } else {
                        "r return to list · Esc close"
                    })
                    .children(lines.iter().map(|line| div().child(line.clone())));
            }
            State::Loading => panel = panel.child("Loading Recycle Bin contents…"),
            State::Failed(error) => {
                panel = panel.child(div().text_color(rgb(0xff8585)).child(error.clone()))
            }
            State::Ready(entries) => {
                if self.watch.is_none() {
                    panel = panel.child("Live notifications unavailable · r reloads the listing");
                }
                panel = panel.child(div().text_sm().child(format!(
                    "o sort: {:?}{} · s reverse · p preview · name: path: kind: deleted: size:",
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
                        .min(self.matches.len() - 1)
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
                        let text = div()
                            .flex()
                            .child(
                                div().w(px(190.)).overflow_hidden().child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(div().flex_none().w(px(16.)).h(px(16.)).when_some(
                                            lookup(recycle_listing::icon_key(entry)),
                                            |slot, img| slot.child(gpui::img(img).size_full()),
                                        ))
                                        .child(
                                            if self.marked.contains(&self.matches[match_index]) {
                                                format!("✓ {}", entry.name)
                                            } else {
                                                entry.name.clone()
                                            },
                                        ),
                                ),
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
                            .child(
                                div().flex_1().overflow_hidden().child(
                                    entry.kind.as_deref().unwrap_or("Unavailable").to_owned(),
                                ),
                            );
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

impl Drop for View {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[test]
fn job_report_stays_visible_while_the_listing_is_reconciled() {
    let now = Instant::now();
    let mut view = View::new(None, 1);
    view.state = State::Running {
        cancel: Arc::new(AtomicBool::new(false)),
        completed: 1,
        total: 1,
    };
    view.finish_job(Ok(vec!["generated report".into()]), now);
    assert!(view.live_read(now).1);
    view.load_result(Ok(vec![]));
    assert!(matches!(&view.state, State::Report(lines) if lines==&["generated report"]));
    view.manual_refresh(Instant::now());
    assert!(matches!(&view.state,State::Ready(rows) if rows.is_empty()));
}

#[cfg(test)]
#[test]
fn an_external_notice_does_not_enlarge_a_frozen_empty_dialog() {
    let now = Instant::now();
    let mut view = View::new(None, 1);
    let row = |n: u16| -> RecycleEntry {
        serde_json::from_value(serde_json::json!({
        "name":format!("{n}.txt"),"original_parent":"C:\\fixture","size_bytes":n,"identity":[n],"kind":null,"deleted_at":null
    })).unwrap()
    };
    view.manual_refresh(now);
    assert!(view.live_read(now).1);
    view.load_result(Ok(vec![row(1), row(2)]));
    let empty = gpui::Keystroke::parse("ctrl-e").unwrap();
    let approve = gpui::Keystroke::parse("ctrl-y").unwrap();
    view.key(&empty);
    assert!(view.confirmation.is_some());
    view.refresh
        .invalidate(now + std::time::Duration::from_secs(1), false);
    assert!(!view.live_read(now + std::time::Duration::from_secs(2)).1);
    let Key::Execute(plan, _) = view.key(&approve) else {
        panic!("Frozen plan was lost");
    };
    assert_eq!(plan.review().count(), 2);
    assert!(!view.live_read(now + std::time::Duration::from_secs(3)).1);
}
