//! extract: zipアーカイブの展開(右クリックメニュー「Extract Here」系)。
//!
//! 実装契約:
//! - ZIP展開は Undo 対象外だが、承認済みの展開処理は既存 journal に記録する。
//! - **非UTF-8エントリ名は全体拒否**する(既知の制限)。SJIS等で名前を格納した
//!   zipは preflight でエラーになる。silent lossy 変換で文字化けした
//!   パスを作るよりも明示的に失敗する方針
//! - 実FS APIへ渡す直前のパスは必ず [`crate::long_path::to_fs`] を通す
//! - preflight は読み取り専用。承認したエントリの構成と CRC を再照合してから dest_dir を作る。
//!   宛先の作成は apply が行い、
//!   dest_dir の作成に失敗した場合は全opを [`OpOutcome::Failed`] として報告する
//!   (zipファイル自体を開けない場合も同様)
//! - ファイルはサイズと CRC の検証後にだけ最終名に公開する。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome, OpResult};
use fyler_core::undo::FileIdentity;
use fyler_core::win_naming::{find_reserved_char, has_invalid_trailing, is_reserved_name};
use zip::ZipArchive;

mod output;

/// zip内の1エントリの展開操作。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractOp {
    /// zip内の正規化済み相対パス(表示用)。
    pub name: String,
    /// 展開先の絶対パス。
    pub target: PathBuf,
    /// ディレクトリエントリか。
    pub is_dir: bool,
}

/// preflight済みのzip展開計画。
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtractPlan {
    pub archive: PathBuf,
    pub dest_dir: PathBuf,
    /// zip内エントリ順。
    pub ops: Vec<ExtractOp>,
    /// 宣言された合計展開サイズ(bytes)。
    pub total_bytes: u64,
    /// Declared uncompressed size and CRC, in the same order as the operations.
    pub signatures: Vec<(u64, u32)>,
    pub parent_identity: Option<FileIdentity>,
}

