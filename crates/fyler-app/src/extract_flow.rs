//! zipアーカイブ展開(:extract / context menu「Extract here」)のapp層フロー。
//!
//! [`crate::import_flow`]と同じ確認→実行の直列化パターンを、単一paneの
//! zip展開へ適用する。planは[`fyler_fsops::extract::preflight_extract`]が生成し、
//! 承認後は独立した[`crate::save_host::extract`] hostで実行する。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fyler_core::pane::PaneId;
use fyler_core::report::{CommitReport, OpOutcome};
use fyler_fsops::extract::{ExtractOp, ExtractPlan};
use fyler_gui::confirm::ConfirmChoice;

use crate::transfer_flow::TransferPaneState;

/// zip展開を開始してよいかを判定する。
/// [`crate::transfer_flow::start_rejection`]と同じ意味論を単一paneへ適用する。
pub(super) fn start_rejection(
    pane: TransferPaneState,
    globally_busy: bool,
) -> Option<&'static str> {
    if globally_busy {
        Some("Another file operation is in progress")
    } else if pane.offline {
        Some("Cannot start an archive operation for an offline or unreachable pane")
    } else if pane.crashed {
        Some("Cannot start an archive operation in a pane that has stopped")
    } else if pane.dirty {
        Some(
            "Cannot start an archive operation in a pane being edited. Save or discard changes first.",
        )
    } else if !pane.idle {
        Some("Cannot start an archive operation in a pane that is saving")
    } else {
        None
    }
}

/// zip展開の確認ダイアログに渡す表示行を構築する。
pub(super) fn confirm_lines(plan: &ExtractPlan) -> Vec<String> {
    let entry_noun = if plan.ops.len() == 1 {
        "entry"
    } else {
        "entries"
    };
    let approx_mb = (plan.total_bytes as f64 / (1024.0 * 1024.0)).max(0.01);
    vec![format!(
        "EXTRACT {} \u{2192} {}/ ({} {entry_noun}, ~{approx_mb:.1} MB)",
        plan.archive.display(),
        plan.dest_dir.display(),
        plan.ops.len(),
    )]
}

/// zip展開結果を表示行へ整形する(`NG`始まりはエラー色描画の規約に合わせる)。
pub(super) fn report_lines(report: &CommitReport<ExtractOp>) -> (Vec<String>, bool) {
    let lines = report
        .results
        .iter()
        .map(|result| {
            let label = format!("EXTRACT {}", result.op.name);
            match &result.outcome {
                OpOutcome::Success => format!("OK  {label}"),
                OpOutcome::Failed { error, progress } => {
                    let progress = progress
                        .as_deref()
                        .map(|progress| format!(" / progress: {progress}"))
                        .unwrap_or_default();
                    format!("NG  {label} (reason: {error}{progress})")
                }
                OpOutcome::Skipped { reason } => format!("--  SKIP {label} (reason: {reason})"),
            }
        })
        .collect::<Vec<_>>();
    (lines, report.any_failed())
}
#[derive(Debug, Clone)]
pub(super) struct ExtractPreflightOwner {
    pub pane: PaneId,
    pub root: PathBuf,
    pub changedtick: u64,
}

#[derive(Debug)]
pub(super) enum ArchivePlan {
    Extract(ExtractPlan),
    #[cfg(windows)]
    Compress(crate::compress_flow::PreparedCompression),
}

#[derive(Debug)]
enum ExtractState {
    Idle,
    Preparing(ExtractPreflightOwner),
    Awaiting {
        pane: PaneId,
        plan: Box<ArchivePlan>,
    },
    Running {
        pane: PaneId,
        cancel: Arc<AtomicBool>,
    },
}

#[derive(Debug)]
pub(super) enum ArchiveRun {
    Extract(crate::extract_job::ExtractRun),
    #[cfg(windows)]
    Compress(crate::compress_flow::CompressionRun),
}

