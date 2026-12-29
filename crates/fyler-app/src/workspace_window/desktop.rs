//! Each HWND has its own focus handles, IME, preview, OLE receiver and painted
//! bounds. Both render from the same immutable engine snapshots. A move is
//! solely a layout projection; the Application owns every edit and operation.
use super::*;
use crate::window_layout::Placement;
use fyler_core::{PaneId, PaneLayout};
use gpui::WindowHandle;

#[derive(Default)]
pub(super) struct Desktop {
    all: Option<(PaneLayout, PaneId)>,
    placement: Placement,
    other: Option<WindowHandle<WorkspaceWindow>>,
    dialog_secondary: bool,
    operation_secondary: Option<bool>,
    book: crate::session::WindowBook,
}

fn native(
    window: &Window,
    tx: async_channel::Sender<BridgeMessage>,
) -> anyhow::Result<Box<dyn NativeFileDrop>> {
    let RawWindowHandle::Win32(raw) = HasWindowHandle::window_handle(window)?.as_raw() else {
        bail!("Expected a native Windows handle");
    };
    fyler_fsops::drop_target::replace(
        raw.hwnd.get(),
        Arc::new(move || {
            let _ = tx.try_send(BridgeMessage::OtherWake);
        }),
    )
}

impl Desktop {
    pub fn new(book: crate::session::WindowBook) -> Self {
        Self {
            book,
            ..Self::default()
        }
    }
    fn create(
        &mut self,
        main: &mut WorkspaceWindow,
        cx: &mut Context<WorkspaceWindow>,
        startup: Option<StartupWindow>,
    ) -> anyhow::Result<()> {
        let (bounds, display_id) = restore_bounds(startup, cx);
        let options = WindowOptions {
            display_id,
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("fyler · Workspace 2".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            window_bounds: Some(bounds),
            window_min_size: Some(gpui::size(
                gpui::px(crate::titlebar_layout::MIN_WIDTH),
                gpui::px(crate::design_tokens::geometry::WINDOW_MIN_HEIGHT),
            )),
            ..Default::default()
        };
        let actions = main.action_tx.clone();
        let tx = main.events.clone();
        let mut error = None;
        let geometry = self.book.secondary.clone();
        if let Ok(mut previous) = geometry.lock() {
            *previous = startup.map(|w| w.geometry)
        }
        let other = cx.open_window(options, |window, cx| {
            let target = native(window, tx.clone()).map_err(|e| error = Some(e)).ok();
            let view = cx.new(|cx: &mut Context<WorkspaceWindow>| {
                WorkspaceWindow::observe_focus(window, cx);
                WorkspaceWindow {
                    workspace: main.workspace.mirror(cx),
                    hidden_caption_canvas: None,
                    insert_blink_task: None,
                    search_blink_on: true,
                    search_blink_active: false,
                    preview: Default::default(),
                    dialogs: Dialogs::new(),
                    events: tx,
                    paired: true,
                    action_tx: actions,
                    window_geometry: geometry,
                    native_drop: target,
                    close_approved: false,
                    close_after_discard: false,
                    close_after_save_pending: false,
                    recycle_query: 0,
                    recycle_job: None,
                    shared_operation_busy: main.shared_operation_busy.clone(),
                    pending_approval: false,
                    global: None,
                }
            });
            let close = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                close
                    .update(cx, |this, cx| this.should_close(window, cx))
                    .unwrap_or(true)
            });
            view
        })?;
        if let Some(error) = error {
            let _ = other.update(cx, |_, window, _| window.remove_window());
            return Err(error);
        }
        self.other = Some(other);
        Ok(())
    }

    fn paired_modal(&self, main: &WorkspaceWindow, cx: &mut Context<WorkspaceWindow>) -> bool {
        main.blocks_workspace_action()
            || self.other.is_some_and(|handle| {
                handle
                    .update(cx, |view, _, _| view.blocks_workspace_action())
                    .unwrap_or(true)
            })
    }

    fn project(
        &mut self,
        main: &mut WorkspaceWindow,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        let Some((layout, active)) = &self.all else {
            return;
        };
        let Some((a, b)) = self.placement.project(layout, *active) else {
            return;
        };
        let secondary_focus = b.as_ref().map(|view| view.active);
        let was_active = window.is_window_active();
        let mut other_active = false;
        if let Some(handle) = self.other {
            if let Some(b) = b {
                let update = handle.update(cx, |view, w, c| {
                    other_active = w.is_window_active();
                    view.receive(
                        GuiEvent::LayoutChanged {
                            layout: b.layout,
                            active: b.active,
                        },
                        w,
                        c,
                    );
                    if was_active && self.placement.detached.contains(active) {
                        w.activate_window();
                    }
                });
                if update.is_err() {
                    self.other = None;
                    self.placement = Default::default();
                    self.project(main, window, cx);
                    return;
                }
            } else {
                let _ = handle.update(cx, |view, w, _| {
                    other_active = w.is_window_active();
                    view.native_drop.take();
                    w.remove_window();
                });
                self.other = None;
                self.dialog_secondary = false;
            }
        }
        self.book.project(self.placement.detached.clone(), false);
        self.book.present_focus(a.active, secondary_focus);
        main.paired = self.other.is_some();
        main.receive(
            GuiEvent::LayoutChanged {
                layout: a.layout,
                active: a.active,
            },
            window,
            cx,
        );
        if other_active && !self.placement.detached.contains(active) {
            window.activate_window();
        }
    }

    fn move_tab(
        &mut self,
        pane: PaneId,
        main: &mut WorkspaceWindow,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        if self.paired_modal(main, cx) {
            return;
        }
        let Some((layout, active)) = &self.all else {
            return;
        };
        if *active != pane {
            return;
        }
        if !self.placement.move_tab(layout, pane) {
            main.receive(
                GuiEvent::FatalError(
                    "Keep a tab in the main window. Ctrl+T creates another tab.".into(),
                ),
                window,
                cx,
            );
            return;
        }
        if self.other.is_none()
            && let Err(e) = self.create(main, cx, None)
        {
            self.placement = Default::default();
            main.receive(
                GuiEvent::FatalError(format!("Could not move tab: {e:#}")),
                window,
                cx,
            );
            return;
        }
        self.project(main, window, cx);
    }

    pub fn dispatch(
        &mut self,
        message: BridgeMessage,
        main: &mut WorkspaceWindow,
        window: &mut Window,
        cx: &mut Context<WorkspaceWindow>,
    ) {
        let event = match message {
            BridgeMessage::Gui(event) => event,
            BridgeMessage::Wake => return main.handle_native_wake(window, cx),
            BridgeMessage::OtherWake => {
                if let Some(handle) = self.other {
                    let _ = handle.update(cx, |v, w, c| v.handle_native_wake(w, c));
                }
                return;
            }
            BridgeMessage::Join => {
                if !self.paired_modal(main, cx) {
                    let previous = self.placement.detached.clone();
                    self.placement = Default::default();
                    self.project(main, window, cx);
                    self.book.project(previous, true);
                    window.activate_window();
                }
                return;
            }
        };
        if let GuiEvent::MoveGroup(ids, startup) = event {
            if self.paired_modal(main, cx) {
                return;
            }
            let Some((layout, _)) = &self.all else {
                return;
            };
            let before = self.placement.detached.clone();
            for pane in ids {
                if !self.placement.detached.contains(&pane)
                    && !self.placement.move_tab(layout, pane)
                {
                    self.placement.detached = before;
                    main.receive(
                        GuiEvent::FatalError(
                            "Could not move tabs. Workspace kept in this window.".into(),
                        ),
                        window,
                        cx,
                    );
                    return;
                }
            }
            if self.other.is_none()
                && let Err(e) = self.create(main, cx, startup)
            {
                self.placement.detached = before;
                main.receive(
                    GuiEvent::FatalError(format!("Workspace kept in this window: {e:#}")),
                    window,
                    cx,
                );
                return;
            }
            self.project(main, window, cx);
            return;
        }
        let event = match event {
            GuiEvent::LayoutChanged { layout, active } => {
                self.all = Some((layout, active));
                self.project(main, window, cx);
                return;
            }
            GuiEvent::LayoutChangedAlongside {
                layout,
                active,
                source,
                added,
            } => {
                if let Some((previous, _)) = &self.all {
                    self.placement
                        .inherit_new_tabs(previous, &layout, source, &added);
                }
                self.all = Some((layout, active));
                self.project(main, window, cx);
                return;
            }
            other => other,
        };
        if matches!(&event, GuiEvent::FilenameIndexReady) {
            return main.receive(event, window, cx);
        }
        if let GuiEvent::Editor {
            pane_id,
            event: EditorEvent::MoveTabWindow,
        } = event
        {
            self.move_tab(pane_id, main, window, cx);
            return;
        }
        let Some(handle) = self.other else {
            return main.receive(event, window, cx);
        };
        let child_active = self
            .all
            .as_ref()
            .is_some_and(|(_, id)| self.placement.detached.contains(id));
        // Keep a running worker's owner independent of routing for newer
        // file pickers, Help, and utility/confirmation dialogs.
        let secondary = match &event {
            GuiEvent::ShowApplyProgress { .. } => {
                self.operation_secondary = Some(self.dialog_secondary);
                self.dialog_secondary
            }
            GuiEvent::ApplyProgress(_)
            | GuiEvent::UndoProgress(_)
            | GuiEvent::TransferProgress(_)
            | GuiEvent::ImportProgress(_)
            | GuiEvent::ExtractProgress(_)
            | GuiEvent::CompressProgress(_)
            | GuiEvent::ApplyCancelRequested => {
                self.operation_secondary.unwrap_or(self.dialog_secondary)
            }
            GuiEvent::ShowReport { .. }
            | GuiEvent::ShowUndoReport { .. }
            | GuiEvent::ShowTransferReport(_)
            | GuiEvent::ShowImportReport { .. }
            | GuiEvent::ShowActionReport { .. } => self
                .operation_secondary
                .take()
                .unwrap_or(self.dialog_secondary),
            // Keep non-rendering pane metadata in sync in both frames. Only
            // the owning frame renders it or accepts pointer and key input.
            GuiEvent::TabDetails { .. }
            | GuiEvent::AddPane { .. }
            | GuiEvent::RemovePane(_)
            | GuiEvent::ReloadOptions(_)
            | GuiEvent::RootChanged { .. }
            | GuiEvent::GitBadges { .. }
            | GuiEvent::ShellIcon { .. }
            | GuiEvent::FileInfos { .. }
            | GuiEvent::CollapsedDirs { .. }
            | GuiEvent::HistoryState { .. }
            | GuiEvent::PaneHealth { .. }
            | GuiEvent::NativeDropFinished { .. }
            | GuiEvent::Editor {
                event:
                    EditorEvent::CmdlineShow(_)
                    | EditorEvent::CmdlineHide
                    | EditorEvent::EngineCrashed { .. }
                    | EditorEvent::Message(_),
                ..
            } => {
                let _ = handle.update(cx, |v, w, c| v.receive(event.clone(), w, c));
                return main.receive(event, window, cx);
            }
            GuiEvent::Editor { pane_id, .. }
            | GuiEvent::ActivateWindow(pane_id)
            | GuiEvent::ReviewTabs { pane_id, .. }
            | GuiEvent::PreviewSource { pane_id, .. }
            | GuiEvent::TreeShellMenu { pane_id, .. }
            | GuiEvent::ShowFilePicker { pane_id, .. }
            | GuiEvent::PickerResults { pane_id, .. } => self.placement.detached.contains(pane_id),
            GuiEvent::ShowPlan { .. }
            | GuiEvent::ShowUndoPlan { .. }
            | GuiEvent::ShowActionConfirm { .. }
            | GuiEvent::ShowTransferPlan { .. }
            | GuiEvent::ShowImportPlan { .. }
            | GuiEvent::ShowLoaderProgress { .. }
            | GuiEvent::ShowDragCleanupConfirm { .. }
            | GuiEvent::ShowFeedback
            | GuiEvent::ShowValidationErrors(_) => {
                self.dialog_secondary = child_active;
                child_active
            }
            GuiEvent::ShowRecycleBin { .. } | GuiEvent::FatalError(_) => child_active,
            GuiEvent::CloseAfterSave
            | GuiEvent::CloseAfterDiscard
            | GuiEvent::ShowUndoRecovery { .. } => false,
            _ => self.dialog_secondary,
        };
        if secondary {
            let _ = handle.update(cx, |v, w, c| v.receive(event, w, c));
        } else {
            main.receive(event, window, cx);
        }
    }
}
