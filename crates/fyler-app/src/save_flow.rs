//! 保存フロー: parse → validate → diff → confirm → apply → reconcile。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::save_host::Approval;
use anyhow::Context;
use fyler_core::editor::{EditorCommand, EditorEngine, EditorLine, FoldOp};
use fyler_core::fileinfo::{FileInfo, human_readable_size};
use fyler_core::gitstatus::GitBadge;
use fyler_core::grammar::PrefixParse;
use fyler_core::id::{EntryId, IdAllocator};
use fyler_core::options::SortKey;
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome};
use fyler_core::save::{self, SaveEffect, SaveEvent, SaveState};
use fyler_core::tree::{BaselineEntry, BaselineTree, EditContext, EntryKind};
use fyler_core::undo::{FileIdentity, UndoStep, UndoStepStatus, UndoTransaction};
use fyler_core::validate::ValidateError;
use fyler_fsops::scan::ScanOptions;
use fyler_gui::confirm::ConfirmChoice;

pub(crate) mod filter;
mod retry;
pub(super) mod undo_draft;

/// 保存フローから配線層へ返す結果。
#[derive(Debug, Clone)]
pub enum SaveFlowResult {
    ShowPlan {
        plan: OperationPlan,
        warnings: Vec<String>,
        /// 承認時に既存実体をごみ箱へ退避してから実行する移動先。plan順。
        overwrites: Vec<TreePath>,
    },
    /// 承認済みplanをworkerスレッドで実行する。
    ///
    /// この結果は保存状態機械が`Applying`へ遷移済みであることを保証する。
    /// 配線層は完了時に [`SaveController::on_apply_finished`] を呼ぶこと。
    StartApply {
        /// workerで実行する承認済みplan。
        plan: OperationPlan,
        /// ユーザーが承認した上書き対象。
        overwrites: HashSet<TreePath>,
        approval: Approval,
        /// 操作間キャンセルをworkerへ通知する共有フラグ。
        cancel: Arc<AtomicBool>,
    },
    /// undo確認対象のtransactionと、step単位のpreflight結果を表示する。
    ShowUndoPlan {
        transaction: UndoTransaction,
        statuses: Vec<UndoStepStatus>,
    },
    /// undo preflightの結果、実行可能なstepが残っていない。
    UndoNothingLeft {
        reasons: Vec<String>,
    },
    /// 承認済みundo transactionをworkerスレッドで実行する。
    StartUndo {
        transaction: UndoTransaction,
        cancel: Arc<AtomicBool>,
    },
    /// apply実行中のキャンセル要求を受理した。残りの操作は操作間で停止する。
    ApplyCancelRequested,
    /// undo確認ダイアログをキャンセルした。transactionは呼び出し元がslotへ戻す。
    UndoCancelled {
        transaction: UndoTransaction,
    },
    /// undo確認ダイアログ表示中に外部変更を検知し、transactionを破棄せず返す。
    UndoInvalidated {
        transaction: UndoTransaction,
        message: String,
    },
    ShowValidationErrors(Vec<ValidateError>),
    ShowReport(CommitReport),
    ShowUndoReport(CommitReport<UndoStep>),
    ReconcileFailed {
        report: CommitReport,
        error: String,
    },
    UndoReconcileFailed {
        report: CommitReport<UndoStep>,
        error: String,
    },
    ExternalChanged,
    ExternalChangeNotified(String),
    ExternalChangeFailed(String),
    /// rootレベルの再スキャン失敗により、最後の成功表示を保持してofflineへ遷移した。
    WentOffline(String),
    /// offline rootの再スキャンに成功し、表示を再同期した。
    Reconnected(String),
    /// offline中の変更操作を拒否した。
    OfflineRejected(String),
    /// 確認ダイアログ表示中に外部変更を検知し、表示中のplanを破棄した。
    /// 配線層はダイアログを閉じ、メッセージを表示すること。
    PlanInvalidated(String),
    NoChanges,
    Cancelled,
    Ignored,
}

impl PartialEq for SaveFlowResult {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::ShowPlan {
                    plan: left_plan,
                    warnings: left_warnings,
                    overwrites: left_overwrites,
                },
                Self::ShowPlan {
                    plan: right_plan,
                    warnings: right_warnings,
                    overwrites: right_overwrites,
                },
            ) => {
                left_plan == right_plan
                    && left_warnings == right_warnings
                    && left_overwrites == right_overwrites
            }
            (
                Self::StartApply {
                    plan: left_plan,
                    overwrites: left_overwrites,
                    cancel: left_cancel,
                    approval: left_approval,
                },
                Self::StartApply {
                    plan: right_plan,
                    overwrites: right_overwrites,
                    cancel: right_cancel,
                    approval: right_approval,
                },
            ) => {
                left_plan == right_plan
                    && left_overwrites == right_overwrites
                    && left_approval == right_approval
                    && Arc::ptr_eq(left_cancel, right_cancel)
            }
            (
                Self::ShowUndoPlan {
                    transaction: left_transaction,
                    statuses: left_statuses,
                },
                Self::ShowUndoPlan {
                    transaction: right_transaction,
                    statuses: right_statuses,
                },
            ) => left_transaction == right_transaction && left_statuses == right_statuses,
            (
                Self::UndoNothingLeft {
                    reasons: left_reasons,
                },
                Self::UndoNothingLeft {
                    reasons: right_reasons,
                },
            ) => left_reasons == right_reasons,
            (
                Self::StartUndo {
                    transaction: left_transaction,
                    cancel: left_cancel,
                },
                Self::StartUndo {
                    transaction: right_transaction,
                    cancel: right_cancel,
                },
            ) => left_transaction == right_transaction && Arc::ptr_eq(left_cancel, right_cancel),
            (
                Self::UndoCancelled {
                    transaction: left_transaction,
                },
                Self::UndoCancelled {
                    transaction: right_transaction,
                },
            ) => left_transaction == right_transaction,
            (
                Self::UndoInvalidated {
                    transaction: left_transaction,
                    message: left_message,
                },
                Self::UndoInvalidated {
                    transaction: right_transaction,
                    message: right_message,
                },
            ) => left_transaction == right_transaction && left_message == right_message,
            (Self::ApplyCancelRequested, Self::ApplyCancelRequested)
            | (Self::ExternalChanged, Self::ExternalChanged)
            | (Self::NoChanges, Self::NoChanges)
            | (Self::Cancelled, Self::Cancelled)
            | (Self::Ignored, Self::Ignored) => true,
            (Self::ShowValidationErrors(left), Self::ShowValidationErrors(right)) => left == right,
            (Self::ShowReport(left), Self::ShowReport(right)) => left == right,
            (Self::ShowUndoReport(left), Self::ShowUndoReport(right)) => left == right,
            (
                Self::ReconcileFailed {
                    report: left_report,
                    error: left_error,
                },
                Self::ReconcileFailed {
                    report: right_report,
                    error: right_error,
                },
            ) => left_report == right_report && left_error == right_error,
            (
                Self::UndoReconcileFailed {
                    report: left_report,
                    error: left_error,
                },
                Self::UndoReconcileFailed {
                    report: right_report,
                    error: right_error,
                },
            ) => left_report == right_report && left_error == right_error,
            (Self::ExternalChangeNotified(left), Self::ExternalChangeNotified(right))
            | (Self::ExternalChangeFailed(left), Self::ExternalChangeFailed(right))
            | (Self::WentOffline(left), Self::WentOffline(right))
            | (Self::Reconnected(left), Self::Reconnected(right))
            | (Self::OfflineRejected(left), Self::OfflineRejected(right))
            | (Self::PlanInvalidated(left), Self::PlanInvalidated(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for SaveFlowResult {}

/// ディレクトリ折りたたみ操作の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToggleCollapseResult {
    /// 折りたたみ状態を切り替え、バッファへ設定すべき全行を返す。
    Toggled(Vec<EditorLine>),
    /// 対象行を現在のbaselineへ解決できない。
    NotFound,
    /// 対象行はディレクトリではない。
    NotADirectory,
    /// scan不完全なディレクトリはstale子孫を見せないため展開できない。
    CannotExpandIncomplete,
    /// 対象ディレクトリは未列挙のため、app層で直下をロードしてから再試行する。
    NeedsLoad { dir: TreePath },
    /// 保存状態機械が`Idle`ではないため、状態を変更しなかった。
    Busy,
}

/// 折りたたみ操作の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldResult {
    /// 折りたたみ状態が変化した。linesをバッファへ設定し、cursor_lineへカーソルを移す。
    Applied {
        lines: Vec<EditorLine>,
        cursor_line: Option<usize>,
    },
    /// 状態が変化しなかった(既に開いている等)。
    NoOp,
    /// 行を解決できない(ID無し行・baseline不在)。
    NotFound,
    /// scan不完全なディレクトリを展開しようとした。
    CannotExpandIncomplete,
    /// 単一ディレクトリの直下ロード後に同じfold操作を再試行する。
    NeedsLoad { dir: TreePath },
    /// 再帰展開に必要な未ロード部分木をロードしてから同じfold操作を再試行する。
    NeedsLoadRecursive { dirs: Vec<TreePath> },
    /// 保存状態機械がIdleでない。
    Busy,
}

/// 折りたたまれた祖先を展開して、指定エントリを表示する結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevealResult {
    /// 対象は既に表示されている。`line`は0始まりの表示行index。
    AlreadyVisible { line: usize },
    /// 祖先を展開した。バッファへ設定すべき全行と対象の0始まり行index。
    Revealed { lines: Vec<EditorLine>, line: usize },
    /// 対象IDを現在のbaselineへ解決できない。
    NotFound,
    /// 保存状態機械が`Idle`ではないため、状態を変更しなかった。
    Busy,
}

pub(super) struct OfflineScan {
    root: PathBuf,
    identity: Option<FileIdentity>,
    #[cfg(windows)]
    volume: Option<fyler_fsops::drives::VolumeLocation>,
    baseline: BaselineTree,
    options: ScanOptions,
    ids: Arc<Mutex<IdAllocator>>,
}

impl OfflineScan {
    // A session stores locations and expansion hints, never a trusted listing.
    // An explicit retry on a missing startup path is a new open, not automatic
    // reconnection of a prior device and never a replay of a pending mutation.
    pub(super) fn retry_missing(
        self,
        mut expanded: Vec<TreePath>,
    ) -> anyhow::Result<(FileIdentity, BaselineTree)> {
        let identity = super::save_recovery::capture_root(&self.root);
        #[cfg(windows)]
        let identity = identity.or_else(|error| {
            if fyler_fsops::network::requires_credentials(&error)
                && fyler_fsops::network::reconnect(&self.root)?
            {
                return super::save_recovery::capture_root(&self.root);
            }
            Err(error)
        });
        let identity = identity?;
        let mut ids = self
            .ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut baseline =
            fyler_fsops::scan::scan_baseline_shallow_with(&self.root, &mut ids, &self.options)?;
        expanded.sort_by_key(TreePath::depth);
        for dir in expanded {
            if baseline.is_unloaded(&dir)
                && let Ok(tree) = fyler_fsops::scan::load_directory(
                    &self.root,
                    &dir,
                    &mut ids,
                    &baseline,
                    &self.options,
                )
            {
                baseline = tree;
            }
        }
        verify_root_identity(&self.root, Some(&identity))?;
        Ok((identity, baseline))
    }

    pub(super) fn run(self, interactive: bool) -> anyhow::Result<BaselineTree> {
        let resolved = self.resolve_root();
        #[cfg(windows)]
        let resolved = resolved.or_else(|error| {
            if !fyler_fsops::network::requires_credentials(&error) {
                return Err(error);
            }
            if !interactive {
                return Err(error.context("Network authentication required. Refresh to sign in"));
            }
            if fyler_fsops::network::reconnect(&self.root)? {
                return self.resolve_root();
            }
            Err(error)
        });
        #[cfg(not(windows))]
        let _ = interactive;
        let root = resolved?;
        let baseline =
            fyler_fsops::scan::rescan_with_allocator(&root, &self.baseline, &self.options, || {
                self.ids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .allocate()
            })?;
        verify_root_identity(&root, self.identity.as_ref())?;
        Ok(baseline)
    }

    fn resolve_root(&self) -> anyhow::Result<PathBuf> {
        let identity = self
            .identity
            .as_ref()
            .context("The original folder identity was not available")?;
        let original = verify_root_identity(&self.root, Some(identity));
        if original.is_ok() {
            return Ok(self.root.clone());
        }
        #[cfg(windows)]
        if let Some(volume) = &self.volume {
            for candidate in volume.mounted_paths().unwrap_or_default() {
                if verify_root_identity(&candidate, Some(identity)).is_ok() {
                    return Ok(candidate);
                }
            }
        }
        original.map(|()| self.root.clone())
    }
}

fn verify_root_identity(root: &Path, expected: Option<&FileIdentity>) -> anyhow::Result<()> {
    if let Some(expected) = expected {
        let actual = super::save_recovery::capture_root(root)
            .context("The original folder is offline or unreachable")?;
        anyhow::ensure!(
            &actual == expected,
            "The mounted folder has a different identity"
        );
    }
    Ok(())
}

pub struct SaveController {
    state: SaveState,
    root: PathBuf,
    root_identity: Option<FileIdentity>,
    #[cfg(windows)]
    volume: Option<fyler_fsops::drives::VolumeLocation>,
    ids: Arc<Mutex<IdAllocator>>,
    baseline: BaselineTree,
    context: EditContext,
    scan_options: ScanOptions,
    pending_cursor: Option<(TreePath, usize, u64)>,
    pending_overwrites: HashSet<TreePath>,
    pending_approval: Approval,
    indexed_edit: Option<(TreePath, FileIdentity, FileIdentity)>,
    retained_overwrites: Vec<retry::VisibleOverwrite>,
    pending_edits: retry::PendingEdits,
    apply_cancel: Option<Arc<AtomicBool>>,
    undo_draft: Option<undo_draft::Draft>,
    offline: Option<String>,
    transfer_rescan_pending: bool,
    reported_incomplete: BTreeSet<TreePath>,
    engine: Arc<dyn EditorEngine>,
}

impl SaveController {
    pub(super) fn checkpoint_snapshot(
        &self,
        lines: Arc<[EditorLine]>,
    ) -> super::dirty_checkpoint::Snapshot {
        if let Some(scope) = &self.context.projection {
            return self.filtered_checkpoint(scope, &lines);
        }
        super::dirty_checkpoint::Snapshot {
            root: self.root.clone(),
            rows: checkpoint_rows(&self.baseline, &self.context),
            expanded: visible_entries(&self.baseline, &self.context)
                .into_iter()
                .filter(|entry| {
                    entry.kind == EntryKind::Dir && !self.context.collapsed_dirs.contains(&entry.id)
                })
                .map(|entry| entry.path.clone())
                .collect(),
            lines,
        }
    }

    pub(super) fn restore_checkpoint(
        &mut self,
        store: &super::dirty_checkpoint::Store,
        pane: u64,
        recovery: &super::dirty_checkpoint::Recovery,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.is_idle() && !self.is_offline() && !self.engine.snapshot().dirty,
            "Restore needs a clean, idle folder"
        );
        let baseline = {
            let mut ids = self
                .ids
                .lock()
                .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
            let mut baseline = fyler_fsops::scan::rescan_preserving_ids_with(
                &self.root,
                &mut ids,
                &self.baseline,
                &self.scan_options,
            )?;
            let mut expanded = recovery.checkpoint.expanded.clone();
            expanded.sort_by_key(TreePath::depth);
            for dir in expanded {
                if baseline.is_unloaded(&dir) {
                    baseline = fyler_fsops::scan::load_directory(
                        &self.root,
                        &dir,
                        &mut ids,
                        &baseline,
                        &self.scan_options,
                    )?;
                }
            }
            baseline
        };
        let expanded: HashSet<_> = recovery.checkpoint.expanded.iter().collect();
        let context = EditContext {
            projection: None,
            collapsed_dirs: baseline
                .entries()
                .iter()
                .filter(|entry| entry.kind == EntryKind::Dir && !expanded.contains(&entry.path))
                .map(|entry| entry.id)
                .collect(),
        };
        let edited = recovery
            .checkpoint
            .restore(&self.root, &checkpoint_rows(&baseline, &context))?;
        let clean = visible_entries(&baseline, &context)
            .into_iter()
            .map(|entry| entry_to_line(entry, &entry.path))
            .collect();
        store.adopt(pane, recovery)?;
        self.engine.send(EditorCommand::ReconcileWithEdits {
            baseline: clean,
            edited,
            cursor_line: None,
        })?;
        self.baseline = baseline;
        self.context = context;
        self.retained_overwrites.clear();
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(
        root: PathBuf,
        ids: IdAllocator,
        baseline: BaselineTree,
        engine: Arc<dyn EditorEngine>,
    ) -> Self {
        Self::new_shared(root, Arc::new(Mutex::new(ids)), baseline, engine)
    }

    /// 複数paneで共有するID採番器を使って保存フローを作成する。
    pub fn new_shared(
        root: PathBuf,
        ids: Arc<Mutex<IdAllocator>>,
        baseline: BaselineTree,
        engine: Arc<dyn EditorEngine>,
    ) -> Self {
        let context = context_with_unloaded_dirs(EditContext::default(), &baseline);
        Self {
            state: SaveState::Idle,
            root_identity: super::save_recovery::capture_root(&root).ok(),
            #[cfg(windows)]
            volume: fyler_fsops::drives::VolumeLocation::capture(&root).ok(),
            root,
            ids,
            baseline,
            context,
            scan_options: ScanOptions::default(),
            pending_cursor: None,
            pending_overwrites: HashSet::new(),
            pending_approval: Approval::default(),
            indexed_edit: None,
            retained_overwrites: Vec::new(),
            pending_edits: retry::PendingEdits::default(),
            apply_cancel: None,
            undo_draft: None,
            offline: None,
            transfer_rescan_pending: false,
            reported_incomplete: BTreeSet::new(),
            engine,
        }
    }