/// zip展開のpreflight。**読み取り専用**でFSへは一切書き込まない。
///
/// エラー条件(いずれも計画全体を拒否する):
/// - `dest_dir` が既に存在する(ファイル・symlinkを含む)
/// - zipを開けない・壊れている
/// - エントリ名が親参照・絶対パス・Windows の予約名を含む
/// - 展開先が重複する、またはエントリに通常ファイルとディレクトリ以外の種別がある
/// - エントリ名が非UTF-8(生バイトがUTF-8でない、またはUTF-8宣言なしの
///   非ASCII名。cp437へのsilent lossy変換は許さない)
pub fn preflight_extract(archive: &Path, dest_dir: &Path) -> anyhow::Result<ExtractPlan> {
    match fs::symlink_metadata(crate::long_path::to_fs(dest_dir)) {
        Ok(_) => bail!("Extract destination already exists: {}", dest_dir.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Check whether the extract destination is vacant"),
    }
    let mut plan = inspect_archive(&mut open_archive(archive)?, archive, dest_dir)?;
    let parent = dest_dir
        .parent()
        .context("Missing ZIP destination parent")?;
    plan.parent_identity = Some(crate::identity::capture_identity(parent)?);
    Ok(plan)
}

fn inspect_archive(
    zip: &mut ZipArchive<fs::File>,
    archive: &Path,
    dest_dir: &Path,
) -> anyhow::Result<ExtractPlan> {
    let mut ops = Vec::with_capacity(zip.len());
    let mut signatures = Vec::with_capacity(zip.len());
    let mut directories = HashMap::new();
    let mut entries = HashSet::new();
    let mut total_bytes: u64 = 0;
    for index in 0..zip.len() {
        let entry = zip
            .by_index_raw(index)
            .with_context(|| format!("Failed to read zip entry #{index}: {}", archive.display()))?;
        // 生バイトがUTF-8であり、かつzipクレートのデコード結果と一致することを
        // 要求する(UTF-8宣言なしの非ASCII名はcp437でデコードされ食い違う)。
        let raw_name = std::str::from_utf8(entry.name_raw()).map_err(|_| {
            anyhow!(
                "Zip entry #{index} has a non-UTF-8 entry name (raw bytes: {:?}): {}",
                entry.name_raw(),
                archive.display()
            )
        })?;
        let decoded_name = entry.name().with_context(|| {
            format!("Failed to decode zip entry #{index}: {}", archive.display())
        })?;
        if decoded_name != raw_name {
            bail!(
                "Zip entry #{index} has a non-UTF-8 entry name (encoding not declared as UTF-8): {}",
                archive.display()
            );
        }
        let relative = safe_entry_path(raw_name)?;
        ensure!(!entry.encrypted(), "ZIP entry is encrypted: {raw_name}");
        let expected_type = if entry.is_dir() { 0o040000 } else { 0o100000 };
        let kind = entry.unix_mode().unwrap_or_default() & 0o170000;
        ensure!(
            kind == 0 || kind == expected_type,
            "Unsupported ZIP entry type: {raw_name}"
        );
        let key = normalized_entry_name(&relative).to_uppercase();
        ensure!(
            entries.insert(key.clone()),
            "Duplicate zip entry: {raw_name}"
        );
        for parent in relative
            .ancestors()
            .skip(1)
            .take_while(|path| !path.as_os_str().is_empty())
        {
            let parent_key = normalized_entry_name(parent).to_uppercase();
            ensure!(
                *directories.entry(parent_key).or_insert(true),
                "Zip entry has a file as its parent: {raw_name}"
            );
        }
        if let Some(previous) = directories.insert(key, entry.is_dir()) {
            ensure!(
                previous == entry.is_dir(),
                "Conflicting file and directory entries: {raw_name}"
            );
        }
        total_bytes = total_bytes
            .checked_add(entry.size())
            .context("ZIP expansion size exceeds the supported range")?;
        signatures.push((entry.size(), entry.crc32()));
        ops.push(ExtractOp {
            name: normalized_entry_name(&relative),
            target: dest_dir.join(&relative),
            is_dir: entry.is_dir(),
        });
    }

    Ok(ExtractPlan {
        archive: archive.to_path_buf(),
        dest_dir: dest_dir.to_path_buf(),
        ops,
        total_bytes,
        signatures,
        parent_identity: None,
    })
}

fn safe_entry_path(raw: &str) -> anyhow::Result<PathBuf> {
    let mut relative = PathBuf::new();
    let components = raw.trim_end_matches(['/', '\\']).split(['/', '\\']);
    for component in components {
        ensure!(
            !component.is_empty()
                && component != "."
                && component != ".."
                && find_reserved_char(component).is_none()
                && !is_reserved_name(component)
                && !has_invalid_trailing(component),
            "Unsafe zip entry name: {raw}"
        );
        relative.push(component);
    }
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "Unsafe zip entry name: {raw}"
    );
    Ok(relative)
}

pub enum ExtractRecord<'a> {
    Starting {
        index: usize,
        staged: Option<&'a Path>,
    },
    Finished {
        index: usize,
        outcome: &'a OpOutcome,
    },
}

