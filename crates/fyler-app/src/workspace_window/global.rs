//! Separate filename-index result view. It never replaces the local Picker.
use crate::design_tokens::geometry;
use fyler_core::editor::{IndexedEdit, IndexedFileAction, IndexedPlacement};
use fyler_core::shell_menu::ShellMenuEntry;
use fyler_fsops::preview::Document;
use gpui::{AnyElement, Context, Keystroke, Window, div, prelude::*, px, rgb};
use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{
    WorkspaceWindow,
    components::{
        Tone, dialog_body, dialog_header, modal_panel, modal_scrim, selectable_row, surface,
    },
};
use crate::{
    global_index::{Control, Handle, History, Hit, RevealError, RevealRequest, Status},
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
    interaction: u64,
    help_open: bool,
    query: String,
    cursor: usize,
    selected: Cell<usize>,
    actionable: Cell<bool>,
    shown: RefCell<Vec<Hit>>,
    marked: Vec<Hit>,
    preview: Option<(Hit, super::preview::Snapshot)>,
    preview_work: Option<PreviewWork>,
    note: &'static str,
    enrollment: Option<(PathEdit, String)>,
    shell_menu: Option<(Hit, Vec<ShellMenuEntry>)>,
    subscription: Option<gpui::Task<()>>,
    reveal: Option<PendingReveal>,
}
struct PendingReveal {
    request: RevealRequest,
    interaction: u64,
    pane: Option<fyler_core::PaneId>,
    _timeout: gpui::Task<()>,
}
struct PreviewWork(Arc<AtomicBool>);
impl Drop for PreviewWork {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
impl View {
    fn reset_selection(&mut self) {
        self.selected.set(0);
        self.actionable.set(false);
        self.shown.get_mut().clear();
        self.marked.clear();
    }
    fn query_changed(&mut self) {
        self.reveal = None;
        self.interaction = self.interaction.wrapping_add(1);
        self.actionable.set(false);
        self.marked.clear();
    }
    fn selected(&self) -> Option<Hit> {
        if !self.actionable.get() {
            return None;
        }
        self.shown
            .borrow()
            .get(self.selected.get())
            .filter(|hit| hit.fresh())
            .cloned()
    }
    fn checked_selection(&self) -> Option<Vec<Hit>> {
        if !self.actionable.get() {
            return None;
        }
        if self.marked.is_empty() {
            Some(self.selected().into_iter().collect())
        } else {
            let displayed = self.shown.borrow();
            self.marked
                .iter()
                .map(|old| displayed.iter().find(|hit| old.is_same_mark(hit)).cloned())
                .collect()
        }
    }
    fn clear_preview(&mut self, window: &mut Window) {
        self.preview_work.take();
        self.shell_menu = None;
        if let Some((_, preview)) = self.preview.take() {
            preview.clear(window);
        }
    }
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
    pub(super) fn catalog_ready(&mut self) {
        self.handle.start_after_display();
    }
    pub(super) fn session(&self) -> Option<u64> {
        self.view.as_ref().map(|v| v.session)
    }
}
impl WorkspaceWindow {
    pub(super) fn cancel_global_preview(&mut self, window: &mut Window) {
        if let Some(view) = self.global.as_mut().and_then(|g| g.view.as_mut()) {
            view.interaction = view.interaction.wrapping_add(1);
            view.clear_preview(window);
        }
    }

