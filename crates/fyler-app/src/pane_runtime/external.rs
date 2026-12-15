//! Deliver path-only launch requests on the same owner loop as keyboard and
//! pointer actions. Never navigate a dirty, Visual or composing editor.
use super::*;
use crate::{
    config::ExternalOpen,
    launch::{Location, Request},
};
use fyler_core::editor::Mode;

fn available(pane: &PaneSession) -> bool {
    let snapshot = pane.engine.snapshot();
    !pane.crashed
        && !pane.save_controller.is_offline()
        && !pane.save_controller.filtered()
        && pane.offline_scan.is_none()
        && pane.save_controller.is_idle()
        && !snapshot.dirty
        && snapshot.mode == Mode::Normal
}

fn find(
    panes: &BTreeMap<PaneId, PaneSession>,
    layout: &PaneLayout,
    active: PaneId,
    location: &Location,
) -> Option<PaneId> {
    std::iter::once(active).chain(layout.leaves()).find(|id| {
        panes.get(id).is_some_and(|p| {
            available(p)
                && p.root == location.root
                && (!location.reveal_hidden || p.save_controller.scan_options().show_hidden)
        })
    })
}

pub(super) fn select(pane: &PaneSession, location: &Location, warnings: &mut Vec<String>) {
    if let Some(selection) = location.select_visible(&pane.save_controller, warnings)
        && let Err(error) = pane.engine.send(selection)
    {
        warnings.push(format!("Could not focus requested file: {error:#}"));
    }
}

pub(super) struct CurrentLock(Arc<NvimEngine>);
impl Drop for CurrentLock {
    fn drop(&mut self) {
        let _ = self.0.send(EditorCommand::SetModifiable(true));
    }
}

