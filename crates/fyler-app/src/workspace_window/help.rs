//! GPUI Help content on the same modal primitives as file confirmation.
use crate::design_tokens::{color, geometry, typography};
use std::sync::atomic::{AtomicU64, Ordering};

use fyler_core::keymap::HelpEntry;
use gpui::{
    AnyElement, Context, FocusHandle, Keystroke, ScrollHandle, canvas, div, point, prelude::*, px,
    relative, rgb,
};

use super::{WorkspaceWindow, components as ui};
use crate::{
    help_model::{PANEL_MARGIN, Search, panel_height},
    ime::{Composition, Target},
};

const ROW_STEP: f32 = geometry::HELP_ROW_STEP;
static NEXT_SEARCH: AtomicU64 = AtomicU64::new(1);

pub(super) struct Help {
    entries: Vec<HelpEntry>,
    search: Search,
    scroll: ScrollHandle,
}

impl Help {
    pub(super) fn new(mut entries: Vec<HelpEntry>) -> Self {
        // These host shortcuts/Ex commands are not resolved Neovim maps.
        // Keep the configured mappings in the list as well.
        let host_commands = [
            ("Ctrl+Tab", "Next tab"),
            ("Ctrl+Shift+Tab", "Previous tab"),
            ("Ctrl+W", "Close the current tab"),
            ("Preview: j/k", "Next / previous file"),
            ("Preview: arrows / +/- / r", "Pan / zoom / rotate"),
            ("Preview: n/p / # Enter", "PDF next / previous / jump"),
            (
                "Find file: Enter / Ctrl+Enter",
                "Reveal / directly open a match",
            ),
            ("Find file: Ctrl+P/N", "Previous / next search"),
            ("Find file: workspace:", "Search open pane roots"),
            ("Feedback: Tab / Ctrl+Enter", "Change type / send"),
            ("Recycle Bin: ? / F1", "Show Recycle Bin shortcuts"),
            ("Index: ? / F1", "Show index shortcuts"),
            (
                ":FylerPaneSplit / :FylerPaneVSplit",
                "Split into panes (horizontal / vertical)",
            ),
            (":FylerPaneClose", "Close the current pane"),
            (":FylerPaneNext / :FylerPanePrevious", "Focus another pane"),
            (
                ":FylerPaneLeft / :FylerPaneRight",
                "Focus the pane to the left / right",
            ),
            (
                ":FylerPaneUp / :FylerPaneDown",
                "Focus the pane above / below",
            ),
        ];
        for (key, description) in host_commands.into_iter().rev() {
            entries.insert(
                0,
                HelpEntry {
                    command: key.into(),
                    description: description.into(),
                },
            );
        }
        Self {
            entries,
            search: Search::default(),
            scroll: ScrollHandle::new(),
        }
    }

    pub(super) fn session(&self) -> Option<u64> {
        self.search.session()
    }

    pub(super) fn commit(&mut self, session: u64, text: &str) {
        if self.search.append(session, text) {
            self.reset_scroll();
        }
    }