    /// 初回スキャンに使った表示設定を保持して保存フローを作成する。
    ///
    /// 設定ファイル由来の隠しファイル表示とソート順を、再スキャン・ルート移動でも
    /// 維持する必要がある場合に使う。既定設定では [`Self::new`] と同じである。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new_with_scan_options(
        root: PathBuf,
        ids: IdAllocator,
        baseline: BaselineTree,
        engine: Arc<dyn EditorEngine>,
        scan_options: ScanOptions,
    ) -> Self {
        let mut controller = Self::new(root, ids, baseline, engine);
        controller.scan_options = scan_options;
        controller
    }

    /// 複数paneで共有するID採番器と表示設定を使って保存フローを作成する。
    pub fn new_shared_with_scan_options(
        root: PathBuf,
        ids: Arc<Mutex<IdAllocator>>,
        baseline: BaselineTree,
        engine: Arc<dyn EditorEngine>,
        scan_options: ScanOptions,
    ) -> Self {
        let mut controller = Self::new_shared(root, ids, baseline, engine);
        controller.scan_options = scan_options;
        controller
    }

    /// 保存状態機械がルート差し替え可能な`Idle`状態かを返す。
    ///
    /// 確認ダイアログ表示中やapply/reconcile中のナビゲーションは、この判定で
    /// 副作用を起こす前に拒否すること。
    pub fn is_idle(&self) -> bool {
        !self.transfer_rescan_pending && matches!(self.state, SaveState::Idle)
    }

    /// rootの再スキャンが失敗し、最後の成功表示を保持しているかを返す。
    pub fn is_offline(&self) -> bool {
        self.offline.is_some()
    }

    /// GUI modelineへ渡す、読み取り不能なディレクトリ数。
    pub fn unreadable_count(&self) -> usize {
        self.baseline.incomplete_dirs().len()
    }

    /// 読み取り不能ディレクトリを現在baselineのEntryIdへ対応付ける。
    pub fn incomplete_dir_ids(&self) -> HashSet<EntryId> {
        self.baseline
            .incomplete_dirs()
            .keys()
            .filter_map(|path| self.baseline.get_by_path(path).map(|entry| entry.id))
            .collect()
    }

    /// 5秒tickerで再評価する不完全ディレクトリの実FSパスを返す。
    ///
    /// dirty中は回復してもbaselineを更新できず通知だけが反復するため休止する。
    /// offlineまたは保存状態機械がbusyの場合も、既存の専用フローへ委ねる。
    pub fn incomplete_probe_paths(&self) -> Option<BTreeSet<PathBuf>> {
        if self.is_offline() || !self.is_idle() || self.engine.snapshot().dirty {
            return None;
        }
        let paths = self
            .baseline
            .incomplete_dirs()
            .keys()
            .map(|path| path.to_fs_path(&self.root))
            .collect::<BTreeSet<_>>();
        (!paths.is_empty()).then_some(paths)
    }

    /// incomplete集合の変化時だけ、集約したユーザー向けメッセージを返す。
    pub fn take_scan_health_message(
        &mut self,
    ) -> Option<(fyler_core::editor::MessageKind, String)> {
        let current = self
            .baseline
            .incomplete_dirs()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        if current == self.reported_incomplete {
            return None;
        }
        let was_incomplete = !self.reported_incomplete.is_empty();
        self.reported_incomplete = current.clone();
        if current.is_empty() {
            return was_incomplete.then(|| {
                (
                    fyler_core::editor::MessageKind::Info,
                    "All locations are readable again".to_owned(),
                )
            });
        }
        let first = current
            .iter()
            .next()
            .map(|path| path.to_fs_path(&self.root).display().to_string())
            .unwrap_or_else(|| self.root.display().to_string());
        let noun = if current.len() == 1 {
            "location"
        } else {
            "locations"
        };
        Some((
            fyler_core::editor::MessageKind::Warn,
            format!(
                "{} {noun} could not be fully read (first: {first}). They are shown collapsed; fix access and they will rescan automatically.",
                current.len(),
            ),
        ))
    }

    /// applyまたはundo workerの実行中かを返す。
    ///
    /// app層はこの判定を使い、外部変更イベントをworker完了後まで遅延する。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_applying(&self) -> bool {
        matches!(
            self.state,
            SaveState::Applying { .. } | SaveState::ApplyingUndo { .. }
        )
    }

    /// バッファの`line`に埋め込まれたIDを現在のbaselineへ解決する。
    ///
    /// 戻り値は表示上の編集済みパスではなく、最後に実FSと同期したルート相対パスと
    /// エントリ種別である。行が範囲外、IDなし、壊れたID、またはbaselineに存在しない
    /// IDの場合は`None`を返す。
    pub fn resolve_line(&self, lines: &[EditorLine], line: usize) -> Option<(TreePath, EntryKind)> {
        let editor_line = lines.get(line)?;
        let PrefixParse::WithId { id, .. } =
            fyler_core::grammar::split_id_prefix(&editor_line.text)
        else {
            return None;
        };
        let entry = self.baseline.get(id)?;
        Some((entry.path.clone(), entry.kind))
    }

    /// 現在のbaselineと折りたたみ文脈から、バッファへ表示する全行を生成する。
    pub fn visible_lines(&self) -> Vec<EditorLine> {
        baseline_to_lines(&self.baseline, &self.context)
    }

    /// picker候補の構築と選択時のstale再解決に使う現在のbaselineを返す。
    pub fn baseline(&self) -> &BaselineTree {
        &self.baseline
    }
    /// session保存用に、現在のcollapsed pathとloadedかつexpandedなdirectory pathを返す。
    ///
    /// EntryIdはprocess-localなので永続化せず、root相対pathへ変換する。
    pub fn session_directory_state(&self) -> (Vec<TreePath>, Vec<TreePath>) {
        self.baseline
            .entries()
            .iter()
            .filter(|entry| entry.kind == EntryKind::Dir)
            .fold((Vec::new(), Vec::new()), |mut state, entry| {
                if self.context.collapsed_dirs.contains(&entry.id) {
                    state.0.push(entry.path.clone());
                } else if !self.baseline.is_unloaded(&entry.path) {
                    state.1.push(entry.path.clone());
                }
                state
            })
    }

    /// sessionから復元したroot相対path集合を現在baselineのEntryIdへ解決する。
    ///
    /// lazy baselineで未ロードのdirectoryは常にcollapsedとし、保存時に存在したが
    /// 現在は消えているpathは無視する。
    pub fn restore_collapsed_paths(&mut self, collapsed: &[TreePath]) {
        let collapsed: HashSet<_> = collapsed.iter().collect();
        self.context.collapsed_dirs = self
            .baseline
            .entries()
            .iter()
            .filter(|entry| {
                entry.kind == EntryKind::Dir
                    && (self.baseline.is_unloaded(&entry.path) || collapsed.contains(&entry.path))
            })
            .map(|entry| entry.id)
            .collect();
    }

    /// sessionのcursor hintを現在の可視行へ解決する。
    pub fn visible_line_for_path(&self, path: &TreePath) -> Option<usize> {
        let id = self.baseline.get_by_path(path)?.id;
        visible_entries(&self.baseline, &self.context)
            .iter()
            .position(|entry| entry.id == id)
    }

    /// 指定IDのエントリを隠している折りたたみ祖先をすべて展開する。
    ///
    /// 展開後はbaselineから全行を再生成し、その行列と1:1対応する0始まりindexを
    /// 返す。dirtyバッファへ全行差し替えを行うと編集を失うため、dirty判定は
    /// [`Self::toggle_collapse`] と同様に呼び出し元のapp層が先に行うこと。
    pub fn reveal_entry(&mut self, id: EntryId) -> RevealResult {
        if !self.is_idle() {
            return RevealResult::Busy;
        }
        let Some(target_path) = self.baseline.get(id).map(|entry| entry.path.clone()) else {
            return RevealResult::NotFound;
        };

        if let Some(line) = visible_entries(&self.baseline, &self.context)
            .iter()
            .position(|entry| entry.id == id)
        {
            return RevealResult::AlreadyVisible { line };
        }

        let collapsed_ancestors = self
            .baseline
            .entries()
            .iter()
            .filter(|entry| {
                entry.kind == EntryKind::Dir
                    && self.context.collapsed_dirs.contains(&entry.id)
                    && entry.path.is_strict_ancestor_of(&target_path)
            })
            .map(|entry| entry.id)
            .collect::<Vec<_>>();
        for ancestor in collapsed_ancestors {
            self.context.collapsed_dirs.remove(&ancestor);
        }
        let visible = visible_entries(&self.baseline, &self.context);
        let Some(line) = visible.iter().position(|entry| entry.id == id) else {
            return RevealResult::NotFound;
        };
        let lines = visible
            .into_iter()
            .map(|entry| entry_to_line(entry, &entry.path))
            .collect();
        RevealResult::Revealed { lines, line }
    }

    /// 現在の表示行から、指定した名前のトップレベルエントリの行indexを探す。
    ///
    /// 親ディレクトリへ移動した直後に、元いた子ディレクトリへカーソルを合わせる用途。
    /// 見つからない場合(隠しファイル設定で非表示等)は`None`。
    pub fn find_top_level_line(&self, name: &std::ffi::OsStr) -> Option<usize> {
        visible_entries(&self.baseline, &self.context)
            .iter()
            .position(|entry| {
                entry.path.depth() == 1
                    && entry
                        .path
                        .name()
                        .is_some_and(|entry_name| std::ffi::OsStr::new(entry_name) == name)
            })
    }

    /// 現在のスキャンオプションを返す。
    ///
    /// 別ルートを先にスキャンしてから [`Self::change_root`] する配線では、この値を
    /// 引き継いで隠しファイル表示設定を維持すること。
    pub fn scan_options(&self) -> ScanOptions {
        self.scan_options
    }

    /// スキャンオプションを差し替える。
    ///
    /// 別ルートを先にスキャンしてから [`Self::change_root_preserving_allocator`] する配線で、
    /// scan時に使った設定を確定後の表示へ引き継ぐために使う(scanと表示のソートがずれると
    /// 再スキャン時に不整合になる)。`show_hidden`/`sort` を含む全項目を上書きする点に注意。
    pub fn set_scan_options(&mut self, scan_options: ScanOptions) {
        self.scan_options = scan_options;
    }

    /// Update scan options and immediately reconcile the current root.
    pub fn reload_scan_options(&mut self, scan_options: ScanOptions) -> anyhow::Result<()> {
        let previous = std::mem::replace(&mut self.scan_options, scan_options);
        self.reconcile_from_fs_preserving_state(None, None)
            .inspect_err(|_| {
                // A failed reload must remain retryable with the same file.
                self.scan_options = previous;
            })
    }

    /// 現在のソート条件を返す。
    ///
    /// `:sort`引数なしの表示で使う。第1要素がソートキー、第2要素が降順フラグである。
    pub fn sort_state(&self) -> (SortKey, bool) {
        (self.scan_options.key, self.scan_options.reverse)
    }

    /// 表示ルート相対のGit状態を、現在表示中のエントリIDへ対応付けて返す。
    ///
    /// 表示中の行に一致するパスはその行へ付ける。未ロード/折りたたみで表示行に
    /// 現れない子孫の状態は、最も近い表示中の祖先ディレクトリへ巻き上げる
    /// (フォルダに変更が含まれることを示す)。同じ祖先へ複数の状態が集まる場合は
    /// [`git_badge_rank`] の高い方を残す。ルート外・対応する表示行がない状態は無視する。
    pub fn map_git_badges(
        &self,
        statuses: &HashMap<PathBuf, GitBadge>,
    ) -> HashMap<EntryId, GitBadge> {
        let mut result: HashMap<EntryId, GitBadge> = HashMap::new();
        for (path, badge) in statuses {
            let Some(tree_path) = tree_path_from_relative(path) else {
                continue;
            };
            let mut candidate = Some(tree_path);
            while let Some(current) = candidate {
                if let Some(entry) = visible_entry_by_path(&self.baseline, &self.context, &current)
                {
                    result
                        .entry(entry.id)
                        .and_modify(|existing| {
                            if git_badge_rank(*badge) > git_badge_rank(*existing) {
                                *existing = *badge;
                            }
                        })
                        .or_insert(*badge);
                    break;
                }
                candidate = current.parent();
            }
        }
        result
    }

    /// 現在表示中の行に対応するエントリの表示用メタデータをIDへ対応付けて返す。
    ///
    /// スキャン由来のメタデータを持たないエントリは含めず、モードラインでは
    /// 情報を表示しない。ここでは実FSへ問い合わせない。
    pub fn visible_file_infos(&self) -> HashMap<EntryId, FileInfo> {
        visible_entries(&self.baseline, &self.context)
            .into_iter()
            .filter_map(|entry| {
                self.baseline.meta(entry.id).map(|meta| {
                    (
                        entry.id,
                        FileInfo {
                            baseline_name: entry.path.name().unwrap_or_default().to_owned(),
                            baseline_is_directory: entry.kind == EntryKind::Dir,
                            size: meta.size,
                            modified: meta
                                .modified
                                .and_then(fyler_fsops::info::format_modified_time),
                            is_placeholder: meta.is_placeholder,
                        },
                    )
                })
            })
            .collect()
    }

    /// 現在折りたたまれているディレクトリのID集合を返す。
    ///
    /// GUIの展開/折りたたみアイコン判定に使う。子を持たない空ディレクトリは
    /// 表示行だけからは展開状態を判別できないため、この正典を渡す必要がある。
    pub fn collapsed_dirs(&self) -> HashSet<EntryId> {
        self.context.collapsed_dirs.clone()
    }

    /// すべてのディレクトリを折りたたみ状態へ初期化する。
    ///
    /// 展開は [`Self::toggle_collapse`] で1階層ずつ行う。baseline自体は全階層を
    /// 保持し、表示行だけから各ディレクトリの子孫を除く。
    pub fn collapse_all_dirs(&mut self) {
        self.context.collapsed_dirs.extend(
            self.baseline
                .entries()
                .iter()
                .filter(|entry| entry.kind == EntryKind::Dir)
                .map(|entry| entry.id),
        );
    }

    /// 指定行のディレクトリについて、折りたたみ状態を切り替える。
    ///
    /// 対象行は埋め込みIDを使って現在のbaselineへ解決する。展開時もbaselineから
    /// 全行を再生成し、別の折りたたみディレクトリの子孫は表示しない。dirty判定は
    /// 呼び出し元のapp層がこのAPIより先に行うこと。
    pub fn toggle_collapse(&mut self, lines: &[EditorLine], line: usize) -> ToggleCollapseResult {
        let Some((_, kind)) = self.resolve_line(lines, line) else {
            return ToggleCollapseResult::NotFound;
        };
        if kind != EntryKind::Dir {
            return ToggleCollapseResult::NotADirectory;
        }
        if !self.is_idle() || self.filtered() {
            return ToggleCollapseResult::Busy;
        }

        let PrefixParse::WithId { id, .. } =
            fyler_core::grammar::split_id_prefix(&lines[line].text)
        else {
            return ToggleCollapseResult::NotFound;
        };
        if self
            .baseline
            .get(id)
            .is_some_and(|entry| self.baseline.is_within_incomplete(&entry.path))
        {
            return ToggleCollapseResult::CannotExpandIncomplete;
        }
        if self.context.collapsed_dirs.contains(&id)
            && let Some(entry) = self.baseline.get(id)
            && self.baseline.is_unloaded(&entry.path)
        {
            return ToggleCollapseResult::NeedsLoad {
                dir: entry.path.clone(),
            };
        }
        if !self.context.collapsed_dirs.remove(&id) {
            self.context.collapsed_dirs.insert(id);
        }

        ToggleCollapseResult::Toggled(self.visible_lines())
    }

    /// z系コマンドによる折りたたみ状態変更を行う。
    ///
    /// 対象行は埋め込みIDを使って現在のbaselineへ解決する。Close系はファイル行や
    /// 既に閉じたディレクトリ行から親の展開中ディレクトリへ遡り、Open系は現在行の
    /// ディレクトリだけを対象にする。dirty判定は呼び出し元のapp層が先に行うこと。
    pub fn fold(&mut self, lines: &[EditorLine], line: usize, op: FoldOp) -> FoldResult {
        let Some(entry) = self.resolve_line_entry(lines, line) else {
            return FoldResult::NotFound;
        };
        if !self.is_idle() || self.filtered() {
            return FoldResult::Busy;
        }

        let before = self.context.collapsed_dirs.clone();
        let expansion_intersects_incomplete = match op {
            FoldOp::Open | FoldOp::Toggle => {
                entry.kind == EntryKind::Dir && self.baseline.is_within_incomplete(&entry.path)
            }
            FoldOp::OpenRecursive => {
                entry.kind == EntryKind::Dir
                    && self.baseline.subtree_intersects_incomplete(&entry.path)
            }
            FoldOp::OpenAll => !self.baseline.incomplete_dirs().is_empty(),
            FoldOp::Close | FoldOp::CloseRecursive | FoldOp::CloseAll => false,
        };
        if expansion_intersects_incomplete {
            return FoldResult::CannotExpandIncomplete;
        }
        let unloaded = match op {
            FoldOp::Open | FoldOp::Toggle
                if entry.kind == EntryKind::Dir
                    && self.context.collapsed_dirs.contains(&entry.id)
                    && self.baseline.is_unloaded(&entry.path) =>
            {
                return FoldResult::NeedsLoad {
                    dir: entry.path.clone(),
                };
            }
            FoldOp::OpenRecursive if entry.kind == EntryKind::Dir => {
                unloaded_roots_within(&self.baseline, &entry.path)
            }
            FoldOp::OpenAll => self.baseline.unloaded_dirs().iter().cloned().collect(),
            _ => Vec::new(),
        };
        if !unloaded.is_empty() {
            return FoldResult::NeedsLoadRecursive { dirs: unloaded };
        }
        let cursor_id = match op {
            FoldOp::Close => {
                let Some(target) = self.close_target_for_entry(&entry) else {
                    return FoldResult::NoOp;
                };
                self.context.collapsed_dirs.insert(target.id);
                target.id
            }
            FoldOp::Open => {
                if entry.kind != EntryKind::Dir {
                    return FoldResult::NoOp;
                }
                self.context.collapsed_dirs.remove(&entry.id);
                entry.id
            }
            FoldOp::Toggle => {
                if entry.kind == EntryKind::Dir {
                    if !self.context.collapsed_dirs.remove(&entry.id) {
                        self.context.collapsed_dirs.insert(entry.id);
                    }
                    entry.id
                } else {
                    let Some(target) = self.close_target_for_entry(&entry) else {
                        return FoldResult::NoOp;
                    };
                    self.context.collapsed_dirs.insert(target.id);
                    target.id
                }
            }
            FoldOp::CloseRecursive => {
                let Some(target) = self.close_target_for_entry(&entry) else {
                    return FoldResult::NoOp;
                };
                self.collapse_dir_recursive(&target.path);
                target.id
            }
            FoldOp::OpenRecursive => {
                if entry.kind != EntryKind::Dir {
                    return FoldResult::NoOp;
                }
                self.expand_dir_recursive(&entry.path);
                entry.id
            }
            FoldOp::CloseAll => {
                self.collapse_all_dirs();
                top_level_ancestor_entry(&self.baseline, &entry)
                    .map(|entry| entry.id)
                    .unwrap_or(entry.id)
            }
            FoldOp::OpenAll => {
                self.context.collapsed_dirs.clear();
                entry.id
            }
        };

        if self.context.collapsed_dirs == before {
            return FoldResult::NoOp;
        }

        FoldResult::Applied {
            lines: self.visible_lines(),
            cursor_line: visible_position_by_id(&self.baseline, &self.context, cursor_id),
        }
    }

    /// バッファの`line`に埋め込まれたIDを現在のbaselineへ解決し、`id`込みの
    /// エントリを返す。[`resolve_line`](Self::resolve_line)と異なりIDも必要な
    /// 呼び出し元(dir sizeのcursor行解決等)向け。
    pub(super) fn icon_path(&self, id: EntryId) -> Option<PathBuf> {
        if self.is_offline() {
            return None;
        }
        self.baseline
            .get(id)
            .map(|entry| entry.path.to_fs_path(&self.root))
    }

    pub fn resolve_line_entry(&self, lines: &[EditorLine], line: usize) -> Option<BaselineEntry> {
        let editor_line = lines.get(line)?;
        let PrefixParse::WithId { id, .. } =
            fyler_core::grammar::split_id_prefix(&editor_line.text)
        else {
            return None;
        };
        self.baseline.get(id).cloned()
    }

    /// 非同期loaderが返した同一rootのbaselineを、現在の折りたたみ状態を保って受領する。
    pub fn replace_baseline_after_load(&mut self, baseline: BaselineTree) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.filtered(),
            "Clear :Filter before loading another level"
        );
        if !self.is_idle() {
            anyhow::bail!("Cannot install a loaded directory while saving");
        }
        if baseline.root != self.root {
            anyhow::bail!(
                "Root does not match loaded baseline: root={}, baseline={}",
                self.root.display(),
                baseline.root.display()
            );
        }
        let context = carry_collapsed_dirs(&self.context, &self.baseline, &baseline);
        self.baseline = baseline;
        self.context = context;
        Ok(())
    }

    fn close_target_for_entry(&self, entry: &BaselineEntry) -> Option<BaselineEntry> {
        if entry.kind == EntryKind::Dir && !self.context.collapsed_dirs.contains(&entry.id) {
            return Some(entry.clone());
        }

        let mut parent = entry.path.parent();
        while let Some(path) = parent {
            if let Some(candidate) = entry_by_path(&self.baseline, &path)
                && candidate.kind == EntryKind::Dir
                && !self.context.collapsed_dirs.contains(&candidate.id)
            {
                return Some(candidate.clone());
            }
            parent = path.parent();
        }

        None
    }

    fn collapse_dir_recursive(&mut self, path: &TreePath) {
        let ids = self
            .baseline
            .entries()
            .iter()
            .filter(|entry| {
                entry.kind == EntryKind::Dir
                    && (&entry.path == path || path.is_strict_ancestor_of(&entry.path))
            })
            .map(|entry| entry.id)
            .collect::<Vec<_>>();
        self.context.collapsed_dirs.extend(ids);
    }

    fn expand_dir_recursive(&mut self, path: &TreePath) {
        let ids = self
            .baseline
            .entries()
            .iter()
            .filter(|entry| {
                entry.kind == EntryKind::Dir
                    && (&entry.path == path || path.is_strict_ancestor_of(&entry.path))
            })
            .map(|entry| entry.id)
            .collect::<HashSet<_>>();
        self.context.collapsed_dirs.retain(|id| !ids.contains(id));
    }

    /// 隠しファイル表示を切り替えて現在のルートを再スキャンする。
    ///
    /// 保存状態機械が`Idle`のときだけ実行し、同じパスのIDと新baselineにも実在する
    /// 折りたたみIDを維持する。戻り値はバッファへ設定すべき全行である。
    pub fn toggle_hidden(&mut self) -> anyhow::Result<Vec<EditorLine>> {
        if self.is_offline() {
            anyhow::bail!("Cannot change hidden-file visibility while the folder is offline");
        }
        if !self.is_idle() {
            anyhow::bail!("Cannot change hidden-file visibility while saving");
        }

        let options = ScanOptions {
            show_hidden: !self.scan_options.show_hidden,
            ..self.scan_options
        };
        let mut ids = self
            .ids
            .lock()
            .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
        let baseline_result = fyler_fsops::scan::rescan_preserving_ids_with(
            &self.root,
            &mut ids,
            &self.baseline,
            &options,
        )
        .context("Failed to rescan file system after toggling hidden files");
        drop(ids);
        let baseline = match baseline_result {
            Ok(baseline) => baseline,
            Err(error) => {
                let _ = self.enter_offline(error.to_string());
                return Err(error);
            }
        };
        let context = carry_collapsed_dirs(&self.context, &self.baseline, &baseline);
        let lines = baseline_to_lines(&baseline, &context);

        self.baseline = baseline;
        self.context = context;
        self.scan_options = options;
        Ok(lines)
    }

    /// ソート条件を変更して現在のルートを再スキャンする。
    ///
    /// 保存状態機械が`Idle`のときだけ実行し、IDと折りたたみ状態を維持する。
    /// 戻り値はバッファへ設定すべき全行である。
    pub fn change_sort(&mut self, key: SortKey, reverse: bool) -> anyhow::Result<Vec<EditorLine>> {
        if self.is_offline() {
            anyhow::bail!("Cannot change sorting while the folder is offline");
        }
        if !self.is_idle() {
            anyhow::bail!("Cannot change sorting while saving");
        }

        let options = ScanOptions {
            key,
            reverse,
            ..self.scan_options
        };
        if options == self.scan_options {
            return Ok(self.visible_lines());
        }

        let mut ids = self
            .ids
            .lock()
            .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
        let baseline_result = fyler_fsops::scan::rescan_preserving_ids_with(
            &self.root,
            &mut ids,
            &self.baseline,
            &options,
        )
        .context("Failed to rescan file system after changing sorting");
        drop(ids);
        let baseline = match baseline_result {
            Ok(baseline) => baseline,
            Err(error) => {
                let _ = self.enter_offline(error.to_string());
                return Err(error);
            }
        };
        let context = carry_collapsed_dirs(&self.context, &self.baseline, &baseline);
        let lines = baseline_to_lines(&baseline, &context);

        self.baseline = baseline;
        self.context = context;
        self.scan_options = options;
        Ok(lines)
    }

    /// 共有ID採番器を維持したまま表示ルートとbaselineを差し替える。
    ///
    /// 保存状態機械が`Idle`のときだけ成功する。成功時はルート固有の編集文脈も
    /// リセットする。`baseline.root`が`root`と一致しない入力は拒否し、既存状態を
    /// 変更しない。
    pub fn change_root_preserving_allocator(
        &mut self,
        root: PathBuf,
        baseline: BaselineTree,
    ) -> anyhow::Result<()> {
        if !self.is_idle() {
            anyhow::bail!("Cannot change root while saving");
        }
        if baseline.root != root {
            anyhow::bail!(
                "Root does not match baseline root: root={}, baseline={}",
                root.display(),
                baseline.root.display()
            );
        }
        let was_offline = self.is_offline();
        self.root_identity = super::save_recovery::capture_root(&root).ok();
        #[cfg(windows)]
        {
            self.volume = fyler_fsops::drives::VolumeLocation::capture(&root).ok();
        }
        self.indexed_edit = None;
        self.undo_draft = None;
        self.root = root;
        self.baseline = baseline;
        self.pending_cursor = None;
        self.retained_overwrites.clear();
        self.context = context_with_unloaded_dirs(EditContext::default(), &self.baseline);
        self.offline = None;
        self.reported_incomplete.clear();
        if was_offline && let Err(error) = self.engine.send(EditorCommand::SetModifiable(true)) {
            eprintln!("Failed to restore buffer modifiable setting after root change: {error:#}");
        }
        Ok(())
    }

    #[cfg(any(windows, test))]
    pub(super) fn bind_indexed_edit(
        &mut self,
        name: &std::ffi::OsStr,
        item: FileIdentity,
        parent: FileIdentity,
    ) -> anyhow::Result<()> {
        let name = name.to_str().context("The selected name is not Unicode")?;
        anyhow::ensure!(
            fyler_fsops::index_io::safe_relative(name) && !name.contains('/'),
            "Expected one checked source row"
        );
        let path = TreePath::from_components([name]);
        self.indexed_edit = Some((path, item, parent));
        Ok(())
    }

    pub fn on_commit(&mut self, changedtick: u64, lines: &[EditorLine]) -> SaveFlowResult {
        if self.is_offline() {
            return SaveFlowResult::OfflineRejected(
                "The folder is offline or unreachable. Reconnect and it will refresh automatically."
                    .to_owned(),
            );
        }
        if self.is_idle()
            && let Err(error) = self.verify_root_identity()
        {
            return self.enter_offline(error.to_string());
        }
        if self.undo_draft.is_some() && self.is_idle() {
            let draft = self.undo_draft.as_ref().expect("checked draft");
            if undo_draft::same_lines(lines, &draft.clean)
                || undo_draft::same_lines(lines, &self.visible_lines())
            {
                // Clear native redo history as well: the synthetic inverse must
                // never be replayed into the ordinary create/delete planner.
                if let Err(error) = self.engine.send(EditorCommand::SetLines {
                    lines: self.visible_lines(),
                    cursor_line: Some(self.engine.snapshot().cursor.line),
                }) {
                    return SaveFlowResult::ExternalChangeFailed(error.to_string());
                }
                self.undo_draft = None;
                return SaveFlowResult::NoChanges;
            }
            if !undo_draft::same_lines(lines, &draft.edited) || self.root != draft.transaction.root
            {
                return SaveFlowResult::ExternalChangeNotified(
                    "Save the exact undo draft first, or use u to return to the original listing and :w to discard it.".into());
            }
            let transaction = draft.transaction.clone();
            return self.request_undo(transaction);
        }
        let effects = self.apply_event(SaveEvent::CommitRequested { changedtick });
        if !effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::RunPipeline))
        {
            return SaveFlowResult::Ignored;
        }

        let parsed = fyler_pipeline::parse::parse(lines);
        let desired = match fyler_pipeline::parse::to_desired_tree(&parsed) {
            Ok(desired) => desired,
            Err(errors) => return self.validation_failed(errors),
        };

        if self.filtered()
            && let Some(row) = desired.entries.iter().find(|row| self.outside_filter(row))
        {
            return self.validation_failed(vec![ValidateError::OutsideEditableProjection {
                path: row.path.clone(),
            }]);
        }
        let plan = match retry::build_plan(
            &self.root,
            &self.baseline,
            &self.context,
            &desired,
            &self.retained_overwrites,
        ) {
            Ok(plan) => plan,
            Err(errors) => return self.validation_failed(errors),
        };
        let conflicts = fyler_fsops::preflight::scan_plan_conflicts(&self.root, &plan);
        if self.filtered() && !conflicts.overwritable.is_empty() {
            return self.validation_failed(
                conflicts
                    .overwritable
                    .into_iter()
                    .map(|path| ValidateError::DuplicateName { path })
                    .collect(),
            );
        }
        if !conflicts.blocked.is_empty() {
            return self.validation_failed(
                conflicts
                    .blocked
                    .into_iter()
                    .map(|path| ValidateError::TargetOccupiedByDirectory { path })
                    .collect(),
            );
        }
        let overwrites = conflicts.overwritable;
        self.pending_overwrites = overwrites.iter().cloned().collect();
        self.pending_approval = Approval::capture(&self.root, &plan, &self.pending_overwrites);
        if let Some((path, item, parent)) = &self.indexed_edit
            && plan.ops.iter().any(|op| match op {
                fyler_core::plan::FsOperation::Move { from, .. }
                | fyler_core::plan::FsOperation::Copy { from, .. } => from == path,
                fyler_core::plan::FsOperation::Delete { path: deleted, .. } => deleted == path,
                _ => false,
            })
            && !self.pending_approval.matches_indexed(path, item, parent)
        {
            return self.validation_failed(vec![ValidateError::IndexedSourceChanged {
                path: path.clone(),
            }]);
        }
        self.pending_edits = retry::PendingEdits::capture(
            &self.root,
            &self.baseline,
            &plan,
            &self.pending_overwrites,
        );
        let display_plan = plan.clone();
        let warnings = plan_warnings(
            &self.root,
            &self.baseline,
            &display_plan,
            &overwrites,
            fyler_fsops::onedrive::is_cloud_placeholder,
        );
        let effects = self.apply_event(SaveEvent::PlanReady { plan });
        if effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::ShowConfirmDialog))
        {
            SaveFlowResult::ShowPlan {
                plan: display_plan,
                warnings,
                overwrites,
            }
        } else {
            self.retained_overwrites.clear();
            SaveFlowResult::NoChanges
        }
    }

    pub(super) fn prepare_undo_draft(
        &self,
        transaction: &UndoTransaction,
    ) -> anyhow::Result<undo_draft::Draft> {
        anyhow::ensure!(
            self.is_idle() && !self.is_offline(),
            "Finish the current operation first"
        );
        self.verify_root_identity()?;
        undo_draft::Draft::build(self, transaction)
    }

    /// Keep the receipt only if the editor accepted staging (or if the result
    /// was uncertain, in which case normal save must remain blocked).
    pub(super) fn install_undo_draft(
        &mut self,
        draft: undo_draft::Draft,
        changedtick: u64,
        stage: impl FnOnce(u64, Vec<EditorLine>, Vec<EditorLine>) -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        match stage(changedtick, draft.clean.clone(), draft.edited.clone()) {
            Ok(true) => {
                self.undo_draft = Some(draft);
                Ok(())
            }
            Ok(false) => anyhow::bail!("Buffer changed; Undo was not staged."),
            Err(error) => {
                // An RPC timeout does not establish whether set_lines executed.
                // Fail closed instead of passing synthetic rows to generic save.
                self.undo_draft = Some(draft);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    fn stage_undo(
        &mut self,
        transaction: &UndoTransaction,
        changedtick: u64,
    ) -> anyhow::Result<()> {
        let draft = self.prepare_undo_draft(transaction)?;
        let engine = self.engine.clone();
        self.install_undo_draft(draft, changedtick, |changedtick, expected, edited| {
            engine.send(EditorCommand::StageUndo {
                changedtick,
                expected,
                edited,
            })?;
            Ok(true)
        })
    }

    pub fn has_undo_draft(&self) -> bool {
        self.undo_draft.is_some()
    }

    /// `:FylerUndo` 起点。Idle以外やdirty状態は呼び出し元でゲートするが、
    /// 防御としてIdle以外では状態を変更しない。
    ///
    /// `preflight_undo`で現在の実FSに対するundo可否を検査し、実行可能なstepが
    /// 1つも残っていない場合は状態機械へ入らず理由だけを返す。
    pub fn request_undo(&mut self, transaction: UndoTransaction) -> SaveFlowResult {
        if self.is_offline() {
            return SaveFlowResult::OfflineRejected(
                "Cannot undo while the folder is offline or unreachable".to_owned(),
            );
        }
        if !matches!(self.state, SaveState::Idle) {
            return SaveFlowResult::Ignored;
        }

        let statuses = fyler_fsops::preflight_undo(&transaction);
        if self.undo_draft.is_some()
            && !statuses
                .iter()
                .all(|status| matches!(status, UndoStepStatus::Ready))
        {
            return SaveFlowResult::ExternalChangeNotified(
                "Undo draft is no longer valid. Return to the original listing with u and :w, then request undo again.".into());
        }
        if !statuses
            .iter()
            .any(|status| matches!(status, UndoStepStatus::Ready))
        {
            let mut reasons = statuses
                .into_iter()
                .filter_map(|status| match status {
                    UndoStepStatus::Ready => None,
                    UndoStepStatus::Rejected { reason } => Some(reason),
                })
                .collect::<Vec<_>>();
            if reasons.is_empty() {
                reasons.push("No operations are available to undo".to_owned());
            }
            return SaveFlowResult::UndoNothingLeft { reasons };
        }

        let effects = self.apply_event(SaveEvent::UndoRequested {
            transaction: transaction.clone(),
        });
        if effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::ShowUndoConfirmDialog))
        {
            SaveFlowResult::ShowUndoPlan {
                transaction,
                statuses,
            }
        } else {
            SaveFlowResult::Ignored
        }
    }

    pub fn on_choice(&mut self, choice: ConfirmChoice) -> SaveFlowResult {
        if matches!(
            self.state,
            SaveState::Applying { .. } | SaveState::ApplyingUndo { .. }
        ) {
            if matches!(choice, ConfirmChoice::Cancel)
                && let Some(cancel) = &self.apply_cancel
            {
                cancel.store(true, Ordering::Relaxed);
                return SaveFlowResult::ApplyCancelRequested;
            }
            return SaveFlowResult::Ignored;
        }

        if matches!(self.state, SaveState::AwaitingUndoConfirmation { .. }) {
            return match choice {
                ConfirmChoice::Cancel => {
                    let transaction = match &self.state {
                        SaveState::AwaitingUndoConfirmation { transaction } => transaction.clone(),
                        _ => return SaveFlowResult::Ignored,
                    };
                    self.apply_event(SaveEvent::Cancelled);
                    SaveFlowResult::UndoCancelled { transaction }
                }
                ConfirmChoice::Approve => self.approve_and_undo(),
            };
        }

        if !matches!(self.state, SaveState::AwaitingConfirmation { .. }) {
            return SaveFlowResult::Ignored;
        }

        match choice {
            ConfirmChoice::Cancel => {
                self.apply_event(SaveEvent::Cancelled);
                self.pending_overwrites.clear();
                self.pending_approval = Approval::default();
                SaveFlowResult::Cancelled
            }
            ConfirmChoice::Approve => self.approve_and_apply(),
        }
    }

    /// workerスレッドでのapply完了を状態機械へ反映し、必要ならreconcileする。
    ///
    /// `Applying`状態以外で呼ばれた場合は状態を変更せず
    /// [`SaveFlowResult::Ignored`]を返す。
    #[cfg(test)]
    pub fn on_apply_finished(&mut self, report: CommitReport) -> SaveFlowResult {
        self.on_apply_finished_with_receipts(report, &[])
    }

    pub(crate) fn on_apply_finished_with_receipts(
        &mut self,
        report: CommitReport,
        receipts: &[UndoStep],
    ) -> SaveFlowResult {
        if !matches!(self.state, SaveState::Applying { .. }) {
            return SaveFlowResult::Ignored;
        }

        if let Some((path, ..)) = &self.indexed_edit
            && report.results.iter().any(|result| {
                matches!(result.outcome, OpOutcome::Success)
                    && match &result.op {
                        fyler_core::plan::FsOperation::Move { from, .. } => from == path,
                        fyler_core::plan::FsOperation::Delete { path: deleted, .. } => {
                            deleted == path
                        }
                        _ => false,
                    }
            })
        {
            self.indexed_edit = None;
        }

        let effects = self.apply_event(SaveEvent::ApplyFinished {
            report: report.clone(),
        });
        debug_assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, SaveEffect::ShowCommitReport(_)))
        );

        let result = if effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::ReconcileFromFs))
        {
            let moved_cursor = self.successful_move_target(&report);
            match self
                .reconcile_from_fs_with_target(moved_cursor.as_ref(), Some((&report, receipts)))
            {
                Ok(()) => SaveFlowResult::ShowReport(report),
                Err(error) => SaveFlowResult::ReconcileFailed {
                    report,
                    error: error.to_string(),
                },
            }
        } else {
            SaveFlowResult::ShowReport(report)
        };

        self.apply_cancel = None;
        self.pending_overwrites.clear();
        self.pending_edits = retry::PendingEdits::default();
        result
    }

    /// undo worker完了を状態機械へ反映し、成功があれば実FSから再同期する。
    ///
    /// `ApplyingUndo`状態以外で呼ばれた場合は状態を変更せず
    /// [`SaveFlowResult::Ignored`]を返す。
    pub fn on_undo_finished(&mut self, report: CommitReport<UndoStep>) -> SaveFlowResult {
        if !matches!(self.state, SaveState::ApplyingUndo { .. }) {
            return SaveFlowResult::Ignored;
        }

        let effects = self.apply_event(SaveEvent::UndoApplyFinished {
            report: report.clone(),
        });
        debug_assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, SaveEffect::ShowUndoReport(_)))
        );

        let undo_target = self.successful_undo_target(&report);
        if effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::ReconcileFromFs))
            && let Err(error) = self.reconcile_from_fs_with_target(undo_target.as_ref(), None)
        {
            self.apply_cancel = None;
            return SaveFlowResult::UndoReconcileFailed {
                report,
                error: error.to_string(),
            };
        }

        if self.undo_draft.is_some() && matches!(self.state, SaveState::Idle) {
            // All rejected/failed: discard the staged listing; durable recovery
            // is still governed by the journal result.
            if let Err(error) = self.engine.send(EditorCommand::SetLines {
                lines: self.visible_lines(),
                cursor_line: None,
            }) {
                self.apply_cancel = None;
                return SaveFlowResult::UndoReconcileFailed {
                    report,
                    error: error.to_string(),
                };
            }
            self.undo_draft = None;
        }
        self.apply_cancel = None;
        SaveFlowResult::ShowUndoReport(report)
    }

    pub fn on_external_change(&mut self, changed_paths: &BTreeSet<PathBuf>) -> SaveFlowResult {
        if self.is_offline() {
            return SaveFlowResult::Ignored;
        }
        if let Err(error) = self.verify_root_identity() {
            return self.enter_offline(error.to_string());
        }
        let mut ids = match self.ids.lock() {
            Ok(ids) => ids,
            Err(_) => {
                return SaveFlowResult::ExternalChangeFailed(
                    "ID allocator lock is poisoned".to_owned(),
                );
            }
        };
        let baseline_result = fyler_fsops::scan::rescan_changed_preserving_ids_with(
            &self.root,
            &mut ids,
            &self.baseline,
            changed_paths,
            &self.scan_options,
        )
        .context("Failed to rescan file system after external change");
        drop(ids);
        let baseline = match baseline_result {
            Ok(baseline) => baseline,
            Err(error) => return self.enter_offline(error.to_string()),
        };

        if let Err(error) = self.verify_root_identity() {
            return self.enter_offline(error.to_string());
        }
        if baseline == self.baseline {
            // 構造とIDが同一なら表示中planの前提は変わらない。メタデータだけは
            // 最新スキャン結果へ差し替え、サイズ・更新日時の表示を鮮度維持する。
            self.baseline = baseline;
            return SaveFlowResult::NoChanges;
        }

        // 確認ダイアログ表示中の外部変更は、表示中のplanを陳腐化させる。
        // 承認済みとして実行すると古いbaseline前提の操作が実FSへ流れるため、
        // ここでキャンセル扱いにしてダイアログを閉じ、ユーザーへ通知する。
        if let SaveState::AwaitingUndoConfirmation { transaction } = &self.state {
            let transaction = transaction.clone();
            self.apply_event(SaveEvent::Cancelled);
            return SaveFlowResult::UndoInvalidated {
                transaction,
                message:
                    "Undo was cancelled because files changed externally. Review the changes before saving again."
                        .to_owned(),
            };
        }

        if matches!(self.state, SaveState::AwaitingConfirmation { .. }) {
            self.apply_event(SaveEvent::Cancelled);
            self.pending_overwrites.clear();
            self.pending_approval = Approval::default();
            return SaveFlowResult::PlanInvalidated(
                "Save was cancelled because files changed externally. Review the changes and run :w again."
                    .to_owned(),
            );
        }

        let snapshot = self.engine.snapshot();
        if snapshot.dirty {
            return SaveFlowResult::ExternalChangeNotified(
                "Files changed externally. The view was not updated because you are editing."
                    .to_owned(),
            );
        }

        let (selected_id, snapshot_line) = self.snapshot_selection(&snapshot);
        if selected_id.is_some()
            || self
                .pending_cursor
                .as_ref()
                .is_some_and(|(_, _, revision)| snapshot.revision > *revision)
        {
            self.pending_cursor = None;
        }
        let pending = if selected_id.is_none() {
            self.pending_cursor.clone()
        } else {
            None
        };
        let cursor_target = pending.as_ref().map(|(path, _, _)| path);
        let fallback_line = pending.as_ref().map_or(snapshot_line, |(_, line, _)| *line);
        let context = carry_collapsed_dirs(&self.context, &self.baseline, &baseline);
        let cursor_line = self.cursor_line_for(
            &baseline,
            &context,
            cursor_target,
            selected_id,
            fallback_line,
        );
        let lines = baseline_to_lines(&baseline, &context);
        if let Err(error) = self
            .engine
            .send(EditorCommand::SetLines { lines, cursor_line })
            .context("Failed to send buffer lines to the engine after external change")
        {
            return SaveFlowResult::ExternalChangeFailed(error.to_string());
        }
        self.remember_pending_cursor(&baseline, &context, cursor_line, snapshot.revision);
        self.undo_draft = None;
        self.baseline = baseline;
        self.context = context;
        SaveFlowResult::ExternalChanged
    }

    pub(super) fn offline_scan(&self) -> OfflineScan {
        OfflineScan {
            root: self.root.clone(),
            identity: self.root_identity.clone(),
            #[cfg(windows)]
            volume: self.volume.clone(),
            baseline: self.baseline.clone(),
            options: self.scan_options,
            ids: Arc::clone(&self.ids),
        }
    }

    #[cfg(test)]
    fn retry_offline(&mut self) -> SaveFlowResult {
        self.finish_offline_scan(self.offline_scan().run(false))
    }

    pub(super) fn finish_initial_retry(
        &mut self,
        result: anyhow::Result<BaselineTree>,
        identity: FileIdentity,
        hint: &super::session::SessionPane,
    ) -> SaveFlowResult {
        if !self.is_offline()
            || !self.is_idle()
            || self.root != hint.root
            || self.engine.snapshot().dirty
        {
            return SaveFlowResult::Ignored;
        }
        let baseline = match result.and_then(|baseline| {
            anyhow::ensure!(baseline.root == self.root, "Unexpected retry location");
            verify_root_identity(&self.root, Some(&identity))?;
            Ok(baseline)
        }) {
            Ok(tree) => tree,
            Err(error) => return SaveFlowResult::OfflineRejected(error.to_string()),
        };
        let mut context = context_with_unloaded_dirs(EditContext::default(), &baseline);
        for path in &hint.collapsed {
            if let Some(entry) = baseline.get_by_path(path)
                && entry.kind == EntryKind::Dir
            {
                context.collapsed_dirs.insert(entry.id);
            }
        }
        let cursor_line = hint.cursor.as_ref().and_then(|path| {
            visible_entries(&baseline, &context)
                .iter()
                .position(|entry| entry.path == *path)
        });
        if let Err(error) = self.engine.send(EditorCommand::SetLines {
            lines: baseline_to_lines(&baseline, &context),
            cursor_line,
        }) {
            return SaveFlowResult::ExternalChangeFailed(error.to_string());
        }
        self.root_identity = Some(identity);
        #[cfg(windows)]
        {
            self.volume = fyler_fsops::drives::VolumeLocation::capture(&self.root).ok();
        }
        self.context = context;
        self.baseline = baseline;
        self.offline = None;
        SaveFlowResult::Reconnected(format!("Opened: {}", self.root.display()))
    }

    pub(super) fn finish_offline_scan(
        &mut self,
        result: anyhow::Result<BaselineTree>,
    ) -> SaveFlowResult {
        if !self.is_offline() || !self.is_idle() {
            return SaveFlowResult::Ignored;
        }
        let baseline = match result {
            Ok(baseline) => baseline,
            Err(error) => {
                let reason = format!("{error:#}");
                #[cfg(windows)]
                if self.offline.as_deref() != Some(&reason)
                    && fyler_fsops::network::requires_credentials(&error)
                {
                    self.offline = Some(reason.clone());
                    return SaveFlowResult::OfflineRejected(reason);
                }
                self.offline = Some(reason);
                return SaveFlowResult::Ignored;
            }
        };
        self.install_rescan(baseline, true)
    }

    pub(super) fn mark_transfer_rescan_started(&mut self) {
        debug_assert!(self.is_idle());
        self.transfer_rescan_pending = true;
        if let Err(error) = self.engine.send(EditorCommand::SetModifiable(false)) {
            eprintln!("Failed to freeze the transferred buffer: {error:#}");
        }
    }

    pub(super) fn finish_transfer_rescan(
        &mut self,
        result: anyhow::Result<BaselineTree>,
    ) -> SaveFlowResult {
        self.transfer_rescan_pending = false;
        match result {
            Ok(baseline) => {
                let was_offline = self.is_offline();
                let result = self.install_rescan(baseline, was_offline);
                if let SaveFlowResult::ExternalChangeFailed(reason) = result {
                    return self.enter_offline(reason);
                }
                result
            }
            Err(error) => self.enter_offline(format!("{error:#}")),
        }
    }

    fn install_rescan(&mut self, baseline: BaselineTree, reconnected: bool) -> SaveFlowResult {
        let snapshot = self.engine.snapshot();
        if self.filtered() && snapshot.dirty {
            return SaveFlowResult::ExternalChangeNotified(
                "Folder changed. Filtered edits retained; review the changes before refreshing."
                    .into(),
            );
        }
        let (selected_id, snapshot_line) = self.snapshot_selection(&snapshot);
        if selected_id.is_some()
            || self
                .pending_cursor
                .as_ref()
                .is_some_and(|(_, _, revision)| snapshot.revision > *revision)
        {
            self.pending_cursor = None;
        }
        let pending = if selected_id.is_none() {
            self.pending_cursor.clone()
        } else {
            None
        };
        let cursor_target = pending.as_ref().map(|(path, _, _)| path);
        let fallback_line = pending.as_ref().map_or(snapshot_line, |(_, line, _)| *line);
        let context = carry_collapsed_dirs(&self.context, &self.baseline, &baseline);
        if !snapshot.dirty {
            let cursor_line = self.cursor_line_for(
                &baseline,
                &context,
                cursor_target,
                selected_id,
                fallback_line,
            );
            if let Err(error) = self.engine.send(EditorCommand::SetLines {
                lines: baseline_to_lines(&baseline, &context),
                cursor_line,
            }) {
                return SaveFlowResult::ExternalChangeFailed(error.to_string());
            }
            self.remember_pending_cursor(&baseline, &context, cursor_line, snapshot.revision);
            self.undo_draft = None;
        }
        self.root = baseline.root.clone();
        self.baseline = baseline;
        self.context = context;
        self.offline = None;
        if let Err(error) = self.engine.send(EditorCommand::SetModifiable(true)) {
            eprintln!("Failed to restore buffer modifiable setting after reconnect: {error:#}");
        }
        if reconnected {
            SaveFlowResult::Reconnected(format!("Reconnected: {}", self.root.display()))
        } else {
            SaveFlowResult::ExternalChanged
        }
    }

    #[cfg(test)]
    fn state(&self) -> &SaveState {
        &self.state
    }

    fn validation_failed(&mut self, errors: Vec<ValidateError>) -> SaveFlowResult {
        let effects = self.apply_event(SaveEvent::ValidationFailed { errors });
        effects
            .into_iter()
            .find_map(|effect| match effect {
                SaveEffect::ShowValidationErrors(errors) => {
                    Some(SaveFlowResult::ShowValidationErrors(errors))
                }
                _ => None,
            })
            .unwrap_or(SaveFlowResult::Ignored)
    }

    fn approve_and_apply(&mut self) -> SaveFlowResult {
        let effects = self.apply_event(SaveEvent::Approved);
        if !effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::ExecutePlan))
        {
            return SaveFlowResult::Ignored;
        }

        let plan = match &self.state {
            SaveState::Applying { plan, .. } => plan.clone(),
            _ => return SaveFlowResult::Ignored,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.apply_cancel = Some(Arc::clone(&cancel));
        SaveFlowResult::StartApply {
            plan,
            overwrites: self.pending_overwrites.clone(),
            approval: std::mem::take(&mut self.pending_approval),
            cancel,
        }
    }

    fn approve_and_undo(&mut self) -> SaveFlowResult {
        let effects = self.apply_event(SaveEvent::Approved);
        if !effects
            .iter()
            .any(|effect| matches!(effect, SaveEffect::ExecuteUndo))
        {
            return SaveFlowResult::Ignored;
        }

        let transaction = match &self.state {
            SaveState::ApplyingUndo { transaction } => transaction.clone(),
            _ => return SaveFlowResult::Ignored,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.apply_cancel = Some(Arc::clone(&cancel));
        SaveFlowResult::StartUndo {
            transaction,
            cancel,
        }
    }

    fn reconcile_from_fs_with_target(
        &mut self,
        target: Option<&TreePath>,
        apply: Option<(&CommitReport, &[UndoStep])>,
    ) -> anyhow::Result<()> {
        let result = self.reconcile_from_fs_preserving_state(target, apply);
        let effects = self.apply_event(SaveEvent::ReconcileFinished);
        debug_assert!(matches!(self.state, SaveState::Idle));
        debug_assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, SaveEffect::SetModifiable(true)))
        );
        if result.is_err()
            && self.is_offline()
            && let Err(error) = self.engine.send(EditorCommand::SetModifiable(false))
        {
            eprintln!("Failed to keep offline buffer read-only: {error:#}");
        }
        result
    }

    /// pane間transfer完了後に、保存状態機械を変更せず実FSから再同期する。
    pub fn reconcile_after_transfer(&mut self) -> anyhow::Result<()> {
        debug_assert!(self.is_idle());
        self.reconcile_from_fs_preserving_state(None, None)
    }

    /// `:refresh`(manual refresh)向けに、rootを再スキャンして表示を更新する。
    ///
    /// 呼び出し元app層は、クリーン(dirtyでない)かつIdle・オフラインでないことを
    /// 事前に保証すること(refresh gateの契約。[`refresh_gate`](super::pane_runtime)相当)。
    /// 折りたたみ状態は既存のID保持機構(`carry_collapsed_dirs`)で維持し、カーソルは
    /// `cursor_hint`のpathを新baselineへ解決できた場合のみ復元する。再スキャンが
    /// 失敗した場合は既存のreconcile失敗時と同じ経路でofflineへ遷移する。
    pub fn refresh(&mut self, cursor_hint: Option<&TreePath>) -> anyhow::Result<()> {
        debug_assert!(self.is_idle());
        debug_assert!(!self.is_offline());
        if let Err(error) = self.verify_root_identity() {
            let _ = self.enter_offline(error.to_string());
            return Err(error);
        }
        self.reconcile_from_fs_preserving_state(cursor_hint, None)
    }

    pub(super) fn bound_root_identity(&self) -> Option<FileIdentity> {
        self.root_identity.clone()
    }
    pub(super) fn verify_root_identity(&self) -> anyhow::Result<()> {
        verify_root_identity(&self.root, self.root_identity.as_ref())
    }

    fn reconcile_from_fs_preserving_state(
        &mut self,
        cursor_hint: Option<&TreePath>,
        apply: Option<(&CommitReport, &[UndoStep])>,
    ) -> anyhow::Result<()> {
        let creation_retry =
            apply.map_or_else(retry::CreationRetry::default, |(report, receipts)| {
                self.pending_edits
                    .retry_creations(&self.root, report, receipts)
            });
        let moved_retry_dirs = apply.map_or_else(Default::default, |(report, receipts)| {
            self.pending_edits
                .moved_retry_directories(&self.root, report, receipts)
        });
        let mut ids = self
            .ids
            .lock()
            .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
        let baseline_result = fyler_fsops::scan::rescan_preserving_ids_with(
            &self.root,
            &mut ids,
            &self.baseline,
            &self.scan_options,
        )
        .context("Failed to rescan file system");
        let mut baseline = match baseline_result {
            Ok(baseline) => baseline,
            Err(error) => {
                drop(ids);
                let _ = self.enter_offline(error.to_string());
                return Err(error);
            }
        };
        if let Err(error) = self.verify_root_identity() {
            drop(ids);
            let _ = self.enter_offline(error.to_string());
            return Err(error);
        }
        for dir in creation_retry
            .verified_directories(&self.root)
            .chain(&moved_retry_dirs)
        {
            if baseline.is_unloaded(dir)
                && let Ok(loaded) = fyler_fsops::scan::load_directory(
                    &self.root,
                    dir,
                    &mut ids,
                    &baseline,
                    &self.scan_options,
                )
            {
                baseline = loaded;
            }
        }
        drop(ids);
        let snapshot = self.engine.snapshot();
        let (selected_id, snapshot_line) = self.snapshot_selection(&snapshot);
        if selected_id.is_some()
            || self
                .pending_cursor
                .as_ref()
                .is_some_and(|(_, _, revision)| snapshot.revision > *revision)
        {
            self.pending_cursor = None;
        }
        let pending = if selected_id.is_none() {
            self.pending_cursor.clone()
        } else {
            None
        };
        let cursor_target = cursor_hint.or(pending.as_ref().map(|(path, _, _)| path));
        let fallback_line = pending.as_ref().map_or(snapshot_line, |(_, line, _)| *line);
        let mut context = carry_collapsed_dirs(&self.context, &self.baseline, &baseline);
        let edited = apply.and_then(|report_and_receipts| {
            let mut expanded = context.clone();
            for dir in creation_retry
                .verified_directories(&self.root)
                .chain(&moved_retry_dirs)
            {
                if !baseline.is_unloaded(dir)
                    && let Some(entry) = baseline.get_by_path(dir)
                {
                    expanded.collapsed_dirs.remove(&entry.id);
                }
            }
            if let Some(edited) = self.pending_edits.reconcile(
                &self.root,
                &baseline,
                &expanded,
                &visible_entries(&baseline, &expanded),
                report_and_receipts,
                &creation_retry,
            ) {
                context = expanded;
                Some(edited)
            } else if !creation_retry.is_empty() {
                self.pending_edits.reconcile(
                    &self.root,
                    &baseline,
                    &context,
                    &visible_entries(&baseline, &context),
                    report_and_receipts,
                    &retry::CreationRetry::default(),
                )
            } else {
                None
            }
        });
        let cursor_line = self.cursor_line_for(
            &baseline,
            &context,
            cursor_target,
            selected_id,
            fallback_line,
        );
        let entries = visible_entries(&baseline, &context);
        let lines: Vec<_> = entries
            .iter()
            .map(|entry| entry_to_line(entry, &entry.path))
            .collect();
        let (command, retained_overwrites) = if let Some((edited, retained_overwrites)) = edited {
            (
                EditorCommand::ReconcileWithEdits {
                    baseline: lines,
                    edited,
                    cursor_line,
                },
                retained_overwrites,
            )
        } else {
            (EditorCommand::SetLines { lines, cursor_line }, Vec::new())
        };
        self.engine
            .send(command)
            .context("Failed to send buffer lines to the engine after reconcile")?;
        self.remember_pending_cursor(&baseline, &context, cursor_line, snapshot.revision);
        self.undo_draft = None;

        self.baseline = baseline;
        self.context = context;
        self.retained_overwrites = retained_overwrites;
        Ok(())
    }

    fn snapshot_selection(
        &self,
        snapshot: &fyler_core::editor::EditorSnapshot,
    ) -> (Option<EntryId>, usize) {
        let line = snapshot.cursor.line;
        let selected_id = snapshot.lines.get(line).and_then(|line| {
            match fyler_core::grammar::split_id_prefix(&line.text) {
                PrefixParse::WithId { id, .. } if self.baseline.get(id).is_some() => Some(id),
                _ => None,
            }
        });
        (selected_id, line)
    }

    fn cursor_line_for(
        &self,
        baseline: &BaselineTree,
        context: &EditContext,
        target_path: Option<&TreePath>,
        selected_id: Option<EntryId>,
        fallback_line: usize,
    ) -> Option<usize> {
        let visible = visible_entries(baseline, context);
        if visible.is_empty() {
            return None;
        }
        target_path
            .and_then(|path| baseline.get_by_path(path).map(|entry| entry.id))
            .and_then(|id| visible.iter().position(|entry| entry.id == id))
            .or_else(|| selected_id.and_then(|id| visible.iter().position(|entry| entry.id == id)))
            .or_else(|| Some(fallback_line.min(visible.len() - 1)))
    }
    fn remember_pending_cursor(
        &mut self,
        baseline: &BaselineTree,
        context: &EditContext,
        cursor_line: Option<usize>,
        revision: u64,
    ) {
        self.pending_cursor = cursor_line.and_then(|line| {
            visible_entries(baseline, context)
                .get(line)
                .map(|entry| (entry.path.clone(), line, revision))
        });
    }

    fn successful_move_target(&self, report: &CommitReport) -> Option<TreePath> {
        let snapshot = self.engine.snapshot();
        let (selected_id, _) = self.snapshot_selection(&snapshot);
        let selected_id = selected_id?;
        let selected_path = &self.baseline.get(selected_id)?.path;
        let mut direct: Option<(usize, EntryId, &TreePath, &TreePath, usize)> = None;
        let mut ancestor: Option<(usize, EntryId, &TreePath, &TreePath, usize)> = None;
        for (index, result) in report.results.iter().enumerate() {
            if !matches!(&result.outcome, OpOutcome::Success) {
                continue;
            }
            let FsOperation::Move { id, from, to } = &result.op else {
                continue;
            };
            if !selected_path.components().starts_with(from.components()) {
                continue;
            }
            let candidate = (index, *id, from, to, from.depth());
            let best = if *id == selected_id {
                &mut direct
            } else {
                &mut ancestor
            };
            if best.as_ref().is_none_or(|current| candidate.4 > current.4) {
                *best = Some(candidate);
            }
        }
        let (index, mover_id, from, mut to, _) = direct.or(ancestor)?;
        for result in report.results.iter().skip(index + 1) {
            if !matches!(&result.outcome, OpOutcome::Success) {
                continue;
            }
            if let FsOperation::Move {
                id,
                from: next_from,
                to: next_to,
            } = &result.op
                && *id == mover_id
                && next_from == to
            {
                to = next_to;
            }
        }
        Some(remap_descendant_path(selected_path, from, to))
    }

    fn successful_undo_target(&self, report: &CommitReport<UndoStep>) -> Option<TreePath> {
        let snapshot = self.engine.snapshot();
        let (selected_id, _) = self.snapshot_selection(&snapshot);
        let selected_path = &self.baseline.get(selected_id?)?.path;
        let selected_absolute = selected_path.to_fs_path(&self.root);
        let mut best: Option<(
            usize,
            &Path,
            &Path,
            Option<&fyler_core::undo::FileIdentity>,
            usize,
        )> = None;
        for (index, result) in report.results.iter().enumerate() {
            if !matches!(&result.outcome, OpOutcome::Success) {
                continue;
            }
            let UndoStep::MoveBack {
                from, to, identity, ..
            } = &result.op
            else {
                continue;
            };
            if !selected_absolute.starts_with(to) {
                continue;
            }
            let depth = to.components().count();
            if best.as_ref().is_none_or(|current| depth > current.4) {
                best = Some((
                    index,
                    from.as_path(),
                    to.as_path(),
                    identity.as_ref(),
                    depth,
                ));
            }
        }
        let (index, mut from, to, identity, _) = best?;
        if let Some(identity) = identity {
            for result in report.results.iter().skip(index + 1) {
                if !matches!(&result.outcome, OpOutcome::Success) {
                    continue;
                }
                if let UndoStep::MoveBack {
                    from: next_from,
                    to: next_to,
                    identity: Some(next_identity),
                    ..
                } = &result.op
                    && next_identity == identity
                    && next_to.as_path() == from
                {
                    from = next_from;
                }
            }
        }
        let current_prefix = absolute_tree_path(&self.root, to)?;
        let target_prefix = absolute_tree_path(&self.root, from)?;
        Some(remap_descendant_path(
            selected_path,
            &current_prefix,
            &target_prefix,
        ))
    }

    fn apply_event(&mut self, event: SaveEvent) -> Vec<SaveEffect> {
        let state = std::mem::replace(&mut self.state, SaveState::Idle);
        let (state, effects) = save::transition(state, event);
        self.state = state;
        self.execute_modifiable_effects(&effects);
        effects
    }

    /// 状態機械が発行したバッファロック効果をエンジンへ送る。
    ///
    /// GUI側の入力ゲートも残す二重防御なので、エンジン送信失敗だけで保存状態遷移を
    /// 中断しない。失敗は診断用に標準エラーへ記録し、残りのフローを続行する。
    fn execute_modifiable_effects(&self, effects: &[SaveEffect]) {
        for value in effects.iter().filter_map(|effect| match effect {
            SaveEffect::SetModifiable(value) => Some(*value),
            _ => None,
        }) {
            if let Err(error) = self.engine.send(EditorCommand::SetModifiable(value)) {
                eprintln!("Failed to send buffer modifiable setting to the engine: {error:#}");
            }
        }
    }

    pub(super) fn enter_offline(&mut self, message: String) -> SaveFlowResult {
        let transitioned = self.offline.is_none();
        self.offline = Some(message.clone());
        if transitioned
            && self.is_idle()
            && let Err(error) = self.engine.send(EditorCommand::SetModifiable(false))
        {
            eprintln!("Failed to make offline buffer read-only: {error:#}");
        }
        if transitioned {
            SaveFlowResult::WentOffline(message)
        } else {
            SaveFlowResult::Ignored
        }
    }
}
fn remap_descendant_path(path: &TreePath, from: &TreePath, to: &TreePath) -> TreePath {
    let path_components = path.components();
    let from_components = from.components();
    if !path_components.starts_with(from_components) {
        return path.clone();
    }
    TreePath::from_components(
        to.components()
            .iter()
            .cloned()
            .chain(path_components[from_components.len()..].iter().cloned()),
    )
}

