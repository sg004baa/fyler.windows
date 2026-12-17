use crate::explorer_registration::{
    Action as ExplorerAction,
    settings::{Key as ExplorerKey, View as Explorer},
};
use crate::picker::view::{History as PickerHistory, View as PickerView};
use std::{fmt, path::PathBuf, time::Instant};

use fyler_core::{
    ValidateError,
    feedback::FeedbackKind,
    pane::PaneId,
    plan::{FsOperation, OperationPlan},
    report::{ApplyProgress, CommitReport, OpOutcome},
    transfer::{DropEffect, ImportOp, TransferKind, TransferOp},
};
use fyler_gui::{
    app::{FeedbackResultKind, GuiAction, GuiEvent},
    confirm::{ConfirmChoice, ConfirmDetail, OpKind, plan_groups, transfer_operation_label},
};
use gpui::{AnyElement, Context, Keystroke, div, prelude::*, px, relative, rgb, rgba};

enum Choice {
    Directory(String),
    Workspace(String),
    RecycleBin,
}

enum Dialog {
    ReviewTabs {
        pane_id: PaneId,
        token: u64,
        operation: String,
        modified: Vec<String>,
        discard: bool,
    },
    Explorer(Explorer),
    Choices {
        pane_id: PaneId,
        locations: bool,
        items: Vec<(String, Choice)>,
        query: String,
        selected: usize,
    },
    Plan {
        title: String,
        approve_label: String,
        zip_keep_both: Option<PaneId>,
        review: Option<OperationPlan>,
        lines: Vec<Line>,
        warnings: Vec<String>,
        overwrites: Vec<String>,
        waiting: bool,
    },
    Progress {
        title: String,
        completed: usize,
        total: usize,
        current: Option<String>,
        cancel_requested: bool,
        waiting: bool,
    },
    Loader {
        title: String,
        path: PathBuf,
        entries: usize,
        cancel_requested: bool,
        waiting: bool,
    },
    Report {
        title: String,
        lines: Vec<Line>,
        warning: Option<String>,
    },
    UndoRecovery {
        lines: Vec<String>,
        waiting: bool,
    },
    CloseUnsaved {
        active: PaneId,
        can_save: bool,
    },
    Picker(PickerView),
    Feedback {
        kind: FeedbackKind,
        body: String,
        result: Option<(FeedbackResultKind, String)>,
        submitting: bool,
    },
    Help {
        entries: Vec<fyler_core::keymap::HelpEntry>,
        query: String,
    },
    Validation(Vec<String>),
    RecycleBin(Box<super::recycle_bin::View>),
}

struct Line {
    text: String,
    warning: bool,
    error: bool,
}

impl Line {
    fn normal(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            warning: false,
            error: false,
        }
    }
    fn warning(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            warning: true,
            error: false,
        }
    }
    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            warning: false,
            error: true,
        }
    }
}

pub struct Dialogs {
    dialog: Option<Dialog>,
    picker_history: std::collections::BTreeMap<PaneId, PickerHistory>,
}

impl Dialogs {
    pub fn new() -> Self {
        Self {
            dialog: None,
            picker_history: Default::default(),
        }
    }
    pub fn is_open(&self) -> bool {
        self.dialog.is_some()
    }

    pub fn ask_close(&mut self, active: PaneId, can_save: bool) {
        self.dialog = Some(Dialog::CloseUnsaved { active, can_save });
    }

    pub fn open_picker(&mut self, pane: PaneId, prefix: &str) -> (u64, GuiAction) {
        let (mut view, action) = PickerView::open(pane, prefix);
        view.set_history(self.picker_history.get(&pane).cloned().unwrap_or_default());
        let session = view.session;
        self.dialog = Some(Dialog::Picker(view));
        (session, action)
    }

    pub fn picker_session(&self) -> Option<(PaneId, u64)> {
        let Dialog::Picker(view) = self.dialog.as_ref()? else {
            return None;
        };
        Some((view.pane, view.session))
    }
    pub fn commit_picker(&mut self, session: u64, text: &str) -> Option<GuiAction> {
        let Dialog::Picker(view) = self.dialog.as_mut()? else {
            return None;
        };
        if view.session != session {
            return None;
        }
        view.query.push_str(text);
        Some(view.edited())
    }

    pub fn picker_tick(&mut self, session: u64) -> Option<(bool, Option<GuiAction>)> {
        let Some(Dialog::Picker(view)) = &mut self.dialog else {
            return None;
        };
        (view.session == session).then(|| view.tick(Instant::now()))
    }

    pub fn show_locations(&mut self, pane_id: PaneId, items: Vec<(String, String)>) {
        self.dialog = Some(Dialog::Choices {
            pane_id,
            locations: true,
            items: items
                .into_iter()
                .map(|(label, path)| (label, Choice::Directory(path)))
                .chain([("Recycle Bin · all drives".into(), Choice::RecycleBin)])
                .collect(),
            query: String::new(),
            selected: 0,
        });
    }

    pub fn show_explorer(&mut self) {
        self.dialog = Some(Dialog::Explorer(Explorer::default()));
    }

    pub fn explorer_key(&mut self, stroke: &Keystroke) -> Option<ExplorerKey> {
        if let Some(Dialog::Explorer(view)) = self.dialog.as_mut() {
            let action = view.key(
                &stroke.key,
                stroke.modifiers.control && stroke.modifiers.number_of_modifiers() == 1,
            );
            if action == ExplorerKey::Close {
                self.dialog = None;
            }
            Some(action)
        } else {
            None
        }
    }

    pub fn explorer_result(&mut self, result: anyhow::Result<&'static str>) {
        if let Some(Dialog::Explorer(view)) = self.dialog.as_mut() {
            view.result = Some(result.map_err(|e| format!("{e:#}")));
        }
    }

    pub fn show_help(&mut self, entries: Vec<fyler_core::keymap::HelpEntry>) {
        self.dialog = Some(Dialog::Help {
            entries,
            query: String::new(),
        });
    }
    pub fn show_recycle_bin(&mut self, drive: Option<char>, query: u64) {
        self.dialog = Some(Dialog::RecycleBin(Box::new(super::recycle_bin::View::new(
            drive, query,
        ))));
    }

    pub fn recycle_bin(&self) -> Option<(Option<char>, u64)> {
        match self.dialog.as_ref() {
            Some(Dialog::RecycleBin(view)) => Some((view.drive, view.query)),
            _ => None,
        }
    }

    pub fn load_recycle_bin_result(
        &mut self,
        query: u64,
        result: anyhow::Result<Vec<fyler_fsops::recycle::RecycleEntry>>,
    ) {
        if let Some(Dialog::RecycleBin(view)) = &mut self.dialog
            && view.query == query
        {
            view.load_result(result);
        }
    }

    pub fn recycle_view(&mut self) -> Option<&mut super::recycle_bin::View> {
        match &mut self.dialog {
            Some(Dialog::RecycleBin(view)) => Some(view),
            _ => None,
        }
    }

