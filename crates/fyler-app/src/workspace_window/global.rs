//! Separate filename-index result view. It never replaces the local Picker.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use fyler_fsops::preview::Document;
use gpui::{AnyElement, Context, Keystroke, Window, div, prelude::*, px, rgb};

use super::WorkspaceWindow;
use crate::{
    global_index::{Control, Handle, Hit, Status},
    ime::Target,
};

pub(super) struct Global {
    handle: Handle,
    frame_scheduled: bool,
    view: Option<View>,
    serial: u64,
}
struct View {
    session: u64,
    interaction: u64,
    query: String,
    selected: usize,
    preview: Option<(Hit, super::preview::Snapshot)>,
    preview_work: Option<PreviewWork>,
    note: &'static str,
    enrollment: Option<(PathEdit, String)>,
}
struct PreviewWork(Arc<AtomicBool>);
impl Drop for PreviewWork {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
impl View {
    fn clear_preview(&mut self, window: &mut Window) {
        self.preview_work.take();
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
            frame_scheduled: false,
            view: None,
            serial: 0,
        }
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
    pub(super) fn maybe_start_global(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        if global.frame_scheduled || !window.is_window_active() || self.workspace.active().is_none()
        {
            return;
        }
        global.frame_scheduled = true;
        // The root window has rendered with an active pane. No discovery or
        // cache request is issued during window construction.
        cx.on_next_frame(window, |_, window, cx| {
            let weak = cx.entity().downgrade();
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(200))
                        .await;
                    let _ = cx.update(|window, cx| {
                        weak.update(cx, |this, _| {
                            if let Some(global) = this.global.as_mut() {
                                if window.is_window_active() && this.workspace.active().is_some() {
                                    global.handle.start_after_display();
                                } else {
                                    global.frame_scheduled = false;
                                }
                            }
                        })
                    });
                })
                .detach();
        });
    }

    pub(super) fn open_global(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        global.serial = global.serial.wrapping_add(1);
        let session = global.serial;
        global.view = Some(View {
            session,
            interaction: 0,
            query: String::new(),
            selected: 0,
            preview: None,
            preview_work: None,
            note: "",
            enrollment: None,
        });
        global.handle.query("");
        self.workspace.ime.interrupt();
        let entity = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(180))
                        .await;
                    let active = cx.update(|window, cx| {
                        entity.update(cx, |this, cx| {
                            if this.global.as_ref().and_then(Global::session) != Some(session) {
                                return false;
                            }
                            if let Some(view) = this.global.as_mut().and_then(|g| g.view.as_mut())
                                && view.preview.as_ref().is_some_and(|(hit, _)| !hit.fresh())
                            {
                                view.clear_preview(window);
                                view.note = "Preview expired or its scope changed";
                            }
                            cx.notify();
                            true
                        })
                    });
                    if !matches!(active, Ok(Ok(true))) {
                        break;
                    }
                }
            })
            .detach();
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
            if view.query.chars().count() + text.chars().count() > 300 {
                return;
            }
            view.query.extend(text.chars().filter(|c| !c.is_control()));
            view.selected = 0;
            view.clear_preview(window);
            view.note = "";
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
        view.interaction = view.interaction.wrapping_add(1);
        if code == "escape" {
            let in_preview = view.preview.is_some() || view.preview_work.is_some();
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
                self.dispatch_indexed(hit, Some(next), window, cx);
            }
        } else if key.modifiers.control {
            view.clear_preview(window);
            match code {
                "r" => global.handle.control(Control::Resume),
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
                "p" if view.enrollment.is_none() => self.global_result(true, window, cx),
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
                        view.selected = 0;
                        view.note = if entered {
                            ""
                        } else {
                            "Enter a literal drive folder or UNC share; another request may be pending"
                        };
                    } else {
                        self.global_result(false, window, cx);
                    }
                }
                "up" => view.selected = view.selected.saturating_sub(1),
                "down" => {
                    let snapshot = global.handle.snapshot();
                    let available = snapshot
                        .results
                        .iter()
                        .filter(|h| h.fresh() && snapshot.query == view.query)
                        .count();
                    view.selected = (view.selected + 1).min(available.saturating_sub(1));
                }
                "backspace" => {
                    if let Some((_, path)) = view.enrollment.as_mut() {
                        path.pop();
                        cx.notify();
                        return true;
                    }
                    view.query.pop();
                    view.selected = 0;
                    view.clear_preview(window);
                    view.note = "";
                    global.handle.query(&view.query);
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
    fn global_result(&mut self, preview: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut() else {
            return;
        };
        let snapshot = global.handle.snapshot();
        if snapshot.query != view.query {
            return;
        }
        let Some(hit) = snapshot
            .results
            .into_iter()
            .filter(|h| h.fresh())
            .nth(view.selected)
        else {
            return;
        };
        self.dispatch_indexed(hit, preview.then_some(1), window, cx);
    }
    fn dispatch_indexed(
        &mut self,
        mut hit: Hit,
        page: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(global) = self.global.as_mut() else {
            return;
        };
        let Some(view) = global.view.as_mut() else {
            return;
        };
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
                            let location = hit.reveal()?;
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
                                        event: fyler_core::EditorEvent::RevealIndexed(Box::new(
                                            target,
                                        )),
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
        let rows = if view.enrollment.is_none()
            && snapshot.query == view.query
            && !self.workspace.ime.composing()
        {
            snapshot
                .results
                .iter()
                .filter(|h| h.fresh())
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        let shown = self.workspace.ime.owns(Target::Global(view.session));
        let caret = self.workspace.input_focus().map(|focus| {
            let entity = cx.entity();
            div().relative().w(px(2.)).h(px(21.)).child(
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
                .w(px(2.))
                .h(px(21.)),
            )
        });
        let prompt = match &view.enrollment {
            Some((edit, path)) => format!("{}: {path} (Enter / Esc)", edit.label()),
            None => format!("Query: {}", view.query),
        };
        let panel=div().id("global-filename-search").occlude().w(px(720.)).max_h(px(640.))
            .overflow_y_scroll().p_5().rounded_lg().bg(rgb(0x18242e)).text_color(rgb(0xe8eff5))
            .border_1().border_color(rgb(0x405365))
            .child(div().text_xl().child("PC filename index"))
            .child(div().flex().items_center().child(prompt)
                .when(shown,|d|d.child(self.workspace.ime.marked.clone())).children(caret))
            .child(snapshot.status.label())
            .child(format!("Scopes ready: {}/{}",snapshot.roots_ready,snapshot.roots_total))
            .child("Enter: reveal · Ctrl+P: preview (PDF ←/→) · Ctrl+X: pause · Ctrl+D: disable · Ctrl+R: resume")
            .child("Default: fuzzy name · exact: · contains: · glob: · re: · path:")
            .child("Ctrl+L/U: register/remove scope · Ctrl+E: exclude · Ctrl+Shift+E: remove exclusion")
            .when(view.enrollment.as_ref().is_some_and(|(mode,_)|matches!(mode,PathEdit::Include)),|d|
                d.children(snapshot.exclusions.iter().map(|path|div().truncate().child(path.display().to_string()))))
            .child(view.note)
            .child(snapshot.action_note)
            .child(snapshot.query_note)
            .when(view.enrollment.is_none() && rows.is_empty() && !view.query.is_empty(),|d|d.child(
                if snapshot.status==Status::Available && snapshot.query==view.query &&
                    snapshot.query_note.is_empty() && snapshot.results.is_empty() && !shown {
                    "No verified candidates in the current pass"
                } else { "Waiting for verified candidates" }
            ))
            .children(rows.iter().skip(view.selected.saturating_sub(5)).take(12).enumerate().map(|(i,h)|{
                let selected=i+view.selected.saturating_sub(5)==view.selected;
                div().truncate().py_1().bg(rgb(if selected {0x345472}else{0x18242e})).child(h.display())
            }))
            .when_some(view.preview.as_ref().filter(|(hit,_)|hit.fresh()),|d,(_,preview)| {
                d.child(div().pt_2().child(preview.draw()))
            });
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::rgba(0x00000099))
                .child(panel)
                .into_any_element(),
        )
    }
}

enum Reply {
    Preview(Document),
    Reveal(fyler_core::editor::IndexedLocation),
}