fn absolute_tree_path(root: &Path, path: &Path) -> Option<TreePath> {
    tree_path_from_relative(path.strip_prefix(root).ok()?)
}

/// 表示ルート相対のOSパスをエンジン非依存のツリーパスへ変換する。
///
/// UTF-8で表現できない成分を含む場合は、Git状態とbaselineを安全に対応付けられない
/// ため`None`を返す。
fn tree_path_from_relative(path: &Path) -> Option<TreePath> {
    path.components()
        .map(|component| match component {
            std::path::Component::Normal(name) => name.to_str().map(ToOwned::to_owned),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .map(TreePath::from_components)
}

/// ディレクトリへ巻き上げる際に残す状態を決める優先度。値が大きいほど優先。
fn git_badge_rank(badge: GitBadge) -> u8 {
    match badge {
        GitBadge::Conflicted => 5,
        GitBadge::Modified => 4,
        GitBadge::Renamed => 3,
        GitBadge::Added => 2,
        GitBadge::Deleted => 1,
        GitBadge::Untracked => 0,
    }
}

/// planの読み取り元を属性だけで検査し、クラウド取得を伴い得る操作の警告を返す。
///
/// `is_placeholder`はテストで差し替え可能にし、本番では
/// [`fyler_fsops::onedrive::is_cloud_placeholder`]を渡す。述語またはmetadata取得に
/// 失敗した場合は保存計画を妨げず、サイズを取得できない場合だけサイズ表記を省略する。
fn plan_warnings(
    root: &Path,
    baseline: &BaselineTree,
    plan: &OperationPlan,
    overwrites: &[TreePath],
    is_placeholder: impl Fn(&Path) -> anyhow::Result<bool>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut warned_deletes = HashSet::new();

    for operation in &plan.ops {
        match operation {
            fyler_core::plan::FsOperation::Delete { path, .. } => {
                for entry in baseline.entries() {
                    if !entry.path.components().starts_with(path.components()) {
                        continue;
                    }
                    if let Some(meta) = baseline.meta(entry.id).filter(|meta| meta.is_placeholder)
                        && warned_deletes.insert(entry.id)
                    {
                        warnings.push(hydration_warning(&entry.path, meta.size));
                    }
                }
            }
            fyler_core::plan::FsOperation::Move { from, .. }
            | fyler_core::plan::FsOperation::Copy { from, .. } => {
                let source = from.to_fs_path(root);
                if is_placeholder(&source).unwrap_or(false) {
                    let size = fs::metadata(&source).ok().map(|metadata| metadata.len());
                    warnings.push(hydration_warning(from, size));
                }
            }
            fyler_core::plan::FsOperation::Create { .. } => {}
        }
    }

    append_overwrite_backup_warnings(&mut warnings, root, overwrites, is_placeholder);
    warnings
}

fn append_overwrite_backup_warnings(
    warnings: &mut Vec<String>,
    root: &Path,
    overwrites: &[TreePath],
    is_placeholder: impl Fn(&Path) -> anyhow::Result<bool>,
) {
    if overwrites.is_empty() {
        return;
    }

    let mut total_size = 0_u64;
    let mut has_unknown_size = false;
    for path in overwrites {
        let fs_path = path.to_fs_path(root);
        let size = match fs::symlink_metadata(&fs_path) {
            Ok(metadata) if metadata.is_dir() => None,
            Ok(metadata) => Some(metadata.len()),
            Err(_) => {
                has_unknown_size = true;
                None
            }
        };
        if let Some(size) = size {
            total_size = total_size.saturating_add(size);
        }
        if is_placeholder(&fs_path).unwrap_or(false) {
            warnings.push(hydration_warning(path, size));
        }
    }

    warnings.push(backup_warning(
        "A backup will be created before overwrite",
        total_size,
        has_unknown_size,
    ));
}

fn hydration_warning(path: &TreePath, size: Option<u64>) -> String {
    match size {
        Some(size) => format!(
            "Will download from the cloud: {path}({})",
            human_readable_size(size)
        ),
        None => format!("Will download from the cloud: {path}"),
    }
}

fn backup_warning(prefix: &str, total_size: u64, has_unknown_size: bool) -> String {
    let unknown_suffix = if has_unknown_size {
        " (some sizes unknown)"
    } else {
        ""
    };
    format!(
        "{prefix}: approximately {}{}",
        human_readable_size(total_size),
        unknown_suffix
    )
}

/// 再スキャン後も既存ディレクトリの折りたたみ状態を維持し、新規ディレクトリは
/// 既定の折りたたみ状態で表示する。消滅したIDとディレクトリでなくなったIDは除く。
fn carry_collapsed_dirs(
    context: &EditContext,
    old_baseline: &BaselineTree,
    new_baseline: &BaselineTree,
) -> EditContext {
    let mut context = context.clone();
    // Filter membership is tied to its original baseline. A new, clean
    // scan or post-apply reconciliation restores the complete listing.
    context.projection = None;
    context.collapsed_dirs.retain(|id| {
        new_baseline
            .get(*id)
            .is_some_and(|entry| entry.kind == EntryKind::Dir)
    });
    context.collapsed_dirs.extend(
        new_baseline
            .entries()
            .iter()
            .filter(|entry| entry.kind == EntryKind::Dir && old_baseline.get(entry.id).is_none())
            .map(|entry| entry.id),
    );
    context_with_unloaded_dirs(context, new_baseline)
}

/// 未ロードdirはdiff・表示の既存collapsed意味論へ必ず合流させる。
fn context_with_unloaded_dirs(mut context: EditContext, baseline: &BaselineTree) -> EditContext {
    context.collapsed_dirs.extend(
        baseline
            .unloaded_dirs()
            .iter()
            .filter_map(|path| baseline.get_by_path(path).map(|entry| entry.id)),
    );
    context
}

/// 指定部分木内の未ロードdirから、別の未ロードdir配下にある重複対象を除く。
fn unloaded_roots_within(baseline: &BaselineTree, root: &TreePath) -> Vec<TreePath> {
    let mut roots = Vec::<TreePath>::new();
    for path in baseline.unloaded_dirs() {
        if path != root && !root.is_strict_ancestor_of(path) {
            continue;
        }
        if roots
            .iter()
            .any(|ancestor| ancestor == path || ancestor.is_strict_ancestor_of(path))
        {
            continue;
        }
        roots.push(path.clone());
    }
    roots
}

fn entry_by_path<'a>(baseline: &'a BaselineTree, path: &TreePath) -> Option<&'a BaselineEntry> {
    baseline.get_by_path(path)
}

fn visible_entry_by_path<'a>(
    baseline: &'a BaselineTree,
    context: &EditContext,
    path: &TreePath,
) -> Option<&'a BaselineEntry> {
    let entry = baseline.get_by_path(path)?;
    if entry_is_visible(baseline, context, entry) {
        Some(entry)
    } else {
        None
    }
}

fn entry_is_visible(baseline: &BaselineTree, context: &EditContext, entry: &BaselineEntry) -> bool {
    if let Some(scope) = &context.projection {
        return scope.contains(entry.id);
    }
    let components = entry.path.components();
    for depth in 1..components.len() {
        let ancestor = TreePath::from_components(components[..depth].iter().cloned());
        let Some(ancestor_entry) = baseline.get_by_path(&ancestor) else {
            return false;
        };
        if context.collapsed_dirs.contains(&ancestor_entry.id)
            || baseline.incomplete_dirs().contains_key(&ancestor)
        {
            return false;
        }
    }
    true
}

fn top_level_ancestor_entry<'a>(
    baseline: &'a BaselineTree,
    entry: &BaselineEntry,
) -> Option<&'a BaselineEntry> {
    let name = entry.path.components().first()?;
    let path = TreePath::from_components([name.clone()]);
    entry_by_path(baseline, &path)
}

fn visible_position_by_id(
    baseline: &BaselineTree,
    context: &EditContext,
    id: EntryId,
) -> Option<usize> {
    visible_entries(baseline, context)
        .into_iter()
        .position(|entry| entry.id == id)
}

/// 折りたたみ状態を反映した表示対象エントリを1パスで列挙する。
///
/// baselineの表示順は親の直後に全子孫が連続するDFS順であることを前提とする。
/// これは`fyler-fsops/src/scan.rs`の構築契約である。
fn checkpoint_rows(
    baseline: &BaselineTree,
    context: &EditContext,
) -> Vec<super::dirty_checkpoint::Row> {
    visible_entries(baseline, context)
        .into_iter()
        .map(|entry| (entry.id, entry.path.clone(), entry.kind))
        .collect()
}

