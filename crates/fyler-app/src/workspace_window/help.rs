//! GPUI Help content on the same modal primitives as file confirmation.
use std::sync::atomic::{AtomicU64, Ordering};

use fyler_core::keymap::HelpEntry;
use gpui::{
    AnyElement, Context, FocusHandle, Keystroke, ScrollHandle, canvas, div, point, prelude::*, px,
    relative, rgb,
};

use super::{WorkspaceWindow, components as ui};
use crate::{
    help_model::Search,
    ime::{Composition, Target},
};

const ROW_STEP: f32 = 29.;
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
        focus: Option<FocusHandle>,
        ime: &Composition,
        cx: &mut Context<WorkspaceWindow>,
    ) -> AnyElement {
        let close =
            |id: &'static str, label: &'static str, style, cx: &mut Context<WorkspaceWindow>| {
                ui::button(id, label, style, false).on_click(cx.listener(|this, _, _, cx| {
                    if this.dialogs.close_help() {
                        this.workspace.ime.interrupt();
                        cx.notify();
                        cx.stop_propagation();
                    }
                }))
            };
        let heading = ui::dialog_header("Keyboard shortcuts").child(close(
            "help-close-icon",
            "×",
            ui::ButtonKind::Icon,
            cx,
        ));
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
                .w(px(2.))
                .h(px(20.)),
            )
        });
        let hint = if session.is_some() {
            "Enter keep filter · Esc cancel search · Ctrl+V paste"
        } else {
            "j/k or wheel scroll · / search · Esc close"
        };
        let filter = (!query.is_empty() || session.is_some()).then(|| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .px_5()
                .pb_2()
                .child(ui::status_text(
                    ui::Tone::Accent,
                    if session.is_some() { "/" } else { "Filter:" },
                ))
                .child(
                    div()
                        .min_w_0()
                        .max_w(relative(0.76))
                        .truncate()
                        .child(query.to_owned()),
                )
                .when(
                    session.is_some_and(|id| ime.owns(Target::Help(id))),
                    |row| {
                        row.child(
                            div()
                                .bg(rgb(0xb8dfff))
                                .text_color(rgb(0x18121e))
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
            .track_scroll(&self.scroll)
            .when(results.peek().is_none(), |body| {
                body.child(ui::status_text(ui::Tone::Muted, "No matching shortcuts"))
            })
            .children(results.map(|entry| {
                div()
                    .flex()
                    .min_w_0()
                    .gap_3()
                    .py_1()
                    .child(
                        div()
                            .w(relative(0.5))
                            .min_w_0()
                            .text_color(rgb(ui::Tone::Info.color()))
                            .child(entry.command.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(entry.description.clone()))
            }));
        ui::modal_scrim(false)
            .child(
                ui::modal_panel("workspace-help", 680.)
                    .child(heading)
                    .children(filter)
                    .child(body)
                    .child(
                        ui::dialog_footer()
                            .child(ui::status_text(ui::Tone::Muted, hint).flex_1())
                            .child(close("help-close", "Close", ui::ButtonKind::Primary, cx)),
                    ),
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
