//! Named layouts and closed tabs store navigation hints, not live edits.
//! Stage every new engine first, then freeze and revalidate only the reviewed
//! panes that will close. Failed staging leaves old editors and Undo intact.
use super::*;
use anyhow::{Result, bail, ensure};
use fyler_core::pane::Tab;
use session::named::with_catalog;

fn tabs(layout: &PaneLayout, active: PaneId) -> Vec<Tab> {
    match layout {
        PaneLayout::Tabs(tabs) => tabs.clone(),
        _ => vec![Tab {
            layout: layout.clone(),
            active,
        }],
    }
}

fn keep_outside_close_scope(
    tab: &Tab,
    scope: Option<&BTreeSet<PaneId>>,
    source: PaneId,
    right: bool,
    before_source: bool,
    only: bool,
) -> bool {
    scope.is_some_and(|ids| !ids.contains(&tab.active))
        || (right && before_source)
        || (only && tab.layout.contains(source))
}

pub(super) fn pinned_first(layout: &mut PaneLayout, panes: &BTreeMap<PaneId, PaneSession>) {
    if let PaneLayout::Tabs(tabs) = layout {
        tabs.sort_by_key(|tab| !panes[&tab.active].tab.pinned);
    }
}

pub(super) fn snapshot(
    layout: &PaneLayout,
    active: PaneId,
    panes: &BTreeMap<PaneId, PaneSession>,
) -> SessionState {
    let mut state = capture_session(panes, layout.visible(active).clone(), active, None);
    state.panes.retain(|id, _| state.layout.contains(*id));
    state
}

fn translated(layout: &PaneLayout, ids: &BTreeMap<PaneId, PaneId>) -> PaneLayout {
    match layout {
        PaneLayout::Leaf(id) => PaneLayout::leaf(ids[id]),
        PaneLayout::Split {
            direction,
            ratio,
            first,
            second,
        } => PaneLayout::Split {
            direction: *direction,
            ratio: *ratio,
            first: Box::new(translated(first, ids)),
            second: Box::new(translated(second, ids)),
        },
        PaneLayout::Tabs(group) => PaneLayout::Tabs(
            group
                .iter()
                .map(|tab| Tab {
                    layout: translated(&tab.layout, ids),
                    active: ids[&tab.active],
                })
                .collect(),
        ),
    }
}

pub(super) fn details(pane: &PaneSession, restore_preview: bool) -> GuiEvent {
    GuiEvent::TabDetails {
        pane_id: pane.id,
        tab: pane.tab.clone(),
        restore_preview,
    }
}

// A prompt is a capability for one exact layout transition. Detect file
// edits, tab reorder, root navigation, renames and a concurrently changed
// catalog before discarding anything. The bang form of a Neovim command
// cannot create approval.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Review {
    pub source: PaneId,
    pub command: String,
    layout: PaneLayout,
    incoming: Option<SessionState>,
    closing: BTreeMap<PaneId, (PathBuf, u64, bool)>,
    window_scope: Option<BTreeSet<PaneId>>,
}
impl std::fmt::Display for Review {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Review unsaved changes before closing these tabs")
    }
}
impl std::error::Error for Review {}

impl Review {
    pub fn window(
        source: PaneId,
        layout: &PaneLayout,
        panes: &BTreeMap<PaneId, PaneSession>,
    ) -> Self {
        Self {
            source,
            layout: layout.clone(),
            incoming: None,
            command: String::new(),
            window_scope: None,
            closing: panes
                .iter()
                .map(|(&id, pane)| {
                    let snap = pane.engine.snapshot();
                    (id, (pane.root.clone(), snap.changedtick, snap.dirty))
                })
                .collect(),
        }
    }

    // Keep only whole tabs with at least one successful save, never the
    // interrupted tab, an unprocessed sibling, or an unrelated clean tab.
    fn completed(mut self, pending: &VecDeque<PaneId>) -> Option<Self> {
        self.incoming = None;
        self.command.clear();
        let mut succeeded = BTreeSet::new();
        for tab in tabs(&self.layout, self.source) {
            let ids = tab.layout.leaves();
            if ids
                .iter()
                .all(|id| self.closing.contains_key(id) && !pending.contains(id))
                && ids.iter().any(|id| self.closing[id].2)
            {
                succeeded.extend(ids);
            }
        }
        self.closing.retain(|id, _| succeeded.contains(id));
        (!self.closing.is_empty()).then_some(self)
    }

    fn may_retire(&self, tab: &Tab, panes: &BTreeMap<PaneId, PaneSession>) -> bool {
        self.layout.contains(tab.active)
            && self.layout.visible(tab.active) == &tab.layout
            && tab.layout.leaves().iter().all(|id| {
                let Some((root, tick, dirty)) = self.closing.get(id) else {
                    return false;
                };
                let pane = &panes[id];
                let snap = pane.engine.snapshot();
                root == &pane.root
                    && !pane.crashed
                    && !pane.tab.pinned
                    && !snap.dirty
                    && (*dirty || *tick == snap.changedtick)
                    && pane.save_controller.is_idle()
                    && !pane.save_controller.is_offline()
            })
    }

