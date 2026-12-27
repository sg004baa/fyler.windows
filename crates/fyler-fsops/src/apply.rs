//! apply: 承認済みOperationPlanの実行。**実FS書き込みの入口はここだけ**(絶対ルール1)。
//!
//! 承認済み上書きでは、旧targetを同一親ディレクトリの `.fyler-staged-*` へ一時的に
//! renameしてから本体操作を行う。成功時はstaging内の旧targetをごみ箱へ送り、失敗時は
//! 元位置へ戻す。staging dirは処理中だけ親dirに現れ、ごみ箱上の表示名は元basenameを
//! 保つ一方、「元の場所」はstaging dirとして記録される。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, anyhow, bail};
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome, OpResult};
use fyler_core::transfer::{
    DropEffect, ImportOp, ImportPlan, TransferKind, TransferOp, TransferPlan,
};
use fyler_core::tree::EntryKind;
use fyler_core::undo::UndoStep;

use crate::classify::MoveClass;
use crate::undo::UndoRecorder;

#[cfg(windows)]
pub mod fixture_rename;

#[derive(Debug)]
pub(crate) struct OpFailure {
    pub(crate) error: anyhow::Error,
    progress: Option<String>,
    permission_denied: bool,
    recovery: RecoveryDisposition,
}

#[derive(Debug)]
enum RecoveryDisposition {
    Rollback,
    KeepDestination,
}

impl OpFailure {
    fn occupied(error: anyhow::Error) -> Self {
        Self {
            recovery: RecoveryDisposition::KeepDestination,
            ..Self::from(error)
        }
    }

    pub(crate) fn with_progress(error: anyhow::Error, progress: impl Into<String>) -> Self {
        Self {
            permission_denied: crate::privilege::is_permission_denied(&error),
            error,
            progress: Some(progress.into()),
            recovery: RecoveryDisposition::Rollback,
        }
    }
}

impl From<anyhow::Error> for OpFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            permission_denied: crate::privilege::is_permission_denied(&error),
            error,
            progress: None,
            recovery: RecoveryDisposition::Rollback,
        }
    }
}

#[cfg(test)]
pub(super) type FaultHook = Box<dyn FnMut(&str, &Path) -> Option<anyhow::Error>>;

#[cfg(test)]
thread_local! {
    pub(super) static FAULT_INJECTION: std::cell::RefCell<Option<FaultHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(super) fn fault_point(stage: &str, path: &Path) -> anyhow::Result<()> {
    FAULT_INJECTION.with(|hook| {
        let mut hook = hook.borrow_mut();
        if let Some(error) = hook.as_mut().and_then(|hook| hook(stage, path)) {
            Err(error)
        } else {
            Ok(())
        }
    })
}

#[cfg(not(test))]
pub(super) fn fault_point(_stage: &str, _path: &Path) -> anyhow::Result<()> {
    Ok(())
}

#[derive(Debug)]
struct StagedTarget {
    staged_path: PathBuf,
    staging_dir: PathBuf,
    original: PathBuf,
    #[cfg(windows)]
    protection: Option<fixture_rename::PinnedStage>,
}

impl StagedTarget {
    fn commit_to_trash(self) -> anyhow::Result<()> {
        fault_point("commit_to_trash", &self.staged_path)?;
        #[cfg(windows)]
        if let Some(protection) = self.protection {
            protection.recycle(&self.staged_path)?;
        } else {
            crate::recycle::delete_to_recycle_bin(&self.staged_path)?;
        }
        #[cfg(not(windows))]
        crate::recycle::delete_to_recycle_bin(&self.staged_path)?;
        let _ = fs::remove_dir(crate::long_path::to_fs(&self.staging_dir));
        Ok(())
    }

    fn restore(self) -> anyhow::Result<()> {
        fault_point("restore", &self.staged_path)?;
        let restored = || rename_vacant_entry(&self.staged_path, &self.original);
        #[cfg(windows)]
        let result = match self.protection {
            Some(protection) => protection.restore(&self.original),
            None => restored(),
        };
        #[cfg(not(windows))]
        let result = restored();
        result.with_context(|| {
            format!(
                "Failed to restore staged old entry to its original location: {} → {}",
                self.staged_path.display(),
                self.original.display()
            )
        })?;
        let _ = fs::remove_dir(crate::long_path::to_fs(&self.staging_dir));
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn rename_vacant_entry(from: &Path, to: &Path) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{Win32::Storage::FileSystem::MoveFileW, core::PCWSTR};

    let wide = |path: &Path| {
        crate::long_path::to_fs(path)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let (from, to) = (wide(from), wide(to));
    // MoveFileW refuses an occupied destination. Restoring the old object must
    // preserve an unrelated entry that appeared after the failed operation.
    unsafe {
        MoveFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()))?;
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn rename_vacant_entry(from: &Path, to: &Path) -> anyhow::Result<()> {
    ensure_target_vacant(to).map_err(|failure| failure.error)?;
    fs::rename(from, to)?;
    Ok(())
}

fn stage_target_aside(target: &Path) -> Result<Option<StagedTarget>, OpFailure> {
    match fs::symlink_metadata(crate::long_path::to_fs(target)) {
        Ok(metadata) if crate::scan::kind_from_metadata(&metadata) == EntryKind::Dir => {
            return Err(OpFailure::from(anyhow!(
                "Overwrite cancelled because the destination became a directory: {}",
                target.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(OpFailure::from(anyhow::Error::from(error).context(
                format!("Failed to check overwrite target: {}", target.display()),
            )));
        }
    }

    let parent = target.parent().ok_or_else(|| {
        OpFailure::from(anyhow!(
            "Failed to get parent directory of overwrite target: {}",
            target.display()
        ))
    })?;
    let basename = target.file_name().ok_or_else(|| {
        OpFailure::from(anyhow!(
            "Failed to get file name of overwrite target: {}",
            target.display()
        ))
    })?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    let mut last_error = None;
    for suffix in 0..8_u8 {
        let staging_dir = parent.join(format!(
            ".fyler-staged-{}-{nanos}-{suffix}",
            std::process::id()
        ));
        match fs::create_dir(crate::long_path::to_fs(&staging_dir)) {
            Ok(()) => {
                let staged_path = staging_dir.join(basename);
                if let Err(error) = fs::rename(
                    crate::long_path::to_fs(target),
                    crate::long_path::to_fs(&staged_path),
                ) {
                    let _ = fs::remove_dir(crate::long_path::to_fs(&staging_dir));
                    return Err(OpFailure::from(anyhow::Error::from(error).context(
                        format!(
                            "Failed to stage overwrite target: {} → {}",
                            target.display(),
                            staged_path.display()
                        ),
                    )));
                }
                return Ok(Some(StagedTarget {
                    staged_path,
                    staging_dir,
                    original: target.to_path_buf(),
                    #[cfg(windows)]
                    protection: None,
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(OpFailure::from(anyhow::Error::from(error).context(
                    format!(
                        "Failed to create staging directory for overwrite target: {}",
                        staging_dir.display()
                    ),
                )));
            }
        }
    }

    Err(OpFailure::from(anyhow::Error::from(
        last_error
            .unwrap_or_else(|| std::io::Error::other("Failed to allocate staging directory name")),
    )))
}

fn execute_with_staged_overwrite(
    target: &Path,
    approved: bool,
    recorder: Option<&mut UndoRecorder>,
    execute: impl FnOnce() -> Result<(), OpFailure>,
) -> Result<(), OpFailure> {
    execute_overwrite(target, approved, recorder, None, execute)
}

#[cfg(windows)]
pub struct PinnedRemoval {
    pub entry: fixture_rename::PinnedRead,
    pub staging_path: PathBuf,
}

#[cfg(not(windows))]
struct PinnedRemoval;

#[cfg(windows)]
fn stage_pinned(target: &Path, pin: PinnedRemoval) -> Result<StagedTarget, OpFailure> {
    let directory = pin
        .staging_path
        .parent()
        .context("Missing staging directory")?
        .to_path_buf();
    fs::create_dir(crate::long_path::to_fs(&directory))
        .context("Create the reserved staging directory")?;
    let protection = match pin.entry.stage(&pin.staging_path) {
        Ok(protection) => protection,
        Err(error) => {
            let _ = fs::remove_dir(crate::long_path::to_fs(&directory));
            return Err(error.into());
        }
    };
    Ok(StagedTarget {
        staged_path: pin.staging_path,
        staging_dir: directory,
        original: target.to_path_buf(),
        protection: Some(protection),
    })
}

fn execute_overwrite(
    target: &Path,
    approved: bool,
    mut recorder: Option<&mut UndoRecorder>,
    pin: Option<PinnedRemoval>,
    execute: impl FnOnce() -> Result<(), OpFailure>,
) -> Result<(), OpFailure> {
    if !approved {
        return execute();
    }

    let backup = recorder
        .as_deref()
        .map(|recorder| recorder.backup_for_next_step(target))
        .transpose()
        .map_err(OpFailure::from)?;
    let guarded = pin.is_some();
    #[cfg(windows)]
    let staged = match pin {
        Some(pin) => stage_pinned(target, pin).map(Some),
        None => stage_target_aside(target),
    };
    #[cfg(not(windows))]
    let staged = stage_target_aside(target);
    let staged = match staged {
        Ok(staged) => staged,
        Err(error) => {
            if let (Some(recorder), Some(backup)) = (recorder.as_deref(), backup.as_ref()) {
                recorder.discard_backup(backup);
            }
            return Err(error);
        }
    };

    let Some(staged) = staged else {
        if let (Some(recorder), Some(backup)) = (recorder.as_deref(), backup.as_ref()) {
            recorder.discard_backup(backup);
        }
        return execute();
    };
    let staged_path = staged.staged_path.clone();
    let original = staged.original.clone();

    match execute() {
        Ok(()) => match staged.commit_to_trash() {
            Ok(()) => {
                if let (Some(recorder), Some(backup)) = (recorder.as_deref_mut(), backup) {
                    recorder.record_overwritten(target, backup);
                }
                Ok(())
            }
            Err(error) => {
                if !guarded
                    && let (Some(recorder), Some(backup)) = (recorder.as_deref(), backup.as_ref())
                {
                    recorder.discard_backup(backup);
                }
                Err(OpFailure::with_progress(
                    error,
                    format!(
                        "The operation completed, but the overwritten old entry could not be moved to the recycle bin. It remains at {}",
                        staged_path.display()
                    ),
                ))
            }
        },
        Err(mut operation_error)
            if matches!(
                operation_error.recovery,
                RecoveryDisposition::KeepDestination
            ) || is_destination_conflict(&operation_error.error) =>
        {
            let progress = operation_error.progress.get_or_insert_with(String::new);
            progress.push_str(&format!(
                " The destination at {} and the old entry staged at {} are retained. Recover manually; the old entry's original location is {}.",
                target.display(),
                staged_path.display(),
                original.display()
            ));
            if let Some(backup) = backup.as_ref() {
                progress.push_str(&format!(
                    " Backup payload {} is also retained.",
                    backup.payload_rel
                ));
            }
            Err(operation_error)
        }
        Err(mut operation_error) => {
            // A guarded operation can only restore into a vacant destination.
            // It cannot infer ownership of an entry left by a failed mutation.
            let cleanup = if guarded {
                Ok(())
            } else {
                cleanup_staged_operation_target(target)
            };
            let restore = if cleanup.is_ok() {
                staged.restore()
            } else {
                Err(anyhow!(
                    "Cannot restore because the incomplete target could not be removed"
                ))
            };
            match (cleanup, restore) {
                (Ok(()), Ok(())) => {
                    if let (Some(recorder), Some(backup)) = (recorder.as_deref(), backup.as_ref()) {
                        recorder.discard_backup(backup);
                    }
                    Err(operation_error)
                }
                (cleanup, restore) => {
                    operation_error.permission_denied |= cleanup
                        .as_ref()
                        .err()
                        .is_some_and(crate::privilege::is_permission_denied)
                        || restore
                            .as_ref()
                            .err()
                            .is_some_and(crate::privilege::is_permission_denied);
                    let backup_note = backup.as_ref().map_or(String::new(), |backup| {
                        format!(" Backup payload {} is also retained.", backup.payload_rel)
                    });
                    operation_error.progress = Some(format!(
                        "Compensation after the operation failed also failed (cleanup: {}; restore: {}). The old entry remains staged at {}. Restore it manually to {}.{}",
                        cleanup
                            .err()
                            .map_or_else(|| "success".to_owned(), |error| error.to_string()),
                        restore
                            .err()
                            .map_or_else(|| "success".to_owned(), |error| error.to_string()),
                        staged_path.display(),
                        original.display(),
                        backup_note
                    ));
                    Err(operation_error)
                }
            }
        }
    }
}

fn is_destination_conflict(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let occupied = cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists);
        #[cfg(windows)]
        let occupied = occupied
            || cause
                .downcast_ref::<windows::core::Error>()
                .is_some_and(|error| {
                    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
                    [ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS]
                        .into_iter()
                        .any(|code| error.code() == code.to_hresult())
                });
        occupied
    })
}

fn cleanup_staged_operation_target(target: &Path) -> anyhow::Result<()> {
    fault_point("cleanup_staged_target", target)?;
    let metadata = match fs::symlink_metadata(crate::long_path::to_fs(target)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let kind = crate::scan::kind_from_metadata(&metadata);
    if kind == EntryKind::Dir {
        fs::remove_dir_all(crate::long_path::to_fs(target)).with_context(|| {
            format!(
                "Failed to remove incomplete directory: {}",
                target.display()
            )
        })
    } else {
        remove_non_directory_entry(target, kind)
    }
}

/// 上書き対象を伴わないplanを実行し、操作単位の結果を返す。
///
/// 呼び出し契約: 保存状態機械(`fyler_core::save`)の `Applying` 状態
/// (= 確認ダイアログで承認済み)からのみ呼ぶこと。M2まではdry-runのみで、
/// この関数は呼ばれない。
///
/// preflightで検出した既存ファイルを承認付きで上書きする場合は
/// [`apply_plan_with_overwrites`]を使う。この関数は空の上書き対象を渡すため、
/// 従来どおり既存の移動先を上書きせず失敗する。
pub fn apply_plan(root: &Path, plan: &OperationPlan) -> CommitReport {
    apply_plan_with_overwrites(root, plan, &HashSet::new())
}

/// 承認済みの上書き対象(preflightでユーザーへ提示済みの移動先)を伴ってplanを実行する。
///
/// `overwrites` に含まれる移動先は、操作の直前に実体を確認し、ファイル/シンボリック
/// リンクであれば同一親dir内へstaging退避する。本体操作の成功後だけごみ箱へ送り、
/// 失敗時は元位置へ復元する。ディレクトリに変わっていた場合は上書きせず操作失敗として
/// 報告する(TOCTOU防衛)。
///
/// 呼び出し契約と実装契約:
/// - 保存状態機械(`fyler_core::save`)の `Applying` 状態からのみ呼ぶ
/// - `plan.ops` を**並べ替えずに**上から順に実行する(順序はdiff層が保証済み)
/// - `CommitReport.results` はopsと同順・同数で返す
/// - エラーは操作単位で報告する。**全体ロールバックはしない**。部分成功を明示する
///   (ロック中ファイル等。DESIGN.md「その他の対応事項」)
/// - 先行操作の失敗で実行不能になった操作は `OpOutcome::Skipped`
///   (例: 親ディレクトリのCreate失敗 → 子のCreate)
/// - Moveはボリュームを3分類し、別ボリュームではcopy + sourceの直接削除を行う
/// - Copyはsourceを残し、ディレクトリはsymlinkへ潜らず再帰コピーする
/// - Deleteは必ず [`crate::recycle`] 経由(ごみ箱)。直接削除しない
/// - case-onlyリネームは [`crate::case`] のtemp名経由2段renameを使う
/// - パスは `TreePath::to_fs_path(root)` → 必要時のみ [`crate::long_path`] で変換
pub fn apply_plan_with_overwrites(
    root: &Path,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
) -> CommitReport {
    let cancel = AtomicBool::new(false);
    apply_plan_cancellable(root, plan, overwrites, &cancel, &mut |_| {}, None)
}

/// planを実行する。`cancel`が立った時点で残りの操作を実行せず
/// [`OpOutcome::Skipped`]として報告する。実行中の1操作は完走し、
/// キャンセルは次の操作との間でのみ反映する。
///
/// `on_progress`は各操作の実行開始前と全操作完了後に呼ぶ。最終通知の
/// [`ApplyProgress::completed`]は、Skippedを除いて実際に実行を試みた操作数である。
///
/// 呼び出し契約は [`apply_plan`] と同じで、保存状態機械
/// (`fyler_core::save`)の`Applying`状態からのみ呼ぶこと。
pub fn apply_plan_cancellable(
    root: &Path,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(ApplyProgress),
    recorder: Option<&mut UndoRecorder>,
) -> CommitReport {
    apply_plan_guarded(
        root,
        plan,
        overwrites,
        cancel,
        &mut |event| {
            if let ApplyEvent::Progress(progress) = event {
                on_progress(progress);
            }
            Ok(())
        },
        recorder,
    )
}

pub enum ApplyEvent<'a> {
    Progress(ApplyProgress),
    /// Final check after start has been recorded, just before file I/O.
    BeforeChange {
        index: usize,
        #[cfg(windows)]
        protection: &'a mut ChangeProtection,
    },
    Result {
        index: usize,
        result: &'a OpResult,
        undo_steps: &'a [UndoStep],
    },
}

#[cfg(windows)]
#[derive(Default)]
pub struct ChangeProtection {
    pub rename: Option<fixture_rename::PinnedRename>,
    pub reading: Option<fixture_rename::PinnedRead>,
    pub destination_parent: Option<fixture_rename::LocalDirectory>,
    pub removal: Option<PinnedRemoval>,
}

/// Progress and result callbacks can stop the remaining plan. A failed final
/// check skips that item, then passes its outcome to the result callback.
pub fn apply_plan_guarded(
    root: &Path,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
    cancel: &AtomicBool,
    observe: &mut dyn FnMut(ApplyEvent<'_>) -> Result<(), String>,
    mut recorder: Option<&mut UndoRecorder>,
) -> CommitReport {
    let mut results = Vec::with_capacity(plan.ops.len());
    let mut permission_denied = false;
    let mut failed_directories = Vec::new();
    let mut attempted = 0;
    let total = plan.ops.len();

    for (index, operation) in plan.ops.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            results.extend(plan.ops[index..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: "Cancelled by user".to_owned(),
                },
            }));
            break;
        }

        if let Err(reason) = observe(ApplyEvent::Progress(ApplyProgress {
            completed: index,
            total,
            current: Some(operation.clone()),
        })) {
            results.extend(plan.ops[index..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: reason.clone(),
                },
            }));
            break;
        }

        let first_step = recorder
            .as_ref()
            .map_or(0, |recorder| recorder.steps().len());
        #[cfg(windows)]
        let mut protection = ChangeProtection::default();
        let outcome = if let Some(failed_parent) = failed_parent(operation, &failed_directories) {
            OpOutcome::Skipped {
                reason: format!("A preceding parent directory creation failed: {failed_parent}"),
            }
        } else if let Err(reason) = observe(ApplyEvent::BeforeChange {
            index,
            #[cfg(windows)]
            protection: &mut protection,
        }) {
            OpOutcome::Skipped { reason }
        } else {
            attempted += 1;
            match execute_operation(
                root,
                operation,
                overwrites,
                recorder.as_deref_mut(),
                #[cfg(windows)]
                protection,
            ) {
                Ok(()) => OpOutcome::Success,
                Err(failure) => {
                    permission_denied |= failure.permission_denied;
                    if let FsOperation::Create {
                        path,
                        kind: EntryKind::Dir,
                    } = operation
                    {
                        failed_directories.push(path.clone());
                    }
                    OpOutcome::Failed {
                        error: failure.error.to_string(),
                        progress: failure.progress,
                    }
                }
            }
        };
        let result = OpResult {
            op: operation.clone(),
            outcome,
        };
        let undo_steps = recorder
            .as_ref()
            .map_or(&[][..], |value| &value.steps()[first_step..]);
        let checkpoint = observe(ApplyEvent::Result {
            index,
            result: &result,
            undo_steps,
        });
        results.push(result);
        if let Err(reason) = checkpoint {
            results.extend(plan.ops[index + 1..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: reason.clone(),
                },
            }));
            break;
        }
    }

    let _ = observe(ApplyEvent::Progress(ApplyProgress {
        completed: attempted,
        total,
        current: None,
    }));

    CommitReport {
        results,
        permission_denied,
    }
}

