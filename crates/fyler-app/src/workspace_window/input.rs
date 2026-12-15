//! Windows IME bridge. GPUI supplies UTF-16 ranges and the painted local
//! caret bounds; its Windows platform converts these to physical coordinates.
use std::ops::Range;

use gpui::{Bounds, Context, EntityInputHandler, Pixels, UTF16Selection, Window};

use super::WorkspaceWindow;

impl EntityInputHandler for WorkspaceWindow {
    fn accepts_text_input(&self, window: &mut Window, _: &mut Context<Self>) -> bool {
        !self.has_modal() && !self.preview.focused && self.workspace.text_owner(window).is_some()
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
        if self.has_modal()
            || self.preview.focused
            || range.is_some_and(|r| r.end > self.workspace.ime.marked.encode_utf16().count())
        {
            self.workspace.ime.interrupt();
        } else if let Some(pane) = self.workspace.text_owner(window) {
            if self.workspace.ime.commit(pane, text) {
                self.workspace.commit_ime(pane, text);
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
        if !self.has_modal()
            && !self.preview.focused
            && let Some(pane) = self.workspace.text_owner(window)
        {
            self.workspace.ime.update(pane, text, selected);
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