    pub(super) fn open_global(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        global.serial = global.serial.wrapping_add(1);
        let session = global.serial;
        global.history.reset();
        global.view = Some(View {
            session,
            interaction: 0,
            help_open: false,
            query: String::new(),
            cursor: 0,
            selected: Cell::new(0),
            actionable: Cell::new(false),
            shown: RefCell::default(),
            marked: vec![],
            preview: None,
            preview_work: None,
            note: "",
            enrollment: None,
            shell_menu: None,
            subscription: None,
            reveal: None,
        });
        global.handle.query("");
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
                let active = cx.update(|window, cx| {
                    entity.update(cx, |this, cx| {
                        let Some(view) = this
                            .global
                            .as_mut()
                            .and_then(|g| g.view.as_mut())
                            .filter(|v| v.session == session)
                        else {
                            return false;
                        };
                        if view.preview.as_ref().is_some_and(|(hit, _)| !hit.fresh()) {
                            view.clear_preview(window);
                            view.note = "Preview expired or its scope changed";
                        }
                        if view
                            .shell_menu
                            .as_ref()
                            .is_some_and(|(hit, _)| !hit.fresh())
                        {
                            view.shell_menu = None;
                        }
                        if view.shown.borrow().iter().any(|hit| !hit.fresh()) {
                            view.actionable.set(false);
                        }
                        this.resolve_pending_reveal(session, window, cx);
                        cx.notify();
                        true
                    })
                });
                if !matches!(active, Ok(Ok(true))) {
                    break;
                }
            }
        });
        if let Some(view) = global.view.as_mut().filter(|v| v.session == session) {
            view.subscription = Some(subscription);
        }
        cx.notify();
    }
    pub(super) fn commit_global(&mut self, session: u64, text: &str, window: &mut Window) {
        if let Some(global) = self.global.as_mut()
            && let Some(view) = global.view.as_mut().filter(|v| v.session == session)
        {
            if let Some((_, path)) = view.enrollment.as_mut() {
                if path.len() + text.len() <= 1024 {
                    path.extend(text.chars().filter(|c| !c.is_control()));
                }
                return;
            }
            if super::search_input::insert(&mut view.query, &mut view.cursor, text, 300) {
                global.history.reset();
                view.query_changed();
                view.clear_preview(window);
                view.note = "";
                global.handle.query(&view.query);
            }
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
        if view.reveal.take().is_some() {
            view.note = "";
        }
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
        let help_shortcut = question
            && view.enrollment.is_none()
            && (view.help_open || !crate::global_index::query_uses_question_mark(&view.query));
        if f1 || help_shortcut {
            view.help_open = !view.help_open;
            cx.notify();
            return true;
        }
        if code == "escape" && view.help_open {
            view.help_open = false;
            cx.notify();
            return true;
        }
        view.interaction = view.interaction.wrapping_add(1);
        if code == "escape" {
            let in_preview =
                view.preview.is_some() || view.preview_work.is_some() || view.shell_menu.is_some();
            view.clear_preview(window);
            view.note = "";
            if view.enrollment.take().is_none() && !in_preview {
                global.view = None;
                global.handle.query("");
                self.workspace.ime.interrupt();
            }
        } else if !key.modifiers.control
            && matches!(code, "left" | "right")
            && let Some((hit, preview)) = view.preview.as_ref()
            && let Some((page, pages)) = preview.pdf_position()
        {
            let next = if code == "left" {
                page.saturating_sub(1).max(1)
            } else {
                page.saturating_add(1).min(pages)
            };
            let hit = hit.clone();
            if page != next {
                self.dispatch_indexed(hit, Some(next), Intent::Reveal, window, cx);
            }
        } else if key.modifiers.control {
            view.clear_preview(window);
            match code {
                "up" | "down" if view.enrollment.is_none() => {
                    if let Some(query) = global.history.recall(&view.query, code == "up") {
                        view.query = query;
                        view.cursor = view.query.len();
                        view.query_changed();
                        view.note = "";
                        global.handle.query(&view.query);
                    }
                }
                "enter" if view.enrollment.is_none() => {
                    global.history.remember(&view.query);
                    view.note = "";
                }
                "space" if view.enrollment.is_none() => {
                    if let Some(hit) = view.selected() {
                        let path = hit.path();
                        if let Some(i) = view
                            .marked
                            .iter()
                            .position(|h| h.path() == path && h.id == hit.id)
                        {
                            view.marked.remove(i);
                        } else if view.marked.len() < 60 {
                            view.marked.push(hit);
                        }
                    }
                }
                "backspace" if key.modifiers.shift && view.enrollment.is_none() => {
                    if let Some(pane_id) = self.workspace.active() {
                        self.send(fyler_gui::app::GuiAction::Editor {
                            pane_id,
                            event: fyler_core::EditorEvent::StageIndexedCut(vec![]),
                        });
                    }
                }
                "backspace" if view.enrollment.is_none() => {
                    view.marked.clear();
                }
                "c" if view.enrollment.is_none() => {
                    self.copy_global_selection(key.modifiers.shift, window, cx);
                }
                "h" if view.enrollment.is_none() => {
                    global.history.clear();
                    view.note = "";
                }
                "r" => global.handle.control(Control::Resume),
                "x" if key.modifiers.shift && view.enrollment.is_none() => {
                    self.stage_indexed_cut(window, cx)
                }
                "x" => global.handle.control(Control::Pause),
                "d" => global.handle.control(Control::Disable),
                "l" | "u" => {
                    view.clear_preview(window);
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
                    view.clear_preview(window);
                    view.enrollment = Some((
                        if key.modifiers.shift {
                            PathEdit::Include
                        } else {
                            PathEdit::Exclude
                        },
                        String::new(),
                    ));
                }
                "p" if view.enrollment.is_none() => {
                    self.global_result(true, Intent::Reveal, window, cx)
                }
                "t" if view.enrollment.is_none() => {
                    self.global_result(false, Intent::Place(IndexedPlacement::Tab), window, cx);
                }
                "s" if view.enrollment.is_none() => {
                    self.global_result(false, Intent::Place(IndexedPlacement::Split), window, cx);
                }
                "w" if view.enrollment.is_none() => {
                    self.global_result(false, Intent::Place(IndexedPlacement::Window), window, cx);
                }
                "m" if view.enrollment.is_none() => {
                    if let Some(hit) = view.selected() {
                        self.open_indexed_shell(hit, window, cx);
                    }
                }
                "n" if view.enrollment.is_none() => {
                    self.global_result(false, Intent::Edit(IndexedEdit::Rename), window, cx);
                }
                "delete" if view.enrollment.is_none() => {
                    self.global_result(false, Intent::Edit(IndexedEdit::MarkDeletion), window, cx);
                }
                "o" if view.enrollment.is_none() => {
                    self.global_result(false, Intent::Shell(IndexedFileAction::Open), window, cx)
                }
                "i" if view.enrollment.is_none() => self.global_result(
                    false,
                    Intent::Shell(IndexedFileAction::Properties),
                    window,
                    cx,
                ),
                _ => (),
            }
        } else {
            view.clear_preview(window);
            match code {
                "enter" => {
                    if let Some((edit, path)) = view.enrollment.take() {
                        let entered = match edit {
                            PathEdit::Register => global.handle.enroll(&path, false),
                            PathEdit::Unregister => global.handle.enroll(&path, true),
                            PathEdit::Exclude => global.handle.exclude(&path, false),
                            PathEdit::Include => global.handle.exclude(&path, true),
                        };
                        view.reset_selection();
                        view.note = if entered {
                            ""
                        } else {
                            "Enter a literal drive folder or UNC share; another request may be pending"
                        };
                    } else {
                        self.request_global_reveal(window, cx);
                    }
                }
                "up" => view.selected.set(view.selected.get().saturating_sub(1)),
                "pagedown" if view.enrollment.is_none() => {
                    if global.handle.next_page() {
                        view.reset_selection();
                        view.note = "";
                    }
                }
                "down" => {
                    let available = view.shown.borrow().len();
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
                        view.query_changed();
                        view.clear_preview(window);
                        view.note = "";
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
                        view.query_changed();
                        view.clear_preview(window);
                        view.note = "";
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
                    }
                }
                _ => (),
            }
        }
        cx.notify();
        true
    }
    fn global_result(
        &mut self,
        preview: bool,
        action: Intent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut() else {
            return;
        };
        let Some(hit) = view.selected() else {
            view.note = "No still-current displayed candidate";
            return;
        };
        global.history.remember(&view.query);
        self.dispatch_indexed(hit, preview.then_some(1), action, window, cx);
    }
    fn request_global_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut() else {
            return;
        };
        let Some(request) = view
            .shown
            .borrow()
            .get(view.selected.get())
            .map(|hit| global.handle.request_reveal(&view.query, hit))
        else {
            view.note = "No displayed candidate";
            return;
        };
        let session = view.session;
        let interaction = view.interaction;
        let pane = self.workspace.active();
        if view.query.trim().is_empty() {
            return;
        }
        match global.handle.resolve_reveal(&request) {
            Ok(hit) => {
                global.history.remember(&view.query);
                self.dispatch_indexed(hit, None, Intent::Reveal, window, cx);
            }
            Err(RevealError::Unavailable) => view.note = "Result unavailable or changed",
            Err(RevealError::Pending) => {
                let weak = cx.entity().downgrade();
                let timeout = window.spawn(cx, async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(2))
                        .await;
                    let _ = cx.update(|_, cx| {
                        weak.update(cx, |this, cx| {
                            let Some(view) = this
                                .global
                                .as_mut()
                                .and_then(|g| g.view.as_mut())
                                .filter(|v| v.session == session && v.interaction == interaction)
                            else {
                                return;
                            };
                            if view.reveal.take().is_some() {
                                view.note = "Result refresh timed out";
                                cx.notify();
                            }
                        })
                    });
                });
                view.reveal = Some(PendingReveal {
                    request,
                    interaction,
                    pane,
                    _timeout: timeout,
                });
            }
        }
    }

    fn resolve_pending_reveal(
        &mut self,
        session: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut().filter(|v| v.session == session) else {
            return;
        };
        let Some(pending) = view.reveal.as_ref() else {
            return;
        };
        if pending.interaction != view.interaction
            || pending.pane != self.workspace.active()
            || view.enrollment.is_some()
            || self.workspace.ime.composing()
        {
            view.reveal = None;
            return;
        }
        let still_selected = view
            .shown
            .borrow()
            .get(view.selected.get())
            .is_some_and(|shown| pending.request.matches(shown));
        if !still_selected {
            view.reveal = None;
            return;
        }
        match global.handle.resolve_reveal(&pending.request) {
            Err(RevealError::Pending) => {}
            Err(RevealError::Unavailable) => {
                view.reveal = None;
                view.note = "Result unavailable or changed";
                cx.notify();
            }
            Ok(hit) => {
                view.reveal = None;
                global.history.remember(&view.query);
                self.dispatch_indexed(hit, None, Intent::Reveal, window, cx);
            }
        }
    }
    fn open_indexed_shell(&mut self, hit: Hit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.global.as_mut().and_then(|g| g.view.as_mut()) else {
            return;
        };
        let origin = (view.session, view.interaction);
        view.clear_preview(window);
        view.note = "Loading the Windows Shell menu…";
        let weak = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let menu = cx
                    .background_executor()
                    .spawn(async move {
                        let path = hit.begin_shell_menu()?;
                        let snapshot = crate::shell_host::list_menu(&[path], false)?;
                        anyhow::ensure!(
                            snapshot.identities.as_slice() == std::slice::from_ref(&hit.id),
                            "Shell returned a different object"
                        );
                        hit.verify()?;
                        let items = snapshot
                            .entries
                            .into_iter()
                            .filter(|entry| {
                                entry.enabled
                                    && fyler_fsops::shell_menu::supports_external(&entry.verb)
                            })
                            .take(32)
                            .collect::<Vec<_>>();
                        Ok::<_, anyhow::Error>((hit, items))
                    })
                    .await;
                let _ = cx.update(|_, cx| {
                    weak.update(cx, |this, cx| {
                        let Some(view) = this
                            .global
                            .as_mut()
                            .and_then(|g| g.view.as_mut())
                            .filter(|v| (v.session, v.interaction) == origin)
                        else {
                            return;
                        };
                        if let Ok((hit, entries)) = menu
                            && hit.fresh()
                        {
                            view.note = if entries.is_empty() {
                                "No additional supported Windows Shell items"
                            } else {
                                ""
                            };
                            view.shell_menu = Some((hit, entries));
                        } else {
                            view.note = "Windows Shell menu unavailable for this result";
                        }
                        cx.notify();
                    })
                });
            })
            .detach();
    }

    fn stage_indexed_cut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.global.as_mut().and_then(|g| g.view.as_mut()) else {
            return;
        };
        let Some(hits) = view.checked_selection().filter(|hits| !hits.is_empty()) else {
            view.note = "Indexed cut needs a still-current displayed selection";
            return;
        };
        let origin = (view.session, view.interaction);
        let pane = self.workspace.active();
        let cancel = Arc::new(AtomicBool::new(false));
        view.preview_work = Some(PreviewWork(cancel.clone()));
        let weak = cx.entity().downgrade();
        window.spawn(cx, async move |cx| {
            let tickets = cx.background_executor().spawn(async move {
                hits.iter().map(|hit| {
                    anyhow::ensure!(!cancel.load(Ordering::Acquire), "Cut cancelled");
                    hit.cut_ticket()
                }).collect::<anyhow::Result<Vec<_>>>()
            }).await;
            let _ = cx.update(|_, cx| weak.update(cx, |this, cx| {
                let Some(g) = this.global.as_mut() else { return; };
                let Some(v) = g.view.as_mut().filter(|v| (v.session, v.interaction) == origin) else { return; };
                v.preview_work.take();
                if let (Some(pane_id), Ok(tickets)) = (pane.filter(|id| Some(*id) == this.workspace.active()), tickets)
                    && tickets.iter().all(|ticket| ticket.permit.current()) {
                    g.view = None;
                    g.handle.query("");
                    this.send(fyler_gui::app::GuiAction::Editor { pane_id, event: fyler_core::EditorEvent::StageIndexedCut(tickets) });
                } else {
                    v.note = "Indexed cut unavailable; only verified ordinary files are accepted";
                }
                cx.notify();
            }));
        }).detach();
    }

    fn copy_global_selection(&mut self, files: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut() else {
            return;
        };
        let Some(hits) = view.checked_selection() else {
            view.note = "Result changed; clear old marks with Ctrl+Backspace";
            return;
        };
        if hits.is_empty() || hits.iter().any(|hit| !hit.fresh()) {
            view.note = "Selected results are not current; select them again";
            return;
        }
        let identity = (view.session, view.interaction);
        let cancel = Arc::new(AtomicBool::new(false));
        view.preview_work = Some(PreviewWork(cancel.clone()));
        let weak = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let mut paths = Vec::with_capacity(hits.len());
                        for hit in &hits {
                            if cancel.load(Ordering::Acquire) {
                                return None;
                            }
                            paths.push(hit.verify().ok()?);
                        }
                        if files {
                            let current =
                                || !cancel.load(Ordering::Acquire) && hits.iter().all(Hit::fresh);
                            fyler_fsops::clipboard::write_if_current(
                                &paths,
                                fyler_core::transfer::DropEffect::Copy,
                                current,
                            )
                            .ok()?;
                            Some((hits, None))
                        } else {
                            let paths = paths
                                .iter()
                                .map(|p| p.to_str())
                                .collect::<Option<Vec<_>>>()?;
                            Some((hits, Some(paths.join("\r\n"))))
                        }
                    })
                    .await;
                let _ = cx.update(|_, cx| {
                    weak.update(cx, |this, cx| {
                        let Some(view) = this
                            .global
                            .as_mut()
                            .and_then(|g| g.view.as_mut())
                            .filter(|view| (view.session, view.interaction) == identity)
                        else {
                            return;
                        };
                        view.preview_work.take();
                        view.note = match result {
                            Some((_, None)) => "Copied verified files for paste",
                            Some((checked, Some(paths))) if checked.iter().all(Hit::fresh) => {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(paths));
                                "Copied paths of the verified selection"
                            }
                            _ => "Could not copy the selected results",
                        };
                        cx.notify();
                    })
                });
            })
            .detach();
    }

    fn dispatch_indexed(
        &mut self,
        hit: Hit,
        page: Option<u32>,
        action: Intent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut() else {
            return;
        };
        let select_in_parent = matches!(&action, Intent::Edit(_));
        let placement = matches!(&action, Intent::Place(_));
        let query = view.query.clone();
        let session = view.session;
        let interaction = view.interaction;
        let pane = self.workspace.active();
        view.clear_preview(window);
        view.note = if page.is_some() {
            "Checking preview…"
        } else {
            "Checking destination…"
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if page.is_some() {
            view.preview_work = Some(PreviewWork(cancel.clone()));
        }
        let weak = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let reply = if let Some(page) = page {
                            let source = hit.begin_preview()?;
                            let document =
                                crate::shell_host::preview_indexed(&source, page, &cancel)?;
                            anyhow::ensure!(
                                !cancel.load(Ordering::Acquire),
                                "Indexed preview cancelled"
                            );
                            hit.finish_preview()?;
                            Reply::Preview(document)
                        } else {
                            let location = if select_in_parent {
                                hit.location(true)?
                            } else if placement {
                                hit.placement_ticket()?
                            } else {
                                hit.reveal()?
                            };
                            hit.verify()?;
                            Reply::Reveal(location)
                        };
                        Ok::<_, anyhow::Error>((hit, reply))
                    })
                    .await;
                let _ = cx.update(|window, cx| {
                    weak.update(cx, |this, cx| {
                        let Some(global) = this.global.as_mut() else {
                            return;
                        };
                        let Some(view) = global.view.as_mut().filter(|v| {
                            v.session == session && v.query == query && v.interaction == interaction
                        }) else {
                            return;
                        };
                        view.clear_preview(window);
                        match result {
                            Ok((hit, Reply::Preview(doc)))
                                if hit.fresh() && pane == this.workspace.active() =>
                            {
                                view.preview =
                                    super::preview::Snapshot::from_doc(doc).map(|doc| (hit, doc));
                                view.note = if view.preview.is_some() {
                                    ""
                                } else {
                                    "Preview unavailable"
                                };
                            }
                            Ok((hit, Reply::Reveal(target)))
                                if hit.fresh() && pane == this.workspace.active() =>
                            {
                                if let Some(pane_id) = pane {
                                    global.view = None;
                                    global.handle.query("");
                                    this.send(fyler_gui::app::GuiAction::Editor {
                                        pane_id,
                                        event: match action {
                                            Intent::Shell(action) => {
                                                fyler_core::EditorEvent::ActOnIndexed {
                                                    target: Box::new(target),
                                                    action,
                                                }
                                            }
                                            Intent::Edit(edit) => {
                                                fyler_core::EditorEvent::EditIndexed {
                                                    target: Box::new(target),
                                                    edit,
                                                }
                                            }
                                            Intent::Place(placement) => {
                                                fyler_core::EditorEvent::PlaceIndexed {
                                                    target: Box::new(target),
                                                    placement,
                                                }
                                            }
                                            Intent::Reveal => {
                                                fyler_core::EditorEvent::RevealIndexed(Box::new(
                                                    target,
                                                ))
                                            }
                                        },
                                    });
                                }
                            }
                            _ => {
                                view.note =
                                    "Result unavailable, changed, or unsupported for preview"
                            }
                        }
                        cx.notify();
                    })
                });
            })
            .detach();
    }

    pub(super) fn render_global(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let global = self.global.as_ref()?;
        let view = global.view.as_ref()?;
        let snapshot = global.handle.snapshot();
        let ready = view.enrollment.is_none()
            && global.handle.current_snapshot(&snapshot)
            && snapshot.query == view.query
            && !view.query.trim().is_empty()
            && !self.workspace.ime.composing();
        let rows = if ready {
            snapshot
                .results
                .iter()
                .filter(|h| h.visible())
                .cloned()
                .collect::<Vec<_>>()
        } else if view.enrollment.is_none()
            && !view.query.trim().is_empty()
            && !self.workspace.ime.composing()
        {
            crate::global_index::provisional_hits(&view.query, &snapshot.results)
        } else {
            vec![]
        };
        // Keep the selected identity through ranking changes, not merely the
        // old ordinal. Provisional rows have no action permits for this query.
        let old = view.shown.borrow().get(view.selected.get()).cloned();
        let selected = old
            .as_ref()
            .and_then(|old| {
                rows.iter().position(|new| {
                    old.path() == new.path() && old.id == new.id && old.kind == new.kind
                })
            })
            .unwrap_or_else(|| view.selected.get().min(rows.len().saturating_sub(1)));
        view.selected.set(selected);
        view.actionable.set(ready);
        *view.shown.borrow_mut() = rows.clone();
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
        // Keep the query and its real IME input bounds visible while the results scroll.
        let query = super::components::search_query_line()
            .px_4()
            .pb_2()
            .min_w_0()
            .child(match &view.enrollment {
                Some((edit, path)) => div()
                    .min_w_0()
                    .truncate()
                    .child(format!("{}: {path} (Enter / Esc)", edit.label()))
                    .children(caret),
                None => super::search_input::prompt(
                    &view.query,
                    view.cursor,
                    self.search_blink_on && !shown,
                    caret,
                ),
            });
        let status_tone = match snapshot.status {
            Status::Waiting | Status::Building => Tone::Info,
            Status::Available => Tone::Text,
            Status::CompleteWithSkips | Status::Degraded => Tone::Warning,
            Status::Unavailable => Tone::Error,
            Status::Paused | Status::Disabled => Tone::Muted,
        };
        let body = dialog_body()
            .when(!matches!(snapshot.status, Status::Available | Status::CompleteWithSkips), |d| {
                d.child(div().text_color(rgb(status_tone.color())).child(snapshot.status.label()))
            })
            .when(view.help_open, |d| d.child(surface().flex().flex_col().gap_1().p_2()
            .child("Enter: reveal · PgDn: next page · Esc: back / close")
            .child("Ctrl+P: preview (PDF ←/→) · Ctrl+X: pause · Ctrl+D: disable · Ctrl+R: resume")
            .child("Ctrl+O: open file · Ctrl+I: file properties · Ctrl+M: Windows Shell menu")
            .child("Ctrl+N: rename · Ctrl+Delete: mark for deletion (opens reviewed edit in pane; :w to review)")
            .child("↑/↓: select · Ctrl+T: new tab · Ctrl+S: split · Ctrl+W: new window")
            .child("Ctrl+Shift+X: stage an in-app cut · Ctrl+Shift+Backspace: clear cut")
            .child("Fuzzy name · / for path · exact: · contains: · glob: · re: · path:")
            .child(r#"Scopes: scope:pc · scope:registered · drive:D · in:"C:\folder" · under:"C:\folder""#)
            .child("Add attributes before the pattern (e.g. ext:pdf size:>1MB) · Ctrl+Enter: remember · Ctrl+↑/↓: history · Ctrl+H: clear")
            .child("Ctrl+L/U: register/remove scope · Ctrl+E: exclude · Ctrl+Shift+E: remove exclusion")
            .child("Ctrl+Space: mark · Ctrl+Backspace: clear marks · Ctrl+C: copy paths · Ctrl+Shift+C: copy files")
            ))
            .when(!view.marked.is_empty(), |d| d.child(format!("{} marked", view.marked.len())))
            .when(view.enrollment.as_ref().is_some_and(|(mode,_)|matches!(mode,PathEdit::Include)),|d|
                d.children(snapshot.exclusions.iter().map(|path|div().truncate().child(path.display().to_string()))))
            .children(index_notices(
                view.note,
                snapshot.action_note,
                snapshot.startup_detail.as_deref(),
                if snapshot.query == view.query || !matches!(snapshot.status, Status::Available | Status::CompleteWithSkips) {
                    snapshot.query_note
                } else {
                    ""
                },
            ).into_iter().map(|text| div().child(text)))
            .when(
                ready && !shown && !snapshot.searching && snapshot.query_note.is_empty()
                    && matches!(snapshot.status, Status::Available | Status::CompleteWithSkips)
                    && snapshot.results.is_empty(),
                |d| d.child("No matches"),
            )
            .children(rows.iter().enumerate().skip(super::search_input::result_page_start(
                view.selected.get(),
                rows.len(),
                12,
                5,
            )).take(12).map(|(i, h)| {
                let selected = i == view.selected.get();
                let marked = view.marked.iter().any(|mark| mark.is_same_mark(h));
                let hit = h.clone();
                let session = view.session;
                let interaction = view.interaction;
                let path = h.path();
                let name = path.file_name().map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| h.display());
                let location = path.parent().map(|parent| parent.display().to_string())
                    .unwrap_or_default();
                selectable_row(selected).id(("global-filename-hit", i)).cursor_pointer().hover(super::components::row_hover)
                    .child(super::components::result_mark(marked))
                    .child(super::components::path_result(name, location))
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        if this.workspace.ime.composing() { return; }
                        let Some(view) = this.global.as_mut().and_then(|g| g.view.as_mut())
                            .filter(|view| view.session == session && view.interaction == interaction && view.enrollment.is_none() && view.actionable.get()) else { return; };
                        let position = view.shown.borrow().iter().position(|on_screen| hit.is_same_mark(on_screen));
                        let Some(index) = position else { return; };
                        view.selected.set(index);
                        view.interaction = view.interaction.wrapping_add(1);
                        view.clear_preview(window);
                        if event.is_right_click() {
                            this.open_indexed_shell(hit.clone(), window, cx);
                        } else if event.click_count() >= 2 {
                            this.global_result(false, Intent::Reveal, window, cx);
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }))
            }))
            .when_some(view.shell_menu.as_ref().filter(|(hit, _)| hit.fresh()), |d, (hit, entries)| {
                d.child(surface().p_2()
                    .children(entries.iter().enumerate().map(|(index, entry)| {
                        let entry = entry.clone();
                        let picked = hit.clone();
                        let owner = (view.session, view.interaction);
                        selectable_row(false).id(("indexed-shell", index)).cursor_pointer().hover(super::components::row_hover).child(entry.label.clone())
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                if event.is_right_click() { return; }
                                let Some(view) = this.global.as_mut().and_then(|g| g.view.as_mut())
                                    .filter(|v| (v.session, v.interaction) == owner && v.shell_menu.is_some()) else { return; };
                                view.interaction = view.interaction.wrapping_add(1);
                                this.dispatch_indexed(picked.clone(), None,
                                    Intent::Shell(IndexedFileAction::ShellMenu(entry.clone())), window, cx);
                                cx.stop_propagation();
                            }))
                    })))
            })
            .when_some(view.preview.as_ref().filter(|(hit,_)|hit.fresh()),|d,(_,preview)| {
                d.child(div().pt_2().child(preview.draw()))
            });
        let panel = modal_panel("global-filename-search", geometry::INDEX_WIDTH)
            .child(dialog_header("Filename index"))
            .child(query)
            .child(body);
        Some(modal_scrim(false).child(panel).into_any_element())
    }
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

#[derive(Clone)]
enum Intent {
    Reveal,
    Shell(IndexedFileAction),
    Edit(IndexedEdit),
    Place(IndexedPlacement),
}

enum Reply {
    Preview(Document),
    Reveal(fyler_core::editor::IndexedLocation),
}

#[cfg(test)]
#[test]
fn index_notice_list_removes_only_identical_messages() {
    assert_eq!(
        index_notices(
            "Checking access",
            "Checking access",
            Some("Storage unavailable"),
            "Ctrl+R: retry indexing"
        ),
        [
            "Checking access",
            "Storage unavailable",
            "Ctrl+R: retry indexing"
        ]
    );
    assert!(index_notices("", "", None, "").is_empty());
}