/// 承認済みのpane間transfer planを実行する。
///
/// **呼び出し契約**: app層のtransfer確認ダイアログでplanと`overwrites`を提示し、
/// ユーザーが承認した後に限ってapply workerから呼ぶこと。M10-3のapp/GUI配線が
/// この契約を担う。この関数をpreflightやプレビュー目的で呼んではならない。
///
/// 実装契約:
/// - `plan.ops`を並べ替えず、`CommitReport.results`を同順・同数で返す
/// - キャンセルは操作間だけで反映し、残りを[`OpOutcome::Skipped`]にする
/// - Moveは[`crate::classify::classify_move`]で同一/クロスvolumeを分類する
/// - 承認済み上書きも実行直前に再確認し、非ディレクトリだけをごみ箱へ退避する
/// - FS APIの直前には必ず[`crate::long_path::to_fs`]を通す
pub fn apply_transfer_plan_cancellable(
    plan: &TransferPlan,
    overwrites: &HashSet<PathBuf>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(ApplyProgress<TransferOp>),
) -> CommitReport<TransferOp> {
    apply_transfer_plan_guarded(plan, overwrites, cancel, on_progress, |_| Ok(()))
}

pub fn apply_transfer_plan_guarded(
    plan: &TransferPlan,
    overwrites: &HashSet<PathBuf>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(ApplyProgress<TransferOp>),
    mut verify: impl FnMut(usize) -> anyhow::Result<()>,
) -> CommitReport<TransferOp> {
    let from_root = absolute_path(&plan.from_root);
    let to_root = absolute_path(&plan.to_root);
    let mut results = Vec::with_capacity(plan.ops.len());
    let mut permission_denied = false;
    let mut attempted = 0;
    let total = plan.ops.len();

    for (index, operation) in plan.ops.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            results.extend(plan.ops[index..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: "Cancelled by user".to_owned(),
                },
            }));
            break;
        }

        on_progress(ApplyProgress {
            completed: index,
            total,
            current: Some(operation.clone()),
        });
        attempted += 1;

        let result = verify(index)
            .map_err(OpFailure::from)
            .and_then(|()| execute_transfer_operation(&from_root, &to_root, operation, overwrites));
        let outcome = match result {
            Ok(()) => OpOutcome::Success,
            Err(failure) => {
                permission_denied |= failure.permission_denied;
                OpOutcome::Failed {
                    error: failure.error.to_string(),
                    progress: failure.progress,
                }
            }
        };
        results.push(OpResult {
            op: operation.clone(),
            outcome,
        });
    }

    on_progress(ApplyProgress {
        completed: attempted,
        total,
        current: None,
    });

    CommitReport {
        results,
        permission_denied,
    }
}

fn execute_transfer_operation(
    from_root: &Path,
    to_root: &Path,
    operation: &TransferOp,
    overwrites: &HashSet<PathBuf>,
) -> Result<(), OpFailure> {
    let source = operation.from.to_fs_path(from_root);
    let target = operation.to.to_fs_path(to_root);
    let metadata = fs::symlink_metadata(crate::long_path::to_fs(&source))
        .with_context(|| {
            format!(
                "Failed to get transfer source metadata: {}",
                source.display()
            )
        })
        .map_err(OpFailure::from)?;
    let actual_kind = crate::scan::kind_from_metadata(&metadata);
    if actual_kind != operation.entry_kind {
        return Err(OpFailure::from(anyhow!(
            "Transfer source type changed after the plan was finalized: {}",
            source.display()
        )));
    }

    let approved_overwrite = overwrites
        .iter()
        .any(|approved| transfer_paths_equal(approved, &target));
    let case_only_rename = operation.kind == TransferKind::Move
        && is_case_only_absolute_rename(&source, &target)
        && !source
            .parent()
            .is_some_and(|parent| crate::case::dir_is_case_sensitive(parent).unwrap_or(false));

    if case_only_rename {
        return crate::case::case_only_rename(&source, &target).map_err(OpFailure::from);
    }
    execute_with_staged_overwrite(&target, approved_overwrite, None, || {
        ensure_target_vacant(&target)?;
        match operation.kind {
            TransferKind::Copy => {
                fault_point("transfer_copy", &target).map_err(OpFailure::from)?;
                match actual_kind {
                    EntryKind::Dir => copy_tree(&source, &target).map(|_| ()),
                    kind @ (EntryKind::File | EntryKind::Symlink) => {
                        copy_single_entry(&source, &target, kind).map_err(|error| {
                            OpFailure::with_progress(
                                error,
                                "Copy complete: 0/1 entries; an incomplete file may remain at the destination",
                            )
                        })
                    }
                }
            }
            TransferKind::Move => {
                fault_point("transfer_move", &target).map_err(OpFailure::from)?;
                match crate::classify::classify_move(&source, &target, actual_kind)
                    .map_err(OpFailure::from)?
                {
                    MoveClass::SameVolumeRename => fs::rename(
                        crate::long_path::to_fs(&source),
                        crate::long_path::to_fs(&target),
                    )
                    .with_context(|| {
                        format!(
                            "Failed to rename between panes: {} → {}",
                            source.display(),
                            target.display()
                        )
                    })
                    .map_err(OpFailure::from),
                    MoveClass::CrossVolumeFileMove => {
                        move_file_across_volumes(&source, &target, actual_kind)
                    }
                    MoveClass::CrossVolumeDirectoryMove => {
                        move_directory_across_volumes(&source, &target)
                    }
                }
            }
        }
    })
}

