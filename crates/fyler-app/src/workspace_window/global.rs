//! Filename-index search and path navigation.
use crate::design_tokens::{color, geometry, space, typography};
use gpui::{
    AnyElement, Context, HighlightStyle, Keystroke, StyledText, Window, div, prelude::*, px,
    relative, rgb,
};
use std::{cell::Cell, sync::Arc};

use super::{
    WorkspaceWindow,
    components::{Tone, dialog_body, dialog_header, modal_panel, modal_scrim, selectable_row},
};
use crate::{
    global_index::{Control, Handle, History, Hit, Status, ranking::QueryContext},
    ime::Target,
};

pub(super) struct Global {
    handle: Handle,
    view: Option<View>,
    serial: u64,
    history: History,
}

struct View {
    session: u64,
    generation: u64,
    help_open: bool,
    query: String,
    cursor: usize,
    selected: Cell<usize>,
    /// Completed results remain the source for pending local refinements.
    results: Option<Arc<[Hit]>>,
    completed_rows: Arc<[Hit]>,
    pending_rows: Arc<[Hit]>,
    query_context: Option<QueryContext>,
    note: &'static str,
    enrollment: Option<(PathEdit, String)>,
    subscription: Option<gpui::Task<()>>,
}

#[derive(Clone, Copy)]
enum PathEdit {
    Register,
    Unregister,
    Exclude,
    Include,
}
impl PathEdit {
    fn label(self) -> &'static str {
        match self {
            Self::Register => "Register explicit scope",
            Self::Unregister => "Remove explicit scope",
            Self::Exclude => "Exclude path from PC filename index",
            Self::Include => "Remove exclusion and rebuild",
        }
    }
}

impl Global {
    pub(super) fn new() -> Self {
        Self {
            handle: Handle::new(),
            view: None,
            serial: 0,
            history: History::default(),
        }
    }
    pub(super) fn catalog_ready(&self) {
        self.handle.catalog_ready();
    }
    pub(super) fn start_after_display(&mut self) {
        self.handle.start_after_display();
    }
    pub(super) fn session(&self) -> Option<u64> {
        self.view.as_ref().map(|view| view.session)
    }
}

impl WorkspaceWindow {
    pub(super) fn open_global(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        global.serial = global.serial.wrapping_add(1);
        let session = global.serial;
        global.history.reset();
        global.view = Some(View {
            session,
            generation: 0,
            help_open: false,
            query: String::new(),
            cursor: 0,
            selected: Cell::new(0),
            results: Some(Arc::from([])),
            completed_rows: Arc::from([]),
            pending_rows: Arc::from([]),
            query_context: None,
            note: "",
            enrollment: None,
            subscription: None,
        });
        global.handle.prepare_search();
        let mut updates = global.handle.subscribe();
        self.workspace.ime.interrupt();
        if let Some(focus) = self.workspace.input_focus() {
            window.focus(&focus, cx);
        }
        let entity = cx.entity().downgrade();
        let subscription = window.spawn(cx, async move |cx| {
            loop {
                if updates.changed().await.is_err() {
                    break;
                }
                let active = cx.update(|_, cx| {
                    entity.update(cx, |this, cx| {
                        let active = this
                            .global
                            .as_ref()
                            .and_then(|global| global.view.as_ref())
                            .is_some_and(|view| view.session == session);
                        if active {
                            cx.notify();
                        }
                        active
                    })
                });
                if !matches!(active, Ok(Ok(true))) {
                    break;
                }
            }
        });
        if let Some(view) = global.view.as_mut().filter(|view| view.session == session) {
            view.subscription = Some(subscription);
        }
        cx.notify();
    }