    pub fn recycle_bin_key(&mut self, stroke: &Keystroke) -> Option<super::recycle_bin::Key> {
        match self.dialog.as_mut() {
            Some(Dialog::RecycleBin(view)) => Some(view.key(stroke)),
            _ => None,
        }
    }

    pub fn recycle_state(&mut self, query: u64) -> Option<&mut super::recycle_bin::State> {
        match self.dialog.as_mut() {
            Some(Dialog::RecycleBin(view)) if view.query == query => Some(&mut view.state),
            _ => None,
        }
    }

    pub fn close_recycle_bin(&mut self) {
        self.dialog = None;
    }

    pub fn event(&mut self, event: GuiEvent) -> Option<GuiEvent> {
        match event {
            GuiEvent::RemovePane(id) => {
                self.picker_history.remove(&id);
                return Some(GuiEvent::RemovePane(id));
            }
            GuiEvent::ShowPlan {
                plan,
                warnings,
                overwrites,
            } => {
                self.dialog = Some(Dialog::Plan {
                    title: "Confirm changes".into(),
                    approve_label: if overwrites.is_empty() {
                        "Apply"
                    } else {
                        "Overwrite + apply"
                    }
                    .into(),
                    review: Some(plan),
                    lines: vec![],
                    warnings,
                    overwrites: overwrites.into_iter().map(|p| p.to_string()).collect(),
                    waiting: false,
                    zip_keep_both: None,
                });
            }
            GuiEvent::ShowUndoPlan { lines } => {
                self.dialog = Some(plan_dialog(
                    "Confirm undo",
                    "Undo (y)",
                    lines.into_iter().map(Line::normal).collect(),
                ))
            }
            GuiEvent::ShowActionConfirm {
                zip_keep_both,
                title,
                approve_label,
                lines,
            } => {
                let mut dialog = plan_dialog(
                    title,
                    approve_label,
                    lines.into_iter().map(Line::normal).collect(),
                );
                if let Dialog::Plan {
                    zip_keep_both: slot,
                    ..
                } = &mut dialog
                {
                    *slot = zip_keep_both;
                }
                self.dialog = Some(dialog);
            }
            GuiEvent::ShowTransferPlan {
                plan,
                target,
                overwrites,
            } => {
                self.dialog = Some(Dialog::Plan {
                    title: "Confirm changes".into(),
                    approve_label: if overwrites.is_empty() {
                        "Approve (y)"
                    } else {
                        "Overwrite and apply (y)"
                    }
                    .into(),
                    lines: plan
                        .ops
                        .iter()
                        .map(|op| Line::normal(transfer_operation_label(op, Some(target))))
                        .collect(),
                    review: None,
                    warnings: vec![],
                    overwrites: overwrites
                        .into_iter()
                        .map(|p| p.display().to_string())
                        .collect(),
                    waiting: false,
                    zip_keep_both: None,
                });
            }
            GuiEvent::ShowImportPlan {
                plan,
                pane_id: _,
                overwrites,
            } => {
                self.dialog = Some(Dialog::Plan {
                    title: "Confirm import".into(),
                    approve_label: if overwrites.is_empty() {
                        "Approve (y)"
                    } else {
                        "Overwrite and apply (y)"
                    }
                    .into(),
                    lines: plan
                        .ops
                        .iter()
                        .map(|op| Line::normal(import_label(op, plan.effect)))
                        .collect(),
                    review: None,
                    warnings: vec![],
                    overwrites: overwrites
                        .into_iter()
                        .map(|p| p.display().to_string())
                        .collect(),
                    waiting: false,
                    zip_keep_both: None,
                });
            }
            GuiEvent::ShowDragCleanupConfirm { paths } => {
                self.dialog = Some(plan_dialog(
                    "Finish move",
                    "Move to Recycle Bin (y)",
                    paths
                        .into_iter()
                        .map(|p| Line::normal(p.display().to_string()))
                        .collect(),
                ))
            }
            GuiEvent::ShowApplyProgress { total } => {
                self.dialog = Some(progress("Applying changes", 0, total, None))
            }
            GuiEvent::ShowLoaderProgress { title, path } => {
                self.dialog = Some(Dialog::Loader {
                    title,
                    path,
                    entries: 0,
                    cancel_requested: false,
                    waiting: false,
                })
            }
            GuiEvent::LoaderProgress { entries } => {
                if let Some(Dialog::Loader {
                    entries: current, ..
                }) = &mut self.dialog
                {
                    *current = entries;
                }
            }
            GuiEvent::LoaderCancelRequested => {
                if let Some(Dialog::Loader {
                    cancel_requested,
                    waiting,
                    ..
                }) = &mut self.dialog
                {
                    *cancel_requested = true;
                    *waiting = false;
                }
            }
            GuiEvent::ApplyProgress(p) => self.apply_progress("Applying changes", p),
            GuiEvent::UndoProgress(p) => self.apply_progress("Undoing changes", p),
            GuiEvent::TransferProgress(p) => self.apply_progress("Transferring files", p),
            GuiEvent::ImportProgress(p) => self.apply_progress("Importing files", p),
            GuiEvent::ExtractProgress(p) => self.apply_progress("Extracting archive", p),
            GuiEvent::CompressProgress(p) => self.apply_progress("Compressing ZIP", p),
            GuiEvent::ApplyCancelRequested => {
                if let Some(Dialog::Progress {
                    cancel_requested,
                    waiting,
                    ..
                }) = &mut self.dialog
                {
                    *cancel_requested = true;
                    *waiting = false;
                }
            }
            GuiEvent::ShowReport(report) => {
                self.dialog = Some(report_dialog("Changes applied", report))
            }
            GuiEvent::ShowTransferReport(report) => {
                self.dialog = Some(report_dialog("Transfer result", report))
            }
            GuiEvent::ShowImportReport { report, effect } => {
                self.dialog = Some(import_report(report, effect))
            }
            GuiEvent::ShowUndoReport { lines, any_failed } => {
                self.dialog = Some(lines_report(
                    "Undo result",
                    lines,
                    any_failed,
                    "Some undo steps did not run.",
                ))
            }
            GuiEvent::ShowActionReport {
                title,
                lines,
                any_failed,
            } => {
                self.dialog = Some(lines_report(
                    &title,
                    lines,
                    any_failed,
                    "Some operations did not run.",
                ))
            }
            GuiEvent::ShowUndoRecovery { descriptions } => {
                self.dialog = Some(Dialog::UndoRecovery {
                    lines: descriptions,
                    waiting: false,
                })
            }
            GuiEvent::ShowValidationErrors(errors) => {
                self.dialog = Some(Dialog::Validation(
                    errors.iter().map(validation_label).collect(),
                ))
            }
            GuiEvent::ReviewTabs {
                pane_id,
                token,
                operation,
                modified,
            } => {
                self.dialog = Some(Dialog::ReviewTabs {
                    pane_id,
                    token,
                    operation,
                    modified,
                    discard: false,
                });
            }
            GuiEvent::Workspaces { pane_id, names } => {
                self.dialog = Some(Dialog::Choices {
                    pane_id,
                    locations: false,
                    items: names
                        .into_iter()
                        .map(|name| (name.clone(), Choice::Workspace(name)))
                        .collect(),
                    query: String::new(),
                    selected: 0,
                });
            }
            event @ GuiEvent::PickerResults { .. } => {
                if let Some(Dialog::Picker(view)) = &mut self.dialog {
                    view.receive(event, Instant::now());
                }
            }
            GuiEvent::ShowFeedback => {
                self.dialog = Some(Dialog::Feedback {
                    kind: FeedbackKind::Impression,
                    body: String::new(),
                    result: None,
                    submitting: false,
                })
            }
            GuiEvent::FeedbackResult { outcome, message } => {
                if let Some(Dialog::Feedback {
                    result, submitting, ..
                }) = &mut self.dialog
                {
                    *result = Some((outcome, message.to_owned()));
                    *submitting = false;
                }
            }
            GuiEvent::CloseDialog => self.dialog = None,
            GuiEvent::CloseAfterSave | GuiEvent::CloseAfterDiscard | GuiEvent::FatalError(_) => {
                return Some(event);
            }
            _ => return Some(event),
        }
        None
    }