    fn reset_scroll(&self) {
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    /// Returns true only when the modal itself should close.
    pub(super) fn key(&mut self, stroke: &Keystroke, paste: Option<&str>) -> bool {
        let key = stroke.key.as_str();
        let plain =
            !stroke.modifiers.control && !stroke.modifiers.alt && !stroke.modifiers.platform;
        if let Some(session) = self.search.session() {
            if let Some(text) = paste {
                self.commit(session, text);
            } else if stroke.modifiers.control
                && stroke.modifiers.number_of_modifiers() == 1
                && key == "u"
            {
                if self.search.clear() {
                    self.reset_scroll();
                }
            } else if plain {
                match key {
                    "escape" => {
                        self.search.finish(false);
                        self.reset_scroll();
                    }
                    "enter" => self.search.finish(true),
                    "backspace" => {
                        if self.search.backspace() {
                            self.reset_scroll();
                        }
                    }
                    _ => {
                        if let Some(text) = stroke.key_char.as_deref() {
                            self.commit(session, text);
                        }
                    }
                }
            }
            return false;
        }

        if !plain {
            return false;
        }
        if stroke
            .key_char
            .as_deref()
            .map_or(key == "/" && !stroke.modifiers.shift, |text| text == "/")
        {
            self.search
                .start(NEXT_SEARCH.fetch_add(1, Ordering::Relaxed));
            self.reset_scroll();
            return false;
        }
        match key {
            "escape" | "enter" => return true,
            "j" | "down" => self.step(ROW_STEP),
            "k" | "up" => self.step(-ROW_STEP),
            "pageup" => self.step(-self.scroll.bounds().size.height.as_f32()),
            "pagedown" => self.step(self.scroll.bounds().size.height.as_f32()),
            "home" => self.reset_scroll(),
            "end" => self.scroll.scroll_to_bottom(),
            _ => {}
        }
        false
    }

    fn step(&self, delta: f32) {
        let y = (self.scroll.offset().y - px(delta))
            .max(-self.scroll.max_offset().y)
            .min(px(0.));
        self.scroll.set_offset(point(px(0.), y));
    }

    pub(super) fn render(
        &self,
        viewport_height: f32,
        focus: Option<FocusHandle>,
        ime: &Composition,
        cx: &mut Context<WorkspaceWindow>,
    ) -> AnyElement {
        let query = self.search.query();
        let session = self.search.session();
        let caret = session.and_then(|session| {
            let focus = focus?;
            let input = cx.entity();
            let color = if ime.owns(Target::Help(session)) {
                ui::Tone::Muted.color()
            } else {
                ui::Tone::Accent.color()
            };
            Some(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        window.handle_input(
                            &focus,
                            gpui::ElementInputHandler::new(bounds, input),
                            cx,
                        );
                        window.paint_quad(gpui::fill(bounds, rgb(color)));
                    },
                )
                .flex_none()
                .w(px(geometry::RAIL_WIDTH))
                .h(px(geometry::HELP_CARET_HEIGHT)),
            )
        });
        let filter = (!query.is_empty() || session.is_some()).then(|| {
            ui::search_query_line()
                .px_4()
                .pt_4()
                .pb_2()
                .child(
                    div()
                        .min_w_0()
                        .max_w(relative(geometry::HELP_QUERY_MAX_FRACTION))
                        .truncate()
                        .child(crate::workspace_studio::view::search_prompt(query)),
                )
                .when(
                    session.is_some_and(|id| ime.owns(Target::Help(id))),
                    |row| {
                        row.child(
                            div()
                                .bg(rgb(color::IME_BACKGROUND))
                                .text_color(rgb(color::HELP_IME_TEXT))
                                .truncate()
                                .child(ime.marked.clone()),
                        )
                    },
                )
                .children(caret)
        });
        let needle = query.to_lowercase();
        let mut results = self
            .entries
            .iter()
            .filter(|entry| Search::matches(entry, &needle))
            .peekable();
        let body = ui::dialog_body_for("help-shortcuts")
            .flex_1()
            .track_scroll(&self.scroll)
            .when(results.peek().is_none(), |body| {
                body.child(ui::status_text(ui::Tone::Muted, "No matching shortcuts"))
            })
            .children(results.map(|entry| {
                div()
                    .flex()
                    .min_w_0()
                    .gap_3()
                    .min_h(px(ROW_STEP))
                    .py_1()
                    .child(
                        div()
                            .w(relative(geometry::HELP_KEY_COLUMN_FRACTION))
                            .min_w_0()
                            .font_family(typography::MONO_FALLBACK)
                            .text_size(px(typography::COMPACT_BODY))
                            .child(entry.command.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(rgb(ui::Tone::Muted.color()))
                            .child(entry.description.clone()),
                    )
            }));
        let height = px(panel_height(viewport_height));
        ui::modal_scrim(false)
            // The integrated titlebar is drawn above client overlays. Centre
            // Help below it, not in the full window behind the caption.
            .top(px(crate::titlebar_layout::HEIGHT))
            .py(px(PANEL_MARGIN))
            .child(
                ui::modal_panel("workspace-help", geometry::DIALOG_WIDTH)
                    .h(height)
                    .max_h(height)
                    .overflow_hidden()
                    .children(filter)
                    .child(body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_key_does_not_type_jk_until_slash_then_escape_unwinds_before_close() {
        let mut help = Help::new(Vec::new());
        let slash = Keystroke::parse("/").unwrap();
        let escape = Keystroke::parse("escape").unwrap();
        let enter = Keystroke::parse("enter").unwrap();
        let mut j = Keystroke::parse("j").unwrap();
        j.key_char = Some("j".into());
        let mut k = Keystroke::parse("k").unwrap();
        k.key_char = Some("k".into());

        assert!(!help.key(&j, None));
        assert!(!help.key(&k, None));
        assert_eq!(help.search.query(), "");
        assert!(!help.key(&slash, None));
        let first = help.session().unwrap();
        assert!(!help.key(&j, None));
        assert!(!help.key(&k, None));
        assert_eq!(help.search.query(), "jk");
        assert!(!help.key(&escape, None));
        assert!(help.session().is_none());
        assert_eq!(help.search.query(), "");

        assert!(!help.key(&slash, None));
        let second = help.session().unwrap();
        assert_ne!(first, second);
        help.commit(first, "stale");
        help.commit(second, "資料");
        assert_eq!(help.search.query(), "資料");
        assert!(!help.key(&enter, None));
        assert!(help.session().is_none());
        assert_eq!(help.search.query(), "資料");
        assert!(help.key(&escape, None));
    }
}
