use crate::design_tokens::{color, geometry, typography};
use crate::explorer_registration::{
    Action as ExplorerAction,
    settings::{Key as ExplorerKey, View as Explorer},
};
use crate::picker::view::{History as PickerHistory, View as PickerView};
use std::{fmt, path::PathBuf};

use super::components::{self as ui, ButtonKind, Tone};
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
use gpui::{AnyElement, Context, Keystroke, div, prelude::*, px, rgb};

enum Choice {
    Directory(String),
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
    Loader {
        title: String,
        path: PathBuf,
        quiet: bool,
        entries: usize,
        cancel_requested: bool,
        waiting: bool,
    },
    Report {
        title: String,
        save: bool,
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
        view: super::help::Help,
    },
    Validation(Vec<String>),
    RecycleBin(Box<super::recycle_bin::View>),
}

struct Line {
    text: String,
    tone: Tone,
}

impl Line {
    fn normal(text: impl Into<String>) -> Self {
        Self::new(text, Tone::Text)
    }
    fn success(text: impl Into<String>) -> Self {
        Self::new(text, Tone::Success)
    }
    fn warning(text: impl Into<String>) -> Self {
        Self::new(text, Tone::Warning)
    }
    fn error(text: impl Into<String>) -> Self {
        Self::new(text, Tone::Error)
    }
    fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

impl Dialog {
    fn footer_loader(&self) -> bool {
        matches!(self, Self::Loader { quiet: true, .. })
    }

    /// Display choice only: both types of scrim still block background input.
    fn clear_scrim(&self) -> bool {
        matches!(
            self,
            Self::Plan {
                review: Some(_),
                ..
            } | Self::Report { save: true, .. }
        )
    }
}

struct RunningOperation {
    title: &'static str,
    completed: usize,
    total: usize,
    cancelling: bool,
}

pub struct Dialogs {
    dialog: Option<Dialog>,
    running: Option<RunningOperation>,
    pending_results: std::collections::VecDeque<Dialog>,
    picker_history: std::collections::BTreeMap<PaneId, PickerHistory>,
}

impl Dialogs {
    pub fn new() -> Self {
        Self {
            dialog: None,
            running: None,
            pending_results: Default::default(),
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
        super::search_input::insert(&mut view.query, &mut view.cursor, text, 300)
            .then(|| view.edited())
    }

    pub fn show_locations(&mut self, pane_id: PaneId, items: Vec<(String, String)>) {
        self.dialog = Some(Dialog::Choices {
            pane_id,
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
            view: super::help::Help::new(entries),
        });
    }

    pub(super) fn help_open(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Help { .. }))
    }

    pub(super) fn help_session(&self) -> Option<u64> {
        match self.dialog.as_ref()? {
            Dialog::Help { view } => view.session(),
            _ => None,
        }
    }

    pub(super) fn commit_help(&mut self, session: u64, text: &str) {
        if let Some(Dialog::Help { view }) = self.dialog.as_mut() {
            view.commit(session, text);
        }
    }