// A clean snapshot when the request arrived does not authorize overwriting
// edits that queued while the directory loaded. Order the check after input.
pub(super) fn lock_current(
    runtime: &tokio::runtime::Runtime,
    pane: &PaneSession,
    tick: u64,
) -> anyhow::Result<CurrentLock> {
    anyhow::ensure!(
        available(pane) && !pane.tab.pinned,
        "Current pane changed; kept it open"
    );
    let lock = CurrentLock(pane.nvim.clone());
    let valid = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), pane.nvim.lock_for_commit(tick)).await
    })??;
    anyhow::ensure!(valid, "Current pane changed; kept it open");
    Ok(lock)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open(
    mut request: Request,
    target: ExternalOpen,
    loader_owner: &mut Option<LoaderOwner>,
    dialog_owner: &mut Option<PaneId>,
    runtime: &tokio::runtime::Runtime,
    nvim_exe: &Path,
    bindings: &[KeyBinding],
    scan_options: ScanOptions,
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
) -> Result<(), mpsc::SendError<GuiEvent>> {
    // Multiple roots are always grouped as independent tabs. A single
    // request may navigate a clean current pane using the cancellable loader.
    if target == ExternalOpen::Pane
        && let [location] = request.locations.as_slice()
        && find(panes, layout, *active, location).is_none()
        && let Some(pane) = panes.get(active)
        && available(pane)
        && !pane.tab.pinned
        && (!location.reveal_hidden || pane.save_controller.scan_options().show_hidden)
        && matches!(
            request_session_root_change(
                *active,
                location.root.clone(),
                None,
                RootChangeIntent::External {
                    location: location.clone(),
                    changedtick: pane.engine.snapshot().changedtick
                },
                pane,
                shared_ids,
                events,
                gui,
                loader_owner,
                dialog_owner,
                false
            )?,
            RootChangeRequestOutcome::Started
        )
    {
        gui.send(GuiEvent::ActivateWindow(*active))?;
        if !request.warnings.is_empty() {
            send_gui_message(
                gui,
                *active,
                MessageKind::Warn,
                request.warnings.join(" · "),
            )?;
        }
        return Ok(());
    }
    let mut requested = None;
    let mut after = *active;
    let mut detached = Vec::new();
    for location in request.locations {
        let existing = find(panes, layout, *active, &location);
        let id = if let Some(id) = existing {
            id
        } else {
            if panes.len() >= MAX_PANES {
                request.warnings.push(format!(
                    "No free tab for {}. Current edits kept.",
                    location.root.display()
                ));
                continue;
            }
            let id = PaneId::new(*next_id);
            let Some(next) = next_id.checked_add(1) else {
                break;
            };
            *next_id = next;
            let Some(next_layout) = layout.with_tab(after, id) else {
                continue;
            };
            let mut pane = match create_pane(
                runtime,
                id,
                location.root.clone(),
                nvim_exe,
                bindings,
                ScanOptions {
                    show_hidden: scan_options.show_hidden || location.reveal_hidden,
                    ..scan_options
                },
                config_sort,
                false,
                shared_ids.clone(),
                events,
                None,
                None,
            ) {
                Ok(p) => p,
                Err(e) => {
                    request
                        .warnings
                        .push(format!("{}: {e:#}", location.root.display()));
                    continue;
                }
            };
            gui.send(GuiEvent::AddPane {
                pane_id: id,
                engine: pane.engine.clone(),
                root: pane.root.clone(),
            })?;
            send_view_state(gui, id, &mut pane.save_controller, &pane.computed_dir_sizes)?;
            git.request(id, pane.root.clone());
            catalogs.register_pane(id, pane.root.clone());
            panes.insert(id, pane);
            *layout = next_layout;
            after = id;
            if target == ExternalOpen::Window {
                detached.push(id);
            }
            id
        };
        requested.get_or_insert(id);
        select(&panes[&id], &location, &mut request.warnings);
    }
    if let Some(target) = requested {
        *active = target;
        *last_active = layout
            .visible(target)
            .sibling_leaf(target)
            .unwrap_or(target);
        layout.remember(target);
        workspaces::pinned_first(layout, panes);
        gui.send(GuiEvent::LayoutChanged {
            layout: layout.clone(),
            active: target,
        })?;
        if !detached.is_empty() {
            gui.send(GuiEvent::MoveGroup(detached))?;
        }
    }
    gui.send(GuiEvent::ActivateWindow(*active))?;
    if !request.warnings.is_empty() {
        send_gui_message(
            gui,
            *active,
            MessageKind::Warn,
            request.warnings.join(" · "),
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires compatible Neovim; no real user profile or Explorer registration"]
fn forwarding_reuses_clean_location_but_does_not_disturb_live_edits() -> anyhow::Result<()> {
    use fyler_core::keymap::{default_bindings, default_leader};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().to_path_buf();
    let item = root.join("first.txt");
    std::fs::write(&item, "original")?;
    let hidden = root.join(".requested");
    std::fs::write(&hidden, "hidden")?;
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
    let first = PaneId::new(1);
    let mut active = first;
    let mut last = first;
    let mut next = 2;
    let sort = (SortKey::Name, false);
    let original = create_pane(
        &runtime,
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
    let mut target = ExternalOpen::Tab;
    let mut loader = None;
    let mut dialog = None;
    macro_rules! forward {
        ($paths:expr) => {
            open(
                Request::resolve($paths, MAX_PANES)?,
                target,
                &mut loader,
                &mut dialog,
                &runtime,
                &exe,
                &bindings,
                ScanOptions::default(),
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
            )
            .map_err(|_| anyhow::anyhow!("Window closed"))?
        };
    }
    let engine = panes[&first].engine.clone();
    for _ in 0..200 {
        if engine
            .snapshot()
            .lines
            .iter()
            .any(|l| l.text.contains("first.txt"))
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    forward!([item.clone().into_os_string()]);
    assert_eq!(active, first);
    assert_eq!(panes.len(), 1);
    engine.send(EditorCommand::Text("X".into()))?;
    for _ in 0..200 {
        if engine.snapshot().dirty {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(engine.snapshot().dirty);
    let tick = engine.snapshot().changedtick;
    target = ExternalOpen::Pane;
    assert!(lock_current(&runtime, &panes[&first], tick).is_err());
    forward!([]);
    assert_eq!(active, first);
    forward!([item.clone().into_os_string()]);
    assert_ne!(active, first);
    assert_eq!(panes.len(), 2);
    assert!(Arc::ptr_eq(&engine, &panes[&first].engine));
    assert_eq!(engine.snapshot().changedtick, tick);
    assert!(engine.snapshot().dirty);
    let clean = active;
    assert!(loader.is_none());
    target = ExternalOpen::Window;
    forward!([hidden.into_os_string()]);
    assert_ne!(active, clean);
    assert!(
        _gui.try_iter()
            .any(|e| matches!(e,GuiEvent::MoveGroup(ids) if ids == [active]))
    );
    assert!(!panes[&clean].save_controller.scan_options().show_hidden);
    assert!(panes[&active].save_controller.scan_options().show_hidden);
    assert!(
        panes[&active]
            .save_controller
            .find_top_level_line(OsStr::new(".requested"))
            .is_some()
    );
    let pane = panes.get_mut(&active).unwrap();
    for _ in 0..200 {
        if pane.engine.snapshot().lines.len() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(pane.engine.snapshot().lines.len(), 2);
    let nvim = pane.nvim.clone();
    let lock = |tick| runtime.block_on(nvim.lock_for_commit(tick));
    assert_eq!(pane.save_controller.install_filter("ext:txt", lock)?, 1);
    for _ in 0..200 {
        if pane.engine.snapshot().lines.len() == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(pane.engine.snapshot().lines.len(), 1);
    assert!(pane.engine.snapshot().lines[0].text.ends_with("first.txt"));
    assert!(!pane.engine.snapshot().dirty);
    assert_eq!(pane.save_controller.install_filter("", lock)?, 2);
    for _ in 0..200 {
        if pane.engine.snapshot().lines.len() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let new_dir = root.join("next");
    std::fs::create_dir(&new_dir)?;
    target = ExternalOpen::Pane;
    let count = panes.len();
    forward!([new_dir.clone().into_os_string()]);
    assert_eq!(panes.len(), count);
    let owner = loader.unwrap();
    assert_eq!(owner.root, new_dir);
    assert!(matches!(
        owner.kind,
        LoaderKind::Root {
            intent: RootChangeIntent::External { .. },
            ..
        }
    ));
    assert!(lock_current(&runtime, &panes[&active], u64::MAX).is_err());
    assert_eq!(std::fs::read_to_string(&item)?, "original");
    Ok(())
}
