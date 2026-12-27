use crate::context_menu_model::{MARGIN, ShellItems, WAIT_LIMIT, menu_size, shell_english_label};
use fyler_core::{
    EditorEvent, PaneId,
    shell_menu::{ShellMenuEntry, ShellSelection},
};
use fyler_gui::app::{GuiAction, TreeContextItem};
use gpui::{
    AnyElement, Context, Keystroke, Pixels, Point, ScrollHandle, Window, anchored, div, prelude::*,
    px, rgb,
};
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::{
    WorkspaceWindow,
    components::{self, Tone},
};

static NEXT_MENU: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
enum MenuAction {
    Context(TreeContextItem),
    Editor(EditorEvent),
    Shell(usize),
    More,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MenuIdentity {
    pane_id: PaneId,
    request: u64,
    selection: ShellSelection,
    changedtick: u64,
    line: usize,
}

struct OpenMenu {
    identity: MenuIdentity,
    point: Point<Pixels>,
    entries: ShellItems<Vec<ShellMenuEntry>>,
    expanded: bool,
    selected: Option<usize>,
    scroll: ScrollHandle,
}

#[derive(Default)]
pub(super) struct ShellUi {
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
    ) -> (u64, GuiAction) {
        let request = NEXT_MENU.fetch_add(1, Ordering::Relaxed);
        self.open = Some(OpenMenu {
            identity: MenuIdentity {
                pane_id,
                request,
                selection,
                changedtick,
                line,
            },
            point,
            entries: ShellItems::Pending,
            expanded: false,
            selected: None,
            scroll: ScrollHandle::new(),
        });
        (
            request,
            GuiAction::TreeShellQuery {
                pane_id,
                selection,
                request,
            },
        )
    }

    pub(super) fn schedule_fallback(
        pane: PaneId,
        request: u64,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        let view = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(WAIT_LIMIT).await;
                let _ = cx.update(|_, cx| {
                    view.update(cx, |this, cx| {
                        if this.workspace.shell_ui.receive(pane, request, None) {
                            cx.notify();
                        }
                    })
                });
            })
            .detach();
    }

    pub(super) fn receive(
        &mut self,
        pane_id: PaneId,
        request: u64,
        entries: Option<Vec<ShellMenuEntry>>,
    ) -> bool {
        self.open.as_mut().is_some_and(|menu| {
            menu.identity.pane_id == pane_id
                && menu.identity.request == request
                && menu.entries.finish(entries)
        })
    }

    pub(super) fn owner(&self) -> Option<PaneId> {
        self.open.as_ref().map(|menu| menu.identity.pane_id)
    }

    pub(super) fn close(&mut self) -> bool {
        self.open.take().is_some()
    }

    pub(super) fn pending(&self) -> Option<u64> {
        self.open
            .as_ref()
            .filter(|menu| matches!(menu.entries, ShellItems::Pending))
            .map(|menu| menu.identity.request)
    }

    pub(super) fn close_request(&mut self, request: u64) -> bool {
        self.open
            .as_ref()
            .is_some_and(|menu| menu.identity.request == request)
            && self.close()
    }

    pub(super) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub(super) fn handle_key(
        this: &mut WorkspaceWindow,
        key: &Keystroke,
        cx: &mut Context<WorkspaceWindow>,
    ) -> bool {
        let Some(menu) = this.workspace.shell_ui.open.as_mut() else {
            return false;
        };
        if key.key == "escape" && key.modifiers.number_of_modifiers() == 0 {
            this.workspace.close_context();
            cx.notify();
            return true;
        }
        if matches!(menu.entries, ShellItems::Pending) {
            this.workspace.close_context();
            cx.notify();
            return false;
        }
        if key.modifiers.number_of_modifiers() != 0 {
            this.workspace.close_context();
            cx.notify();
            return false;
        }
        let items = menu.items();
        match key.key.as_str() {
            "up" | "down" | "home" | "end" => {
                let previous = match key.key.as_str() {
                    "home" | "end" => None,
                    _ => menu.selected,
                };
                let backward = matches!(key.key.as_str(), "up" | "end");
                let indexes = (0..items.len()).filter(|i| items[*i].enabled);
                let ordered = indexes.collect::<Vec<_>>();
                menu.selected = if backward {
                    ordered
                        .iter()
                        .rev()
                        .copied()
                        .find(|i| previous.is_none_or(|p| *i < p))
                        .or_else(|| ordered.last().copied())
                } else {
                    ordered
                        .iter()
                        .copied()
                        .find(|i| previous.is_none_or(|p| *i > p))
                        .or_else(|| ordered.first().copied())
                };
                if let Some(selected) = menu.selected {
                    menu.scroll.scroll_to_item(selected);
                }
                cx.notify();
                true
            }
            "enter" => {
                if let Some(item) = menu
                    .selected
                    .and_then(|i| items.get(i))
                    .filter(|item| item.enabled)
                {
                    let identity = menu.identity;
                    dispatch_menu_action(this, identity, item.action.clone(), cx);
                }
                true
            }
            _ => {
                this.workspace.close_context();
                cx.notify();
                false
            }
        }
    }

    pub(super) fn render(
        &self,
        window: &Window,
        cx: &mut Context<WorkspaceWindow>,
    ) -> Option<AnyElement> {
        let menu = self.open.as_ref()?;
        if matches!(menu.entries, ShellItems::Pending) {
            return None;
        }
        let identity = menu.identity;
        let viewport = window.viewport_size();
        let (width, height) = menu_size(viewport.width.as_f32(), viewport.height.as_f32());
        let panel = components::popup_panel()
            .id(("shell-menu", identity.request))
            .occlude()
            .w(px(width))
            .max_h(px(height))
            .overflow_y_scroll()
            .track_scroll(&menu.scroll)
            .p_1()
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                if this.workspace.shell_ui.close_request(identity.request) {
                    // Capture-phase dismissal only. The outside click still
                    // reaches the footer, tabs, or native system caption.
                    cx.notify();
                }
            }))
            .children(menu.items().into_iter().enumerate().map(|(index, item)| {
                menu_button(index, item, menu.selected == Some(index), identity, cx)
            }))
            .when(
                menu.expanded && matches!(menu.entries, ShellItems::Unavailable),
                |panel| {
                    panel.child(
                        div()
                            .px_3()
                            .py_2()
                            .text_color(rgb(Tone::Muted.color()))
                            .child("Windows Shell unavailable · reopen to retry"),
                    )
                },
            );
        Some(
            anchored()
                .position(menu.point)
                .snap_to_window_with_margin(px(MARGIN))
                .child(panel)
                .into_any_element(),
        )
    }
}