    fn apply_progress<T: ProgressLabel>(&mut self, title: &str, progress: ApplyProgress<T>) {
        let (cancel_requested, waiting) = match self.dialog {
            Some(Dialog::Progress {
                cancel_requested,
                waiting,
                ..
            }) => (cancel_requested, waiting),
            _ => (false, false),
        };
        self.dialog = Some(Dialog::Progress {
            title: title.into(),
            completed: progress.completed,
            total: progress.total,
            current: progress.current.as_ref().map(ProgressLabel::label),
            cancel_requested,
            waiting,
        });
    }

    pub fn key(&mut self, stroke: &Keystroke) -> Option<GuiAction> {
        let key = stroke.key.as_str();
        let character = stroke.key_char.as_deref().unwrap_or(key);
        if key == "escape" {
            match self.dialog.as_ref()? {
                Dialog::CloseUnsaved { .. }
                | Dialog::Choices { .. }
                | Dialog::Help { .. }
                | Dialog::Report { .. }
                | Dialog::Validation(_) => {
                    self.dialog = None;
                    return None;
                }
                Dialog::Picker(view) => {
                    let action = GuiAction::PickerClosed { pane_id: view.pane };
                    self.dialog = None;
                    return Some(action);
                }
                Dialog::Feedback { .. } => {
                    self.dialog = None;
                    return Some(GuiAction::FeedbackClosed);
                }
                _ => {}
            }
        }
        if key == "enter" {
            match self.dialog.as_ref()? {
                Dialog::Help { .. } | Dialog::Report { .. } | Dialog::Validation(_) => {
                    self.dialog = None;
                    return None;
                }
                Dialog::Feedback {
                    result: Some(_), ..
                } => {
                    self.dialog = None;
                    return Some(GuiAction::FeedbackClosed);
                }
                _ => {}
            }
        }
        match self.dialog.as_mut()? {
            Dialog::Plan {
                waiting,
                zip_keep_both,
                ..
            } => {
                if !*waiting && key == "a" {
                    return zip_keep_both.map(GuiAction::ZipKeepBoth);
                }
                if *waiting {
                    return None;
                }
                match key {
                    "enter" => {
                        *waiting = true;
                        Some(GuiAction::Confirm(ConfirmChoice::Approve))
                    }
                    "escape" => {
                        *waiting = true;
                        Some(GuiAction::Confirm(ConfirmChoice::Cancel))
                    }
                    _ if character.eq_ignore_ascii_case("y") => {
                        *waiting = true;
                        Some(GuiAction::Confirm(ConfirmChoice::Approve))
                    }
                    _ if character.eq_ignore_ascii_case("n") => {
                        *waiting = true;
                        Some(GuiAction::Confirm(ConfirmChoice::Cancel))
                    }
                    _ => None,
                }
            }
            Dialog::CloseUnsaved { .. } => None,
            Dialog::Progress {
                waiting,
                cancel_requested,
                ..
            } => {
                if !*waiting
                    && !*cancel_requested
                    && (key == "escape" || character.eq_ignore_ascii_case("n"))
                {
                    *waiting = true;
                    Some(GuiAction::Confirm(ConfirmChoice::Cancel))
                } else {
                    None
                }
            }
            Dialog::Loader {
                waiting,
                cancel_requested,
                ..
            } => {
                if !*waiting && !*cancel_requested && key == "escape" {
                    *waiting = true;
                    Some(GuiAction::LoaderCancel)
                } else {
                    None
                }
            }
            Dialog::Choices {
                pane_id,
                locations: _,
                items,
                query,
                selected,
            } => {
                let needle = query.to_lowercase();
                let mut hits = items
                    .iter()
                    .filter(|(n, _)| n.to_lowercase().contains(&needle));
                match key {
                    "up" => *selected = selected.saturating_sub(1),
                    "k" if stroke.modifiers.control => *selected = selected.saturating_sub(1),
                    "j" if stroke.modifiers.control => {
                        *selected = (*selected + 1).min(hits.count().saturating_sub(1))
                    }
                    "down" => *selected = (*selected + 1).min(hits.count().saturating_sub(1)),
                    "enter" => {
                        let verb = if stroke.modifiers.control {
                            "window"
                        } else if stroke.modifiers.shift {
                            "add"
                        } else {
                            "open"
                        };
                        return Some(choice_action(*pane_id, verb, &hits.nth(*selected)?.1));
                    }
                    _ => {
                        if edit_text(query, stroke) {
                            *selected = 0;
                        }
                    }
                }
                None
            }
            Dialog::ReviewTabs {
                pane_id,
                token,
                discard,
                ..
            } => {
                use fyler_core::editor::TabDecision;
                let ctrl = stroke.modifiers.control && stroke.modifiers.number_of_modifiers() == 1;
                let decision = match (key, ctrl, *discard) {
                    ("escape", _, true) => {
                        *discard = false;
                        return None;
                    }
                    ("escape", _, false) => TabDecision::Cancel,
                    ("s", true, false) => TabDecision::Save,
                    ("d", true, false) => {
                        *discard = true;
                        return None;
                    }
                    ("y", true, true) => TabDecision::Discard,
                    _ => return None,
                };
                Some(GuiAction::Editor {
                    pane_id: *pane_id,
                    event: fyler_core::EditorEvent::ReviewedTabs {
                        token: *token,
                        decision,
                    },
                })
            }
            Dialog::Help { query, .. } => {
                edit_text(query, stroke);
                None
            }
            Dialog::Report { .. }
            | Dialog::Validation(_)
            | Dialog::RecycleBin(_)
            | Dialog::Explorer(_) => None,
            Dialog::UndoRecovery { waiting, .. } => {
                if *waiting {
                    return None;
                }
                if character.eq_ignore_ascii_case("n") || key == "escape" {
                    *waiting = true;
                    Some(GuiAction::Confirm(ConfirmChoice::Cancel))
                } else if character.eq_ignore_ascii_case("y") {
                    *waiting = true;
                    Some(GuiAction::Confirm(ConfirmChoice::Approve))
                } else {
                    None
                }
            }
            Dialog::Picker(view) => match key {
                "p" | "n"
                    if stroke.modifiers.control && stroke.modifiers.number_of_modifiers() == 1 =>
                {
                    view.recall(key == "p")
                }
                "up" | "down" => {
                    view.step(key == "down");
                    None
                }
                "enter" => view.choose(view.selected, stroke.modifiers.control, Instant::now()),
                _ => edit_text(&mut view.query, stroke).then(|| view.edited()),
            },
            Dialog::Feedback {
                kind,
                body,
                result,
                submitting,
            } => match key {
                "enter" if stroke.modifiers.control && result.is_none() && !*submitting => {
                    *submitting = true;
                    Some(GuiAction::FeedbackSubmit {
                        kind: *kind,
                        body: body.clone(),
                    })
                }
                "tab" if result.is_none() && !*submitting => {
                    *kind = match kind {
                        FeedbackKind::Impression => FeedbackKind::Request,
                        FeedbackKind::Request => FeedbackKind::Bug,
                        FeedbackKind::Bug => FeedbackKind::Impression,
                    };
                    None
                }
                "enter" if result.is_none() && !*submitting => {
                    body.push('\n');
                    None
                }
                _ if result.is_none() && !*submitting => {
                    edit_text(body, stroke);
                    None
                }
                _ => None,
            },
        }
    }

