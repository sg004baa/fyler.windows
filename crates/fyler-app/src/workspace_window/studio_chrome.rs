//! Index toolbar and terminal footer. The command surface renders Neovim's
//! line and registers the pane's existing input handler; it is not an input.
use super::super::components::workspace as ui;
use fyler_core::{
    EditorEvent, PaneId,
    editor::{AnchorLocation, CmdlineState, Mode, TrailTarget},
    options::StatusItem,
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
        trail_destination,
        view::{CommandLine, Trail},
    },
};

use super::{super::WorkspaceWindow, Pane, Workspace};

fn anchor_label(location: AnchorLocation) -> &'static str {
    if location != AnchorLocation::Profile {
        return location.label();
    }
    static USERNAME: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        std::env::var("USERNAME")
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
    });
    USERNAME.as_deref().unwrap_or_else(|| location.label())
}

struct AnchorTooltip(&'static str);

impl gpui::Render for AnchorTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded(px(4.))
            .bg(rgb(0x252429))
            .text_color(rgb(0xf0edf3))
            .text_size(px(12.))
            .child(self.0)
    }
}

impl Workspace {
    pub(super) fn render_anchor_toggle(
        &self,
        chrome: Palette,
        cx: &mut Context<WorkspaceWindow>,
    ) -> AnyElement {
        let label = if self.anchor_open {
            "Hide Anchor"
        } else {
            "Show Anchor"
        };
        ui::anchor_toggle(chrome, self.anchor_open)
            .tooltip(move |_, cx| cx.new(|_| AnchorTooltip(label)).into())
            .on_click(cx.listener(|this, _, window, cx| {
                Self::toggle_anchor(this, window, cx);
                cx.stop_propagation();
            }))
            .into_any_element()
    }