    pub fn dirty(&self) -> impl Iterator<Item = PaneId> + '_ {
        self.closing
            .iter()
            .filter_map(|(&id, (_, _, dirty))| dirty.then_some(id))
    }
    pub fn dialog(&self, token: u64) -> GuiEvent {
        GuiEvent::ReviewTabs {
            pane_id: self.source,
            token,
            operation: self.command.clone(),
            modified: self
                .dirty()
                .map(|id| format!("Pane {id} · {}", self.closing[&id].0.display()))
                .collect(),
        }
    }
    pub fn same_window(&self, book: &session::WindowBook, layout: &PaneLayout) -> bool {
        self.window_scope
            .as_ref()
            .is_none_or(|scope| book.tab_scope(layout, self.source).as_ref() == Some(scope))
    }

    pub fn current(
        &self,
        panes: &BTreeMap<PaneId, PaneSession>,
        layout: &PaneLayout,
        active: PaneId,
    ) -> bool {
        self.source == active
            && self.layout == *layout
            && self.closing.iter().all(|(id, (root, tick, dirty))| {
                panes.get(id).is_some_and(|pane| {
                    let snap = pane.engine.snapshot();
                    !pane.crashed
                        && pane.save_controller.is_idle()
                        && root == &pane.root
                        && snap.changedtick == *tick
                        && snap.dirty == *dirty
                })
            })
    }
    pub fn unchanged(&self, id: PaneId, pane: &PaneSession) -> bool {
        let snap = pane.engine.snapshot();
        self.closing.get(&id).is_some_and(|(root, tick, dirty)| {
            *dirty
                && snap.dirty
                && *tick == snap.changedtick
                && *root == pane.root
                && !pane.crashed
                && pane.save_controller.is_idle()
                && !pane.save_controller.is_offline()
        })
    }
    pub fn save_plan(
        &self,
        runtime: &tokio::runtime::Runtime,
        id: PaneId,
        pane: &mut PaneSession,
    ) -> Result<SaveFlowResult> {
        let snap = pane.engine.snapshot();
        ensure!(
            self.unchanged(id, pane) && self.closing[&id].1 == snap.changedtick,
            "Pane changed before save. Remaining saves stopped; edits kept."
        );
        let mut guard = Frozen(vec![(pane.nvim.clone(), true)]);
        ensure!(
            runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(2),
                    pane.nvim.lock_for_commit(snap.changedtick),
                )
                .await
            })??,
            "Pane changed while preparing save; edits kept."
        );
        let result = pane
            .save_controller
            .on_commit(snap.changedtick, &snap.lines);
        if matches!(result, SaveFlowResult::ShowPlan { .. }) || pane.save_controller.is_offline() {
            // SaveController now owns the read-only lifetime.
            guard.0.clear();
        }
        Ok(result)
    }
    pub fn command_event(&self) -> AppEvent {
        AppEvent::Editor(
            self.source,
            EditorEvent::Workspace {
                command: self.command.clone(),
                confirmed: false,
            },
        )
    }
    fn after_saves(&self, next: &Review) -> bool {
        self.source == next.source
            && self.command == next.command
            && self.incoming == next.incoming
            && self.window_scope == next.window_scope
            && self.layout == next.layout
            && self.closing.len() == next.closing.len()
            && self.closing.iter().all(|(id, (root, _, _))| {
                next.closing
                    .get(id)
                    .is_some_and(|(now, _, dirty)| root == now && !dirty)
            })
    }
}

pub(super) enum Approval {
    Discard(Review),
    Saved(Review),
    Partial(Review),
}

pub(super) struct Settling {
    review: Review,
    partial: bool,
    deadline: std::time::Instant,
}

impl Settling {
    pub fn new(review: Review, partial: bool) -> Self {
        Self {
            review,
            partial,
            deadline: std::time::Instant::now() + Duration::from_secs(2),
        }
    }
    pub fn ready(&self, panes: &BTreeMap<PaneId, PaneSession>) -> bool {
        std::time::Instant::now() >= self.deadline
            || self
                .review
                .dirty()
                .all(|id| panes.get(&id).is_none_or(|p| !p.engine.snapshot().dirty))
    }
    pub fn into_event(mut self, active: PaneId) -> (AppEvent, Approval) {
        if self.partial {
            // Do not reopen the original workspace or replay the interrupted
            // command. Work from the current focus, retaining it when possible.
            self.review.source = active;
            (self.review.command_event(), Approval::Partial(self.review))
        } else {
            (self.review.command_event(), Approval::Saved(self.review))
        }
    }
}

pub(super) fn interrupt(
    saving: &mut Option<Review>,
    settled: &mut Option<Settling>,
    pending: &mut VecDeque<PaneId>,
) {
    if let Some(success) = saving.take().and_then(|r| r.completed(pending)) {
        *settled = Some(Settling::new(success, true));
    }
    pending.clear();
}

// Resolve only saved directory rows, never a pending buffer name. Check
// directory identity both before staging and immediately before publishing.
struct Selected {
    path: TreePath,
    identity: fyler_core::undo::FileIdentity,
    tick: u64,
    line: usize,
}
impl Selected {
    fn from_cursor(pane: &PaneSession) -> Result<Self> {
        let snap = pane.engine.snapshot();
        ensure!(
            !pane.crashed
                && !snap.dirty
                && pane.save_controller.is_idle()
                && !pane.save_controller.is_offline(),
            "Select a directory in a clean, connected pane"
        );
        let (path, EntryKind::Dir) = pane
            .save_controller
            .resolve_line(&snap.lines, snap.cursor.line)
            .context("Select a directory")?
        else {
            bail!("Select a directory")
        };
        let identity = Self::inspect(pane, &path)?;
        Ok(Self {
            path,
            identity,
            tick: snap.changedtick,
            line: snap.cursor.line,
        })
    }
    fn inspect(pane: &PaneSession, path: &TreePath) -> Result<fyler_core::undo::FileIdentity> {
        pane.save_controller.verify_root_identity()?;
        fyler_fsops::catalog::current_candidate_identity(
            &pane.root,
            &path.components().join("/"),
            EntryKind::Dir,
            pane.save_controller.scan_options().show_hidden,
        )
        .context("Directory is unavailable")
    }
    fn check(&self, pane: &PaneSession, target: &PaneSession) -> Result<()> {
        let snap = pane.engine.snapshot();
        ensure!(
            !snap.dirty
                && self.line == snap.cursor.line
                && self.tick == snap.changedtick
                && self.identity == Self::inspect(pane, &self.path)?
                && !target.save_controller.is_offline()
                && fyler_fsops::catalog::current_root_identity(&target.root).as_ref()
                    == Some(&self.identity),
            "Directory changed during open; kept the original tab"
        );
        target.save_controller.verify_root_identity()
    }
    fn layout(&self, pane: &PaneSession, split: bool) -> SessionState {
        let id = pane.id;
        SessionState {
            layout: PaneLayout::leaf(id),
            active: id,
            secondary: None,
            window: None,
            panes: BTreeMap::from([(
                id,
                SessionPane {
                    tab: if split {
                        pane.tab.clone()
                    } else {
                        Default::default()
                    },
                    root: self.path.to_fs_path(&pane.root),
                    cursor: None,
                    expanded: Vec::new(),
                    collapsed: Vec::new(),
                    scan_options: pane.save_controller.scan_options(),
                },
            )]),
        }
    }
}

fn resize(layout: &mut PaneLayout, source: PaneId, value: &str) -> Result<()> {
    let percent = value.parse::<u8>().context("Use :FylerTab ratio 20..80")?;
    ensure!((20..=80).contains(&percent), "Use :FylerTab ratio 20..80");
    let tree = match layout {
        PaneLayout::Tabs(tabs) => {
            &mut tabs
                .iter_mut()
                .find(|t| t.layout.contains(source))
                .context("Tab closed")?
                .layout
        }
        tree => tree,
    };
    let PaneLayout::Split { ratio, .. } = tree else {
        bail!("Split the pane first")
    };
    *ratio = f32::from(percent) / 100.;
    Ok(())
}