    pub fn on_action(&mut self, action: &GuiAction) {
        if let GuiAction::PickerSelect { pane_id, .. } = action
            && let Some(Dialog::Picker(view)) = &self.dialog
            && view.pane == *pane_id
        {
            self.picker_history
                .entry(*pane_id)
                .or_default()
                .record(&view.query);
        }
        match action {
            GuiAction::DiscardAndClose
            | GuiAction::ZipKeepBoth(_)
            | GuiAction::PickerClosed { .. }
            | GuiAction::PickerSelect { .. }
            | GuiAction::FeedbackClosed => {
                self.dialog = None;
            }
            GuiAction::Editor {
                event:
                    fyler_core::EditorEvent::ReviewedTabs { .. }
                    | fyler_core::EditorEvent::SaveAndCloseRequested
                    | fyler_core::EditorEvent::ChangeDirectory { .. }
                    | fyler_core::EditorEvent::OpenRecycleBin { .. }
                    | fyler_core::EditorEvent::Workspace { .. },
                ..
            } => {
                self.dialog = None;
            }
            GuiAction::Confirm(ConfirmChoice::Approve) => {
                if let Some(Dialog::Plan { waiting, .. } | Dialog::UndoRecovery { waiting, .. }) =
                    &mut self.dialog
                {
                    *waiting = true;
                }
            }
            GuiAction::Confirm(ConfirmChoice::Cancel) => {
                if matches!(
                    self.dialog,
                    Some(Dialog::UndoRecovery { .. } | Dialog::Plan { .. })
                ) {
                    self.dialog = None;
                }
            }
            GuiAction::FeedbackSubmit { .. } => {
                if let Some(Dialog::Feedback { submitting, .. }) = &mut self.dialog {
                    *submitting = true;
                }
            }
            _ => {}
        }
    }

