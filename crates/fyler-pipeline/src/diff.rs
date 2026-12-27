//! diff: baseline と DesiredTree の比較 → OperationPlan。
//!
//! DESIGN.md「diff判定ルール」:
//!
//! | バッファの状態 | 操作 |
//! |---|---|
//! | ID一致・名前/親ディレクトリが変化 | Move(rename含む) |
//! | baselineに存在したIDがバッファから消滅 | Delete |
//! | IDのない行 | Create |
//! | 同一IDが複数行に出現(yy→p) | 1つを元位置とみなし、残りはCopy |

use std::collections::{HashMap, HashSet, hash_map::Entry};

use fyler_core::id::EntryId;
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::tree::{BaselineTree, DesiredEntry, DesiredTree, EditContext, EntryKind};
use fyler_core::validate::ValidateError;

struct DesiredOccurrences<'a> {
    id: EntryId,
    first: &'a DesiredEntry,
    duplicates: Vec<&'a DesiredEntry>,
}

impl<'a> DesiredOccurrences<'a> {
    fn iter(&self) -> impl Iterator<Item = &'a DesiredEntry> + '_ {
        std::iter::once(self.first).chain(self.duplicates.iter().copied())
    }

    fn origin(&self, original_path: &TreePath) -> (usize, &'a DesiredEntry) {
        self.iter()
            .enumerate()
            .find(|(_, entry)| entry.path == *original_path)
            .unwrap_or((0, self.first))
    }
}

/// planを構築する。**validate通過後にのみ呼ぶ契約**(エラー状態の入力は未定義動作でよい)。
///
/// 実装契約:
///
/// - **Move**: 同一IDでbaselineとdesiredのパスが異なる。renameとmoveを区別しない
/// - **Delete**: baselineのIDがdesiredに現れず、かつ「collapsedなディレクトリの
///   子孫として隠れている」のでもない場合のみ。
///   `ctx.collapsed_dirs` に入っているディレクトリの子孫は、バッファに現れなくても
///   削除ではない(親ディレクトリと一緒に動く)
/// - **collapsedディレクトリのMove**: planには親ディレクトリ1件のMoveだけを入れる。
///   子孫のMoveを個別に入れない(実FSのディレクトリ移動で子孫は一緒に動く)
/// - **Copy**: 同一IDが複数行に出現した場合、baselineと同一パスの行があれば
///   それを元位置(操作なし)とし、なければ最初の出現を元位置(Move)とする。
///   残りの行はCopy(from=baselineパス, to=その行のパス)
/// - **Create**: IDのない行。中間ディレクトリが必要なら、それもIDのない行として
///   バッファに書かれているはずである(書かれていなければparse段階でInvalidIndent)
/// - 変更がなければ空のplanを返す
/// - **順序の契約**(`OperationPlan`のdoc参照): 親Createは子より先、
///   Move/Copyの読み取り元を壊さない、既存pathを空けてからCreate/Move/Copyする、
///   親をMove/Deleteする前に対象子孫のDeleteを済ませる。
/// - Move同士の循環はvalidateで拒否済みだが、Create/Deleteを挟んだ再作成循環は
///   ここで初めて確定するため、逐次実行不能なplanは `Err(MoveCycle)` で返す
///   (保存フローはvalidateエラーと同様に保存を中断する)。
pub fn build_plan(
    baseline: &BaselineTree,
    desired: &DesiredTree,
    ctx: &EditContext,
) -> Result<OperationPlan, Vec<ValidateError>> {
    if let Some(scope) = &ctx.projection {
        return crate::projection::plan_visible_desired(
            baseline,
            desired,
            ctx,
            &scope.editable,
            &scope.protected,
        );
    }
    build_plan_with_scope(baseline, desired, ctx, None)
}

