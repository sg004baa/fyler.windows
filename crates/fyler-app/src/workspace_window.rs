//! GPUI host for the production workspace on Windows MSVC.

mod caption;
mod components;
mod desktop;
mod dialogs;
mod global;
mod help;
mod input;
mod preview;
mod recycle_bin;
mod workspace;

use std::{
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    thread,
};

use anyhow::{Context as _, bail};
use fyler_core::{EditorEvent, StartupWindow, WindowGeometry, window::NativeFileDrop};
use fyler_gui::app::{GuiAction, GuiEvent, GuiOptions};
use gpui::{
    App, Application, Bounds, Context, KeyDownEvent, Point, Render, Window, WindowBounds,
    WindowOptions, div, point, prelude::*, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use self::{dialogs::Dialogs, workspace::Workspace};

const INITIAL_WIDTH: f32 = 1_120.0;
const INITIAL_HEIGHT: f32 = 760.0;

enum BridgeMessage {
    Gui(GuiEvent),
    Wake,
    OtherWake,
    Join,
}

pub struct WorkspaceWindow {
    workspace: Workspace,
    hidden_caption_canvas: Option<u32>,
    insert_blink_task: Option<gpui::Task<()>>,
    events: async_channel::Sender<BridgeMessage>,
    paired: bool,
    preview: preview::View,
    dialogs: Dialogs,
    action_tx: mpsc::Sender<GuiAction>,
    window_geometry: Arc<Mutex<Option<WindowGeometry>>>,
    native_drop: Option<Box<dyn NativeFileDrop>>,
    close_approved: bool,
    close_after_discard: bool,
    close_after_save_pending: bool,
    recycle_query: u64,
    recycle_job: Option<RecycleJob>,
    shared_operation_busy: Arc<std::sync::atomic::AtomicBool>,
    pending_approval: bool,
    global: Option<global::Global>,
}

struct RecycleJob {
    query: u64,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    completed: usize,
    total: usize,
}

impl WorkspaceWindow {
    fn observe_focus(window: &mut Window, cx: &mut Context<Self>) {
        if let Some(hwnd) = native_hwnd(window) {
            let _ = fyler_fsops::window_caption::hide_native_caption_icon(hwnd);
        }
        cx.observe_window_bounds(window, |this, window, _| this.record_geometry(window))
            .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.workspace.close_context();
                this.cancel_global_preview(window);
                this.workspace.ime.interrupt();
                if let Some(state) = this.dialogs.recycle_view() {
                    state.close_preview(window);
                }
            } else if let Some(state) = this.dialogs.recycle_view() {
                // Reconcile after focus loss even if Shell dropped a notice.
                state.refresh.invalidate(std::time::Instant::now(), false);
            } else if this.paired
                && !this.has_modal()
                && let Some(pane_id) = this.workspace.active()
            {
                this.send(GuiAction::RequestPaneFocus { pane_id });
            }
            cx.notify();
        })
        .detach();
    }
    fn rejoin_on_close(&self) -> bool {
        if !self.paired {
            return false;
        }
        if !self.blocks_workspace_action() {
            let _ = self.events.try_send(BridgeMessage::Join);
        }
        true
    }

    fn permits_action(&self, action: &GuiAction) -> bool {
        !self.operation_in_flight()
            || matches!(
                action,
                GuiAction::Confirm(fyler_gui::confirm::ConfirmChoice::Cancel)
                    | GuiAction::ShellIconRequest(_)
                    | GuiAction::PickerQuery { .. }
                    | GuiAction::PickerClosed { .. }
                    | GuiAction::LoaderCancel
                    | GuiAction::FeedbackClosed
            )
    }

    fn send(&self, action: GuiAction) {
        if self.permits_action(&action) {
            let _ = self.action_tx.send(action);
        }
    }
    fn explorer(
        &mut self,
        action: crate::explorer_registration::Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        anyhow::ensure!(
                            !fyler_fsops::privilege::is_elevated()?,
                            "Open a normal non-elevated fyler window to manage Explorer integration"
                        );
                        crate::explorer_registration::run(action)
                    })
                    .await;
                let _ = cx.update(|_, cx| {
                    view.update(cx, |this, cx| {
                        this.dialogs.explorer_result(result);
                        cx.notify();
                    })
                });
            })
            .detach();
    }

    fn refresh_recycle_bin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.dialogs.recycle_view() else {
            return;
        };
        let (invalidated, begin) = state.live_read(std::time::Instant::now());
        if state.update_preview(window) || invalidated || begin {
            cx.notify();
        }
        if !begin {
            return;
        }
        let (drive, query, cancel) = (state.drive, state.query, state.cancelled.clone());
        let view = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { crate::shell_host::list_recycle_bin(drive, &cancel) })
                    .await;
                let _ = cx.update(|_, cx| {
                    view.update(cx, |this, cx| {
                        // Never publish a completion into a closed/reopened view.
                        this.dialogs.load_recycle_bin_result(query, result);
                        cx.notify();
                    })
                });
            })
            .detach();
    }

    fn preview_recycle(
        &mut self,
        name: String,
        target: Option<Box<fyler_fsops::recycle::purge::PurgeTarget>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use std::time::Instant;
        let Some(state) = self.dialogs.recycle_view() else {
            return;
        };
        let query = state.query;
        let (serial, cancel) = state.begin_preview(name, target.is_some());
        let Some(target) = target else {
            return;
        };
        let target = Arc::from(target);
        let view = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                loop {
                    let target = Arc::clone(&target);
                    let cancel = cancel.clone();
                    let (proof, doc) = cx
                        .background_executor()
                        .spawn(async move {
                            let proof = crate::preview::Freshness::new(serial, Instant::now());
                            (
                                proof,
                                crate::shell_host::preview_recycle(&target, &cancel).ok(),
                            )
                        })
                        .await;
                    let result = cx.update(|window, cx| {
                        view.update(cx, |this, cx| {
                            let Some(state) =
                                this.dialogs.recycle_view().filter(|v| v.query == query)
                            else {
                                return false;
                            };
                            let shown = state.publish_preview(proof, doc, window);
                            cx.notify();
                            shown
                        })
                    });
                    if !matches!(result, Ok(Ok(true))) {
                        break;
                    }
                    cx.background_executor()
                        .timer(proof.refresh_after(Instant::now()))
                        .await;
                    let still_current = cx.update(|_, cx| {
                        view.update(cx, |this, _| {
                            this.dialogs
                                .recycle_view()
                                .is_some_and(|v| v.query == query && v.preview_current(serial))
                        })
                    });
                    if !matches!(still_current, Ok(Ok(true))) {
                        break;
                    }
                }
            })
            .detach();
    }

    fn run_recycle_job(
        &mut self,
        plan: crate::save_host::recycle::Plan,
        cancel: Arc<std::sync::atomic::AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight() {
            return;
        }
        let Some(listing) = self.dialogs.take_recycle_view() else {
            return;
        };
        // The listing's cancellation flag only covers enumeration/preview.
        // The exact confirmed plan has its own execution token and outlives it.
        let query = listing.query;
        drop(listing);
        let total = plan.len();
        self.shared_operation_busy
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.recycle_job = Some(RecycleJob {
            query,
            cancel: cancel.clone(),
            completed: 0,
            total,
        });

        let view = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let (tx, rx) = async_channel::bounded(1);
                let job = cx.background_executor().spawn(async move {
                    crate::save_host::recycle::execute(&plan, &cancel, |completed, total| {
                        let _ = tx.try_send((completed, total));
                    })
                });
                while let Ok((done, count)) = rx.recv().await {
                    let _ = cx.update(|_, cx| {
                        view.update(cx, |this, cx| {
                            if let Some(job) = this.recycle_job.as_mut().filter(|job| {
                                job.query == query && job.total == count && done <= count
                            }) {
                                job.completed = job.completed.max(done);
                                cx.notify();
                            }
                        })
                    });
                }
                let result = job.await;
                let _ = cx.update(|window, cx| {
                    view.update(cx, |this, cx| {
                        if this
                            .recycle_job
                            .as_ref()
                            .is_none_or(|job| job.query != query)
                        {
                            return;
                        }
                        this.shared_operation_busy
                            .store(false, std::sync::atomic::Ordering::Relaxed);
                        this.recycle_job = None;
                        match result {
                            Ok(result) if result.all_succeeded => this
                                .dialogs
                                .note_operation_success(format!("Recycle Bin: {total} completed")),
                            Ok(result) => this
                                .dialogs
                                .queue_operation_issue("Recycle Bin result".into(), result.lines),
                            Err(error) => this.dialogs.queue_operation_issue(
                                "Recycle Bin result".into(),
                                vec![
                                    format!("Operation outcome unavailable: {error:#}"),
                                    "Review recovery before any retry.".into(),
                                ],
                            ),
                        }
                        this.schedule_operation_feedback(window, cx);
                        cx.notify();
                    })
                });
            })
            .detach();
    }

    fn recycle_job_status(&self) -> Option<(String, bool)> {
        let job = self.recycle_job.as_ref()?;
        let running = !job.cancel.load(std::sync::atomic::Ordering::Acquire);
        Some((
            format!(
                "Recycle Bin: {} / {} completed{}",
                job.completed,
                job.total,
                if running {
                    ""
                } else {
                    " · stopping after current item…"
                }
            ),
            running,
        ))
    }

    fn cancel_recycle_job(&mut self) -> bool {
        self.recycle_job
            .as_ref()
            .is_some_and(|job| !job.cancel.swap(true, std::sync::atomic::Ordering::AcqRel))
    }

    fn has_modal(&self) -> bool {
        self.dialogs.is_open()
            || self.preview.popup
            || self
                .global
                .as_ref()
                .and_then(global::Global::session)
                .is_some()
    }

    fn operation_in_flight(&self) -> bool {
        self.dialogs.has_running_operation()
            || self
                .shared_operation_busy
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn blocks_workspace_action(&self) -> bool {
        self.has_modal() || self.operation_in_flight() || self.dialogs.review_pending()
    }

    fn async_cancel(&mut self, cx: &mut Context<Self>) {
        if !self.has_modal()
            && !self.cancel_recycle_job()
            && let Some(action) = self.dialogs.cancel_running()
        {
            // Separate from modal Confirm dispatch: it cannot approve or
            // interact with whichever utility dialog happens to be open.
            self.send(action);
        }
        cx.notify();
    }

    fn render_operation_status(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        use components::{self as ui, ButtonKind, Tone};
        let (label, tone, cancel) = self
            .recycle_job_status()
            .map(|(label, cancel)| (label, Tone::Info, cancel))
            .or_else(|| self.dialogs.operation_status(std::time::Instant::now()))?;
        Some(
            div()
                .flex_none()
                .max_w(gpui::relative(0.52))
                .min_w_0()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    ui::pill(tone)
                        .min_w_0()
                        .flex_shrink_1()
                        .truncate()
                        .child(label),
                )
                .when(cancel && !self.has_modal(), |status| {
                    status.child(
                        ui::button(
                            "cancel-running-operation",
                            "Cancel",
                            ButtonKind::Secondary,
                            false,
                        )
                        .py_0()
                        .text_size(px(12.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.async_cancel(cx);
                            cx.stop_propagation();
                        })),
                    )
                })
                .into_any_element(),
        )
    }

    fn update_insert_caret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = match self.input_target(window) {
            Some(crate::ime::Target::Pane(pane)) => self.workspace.insert_caret_target(pane),
            _ => None,
        };
        if self.workspace.insert_blink.update(target) {
            self.insert_blink_task = None;
        }
        if target.is_none() || self.insert_blink_task.is_some() {
            return;
        }
        let view = cx.entity().downgrade();
        self.insert_blink_task = Some(window.spawn(cx, async move |cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            let _ = cx.update(|_, cx| {
                view.update(cx, |this, cx| {
                    this.insert_blink_task = None;
                    if this.workspace.insert_blink.tick() {
                        cx.notify();
                    }
                })
            });
        }));
    }

    fn schedule_operation_feedback(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(until) = self.dialogs.operation_notice_deadline() else {
            return;
        };
        let view = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                cx.background_executor()
                    .timer(until.saturating_duration_since(std::time::Instant::now()))
                    .await;
                let _ = cx.update(|_, cx| view.update(cx, |_, cx| cx.notify()));
            })
            .detach();
    }

    fn remember_preview(&self) {
        if let Some(pane_id) = self.workspace.active() {
            self.send(GuiAction::Editor {
                pane_id,
                event: EditorEvent::PreviewPreferences {
                    side: self.preview.side,
                    width: self.preview.width,
                },
            });
        }
    }

    fn dialog_action(&mut self, action: GuiAction, cx: &mut Context<Self>) {
        if !self.permits_action(&action)
            || (self.operation_in_flight() && self.dialogs.operation_approval_open())
        {
            return;
        }
        let starts_operation = self.dialogs.file_plan_open()
            && matches!(
                action,
                GuiAction::Confirm(fyler_gui::confirm::ConfirmChoice::Approve)
            );
        self.dialogs.on_action(&action);
        if starts_operation {
            // Reserve before another window can approve a Bin job in the gap
            // between dispatching approval and receiving worker startup.
            self.pending_approval = self.action_tx.send(action).is_ok();
            self.shared_operation_busy
                .store(self.pending_approval, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.send(action);
        }
        cx.notify();
    }

    fn receive(&mut self, event: GuiEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let GuiEvent::Editor { event, pane_id } = &event {
            match event {
                EditorEvent::FocusPreview
                    if !self.has_modal() && self.workspace.active() == Some(*pane_id) =>
                {
                    self.preview.side = true;
                    self.preview.focused = true;
                    self.remember_preview();
                    cx.notify();
                    return;
                }
                EditorEvent::Preview { popup, line }
                    if !self.blocks_workspace_action()
                        && !self.workspace.ime.composing()
                        && self.workspace.active() == Some(*pane_id) =>
                {
                    if *popup {
                        let fixed = self.workspace.preview_target(*line);
                        if line.is_some() && fixed.is_none() {
                            return;
                        }
                        self.preview.open_popup(line.and(fixed));
                    } else {
                        self.preview.side = !self.preview.side;
                        self.remember_preview();
                        self.preview.focused = false;
                    }
                    cx.notify();
                    return;
                }
                EditorEvent::ToggleAnchor if self.workspace.active() == Some(*pane_id) => {
                    Workspace::toggle_anchor(self, window, cx);
                    return;
                }
                EditorEvent::ToggleDockFocus
                    if !self.has_modal() && self.workspace.active() == Some(*pane_id) =>
                {
                    self.dialogs
                        .show_locations(*pane_id, self.workspace.locations());
                    cx.notify();
                    return;
                }
                EditorEvent::ExplorerSettings
                    if !self.has_modal() && self.workspace.active() == Some(*pane_id) =>
                {
                    self.dialogs.show_explorer();
                    self.explorer(crate::explorer_registration::Action::Inspect, window, cx);
                    cx.notify();
                    return;
                }
                EditorEvent::ShowHelp if !self.has_modal() => {
                    self.dialogs.show_help(self.workspace.help_entries());
                    cx.notify();
                    return;
                }
                EditorEvent::WindowCloseRequested => {
                    self.request_close(window, cx);
                    return;
                }
                EditorEvent::WindowMaximizeRequested if !self.has_modal() => {
                    window.zoom_window();
                    return;
                }
                EditorEvent::WindowMinimizeRequested if !self.has_modal() => {
                    window.minimize_window();
                    return;
                }
                _ => {}
            }
        }
        match event {
            GuiEvent::TabDetails {
                pane_id,
                tab,
                restore_preview,
            } => {
                if restore_preview {
                    self.preview.side = tab.preview;
                    self.preview.width = tab.preview_width;
                    self.preview.focused = false;
                }
                self.workspace.event(
                    GuiEvent::TabDetails {
                        pane_id,
                        tab,
                        restore_preview,
                    },
                    window,
                    cx,
                );
            }
            GuiEvent::ShowFilePicker {
                pane_id,
                initial_query,
            } => {
                // Keep the existing runtime picker lifetime handshake on denial.
                if self
                    .shared_operation_busy
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    self.send(GuiAction::PickerClosed { pane_id });
                    return;
                }
                let (session, initial) = self.dialogs.open_picker(pane_id, initial_query);
                self.send(initial);
                cx.notify();
                let weak = cx.entity().downgrade();
                window
                    .spawn(cx, async move |cx| {
                        loop {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(200))
                                .await;
                            let active = cx.update(|_, cx| {
                                weak.update(cx, |this, cx| {
                                    let Some((expired, action)) = this.dialogs.picker_tick(session)
                                    else {
                                        return false;
                                    };
                                    if expired {
                                        cx.notify();
                                    }
                                    if let Some(action) = action {
                                        this.send(action);
                                    }
                                    true
                                })
                            });
                            if !matches!(active, Ok(Ok(true))) {
                                break;
                            }
                        }
                    })
                    .detach();
            }
            GuiEvent::ActivateWindow(_) => window.activate_window(),
            GuiEvent::PreviewSource {
                request, source, ..
            } => self.preview_source(request, source, window, cx),
            GuiEvent::ShowRecycleBin { drive } => {
                if self.blocks_workspace_action() {
                    cx.notify();
                    return;
                }
                self.recycle_query = self.recycle_query.wrapping_add(1);
                let query = self.recycle_query;
                self.dialogs.show_recycle_bin(drive, query);
                if let Some(state) = self.dialogs.recycle_view() {
                    state.watch =
                        window
                            .window_handle()
                            .ok()
                            .and_then(|handle| match handle.as_raw() {
                                RawWindowHandle::Win32(raw) => {
                                    fyler_fsops::recycle::watch::Watch::attach(
                                        raw.hwnd.get().cast_unsigned(),
                                    )
                                    .ok()
                                }
                                _ => None,
                            });
                    state.manual_refresh(std::time::Instant::now());
                }
                self.refresh_recycle_bin(window, cx);
                let view = cx.entity().downgrade();
                window
                    .spawn(cx, async move |cx| {
                        loop {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(250))
                                .await;
                            let alive = cx.update(|window, cx| {
                                view.update(cx, |this, cx| {
                                    if this.dialogs.recycle_bin() != Some((drive, query)) {
                                        return false;
                                    }
                                    this.refresh_recycle_bin(window, cx);
                                    true
                                })
                            });
                            if !matches!(alive, Ok(Ok(true))) {
                                break;
                            }
                        }
                    })
                    .detach();
                cx.notify();
            }
            GuiEvent::NativeDropFinished { id, success } => {
                if let Some(target) = &mut self.native_drop {
                    target.finish(id, success);
                }
                cx.notify();
            }
            GuiEvent::CloseAfterDiscard => {
                self.dialogs.event(GuiEvent::CloseAfterDiscard);
                self.close_after_discard = true;
                self.close_now(window, cx);
            }
            GuiEvent::CloseAfterSave => {
                self.dialogs.event(GuiEvent::CloseAfterSave);
                if !self.workspace.is_dirty() {
                    self.close_now(window, cx);
                } else if !self.close_after_save_pending {
                    self.close_after_save_pending = true;
                    let view = cx.entity().downgrade();
                    window
                        .spawn(cx, async move |cx| {
                            cx.background_executor()
                                .timer(std::time::Duration::from_secs(2))
                                .await;
                            let _ = cx.update(|window, cx| {
                                view.update(cx, |this, cx| {
                                    this.close_after_save_pending = false;
                                    if this.workspace.is_dirty() || this.blocks_workspace_action() {
                                        this.workspace.event(
                                            GuiEvent::FatalError(
                                                "Window kept open because there are unsaved edits."
                                                    .to_owned(),
                                            ),
                                            window,
                                            cx,
                                        );
                                    } else {
                                        this.close_now(window, cx);
                                    }
                                })
                            });
                        })
                        .detach();
                }
            }
            GuiEvent::CopyPath(path) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(path));
            }
            event => {
                let prior_notice = self.dialogs.operation_notice_deadline();
                let prior_running = self.dialogs.has_running_operation();
                let settles_approval = self.pending_approval
                    && matches!(
                        &event,
                        GuiEvent::ShowApplyProgress { .. }
                            | GuiEvent::CloseDialog
                            | GuiEvent::ShowValidationErrors(_)
                            | GuiEvent::ShowReport { .. }
                            | GuiEvent::ShowUndoReport { .. }
                            | GuiEvent::ShowActionReport { .. }
                            | GuiEvent::ShowTransferReport(_)
                            | GuiEvent::ShowImportReport { .. }
                    );
                if settles_approval {
                    self.pending_approval = false;
                }
                match self.dialogs.event(event) {
                    Some(event) => self.workspace.event(event, window, cx),
                    None => {
                        let running = self.dialogs.has_running_operation();
                        if running != prior_running || settles_approval {
                            self.shared_operation_busy
                                .store(running, std::sync::atomic::Ordering::Relaxed);
                        }
                        if prior_notice != self.dialogs.operation_notice_deadline() {
                            self.schedule_operation_feedback(window, cx);
                        }
                        cx.notify();
                    }
                }
            }
        }
    }

    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rejoin_on_close() {
            return;
        }
        if self.blocks_workspace_action() {
            return;
        }
        if self.workspace.is_dirty() {
            self.dialogs.ask_close(
                self.workspace
                    .active()
                    .expect("a dirty workspace has an active pane"),
                self.workspace.can_save_dirty(),
            );
            cx.notify();
            return;
        }
        self.close_now(window, cx);
    }
    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.rejoin_on_close() {
            return false;
        }
        if self.operation_in_flight() || self.dialogs.review_pending() {
            return false;
        }
        if self.close_approved && (self.close_after_discard || !self.workspace.is_dirty()) {
            self.record_geometry(window);
            self.native_drop.take();
            return true;
        }
        if self.blocks_workspace_action() {
            return false;
        }
        if self.workspace.is_dirty() {
            self.dialogs.ask_close(
                self.workspace
                    .active()
                    .expect("a dirty workspace has an active pane"),
                self.workspace.can_save_dirty(),
            );
            cx.notify();
            return false;
        }
        self.record_geometry(window);
        self.native_drop.take();
        true
    }

    fn close_now(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.close_approved = true;
        self.record_geometry(window);
        self.native_drop.take();
        cx.quit();
    }

    fn handle_native_wake(&mut self, window: &Window, cx: &mut Context<Self>) {
        let request = self
            .native_drop
            .as_mut()
            .and_then(|target| target.take_request());
        let Some(request) = request else {
            cx.notify();
            return;
        };
        let scale = window.scale_factor();
        let target = if self.blocks_workspace_action() {
            None
        } else {
            self.workspace.target(Point {
                x: px(request.position.0 as f32 / scale),
                y: px(request.position.1 as f32 / scale),
            })
        };
        if let Some((pane_id, line)) = target {
            if self
                .action_tx
                .send(GuiAction::FilesDropped {
                    pane_id,
                    line,
                    paths: request.paths,
                    effect: request.effect,
                    native_id: Some(request.id),
                })
                .is_err()
            {
                self.finish_native_drop(request.id, false);
            }
        } else {
            self.finish_native_drop(request.id, false);
        }
        cx.notify();
    }

    fn finish_native_drop(&mut self, id: u64, success: bool) {
        if let Some(target) = &mut self.native_drop {
            target.finish(id, success);
        }
    }

    fn record_geometry(&self, window: &Window) {
        let bounds = window.window_bounds().get_bounds();
        let Some(geometry) = WindowGeometry::new(
            bounds.size.width.into(),
            bounds.size.height.into(),
            bounds.origin.x.into(),
            bounds.origin.y.into(),
            window.is_maximized(),
            window.scale_factor(),
        ) else {
            return;
        };
        if let Ok(mut stored) = self.window_geometry.lock() {
            *stored = Some(geometry);
        }
    }
}