    pub fn render(
        &self,
        focus: Option<gpui::FocusHandle>,
        ime: &crate::ime::Composition,
        confirm_detail: ConfirmDetail,
        recycle_icon: impl FnMut(
            fyler_core::shell_menu::ShellIcon,
        ) -> Option<std::sync::Arc<gpui::RenderImage>>,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        if let Dialog::Plan {
            title,
            approve_label,
            zip_keep_both,
            review: Some(review),
            warnings,
            overwrites,
            waiting,
            ..
        } = dialog
        {
            let confirm = |label: &str, choice, primary, close, cx: &mut Context<_>| {
                save_review_button(label, choice, primary, close, *waiting, cx)
            };
            let mut body = save_review(review, confirm_detail);
            if !overwrites.is_empty() {
                body = body
                    .child(div().mt_3().text_color(rgb(0xffce62)).child("OVERWRITE"))
                    .child(
                        div()
                            .mt_2()
                            .text_color(rgb(0xffce62))
                            .child("Existing paths moved to the Recycle Bin before overwrite:"),
                    );
                for path in overwrites {
                    body = body.child(render_line(&Line::warning(path)));
                }
            }
            for warning in warnings {
                body = body.child(render_line(&Line::warning(warning)));
            }
            let view = div()
                .id("workspace-save-review")
                .occlude()
                .w(px(680.))
                .max_w_full()
                .max_h(relative(0.95))
                .overflow_y_scroll()
                .rounded(px(16.))
                .shadow_xl()
                .bg(rgb(0x19171d))
                .text_color(rgb(0xeeeef2))
                .border_1()
                .border_color(rgb(0x65606c))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .pt_4()
                        .pb_2()
                        .child(
                            div()
                                .text_size(px(19.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(title.clone()),
                        )
                        .child(confirm("×", ConfirmChoice::Cancel, false, true, cx)),
                )
                .child(body.px_5().pb_5())
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .px_5()
                        .py_4()
                        .border_t_1()
                        .border_color(rgb(0x312c37))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(124.))
                                .text_size(px(12.))
                                .text_color(rgb(0xaaa4b1))
                                .child("Esc / n Cancel · ↵ / y Apply"),
                        )
                        .when_some(*zip_keep_both, |row, pane| {
                            row.child(action_button(
                                "Keep both… (a)",
                                GuiAction::ZipKeepBoth(pane),
                                *waiting,
                                cx,
                            ))
                        })
                        .child(confirm("Cancel", ConfirmChoice::Cancel, false, false, cx))
                        .child(confirm(
                            approve_label,
                            ConfirmChoice::Approve,
                            true,
                            false,
                            cx,
                        )),
                );
            return Some(modal_backdrop(true).px_3().child(view).into_any_element());
        }
        let panel = div()
            .id("workspace-dialog")
            .occlude()
            .w(px(620.))
            .max_h(px(620.))
            .overflow_y_scroll()
            .p_5()
            .rounded_lg()
            .bg(rgb(0x18242e))
            .text_color(rgb(0xe8eff5))
            .border_1()
            .border_color(rgb(0x405365));
        let element = match dialog {
            Dialog::ReviewTabs{operation,modified,discard,..}=>{
                panel.child(div().text_xl().child("Unsaved changes"))
                    .child(format!("Requested: {operation}"))
                    .child(div().py_2().child("Only these edited panes are affected:"))
                    .children(modified.iter().cloned().map(|path|div().py_1().child(path)))
                    .child(div().py_2().text_color(rgb(if *discard{0xffac87}else{0x91cafa}))
                    .child(if *discard {"Discard unsaved edits and their recovery copies in these panes? Ctrl+Y confirm · Esc back"}else{"Ctrl+S review saves · Ctrl+D discard… · Esc cancel"}))
            }
            Dialog::Explorer(view) => {
                let status = match &view.result {
                    None => "Checking registration…".to_owned(),
                    Some(Ok(state)) => format!("Status: {state}"),
                    Some(Err(error)) => format!("Error: {error}"),
                };
                let (title, scope, recovery) = view.section.display();
                let hint = match (view.pending, &view.result) {
                    (Some(ExplorerAction::Register), _) => {
                        "Add “Open in fyler” to this user's directory, background and drive menus? Ctrl+Y confirm · Esc cancel"
                    }
                    (Some(ExplorerAction::FolderComEnable | ExplorerAction::FolderEnable), _) => {
                        "Try a reversible current-user folder handler? Windows behavior is unverified. Ctrl+Y confirm · Esc cancel"
                    }
                    (Some(ExplorerAction::LogonRegister), _) => {
                        "Start the idle listener at this user's next logon? Ctrl+Y confirm · Esc cancel"
                    }
                    (Some(ExplorerAction::Restore | ExplorerAction::FolderComRestore | ExplorerAction::FolderRestore | ExplorerAction::LogonRestore), _) => {
                        "Restore previous values where fyler still owns them? Other applications’ changes are kept. Ctrl+Y confirm · Esc cancel"
                    }
                    (_, None) => "Please wait…",
                    (_, Some(Ok("Disabled"))) => "Ctrl+E enable · F5 check · Esc close",
                    (_, Some(Ok("Recovery pending"))) => {
                        "Ctrl+E retry · Ctrl+R restore · F5 check · Esc close"
                    }
                    (_, Some(Ok(_))) => "Ctrl+R restore · F5 check · Esc close",
                    (_, Some(Err(_))) => "F5 check · Esc close",
                };
                panel
                    .child(div().text_xl().child(title))
                    .child(div().py_2().child(status))
                    .child(scope)
                    .child(div().py_2().text_color(rgb(0x77afdb)).child(hint))
                    .child("F2 switches integration. Changing tabs does not register anything.")
                    .child(format!("Emergency recovery without the GUI: fyler.exe {recovery}"))
            }
            Dialog::RecycleBin(view) => panel.w(px(940.)).p_0().child(view.render(recycle_icon)),
            Dialog::Plan {
                title,
                approve_label,
                zip_keep_both,
                lines,
                warnings,
                overwrites,
                waiting,
                ..
            } => {
                let mut view = panel.child(div().text_xl().mb_3().child(title.clone()));
                for line in lines {
                    view = view.child(render_line(line));
                }
                if !overwrites.is_empty() {
                    view = view.child(
                        div()
                            .mt_2()
                            .text_color(rgb(0xffce62))
                            .child("Existing paths moved to the Recycle Bin before overwrite:"),
                    );
                    for path in overwrites {
                        view = view.child(render_line(&Line::warning(path)));
                    }
                }
                for warning in warnings {
                    view = view.child(render_line(&Line::warning(warning)));
                }
                view.child(
                    div()
                        .mt_4()
                        .flex()
                        .gap_2()
                        .child(action_button(
                            approve_label,
                            GuiAction::Confirm(ConfirmChoice::Approve),
                            *waiting,
                            cx,
                        ))
                        .when_some(*zip_keep_both,|row,pane|row.child(action_button("Keep both… (a)",GuiAction::ZipKeepBoth(pane),*waiting,cx)))
                        .child(action_button(
                            "Cancel (n / Esc)",
                            GuiAction::Confirm(ConfirmChoice::Cancel),
                            *waiting,
                            cx,
                        )),
                )
            }
            Dialog::Progress {
                title,
                completed,
                total,
                current,
                cancel_requested,
                waiting,
            } => {
                let queued = total
                    .saturating_sub(*completed)
                    .saturating_sub(usize::from(current.is_some()));
                let mut view = panel.child(div().text_xl().child(title.clone())).child(
                    div()
                        .mt_2()
                        .child(format!("{completed} / {total} · {queued} queued")),
                );
                if let Some(current) = current {
                    view = view.child(render_line(&Line::normal(current)));
                }
                if *cancel_requested {
                    view =
                        view.child(div().mt_2().text_color(rgb(0xffce62)).child(
                            "Cancel requested; stopping after the current operation finishes.",
                        ));
                }
                view.child(action_button(
                    "Cancel remaining (Esc)",
                    GuiAction::Confirm(ConfirmChoice::Cancel),
                    *cancel_requested || *waiting,
                    cx,
                ))
            }
            Dialog::Loader {
                title,
                path,
                entries,
                cancel_requested,
                waiting,
            } => panel
                .child(div().text_xl().child(title.clone()))
                .child(render_line(&Line::normal(path.display().to_string())))
                .child(div().child(format!("{entries} entries found")))
                .child(if *cancel_requested {
                    div()
                        .text_color(rgb(0xffce62))
                        .child("Cancel requested; stopping the scan.")
                } else {
                    div()
                })
                .child(action_button(
                    "Cancel (Esc)",
                    GuiAction::LoaderCancel,
                    *cancel_requested || *waiting,
                    cx,
                )),
            Dialog::Report {
                title,
                lines,
                warning,
            } => {
                let mut view = panel.child(div().text_xl().mb_3().child(title.clone()));
                if let Some(warning) = warning {
                    view = view.child(div().text_color(rgb(0xffce62)).child(warning.clone()));
                }
                for line in lines {
                    view = view.child(render_line(line));
                }
                view.child(local_close_button("Close (Enter / Esc)", cx))
            }
            Dialog::UndoRecovery { lines, waiting } => {
                let mut view = panel.child(div().text_xl().child("Undo recovery")).child(
                    div()
                        .mt_2()
                        .text_color(rgb(0xffce62))
                        .child("Review these records before allowing new saves."),
                );
                for line in lines {
                    view = view.child(render_line(&Line::normal(line)));
                }
                view.child(
                    div()
                        .mt_2()
                        .child("Archiving keeps the recovery records and backups."),
                )
                .child(action_button(
                    "Archive and allow saves (y)",
                    GuiAction::Confirm(ConfirmChoice::Approve),
                    *waiting,
                    cx,
                ))
                .child(action_button(
                    "Keep and close (n / Esc)",
                    GuiAction::Confirm(ConfirmChoice::Cancel),
                    *waiting,
                    cx,
                ))
            }
            Dialog::CloseUnsaved { active, can_save } => panel
                .child(div().text_xl().child("Close with unsaved edits?"))
                .child(
                    div()
                        .mt_2()
                        .child("Save changes, discard edits, or cancel closing."),
                )
                .child(action_button(
                    "Save and close",
                    GuiAction::Editor {
                        pane_id: *active,
                        event: fyler_core::EditorEvent::SaveAndCloseRequested,
                    },
                    !*can_save,
                    cx,
                ))
                .child(action_button(
                    "Discard edits and close",
                    GuiAction::DiscardAndClose,
                    false,
                    cx,
                ))
                .child(local_close_button("Cancel (Esc)", cx)),
            Dialog::Picker(picker) => {
                let now = Instant::now();
                let composing=ime.owns(crate::ime::Target::Picker(picker.session));
                let rows = if composing {None}else{picker.visible(now)};
                let caret=focus.map(|focus|{
                    let input=cx.entity();
                    div().relative().flex_none().min_w(px(2.)).h(px(22.))
                    .when(composing,|mark|mark.bg(rgb(0xb8dfff)).text_color(rgb(0x000000)).child(ime.marked.clone()))
                    .child(gpui::canvas(|_,_,_|(),move|bounds,(),window,cx|{
                        window.handle_input(&focus,gpui::ElementInputHandler::new(bounds,input),cx);
                    }).absolute().left_0().top_0().w(px(2.)).h(px(22.)))
                });
                let mut view = panel
                    .child(div().text_xl().child("Find file"))
                    .child(div().mt_2().flex().items_center().child(div().min_w_0().truncate().child(format!("Query: {}", picker.query))).children(caret))
                    .child(
                        div()
                            .mt_1()
                            .text_color(rgb(0xaab8c4))
                            .child("Enter: reveal · Ctrl+Enter: open · Ctrl+P/N: recent queries · workspace: open roots"),
                    );
                let label = match rows {
                    None if composing => "Composing · confirm text before selecting a result".to_owned(),
                    None => picker.query_error.clone().unwrap_or_else(||"Checking access · results unavailable".to_owned()),
                    Some(rows) if !rows.is_empty() && picker.selected >= rows.len() => {
                        "Selection changed · use arrows to select again".to_owned()
                    }
                    Some(rows) => format!(
                        "{} verified matches shown{}",
                        rows.len(),
                        if picker.indexing { " · indexing or incomplete" } else { "" }
                    ),
                };
                view = view.child(div().mt_2().text_color(rgb(0xaab8c4)).child(label));
                for (index, hit) in rows
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .skip(
                        picker
                            .selected
                            .min(rows.unwrap_or_default().len())
                            .saturating_sub(7),
                    )
                    .take(15)
                {
                    let expected = hit.target.clone();
                    let session = picker.session;
                    view = view.child(
                            div().id(format!("picker-result-{index}")).px_2().py_1()
                                .bg(rgb(if index == picker.selected { 0x30485b } else { 0x18242e }))
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0x39586f)))
                                .child(hit.display.clone())
                                .on_click(cx.listener(move |window, _, _, cx| {
                                    if let Some(Dialog::Picker(current)) = &window.dialogs.dialog
                                        && !window.workspace.ime.composing()
                                        && current.session == session
                                        && let Some(action @ GuiAction::PickerSelect {..}) = current.choose(index, false, Instant::now())
                                        && matches!(&action,GuiAction::PickerSelect {target,..} if target == &expected)
                                    { window.dialog_action(action, cx) }
                                })),
                        );
                }
                view
            }
            Dialog::Feedback {
                kind,
                body,
                result,
                submitting,
            } => {
                let mut view = panel
                    .child(div().text_xl().child("Send feedback"))
                    .child(
                        div()
                            .mt_2()
                            .child(format!("Type: {} (Tab to change)", kind.display_name())),
                    )
                    .child(
                        div()
                            .mt_2()
                            .child(format!("{} / 4000 characters", body.chars().count())),
                    );
                view = view.child(div().mt_2().child(body.clone()));
                if let Some((outcome, message)) = result {
                    view = view.child(
                        div()
                            .mt_2()
                            .text_color(rgb(if *outcome == FeedbackResultKind::Accepted {
                                0x75d49b
                            } else {
                                0xffce62
                            }))
                            .child(message.clone()),
                    );
                } else if *submitting {
                    view = view.child(div().mt_2().child("Sending feedback…"));
                }
                view.child(action_button(
                    "Send (Ctrl+Enter)",
                    GuiAction::FeedbackSubmit {
                        kind: *kind,
                        body: body.clone(),
                    },
                    *submitting || result.is_some(),
                    cx,
                ))
                .child(action_button(
                    "Close (Esc)",
                    GuiAction::FeedbackClosed,
                    false,
                    cx,
                ))
            }
            Dialog::Choices {
                pane_id,
                locations,
                items,
                query,
                selected,
            } => {
                let needle = query.to_lowercase();
                let mut view = panel
                    .child(div().text_xl().child(if *locations {
                        "Bookmarks · drives · recent · Recycle Bin"
                    } else {
                        "Workspaces"
                    }))
                    .child(format!("Search: {query}"))
                    .when(*locations, |view| {
                        view.child("Enter opens in this pane · Esc returns to the editor")
                    })
                    .when(!*locations, |view| {
                        view.child(
                            "Enter replaces unpinned tabs · Shift adds · Ctrl opens another window",
                        )
                        .child("Save with :FylerWorkspace save NAME · Esc cancels")
                    });
                for (i, (name, target)) in items
                    .iter()
                    .filter(|(n, _)| n.to_lowercase().contains(&needle))
                    .enumerate()
                    .skip(selected.saturating_sub(6))
                    .take(12)
                {
                    let label = format!("{} {}", if i == *selected { "›" } else { " " }, name);
                    view = view.child(action_button(
                        &label,
                        choice_action(*pane_id, "open", target),
                        false,
                        cx,
                    ));
                }
                view
            }
            Dialog::Help { entries, query } => {
                let needle = query.to_lowercase();
                let mut view = panel
                    .child(div().text_xl().child("Keyboard shortcuts"))
                    .child(format!("Search: {query} · type to filter · Esc close"));
                for entry in entries.iter().filter(|e| {
                    e.command.to_lowercase().contains(&needle)
                        || e.description.to_lowercase().contains(&needle)
                }) {
                    view = view.child(
                        div()
                            .flex()
                            .py_1()
                            .child(
                                div()
                                    .w(px(205.))
                                    .text_color(rgb(0x77afdb))
                                    .child(entry.command.clone()),
                            )
                            .child(entry.description.clone()),
                    );
                }
                view.child(local_close_button("Close (Enter / Esc)", cx))
            }
            Dialog::Validation(errors) => {
                let mut view = panel.child(div().text_xl().child("Cannot apply changes"));
                for error in errors {
                    view = view.child(render_line(&Line::error(error)));
                }
                view.child(local_close_button("Close (Enter / Esc)", cx))
            }
        };
        Some(modal_backdrop(false).child(element).into_any_element())
    }
}

