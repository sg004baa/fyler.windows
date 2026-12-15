use fyler_core::{
    EditorEvent, PaneId,
    shell_menu::{ShellMenuEntry, ShellSelection},
};
use fyler_gui::app::{GuiAction, TreeContextItem};
use gpui::{AnyElement, Context, Pixels, Point, anchored, div, prelude::*, px, rgb};

use super::super::WorkspaceWindow;

const MENU_WIDTH: f32 = 260.0;

#[derive(Clone)]
enum MenuAction {
    Context(TreeContextItem),
    Editor(EditorEvent),
    Shell(usize),
}

struct OpenMenu {
    pane_id: PaneId,
    request: u64,
    selection: ShellSelection,
    changedtick: u64,
    line: usize,
    point: Point<Pixels>,
    entries: Option<Vec<ShellMenuEntry>>,
}

#[derive(Default)]
pub(super) struct ShellUi {
    next_request: u64,
    open: Option<OpenMenu>,
}

impl ShellUi {
    pub(super) fn open(
        &mut self,
        pane_id: PaneId,
        selection: ShellSelection,
        changedtick: u64,
        line: usize,
        point: Point<Pixels>,
    ) -> GuiAction {
        self.next_request = self.next_request.wrapping_add(1);
        if self.next_request == 0 {
            self.next_request = 1;
        }
        let request = self.next_request;
        self.open = Some(OpenMenu {
            pane_id,
            request,
            selection,
            changedtick,
            line,
            point,
            entries: None,
        });
        GuiAction::TreeShellQuery {
            pane_id,
            selection,
            request,
        }
    }

    pub(super) fn receive(&mut self, pane_id: PaneId, request: u64, entries: Vec<ShellMenuEntry>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        if open.pane_id != pane_id || open.request != request {
            return;
        }
        open.entries = Some(entries);
    }

    pub(super) fn close(&mut self) {
        self.open = None;
    }

    pub(super) fn render(&self, cx: &mut Context<WorkspaceWindow>) -> Option<AnyElement> {
        let open = self.open.as_ref()?;
        let identity = MenuIdentity {
            pane_id: open.pane_id,
            request: open.request,
            selection: open.selection,
            changedtick: open.changedtick,
            line: open.line,
        };
        let mut panel = div()
            .id(("shell-menu", identity.request))
            .occlude()
            .w(px(MENU_WIDTH))
            .max_h(px(560.))
            .overflow_y_scroll()
            .py_1()
            .rounded_md()
            .bg(rgb(0x18242e))
            .text_color(rgb(0xe8eff5))
            .border_1()
            .border_color(rgb(0x405365));

        let local = local_items(identity.selection, identity.changedtick);
        let no_local_items = local.is_empty();
        for (index, item) in local.into_iter().enumerate() {
            panel = panel.child(menu_button(
                index,
                item.label.to_owned(),
                true,
                item.action,
                identity,
                cx,
            ));
        }
        if let Some(entries) = &open.entries {
            for (entry_index, entry) in entries.iter().enumerate() {
                if is_local_standard_verb(&entry.verb, identity.selection) {
                    continue;
                }
                panel = panel.child(menu_button(
                    1000 + entry_index,
                    entry.label.clone(),
                    entry.enabled,
                    MenuAction::Shell(entry_index),
                    identity,
                    cx,
                ));
            }
            if entries.is_empty() && no_local_items {
                panel = panel.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_color(rgb(0x9aaab7))
                        .child("No actions available"),
                );
            }
        } else {
            panel = panel.child(
                div()
                    .px_3()
                    .py_2()
                    .text_color(rgb(0x9aaab7))
                    .child("Shell actions unavailable; reopen the menu to retry."),
            );
        }

        Some(
            anchored()
                .position(open.point)
                .snap_to_window_with_margin(px(4.))
                .child(panel)
                .into_any_element(),
        )
    }
}

struct LocalItem {
    label: &'static str,
    action: MenuAction,
}

#[derive(Clone, Copy)]
struct MenuIdentity {
    pane_id: PaneId,
    request: u64,
    selection: ShellSelection,
    changedtick: u64,
    line: usize,
}

