#[path = "shell_ui.rs"]
mod shell_ui;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use fyler_core::{
    EditorCommand, EditorEngine, EditorEvent, PaneId, PaneLayout,
    editor::{EditorSnapshot, Key, KeyInput, Modifiers},
    pane::SplitDirection,
    shell_menu::ShellSelection,
};
use fyler_gui::app::{GuiAction, GuiEvent, GuiOptions, TreeRowClickKind};
use gpui::{
    AnyElement, Context, MouseButton, Pixels, Point, Window, canvas, div, prelude::*, px, relative,
    rgb,
};

const ROW_HEIGHT: f32 = 20.;
const CELL_WIDTH: f32 = 9.;

struct RowDrag {
    pane: PaneId,
    line: usize,
    changedtick: u64,
    start: Point<Pixels>,
}

#[derive(Clone, Copy)]
struct PaintedPane {
    bounds: gpui::Bounds<Pixels>,
    revision: u64,
    first_line: usize,
    row_count: usize,
}
struct Pane {
    engine: Arc<dyn EditorEngine>,
    focus: gpui::FocusHandle,
    root: PathBuf,
    command: Option<String>,
    message: Option<String>,
    can_go_back: bool,
    can_go_forward: bool,
    offline: bool,
    unreadable: usize,
    branch: Option<String>,
    grid_size: Rc<Cell<Option<(u16, u16)>>>,
}

pub(super) struct Workspace {
    panes: BTreeMap<PaneId, Pane>,
    layout: Option<PaneLayout>,
    active: Option<PaneId>,
    options: GuiOptions,
    bounds: Rc<RefCell<BTreeMap<PaneId, PaintedPane>>>,
    shell_ui: shell_ui::ShellUi,
    drag: Option<RowDrag>,
}

impl Workspace {
    pub(super) fn shell_selection_is_current(&mut self, pane_id: PaneId, changedtick: u64) -> bool {
        let Some(pane) = self.panes.get_mut(&pane_id) else {
            return false;
        };
        let snapshot = pane.engine.snapshot();
        if !snapshot.dirty && snapshot.changedtick == changedtick {
            return true;
        }
        pane.message = Some("Shell action refused: pane changed or has unsaved edits.".into());
        false
    }

    pub(super) fn new(options: GuiOptions, _cx: &mut Context<super::WorkspaceWindow>) -> Self {
        Self {
            panes: BTreeMap::new(),
            layout: None,
            active: None,
            options,
            bounds: Rc::default(),
            shell_ui: shell_ui::ShellUi::default(),
            drag: None,
        }
    }