fn modal_backdrop(save_review: bool) -> gpui::Div {
    div()
        .absolute()
        .inset_0()
        // Keep pointer input blocked independently of the visual alpha.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        // GPUI packs RGBA as 0xRRGGBBAA. Dim the owner surface, not the panel.
        .when(!save_review, |overlay| overlay.bg(rgba(0x101a_2364)))
}

fn edit_text(text: &mut String, stroke: &Keystroke) -> bool {
    if stroke.modifiers.control || stroke.modifiers.alt || stroke.modifiers.platform {
        return false;
    }
    if stroke.key == "backspace" {
        return text.pop().is_some();
    }
    if let Some(value) = stroke.key_char.as_deref().filter(|value| !value.is_empty()) {
        text.push_str(value);
        return true;
    }
    false
}

fn plan_dialog(
    title: impl Into<String>,
    approve_label: impl Into<String>,
    lines: Vec<Line>,
) -> Dialog {
    Dialog::Plan {
        title: title.into(),
        approve_label: approve_label.into(),
        zip_keep_both: None,
        review: None,
        lines,
        warnings: vec![],
        overwrites: vec![],
        waiting: false,
    }
}

fn progress(title: &str, completed: usize, total: usize, current: Option<String>) -> Dialog {
    Dialog::Progress {
        title: title.into(),
        completed,
        total,
        current,
        cancel_requested: false,
        waiting: false,
    }
}

