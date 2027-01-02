use crate::design_tokens::{color, geometry};
#[path = "shell_ui.rs"]
mod shell_ui;
#[path = "studio_chrome.rs"]
mod studio_chrome;
use super::components::workspace as ui;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use fyler_core::{
    EditorCommand, EditorEngine, EditorEvent, EntryId, PaneId, PaneLayout,
    editor::{CmdlineState, EditorSnapshot, Key, KeyInput, Mode, Modifiers},
    gitstatus::GitBadge,
    grid::GridColors,
    pane::SplitDirection,
    shell_menu::{ShellIcon, ShellSelection},
};
use fyler_gui::app::{GuiAction, GuiEvent, GuiOptions, TreeRowClickKind};
use gpui::{
    AnyElement, Context, MouseButton, Pixels, Point, Window, canvas, div, prelude::*, px, relative,
    rgb,
};

use crate::grid_font::{Fonts, GridFont};
use crate::{
    listing_viewport::{ListingViewport, ROW_HEIGHT, TEXT_HEIGHT, WheelRemainder},
    workspace_palette::{
        DetailColumns, GridIndent, ListingMarks, Palette, RowSignal, displayed_entry,
        listing_number,
    },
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
    viewport: ListingViewport,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct ListingPaintKey {
    active: bool,
    focused: bool,
    command: bool,
    offline: bool,
    row_count: usize,
}

#[derive(Clone)]
struct CachedGridRow {
    indent: GridIndent,
    leading: Vec<ui::GridTextRun>,
    runs: Vec<ui::GridTextRun>,
}

#[derive(Clone)]
struct ListingPaint {
    key: ListingPaintKey,
    grid: Arc<fyler_core::grid::Grid>,
    snapshot: Arc<EditorSnapshot>,
    rows: Arc<[CachedGridRow]>,
}

impl ListingPaint {
    fn build(
        grid: Arc<fyler_core::grid::Grid>,
        snapshot: Arc<EditorSnapshot>,
        key: ListingPaintKey,
        painted: Option<(u64, usize, usize)>,
        palette: Palette,
        listing_marks: &ListingMarks,
    ) -> Self {
        let ListingPaintKey {
            active,
            focused,
            command,
            offline,
            row_count,
        } = key;
        let insert = snapshot.mode == Mode::Insert;
        let rows: Arc<[CachedGridRow]> = grid
            .rows
            .iter()
            .take(row_count)
            .enumerate()
            .map(|(y, row)| {
                let raw_line = painted
                    .filter(|&(_, _, count)| y < count)
                    .map(|(_, first, _)| first + y)
                    .and_then(|line| snapshot.lines.get(line).map(|raw| (line, raw)));
                let indent = raw_line.map_or_else(GridIndent::default, |(line, raw)| {
                    if insert && grid.cursor.0 == y && snapshot.cursor.line == line {
                        GridIndent::for_insert_row(
                            row,
                            &raw.text,
                            snapshot.cursor.col,
                            grid.cursor.1,
                        )
                    } else {
                        GridIndent::for_row(row, &raw.text)
                    }
                });
                let signal = RowSignal::new(
                    focused
                        && !command
                        && !offline
                        && snapshot.mode == Mode::Normal
                        && grid.cursor.0 == y,
                    listing_marks.contains(y),
                );
                let default_paint = palette.cell(GridColors::default(), signal, focused, false);
                let default_caret = if !insert && active && grid.cursor.0 == y {
                    Some(palette.cell(GridColors::default(), signal, focused, true))
                } else {
                    None
                };
                let mut leading: Vec<(u32, u32, String, usize)> = Vec::new();
                let mut runs: Vec<(u32, u32, String, usize)> = Vec::new();
                for (x, cell) in row.iter().enumerate() {
                    let attributes = grid
                        .colors
                        .get(&cell.highlight)
                        .copied()
                        .unwrap_or_default();
                    let caret = !insert && active && grid.cursor == (y, x);
                    let (fg, bg) = if attributes == GridColors::default() {
                        if caret {
                            default_caret.unwrap_or(default_paint)
                        } else {
                            default_paint
                        }
                    } else {
                        palette.cell(attributes, signal, focused, caret)
                    };
                    let target = if x < indent.editor_cells {
                        &mut leading
                    } else {
                        &mut runs
                    };
                    if let Some((_, _, text, cells)) =
                        target.last_mut().filter(|(last_fg, last_bg, _, _)| {
                            cell.text.is_empty() || (*last_fg == fg && *last_bg == bg)
                        })
                    {
                        *cells += 1;
                        text.push_str(&cell.text);
                    } else {
                        target.push((fg, bg, cell.text.to_string(), 1));
                    }
                }
                CachedGridRow {
                    indent,
                    leading: leading
                        .into_iter()
                        .map(|(fg, bg, text, cells)| (fg, bg, text.into(), cells))
                        .collect(),
                    runs: runs
                        .into_iter()
                        .map(|(fg, bg, text, cells)| (fg, bg, text.into(), cells))
                        .collect(),
                }
            })
            .collect();
        Self {
            key,
            grid,
            snapshot,
            rows,
        }
    }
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
    collapsed: HashSet<EntryId>,
    clean_icon_tick: Rc<Cell<Option<u64>>>,
    draft_icon_ids: Rc<RefCell<crate::shell_icons::DraftIds>>,
    grid_size: Rc<Cell<Option<(u16, u16)>>>,
    viewport: Rc<Cell<Option<ListingViewport>>>,
    detail_columns: Rc<Cell<DetailColumns>>,
    wheel: WheelRemainder,
    listing_paint: RefCell<Option<ListingPaint>>,
}

pub(super) struct Workspace {
    pub(super) ime: crate::ime::Composition,
    pub(super) insert_blink: crate::insert_caret::Blink,
    panes: BTreeMap<PaneId, Pane>,
    layout: Option<PaneLayout>,
    active: Option<PaneId>,
    options: GuiOptions,
    fonts: Rc<RefCell<Fonts>>,
    font: GridFont,
    anchor_open: bool,
    anchor_focus: gpui::FocusHandle,
    anchor_selected: usize,
    anchor_scroll: gpui::ScrollHandle,
    anchor_keys: crate::anchor_keys::Chord,
    bounds: Rc<RefCell<BTreeMap<PaneId, PaintedPane>>>,
    shell_ui: shell_ui::ShellUi,
    icons: RefCell<crate::shell_icons::Cache<Arc<gpui::RenderImage>>>,
    drag: Option<RowDrag>,
}

impl Workspace {
    pub(super) fn mirror(&self, cx: &mut Context<super::WorkspaceWindow>) -> Self {
        let mut copy = Self::with_fonts(
            self.options.clone(),
            self.fonts.clone(),
            self.font.clone(),
            cx.focus_handle(),
        );
        for (&id, pane) in &self.panes {
            copy.panes.insert(
                id,
                Pane {
                    focus: cx.focus_handle(),
                    grid_size: Rc::default(),
                    viewport: Rc::default(),
                    wheel: WheelRemainder::default(),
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
    pub(super) fn insert_caret_target(&self, id: PaneId) -> Option<crate::insert_caret::Target> {
        let pane = self.panes.get(&id)?;
        let snapshot = pane.engine.snapshot();
        if pane.offline
            || pane.command.is_some()
            || self.ime.owns(id)
            || snapshot.mode != fyler_core::editor::Mode::Insert
        {
            return None;
        }
        let grid = pane.engine.grid()?;
        let (row, col) = grid.cursor;
        grid.rows.get(row)?.get(col)?;
        Some(crate::insert_caret::Target {
            pane: id,
            revision: snapshot.revision,
            cell: grid.cursor,
        })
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
        Self::with_fonts(
            options,
            Rc::new(RefCell::new(fonts)),
            font,
            cx.focus_handle(),
        )
    }

    fn with_fonts(
        options: GuiOptions,
        fonts: Rc<RefCell<Fonts>>,
        font: GridFont,
        anchor_focus: gpui::FocusHandle,
    ) -> Self {
        Self {
            fonts,
            font,
            ime: Default::default(),
            insert_blink: Default::default(),
            panes: BTreeMap::new(),
            layout: None,
            active: None,
            anchor_open: false,
            anchor_focus,
            anchor_selected: 0,
            anchor_scroll: Default::default(),
            anchor_keys: Default::default(),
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
                        collapsed: HashSet::new(),
                        clean_icon_tick: Rc::default(),
                        draft_icon_ids: Rc::default(),
                        grid_size: Rc::default(),
                        viewport: Rc::default(),
                        wheel: WheelRemainder::default(),
                        detail_columns: Rc::default(),
                        listing_paint: RefCell::default(),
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
                let anchor_keeps_focus = self.active == Some(active)
                    && self.anchor_open
                    && self.anchor_focus.is_focused(window);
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
                // The right-click itself requests focus before querying its
                // own pane. Do not cancel that menu when focus acknowledges it.
                if self.active == Some(active) || self.shell_ui.owner() != Some(active) {
                    self.shell_ui.close();
                }
                self.layout = Some(layout);
                self.active = Some(active);
                self.drag = None;
                self.bounds.borrow_mut().clear();
                if !anchor_keeps_focus && let Some(pane) = self.panes.get(&active) {
                    window.focus(&pane.focus, cx);
                }
            }
            GuiEvent::ReloadOptions(options) => {
                self.font = self
                    .fonts
                    .borrow_mut()
                    .select(options.font_path.as_deref(), cx.text_system());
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
            GuiEvent::CollapsedDirs { pane_id, dirs } => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.collapsed = dirs;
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
                        pane.collapsed.clear();
                        pane.clean_icon_tick.set(None);
                        pane.draft_icon_ids.borrow_mut().update(None);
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
            } => {
                self.shell_ui.receive(pane_id, request, entries);
            }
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

    pub(super) fn context_key(
        this: &mut super::WorkspaceWindow,
        key: &gpui::Keystroke,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> bool {
        let was_open = this.workspace.shell_ui.is_open();
        let handled = shell_ui::ShellUi::handle_key(this, key, cx);
        // Dismiss on these keys as before, but do not also open a preview or
        // change a tab on the same key that dismissed the Shell menu.
        handled || (was_open && (plain_space(key) || tab_shortcut(key).is_some()))
    }

    pub(super) fn render_context_menu(
        &self,
        window: &Window,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> Option<AnyElement> {
        if let Some(request) = self.shell_ui.pending() {
            let view = cx.entity().downgrade();
            // A pending menu paints no hitbox. Observe later presses anywhere
            // (including Win32 nonclient events) without consuming the click.
            return Some(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _| {
                        window.on_mouse_event(move |_: &gpui::MouseDownEvent, phase, _, cx| {
                            if phase == gpui::DispatchPhase::Capture {
                                let _ = view.update(cx, |this, cx| {
                                    if this.workspace.shell_ui.close_request(request) {
                                        cx.notify();
                                    }
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_full()
                .into_any_element(),
            );
        }
        self.shell_ui.render(window, cx)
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
    pub(super) fn browse_preview(
        &self,
        queued: Option<&crate::preview::BrowseCursor>,
        fixed: Option<&crate::preview::Target>,
        direction: crate::preview::BrowseDirection,
    ) -> Option<crate::preview::BrowseCursor> {
        let pane = self.active?;
        let state = self.panes.get(&pane)?;
        if state.offline || state.command.is_some() {
            return None;
        }
        crate::preview::browse_entry(
            state.engine.as_ref(),
            pane,
            &state.root,
            queued,
            fixed,
            direction,
        )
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
                let line = painted
                    .viewport
                    .row_at((point.y - bounds.top()).as_f32())
                    .filter(|&row| row < painted.row_count)
                    .map(|row| painted.first_line + row);
                Some((*id, line, snapshot))
            })
    }

    fn scroll_listing(&mut self, id: PaneId, logical_pixels: f32) {
        if self.drag.is_some()
            || self.shell_ui.owner().is_some()
            || self.ime.composing()
            || !self
                .layout
                .as_ref()
                .zip(self.active)
                .is_some_and(|(layout, active)| layout.visible(active).contains(id))
        {
            return;
        }
        let Some(pane) = self.panes.get_mut(&id) else {
            return;
        };
        if pane.command.is_some()
            || !matches!(
                pane.engine.snapshot().mode,
                Mode::Normal
                    | Mode::Insert
                    | Mode::Replace
                    | Mode::Visual
                    | Mode::VisualLine
                    | Mode::VisualBlock
            )
        {
            return;
        }
        let lines = pane.wheel.push(logical_pixels);
        if lines != 0 {
            let _ = pane.engine.send(EditorCommand::ScrollViewport { lines });
        }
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

    pub(super) fn chrome_palette(&self) -> Palette {
        Palette::for_grid(
            self.active
                .and_then(|id| self.panes.get(&id))
                .and_then(|pane| pane.engine.grid())
                .map_or(Default::default(), |grid| grid.defaults),
        )
    }

    pub(super) fn render(
        &mut self,
        window: &mut Window,
        anchor_width: f32,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        self.icons
            .borrow_mut()
            .begin_frame(std::time::Instant::now(), |image| {
                let _ = window.drop_image(image);
            });
        let chrome = self.chrome_palette();
        let anchor = self
            .anchor_open
            .then(|| self.studio_anchor(chrome, anchor_width, window, cx));
        let body = self
            .layout
            .as_ref()
            .map(|layout| self.render_layout(layout, window, cx));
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
                                && !this.blocks_workspace_action()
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
        ui::workspace_shell(chrome)
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, _, cx| {
                    let Some(drag) = this.workspace.drag.take() else {
                        return;
                    };
                    if this.blocks_workspace_action()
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
            .child(
                div().flex().flex_col().flex_1().min_h_0().child(
                    ui::workspace_content()
                        .children(anchor)
                        .child(div().flex_1().min_w_0().h_full().children(body)),
                ),
            )
            .into_any_element()
    }

    pub(super) fn render_titlebar(
        &self,
        width: f32,
        maximized: bool,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> AnyElement {
        let chrome = self.chrome_palette();
        let mut tabs = ui::tab_strip(crate::titlebar_layout::tab_width(width));
        let mut has_tab = false;
        let strip: Vec<_> = match self.layout.as_ref() {
            Some(PaneLayout::Tabs(tabs)) => {
                tabs.iter().map(|tab| (tab.active, &tab.layout)).collect()
            }
            Some(layout) => self.active.map(|id| (id, layout)).into_iter().collect(),
            None => Vec::new(),
        };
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
            let name = if pane.tab.title.is_empty() {
                root.as_ref()
            } else {
                &pane.tab.title
            };
            let title = format!(
                "{}{}{}",
                if pane.tab.pinned { "◆ " } else { "" },
                name,
                if dirty { " •" } else { "" }
            );
            if has_tab {
                tabs = tabs.child(ui::tab_separator(chrome));
            }
            has_tab = true;
            tabs = tabs.child(ui::tab_item(chrome, selected).child(
                ui::tab_select_target(pane_id.get(), title).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if !this.blocks_workspace_action() && !this.workspace.ime.composing() {
                            this.send(GuiAction::RequestPaneFocus { pane_id });
                        }
                        cx.stop_propagation();
                    },
                )),
            ));
        }
        ui::tab_toolbar(chrome)
            .child(tabs)
            .child(super::caption::drag_gap())
            .child(super::caption::buttons(chrome, maximized))
            .into_any_element()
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
                let divider = self.chrome_palette().structure;
                let child = |element, fraction: f32, second: bool| {
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .min_h_0()
                        .flex_shrink_0()
                        .flex_basis(relative(fraction))
                        .when(second, |child| {
                            child
                                .border_color(rgb(divider))
                                .when(vertical, |child| child.border_t_1())
                                .when(!vertical, |child| child.border_l_1())
                        })
                        .child(element)
                };
                div()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .when(vertical, |parent| parent.flex_col())
                    .children([
                        child(self.render_layout(first, window, cx), *ratio, false),
                        child(self.render_layout(second, window, cx), 1. - ratio, true),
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
        if !snapshot.dirty && !pane.offline {
            pane.clean_icon_tick.set(Some(snapshot.changedtick));
        }
        pane.draft_icon_ids
            .borrow_mut()
            .update(snapshot.dirty.then_some(&snapshot.lines));
        let active = self.active == Some(id);
        let focused = active && window.is_window_active() && pane.focus.is_focused(window);
        let palette = Palette::for_grid(
            grid.as_ref()
                .map_or(Default::default(), |grid| grid.defaults),
        );
        let bounds_map = Rc::clone(&self.bounds);
        let last_size = Rc::clone(&pane.grid_size);
        let viewport_state = pane.viewport.clone();
        let viewport = viewport_state.get();
        let engine = Arc::clone(&pane.engine);
        // The decoration column never enters the editable buffer or the IME range.
        const ICON_WIDTH: f32 = geometry::LIST_ICON_SLOT;
        // Keep the grid, click coordinates and IME anchor on exactly the
        // same origin. Layout changes resize the editor, not its contents.
        let columns_state = pane.detail_columns.clone();
        let details = if snapshot.dirty || pane.offline {
            DetailColumns::None
        } else {
            columns_state.get()
        };
        let digits = snapshot.lines.len().max(1).ilog10() as f32 + 1.;
        let number_width = (digits * cell_width + geometry::NUMBER_GUTTER_PADDING)
            .max(geometry::NUMBER_GUTTER_MIN);
        const END_PAD: f32 = geometry::LIST_EDGE_PADDING;
        let git_width = if pane.branch.is_some() || !pane.badges.is_empty() {
            2. * cell_width
        } else {
            0.
        };
        let gutter = git_width + ICON_WIDTH;
        let fixed_extras = number_width + gutter + END_PAD;
        let row_extras = fixed_extras + details.width();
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
        let insert = snapshot.mode == Mode::Insert;
        let command = pane.command.is_some();
        let listing_marks = grid
            .as_ref()
            .filter(|_| !pane.offline && !command)
            .map(|grid| ListingMarks::for_grid(grid, &snapshot))
            .unwrap_or_default();
        let row_count = grid.as_ref().map_or(0, |grid| {
            viewport.map_or(grid.rows.len(), |list| {
                grid.rows.len().min(usize::from(list.visible_rows()))
            })
        });
        let cached_rows = grid.as_ref().map_or_else(
            || Arc::<[CachedGridRow]>::from([]),
            |grid| {
                let key = ListingPaintKey {
                    active,
                    focused,
                    command,
                    offline: pane.offline,
                    row_count,
                };
                let mut cache = pane.listing_paint.borrow_mut();
                if cache.as_ref().is_none_or(|paint| {
                    paint.key != key
                        || !Arc::ptr_eq(&paint.grid, grid)
                        || !Arc::ptr_eq(&paint.snapshot, &snapshot)
                }) {
                    *cache = Some(ListingPaint::build(
                        Arc::clone(grid),
                        Arc::clone(&snapshot),
                        key,
                        painted,
                        palette,
                        &listing_marks,
                    ));
                }
                cache.as_ref().map_or_else(
                    || Arc::<[CachedGridRow]>::from([]),
                    |paint| Arc::clone(&paint.rows),
                )
            },
        );
        // Measure the whole pane, independent of the inset we apply. Measuring
        // the inset listing instead would feed the previous padding back into
        // the next layout and make the margins oscillate after resizing.
        let pane_measure = canvas(
            move |bounds, window, _| {
                let list = ListingViewport::for_height(
                    bounds.size.height.as_f32() - geometry::BREADCRUMB_HEIGHT,
                );
                if viewport_state.replace(Some(list)) != Some(list) {
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let hitbox = canvas(
            move |bounds, window, _| {
                let measured =
                    DetailColumns::for_width(bounds.size.width.as_f32(), fixed_extras, cell_width);
                if columns_state.replace(measured) != measured {
                    // A refresh requested while GPUI is painting is ignored.
                    // Only schedule a frame on a tier transition (not each paint).
                    window.request_animation_frame();
                }
                let measured_viewport = ListingViewport::for_height(bounds.size.height.as_f32());
                if let Some((revision, first_line, row_count)) = painted {
                    let drawn_viewport = viewport.unwrap_or(measured_viewport);
                    bounds_map.borrow_mut().insert(
                        id,
                        PaintedPane {
                            bounds,
                            revision,
                            first_line,
                            // When flex layout has just changed, only rows from
                            // both this paint and the measured clip are addressable.
                            row_count: row_count
                                .min(usize::from(drawn_viewport.visible_rows()))
                                .min(usize::from(measured_viewport.visible_rows())),
                            viewport: drawn_viewport,
                        },
                    );
                } else {
                    bounds_map.borrow_mut().remove(&id);
                }
                let columns = (((bounds.size.width - px(row_extras)) / px(cell_width)) as u16)
                    .clamp(geometry::GRID_MIN_COLUMNS, 512);
                let rows = measured_viewport.grid_rows();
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
        let cursor_row = grid.as_ref().map_or(0, |grid| grid.cursor.0);
        let caret_visible =
            viewport.is_none_or(|list| cursor_row < usize::from(list.visible_rows()));
        let caret = (active && !command && caret_visible).then(|| {
            let handle = focus.clone();
            let input = cx.entity();
            let (row, col) = grid.as_ref().map(|g| g.cursor).unwrap_or_default();
            let indent = cached_rows
                .get(row)
                .map_or_else(GridIndent::default, |row| row.indent);
            let row_height = viewport.map_or(ROW_HEIGHT, |list| list.row_height(row));
            div()
                .absolute()
                .left(px(number_width + indent.caret_x(col, cell_width, gutter)))
                .top(px(row as f32 * ROW_HEIGHT + (row_height - TEXT_HEIGHT) / 2.))
                .when(
                    insert && focused && self.insert_blink.visible_in(id),
                    |layer| {
                        layer.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .w(px(geometry::INSERT_CARET_WIDTH))
                                .h(px(TEXT_HEIGHT))
                                .bg(rgb(palette.focus)),
                        )
                    },
                )
                .when(self.ime.owns(id), |layer| {
                    layer
                        .bg(rgb(color::IME_BACKGROUND))
                        .text_color(rgb(color::IME_TEXT))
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
        let split_visible =
            self.active
                .zip(self.layout.as_ref())
                .is_some_and(|(active, layout)| {
                    matches!(layout.visible(active), PaneLayout::Split { .. })
                });
        let mut header_details = Vec::new();
        if pane.filtered {
            header_details.push("Filter".into());
        }
        if let Some(branch) = &pane.branch {
            header_details.push(branch.clone());
        }
        // Messages from inactive panes (or an active command line) must
        // not disappear with the optional per-pane statusline.
        if !active || pane.command.is_some() {
            if snapshot.dirty {
                header_details.push("Modified".into());
            }
            if let Some(message) = &pane.message {
                header_details.push(message.clone());
            }
        }
        if pane.offline {
            header_details.push(format!("Offline · {} unreadable", pane.unreadable));
        }
        // Only show a summary when a painted selection cannot represent every marked row.
        if let Some(count) = listing_marks.summary_count() {
            header_details.push(format!("{count} marked"));
        }
        let detail_tone =
            if header_details.len() == 1 && header_details.first() == pane.branch.as_ref() {
                palette.breadcrumb_text(false)
            } else {
                palette.breadcrumb_text(focused)
            };
        let header = ui::breadcrumb_toolbar(palette, focused, split_visible && focused)
            .child(self.breadcrumbs(id, palette, cx))
            .when(!header_details.is_empty(), |header| {
                header.child(
                    div()
                        .min_w_0()
                        .max_w(relative(geometry::PANE_HEADER_DETAIL_MAX_FRACTION))
                        .truncate()
                        .text_color(rgb(detail_tone))
                        .child(header_details.join(" · ")),
                )
            });
        ui::pane_shell(id.get(), &focus)
            .relative()
            .bg(rgb(palette.workspace))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.blocks_workspace_action() {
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
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if this.blocks_workspace_action() || this.workspace.ime.composing() {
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
                    let (request, query) = this.workspace.shell_ui.open(
                        pane,
                        selection,
                        snapshot.changedtick,
                        line.unwrap_or_default(),
                        event.position,
                    );
                    this.send(query);
                    shell_ui::ShellUi::schedule_fallback(pane, request, window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                if event.is_right_click()
                    || RowDrag::defers_click(&mut this.workspace.drag, event)
                    || this.blocks_workspace_action()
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
                if !this.dialogs.is_open() && this.preview.key(&event.keystroke) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if this.has_modal() {
                    return;
                }
                if this.operation_in_flight() {
                    let stroke = &event.keystroke;
                    if this.workspace.active == Some(id)
                        && !this.workspace.ime.composing()
                        && stroke.modifiers.number_of_modifiers() == 0
                        && let Some(pane) = this.workspace.panes.get(&id)
                    {
                        let snapshot = pane.engine.snapshot();
                        if snapshot.mode == fyler_core::editor::Mode::Normal
                            && !snapshot.lines.is_empty()
                        {
                            let page = pane
                                .engine
                                .grid()
                                .map_or(8, |grid| grid.rows.len().saturating_sub(1).max(1));
                            let line = snapshot.cursor.line;
                            let target = match stroke.key.as_str() {
                                "up" => Some(line.saturating_sub(1)),
                                "down" => Some(line.saturating_add(1)),
                                "pageup" => Some(line.saturating_sub(page)),
                                "pagedown" => Some(line.saturating_add(page)),
                                _ => None,
                            };
                            if let Some(target) = target {
                                // Only move the cursor: do not execute a user
                                // mapping (even an arrow can be remapped).
                                let _ = pane.engine.send(EditorCommand::SetCursorLine(
                                    target.min(snapshot.lines.len() - 1),
                                ));
                            }
                        }
                    }
                    cx.stop_propagation();
                    return;
                }
                if this.workspace.active != Some(id) || this.workspace.ime.composing() {
                    cx.stop_propagation();
                    return;
                }
                let stroke = &event.keystroke;
                let tab_action = if event.prefer_character_input {
                    None
                } else {
                    tab_shortcut(stroke)
                };
                if (this.preview.focused || this.dialogs.review_pending())
                    && (plain_space(stroke) || tab_action.is_some())
                {
                    cx.stop_propagation();
                    return;
                }
                if !this.blocks_workspace_action()
                    && let Some(action) = tab_action
                    && let Some(pane) = this.workspace.panes.get(&id)
                    && crate::workspace_shortcuts::allows_tab_action(
                        &pane.engine.snapshot().mode,
                        pane.command.is_some(),
                    )
                {
                    // Don't close a succession of tabs when Ctrl+W is held.
                    if action != fyler_core::pane::PaneAction::TabClose || !event.is_held {
                        this.send(GuiAction::Editor {
                            pane_id: id,
                            event: EditorEvent::PaneAction(action),
                        });
                    }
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
            .child(pane_measure)
            .child(header.mt(px(viewport.map_or(0., |list| list.edge_inset))))
            .child(
                ui::pane_listing(palette, self.font.family.clone())
                    .on_scroll(cx.listener(move |this, event: &gpui::ScrollEvent, _, cx| {
                        let vertical = event.delta.pixel_delta(px(ROW_HEIGHT)).y.as_f32();
                        if vertical != 0. && event.modifiers.number_of_modifiers() == 0 {
                            if !this.blocks_workspace_action() {
                                this.workspace.scroll_listing(id, vertical);
                            }
                            cx.stop_propagation();
                        }
                    }))
                    .child(hitbox)
                    .children(grid.into_iter().flat_map(|grid| {
                        let row_count = viewport.map_or(grid.rows.len(), |list| {
                            grid.rows.len().min(usize::from(list.visible_rows()))
                        });
                        let mut rendered = Vec::with_capacity(row_count);
                        for (y, row) in grid.rows.iter().take(row_count).enumerate() {
                            let row_height = viewport.map_or(ROW_HEIGHT, |list| list.row_height(y));
                            let cached_row = cached_rows.get(y);
                            let indent =
                                cached_row.map_or_else(GridIndent::default, |row| row.indent);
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
                                rendered.push(div().h(px(row_height)).flex_none());
                                continue;
                            }
                            let signal = RowSignal::new(
                                focused
                                    && !command
                                    && !pane.offline
                                    && snapshot.mode == fyler_core::editor::Mode::Normal
                                    && grid.cursor.0 == y,
                                listing_marks.contains(y),
                            );
                            let leading = cached_row.map_or(&[][..], |row| row.leading.as_slice());
                            let runs = cached_row.map_or(&[][..], |row| row.runs.as_slice());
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
                                    &pane.collapsed,
                                )
                            });
                            let decoration = decoration.or_else(|| {
                                if !snapshot.dirty || pane.offline {
                                    return None;
                                }
                                crate::shell_icons::draft_key(
                                    id,
                                    pane.clean_icon_tick.get(),
                                    entry?.0,
                                    &pane.infos,
                                    &pane.collapsed,
                                    &pane.draft_icon_ids.borrow(),
                                )
                            });
                            let native_icon = decoration.map(|(key, _cloud)| {
                                let folder = match &key {
                                    ShellIcon::Folder { expanded } => Some(*expanded),
                                    _ => None,
                                };
                                let image = if snapshot.dirty
                                    && let ShellIcon::Individual { extension, .. } = &key
                                {
                                    let ready = self
                                        .icons
                                        .borrow_mut()
                                        .cached(&key, std::time::Instant::now());
                                    ready.or_else(|| {
                                        self.shell_icon(ShellIcon::FileType(extension.clone()))
                                    })
                                } else {
                                    self.shell_icon(key)
                                };
                                ui::ListingIcon { image, folder }
                            });
                            let icon = ui::listing_icon(
                                palette,
                                signal,
                                ICON_WIDTH,
                                row_height,
                                native_icon,
                            );
                            rendered.push(
                                ui::listing_row(palette, signal, row_height)
                                    .child(
                                        ui::listing_name_area()
                                            .child(ui::listing_number(
                                                palette,
                                                signal,
                                                number_width,
                                                number,
                                            ))
                                            .children(ui::grid_text_runs(
                                                leading,
                                                indent.indent_cell_width(),
                                                palette.row(signal),
                                            ))
                                            .children((0..indent.depth).map(|level| {
                                                div()
                                                    .absolute()
                                                    .top_0()
                                                    .left(px(
                                                        number_width + GridIndent::guide_x(level)
                                                    ))
                                                    .w(px(geometry::INDENT_GUIDE_WIDTH))
                                                    .h(px(row_height))
                                                    .bg(rgb(palette.structure))
                                            }))
                                            .child(icon)
                                            .when(git_width > 0., |r| {
                                                r.child(
                                                    div()
                                                        .flex_none()
                                                        .w(px(git_width))
                                                        .text_center()
                                                        .when_some(badge, |symbol, badge| {
                                                            symbol
                                                                .text_color(rgb(
                                                                    palette.git_text(badge, signal)
                                                                ))
                                                                .child(badge.character())
                                                        }),
                                                )
                                            })
                                            .children(ui::grid_text_runs(
                                                runs,
                                                cell_width,
                                                palette.row(signal),
                                            )),
                                    )
                                    .when(details != DetailColumns::None, |row| {
                                        row.child(ui::listing_details(
                                            details, info, palette, signal,
                                        ))
                                    }),
                            );
                        }
                        rendered
                    }))
                    .children(caret),
            )
            .into_any_element()
    }
}

impl RowDrag {
    fn defers_click(pending: &mut Option<Self>, event: &gpui::ClickEvent) -> bool {
        if pending
            .as_ref()
            .is_some_and(|drag| drag.moved(event.position()))
        {
            return true;
        }
        // The pane consumes this mouse-up before the parent's drag handler sees it.
        if event.mouse_position().is_some() && event.standard_click() {
            *pending = None;
        }
        false
    }

    fn moved(&self, point: Point<Pixels>) -> bool {
        (point.x - self.start.x)
            .abs()
            .max((point.y - self.start.y).abs())
            >= px(6.)
    }
}

#[cfg(test)]
#[test]
fn consumed_double_click_does_not_keep_wheel_blocked_or_drop_a_real_drag() {
    let start = gpui::point(px(30.), px(30.));
    let click = |x, click_count| {
        gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
            down: gpui::MouseDownEvent {
                button: MouseButton::Left,
                position: start,
                click_count,
                ..Default::default()
            },
            up: gpui::MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(px(x), start.y),
                click_count,
                ..Default::default()
            },
        })
    };
    let arm = || {
        Some(RowDrag {
            pane: PaneId::new(1),
            line: 0,
            changedtick: 1,
            start,
        })
    };
    for count in [1, 2] {
        let mut pending = arm();
        assert!(!RowDrag::defers_click(&mut pending, &click(31., count)));
        assert!(
            pending.is_none(),
            "a completed click must not suppress listing wheel events"
        );
    }
    let mut pending = arm();
    assert!(RowDrag::defers_click(&mut pending, &click(36., 1)));
    assert!(
        pending.is_some(),
        "the parent mouse-up still owns a moved drag"
    );
}

fn plain_space(stroke: &gpui::Keystroke) -> bool {
    stroke.key == "space" && stroke.modifiers.number_of_modifiers() == 0
}

fn tab_shortcut(stroke: &gpui::Keystroke) -> Option<fyler_core::pane::PaneAction> {
    crate::workspace_shortcuts::tab_action(
        &stroke.key,
        stroke.modifiers.control,
        stroke.modifiers.shift,
        usize::from(stroke.modifiers.number_of_modifiers()),
    )
}

pub(super) fn editor_key(stroke: &gpui::Keystroke) -> Option<EditorCommand> {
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
