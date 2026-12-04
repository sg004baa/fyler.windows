//! Restore an untouched recursive edit without broadening its original scope.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome, OpResult};
use fyler_core::tree::{BaselineEntry, BaselineTree, EditContext, EntryKind};
use fyler_core::undo::FileIdentity;
use fyler_fsops::identity::{SaveDirectorySnapshot, capture_move_parent, capture_save_directory};

use super::super::remap_descendant_path;
use super::{Edits, available_destination, endpoint, folded, independent_path, is_missing, paths};

pub(super) struct Candidate {
    source: TreePath,
    snapshot: SaveDirectorySnapshot,
    operations: Vec<FsOperation>,
    parents: Vec<(TreePath, FileIdentity)>,
}

pub(super) fn capture(
    root: &Path,
    baseline: &BaselineTree,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
    touches: &BTreeMap<Vec<String>, usize>,
) -> Vec<Candidate> {
    let deletes: HashMap<_, _> = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            FsOperation::Delete { path, .. } => Some((folded(path), op)),
            _ => None,
        })
        .collect();
    let mut parent_ids = HashMap::new();
    plan.ops
        .iter()
        .filter_map(|op| {
            let (source, destination) = paths(op);
            let source = source?;
            if baseline.get_by_path(source)?.kind != EntryKind::Dir {
                return None;
            }
            let operations = if let Some(destination) = destination {
                if !independent_path(destination, touches)
                    || overwrites.contains(destination)
                    || !is_missing(root, destination)
                {
                    return None;
                }
                if matches!(op, FsOperation::Move { .. }) {
                    let mut operations = vec![op.clone()];
                    operations.extend(subtree_deletes(source, touches, &deletes)?);
                    operations
                } else if independent_path(source, touches) {
                    vec![op.clone()]
                } else {
                    return None;
                }
            } else {
                let mut operations = vec![op.clone()];
                operations.extend(subtree_deletes(source, touches, &deletes)?);
                operations
            };

            let parents = std::iter::once(source)
                .chain(destination)
                .map(|path| {
                    let parent = path.parent()?;
                    let id = parent_ids
                        .entry(parent.clone())
                        .or_insert_with(|| capture_move_parent(&parent.to_fs_path(root)).ok())
                        .clone()?;
                    Some((parent, id))
                })
                .collect::<Option<Vec<_>>>()?;
            let snapshot = capture_save_directory(&source.to_fs_path(root)).ok()?;
            Some(Candidate {
                source: source.clone(),
                snapshot,
                operations,
                parents,
            })
        })
        .collect()
}

fn subtree_deletes(
    source: &TreePath,
    touches: &BTreeMap<Vec<String>, usize>,
    deletes: &HashMap<Vec<String>, &FsOperation>,
) -> Option<Vec<FsOperation>> {
    let key = folded(source);
    if touches[&key] != 1 || (1..key.len()).any(|len| touches.contains_key(&key[..len])) {
        return None;
    }
    touches
        .range(key.clone()..)
        .skip(1)
        .take_while(|(path, _)| path.starts_with(&key))
        .map(|(path, count)| {
            let op = *deletes.get(path)?;
            (*count == 1 && source.is_strict_ancestor_of(endpoint(op))).then(|| op.clone())
        })
        .collect()
}