trait ProgressLabel {
    fn label(&self) -> String;
}
impl ProgressLabel for FsOperation {
    fn label(&self) -> String {
        fs_label(self)
    }
}
impl ProgressLabel for String {
    fn label(&self) -> String {
        self.clone()
    }
}
impl ProgressLabel for TransferOp {
    fn label(&self) -> String {
        transfer_label(self)
    }
}
impl ProgressLabel for ImportOp {
    fn label(&self) -> String {
        format!(
            "IMPORT {} → {}",
            self.source.display(),
            self.target.display()
        )
    }
}

fn save_review(plan: &OperationPlan, detail: ConfirmDetail) -> gpui::Div {
    let groups = plan_groups(plan, detail);
    let role = |kind| match kind {
        OpKind::Create => 0x9bd4b0,
        OpKind::Rename => 0xc6a2f0,
        OpKind::Move | OpKind::Copy => 0x9bbce8,
        OpKind::Delete => 0xf0a2a5,
    };
    let mut counts = div().flex().flex_wrap().gap_2().mb_2();
    // Match the released badge order, which differs from the group order.
    for kind in [
        OpKind::Create,
        OpKind::Rename,
        OpKind::Copy,
        OpKind::Move,
        OpKind::Delete,
    ] {
        if let Some(group) = groups.iter().find(|group| group.kind == kind) {
            counts = counts.child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x292530))
                    .text_color(rgb(role(kind)))
                    .text_size(px(12.))
                    .child(format!(
                        "{} {}",
                        group.count,
                        kind.heading().to_ascii_lowercase()
                    )),
            );
        }
    }
    let total = plan.ops.len();
    let deletions = groups
        .iter()
        .find(|group| group.kind == OpKind::Delete)
        .map(|group| group.count);
    div()
        .child(
            div()
                .mb_3()
                .text_size(px(14.))
                .text_color(rgb(0xbcb7c4))
                .child(format!(
                    "Apply {total} pending file operation{}?",
                    if total == 1 { "" } else { "s" },
                )),
        )
        .child(counts)
        .child(div().border_t_1().border_color(rgb(0x312c37)))
        .children(groups.into_iter().map(|group| {
            let color = rgb(role(group.kind));
            div()
                .mt_3()
                .flex()
                .gap_2()
                .child(
                    div()
                        .flex_none()
                        .w(px(62.))
                        .pt_1()
                        .text_size(px(11.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(group.kind.heading()),
                )
                // Preserve path text verbatim. In particular, a literal arrow
                // can occur in a filename and is not a safe split delimiter.
                .child(
                    div().min_w_0().flex_1().text_size(px(14.)).children(
                        group
                            .entries
                            .into_iter()
                            .map(|entry| div().py_1().child(entry)),
                    ),
                )
        }))
        .when_some(deletions, |body, count| {
            body.child(
                div()
                    .mt_3()
                    .text_size(px(13.))
                    .text_color(rgb(0xd8b6b8))
                    .child(format!(
                        "Includes {count} deletion{}. Review the operations before applying.",
                        if count == 1 { "" } else { "s" },
                    )),
            )
        })
}

fn save_review_button(
    label: &str,
    choice: ConfirmChoice,
    primary: bool,
    close: bool,
    waiting: bool,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    let button = div()
        .id(if close {
            "save-review-close"
        } else if primary {
            "save-review-apply"
        } else {
            "save-review-cancel"
        })
        .rounded(px(8.))
        .flex_none()
        .when(close, |button| {
            button.px_2().text_size(px(23.)).text_color(rgb(0xaaa4b1))
        })
        .when(!close, |button| {
            button
                .px_3()
                .py_2()
                .text_size(px(14.))
                .border_1()
                .border_color(rgb(if primary { 0xa15bdf } else { 0x585260 }))
        })
        .when(primary, |button| button.bg(rgb(0x6633a0)))
        .when(waiting, |button| button.opacity(0.55))
        .child(label.to_owned());
    if waiting {
        button
    } else {
        button
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(if primary { 0x783bb9 } else { 0x292530 })))
            .on_click(cx.listener(move |window, _, _, cx| {
                window.dialog_action(GuiAction::Confirm(choice), cx)
            }))
    }
}

fn fs_label(op: &FsOperation) -> String {
    match op {
        FsOperation::Create { path, kind } => format!("CREATE {path} ({kind:?})"),
        FsOperation::Move { from, to, .. } => format!("RENAME {from} → {to}"),
        FsOperation::Copy { from, to, .. } => format!("COPY {from} → {to}"),
        FsOperation::Delete { path, .. } => format!("DELETE {path} (to Recycle Bin)"),
    }
}

fn transfer_label(op: &TransferOp) -> String {
    format!(
        "{} {} → {}",
        if op.kind == TransferKind::Copy {
            "COPY"
        } else {
            "MOVE"
        },
        op.from,
        op.to
    )
}

fn import_label(op: &ImportOp, effect: DropEffect) -> String {
    format!(
        "{} {} → {}",
        effect_label(effect),
        op.source.display(),
        op.target.display()
    )
}

fn effect_label(effect: DropEffect) -> &'static str {
    if effect == DropEffect::Copy {
        "COPY"
    } else {
        "MOVE"
    }
}