pub(super) struct Frozen(Vec<(Arc<NvimEngine>, bool)>);
impl Frozen {
    // A disappearing root can make this pane read-only while the reload
    // guard is held. Its normal release must not undo that transition.
    pub fn keep_offline(&mut self, pane: &PaneSession) {
        if pane.save_controller.is_offline()
            && let Some((_, editable)) = self
                .0
                .iter_mut()
                .find(|(engine, _)| Arc::ptr_eq(engine, &pane.nvim))
        {
            *editable = false;
        }
    }
}
impl Drop for Frozen {
    fn drop(&mut self) {
        for (engine, modifiable) in self.0.drain(..) {
            let _ = engine.send(EditorCommand::SetModifiable(modifiable));
        }
    }
}
pub(super) fn freeze_clean(
    runtime: &tokio::runtime::Runtime,
    panes: &BTreeMap<PaneId, PaneSession>,
    closing: &[PaneId],
) -> Result<()> {
    freeze_reviewed(runtime, panes, closing, None, None, || true)
}
/// Reload can replace a buffer, just like a workspace swap. Keep these
/// gates live until all replacement commands have been queued. Never
/// acquire them for key or visual settings alone.
pub(super) fn lock_for_reload(
    runtime: &tokio::runtime::Runtime,
    panes: &BTreeMap<PaneId, PaneSession>,
    changed: &[PaneId],
) -> Result<Frozen> {
    lock_reviewed(runtime, panes, changed, None)
}
fn lock_reviewed(
    runtime: &tokio::runtime::Runtime,
    panes: &BTreeMap<PaneId, PaneSession>,
    closing: &[PaneId],
    discard: Option<&Review>,
) -> Result<Frozen> {
    let mut guard = Frozen(Vec::new());
    for id in closing {
        let pane = panes.get(id).context("Pane changed")?;
        let snap = pane.engine.snapshot();
        if let Some(review) = discard {
            ensure!(
                review
                    .closing
                    .get(id)
                    .is_some_and(|(path, tick, dirty)| path == &pane.root
                        && *tick == snap.changedtick
                        && *dirty == snap.dirty),
                "Tab changed during staging; edits kept"
            );
        }
        ensure!(
            !pane.crashed && (!snap.dirty || discard.is_some()) && pane.save_controller.is_idle(),
            "Save or discard changes before replacing the current buffer"
        );
        guard
            .0
            .push((pane.nvim.clone(), !pane.save_controller.is_offline()));
        let unchanged = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                pane.nvim.lock_for_commit(snap.changedtick),
            )
            .await
        })??;
        ensure!(unchanged, "Tab changed during review; edits kept");
    }

    Ok(guard)
}
fn freeze_reviewed(
    runtime: &tokio::runtime::Runtime,
    panes: &BTreeMap<PaneId, PaneSession>,
    closing: &[PaneId],
    discard: Option<&Review>,
    store: Option<&crate::dirty_checkpoint::Store>,
    current_scope: impl FnOnce() -> bool,
) -> Result<()> {
    let mut guard = lock_reviewed(runtime, panes, closing, discard)?;
    // The last changedtick check may wait for Neovim. Recheck ownership
    // after that wait while the editors are still frozen. A rejection drops
    // the guard and leaves all checkpoint data and editors in place.
    ensure!(
        current_scope(),
        "Window ownership changed. No tabs were closed."
    );
    // Retire only this process's checkpoints, after every engine has passed
    // the live changedtick gate. A failed retirement keeps the buffers open.
    if let (Some(review), Some(store)) = (discard, store) {
        for id in review.dirty() {
            store.retire(id.get())?;
        }
    }
    // Successful callers now remove every frozen pane from the runtime.
    guard.0.clear();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    profile: impl FnOnce() -> Result<PathBuf>,
    command: &str,
    confirmed: bool,
    source: PaneId,
    runtime: &tokio::runtime::Runtime,
    nvim_exe: &Path,
    bindings: &[KeyBinding],
    config_sort: (SortKey, bool),
    shared_ids: &Arc<Mutex<IdAllocator>>,
    events: &CountingSender<AppEvent>,
    gui: &CountingSender<GuiEvent>,
    panes: &mut BTreeMap<PaneId, PaneSession>,
    layout: &mut PaneLayout,
    active: &mut PaneId,
    last_active: &mut PaneId,
    next_id: &mut u64,
    git: &mut GitRefresher,
    catalogs: &mut CatalogService,
    closed: &mut VecDeque<SessionState>,
    approval: Option<Approval>,
    store: Option<&crate::dirty_checkpoint::Store>,
    book: &session::WindowBook,
) -> Result<()> {
    ensure!(
        source == *active && panes.contains_key(&source),
        "Select this pane first"
    );
    let command = command.trim();
    let (verb, name) = command.split_once(' ').unwrap_or((command, ""));
    let name = name.trim();
    let send = |event| {
        gui.send(event)
            .map_err(|_| anyhow::anyhow!("Window closed"))
    };
    let message = |s: &str| {
        send_gui_message(gui, source, MessageKind::Info, s)
            .map_err(|_| anyhow::anyhow!("Window closed"))
    };
    let mut selected = None;
    let mut split = None;
    let mut background = false;
    let mut window = false;
    let mut close_one = false;
    let mut tab_scope = None;
    let mut replace = false;
    let mut only = false;
    let mut right = false;
    let mut reopen = false;
    let incoming = match verb {
        _ if matches!(approval, Some(Approval::Partial(_))) => None,
        "tab" => {
            let (op, value) = name.split_once(' ').unwrap_or((name, ""));
            match op {
                "goto" => {
                    let index = value
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| i.checked_sub(1))
                        .context("Use :FylerTab goto NUMBER")?;
                    let scope = book
                        .tab_scope(layout, source)
                        .context("Window ownership changed; retry")?;
                    let next = tabs(layout, source)
                        .iter()
                        .filter(|t| scope.contains(&t.active))
                        .nth(index)
                        .context("Tab number out of range in this window")?
                        .active;
                    *active = next;
                    *last_active = layout.visible(next).sibling_leaf(next).unwrap_or(next);
                    layout.remember(next);
                    send(GuiEvent::LayoutChanged {
                        layout: layout.clone(),
                        active: next,
                    })?;
                    return send(details(&panes[&next], true));
                }
                "ratio" => {
                    resize(layout, source, value)?;
                    return send(GuiEvent::LayoutChanged {
                        layout: layout.clone(),
                        active: source,
                    });
                }
                "open" | "background" | "window" | "split" | "vsplit" => {
                    ensure!(value.is_empty(), "Select a directory; do not pass a path");
                    split = match op {
                        "split" => Some(SplitDirection::Horizontal),
                        "vsplit" => Some(SplitDirection::Vertical),
                        _ => None,
                    };
                    ensure!(
                        split.is_none() || layout.visible(source).leaves().len() == 1,
                        "Two panes per tab; use :FylerTab open"
                    );
                    background = op == "background";
                    window = op == "window";
                    let item = Selected::from_cursor(&panes[&source])?;
                    let state = item.layout(&panes[&source], split.is_some());
                    selected = Some(item);
                    Some(state)
                }
                "pin" | "name" => {
                    let title = value.trim();
                    ensure!(
                        title.chars().count() <= 80 && !title.chars().any(char::is_control),
                        "Tab name is too long or contains control characters"
                    );
                    let pinned = !panes[&source].tab.pinned;
                    for id in layout.visible(source).leaves() {
                        let pane = panes.get_mut(&id).context("Tab changed")?;
                        if op == "pin" {
                            pane.tab.pinned = pinned;
                        } else {
                            pane.tab.title = title.to_owned();
                        }
                        send(details(pane, false))?;
                    }
                    if op == "pin" {
                        let mut ordered = tabs(layout, source);
                        ordered.sort_by_key(|t| !panes[&t.active].tab.pinned);
                        *layout = PaneLayout::from_tabs(ordered).context("Tab order changed")?;
                        send(GuiEvent::LayoutChanged {
                            layout: layout.clone(),
                            active: source,
                        })?;
                    }
                    return message(if op == "name" {
                        "Tab name updated"
                    } else if pinned {
                        "Tab pinned"
                    } else {
                        "Tab unpinned"
                    });
                }
                "duplicate" => {
                    let mut state = snapshot(layout, source, panes);
                    for pane in state.panes.values_mut() {
                        pane.tab.pinned = false;
                    }
                    Some(state)
                }
                "reopen" => {
                    reopen = true;
                    Some(closed.back().context("No recently closed tab")?.clone())
                }
                "close" => {
                    ensure!(tabs(layout, source).len() > 1, "Use :q for the last tab");
                    close_one = true;
                    None
                }
                "only" | "right" => {
                    right = op == "right";
                    only = true;
                    replace = true;
                    tab_scope = Some(
                        book.tab_scope(layout, source)
                            .context("Window ownership changed; retry")?,
                    );
                    None
                }
                _ => bail!(
                    "Use :FylerTab open, background, split, vsplit, window, goto, ratio, name, pin, duplicate, reopen, close, only or right"
                ),
            }
        }
        "" | "list" => {
            let names = with_catalog(&profile()?, false, |c| Ok(c.list()))?;
            return send(GuiEvent::Workspaces {
                pane_id: source,
                names,
            });
        }
        "open" | "window" | "add" => {
            replace = verb == "open";
            Some(with_catalog(&profile()?, false, |c| c.get(name))?)
        }
        _ => {
            let state = (verb == "save").then(|| {
                book.capture(capture_session(panes, layout.clone(), *active, None), false)
            });
            with_catalog(&profile()?, true, |c| c.edit(verb, name, confirmed, state))?;
            return message("Workspace catalog updated");
        }
    };
    let mut keep = tabs(layout, *active);
    if let Some(Approval::Partial(original)) = &approval {
        ensure!(
            original.same_window(book, layout),
            "Window ownership changed; saved tabs were kept."
        );
        tab_scope = original.window_scope.clone();
        keep.retain(|tab| !original.may_retire(tab, panes));
        if keep.is_empty() || keep.len() == tabs(layout, *active).len() {
            return Ok(());
        }
        close_one = !keep.iter().any(|tab| tab.layout.contains(source));
    }
    if close_one {
        keep.retain(|tab| !tab.layout.contains(source));
    }
    if replace {
        let mut before = true;
        keep.retain(|tab| {
            let left = before;
            if tab.layout.contains(source) {
                before = false;
            }
            keep_outside_close_scope(tab, tab_scope.as_ref(), source, right, left, only)
                || tab.layout.leaves().iter().any(|id| panes[id].tab.pinned)
        });
    }
    let retained = keep
        .iter()
        .flat_map(|tab| tab.layout.leaves())
        .collect::<BTreeSet<_>>();
    let closing = panes
        .keys()
        .copied()
        .filter(|id| !retained.contains(id))
        .collect::<Vec<_>>();
    ensure!(
        retained.len() + incoming.as_ref().map_or(0, |s| s.panes.len()) <= MAX_PANES,
        "Not enough free panes; close an unpinned tab first"
    );
    ensure!(
        closing
            .iter()
            .all(|id| panes[id].save_controller.is_idle() && !panes[id].crashed),
        "Finish the current operation or recover the edited pane first"
    );
    let review = Review {
        source,
        command: command.to_owned(),
        window_scope: tab_scope,
        layout: layout.clone(),
        incoming: incoming.clone(),
        closing: closing
            .iter()
            .map(|&id| {
                let pane = &panes[&id];
                let snap = pane.engine.snapshot();
                (id, (pane.root.clone(), snap.changedtick, snap.dirty))
            })
            .collect(),
    };
    let discard = match &approval {
        Some(Approval::Discard(original)) => {
            ensure!(
                original == &review,
                "The tab or workspace changed. No edits were discarded."
            );
            Some(original)
        }
        Some(Approval::Partial(_)) => {
            // freeze_reviewed additionally checks every live changedtick. A
            // concurrent edit can veto closure but never prompt for discard.
            ensure!(
                review.dirty().next().is_none(),
                "Tab edited again; kept open"
            );
            None
        }
        Some(Approval::Saved(original)) => {
            ensure!(
                original.after_saves(&review),
                "The tabs changed while saving; they were kept open."
            );
            None
        }
        None => {
            if review.dirty().next().is_some() {
                return Err(review.into());
            }
            None
        }
    };
    let mut ready = Vec::new();
    let mut focus = if close_one {
        keep.first().context("No remaining tab")?.active
    } else {
        source
    };
    let mut move_group = Vec::new();
    let mut placement = None;
    if let Some(state) = incoming {
        let mut ids = BTreeMap::new();
        for (old, hint) in state.panes {
            let id = PaneId::new(*next_id);
            *next_id = next_id.checked_add(1).context("Pane IDs exhausted")?;
            let pane = create_pane(
                runtime.handle(),
                id,
                hint.root.clone(),
                nvim_exe,
                bindings,
                hint.scan_options,
                config_sort,
                true,
                shared_ids.clone(),
                events,
                None,
                Some(&hint),
            )
            .with_context(|| {
                format!("Could not open {}. Original tabs kept", hint.root.display())
            })?;
            ids.insert(old, id);
            ready.push(pane);
        }
        focus = ids[&state.active];
        let added = tabs(&translated(&state.layout, &ids), focus);
        if verb == "window" || window {
            move_group = added.iter().map(|t| t.active).collect();
        } else if verb == "open"
            && let Some(group) = state.secondary
        {
            placement = resolve_startup_window(group.geometry);
            move_group = group.members.iter().map(|old| ids[old]).collect();
        }
        if let Some(item) = selected {
            item.check(&panes[&source], &ready[0])?;
            if let Some(direction) = split {
                let next = layout
                    .split(source, direction, focus)
                    .context("Could not split this pane")?;
                keep = tabs(&next, focus);
            } else {
                keep.extend(added);
                if background {
                    focus = source;
                }
            }
        } else {
            keep.extend(added);
        }
    }
    // After every restore and merge pinned tabs precede ordinary tabs.
    keep.sort_by_key(|tab| {
        !panes
            .get(&tab.active)
            .or_else(|| ready.iter().find(|p| p.id == tab.active))
            .is_some_and(|p| p.tab.pinned)
    });
    let next = PaneLayout::from_tabs(keep).context("Invalid workspace layout")?;
    ensure!(next.contains(focus), "Invalid workspace focus");
    let dismissed: Vec<_> = tabs(layout, source)
        .iter()
        .filter(|t| closing.contains(&t.active))
        .map(|t| snapshot(layout, t.active, panes))
        .collect();
    // The window may have reprojected independently while the command ran.
    // Do not take down any engines if the group being reviewed changed.
    ensure!(
        review.same_window(book, layout),
        "Window ownership changed. No tabs were closed."
    );
    freeze_reviewed(runtime, panes, &closing, discard, store, || {
        review.same_window(book, layout)
    })?;
    for state in dismissed {
        if closed.len() == 10 {
            closed.pop_front();
        }
        closed.push_back(state);
    }
    for id in closing {
        if let Some(mut old) = panes.remove(&id) {
            cancel_dir_size_job(&mut old.dir_size_job);
        }
        catalogs.remove_pane(id);
        git.remove(id);
        send(GuiEvent::RemovePane(id))?;
    }
    let staged_tabs = if move_group.is_empty() {
        let remaining = ready.iter().map(|p| p.id).collect::<BTreeSet<_>>();
        tabs(&next, focus)
            .into_iter()
            .filter(|t| t.layout.leaves().iter().all(|p| remaining.contains(p)))
            .map(|t| t.active)
            .collect()
    } else {
        Vec::new()
    };
    for mut pane in ready {
        let id = pane.id;
        send(GuiEvent::AddPane {
            pane_id: id,
            engine: pane.engine.clone(),
            root: pane.root.clone(),
        })?;
        send(details(&pane, false))?;
        send_view_state(gui, id, &mut pane.save_controller, &pane.computed_dir_sizes)
            .map_err(|_| anyhow::anyhow!("Window closed"))?;
        for warning in pane.restoration_warnings.drain(..) {
            let _ = send_gui_message(gui, id, MessageKind::Warn, warning);
        }
        if pane.unavailable.is_none() {
            git.request(id, pane.root.clone());
            catalogs.register_pane(
                id,
                pane.root.clone(),
                pane.save_controller.bound_root_identity(),
            );
        }
        panes.insert(id, pane);
    }
    if reopen {
        closed.pop_back();
    }
    *layout = next;
    *active = focus;
    *last_active = layout.visible(focus).sibling_leaf(focus).unwrap_or(focus);
    send(GuiEvent::LayoutChangedAlongside {
        layout: layout.clone(),
        active: focus,
        source,
        added: staged_tabs,
    })?;
    if !move_group.is_empty() {
        send(GuiEvent::MoveGroup(move_group, placement))?;
    }
    send(details(&panes[&focus], !background))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn review_is_invalidated_when_window_ownership_changes_without_layout_changes() {
        let [a, b, c] = [1, 2, 3].map(PaneId::new);
        let layout = PaneLayout::Leaf(a)
            .with_tab(a, b)
            .unwrap()
            .with_tab(b, c)
            .unwrap();
        let book = session::WindowBook::default();
        book.project(BTreeSet::from([b, c]), false);
        let review = Review {
            source: b,
            command: "tab only".into(),
            layout: layout.clone(),
            incoming: None,
            window_scope: book.tab_scope(&layout, b),
            closing: BTreeMap::from([(c, (PathBuf::from("fixture"), 1, true))]),
        };
        assert!(review.same_window(&book, &layout));
        book.project(BTreeSet::from([b]), false);
        assert!(!review.same_window(&book, &layout));
        // Rejoining for shutdown leaves all tabs in one live window.
        book.project(BTreeSet::from([b, c]), true);
        assert!(!review.same_window(&book, &layout));
    }

    #[test]
    fn close_only_and_right_retain_tabs_in_other_windows() {
        let [a, b, c, d] = [1, 2, 3, 4].map(PaneId::new);
        let tabs = [a, b, c, d].map(|active| Tab {
            layout: PaneLayout::leaf(active),
            active,
        });
        let secondary = BTreeSet::from([b, d]);
        let choose = |source, right| {
            let mut before = true;
            tabs.iter()
                .filter_map(|tab| {
                    let left = before;
                    if tab.layout.contains(source) {
                        before = false;
                    }
                    keep_outside_close_scope(tab, Some(&secondary), source, right, left, true)
                        .then_some(tab.active)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(choose(b, false), [a, b, c]);
        assert_eq!(choose(d, false), [a, c, d]);
        assert_eq!(choose(d, true), [a, b, c, d]);
        assert_eq!(choose(b, true), [a, b, c]);
        // A named workspace replacement is application-wide and separate.
        assert!(!keep_outside_close_scope(
            &tabs[2], None, b, false, false, false
        ));
    }

    #[test]
    fn interrupted_save_only_retires_complete_tabs_and_never_replays_the_command() {
        let [a, b, c, d] = [1, 2, 3, 4].map(PaneId::new);
        let layout = PaneLayout::from_tabs(vec![
            Tab {
                active: a,
                layout: PaneLayout::leaf(a),
            },
            Tab {
                active: b,
                layout: PaneLayout::Split {
                    direction: fyler_core::pane::SplitDirection::Vertical,
                    ratio: 0.5,
                    first: Box::new(PaneLayout::leaf(b)),
                    second: Box::new(PaneLayout::leaf(c)),
                },
            },
            Tab {
                active: d,
                layout: PaneLayout::leaf(d),
            },
        ])
        .unwrap();
        let base = Review {
            window_scope: None,
            source: a,
            command: "open Other".into(),
            layout,
            incoming: None,
            closing: [a, b, c, d]
                .into_iter()
                .map(|id| (id, (PathBuf::from("fixture"), 10, id != d)))
                .collect(),
        };
        assert!(base.clone().completed(&VecDeque::from([a, b, c])).is_none());
        for pending in [vec![b, c], vec![c], vec![b]] {
            let mut queue = VecDeque::from(pending);
            let mut saving = Some(base.clone());
            let mut settled = None;
            interrupt(&mut saving, &mut settled, &mut queue);
            assert!(queue.is_empty() && saving.is_none());
            let (_, Approval::Partial(partial)) = settled.unwrap().into_event(c) else {
                panic!("Must not apply original replacement")
            };
            assert!(partial.command.is_empty() && partial.incoming.is_none());
            assert_eq!(partial.closing.keys().copied().collect::<Vec<_>>(), [a]);
            assert_eq!(partial.source, c);
        }
    }

    #[test]
    fn changing_ratio_only_affects_the_requested_tab() {
        let [a, b, c] = [1, 2, 3].map(PaneId::new);
        let mut layout = PaneLayout::leaf(a)
            .split(a, SplitDirection::Vertical, b)
            .unwrap()
            .with_tab(a, c)
            .unwrap();
        resize(&mut layout, b, "65").unwrap();
        let changed = layout.clone();
        assert!(matches!(layout.visible(a),PaneLayout::Split{ratio,..} if *ratio==0.65));
        assert!(resize(&mut layout, c, "50").is_err());
        for bad in ["", "90", "-1", "NaN"] {
            assert!(resize(&mut layout, b, bad).is_err());
        }
        assert_eq!(layout, changed);
    }
    #[test]
    fn duplicate_layout_never_reuses_editor_ids_or_loses_split_focus() {
        let [a, b, c, d, e, f] = [1, 2, 3, 4, 5, 6].map(PaneId::new);
        let original = PaneLayout::leaf(a)
            .split(a, SplitDirection::Horizontal, b)
            .unwrap()
            .with_tab(b, c)
            .unwrap();
        let next = translated(&original, &BTreeMap::from([(a, d), (b, e), (c, f)]));
        assert_eq!(next.leaves(), [d, e, f]);
        assert_eq!(tabs(&next, f)[0].active, e);
        assert_eq!(next.visible(d).sibling_leaf(d), Some(e));
        assert_eq!(original.leaves(), [a, b, c]);
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires compatible Neovim; uses a disposable profile"]
fn named_workspace_replacement_rechecks_live_edits_and_keeps_pinned_engines() -> Result<()> {
    use fyler_core::keymap::{default_bindings, default_leader};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("fixture");
    std::fs::create_dir(&root)?;
    std::fs::write(root.join("example.txt"), "original")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let bindings = default_bindings(default_leader());
    let ids = Arc::new(Mutex::new(IdAllocator::new()));
    let (tx, _rx) = mpsc::channel();
    let events = CountingSender::new(tx, Arc::new(QueueGauge::new()));
    let (tx, _gui) = mpsc::channel();
    let gui = CountingSender::new(tx, Arc::new(QueueGauge::new()));
    let mut git = GitRefresher::new(events.clone());
    let mut catalogs = CatalogService::new(events.clone());
    let mut closed = VecDeque::new();
    let first = PaneId::new(1);
    let mut active = first;
    let mut last = first;
    let mut next = 2;
    let sort = (SortKey::Name, false);
    let original = create_pane(
        runtime.handle(),
        first,
        root.clone(),
        &exe,
        &bindings,
        ScanOptions::default(),
        sort,
        false,
        ids.clone(),
        &events,
        None,
        None,
    )?;
    let mut panes = BTreeMap::from([(first, original)]);
    let mut layout = PaneLayout::leaf(first);
    let windows = session::WindowBook::default();
    macro_rules! action {
        ($name:expr) => {
            action!($name, None)
        };
        ($name:expr,$approval:expr) => {
            run(
                || Ok(tmp.path().join("profile")),
                $name,
                false,
                active,
                &runtime,
                &exe,
                &bindings,
                sort,
                &ids,
                &events,
                &gui,
                &mut panes,
                &mut layout,
                &mut active,
                &mut last,
                &mut next,
                &mut git,
                &mut catalogs,
                &mut closed,
                $approval,
                None,
                &windows,
            )
        };
    }
    let wait = |e: &Arc<dyn EditorEngine>, dirty: bool| -> Result<()> {
        for _ in 0..200 {
            let snap = e.snapshot();
            if snap.dirty == dirty
                && (dirty || snap.lines.iter().any(|l| l.text.contains("example.txt")))
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        bail!(
            "Expected dirty={dirty} for generated fixture, got {:?}",
            e.snapshot()
        )
    };
    wait(&panes[&first].engine, false)?;
    action!("tab name 日常")?;
    action!("save Layout")?;
    let startup = startup_layout(
        false,
        &crate::config::Config {
            startup_workspace: Some("layout".into()),
            ..Default::default()
        },
        None,
        || Ok(tmp.path().join("profile")),
    )?
    .unwrap();
    assert_eq!(startup.panes[&startup.active].tab.title, "日常");
    assert_eq!(startup.panes[&startup.active].root, root);
    assert_eq!(startup.window, None);
    action!("tab pin")?;
    action!("tab duplicate")?;
    assert_eq!(panes.len(), 2);
    let second = active;
    windows.project(BTreeSet::from([second]), false);
    *windows.secondary.lock().unwrap() = WindowGeometry::new(800., 600., 500., 50., false, 1.25);
    action!("save Pair")?;
    windows.project(BTreeSet::new(), false);
    let pinned = panes[&first].engine.clone();
    let changed = panes[&second].engine.clone();
    wait(&changed, false)?;
    changed.send(EditorCommand::Text("X".into()))?;
    wait(&changed, true)?;
    let review = action!("open Layout").unwrap_err().downcast::<Review>()?;
    assert_eq!(review.dirty().collect::<Vec<_>>(), [second]);
    assert!(review.current(&panes, &layout, active));
    assert!(!review.current(&panes, &layout, first));
    assert!(matches!(
        review.dialog(3),
        GuiEvent::ReviewTabs { token: 3, .. }
    ));
    assert!(action!("open Layout", Some(Approval::Saved(review.clone()))).is_err());
    let result = review.save_plan(&runtime, second, panes.get_mut(&second).unwrap())?;
    assert!(matches!(result, SaveFlowResult::ShowPlan { .. }));
    assert!(matches!(
        panes
            .get_mut(&second)
            .unwrap()
            .save_controller
            .on_choice(ConfirmChoice::Cancel),
        SaveFlowResult::Cancelled
    ));
    assert!(changed.snapshot().dirty);
    assert!(lock_for_reload(&runtime, &panes, &[first, second]).is_err());
    // The failed second gate must release the first editor too.
    pinned.send(EditorCommand::Text("X".into()))?;
    wait(&pinned, true)?;
    pinned.send(EditorCommand::Undo)?;
    wait(&pinned, false)?;
    assert_eq!(
        std::fs::read_to_string(root.join("example.txt"))?,
        "original"
    );
    assert_eq!(active, second);
    assert!(changed.snapshot().dirty);
    changed.send(EditorCommand::Undo)?;
    wait(&changed, false)?;
    assert!(!review.current(&panes, &layout, active));
    assert!(action!("open Layout", Some(Approval::Discard(review.clone()))).is_err());
    action!("open Layout", Some(Approval::Saved(review)))?;
    assert_eq!(panes.len(), 2);
    assert!(!panes.contains_key(&second));
    assert!(Arc::ptr_eq(&pinned, &panes[&first].engine));
    assert_eq!(panes[&active].tab.title, "日常");
    action!("tab reopen")?;
    assert_eq!(panes.len(), 3);
    assert_ne!(active, second);
    let reopened = panes[&active].engine.clone();
    wait(&reopened, false)?;
    reopened.send(EditorCommand::Text("X".into()))?;
    wait(&reopened, true)?;
    let review = action!("tab close").unwrap_err().downcast::<Review>()?;
    assert_eq!(review.dirty().collect::<Vec<_>>(), [active]);
    action!("tab close", Some(Approval::Discard(review)))?;
    assert_eq!(panes.len(), 2);
    assert!(Arc::ptr_eq(&pinned, &panes[&first].engine));
    action!("open Pair")?;
    assert_ne!(active, second);
    assert!(_gui.try_iter().any(|event|matches!(event,GuiEvent::MoveGroup(ids,Some(startup)) if ids==[active] && startup.geometry.scale==1.25)));
    for pane in panes.values() {
        wait(&pane.engine, false)?
    }
    let imported = panes
        .keys()
        .find(|id| **id != first && **id != active)
        .copied()
        .unwrap();
    if panes[&imported].tab.pinned {
        let index = tabs(&layout, active)
            .iter()
            .position(|t| t.layout.contains(imported))
            .unwrap()
            + 1;
        action!(&format!("tab goto {index}"))?;
        action!("tab pin")?;
    }
    action!("open Layout")?;
    assert_eq!(panes.len(), 2);
    wait(&panes[&active].engine, false)?;
    let folder = root.join("nested");
    std::fs::create_dir(&folder)?;
    std::fs::write(folder.join("example.txt"), "nested")?;
    action!("tab duplicate")?;
    let source = active;
    wait(&panes[&source].engine, false)?;
    let row = panes[&source]
        .save_controller
        .find_top_level_line(OsStr::new("nested"))
        .unwrap();
    panes[&source]
        .engine
        .send(EditorCommand::SetCursorLine(row))?;
    for _ in 0..200 {
        if panes[&source].engine.snapshot().cursor.line == row {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    action!("tab background")?;
    assert_eq!(active, source);
    action!("tab goto 4")?;
    assert_eq!(panes[&active].root, folder);
    wait(&panes[&active].engine, false)?;
    action!("tab close")?;
    action!("tab goto 3")?;
    assert_eq!(active, source);
    action!("tab vsplit")?;
    assert_eq!(panes[&active].root, folder);
    assert!(action!("tab split").is_err());
    action!("tab ratio 60")?;
    assert!(matches!(layout.visible(active),PaneLayout::Split{ratio,..} if *ratio==0.6));
    assert_eq!(
        std::fs::read_to_string(root.join("example.txt"))?,
        "original"
    );
    // Simulate a successful standalone tab followed by one interrupted
    // split. The controller receives a success first, Neovim catches up
    // later. The clean pinned tab and both halves of the split survive.
    let split = active;
    let saved = *panes
        .keys()
        .find(|&&id| id != first && id != source && id != split)
        .unwrap();
    for id in [saved, source, split] {
        wait(&panes[&id].engine, false)?;
        panes[&id].engine.send(EditorCommand::Text("X".into()))?;
        wait(&panes[&id].engine, true)?;
    }
    let review = action!("open Layout").unwrap_err().downcast::<Review>()?;
    let mut pending = VecDeque::from([split]);
    let mut settled = None;
    interrupt(&mut Some(review), &mut settled, &mut pending);
    let settled = settled.unwrap();
    assert!(!settled.ready(&panes));
    let saved_engine = panes[&saved].engine.clone();
    saved_engine.send(EditorCommand::Undo)?;
    wait(&saved_engine, false)?;
    assert!(settled.ready(&panes));
    let (_, partial) = settled.into_event(active);
    action!("", Some(partial))?;
    assert_eq!(active, split);
    assert!(!panes.contains_key(&saved));
    assert_eq!(panes.len(), 3);
    assert!(panes[&source].engine.snapshot().dirty && panes[&split].engine.snapshot().dirty);
    assert!(Arc::ptr_eq(&pinned, &panes[&first].engine));
    assert!(matches!(layout.visible(active), PaneLayout::Split { .. }));
    let mut guard = lock_for_reload(&runtime, &panes, &[first])?;
    assert!(guard.0[0].1);
    let pane = panes.get_mut(&first).unwrap();
    let _ = pane
        .save_controller
        .enter_offline("fixture disconnected".into());
    guard.keep_offline(pane);
    assert!(!guard.0[0].1);
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires compatible Neovim; uses a disposable profile"]
fn missing_location_keeps_exact_hints_and_only_binds_on_explicit_retry() -> Result<()> {
    use fyler_core::keymap::{default_bindings, default_leader};
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("not-this.txt"), "ancestor")?;
    let root = tmp.path().join("unavailable");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (tx, rx) = mpsc::channel();
    let events = CountingSender::new(tx, Arc::new(QueueGauge::new()));
    let id = PaneId::new(1);
    let hint = SessionPane {
        root: root.clone(),
        tab: Default::default(),
        cursor: Some(TreePath::parse("nested/item.txt")),
        expanded: vec![TreePath::parse("nested")],
        collapsed: vec![TreePath::parse("closed")],
        scan_options: ScanOptions::default(),
    };
    let session = create_pane(
        runtime.handle(),
        id,
        root.clone(),
        &exe,
        &default_bindings(default_leader()),
        hint.scan_options,
        (SortKey::Name, false),
        false,
        Arc::new(Mutex::new(IdAllocator::new())),
        &events,
        None,
        Some(&hint),
    )?;
    let mut panes = BTreeMap::from([(id, session)]);
    assert_eq!(snapshot(&PaneLayout::leaf(id), id, &panes).panes[&id], hint);
    let session = panes.get_mut(&id).unwrap();
    assert!(session.save_controller.is_offline());
    assert!(session.save_controller.visible_lines().is_empty());
    assert!(session.watcher.is_none());
    std::fs::create_dir(&root)?;
    let stale = session
        .save_controller
        .offline_scan()
        .retry_missing(Vec::new())?;
    std::fs::rename(&root, tmp.path().join("replaced"))?;
    std::fs::create_dir_all(root.join("nested"))?;
    std::fs::create_dir(root.join("closed"))?;
    std::fs::write(root.join("nested/item.txt"), "expected")?;
    assert!(matches!(
        session
            .save_controller
            .finish_initial_retry(Ok(stale.1), stale.0, &hint),
        SaveFlowResult::OfflineRejected(_)
    ));
    assert!(session.save_controller.is_offline());
    start_folder_scan(
        session,
        &events,
        FolderScanReason::Retry { interactive: false },
    );
    assert!(session.offline_scan.is_none());
    start_folder_scan(
        session,
        &events,
        FolderScanReason::Retry { interactive: true },
    );
    let (identity, tree) = loop {
        if let AppEvent::OfflineScanFinished {
            request,
            result,
            initial_identity,
            ..
        } = rx.recv_timeout(Duration::from_secs(5))?
        {
            assert!(Arc::ptr_eq(
                &request,
                session.offline_scan.as_ref().unwrap()
            ));
            break (initial_identity.unwrap(), result?);
        }
    };
    assert!(matches!(
        session
            .save_controller
            .finish_initial_retry(Ok(tree), identity, &hint),
        SaveFlowResult::Reconnected(_)
    ));
    assert!(!session.save_controller.is_offline());
    let row = session
        .save_controller
        .visible_line_for_path(hint.cursor.as_ref().unwrap())
        .unwrap();
    for _ in 0..200 {
        let snapshot = session.engine.snapshot();
        if snapshot.cursor.line == row
            && snapshot
                .lines
                .get(row)
                .is_some_and(|l| l.text.contains("item.txt"))
        {
            assert!(!snapshot.lines.iter().any(|l| l.text.contains("not-this")));
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    bail!(
        "Did not restore the nested cursor: {:?}",
        session.engine.snapshot()
    )
}

#[cfg(test)]
#[test]
#[ignore = "requires compatible Neovim; emulates window membership without opening a native desktop"]
fn generated_tab_only_review_cannot_remove_edits_in_a_different_window() -> Result<()> {
    use fyler_core::{
        editor::{Key, KeyInput, Modifiers},
        keymap::{default_bindings, default_leader},
    };
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let fixture = root.join("control.txt");
    std::fs::write(&fixture, "generated")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "nvim".into());
    let bindings = default_bindings(default_leader());
    let ids = Arc::new(Mutex::new(IdAllocator::new()));
    let (tx, rx) = mpsc::channel();
    let events = CountingSender::new(tx, Arc::new(QueueGauge::new()));
    let (tx, _gui) = mpsc::channel();
    let gui = CountingSender::new(tx, Arc::new(QueueGauge::new()));
    let mut git = GitRefresher::new(events.clone());
    let mut catalogs = CatalogService::new(events.clone());
    let mut closed = VecDeque::new();
    let [a, b, c, d] = [1, 2, 3, 4].map(PaneId::new);
    let mut active = b;
    let mut last = b;
    let mut next = 5;
    let sort = (SortKey::Name, false);
    let mut panes = BTreeMap::new();
    for id in [a, b, c, d] {
        let pane = create_pane(
            runtime.handle(),
            id,
            root.into(),
            &exe,
            &bindings,
            ScanOptions::default(),
            sort,
            false,
            ids.clone(),
            &events,
            None,
            None,
        )?;
        panes.insert(id, pane);
    }
    let wait = |pane: &PaneSession, dirty| {
        for _ in 0..200 {
            let snap = pane.engine.snapshot();
            if snap.dirty == dirty
                && (dirty || snap.lines.iter().any(|l| l.text.contains("control.txt")))
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        bail!("Expected generated editor to have dirty={dirty}");
    };
    for id in [b, c, d] {
        wait(&panes[&id], false)?;
    }
    for id in [c, d] {
        panes[&id].engine.send(EditorCommand::Text("X".into()))?;
        wait(&panes[&id], true)?;
    }
    let mut layout = PaneLayout::leaf(a)
        .with_tab(a, b)
        .unwrap()
        .with_tab(b, c)
        .unwrap()
        .with_tab(c, d)
        .unwrap();
    let book = session::WindowBook::default();
    book.project(BTreeSet::from([b, d]), false);
    for ch in ":FylerTab only\n".chars() {
        let key = if ch == '\n' {
            Key::Enter
        } else {
            Key::Char(ch)
        };
        panes[&b].engine.send(EditorCommand::Key(KeyInput {
            key,
            mods: Modifiers::default(),
        }))?;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let command = loop {
        match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))? {
            AppEvent::Editor(
                pane,
                EditorEvent::Workspace {
                    command,
                    confirmed: false,
                },
            ) if pane == b => break command,
            _ => {}
        }
    };
    assert_eq!(command, "tab only");
    let mut perform = |approval| {
        run(
            || Ok(tmp.path().join("profile")),
            &command,
            false,
            b,
            &runtime,
            &exe,
            &bindings,
            sort,
            &ids,
            &events,
            &gui,
            &mut panes,
            &mut layout,
            &mut active,
            &mut last,
            &mut next,
            &mut git,
            &mut catalogs,
            &mut closed,
            approval,
            None,
            &book,
        )
    };
    let review = perform(None).unwrap_err().downcast::<Review>()?;
    assert_eq!(review.dirty().collect::<Vec<_>>(), [d]);
    book.project(BTreeSet::from([b]), false);
    assert!(perform(Some(Approval::Discard(review.clone()))).is_err());
    book.project(BTreeSet::from([b, d]), false);
    perform(Some(Approval::Discard(review)))?;
    assert_eq!(layout.leaves(), [a, b, c]);
    assert_eq!(active, b);
    assert!(panes[&c].engine.snapshot().dirty);
    assert_eq!(std::fs::read_to_string(fixture)?, "generated");
    Ok(())
}