pub(super) fn retain(
    candidates: &[Candidate],
    root: &Path,
    baseline: &BaselineTree,
    context: &EditContext,
    entries: &[&BaselineEntry],
    visible: &HashSet<&TreePath>,
    report: &CommitReport,
) -> Edits {
    let mut edits = Edits::default();
    if candidates.is_empty() || report.all_succeeded() {
        return edits;
    }
    let outcomes: HashMap<_, _> = report
        .results
        .iter()
        .map(|item| (endpoint(&item.op), item))
        .collect();
    let visible_positions: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (&entry.path, index))
        .collect();
    for candidate in candidates {
        let Some(&index) = visible_positions.get(&candidate.source) else {
            continue;
        };
        if entries[index].kind != EntryKind::Dir
            || candidate.parents.iter().any(|(path, expected)| {
                capture_move_parent(&path.to_fs_path(root)).ok().as_ref() != Some(expected)
            })
        {
            continue;
        }
        let Some((pending, removed)) = candidate.pending_after(&outcomes) else {
            continue;
        };
        let (_, destination) = paths(&candidate.operations[0]);
        if destination
            .is_some_and(|path| !available_destination(root, path, baseline, context, visible))
            || !capture_save_directory(&candidate.source.to_fs_path(root))
                .is_ok_and(|current| candidate.snapshot.matches_after_deletes(&current, &removed))
        {
            continue;
        }
        let source = entries[index];
        let rows = entries[index..].iter().take_while(|entry| {
            entry.path == candidate.source || candidate.source.is_strict_ancestor_of(&entry.path)
        });
        match &candidate.operations[0] {
            FsOperation::Move { from, to, .. } => {
                let deletes: HashSet<_> = pending
                    .into_iter()
                    .filter_map(|op| match op {
                        FsOperation::Delete { path, .. } => Some(path),
                        _ => None,
                    })
                    .collect();
                let rows: Vec<_> = rows.collect();
                let visible_deletes: Vec<_> = rows
                    .iter()
                    .filter(|row| deletes.contains(&row.path))
                    .collect();
                if visible_deletes.len() != deletes.len() {
                    continue;
                }
                edits.operations.push(FsOperation::Move {
                    id: source.id,
                    from: from.clone(),
                    to: to.clone(),
                });
                for entry in rows {
                    let path = if deletes.contains(&entry.path) {
                        edits.operations.push(FsOperation::Delete {
                            id: entry.id,
                            path: entry.path.clone(),
                        });
                        None
                    } else {
                        Some(remap_descendant_path(&entry.path, from, to))
                    };
                    edits.changes.insert(entry.id, path);
                }
            }
            FsOperation::Copy { from, to, .. } => {
                edits.operations.push(FsOperation::Copy {
                    src: source.id,
                    from: from.clone(),
                    to: to.clone(),
                });
                for entry in rows {
                    edits.additions.push((
                        remap_descendant_path(&entry.path, from, to),
                        Some(entry.id),
                        entry.kind,
                    ));
                }
            }
            FsOperation::Delete { .. } => {
                let planned: HashSet<_> = pending.into_iter().map(endpoint).collect();
                let rows: Vec<_> = rows.collect();
                if rows.len() == planned.len()
                    && rows.iter().all(|entry| planned.contains(&entry.path))
                {
                    for entry in rows {
                        edits.changes.insert(entry.id, None);
                        edits.operations.push(FsOperation::Delete {
                            id: entry.id,
                            path: entry.path.clone(),
                        });
                    }
                }
            }
            FsOperation::Create { .. } => unreachable!("recursive retries have a source directory"),
        }
    }
    edits
}

impl Candidate {
    fn pending_after(
        &self,
        outcomes: &HashMap<&TreePath, &OpResult>,
    ) -> Option<(Vec<&FsOperation>, Vec<TreePath>)> {
        let mut pending = Vec::new();
        let mut removed = Vec::new();
        for op in &self.operations {
            let result = outcomes.get(endpoint(op))?;
            if result.op != *op {
                return None;
            }
            match (&result.outcome, op) {
                (OpOutcome::Skipped { .. } | OpOutcome::Failed { progress: None, .. }, _) => {
                    pending.push(op);
                }
                (OpOutcome::Success, FsOperation::Delete { path, .. })
                    if self.source.is_strict_ancestor_of(path) =>
                {
                    removed.push(TreePath::from_components(
                        &path.components()[self.source.depth()..],
                    ));
                }
                _ => return None,
            }
        }
        // A successful recursive delete can have removed a child whose own
        // operation was skipped or failed before that delete.
        if !removed.is_empty() {
            let removed_paths: HashSet<_> = removed.iter().map(|path| path.components()).collect();
            pending.retain(|op| {
                let relative = &endpoint(op).components()[self.source.depth()..];
                !(1..=relative.len()).any(|len| removed_paths.contains(&relative[..len]))
            });
        }
        (!pending.is_empty()).then_some((pending, removed))
    }
}