fn report_dialog<O: fmt::Debug + ReportOperation>(title: &str, report: CommitReport<O>) -> Dialog {
    let failed = report
        .results
        .iter()
        .any(|result| matches!(result.outcome, OpOutcome::Failed { .. }));
    let lines = report
        .results
        .into_iter()
        .map(|result| {
            let operation = result.op.report_label();
            match result.outcome {
                OpOutcome::Success => Line::normal(format!("✓ {operation}")),
                OpOutcome::Failed { error, progress } => Line::error(format!(
                    "× {operation}: {error}{}",
                    progress.map(|p| format!(" ({p})")).unwrap_or_default()
                )),
                OpOutcome::Skipped { reason } => {
                    Line::warning(format!("· {operation}: skipped ({reason})"))
                }
            }
        })
        .collect();
    Dialog::Report {
        title: title.into(),
        lines,
        warning: failed.then(|| "Some operations did not run.".into()),
    }
}

trait ReportOperation {
    fn report_label(&self) -> String;
}
impl ReportOperation for FsOperation {
    fn report_label(&self) -> String {
        fs_label(self)
    }
}
impl ReportOperation for TransferOp {
    fn report_label(&self) -> String {
        transfer_label(self)
    }
}

fn import_report(report: CommitReport<ImportOp>, effect: DropEffect) -> Dialog {
    let failed = report
        .results
        .iter()
        .any(|result| matches!(result.outcome, OpOutcome::Failed { .. }));
    let lines = report
        .results
        .into_iter()
        .map(|result| {
            let operation = import_label(&result.op, effect);
            match result.outcome {
                OpOutcome::Success => Line::normal(format!("✓ {operation}")),
                OpOutcome::Failed { error, progress } => Line::error(format!(
                    "× {operation}: {error}{}",
                    progress.map(|p| format!(" ({p})")).unwrap_or_default()
                )),
                OpOutcome::Skipped { reason } => {
                    Line::warning(format!("· {operation}: skipped ({reason})"))
                }
            }
        })
        .collect();
    Dialog::Report {
        title: "Import result".into(),
        lines,
        warning: failed.then(|| "Some operations did not run.".into()),
    }
}

fn lines_report(title: &str, lines: Vec<String>, any_failed: bool, warning: &str) -> Dialog {
    Dialog::Report {
        title: title.into(),
        lines: lines
            .into_iter()
            .map(|line| {
                if line.starts_with("NG") {
                    Line::error(line)
                } else {
                    Line::normal(line)
                }
            })
            .collect(),
        warning: any_failed.then(|| warning.into()),
    }
}

fn validation_label(error: &ValidateError) -> String {
    format!("{error:?}")
}

fn render_line(line: &Line) -> gpui::Div {
    let color = if line.error {
        0xff8585
    } else if line.warning {
        0xffce62
    } else {
        0xc6d2dc
    };
    div().py_1().text_color(rgb(color)).child(line.text.clone())
}

fn choice_action(pane_id: PaneId, verb: &str, target: &Choice) -> GuiAction {
    use fyler_core::EditorEvent;
    let event = match target {
        Choice::Directory(path) => EditorEvent::ChangeDirectory {
            query: Some(path.clone()),
        },
        Choice::Workspace(name) => EditorEvent::Workspace {
            command: format!("{verb} {name}"),
            confirmed: false,
        },
        Choice::RecycleBin => EditorEvent::OpenRecycleBin { drive: None },
    };
    GuiAction::Editor { pane_id, event }
}

fn action_button(
    label: &str,
    action: GuiAction,
    disabled: bool,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    let button = div()
        .id(label.to_owned())
        .px_3()
        .py_2()
        .rounded_md()
        .bg(rgb(if disabled { 0x28333c } else { 0x2c4254 }))
        .child(label.to_owned());
    if disabled {
        button
    } else {
        button
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x39586f)))
            .on_click(cx.listener(move |window, _, _, cx| window.dialog_action(action.clone(), cx)))
    }
}

fn local_close_button(
    label: &'static str,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(label)
        .px_3()
        .py_2()
        .rounded_md()
        .bg(rgb(0x2c4254))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x39586f)))
        .child(label)
        .on_click(cx.listener(|window, _, _, cx| {
            window.dialogs.dialog = None;
            cx.notify();
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_composition_dims_instead_of_replacing_the_workspace() {
        let tint: gpui::Rgba = modal_backdrop(false)
            .style()
            .background
            .as_ref()
            .and_then(gpui::Fill::color)
            .and_then(|color| color.as_solid())
            .expect("solid translucent tint")
            .into();
        assert_eq!(tint.a, 100.0 / 255.0);
        let pane = rgb(0x1c1e20);
        let file_name = rgb(0xe9e8e4);
        let dimmed_pane = pane.blend(tint);
        let dimmed_file_name = file_name.blend(tint);
        assert_ne!(dimmed_pane, pane, "the workspace should visibly dim");
        assert_ne!(
            dimmed_file_name, dimmed_pane,
            "the file listing stays visible"
        );
        assert_eq!(dimmed_pane.a, 1.0, "the app window itself remains opaque");
    }

    #[test]
    fn save_review_does_not_tint_the_listing_under_its_backdrop() {
        assert!(modal_backdrop(true).style().background.is_none());
    }

    #[test]
    fn zip_keep_both_shortcut_does_not_approve_the_original_or_the_replacement() {
        let mut dialogs = Dialogs::new();
        let pane = PaneId::new(1);
        dialogs.event(GuiEvent::ShowActionConfirm {
            zip_keep_both: Some(pane),
            title: "Create ZIP".into(),
            approve_label: "Overwrite".into(),
            lines: vec![],
        });
        let a = Keystroke::parse("a").unwrap();
        let action = dialogs.key(&a).unwrap();
        assert!(matches!(action,GuiAction::ZipKeepBoth(p) if p==pane));
        dialogs.on_action(&action);
        assert!(!dialogs.is_open());
        dialogs.event(GuiEvent::ShowActionConfirm {
            zip_keep_both: None,
            title: "Create ZIP".into(),
            approve_label: "Create".into(),
            lines: vec![],
        });
        assert!(dialogs.key(&a).is_none());
    }

    #[test]
    fn recycle_location_is_not_a_path_or_a_reserved_bookmark_label() {
        let mut dialogs = Dialogs::new();
        let pane = PaneId::new(1);
        let enter = Keystroke::parse("enter").unwrap();
        let items = vec![("Recycle Bin".into(), r"C:\Recycle Bin".into())];
        dialogs.show_locations(pane, items.clone());
        let folder = dialogs.key(&enter).unwrap();
        assert!(
            matches!(&folder,GuiAction::Editor{event:fyler_core::EditorEvent::ChangeDirectory{query:Some(path)},..} if path==r"C:\Recycle Bin")
        );
        dialogs.on_action(&folder);
        assert!(!dialogs.is_open());
        dialogs.show_locations(pane, items);
        assert!(dialogs.key(&Keystroke::parse("down").unwrap()).is_none());
        let bin = dialogs.key(&enter).unwrap();
        assert!(matches!(
            &bin,
            GuiAction::Editor {
                event: fyler_core::EditorEvent::OpenRecycleBin { drive: None },
                ..
            }
        ));
        dialogs.on_action(&bin);
        assert!(!dialogs.is_open());
    }
}
