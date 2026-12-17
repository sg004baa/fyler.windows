#[path = "shell_ui.rs"]
mod shell_ui;
#[path = "studio_chrome.rs"]
mod studio_chrome;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use fyler_core::{
    EditorCommand, EditorEngine, EditorEvent, EntryId, PaneId, PaneLayout,
    editor::{CmdlineState, EditorSnapshot, Key, KeyInput, Modifiers},
    gitstatus::GitBadge,
    grid::GridColors,
    pane::SplitDirection,
    shell_menu::ShellSelection,
};
use fyler_gui::app::{GuiAction, GuiEvent, GuiOptions, TreeRowClickKind};
use gpui::{
    AnyElement, Context, MouseButton, Pixels, Point, Window, canvas, div, prelude::*, px, relative,
    rgb,
};

const ROW_HEIGHT: f32 = 38.;
const TEXT_HEIGHT: f32 = 22.;
use crate::grid_font::{Fonts, GridFont};
use crate::{
    workspace_palette::{
        DetailColumns, GridIndent, ListingMarks, Palette, RowSignal, displayed_entry, listing_kind,
        listing_number,
    },
    workspace_studio::view::{TrailState, TrailVisibility, terminal_hints},
};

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
#[derive(Clone)]
struct Pane {
    tab: fyler_core::pane::TabDetails,
    engine: Arc<dyn EditorEngine>,
    focus: gpui::FocusHandle,
    root: PathBuf,
    command: Option<CmdlineState>,
    message: Option<String>,
    can_go_back: bool,
    can_go_forward: bool,
    offline: bool,
    filtered: bool,
    unreadable: usize,
    branch: Option<String>,
    badges: HashMap<EntryId, GitBadge>,
    infos: HashMap<EntryId, fyler_core::fileinfo::FileInfo>,
    grid_size: Rc<Cell<Option<(u16, u16)>>>,
    detail_columns: Rc<Cell<DetailColumns>>,
}

pub(super) struct Workspace {
    pub(super) ime: crate::ime::Composition,
    panes: BTreeMap<PaneId, Pane>,
    layout: Option<PaneLayout>,
    active: Option<PaneId>,
    options: GuiOptions,
    fonts: Rc<RefCell<Fonts>>,
    font: GridFont,
    trail: TrailState,
    terminal_hints: String,
    bounds: Rc<RefCell<BTreeMap<PaneId, PaintedPane>>>,
    shell_ui: shell_ui::ShellUi,
    icons: RefCell<crate::shell_icons::Cache<Arc<gpui::RenderImage>>>,
    drag: Option<RowDrag>,
}

impl Workspace {
    pub(super) fn mirror(&self, cx: &mut Context<super::WorkspaceWindow>) -> Self {
        let mut copy =
            Self::with_fonts(self.options.clone(), self.fonts.clone(), self.font.clone());
        for (&id, pane) in &self.panes {
            copy.panes.insert(
                id,
                Pane {
                    focus: cx.focus_handle(),
                    grid_size: Rc::default(),
                    detail_columns: Rc::default(),
                    ..pane.clone()
                },
            );
        }
        copy
    }

    pub(super) fn input_focus(&self) -> Option<gpui::FocusHandle> {
        self.panes.get(&self.active?).map(|pane| pane.focus.clone())
    }

    pub(super) fn text_owner(&self, window: &Window) -> Option<PaneId> {
        let id = self.active?;
        let pane = self.panes.get(&id)?;
        (window.is_window_active()
            && pane.focus.is_focused(window)
            && (crate::ime::accepts(&pane.engine.snapshot().mode) || pane.command.is_some()))
        .then_some(id)
    }
    pub(super) fn commit_ime(&self, id: PaneId, text: &str) {
        if let Some(pane) = self.panes.get(&id) {
            let _ = pane.engine.send(EditorCommand::ImeCommit(text.into()));
        }
    }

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

    pub(super) fn new(options: GuiOptions, cx: &mut Context<super::WorkspaceWindow>) -> Self {
        let mut fonts = Fonts::default();
        let font = fonts.select(options.font_path.as_deref(), cx.text_system());
        Self::with_fonts(options, Rc::new(RefCell::new(fonts)), font)
    }

