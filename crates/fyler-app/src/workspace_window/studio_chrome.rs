//! Index toolbar and terminal footer. The command surface renders Neovim's
//! line and registers the pane's existing input handler; it is not an input.
use fyler_core::{
    EditorEvent,
    editor::{CmdlineState, Mode, TrailTarget},
};
use fyler_gui::{app::GuiAction, modeline::StatusContext};
use gpui::{
    AnyElement, Bounds, Context, FocusHandle, SharedString, TextAlign, TextRun, Window, canvas,
    div, fill, font, point, prelude::*, px, relative, rgb, size,
};

use crate::{
    grid_font::GridFont,
    workspace_palette::Palette,
    workspace_studio::{
        trail_child_is_current, trail_destination,
        view::{CommandLine, Trail, TrailChildren, TrailVisibility},
    },
};

use super::{super::WorkspaceWindow, Pane, Workspace};

impl Workspace {
    pub(super) fn studio_toolbar(
        &self,
        chrome: Palette,
        trail_visibility: TrailVisibility,
        cx: &mut Context<WorkspaceWindow>,
    ) -> AnyElement {
        let path = self
            .active
            .and_then(|id| self.panes.get(&id))
            .map(|pane| pane.root.display().to_string())
            .unwrap_or_default();
        let trail_label = match trail_visibility {
            TrailVisibility::Off => "Trail off",
            TrailVisibility::On => "Trail on",
            TrailVisibility::Paused => "Trail paused · narrow view",
        };
        div()
            .flex()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap_3()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(rgb(chrome.border))
            .bg(rgb(chrome.header))
            .text_size(px(13.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.))
                    .text_color(rgb(chrome.chrome_text(false)))
                    .child("WORKSPACE"),
            )
            .child(div().min_w_0().flex_1().truncate().child(path))
            .child(
                div()
                    .id("studio-trail-toggle")
                    .max_w(relative(0.58))
                    .flex_none()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(chrome.border))
                    .bg(rgb(if self.trail.enabled {
                        chrome.tab
                    } else {
                        chrome.header
                    }))
                    .text_color(rgb(if self.trail.enabled {
                        chrome.tab_text()
                    } else {
                        chrome.chrome_text(true)
                    }))
                    .cursor_pointer()
                    .truncate()
                    .child(trail_label)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.has_modal() {
                            this.workspace.trail.toggle();
                            this.workspace.close_context();
                            cx.notify();
                        }
                        cx.stop_propagation();
                    })),
            )
            .into_any_element()
    }

    fn trail_available(&self, pane: &Pane) -> bool {
        !pane.offline && !self.ime.composing() && pane.command.is_none() && {
            let snapshot = pane.engine.snapshot();
            !snapshot.dirty && snapshot.mode == Mode::Normal
        }
    }

    pub(super) fn studio_trail(
        &self,
        chrome: Palette,
        cx: &mut Context<WorkspaceWindow>,
    ) -> Option<AnyElement> {
        let id = self.active?;
        let pane = self.panes.get(&id)?;
        let from = pane.root.clone();
        let Trail {
            mut rows,
            shortened,
        } = Trail::for_root(&from);
        let current = rows.pop()?;
        let available = self.trail_available(pane);
        let snapshot = pane.engine.snapshot();
        let link = |key: (&'static str, usize), label, indent: usize, target: TrailTarget| {
            let actionable = available
                && match &target {
                    TrailTarget::Ancestor(path) => trail_destination(&from, &from, path).is_some(),
                    TrailTarget::Child { .. } => true,
                };
            let from = from.clone();
            div()
                .id(key)
                .pl(px(8. + 8. * indent as f32))
                .pr_2()
                .py_1()
                .truncate()
                .text_color(rgb(chrome.chrome_text(actionable)))
                .child(label)
                .when(actionable, |item| {
                    item.cursor_pointer()
                        .hover(|item| item.bg(rgb(chrome.tab)).text_color(rgb(chrome.tab_text())))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let allowed = this.workspace.trail.enabled
                                && !this.has_modal()
                                && this.workspace.active == Some(id)
                                && this.workspace.panes.get(&id).is_some_and(|pane| {
                                    this.workspace.trail_available(pane)
                                        && pane.root == from
                                        && match &target {
                                            TrailTarget::Ancestor(path) => {
                                                trail_destination(&pane.root, &from, path).is_some()
                                            }
                                            &TrailTarget::Child {
                                                line,
                                                entry,
                                                changedtick,
                                            } => {
                                                pane.infos
                                                    .get(&entry)
                                                    .is_some_and(|info| !info.is_placeholder)
                                                    && trail_child_is_current(
                                                        &pane.engine.snapshot(),
                                                        line,
                                                        entry,
                                                        changedtick,
                                                    )
                                                    .is_some()
                                            }
                                        }
                                });
                            if allowed {
                                this.send(GuiAction::Editor {
                                    pane_id: id,
                                    event: EditorEvent::NavigateTrail {
                                        from: from.clone(),
                                        target: target.clone(),
                                    },
                                });
                            }
                            cx.stop_propagation();
                        }))
                })
        };
        let mut ancestors = div()
            .id("studio-trail-ancestors")
            .min_h_0()
            .max_h(relative(0.5))
            .overflow_y_scroll()
            .when(shortened, |panel| {
                panel.child(div().px_2().child("… earlier folders"))
            });
        for (i, row) in rows.into_iter().enumerate() {
            ancestors = ancestors.child(link(
                ("studio-trail-ancestor", i),
                row.label,
                row.indent,
                TrailTarget::Ancestor(row.path),
            ));
        }
        let children = if !pane.offline {
            let TrailChildren { rows, shortened } =
                TrailChildren::for_listing(&snapshot, &pane.infos);
            let child_indent = current.indent + 1;
            let mut panel = div()
                .id("studio-trail-children")
                .min_h_0()
                .flex_1()
                .overflow_y_scroll();
            for (i, (label, target)) in rows.into_iter().enumerate() {
                panel = panel.child(link(("studio-trail-child", i), label, child_indent, target));
            }
            Some(panel.when(shortened, |panel| {
                panel.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_color(rgb(chrome.chrome_text(false)))
                        .child("More in Index"),
                )
            }))
        } else {
            None
        };
        Some(
            div()
                .w(px(176.))
                .max_w(relative(0.22))
                .h_full()
                .min_h_0()
                .flex_none()
                .flex()
                .flex_col()
                .overflow_hidden()
                .border_r_1()
                .border_color(rgb(chrome.border))
                .bg(rgb(chrome.header))
                .text_size(px(13.))
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(rgb(chrome.chrome_text(false)))
                        .child("TRAIL"),
                )
                .child(ancestors)
                .child(
                    div()
                        .flex_none()
                        .pl(px(8. + 8. * current.indent as f32))
                        .pr_2()
                        .py_1()
                        .bg(rgb(chrome.tab))
                        .text_color(rgb(chrome.tab_text()))
                        .truncate()
                        .child(current.label),
                )
                .children(children)
                .when(!available && pane.command.is_none(), |trail| {
                    trail.child(
                        div()
                            .px_2()
                            .py_1()
                            .flex_none()
                            .truncate()
                            .text_color(rgb(chrome.chrome_text(false)))
                            .child(if pane.offline {
                                "Offline"
                            } else if snapshot.dirty {
                                "Save edits to navigate"
                            } else {
                                "Finish input to navigate"
                            }),
                    )
                })
                .into_any_element(),
        )
    }

    pub(in crate::workspace_window) fn render_terminal(
        &self,
        window: &Window,
        input_allowed: bool,
        cx: &mut Context<WorkspaceWindow>,
    ) -> Option<AnyElement> {
        let id = self.active?;
        let pane = self.panes.get(&id)?;
        let snapshot = pane.engine.snapshot();
        let chrome = self.chrome_palette();
        let focused = input_allowed && window.is_window_active() && pane.focus.is_focused(window);
        let (mode_fg, mode_bg) = chrome.terminal_mode(focused);
        let mode = StatusContext::mode_label(&snapshot.mode).to_owned();
        let message = pane
            .message
            .clone()
            .or_else(|| snapshot.dirty.then(|| "Modified".to_owned()));
        let message_visible = pane.command.is_none() && message.is_some();
        let hints = focused
            && snapshot.mode == Mode::Normal
            && pane.command.is_none()
            && !message_visible
            && !self.terminal_hints.is_empty();
        let mut footer = div()
            .id("studio-terminal")
            .flex()
            .flex_none()
            .min_w_0()
            .px_3()
            .py_1()
            .gap_3()
            .items_center()
            .overflow_hidden()
            .border_t_1()
            .border_color(rgb(chrome.border))
            .bg(rgb(chrome.header))
            .text_color(rgb(chrome.chrome_text(true)))
            .font_family(self.font.family.clone())
            .text_size(px(13.))
            .child(
                div()
                    .max_w(relative(0.36))
                    .flex_none()
                    .truncate()
                    .px_2()
                    .py_1()
                    .bg(rgb(mode_bg))
                    .text_color(rgb(mode_fg))
                    .child(mode),
            );
        footer = if let Some(command) = &pane.command {
            let marked = if focused && self.ime.owns(id) {
                self.ime.marked.as_str()
            } else {
                ""
            };
            let focus = focused.then(|| pane.focus.clone());
            footer.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(command_surface(
                        command, marked, chrome, &self.font, focus, cx,
                    )),
            )
        } else {
            footer
                .child(div().flex_1().min_w_0().truncate().children(message))
                .when(hints, |bar| {
                    bar.child(
                        div()
                            .max_w(relative(0.64))
                            .flex_none()
                            .truncate()
                            .text_color(rgb(chrome.chrome_text(false)))
                            .child(self.terminal_hints.clone()),
                    )
                })
        };
        Some(footer.into_any_element())
    }
}