impl Render for WorkspaceWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Do not steal a picker, help, preview, or preedit from the user.
        if !self.has_modal() && !self.workspace.ime.composing() {
            self.dialogs.present_pending_result();
        }
        if self.workspace.ime.composing()
            && !self
                .input_target(window)
                .is_some_and(|owner| self.workspace.ime.owns(owner))
        {
            self.workspace.ime.interrupt();
        }
        if self.blocks_workspace_action() {
            self.workspace.close_context();
        }
        let canvas = self.workspace.chrome_palette().canvas;
        if self.hidden_caption_canvas != Some(canvas)
            && let Some(hwnd) = native_hwnd(window)
        {
            // Keep the actual HWND title for Alt-Tab, accessibility and
            // workspace enumeration. Only the Windows 11 DWM text is hidden.
            fyler_fsops::window_caption::set_native_caption_palette(hwnd, canvas, canvas);
            self.hidden_caption_canvas = Some(canvas);
        }
        self.maybe_start_global(window, cx);
        self.record_geometry(window);
        let global = self.render_global(cx);
        let preview = self.draw_preview(window, cx);
        let (preview, popup) = if self.preview.popup {
            (None, preview)
        } else {
            (preview, None)
        };
        self.update_insert_caret(window, cx);
        let width = window.viewport_size().width.as_f32();
        let anchor_width = (width * 0.20).min((width - self.preview.dock_width_at(width)) * 0.35);
        let workspace = self.workspace.render(window, anchor_width, cx);
        let titlebar = self
            .workspace
            .render_titlebar(width, window.is_maximized(), cx);
        let terminal = self.workspace.render_terminal(
            window,
            !self.blocks_workspace_action() && !self.preview.focused,
            self.render_operation_status(cx),
            cx,
        );
        let context_menu = self.workspace.render_context_menu(window, cx);
        let dialog = self.dialogs.render(
            window.viewport_size().height.as_f32(),
            self.workspace.input_focus(),
            &self.workspace.ime,
            self.workspace.confirm_detail(),
            |key| self.workspace.shell_icon(key),
            cx,
        );
        for key in self.workspace.icon_requests() {
            self.send(GuiAction::ShellIconRequest(key));
        }
        div()
            .size_full()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                if window.is_window_active() && this.preview_browse_key(key) {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if matches!(this.input_target(window), Some(crate::ime::Target::Pane(_)))
                    && this.workspace.insert_blink.restart()
                {
                    this.insert_blink_task = None;
                    cx.notify();
                }
                if !this.blocks_workspace_action() && Workspace::context_key(this, key, cx) {
                    cx.stop_propagation();
                    return;
                }
                if !this.has_modal()
                    && (this.dialogs.has_running_operation() || this.recycle_job.is_some())
                    && key.key == "escape"
                    && key.modifiers.number_of_modifiers() == 0
                    && !this.workspace.ime.composing()
                {
                    this.async_cancel(cx);
                    cx.stop_propagation();
                } else if (this.operation_in_flight()
                    && this
                        .global
                        .as_ref()
                        .and_then(global::Global::session)
                        .is_some()
                    && key.key != "escape")
                    || this.global_key(key, window, cx)
                {
                    cx.stop_propagation();
                } else if this.global.is_some()
                    && !this.blocks_workspace_action()
                    && key.modifiers.control
                    && key.modifiers.shift
                    && key.key.eq_ignore_ascii_case("f")
                {
                    this.open_global(window, cx);
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.has_modal() {
                    return;
                }
                if this.dialogs.help_open() {
                    let stroke = &event.keystroke;
                    let search = this.dialogs.help_session();
                    if search.is_some_and(|session| {
                        this.workspace.ime.owns(crate::ime::Target::Help(session))
                    }) {
                        // The IME, not the modal, gets the first Escape/Enter
                        // while there is marked text to cancel or commit.
                        return;
                    }
                    let paste_requested = search.is_some()
                        && ((stroke.modifiers.control
                            && stroke.modifiers.number_of_modifiers() == 1
                            && stroke.key.eq_ignore_ascii_case("v"))
                            || (stroke.modifiers.shift
                                && stroke.modifiers.number_of_modifiers() == 1
                                && stroke.key == "insert"));
                    if search.is_some()
                        && !paste_requested
                        && stroke.key_char.is_none()
                        && !stroke.modifiers.control
                        && !stroke.modifiers.alt
                        && !stroke.modifiers.platform
                        && !matches!(stroke.key.as_str(), "escape" | "enter" | "backspace")
                    {
                        // Don't suppress Windows' TranslateMessage for IME
                        // and packet input that has no printable key event.
                        return;
                    }
                    let clipboard = if paste_requested {
                        cx.read_from_clipboard().and_then(|item| item.text())
                    } else {
                        None
                    };
                    this.dialogs.help_key(stroke, clipboard.as_deref());
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if this.operation_in_flight() && this.dialogs.operation_approval_open() {
                    cx.stop_propagation();
                    return;
                }
                if this.workspace.ime.composing() && this.dialogs.picker_session().is_some() {
                    // An IME acceptance key is never consent to reveal a result.
                    cx.stop_propagation();
                    return;
                }
                if let Some(key) = this.dialogs.explorer_key(&event.keystroke) {
                    if let crate::explorer_registration::settings::Key::Run(action) = key {
                        this.explorer(action, window, cx);
                    }
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if let Some(key) = this.dialogs.recycle_bin_key(&event.keystroke) {
                    match key {
                        recycle_bin::Key::Consume => {}
                        recycle_bin::Key::Execute(plan, cancel) => {
                            this.run_recycle_job(plan, cancel, window, cx)
                        }
                        recycle_bin::Key::Close => this.dialogs.close_recycle_bin(),
                        recycle_bin::Key::ClosePreview => {
                            if let Some(state) = this.dialogs.recycle_view() {
                                state.close_preview(window);
                            }
                        }
                        recycle_bin::Key::Preview(name, target) => {
                            this.preview_recycle(name, target, window, cx)
                        }
                        recycle_bin::Key::Refresh => {
                            if let Some(state) = this.dialogs.recycle_view() {
                                state.manual_refresh(std::time::Instant::now());
                            }
                            this.refresh_recycle_bin(window, cx);
                        }
                    }
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if let Some(action) = this.dialogs.key(&event.keystroke) {
                    this.dialog_action(action, cx);
                } else {
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .relative()
            .flex()
            .flex_col()
            .child(div().h(px(crate::titlebar_layout::HEIGHT)).flex_none())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(div().flex_1().min_w_0().h_full().child(workspace))
                    .children(preview),
            )
            .children(terminal)
            .children(context_menu)
            .children(popup)
            .children(dialog)
            .children(global)
            // The caption stays above client overlays, like the former native bar.
            .child(titlebar)
    }
}

fn native_hwnd(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

fn restore_bounds(
    initial: Option<StartupWindow>,
    cx: &App,
) -> (WindowBounds, Option<gpui::DisplayId>) {
    use crate::window_layout::fit_axis;
    let saved = initial.map(|w| w.geometry);
    let anchor = initial.filter(|w| w.apply_position).and_then(|w| {
        let (id, physical_width) =
            fyler_fsops::display::intersecting_monitor(w.geometry.physical_outer_rect())?;
        let display = cx
            .displays()
            .into_iter()
            .find(|d| u64::from(d.id()) == id)?;
        let scale = physical_width as f32 / display.bounds().size.width.as_f32();
        (scale.is_finite() && scale > 0.).then_some((display, w.geometry.scale / scale))
    });
    let ratio = anchor.as_ref().map(|(_, factor)| *factor);
    let display = anchor.map(|(d, _)| d).or_else(|| cx.primary_display());
    let width = saved.map_or(INITIAL_WIDTH, |s| s.inner_width);
    let height = saved.map_or(INITIAL_HEIGHT, |s| s.inner_height);
    let bounds = if let Some(screen) = &display {
        let work = screen.visible_bounds();
        let (x, width) = fit_axis(
            saved.map(|s| s.outer_x).zip(ratio),
            width,
            work.origin.x.as_f32(),
            work.size.width.as_f32(),
        );
        let (y, height) = fit_axis(
            saved.map(|s| s.outer_y).zip(ratio),
            height,
            work.origin.y.as_f32(),
            work.size.height.as_f32(),
        );
        Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
    } else {
        Bounds::centered(None, size(px(INITIAL_WIDTH), px(INITIAL_HEIGHT)), cx)
    };
    let bounds = if saved.is_some_and(|g| g.maximized) {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    };
    (bounds, display.map(|d| d.id()))
}

/// Start the GPUI production workspace and bridge its GUI events without polling.
pub(super) fn run(
    event_rx: mpsc::Receiver<GuiEvent>,
    action_tx: mpsc::Sender<GuiAction>,
    gui_options: GuiOptions,
    event_dequeued: Arc<dyn Fn() + Send + Sync>,
    initial_window: Option<StartupWindow>,
    windows: crate::session::WindowBook,
) -> anyhow::Result<()> {
    let (bridge_tx, bridge_rx) = async_channel::unbounded::<BridgeMessage>();
    let forwarding_tx = bridge_tx.clone();
    thread::Builder::new()
        .name("fyler-gpui-events".to_owned())
        .stack_size(256 * 1024)
        .spawn(move || {
            while let Ok(event) = event_rx.recv() {
                event_dequeued();
                if forwarding_tx
                    .send_blocking(BridgeMessage::Gui(event))
                    .is_err()
                {
                    break;
                }
            }
        })
        .context("Failed to start GPUI event forwarding")?;

    let startup_error = Arc::new(Mutex::new(None::<anyhow::Error>));
    let startup_error_for_run = Arc::clone(&startup_error);
    let app = Application::with_platform(Rc::new(gpui_windows::WindowsPlatform::new(false)?));
    app.run(move |cx: &mut App| {
        let (bounds, display_id) = restore_bounds(initial_window, cx);
        let options = WindowOptions {
            display_id,
            window_bounds: Some(bounds),
            window_min_size: Some(size(px(crate::titlebar_layout::MIN_WIDTH), px(96.))),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("fyler".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let event_rx = bridge_rx.clone();
        let action_tx = action_tx.clone();
        let window_geometry = windows.primary.clone();
        let book = windows.clone();
        let startup_error_for_window = Arc::clone(&startup_error_for_run);
        let wake_tx = bridge_tx.clone();
        let opened = cx.open_window(options, move |window, cx| {
            let native_drop = match HasWindowHandle::window_handle(window) {
                Ok(handle) => match handle.as_raw() {
                    RawWindowHandle::Win32(handle) => {
                        let wake = wake_tx.clone();
                        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                            let _ = wake.try_send(BridgeMessage::Wake);
                        });
                        match fyler_fsops::drop_target::replace(handle.hwnd.get(), repaint) {
                            Ok(target) => Some(target),
                            Err(error) => {
                                if let Ok(mut startup_error) = startup_error_for_window.lock() {
                                    *startup_error =
                                        Some(error.context("Install native file drop target"));
                                }
                                cx.quit();
                                None
                            }
                        }
                    }
                    _ => {
                        if let Ok(mut startup_error) = startup_error_for_window.lock() {
                            *startup_error = Some(anyhow::anyhow!(
                                "GPUI did not provide a Win32 window handle"
                            ));
                        }
                        cx.quit();
                        None
                    }
                },
                Err(error) => {
                    if let Ok(mut startup_error) = startup_error_for_window.lock() {
                        *startup_error = Some(error.into());
                    }
                    cx.quit();
                    None
                }
            };
            let ready = action_tx.clone();
            window.on_next_frame(move |_, _| {
                let _ = ready.send(GuiAction::DesktopReady);
            });
            let view = cx.new(|cx: &mut Context<WorkspaceWindow>| {
                WorkspaceWindow::observe_focus(window, cx);
                WorkspaceWindow {
                    events: wake_tx,
                    paired: false,
                    workspace: Workspace::new(gui_options, cx),
                    hidden_caption_canvas: None,
                    insert_blink_task: None,
                    preview: Default::default(),
                    dialogs: Dialogs::new(),
                    action_tx,
                    window_geometry,
                    native_drop,
                    close_approved: false,
                    close_after_discard: false,
                    close_after_save_pending: false,
                    recycle_query: 0,
                    recycle_job: None,
                    shared_operation_busy: Default::default(),
                    pending_approval: false,
                    global: Some(global::Global::new()),
                }
            });
            let close = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                close
                    .update(cx, |this, cx| this.should_close(window, cx))
                    .unwrap_or(true)
            });
            let bridge_view = view.downgrade();
            window
                .spawn(cx, async move |cx| {
                    let mut desktop = desktop::Desktop::new(book);
                    while let Ok(message) = event_rx.recv().await {
                        let result = cx.update(|window, cx| {
                            bridge_view.update(cx, |this, view_cx| {
                                desktop.dispatch(message, this, window, view_cx)
                            })
                        });
                        if !matches!(result, Ok(Ok(()))) {
                            break;
                        }
                    }
                })
                .detach();
            view
        });
        if let Err(error) = opened {
            if let Ok(mut startup_error) = startup_error_for_run.lock() {
                *startup_error = Some(error.context("Failed to open GPUI workspace window"));
            }
            cx.quit();
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    match startup_error.lock() {
        Ok(mut error) => match error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        },
        Err(_) => bail!("GPUI startup error state is poisoned"),
    }
}