fn absolute_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn transfer_paths_equal(left: &Path, right: &Path) -> bool {
    let left = normalized_path_text(left);
    let right_text = normalized_path_text(right);
    if right
        .parent()
        .is_some_and(|parent| crate::case::dir_is_case_sensitive(parent).unwrap_or(false))
    {
        left == right_text
    } else {
        left.to_lowercase() == right_text.to_lowercase()
    }
}

fn normalized_path_text(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("\0")
}

fn is_case_only_absolute_rename(from: &Path, to: &Path) -> bool {
    from.parent()
        .zip(to.parent())
        .is_some_and(|(left, right)| transfer_paths_equal(left, right))
        && from.file_name() != to.file_name()
        && from
            .file_name()
            .zip(to.file_name())
            .is_some_and(|(left, right)| {
                left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
            })
}

/// 承認済みの[`ImportPlan`](clipboard・inbound drop取り込み)を実行する。
///
/// **呼び出し契約**: app層の取り込み確認ダイアログでplanと`overwrites`を提示し、
/// ユーザーが承認した後に限ってapply workerから呼ぶこと。この関数をpreflightや
/// プレビュー目的で呼んではならない。
///
/// 実装契約:
/// - `plan.ops`を並べ替えず、`CommitReport.results`を同順・同数で返す
/// - キャンセルは操作間だけで反映し、残りを[`OpOutcome::Skipped`]にする
/// - `plan.effect`(plan全体で共通)に応じてCopy/Moveを実行する。Moveは
///   [`crate::classify::classify_move`]で同一/クロスvolumeを分類する
/// - source存在は実行直前に再検証する(Cutはpaste成功前にsourceを削除しない
///   契約の裏付け。preflight時点からの外部変更もここで検出する)
/// - 承認済み上書きも実行直前に再確認し、非ディレクトリだけをごみ箱へ退避する
///   ([`execute_with_staged_overwrite`]を[`apply_transfer_plan_cancellable`]と
///   共通利用する)
/// - FS APIの直前には必ず[`crate::long_path::to_fs`]を通す
pub fn apply_import_plan_cancellable(
    plan: &ImportPlan,
    overwrites: &HashSet<PathBuf>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(ApplyProgress<ImportOp>),
) -> CommitReport<ImportOp> {
    apply_import_plan_guarded(plan, overwrites, cancel, on_progress, |_| Ok(()))
}

pub fn apply_import_plan_guarded(
    plan: &ImportPlan,
    overwrites: &HashSet<PathBuf>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(ApplyProgress<ImportOp>),
    mut verify: impl FnMut(usize) -> anyhow::Result<()>,
) -> CommitReport<ImportOp> {
    let mut results = Vec::with_capacity(plan.ops.len());
    let mut permission_denied = false;
    let mut attempted = 0;
    let total = plan.ops.len();

    for (index, operation) in plan.ops.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            results.extend(plan.ops[index..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: "Cancelled by user".to_owned(),
                },
            }));
            break;
        }

        on_progress(ApplyProgress {
            completed: index,
            total,
            current: Some(operation.clone()),
        });
        attempted += 1;

        let result = verify(index)
            .map_err(OpFailure::from)
            .and_then(|()| execute_import_operation(plan.effect, operation, overwrites));
        let outcome = match result {
            Ok(()) => OpOutcome::Success,
            Err(failure) => {
                permission_denied |= failure.permission_denied;
                OpOutcome::Failed {
                    error: failure.error.to_string(),
                    progress: failure.progress,
                }
            }
        };
        results.push(OpResult {
            op: operation.clone(),
            outcome,
        });
    }

    on_progress(ApplyProgress {
        completed: attempted,
        total,
        current: None,
    });

    CommitReport {
        results,
        permission_denied,
    }
}

fn execute_import_operation(
    effect: DropEffect,
    operation: &ImportOp,
    overwrites: &HashSet<PathBuf>,
) -> Result<(), OpFailure> {
    let source = &operation.source;
    let target = &operation.target;
    let metadata = fs::symlink_metadata(crate::long_path::to_fs(source))
        .with_context(|| format!("Import source no longer exists: {}", source.display()))
        .map_err(OpFailure::from)?;
    let kind = crate::scan::kind_from_metadata(&metadata);

    let approved_overwrite = overwrites
        .iter()
        .any(|approved| transfer_paths_equal(approved, target));
    let case_only_rename = effect == DropEffect::Move
        && is_case_only_absolute_rename(source, target)
        && !source
            .parent()
            .is_some_and(|parent| crate::case::dir_is_case_sensitive(parent).unwrap_or(false));

    if case_only_rename {
        return crate::case::case_only_rename(source, target).map_err(OpFailure::from);
    }
    execute_with_staged_overwrite(target, approved_overwrite, None, || {
        ensure_target_vacant(target)?;
        match effect {
            DropEffect::Copy => {
                fault_point("import_copy", target).map_err(OpFailure::from)?;
                match kind {
                    EntryKind::Dir => copy_tree(source, target).map(|_| ()),
                    kind @ (EntryKind::File | EntryKind::Symlink) => {
                        copy_single_entry(source, target, kind).map_err(|error| {
                            OpFailure::with_progress(
                                error,
                                "Copy complete: 0/1 entries; an incomplete file may remain at the destination",
                            )
                        })
                    }
                }
            }
            DropEffect::Move => {
                fault_point("import_move", target).map_err(OpFailure::from)?;
                match crate::classify::classify_move(source, target, kind)
                    .map_err(OpFailure::from)?
                {
                    MoveClass::SameVolumeRename => fs::rename(
                        crate::long_path::to_fs(source),
                        crate::long_path::to_fs(target),
                    )
                    .with_context(|| {
                        format!(
                            "Failed to move: {} → {}",
                            source.display(),
                            target.display()
                        )
                    })
                    .map_err(OpFailure::from),
                    MoveClass::CrossVolumeFileMove => {
                        move_file_across_volumes(source, target, kind)
                    }
                    MoveClass::CrossVolumeDirectoryMove => {
                        move_directory_across_volumes(source, target)
                    }
                }
            }
        }
    })
}

fn execute_operation(
    root: &Path,
    operation: &FsOperation,
    overwrites: &HashSet<TreePath>,
    mut recorder: Option<&mut UndoRecorder>,
    #[cfg(windows)] protection: ChangeProtection,
) -> Result<(), OpFailure> {
    #[cfg(windows)]
    let ChangeProtection {
        rename,
        reading: _reading,
        destination_parent: _destination_parent,
        removal,
    } = protection;
    #[cfg(not(windows))]
    let removal = None;
    match operation {
        FsOperation::Create { path, kind } => {
            let target = path.to_fs_path(root);
            let fs_target = crate::long_path::to_fs(&target);
            match kind {
                // create_dir / create_new(true) は既存パスで必ず失敗する
                // (fs::File::createの黙った切り詰めを防ぐ)。
                EntryKind::Dir => {
                    execute_overwrite(
                        &target,
                        overwrites.contains(path),
                        recorder.as_deref_mut(),
                        removal,
                        || {
                            fault_point("create_dir", &target).map_err(OpFailure::from)?;
                            fs::create_dir(&fs_target)
                                .with_context(|| {
                                    format!("Failed to create directory: {}", target.display())
                                })
                                .map_err(OpFailure::from)
                        },
                    )?;
                    if let Some(recorder) = recorder {
                        recorder.record_created(&target, *kind);
                    }
                    Ok(())
                }
                EntryKind::File => {
                    execute_overwrite(
                        &target,
                        overwrites.contains(path),
                        recorder.as_deref_mut(),
                        removal,
                        || {
                            fault_point("create_file", &target).map_err(OpFailure::from)?;
                            fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&fs_target)
                                .map(|_| ())
                                .with_context(|| {
                                    format!("Failed to create file: {}", target.display())
                                })
                                .map_err(OpFailure::from)
                        },
                    )?;
                    if let Some(recorder) = recorder {
                        recorder.record_created(&target, *kind);
                    }
                    Ok(())
                }
                EntryKind::Symlink => Err(OpFailure::from(anyhow!(
                    "CREATE for SYMLINK is not implemented"
                ))),
            }
        }
        FsOperation::Move { from, to, .. } => {
            let source = from.to_fs_path(root);
            let target = to.to_fs_path(root);
            #[cfg(windows)]
            if let Some(rename) = rename {
                let case_only = rename.is_case_only();
                let mut evidence = None;
                execute_overwrite(
                    &target,
                    overwrites.contains(to),
                    recorder.as_deref_mut(),
                    removal,
                    || {
                        fault_point("rename", &target).map_err(OpFailure::from)?;
                        let (identity, attributes) = rename.execute().map_err(OpFailure::from)?;
                        evidence = Some((Some(identity), attributes));
                        Ok(())
                    },
                )?;
                if let Some(recorder) = recorder {
                    recorder.record_move_receipt(
                        &source,
                        &target,
                        evidence.expect("A successful pinned rename produces evidence"),
                        case_only,
                    );
                }
                return Ok(());
            }
            let fs_source = crate::long_path::to_fs(&source);
            let metadata = fs::symlink_metadata(&fs_source)
                .with_context(|| format!("Failed to get source metadata: {}", source.display()))
                .map_err(OpFailure::from)?;
            let kind = crate::scan::kind_from_metadata(&metadata);

            let case_only_rename = is_case_only_rename(from, to);
            let case_sensitive_directory = case_only_rename
                && source.parent().is_some_and(|parent| {
                    crate::case::dir_is_case_sensitive(parent).unwrap_or(false)
                });

            // case-sensitiveディレクトリでは大文字小文字違いも別名であり、2段renameは
            // 既存の別エントリを黙って上書きし得る。通常rename経路の移動先preflightを
            // 必ず通す。判定失敗時は従来どおり保守的に2段renameを使う。
            if case_only_rename && !case_sensitive_directory {
                crate::case::case_only_rename(&source, &target).map_err(OpFailure::from)?;
            } else {
                execute_overwrite(
                    &target,
                    overwrites.contains(to),
                    recorder.as_deref_mut(),
                    removal,
                    || {
                        // fs::renameはWindows(MOVEFILE_REPLACE_EXISTING)でもUnixでも
                        // 既存の移動先ファイルを黙って上書きする。baseline取得後の外部変更
                        // (TOCTOU)でユーザーデータを消さないよう、直前に存在確認する。
                        ensure_target_vacant(&target)?;
                        match crate::classify::classify_move(&source, &target, kind)
                            .map_err(OpFailure::from)?
                        {
                            MoveClass::SameVolumeRename => {
                                fault_point("rename", &target).map_err(OpFailure::from)?;
                                rename_vacant_entry(&source, &target)
                                    .with_context(|| {
                                        format!(
                                            "Failed to rename: {} → {}",
                                            source.display(),
                                            target.display()
                                        )
                                    })
                                    .map_err(OpFailure::from)
                            }
                            MoveClass::CrossVolumeFileMove => {
                                fault_point("cross_volume_file_move", &target)
                                    .map_err(OpFailure::from)?;
                                move_file_across_volumes(&source, &target, kind)
                            }
                            MoveClass::CrossVolumeDirectoryMove => {
                                fault_point("cross_volume_dir_move", &target)
                                    .map_err(OpFailure::from)?;
                                move_directory_across_volumes(&source, &target)
                            }
                        }
                    },
                )?;
            }
            if let Some(recorder) = recorder {
                recorder.record_moved(&source, &target, kind, case_only_rename);
            }
            Ok(())
        }
        FsOperation::Copy { from, to, .. } => {
            let source = from.to_fs_path(root);
            let target = to.to_fs_path(root);
            let metadata = fs::symlink_metadata(crate::long_path::to_fs(&source))
                .with_context(|| {
                    format!("Failed to get copy source metadata: {}", source.display())
                })
                .map_err(OpFailure::from)?;
            let kind = crate::scan::kind_from_metadata(&metadata);
            execute_overwrite(
                &target,
                overwrites.contains(to),
                recorder.as_deref_mut(),
                removal,
                || {
                    // fs::copyも既存の移動先を黙って上書きするため、同様に存在確認する。
                    ensure_target_vacant(&target)?;
                    match kind {
                        EntryKind::Dir => {
                            fault_point("copy_tree", &target).map_err(OpFailure::from)?;
                            copy_tree(&source, &target).map(|_| ())
                        }
                        kind @ (EntryKind::File | EntryKind::Symlink) => {
                            fault_point("copy_single", &target).map_err(OpFailure::from)?;
                            copy_single_into_vacant_path(&source, &target, kind).map_err(|error| {
                                if is_destination_conflict(&error) {
                                    OpFailure::occupied(error)
                                } else {
                                    OpFailure::with_progress(
                                        error,
                                        "Copy complete: 0/1 entries; an incomplete file may remain at the destination",
                                    )
                                }
                            })
                        }
                    }
                },
            )?;
            if let Some(recorder) = recorder {
                recorder.record_copied(&target, kind);
            }
            Ok(())
        }
        FsOperation::Delete { path, .. } => {
            #[cfg(windows)]
            if let Some(pin) = removal {
                return recycle_pinned_target(&path.to_fs_path(root), recorder, pin);
            }
            recycle_deleted_target(&path.to_fs_path(root), recorder)
        }
    }
}