fn command_surface(
    command: &CmdlineState,
    marked: &str,
    palette: Palette,
    font_choice: &GridFont,
    focus: Option<FocusHandle>,
    cx: &mut Context<WorkspaceWindow>,
) -> AnyElement {
    let CommandLine {
        text,
        caret,
        preedit,
    } = CommandLine::from_neovim(command, marked);
    let input = cx.entity();
    let family = font_choice.family.clone();
    let cell_width = px(font_choice.cell_width);
    let fg = rgb(palette.chrome_text(true));
    let shape = move |run_font: &gpui::Font, len| TextRun {
        font: run_font.clone(),
        color: fg.into(),
        len,
        ..TextRun::default()
    };
    canvas(
        move |_, window, _| {
            let font = font(family);
            let runs = if preedit.is_empty() {
                vec![shape(&font, text.len())]
            } else {
                vec![
                    shape(&font, preedit.start),
                    TextRun {
                        color: rgb(0x000000).into(),
                        background_color: Some(rgb(0xb8dfff).into()),
                        ..shape(&font, preedit.len())
                    },
                    shape(&font, text.len() - preedit.end),
                ]
                .into_iter()
                .filter(|run| run.len != 0)
                .collect()
            };
            window
                .text_system()
                .shape_line(SharedString::from(text), px(15.), &runs, None)
        },
        move |bounds, line, window, cx| {
            if bounds.size.width <= px(0.) {
                return;
            }
            let caret_x = line.x_for_index(caret);
            let cushion = cell_width.min(bounds.size.width);
            let visible_x = (bounds.size.width - cushion).max(px(0.));
            let offset = (caret_x - visible_x).max(px(0.));
            let origin = point(bounds.origin.x - offset, bounds.origin.y);
            let _ = line.paint_background(
                origin,
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            let _ = line.paint(
                origin,
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            if let Some(focus) = focus {
                let at = point(origin.x + caret_x, origin.y);
                let input_bounds = Bounds::new(at, size(cushion, bounds.size.height));
                window.paint_quad(fill(
                    Bounds::new(at, size(px(2.), bounds.size.height)),
                    rgb(palette.focus),
                ));
                window.handle_input(
                    &focus,
                    gpui::ElementInputHandler::new(input_bounds, input),
                    cx,
                );
            }
        },
    )
    .w_full()
    .h(px(super::ROW_HEIGHT))
    .into_any_element()
}