fn visible_entries<'a>(
    baseline: &'a BaselineTree,
    context: &EditContext,
) -> Vec<&'a BaselineEntry> {
    if let Some(scope) = &context.projection {
        return baseline
            .entries()
            .iter()
            .filter(|e| scope.contains(e.id))
            .collect();
    }
    let mut visible = Vec::new();
    let mut skip_prefix: Option<&TreePath> = None;

    for entry in baseline.entries() {
        if let Some(prefix) = skip_prefix {
            if prefix.is_strict_ancestor_of(&entry.path) {
                continue;
            }
            skip_prefix = None;
        }
        if entry.kind == EntryKind::Dir
            && (context.collapsed_dirs.contains(&entry.id)
                || baseline.incomplete_dirs().contains_key(&entry.path))
        {
            skip_prefix = Some(&entry.path);
        }
        visible.push(entry);
    }

    visible
}

pub(crate) fn baseline_to_lines(baseline: &BaselineTree, context: &EditContext) -> Vec<EditorLine> {
    visible_entries(baseline, context)
        .into_iter()
        .map(|entry| entry_to_line(entry, &entry.path))
        .collect()
}

fn entry_to_line(entry: &BaselineEntry, path: &TreePath) -> EditorLine {
    path_to_line(path, Some(entry.id), entry.kind)
}