fn local_items(selection: ShellSelection, changedtick: u64) -> Vec<LocalItem> {
    let mut items = Vec::new();
    match selection {
        ShellSelection::Rows { first, last } => {
            items.push(LocalItem {
                label: "Open",
                action: MenuAction::Context(TreeContextItem::Open),
            });
            if first == last {
                items.push(LocalItem {
                    label: "Preview…",
                    action: MenuAction::Editor(EditorEvent::Preview {
                        popup: true,
                        line: Some(first),
                    }),
                });
                items.push(LocalItem {
                    label: "Open With…",
                    action: MenuAction::Editor(EditorEvent::OpenWith { line: first }),
                });
            }
            items.push(LocalItem {
                label: "Delete…",
                action: MenuAction::Editor(EditorEvent::ShellDeleteRequested {
                    first,
                    last,
                    changedtick,
                }),
            });
            items.push(LocalItem {
                label: "Properties",
                action: MenuAction::Editor(EditorEvent::Properties { first, last }),
            });
            #[cfg(windows)]
            items.push(LocalItem {
                label: "Compress to ZIP",
                action: MenuAction::Editor(EditorEvent::CompressArchive {
                    lines: (first..=last).collect(),
                    destination: None,
                }),
            });
            items.push(LocalItem {
                label: "Copy path",
                action: MenuAction::Context(TreeContextItem::CopyPath),
            });
            items.push(LocalItem {
                label: "Open terminal here",
                action: MenuAction::Context(TreeContextItem::OpenTerminal),
            });
            items.push(LocalItem {
                label: "Refresh",
                action: MenuAction::Editor(EditorEvent::RefreshRequested),
            });
        }
        ShellSelection::Background => {
            items.push(LocalItem {
                label: "Properties",
                action: MenuAction::Editor(EditorEvent::RootProperties),
            });
            items.push(LocalItem {
                label: "Paste",
                action: MenuAction::Editor(EditorEvent::ClipboardPasteIntoRootRequested),
            });
            items.push(LocalItem {
                label: "Refresh",
                action: MenuAction::Editor(EditorEvent::RefreshRequested),
            });
        }
    }
    items
}

fn is_local_standard_verb(verb: &str, selection: ShellSelection) -> bool {
    let verb = verb.trim().to_ascii_lowercase();
    verb == "properties"
        || verb == "delete"
        || (matches!(selection, ShellSelection::Rows { first, last } if first == last)
            && matches!(verb.as_str(), "openas" | "open-with" | "openwith"))
        || (matches!(selection, ShellSelection::Background) && verb == "paste")
}

fn menu_button(
    id: usize,
    label: String,
    enabled: bool,
    action: MenuAction,
    identity: MenuIdentity,
    cx: &mut Context<WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    let button = div()
        .id(("shell-menu-item", id))
        .w_full()
        .px_3()
        .py_1()
        .text_color(rgb(if enabled { 0xe8eff5 } else { 0x71808b }))
        .child(label);
    if !enabled {
        return button;
    }
    button
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x39586f)))
        .on_click(cx.listener(move |window, _, _, cx| {
            let action = match action.clone() {
                MenuAction::Context(item) => GuiAction::TreeContextAction {
                    pane_id: identity.pane_id,
                    line: identity.line,
                    item,
                },
                MenuAction::Editor(event) => {
                    let row_action = matches!(
                        event,
                        EditorEvent::Properties { .. }
                            | EditorEvent::OpenWith { .. }
                            | EditorEvent::Preview { .. }
                            | EditorEvent::ShellDeleteRequested { .. }
                    );
                    if row_action
                        && !window
                            .workspace
                            .shell_selection_is_current(identity.pane_id, identity.changedtick)
                    {
                        window.workspace.close_context();
                        cx.notify();
                        return;
                    }
                    GuiAction::Editor {
                        pane_id: identity.pane_id,
                        event,
                    }
                }
                MenuAction::Shell(index) => GuiAction::TreeShellInvoke {
                    pane_id: identity.pane_id,
                    selection: identity.selection,
                    request: identity.request,
                    index,
                },
            };
            window.workspace.close_context();
            window.send(action);
            cx.notify();
        }))
}