#[cfg(windows)]
fn recycle_pinned_target(
    target: &Path,
    mut recorder: Option<&mut UndoRecorder>,
    pin: PinnedRemoval,
) -> Result<(), OpFailure> {
    let backup = recorder
        .as_deref()
        .map(|recorder| recorder.backup_for_next_step(target))
        .transpose()
        .map_err(OpFailure::from)?;
    let staged = match stage_pinned(target, pin) {
        Ok(staged) => staged,
        Err(error) => {
            if let (Some(recorder), Some(backup)) = (recorder, backup.as_ref()) {
                recorder.discard_backup(backup);
            }
            return Err(error);
        }
    };
    let location = staged.staged_path.clone();
    staged.commit_to_trash().map_err(|error| OpFailure::with_progress(
        error, format!("The approved entry was staged at {}; check the staging path, Recycle Bin and undo payload", location.display()),
    ))?;
    if let (Some(recorder), Some(backup)) = (recorder.as_mut(), backup) {
        recorder.record_staged_delete(target, backup, location);
    }
    Ok(())
}

fn recycle_deleted_target(
    target: &Path,
    recorder: Option<&mut UndoRecorder>,
) -> Result<(), OpFailure> {
    recycle_with_optional_backup(target, target, recorder)
}

fn recycle_with_optional_backup(
    logical_target: &Path,
    recycle_target: &Path,
    recorder: Option<&mut UndoRecorder>,
) -> Result<(), OpFailure> {
    let Some(recorder) = recorder else {
        return crate::recycle::delete_to_recycle_bin(recycle_target).map_err(OpFailure::from);
    };

    let backup = recorder
        .backup_for_next_step(logical_target)
        .map_err(OpFailure::from)?;
    match crate::recycle::delete_to_recycle_bin(recycle_target) {
        Ok(()) => {
            recorder.record_deleted(logical_target, backup);
            Ok(())
        }
        Err(error) => {
            recorder.discard_backup(&backup);
            Err(OpFailure::from(error))
        }
    }
}

/// Move/Copyの直前preflight: 移動先にエントリが既に存在したら失敗させる。
/// planのvalidate/orderingが正しければ通常は空いているはずで、これは
/// baseline取得後の外部変更(TOCTOU)による黙った上書きへの最終防衛線。
pub(crate) fn ensure_target_vacant(target: &Path) -> Result<(), OpFailure> {
    match fs::symlink_metadata(crate::long_path::to_fs(target)) {
        Ok(_) => Err(OpFailure::occupied(anyhow!(
            "Another entry already exists at the destination, possibly due to an external change: {}",
            target.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(OpFailure::from(
            anyhow::Error::from(error)
                .context(format!("Failed to check destination: {}", target.display())),
        )),
    }
}

pub(crate) fn move_file_across_volumes(
    source: &Path,
    target: &Path,
    kind: EntryKind,
) -> Result<(), OpFailure> {
    if let Err(error) = copy_single_entry(source, target, kind) {
        let cleanup = match cleanup_incomplete_target(target) {
            Ok(true) => "Incomplete copy destination removed".to_owned(),
            Ok(false) => "Copy destination was not created".to_owned(),
            Err(cleanup_error) => {
                format!("Failed to remove incomplete copy destination: {cleanup_error:#}")
            }
        };
        return Err(OpFailure::with_progress(
            error,
            format!("Copy complete: 0/1 entries; {cleanup}"),
        ));
    }

    remove_non_directory_entry(source, kind).map_err(|error| {
        OpFailure::with_progress(
            error.context(format!(
                "Failed to remove source after copy: {}",
                source.display()
            )),
            "Copy complete: 1/1 entries; failed to remove source",
        )
    })
}

pub(crate) fn move_directory_across_volumes(source: &Path, target: &Path) -> Result<(), OpFailure> {
    let tasks = collect_copy_tasks(source, target).map_err(|error| {
        OpFailure::with_progress(
            error,
            "Copy complete: 0 entries; could not determine total number of entries",
        )
    })?;
    let progress = execute_copy_tasks(target, &tasks)?;
    let mut removed = 0;
    let removal = (|| -> anyhow::Result<()> {
        fault_point("directory_source_removal", source)?;
        for task in tasks.iter().rev() {
            match task.kind {
                EntryKind::Dir => {
                    fs::remove_dir(crate::long_path::to_fs(&task.source)).with_context(|| {
                        format!(
                            "Failed to remove source directory: {}",
                            task.source.display()
                        )
                    })?;
                }
                kind @ (EntryKind::File | EntryKind::Symlink) => {
                    remove_non_directory_entry(&task.source, kind)?;
                }
            }
            removed += 1;
            fault_point("directory_source_entry_removed", &task.source)?;
        }
        fs::remove_dir(crate::long_path::to_fs(source))
            .with_context(|| format!("Failed to remove source directory: {}", source.display()))
    })();
    removal.map_err(|error| {
        let mut failure = OpFailure::with_progress(
            error.context(format!(
                "Failed to remove source directory after copy: {}",
                source.display()
            )),
            format!(
                "Copy complete: {0}/{0} entries; source removal complete: {removed}/{0} entries. Remaining source at {1} and completed destination at {2} are retained for manual recovery.",
                progress.total,
                source.display(),
                target.display()
            ),
        );
        failure.recovery = RecoveryDisposition::KeepDestination;
        failure
    })
}

pub(crate) fn copy_single_entry(
    source: &Path,
    target: &Path,
    kind: EntryKind,
) -> anyhow::Result<()> {
    match kind {
        EntryKind::File => fs::copy(
            crate::long_path::to_fs(source),
            crate::long_path::to_fs(target),
        )
        .map(|_| ())
        .with_context(|| {
            format!(
                "Failed to copy file: {} → {}",
                source.display(),
                target.display()
            )
        }),
        EntryKind::Symlink => copy_symlink(source, target),
        EntryKind::Dir => bail!(
            "A directory cannot be copied as a single entry: {}",
            source.display()
        ),
    }
}

fn copy_single_into_vacant_path(
    source: &Path,
    target: &Path,
    kind: EntryKind,
) -> anyhow::Result<()> {
    #[cfg(windows)]
    if kind == EntryKind::File {
        use std::os::windows::ffi::OsStrExt;
        use windows::{Win32::Storage::FileSystem::CopyFileW, core::PCWSTR};

        let wide = |path: &Path| {
            crate::long_path::to_fs(path)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let (from, to) = (wide(source), wide(target));
        // Preserve a destination created between the preflight and the copy.
        return unsafe { CopyFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), true) }
            .with_context(|| {
                format!(
                    "Failed to copy file: {} → {}",
                    source.display(),
                    target.display()
                )
            });
    }
    copy_single_entry(source, target, kind)
}

#[derive(Debug)]
pub(crate) struct CopyTask {
    source: PathBuf,
    target: PathBuf,
    kind: EntryKind,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CopyProgress {
    total: usize,
}

pub(crate) fn copy_tree(source: &Path, target: &Path) -> Result<CopyProgress, OpFailure> {
    let tasks = collect_copy_tasks(source, target).map_err(|error| {
        OpFailure::with_progress(
            error,
            "Copy complete: 0 entries; could not determine total number of entries",
        )
    })?;
    execute_copy_tasks(target, &tasks)
}

fn execute_copy_tasks(target: &Path, tasks: &[CopyTask]) -> Result<CopyProgress, OpFailure> {
    let total = tasks.len();

    fs::create_dir(crate::long_path::to_fs(target))
        .with_context(|| {
            format!(
                "Failed to create destination directory: {}",
                target.display()
            )
        })
        .map_err(|error| OpFailure::with_progress(error, copy_progress(0, total)))?;

    for (copied, task) in tasks.iter().enumerate() {
        let result = match task.kind {
            EntryKind::Dir => fs::create_dir(crate::long_path::to_fs(&task.target))
                .with_context(|| {
                    format!(
                        "Failed to create destination directory: {}",
                        task.target.display()
                    )
                })
                .map(|_| ()),
            EntryKind::File | EntryKind::Symlink => {
                copy_single_entry(&task.source, &task.target, task.kind)
            }
        };
        if let Err(error) = result {
            return Err(OpFailure::with_progress(
                error,
                copy_progress(copied, total),
            ));
        }
    }

    Ok(CopyProgress { total })
}

pub(crate) fn collect_copy_tasks(source: &Path, target: &Path) -> anyhow::Result<Vec<CopyTask>> {
    let mut tasks = Vec::new();
    let mut directories = vec![(source.to_path_buf(), target.to_path_buf())];

    while let Some((source_dir, target_dir)) = directories.pop() {
        let entries = fs::read_dir(crate::long_path::to_fs(&source_dir)).with_context(|| {
            format!("Failed to read source directory: {}", source_dir.display())
        })?;
        for entry in entries {
            let entry = entry.with_context(|| {
                format!(
                    "Failed to read entry in source directory: {}",
                    source_dir.display()
                )
            })?;
            let child_source = entry.path();
            let child_target = target_dir.join(entry.file_name());
            let metadata = fs::symlink_metadata(crate::long_path::to_fs(&child_source))
                .with_context(|| {
                    format!(
                        "Failed to get copy source metadata: {}",
                        child_source.display()
                    )
                })?;
            let kind = crate::scan::kind_from_metadata(&metadata);

            tasks.push(CopyTask {
                source: child_source.clone(),
                target: child_target.clone(),
                kind,
            });
            if kind == EntryKind::Dir {
                directories.push((child_source, child_target));
            }
        }
    }

    Ok(tasks)
}

fn copy_progress(copied: usize, total: usize) -> String {
    format!("Copy complete: {copied}/{total} entries")
}

fn copy_symlink(source: &Path, target: &Path) -> anyhow::Result<()> {
    let link_target = fs::read_link(crate::long_path::to_fs(source))
        .with_context(|| format!("Failed to read symlink: {}", source.display()))?;
    let flavor = link_flavor(source)?;
    create_link(flavor, &link_target, target).with_context(|| {
        format!(
            "Failed to copy symlink: {} → {}",
            source.display(),
            target.display()
        )
    })
}

/// symlink/junctionが指す先の種別。Windowsの`symlink_dir`/`symlink_file`
/// どちらのWin32 APIを呼ぶかを決める(unixでは無視される)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkFlavor {
    Dir,
    File,
}

impl std::fmt::Display for LinkFlavor {
    /// backup payload記述子(`{flavor}\n{target}`)の1行目としての表記。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            LinkFlavor::Dir => "dir",
            LinkFlavor::File => "file",
        })
    }
}