struct Item {
    label: String,
    enabled: bool,
    action: MenuAction,
}

impl OpenMenu {
    fn items(&self) -> Vec<Item> {
        let identity = self.identity;
        let mut items: Vec<_> = local_items(identity.selection, identity.changedtick)
            .into_iter()
            .filter(|item| {
                self.expanded
                    || matches!(identity.selection, ShellSelection::Background)
                    || matches!(item.label, "Open" | "Preview…" | "Delete…" | "Properties")
            })
            .map(|item| Item {
                label: item.label.into(),
                enabled: true,
                action: item.action,
            })
            .collect();
        let has_more = !matches!(identity.selection, ShellSelection::Background)
            || match &self.entries {
                ShellItems::Ready(entries) => entries.iter().any(|entry| {
                    entry.enabled && !is_local_standard_verb(&entry.verb, identity.selection)
                }),
                ShellItems::Unavailable => true,
                ShellItems::Pending => false,
            };
        if !self.expanded && has_more {
            items.push(Item {
                label: "Show more options".into(),
                enabled: true,
                action: MenuAction::More,
            });
        } else if self.expanded
            && let ShellItems::Ready(entries) = &self.entries
        {
            for (index, entry) in entries.iter().enumerate() {
                if !entry.enabled || is_local_standard_verb(&entry.verb, identity.selection) {
                    continue;
                }
                items.push(Item {
                    label: shell_english_label(entry),
                    enabled: entry.enabled,
                    action: MenuAction::Shell(index),
                });
            }
        }
        items
    }
}

struct LocalItem {
    label: &'static str,
    action: MenuAction,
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
                    action: MenuAction::Editor(EditorEvent::Preview { line: Some(first) }),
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
    item: Item,
    selected: bool,
    identity: MenuIdentity,
    cx: &mut Context<WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    let button = components::selectable_row(selected)
        .id(("shell-menu-item", id))
        .w_full()
        .when(!item.enabled, |row| {
            row.text_color(rgb(Tone::Muted.color())).opacity(0.55)
        })
        .child(div().min_w_0().truncate().child(item.label));
    if !item.enabled {
        return button;
    }
    let action = item.action;
    button
        .cursor_pointer()
        .hover(components::row_hover)
        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
            if !event.is_right_click() {
                dispatch_menu_action(this, identity, action.clone(), cx);
                cx.stop_propagation();
            }
        }))
}