#[derive(Debug)]
pub(super) enum ExtractFlowResult {
    StartApply {
        pane: PaneId,
        plan: Box<ArchivePlan>,
        cancel: Arc<AtomicBool>,
    },
    Cancelled,
    CancelRequested,
    Finished {
        pane: PaneId,
        run: ArchiveRun,
    },
    Ignored,
}

/// 確認待ち→実行中→完了の状態機械。[`crate::import_flow::ImportController`]と
/// 同じ契約で、同時に1フローだけを扱う。
#[derive(Debug)]
pub(super) struct ExtractController {
    state: ExtractState,
}

impl ExtractController {
    pub fn new() -> Self {
        Self {
            state: ExtractState::Idle,
        }
    }

    pub fn begin_preflight(&mut self, owner: ExtractPreflightOwner) {
        debug_assert!(matches!(self.state, ExtractState::Idle));
        self.state = ExtractState::Preparing(owner);
    }

    pub fn take_preflight(&mut self) -> Option<ExtractPreflightOwner> {
        let state = std::mem::replace(&mut self.state, ExtractState::Idle);
        match state {
            ExtractState::Preparing(owner) => Some(owner),
            state => {
                self.state = state;
                None
            }
        }
    }

    pub fn is_preparing(&self) -> bool {
        matches!(self.state, ExtractState::Preparing(_))
    }

    pub fn begin(&mut self, pane: PaneId, plan: ArchivePlan) {
        debug_assert!(matches!(self.state, ExtractState::Idle));
        self.state = ExtractState::Awaiting {
            pane,
            plan: Box::new(plan),
        };
    }

    #[cfg(windows)]
    pub fn rechoose_zip(
        &mut self,
        pane: PaneId,
    ) -> Option<crate::compress_flow::PreparedCompression> {
        let state = std::mem::replace(&mut self.state, ExtractState::Idle);
        match state {
            ExtractState::Awaiting { pane: owner, plan }
                if owner == pane
                    && matches!(plan.as_ref(),ArchivePlan::Compress(plan) if plan.overwrites()) =>
            {
                if let ArchivePlan::Compress(plan) = *plan {
                    Some(plan)
                } else {
                    unreachable!()
                }
            }
            state => {
                self.state = state;
                None
            }
        }
    }