impl LinkFlavor {
    /// backup payload記述子の1行目をパースする。旧形式(実リンクpayload)を
    /// 誤って読んだ場合もここでfail fastする。
    pub(crate) fn parse(text: &str) -> anyhow::Result<Self> {
        match text {
            "dir" => Ok(LinkFlavor::Dir),
            "file" => Ok(LinkFlavor::File),
            other => bail!("Unknown link flavor in backup payload descriptor: {other:?}"),
        }
    }
}

/// `source`(symlink/junction自体)が指す先の種別を判定する。
///
/// Windows: リンク自体のfile typeから判定する(junctionも`is_symlink_dir`が
/// trueになるため`Dir`扱いになる。復元は`symlink_dir`で行われ、junctionと
/// しての忠実な復元にはならない)。
/// unix: symlink自体に種別は無いため、追従先メタデータでdir判定する。
/// broken linkを含め判定不能な場合は`File`とする(unixの`create_link`は
/// flavorを無視するため実害はない)。
#[cfg(windows)]
pub(crate) fn link_flavor(source: &Path) -> anyhow::Result<LinkFlavor> {
    use std::os::windows::fs::FileTypeExt;

    let file_type = fs::symlink_metadata(crate::long_path::to_fs(source))
        .with_context(|| format!("Failed to get symlink metadata: {}", source.display()))?
        .file_type();
    Ok(if file_type.is_symlink_dir() {
        LinkFlavor::Dir
    } else {
        LinkFlavor::File
    })
}

#[cfg(unix)]
pub(crate) fn link_flavor(source: &Path) -> anyhow::Result<LinkFlavor> {
    let is_dir = fs::metadata(crate::long_path::to_fs(source))
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false);
    Ok(if is_dir {
        LinkFlavor::Dir
    } else {
        LinkFlavor::File
    })
}

/// `flavor`に従いsymlinkを作成する(実リンク作成API呼び出しはここに閉じる)。
#[cfg(unix)]
pub(crate) fn create_link(
    _flavor: LinkFlavor,
    link_target: &Path,
    target: &Path,
) -> std::io::Result<()> {
    std::os::unix::fs::symlink(link_target, crate::long_path::to_fs(target))
}

#[cfg(windows)]
pub(crate) fn create_link(
    flavor: LinkFlavor,
    link_target: &Path,
    target: &Path,
) -> std::io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};

    match flavor {
        LinkFlavor::Dir => symlink_dir(link_target, crate::long_path::to_fs(target)),
        LinkFlavor::File => symlink_file(link_target, crate::long_path::to_fs(target)),
    }
}

fn cleanup_incomplete_target(target: &Path) -> anyhow::Result<bool> {
    let metadata = match fs::symlink_metadata(crate::long_path::to_fs(target)) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to inspect incomplete copy destination: {}",
                    target.display()
                )
            });
        }
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        bail!(
            "Existing directory will not be cleaned up: {}",
            target.display()
        );
    }

    remove_non_directory_entry(target, crate::scan::kind_from_metadata(&metadata)).with_context(
        || {
            format!(
                "Failed to remove incomplete copy destination: {}",
                target.display()
            )
        },
    )?;
    Ok(true)
}

pub(crate) fn remove_non_directory_entry(path: &Path, kind: EntryKind) -> anyhow::Result<()> {
    match kind {
        EntryKind::File => fs::remove_file(crate::long_path::to_fs(path))
            .with_context(|| format!("Failed to remove file: {}", path.display())),
        EntryKind::Symlink => remove_symlink(path)
            .with_context(|| format!("Failed to remove symlink: {}", path.display())),
        EntryKind::Dir => bail!(
            "A directory cannot be removed as a single entry: {}",
            path.display()
        ),
    }
}

#[cfg(not(windows))]
fn remove_symlink(path: &Path) -> std::io::Result<()> {
    fs::remove_file(crate::long_path::to_fs(path))
}

#[cfg(windows)]
fn remove_symlink(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::FileTypeExt;

    let file_type = fs::symlink_metadata(crate::long_path::to_fs(path))?.file_type();
    if file_type.is_symlink_dir() {
        fs::remove_dir(crate::long_path::to_fs(path))
    } else {
        fs::remove_file(crate::long_path::to_fs(path))
    }
}

pub fn is_case_only_rename(from: &TreePath, to: &TreePath) -> bool {
    let (Some(from_name), Some(to_name)) = (from.name(), to.name()) else {
        return false;
    };
    // ASCII限定比較だと `Ähnlich → ähnlich` 等の非ASCII case-only renameが
    // 通常のrename経路に落ち、case-insensitiveなNTFSでpreflightに衝突する。
    // Windowsの大文字小文字判定の近似としてUnicode小文字化で比較する。
    from.parent() == to.parent()
        && from_name != to_name
        && from_name.to_lowercase() == to_name.to_lowercase()
}

fn failed_parent<'a>(
    operation: &FsOperation,
    failed_directories: &'a [TreePath],
) -> Option<&'a TreePath> {
    let target = match operation {
        FsOperation::Create { path, .. } | FsOperation::Delete { path, .. } => path,
        FsOperation::Move { to, .. } | FsOperation::Copy { to, .. } => to,
    };
    failed_directories
        .iter()
        .find(|parent| parent.is_strict_ancestor_of(target))
}

#[cfg(test)]
mod tests {
    use fyler_core::id::EntryId;
    use fyler_core::undo::{BackupRef, UndoStep};
    use tempfile::tempdir;

    use super::*;

    struct FaultGuard;

