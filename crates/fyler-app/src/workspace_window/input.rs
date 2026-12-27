//! Windows IME bridge. GPUI supplies UTF-16 ranges and the painted local
//! caret bounds; its Windows platform converts these to physical coordinates.
use std::ops::Range;

use gpui::{Bounds, Context, EntityInputHandler, Pixels, UTF16Selection, Window};

use super::WorkspaceWindow;
use crate::ime::Target;

impl WorkspaceWindow {
    pub(super) fn input_target(&self, window: &Window) -> Option<Target> {
        if !window.is_window_active() {
            return None;
        }
        if let Some(session) = self
            .global
            .as_ref()
            .and_then(super::global::Global::session)
        {
            return self
                .workspace
                .input_focus()?
                .is_focused(window)
                .then_some(Target::Global(session));
        }
        if let Some((pane, session)) = self.dialogs.picker_session() {
            return (Some(pane) == self.workspace.active()
                && self.workspace.input_focus()?.is_focused(window))
            .then_some(Target::Picker(session));
        }
        if let Some(session) = self.dialogs.help_session() {
            return self
                .workspace
                .input_focus()?
                .is_focused(window)
                .then_some(Target::Help(session));
        }
        if self.blocks_workspace_action() || self.preview.focused {
            return None;
        }
        self.workspace.text_owner(window).map(Target::Pane)
    }
}

impl EntityInputHandler for WorkspaceWindow {
    fn accepts_text_input(&self, window: &mut Window, _: &mut Context<Self>) -> bool {
        self.input_target(window).is_some()
    }
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let utf16: Vec<_> = self.workspace.ime.marked.encode_utf16().collect();
        let range = range.start.min(utf16.len())..range.end.min(utf16.len());
        let text = String::from_utf16_lossy(utf16.get(range.clone())?);
        *actual = Some(range);
        Some(text)
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.accepts_text_input(window, cx).then(|| UTF16Selection {
            range: self.workspace.ime.selection.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.workspace
            .ime
            .composing()
            .then(|| 0..self.workspace.ime.marked.encode_utf16().count())
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.workspace.ime = Default::default();
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = self.input_target(window)
            && range.is_none_or(|r| {
                r.start <= r.end && r.end <= self.workspace.ime.marked.encode_utf16().count()
            })
        {
            if self.workspace.ime.commit(target, text) {
                match target {
                    Target::Global(session) => self.commit_global(session, text, window),
                    Target::Help(session) => self.dialogs.commit_help(session, text),
                    Target::Pane(pane) => self.workspace.commit_ime(pane, text),
                    Target::Picker(session) => {
                        if let Some(action) = self.dialogs.commit_picker(session, text) {
                            self.dialog_action(action, cx);
                        }
                    }
                }
            }
        } else {
            self.workspace.ime.interrupt();
        }
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(target) = self.input_target(window) {
            self.workspace.ime.update(target, text, selected);
        } else {
            self.workspace.ime.interrupt();
        }
        cx.notify();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(
        &mut self,
        _: gpui::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