    pub fn on_choice(&mut self, choice: ConfirmChoice) -> ExtractFlowResult {
        if self.is_preparing() {
            return ExtractFlowResult::Ignored;
        }
        if let ExtractState::Running { cancel, .. } = &self.state {
            if choice == ConfirmChoice::Cancel {
                cancel.store(true, Ordering::Relaxed);
                return ExtractFlowResult::CancelRequested;
            }
            return ExtractFlowResult::Ignored;
        }
        let state = std::mem::replace(&mut self.state, ExtractState::Idle);
        let ExtractState::Awaiting { pane, plan } = state else {
            return ExtractFlowResult::Ignored;
        };
        if choice == ConfirmChoice::Cancel {
            return ExtractFlowResult::Cancelled;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.state = ExtractState::Running {
            pane,
            cancel: Arc::clone(&cancel),
        };
        ExtractFlowResult::StartApply { pane, plan, cancel }
    }

    pub fn on_finished(&mut self, run: ArchiveRun) -> ExtractFlowResult {
        if self.is_preparing() {
            return ExtractFlowResult::Ignored;
        }
        let state = std::mem::replace(&mut self.state, ExtractState::Idle);
        let ExtractState::Running { pane, .. } = state else {
            return ExtractFlowResult::Ignored;
        };
        ExtractFlowResult::Finished { pane, run }
    }

    pub fn invalidate_if_involves(&mut self, pane: PaneId) -> bool {
        let involves = matches!(self.state, ExtractState::Awaiting { pane: p, .. } if p == pane);
        if involves {
            self.state = ExtractState::Idle;
        }
        involves
    }

    pub fn is_awaiting(&self) -> bool {
        matches!(self.state, ExtractState::Awaiting { .. })
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state, ExtractState::Running { .. })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use fyler_core::report::OpResult;

    use super::*;

    #[cfg(windows)]
    #[test]
    fn choosing_an_alternate_name_is_never_approval() {
        use fyler_core::{path::TreePath, tree::EntryKind};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("source.txt"), b"input").unwrap();
        std::fs::write(dir.path().join("source.zip"), b"original").unwrap();
        let prepared = crate::compress_flow::prepare(
            dir.path(),
            vec![(TreePath::parse("source.txt"), EntryKind::File)],
            None,
        )
        .unwrap();
        let [pane, other] = [1, 2].map(PaneId::new);
        let mut controller = ExtractController::new();
        controller.begin(pane, ArchivePlan::Compress(prepared));
        assert!(controller.rechoose_zip(other).is_none());
        let alternate = controller.rechoose_zip(pane).unwrap().keep_both().unwrap();
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            ExtractFlowResult::Ignored
        ));
        assert!(!alternate.target().exists());
        controller.begin(pane, ArchivePlan::Compress(alternate));
        assert!(controller.rechoose_zip(pane).is_none());
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            ExtractFlowResult::StartApply { .. }
        ));
        assert_eq!(
            std::fs::read(dir.path().join("source.zip")).unwrap(),
            b"original"
        );
        assert!(!dir.path().join("source (2).zip").exists());
    }

    fn plan() -> ArchivePlan {
        ArchivePlan::Extract(ExtractPlan {
            archive: PathBuf::from("C:/src/a.zip"),
            dest_dir: PathBuf::from("C:/src/a"),
            ..ExtractPlan::default()
        })
    }

    #[test]
    fn unrelated_choice_and_finished_do_not_consume_pending_preflight() {
        let mut controller = ExtractController::new();
        let pane = PaneId::new(1);
        controller.begin_preflight(ExtractPreflightOwner {
            pane,
            root: PathBuf::from("C:/src"),
            changedtick: 42,
        });

        assert!(controller.is_preparing());
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            ExtractFlowResult::Ignored
        ));
        let report = CommitReport {
            permission_denied: false,
            results: Vec::new(),
        };
        assert!(matches!(
            controller.on_finished(ArchiveRun::Extract(crate::extract_job::ExtractRun {
                report,
                recovery: None
            })),
            ExtractFlowResult::Ignored
        ));
        let owner = controller
            .take_preflight()
            .expect("pending preflight owner");
        assert_eq!(owner.pane, pane);
        assert_eq!(owner.root, PathBuf::from("C:/src"));
        assert_eq!(owner.changedtick, 42);
        assert!(!controller.is_preparing());

        controller.begin(pane, plan());
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            ExtractFlowResult::StartApply { pane: approved, .. } if approved == pane
        ));
        assert!(controller.is_running());
    }

    #[test]
    fn happy_path_moves_through_states() {
        let mut controller = ExtractController::new();
        let pane = PaneId::new(1);
        controller.begin(pane, plan());
        assert!(controller.is_awaiting());

        let ExtractFlowResult::StartApply {
            pane: started_pane,
            cancel,
            ..
        } = controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected StartApply");
        };
        assert_eq!(started_pane, pane);
        assert!(controller.is_running());
        assert!(!cancel.load(Ordering::Relaxed));

        let report = CommitReport {
            permission_denied: false,
            results: Vec::new(),
        };
        let ExtractFlowResult::Finished {
            pane: finished_pane,
            ..
        } = controller.on_finished(ArchiveRun::Extract(crate::extract_job::ExtractRun {
            report,
            recovery: None,
        }))
        else {
            panic!("expected Finished");
        };
        assert_eq!(finished_pane, pane);
        assert!(!controller.is_awaiting());
        assert!(!controller.is_running());
    }

    #[test]
    fn cancel_choice_while_awaiting_returns_to_idle() {
        let mut controller = ExtractController::new();
        let pane = PaneId::new(1);
        controller.begin(pane, plan());
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Cancel),
            ExtractFlowResult::Cancelled
        ));
        assert!(!controller.is_awaiting());
        assert!(!controller.is_running());
    }

    #[test]
    fn cancel_choice_while_running_requests_cancellation_without_leaving_running() {
        let mut controller = ExtractController::new();
        let pane = PaneId::new(1);
        controller.begin(pane, plan());
        let ExtractFlowResult::StartApply { cancel, .. } =
            controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected StartApply");
        };
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Cancel),
            ExtractFlowResult::CancelRequested
        ));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(controller.is_running());
    }

    #[test]
    fn invalidate_if_involves_only_clears_awaiting_matching_pane() {
        let mut controller = ExtractController::new();
        let pane = PaneId::new(1);
        let other = PaneId::new(2);
        controller.begin(pane, plan());
        assert!(!controller.invalidate_if_involves(other));
        assert!(controller.is_awaiting());
        assert!(controller.invalidate_if_involves(pane));
        assert!(!controller.is_awaiting());
    }

    #[test]
    fn start_rejection_orders_checks() {
        let idle_pane = TransferPaneState {
            dirty: false,
            idle: true,
            crashed: false,
            offline: false,
        };
        assert_eq!(
            start_rejection(idle_pane, true),
            Some("Another file operation is in progress")
        );
        assert_eq!(
            start_rejection(
                TransferPaneState {
                    offline: true,
                    ..idle_pane
                },
                false
            ),
            Some("Cannot start an archive operation for an offline or unreachable pane")
        );
        assert_eq!(
            start_rejection(
                TransferPaneState {
                    crashed: true,
                    ..idle_pane
                },
                false
            ),
            Some("Cannot start an archive operation in a pane that has stopped")
        );
        assert_eq!(
            start_rejection(
                TransferPaneState {
                    dirty: true,
                    ..idle_pane
                },
                false
            ),
            Some(
                "Cannot start an archive operation in a pane being edited. Save or discard changes first."
            )
        );
        assert_eq!(
            start_rejection(
                TransferPaneState {
                    idle: false,
                    ..idle_pane
                },
                false
            ),
            Some("Cannot start an archive operation in a pane that is saving")
        );
        assert_eq!(start_rejection(idle_pane, false), None);
    }

    #[test]
    fn confirm_lines_reports_entry_count_and_size() {
        let mut single = ExtractPlan {
            archive: PathBuf::from("C:/src/a.zip"),
            dest_dir: PathBuf::from("C:/src/a"),
            ..ExtractPlan::default()
        };
        single.ops.push(ExtractOp {
            name: "a.txt".to_owned(),
            target: PathBuf::from("C:/src/a/a.txt"),
            is_dir: false,
        });
        single.total_bytes = 2 * 1024 * 1024;
        let lines = confirm_lines(&single);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("EXTRACT C:/src/a.zip"));
        assert!(lines[0].contains("1 entry"));
        assert!(lines[0].contains("2.0 MB"));

        let mut multi = single;
        multi.ops.push(ExtractOp {
            name: "b.txt".to_owned(),
            target: PathBuf::from("C:/src/a/b.txt"),
            is_dir: false,
        });
        assert!(confirm_lines(&multi)[0].contains("2 entries"));
    }

    #[test]
    fn report_lines_marks_failures_with_ng_prefix() {
        let report = CommitReport {
            permission_denied: false,
            results: vec![
                OpResult {
                    op: ExtractOp {
                        name: "a.txt".to_owned(),
                        target: PathBuf::from("C:/src/a/a.txt"),
                        is_dir: false,
                    },
                    outcome: OpOutcome::Success,
                },
                OpResult {
                    op: ExtractOp {
                        name: "b.txt".to_owned(),
                        target: PathBuf::from("C:/src/a/b.txt"),
                        is_dir: false,
                    },
                    outcome: OpOutcome::Failed {
                        error: "disk full".to_owned(),
                        progress: None,
                    },
                },
            ],
        };
        let (lines, any_failed) = report_lines(&report);
        assert!(any_failed);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("OK  EXTRACT a.txt"));
        assert!(lines[1].starts_with("NG  EXTRACT b.txt"));
        assert!(lines[1].contains("disk full"));
    }
}