pub(crate) fn build_plan_with_scope(
    baseline: &BaselineTree,
    desired: &DesiredTree,
    ctx: &EditContext,
    editable: Option<&HashSet<EntryId>>,
) -> Result<OperationPlan, Vec<ValidateError>> {
    let mut desired_ids: HashMap<EntryId, usize> = HashMap::with_capacity(desired.entries.len());
    let mut occurrences_by_id: Vec<DesiredOccurrences<'_>> =
        Vec::with_capacity(desired.entries.len());
    for entry in &desired.entries {
        let Some(id) = entry.id else {
            continue;
        };
        match desired_ids.entry(id) {
            Entry::Occupied(index) => {
                occurrences_by_id[*index.get()].duplicates.push(entry);
            }
            Entry::Vacant(index) => {
                index.insert(occurrences_by_id.len());
                occurrences_by_id.push(DesiredOccurrences {
                    id,
                    first: entry,
                    duplicates: Vec::new(),
                });
            }
        }
    }
    let moved_dirs = planned_directory_moves(baseline, &occurrences_by_id);

    let mut operations = desired
        .entries
        .iter()
        .filter(|entry| entry.id.is_none())
        .map(|entry| FsOperation::Create {
            path: entry.path.clone(),
            kind: entry.kind,
        })
        .collect::<Vec<_>>();

    for occurrences in &occurrences_by_id {
        let id = occurrences.id;
        let Some(original) = baseline.get(id) else {
            continue;
        };
        let (origin_index, origin) = occurrences.origin(&original.path);

        for (index, occurrence) in occurrences.iter().enumerate() {
            if index != origin_index {
                if copied_with_ancestor(&original.path, &occurrence.path, baseline, desired) {
                    continue;
                }
                operations.push(FsOperation::Copy {
                    src: id,
                    from: original.path.clone(),
                    to: occurrence.path.clone(),
                });
            }
        }

        if moved_with_ancestor(&original.path, &origin.path, &moved_dirs) {
            continue;
        }

        if origin.path != original.path {
            operations.push(FsOperation::Move {
                id,
                from: original.path.clone(),
                to: origin.path.clone(),
            });
        }
    }

    operations.extend(
        baseline
            .entries()
            .iter()
            .filter(|entry| {
                !desired_ids.contains_key(&entry.id)
                    && !is_hidden_by_collapsed_dir(&entry.path, baseline, ctx)
                    && editable.is_none_or(|ids| ids.contains(&entry.id))
            })
            .map(|entry| FsOperation::Delete {
                id: entry.id,
                path: entry.path.clone(),
            }),
    );

    let incomplete_errors = incomplete_operation_errors(baseline, &operations);
    if !incomplete_errors.is_empty() {
        return Err(incomplete_errors);
    }

    rewrite_targets_to_pre_move_paths(&mut operations, &moved_dirs);

    match order_operations(operations) {
        Ok(ops) => Ok(OperationPlan { ops }),
        Err(cycle_targets) => Err(cycle_targets
            .into_iter()
            .map(|path| ValidateError::MoveCycle { path })
            .collect()),
    }
}

fn is_hidden_by_collapsed_dir(path: &TreePath, baseline: &BaselineTree, ctx: &EditContext) -> bool {
    baseline
        .incomplete_dirs()
        .keys()
        .any(|dir| dir.is_strict_ancestor_of(path))
        || ctx.collapsed_dirs.iter().any(|id| {
            baseline.get(*id).is_some_and(|entry| {
                entry.kind == EntryKind::Dir && entry.path.is_strict_ancestor_of(path)
            })
        })
}

fn incomplete_operation_errors(
    baseline: &BaselineTree,
    operations: &[FsOperation],
) -> Vec<ValidateError> {
    let mut paths = Vec::new();
    for operation in operations {
        let source = match operation {
            FsOperation::Move { from, .. } | FsOperation::Copy { from, .. } => Some(from),
            FsOperation::Delete { path, .. } => Some(path),
            FsOperation::Create { .. } => None,
        };
        if let Some(source) = source
            && baseline.subtree_intersects_incomplete(source)
            && !paths.contains(source)
        {
            paths.push(source.clone());
        }

        let destination = match operation {
            FsOperation::Create { path, .. } => Some(path),
            FsOperation::Move { to, .. } | FsOperation::Copy { to, .. } => Some(to),
            FsOperation::Delete { .. } => None,
        };
        if let Some(parent) = destination.and_then(TreePath::parent)
            && baseline.is_within_incomplete(&parent)
            && !paths.contains(&parent)
        {
            paths.push(parent);
        }
    }

    paths
        .into_iter()
        .map(|path| ValidateError::IncompleteDirectory { path })
        .collect()
}