    pub(super) fn event(
        &mut self,
        event: GuiEvent,
        window: &mut Window,
        cx: &mut Context<super::WorkspaceWindow>,
    ) {
        match event {
            GuiEvent::AddPane {
                pane_id,
                engine,
                root,
            } => {
                self.panes.insert(
                    pane_id,
                    Pane {
                        engine,
                        focus: cx.focus_handle(),
                        root,
                        command: None,
                        message: None,
                        can_go_back: false,
                        can_go_forward: false,
                        offline: false,
                        unreadable: 0,
                        branch: None,
                        grid_size: Rc::default(),
                    },
                );
                self.layout.get_or_insert(PaneLayout::Leaf(pane_id));
                self.active.get_or_insert(pane_id);
            }
            GuiEvent::RemovePane(id) => {
                self.panes.remove(&id);
                self.bounds.borrow_mut().remove(&id);
                if let Some(layout) = &self.layout {
                    self.layout = layout.close(id);
                }
                if self.active == Some(id) {
                    self.active = self
                        .layout
                        .as_ref()
                        .and_then(|l| l.leaves().first().copied());
                }
                if self.drag.as_ref().is_some_and(|drag| drag.pane == id) {
                    self.drag = None;
                }
                self.shell_ui.close();
            }
            GuiEvent::LayoutChanged { layout, active } => {
                self.layout = Some(layout);
                self.active = Some(active);
                self.drag = None;
                self.shell_ui.close();
                self.bounds.borrow_mut().clear();
                if let Some(pane) = self.panes.get(&active) {
                    window.focus(&pane.focus, cx);
                }
            }
            GuiEvent::ReloadOptions(options) => self.options = *options,
            GuiEvent::RootChanged { pane_id, root } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.root = root;
                    self.drag = None;
                    self.shell_ui.close();
                    self.bounds.borrow_mut().remove(&pane_id);
                }
            }
            GuiEvent::HistoryState {
                pane_id,
                can_go_back,
                can_go_forward,
            } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.can_go_back = can_go_back;
                    pane.can_go_forward = can_go_forward;
                }
            }
            GuiEvent::PaneHealth {
                pane_id,
                offline,
                unreadable,
            } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.offline = offline;
                    pane.unreadable = unreadable;
                }
            }
            GuiEvent::TreeShellMenu {
                pane_id,
                request,
                entries,
            } => self.shell_ui.receive(pane_id, request, entries),
            GuiEvent::Editor { pane_id, event } => self.editor_event(pane_id, event),
            GuiEvent::FatalError(message) => {
                if let Some(pane) = self.active.and_then(|id| self.panes.get_mut(&id)) {
                    pane.message = Some(message);
                }
            }
            // Modal, native-window and clipboard events are owned by WorkspaceWindow.
            _ => {}
        }
        window.refresh();
        cx.notify();
    }

    fn editor_event(&mut self, id: PaneId, event: EditorEvent) {
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        match event {
            EditorEvent::SnapshotUpdated => pane.engine.acknowledge_snapshot_update(),
            EditorEvent::GridUpdated => pane.engine.acknowledge_grid_update(),
            EditorEvent::CmdlineShow(state) => {
                pane.command = Some(format!("{}{}", state.prompt, state.content))
            }
            EditorEvent::CmdlineHide => pane.command = None,
            EditorEvent::Message(message) => pane.message = Some(message.text),
            EditorEvent::EngineCrashed { reason } => {
                pane.message = Some(format!("Editor stopped: {reason}"))
            }
            // Runtime-originated editor events are notifications, not GUI commands.
            // Forwarding them back to the runtime echoes the same event indefinitely.
            _ => {}
        }
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.panes.values().any(|pane| pane.engine.snapshot().dirty)
    }

    pub(super) fn can_save_dirty(&self) -> bool {
        self.panes
            .values()
            .all(|pane| !pane.offline || !pane.engine.snapshot().dirty)
    }

    pub(super) fn close_context(&mut self) {
        self.shell_ui.close();
    }

    pub(super) fn help_entries(&self) -> Vec<fyler_core::keymap::HelpEntry> {
        self.options.help_entries.clone()
    }

    pub(super) fn active(&self) -> Option<PaneId> {
        self.active
    }

    pub(super) fn target(&self, point: Point<Pixels>) -> Option<(PaneId, Option<usize>)> {
        self.target_with_snapshot(point)
            .map(|(pane, line, _)| (pane, line))
    }

    fn target_with_snapshot(
        &self,
        point: Point<Pixels>,
    ) -> Option<(PaneId, Option<usize>, Arc<EditorSnapshot>)> {
        let active = self.active?;
        let visible = self.layout.as_ref()?.visible(active);
        self.panes
            .keys()
            .filter(|id| visible.contains(**id))
            .find_map(|id| {
                let painted = *self.bounds.borrow().get(id)?;
                let bounds = painted.bounds;
                if point.x < bounds.left()
                    || point.x >= bounds.right()
                    || point.y < bounds.top()
                    || point.y >= bounds.bottom()
                {
                    return None;
                }
                let pane = self.panes.get(id)?;
                let snapshot = pane.engine.snapshot();
                if snapshot.revision != painted.revision {
                    return None;
                }
                let row = ((point.y - bounds.top()) / px(ROW_HEIGHT)) as usize;
                let line = (row < painted.row_count).then(|| painted.first_line + row);
                Some((*id, line, snapshot))
            })
    }

    fn drag_source_current(&self, drag: &RowDrag) -> bool {
        self.panes
            .get(&drag.pane)
            .is_some_and(|pane| pane.engine.snapshot().changedtick == drag.changedtick)
    }

    pub(super) fn render(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        let body = self
            .layout
            .as_ref()
            .map(|layout| self.render_layout(layout, cx));
        let menu = self.shell_ui.render(cx);
        let view = cx.entity().downgrade();
        let drag_observer = canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, window, cx| {
                    if phase != gpui::DispatchPhase::Capture {
                        return;
                    }
                    let viewport = window.viewport_size();
                    let position = event.position;
                    if event.dragging()
                        && (position.x < px(0.)
                            || position.y < px(0.)
                            || position.x >= viewport.width
                            || position.y >= viewport.height)
                    {
                        let _ = view.update(cx, |this, cx| {
                            if let Some(drag) = this.workspace.drag.take()
                                && drag.moved(position)
                                && !this.has_modal()
                                && this.workspace.drag_source_current(&drag)
                            {
                                if let Err(error) = fyler_fsops::drag::release_mouse_capture() {
                                    if let Some(pane) = this.workspace.panes.get_mut(&drag.pane) {
                                        pane.message =
                                            Some(format!("Could not start file drag: {error}"));
                                    }
                                    cx.notify();
                                    return;
                                }
                                this.send(GuiAction::TreeDragOut {
                                    pane_id: drag.pane,
                                    line: drag.line,
                                });
                            }
                        });
                    }
                });
            },
        )
        .absolute()
        .size_full();
        div()
            .size_full()
            .relative()
            .bg(rgb(0x101a23))
            .text_color(rgb(0xecf3fa))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                    let Some(drag) = this.workspace.drag.take() else {
                        return;
                    };
                    if this.has_modal()
                        || !drag.moved(event.position)
                        || !this.workspace.drag_source_current(&drag)
                    {
                        return;
                    }
                    if let Some((target_pane, target_line)) = this.workspace.target(event.position)
                    {
                        this.send(GuiAction::TreeDragDrop {
                            source_pane: drag.pane,
                            source_line: drag.line,
                            target_pane,
                            target_line,
                            copy: event.modifiers.control,
                        });
                        cx.stop_propagation();
                    }
                }),
            )
            .child(drag_observer)
            .children(body)
            .children(menu)
            .into_any_element()
    }

    fn render_layout(
        &self,
        layout: &PaneLayout,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        match layout {
            PaneLayout::Tabs(tabs) => {
                let mut bar = div()
                    .id("workspace-tabs")
                    .flex()
                    .overflow_x_scroll()
                    .bg(rgb(0x101a23));
                for tab in tabs {
                    let selected = self.active.is_some_and(|id| tab.layout.contains(id));
                    let pane_id = tab.active;
                    let Some(pane) = self.panes.get(&pane_id) else {
                        continue;
                    };
                    let dirty = tab.layout.leaves().iter().any(|id| {
                        self.panes
                            .get(id)
                            .is_some_and(|p| p.engine.snapshot().dirty)
                    });
                    let root = pane
                        .root
                        .file_name()
                        .unwrap_or(pane.root.as_os_str())
                        .to_string_lossy();
                    bar = bar.child(
                        div()
                            .px_3()
                            .py_1()
                            .cursor_pointer()
                            .bg(rgb(if selected { 0x30485b } else { 0x1b2b38 }))
                            .child(format!("{}{}", root, if dirty { " •" } else { "" }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    if !this.has_modal() {
                                        this.send(GuiAction::RequestPaneFocus { pane_id });
                                    }
                                    cx.stop_propagation();
                                }),
                            ),
                    );
                }
                let current = self
                    .active
                    .and_then(|active| tabs.iter().find(|t| t.layout.contains(active)));
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(bar)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .children(current.map(|tab| self.render_layout(&tab.layout, cx))),
                    )
                    .into_any_element()
            }
            PaneLayout::Leaf(id) => self.render_pane(*id, cx),
            PaneLayout::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                let vertical = *direction == SplitDirection::Horizontal;
                let child = |element, fraction: f32| {
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .min_h_0()
                        .flex_shrink_0()
                        .flex_basis(relative(fraction))
                        .child(element)
                };
                div()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .when(vertical, |parent| parent.flex_col())
                    .children([
                        child(self.render_layout(first, cx), *ratio),
                        child(self.render_layout(second, cx), 1. - ratio),
                    ])
                    .into_any_element()
            }
        }
    }

    fn render_pane(&self, id: PaneId, cx: &mut Context<super::WorkspaceWindow>) -> AnyElement {
        let Some(pane) = self.panes.get(&id) else {
            return div().into_any_element();
        };
        let grid = pane.engine.grid();
        let snapshot = pane.engine.snapshot();
        let root = pane.root.display();
        let active = self.active == Some(id);
        let status = pane
            .command
            .clone()
            .or_else(|| pane.message.clone())
            .unwrap_or_else(|| {
                format!(
                    "{:?} · {}",
                    snapshot.mode,
                    if snapshot.dirty { "Modified" } else { "Ready" }
                )
            });
        let bounds_map = Rc::clone(&self.bounds);
        let last_size = Rc::clone(&pane.grid_size);
        let engine = Arc::clone(&pane.engine);
        let painted = grid.as_ref().and_then(|grid| {
            if grid.changedtick != Some(snapshot.changedtick)
                || grid.wrapped_rows.iter().any(|&wrapped| wrapped)
            {
                return None;
            }
            let visible = grid.visible_lines.as_ref()?;
            Some((
                snapshot.revision,
                visible.start,
                grid.rows
                    .len()
                    .min(visible.end.saturating_sub(visible.start)),
            ))
        });
        let hitbox = canvas(
            move |bounds, _, _| {
                if let Some((revision, first_line, row_count)) = painted {
                    bounds_map.borrow_mut().insert(
                        id,
                        PaintedPane {
                            bounds,
                            revision,
                            first_line,
                            row_count,
                        },
                    );
                } else {
                    bounds_map.borrow_mut().remove(&id);
                }
                let columns = ((bounds.size.width / px(CELL_WIDTH)) as u16).clamp(12, 512);
                let rows = ((bounds.size.height / px(ROW_HEIGHT)) as u16).clamp(4, 256);
                if last_size.get() != Some((columns, rows))
                    && engine
                        .send(EditorCommand::ResizeGrid { columns, rows })
                        .is_ok()
                {
                    last_size.set(Some((columns, rows)));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let focus = pane.focus.clone();
        div()
            .id(("workspace-pane", id.get()))
            .track_focus(&focus)
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .border_1()
            .border_color(rgb(if active { 0x77afdb } else { 0x425568 }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.has_modal() {
                        return;
                    }
                    this.workspace.close_context();
                    if let Some(pane) = this.workspace.panes.get(&id) {
                        window.focus(&pane.focus, cx);
                    }
                    this.workspace.drag =
                        this.workspace
                            .target(event.position)
                            .and_then(|(pane, line)| {
                                line.map(|line| RowDrag {
                                    pane,
                                    line,
                                    changedtick: this.workspace.panes[&pane]
                                        .engine
                                        .snapshot()
                                        .changedtick,
                                    start: event.position,
                                })
                            });
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    if this.has_modal() {
                        return;
                    }
                    let Some((pane, line, snapshot)) =
                        this.workspace.target_with_snapshot(event.position)
                    else {
                        return;
                    };
                    if snapshot.dirty {
                        if let Some(pane_state) = this.workspace.panes.get_mut(&pane) {
                            pane_state.message =
                                Some("Shell menu unavailable while pane has unsaved edits.".into());
                        }
                        cx.notify();
                        return;
                    }
                    let selection = if let Some(line) = line {
                        let end = snapshot.cursor.line;
                        if let Some(start) = snapshot.visual_start.map(|start| start.line)
                            && (start.min(end)..=start.max(end)).contains(&line)
                        {
                            ShellSelection::Rows {
                                first: start.min(end),
                                last: start.max(end),
                            }
                        } else {
                            ShellSelection::Rows {
                                first: line,
                                last: line,
                            }
                        }
                    } else {
                        ShellSelection::Background
                    };
                    this.send(GuiAction::RequestPaneFocus { pane_id: pane });
                    let query = this.workspace.shell_ui.open(
                        pane,
                        selection,
                        snapshot.changedtick,
                        line.unwrap_or_default(),
                        event.position,
                    );
                    this.send(query);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                if this.has_modal() || event.is_right_click() {
                    return;
                }
                if this
                    .workspace
                    .drag
                    .as_ref()
                    .is_some_and(|drag| drag.moved(event.position()))
                {
                    return;
                }
                let target = this.workspace.target(event.position());
                if let Some((target, Some(line))) = target.filter(|(target, _)| *target == id) {
                    let kind = if event.modifiers().shift {
                        TreeRowClickKind::Shift
                    } else if event.click_count() >= 2 {
                        TreeRowClickKind::Double
                    } else {
                        TreeRowClickKind::Single
                    };
                    this.send(GuiAction::TreeRowClicked {
                        pane_id: target,
                        line,
                        kind,
                    });
                } else {
                    this.send(GuiAction::RequestPaneFocus { pane_id: id });
                }
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if this.has_modal() {
                    return;
                }
                if let Some(command) = editor_key(&event.keystroke) {
                    if let Some(pane) = this.workspace.panes.get(&id) {
                        let _ = pane.engine.send(command);
                    }
                    cx.stop_propagation();
                }
            }))
            .child(div().px_2().py_1().bg(rgb(0x1b2b38)).child(format!(
                    "{}{}{}",
                    root,
                    pane.branch
                        .as_ref()
                        .map(|branch| format!(" · {branch}"))
                        .unwrap_or_default(),
                    if pane.offline {
                        format!(" · Offline · {} unreadable", pane.unreadable)
                    } else {
                        String::new()
                    }
                )))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .font_family("Consolas")
                    .text_size(px(15.))
                    .child(hitbox)
                    .children(grid.into_iter().flat_map(|grid| {
                        let row_count = grid.rows.len();
                        let mut rendered = Vec::with_capacity(row_count);
                        for (y, row) in grid.rows.iter().enumerate() {
                            let mut runs: Vec<(u32, u32, String)> = Vec::new();
                            for (x, cell) in row.iter().enumerate() {
                                let colors = grid.colors(cell.highlight);
                                let mut fg = colors.foreground.unwrap_or(0xecf3fa);
                                let mut bg = colors.background.unwrap_or(0x16232d);
                                if colors.reverse ^ (active && grid.cursor == (y, x)) {
                                    std::mem::swap(&mut fg, &mut bg);
                                }
                                if let Some((last_fg, last_bg, text)) =
                                    runs.last_mut().filter(|(last_fg, last_bg, _)| {
                                        *last_fg == fg && *last_bg == bg
                                    })
                                {
                                    let _ = (last_fg, last_bg);
                                    text.push_str(&cell.text);
                                } else {
                                    runs.push((fg, bg, cell.text.to_string()));
                                }
                            }
                            rendered.push(div().h(px(ROW_HEIGHT)).flex_none().flex().children(
                                runs.into_iter().map(|(fg, bg, text)| {
                                    div().bg(rgb(bg)).text_color(rgb(fg)).child(text)
                                }),
                            ));
                        }
                        rendered
                    })),
            )
            .child(div().px_2().py_1().bg(rgb(0x1b2b38)).child(status))
            .into_any_element()
    }
}

impl RowDrag {
    fn moved(&self, point: Point<Pixels>) -> bool {
        (point.x - self.start.x)
            .abs()
            .max((point.y - self.start.y).abs())
            >= px(6.)
    }
}

fn editor_key(stroke: &gpui::Keystroke) -> Option<EditorCommand> {
    let mods = Modifiers {
        ctrl: stroke.modifiers.control,
        alt: stroke.modifiers.alt,
        shift: stroke.modifiers.shift,
    };
    let key = match stroke.key.as_str() {
        "enter" => Key::Enter,
        "escape" => Key::Esc,
        "backspace" => Key::Backspace,
        "tab" => Key::Tab,
        "space" => Key::Char(' '),
        "delete" => Key::Delete,
        "left" => Key::Left,
        "right" => Key::Right,
        "up" => Key::Up,
        "down" => Key::Down,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        key => {
            let text = stroke
                .key_char
                .as_deref()
                .filter(|text| !text.is_empty())
                .unwrap_or(key);
            let mut chars = text.chars();
            let first = chars.next()?;
            if chars.next().is_some() {
                return stroke.key_char.clone().map(EditorCommand::Text);
            }
            Key::Char(first)
        }
    };
    Some(EditorCommand::Key(KeyInput { key, mods }))
}