    pub(in crate::workspace_window) fn toggle_anchor(
        this: &mut WorkspaceWindow,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        if this.blocks_workspace_action() || this.workspace.ime.composing() {
            return;
        }
        let ws = &mut this.workspace;
        if !ws.anchor_open
            && !ws
                .active
                .and_then(|id| ws.panes.get(&id))
                .is_some_and(|pane| {
                    pane.command.is_none() && pane.engine.snapshot().mode == Mode::Normal
                })
        {
            return;
        }
        ws.anchor_open = !ws.anchor_open;
        ws.anchor_keys.clear();
        ws.close_context();
        if ws.anchor_open {
            this.preview.focused = false;
            window.focus(&ws.anchor_focus, cx);
        } else if ws.anchor_focus.is_focused(window)
            && let Some(focus) = ws.input_focus()
        {
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    pub(super) fn breadcrumbs(
        &self,
        id: PaneId,
        chrome: Palette,
        cx: &mut Context<WorkspaceWindow>,
    ) -> AnyElement {
        let mut bar = ui::breadcrumb_path().gap_1();
        let Some(pane) = self.panes.get(&id) else {
            return bar.into_any_element();
        };
        let from = pane.root.clone();
        let Trail {
            mut rows,
            shortened,
        } = Trail::for_root(&from);
        let Some(current) = rows.pop() else {
            return bar.into_any_element();
        };
        // Keep the nearest ancestors at depth. In a split, each separator
        // shrinks with its segment so narrow panes retain the current folder.
        let first = rows.len().saturating_sub(4);
        let available = self.trail_available(pane);
        if shortened || first > 0 {
            let ellipsis = div().flex_none().child("…");
            bar = bar.child(ui::compact_breadcrumb_segment(ellipsis, chrome));
        }
        for (index, row) in rows.into_iter().enumerate().skip(first) {
            let from = from.clone();
            let actionable = available && trail_destination(&from, &from, &row.path).is_some();
            let target = row.path;
            let crumb =
                ui::breadcrumb_ancestor(chrome, index, row.label).when(actionable, |crumb| {
                    crumb
                        .cursor_pointer()
                        .hover(|crumb| crumb.text_color(rgb(chrome.focus)))
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            let workspace = &this.workspace;
                            let visible =
                                workspace.active.zip(workspace.layout.as_ref()).is_some_and(
                                    |(active, layout)| layout.visible(active).contains(id),
                                );
                            let allowed = !event.is_right_click()
                                && !this.blocks_workspace_action()
                                && visible
                                && workspace.panes.get(&id).is_some_and(|pane| {
                                    workspace.trail_available(pane)
                                        && trail_destination(&pane.root, &from, &target).is_some()
                                });
                            if allowed {
                                // Deliver focus before navigation on the same channel.
                                // The runtime independently rechecks active pane, current
                                // root and unmodified buffer when it receives the action.
                                if workspace.active != Some(id) {
                                    this.send(GuiAction::RequestPaneFocus { pane_id: id });
                                }
                                this.send(GuiAction::Editor {
                                    pane_id: id,
                                    event: EditorEvent::NavigateTrail {
                                        from: from.clone(),
                                        target: TrailTarget::Ancestor(target.clone()),
                                    },
                                });
                            }
                            cx.stop_propagation();
                        }))
                });
            bar = bar.child(ui::compact_breadcrumb_segment(
                crumb.max_w(relative(1.0)),
                chrome,
            ));
        }
        bar.child(ui::breadcrumb_current(chrome, current.label).min_w(px(38.)))
            .into_any_element()
    }

    fn trail_available(&self, pane: &Pane) -> bool {
        !pane.offline && !self.ime.composing() && pane.command.is_none() && {
            let snapshot = pane.engine.snapshot();
            !snapshot.dirty && snapshot.mode == Mode::Normal
        }
    }

    fn visit_anchor(
        this: &mut WorkspaceWindow,
        location: AnchorLocation,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        let workspace = &this.workspace;
        let Some(id) = workspace.active else {
            return;
        };
        let Some(pane) = workspace.panes.get(&id) else {
            return;
        };
        if this.blocks_workspace_action()
            || !workspace.anchor_open
            || !workspace.trail_available(pane)
            || pane.filtered
        {
            return;
        }
        let from = pane.root.clone();
        // A location selection changes the active pane's root, not the
        // owner of keyboard input. This also focuses Anchor on a mouse click.
        window.focus(&workspace.anchor_focus, cx);
        this.send(GuiAction::Editor {
            pane_id: id,
            event: EditorEvent::NavigateAnchor { from, location },
        });
        cx.notify();
    }

    fn anchor_key(
        this: &mut WorkspaceWindow,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        if this.blocks_workspace_action() || this.workspace.ime.composing() {
            return;
        }
        let key = &event.keystroke;
        let nav = key.modifiers.number_of_modifiers() == 0;
        let ws = &mut this.workspace;
        let matched = match super::editor_key(key) {
            Some(fyler_core::EditorCommand::Key(input)) if !key.modifiers.platform => {
                ws.anchor_keys.push(
                    input,
                    &ws.options.anchor_bindings,
                    std::time::Instant::now(),
                )
            }
            _ => {
                ws.anchor_keys.clear();
                crate::anchor_keys::Match::None
            }
        };
        let last = AnchorLocation::ALL.len() - 1;
        let before = ws.anchor_selected;
        let scroll = ws.anchor_scroll.clone();
        match (matched, key.key.as_str(), nav) {
            (crate::anchor_keys::Match::Full, _, _) | (_, "escape", true) => {
                Self::toggle_anchor(this, window, cx);
            }
            (crate::anchor_keys::Match::Prefix, _, _) => {}
            (_, "j" | "down", true) => ws.anchor_selected = (ws.anchor_selected + 1).min(last),
            (_, "k" | "up", true) => ws.anchor_selected = ws.anchor_selected.saturating_sub(1),
            (_, "home", true) => ws.anchor_selected = 0,
            (_, "end", true) => ws.anchor_selected = last,
            (_, "enter", true) => {
                let location = AnchorLocation::ALL[ws.anchor_selected];
                Self::visit_anchor(this, location, window, cx);
            }
            _ => {}
        }
        if before != this.workspace.anchor_selected {
            scroll.scroll_to_item(this.workspace.anchor_selected);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn studio_anchor(
        &self,
        chrome: Palette,
        width: f32,
        window: &Window,
        cx: &mut Context<WorkspaceWindow>,
    ) -> AnyElement {
        let focused = self.anchor_focus.is_focused(window);
        let rows = AnchorLocation::ALL
            .into_iter()
            .enumerate()
            .map(|(i, location)| {
                let selected = i == self.anchor_selected;
                let stock = self.shell_icon(fyler_core::shell_menu::ShellIcon::Anchor(location));
                let icon = stock.or_else(|| {
                    self.shell_icon(fyler_core::shell_menu::ShellIcon::Folder { expanded: false })
                });
                ui::anchor_link(chrome, i, anchor_label(location), icon, selected, focused)
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if !event.is_right_click() && !this.blocks_workspace_action() {
                                this.workspace.anchor_selected = i;
                                this.workspace.anchor_keys.clear();
                                Self::visit_anchor(this, location, window, cx);
                            }
                            cx.stop_propagation();
                        }),
                    )
            })
            .collect::<Vec<_>>();
        ui::anchor_sidebar(chrome, width)
            .id("workspace-anchor")
            .track_focus(&self.anchor_focus)
            .on_key_down(cx.listener(Self::anchor_key))
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .text_size(px(11.))
                    .text_color(rgb(chrome.chrome_text(focused)))
                    .child("ANCHOR"),
            )
            .child(
                div()
                    .id("anchor-locations")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.anchor_scroll)
                    .children(rows),
            )
            .into_any_element()
    }

    pub(in crate::workspace_window) fn render_terminal(
        &self,
        window: &Window,
        input_allowed: bool,
        operation: Option<AnyElement>,
        cx: &mut Context<WorkspaceWindow>,
    ) -> Option<AnyElement> {
        let id = self.active?;
        let pane = self.panes.get(&id)?;
        let snapshot = pane.engine.snapshot();
        let chrome = self.chrome_palette();
        let focused = input_allowed && window.is_window_active() && pane.focus.is_focused(window);
        let mode_fg = chrome.canvas_text(focused);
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
            && operation.is_none()
            && !self.terminal_hints.is_empty();
        let mut footer = ui::terminal_strip(chrome, self.font.family.clone())
            .child(ui::terminal_mode(mode_fg, mode));
        footer =
            if let Some(command) = &pane.command {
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
                let status = self.compact_chrome().then(|| {
                    StatusContext::new(
                        &snapshot,
                        &pane.root,
                        pane.branch.as_deref(),
                        &Default::default(),
                    )
                });
                let branch = status
                    .as_ref()
                    .map(|status| status.cluster(&[StatusItem::Branch]));
                let position = status.map(|status| {
                    status.cluster(&[StatusItem::Line, StatusItem::Column, StatusItem::Percent])
                });
                let muted = rgb(chrome.chrome_text(false));
                footer
                    .child(div().flex_1().min_w_0().truncate().children(message).when(
                        hints,
                        |hint| {
                            hint.text_right()
                                .text_color(muted)
                                .child(self.terminal_hints.clone())
                        },
                    ))
                    .when_some(
                        branch.filter(|branch| !branch.is_empty() && !message_visible),
                        |bar, branch| {
                            bar.child(
                                div()
                                    .min_w_0()
                                    .max_w(relative(0.2))
                                    .truncate()
                                    .text_color(muted)
                                    .child(branch),
                            )
                        },
                    )
                    .when_some(position.filter(|_| operation.is_none()), |bar, position| {
                        bar.child(
                            div()
                                .flex_none()
                                .max_w(relative(if message_visible { 0.25 } else { 0.37 }))
                                .truncate()
                                .text_color(muted)
                                .child(position),
                        )
                    })
            };
        Some(footer.children(operation).into_any_element())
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
    .h(px(super::TEXT_HEIGHT))
    .into_any_element()
}