    pub(super) fn commit_global(&mut self, session: u64, text: &str, _window: &mut Window) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut().filter(|view| view.session == session) else {
            return;
        };
        if let Some((_, path)) = view.enrollment.as_mut() {
            if path.len() + text.len() <= 1024 {
                path.extend(text.chars().filter(|ch| !ch.is_control()));
            }
            return;
        }
        if super::search_input::insert(&mut view.query, &mut view.cursor, text, 300) {
            global.history.reset();
            reset_query_page(view);
            global.handle.query(&view.query);
        }
    }

    pub(super) fn global_key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(global) = self.global.as_mut() else {
            return false;
        };
        let Some(view) = global.view.as_mut() else {
            return false;
        };
        if self.workspace.ime.composing() {
            return true;
        }
        let code = key.key.as_str();
        let f1 = key.modifiers.number_of_modifiers() == 0 && code == "f1";
        let question = !key.modifiers.control
            && !key.modifiers.alt
            && !key.modifiers.platform
            && (key.key_char.as_deref() == Some("?")
                || code == "?"
                || (code == "/" && key.modifiers.shift));
        if f1
            || (question
                && (view.help_open || !crate::global_index::query_uses_question_mark(&view.query)))
        {
            view.help_open = !view.help_open;
            cx.notify();
            return true;
        }
        if code == "escape" && view.help_open {
            view.help_open = false;
            cx.notify();
            return true;
        }
        if view.help_open && code == "enter" {
            return true;
        }
        if code == "escape" {
            if view.enrollment.take().is_none() {
                global.view = None;
                global.handle.query("");
                self.workspace.ime.interrupt();
            }
            cx.notify();
            return true;
        }
        if key.modifiers.number_of_modifiers() == 0 && code == "f5" && view.enrollment.is_none() {
            reset_query_page(view);
            global.handle.refresh();
            cx.notify();
            return true;
        }
        if key.modifiers.control {
            match code {
                "up" | "down" if view.enrollment.is_none() => {
                    if let Some(query) = global.history.recall(&view.query, code == "up") {
                        view.query = query;
                        view.cursor = view.query.len();
                        reset_query_page(view);
                        global.handle.query(&view.query);
                    }
                }
                "enter" if view.enrollment.is_none() => global.history.remember(&view.query),
                "h" => global.history.clear(),
                "r" => global.handle.control(Control::Resume),
                "x" | "d" if !key.modifiers.shift => {
                    global.handle.control(if code == "x" {
                        Control::Pause
                    } else {
                        Control::Disable
                    });
                    view.generation = view.generation.wrapping_add(1);
                    view.selected.set(0);
                    view.results = None;
                    view.completed_rows = Arc::from([]);
                    view.pending_rows = Arc::from([]);
                    view.note = "";
                }
                "l" | "u" => {
                    view.generation = view.generation.wrapping_add(1);
                    view.enrollment = Some((
                        if code == "u" {
                            PathEdit::Unregister
                        } else {
                            PathEdit::Register
                        },
                        String::new(),
                    ));
                }
                "e" => {
                    view.generation = view.generation.wrapping_add(1);
                    view.enrollment = Some((
                        if key.modifiers.shift {
                            PathEdit::Include
                        } else {
                            PathEdit::Exclude
                        },
                        String::new(),
                    ));
                }
                _ => {}
            }
        } else {
            match code {
                "enter" => {
                    if let Some((edit, path)) = view.enrollment.take() {
                        let entered = match edit {
                            PathEdit::Register => global.handle.enroll(&path, false),
                            PathEdit::Unregister => global.handle.enroll(&path, true),
                            PathEdit::Exclude => global.handle.exclude(&path, false),
                            PathEdit::Include => global.handle.exclude(&path, true),
                        };
                        if entered {
                            view.results = None;
                            view.completed_rows = Arc::from([]);
                            view.pending_rows = Arc::from([]);
                            view.selected.set(0);
                        }
                        view.note = if entered {
                            ""
                        } else {
                            "Enter a literal drive folder or UNC share; another request may be pending"
                        };
                    } else if let Some(path) = view
                        .results
                        .as_ref()
                        .and_then(|rows| rows.get(view.selected.get()))
                        .map(Hit::path)
                    {
                        let query = view.query.clone();
                        global.history.remember(&query);
                        global.view = None;
                        global.handle.query("");
                        if let Some(pane_id) = self.workspace.active() {
                            self.send(fyler_gui::app::GuiAction::Editor {
                                pane_id,
                                event: fyler_core::EditorEvent::RevealIndexed(path),
                            });
                        }
                    }
                }
                "up" if view.results.is_some() => {
                    view.selected.set(view.selected.get().saturating_sub(1));
                }
                "pagedown" if view.enrollment.is_none() && view.results.is_some() => {
                    if global.handle.next_page() {
                        view.results = None;
                        view.pending_rows = Arc::from([]);
                        view.selected.set(0);
                        view.generation = view.generation.wrapping_add(1);
                    }
                }
                "down" if view.results.is_some() => {
                    let available = view.results.as_ref().map_or(0, |rows| rows.len());
                    view.selected
                        .set((view.selected.get() + 1).min(available.saturating_sub(1)));
                }
                "left" if view.enrollment.is_none() => {
                    super::search_input::left(&view.query, &mut view.cursor);
                }
                "right" if view.enrollment.is_none() => {
                    super::search_input::right(&view.query, &mut view.cursor);
                }
                "delete" if view.enrollment.is_none() => {
                    if super::search_input::delete(&mut view.query, view.cursor) {
                        global.history.reset();
                        reset_query_page(view);
                        global.handle.query(&view.query);
                    }
                }
                "backspace" => {
                    if let Some((_, path)) = view.enrollment.as_mut() {
                        path.pop();
                        cx.notify();
                        return true;
                    }
                    if super::search_input::backspace(&mut view.query, &mut view.cursor) {
                        global.history.reset();
                        reset_query_page(view);
                        global.handle.query(&view.query);
                    }
                }
                _ if !key.modifiers.alt && !key.modifiers.platform => {
                    let text = key
                        .key_char
                        .as_deref()
                        .or_else(|| (code.chars().count() == 1).then_some(code));
                    if let Some(text) = text {
                        let session = view.session;
                        self.commit_global(session, text, window);
                        cx.notify();
                        return true;
                    }
                }
                _ => {}
            }
        }
        cx.notify();
        true
    }

    pub(super) fn render_global(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let global = self.global.as_mut()?;
        let view = global.view.as_mut()?;
        let snapshot = global.handle.snapshot();
        let query_current =
            global.handle.current_snapshot(&snapshot) && snapshot.query == view.query;
        if view.results.is_none() && query_current {
            if snapshot.searching {
                if view.pending_rows.is_empty() {
                    view.pending_rows = Arc::clone(&snapshot.preview);
                }
            } else {
                view.selected.set(0);
                view.completed_rows = Arc::clone(&snapshot.results);
                view.pending_rows = Arc::from([]);
                view.results = Some(snapshot.results);
            }
        }
        let pending = view.results.is_none();
        let rows = view.results.as_deref().unwrap_or(&view.pending_rows);
        let ready = view.enrollment.is_none()
            && query_current
            && !view.query.is_empty()
            && !self.workspace.ime.composing();
        let selected = view.selected.get().min(rows.len().saturating_sub(1));
        view.selected.set(selected);
        let shown = self.workspace.ime.owns(Target::Global(view.session));
        let caret = self.workspace.input_focus().map(|focus| {
            let entity = cx.entity();
            div()
                .relative()
                .flex_none()
                .min_w(px(geometry::INSERT_CARET_WIDTH))
                .when(shown, |mark| mark.child(self.workspace.ime.marked.clone()))
                .h(px(geometry::INDEX_CARET_HEIGHT))
                .child(
                    gpui::canvas(
                        |_, _, _| (),
                        move |bounds, (), window, cx| {
                            window.handle_input(
                                &focus,
                                gpui::ElementInputHandler::new(bounds, entity),
                                cx,
                            );
                        },
                    )
                    .absolute()
                    .left_0()
                    .top_0()
                    .w(px(geometry::RAIL_WIDTH))
                    .h(px(geometry::INDEX_CARET_HEIGHT)),
                )
        });
        let query_line = super::components::search_query_line()
            .px_4()
            .pb_2()
            .min_w_0()
            .child(match &view.enrollment {
                Some((edit, path)) => div()
                    .min_w_0()
                    .truncate()
                    .child(format!("{}: {path} (Enter / Esc)", edit.label()))
                    .into_any_element(),
                None => super::search_input::prompt(
                    &view.query,
                    view.cursor,
                    self.search_blink_on && !shown,
                    caret,
                )
                .into_any_element(),
            });
        let status_tone = match snapshot.status {
            Status::Waiting | Status::Building => Tone::Info,
            Status::Available => Tone::Text,
            Status::CompleteWithSkips | Status::Degraded => Tone::Warning,
            Status::Unavailable => Tone::Error,
            Status::Paused | Status::Disabled => Tone::Muted,
        };
        let show_status = !matches!(
            snapshot.status,
            Status::Available | Status::CompleteWithSkips
        );
        let notices = index_notices(
            view.note,
            snapshot.action_note,
            snapshot.startup_detail.as_deref(),
            if query_current {
                snapshot.query_note
            } else {
                ""
            },
        );
        let fixed_body_rows = usize::from(show_status) + notices.len();
        let mut body = dialog_body()
            .when(show_status, |body| {
                body.child(div().text_color(rgb(status_tone.color())).child(snapshot.status.label()))
            })
            .when(view.help_open, |body| body.child(
                super::components::surface().flex().flex_col().gap_1().p_2()
                    .child("Enter / double-click: go to selected path · F5: search again · Esc: close")
                    .child("↑/↓: select · PgDn: next page · Ctrl+R: resume · Ctrl+X: pause · Ctrl+D: disable")
                    .child("Fuzzy full-path search · / and \\ are equivalent · dots are literal · ?/F1: help")
                    .child(r#"Scopes: scope:pc · scope:registered · drive:D · in:"C:\folder" · under:"C:\folder""#)
                    .child("Ctrl+Enter: remember · Ctrl+H: clear history · Ctrl+↑/↓: history · Ctrl+L/U: register/remove scope")
                    .child("Ctrl+E: exclude path · Ctrl+Shift+E: remove exclusion"),
            ))
            .children(notices)
            .when(ready && !snapshot.searching && snapshot.query_note.is_empty() && rows.is_empty()
                && matches!(snapshot.status, Status::Available | Status::CompleteWithSkips), |body| body.child("No matches"));
        if let Some((mode, _)) = &view.enrollment
            && matches!(mode, PathEdit::Include)
        {
            body = body.children(
                snapshot
                    .exclusions
                    .iter()
                    .map(|path| div().truncate().child(path.display().to_string())),
            );
        }
        let help_rows = if view.help_open { 6 } else { 0 };
        let panel_height =
            (window.viewport_size().height.as_f32() - geometry::TITLEBAR_HEIGHT - 2. * space::LG)
                * geometry::MODAL_MAX_HEIGHT_FRACTION;
        let fixed_height = geometry::ROW_HEIGHT
            + geometry::INDEX_CARET_HEIGHT
            + 2. * space::XL
            + 3. * space::MD
            + (fixed_body_rows + help_rows) as f32 * geometry::ROW_HEIGHT;
        let visible_rows = ((panel_height - fixed_height) / geometry::ROW_HEIGHT)
            .floor()
            .max(1.) as usize;
        let view_session = view.session;
        let generation = view.generation;
        let query_context = &mut view.query_context;
        body = body.children(
            rows.iter()
                .enumerate()
                .skip(super::search_input::result_page_start(
                    selected,
                    rows.len(),
                    visible_rows,
                    visible_rows / 2,
                ))
                .take(visible_rows)
                .map(|(index, hit)| {
                    let active = index == selected;
                    let path = hit.path();
                    let display = path.to_string_lossy().into_owned();
                    let ranges = query_context
                        .as_mut()
                        .map_or(&[][..], |context| context.highlight_ranges(&path));
                    let name = path.file_name().map(|name| name.to_string_lossy());
                    let name_start = name
                        .as_deref()
                        .filter(|name| display.ends_with(name))
                        .map_or(0, |name| display.len() - name.len());
                    let location = if name_start == 0 {
                        div().into_any_element()
                    } else {
                        div()
                            .w(relative(1. - geometry::RESULT_NAME_FRACTION))
                            .min_w_0()
                            .flex_none()
                            .text_ellipsis_start()
                            .text_size(px(typography::COMPACT_BODY))
                            .text_color(rgb(color::MUTED))
                            .child(highlight_piece(&display, 0, name_start, ranges))
                            .into_any_element()
                    };
                    selectable_row(active)
                        .id(("global-filename-hit", index))
                        .cursor_pointer()
                        .hover(super::components::row_hover)
                        .child(div().min_w_0().flex_1().truncate().child(highlight_piece(
                            &display,
                            name_start,
                            display.len(),
                            ranges,
                        )))
                        .child(location)
                        .on_click(cx.listener(
                            move |this, event: &gpui::ClickEvent, _window, cx| {
                                if this.workspace.ime.composing() || event.is_right_click() {
                                    return;
                                }
                                let navigation = {
                                    let Some(view) = this
                                        .global
                                        .as_mut()
                                        .and_then(|global| global.view.as_mut())
                                        .filter(|view| {
                                            view.session == view_session
                                                && view.generation == generation
                                                && view.results.is_some()
                                                && !pending
                                                && view.enrollment.is_none()
                                                && !view.help_open
                                        })
                                    else {
                                        return;
                                    };
                                    view.selected.set(index);
                                    if event.click_count() >= 2 {
                                        view.results
                                            .as_ref()
                                            .and_then(|rows| rows.get(index))
                                            .map(|_| (path.clone(), view.query.clone()))
                                    } else {
                                        None
                                    }
                                };
                                if let Some((path, query)) = navigation {
                                    if let (Some(global), Some(pane_id)) =
                                        (this.global.as_mut(), this.workspace.active())
                                    {
                                        global.history.remember(&query);
                                        global.view = None;
                                        global.handle.query("");
                                        this.send(fyler_gui::app::GuiAction::Editor {
                                            pane_id,
                                            event: fyler_core::EditorEvent::RevealIndexed(path),
                                        });
                                    }
                                }
                                cx.stop_propagation();
                                cx.notify();
                            },
                        ))
                }),
        );
        let panel = modal_panel("global-filename-search", geometry::INDEX_WIDTH)
            .child(dialog_header("Filename index"))
            .child(query_line)
            .child(body);
        Some(modal_scrim(false).child(panel).into_any_element())
    }
}