fn dispatch_menu_action(
    this: &mut WorkspaceWindow,
    identity: MenuIdentity,
    action: MenuAction,
    cx: &mut Context<WorkspaceWindow>,
) {
    let menu_current = this.workspace.shell_ui.open.as_ref().is_some_and(|menu| {
        menu.identity == identity && !matches!(menu.entries, ShellItems::Pending)
    });
    if !menu_current {
        return;
    }
    if this.blocks_workspace_action()
        || this.workspace.ime.composing()
        || this.workspace.active() != Some(identity.pane_id)
        || !this
            .workspace
            .shell_selection_is_current(identity.pane_id, identity.changedtick)
    {
        this.workspace.close_context();
        cx.notify();
        return;
    }
    let action = match action {
        MenuAction::Context(item) => GuiAction::TreeContextAction {
            pane_id: identity.pane_id,
            line: identity.line,
            item,
        },
        MenuAction::Editor(event) => GuiAction::Editor {
            pane_id: identity.pane_id,
            event,
        },
        MenuAction::Shell(index) => GuiAction::TreeShellInvoke {
            pane_id: identity.pane_id,
            selection: identity.selection,
            request: identity.request,
            index,
        },
        MenuAction::More => {
            if let Some(menu) = &mut this.workspace.shell_ui.open {
                menu.expanded = true;
                menu.selected = None;
                menu.scroll.set_offset(Point::default());
            }
            cx.notify();
            return;
        }
    };
    this.workspace.close_context();
    this.send(action);
    cx.notify();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_or_dismissed_response_cannot_reveal_or_replace_a_menu() {
        let pane = PaneId::new(1);
        let other_pane = PaneId::new(2);
        let at = Point::default();
        let mut view = ShellUi::default();
        let (old, _) = view.open(pane, ShellSelection::Background, 3, 0, at);
        let (new, _) = view.open(pane, ShellSelection::Background, 3, 0, at);
        assert_ne!(old, new);
        assert!(!view.receive(pane, old, Some(vec![])));
        assert!(!view.receive(other_pane, new, Some(vec![])));
        assert!(!view.close_request(old));
        assert_eq!(view.pending(), Some(new));
        assert!(view.close_request(new));
        assert!(!view.receive(pane, new, Some(vec![])));
        let (expired, _) = view.open(pane, ShellSelection::Background, 3, 0, at);
        assert!(view.receive(pane, expired, None));
        assert!(!view.receive(pane, expired, Some(vec![])));
        assert!(matches!(
            view.open.as_ref().unwrap().entries,
            ShellItems::Unavailable
        ));
    }

    #[test]
    fn compact_menu_only_shows_primary_items_and_full_menu_keeps_original_shell_ordinal() {
        let mut view = ShellUi::default();
        let pane = PaneId::new(1);
        let (request, _) = view.open(
            pane,
            ShellSelection::Rows { first: 1, last: 1 },
            3,
            1,
            Point::default(),
        );
        assert!(view.receive(
            pane,
            request,
            Some(vec![
                ShellMenuEntry {
                    label: "削除".into(),
                    verb: "delete".into(),
                    enabled: true
                },
                ShellMenuEntry {
                    label: "Disabled".into(),
                    verb: "disabled".into(),
                    enabled: false
                },
                ShellMenuEntry {
                    label: "編集(E)".into(),
                    verb: "edit".into(),
                    enabled: true
                }
            ])
        ));
        let menu = view.open.as_mut().unwrap();
        assert_eq!(
            menu.items()
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            [
                "Open",
                "Preview…",
                "Delete…",
                "Properties",
                "Show more options"
            ]
        );
        menu.expanded = true;
        let full = menu.items();
        assert!(full.iter().any(|item| item.label == "Refresh"));
        let edit = full.last().unwrap();
        assert_eq!(edit.label, "Edit");
        assert!(edit.enabled);
        assert!(!full.iter().any(|item| !item.enabled));
        assert!(matches!(edit.action, MenuAction::Shell(2)));
    }
}