fn planned_directory_moves(
    baseline: &BaselineTree,
    occurrences_by_id: &[DesiredOccurrences<'_>],
) -> Vec<(TreePath, TreePath)> {
    let mut moves = Vec::new();

    for occurrences in occurrences_by_id {
        let id = occurrences.id;

        let Some(original) = baseline.get(id) else {
            continue;
        };
        if original.kind != EntryKind::Dir {
            continue;
        }

        let (_, origin) = occurrences.origin(&original.path);
        if origin.path != original.path {
            moves.push((original.path.clone(), origin.path.clone()));
        }
    }

    moves
}

fn moved_with_ancestor(
    original_path: &TreePath,
    desired_path: &TreePath,
    moved_dirs: &[(TreePath, TreePath)],
) -> bool {
    moved_dirs.iter().any(|(from, to)| {
        if !from.is_strict_ancestor_of(original_path) {
            return false;
        }
        let components = to
            .components()
            .iter()
            .chain(original_path.components()[from.depth()..].iter())
            .cloned();
        TreePath::from_components(components) == *desired_path
    })
}

/// 展開済みディレクトリのCopy(yy→pでブロックごと複製)では、親ディレクトリの
/// Copyが子孫を再帰コピーするため、子孫の個別Copyをplanに入れない。
/// 条件: 祖先にも同様のCopy(from祖先→to祖先)があり、自分のfrom/toが
/// その祖先ペアの同じ相対サフィックスになっていること。
fn copied_with_ancestor(
    original_path: &TreePath,
    copy_target: &TreePath,
    baseline: &BaselineTree,
    desired: &DesiredTree,
) -> bool {
    desired.entries.iter().any(|ancestor| {
        let Some(ancestor_id) = ancestor.id else {
            return false;
        };
        let Some(ancestor_original) = baseline.get(ancestor_id) else {
            return false;
        };
        if ancestor_original.kind != EntryKind::Dir
            || !ancestor.path.is_strict_ancestor_of(copy_target)
            || !ancestor_original.path.is_strict_ancestor_of(original_path)
            || ancestor.path == ancestor_original.path
        {
            return false;
        }
        let expected_target = TreePath::from_components(
            ancestor
                .path
                .components()
                .iter()
                .chain(original_path.components()[ancestor_original.path.depth()..].iter())
                .cloned(),
        );
        expected_target == *copy_target
    })
}

/// 移動先ディレクトリ(まだ存在しないパス)配下を対象とするCreate/Move/Copyを、
/// **移動前の座標**へ書き換える。親ディレクトリのMoveが後から実行されると、
/// 書き換えた操作の成果物ごと最終位置へ移動する。
///
/// 例: `dir → newdir` + `dir/a.txt → newdir/b.txt` は
/// `Move(dir/a.txt → dir/b.txt)` → `Move(dir → newdir)` の2段で実行可能になる。
/// 実行順序は [`must_precede`](Move source配下を対象とする操作 → そのMove) が保証する。
fn rewrite_targets_to_pre_move_paths(
    operations: &mut [FsOperation],
    moved_dirs: &[(TreePath, TreePath)],
) {
    if moved_dirs.is_empty() {
        return;
    }

    for operation in operations.iter_mut() {
        let target = match operation {
            FsOperation::Create { path, .. } => path,
            FsOperation::Move { to, .. } | FsOperation::Copy { to, .. } => to,
            FsOperation::Delete { .. } => continue,
        };

        // 連鎖move(`a→b/x` かつ `b→c` 等)に備えfixpointまで巻き戻す。
        // 1回のループで高々1つのmoved_dirにマッチするため、moves数+1回で必ず収束する。
        for _ in 0..=moved_dirs.len() {
            let Some((from, to)) = moved_dirs
                .iter()
                .find(|(_, to)| to.is_strict_ancestor_of(target))
            else {
                break;
            };
            *target = TreePath::from_components(
                from.components()
                    .iter()
                    .chain(target.components()[to.depth()..].iter())
                    .cloned(),
            );
        }
    }
}

fn order_operations(operations: Vec<FsOperation>) -> Result<Vec<FsOperation>, Vec<TreePath>> {
    let mut successors = vec![Vec::new(); operations.len()];
    let mut predecessor_counts = vec![0_usize; operations.len()];

    for before in 0..operations.len() {
        for after in 0..operations.len() {
            if before != after && must_precede(&operations[before], &operations[after]) {
                successors[before].push(after);
                predecessor_counts[after] += 1;
            }
        }
    }

    let mut ordered = Vec::with_capacity(operations.len());
    let mut emitted = vec![false; operations.len()];
    while ordered.len() < operations.len() {
        let Some(next) =
            (0..operations.len()).find(|index| !emitted[*index] && predecessor_counts[*index] == 0)
        else {
            // validateのMoveCycle検出はMove同士の循環のみを見る。Create/Deleteを
            // 挟んだ「再作成循環」はここで初めて確定するため、panicせずエラーで返す。
            return Err((0..operations.len())
                .filter(|index| !emitted[*index])
                .filter_map(|index| operation_target(&operations[index]).cloned())
                .collect());
        };

        emitted[next] = true;
        ordered.push(operations[next].clone());
        for successor in &successors[next] {
            predecessor_counts[*successor] = predecessor_counts[*successor].saturating_sub(1);
        }
    }

    Ok(ordered)
}

fn must_precede(before: &FsOperation, after: &FsOperation) -> bool {
    if let FsOperation::Delete { path, .. } = before {
        if let FsOperation::Delete {
            path: later_path, ..
        } = after
        {
            if path.is_strict_ancestor_of(later_path) {
                return false;
            }
            if later_path.is_strict_ancestor_of(path) {
                return true;
            }
        }

        if operation_target(after)
            .is_some_and(|target| target == path || path.is_strict_ancestor_of(target))
        {
            return true;
        }

        if let FsOperation::Move { from, .. } = after
            && from.is_strict_ancestor_of(path)
        {
            return true;
        }
    }

    if let Some(source) = operation_source(before)
        && let FsOperation::Delete { path, .. } = after
        && (path == source || path.is_strict_ancestor_of(source))
    {
        return true;
    }

    if let FsOperation::Create {
        path,
        kind: EntryKind::Dir,
    } = before
        && operation_target(after).is_some_and(|target| path.is_strict_ancestor_of(target))
    {
        return true;
    }

    // 移動前座標を対象とする操作(rewrite_targets_to_pre_move_paths参照)は、
    // その親ディレクトリのMoveが子孫ごと動かす前に完了していなければならない。
    if let FsOperation::Move { from, .. } = after
        && operation_target(before).is_some_and(|target| from.is_strict_ancestor_of(target))
    {
        return true;
    }

    let Some(source) = operation_source(before) else {
        return false;
    };

    if let FsOperation::Move { from, .. } = after
        && (from == source || from.is_strict_ancestor_of(source))
    {
        return true;
    }

    operation_target(after)
        .is_some_and(|target| target == source || target.is_strict_ancestor_of(source))
}

fn operation_source(operation: &FsOperation) -> Option<&TreePath> {
    match operation {
        FsOperation::Move { from, .. } | FsOperation::Copy { from, .. } => Some(from),
        FsOperation::Create { .. } | FsOperation::Delete { .. } => None,
    }
}

fn operation_target(operation: &FsOperation) -> Option<&TreePath> {
    match operation {
        FsOperation::Create { path, .. } => Some(path),
        FsOperation::Move { to, .. } | FsOperation::Copy { to, .. } => Some(to),
        FsOperation::Delete { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fyler_core::EntryId;
    use fyler_core::tree::{BaselineEntry, DesiredEntry};
    use std::collections::HashSet;

    #[test]
    fn interleaved_copies_preserve_origin_and_operation_order() {
        let mut baseline = BaselineTree::new("C:/test-root");
        for (id, path, kind) in [
            (1, "original-dir", EntryKind::Dir),
            (3, "original-dir/hidden.txt", EntryKind::File),
            (2, "original.txt", EntryKind::File),
        ] {
            baseline.insert(BaselineEntry {
                id: EntryId(id),
                path: TreePath::parse(path),
                kind,
            });
        }
        let ctx = EditContext {
            projection: None,
            collapsed_dirs: HashSet::from([EntryId(1)]),
        };

        for original_present in [true, false] {
            let file_origin = if original_present {
                "original.txt"
            } else {
                "second.txt"
            };
            let dir_origin = if original_present {
                "original-dir"
            } else {
                "second-dir"
            };
            let desired = DesiredTree {
                entries: [
                    (2, "first.txt", EntryKind::File),
                    (1, "first-dir", EntryKind::Dir),
                    (2, file_origin, EntryKind::File),
                    (1, dir_origin, EntryKind::Dir),
                    (2, "last.txt", EntryKind::File),
                ]
                .into_iter()
                .enumerate()
                .map(|(line, (id, path, kind))| DesiredEntry {
                    id: Some(EntryId(id)),
                    path: TreePath::parse(path),
                    kind,
                    line,
                })
                .collect(),
            };
            let mut expected = vec![
                FsOperation::Copy {
                    src: EntryId(2),
                    from: TreePath::parse("original.txt"),
                    to: TreePath::parse(if original_present {
                        "first.txt"
                    } else {
                        file_origin
                    }),
                },
                FsOperation::Copy {
                    src: EntryId(2),
                    from: TreePath::parse("original.txt"),
                    to: TreePath::parse("last.txt"),
                },
            ];
            if !original_present {
                expected.push(FsOperation::Move {
                    id: EntryId(2),
                    from: TreePath::parse("original.txt"),
                    to: TreePath::parse("first.txt"),
                });
            }
            expected.push(FsOperation::Copy {
                src: EntryId(1),
                from: TreePath::parse("original-dir"),
                to: TreePath::parse(if original_present {
                    "first-dir"
                } else {
                    dir_origin
                }),
            });
            if !original_present {
                expected.push(FsOperation::Move {
                    id: EntryId(1),
                    from: TreePath::parse("original-dir"),
                    to: TreePath::parse("first-dir"),
                });
            }
            assert_eq!(
                build_plan(&baseline, &desired, &ctx).unwrap().ops,
                expected,
                "original_present={original_present}",
            );
        }
    }

    #[cfg(not(debug_assertions))]
    #[test]
    #[ignore = "release benchmark: cargo test -p fyler-pipeline --release benchmark_unchanged_saved_buffer -- --ignored --nocapture"]
    fn benchmark_unchanged_saved_buffer() {
        use fyler_core::editor::EditorLine;
        use std::hint::black_box;
        use std::time::Instant;

        for size in [10_000, 20_000, 40_000] {
            let mut baseline = BaselineTree::new("C:/benchmark-root");
            let mut lines = Vec::with_capacity(size);
            for index in 0..size {
                let id = EntryId(index as u64 + 1);
                let is_dir = index % 2 == 0;
                let name = format!("entry-{index:05}");
                baseline.insert(BaselineEntry {
                    id,
                    path: TreePath::parse(&name),
                    kind: if is_dir {
                        EntryKind::Dir
                    } else {
                        EntryKind::File
                    },
                });
                lines.push(EditorLine::new(format!(
                    "/{:03} {name}{}",
                    id.0,
                    if is_dir { "/" } else { "" },
                )));
            }
            let desired = crate::parse::to_desired_tree(&crate::parse::parse(&lines)).unwrap();
            let ctx = EditContext::default();
            assert_eq!(desired.entries.len(), size);
            assert!(crate::validate::validate(&baseline, &desired, &ctx).is_empty());

            let mut planner_samples = Vec::new();
            let mut save_samples = Vec::new();
            for sample in 0..5 {
                let start = Instant::now();
                let plan = build_plan(black_box(&baseline), black_box(&desired), black_box(&ctx));
                let elapsed = start.elapsed();
                assert!(black_box(plan).unwrap().is_empty());
                planner_samples.push(elapsed.as_secs_f64() * 1_000.0);

                let start = Instant::now();
                let plan = {
                    let parsed = crate::parse::parse(black_box(&lines));
                    let desired = crate::parse::to_desired_tree(&parsed).unwrap();
                    assert!(
                        crate::validate::validate(black_box(&baseline), &desired, &ctx).is_empty()
                    );
                    build_plan(&baseline, &desired, &ctx)
                };
                let elapsed = start.elapsed();
                assert!(black_box(plan).unwrap().is_empty());
                save_samples.push(elapsed.as_secs_f64() * 1_000.0);
                eprintln!(
                    "entries={size} sample={} build_plan_ms={:.3} saved_buffer_ms={:.3}",
                    sample + 1,
                    planner_samples[sample],
                    save_samples[sample],
                );
            }
            for (stage, mut samples) in [
                ("build_plan", planner_samples),
                ("parse_validate_build_plan", save_samples),
            ] {
                samples.sort_by(f64::total_cmp);
                eprintln!(
                    "entries={size} stage={stage} samples=5 median_ms={:.3} min_ms={:.3} max_ms={:.3}",
                    samples[2], samples[0], samples[4],
                );
            }
        }
    }
}