    fn with_fonts(options: GuiOptions, fonts: Rc<RefCell<Fonts>>, font: GridFont) -> Self {
        Self {
            fonts,
            font,
            ime: Default::default(),
            panes: BTreeMap::new(),
            layout: None,
            active: None,
            trail: TrailState::default(),
            terminal_hints: terminal_hints(&options.help_entries),
            options,
            bounds: Rc::default(),
            shell_ui: shell_ui::ShellUi::default(),
            icons: Default::default(),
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
                        tab: Default::default(),
                        engine,
                        focus: cx.focus_handle(),
                        root,
                        command: None,
                        message: None,
                        can_go_back: false,
                        can_go_forward: false,
                        offline: false,
                        filtered: false,
                        unreadable: 0,
                        branch: None,
                        badges: HashMap::new(),
                        infos: HashMap::new(),
                        grid_size: Rc::default(),
                        detail_columns: Rc::default(),
                    },
                );
                self.layout.get_or_insert(PaneLayout::Leaf(pane_id));
                self.active.get_or_insert(pane_id);
            }
            GuiEvent::TabDetails { pane_id, tab, .. } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.tab = tab;
                }
            }
            GuiEvent::RemovePane(id) => {
                if self.ime.owns(id) {
                    self.ime.interrupt();
                }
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
            GuiEvent::LayoutChanged { layout, active }
            | GuiEvent::LayoutChangedAlongside { layout, active, .. } => {
                if self.active != Some(active) {
                    self.ime.interrupt();
                }
                if let Some(old) = self.layout.as_ref() {
                    for id in layout.visible(active).leaves() {
                        if !old.contains(id)
                            && let Some(pane) = self.panes.get(&id)
                        {
                            pane.grid_size.set(None);
                        }
                    }
                }
                self.layout = Some(layout);
                self.active = Some(active);
                self.drag = None;
                self.shell_ui.close();
                self.bounds.borrow_mut().clear();
                if let Some(pane) = self.panes.get(&active) {
                    window.focus(&pane.focus, cx);
                }
            }
            GuiEvent::ReloadOptions(options) => {
                self.font = self
                    .fonts
                    .borrow_mut()
                    .select(options.font_path.as_deref(), cx.text_system());
                self.terminal_hints = terminal_hints(&options.help_entries);
                self.options = *options;
            }
            GuiEvent::ShellIcon { key, rgba } => {
                self.icons.borrow_mut().receive(
                    &key,
                    || {
                        let edge = fyler_core::shell_menu::SHELL_ICON_EDGE as u32;
                        let pixels = crate::shell_icons::bgra(rgba?)?;
                        let frame =
                            image::Frame::new(image::RgbaImage::from_raw(edge, edge, pixels)?);
                        Some(Arc::new(gpui::RenderImage::new([frame])))
                    },
                    std::time::Instant::now(),
                );
            }
            GuiEvent::FileInfos { pane_id, infos } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.infos = infos;
                }
            }
            GuiEvent::GitBadges {
                pane_id,
                branch,
                badges,
            } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.branch = branch;
                    pane.badges = badges;
                }
            }
            GuiEvent::RootChanged { pane_id, root } => {
                if self.ime.owns(pane_id) {
                    self.ime.interrupt();
                }
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    if pane.root != root {
                        pane.branch = None;
                        pane.badges.clear();
                        pane.infos.clear();
                    }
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
                filtered,
                offline,
                unreadable,
            } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.filtered = filtered;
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
            EditorEvent::CmdlineShow(state) => pane.command = Some(state),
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

    pub(super) fn locations(&self) -> Vec<(String, String)> {
        let mut entries = Vec::new();
        let mut add = |label: &str, path: &std::path::Path| {
            // Do not replace invalid UTF-16 with a different, actionable path.
            if let Some(target) = path.to_str() {
                let entry = (format!("{label} · {target}"), target.to_owned());
                if !entries.contains(&entry) {
                    entries.push(entry);
                }
            }
        };
        for (label, path) in &self.options.bookmarks {
            add(label, path);
        }
        for path in &self.options.drives {
            add("Drive", path);
        }
        for path in &self.options.recent_roots {
            add("Recent", path);
        }
        entries
    }

    pub(super) fn confirm_detail(&self) -> fyler_gui::confirm::ConfirmDetail {
        self.options.confirm_detail
    }

    pub(super) fn help_entries(&self) -> Vec<fyler_core::keymap::HelpEntry> {
        self.options.help_entries.clone()
    }

    pub(super) fn preview_target(&self, line: Option<usize>) -> Option<crate::preview::Target> {
        let pane = self.active?;
        let state = self.panes.get(&pane)?;
        let snapshot = state.engine.snapshot();
        if state.offline || snapshot.dirty {
            return None;
        }
        Some(crate::preview::Target {
            pane,
            root: state.root.clone(),
            revision: snapshot.revision,
            line: line.unwrap_or(snapshot.cursor.line),
        })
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

    pub(super) fn shell_icon(
        &self,
        key: fyler_core::shell_menu::ShellIcon,
    ) -> Option<Arc<gpui::RenderImage>> {
        self.icons
            .borrow_mut()
            .lookup(key, std::time::Instant::now())
    }

    pub(super) fn icon_requests(&self) -> Vec<fyler_core::shell_menu::ShellIcon> {
        self.icons.borrow_mut().requests()
    }

    fn chrome_palette(&self) -> Palette {
        Palette::for_grid(
            self.active
                .and_then(|id| self.panes.get(&id))
                .and_then(|pane| pane.engine.grid())
                .map_or(Default::default(), |grid| grid.defaults),
        )
    }

    fn compact_chrome(&self) -> bool {
        self.active
            .zip(self.layout.as_ref())
            .is_some_and(|(active, layout)| matches!(layout.visible(active), PaneLayout::Leaf(_)))
            && self.options.statusline_left == fyler_core::options::default_statusline_left()
            && self.options.statusline_right == fyler_core::options::default_statusline_right()
    }

    pub(super) fn render(
        &mut self,
        window: &mut Window,
        content_width: f32,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        self.icons
            .borrow_mut()
            .begin_frame(std::time::Instant::now(), |image| {
                let _ = window.drop_image(image);
            });
        let chrome = self.chrome_palette();
        let trail_visibility = self.trail.visibility(content_width);
        let toolbar = self.studio_toolbar(chrome, trail_visibility, cx);
        let trail = if trail_visibility == TrailVisibility::On {
            self.studio_trail(chrome, cx)
        } else {
            None
        };
        let tabs = self
            .layout
            .as_ref()
            .map(|layout| self.render_tabs(layout, chrome, cx));
        let body = self
            .layout
            .as_ref()
            .map(|layout| self.render_layout(layout, window, cx));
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
            .bg(rgb(chrome.canvas))
            .text_color(rgb(chrome.chrome_text(true)))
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
            .flex()
            .flex_col()
            .child(drag_observer)
            .children(tabs)
            .child(toolbar)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .px(px(if content_width >= 780. { 28. } else { 8. }))
                    .py_2()
                    .gap_2()
                    .children(trail)
                    .child(div().flex_1().min_w_0().h_full().children(body)),
            )
            .children(menu)
            .into_any_element()
    }

    fn render_tabs(
        &self,
        layout: &PaneLayout,
        chrome: Palette,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        use fyler_core::pane::PaneAction;

        let mut tabs = div()
            .id("workspace-tabs")
            .flex()
            .items_center()
            .gap_1()
            .py_1()
            .min_w_0()
            .max_w(relative(1.0))
            .overflow_x_scroll();
        let ordinary = self.active.map(|id| (id, layout));
        let strip: Vec<_> = match layout {
            PaneLayout::Tabs(tabs) => tabs.iter().map(|tab| (tab.active, &tab.layout)).collect(),
            _ => ordinary.into_iter().collect(),
        };
        let folder = self.shell_icon(fyler_core::shell_menu::ShellIcon::Folder { expanded: false });
        for (pane_id, tree) in strip {
            let selected = self.active.is_some_and(|id| tree.contains(id));
            let Some(pane) = self.panes.get(&pane_id) else {
                continue;
            };
            let dirty = tree.leaves().iter().any(|id| {
                self.panes
                    .get(id)
                    .is_some_and(|pane| pane.engine.snapshot().dirty)
            });
            let root = pane
                .root
                .file_name()
                .unwrap_or(pane.root.as_os_str())
                .to_string_lossy();
            let title = format!(
                "{}{}{}",
                if pane.tab.pinned { "◆ " } else { "" },
                if pane.tab.title.is_empty() {
                    root.as_ref()
                } else {
                    &pane.tab.title
                },
                if dirty { " •" } else { "" }
            );
            tabs = tabs.child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .w(px(148.))
                    .h(px(42.))
                    .pl_4()
                    .pr_2()
                    .gap_2()
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(if selected {
                        chrome.active_tab_border
                    } else {
                        chrome.tab
                    }))
                    .bg(rgb(if selected {
                        chrome.active_tab
                    } else {
                        chrome.tab
                    }))
                    .text_color(rgb(if selected {
                        chrome.active_tab_text()
                    } else {
                        chrome.tab_text()
                    }))
                    .child(
                        div()
                            .id(("workspace-tab", pane_id.get()))
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_none().size(px(19.)).children(
                                    folder.clone().map(|image| gpui::img(image).size_full()),
                                ),
                            )
                            .child(div().min_w_0().truncate().child(title))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.has_modal() && !this.workspace.ime.composing() {
                                    this.send(GuiAction::RequestPaneFocus { pane_id });
                                }
                                cx.stop_propagation();
                            })),
                    )
                    .when_some(self.active.filter(|_| selected), |tab, active| {
                        tab.child(
                            div()
                                .id(("workspace-tab-close", active.get()))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(24.))
                                .rounded_full()
                                .hover(|button| button.bg(rgb(chrome.tab)))
                                .cursor_pointer()
                                .text_size(px(19.))
                                .child("×")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.has_modal()
                                        && this.workspace.tab_chrome_available(active)
                                    {
                                        this.send(GuiAction::Editor {
                                            pane_id: active,
                                            event: EditorEvent::PaneAction(PaneAction::TabClose),
                                        });
                                    }
                                    cx.stop_propagation();
                                })),
                        )
                    }),
            );
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .min_w_0()
            .gap_2()
            .px_3()
            .py_1()
            .bg(rgb(chrome.canvas))
            .text_size(px(14.))
            .child(tabs)
            .when_some(self.active, |bar, active| {
                bar.child(
                    div()
                        .id("workspace-tab-new")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(33.))
                        .rounded_full()
                        .cursor_pointer()
                        .hover(|button| button.bg(rgb(chrome.tab)))
                        .text_size(px(23.))
                        .child("+")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.has_modal() && this.workspace.tab_chrome_available(active) {
                                this.send(GuiAction::Editor {
                                    pane_id: active,
                                    event: EditorEvent::PaneAction(PaneAction::TabNew),
                                });
                            }
                            cx.stop_propagation();
                        })),
                )
            })
            .into_any_element()
    }

    // Window-chrome clicks must not hijack an in-progress command or IME edit.
    // Dirty panes still reach the normal tab guard instead of being discarded.
    fn tab_chrome_available(&self, active: PaneId) -> bool {
        self.active == Some(active)
            && !self.ime.composing()
            && self
                .panes
                .get(&active)
                .is_some_and(|pane| pane.command.is_none())
    }

    fn render_layout(
        &self,
        layout: &PaneLayout,
        window: &Window,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        match layout {
            PaneLayout::Tabs(tabs) => self
                .active
                .and_then(|active| tabs.iter().find(|tab| tab.layout.contains(active)))
                .map(|tab| self.render_layout(&tab.layout, window, cx))
                .unwrap_or_else(|| div().into_any_element()),
            PaneLayout::Leaf(id) => self.render_pane(*id, window, cx),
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
                        child(self.render_layout(first, window, cx), *ratio),
                        child(self.render_layout(second, window, cx), 1. - ratio),
                    ])
                    .into_any_element()
            }
        }
    }

    fn render_pane(
        &self,
        id: PaneId,
        window: &Window,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        let Some(pane) = self.panes.get(&id) else {
            return div().into_any_element();
        };
        let cell_width = self.font.cell_width;
        let grid = pane.engine.grid();
        let snapshot = pane.engine.snapshot();
        let root = pane.root.display();
        let active = self.active == Some(id);
        let focused = active && window.is_window_active() && pane.focus.is_focused(window);
        let palette = Palette::for_grid(
            grid.as_ref()
                .map_or(Default::default(), |grid| grid.defaults),
        );
        let empty = HashMap::new();
        let status = fyler_gui::modeline::StatusContext::new(
            &snapshot,
            &pane.root,
            pane.branch.as_deref(),
            if snapshot.dirty || pane.offline {
                &empty
            } else {
                &pane.infos
            },
        );
        let mut left = status.cluster(&self.options.statusline_left);
        if snapshot.dirty {
            left.insert_str(0, "Modified · ");
        }
        // The active editor's messages live in the common terminal strip,
        // except while its command is visible. Other panes keep their own.
        if (!active || pane.command.is_some())
            && let Some(message) = &pane.message
        {
            left = format!("{message} · {left}");
        }
        let right = status.cluster(&self.options.statusline_right);
        let bounds_map = Rc::clone(&self.bounds);
        let last_size = Rc::clone(&pane.grid_size);
        let engine = Arc::clone(&pane.engine);
        // The decoration column never enters the editable buffer or the IME range.
        const ICON_WIDTH: f32 = 38.;
        // Keep the grid, click coordinates and IME anchor on exactly the
        // same origin. Layout changes resize the editor, not its contents.
        let columns_state = pane.detail_columns.clone();
        let details = if snapshot.dirty || pane.offline {
            DetailColumns::None
        } else {
            columns_state.get()
        };
        let digits = snapshot.lines.len().max(1).ilog10() as f32 + 1.;
        let number_width = (digits * cell_width + 16.).max(42.);
        const END_PAD: f32 = 8.;
        let git_width = if pane.branch.is_some() || !pane.badges.is_empty() {
            2. * cell_width
        } else {
            0.
        };
        let gutter = git_width + ICON_WIDTH;
        let row_extras = number_width + gutter + details.width() + END_PAD;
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
        let row_indents = grid
            .as_ref()
            .map(|grid| {
                grid.rows
                    .iter()
                    .enumerate()
                    .map(|(y, row)| {
                        painted
                            .filter(|&(_, _, count)| y < count)
                            .and_then(|(_, first, _)| snapshot.lines.get(first + y))
                            .map_or_else(GridIndent::default, |raw| {
                                GridIndent::for_row(row, &raw.text)
                            })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let hitbox = canvas(
            move |bounds, window, _| {
                let measured = DetailColumns::for_width(bounds.size.width.as_f32());
                if columns_state.replace(measured) != measured {
                    // A refresh requested while GPUI is painting is ignored.
                    // Only schedule a frame on a tier transition (not each paint).
                    window.request_animation_frame();
                }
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
                let columns =
                    (((bounds.size.width - px(row_extras)) / px(cell_width)) as u16).clamp(12, 512);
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
        let command = pane.command.is_some();
        let caret = (active && !command).then(|| {
            let handle = focus.clone();
            let input = cx.entity();
            let (row, col) = grid.as_ref().map(|g| g.cursor).unwrap_or_default();
            let indent = row_indents.get(row).copied().unwrap_or_default();
            div()
                .absolute()
                .left(px(number_width + indent.caret_x(col, cell_width, gutter)))
                .top(px(row as f32 * ROW_HEIGHT + (ROW_HEIGHT - TEXT_HEIGHT) / 2.))
                .when(self.ime.owns(id), |layer| {
                    layer
                        .bg(rgb(0xb8dfff))
                        .text_color(rgb(0x000000))
                        .child(self.ime.marked.clone())
                })
                .child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, cx| {
                            window.handle_input(
                                &handle,
                                gpui::ElementInputHandler::new(bounds, input),
                                cx,
                            );
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(cell_width))
                    .h(px(TEXT_HEIGHT)),
                )
        });
        let listing_marks = grid
            .as_ref()
            .filter(|_| !pane.offline && !command)
            .map(|grid| ListingMarks::for_grid(grid, &snapshot))
            .unwrap_or_default();
        let split = self
            .layout
            .as_ref()
            .is_some_and(|layout| matches!(layout.visible(id), PaneLayout::Split { .. }));
        let show_header = split
            || self.font.warning
            || pane.filtered
            || pane.offline
            || listing_marks.summary_count().is_some();
        let show_status = !self.compact_chrome();
        let header_title = format!(
            "{}{}{}{}{}",
            if self.font.warning {
                "[Font fallback] "
            } else {
                ""
            },
            if pane.filtered { "[Filter] " } else { "" },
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
        );
        let header = div()
            .relative()
            .px_2()
            .py_1()
            .bg(rgb(palette.header))
            .text_color(rgb(palette.chrome_text(focused)))
            .when(focused, |header| {
                header.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(8.))
                        .w(px(28.))
                        .h(px(2.))
                        .bg(rgb(palette.focus)),
                )
            });
        let header = if let Some(count) = listing_marks.summary_count() {
            header
                .flex()
                .gap_2()
                .overflow_hidden()
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .child(format!("{count} marked")),
                )
                .child(div().min_w_0().truncate().child(header_title))
        } else {
            header.child(header_title)
        };
        div()
            .id(("workspace-pane", id.get()))
            .track_focus(&focus)
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .when(split, |p| p.border_1().border_color(rgb(palette.border)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.has_modal() {
                        return;
                    }
                    this.preview.focused = false;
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
                let before = this.preview.width;
                if !this.dialogs.is_open() && this.preview.key(&event.keystroke) {
                    if before != this.preview.width {
                        this.remember_preview();
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.has_modal() {
                    return;
                }
                if this.workspace.active != Some(id) || this.workspace.ime.composing() {
                    cx.stop_propagation();
                    return;
                }
                // Consumed GPUI Windows accelerators skip TranslateMessage.
                // Leave unhandled IME/packet keys for EntityInputHandler.
                if let Some(command) = editor_key(&event.keystroke) {
                    if let Some(pane) = this.workspace.panes.get(&id) {
                        let _ = pane.engine.send(command);
                    }
                    cx.stop_propagation();
                }
            }))
            .when(show_header, |p| p.child(header))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .bg(rgb(palette.workspace))
                    .font_family(self.font.family.clone())
                    .text_size(px(15.))
                    .child(hitbox)
                    .children(grid.into_iter().flat_map(|grid| {
                        let row_count = grid.rows.len();
                        let mut rendered = Vec::with_capacity(row_count);
                        for (y, row) in grid.rows.iter().enumerate() {
                            let indent = row_indents.get(y).copied().unwrap_or_default();
                            let line_index = painted
                                .filter(|&(_, _, count)| y < count)
                                .map(|(_, first, _)| first + y);
                            // The buffer's viewport may no longer name the painted cells
                            // after a native fold, horizontal scroll or :set number.
                            let entry = line_index.and_then(|i| {
                                displayed_entry(row, &snapshot.lines.get(i)?.text, indent)
                            });
                            let index = line_index
                                .filter(|_| !snapshot.dirty && !pane.offline && entry.is_some());
                            let number = line_index
                                .filter(|_| {
                                    entry.is_some()
                                        && painted.is_some_and(|(_, first, count)| {
                                            grid.cursor.0 < count
                                                && first + grid.cursor.0 == snapshot.cursor.line
                                        })
                                })
                                .map(|i| listing_number(i, snapshot.cursor.line).to_string());
                            let info = index.and(entry).and_then(|(id, name, directory)| {
                                Some((pane.infos.get(&id)?, name, directory))
                            });
                            if line_index.is_none()
                                && painted.is_some()
                                && row.first().is_some_and(|c| c.text.as_ref() == "~")
                                && row[1..].iter().all(|c| c.text.as_ref() == " ")
                            {
                                // Keep the slot (including mouse coordinates), omit the
                                // read-only Neovim end-of-buffer decoration on the canvas.
                                rendered.push(div().h(px(ROW_HEIGHT)).flex_none());
                                continue;
                            }
                            let signal = RowSignal::new(
                                active
                                    && window.is_window_active()
                                    && !command
                                    && !pane.offline
                                    && snapshot.mode == fyler_core::editor::Mode::Normal
                                    && grid.cursor.0 == y,
                                listing_marks.contains(y),
                            );
                            let default_paint =
                                palette.cell(GridColors::default(), signal, focused, false);
                            let default_caret = if active && grid.cursor.0 == y {
                                Some(palette.cell(GridColors::default(), signal, focused, true))
                            } else {
                                None
                            };
                            type Run = (u32, u32, String, usize);
                            let mut leading: Vec<Run> = Vec::new();
                            let mut runs: Vec<Run> = Vec::new();
                            for (x, cell) in row.iter().enumerate() {
                                let attributes = grid
                                    .colors
                                    .get(&cell.highlight)
                                    .copied()
                                    .unwrap_or_default();
                                let caret = active && grid.cursor == (y, x);
                                let (fg, bg) = if attributes == GridColors::default() {
                                    if caret {
                                        default_caret.unwrap_or(default_paint)
                                    } else {
                                        default_paint
                                    }
                                } else {
                                    palette.cell(attributes, signal, focused, caret)
                                };
                                let runs = if x < indent.editor_cells {
                                    &mut leading
                                } else {
                                    &mut runs
                                };
                                // An empty grid cell is the continuation of a wide
                                // glyph. Include it in the same run even at the cursor.
                                if let Some((_, _, text, cells)) =
                                    runs.last_mut().filter(|(last_fg, last_bg, _, _)| {
                                        cell.text.is_empty() || (*last_fg == fg && *last_bg == bg)
                                    })
                                {
                                    *cells += 1;
                                    text.push_str(&cell.text);
                                } else {
                                    runs.push((fg, bg, cell.text.to_string(), 1));
                                }
                            }
                            let badge = index
                                .and_then(|i| snapshot.lines.get(i))
                                .and_then(|line| GitBadge::for_line(&line.text, &pane.badges));
                            let decoration = index.and_then(|i| {
                                crate::shell_icons::key(
                                    id,
                                    snapshot.changedtick,
                                    snapshot.lines.get(i)?,
                                    snapshot.lines.get(i + 1),
                                    &pane.infos,
                                )
                            });
                            let icon = div()
                                .w(px(ICON_WIDTH))
                                .h(px(ROW_HEIGHT))
                                .relative()
                                .flex_none()
                                .flex()
                                .justify_center()
                                .items_center()
                                .when_some(decoration, |slot, (key, cloud)| {
                                    let folder = matches!(
                                        key,
                                        fyler_core::shell_menu::ShellIcon::Folder { .. }
                                    );
                                    let native = self
                                        .icons
                                        .borrow_mut()
                                        .lookup(key, std::time::Instant::now());
                                    let slot = if let Some(image) = native {
                                        slot.child(gpui::img(image).size(px(22.)))
                                    } else {
                                        slot.child(
                                            div()
                                                .w(px(if folder { 14. } else { 10. }))
                                                .h(px(if folder { 10. } else { 13. }))
                                                .border_1()
                                                .border_color(rgb(if folder {
                                                    0xd8bc7a
                                                } else {
                                                    0x8da5b8
                                                }))
                                                .rounded_sm(),
                                        )
                                    };
                                    slot.when(cloud, |slot| {
                                        slot.child(
                                            div()
                                                .absolute()
                                                .right_0()
                                                .bottom_0()
                                                .size(px(6.))
                                                .rounded_full()
                                                .bg(rgb(0x6dc9ff)),
                                        )
                                    })
                                })
                                .when(signal.has_mark(), |slot| {
                                    slot.child(
                                        div()
                                            .absolute()
                                            .top(px(2.))
                                            .right(px(1.))
                                            .size(px(4.))
                                            .bg(rgb(palette.mark)),
                                    )
                                });
                            let color = match badge {
                                Some(GitBadge::Modified | GitBadge::Renamed) => 0xf2ce75,
                                Some(GitBadge::Added) => 0x85e0a3,
                                Some(GitBadge::Deleted | GitBadge::Conflicted) => 0xff7878,
                                _ => 0x95adbd,
                            };
                            let paint_runs = |runs: Vec<Run>, width: f32| {
                                runs.into_iter().map(move |(fg, bg, text, cells)| {
                                    div()
                                        .flex_none()
                                        .w(px(cells as f32 * width))
                                        .whitespace_nowrap()
                                        .when(bg != palette.row(signal), |run| run.bg(rgb(bg)))
                                        .text_color(rgb(fg))
                                        .child(text)
                                })
                            };
                            rendered.push(
                                div()
                                    .relative()
                                    .h(px(ROW_HEIGHT))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .overflow_hidden()
                                    .rounded(px(9.))
                                    .bg(rgb(palette.row(signal)))
                                    .child(
                                        div()
                                            .flex_none()
                                            .w(px(number_width))
                                            .px_1()
                                            .text_center()
                                            .font_family("Segoe UI")
                                            .text_size(px(14.))
                                            .text_color(rgb(if signal.has_cursor() {
                                                palette.text
                                            } else {
                                                palette.muted
                                            }))
                                            .truncate()
                                            .children(number),
                                    )
                                    .children(paint_runs(leading, indent.indent_cell_width()))
                                    .children((0..indent.depth).map(|level| {
                                        div()
                                            .absolute()
                                            .top_0()
                                            .left(px(number_width + GridIndent::guide_x(level)))
                                            .w(px(1.))
                                            .h(px(ROW_HEIGHT))
                                            .bg(rgb(palette.border))
                                    }))
                                    .child(icon)
                                    .when(git_width > 0., |r| {
                                        r.child(
                                            div()
                                                .flex_none()
                                                .w(px(git_width))
                                                .text_color(rgb(color))
                                                .child(
                                                    badge.map(GitBadge::character).unwrap_or(" "),
                                                ),
                                        )
                                    })
                                    .children(paint_runs(runs, cell_width))
                                    .when_some(
                                        info.filter(|_| details != DetailColumns::None),
                                        |row, (info, name, directory)| {
                                            row.child(
                                                listing_details(
                                                    details, info, name, directory, palette, signal,
                                                )
                                                .right(px(END_PAD)),
                                            )
                                        },
                                    )
                                    .when(signal.has_cursor(), |row| {
                                        row.child(
                                            div()
                                                .absolute()
                                                .inset_0()
                                                .rounded(px(9.))
                                                .border_1()
                                                .border_color(rgb(palette.cursor_border)),
                                        )
                                    }),
                            );
                        }
                        rendered
                    }))
                    .children(caret),
            )
            .when(show_status, |p| {
                p.child(
                    div()
                        .relative()
                        .px_2()
                        .py_1()
                        .font_family(self.font.family.clone())
                        .text_size(px(15.))
                        .bg(rgb(palette.header))
                        .text_color(rgb(palette.chrome_text(focused)))
                        .flex()
                        .justify_between()
                        .child(div().min_w_0().truncate().child(left))
                        .child(div().pl_2().flex_none().child(right)),
                )
            })
            .into_any_element()
    }
}

/// Paint only cached, attested details in the space excluded from grid resizing.
fn listing_details(
    columns: DetailColumns,
    info: &fyler_core::fileinfo::FileInfo,
    name: &str,
    directory: bool,
    palette: Palette,
    signal: RowSignal,
) -> gpui::Div {
    let cell = |width, text: String| div().w(px(width)).flex_none().px_1().truncate().child(text);
    div()
        .absolute()
        .top_0()
        .h_full()
        .w(px(columns.width()))
        .flex()
        .items_center()
        .font_family("Segoe UI")
        .text_size(px(13.))
        .bg(rgb(palette.row(signal)))
        .text_color(rgb(if signal.has_cursor() {
            palette.text
        } else {
            palette.muted
        }))
        .child(cell(
            DetailColumns::DATE,
            info.modified.clone().unwrap_or_default(),
        ))
        .when(columns == DetailColumns::All, |meta| {
            meta.child(cell(DetailColumns::KIND, listing_kind(name, directory)))
        })
        .child(
            cell(
                DetailColumns::SIZE,
                info.size
                    .map(fyler_core::fileinfo::human_readable_size)
                    .unwrap_or_default(),
            )
            .text_right(),
        )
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
        key if key.starts_with('f') && key.len() > 1 => {
            let n = key[1..].parse::<u8>().ok()?;
            Key::F((1..=24).contains(&n).then_some(n)?)
        }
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