fn path_to_line(path: &TreePath, id: Option<EntryId>, kind: EntryKind) -> EditorLine {
    let prefix = id
        .map(fyler_core::grammar::format_id_prefix)
        .unwrap_or_default();
    let indent = fyler_core::grammar::INDENT_UNIT.repeat(path.depth().saturating_sub(1));
    let suffix = if kind == EntryKind::Dir { "/" } else { "" };
    EditorLine::new(format!(
        "{prefix}{indent}{}{suffix}",
        path.name().unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::Instant;

    use fyler_core::editor::{Cursor, EditorSnapshot, FoldOp};
    use fyler_core::fileinfo::EntryMeta;
    use fyler_core::options::{SortKey, SortOrder};
    use fyler_core::path::TreePath;
    use fyler_core::plan::FsOperation;
    use fyler_core::report::{OpOutcome, OpResult};
    use fyler_core::tree::{BaselineEntry, EntryKind};
    use fyler_core::undo::{Fingerprint, UndoStep};
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    #[ignore = "requires Neovim; exercises the actual :w to review plan without applying"]
    async fn real_write_command_shows_legacy_review_content_before_any_changes()
    -> anyhow::Result<()> {
        use anyhow::Context as _;
        use fyler_core::editor::{EditorEvent, Key, KeyInput};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use fyler_gui::confirm::{ConfirmDetail, OpKind, plan_groups};
        use std::time::Duration;

        let fixture = tempdir()?;
        let root = fixture.path().to_path_buf();
        fs::write(root.join("old-a.txt"), "fixture")?;
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(&root, &mut ids)?;
        let (engine, mut events) =
            NvimEngine::start_with_grid(NvimConfig::new(exe, root.clone()), 48, 10).await?;
        let mut save = SaveController::new(root.clone(), ids, baseline, engine.clone());
        let initial = save.visible_lines();
        engine.set_initial_lines(initial.clone())?;
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, async {
            while engine.snapshot().lines.as_ref() != initial {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let key = |key| {
            engine.send(EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            }))
        };
        for command in ["s/old-/新規-/", "w"] {
            key(Key::Char(':'))?;
            engine.send(EditorCommand::Text(command.into()))?;
            key(Key::Enter)?;
        }
        let (tick, lines) = tokio::time::timeout(wait, async {
            while let Some(event) = events.recv().await {
                if let EditorEvent::CommitRequested { changedtick, lines } = event {
                    return Some((changedtick, lines));
                }
            }
            None
        })
        .await?
        .context("Neovim :w commit event")?;
        let SaveFlowResult::ShowPlan {
            plan, overwrites, ..
        } = save.on_commit(tick, &lines)
        else {
            anyhow::bail!(":w did not produce the standard review modal");
        };
        let groups = plan_groups(&plan, ConfirmDetail::Full);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].kind, OpKind::Rename);
        assert_eq!(groups[0].entries, ["old-a.txt → 新規-a.txt"]);
        assert!(overwrites.is_empty());
        assert_eq!(fs::read_to_string(root.join("old-a.txt"))?, "fixture");
        assert!(!root.join("新規-a.txt").exists());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Neovim; exercises normal o and :w against the real save planner"]
    async fn open_below_expanded_dir_keeps_children_and_reviews_only_new_file() -> anyhow::Result<()>
    {
        use anyhow::Context as _;
        use fyler_core::editor::{EditorEvent, Key, KeyInput, Mode};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;

        let fixture = tempdir()?;
        let root = fixture.path().to_path_buf();
        fs::create_dir_all(root.join("top/sub"))?;
        fs::write(root.join("top/sub/existing.txt"), "fixture")?;
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(&root, &mut ids)?;
        let (engine, mut events) =
            NvimEngine::start_with_grid(NvimConfig::new(exe, root.clone()), 48, 10).await?;
        let mut save = SaveController::new(root.clone(), ids, baseline, engine.clone());
        let original = save.visible_lines();
        let initial = match save.fold(&original, 0, FoldOp::OpenRecursive) {
            FoldResult::Applied { lines, .. } => lines,
            FoldResult::NoOp => original,
            _ => anyhow::bail!("Could not expand fixture directories"),
        };
        assert_eq!(initial.len(), 3);
        assert!(initial[1].text.ends_with("\tsub/"));
        assert!(initial[2].text.ends_with("\t\texisting.txt"));
        engine.set_initial_lines(initial.clone())?;
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, async {
            while engine.snapshot().lines.as_ref() != initial {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let key = |key| {
            engine.send(EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            }))
        };
        key(Key::Char('j'))?;
        tokio::time::timeout(wait, async {
            while engine.snapshot().cursor.line != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        key(Key::Char('o'))?;
        tokio::time::timeout(wait, async {
            while engine.snapshot().mode != Mode::Insert {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        engine.send(EditorCommand::Text("new.txt".into()))?;
        key(Key::Esc)?;
        key(Key::Char(':'))?;
        engine.send(EditorCommand::Text("w".into()))?;
        key(Key::Enter)?;
        let (tick, lines) = tokio::time::timeout(wait, async {
            while let Some(event) = events.recv().await {
                if let EditorEvent::CommitRequested { changedtick, lines } = event {
                    return Some((changedtick, lines));
                }
            }
            None
        })
        .await?
        .context("Neovim :w commit event")?;
        assert_eq!(lines[2].text.as_ref(), "\t\tnew.txt");
        let SaveFlowResult::ShowPlan {
            plan, overwrites, ..
        } = save.on_commit(tick, &lines)
        else {
            anyhow::bail!("Expected :w to review a valid creation");
        };
        assert_eq!(
            plan.ops,
            [FsOperation::Create {
                path: TreePath::parse("top/sub/new.txt"),
                kind: EntryKind::File,
            }]
        );
        assert!(overwrites.is_empty());
        assert_eq!(
            fs::read_to_string(root.join("top/sub/existing.txt"))?,
            "fixture"
        );
        assert!(!root.join("top/sub/new.txt").exists());
        Ok(())
    }

    #[derive(Default)]
    struct RecordingEngine {
        commands: Mutex<Vec<EditorCommand>>,
        dirty: AtomicBool,
        cursor_line: AtomicUsize,
        revision: AtomicU64,
        lines: Mutex<Vec<EditorLine>>,
    }

    impl RecordingEngine {
        fn set_dirty(&self, dirty: bool) {
            self.dirty.store(dirty, Ordering::Relaxed);
        }

        fn set_view(&self, lines: Vec<EditorLine>, cursor_line: usize) {
            *self.lines.lock().unwrap() = lines;
            self.cursor_line.store(cursor_line, Ordering::Relaxed);
        }
        fn set_revision(&self, revision: u64) {
            self.revision.store(revision, Ordering::Relaxed);
        }
    }
    impl EditorEngine for RecordingEngine {
        fn send(&self, command: EditorCommand) -> anyhow::Result<()> {
            self.commands.lock().unwrap().push(command);
            Ok(())
        }

        fn snapshot(&self) -> Arc<EditorSnapshot> {
            let mut snapshot = EditorSnapshot::empty();
            snapshot.revision = self.revision.load(Ordering::Relaxed);
            snapshot.dirty = self.dirty.load(Ordering::Relaxed);
            snapshot.lines = Arc::from(self.lines.lock().unwrap().clone());
            snapshot.cursor = Cursor {
                line: self.cursor_line.load(Ordering::Relaxed),
                col: 0,
            };
            Arc::new(snapshot)
        }
    }

    fn baseline(root: impl Into<PathBuf>) -> (BaselineTree, IdAllocator) {
        let mut ids = IdAllocator::new();
        let id = ids.allocate();
        let mut baseline = BaselineTree::new(root);
        baseline.insert(BaselineEntry {
            id,
            path: TreePath::parse("a.txt"),
            kind: EntryKind::File,
        });
        (baseline, ids)
    }

    fn controller(root: impl Into<PathBuf>) -> (SaveController, Arc<RecordingEngine>) {
        let root = root.into();
        let (baseline, ids) = baseline(&root);
        let engine = Arc::new(RecordingEngine::default());
        let controller =
            SaveController::new(root, ids, baseline, Arc::<RecordingEngine>::clone(&engine));
        (controller, engine)
    }

    fn scanned_controller(
        root: &Path,
        options: ScanOptions,
    ) -> (SaveController, Arc<RecordingEngine>) {
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_with(root, &mut ids, &options).unwrap();
        let engine = Arc::new(RecordingEngine::default());
        let controller = SaveController::new_with_scan_options(
            root.to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
            options,
        );
        (controller, engine)
    }

    fn shallow_controller(root: &Path) -> (SaveController, Arc<RecordingEngine>) {
        let mut ids = IdAllocator::new();
        let tree =
            fyler_fsops::scan::scan_baseline_shallow_with(root, &mut ids, &ScanOptions::default())
                .unwrap();
        let engine = Arc::new(RecordingEngine::default());
        (
            SaveController::new(
                root.to_path_buf(),
                ids,
                tree,
                Arc::<RecordingEngine>::clone(&engine),
            ),
            engine,
        )
    }

    fn lazy_controller(root: &Path) -> (SaveController, Arc<RecordingEngine>) {
        let mut ids = IdAllocator::new();
        let shallow =
            fyler_fsops::scan::scan_baseline_shallow_with(root, &mut ids, &ScanOptions::default())
                .unwrap();
        let baseline = fyler_fsops::scan::load_directory(
            root,
            &TreePath::parse("loaded"),
            &mut ids,
            &shallow,
            &ScanOptions::default(),
        )
        .unwrap();
        let engine = Arc::new(RecordingEngine::default());
        let controller = SaveController::new(
            root.to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        (controller, engine)
    }

    fn lazy_fixture(root: &Path) {
        fs::create_dir_all(root.join("loaded/blocked")).unwrap();
        fs::write(root.join("loaded/kept.txt"), b"kept").unwrap();
        for index in 0..12 {
            fs::create_dir_all(root.join(format!("lazy-{index:02}/deep"))).unwrap();
            fs::write(
                root.join(format!("lazy-{index:02}/deep/file.txt")),
                b"hidden from baseline",
            )
            .unwrap();
        }
    }

    fn enumerate_dirs<R>(run: impl FnOnce() -> R) -> (R, Vec<PathBuf>) {
        let enumerated = Rc::new(RefCell::new(Vec::new()));
        let observed = Rc::clone(&enumerated);
        let result = fyler_fsops::scan::with_test_fault(
            move |stage, path| {
                if stage == "enumerate_dir" {
                    observed.borrow_mut().push(path.to_path_buf());
                }
                None
            },
            run,
        );
        let paths = enumerated.borrow().clone();
        (result, paths)
    }

    fn begin_rename_apply(
        controller: &mut SaveController,
    ) -> (OperationPlan, HashSet<TreePath>, Arc<AtomicBool>) {
        assert!(matches!(
            controller.on_commit(1, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));
        match controller.on_choice(ConfirmChoice::Approve) {
            SaveFlowResult::StartApply {
                plan,
                overwrites,
                cancel,
                ..
            } => (plan, overwrites, cancel),
            result => panic!("StartApply was not returned after approval: {result:?}"),
        }
    }

    fn undo_transaction_for_existing_file(root: &Path, name: &str) -> UndoTransaction {
        let path = root.join(name);
        let post = fyler_fsops::identity::capture_fingerprint(&path).unwrap();
        UndoTransaction {
            id: format!("tx-{name}"),
            root: root.to_path_buf(),
            steps: vec![UndoStep::RemoveCreated {
                path,
                identity: None,
                post,
            }],
            backup_dir: None,
        }
    }

    fn rejected_undo_transaction(root: &Path) -> UndoTransaction {
        UndoTransaction {
            id: "tx-rejected".to_owned(),
            root: root.to_path_buf(),
            steps: vec![UndoStep::RemoveCreated {
                path: root.join("missing.txt"),
                identity: None,
                post: Fingerprint {
                    kind: EntryKind::File,
                    size: Some(1),
                    mtime: None,
                    link_target: None,
                },
            }],
            backup_dir: None,
        }
    }

    fn undo_report(step: UndoStep, outcome: OpOutcome) -> CommitReport<UndoStep> {
        CommitReport {
            permission_denied: false,
            results: vec![OpResult { op: step, outcome }],
        }
    }

    fn hierarchy_controller(root: impl Into<PathBuf>) -> (SaveController, Arc<RecordingEngine>) {
        let root = root.into();
        let mut ids = IdAllocator::new();
        let mut baseline = BaselineTree::new(&root);
        for (path, kind) in [
            ("a", EntryKind::Dir),
            ("a/nested", EntryKind::Dir),
            ("a/nested/leaf.txt", EntryKind::File),
            ("a/child.txt", EntryKind::File),
            ("top.txt", EntryKind::File),
        ] {
            baseline.insert(BaselineEntry {
                id: ids.allocate(),
                path: TreePath::parse(path),
                kind,
            });
        }
        let engine = Arc::new(RecordingEngine::default());
        let controller =
            SaveController::new(root, ids, baseline, Arc::<RecordingEngine>::clone(&engine));
        (controller, engine)
    }

    fn nested_dirs_controller(root: impl Into<PathBuf>) -> (SaveController, Arc<RecordingEngine>) {
        let root = root.into();
        let mut ids = IdAllocator::new();
        let mut baseline = BaselineTree::new(&root);
        for path in ["a", "a/b", "a/b/c"] {
            baseline.insert(BaselineEntry {
                id: ids.allocate(),
                path: TreePath::parse(path),
                kind: EntryKind::Dir,
            });
        }
        let engine = Arc::new(RecordingEngine::default());
        let controller =
            SaveController::new(root, ids, baseline, Arc::<RecordingEngine>::clone(&engine));
        (controller, engine)
    }

    fn lines(lines: &[&str]) -> Vec<EditorLine> {
        lines.iter().map(|line| EditorLine::new(*line)).collect()
    }

    fn fold_applied(result: FoldResult) -> (Vec<EditorLine>, Option<usize>) {
        match result {
            FoldResult::Applied { lines, cursor_line } => (lines, cursor_line),
            result => panic!("unexpected fold result: {result:?}"),
        }
    }

    fn legacy_baseline_to_lines(baseline: &BaselineTree, context: &EditContext) -> Vec<EditorLine> {
        let collapsed_paths = context
            .collapsed_dirs
            .iter()
            .filter_map(|id| baseline.get(*id))
            .filter(|entry| entry.kind == EntryKind::Dir)
            .map(|entry| &entry.path)
            .collect::<Vec<_>>();

        baseline
            .entries()
            .iter()
            .filter(|entry| {
                !collapsed_paths
                    .iter()
                    .any(|path| path.is_strict_ancestor_of(&entry.path))
            })
            .map(|entry| {
                let indent =
                    fyler_core::grammar::INDENT_UNIT.repeat(entry.path.depth().saturating_sub(1));
                let directory_suffix = if entry.kind == EntryKind::Dir {
                    fyler_core::grammar::DIR_SUFFIX.to_string()
                } else {
                    String::new()
                };
                EditorLine::new(format!(
                    "{}{}{}{}",
                    fyler_core::grammar::format_id_prefix(entry.id),
                    indent,
                    entry.path.name().unwrap_or_default(),
                    directory_suffix,
                ))
            })
            .collect()
    }

    fn modifiable_values(engine: &RecordingEngine) -> Vec<bool> {
        engine
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter_map(|command| match command {
                EditorCommand::SetModifiable(value) => Some(*value),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reconcile_cursor_tracks_stable_id_and_clamps_deleted_selection() {
        let (controller, _) = controller("C:/test-root");
        let selected_id = controller.baseline.entries()[0].id;
        let mut reordered = BaselineTree::new("C:/test-root");
        reordered.insert(BaselineEntry {
            id: EntryId(999),
            path: TreePath::parse("b.txt"),
            kind: EntryKind::File,
        });
        reordered.insert(BaselineEntry {
            id: selected_id,
            path: TreePath::parse("a.txt"),
            kind: EntryKind::File,
        });

        assert_eq!(
            controller.cursor_line_for(
                &reordered,
                &EditContext::default(),
                None,
                Some(selected_id),
                0,
            ),
            Some(1),
        );
        assert_eq!(
            controller.cursor_line_for(
                &reordered,
                &EditContext::default(),
                None,
                Some(EntryId(12345)),
                50,
            ),
            Some(1),
        );
        assert_eq!(
            controller.cursor_line_for(
                &reordered,
                &EditContext::default(),
                Some(&TreePath::parse("missing.txt")),
                Some(selected_id),
                0,
            ),
            Some(1),
        );
        assert_eq!(
            controller.cursor_line_for(
                &BaselineTree::new("C:/test-root"),
                &EditContext::default(),
                None,
                Some(selected_id),
                50,
            ),
            None,
        );
    }

    #[test]
    fn watcher_reconcile_preserves_selection_across_reorder_and_later_events() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"a").unwrap();
        fs::write(root.path().join("z.txt"), b"z").unwrap();
        let (mut controller, engine) = scanned_controller(root.path(), ScanOptions::default());
        engine.set_view(controller.visible_lines(), 1);

        fs::write(root.path().join("m.txt"), b"m").unwrap();
        assert_eq!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::ExternalChanged
        );
        let cursor =
            engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|command| match command {
                    EditorCommand::SetLines { cursor_line, .. } => *cursor_line,
                    _ => None,
                });
        assert_eq!(cursor, Some(2));

        engine.set_view(controller.visible_lines(), cursor.unwrap());
        fs::write(root.path().join("b.txt"), b"b").unwrap();
        assert_eq!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::ExternalChanged
        );
        let cursor =
            engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|command| match command {
                    EditorCommand::SetLines { cursor_line, .. } => *cursor_line,
                    _ => None,
                });
        assert_eq!(cursor, Some(3));
    }

    #[test]
    fn delayed_watcher_uses_pending_path_when_snapshot_still_has_pre_rename_id() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("b.txt"), b"b").unwrap();
        fs::write(root.path().join("z.txt"), b"z").unwrap();
        let (mut controller, engine) = scanned_controller(root.path(), ScanOptions::default());
        let selected_line = controller
            .visible_lines()
            .iter()
            .position(|line| line.text.ends_with("b.txt"))
            .unwrap();
        engine.set_view(controller.visible_lines(), selected_line);
        fs::rename(root.path().join("b.txt"), root.path().join("zz.txt")).unwrap();
        let rescanned = {
            let mut ids = controller.ids.lock().unwrap();
            fyler_fsops::scan::rescan_preserving_ids_with(
                &controller.root,
                &mut ids,
                &controller.baseline,
                &controller.scan_options,
            )
            .unwrap()
        };
        let mut baseline = BaselineTree::new(&controller.root);
        for mut entry in rescanned.entries().iter().cloned() {
            if entry.path == TreePath::parse("zz.txt") {
                entry.id = EntryId(9999);
            }
            baseline.insert(entry);
        }
        let context = carry_collapsed_dirs(&controller.context, &controller.baseline, &baseline);
        let renamed_line = visible_entries(&baseline, &context)
            .iter()
            .position(|entry| entry.path == TreePath::parse("zz.txt"))
            .unwrap();
        controller.baseline = baseline;
        controller.context = context;
        controller.pending_cursor = Some((TreePath::parse("zz.txt"), renamed_line, 0));

        fs::write(root.path().join("a.txt"), b"a").unwrap();
        assert_eq!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::ExternalChanged
        );
        let cursor =
            engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|command| match command {
                    EditorCommand::SetLines { cursor_line, .. } => *cursor_line,
                    _ => None,
                });
        assert_eq!(cursor, Some(2));
        engine.set_view(vec![EditorLine::new("unsaved-row")], 0);
        engine.set_revision(1);
        fs::write(root.path().join("c.txt"), b"c").unwrap();
        assert_eq!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::ExternalChanged
        );
        let cursor =
            engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|command| match command {
                    EditorCommand::SetLines { cursor_line, .. } => *cursor_line,
                    _ => None,
                });
        assert_eq!(cursor, Some(0));
    }

    #[test]

    fn successful_move_cursor_target_uses_operation_result() {
        let (controller, engine) = controller("C:/test-root");
        let selected_id = controller.baseline.entries()[0].id;
        engine.set_view(controller.visible_lines(), 0);
        let report = CommitReport {
            permission_denied: false,
            results: vec![
                OpResult {
                    op: FsOperation::Move {
                        id: selected_id,
                        from: TreePath::parse("a.txt"),
                        to: TreePath::parse("b.txt"),
                    },
                    outcome: OpOutcome::Success,
                },
                OpResult {
                    op: FsOperation::Move {
                        id: EntryId(999),
                        from: TreePath::parse("b.txt"),
                        to: TreePath::parse("a.txt"),
                    },
                    outcome: OpOutcome::Success,
                },
            ],
        };

        assert_eq!(
            controller.successful_move_target(&report),
            Some(TreePath::parse("b.txt")),
        );
    }

    #[test]
    fn successful_move_and_undo_targets_follow_selected_descendants() {
        let root = PathBuf::from("C:/test-root");
        let mut ids = IdAllocator::new();
        let dir_id = ids.allocate();
        let child_id = ids.allocate();
        let mut baseline = BaselineTree::new(&root);
        baseline.insert(BaselineEntry {
            id: dir_id,
            path: TreePath::parse("parent"),
            kind: EntryKind::Dir,
        });
        baseline.insert(BaselineEntry {
            id: child_id,
            path: TreePath::parse("parent/child.txt"),
            kind: EntryKind::File,
        });
        let engine = Arc::new(RecordingEngine::default());
        let controller =
            SaveController::new(root, ids, baseline, Arc::<RecordingEngine>::clone(&engine));
        engine.set_view(controller.visible_lines(), 1);
        let apply_report = CommitReport {
            permission_denied: false,
            results: vec![
                OpResult {
                    op: FsOperation::Move {
                        id: dir_id,
                        from: TreePath::parse("parent"),
                        to: TreePath::parse("temporary"),
                    },
                    outcome: OpOutcome::Success,
                },
                OpResult {
                    op: FsOperation::Move {
                        id: EntryId(900),
                        from: TreePath::parse("other"),
                        to: TreePath::parse("parent"),
                    },
                    outcome: OpOutcome::Success,
                },
                OpResult {
                    op: FsOperation::Move {
                        id: dir_id,
                        from: TreePath::parse("temporary"),
                        to: TreePath::parse("moved"),
                    },
                    outcome: OpOutcome::Success,
                },
            ],
        };
        assert_eq!(
            controller.successful_move_target(&apply_report),
            Some(TreePath::parse("moved/child.txt")),
        );

        let root = tempdir().unwrap();
        let root_path = root.path().to_path_buf();
        let selected_id = EntryId(42);
        let mut baseline = BaselineTree::new(&root_path);
        baseline.insert(BaselineEntry {
            id: selected_id,
            path: TreePath::parse("moved/child.txt"),
            kind: EntryKind::File,
        });
        let engine = Arc::new(RecordingEngine::default());
        let controller = SaveController::new(
            root_path.clone(),
            IdAllocator::new(),
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        engine.set_view(controller.visible_lines(), 0);
        let identity = fyler_core::undo::FileIdentity { volume: 1, file: 2 };
        let other_identity = fyler_core::undo::FileIdentity { volume: 1, file: 3 };
        let undo_report = CommitReport {
            permission_denied: false,
            results: vec![
                OpResult {
                    op: UndoStep::MoveBack {
                        from: root_path.join("temporary"),
                        to: root_path.join("moved"),
                        identity: Some(identity.clone()),
                        post: Fingerprint {
                            kind: EntryKind::Dir,
                            size: None,
                            mtime: None,
                            link_target: None,
                        },
                        case_only: false,
                    },
                    outcome: OpOutcome::Success,
                },
                OpResult {
                    op: UndoStep::MoveBack {
                        from: root_path.join("parent"),
                        to: root_path.join("temporary"),
                        identity: Some(identity),
                        post: Fingerprint {
                            kind: EntryKind::Dir,
                            size: None,
                            mtime: None,
                            link_target: None,
                        },
                        case_only: false,
                    },
                    outcome: OpOutcome::Success,
                },
                OpResult {
                    op: UndoStep::MoveBack {
                        from: root_path.join("other"),
                        to: root_path.join("parent"),
                        identity: Some(other_identity),
                        post: Fingerprint {
                            kind: EntryKind::Dir,
                            size: None,
                            mtime: None,
                            link_target: None,
                        },
                        case_only: false,
                    },
                    outcome: OpOutcome::Success,
                },
            ],
        };
        assert_eq!(
            controller.successful_undo_target(&undo_report),
            Some(TreePath::parse("parent/child.txt")),
        );
    }

    #[test]

    fn map_git_badges_matches_exact_root_relative_paths_only() {
        let (controller, _) = controller("C:/test-root");
        let entry_id = controller.baseline.entries()[0].id;
        let statuses = HashMap::from([
            (PathBuf::from("a.txt"), GitBadge::Modified),
            (PathBuf::from("other/a.txt"), GitBadge::Added),
        ]);

        assert_eq!(
            controller.map_git_badges(&statuses),
            HashMap::from([(entry_id, GitBadge::Modified)])
        );
    }

    #[test]
    fn map_git_badges_returns_empty_for_empty_statuses() {
        let (controller, _) = controller("C:/test-root");

        assert!(controller.map_git_badges(&HashMap::new()).is_empty());
    }

    #[test]
    fn map_git_badges_ignores_unmatched_paths() {
        let (controller, _) = controller("C:/test-root");
        let statuses = HashMap::from([(PathBuf::from("missing.txt"), GitBadge::Untracked)]);

        assert!(controller.map_git_badges(&statuses).is_empty());
    }

    #[test]
    #[ignore = "environment-dependent performance measurement"]
    fn bench_git_badge_mapping_on_50k_baseline() {
        const ENTRY_COUNT: usize = 50_000;
        const ITERATIONS: usize = 20;

        let root = PathBuf::from("C:/test-root");
        let mut ids = IdAllocator::new();
        let mut baseline = BaselineTree::new(&root);
        for index in 0..ENTRY_COUNT {
            baseline.insert(BaselineEntry {
                id: ids.allocate(),
                path: TreePath::parse(&format!("file-{index:05}.txt")),
                kind: EntryKind::File,
            });
        }
        let engine = Arc::new(RecordingEngine::default());
        let controller =
            SaveController::new(root, ids, baseline, Arc::<RecordingEngine>::clone(&engine));

        for status_count in [1_usize, 100, 10_000] {
            let statuses = (0..status_count)
                .map(|index| {
                    (
                        PathBuf::from(format!("file-{index:05}.txt")),
                        GitBadge::Modified,
                    )
                })
                .collect::<HashMap<_, _>>();
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                std::hint::black_box(controller.map_git_badges(&statuses));
            }
            let elapsed = started.elapsed();
            eprintln!(
                "50k git badge mapping ({status_count} statuses): {:.3} ms/iteration ({ITERATIONS} iterations)",
                elapsed.as_secs_f64() * 1_000.0 / ITERATIONS as f64,
            );
        }
    }

    #[test]
    fn change_sort_rescans_and_preserves_collapsed_dirs() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::write(root.path().join("dir").join("child.txt"), b"child").unwrap();
        fs::write(root.path().join("small.txt"), b"1").unwrap();
        fs::write(root.path().join("large.txt"), b"12345").unwrap();
        let options = ScanOptions {
            sort: SortOrder::Mixed,
            ..ScanOptions::default()
        };
        let (mut controller, _) = scanned_controller(root.path(), options);
        controller.collapse_all_dirs();
        let dir_id = controller
            .baseline
            .entries()
            .iter()
            .find(|entry| entry.path == TreePath::parse("dir"))
            .unwrap()
            .id;

        let lines = controller.change_sort(SortKey::Size, false).unwrap();

        assert_eq!(controller.sort_state(), (SortKey::Size, false));
        assert!(controller.collapsed_dirs().contains(&dir_id));
        assert_eq!(lines.len(), 3);
        assert!(lines[0].text.ends_with("small.txt"));
        assert!(lines[1].text.ends_with("large.txt"));
        assert!(lines[2].text.ends_with("dir/"));
    }

    #[test]
    fn change_sort_requires_idle_state() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"content").unwrap();
        let (mut controller, _) = scanned_controller(root.path(), ScanOptions::default());
        let entry_id = controller.baseline.entries()[0].id;
        let renamed_line = EditorLine::new(format!(
            "{}b.txt",
            fyler_core::grammar::format_id_prefix(entry_id)
        ));
        assert!(matches!(
            controller.on_commit(1, &[renamed_line]),
            SaveFlowResult::ShowPlan { .. }
        ));

        let error = controller.change_sort(SortKey::Date, false).unwrap_err();

        assert!(error.to_string().contains("while saving"));
        assert_eq!(controller.sort_state(), (SortKey::Name, false));
    }

    #[test]
    fn rename_returns_confirmation_plan() {
        let (mut controller, engine) = controller("C:/test-root");

        let result = controller.on_commit(7, &lines(&["/001 b.txt"]));

        assert_eq!(
            result,
            SaveFlowResult::ShowPlan {
                plan: OperationPlan {
                    ops: vec![FsOperation::Move {
                        id: EntryId(1),
                        from: TreePath::parse("a.txt"),
                        to: TreePath::parse("b.txt"),
                    }],
                },
                warnings: Vec::new(),
                overwrites: Vec::new(),
            }
        );
        assert!(matches!(
            controller.state(),
            SaveState::AwaitingConfirmation { changedtick: 7, .. }
        ));
        assert_eq!(modifiable_values(&engine), [false]);
    }

    #[test]
    fn plan_warnings_include_placeholder_path_and_human_readable_size() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("cloud.bin"), vec![0_u8; 2048]).unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("cloud.bin"),
                to: TreePath::parse("cloud-copy.bin"),
            }],
        };

        let warnings = plan_warnings(
            root.path(),
            &BaselineTree::new(root.path()),
            &plan,
            &[],
            |path| Ok(path == root.path().join("cloud.bin")),
        );

        assert_eq!(
            warnings,
            ["Will download from the cloud: cloud.bin(2.0 KB)"]
        );
    }

    #[test]
    fn plan_warnings_omit_size_when_metadata_is_unavailable() {
        let root = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("missing.bin"),
                to: TreePath::parse("renamed.bin"),
            }],
        };

        let warnings = plan_warnings(
            root.path(),
            &BaselineTree::new(root.path()),
            &plan,
            &[],
            |_| Ok(true),
        );

        assert_eq!(warnings, ["Will download from the cloud: missing.bin"]);
    }

    #[test]
    fn plan_warnings_include_overwrite_backup_estimate() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("existing.bin"), vec![0_u8; 2048]).unwrap();
        let plan = OperationPlan::default();

        let warnings = plan_warnings(
            root.path(),
            &BaselineTree::new(root.path()),
            &plan,
            &[TreePath::parse("existing.bin")],
            |_| Ok(false),
        );

        assert_eq!(
            warnings,
            ["A backup will be created before overwrite: approximately 2.0 KB"]
        );
    }

    #[test]
    fn plan_warnings_include_placeholder_backup_warnings() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("overwrite.bin"), vec![0_u8; 1024]).unwrap();
        let mut baseline = BaselineTree::new(root.path());
        baseline.insert_with_meta(
            BaselineEntry {
                id: EntryId(1),
                path: TreePath::parse("cloud.bin"),
                kind: EntryKind::File,
            },
            EntryMeta {
                size: Some(4096),
                modified: None,
                is_placeholder: true,
                ..Default::default()
            },
        );
        let plan = OperationPlan {
            ops: vec![FsOperation::Delete {
                id: EntryId(1),
                path: TreePath::parse("cloud.bin"),
            }],
        };

        let warnings = plan_warnings(
            root.path(),
            &baseline,
            &plan,
            &[TreePath::parse("overwrite.bin")],
            |path| Ok(path == root.path().join("overwrite.bin")),
        );

        assert_eq!(
            warnings,
            [
                "Will download from the cloud: cloud.bin(4.0 KB)",
                "Will download from the cloud: overwrite.bin(1.0 KB)",
                "A backup will be created before overwrite: approximately 1.0 KB",
            ]
        );
    }

    #[test]
    fn reserved_character_returns_validation_errors() {
        let (mut controller, engine) = controller("C:/test-root");

        let result = controller.on_commit(1, &lines(&["/001 bad<name.txt"]));

        assert!(matches!(
            result,
            SaveFlowResult::ShowValidationErrors(ref errors)
                if errors.iter().any(|error| matches!(
                    error,
                    ValidateError::ReservedChar { line: 0, ch: '<', .. }
                ))
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn broken_prefix_returns_validation_errors() {
        let (mut controller, _) = controller("C:/test-root");

        let result = controller.on_commit(1, &lines(&["/0"]));

        assert!(matches!(
            result,
            SaveFlowResult::ShowValidationErrors(ref errors)
                if errors == &[ValidateError::BrokenIdPrefix { line: 0 }]
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
    }

    #[test]
    fn unchanged_buffer_skips_confirmation_and_returns_to_idle() {
        let (mut controller, _) = controller("C:/test-root");

        let result = controller.on_commit(1, &lines(&["/001 a.txt"]));

        assert_eq!(result, SaveFlowResult::NoChanges);
        assert!(matches!(controller.state(), SaveState::Idle));
    }

    #[test]
    fn filtered_rename_and_recovery_never_implicitly_delete_a_nonmatch() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        fs::write(root.join("作業.TXT"), b"source")?;
        fs::write(root.join("keep.bin"), b"control")?;
        fs::create_dir(root.join("folder"))?;
        fs::write(root.join("folder/other.txt"), b"nested")?;
        let (mut ctrl, engine) = scanned_controller(root, ScanOptions::default());
        let before = ctrl.visible_lines();
        assert!(ctrl.install_filter("ext:txt", |_| Ok(false)).is_err());
        assert_eq!(ctrl.visible_lines(), before);
        assert_eq!(
            ctrl.install_filter("作業 ext:txt,md size:>=6B", |_| Ok(true))?,
            1
        );
        let original = ctrl.visible_lines();
        assert!(original[0].text.ends_with("作業.TXT"));
        let renamed = EditorLine::new(original[0].text.replace("作業.TXT", "renamed.txt"));
        engine.set_dirty(true);
        assert!(
            ctrl.install_filter("", |_| panic!("must reject dirty first"))
                .is_err()
        );
        let checkpoint = ctrl.checkpoint_snapshot(vec![renamed.clone()].into());
        assert_eq!(checkpoint.rows.len(), 3);
        assert!(checkpoint.expanded.is_empty());
        assert!(
            checkpoint
                .lines
                .iter()
                .any(|l| l.text.ends_with("keep.bin"))
        );
        assert!(checkpoint.lines.iter().any(|l| l.text.ends_with("folder/")));
        let (mut restored, _) = scanned_controller(root, ScanOptions::default());
        restored.collapse_all_dirs();
        assert!(matches!(restored.on_commit(1,&checkpoint.lines),
            SaveFlowResult::ShowPlan {plan,..} if matches!(&plan.ops[..],[FsOperation::Move {from,to,..}] if from.to_string()=="作業.TXT" && to.to_string()=="renamed.txt")));
        assert!(matches!(ctrl.on_commit(1,&[renamed]),
            SaveFlowResult::ShowPlan {plan,..} if matches!(&plan.ops[..],[FsOperation::Move{..}])));
        assert_eq!(fs::read(root.join("作業.TXT"))?, b"source");
        assert!(!root.join("renamed.txt").exists());
        let SaveFlowResult::StartApply {
            plan, overwrites, ..
        } = ctrl.on_choice(ConfirmChoice::Approve)
        else {
            panic!("approval missing")
        };
        let report = fyler_fsops::apply::apply_plan_with_overwrites(root, &plan, &overwrites);
        assert!(
            matches!(ctrl.on_apply_finished(report),SaveFlowResult::ShowReport(r) if r.all_succeeded())
        );
        assert_eq!(fs::read(root.join("renamed.txt"))?, b"source");
        assert_eq!(fs::read(root.join("keep.bin"))?, b"control");
        assert_eq!(fs::read(root.join("folder/other.txt"))?, b"nested");
        assert!(!ctrl.filtered());
        Ok(())
    }

    #[test]
    fn filtered_nested_rename_rebinds_checkpoint_and_preserves_unmatched_siblings()
    -> anyhow::Result<()> {
        use crate::dirty_checkpoint::Store;
        let tmp = tempdir()?;
        let dir = tmp.path().join("files");
        fs::create_dir_all(dir.join("docs/日本語"))?;
        for name in [
            "keep.bin",
            "docs/keep.bin",
            "docs/日本語/keep.bin",
            "docs/日本語/report.txt",
        ] {
            fs::write(dir.join(name), name)?;
        }
        let (mut ctrl, _) = scanned_controller(&dir, ScanOptions::default());
        assert_eq!(ctrl.install_filter("report ext:txt", |_| Ok(true))?, 3);
        let mut shown = ctrl.visible_lines();
        assert!(shown[0].text.ends_with("docs/"));
        assert!(shown[1].text.ends_with("日本語/"));
        shown[2] = EditorLine::new(shown[2].text.replace("report.txt", "new.txt"));
        let invalid = ctrl.checkpoint_snapshot(shown[1..].to_vec().into());
        assert!(
            invalid
                .lines
                .iter()
                .any(|s| s.text.starts_with("/! ") && s.text.contains("new.txt"))
        );
        assert!(matches!(
            ctrl.on_commit(1, &invalid.lines),
            SaveFlowResult::ShowValidationErrors(_)
        ));
        let mut changed = shown.clone();
        changed[0] = EditorLine::new(changed[0].text.replace("docs/", "bad/"));
        assert!(matches!(
            ctrl.on_commit(2, &changed),
            SaveFlowResult::ShowValidationErrors(_)
        ));
        let checkpoint = ctrl.checkpoint_snapshot(shown.clone().into());
        assert_eq!(checkpoint.rows.len(), 6);
        assert_eq!(checkpoint.lines.len(), 6);
        assert_eq!(
            checkpoint.expanded,
            [TreePath::parse("docs"), TreePath::parse("docs/日本語")]
        );
        let storage = tmp.path().join("state");
        let writer = Store::open(storage.clone())?;
        assert!(writer.enqueue(1, checkpoint));
        drop(writer);
        let reader = Store::open(storage)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let recovery = loop {
            if let Some(record) = reader.find(&dir)? {
                break record;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "checkpoint not released"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let (mut restored, engine) = shallow_controller(&dir);
        restored.restore_checkpoint(&reader, 2, &recovery)?;
        let edited = engine
            .commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|msg| match msg {
                EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            matches!(restored.on_commit(3,&edited),SaveFlowResult::ShowPlan{plan,..} if matches!(&plan.ops[..],[FsOperation::Move{from,to,..}] if from.to_string()=="docs/日本語/report.txt" && to.to_string()=="docs/日本語/new.txt"))
        );
        assert!(
            matches!(ctrl.on_commit(4,&shown),SaveFlowResult::ShowPlan{plan,..} if matches!(&plan.ops[..],[FsOperation::Move{..}]))
        );
        let SaveFlowResult::StartApply {
            plan, overwrites, ..
        } = ctrl.on_choice(ConfirmChoice::Approve)
        else {
            panic!("approval missing")
        };
        fs::write(dir.join("docs/日本語/new-sibling.bin"), "external")?;
        let report = fyler_fsops::apply::apply_plan_with_overwrites(&dir, &plan, &overwrites);
        assert!(report.all_succeeded());
        assert_eq!(
            fs::read_to_string(dir.join("docs/日本語/new.txt"))?,
            "docs/日本語/report.txt"
        );
        for name in ["keep.bin", "docs/keep.bin", "docs/日本語/keep.bin"] {
            assert_eq!(fs::read_to_string(dir.join(name))?, name);
        }
        assert_eq!(
            fs::read_to_string(dir.join("docs/日本語/new-sibling.bin"))?,
            "external"
        );
        Ok(())
    }

    #[test]
    fn filter_closed_and_unloaded_branches_are_not_searched_or_inferred_missing()
    -> anyhow::Result<()> {
        let dir = tempdir()?;
        fs::create_dir(dir.path().join("folder"))?;
        fs::write(dir.path().join("folder/keep.txt"), "unchanged")?;
        for (mut ctrl, _) in [
            scanned_controller(dir.path(), ScanOptions::default()),
            shallow_controller(dir.path()),
        ] {
            ctrl.collapse_all_dirs();
            assert_eq!(ctrl.install_filter("ext:txt", |_| Ok(true))?, 0);
            assert!(matches!(ctrl.on_commit(1, &[]), SaveFlowResult::NoChanges));
            assert_eq!(ctrl.install_filter("", |_| Ok(true))?, 1);
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("folder/keep.txt"))?,
            "unchanged"
        );
        Ok(())
    }

    #[test]
    fn filter_reserves_hidden_names_and_protects_directories() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let root = dir.path();
        fs::write(root.join("visible.txt"), b"source")?;
        fs::write(root.join("keep.bin"), b"control")?;
        fs::create_dir(root.join("protected"))?;
        let (mut ctrl, _) = scanned_controller(root, ScanOptions::default());
        assert_eq!(ctrl.install_filter("ext:txt", |_| Ok(true))?, 1);
        let shown = ctrl.visible_lines();
        let overwrite = EditorLine::new(shown[0].text.replace("visible.txt", "KEEP.BIN"));
        assert!(matches!(
            ctrl.on_commit(1, &[overwrite]),
            SaveFlowResult::ShowValidationErrors(_)
        ));
        assert_eq!(ctrl.install_filter("kind:dir", |_| Ok(true))?, 1);
        assert!(matches!(
            ctrl.on_commit(2, &[]),
            SaveFlowResult::ShowValidationErrors(_)
        ));
        assert_eq!(ctrl.install_filter("ext:none", |_| Ok(true))?, 0);
        assert!(matches!(ctrl.on_commit(3, &[]), SaveFlowResult::NoChanges));
        assert_eq!(ctrl.install_filter("", |_| Ok(true))?, 3);
        assert!(root.join("protected").exists());
        assert_eq!(fs::read(root.join("keep.bin"))?, b"control");
        Ok(())
    }

    #[test]
    fn approve_applies_rename_and_reconciles_buffer_from_filesystem() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"content").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(temp_root.path(), &mut ids).unwrap();
        let original_id = baseline.entries()[0].id;
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            temp_root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        let renamed_line = EditorLine::new(format!(
            "{}b.txt",
            fyler_core::grammar::format_id_prefix(original_id)
        ));
        assert!(matches!(
            controller.on_commit(1, &[renamed_line]),
            SaveFlowResult::ShowPlan { .. }
        ));

        let start = controller.on_choice(ConfirmChoice::Approve);
        let SaveFlowResult::StartApply {
            plan,
            overwrites,
            cancel,
            ..
        } = start
        else {
            panic!("StartApply was not returned after approval");
        };

        assert!(matches!(controller.state(), SaveState::Applying { .. }));
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(temp_root.path().join("a.txt").exists());
        assert!(!temp_root.path().join("b.txt").exists());
        let report =
            fyler_fsops::apply::apply_plan_with_overwrites(temp_root.path(), &plan, &overwrites);
        let result = controller.on_apply_finished(report);
        assert!(matches!(
            result,
            SaveFlowResult::ShowReport(ref report) if report.all_succeeded()
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert!(!temp_root.path().join("a.txt").exists());
        assert_eq!(
            fs::read(temp_root.path().join("b.txt")).unwrap(),
            b"content"
        );
        assert!(
            controller
                .baseline
                .entries()
                .iter()
                .any(|entry| entry.path == TreePath::parse("b.txt"))
        );
        let commands = engine.commands.lock().unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            EditorCommand::SetLines { lines, .. }
                if lines.iter().any(|line| line.text.ends_with("b.txt"))
                    && lines.iter().all(|line| !line.text.ends_with("a.txt"))
        )));
        assert_eq!(
            commands
                .iter()
                .filter_map(|command| match command {
                    EditorCommand::SetModifiable(value) => Some(*value),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [false, true]
        );
    }

    #[test]
    fn hidden_file_conflict_is_approved_and_recycled_end_to_end() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("visible.txt"), b"source").unwrap();
        fs::write(root.path().join(".hidden"), b"existing").unwrap();
        let options = ScanOptions {
            show_hidden: false,
            ..ScanOptions::default()
        };
        let mut ids = IdAllocator::new();
        let baseline =
            fyler_fsops::scan::scan_baseline_with(root.path(), &mut ids, &options).unwrap();
        let visible_id = baseline.entries()[0].id;
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new_with_scan_options(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
            options,
        );
        let renamed_line = EditorLine::new(format!(
            "{}.hidden",
            fyler_core::grammar::format_id_prefix(visible_id)
        ));

        let plan_result = controller.on_commit(1, &[renamed_line]);

        assert!(matches!(
            plan_result,
            SaveFlowResult::ShowPlan {
                ref overwrites,
                ..
            } if overwrites == &[TreePath::parse(".hidden")]
        ));

        let start = controller.on_choice(ConfirmChoice::Approve);
        let SaveFlowResult::StartApply {
            plan,
            overwrites,
            cancel,
            ..
        } = start
        else {
            panic!("StartApply was not returned after approval");
        };

        assert!(matches!(controller.state(), SaveState::Applying { .. }));
        assert!(!cancel.load(Ordering::Relaxed));
        assert_eq!(
            fs::read(root.path().join("visible.txt")).unwrap(),
            b"source"
        );
        assert_eq!(fs::read(root.path().join(".hidden")).unwrap(), b"existing");
        let report =
            fyler_fsops::apply::apply_plan_with_overwrites(root.path(), &plan, &overwrites);
        let apply_result = controller.on_apply_finished(report);
        assert!(matches!(
            apply_result,
            SaveFlowResult::ShowReport(ref report) if report.all_succeeded()
        ));
        assert!(!root.path().join("visible.txt").exists());
        assert_eq!(fs::read(root.path().join(".hidden")).unwrap(), b"source");
        assert!(controller.pending_overwrites.is_empty());
    }

    #[test]
    fn hidden_directory_conflict_returns_validation_error_and_keeps_dirty_buffer() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("visible.txt"), b"source").unwrap();
        fs::create_dir(root.path().join(".d")).unwrap();
        let options = ScanOptions {
            show_hidden: false,
            ..ScanOptions::default()
        };
        let mut ids = IdAllocator::new();
        let baseline =
            fyler_fsops::scan::scan_baseline_with(root.path(), &mut ids, &options).unwrap();
        let visible_id = baseline.entries()[0].id;
        let engine = Arc::new(RecordingEngine::default());
        engine.set_dirty(true);
        let mut controller = SaveController::new_with_scan_options(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
            options,
        );
        let renamed_line = EditorLine::new(format!(
            "{}.d",
            fyler_core::grammar::format_id_prefix(visible_id)
        ));

        let result = controller.on_commit(1, &[renamed_line]);

        assert_eq!(
            result,
            SaveFlowResult::ShowValidationErrors(vec![ValidateError::TargetOccupiedByDirectory {
                path: TreePath::parse(".d"),
            },])
        );
        assert!(matches!(controller.state(), SaveState::Idle));
        assert!(engine.snapshot().dirty);
        assert!(root.path().join("visible.txt").is_file());
        assert!(root.path().join(".d").is_dir());
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn cancel_clears_pending_overwrites_and_recomputes_them_on_next_commit() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("visible.txt"), b"source").unwrap();
        fs::write(root.path().join(".hidden"), b"existing").unwrap();
        let options = ScanOptions {
            show_hidden: false,
            ..ScanOptions::default()
        };
        let mut ids = IdAllocator::new();
        let baseline =
            fyler_fsops::scan::scan_baseline_with(root.path(), &mut ids, &options).unwrap();
        let visible_id = baseline.entries()[0].id;
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new_with_scan_options(
            root.path().to_path_buf(),
            ids,
            baseline,
            engine,
            options,
        );
        let renamed_line = EditorLine::new(format!(
            "{}.hidden",
            fyler_core::grammar::format_id_prefix(visible_id)
        ));
        assert!(matches!(
            controller.on_commit(1, std::slice::from_ref(&renamed_line)),
            SaveFlowResult::ShowPlan {
                ref overwrites,
                ..
            } if overwrites == &[TreePath::parse(".hidden")]
        ));

        assert_eq!(
            controller.on_choice(ConfirmChoice::Cancel),
            SaveFlowResult::Cancelled
        );
        assert!(controller.pending_overwrites.is_empty());

        assert!(matches!(
            controller.on_commit(2, &[renamed_line]),
            SaveFlowResult::ShowPlan {
                ref overwrites,
                ..
            } if overwrites == &[TreePath::parse(".hidden")]
        ));
    }

    #[test]
    fn cancel_leaves_filesystem_and_baseline_unchanged() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        assert!(matches!(
            controller.on_commit(1, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));

        assert_eq!(
            controller.on_choice(ConfirmChoice::Cancel),
            SaveFlowResult::Cancelled
        );

        assert!(matches!(controller.state(), SaveState::Idle));
        assert!(temp_root.path().join("a.txt").exists());
        assert!(!temp_root.path().join("b.txt").exists());
        assert_eq!(
            controller.baseline.entries()[0].path,
            TreePath::parse("a.txt")
        );
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn all_failed_returns_report_without_reconciling() {
        let temp_root = tempdir().unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        assert!(matches!(
            controller.on_commit(1, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));

        let start = controller.on_choice(ConfirmChoice::Approve);
        let SaveFlowResult::StartApply {
            plan,
            overwrites,
            cancel,
            ..
        } = start
        else {
            panic!("StartApply was not returned after approval");
        };

        assert!(matches!(controller.state(), SaveState::Applying { .. }));
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(!temp_root.path().join("b.txt").exists());
        let report =
            fyler_fsops::apply::apply_plan_with_overwrites(temp_root.path(), &plan, &overwrites);
        let result = controller.on_apply_finished(report);
        assert!(matches!(
            result,
            SaveFlowResult::ShowReport(ref report) if report.all_failed()
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert_eq!(
            controller.baseline.entries()[0].path,
            TreePath::parse("a.txt")
        );
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn all_skipped_apply_returns_idle_without_reconciling_baseline() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let (plan, _, _) = begin_rename_apply(&mut controller);
        let report = CommitReport {
            permission_denied: false,
            results: plan
                .ops
                .into_iter()
                .map(|op| OpResult {
                    op,
                    outcome: OpOutcome::Skipped {
                        reason: "Cancelled by user".to_owned(),
                    },
                })
                .collect(),
        };

        let result = controller.on_apply_finished(report);

        assert!(matches!(
            result,
            SaveFlowResult::ShowReport(ref report) if report.all_failed()
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert_eq!(
            controller.baseline.entries()[0].path,
            TreePath::parse("a.txt")
        );
        assert!(temp_root.path().join("a.txt").is_file());
        assert!(!temp_root.path().join("b.txt").exists());
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn partial_rename_keeps_skipped_edit_and_does_not_replan_success() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a.txt"), b"first").unwrap();
        fs::write(root.join("c.txt"), b"second").unwrap();
        let (mut controller, engine) = scanned_controller(root, ScanOptions::default());
        let lines = controller
            .baseline
            .entries()
            .iter()
            .map(|entry| {
                let target = if entry.path == TreePath::parse("a.txt") {
                    "b.txt"
                } else {
                    "d.txt"
                };
                entry_to_line(entry, &TreePath::parse(target))
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            controller.on_commit(1, &lines),
            SaveFlowResult::ShowPlan { .. }
        ));
        let SaveFlowResult::StartApply { plan, cancel, .. } =
            controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected approved plan");
        };
        let report = fyler_fsops::apply::apply_plan_cancellable(
            root,
            &plan,
            &HashSet::new(),
            &cancel,
            &mut |progress| {
                if progress.current.is_some() {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            None,
        );
        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Skipped { .. }
        ));
        assert!(matches!(
            controller.on_apply_finished(report.clone()),
            SaveFlowResult::ShowReport(_)
        ));
        let edited = engine
            .commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| {
                if let EditorCommand::ReconcileWithEdits { edited, .. } = command {
                    Some(edited.clone())
                } else {
                    None
                }
            })
            .expect("retained edit");
        let SaveFlowResult::ShowPlan { plan: retry, .. } = controller.on_commit(2, &edited) else {
            panic!("expected the skipped item to be editable");
        };
        assert_eq!(retry.ops, [report.results[1].op.clone()]);
        let FsOperation::Move { from, to, .. } = &report.results[0].op else {
            unreachable!()
        };
        assert!(!from.to_fs_path(root).exists());
        assert!(to.to_fs_path(root).is_file());
    }

    #[test]
    fn partial_mixed_save_replans_only_unapplied_edits_with_current_identity() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("destination")).unwrap();
        for name in ["copy.txt", "move.txt", "remove.txt", "replaced.txt"] {
            fs::write(root.join(name), name).unwrap();
        }
        let (mut controller, engine) = scanned_controller(root, ScanOptions::default());
        let entry = |name| {
            controller
                .baseline
                .get_by_path(&TreePath::parse(name))
                .unwrap()
        };
        let lines = vec![
            EditorLine::new("applied.txt"),
            EditorLine::new("pending.txt"),
            entry_to_line(entry("copy.txt"), &TreePath::parse("copy.txt")),
            entry_to_line(entry("copy.txt"), &TreePath::parse("duplicate.txt")),
            entry_to_line(entry("destination"), &TreePath::parse("destination")),
            entry_to_line(entry("move.txt"), &TreePath::parse("destination/moved.txt")),
        ];
        assert!(matches!(
            controller.on_commit(1, &lines),
            SaveFlowResult::ShowPlan { .. }
        ));
        let SaveFlowResult::StartApply { plan, cancel, .. } =
            controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected an approved plan");
        };
        // Execute one independent operation and make the remaining operations
        // observe an actual cancellation without relying on plan sorting.
        let (apply_now, pending): (Vec<_>, Vec<_>) = plan.ops.into_iter().partition(|op| {
            matches!(op, FsOperation::Create { path, .. } if *path == TreePath::parse("applied.txt"))
        });
        let mut report = fyler_fsops::apply::apply_plan(root, &OperationPlan { ops: apply_now });
        assert_eq!(report.results.len(), 1);
        assert!(report.all_succeeded());
        cancel.store(true, Ordering::Relaxed);
        report.results.extend(
            fyler_fsops::apply::apply_plan_cancellable(
                root,
                &OperationPlan { ops: pending },
                &HashSet::new(),
                &cancel,
                &mut |_| {},
                None,
            )
            .results,
        );
        fs::rename(root.join("replaced.txt"), root.join("external.txt")).unwrap();
        fs::write(root.join("replaced.txt"), b"unrelated replacement").unwrap();

        assert!(matches!(
            controller.on_apply_finished(report.clone()),
            SaveFlowResult::ShowReport(_)
        ));
        let edited = engine
            .commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                _ => None,
            })
            .expect("pending mixed edits should remain editable");
        let SaveFlowResult::ShowPlan { plan: retry, .. } = controller.on_commit(2, &edited) else {
            panic!("expected a retry of the unapplied operations");
        };
        let expected: Vec<_> = report
            .results
            .iter()
            .skip(1)
            .filter(|result| {
                !matches!(&result.op, FsOperation::Delete { path, .. }
                    if *path == TreePath::parse("replaced.txt"))
            })
            .map(|result| &result.op)
            .collect();
        assert_eq!(expected.len(), 4);
        assert_eq!(retry.ops.len(), expected.len());
        assert!(expected.into_iter().all(|op| retry.ops.contains(op)));
        assert!(root.join("applied.txt").is_file());
        assert_eq!(
            fs::read(root.join("replaced.txt")).unwrap(),
            b"unrelated replacement"
        );
    }

    fn retained_save_lines(engine: &RecordingEngine) -> Option<Vec<EditorLine>> {
        engine
            .commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|command| match command {
                EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                _ => None,
            })
    }

    #[test]
    fn partial_save_keeps_pending_moves_that_share_a_path() {
        for (move_first, replace_destination) in [(false, false), (true, false), (true, true)] {
            let fixture = tempdir().unwrap();
            let root = fixture.path().join("files");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("a.txt"), b"first").unwrap();
            fs::write(root.join("b.txt"), b"second").unwrap();
            let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
            let a = TreePath::parse("a.txt");
            let b = TreePath::parse("b.txt");
            let c = TreePath::parse("c.txt");
            let lines = [
                EditorLine::new("done.txt"),
                entry_to_line(controller.baseline.get_by_path(&a).unwrap(), &b),
                entry_to_line(controller.baseline.get_by_path(&b).unwrap(), &c),
            ];
            assert!(matches!(
                controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { .. }
            ));
            let SaveFlowResult::StartApply { plan, cancel, .. } =
                controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected a move chain");
            };
            let stop_at = if move_first { &b } else { &c };
            let report = fyler_fsops::apply::apply_plan_guarded(
                &root,
                &plan,
                &HashSet::new(),
                &cancel,
                &mut |event| {
                    if let fyler_fsops::apply::ApplyEvent::Progress(progress) = event
                        && matches!(progress.current, Some(FsOperation::Move { to, .. }) if to == *stop_at)
                    {
                        return Err("Cancelled by user".into());
                    }
                    Ok(())
                },
                None,
            );
            assert!(root.join("done.txt").is_file());
            assert_eq!(root.join("c.txt").is_file(), move_first);
            if replace_destination {
                fs::rename(root.join("c.txt"), fixture.path().join("original.txt")).unwrap();
                fs::write(root.join("c.txt"), b"second").unwrap();
            }
            let wanted: Vec<_> = report
                .results
                .iter()
                .filter_map(|item| {
                    matches!(item.outcome, OpOutcome::Skipped { .. }).then_some(&item.op)
                })
                .collect();
            assert_eq!(wanted.len(), if move_first { 1 } else { 2 });
            assert!(matches!(
                controller.on_apply_finished(report.clone()),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = retained_save_lines(&engine);
            if replace_destination {
                assert!(edited.is_none());
            } else {
                let SaveFlowResult::ShowPlan {
                    plan: retry,
                    overwrites,
                    ..
                } = controller.on_commit(2, &edited.expect("pending moves should remain dirty"))
                else {
                    panic!("expected pending moves to be replanned");
                };
                assert_eq!(retry.ops.iter().collect::<Vec<_>>(), wanted);
                assert!(overwrites.is_empty());
            }
        }
    }

    #[test]
    fn partial_save_rebinds_a_failed_copy_to_the_confirmed_move_destination() {
        let fixture = tempdir().unwrap();
        let root = fixture.path().join("files");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"source").unwrap();
        let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
        let source = &controller.baseline.entries()[0];
        let moved = TreePath::parse("b.txt");
        let copy = TreePath::parse("copy.txt");
        let lines = [entry_to_line(source, &moved), entry_to_line(source, &copy)];
        assert!(matches!(
            controller.on_commit(1, &lines),
            SaveFlowResult::ShowPlan { .. }
        ));
        let SaveFlowResult::StartApply { plan, cancel, .. } =
            controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected a copy followed by a move");
        };
        let report = fyler_fsops::apply::apply_plan_cancellable(
            &root,
            &plan,
            &HashSet::new(),
            &cancel,
            &mut |progress| {
                if matches!(progress.current, Some(FsOperation::Copy { .. })) {
                    fs::write(copy.to_fs_path(&root), b"external collision").unwrap();
                }
            },
            None,
        );
        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { progress: None, .. }
        ));
        assert_eq!(report.results[1].outcome, OpOutcome::Success);
        fs::rename(copy.to_fs_path(&root), fixture.path().join("external.txt")).unwrap();
        assert!(matches!(
            controller.on_apply_finished(report),
            SaveFlowResult::ShowReport(_)
        ));
        let edited = retained_save_lines(&engine).expect("the failed copy should remain dirty");
        let SaveFlowResult::ShowPlan {
            plan: retry,
            overwrites,
            ..
        } = controller.on_commit(2, &edited)
        else {
            panic!("expected a copy of the moved file");
        };
        assert!(
            matches!(&retry.ops[..], [FsOperation::Copy { from, to, .. }] if *from == moved && *to == copy)
        );
        assert!(overwrites.is_empty());
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"source");
    }

    #[test]
    fn partial_save_keeps_a_pending_delete_and_create_with_the_same_path() {
        let fixture = tempdir().unwrap();
        let root = fixture.path();
        fs::write(root.join("replace.txt"), b"source").unwrap();
        let (mut controller, engine) = scanned_controller(root, ScanOptions::default());
        let lines = ["done.txt", "replace.txt"].map(EditorLine::new);
        assert!(matches!(
            controller.on_commit(1, &lines),
            SaveFlowResult::ShowPlan { .. }
        ));
        let SaveFlowResult::StartApply { plan, cancel, .. } =
            controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected a delete and create");
        };
        let report = fyler_fsops::apply::apply_plan_guarded(
            root,
            &plan,
            &HashSet::new(),
            &cancel,
            &mut |event| {
                if let fyler_fsops::apply::ApplyEvent::Progress(progress) = event
                    && matches!(progress.current, Some(FsOperation::Delete { .. }))
                {
                    return Err("Cancelled by user".into());
                }
                Ok(())
            },
            None,
        );
        assert!(root.join("done.txt").is_file());
        assert_eq!(fs::read(root.join("replace.txt")).unwrap(), b"source");
        assert!(matches!(
            controller.on_apply_finished(report),
            SaveFlowResult::ShowReport(_)
        ));
        let edited =
            retained_save_lines(&engine).expect("both pending operations should remain dirty");
        let SaveFlowResult::ShowPlan {
            plan: retry,
            overwrites,
            ..
        } = controller.on_commit(2, &edited)
        else {
            panic!("expected both operations at the same path");
        };
        assert!(
            matches!(&retry.ops[..], [FsOperation::Delete { path, .. }, FsOperation::Create { path: created, .. }]
            if *path == TreePath::parse("replace.txt") && path == created)
        );
        assert!(overwrites.is_empty());
    }

    #[test]
    fn partial_save_reconfirms_an_overwrite_only_for_the_same_target() {
        for (make_visible, replace_target) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let fixture = tempdir().unwrap();
            let root = fixture.path().join("files");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("visible.txt"), b"source").unwrap();
            fs::write(root.join(".hidden"), b"original target").unwrap();
            let options = ScanOptions {
                show_hidden: false,
                ..ScanOptions::default()
            };
            let (mut controller, engine) = scanned_controller(&root, options);
            let target = TreePath::parse(".hidden");
            let lines = [
                EditorLine::new("done.txt"),
                entry_to_line(&controller.baseline.entries()[0], &target),
            ];
            assert!(matches!(controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { overwrites, .. } if overwrites == [target.clone()]));
            let SaveFlowResult::StartApply {
                plan,
                cancel,
                overwrites,
                ..
            } = controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected an approved overwrite");
            };
            let report = fyler_fsops::apply::apply_plan_guarded(
                &root,
                &plan,
                &overwrites,
                &cancel,
                &mut |event| {
                    if let fyler_fsops::apply::ApplyEvent::Progress(progress) = event
                        && matches!(progress.current, Some(FsOperation::Move { .. }))
                    {
                        return Err("Cancelled by user".into());
                    }
                    Ok(())
                },
                None,
            );
            if make_visible {
                controller.set_scan_options(ScanOptions {
                    show_hidden: true,
                    ..controller.scan_options()
                });
            }
            if replace_target {
                let modified = fs::metadata(root.join(".hidden"))
                    .unwrap()
                    .modified()
                    .unwrap();
                fs::rename(root.join(".hidden"), fixture.path().join("previous.txt")).unwrap();
                fs::write(root.join(".hidden"), b"original target").unwrap();
                fs::File::options()
                    .write(true)
                    .open(root.join(".hidden"))
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            assert!(root.join("done.txt").is_file());
            assert!(matches!(
                controller.on_apply_finished(report),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = retained_save_lines(&engine);
            if replace_target {
                assert!(edited.is_none());
            } else {
                let edited = edited.expect("overwrite edit should remain dirty");
                if make_visible {
                    let target_entry = controller.baseline.get_by_path(&target).unwrap();
                    assert!(edited.contains(&entry_to_line(target_entry, &target)));
                }
                let SaveFlowResult::ShowPlan {
                    plan: retry,
                    overwrites,
                    ..
                } = controller.on_commit(2, &edited)
                else {
                    panic!("expected a fresh overwrite prompt");
                };
                assert!(matches!(&retry.ops[..], [FsOperation::Move { to, .. }] if *to == target));
                assert_eq!(overwrites, [target]);
            }
            assert_eq!(fs::read(root.join(".hidden")).unwrap(), b"original target");
        }
    }

    #[test]
    fn partial_creation_keeps_nested_edits_only_under_verified_directories() {
        for (create_parents, replace_parent) in [(false, false), (true, false), (true, true)] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("files");
            fs::create_dir(&root).unwrap();
            let mut ids = IdAllocator::new();
            let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
                &root,
                &mut ids,
                &ScanOptions::default(),
            )
            .unwrap();
            let engine = Arc::new(RecordingEngine::default());
            let mut controller = SaveController::new(
                root.clone(),
                ids,
                baseline,
                Arc::<RecordingEngine>::clone(&engine),
            );
            let lines = ["done.txt", "project/", "\tsub/", "\t\tpending.txt"].map(EditorLine::new);
            assert!(matches!(
                controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { .. }
            ));
            let SaveFlowResult::StartApply { plan, cancel, .. } =
                controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected an approved creation plan");
            };
            let (apply_now, pending): (Vec<_>, Vec<_>) = plan.ops.into_iter().partition(|op| {
                matches!(op, FsOperation::Create { path, kind }
                    if *path == TreePath::parse("done.txt") || (create_parents && *kind == EntryKind::Dir))
            });
            let mut recorder = fyler_fsops::UndoRecorder::new(
                "save".into(),
                root.clone(),
                temp.path().join("undo"),
            );
            let mut report = fyler_fsops::apply::apply_plan_cancellable(
                &root,
                &OperationPlan { ops: apply_now },
                &HashSet::new(),
                &cancel,
                &mut |_| {},
                Some(&mut recorder),
            );
            assert!(report.all_succeeded());
            cancel.store(true, Ordering::Relaxed);
            report.results.extend(
                fyler_fsops::apply::apply_plan_cancellable(
                    &root,
                    &OperationPlan {
                        ops: pending.clone(),
                    },
                    &HashSet::new(),
                    &cancel,
                    &mut |_| {},
                    None,
                )
                .results,
            );
            let receipts = recorder.into_transaction().steps;
            if replace_parent {
                fs::rename(root.join("project"), root.join("original")).unwrap();
                fs::create_dir_all(root.join("project/sub")).unwrap();
            }

            assert!(matches!(
                controller.on_apply_finished_with_receipts(report, &receipts),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .find_map(|command| match command {
                    EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                    _ => None,
                });
            if replace_parent {
                assert!(edited.is_none());
            } else {
                let SaveFlowResult::ShowPlan { plan: retry, .. } =
                    controller.on_commit(2, &edited.expect("the nested edits should remain dirty"))
                else {
                    panic!("expected a plan containing the interrupted nested edits");
                };
                assert_eq!(retry.ops, pending);
            }
            assert!(root.join("done.txt").is_file());
            assert!(!root.join("project/sub/pending.txt").exists());
        }
    }

    #[test]
    fn partial_save_retries_unchanged_recursive_edits_and_excludes_replaced_descendants() {
        for (replace_descendant, delete_child) in [(false, false), (true, false), (false, true)] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("files");
            for name in ["copy-source", "move-source", "remove-source"] {
                let directory = root.join(name).join("nested");
                fs::create_dir_all(&directory).unwrap();
                fs::write(directory.join("item.txt"), b"same contents").unwrap();
            }
            let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
            let copy = TreePath::parse("copy-source");
            let from = TreePath::parse("move-source");
            let to = TreePath::parse("moved");
            let remove = TreePath::parse("remove-source");
            let mut lines = vec![EditorLine::new("done.txt")];
            for entry in controller.baseline.entries() {
                if entry.path == remove || remove.is_strict_ancestor_of(&entry.path) {
                    continue;
                }
                let path = remap_descendant_path(&entry.path, &from, &to);
                lines.push(entry_to_line(entry, &path));
            }
            for entry in controller.baseline.entries() {
                if entry.path == copy || copy.is_strict_ancestor_of(&entry.path) {
                    let path =
                        remap_descendant_path(&entry.path, &copy, &TreePath::parse("duplicate"));
                    lines.push(entry_to_line(entry, &path));
                }
            }
            assert!(matches!(
                controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { .. }
            ));
            let SaveFlowResult::StartApply { plan, cancel, .. } =
                controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected an approved recursive plan");
            };
            let (apply_now, pending): (Vec<_>, Vec<_>) = plan.ops.into_iter().partition(|op| {
                matches!(op, FsOperation::Create { path, .. } if *path == TreePath::parse("done.txt"))
            });
            assert_eq!(pending.len(), 5);
            let mut report =
                fyler_fsops::apply::apply_plan(&root, &OperationPlan { ops: apply_now });
            assert!(report.all_succeeded());
            cancel.store(true, Ordering::Relaxed);
            report.results.extend(
                fyler_fsops::apply::apply_plan_cancellable(
                    &root,
                    &OperationPlan {
                        ops: pending.clone(),
                    },
                    &HashSet::new(),
                    &cancel,
                    &mut |_| {},
                    None,
                )
                .results,
            );
            if replace_descendant {
                let path = root.join("move-source/nested/item.txt");
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                fs::rename(&path, temp.path().join("original.txt")).unwrap();
                fs::write(&path, b"same contents").unwrap();
                fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            let completed_delete = TreePath::parse("remove-source/nested/item.txt");
            if delete_child {
                // Reproduce the file system after a confirmed child delete
                // without sending the generated file to the real Recycle Bin.
                fs::rename(
                    completed_delete.to_fs_path(&root),
                    temp.path().join("removed-item.txt"),
                )
                .unwrap();
                let result = report.results.iter_mut().find(|item| {
                    matches!(&item.op, FsOperation::Delete { path, .. } if *path == completed_delete)
                }).unwrap();
                result.outcome = OpOutcome::Success;
            }

            assert!(matches!(
                controller.on_apply_finished(report),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .find_map(|command| match command {
                    EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                    _ => None,
                })
                .expect("unchanged recursive edits should remain dirty");
            let SaveFlowResult::ShowPlan { plan: retry, .. } = controller.on_commit(2, &edited)
            else {
                panic!("expected a plan containing the unchanged recursive edits");
            };
            let wanted: Vec<_> = pending.into_iter().filter(|op| {
                !matches!(op, FsOperation::Move { .. } if replace_descendant)
                    && !matches!(op, FsOperation::Delete { path, .. } if delete_child && *path == completed_delete)
            }).collect();
            assert_eq!(retry.ops.len(), wanted.len());
            assert!(wanted.iter().all(|op| retry.ops.contains(op)));
            assert!(root.join("done.txt").is_file());
            assert!(!root.join("duplicate").exists());
            assert_eq!(completed_delete.to_fs_path(&root).is_file(), !delete_child);
        }
    }

    #[test]
    fn partial_save_retries_folder_move_and_only_unfinished_child_deletes() {
        for completed_delete in [false, true] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("files");
            fs::create_dir_all(root.join("old")).unwrap();
            fs::write(root.join("old/keep.txt"), b"keep").unwrap();
            fs::write(root.join("old/remove.txt"), b"remove").unwrap();
            let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
            let from = TreePath::parse("old");
            let to = TreePath::parse("new");
            let child = TreePath::parse("old/remove.txt");
            let mut lines = vec![EditorLine::new("done.txt")];
            lines.extend(
                controller
                    .baseline
                    .entries()
                    .iter()
                    .filter(|entry| entry.path != child)
                    .map(|entry| {
                        entry_to_line(entry, &remap_descendant_path(&entry.path, &from, &to))
                    }),
            );
            assert!(matches!(
                controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { .. }
            ));
            let SaveFlowResult::StartApply { plan, cancel, .. } =
                controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected an approved mixed plan");
            };
            let mut recorder = fyler_fsops::UndoRecorder::new(
                "mixed".into(),
                root.clone(),
                temp.path().join("undo"),
            );
            let report = fyler_fsops::apply::apply_plan_guarded(
                &root,
                &plan,
                &HashSet::new(),
                &cancel,
                &mut |event| {
                    if let fyler_fsops::apply::ApplyEvent::Progress(progress) = event
                        && match progress.current {
                            Some(FsOperation::Move { .. }) => true,
                            Some(FsOperation::Delete { .. }) => !completed_delete,
                            _ => false,
                        }
                    {
                        return Err("Cancelled".into());
                    }
                    Ok(())
                },
                Some(&mut recorder),
            );
            assert_eq!(root.join("old/remove.txt").is_file(), !completed_delete);
            assert!(root.join("done.txt").is_file());
            assert!(matches!(
                controller.on_apply_finished(report),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .find_map(|command| match command {
                    EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                    _ => None,
                })
                .expect("the unfinished edits should remain dirty");
            let SaveFlowResult::ShowPlan { plan: retry, .. } = controller.on_commit(2, &edited)
            else {
                panic!("expected the unfinished recursive move");
            };
            let expected: Vec<_> = plan
                .ops
                .into_iter()
                .filter(|op| match op {
                    FsOperation::Delete { .. } => !completed_delete,
                    FsOperation::Move { .. } => true,
                    _ => false,
                })
                .collect();
            assert_eq!(retry.ops, expected);
        }
    }

    #[test]
    fn partial_save_retries_folder_move_and_only_unfinished_child_renames_and_copies() {
        for (completed_children, replace_copy, omit_receipts) in [
            (0, false, false),
            (1, false, false),
            (2, false, false),
            (2, true, false),
            (2, false, true),
        ] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("files");
            fs::create_dir_all(root.join("old")).unwrap();
            fs::write(root.join("old/a.txt"), b"rename").unwrap();
            fs::write(root.join("old/b.txt"), b"copy").unwrap();
            let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
            let mut lines = vec![EditorLine::new("done.txt")];
            for (original, desired) in [
                ("old", "new"),
                ("old/a.txt", "new/renamed.txt"),
                ("old/b.txt", "new/b.txt"),
                ("old/b.txt", "new/copied.txt"),
            ] {
                let entry = controller
                    .baseline
                    .get_by_path(&TreePath::parse(original))
                    .unwrap();
                lines.push(entry_to_line(entry, &TreePath::parse(desired)));
            }
            assert!(matches!(
                controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { .. }
            ));
            let SaveFlowResult::StartApply { plan, cancel, .. } =
                controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected an approved folder move with child edits");
            };
            assert_eq!(plan.ops.len(), 4);
            let mut recorder = fyler_fsops::UndoRecorder::new(
                "mixed".into(),
                root.clone(),
                temp.path().join("undo"),
            );
            let mut children_started = 0;
            let report = fyler_fsops::apply::apply_plan_guarded(
                &root,
                &plan,
                &HashSet::new(),
                &cancel,
                &mut |event| {
                    if let fyler_fsops::apply::ApplyEvent::Progress(progress) = event {
                        match progress.current {
                            Some(FsOperation::Move { from, .. })
                                if from == TreePath::parse("old") =>
                            {
                                return Err("Cancelled before folder move".into());
                            }
                            Some(FsOperation::Move { .. } | FsOperation::Copy { .. }) => {
                                if children_started == completed_children {
                                    return Err("Cancelled before child edit".into());
                                }
                                children_started += 1;
                            }
                            _ => {}
                        }
                    }
                    Ok(())
                },
                Some(&mut recorder),
            );
            let mut receipts = recorder.into_transaction().steps;
            if replace_copy {
                let copy = root.join("old/copied.txt");
                let modified = fs::metadata(&copy).unwrap().modified().unwrap();
                fs::rename(&copy, temp.path().join("original-copy")).unwrap();
                fs::write(&copy, b"copy").unwrap();
                fs::File::options()
                    .write(true)
                    .open(copy)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
            }
            if omit_receipts {
                receipts.clear();
            }
            assert_eq!(
                report
                    .results
                    .iter()
                    .filter(|result| matches!(result.outcome, OpOutcome::Success))
                    .count(),
                1 + completed_children
            );
            let expected: Vec<_> = report
                .results
                .iter()
                .filter(|result| !matches!(result.outcome, OpOutcome::Success))
                .map(|result| result.op.clone())
                .collect();
            assert!(matches!(
                controller.on_apply_finished_with_receipts(report, &receipts),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .find_map(|command| match command {
                    EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                    _ => None,
                });
            assert!(root.join("old").is_dir());
            assert!(!root.join("new").exists());
            if replace_copy || omit_receipts {
                assert!(edited.is_none());
            } else {
                let SaveFlowResult::ShowPlan { plan: retry, .. } = controller.on_commit(
                    2,
                    &edited.expect("the pending folder move should remain dirty"),
                ) else {
                    panic!("expected a plan for the pending edits");
                };
                assert_eq!(retry.ops, expected);
            }
        }
    }

    #[test]
    fn partial_save_retries_child_edits_at_the_verified_moved_folder() {
        for (failed_child, replace_folder, shared_source) in [
            ("rename", false, false),
            ("copy", false, false),
            ("copy", true, false),
            ("copy", false, true),
        ] {
            let temp = tempdir().unwrap();
            let root = temp.path().join("files");
            fs::create_dir_all(root.join("old/sub")).unwrap();
            fs::write(root.join("old/sub/a.txt"), b"rename").unwrap();
            fs::write(root.join("old/sub/b.txt"), b"copy").unwrap();
            let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
            let lines: Vec<_> = [
                ("old", "new"),
                ("old/sub", "new/sub"),
                ("old/sub/a.txt", "new/sub/renamed.txt"),
                ("old/sub/b.txt", "new/sub/b.txt"),
                (
                    if shared_source {
                        "old/sub/a.txt"
                    } else {
                        "old/sub/b.txt"
                    },
                    "new/sub/copied.txt",
                ),
            ]
            .into_iter()
            .map(|(original, desired)| {
                let entry = controller
                    .baseline
                    .get_by_path(&TreePath::parse(original))
                    .unwrap();
                entry_to_line(entry, &TreePath::parse(desired))
            })
            .collect();
            assert!(matches!(
                controller.on_commit(1, &lines),
                SaveFlowResult::ShowPlan { .. }
            ));
            let SaveFlowResult::StartApply { plan, cancel, .. } =
                controller.on_choice(ConfirmChoice::Approve)
            else {
                panic!("expected the folder move and child edits");
            };
            let mut recorder = fyler_fsops::UndoRecorder::new(
                "mixed".into(),
                root.clone(),
                temp.path().join("undo"),
            );
            let report = fyler_fsops::apply::apply_plan_guarded(
                &root,
                &plan,
                &HashSet::new(),
                &cancel,
                &mut |event| {
                    if let fyler_fsops::apply::ApplyEvent::BeforeChange { index, .. } = event {
                        let skipped = match &plan.ops[index] {
                            FsOperation::Move { from, .. } => {
                                failed_child == "rename"
                                    && *from == TreePath::parse("old/sub/a.txt")
                            }
                            FsOperation::Copy { .. } => failed_child == "copy",
                            _ => false,
                        };
                        if skipped {
                            return Err("Skip one child operation".into());
                        }
                    }
                    Ok(())
                },
                Some(&mut recorder),
            );
            assert_eq!(report.results.len(), 3);
            assert!(matches!(
                report.results.last().unwrap().outcome,
                OpOutcome::Success
            ));
            assert!(!root.join("old").exists());
            if replace_folder {
                fs::rename(root.join("new"), temp.path().join("original")).unwrap();
                fs::create_dir_all(root.join("new/sub")).unwrap();
                fs::write(root.join("new/sub/b.txt"), b"copy").unwrap();
                fs::write(root.join("new/sub/renamed.txt"), b"rename").unwrap();
            }
            let receipts = recorder.into_transaction().steps;
            assert!(matches!(
                controller.on_apply_finished_with_receipts(report, &receipts),
                SaveFlowResult::ShowReport(_)
            ));
            let edited = engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .find_map(|command| match command {
                    EditorCommand::ReconcileWithEdits { edited, .. } => Some(edited.clone()),
                    _ => None,
                });
            if replace_folder {
                assert!(edited.is_none());
                continue;
            }
            let SaveFlowResult::ShowPlan { plan: retry, .. } = controller.on_commit(
                2,
                &edited.expect("the skipped child should remain dirty at the new path"),
            ) else {
                panic!("expected one child edit to retry");
            };
            assert_eq!(retry.ops.len(), 1);
            if failed_child == "rename" {
                assert!(matches!(&retry.ops[0], FsOperation::Move { from, to, .. }
                    if *from == TreePath::parse("new/sub/a.txt") && *to == TreePath::parse("new/sub/renamed.txt")));
            } else {
                let source = if shared_source {
                    "new/sub/renamed.txt"
                } else {
                    "new/sub/b.txt"
                };
                assert!(matches!(&retry.ops[0], FsOperation::Copy { from, to, .. }
                    if *from == TreePath::parse(source) && *to == TreePath::parse("new/sub/copied.txt")));
            }
        }
    }

    #[test]
    fn cancel_while_applying_sets_worker_flag_and_keeps_applying() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"content").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        let (_, _, cancel) = begin_rename_apply(&mut controller);

        let result = controller.on_choice(ConfirmChoice::Cancel);

        assert_eq!(result, SaveFlowResult::ApplyCancelRequested);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(controller.is_applying());
    }

    #[test]
    fn approve_while_applying_is_ignored() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"content").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        let (_, _, cancel) = begin_rename_apply(&mut controller);

        let result = controller.on_choice(ConfirmChoice::Approve);

        assert_eq!(result, SaveFlowResult::Ignored);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(controller.is_applying());
    }

    #[test]
    fn indexed_save_rejects_a_same_name_replacement_before_any_review() {
        let root = tempdir().unwrap();
        let selected = root.path().join("a.txt");
        fs::write(&selected, "selected generated object").unwrap();
        let item = fyler_fsops::identity::capture_identity(&selected).unwrap();
        let parent = super::super::save_recovery::capture_root(root.path()).unwrap();
        let (mut flow, _) = controller(root.path());
        flow.bind_indexed_edit(std::ffi::OsStr::new("a.txt"), item, parent)
            .unwrap();
        fs::rename(&selected, root.path().join("selected-still-exists.txt")).unwrap();
        fs::write(&selected, "same name but not the object chosen").unwrap();
        let result = flow.on_commit(1, &lines(&["/001 renamed.txt"]));
        assert!(
            matches!(result, SaveFlowResult::ShowValidationErrors(errors)
            if matches!(errors.as_slice(), [ValidateError::IndexedSourceChanged { path }] if path == &TreePath::parse("a.txt")))
        );
        assert_eq!(
            fs::read_to_string(selected).unwrap(),
            "same name but not the object chosen"
        );
        assert!(!root.path().join("renamed.txt").exists());
    }

    #[test]
    fn clean_u_stages_inverse_until_write_and_cancel_keeps_draft() {
        let root = tempdir().unwrap();
        let path = root.path().join("created.txt");
        fs::write(&path, "content").unwrap();
        let (mut flow, engine) = scanned_controller(root.path(), ScanOptions::default());
        let transaction = undo_transaction_for_existing_file(root.path(), "created.txt");
        let clean = flow.visible_lines();
        flow.stage_undo(&transaction, 10).unwrap();
        assert!(flow.has_undo_draft());
        assert!(flow.is_idle());
        assert!(path.exists());
        assert!(engine.commands.lock().unwrap().iter().any(|command|
            matches!(command, EditorCommand::StageUndo { changedtick: 10, expected, edited }
                if *expected == clean && edited.is_empty())));
        assert!(matches!(
            flow.on_commit(11, &lines(&["different.txt"])),
            SaveFlowResult::ExternalChangeNotified(_)
        ));
        assert!(path.exists());
        assert!(matches!(flow.on_commit(12, &lines(&[""])),
            SaveFlowResult::ShowUndoPlan { transaction: actual, .. } if actual == transaction));
        assert!(path.exists());
        assert!(matches!(
            flow.on_choice(ConfirmChoice::Cancel),
            SaveFlowResult::UndoCancelled { .. }
        ));
        assert!(flow.has_undo_draft());
        assert_eq!(flow.on_commit(13, &clean), SaveFlowResult::NoChanges);
        assert!(!flow.has_undo_draft());
        assert!(path.exists());
    }

    #[test]
    fn refused_stage_does_not_turn_a_normal_edit_into_an_undo_draft() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("created.txt"), "content").unwrap();
        let (mut flow, _) = scanned_controller(root.path(), ScanOptions::default());
        let draft = flow
            .prepare_undo_draft(&undo_transaction_for_existing_file(
                root.path(),
                "created.txt",
            ))
            .unwrap();
        assert!(
            flow.install_undo_draft(draft, 1, |_, _, _| Ok(false))
                .is_err()
        );
        assert!(!flow.has_undo_draft());
        assert!(matches!(
            flow.on_commit(2, &lines(&["/001 renamed.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));
    }

    #[test]
    fn undo_draft_rechecks_original_receipt_before_save() {
        let root = tempdir().unwrap();
        let path = root.path().join("created.txt");
        fs::write(&path, "content").unwrap();
        let (mut flow, _) = scanned_controller(root.path(), ScanOptions::default());
        flow.stage_undo(
            &undo_transaction_for_existing_file(root.path(), "created.txt"),
            1,
        )
        .unwrap();
        fs::write(&path, "changed external contents").unwrap();
        assert!(matches!(
            flow.on_commit(2, &lines(&[""])),
            SaveFlowResult::ExternalChangeNotified(_)
        ));
        assert!(flow.has_undo_draft());
        assert!(flow.is_idle());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "changed external contents"
        );
    }

    #[test]
    fn undo_draft_rejects_partial_preflight_readiness() {
        let root = tempdir().unwrap();
        let stale_path = root.path().join("stale.txt");
        let ready_path = root.path().join("ready.txt");
        fs::write(&stale_path, "original").unwrap();
        fs::write(&ready_path, "ready").unwrap();
        let (mut flow, _) = scanned_controller(root.path(), ScanOptions::default());
        let mut transaction = undo_transaction_for_existing_file(root.path(), "stale.txt");
        transaction.steps.push(UndoStep::RemoveCreated {
            post: fyler_fsops::identity::capture_fingerprint(&ready_path).unwrap(),
            path: ready_path,
            identity: None,
        });
        flow.stage_undo(&transaction, 1).unwrap();
        fs::write(&stale_path, "externally changed").unwrap();

        assert!(matches!(
            flow.request_undo(transaction),
            SaveFlowResult::ExternalChangeNotified(message)
                if message.contains("Undo draft is no longer valid")
        ));
        assert!(flow.has_undo_draft());
        assert!(flow.is_idle());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires a compatible nvim executable"]
    async fn real_neovim_clean_u_stages_deleted_file_and_write_restores_original_bytes()
    -> anyhow::Result<()> {
        use fyler_core::editor::{EditorEvent, Key, KeyInput};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;
        let root = tempdir()?;
        let backups = tempdir()?;
        let path = root.path().join("deleted.txt");
        fs::write(&path, "original contents")?;
        let backup = fyler_fsops::backup::backup_entry(&path, backups.path(), 0)?;
        fs::remove_file(&path)?;
        fs::write(root.path().join("kept.txt"), "kept")?;
        let transaction = UndoTransaction {
            id: "deleted".into(),
            root: root.path().to_path_buf(),
            steps: vec![UndoStep::RestoreDeleted {
                path: path.clone(),
                backup,
                recycled_from: None,
            }],
            backup_dir: Some(backups.path().to_path_buf()),
        };
        let executable = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let (engine, mut events) =
            NvimEngine::start(NvimConfig::new(executable, root.path().to_path_buf())).await?;
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids)?;
        let mut flow =
            SaveController::new(root.path().to_path_buf(), ids, baseline, engine.clone());
        engine.set_initial_lines(flow.visible_lines())?;
        let timeout = Duration::from_secs(4);
        tokio::time::timeout(timeout, async {
            while !engine
                .snapshot()
                .lines
                .iter()
                .any(|l| l.text.ends_with("kept.txt"))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let key = |key| {
            engine.send(EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            }))
        };
        key(Key::Char('u'))?;
        let tick = tokio::time::timeout(timeout, async {
            loop {
                if let EditorEvent::UndoStageRequested { changedtick } =
                    events.recv().await.unwrap()
                {
                    break changedtick;
                }
            }
        })
        .await?;
        let draft = flow.prepare_undo_draft(&transaction)?;
        flow.install_undo_draft(draft, tick, |tick, expected, edited| {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(engine.stage_undo_checked(tick, expected, edited))
            })
        })?;
        tokio::time::timeout(timeout, async {
            while !engine.snapshot().dirty
                || !engine
                    .snapshot()
                    .lines
                    .iter()
                    .any(|l| l.text.as_ref() == "deleted.txt")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(flow.is_idle());
        assert!(!path.exists());
        key(Key::Char('u'))?;
        tokio::time::timeout(timeout, async {
            while engine.snapshot().dirty
                || engine
                    .snapshot()
                    .lines
                    .iter()
                    .any(|l| l.text.as_ref() == "deleted.txt")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(!path.exists());
        // Another clean u stages the same original journal, not a new empty file.
        key(Key::Char('u'))?;
        let tick = tokio::time::timeout(timeout, async {
            loop {
                if let EditorEvent::UndoStageRequested { changedtick } =
                    events.recv().await.unwrap()
                {
                    break changedtick;
                }
            }
        })
        .await?;
        let draft = flow.prepare_undo_draft(&transaction)?;
        flow.install_undo_draft(draft, tick, |tick, expected, edited| {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(engine.stage_undo_checked(tick, expected, edited))
            })
        })?;
        tokio::time::timeout(timeout, async {
            while !engine.snapshot().dirty {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        engine.send(EditorCommand::RequestCommit)?;
        let (tick, lines) = tokio::time::timeout(timeout, async {
            loop {
                if let EditorEvent::CommitRequested { changedtick, lines } =
                    events.recv().await.unwrap()
                {
                    break (changedtick, lines);
                }
            }
        })
        .await?;
        assert!(engine.lock_for_commit(tick).await?);
        assert!(matches!(
            flow.on_commit(tick, &lines),
            SaveFlowResult::ShowUndoPlan { .. }
        ));
        assert!(!path.exists());
        let SaveFlowResult::StartUndo {
            transaction,
            cancel,
        } = flow.on_choice(ConfirmChoice::Approve)
        else {
            anyhow::bail!("Expected authorized journal inverse");
        };
        let report = fyler_fsops::apply_undo_cancellable(&transaction, &cancel, &mut |_| {});
        assert!(report.all_succeeded(), "{report:?}");
        assert_eq!(fs::read_to_string(&path)?, "original contents");
        assert!(matches!(
            flow.on_undo_finished(report),
            SaveFlowResult::ShowUndoReport(_)
        ));
        assert!(!flow.has_undo_draft());
        Ok(())
    }

    #[test]
    fn request_undo_ready_transaction_returns_plan_and_locks_buffer() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");

        let result = controller.request_undo(transaction.clone());

        assert!(matches!(
            result,
            SaveFlowResult::ShowUndoPlan {
                transaction: actual,
                statuses
            } if actual == transaction
                && statuses == vec![UndoStepStatus::Ready]
        ));
        assert!(matches!(
            controller.state(),
            SaveState::AwaitingUndoConfirmation { .. }
        ));
        assert_eq!(modifiable_values(&engine), [false]);
    }

    #[test]
    fn request_undo_all_rejected_returns_nothing_left_without_state_change() {
        let temp_root = tempdir().unwrap();
        let (mut controller, engine) = controller(temp_root.path());

        let result = controller.request_undo(rejected_undo_transaction(temp_root.path()));

        assert!(matches!(
            result,
            SaveFlowResult::UndoNothingLeft { reasons } if !reasons.is_empty()
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert!(engine.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn request_undo_while_not_idle_is_ignored() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        assert!(matches!(
            controller.on_commit(1, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");

        let result = controller.request_undo(transaction);

        assert_eq!(result, SaveFlowResult::Ignored);
        assert!(matches!(
            controller.state(),
            SaveState::AwaitingConfirmation { .. }
        ));
    }

    #[test]
    fn approving_undo_starts_worker_and_enters_applying_undo() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        assert!(matches!(
            controller.request_undo(transaction.clone()),
            SaveFlowResult::ShowUndoPlan { .. }
        ));

        let result = controller.on_choice(ConfirmChoice::Approve);

        let SaveFlowResult::StartUndo {
            transaction: actual,
            cancel,
        } = result
        else {
            panic!("StartUndo was not returned after undo approval: {result:?}");
        };
        assert_eq!(actual, transaction);
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(matches!(controller.state(), SaveState::ApplyingUndo { .. }));
    }

    #[test]
    fn canceling_undo_returns_transaction_and_unlocks_buffer() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        assert!(matches!(
            controller.request_undo(transaction.clone()),
            SaveFlowResult::ShowUndoPlan { .. }
        ));

        let result = controller.on_choice(ConfirmChoice::Cancel);

        assert_eq!(
            result,
            SaveFlowResult::UndoCancelled {
                transaction: transaction.clone()
            }
        );
        assert!(matches!(controller.state(), SaveState::Idle));
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn cancel_while_applying_undo_sets_worker_flag_and_keeps_applying() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        assert!(matches!(
            controller.request_undo(transaction),
            SaveFlowResult::ShowUndoPlan { .. }
        ));
        let SaveFlowResult::StartUndo { cancel, .. } = controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("StartUndo was not returned after undo approval");
        };

        let result = controller.on_choice(ConfirmChoice::Cancel);

        assert_eq!(result, SaveFlowResult::ApplyCancelRequested);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(matches!(controller.state(), SaveState::ApplyingUndo { .. }));
    }

    #[test]
    fn undo_finished_all_failed_reports_without_reconcile() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        let step = transaction.steps[0].clone();
        assert!(matches!(
            controller.request_undo(transaction),
            SaveFlowResult::ShowUndoPlan { .. }
        ));
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            SaveFlowResult::StartUndo { .. }
        ));
        let report = undo_report(
            step,
            OpOutcome::Failed {
                error: "stale".to_owned(),
                progress: None,
            },
        );

        let result = controller.on_undo_finished(report.clone());

        assert_eq!(result, SaveFlowResult::ShowUndoReport(report));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert!(
            engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .all(|command| matches!(command, EditorCommand::SetModifiable(_)))
        );
    }

    #[test]
    fn undo_finished_partial_success_reconciles_from_filesystem() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        let step = transaction.steps[0].clone();
        assert!(matches!(
            controller.request_undo(transaction),
            SaveFlowResult::ShowUndoPlan { .. }
        ));
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            SaveFlowResult::StartUndo { .. }
        ));
        let report = undo_report(step, OpOutcome::Success);

        let result = controller.on_undo_finished(report.clone());

        assert_eq!(result, SaveFlowResult::ShowUndoReport(report));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert!(engine.commands.lock().unwrap().iter().any(|command| {
            matches!(command, EditorCommand::SetLines { lines, .. }
                if lines.iter().any(|line| line.text.ends_with("created.txt")))
        }));
    }

    #[test]
    fn external_change_during_undo_confirmation_invalidates_and_returns_transaction() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        assert!(matches!(
            controller.request_undo(transaction.clone()),
            SaveFlowResult::ShowUndoPlan { .. }
        ));
        fs::write(temp_root.path().join("external.txt"), b"external").unwrap();

        let result = controller.on_external_change(&BTreeSet::new());

        assert!(matches!(
            result,
            SaveFlowResult::UndoInvalidated {
                transaction: actual,
                message
            } if actual == transaction && message.contains("Undo was cancelled")
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert_eq!(modifiable_values(&engine), [false, true]);
    }

    #[test]
    fn undo_flow_sends_only_modifiable_and_set_lines_commands_to_engine() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("created.txt"), b"content").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        let transaction = undo_transaction_for_existing_file(temp_root.path(), "created.txt");
        let step = transaction.steps[0].clone();
        assert!(matches!(
            controller.request_undo(transaction),
            SaveFlowResult::ShowUndoPlan { .. }
        ));
        assert!(matches!(
            controller.on_choice(ConfirmChoice::Approve),
            SaveFlowResult::StartUndo { .. }
        ));
        let report = undo_report(step, OpOutcome::Success);

        let result = controller.on_undo_finished(report);

        assert!(matches!(result, SaveFlowResult::ShowUndoReport(_)));
        assert!(engine.commands.lock().unwrap().iter().all(|command| {
            matches!(
                command,
                EditorCommand::SetModifiable(_) | EditorCommand::SetLines { .. }
            )
        }));
    }

    #[test]
    fn commit_while_applying_is_ignored() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"content").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        begin_rename_apply(&mut controller);

        let result = controller.on_commit(2, &lines(&["/001 c.txt"]));

        assert_eq!(result, SaveFlowResult::Ignored);
        assert!(controller.is_applying());
        assert!(temp_root.path().join("a.txt").is_file());
        assert!(!temp_root.path().join("b.txt").exists());
        assert!(!temp_root.path().join("c.txt").exists());
    }

    #[test]
    fn external_change_replaces_clean_buffer_and_updates_baseline() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        fs::write(temp_root.path().join("b.txt"), b"b").unwrap();

        let result = controller.on_external_change(&BTreeSet::new());

        assert_eq!(result, SaveFlowResult::ExternalChanged);
        assert!(
            controller
                .baseline
                .entries()
                .iter()
                .any(|entry| entry.path == TreePath::parse("b.txt"))
        );
        let commands = engine.commands.lock().unwrap();
        assert!(matches!(
            commands.as_slice(),
            [EditorCommand::SetLines { lines, .. }]
                if lines.iter().any(|line| line.text.ends_with("b.txt"))
        ));
    }

    #[test]
    fn missing_root_goes_offline_preserves_view_and_reconnects() {
        let parent = tempdir().unwrap();
        let root = parent.path().join("root");
        let parked = parent.path().join("parked");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
        let before_entries = controller.baseline.entries().to_vec();
        let before_lines = controller.visible_lines();
        fs::rename(&root, &parked).unwrap();

        let result = controller.on_external_change(&BTreeSet::new());

        assert!(matches!(result, SaveFlowResult::WentOffline(_)));
        assert!(controller.is_offline());
        assert_eq!(controller.baseline.entries(), before_entries);
        assert_eq!(controller.visible_lines(), before_lines);
        assert_eq!(modifiable_values(&engine), [false]);
        assert!(matches!(
            controller.on_commit(1, &before_lines),
            SaveFlowResult::OfflineRejected(message) if message.contains("offline or unreachable")
        ));

        fs::rename(&parked, &root).unwrap();
        assert!(matches!(
            controller.retry_offline(),
            SaveFlowResult::Reconnected(message) if message.contains(root.to_string_lossy().as_ref())
        ));
        assert!(!controller.is_offline());
        let commands = engine.commands.lock().unwrap();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, EditorCommand::SetLines { .. }))
        );
        assert!(matches!(
            commands.last(),
            Some(EditorCommand::SetModifiable(true))
        ));
    }

    #[test]
    fn reconnect_refuses_a_replacement_at_the_same_path() {
        let parent = tempdir().unwrap();
        let root = parent.path().join("root");
        let parked = parent.path().join("parked");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"approved").unwrap();
        let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
        let before = controller.visible_lines();
        engine.set_dirty(true);

        fs::rename(&root, &parked).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"replacement").unwrap();
        assert!(matches!(
            controller.on_commit(1, &before),
            SaveFlowResult::WentOffline(_)
        ));
        assert!(matches!(
            controller.retry_offline(),
            SaveFlowResult::Ignored
        ));
        assert!(controller.is_offline());
        assert_eq!(controller.visible_lines(), before);
        assert!(engine.snapshot().dirty);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"replacement");

        fs::rename(&root, parent.path().join("replacement")).unwrap();
        fs::rename(&parked, &root).unwrap();
        assert!(matches!(
            controller.retry_offline(),
            SaveFlowResult::Reconnected(_)
        ));
        assert!(engine.snapshot().dirty);
    }

    #[test]
    fn dirty_reconnect_updates_baseline_without_replacing_buffer() {
        let parent = tempdir().unwrap();
        let root = parent.path().join("root");
        let parked = parent.path().join("parked");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        let (mut controller, engine) = scanned_controller(&root, ScanOptions::default());
        fs::rename(&root, &parked).unwrap();
        assert!(matches!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::WentOffline(_)
        ));
        engine.commands.lock().unwrap().clear();
        engine.set_dirty(true);
        fs::write(parked.join("b.txt"), b"b").unwrap();
        fs::rename(&parked, &root).unwrap();

        assert!(matches!(
            controller.retry_offline(),
            SaveFlowResult::Reconnected(_)
        ));
        assert!(
            controller
                .baseline
                .entries()
                .iter()
                .any(|entry| entry.path == TreePath::parse("b.txt"))
        );
        assert!(
            engine
                .commands
                .lock()
                .unwrap()
                .iter()
                .all(|command| !matches!(command, EditorCommand::SetLines { .. }))
        );
    }

    #[test]
    fn scan_health_message_is_aggregated_until_incomplete_set_changes() {
        let (mut controller, _) = controller("C:/test-root");
        controller.baseline.insert(BaselineEntry {
            id: EntryId(2),
            path: TreePath::parse("blocked"),
            kind: EntryKind::Dir,
        });
        controller.baseline.mark_incomplete(
            TreePath::parse("blocked"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );

        let first = controller.take_scan_health_message().unwrap();
        assert_eq!(first.0, fyler_core::editor::MessageKind::Warn);
        assert!(first.1.contains("1 location could not be fully read"));
        assert!(controller.take_scan_health_message().is_none());

        let mut recovered = BaselineTree::new(controller.root.clone());
        recovered.insert(BaselineEntry {
            id: EntryId(1),
            path: TreePath::parse("a.txt"),
            kind: EntryKind::File,
        });
        controller.baseline = recovered;
        assert_eq!(
            controller.take_scan_health_message(),
            Some((
                fyler_core::editor::MessageKind::Info,
                "All locations are readable again".to_owned()
            ))
        );
        assert!(controller.take_scan_health_message().is_none());
    }

    #[test]
    fn incomplete_probe_pauses_while_dirty() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("blocked")).unwrap();
        let mut ids = IdAllocator::new();
        let mut baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids).unwrap();
        baseline.mark_incomplete(
            TreePath::parse("blocked"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );
        let engine = Arc::new(RecordingEngine::default());
        let controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );

        assert_eq!(
            controller.incomplete_probe_paths(),
            Some(BTreeSet::from([root.path().join("blocked")]))
        );
        engine.set_dirty(true);
        assert!(controller.incomplete_probe_paths().is_none());
    }

    #[test]
    fn incomplete_probe_reports_recovery_once() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("blocked")).unwrap();
        fs::write(root.path().join("blocked/kept.txt"), b"kept").unwrap();
        let mut ids = IdAllocator::new();
        let mut baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids).unwrap();
        baseline.mark_incomplete(
            TreePath::parse("blocked"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        assert_eq!(
            controller.take_scan_health_message().unwrap().0,
            fyler_core::editor::MessageKind::Warn
        );

        let paths = controller.incomplete_probe_paths().unwrap();
        assert_eq!(
            controller.on_external_change(&paths),
            SaveFlowResult::NoChanges
        );
        assert_eq!(
            controller.take_scan_health_message(),
            Some((
                fyler_core::editor::MessageKind::Info,
                "All locations are readable again".to_owned()
            ))
        );
        assert!(controller.take_scan_health_message().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn incomplete_probe_is_silent_while_directory_remains_incomplete() {
        use std::os::unix::ffi::OsStringExt;

        let root = tempdir().unwrap();
        fs::write(
            root.path()
                .join(std::ffi::OsString::from_vec(vec![b'x', 0xff])),
            b"unrepresentable",
        )
        .unwrap();
        let (mut controller, engine) = scanned_controller(root.path(), ScanOptions::default());
        assert_eq!(
            controller.take_scan_health_message().unwrap().0,
            fyler_core::editor::MessageKind::Warn
        );
        engine.commands.lock().unwrap().clear();

        let paths = controller.incomplete_probe_paths().unwrap();
        assert_eq!(
            controller.on_external_change(&paths),
            SaveFlowResult::NoChanges
        );
        assert!(controller.take_scan_health_message().is_none());
        assert!(engine.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn changing_root_clears_offline_state_and_restores_editing() {
        let (mut controller, engine) = controller("C:/old-root");
        controller.offline = Some("unreachable".to_owned());
        let new_root = PathBuf::from("C:/new-root");
        let new_baseline = BaselineTree::new(new_root.clone());

        controller
            .change_root_preserving_allocator(new_root, new_baseline)
            .unwrap();

        assert!(!controller.is_offline());
        assert_eq!(modifiable_values(&engine), [true]);
    }

    #[test]
    fn external_change_does_not_replace_dirty_buffer_or_baseline() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        engine.set_dirty(true);
        fs::write(temp_root.path().join("b.txt"), b"b").unwrap();

        let result = controller.on_external_change(&BTreeSet::new());

        assert!(matches!(
            result,
            SaveFlowResult::ExternalChangeNotified(ref message)
                if message.contains("Files changed externally")
        ));
        assert!(
            controller
                .baseline
                .entries()
                .iter()
                .all(|entry| entry.path != TreePath::parse("b.txt"))
        );
        assert!(engine.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn external_change_matching_baseline_is_ignored() {
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, engine) = controller(temp_root.path());

        let result = controller.on_external_change(&BTreeSet::new());

        assert_eq!(result, SaveFlowResult::NoChanges);
        assert!(engine.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn metadata_only_external_change_refreshes_visible_file_info() {
        let temp_root = tempdir().unwrap();
        let file = temp_root.path().join("a.txt");
        fs::write(&file, b"a").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        fs::write(&file, b"longer content").unwrap();
        let changed_paths = BTreeSet::from([file]);

        let result = controller.on_external_change(&changed_paths);

        assert_eq!(result, SaveFlowResult::NoChanges);
        let id = controller.baseline.entries()[0].id;
        assert_eq!(
            controller.visible_file_infos().get(&id).unwrap().size,
            Some(14)
        );
        assert!(engine.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn external_mtime_change_resorts_date_order_and_sends_lines() {
        // WindowsのSetFileTimeは書き込みアクセスのハンドルを要求するため、
        // File::open(読み取り専用)ではAccess deniedになる。
        fn set_mtime(path: &Path, secs: u64) {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        }

        let temp_root = tempdir().unwrap();
        let first = temp_root.path().join("a.txt");
        let second = temp_root.path().join("b.txt");
        fs::write(&first, b"a").unwrap();
        fs::write(&second, b"b").unwrap();
        set_mtime(&first, 10);
        set_mtime(&second, 20);
        let options = ScanOptions {
            key: SortKey::Date,
            sort: SortOrder::Mixed,
            ..ScanOptions::default()
        };
        let (mut controller, engine) = scanned_controller(temp_root.path(), options);
        set_mtime(&first, 30);

        let result = controller.on_external_change(&BTreeSet::from([first]));

        assert_eq!(result, SaveFlowResult::ExternalChanged);
        let commands = engine.commands.lock().unwrap();
        assert!(matches!(
            commands.as_slice(),
            [EditorCommand::SetLines { lines, .. }]
                if lines.len() == 2
                    && lines[0].text.ends_with("b.txt")
                    && lines[1].text.ends_with("a.txt")
        ));
    }

    #[test]
    fn external_change_during_confirmation_invalidates_plan_and_blocks_approve() {
        // 確認ダイアログ表示中に実FSが変わると、表示中のplanは古いbaseline前提。
        // 承認済みとして実行せず破棄し、Idleへ戻す(その後のApproveは無効)。
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, engine) = controller(temp_root.path());
        assert!(matches!(
            controller.on_commit(1, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));
        fs::write(temp_root.path().join("c.txt"), b"c").unwrap();

        let result = controller.on_external_change(&BTreeSet::new());

        assert!(matches!(
            &result,
            SaveFlowResult::PlanInvalidated(message)
                if message.contains("Save was cancelled because files changed externally")
        ));
        assert!(matches!(controller.state(), SaveState::Idle));
        assert_eq!(modifiable_values(&engine), [false, true]);
        assert_eq!(
            controller.on_choice(ConfirmChoice::Approve),
            SaveFlowResult::Ignored
        );
        assert!(temp_root.path().join("a.txt").exists());
        assert!(!temp_root.path().join("b.txt").exists());
    }

    #[test]
    fn external_change_event_matching_baseline_keeps_confirmation_approvable() {
        // 実FSがbaselineと一致するままの外部変更イベント(誤検知)では
        // planを破棄せず、ダイアログはそのまま承認可能。
        let temp_root = tempdir().unwrap();
        fs::write(temp_root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, _) = controller(temp_root.path());
        assert!(matches!(
            controller.on_commit(1, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));

        let result = controller.on_external_change(&BTreeSet::new());

        assert_eq!(result, SaveFlowResult::NoChanges);
        assert!(matches!(
            controller.state(),
            SaveState::AwaitingConfirmation { .. }
        ));
        let start = controller.on_choice(ConfirmChoice::Approve);
        let SaveFlowResult::StartApply {
            plan,
            overwrites,
            cancel,
            ..
        } = start
        else {
            panic!("StartApply was not returned after approval");
        };
        assert!(matches!(controller.state(), SaveState::Applying { .. }));
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(temp_root.path().join("a.txt").exists());
        assert!(!temp_root.path().join("b.txt").exists());
        let report =
            fyler_fsops::apply::apply_plan_with_overwrites(temp_root.path(), &plan, &overwrites);
        assert!(matches!(
            controller.on_apply_finished(report),
            SaveFlowResult::ShowReport(report) if report.all_succeeded()
        ));
        assert!(temp_root.path().join("b.txt").exists());
    }

    #[test]
    fn resolve_line_uses_embedded_id_and_current_baseline() {
        let (controller, _) = controller("C:/test-root");
        let id = controller.baseline.entries()[0].id;
        let buffer_lines = lines(&[
            "保存前の新規行.txt",
            &format!(
                "{}edited-name.txt",
                fyler_core::grammar::format_id_prefix(id)
            ),
            "/999 missing.txt",
        ]);

        assert_eq!(controller.resolve_line(&buffer_lines, 0), None);
        assert_eq!(
            controller.resolve_line(&buffer_lines, 1),
            Some((TreePath::parse("a.txt"), EntryKind::File))
        );
        assert_eq!(controller.resolve_line(&buffer_lines, 2), None);
        assert_eq!(controller.resolve_line(&buffer_lines, 3), None);
    }

    #[test]
    fn find_top_level_line_ignores_children_and_missing_names() {
        let (controller, _) = hierarchy_controller("C:/test-root");

        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("a")),
            Some(0)
        );
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("top.txt")),
            Some(4)
        );
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("nested")),
            None
        );
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("missing")),
            None
        );
    }

    #[test]
    fn find_top_level_line_matches_visible_baseline_paths() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.baseline.insert(BaselineEntry {
            id: EntryId(99),
            path: TreePath::parse(" leading"),
            kind: EntryKind::File,
        });

        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new(" leading")),
            Some(5)
        );
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("leaf.txt")),
            None
        );
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("top.txt")),
            Some(4)
        );

        controller.context.collapsed_dirs.insert(EntryId(1));
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("top.txt")),
            Some(1)
        );

        controller.context.projection = Some(Arc::new(fyler_core::tree::Projection {
            editable: HashSet::from([EntryId(5)]),
            ..Default::default()
        }));
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new(" leading")),
            None
        );
        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("top.txt")),
            Some(0)
        );
    }

    #[test]
    fn visible_file_infos_excludes_collapsed_descendants_and_restores_them_after_expand() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("directory")).unwrap();
        fs::write(root.path().join("directory").join("child.txt"), b"child").unwrap();
        fs::write(root.path().join("file.txt"), b"content").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids).unwrap();
        let directory_id = baseline
            .entries()
            .iter()
            .find(|entry| entry.path == TreePath::parse("directory"))
            .unwrap()
            .id;
        let child_id = baseline
            .entries()
            .iter()
            .find(|entry| entry.path == TreePath::parse("directory/child.txt"))
            .unwrap()
            .id;
        let file_id = baseline
            .entries()
            .iter()
            .find(|entry| entry.path == TreePath::parse("file.txt"))
            .unwrap()
            .id;
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        controller.context.collapsed_dirs.insert(directory_id);

        let collapsed_infos = controller.visible_file_infos();

        assert_eq!(collapsed_infos.len(), 2);
        assert!(collapsed_infos.contains_key(&directory_id));
        assert!(collapsed_infos.contains_key(&file_id));
        assert!(!collapsed_infos.contains_key(&child_id));

        let collapsed_lines = controller.visible_lines();
        assert!(matches!(
            controller.toggle_collapse(&collapsed_lines, 0),
            ToggleCollapseResult::Toggled(_)
        ));
        let expanded_infos = controller.visible_file_infos();
        assert_eq!(expanded_infos.len(), 3);
        assert!(expanded_infos.contains_key(&child_id));
    }

    #[test]
    fn change_root_succeeds_only_while_idle() {
        let (mut controller, _) = controller("C:/old-root");
        let new_root = PathBuf::from("C:/new-root");
        let (new_baseline, _) = baseline(&new_root);

        controller
            .change_root_preserving_allocator(new_root.clone(), new_baseline)
            .unwrap();

        assert_eq!(controller.root, new_root);
        assert_eq!(controller.baseline.root, new_root);
        assert_eq!(
            controller.resolve_line(&lines(&["/001 a.txt"]), 0),
            Some((TreePath::parse("a.txt"), EntryKind::File))
        );

        assert!(matches!(
            controller.on_commit(7, &lines(&["/001 b.txt"])),
            SaveFlowResult::ShowPlan { .. }
        ));
        let rejected_root = PathBuf::from("C:/rejected-root");
        let (rejected_baseline, _) = baseline(&rejected_root);

        assert!(
            controller
                .change_root_preserving_allocator(rejected_root, rejected_baseline)
                .is_err()
        );
        assert_eq!(controller.root, new_root);
        assert!(matches!(
            controller.state(),
            SaveState::AwaitingConfirmation { .. }
        ));
    }

    #[test]
    fn toggle_collapse_removes_descendants_and_expand_restores_them() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let collapsed = match controller.toggle_collapse(&expanded, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected collapse result: {result:?}"),
        };
        assert_eq!(collapsed.len(), 2);
        assert!(collapsed[0].text.ends_with("a/"));
        assert!(collapsed[1].text.ends_with("top.txt"));

        let expanded_again = match controller.toggle_collapse(&collapsed, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected expand result: {result:?}"),
        };
        assert_eq!(expanded_again, expanded);
    }

    #[test]
    fn shallow_baseline_starts_unloaded_directories_collapsed() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("lazy")).unwrap();
        fs::write(root.path().join("lazy").join("child.txt"), b"child").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        let lazy_id = baseline.get_by_path(&TreePath::parse("lazy")).unwrap().id;
        let controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::new(RecordingEngine::default()),
        );

        assert!(controller.collapsed_dirs().contains(&lazy_id));
        assert_eq!(controller.visible_lines().len(), 1);
    }

    #[test]
    fn unloaded_toggle_and_fold_request_load_without_mutating_folds() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let dir = TreePath::parse("a");
        controller.baseline.mark_unloaded(dir.clone());
        let id = controller.baseline.get_by_path(&dir).unwrap().id;
        controller.context.collapsed_dirs.insert(id);
        let visible = controller.visible_lines();

        assert_eq!(
            controller.toggle_collapse(&visible, 0),
            ToggleCollapseResult::NeedsLoad { dir: dir.clone() }
        );
        assert_eq!(
            controller.fold(&visible, 0, FoldOp::Open),
            FoldResult::NeedsLoad { dir: dir.clone() }
        );
        assert_eq!(
            controller.fold(&visible, 0, FoldOp::OpenRecursive),
            FoldResult::NeedsLoadRecursive { dirs: vec![dir] }
        );
        assert!(controller.collapsed_dirs().contains(&id));
    }

    #[test]
    fn incomplete_rejection_remains_unchanged_after_adding_unloaded_results() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let dir = TreePath::parse("a");
        controller
            .baseline
            .mark_incomplete(dir, fyler_core::scanwarn::ScanErrorKind::PermissionDenied);
        controller.collapse_all_dirs();
        let visible = controller.visible_lines();

        assert_eq!(
            controller.toggle_collapse(&visible, 0),
            ToggleCollapseResult::CannotExpandIncomplete
        );
        assert_eq!(
            controller.fold(&visible, 0, FoldOp::OpenRecursive),
            FoldResult::CannotExpandIncomplete
        );
    }

    #[test]
    fn single_directory_load_can_be_installed_and_expanded() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("lazy")).unwrap();
        fs::write(root.path().join("lazy").join("child.txt"), b"child").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::new(RecordingEngine::default()),
        );
        let visible = controller.visible_lines();
        let loaded = {
            let mut ids = controller.ids.lock().unwrap();
            fyler_fsops::scan::load_directory(
                root.path(),
                &TreePath::parse("lazy"),
                &mut ids,
                &controller.baseline,
                &ScanOptions::default(),
            )
            .unwrap()
        };
        controller.replace_baseline_after_load(loaded).unwrap();

        let ToggleCollapseResult::Toggled(lines) = controller.toggle_collapse(&visible, 0) else {
            panic!("loaded directory did not expand");
        };
        assert_eq!(lines.len(), 2);
        assert!(lines[1].text.ends_with("child.txt"));
    }

    #[test]
    fn cancelled_recursive_load_keeps_the_previous_shallow_baseline() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("lazy").join("nested")).unwrap();
        fs::write(
            root.path().join("lazy").join("nested").join("child.txt"),
            b"child",
        )
        .unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        let before = baseline.clone();
        let cancel = AtomicBool::new(true);

        let loaded = fyler_fsops::scan::load_directory_recursive_cancellable(
            root.path(),
            &TreePath::parse("lazy"),
            |_| Ok(ids.allocate()),
            &baseline,
            &ScanOptions::default(),
            |_| {},
            &cancel,
        )
        .unwrap();

        assert!(loaded.is_none());
        assert_eq!(baseline.entries(), before.entries());
        assert_eq!(baseline.unloaded_dirs(), before.unloaded_dirs());
    }

    #[test]
    fn failed_single_load_leaves_directory_unloaded_for_retry() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("lazy")).unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        fs::remove_dir(root.path().join("lazy")).unwrap();

        assert!(
            fyler_fsops::scan::load_directory(
                root.path(),
                &TreePath::parse("lazy"),
                &mut ids,
                &baseline,
                &ScanOptions::default(),
            )
            .is_err()
        );
        assert!(baseline.is_unloaded(&TreePath::parse("lazy")));
    }

    #[test]
    fn offline_retry_preserves_shallow_coverage_instead_of_recursively_expanding() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("lazy")).unwrap();
        fs::write(root.join("lazy").join("child.txt"), b"child").unwrap();
        let mut ids = IdAllocator::new();
        let baseline =
            fyler_fsops::scan::scan_baseline_shallow_with(&root, &mut ids, &ScanOptions::default())
                .unwrap();
        let mut controller = SaveController::new(
            root.clone(),
            ids,
            baseline,
            Arc::new(RecordingEngine::default()),
        );
        let parked = temp.path().join("parked");
        fs::rename(&root, &parked).unwrap();
        assert!(matches!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::WentOffline(_)
        ));
        fs::write(parked.join("lazy").join("new-child.txt"), b"child").unwrap();
        fs::rename(&parked, &root).unwrap();

        assert!(matches!(
            controller.retry_offline(),
            SaveFlowResult::Reconnected(_)
        ));
        assert_eq!(controller.baseline.entries().len(), 1);
        assert!(controller.baseline.is_unloaded(&TreePath::parse("lazy")));
        assert!(
            controller
                .baseline
                .get_by_path(&TreePath::parse("lazy/new-child.txt"))
                .is_none()
        );
    }

    #[test]
    fn shallow_baseline_rolls_unloaded_descendant_git_status_to_visible_ancestor() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("lazy")).unwrap();
        fs::write(root.path().join("lazy").join("child.txt"), b"child").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        let controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::new(RecordingEngine::default()),
        );
        let statuses = HashMap::from([(PathBuf::from("lazy/child.txt"), GitBadge::Added)]);

        // 未ロードの子孫の状態は、表示中の祖先ディレクトリ lazy へ巻き上がる。
        let lazy_id = controller
            .baseline
            .get_by_path(&TreePath::parse("lazy"))
            .unwrap()
            .id;
        assert_eq!(
            controller.map_git_badges(&statuses),
            HashMap::from([(lazy_id, GitBadge::Added)])
        );
        assert_eq!(controller.visible_file_infos().len(), 1);
        assert_eq!(controller.unreadable_count(), 0);
    }

    #[test]
    fn map_git_badges_remaps_collapsed_and_expanded_descendants() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let statuses = HashMap::from([(PathBuf::from("a/nested/leaf.txt"), GitBadge::Modified)]);
        let a_id = controller
            .baseline
            .get_by_path(&TreePath::parse("a"))
            .unwrap()
            .id;
        let leaf_id = controller
            .baseline
            .get_by_path(&TreePath::parse("a/nested/leaf.txt"))
            .unwrap()
            .id;

        assert_eq!(
            controller.map_git_badges(&statuses),
            HashMap::from([(leaf_id, GitBadge::Modified)])
        );

        let visible = controller.visible_lines();
        let FoldResult::Applied { .. } = controller.fold(&visible, 0, FoldOp::Close) else {
            panic!("expected fold to collapse");
        };
        assert_eq!(
            controller.map_git_badges(&statuses),
            HashMap::from([(a_id, GitBadge::Modified)])
        );

        let collapsed = controller.visible_lines();
        let FoldResult::Applied { .. } = controller.fold(&collapsed, 0, FoldOp::OpenRecursive)
        else {
            panic!("expected fold to expand");
        };
        assert_eq!(
            controller.map_git_badges(&statuses),
            HashMap::from([(leaf_id, GitBadge::Modified)])
        );
    }

    #[test]
    fn loaded_incomplete_directory_still_drives_unreadable_modeline_and_marker() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("blocked")).unwrap();
        fs::create_dir(root.path().join("lazy")).unwrap();
        let mut ids = IdAllocator::new();
        let mut baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        baseline.clear_unloaded(&TreePath::parse("blocked"));
        baseline.mark_incomplete(
            TreePath::parse("blocked"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );
        let blocked_id = baseline
            .get_by_path(&TreePath::parse("blocked"))
            .unwrap()
            .id;
        let controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::new(RecordingEngine::default()),
        );

        assert_eq!(controller.unreadable_count(), 1);
        assert_eq!(controller.incomplete_dir_ids(), HashSet::from([blocked_id]));
        assert!(controller.baseline().is_unloaded(&TreePath::parse("lazy")));
    }

    #[test]
    fn incomplete_directory_is_forced_closed_without_polluting_collapsed_context() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.baseline.mark_incomplete(
            TreePath::parse("a"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );

        let visible = controller.visible_lines();

        assert_eq!(visible.len(), 2);
        assert!(visible[0].text.ends_with("a/"));
        assert!(visible[1].text.ends_with("top.txt"));
        assert!(controller.context.collapsed_dirs.is_empty());
        assert_eq!(
            controller.toggle_collapse(&visible, 0),
            ToggleCollapseResult::CannotExpandIncomplete
        );
        assert!(controller.context.collapsed_dirs.is_empty());
    }

    #[test]
    fn fold_rejects_expanding_incomplete_directory() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.baseline.mark_incomplete(
            TreePath::parse("a/nested"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );
        controller.context.collapsed_dirs.insert(EntryId(2));
        let lines = controller.visible_lines();

        assert_eq!(
            controller.fold(&lines, 1, FoldOp::Open),
            FoldResult::CannotExpandIncomplete
        );
        assert_eq!(
            controller.fold(&lines, 0, FoldOp::OpenRecursive),
            FoldResult::CannotExpandIncomplete
        );
        assert_eq!(
            controller.fold(&lines, 0, FoldOp::OpenAll),
            FoldResult::CannotExpandIncomplete
        );
        assert!(controller.context.collapsed_dirs.contains(&EntryId(2)));
    }

    #[test]
    fn close_on_file_collapses_parent_and_moves_cursor() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let (collapsed, cursor_line) = fold_applied(controller.fold(&expanded, 2, FoldOp::Close));

        assert_eq!(cursor_line, Some(1));
        assert!(collapsed[1].text.ends_with("nested/"));
        assert!(
            collapsed
                .iter()
                .all(|line| !line.text.ends_with("leaf.txt"))
        );
        assert_eq!(controller.context.collapsed_dirs, [EntryId(2)].into());
    }

    #[test]
    fn close_on_expanded_dir_collapses_it() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let (collapsed, cursor_line) = fold_applied(controller.fold(&expanded, 0, FoldOp::Close));

        assert_eq!(cursor_line, Some(0));
        assert_eq!(collapsed.len(), 2);
        assert!(collapsed[0].text.ends_with("a/"));
        assert_eq!(controller.context.collapsed_dirs, [EntryId(1)].into());
    }

    #[test]
    fn close_on_collapsed_dir_climbs_to_parent() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();
        let (nested_collapsed, _) = fold_applied(controller.fold(&expanded, 1, FoldOp::Close));

        let (parent_collapsed, cursor_line) =
            fold_applied(controller.fold(&nested_collapsed, 1, FoldOp::Close));

        assert_eq!(cursor_line, Some(0));
        assert_eq!(parent_collapsed.len(), 2);
        assert!(parent_collapsed[0].text.ends_with("a/"));
        assert_eq!(
            controller.context.collapsed_dirs,
            [EntryId(1), EntryId(2)].into()
        );
    }

    #[test]
    fn close_on_top_level_file_is_noop() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        assert_eq!(
            controller.fold(&expanded, 4, FoldOp::Close),
            FoldResult::NoOp
        );
        assert_eq!(controller.visible_lines(), expanded);
    }

    #[test]
    fn open_on_collapsed_dir_expands() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();
        let (nested_collapsed, _) = fold_applied(controller.fold(&expanded, 1, FoldOp::Close));

        let (opened, cursor_line) =
            fold_applied(controller.fold(&nested_collapsed, 1, FoldOp::Open));

        assert_eq!(cursor_line, Some(1));
        assert!(opened.iter().any(|line| line.text.ends_with("leaf.txt")));
        assert!(controller.context.collapsed_dirs.is_empty());
    }

    #[test]
    fn toggle_on_file_closes_parent() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let (collapsed, cursor_line) = fold_applied(controller.fold(&expanded, 3, FoldOp::Toggle));

        assert_eq!(cursor_line, Some(0));
        assert_eq!(collapsed.len(), 2);
        assert_eq!(controller.context.collapsed_dirs, [EntryId(1)].into());
    }

    #[test]
    fn close_recursive_collapses_descendant_dirs() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let (collapsed, cursor_line) =
            fold_applied(controller.fold(&expanded, 0, FoldOp::CloseRecursive));

        assert_eq!(cursor_line, Some(0));
        assert_eq!(collapsed.len(), 2);
        assert_eq!(
            controller.context.collapsed_dirs,
            [EntryId(1), EntryId(2)].into()
        );
    }

    #[test]
    fn reveal_entry_returns_the_correct_line_when_already_visible() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");

        assert_eq!(
            controller.reveal_entry(EntryId(3)),
            RevealResult::AlreadyVisible { line: 2 }
        );
    }

    #[test]
    fn open_recursive_expands_descendant_dirs() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.collapse_all_dirs();
        let collapsed = controller.visible_lines();

        let (opened, cursor_line) =
            fold_applied(controller.fold(&collapsed, 0, FoldOp::OpenRecursive));

        assert_eq!(cursor_line, Some(0));
        assert!(opened.iter().any(|line| line.text.ends_with("leaf.txt")));
        assert!(controller.context.collapsed_dirs.is_empty());
    }

    #[test]
    fn close_all_moves_cursor_to_top_level_ancestor() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let (collapsed, cursor_line) =
            fold_applied(controller.fold(&expanded, 2, FoldOp::CloseAll));

        assert_eq!(cursor_line, Some(0));
        assert_eq!(collapsed.len(), 2);
        assert_eq!(
            controller.context.collapsed_dirs,
            [EntryId(1), EntryId(2)].into()
        );
    }

    #[test]
    fn open_all_clears_and_keeps_cursor_entry() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();
        let (nested_collapsed, _) = fold_applied(controller.fold(&expanded, 1, FoldOp::Close));

        let (opened, cursor_line) =
            fold_applied(controller.fold(&nested_collapsed, 1, FoldOp::OpenAll));

        assert_eq!(cursor_line, Some(1));
        assert_eq!(opened, expanded);
        assert!(controller.context.collapsed_dirs.is_empty());
    }

    #[test]
    fn fold_busy_when_not_idle() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let mut lines = controller.visible_lines();
        lines[4].text = lines[4].text.replace("top.txt", "renamed.txt").into();
        assert!(matches!(
            controller.on_commit(7, &lines),
            SaveFlowResult::ShowPlan { .. }
        ));

        assert_eq!(controller.fold(&lines, 0, FoldOp::Close), FoldResult::Busy);
    }

    #[test]
    fn fold_not_found_for_no_id_line() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");

        assert_eq!(
            controller.fold(&lines(&["new.txt"]), 0, FoldOp::Close),
            FoldResult::NotFound
        );
    }

    #[test]
    fn reveal_entry_expands_one_collapsed_ancestor() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();
        assert!(matches!(
            controller.toggle_collapse(&expanded, 0),
            ToggleCollapseResult::Toggled(_)
        ));

        let RevealResult::Revealed { lines, line } = controller.reveal_entry(EntryId(4)) else {
            panic!("collapsed child was not revealed");
        };

        assert_eq!(line, 3);
        assert_eq!(lines, controller.visible_lines());
        assert!(matches!(
            fyler_core::grammar::split_id_prefix(&lines[line].text),
            PrefixParse::WithId { id: EntryId(4), .. }
        ));
    }

    #[test]
    fn reveal_entry_expands_every_collapsed_ancestor() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.collapse_all_dirs();

        let RevealResult::Revealed { lines, line } = controller.reveal_entry(EntryId(3)) else {
            panic!("deeply collapsed entry was not revealed");
        };

        assert_eq!(line, 2);
        assert_eq!(lines, controller.visible_lines());
        assert!(!controller.context.collapsed_dirs.contains(&EntryId(1)));
        assert!(!controller.context.collapsed_dirs.contains(&EntryId(2)));
        assert!(matches!(
            fyler_core::grammar::split_id_prefix(&lines[line].text),
            PrefixParse::WithId { id: EntryId(3), .. }
        ));
    }

    #[test]
    fn reveal_entry_returns_not_found_without_changing_collapsed_state() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.collapse_all_dirs();
        let collapsed = controller.collapsed_dirs();

        assert_eq!(
            controller.reveal_entry(EntryId(999)),
            RevealResult::NotFound
        );
        assert_eq!(controller.collapsed_dirs(), collapsed);
    }

    #[test]
    fn reveal_entry_returns_busy_during_save_flow() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.collapse_all_dirs();
        let mut edited = controller.visible_lines();
        edited[1].text = edited[1].text.replace("top.txt", "renamed.txt").into();
        assert!(matches!(
            controller.on_commit(7, &edited),
            SaveFlowResult::ShowPlan { .. }
        ));
        let collapsed = controller.collapsed_dirs();

        assert_eq!(controller.reveal_entry(EntryId(3)), RevealResult::Busy);
        assert_eq!(controller.collapsed_dirs(), collapsed);
    }

    #[test]
    fn visible_entries_matches_legacy_filter_for_nested_collapsed_dirs() {
        let (controller, _) = hierarchy_controller("C:/test-root");
        let context = EditContext {
            projection: None,
            collapsed_dirs: [EntryId(1), EntryId(2)].into(),
        };

        assert_eq!(
            baseline_to_lines(&controller.baseline, &context),
            legacy_baseline_to_lines(&controller.baseline, &context)
        );
    }

    #[test]
    fn visible_entries_matches_legacy_filter_after_parent_is_expanded() {
        let (controller, _) = hierarchy_controller("C:/test-root");
        let context = EditContext {
            projection: None,
            collapsed_dirs: [EntryId(2)].into(),
        };

        let actual = baseline_to_lines(&controller.baseline, &context);

        assert_eq!(
            actual,
            legacy_baseline_to_lines(&controller.baseline, &context)
        );
        assert!(actual.iter().any(|line| line.text.ends_with("nested/")));
        assert!(actual.iter().all(|line| !line.text.ends_with("leaf.txt")));
    }

    #[test]
    fn visible_entries_matches_legacy_filter_for_deep_hierarchy() {
        let mut baseline = BaselineTree::new("C:/test-root");
        for (index, (path, kind)) in [
            ("a", EntryKind::Dir),
            ("a/b", EntryKind::Dir),
            ("a/b/c", EntryKind::Dir),
            ("a/b/c/d", EntryKind::Dir),
            ("a/b/c/d/leaf.txt", EntryKind::File),
            ("top.txt", EntryKind::File),
        ]
        .into_iter()
        .enumerate()
        {
            baseline.insert(BaselineEntry {
                id: EntryId(index as u64 + 1),
                path: TreePath::parse(path),
                kind,
            });
        }
        let context = EditContext {
            projection: None,
            collapsed_dirs: [EntryId(3)].into(),
        };

        assert_eq!(
            baseline_to_lines(&baseline, &context),
            legacy_baseline_to_lines(&baseline, &context)
        );
    }

    #[test]
    fn collapse_all_dirs_marks_every_directory_collapsed() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");

        controller.collapse_all_dirs();

        let lines = controller.visible_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].text.ends_with("a/"));
        assert!(lines[1].text.ends_with("top.txt"));
        assert_eq!(
            controller.context.collapsed_dirs,
            [EntryId(1), EntryId(2)].into()
        );
    }
    #[test]
    fn session_directory_paths_restore_fold_and_cursor_hints_without_ids() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        controller.restore_collapsed_paths(&[TreePath::parse("a/nested")]);

        let (collapsed, expanded) = controller.session_directory_state();
        assert_eq!(collapsed, [TreePath::parse("a/nested")]);
        assert_eq!(expanded, [TreePath::parse("a")]);
        assert_eq!(
            controller.visible_line_for_path(&TreePath::parse("a")),
            Some(0)
        );
        assert_eq!(
            controller.visible_line_for_path(&TreePath::parse("a/nested")),
            Some(1)
        );
        assert_eq!(
            controller.visible_line_for_path(&TreePath::parse("a/nested/leaf.txt")),
            None
        );
    }

    #[test]
    fn expanding_directory_reveals_only_one_level() {
        let (mut controller, _) = nested_dirs_controller("C:/test-root");
        controller.collapse_all_dirs();
        let collapsed = controller.visible_lines();

        let expanded_parent = match controller.toggle_collapse(&collapsed, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected parent expand result: {result:?}"),
        };

        assert!(expanded_parent.iter().any(|line| line.text.ends_with("b/")));
        assert!(
            expanded_parent
                .iter()
                .all(|line| !line.text.ends_with("c/"))
        );
    }

    #[test]
    fn parent_collapse_and_reexpand_preserves_expanded_child() {
        let (mut controller, _) = nested_dirs_controller("C:/test-root");
        controller.collapse_all_dirs();
        let collapsed = controller.visible_lines();
        let expanded_parent = match controller.toggle_collapse(&collapsed, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected parent expand result: {result:?}"),
        };
        let expanded_child = match controller.toggle_collapse(&expanded_parent, 1) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected child expand result: {result:?}"),
        };
        assert!(expanded_child.iter().any(|line| line.text.ends_with("c/")));

        let collapsed_parent = match controller.toggle_collapse(&expanded_child, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected parent collapse result: {result:?}"),
        };
        let reexpanded_parent = match controller.toggle_collapse(&collapsed_parent, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected parent re-expand result: {result:?}"),
        };

        assert!(
            reexpanded_parent
                .iter()
                .any(|line| line.text.ends_with("c/"))
        );
        assert!(!controller.context.collapsed_dirs.contains(&EntryId(2)));
    }

    #[test]
    fn toggle_collapse_preserves_nested_collapsed_directory() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let expanded = controller.visible_lines();

        let nested_collapsed = match controller.toggle_collapse(&expanded, 1) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected nested collapse result: {result:?}"),
        };
        assert!(
            nested_collapsed
                .iter()
                .all(|line| !line.text.ends_with("leaf.txt"))
        );

        let parent_collapsed = match controller.toggle_collapse(&nested_collapsed, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected parent collapse result: {result:?}"),
        };
        let parent_expanded = match controller.toggle_collapse(&parent_collapsed, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected parent expand result: {result:?}"),
        };

        assert!(
            parent_expanded
                .iter()
                .any(|line| line.text.ends_with("nested/"))
        );
        assert!(
            parent_expanded
                .iter()
                .any(|line| line.text.ends_with("child.txt"))
        );
        assert!(
            parent_expanded
                .iter()
                .all(|line| !line.text.ends_with("leaf.txt"))
        );
    }

    #[test]
    fn toggle_collapse_rejects_non_directory() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let lines = controller.visible_lines();

        assert_eq!(
            controller.toggle_collapse(&lines, 2),
            ToggleCollapseResult::NotADirectory
        );
        assert_eq!(controller.visible_lines(), lines);
    }

    #[test]
    fn toggle_collapse_rejects_non_idle_save_state() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let mut lines = controller.visible_lines();
        lines[4].text = lines[4].text.replace("top.txt", "renamed.txt").into();
        assert!(matches!(
            controller.on_commit(7, &lines),
            SaveFlowResult::ShowPlan { .. }
        ));

        assert_eq!(
            controller.toggle_collapse(&lines, 0),
            ToggleCollapseResult::Busy
        );
    }

    #[test]
    fn collapsed_directory_rename_builds_only_parent_move() {
        let (mut controller, _) = hierarchy_controller("C:/test-root");
        let lines = controller.visible_lines();
        let mut collapsed = match controller.toggle_collapse(&lines, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected collapse result: {result:?}"),
        };
        collapsed[0].text = collapsed[0].text.replace("a/", "renamed/").into();

        let result = controller.on_commit(7, &collapsed);

        assert_eq!(
            result,
            SaveFlowResult::ShowPlan {
                plan: OperationPlan {
                    ops: vec![FsOperation::Move {
                        id: EntryId(1),
                        from: TreePath::parse("a"),
                        to: TreePath::parse("renamed"),
                    }],
                },
                warnings: Vec::new(),
                overwrites: Vec::new(),
            }
        );
    }

    #[test]
    fn external_change_keeps_existing_collapsed_state() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("a")).unwrap();
        fs::write(root.path().join("a").join("child.txt"), b"child").unwrap();
        fs::write(root.path().join("top.txt"), b"top").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids).unwrap();
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        let expanded = controller.visible_lines();
        let collapsed = match controller.toggle_collapse(&expanded, 0) {
            ToggleCollapseResult::Toggled(lines) => lines,
            result => panic!("unexpected collapse result: {result:?}"),
        };
        assert!(
            collapsed
                .iter()
                .all(|line| !line.text.ends_with("child.txt"))
        );
        fs::write(root.path().join("new.txt"), b"new").unwrap();

        assert_eq!(
            controller.on_external_change(&BTreeSet::new()),
            SaveFlowResult::ExternalChanged
        );

        let commands = engine.commands.lock().unwrap();
        assert!(matches!(
            commands.last(),
            Some(EditorCommand::SetLines { lines, .. })
                if lines.iter().all(|line| !line.text.ends_with("child.txt"))
                    && lines.iter().any(|line| line.text.ends_with("new.txt"))
        ));
    }

    #[test]
    fn toggle_hidden_rescans_and_preserves_the_option() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("visible.txt"), b"visible").unwrap();
        fs::write(root.path().join(".hidden.txt"), b"hidden").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids).unwrap();
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );

        let shown = controller.toggle_hidden().unwrap();
        assert!(controller.scan_options().show_hidden);
        assert!(shown.iter().any(|line| line.text.ends_with(".hidden.txt")));

        let hidden = controller.toggle_hidden().unwrap();
        assert!(!controller.scan_options().show_hidden);
        assert!(
            hidden
                .iter()
                .all(|line| !line.text.ends_with(".hidden.txt"))
        );
    }

    #[test]
    fn toggle_hidden_adds_new_directory_as_collapsed() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join(".hidden")).unwrap();
        fs::write(root.path().join(".hidden").join("child.txt"), b"hidden").unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(root.path(), &mut ids).unwrap();
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        controller.collapse_all_dirs();

        let shown = controller.toggle_hidden().unwrap();

        assert!(shown.iter().any(|line| line.text.ends_with(".hidden/")));
        assert!(shown.iter().all(|line| !line.text.ends_with("child.txt")));
        let hidden_dir = controller
            .baseline
            .entries()
            .iter()
            .find(|entry| entry.path == TreePath::parse(".hidden"))
            .unwrap();
        assert!(controller.context.collapsed_dirs.contains(&hidden_dir.id));
    }

    #[test]
    fn new_controller_forces_unloaded_directories_into_collapsed_context() {
        let root = tempdir().unwrap();
        let mut baseline = BaselineTree::new(root.path());
        baseline.insert(BaselineEntry {
            id: EntryId(7),
            path: TreePath::parse("lazy"),
            kind: EntryKind::Dir,
        });
        baseline.mark_unloaded(TreePath::parse("lazy"));

        let controller = SaveController::new(
            root.path().to_path_buf(),
            IdAllocator::new(),
            baseline,
            Arc::new(RecordingEngine::default()),
        );

        assert_eq!(controller.collapsed_dirs(), [EntryId(7)].into());
    }

    #[test]
    fn watch_tick_inside_unloaded_subtree_enumerates_nothing_and_keeps_baseline() {
        let root = tempdir().unwrap();
        lazy_fixture(root.path());
        let (mut controller, _) = lazy_controller(root.path());
        let before = controller.baseline().clone();

        let (result, enumerated) = enumerate_dirs(|| {
            controller
                .on_external_change(&BTreeSet::from([root.path().join("lazy-00/deep/file.txt")]))
        });

        assert_eq!(result, SaveFlowResult::NoChanges);
        assert!(enumerated.is_empty());
        assert_eq!(controller.baseline(), &before);
    }

    #[test]
    fn sort_and_hidden_rescan_only_loaded_directories() {
        let root = tempdir().unwrap();
        lazy_fixture(root.path());
        let (mut controller, _) = lazy_controller(root.path());
        let expected = [root.path().to_path_buf(), root.path().join("loaded")];

        let (_, sorted_dirs) = enumerate_dirs(|| {
            controller.change_sort(SortKey::Size, true).unwrap();
        });
        let (_, hidden_dirs) = enumerate_dirs(|| {
            controller.toggle_hidden().unwrap();
        });

        assert_eq!(sorted_dirs, expected);
        assert_eq!(hidden_dirs, expected);
        assert_eq!(controller.baseline().unloaded_dirs().len(), 13);
    }

    #[test]
    fn apply_reconcile_only_enumerates_loaded_directories() {
        let root = tempdir().unwrap();
        lazy_fixture(root.path());
        fs::write(root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, _) = lazy_controller(root.path());
        let entry_id = controller
            .baseline()
            .get_by_path(&TreePath::parse("a.txt"))
            .unwrap()
            .id;
        let edited = controller
            .visible_lines()
            .into_iter()
            .map(|line| {
                if matches!(
                    fyler_core::grammar::split_id_prefix(&line.text),
                    fyler_core::grammar::PrefixParse::WithId { id, .. } if id == entry_id
                ) {
                    EditorLine::new(format!(
                        "{}b.txt",
                        fyler_core::grammar::format_id_prefix(entry_id)
                    ))
                } else {
                    line
                }
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            controller.on_commit(1, &edited),
            SaveFlowResult::ShowPlan { .. }
        ));
        let SaveFlowResult::StartApply {
            plan, overwrites, ..
        } = controller.on_choice(ConfirmChoice::Approve)
        else {
            panic!("expected apply start")
        };
        let report =
            fyler_fsops::apply::apply_plan_with_overwrites(root.path(), &plan, &overwrites);

        let (result, enumerated) = enumerate_dirs(|| controller.on_apply_finished(report));

        assert!(matches!(result, SaveFlowResult::ShowReport(_)));
        assert_eq!(
            enumerated,
            [root.path().to_path_buf(), root.path().join("loaded")]
        );
        assert_eq!(controller.baseline().unloaded_dirs().len(), 13);
    }

    #[test]
    fn transfer_reconcile_keeps_unloaded_destination_opaque() {
        let root = tempdir().unwrap();
        lazy_fixture(root.path());
        let (mut controller, _) = lazy_controller(root.path());
        fs::write(root.path().join("lazy-00/transferred.txt"), b"moved").unwrap();

        let scan = controller.offline_scan();
        controller.mark_transfer_rescan_started();
        assert!(!controller.is_idle());
        assert!(!controller.is_offline());
        let (result, enumerated) = enumerate_dirs(|| scan.run(false));
        assert!(matches!(
            controller.finish_transfer_rescan(result),
            SaveFlowResult::ExternalChanged
        ));
        assert!(controller.is_idle());
        assert!(!controller.is_offline());
        assert_eq!(
            enumerated,
            [root.path().to_path_buf(), root.path().join("loaded")]
        );
        assert!(
            controller
                .baseline()
                .is_unloaded(&TreePath::parse("lazy-00"))
        );
        assert!(
            controller
                .baseline()
                .get_by_path(&TreePath::parse("lazy-00/transferred.txt"))
                .is_none()
        );
    }

    #[test]
    fn offline_retry_only_enumerates_loaded_directories() {
        let root = tempdir().unwrap();
        lazy_fixture(root.path());
        let (mut controller, _) = lazy_controller(root.path());
        controller.offline = Some("disconnected".to_owned());

        let (result, enumerated) = enumerate_dirs(|| controller.retry_offline());

        assert!(matches!(result, SaveFlowResult::Reconnected(_)));
        assert_eq!(
            enumerated,
            [root.path().to_path_buf(), root.path().join("loaded")]
        );
        assert_eq!(controller.baseline().unloaded_dirs().len(), 13);
    }

    #[test]
    fn incomplete_probe_only_enumerates_the_loaded_probe_directory() {
        let root = tempdir().unwrap();
        lazy_fixture(root.path());
        let mut ids = IdAllocator::new();
        let shallow = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        let loaded = fyler_fsops::scan::load_directory(
            root.path(),
            &TreePath::parse("loaded"),
            &mut ids,
            &shallow,
            &ScanOptions::default(),
        )
        .unwrap();
        let mut baseline = fyler_fsops::scan::load_directory(
            root.path(),
            &TreePath::parse("loaded/blocked"),
            &mut ids,
            &loaded,
            &ScanOptions::default(),
        )
        .unwrap();
        baseline.mark_incomplete(
            TreePath::parse("loaded/blocked"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );
        let engine = Arc::new(RecordingEngine::default());
        let mut controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::<RecordingEngine>::clone(&engine),
        );
        let paths = controller.incomplete_probe_paths().unwrap();

        let (result, enumerated) = enumerate_dirs(|| controller.on_external_change(&paths));

        assert_eq!(result, SaveFlowResult::NoChanges);
        assert_eq!(
            enumerated,
            [
                root.path().join("loaded"),
                root.path().join("loaded/blocked")
            ]
        );
        assert_eq!(controller.baseline().unloaded_dirs().len(), 12);
    }

    #[test]
    fn refresh_rescans_root_preserves_collapsed_state_and_restores_cursor_by_path() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("dir")).unwrap();
        fs::write(root.path().join("dir/inner.txt"), b"x").unwrap();
        fs::write(root.path().join("top.txt"), b"y").unwrap();

        let (mut controller, engine) = scanned_controller(root.path(), ScanOptions::default());
        let lines = controller.visible_lines();
        let dir_line = (0..lines.len())
            .find(|&line| {
                controller.resolve_line(&lines, line)
                    == Some((TreePath::parse("dir"), EntryKind::Dir))
            })
            .expect("dir line present");
        assert!(matches!(
            controller.toggle_collapse(&lines, dir_line),
            ToggleCollapseResult::Toggled(_)
        ));
        assert!(!controller.collapsed_dirs().is_empty());

        // 外部でtop-level entryを1件追加してから refresh する(unloaded subtreeへは潜らない
        // ことの確認も兼ねて、collapsed dir配下は変更しない)。
        fs::write(root.path().join("new.txt"), b"z").unwrap();

        let cursor_target = TreePath::parse("top.txt");
        assert!(controller.is_idle());
        assert!(!controller.is_offline());
        controller.refresh(Some(&cursor_target)).unwrap();

        let updated_lines = controller.visible_lines();
        assert!(
            (0..updated_lines.len()).any(|line| controller.resolve_line(&updated_lines, line)
                == Some((TreePath::parse("new.txt"), EntryKind::File)))
        );
        // collapsed dirの子は再scan後も非表示のまま(collapsed状態がID保持で維持される)。
        assert!(
            !(0..updated_lines.len()).any(|line| controller.resolve_line(&updated_lines, line)
                == Some((TreePath::parse("dir/inner.txt"), EntryKind::File)))
        );

        let expected_cursor_line = (0..updated_lines.len())
            .find(|&line| {
                controller.resolve_line(&updated_lines, line)
                    == Some((cursor_target.clone(), EntryKind::File))
            })
            .expect("top.txt line present after refresh");
        let sent_cursor_line = engine
            .commands
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|command| match command {
                EditorCommand::SetLines { cursor_line, .. } => Some(*cursor_line),
                _ => None,
            })
            .flatten();
        assert_eq!(sent_cursor_line, Some(expected_cursor_line));
    }

    #[test]
    fn refresh_enters_offline_when_rescan_fails() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"a").unwrap();
        let (mut controller, _) = scanned_controller(root.path(), ScanOptions::default());
        assert!(!controller.is_offline());

        fs::remove_dir_all(root.path()).unwrap();
        assert!(controller.refresh(None).is_err());
        assert!(controller.is_offline());
    }
}