fn highlight_piece(
    text: &str,
    start: usize,
    end: usize,
    ranges: &[std::ops::Range<usize>],
) -> AnyElement {
    let start = start.min(text.len());
    let end = end.min(text.len()).max(start);
    let text = &text[start..end];
    let highlights = ranges.iter().filter_map(|range| {
        let left = range.start.max(start).min(end);
        let right = range.end.min(end);
        (left < right).then(|| {
            (
                left - start..right - start,
                HighlightStyle {
                    color: Some(rgb(color::FOCUS).into()),
                    ..Default::default()
                },
            )
        })
    });
    div()
        .child(StyledText::new(text.to_owned()).with_highlights(highlights))
        .into_any_element()
}

fn index_notices(
    local: &str,
    action: &str,
    startup_detail: Option<&str>,
    query: &str,
) -> Vec<String> {
    let mut notices = Vec::new();
    for text in [local, action, startup_detail.unwrap_or_default(), query] {
        if !text.is_empty() && !notices.iter().any(|old| old == text) {
            notices.push(text.to_owned());
        }
    }
    notices
}

fn reset_query_page(view: &mut View) {
    view.generation = view.generation.wrapping_add(1);
    if view.query.trim().is_empty() {
        view.selected.set(0);
        view.completed_rows = Arc::from([]);
        view.pending_rows = Arc::from([]);
        view.results = Some(Arc::from([]));
        view.query_context = None;
    } else {
        view.selected.set(0);
        view.results = None;
        let query_context = &mut view.query_context;
        if !query_context
            .as_mut()
            .is_some_and(|context| context.update(&view.query))
        {
            *query_context = QueryContext::new(&view.query);
        }
        view.pending_rows = query_context.as_mut().map_or_else(
            || Arc::from([]),
            |context| context.refine(&view.completed_rows),
        );
    }
    view.note = "";
}