    pub(super) fn help_key(&mut self, stroke: &Keystroke, paste: Option<&str>) -> bool {
        let Some(Dialog::Help { view }) = self.dialog.as_mut() else {
            return false;
        };
        if view.key(stroke, paste) {
            self.dialog = None;
        }
        true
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

    pub(super) fn take_recycle_view(&mut self) -> Option<Box<super::recycle_bin::View>> {
        if !matches!(&self.dialog, Some(Dialog::RecycleBin(_))) {
            return None;
        }
        match self.dialog.take() {
            Some(Dialog::RecycleBin(view)) => Some(view),
            _ => unreachable!("checked Recycle Bin ownership"),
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
                    "Confirm changes",
                    "Apply",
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
                self.dismiss_submitted_plan();
                self.running = Some(RunningOperation {
                    title: "Working",
                    completed: 0,
                    total,
                    cancelling: false,
                });
            }
            GuiEvent::ShowLoaderProgress { title, path, quiet } => {
                self.dialog = Some(Dialog::Loader {
                    title,
                    path,
                    quiet,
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
                if let Some(running) = &mut self.running {
                    running.cancelling = true;
                }
            }
            GuiEvent::ShowReport { report, review } => {
                let count = report.results.len();
                let success =
                    report.all_succeeded() && !report.permission_denied && review.is_none();
                self.finish_operation(success, count > 0, || {
                    report_dialog("Changes result", report, true, review)
                });
            }
            GuiEvent::ShowTransferReport(report) => {
                let count = report.results.len();
                let success = report.all_succeeded() && !report.permission_denied;
                self.finish_operation(success, count > 0, || {
                    report_dialog("Transfer result", report, false, None)
                });
            }
            GuiEvent::ShowImportReport { report, effect } => {
                let count = report.results.len();
                let success = report.all_succeeded() && !report.permission_denied;
                self.finish_operation(success, count > 0, || import_report(report, effect));
            }
            GuiEvent::ShowUndoReport {
                lines,
                any_failed,
                review,
            } => {
                let nonempty = !lines.is_empty();
                self.finish_operation(!any_failed && review.is_none(), nonempty, || {
                    lines_report(
                        "Undo result",
                        lines,
                        review.or_else(|| {
                            (any_failed && !nonempty).then(|| "Undo incomplete".into())
                        }),
                    )
                });
            }
            GuiEvent::ShowActionReport {
                title,
                lines,
                any_failed,
                review,
            } => {
                let nonempty = !lines.is_empty();
                self.finish_operation(!any_failed && review.is_none(), nonempty, || {
                    lines_report(
                        &title,
                        lines,
                        review.or_else(|| {
                            (any_failed && !nonempty).then(|| "Incomplete operation".into())
                        }),
                    )
                });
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
            event @ GuiEvent::PickerResults { .. } => {
                if let Some(Dialog::Picker(view)) = &mut self.dialog {
                    view.receive(event);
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
            GuiEvent::CloseDialog => {
                // Backend close events retire its plan or scanner, not Help,
                // an unrelated picker, a deferred result, or a running job.
                if matches!(
                    self.dialog,
                    Some(
                        Dialog::Plan { .. }
                            | Dialog::Loader { .. }
                            | Dialog::UndoRecovery { .. }
                            | Dialog::Feedback { .. }
                    )
                ) {
                    self.dialog = None;
                }
            }
            GuiEvent::CloseAfterSave | GuiEvent::CloseAfterDiscard | GuiEvent::FatalError(_) => {
                return Some(event);
            }
            _ => return Some(event),
        }
        None
    }

    fn dismiss_submitted_plan(&mut self) {
        if matches!(self.dialog, Some(Dialog::Plan { waiting: true, .. })) {
            self.dialog = None;
        }
    }

    fn apply_progress<T>(&mut self, title: &'static str, progress: ApplyProgress<T>) {
        // The backend sends startup before any worker event. An orphan/late
        // progress notice must not resurrect a job or take a modal's focus.
        if let Some(running) = &mut self.running {
            running.title = title;
            running.completed = progress.completed;
            running.total = progress.total;
        }
    }

    fn finish_operation(
        &mut self,
        success: bool,
        has_outcomes: bool,
        report: impl FnOnce() -> Dialog,
    ) {
        let expected_outcomes = self.running.take().is_some_and(|job| job.total > 0);
        self.dismiss_submitted_plan();
        if !has_outcomes && expected_outcomes {
            self.queue_operation_issue(
                "Operation result unavailable".into(),
                vec!["No item outcomes were reported for this operation.".into()],
            );
        } else if !success {
            self.pending_results.push_back(report());
        }
    }

    pub(super) fn queue_operation_issue(&mut self, title: String, lines: Vec<String>) {
        self.pending_results.push_back(Dialog::Report {
            title,
            save: false,
            lines: summarize_successes(lines.into_iter().map(classify_report_line).collect()),
            warning: Some(
                "At least one operation needs attention. Review the details before retrying."
                    .into(),
            ),
        });
    }

    pub(super) fn present_pending_result(&mut self) {
        if self.dialog.is_none() {
            self.dialog = self.pending_results.pop_front();
        }
    }

    pub(super) fn review_pending(&self) -> bool {
        !self.pending_results.is_empty()
    }

    pub(super) fn file_plan_open(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Plan { .. }))
    }

    pub(super) fn operation_approval_open(&self) -> bool {
        matches!(
            self.dialog,
            Some(
                Dialog::Plan { .. }
                    | Dialog::UndoRecovery { .. }
                    | Dialog::ReviewTabs { .. }
                    | Dialog::CloseUnsaved { .. }
                    | Dialog::RecycleBin(_)
            )
        )
    }

    /// Keep the pending loader as a logical dialog, so input and ownership
    /// checks remain unchanged even though the old listing stays undimmed.
    pub(super) fn quiet_loader_open(&self) -> bool {
        self.dialog.as_ref().is_some_and(Dialog::footer_loader)
    }

    pub(super) fn cancel_quiet_loader(&mut self) -> Option<GuiAction> {
        let Some(Dialog::Loader {
            quiet: true,
            waiting,
            cancel_requested,
            ..
        }) = &mut self.dialog
        else {
            return None;
        };
        if *waiting || *cancel_requested {
            return None;
        }
        *waiting = true;
        Some(GuiAction::LoaderCancel)
    }

    pub(super) fn has_running_operation(&self) -> bool {
        self.running.is_some()
    }

    pub(super) fn cancel_running(&mut self) -> Option<GuiAction> {
        let running = self.running.as_mut()?;
        if running.cancelling {
            return None;
        }
        running.cancelling = true;
        Some(GuiAction::Confirm(ConfirmChoice::Cancel))
    }

    pub(super) fn operation_status(&self) -> Option<(String, Tone, bool)> {
        if let Some(Dialog::Loader {
            quiet: true,
            waiting,
            cancel_requested,
            ..
        }) = &self.dialog
        {
            let cancelling = *waiting || *cancel_requested;
            let label = if cancelling {
                "Cancelling folder load"
            } else {
                "Opening folder"
            };
            return Some((label.into(), Tone::Info, !cancelling));
        }
        if let Some(running) = &self.running {
            let label = if running.cancelling {
                "Stopping after current item"
            } else {
                running.title
            };
            return Some((
                format!("{label} · {}/{}", running.completed, running.total),
                Tone::Info,
                !running.cancelling,
            ));
        }
        None
    }

    pub fn key(&mut self, stroke: &Keystroke) -> Option<GuiAction> {
        if self.help_key(stroke, None) {
            return None;
        }
        let key = stroke.key.as_str();
        let character = stroke.key_char.as_deref().unwrap_or(key);
        if key == "escape" {
            match self.dialog.as_ref()? {
                Dialog::CloseUnsaved { .. }
                | Dialog::Choices { .. }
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
                Dialog::Report { .. } | Dialog::Validation(_) => {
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
                        return Some(choice_action(*pane_id, &hits.nth(*selected)?.1));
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
            Dialog::Help { .. } => None,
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
                "left" => {
                    super::search_input::left(&view.query, &mut view.cursor);
                    None
                }
                "right" => {
                    super::search_input::right(&view.query, &mut view.cursor);
                    None
                }
                "backspace" => super::search_input::backspace(&mut view.query, &mut view.cursor)
                    .then(|| view.edited()),
                "delete" => {
                    super::search_input::delete(&mut view.query, view.cursor).then(|| view.edited())
                }
                "enter" if stroke.modifiers.control => None,
                "enter" => view.choose(view.selected),
                _ if !stroke.modifiers.control
                    && !stroke.modifiers.alt
                    && !stroke.modifiers.platform
                    && (stroke.key_char.is_some() || key.chars().count() == 1) =>
                {
                    super::search_input::insert(&mut view.query, &mut view.cursor, character, 300)
                        .then(|| view.edited())
                }
                _ => None,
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
                    | fyler_core::EditorEvent::OpenRecycleBin { .. },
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
        viewport_height: f32,
        focus: Option<gpui::FocusHandle>,
        ime: &crate::ime::Composition,
        confirm_detail: ConfirmDetail,
        search_blink_on: bool,
        cx: &mut Context<super::WorkspaceWindow>,
    ) -> Option<AnyElement> {
        let dialog = self.dialog.as_ref()?;
        // No modal or scrim for Anchor navigation. Its dialog state still
        // guards against editing the old root while the new scan is pending.
        if dialog.footer_loader() {
            return None;
        }
        if let Dialog::Help { view } = dialog {
            return Some(view.render(viewport_height, focus, ime, cx));
        }
        if let Dialog::RecycleBin(view) = dialog {
            return Some(
                ui::modal_scrim(false)
                    .child(view.render())
                    .into_any_element(),
            );
        }
        if let Some(panel) = operation_modal(dialog, confirm_detail, cx) {
            return Some(
                ui::modal_scrim(dialog.clear_scrim())
                    .child(panel)
                    .into_any_element(),
            );
        }
        // Utility dialogs retain their own data/interaction but share the window
        // frame, title, scrolling content, tones and controls.
        let title = match dialog {
            Dialog::ReviewTabs { .. } => "Unsaved changes",
            Dialog::Explorer(view) => view.section.display().0,
            Dialog::UndoRecovery { .. } => "Undo recovery",
            Dialog::CloseUnsaved { .. } => "Close with unsaved edits?",
            Dialog::Picker(_) => "Find file",
            Dialog::Feedback { .. } => "Send feedback",
            Dialog::Choices { .. } => "",
            _ => return None,
        };
        let panel = ui::dialog_body();
        let element = match dialog {
            Dialog::ReviewTabs{operation,modified,discard,..}=>{
                panel
                    .child(format!("Requested: {operation}"))
                    .children(modified.iter().cloned().map(|path|div().py_1().child(path)))
                    .child(div().py_2().text_color(rgb((if *discard { Tone::Warning } else { Tone::Info }).color()))
                    .child(if *discard {"Discard unsaved edits and their recovery copies in these panes? Ctrl+Y confirm · Esc back"}else{"Ctrl+S review saves · Ctrl+D discard… · Esc cancel"}))
            }
            Dialog::Explorer(view) => {
                let status = match &view.result {
                    None => "Checking registration…".to_owned(),
                    Some(Ok(state)) => (*state).to_owned(),
                    Some(Err(error)) => format!("Error: {error}"),
                };
                let (_, scope, recovery) = view.section.display();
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
                    .child(div().py_2().child(status))
                    .child(scope)
                    .child(div().py_2().child(hint))
                    .child("F2: switch integration")
                    .when(matches!(&view.result, Some(Err(_)) | Some(Ok("Recovery pending"))), |panel| {
                        panel.child(format!("Recovery: fyler.exe {recovery}"))
                    })
            }
            Dialog::UndoRecovery { lines, waiting } => {
                let mut view = panel;
                for line in lines {
                    view = view.child(render_line(&Line::normal(line)));
                }
                view.child(
                    div()
                        .mt_2()
                        .child("Archiving keeps the recovery records and backups."),
                )
                .child(action_button(
                    "Archive and allow saves",
                    GuiAction::Confirm(ConfirmChoice::Approve),
                    *waiting,
                    cx,
                ))
                .child(action_button(
                    "Keep and close",
                    GuiAction::Confirm(ConfirmChoice::Cancel),
                    *waiting,
                    cx,
                ))
            }
            Dialog::CloseUnsaved { active, can_save } => panel.child(
                div().flex().flex_wrap().items_center().justify_end().gap_2()
                    .child(local_close_button("Cancel", cx))
                    .child(action_button(
                        "Discard edits and close",
                        GuiAction::DiscardAndClose,
                        false,
                        cx,
                    ))
                    .child(modal_action(
                        "save-and-close",
                        "Save and close",
                        ButtonKind::Primary,
                        GuiAction::Editor {
                            pane_id: *active,
                            event: fyler_core::EditorEvent::SaveAndCloseRequested,
                        },
                        !*can_save,
                        cx,
                    ))
            ),
            Dialog::Picker(picker) => {
                let composing=ime.owns(crate::ime::Target::Picker(picker.session));
                let rows = if composing {None}else{picker.visible()};
                let caret=focus.map(|focus|{
                    let input=cx.entity();
                    div().relative().flex_none().min_w(px(geometry::INSERT_CARET_WIDTH)).h(px(geometry::PICKER_CARET_HEIGHT))
                    .when(composing,|mark|mark.bg(rgb(color::IME_BACKGROUND)).text_color(rgb(color::IME_TEXT)).child(ime.marked.clone()))
                    .child(gpui::canvas(|_,_,_|(),move|bounds,(),window,cx|{
                        window.handle_input(&focus,gpui::ElementInputHandler::new(bounds,input),cx);
                    }).absolute().left_0().top_0().w(px(geometry::RAIL_WIDTH)).h(px(geometry::PICKER_CARET_HEIGHT)))
                });
                let mut view = panel
                    .pt_0()
                    .child(ui::search_query_line().pb_2().child(super::search_input::prompt(
                        &picker.query, picker.cursor, search_blink_on && !composing, caret)));
                let label = match rows {
                    None if composing => None,
                    None => picker.query_error.clone(),
                    Some(_) if picker.pending || picker.query.trim().is_empty() => None,
                    Some(rows) if !picker.retrieving && !rows.is_empty() && picker.selected >= rows.len() => Some("Selection changed · reselect".into()),
                    Some(_) if picker.indexing && !picker.retrieving => Some("Indexing · results incomplete".into()),
                    Some([]) if !picker.retrieving => Some("No matches".into()),
                    Some(_) => None,
                };
                view = view.children(label.map(|label| ui::status_text(if picker.query_error.is_some() {Tone::Error} else {Tone::Muted}, label)));
                for (index, hit) in rows
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .skip(super::search_input::result_page_start(
                        picker.selected,
                        rows.unwrap_or_default().len(),
                        15,
                        7,
                    ))
                    .take(15)
                {
                    let expected = hit.target.clone();
                    let session = picker.session;
                    let name = hit.target.path.name().unwrap_or(&hit.display).to_owned();
                    let location = hit.target.path.parent()
                        .map(|parent| parent.to_fs_path(&hit.target.root).display().to_string())
                        .unwrap_or_default();
                    view = view.child(
                            ui::selectable_row(index == picker.selected).id(format!("picker-result-{index}"))
                                .when(!picker.pending, |row| row.cursor_pointer().hover(ui::row_hover))
                                .child(ui::path_result(name, location))
                                .on_click(cx.listener(move |window, _, _, cx| {
                                    if let Some(Dialog::Picker(current)) = &window.dialogs.dialog
                                        && !window.workspace.ime.composing()
                                        && current.session == session
                                        && let Some(action @ GuiAction::PickerSelect {..}) = current.choose(index)
                                        && matches!(&action,GuiAction::PickerSelect {target,..} if target == &expected && std::sync::Arc::ptr_eq(&target.root,&expected.root))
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
                    .child(div().mt_2().child(kind.display_name()))
                    .child(div().mt_2().child(body.clone()));
                if body.chars().count() > 4000 {
                    view = view.child(ui::status_text(Tone::Error, "Maximum 4000 characters"));
                }
                if let Some((outcome, message)) = result {
                    view = view.child(
                        div()
                            .mt_2()
                            .text_color(rgb(if *outcome == FeedbackResultKind::Accepted {
                                Tone::Success.color()
                            } else {
                                Tone::Warning.color()
                            }))
                            .child(message.clone()),
                    );
                } else if *submitting {
                    view = view.child(div().mt_2().child("Sending feedback…"));
                }
                view.child(div().flex().justify_end().pt_2().child(modal_action(
                    "send-feedback",
                    "Send",
                    ButtonKind::Primary,
                    GuiAction::FeedbackSubmit {
                        kind: *kind,
                        body: body.clone(),
                    },
                    *submitting || result.is_some(),
                    cx,
                )))
            }
            Dialog::Choices {
                pane_id,
                items,
                query,
                selected,
            } => {
                let needle = query.to_lowercase();
                let mut view = panel.child(ui::search_query_line().pb_2().child(crate::workspace_studio::view::search_prompt(query)));
                for (i, (name, target)) in items
                    .iter()
                    .filter(|(n, _)| n.to_lowercase().contains(&needle))
                    .enumerate()
                    .skip(selected.saturating_sub(6))
                    .take(12)
                {
                    let label = name.clone();
                    let action = choice_action(*pane_id, target);
                    view = view.child(ui::selectable_row(i == *selected).id(("location-row", i))
                        .cursor_pointer().hover(ui::row_hover).child(label)
                        .on_click(cx.listener(move |window, _, _, cx| window.dialog_action(action.clone(), cx))));
                }
                view
            }
            _ => return None,
        };
        Some(
            ui::modal_scrim(false)
                .child(
                    ui::modal_panel("workspace-utility", geometry::DIALOG_WIDTH)
                        .when(!title.is_empty(), |panel| {
                            panel.child(ui::dialog_header(title))
                        })
                        .child(element),
                )
                .into_any_element(),
        )
    }
}

/// One shell for operation confirmation, progress, and results. Header and
/// footer stay visible while only the long lists of paths/outcomes scroll.
fn operation_modal(
    dialog: &Dialog,
    detail: ConfirmDetail,
    cx: &mut Context<super::WorkspaceWindow>,
) -> Option<gpui::Stateful<gpui::Div>> {
    let body = ui::dialog_body_for(match dialog {
        Dialog::Plan { .. } => "operation-review-content",
        Dialog::Loader { .. } => "operation-loader-content",
        Dialog::Report { .. } | Dialog::Validation(_) => "operation-result-content",
        _ => return None,
    });
    let footer = ui::dialog_footer();
    let confirm = GuiAction::Confirm;
    let (title, body, footer) = match dialog {
        Dialog::Plan {
            title,
            approve_label,
            zip_keep_both,
            review,
            lines,
            warnings,
            overwrites,
            waiting,
        } => {
            let mut body = if let Some(review) = review {
                body.child(save_review(review, detail))
            } else {
                body.children(lines.iter().map(render_line))
            };
            if !overwrites.is_empty() {
                body = body
                    .child(ui::status_text(Tone::Warning, "OVERWRITE"))
                    .child(ui::status_text(
                        Tone::Warning,
                        "Existing paths moved to the Recycle Bin before overwrite:",
                    ))
                    .children(
                        overwrites
                            .iter()
                            .map(|path| render_line(&Line::warning(path))),
                    );
            }
            let body = body.children(
                warnings
                    .iter()
                    .map(|warning| render_line(&Line::warning(warning))),
            );
            let footer = footer
                .when_some(*zip_keep_both, |row, pane| {
                    row.child(modal_action(
                        "dialog-keep-both",
                        "Keep both…",
                        ButtonKind::Secondary,
                        GuiAction::ZipKeepBoth(pane),
                        *waiting,
                        cx,
                    ))
                })
                .child(modal_action(
                    "dialog-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    confirm(ConfirmChoice::Cancel),
                    *waiting,
                    cx,
                ))
                .child(modal_action(
                    "dialog-apply",
                    approve_label.strip_suffix(" (y)").unwrap_or(approve_label),
                    ButtonKind::Primary,
                    confirm(ConfirmChoice::Approve),
                    *waiting,
                    cx,
                ));
            (title.as_str(), body, footer)
        }
        Dialog::Loader {
            title,
            path,
            entries: _,
            cancel_requested,
            waiting,
            ..
        } => (
            title.as_str(),
            body.child(render_line(&Line::normal(path.display().to_string())))
                .when(*cancel_requested, |body| {
                    body.child(ui::status_text(
                        Tone::Warning,
                        "Cancel requested; stopping the scan.",
                    ))
                }),
            footer.child(modal_action(
                "dialog-stop-loader",
                "Cancel",
                ButtonKind::Secondary,
                GuiAction::LoaderCancel,
                *cancel_requested || *waiting,
                cx,
            )),
        ),
        Dialog::Report {
            title,
            lines,
            warning,
            ..
        } => (
            title.as_str(),
            body.children(
                warning
                    .iter()
                    .map(|warning| ui::status_text(Tone::Warning, warning.clone())),
            )
            .children(lines.iter().map(render_line)),
            report_footer(footer, cx),
        ),
        Dialog::Validation(errors) => (
            "Cannot apply changes",
            body.children(errors.iter().map(|error| render_line(&Line::error(error)))),
            report_footer(footer, cx),
        ),
        _ => return None,
    };
    Some(
        ui::modal_panel("workspace-operation", geometry::DIALOG_WIDTH)
            .child(ui::dialog_header(title.to_owned()))
            .child(body)
            .child(footer),
    )
}

fn report_footer(footer: gpui::Div, cx: &mut Context<super::WorkspaceWindow>) -> gpui::Div {
    footer.child(close_button(
        "dialog-close",
        "Close",
        ButtonKind::Primary,
        cx,
    ))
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

fn save_review(plan: &OperationPlan, detail: ConfirmDetail) -> gpui::Div {
    let groups = plan_groups(plan, detail);
    let role = |kind| match kind {
        OpKind::Create => Tone::Success,
        OpKind::Rename => Tone::Accent,
        OpKind::Move | OpKind::Copy => Tone::Info,
        OpKind::Delete => Tone::Error,
    };
    let deletes = groups.iter().any(|group| group.kind == OpKind::Delete);
    // plan_groups already provides paths or a plain per-kind item count,
    // depending on the configured detail level. Never hide summary counts.
    div()
        .children(groups.into_iter().map(|group| {
            let color = rgb(role(group.kind).color());
            div()
                .mt_3()
                .flex()
                .gap_2()
                .child(
                    div()
                        .flex_none()
                        .w(px(geometry::REVIEW_LABEL_WIDTH))
                        .pt_1()
                        .text_size(px(typography::REVIEW_LABEL))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(group.kind.heading()),
                )
                // Preserve path text verbatim. In particular, a literal arrow
                // can occur in a filename and is not a safe split delimiter.
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .text_size(px(typography::BODY))
                        .children(
                            group
                                .entries
                                .into_iter()
                                .map(|entry| div().py_1().child(entry)),
                        ),
                )
        }))
        .when(deletes, |body| {
            body.child(div().mt_3().child(ui::status_text(
                Tone::Warning,
                "Delete moves items to the Recycle Bin.",
            )))
        })
}

fn fs_label(op: &FsOperation) -> String {
    match op {
        FsOperation::Create { path, kind } => format!("CREATE {path} ({kind:?})"),
        FsOperation::Move { from, to, .. } => {
            let action = if from.parent() == to.parent() {
                "RENAME"
            } else {
                "MOVE"
            };
            format!("{action} {from} → {to}")
        }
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

fn report_dialog<O: fmt::Debug + ReportOperation>(
    title: &str,
    report: CommitReport<O>,
    save: bool,
    review: Option<String>,
) -> Dialog {
    let denied = report.permission_denied;
    let lines = report
        .results
        .into_iter()
        .map(|result| {
            let operation = result.op.report_label();
            match result.outcome {
                OpOutcome::Success => Line::success(format!("✓ {operation}")),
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
        save,
        lines: summarize_successes(lines),
        warning: review.or_else(|| denied.then(|| "Permission denied".into())),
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
    let denied = report.permission_denied;
    let lines = report
        .results
        .into_iter()
        .map(|result| {
            let operation = import_label(&result.op, effect);
            match result.outcome {
                OpOutcome::Success => Line::success(format!("✓ {operation}")),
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
        save: false,
        lines: summarize_successes(lines),
        warning: denied.then(|| "Permission denied".into()),
    }
}

fn lines_report(title: &str, lines: Vec<String>, warning: Option<String>) -> Dialog {
    Dialog::Report {
        title: title.into(),
        save: false,
        lines: summarize_successes(lines.into_iter().map(classify_report_line).collect()),
        warning,
    }
}

fn classify_report_line(line: String) -> Line {
    if line.starts_with("OK  ")
        || line.starts_with("Restored: ")
        || line.starts_with("Restored (identity evidence recorded): ")
        || line.starts_with("Purged: ")
    {
        Line::success(line)
    } else if line.starts_with("NG") {
        Line::error(line)
    } else {
        Line::normal(line)
    }
}

fn summarize_successes(mut lines: Vec<Line>) -> Vec<Line> {
    let total = lines.len();
    lines.retain(|line| !matches!(line.tone, Tone::Success));
    let completed = total - lines.len();
    if completed != 0 {
        lines.insert(0, Line::normal(format!("{completed} completed")));
    }
    lines
}

fn validation_label(error: &ValidateError) -> String {
    format!("{error:?}")
}

fn render_line(line: &Line) -> gpui::Div {
    ui::status_text(line.tone, line.text.clone())
}

fn choice_action(pane_id: PaneId, target: &Choice) -> GuiAction {
    use fyler_core::EditorEvent;
    let event = match target {
        Choice::Directory(path) => EditorEvent::ChangeDirectory {
            query: Some(path.clone()),
        },
        Choice::RecycleBin => EditorEvent::OpenRecycleBin { drive: None },
    };
    GuiAction::Editor { pane_id, event }
}

fn modal_action(
    id: impl Into<gpui::ElementId>,
    label: &str,
    kind: ButtonKind,
    action: GuiAction,
    disabled: bool,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    ui::button(id, label.to_owned(), kind, disabled).when(!disabled, |button| {
        button
            .on_click(cx.listener(move |window, _, _, cx| window.dialog_action(action.clone(), cx)))
    })
}

fn action_button(
    label: &str,
    action: GuiAction,
    disabled: bool,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    modal_action(
        label.to_owned(),
        label,
        ButtonKind::Secondary,
        action,
        disabled,
        cx,
    )
}

fn close_button(
    id: &'static str,
    label: &'static str,
    kind: ButtonKind,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    ui::button(id, label, kind, false).on_click(cx.listener(|window, _, _, cx| {
        window.dialogs.dialog = None;
        cx.notify();
    }))
}

fn local_close_button(
    label: &'static str,
    cx: &mut Context<super::WorkspaceWindow>,
) -> gpui::Stateful<gpui::Div> {
    close_button(label, label, ButtonKind::Secondary, cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_composition_dims_instead_of_replacing_the_workspace() {
        let tint: gpui::Rgba = ui::modal_scrim(false)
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
        assert!(ui::modal_scrim(true).style().background.is_none());
    }

    fn sample_report(outcomes: Vec<OpOutcome>) -> CommitReport {
        use fyler_core::{path::TreePath, report::OpResult, tree::EntryKind};
        CommitReport {
            results: outcomes
                .into_iter()
                .enumerate()
                .map(|(i, outcome)| OpResult {
                    op: FsOperation::Create {
                        path: TreePath::parse(&format!("file-{i}.txt")),
                        kind: EntryKind::File,
                    },
                    outcome,
                })
                .collect(),
            permission_denied: false,
        }
    }

    #[test]
    fn anchor_load_keeps_the_gate_but_uses_the_footer_and_one_shot_cancellation() {
        for keyboard in [true, false] {
            let mut dialogs = Dialogs::new();
            dialogs.event(GuiEvent::ShowLoaderProgress {
                title: "Loading folder".into(),
                path: PathBuf::from("fixture"),
                quiet: true,
            });
            assert!(dialogs.is_open(), "pending navigation must block input");
            assert!(dialogs.quiet_loader_open());
            assert!(dialogs.dialog.as_ref().unwrap().footer_loader());
            assert!(matches!(
                dialogs.operation_status(),
                Some((_, Tone::Info, true))
            ));

            let escape = Keystroke::parse("escape").unwrap();
            let cancel = if keyboard {
                dialogs.key(&escape)
            } else {
                dialogs.cancel_quiet_loader()
            };
            assert!(matches!(cancel, Some(GuiAction::LoaderCancel)));
            assert!(dialogs.key(&escape).is_none());
            assert!(dialogs.cancel_quiet_loader().is_none());
            assert!(matches!(
                dialogs.operation_status(),
                Some((_, Tone::Info, false))
            ));

            dialogs.event(GuiEvent::LoaderCancelRequested);
            assert!(dialogs.is_open(), "wait for backend completion");
            dialogs.event(GuiEvent::CloseDialog);
            assert!(!dialogs.is_open());
            assert!(dialogs.operation_status().is_none());
        }

        let mut dialogs = Dialogs::new();
        dialogs.event(GuiEvent::ShowLoaderProgress {
            title: "Loading folders".into(),
            path: PathBuf::from("fixture"),
            quiet: false,
        });
        assert!(dialogs.is_open() && !dialogs.quiet_loader_open());
        assert!(dialogs.operation_status().is_none());
        assert!(dialogs.cancel_quiet_loader().is_none());
    }

    #[test]
    fn clean_save_progress_and_completion_do_not_open_or_reopen_a_modal() {
        let mut dialogs = Dialogs::new();
        let report = sample_report(vec![OpOutcome::Success]);
        dialogs.event(GuiEvent::ShowPlan {
            plan: OperationPlan {
                ops: report.results.iter().map(|item| item.op.clone()).collect(),
            },
            warnings: vec![],
            overwrites: vec![],
        });
        assert!(dialogs.dialog.as_ref().unwrap().clear_scrim());
        let enter = Keystroke::parse("enter").unwrap();
        assert!(matches!(
            dialogs.key(&enter),
            Some(GuiAction::Confirm(ConfirmChoice::Approve))
        ));
        assert!(dialogs.key(&enter).is_none());
        dialogs.event(GuiEvent::ShowApplyProgress { total: 1 });
        assert!(!dialogs.is_open() && dialogs.has_running_operation());
        assert!(dialogs.operation_status().unwrap().2);
        dialogs.event(GuiEvent::ApplyProgress(ApplyProgress {
            completed: 1,
            total: 1,
            current: None,
        }));
        assert_eq!(
            dialogs.operation_status().unwrap().0,
            "Applying changes · 1/1"
        );
        dialogs.event(GuiEvent::ShowReport {
            report,
            review: None,
        });
        dialogs.present_pending_result();
        assert!(!dialogs.is_open() && !dialogs.has_running_operation());
        assert!(dialogs.operation_status().is_none());
        dialogs.event(GuiEvent::ApplyProgress(ApplyProgress {
            completed: 1,
            total: 1,
            current: None,
        }));
        assert!(!dialogs.has_running_operation());
    }

    #[test]
    fn cancellation_is_one_shot_and_does_not_replace_open_help_with_progress_or_result() {
        let mut dialogs = Dialogs::new();
        dialogs.event(GuiEvent::ShowApplyProgress { total: 3 });
        assert!(matches!(
            dialogs.cancel_running(),
            Some(GuiAction::Confirm(ConfirmChoice::Cancel))
        ));
        assert!(dialogs.cancel_running().is_none());
        dialogs.show_help(vec![]);
        dialogs.event(GuiEvent::ApplyCancelRequested);
        dialogs.event(GuiEvent::ApplyProgress(ApplyProgress {
            completed: 1,
            total: 3,
            current: None,
        }));
        assert!(matches!(dialogs.dialog, Some(Dialog::Help { .. })));
        assert!(matches!(
            dialogs.operation_status(),
            Some((_, Tone::Info, false))
        ));
        dialogs.event(GuiEvent::CloseDialog);
        dialogs.event(GuiEvent::ShowReport {
            report: sample_report(vec![
                OpOutcome::Success,
                OpOutcome::Failed {
                    error: "access denied".into(),
                    progress: Some("left unchanged".into()),
                },
                OpOutcome::Skipped {
                    reason: "cancel requested".into(),
                },
            ]),
            review: None,
        });
        dialogs.present_pending_result();
        assert!(matches!(dialogs.dialog, Some(Dialog::Help { .. })));
        assert!(dialogs.review_pending() && !dialogs.has_running_operation());
        let escape = Keystroke::parse("escape").unwrap();
        assert!(dialogs.key(&escape).is_none() && !dialogs.is_open());
        dialogs.present_pending_result();
        let dialog = dialogs.dialog.as_ref().unwrap();
        assert!(dialog.clear_scrim());
        let Dialog::Report { lines, warning, .. } = dialog else {
            panic!("expected report");
        };
        assert!(warning.is_none());
        assert_eq!(lines[0].text, "1 completed");
        assert!(!lines.iter().any(|line| line.text.contains("file-0.txt")));
        assert!(
            matches!(lines[1].tone, Tone::Error)
                && lines[1].text.contains("access denied")
                && lines[1].text.contains("left unchanged")
        );
        assert!(
            matches!(lines[2].tone, Tone::Warning) && lines[2].text.contains("cancel requested")
        );
    }

    #[test]
    fn successful_items_do_not_hide_an_unresolved_recovery_warning() {
        let mut dialogs = Dialogs::new();
        dialogs.event(GuiEvent::ShowApplyProgress { total: 1 });
        dialogs.event(GuiEvent::ShowReport {
            report: sample_report(vec![OpOutcome::Success]),
            review: Some("Review recovery".into()),
        });
        dialogs.present_pending_result();
        assert!(
            matches!(dialogs.dialog, Some(Dialog::Report { warning: Some(ref warning), .. }) if warning == "Review recovery")
        );
        assert!(dialogs.operation_status().is_none());
    }

    #[test]
    fn success_keeps_other_modal_open_and_empty_worker_report_is_not_success() {
        let mut dialogs = Dialogs::new();
        dialogs.event(GuiEvent::ShowApplyProgress { total: 1 });
        dialogs.show_help(vec![]);
        dialogs.event(GuiEvent::ShowReport {
            report: sample_report(vec![OpOutcome::Success]),
            review: None,
        });
        assert!(matches!(dialogs.dialog, Some(Dialog::Help { .. })));
        assert!(!dialogs.review_pending());
        assert!(dialogs.operation_status().is_none());

        dialogs.event(GuiEvent::ShowApplyProgress { total: 1 });
        dialogs.event(GuiEvent::ShowReport {
            report: CommitReport::default(),
            review: None,
        });
        assert!(dialogs.review_pending());
        assert!(dialogs.operation_status().is_none());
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

    #[test]
    fn picker_ctrl_enter_is_ignored_without_closing_the_dialog() {
        let mut dialogs = Dialogs::new();
        let pane = PaneId::new(1);
        let (_, request) = dialogs.open_picker(pane, "query");
        dialogs.event(crate::picker::view::tests::response(&request, "query.txt"));

        assert!(
            dialogs
                .key(&Keystroke::parse("ctrl-enter").unwrap())
                .is_none()
        );
        assert_eq!(dialogs.picker_session().map(|(owner, _)| owner), Some(pane));
        assert!(matches!(
            dialogs.key(&Keystroke::parse("enter").unwrap()),
            Some(GuiAction::PickerSelect { pane_id, .. }) if pane_id == pane
        ));
    }
}