    impl FaultGuard {
        fn once(stage: &'static str) -> Self {
            let mut fired = false;
            FAULT_INJECTION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |actual, _| {
                    if actual == stage && !fired {
                        fired = true;
                        Some(anyhow!("test fault at {stage}"))
                    } else {
                        None
                    }
                }));
            });
            Self
        }

        fn stages(stages: &'static [&'static str]) -> Self {
            FAULT_INJECTION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |actual, _| {
                    stages
                        .contains(&actual)
                        .then(|| anyhow!("test fault at {actual}"))
                }));
            });
            Self
        }

        fn permission(stage: &'static str) -> Self {
            FAULT_INJECTION.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |actual, _| {
                    (actual == stage)
                        .then(|| std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
                }));
            });
            Self
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULT_INJECTION.with(|hook| *hook.borrow_mut() = None);
        }
    }

    #[test]
    fn permission_report_keeps_partial_success_without_replaying() {
        let root = tempdir().unwrap();
        let _fault = FaultGuard::permission("create_file");
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("denied.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("created"),
                    kind: EntryKind::Dir,
                },
            ],
        };
        let report = apply_plan(root.path(), &plan);
        assert!(report.permission_denied);
        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert!(matches!(report.results[1].outcome, OpOutcome::Success));
        assert!(!root.path().join("denied.txt").exists());
        assert!(root.path().join("created").is_dir());
    }

    #[test]
    fn transfer_and_import_reports_preserve_permission_errors() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("file"), b"unchanged").unwrap();
        {
            let _fault = FaultGuard::permission("transfer_copy");
            let plan = transfer_plan(
                &source,
                &target,
                vec![transfer_op(
                    TransferKind::Copy,
                    "file",
                    "copy",
                    EntryKind::File,
                )],
            );
            let report = apply_transfer_plan_cancellable(
                &plan,
                &HashSet::new(),
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(report.permission_denied);
            assert!(report.all_failed());
        }
        {
            let _fault = FaultGuard::permission("import_copy");
            let plan = ImportPlan {
                destination: target.clone(),
                effect: DropEffect::Copy,
                ops: vec![ImportOp {
                    source: source.join("file"),
                    target: target.join("copy"),
                }],
            };
            let report = apply_import_plan_cancellable(
                &plan,
                &HashSet::new(),
                &AtomicBool::new(false),
                &mut |_| {},
            );
            assert!(report.permission_denied);
            assert!(report.all_failed());
        }
        assert_eq!(fs::read(source.join("file")).unwrap(), b"unchanged");
        assert!(!target.join("copy").exists());
    }

    #[test]
    fn unrelated_apply_failure_never_requests_elevation() {
        let root = tempdir().unwrap();
        let _fault = FaultGuard::once("create_file");
        let report = apply_plan(
            root.path(),
            &OperationPlan {
                ops: vec![FsOperation::Create {
                    path: TreePath::parse("file"),
                    kind: EntryKind::File,
                }],
            },
        );
        assert!(report.all_failed());
        assert!(!report.permission_denied);
    }

    fn assert_compensation_report<Op>(
        report: CommitReport<Op>,
        compensation_kind: std::io::ErrorKind,
    ) {
        assert_eq!(
            report.permission_denied,
            compensation_kind == std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(report.results.len(), 2);
        match &report.results[0].outcome {
            OpOutcome::Failed { error, progress } => {
                assert_eq!(error, "primary operation failure");
                assert!(progress.is_some());
            }
            outcome => panic!("expected failed overwrite, got {outcome:?}"),
        }
        assert!(matches!(report.results[1].outcome, OpOutcome::Success));
    }

    #[test]
    fn a_destination_created_after_staging_and_the_original_are_both_preserved() {
        let temp = tempdir().unwrap();
        let target = temp.path().join("target.txt");
        fs::write(&target, b"approved old file").unwrap();
        let error = execute_with_staged_overwrite(&target, true, None, || {
            fs::write(&target, b"external new file").unwrap();
            ensure_target_vacant(&target)
        })
        .unwrap_err();
        assert!(error.progress.is_some());
        assert_eq!(fs::read(&target).unwrap(), b"external new file");
        let staged = fs::read_dir(temp.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.file_type().unwrap().is_dir())
            .unwrap();
        assert_eq!(
            fs::read(staged.path().join("target.txt")).unwrap(),
            b"approved old file"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_copy_and_rename_refuse_a_late_destination() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source.txt");
        let target = temp.path().join("target.txt");
        fs::write(&source, b"source file").unwrap();
        fs::write(&target, b"external new file").unwrap();
        for failure in [
            copy_single_into_vacant_path(&source, &target, EntryKind::File).unwrap_err(),
            rename_vacant_entry(&source, &target).unwrap_err(),
        ] {
            assert!(is_destination_conflict(&failure));
            assert_eq!(fs::read(&source).unwrap(), b"source file");
            assert_eq!(fs::read(&target).unwrap(), b"external new file");
        }
    }

    fn assert_compensation_error_reports(compensation_kind: std::io::ErrorKind) {
        for compensation_stage in ["cleanup_staged_target", "restore"] {
            for operation_stage in ["copy_single", "transfer_copy", "import_copy"] {
                let root = tempdir().unwrap();
                let source = root.path().join("source");
                let target = root.path().join("target");
                let continued = root.path().join("continued");
                fs::write(&source, b"source").unwrap();
                fs::write(&target, b"old").unwrap();
                let fault_target = target.clone();
                FAULT_INJECTION.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move |stage, path| {
                        if stage == operation_stage && path == fault_target {
                            fs::write(path, b"incomplete").unwrap();
                            Some(std::io::Error::other("primary operation failure").into())
                        } else if stage == compensation_stage {
                            Some(std::io::Error::from(compensation_kind).into())
                        } else {
                            None
                        }
                    }));
                });
                let _fault = FaultGuard;
                let cancel = AtomicBool::new(false);
                match operation_stage {
                    "copy_single" => {
                        let plan = OperationPlan {
                            ops: ["target", "continued"]
                                .map(|to| FsOperation::Copy {
                                    src: EntryId(1),
                                    from: TreePath::parse("source"),
                                    to: TreePath::parse(to),
                                })
                                .to_vec(),
                        };
                        assert_compensation_report(
                            apply_plan_with_overwrites(
                                root.path(),
                                &plan,
                                &HashSet::from([TreePath::parse("target")]),
                            ),
                            compensation_kind,
                        );
                    }
                    "transfer_copy" => {
                        let plan = transfer_plan(
                            root.path(),
                            root.path(),
                            ["target", "continued"]
                                .map(|to| {
                                    transfer_op(TransferKind::Copy, "source", to, EntryKind::File)
                                })
                                .to_vec(),
                        );
                        assert_compensation_report(
                            apply_transfer_plan_cancellable(
                                &plan,
                                &HashSet::from([target.clone()]),
                                &cancel,
                                &mut |_| {},
                            ),
                            compensation_kind,
                        );
                    }
                    "import_copy" => {
                        let plan = ImportPlan {
                            destination: root.path().to_path_buf(),
                            effect: DropEffect::Copy,
                            ops: vec![import_op(&source, &target), import_op(&source, &continued)],
                        };
                        assert_compensation_report(
                            apply_import_plan_cancellable(
                                &plan,
                                &HashSet::from([target.clone()]),
                                &cancel,
                                &mut |_| {},
                            ),
                            compensation_kind,
                        );
                    }
                    _ => unreachable!(),
                }

                assert_eq!(fs::read(&source).unwrap(), b"source");
                assert_eq!(fs::read(&continued).unwrap(), b"source");
                if compensation_stage == "cleanup_staged_target" {
                    assert_eq!(fs::read(&target).unwrap(), b"incomplete");
                } else {
                    assert!(!target.exists());
                }
                let staging = fs::read_dir(root.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.is_dir())
                    .collect::<Vec<_>>();
                assert_eq!(staging.len(), 1);
                assert_eq!(fs::read(staging[0].join("target")).unwrap(), b"old");
            }
        }
    }

    #[test]
    fn compensation_permission_failures_request_elevation_and_keep_partial_results() {
        assert_compensation_error_reports(std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn compensation_unrelated_failures_do_not_request_elevation() {
        assert_compensation_error_reports(std::io::ErrorKind::Other);
    }

    /// ディレクトリ直下の実際の格納名を返す(ソート済み)。
    ///
    /// NTFSなどcase-insensitiveなFSでは `Path::exists()` がcase違いにも
    /// マッチするため、case-only renameの検証はこれで格納名を完全一致比較する。
    fn stored_entry_names(directory: &Path) -> Vec<String> {
        let mut names = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn backup_payload_path(backup_dir: &Path, backup: &BackupRef) -> PathBuf {
        backup
            .payload_rel
            .split('/')
            .fold(backup_dir.to_path_buf(), |path, component| {
                path.join(component)
            })
    }

    #[test]
    fn pre_cancelled_plan_skips_every_operation_without_touching_filesystem() {
        let root = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("a.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("b.txt"),
                    kind: EntryKind::File,
                },
            ],
        };
        let cancel = AtomicBool::new(true);
        let mut progress = Vec::new();

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &cancel,
            &mut |event| progress.push(event),
            None,
        );

        assert!(report.results.iter().all(|result| matches!(
            &result.outcome,
            OpOutcome::Skipped { reason } if reason.contains("Cancelled by user")
        )));
        assert!(!root.path().join("a.txt").exists());
        assert!(!root.path().join("b.txt").exists());
        assert_eq!(
            progress,
            [ApplyProgress {
                completed: 0,
                total: 2,
                current: None,
            }]
        );
    }

    #[test]
    fn cancellation_requested_during_progress_stops_at_next_operation_boundary() {
        let root = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("a.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("b.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("c.txt"),
                    kind: EntryKind::File,
                },
            ],
        };
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &cancel,
            &mut |event| {
                if event.completed == 0 && event.current.is_some() {
                    cancel.store(true, Ordering::Relaxed);
                }
                progress.push(event);
            },
            None,
        );

        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(
            report.results[1..]
                .iter()
                .all(|result| matches!(result.outcome, OpOutcome::Skipped { .. }))
        );
        assert!(root.path().join("a.txt").is_file());
        assert!(!root.path().join("b.txt").exists());
        assert!(!root.path().join("c.txt").exists());
        assert_eq!(
            progress,
            [
                ApplyProgress {
                    completed: 0,
                    total: 3,
                    current: Some(plan.ops[0].clone()),
                },
                ApplyProgress {
                    completed: 1,
                    total: 3,
                    current: None,
                },
            ]
        );
    }

    #[test]
    fn uncancelled_cancellable_apply_matches_overwrite_entrypoint_report() {
        let first_root = tempdir().unwrap();
        let second_root = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("parent"),
                    kind: EntryKind::Dir,
                },
                FsOperation::Create {
                    path: TreePath::parse("parent/child.txt"),
                    kind: EntryKind::File,
                },
            ],
        };
        let overwrites = HashSet::new();

        let expected = apply_plan_with_overwrites(first_root.path(), &plan, &overwrites);
        let actual = apply_plan_cancellable(
            second_root.path(),
            &plan,
            &overwrites,
            &AtomicBool::new(false),
            &mut |_| {},
            None,
        );

        assert_eq!(actual, expected);
    }

    #[test]
    fn creates_directories_and_files_in_plan_order() {
        let root = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("parent"),
                    kind: EntryKind::Dir,
                },
                FsOperation::Create {
                    path: TreePath::parse("parent/child.txt"),
                    kind: EntryKind::File,
                },
            ],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        assert!(root.path().join("parent/child.txt").is_file());
    }

    #[test]
    fn renames_entries_and_continues_with_later_operations() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"content").unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Move {
                    id: EntryId(1),
                    from: TreePath::parse("a.txt"),
                    to: TreePath::parse("b.txt"),
                },
                FsOperation::Create {
                    path: TreePath::parse("c.txt"),
                    kind: EntryKind::File,
                },
            ],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        assert!(!root.path().join("a.txt").exists());
        assert_eq!(fs::read(root.path().join("b.txt")).unwrap(), b"content");
        assert!(root.path().join("c.txt").is_file());
        assert_eq!(report.results.len(), plan.ops.len());
    }

    #[test]
    fn supports_case_only_rename() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("Name.txt"), b"content").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("Name.txt"),
                to: TreePath::parse("name.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        // NTFSはcase-insensitiveで `Name.txt` の exists() が rename後の
        // `name.txt` にもマッチするため、実際に格納された名前を列挙して検証する。
        assert_eq!(stored_entry_names(root.path()), ["name.txt"]);
        assert_eq!(fs::read(root.path().join("name.txt")).unwrap(), b"content");
    }

    #[cfg(not(windows))]
    #[test]
    fn case_sensitive_directory_uses_normal_rename_preflight_for_case_only_names() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("Name.txt"), b"source").unwrap();
        fs::write(root.path().join("name.txt"), b"existing").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("Name.txt"),
                to: TreePath::parse("name.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("Name.txt")).unwrap(), b"source");
        assert_eq!(fs::read(root.path().join("name.txt")).unwrap(), b"existing");
    }

    #[test]
    fn move_fails_instead_of_overwriting_existing_target() {
        // baseline取得後に外部で移動先が作られた場合(TOCTOU)、fs::renameは
        // 黙って上書きする。preflightで失敗させ、既存内容を守る。
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"source").unwrap();
        fs::write(root.path().join("b.txt"), b"existing").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("a.txt"),
                to: TreePath::parse("b.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("a.txt")).unwrap(), b"source");
        assert_eq!(fs::read(root.path().join("b.txt")).unwrap(), b"existing");
    }

    #[test]
    fn approved_move_recycles_existing_target_before_rename() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("src.txt"), b"source").unwrap();
        fs::write(root.path().join("target.txt"), b"existing").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("src.txt"),
                to: target.clone(),
            }],
        };
        let overwrites = HashSet::from([target]);

        let report = apply_plan_with_overwrites(root.path(), &plan, &overwrites);

        assert!(report.all_succeeded());
        assert!(!root.path().join("src.txt").exists());
        assert_eq!(fs::read(root.path().join("target.txt")).unwrap(), b"source");
    }

    #[test]
    fn approved_move_stops_if_target_is_a_directory() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("src.txt"), b"source").unwrap();
        fs::create_dir(root.path().join("target")).unwrap();
        let target = TreePath::parse("target");
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("src.txt"),
                to: target.clone(),
            }],
        };
        let overwrites = HashSet::from([target]);

        let report = apply_plan_with_overwrites(root.path(), &plan, &overwrites);

        assert!(matches!(
            &report.results[0].outcome,
            OpOutcome::Failed { error, .. }
                if error.contains("destination became a directory")
        ));
        assert_eq!(fs::read(root.path().join("src.txt")).unwrap(), b"source");
        assert!(root.path().join("target").is_dir());
    }

    #[test]
    fn approved_create_file_failure_restores_original_target() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("target.txt"), b"original").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Create {
                path: target.clone(),
                kind: EntryKind::File,
            }],
        };
        let _fault = FaultGuard::once("create_file");

        let report = apply_plan_with_overwrites(root.path(), &plan, &HashSet::from([target]));

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(
            fs::read(root.path().join("target.txt")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn approved_create_dir_failure_restores_original_file_target() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("target"), b"original").unwrap();
        let target = TreePath::parse("target");
        let plan = OperationPlan {
            ops: vec![FsOperation::Create {
                path: target.clone(),
                kind: EntryKind::Dir,
            }],
        };
        let _fault = FaultGuard::once("create_dir");

        let report = apply_plan_with_overwrites(root.path(), &plan, &HashSet::from([target]));

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("target")).unwrap(), b"original");
    }

    #[test]
    fn approved_move_failure_restores_source_target_and_discards_undo_backup() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        fs::write(root.path().join("source.txt"), b"source").unwrap();
        fs::write(root.path().join("target.txt"), b"original").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("source.txt"),
                to: target.clone(),
            }],
        };
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );
        let _fault = FaultGuard::once("rename");

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::from([target]),
            &AtomicBool::new(false),
            &mut |_| {},
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("source.txt")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.path().join("target.txt")).unwrap(),
            b"original"
        );
        assert!(transaction.steps.is_empty());
        assert_eq!(transaction.backup_dir, None);
        assert!(!backup.path().join("payload/0/target.txt").exists());
    }

    #[test]
    fn approved_copy_failure_restores_original_without_incomplete_target() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source.txt"), b"source").unwrap();
        fs::write(root.path().join("target.txt"), b"original").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("source.txt"),
                to: target.clone(),
            }],
        };
        let _fault = FaultGuard::once("copy_single");

        let report = apply_plan_with_overwrites(root.path(), &plan, &HashSet::from([target]));

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("source.txt")).unwrap(), b"source");
        assert_eq!(
            fs::read(root.path().join("target.txt")).unwrap(),
            b"original"
        );
    }

    #[test]
    fn restore_failure_reports_staged_path_for_manual_recovery() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source.txt"), b"source").unwrap();
        fs::write(root.path().join("target.txt"), b"original").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("source.txt"),
                to: target.clone(),
            }],
        };
        let _fault = FaultGuard::stages(&["rename", "restore"]);

        let report = apply_plan_with_overwrites(root.path(), &plan, &HashSet::from([target]));

        assert!(matches!(
            &report.results[0].outcome,
            OpOutcome::Failed { progress: Some(progress), .. }
                if progress.contains(".fyler-staged-")
                    && progress.contains("manually")
                    && progress.contains("target.txt")
        ));
        assert_eq!(fs::read(root.path().join("source.txt")).unwrap(), b"source");
        assert!(!root.path().join("target.txt").exists());
        assert!(fs::read_dir(root.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".fyler-staged-")
        }));
    }

    #[test]
    fn trash_commit_failure_keeps_operation_result_and_reports_staged_path() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("source.txt"), b"source").unwrap();
        fs::write(root.path().join("target.txt"), b"original").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("source.txt"),
                to: target.clone(),
            }],
        };
        let _fault = FaultGuard::once("commit_to_trash");

        let report = apply_plan_with_overwrites(root.path(), &plan, &HashSet::from([target]));

        assert!(matches!(
            &report.results[0].outcome,
            OpOutcome::Failed { progress: Some(progress), .. }
                if progress.contains("operation completed") && progress.contains(".fyler-staged-")
        ));
        assert!(!root.path().join("source.txt").exists());
        assert_eq!(fs::read(root.path().join("target.txt")).unwrap(), b"source");
    }

    #[test]
    fn copy_fails_instead_of_overwriting_existing_target() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"source").unwrap();
        fs::write(root.path().join("b.txt"), b"existing").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("a.txt"),
                to: TreePath::parse("b.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("b.txt")).unwrap(), b"existing");
    }

    #[test]
    fn create_file_fails_without_truncating_existing_target() {
        // fs::File::createは既存ファイルを黙って0バイトに切り詰める。
        // create_newで失敗させ、既存内容を守る。
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"existing").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Create {
                path: TreePath::parse("a.txt"),
                kind: EntryKind::File,
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("a.txt")).unwrap(), b"existing");
    }

    #[test]
    fn supports_non_ascii_case_only_rename() {
        // `Ähnlich → ähnlich` はASCII限定比較だとcase-only判定から漏れ、
        // case-insensitiveなNTFSで通常rename経路のpreflightに衝突する。
        // Unicode小文字化での判定を固定する(実FS挙動はcase-sensitiveな
        // Linuxでは経路によらず成功するため、判定関数も直接検証する)。
        assert!(is_case_only_rename(
            &TreePath::parse("Ähnlich.txt"),
            &TreePath::parse("ähnlich.txt"),
        ));

        let root = tempdir().unwrap();
        fs::write(root.path().join("Ähnlich.txt"), b"content").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("Ähnlich.txt"),
                to: TreePath::parse("ähnlich.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        // supports_case_only_rename と同じ理由で、格納名の完全一致で検証する。
        assert_eq!(stored_entry_names(root.path()), ["ähnlich.txt"]);
        assert_eq!(
            fs::read(root.path().join("ähnlich.txt")).unwrap(),
            b"content"
        );
    }

    #[test]
    fn skips_descendants_after_parent_directory_create_failure() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("parent"), b"conflict").unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("parent"),
                    kind: EntryKind::Dir,
                },
                FsOperation::Create {
                    path: TreePath::parse("parent/child.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("sibling.txt"),
                    kind: EntryKind::File,
                },
            ],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Skipped { .. }
        ));
        assert!(matches!(report.results[2].outcome, OpOutcome::Success));
        assert!(!root.path().join("parent/child.txt").exists());
        assert!(root.path().join("sibling.txt").is_file());
    }

    #[test]
    fn copies_file_and_preserves_source() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"content").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("a.txt"),
                to: TreePath::parse("b.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        assert_eq!(fs::read(root.path().join("a.txt")).unwrap(), b"content");
        assert_eq!(fs::read(root.path().join("b.txt")).unwrap(), b"content");
    }

    #[test]
    fn copies_directory_recursively_and_preserves_source() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::create_dir(root.path().join("dir/nested")).unwrap();
        fs::write(root.path().join("dir/first.txt"), b"first").unwrap();
        fs::write(root.path().join("dir/nested/second.txt"), b"second").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("dir"),
                to: TreePath::parse("dir2"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        assert_eq!(
            fs::read(root.path().join("dir/first.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            fs::read(root.path().join("dir/nested/second.txt")).unwrap(),
            b"second"
        );
        assert_eq!(
            fs::read(root.path().join("dir2/first.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            fs::read(root.path().join("dir2/nested/second.txt")).unwrap(),
            b"second"
        );
    }

    #[test]
    fn recorder_records_create_copy_move_delete_steps_in_execution_order() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        fs::write(root.path().join("copy-src.txt"), b"copy").unwrap();
        fs::write(root.path().join("move-src.txt"), b"move").unwrap();
        fs::write(root.path().join("delete-me.txt"), b"delete").unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("created.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Copy {
                    src: EntryId(1),
                    from: TreePath::parse("copy-src.txt"),
                    to: TreePath::parse("copied.txt"),
                },
                FsOperation::Move {
                    id: EntryId(2),
                    from: TreePath::parse("move-src.txt"),
                    to: TreePath::parse("moved.txt"),
                },
                FsOperation::Delete {
                    id: EntryId(3),
                    path: TreePath::parse("delete-me.txt"),
                },
            ],
        };
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &AtomicBool::new(false),
            &mut |_| {},
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(report.all_succeeded());
        assert_eq!(transaction.steps.len(), 4);
        assert_eq!(transaction.backup_dir, Some(backup.path().to_path_buf()));
        assert!(matches!(
            &transaction.steps[0],
            UndoStep::RemoveCreated { path, identity: Some(_), post }
                if path == &absolute_path(&root.path().join("created.txt"))
                    && path.is_absolute()
                    && post.kind == EntryKind::File
        ));
        assert!(matches!(
            &transaction.steps[1],
            UndoStep::RemoveCopied { path, identity: Some(_), post, manifest: None }
                if path == &absolute_path(&root.path().join("copied.txt"))
                    && path.is_absolute()
                    && post.kind == EntryKind::File
        ));
        assert!(matches!(
            &transaction.steps[2],
            UndoStep::MoveBack { from, to, identity: Some(_), post, case_only: false }
                if from == &absolute_path(&root.path().join("move-src.txt"))
                    && to == &absolute_path(&root.path().join("moved.txt"))
                    && from.is_absolute()
                    && to.is_absolute()
                    && post.kind == EntryKind::File
        ));
        let UndoStep::RestoreDeleted {
            path,
            backup: reference,
            ..
        } = &transaction.steps[3]
        else {
            panic!("delete step should record RestoreDeleted");
        };
        assert_eq!(path, &absolute_path(&root.path().join("delete-me.txt")));
        assert!(path.is_absolute());
        assert_eq!(reference.kind, EntryKind::File);
        assert_eq!(
            fs::read(backup_payload_path(backup.path(), reference)).unwrap(),
            b"delete"
        );
    }

    #[test]
    fn recorder_records_directory_copy_manifest() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::create_dir(root.path().join("dir/nested")).unwrap();
        fs::write(root.path().join("dir/nested/file.txt"), b"nested").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("dir"),
                to: TreePath::parse("dir-copy"),
            }],
        };
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &AtomicBool::new(false),
            &mut |_| {},
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(report.all_succeeded());
        assert!(matches!(
            &transaction.steps[0],
            UndoStep::RemoveCopied { manifest: Some(manifest), post, .. }
                if post.kind == EntryKind::Dir
                    && manifest.iter().any(|entry| entry.rel_path == "nested/file.txt")
        ));
    }

    #[test]
    fn recorder_delete_backup_failure_leaves_source_untouched() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        fs::write(root.path().join("victim.txt"), b"victim").unwrap();
        fs::write(backup.path().join("payload"), b"not a directory").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Delete {
                id: EntryId(1),
                path: TreePath::parse("victim.txt"),
            }],
        };
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &AtomicBool::new(false),
            &mut |_| {},
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(root.path().join("victim.txt")).unwrap(), b"victim");
        assert!(transaction.steps.is_empty());
        assert_eq!(transaction.backup_dir, None);
    }

    #[test]
    fn recorder_records_overwrite_backup_before_move_step() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        fs::write(root.path().join("src.txt"), b"source").unwrap();
        fs::write(root.path().join("target.txt"), b"existing").unwrap();
        let target = TreePath::parse("target.txt");
        let plan = OperationPlan {
            ops: vec![FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("src.txt"),
                to: target.clone(),
            }],
        };
        let overwrites = HashSet::from([target]);
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &overwrites,
            &AtomicBool::new(false),
            &mut |_| {},
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(report.all_succeeded());
        assert_eq!(transaction.steps.len(), 2);
        let UndoStep::RestoreOverwritten {
            path,
            backup: reference,
        } = &transaction.steps[0]
        else {
            panic!("overwrite backup should be recorded first");
        };
        assert_eq!(path, &absolute_path(&root.path().join("target.txt")));
        assert_eq!(
            fs::read(backup_payload_path(backup.path(), reference)).unwrap(),
            b"existing"
        );
        assert!(matches!(
            &transaction.steps[1],
            UndoStep::MoveBack { from, to, .. }
                if from == &absolute_path(&root.path().join("src.txt"))
                    && to == &absolute_path(&root.path().join("target.txt"))
        ));
    }

    #[test]
    fn recorder_keeps_only_successful_steps_after_later_failure() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("created.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("missing-parent/child.txt"),
                    kind: EntryKind::File,
                },
            ],
        };
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &AtomicBool::new(false),
            &mut |_| {},
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(transaction.steps.len(), 1);
        assert!(matches!(
            &transaction.steps[0],
            UndoStep::RemoveCreated { path, .. }
                if path == &absolute_path(&root.path().join("created.txt"))
        ));
    }

    #[test]
    fn recorder_keeps_only_executed_steps_after_cancellation() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        let plan = OperationPlan {
            ops: vec![
                FsOperation::Create {
                    path: TreePath::parse("a.txt"),
                    kind: EntryKind::File,
                },
                FsOperation::Create {
                    path: TreePath::parse("b.txt"),
                    kind: EntryKind::File,
                },
            ],
        };
        let cancel = AtomicBool::new(false);
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );

        let report = apply_plan_cancellable(
            root.path(),
            &plan,
            &HashSet::new(),
            &cancel,
            &mut |event| {
                if event.completed == 0 && event.current.is_some() {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            Some(&mut recorder),
        );
        let transaction = recorder.into_transaction();

        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Skipped { .. }
        ));
        assert_eq!(transaction.steps.len(), 1);
        assert!(matches!(
            &transaction.steps[0],
            UndoStep::RemoveCreated { path, .. }
                if path == &absolute_path(&root.path().join("a.txt"))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn copies_symlink_as_one_entry_without_descending() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::create_dir(root.path().join("outside")).unwrap();
        fs::write(root.path().join("outside/file.txt"), b"outside").unwrap();
        std::os::unix::fs::symlink("../outside", root.path().join("dir/link")).unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("dir"),
                to: TreePath::parse("dir2"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(report.all_succeeded());
        assert!(
            fs::symlink_metadata(root.path().join("dir2/link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(root.path().join("dir2/link")).unwrap(),
            PathBuf::from("../outside")
        );
    }

    #[test]
    fn file_copy_failure_includes_progress() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.txt"), b"content").unwrap();
        let plan = OperationPlan {
            ops: vec![FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("a.txt"),
                to: TreePath::parse("missing/b.txt"),
            }],
        };

        let report = apply_plan(root.path(), &plan);

        assert!(matches!(
            &report.results[0].outcome,
            OpOutcome::Failed {
                progress: Some(progress),
                ..
            } if progress.contains("0/1")
        ));
    }

    #[test]
    fn cross_volume_file_move_helper_copies_then_removes_source() {
        let root = tempdir().unwrap();
        let source = root.path().join("a.txt");
        let target = root.path().join("b.txt");
        fs::write(&source, b"content").unwrap();

        move_file_across_volumes(&source, &target, EntryKind::File).unwrap();

        assert!(!source.exists());
        assert_eq!(fs::read(target).unwrap(), b"content");
    }

    #[test]
    fn cross_volume_directory_move_helper_copies_then_removes_source() {
        let root = tempdir().unwrap();
        let source = root.path().join("dir");
        let target = root.path().join("dir2");
        fs::create_dir(&source).unwrap();
        fs::create_dir(source.join("nested")).unwrap();
        fs::write(source.join("nested/file.txt"), b"content").unwrap();

        move_directory_across_volumes(&source, &target).unwrap();

        assert!(!source.exists());
        assert_eq!(
            fs::read(target.join("nested/file.txt")).unwrap(),
            b"content"
        );
    }

    #[test]
    fn cross_volume_directory_move_preserves_new_source_entries() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("copied.txt"), b"copied").unwrap();
        FAULT_INJECTION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|stage, path| {
                if stage == "directory_source_removal" {
                    fs::write(path.join("new.txt"), b"new arrival").unwrap();
                }
                None
            }));
        });
        let _fault = FaultGuard;

        let result = move_directory_across_volumes(&source, &target);

        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new arrival");
        assert_eq!(fs::read(target.join("copied.txt")).unwrap(), b"copied");
        assert!(!target.join("new.txt").exists());
        let failure = result.unwrap_err();
        let progress = failure.progress.unwrap();
        assert!(progress.contains("Copy complete: 1/1 entries"));
        assert!(progress.contains(&source.display().to_string()));
        assert!(progress.contains(&target.display().to_string()));
    }

    #[test]
    fn cross_volume_directory_move_partial_removal_retains_overwrite_recovery() {
        let root = tempdir().unwrap();
        let backup = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("removed.txt"), b"removed source bytes").unwrap();
        fs::write(source.join("remaining.txt"), b"remaining source bytes").unwrap();
        fs::write(&target, b"original target bytes").unwrap();
        let mut recorder = UndoRecorder::new(
            "tx".to_owned(),
            root.path().to_path_buf(),
            backup.path().to_path_buf(),
        );
        FAULT_INJECTION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|stage, path| {
                if stage == "directory_source_removal" {
                    fs::remove_file(path.join("removed.txt")).unwrap();
                    return Some(anyhow!("source removal failed after first entry"));
                }
                None
            }));
        });
        let _fault = FaultGuard;

        let failure = execute_with_staged_overwrite(&target, true, Some(&mut recorder), || {
            move_directory_across_volumes(&source, &target)
        })
        .unwrap_err();

        assert!(!source.join("removed.txt").exists());
        assert_eq!(
            fs::read(source.join("remaining.txt")).unwrap(),
            b"remaining source bytes"
        );
        assert_eq!(
            fs::read(target.join("removed.txt")).unwrap(),
            b"removed source bytes"
        );
        assert_eq!(
            fs::read(target.join("remaining.txt")).unwrap(),
            b"remaining source bytes"
        );
        let staged = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".fyler-staged-")
            })
            .unwrap()
            .join("target");
        assert_eq!(fs::read(&staged).unwrap(), b"original target bytes");
        assert_eq!(
            fs::read(backup.path().join("payload/0/target")).unwrap(),
            b"original target bytes"
        );
        assert!(
            failure
                .error
                .to_string()
                .contains("Failed to remove source")
        );
        let progress = failure.progress.unwrap();
        assert!(progress.contains("Copy complete: 2/2 entries"));
        assert!(progress.contains(&source.display().to_string()));
        assert!(progress.contains(&target.display().to_string()));
        assert!(progress.contains(&staged.display().to_string()));
        assert!(progress.contains("payload/0/target"));
        assert!(progress.contains("manually"));
    }

    #[test]
    fn cross_volume_directory_move_fault_after_first_removal_keeps_copied_bytes() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("nested/file.txt"), b"copied bytes").unwrap();
        fs::write(&target, b"original bytes").unwrap();
        let _fault = FaultGuard::once("directory_source_entry_removed");

        let failure = execute_with_staged_overwrite(&target, true, None, || {
            move_directory_across_volumes(&source, &target)
        })
        .unwrap_err();

        assert!(source.join("nested").is_dir());
        assert!(!source.join("nested/file.txt").exists());
        assert_eq!(
            fs::read(target.join("nested/file.txt")).unwrap(),
            b"copied bytes"
        );
        let staged = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".fyler-staged-")
            })
            .unwrap()
            .join("target");
        assert_eq!(fs::read(&staged).unwrap(), b"original bytes");
        let progress = failure.progress.unwrap();
        assert!(progress.contains("Copy complete: 2/2 entries"));
        assert!(progress.contains("source removal complete: 1/2 entries"));
        assert!(progress.contains(&staged.display().to_string()));
    }

    fn transfer_plan(from_root: &Path, to_root: &Path, ops: Vec<TransferOp>) -> TransferPlan {
        TransferPlan {
            from_root: from_root.to_path_buf(),
            to_root: to_root.to_path_buf(),
            ops,
        }
    }

    fn transfer_op(kind: TransferKind, from: &str, to: &str, entry_kind: EntryKind) -> TransferOp {
        TransferOp {
            kind,
            from: TreePath::parse(from),
            to: TreePath::parse(to),
            entry_kind,
        }
    }

    #[test]
    fn transfer_applies_same_volume_move_and_copy() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("move.txt"), b"move").unwrap();
        fs::write(source.join("copy.txt"), b"copy").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![
                transfer_op(TransferKind::Move, "move.txt", "moved.txt", EntryKind::File),
                transfer_op(
                    TransferKind::Copy,
                    "copy.txt",
                    "copied.txt",
                    EntryKind::File,
                ),
            ],
        );
        let cancel = AtomicBool::new(false);

        let report = apply_transfer_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |_| {});

        assert!(report.all_succeeded());
        assert_eq!(report.results.len(), plan.ops.len());
        assert!(!source.join("move.txt").exists());
        assert_eq!(fs::read(target.join("moved.txt")).unwrap(), b"move");
        assert_eq!(fs::read(source.join("copy.txt")).unwrap(), b"copy");
        assert_eq!(fs::read(target.join("copied.txt")).unwrap(), b"copy");
    }

    #[test]
    fn transfer_report_preserves_partial_failure_in_plan_order() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("present.txt"), b"present").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![
                transfer_op(
                    TransferKind::Copy,
                    "present.txt",
                    "copied.txt",
                    EntryKind::File,
                ),
                transfer_op(
                    TransferKind::Copy,
                    "missing.txt",
                    "missing-copy.txt",
                    EntryKind::File,
                ),
            ],
        );
        let cancel = AtomicBool::new(false);

        let report = apply_transfer_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |_| {});

        assert_eq!(report.results.len(), plan.ops.len());
        assert_eq!(report.results[0].op, plan.ops[0]);
        assert_eq!(report.results[1].op, plan.ops[1]);
        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(target.join("copied.txt")).unwrap(), b"present");
    }

    #[test]
    fn transfer_only_recycles_preflight_approved_file_overwrite() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::write(target.join("occupied.txt"), b"old").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![transfer_op(
                TransferKind::Copy,
                "new.txt",
                "occupied.txt",
                EntryKind::File,
            )],
        );
        let cancel = AtomicBool::new(false);
        let approved = HashSet::from([absolute_path(&target.join("occupied.txt"))]);

        let report = apply_transfer_plan_cancellable(&plan, &approved, &cancel, &mut |_| {});

        assert!(report.all_succeeded());
        assert_eq!(fs::read(target.join("occupied.txt")).unwrap(), b"new");
        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
    }

    #[test]
    fn transfer_move_failure_restores_source_and_original_target() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::write(target.join("occupied.txt"), b"old").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![transfer_op(
                TransferKind::Move,
                "new.txt",
                "occupied.txt",
                EntryKind::File,
            )],
        );
        let approved = HashSet::from([absolute_path(&target.join("occupied.txt"))]);
        let _fault = FaultGuard::once("transfer_move");

        let report =
            apply_transfer_plan_cancellable(&plan, &approved, &AtomicBool::new(false), &mut |_| {});

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
        assert_eq!(fs::read(target.join("occupied.txt")).unwrap(), b"old");
    }

    #[test]
    fn transfer_copy_failure_restores_original_target() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::write(target.join("occupied.txt"), b"old").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![transfer_op(
                TransferKind::Copy,
                "new.txt",
                "occupied.txt",
                EntryKind::File,
            )],
        );
        let approved = HashSet::from([absolute_path(&target.join("occupied.txt"))]);
        let _fault = FaultGuard::once("transfer_copy");

        let report =
            apply_transfer_plan_cancellable(&plan, &approved, &AtomicBool::new(false), &mut |_| {});

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
        assert_eq!(fs::read(target.join("occupied.txt")).unwrap(), b"old");
    }

    #[test]
    fn transfer_toctou_guard_preserves_unapproved_target() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::write(target.join("occupied.txt"), b"old").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![transfer_op(
                TransferKind::Move,
                "new.txt",
                "occupied.txt",
                EntryKind::File,
            )],
        );
        let cancel = AtomicBool::new(false);

        let report = apply_transfer_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |_| {});

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(target.join("occupied.txt")).unwrap(), b"old");
        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
    }

    #[test]
    fn transfer_approved_overwrite_stops_if_target_became_directory() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::create_dir(target.join("occupied")).unwrap();
        fs::write(target.join("occupied/child.txt"), b"keep").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![transfer_op(
                TransferKind::Copy,
                "new.txt",
                "occupied",
                EntryKind::File,
            )],
        );
        let cancel = AtomicBool::new(false);
        let approved = HashSet::from([absolute_path(&target.join("occupied"))]);

        let report = apply_transfer_plan_cancellable(&plan, &approved, &cancel, &mut |_| {});

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(
            fs::read(target.join("occupied/child.txt")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn transfer_cancel_skips_remaining_operations() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("first.txt"), b"first").unwrap();
        fs::write(source.join("second.txt"), b"second").unwrap();
        let plan = transfer_plan(
            &source,
            &target,
            vec![
                transfer_op(
                    TransferKind::Copy,
                    "first.txt",
                    "first.txt",
                    EntryKind::File,
                ),
                transfer_op(
                    TransferKind::Copy,
                    "second.txt",
                    "second.txt",
                    EntryKind::File,
                ),
            ],
        );
        let cancel = AtomicBool::new(false);

        let report =
            apply_transfer_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |progress| {
                if progress.current.is_some() {
                    cancel.store(true, Ordering::Relaxed);
                }
            });

        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Skipped { .. }
        ));
        assert!(target.join("first.txt").exists());
        assert!(!target.join("second.txt").exists());
    }

    fn import_op(source: &Path, target: &Path) -> ImportOp {
        ImportOp {
            source: source.to_path_buf(),
            target: target.to_path_buf(),
        }
    }

    #[test]
    fn import_applies_copy_and_move() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("copy.txt"), b"copy").unwrap();
        fs::write(source.join("move.txt"), b"move").unwrap();
        let copy_plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Copy,
            ops: vec![import_op(&source.join("copy.txt"), &dest.join("copy.txt"))],
        };
        let move_plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Move,
            ops: vec![import_op(&source.join("move.txt"), &dest.join("move.txt"))],
        };
        let cancel = AtomicBool::new(false);

        let copy_report =
            apply_import_plan_cancellable(&copy_plan, &HashSet::new(), &cancel, &mut |_| {});
        let move_report =
            apply_import_plan_cancellable(&move_plan, &HashSet::new(), &cancel, &mut |_| {});

        assert!(copy_report.all_succeeded());
        assert!(move_report.all_succeeded());
        assert_eq!(fs::read(source.join("copy.txt")).unwrap(), b"copy");
        assert_eq!(fs::read(dest.join("copy.txt")).unwrap(), b"copy");
        assert!(!source.join("move.txt").exists());
        assert_eq!(fs::read(dest.join("move.txt")).unwrap(), b"move");
    }

    #[test]
    fn import_report_preserves_partial_failure_in_plan_order() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("present.txt"), b"present").unwrap();
        let plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Copy,
            ops: vec![
                import_op(&source.join("present.txt"), &dest.join("present.txt")),
                import_op(&source.join("missing.txt"), &dest.join("missing.txt")),
            ],
        };
        let cancel = AtomicBool::new(false);

        let report = apply_import_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |_| {});

        assert_eq!(report.results.len(), plan.ops.len());
        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(dest.join("present.txt")).unwrap(), b"present");
        // Cutはsourceを削除しない: 実行直前の存在検証で失敗しても他のsourceは無傷。
        assert_eq!(fs::read(source.join("present.txt")).unwrap(), b"present");
    }

    #[test]
    fn import_only_recycles_preflight_approved_file_overwrite() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::write(dest.join("occupied.txt"), b"old").unwrap();
        let plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Copy,
            ops: vec![import_op(
                &source.join("new.txt"),
                &dest.join("occupied.txt"),
            )],
        };
        let cancel = AtomicBool::new(false);
        let approved = HashSet::from([absolute_path(&dest.join("occupied.txt"))]);

        let report = apply_import_plan_cancellable(&plan, &approved, &cancel, &mut |_| {});

        assert!(report.all_succeeded());
        assert_eq!(fs::read(dest.join("occupied.txt")).unwrap(), b"new");
        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
    }

    #[test]
    fn import_move_without_approval_fails_and_leaves_source_intact() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("new.txt"), b"new").unwrap();
        fs::write(dest.join("occupied.txt"), b"old").unwrap();
        let plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Move,
            ops: vec![import_op(
                &source.join("new.txt"),
                &dest.join("occupied.txt"),
            )],
        };
        let cancel = AtomicBool::new(false);

        let report = apply_import_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |_| {});

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
        assert_eq!(fs::read(dest.join("occupied.txt")).unwrap(), b"old");
    }

    #[test]
    fn import_cancel_skips_remaining_operations() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(source.join("first.txt"), b"first").unwrap();
        fs::write(source.join("second.txt"), b"second").unwrap();
        let plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Copy,
            ops: vec![
                import_op(&source.join("first.txt"), &dest.join("first.txt")),
                import_op(&source.join("second.txt"), &dest.join("second.txt")),
            ],
        };
        let cancel = AtomicBool::new(false);

        let report =
            apply_import_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |progress| {
                if progress.current.is_some() {
                    cancel.store(true, Ordering::Relaxed);
                }
            });

        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        assert!(matches!(
            report.results[1].outcome,
            OpOutcome::Skipped { .. }
        ));
        assert!(dest.join("first.txt").exists());
        assert!(!dest.join("second.txt").exists());
    }

    #[test]
    fn import_source_removed_after_plan_built_fails_without_touching_destination() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::create_dir(&dest).unwrap();
        // sourceは存在しない(preflight後・apply直前に外部で消えた状況を模す)。
        let plan = ImportPlan {
            destination: dest.clone(),
            effect: DropEffect::Move,
            ops: vec![import_op(&source.join("gone.txt"), &dest.join("gone.txt"))],
        };
        let cancel = AtomicBool::new(false);

        let report = apply_import_plan_cancellable(&plan, &HashSet::new(), &cancel, &mut |_| {});

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { .. }
        ));
        assert!(!dest.join("gone.txt").exists());
    }
}