/// 承認済みの[`ExtractPlan`]を実行する。
///
/// 実装契約([`crate::apply::apply_import_plan_cancellable`]の様式を踏襲):
/// - `plan.ops`を並べ替えず、`CommitReport.results`を同順・同数で返す
/// - zipを開けない・`dest_dir`を作成できない場合は全opを[`OpOutcome::Failed`]にする
/// - キャンセルは項目間と展開中に反映し、未公開項目を残す
/// - 個別エントリの失敗は[`OpOutcome::Failed`]として記録し、後続を継続する
/// - FS APIの直前には必ず[`crate::long_path::to_fs`]を通す
pub fn apply_extract_cancellable(
    plan: &ExtractPlan,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(ApplyProgress<ExtractOp>),
    recorder: &mut dyn FnMut(ExtractRecord<'_>) -> anyhow::Result<()>,
) -> CommitReport<ExtractOp> {
    let total = plan.ops.len();

    let mut zip = match open_archive(&plan.archive).and_then(|mut zip| {
        let mut observed = inspect_archive(&mut zip, &plan.archive, &plan.dest_dir)?;
        observed.parent_identity = plan.parent_identity.clone();
        ensure!(
            observed == *plan,
            "ZIP archive changed since review. Build a new plan before extracting."
        );
        Ok(zip)
    }) {
        Ok(zip) => zip,
        Err(error) => {
            let permission_denied = crate::privilege::is_permission_denied(&error);
            let error = error.to_string();
            let results = plan
                .ops
                .iter()
                .cloned()
                .map(|op| OpResult {
                    op,
                    outcome: OpOutcome::Failed {
                        error: error.clone(),
                        progress: None,
                    },
                })
                .collect();
            on_progress(ApplyProgress {
                completed: 0,
                total,
                current: None,
            });
            return CommitReport {
                results,
                permission_denied,
            };
        }
    };

    let mut results = Vec::with_capacity(total);
    let mut permission_denied = false;
    let mut attempted = 0;
    let mut destination = None;
    let mut stage_prefix = None;

    for (index, operation) in plan.ops.iter().enumerate() {
        if !cancel.load(Ordering::Relaxed) {
            on_progress(ApplyProgress {
                completed: index,
                total,
                current: Some(operation.clone()),
            });
        }
        if cancel.load(Ordering::Relaxed) {
            results.extend(plan.ops[index..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: "Cancelled by user".to_owned(),
                },
            }));
            break;
        }
        let staged = (!operation.is_dir).then(|| {
            let prefix = stage_prefix.get_or_insert_with(|| output::staging_prefix(&plan.ops));
            operation
                .target
                .with_file_name(format!("{prefix}{index}.partial"))
        });
        if let Err(error) = recorder(ExtractRecord::Starting {
            index,
            staged: staged.as_deref(),
        }) {
            results.push(OpResult {
                op: operation.clone(),
                outcome: OpOutcome::Failed {
                    error: format!("Could not record ZIP extraction start: {error:#}"),
                    progress: None,
                },
            });
            results.extend(plan.ops[index + 1..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: "Stopped after ZIP extraction journal failure".into(),
                },
            }));
            break;
        }
        attempted += 1;

        let outcome = match (|| -> anyhow::Result<()> {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            if destination.is_none() {
                let parent = plan
                    .parent_identity
                    .as_ref()
                    .context("ZIP destination was not approved")?;
                destination = Some(output::Destination::create(&plan.dest_dir, parent)?);
            }
            let mut last_progress = Instant::now();
            execute_extract_operation(
                &mut zip,
                index,
                operation,
                destination.as_ref().unwrap(),
                staged.as_deref(),
                cancel,
                &mut || {
                    if last_progress.elapsed() >= Duration::from_millis(100) {
                        on_progress(ApplyProgress {
                            completed: index,
                            total,
                            current: Some(operation.clone()),
                        });
                        last_progress = Instant::now();
                    }
                },
            )
        })() {
            Ok(()) => OpOutcome::Success,
            Err(error)
                if error
                    .downcast_ref::<output::PublicationUnconfirmed>()
                    .is_none()
                    && error
                        .downcast_ref::<output::StageCleanupUnconfirmed>()
                        .is_none()
                    && error.downcast_ref::<Cancelled>().is_some() =>
            {
                OpOutcome::Skipped {
                    reason: "Cancelled before publishing this entry".to_owned(),
                }
            }
            Err(error) => {
                permission_denied |= crate::privilege::is_permission_denied(&error);
                OpOutcome::Failed {
                    progress: error
                        .downcast_ref::<output::PublicationUnconfirmed>()
                        .map(ToString::to_string)
                        .or_else(|| {
                            error
                                .downcast_ref::<output::StageCleanupUnconfirmed>()
                                .map(ToString::to_string)
                        }),
                    error: format!("{error:#}"),
                }
            }
        };
        let mut outcome = outcome;
        if let Err(error) = recorder(ExtractRecord::Finished {
            index,
            outcome: &outcome,
        }) {
            let progress = match staged.as_deref() {
                Some(path) => format!(
                    "Output state for {} is unconfirmed; planned staging path: {}",
                    operation.name,
                    path.display()
                ),
                None => format!("Output state for {} is unconfirmed", operation.name),
            };
            outcome = OpOutcome::Failed {
                error: format!("Could not confirm ZIP extraction result: {error:#}"),
                progress: Some(progress),
            };
        }
        results.push(OpResult {
            op: operation.clone(),
            outcome,
        });
        if results.last().is_some_and(|result| {
            matches!(
                result.outcome,
                OpOutcome::Failed {
                    progress: Some(_),
                    ..
                }
            )
        }) {
            results.extend(plan.ops[index + 1..].iter().cloned().map(|op| OpResult {
                op,
                outcome: OpOutcome::Skipped {
                    reason: "Stopped after an unconfirmed ZIP publication".into(),
                },
            }));
            break;
        }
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

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ZIP extraction cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// 検証済みの相対パスを、OS に依存しない `/` 区切りの名前へ変換する。
fn normalized_entry_name(relative: &Path) -> String {
    let mut name = String::new();
    for component in relative.components() {
        if !name.is_empty() {
            name.push('/');
        }
        name.push_str(&component.as_os_str().to_string_lossy());
    }
    name
}

