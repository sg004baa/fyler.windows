use super::{
    components::{self, Tone},
    preview::Snapshot,
};
use crate::design_tokens::{geometry, typography};
use crate::preview::Freshness;
use crate::recycle_listing::{self, Refresh, Sort};
use crate::save_host::recycle::{Action, Plan};
use fyler_fsops::recycle::{RecycleEntry, purge::PurgeTarget};
use gpui::{ScrollHandle, Window, div, prelude::*, px, relative, rgb};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{collections::BTreeSet, time::Instant};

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
    help_open: bool,
    marked: BTreeSet<usize>,
    confirmation: Option<Plan>,
    preview: Option<FilePreview>,
    preview_serial: u64,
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
            help_open: false,
            marked: BTreeSet::new(),
            confirmation: None,
            preview: None,
            preview_serial: 0,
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
            self.refresh
                .begin(now, self.confirmation.is_some() || self.editing),
        )
    }

    pub fn manual_refresh(&mut self, now: Instant) {
        self.refresh.invalidate(now, true);
    }

    pub fn load_result(&mut self, result: anyhow::Result<Vec<RecycleEntry>>) {
        self.read_notice(Instant::now());
        if self.refresh.finish() {
            self.install_listing(result);
        }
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
        if let Some(plan) = self.confirmation.take() {
            if ctrl && key == "y" {
                let cancel = Arc::new(AtomicBool::new(false));
                return Key::Execute(plan, cancel);
            }
            if key != "escape" && key != "n" {
                self.confirmation = Some(plan);
            }
            return Key::Consume;
        }
        let help = !self.editing
            && !stroke.modifiers.control
            && !stroke.modifiers.alt
            && !stroke.modifiers.platform
            && (key == "f1" || key == "?" || stroke.key_char.as_deref() == Some("?"));
        if help || self.help_open {
            if help || key == "escape" {
                self.help_open = !self.help_open;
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

    pub fn render(&self) -> gpui::AnyElement {
        let title = self.drive.map_or_else(
            || "Recycle Bin — all drives".to_owned(),
            |d| format!("Recycle Bin — {d}:"),
        );
        let panel = components::modal_panel("recycle-bin-view", geometry::RECYCLE_WIDTH)
            .child(components::dialog_header(title));
        let mut body =
            components::dialog_body().when(!self.filter.is_empty() || self.editing, |body| {
                body.child(components::search_query_line().mb_3().child(format!(
                    "{}{}",
                    crate::workspace_studio::view::search_prompt(&self.filter),
                    if self.editing { "▏" } else { "" }
                )))
            });
        if self.help_open {
            return panel
                .child(
                    body.children(
                        [
                            "j/k or ↑/↓: select · /: filter · r: refresh · Esc: close",
                            "o: sort · s: reverse · p: preview",
                            "Filter fields: name: path: kind: deleted: size:",
                            "Space: mark · Ctrl+A: mark visible",
                            "Ctrl+R: restore · Ctrl+D: permanently delete",
                            "Ctrl+E: empty ALL (including filtered-out items)",
                            "Ctrl+Y: approve reviewed operation · Esc: cancel",
                        ]
                        .into_iter()
                        .map(|text| div().child(text)),
                    ),
                )
                .into_any_element();
        }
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
            body = body.child(div().child(view.name.clone())).child(
                div()
                    .id("recycle-preview")
                    .track_scroll(&view.scroll)
                    .max_h(px(geometry::RECYCLE_RESULTS_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .child(content),
            );
            return panel.child(body).into_any_element();
        }
        if let Some(plan) = &self.confirmation {
            body = body
                .child(
                    div()
                        .text_color(rgb(Tone::Warning.color()))
                        .child(plan.confirmation()),
                )
                .children(plan.review().map(|s| div().py_1().child(s)));
            return panel
                .child(body)
                .child(
                    components::dialog_footer()
                        .child("Ctrl+Y approve this exact list · Esc cancel"),
                )
                .into_any_element();
        }
        if self.refresh.stale() {
            return panel
                .child(body.child("Checking current Recycle Bin contents…"))
                .into_any_element();
        }
        match &self.state {
            State::Loading => body = body.child("Loading Recycle Bin contents…"),
            State::Failed(error) => {
                body = body.child(
                    div()
                        .text_color(rgb(Tone::Error.color()))
                        .child(error.clone()),
                )
            }
            State::Ready(entries) => {
                if self.watch.is_none() {
                    body = body.child("Live notifications unavailable · r reloads the listing");
                }
                if self.sort != Sort::default() || self.reverse {
                    body = body.child(format!(
                        "{:?}{}",
                        self.sort,
                        if self.reverse { " ↓" } else { "" }
                    ));
                }
                if let Some(error) = &self.filter_error {
                    return panel
                        .child(
                            body.child(
                                div()
                                    .text_color(rgb(Tone::Error.color()))
                                    .child(error.clone()),
                            ),
                        )
                        .into_any_element();
                }
                // Marks outside the rendered page still participate in reviewed actions.
                if !self.marked.is_empty() {
                    body = body.child(format!("{} marked", self.marked.len()));
                }
                if entries.is_empty() {
                    body = body.child("The Recycle Bin is empty.");
                } else if self.matches.is_empty() {
                    body = body.child("No items match this search.");
                } else {
                    let start = self
                        .selected
                        .min(self.matches.len() - 1)
                        .saturating_sub(MAX_VISIBLE_ROWS / 2)
                        .min(self.matches.len().saturating_sub(MAX_VISIBLE_ROWS));
                    let end = (start + MAX_VISIBLE_ROWS).min(self.matches.len());
                    body = body.child(
                        components::selectable_row(false).child(
                            recycle_columns([
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(components::result_mark(false))
                                    .child("Name"),
                                div().child("Original location"),
                                div().child("Deleted"),
                            ])
                            .text_size(px(typography::COMPACT_BODY))
                            .text_color(rgb(Tone::Muted.color())),
                        ),
                    );
                    for match_index in start..end {
                        let entry = &entries[self.matches[match_index]];
                        let name = div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(components::result_mark(
                                self.marked.contains(&self.matches[match_index]),
                            ))
                            .child(div().min_w_0().truncate().child(entry.name.clone()));
                        let row = recycle_columns([
                            name,
                            div()
                                .truncate()
                                .text_size(px(typography::COMPACT_BODY))
                                .text_color(rgb(Tone::Muted.color()))
                                .child(entry.original_parent.display().to_string()),
                            div()
                                .truncate()
                                .font_family(typography::MONO_FALLBACK)
                                .text_size(px(typography::COMPACT_BODY))
                                .text_color(rgb(Tone::Muted.color()))
                                .child(entry.deleted_at.as_deref().unwrap_or("—").to_owned()),
                        ]);
                        body = body.child(
                            components::selectable_row(match_index == self.selected).child(row),
                        );
                    }
                }
            }
        }
        panel.child(body).into_any_element()
    }
}

/// Share the column geometry between the header and data rows. Fractions
/// allow narrow windows without changing the selection or review behavior.
fn recycle_columns(cells: [gpui::Div; 3]) -> gpui::Div {
    let widths = [0.32, 0.43, 0.25];
    div()
        .flex()
        .w_full()
        .children(cells.into_iter().zip(widths).map(|(cell, width)| {
            cell.w(relative(width))
                .flex_none()
                .min_w_0()
                .overflow_hidden()
                .pr_2()
        }))
}

impl Drop for View {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[test]
fn an_external_notice_does_not_enlarge_a_frozen_empty_dialog() {
    let now = Instant::now();
    let mut dialogs = super::dialogs::Dialogs::new();
    dialogs.show_recycle_bin(None, 1);
    let row = |n: u16| -> RecycleEntry {
        serde_json::from_value(serde_json::json!({
        "name":format!("{n}.txt"),"original_parent":"C:\\fixture","size_bytes":n,"identity":[n],"kind":null,"deleted_at":null
    })).unwrap()
    };
    let view = dialogs.recycle_view().unwrap();
    view.manual_refresh(now);
    assert!(view.live_read(now).1);
    view.load_result(Ok(vec![row(1), row(2)]));
    let empty = gpui::Keystroke::parse("ctrl-e").unwrap();
    let approve = gpui::Keystroke::parse("ctrl-y").unwrap();
    assert!(matches!(
        dialogs.recycle_bin_key(&empty),
        Some(Key::Consume)
    ));
    let view = dialogs.recycle_view().unwrap();
    assert!(view.confirmation.is_some());
    view.refresh
        .invalidate(now + std::time::Duration::from_secs(1), false);
    assert!(!view.live_read(now + std::time::Duration::from_secs(2)).1);
    let Some(Key::Execute(plan, cancel)) = dialogs.recycle_bin_key(&approve) else {
        panic!("Frozen plan was lost");
    };
    assert_eq!(plan.review().count(), 2);
    // Match WorkspaceWindow::run_recycle_job: approval hands the plan to
    // the operation host and consumes the listing (no execution modal).
    // A late enumeration cannot reopen the view or enlarge the frozen set.
    let listing = dialogs
        .take_recycle_view()
        .expect("approved listing ownership");
    let listing_cancel = listing.cancelled.clone();
    drop(listing);
    assert!(listing_cancel.load(Ordering::Acquire));
    assert!(
        !cancel.load(Ordering::Acquire),
        "the approved job owns a separate token"
    );
    dialogs.load_recycle_bin_result(1, Ok(vec![row(1), row(2), row(3)]));
    assert!(dialogs.recycle_view().is_none());
    assert_eq!(plan.review().count(), 2);
}

#[cfg(test)]
#[test]
fn recycle_help_does_not_dispatch_operation_or_cancel_outer_modal() {
    let mut view = View::new(None, 1);
    let help = gpui::Keystroke::parse("f1").unwrap();
    let empty = gpui::Keystroke::parse("ctrl-e").unwrap();
    let escape = gpui::Keystroke::parse("escape").unwrap();
    assert!(matches!(view.key(&help), Key::Consume));
    assert!(view.help_open);
    assert!(matches!(view.key(&empty), Key::Consume));
    assert!(view.confirmation.is_none());
    assert!(matches!(view.key(&escape), Key::Consume));
    assert!(!view.help_open);
    assert!(matches!(view.key(&escape), Key::Close));
}