fn open_archive(archive: &Path) -> anyhow::Result<ZipArchive<fs::File>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options
        .open(crate::long_path::to_fs(archive))
        .with_context(|| format!("Failed to open zip archive: {}", archive.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && !crate::scan::is_link_or_reparse(&metadata),
        "ZIP archive is not an ordinary file"
    );
    ZipArchive::new(file)
        .with_context(|| format!("Failed to read zip archive: {}", archive.display()))
}

/// 1エントリを展開する。opのindexはpreflight時のzipエントリ順と一致する前提で、
/// 実行直前に名前を再検証してアーカイブの外部変更を検出する。
fn execute_extract_operation(
    zip: &mut ZipArchive<fs::File>,
    index: usize,
    operation: &ExtractOp,
    destination: &output::Destination,
    staged: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(),
) -> anyhow::Result<()> {
    let mut entry = zip
        .by_index(index)
        .with_context(|| format!("Failed to read zip entry: {}", operation.name))?;
    let relative = safe_entry_path(std::str::from_utf8(entry.name_raw())?)?;
    ensure!(
        normalized_entry_name(&relative) == operation.name && entry.is_dir() == operation.is_dir,
        "ZIP archive changed since preflight (entry #{index} is no longer {})",
        operation.name
    );
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }

    if operation.is_dir {
        destination.directory(&relative)?;
        return Ok(());
    }

    let stage_name = staged
        .and_then(Path::file_name)
        .context("Missing planned ZIP staging name")?;
    let size = entry.size();
    let mut remaining = size;
    destination.file(&relative, stage_name, cancel, |output| {
        let mut buffer = vec![0; 128 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            on_progress();
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            let read = entry
                .read(&mut buffer)
                .with_context(|| format!("Failed to decode: {}", operation.name))?;
            if read == 0 {
                break;
            }
            remaining = remaining
                .checked_sub(read as u64)
                .context("ZIP entry exceeded its approved uncompressed size")?;
            output.write_all(&buffer[..read])?;
        }
        ensure!(
            remaining == 0,
            "ZIP entry ended before its approved uncompressed size"
        );
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    /// `entries`: `(名前, Some(内容)=ファイル / None=ディレクトリ)` の列。
    fn write_zip(path: &Path, entries: &[(&str, Option<&[u8]>)]) {
        let file = fs::File::create(path).unwrap();
        let mut writer = ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            match data {
                Some(data) => {
                    writer.start_file(*name, options).unwrap();
                    writer.write_all(data).unwrap();
                }
                None => writer.add_directory(*name, options).unwrap(),
            }
        }
        writer.finish().unwrap();
    }

    #[test]
    fn invalid_archive_failure_does_not_request_elevation() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("broken.zip");
        fs::write(&archive, b"Permission denied (os error 1314)").unwrap();
        let target = dir.path().join("out/file");
        let plan = ExtractPlan {
            archive,
            dest_dir: dir.path().join("out"),
            ops: vec![ExtractOp {
                name: "file".into(),
                target: target.clone(),
                is_dir: false,
            }],
            ..ExtractPlan::default()
        };
        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |_| Ok(()));
        assert!(report.all_failed());
        assert!(!report.permission_denied);
        assert!(!target.exists());
    }

    #[cfg(windows)]
    #[test]
    fn archive_access_denied_is_preserved_in_report() {
        let dir = tempfile::tempdir().unwrap();
        // Opening a directory as an ordinary File fails with ERROR_ACCESS_DENIED on Windows.
        let plan = ExtractPlan {
            archive: dir.path().to_path_buf(),
            dest_dir: dir.path().join("out"),
            ops: vec![ExtractOp {
                name: "file".into(),
                target: dir.path().join("out/file"),
                is_dir: false,
            }],
            ..ExtractPlan::default()
        };
        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |_| Ok(()));
        assert!(report.all_failed());
        assert!(report.permission_denied);
        assert!(!plan.dest_dir.exists());
    }

    #[test]
    fn preflight_and_apply_extract_nested_zip() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        write_zip(
            &archive,
            &[
                ("nested/", None),
                ("nested/inner.txt", Some(b"hello")),
                ("root.txt", Some(b"root")),
            ],
        );
        let dest = dir.path().join("out");

        let plan = preflight_extract(&archive, &dest).unwrap();
        assert_eq!(plan.ops.len(), 3);
        assert_eq!(plan.total_bytes, 9);
        assert!(plan.ops[0].is_dir);
        assert_eq!(plan.ops[1].name, "nested/inner.txt");
        assert_eq!(plan.ops[1].target, dest.join("nested/inner.txt"));

        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let report =
            apply_extract_cancellable(&plan, &cancel, &mut |p| progress.push(p), &mut |_| Ok(()));

        assert!(report.all_succeeded());
        assert_eq!(report.results.len(), 3);
        assert_eq!(fs::read(dest.join("nested/inner.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dest.join("root.txt")).unwrap(), b"root");
        // 最終通知は completed=総数, current=None。
        let last = progress.last().unwrap();
        assert_eq!(last.completed, 3);
        assert!(last.current.is_none());
    }

    #[test]
    fn preflight_rejects_zip_slip_entry() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("slip.zip");
        write_zip(&archive, &[("../evil.txt", Some(b"evil"))]);

        let error = preflight_extract(&archive, &dir.path().join("out")).unwrap_err();
        assert!(
            error.to_string().contains("Unsafe zip entry name"),
            "{error}"
        );
    }

    #[test]
    fn preflight_rejects_non_utf8_entry_name() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sjis.zip");
        // ASCII名で書いたzipのバイト列を、同じ長さのSJISバイト列
        // (0x83 0x65 0x83 0x58 = 「テス」)へ差し替えて非UTF-8名を作る。
        write_zip(&archive, &[("AAAA", Some(b"data"))]);
        let mut bytes = fs::read(&archive).unwrap();
        let sjis = [0x83u8, 0x65, 0x83, 0x58];
        let mut patched = 0;
        for start in 0..bytes.len().saturating_sub(4) {
            if &bytes[start..start + 4] == b"AAAA" {
                bytes[start..start + 4].copy_from_slice(&sjis);
                patched += 1;
            }
        }
        assert!(
            patched >= 2,
            "local header + central directory を書き換えたはず"
        );
        fs::write(&archive, bytes).unwrap();

        let error = preflight_extract(&archive, &dir.path().join("out")).unwrap_err();
        assert!(
            error.to_string().contains("non-UTF-8 entry name"),
            "{error}"
        );
    }

    #[test]
    fn preflight_rejects_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        write_zip(&archive, &[("a.txt", Some(b"a"))]);
        let dest = dir.path().join("out");
        fs::create_dir(&dest).unwrap();

        let error = preflight_extract(&archive, &dest).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
    }

    #[test]
    fn apply_extract_cancel_skips_remaining_ops() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        write_zip(
            &archive,
            &[
                ("a.txt", Some(b"a")),
                ("b.txt", Some(b"b")),
                ("c.txt", Some(b"c")),
            ],
        );
        let dest = dir.path().join("out");
        let plan = preflight_extract(&archive, &dest).unwrap();

        let cancel = AtomicBool::new(false);
        let mut records = Vec::new();
        // The first entry is published. Cancellation leaves the other names vacant and unstarted.
        let report = apply_extract_cancellable(
            &plan,
            &cancel,
            &mut |p| {
                if p.current.is_some() && p.completed == 1 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &mut |record| {
                records.push(match record {
                    ExtractRecord::Starting { index, .. } => (index, true),
                    ExtractRecord::Finished { index, .. } => (index, false),
                });
                Ok(())
            },
        );

        assert_eq!(records, [(0, true), (0, false)]);
        assert_eq!(report.results.len(), 3);
        assert!(matches!(report.results[0].outcome, OpOutcome::Success));
        for result in &report.results[1..] {
            assert!(
                matches!(&result.outcome, OpOutcome::Skipped { .. }),
                "{:?}",
                result.outcome
            );
        }
        assert!(dest.join("a.txt").exists());
        assert!(!dest.join("b.txt").exists());
    }

    #[test]
    fn changed_archive_and_late_destination_are_rejected_before_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        let dest = dir.path().join("out");
        write_zip(&archive, &[("item.txt", Some(b"old"))]);
        let plan = preflight_extract(&archive, &dest).unwrap();
        write_zip(&archive, &[("item.txt", Some(b"new"))]);
        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |_| Ok(()));
        assert!(report.all_failed());
        assert!(!dest.exists());

        let plan = preflight_extract(&archive, &dest).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("item.txt"), b"existing").unwrap();
        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |_| Ok(()));
        assert!(report.all_failed());
        assert_eq!(fs::read(dest.join("item.txt")).unwrap(), b"existing");
    }

    #[test]
    fn corrupt_zip_entry_leaves_no_published_file() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        let dest = dir.path().join("out");
        let payload = b"unique payload for CRC checking";
        write_zip(&archive, &[("item.txt", Some(payload))]);
        let plan = preflight_extract(&archive, &dest).unwrap();
        let mut bytes = fs::read(&archive).unwrap();
        let offset = bytes
            .windows(payload.len())
            .position(|data| data == payload)
            .unwrap();
        bytes[offset] ^= 1;
        fs::write(&archive, bytes).unwrap();

        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |_| Ok(()));
        assert!(report.all_failed(), "{report:?}");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
    }

    #[test]
    fn rejects_a_replaced_destination_parent() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        let parent = dir.path().join("parent");
        let dest = parent.join("out");
        fs::create_dir(&parent).unwrap();
        write_zip(&archive, &[("item.txt", Some(b"data"))]);
        let plan = preflight_extract(&archive, &dest).unwrap();
        fs::rename(&parent, dir.path().join("old-parent")).unwrap();
        fs::create_dir(&parent).unwrap();

        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |_| Ok(()));
        assert!(report.all_failed(), "{report:?}");
        assert!(!dest.exists());
    }

    #[test]
    fn preflight_rejects_duplicate_targets_and_files_used_as_parents() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        let dest = dir.path().join("out");
        for names in [["Same.txt", "same.txt"], ["node/child", "node"]] {
            write_zip(
                &archive,
                &[(names[0], Some(b"one")), (names[1], Some(b"two"))],
            );
            assert!(preflight_extract(&archive, &dest).is_err(), "{names:?}");
            assert!(!dest.exists());
        }
    }

    #[test]
    fn extraction_start_record_failure_leaves_destination_absent() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        let dest = dir.path().join("out");
        write_zip(&archive, &[("first.txt", Some(b"first"))]);
        let plan = preflight_extract(&archive, &dest).unwrap();

        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |record| {
                match record {
                    ExtractRecord::Starting { .. } => Err(anyhow::anyhow!("journal unavailable")),
                    ExtractRecord::Finished { .. } => Ok(()),
                }
            });

        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed { progress: None, .. }
        ));
        assert!(!dest.exists());
    }

    #[test]
    fn extraction_result_record_failure_keeps_published_entry_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("sample.zip");
        let dest = dir.path().join("out");
        write_zip(
            &archive,
            &[
                ("first.txt", Some(b"first")),
                ("second.txt", Some(b"second")),
            ],
        );
        let plan = preflight_extract(&archive, &dest).unwrap();

        let mut planned_stage = None;
        let report =
            apply_extract_cancellable(&plan, &AtomicBool::new(false), &mut |_| {}, &mut |record| {
                match record {
                    ExtractRecord::Starting { staged, .. } => {
                        planned_stage = staged.map(Path::to_path_buf);
                        Ok(())
                    }
                    ExtractRecord::Finished { index: 0, .. } => {
                        Err(anyhow::anyhow!("journal unavailable"))
                    }
                    ExtractRecord::Finished { .. } => Ok(()),
                }
            });
        assert_eq!(planned_stage.unwrap().parent(), Some(dest.as_path()));
        assert!(matches!(
            report.results[0].outcome,
            OpOutcome::Failed {
                progress: Some(_),
                ..
            }
        ));
        assert_eq!(fs::read(dest.join("first.txt")).unwrap(), b"first");
        assert!(!dest.join("second.txt").exists());
    }
}
