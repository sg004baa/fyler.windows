//! Restore recursive edits after verifying the directory against completed work.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome, OpResult};
use fyler_core::tree::{BaselineEntry, BaselineTree, EditContext, EntryKind};
use fyler_core::undo::{FileIdentity, Fingerprint, UndoStep};
use fyler_fsops::identity::{SaveDirectorySnapshot, capture_move_parent, capture_save_directory};

use super::super::{absolute_tree_path, remap_descendant_path};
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
    let mut sites = HashMap::new();
    for (index, op) in plan.ops.iter().enumerate() {
        let (source, destination) = paths(op);
        for path in source.into_iter().chain(destination) {
            sites.insert(folded(path), index);
        }
    }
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
                    operations.extend(subtree_operations(
                        source,
                        Some(root),
                        baseline,
                        plan,
                        overwrites,
                        touches,
                        &sites,
                    )?);
                    operations
                } else if independent_path(source, touches) {
                    vec![op.clone()]
                } else {
                    return None;
                }
            } else {
                let mut operations = vec![op.clone()];
                operations.extend(subtree_operations(
                    source, None, baseline, plan, overwrites, touches, &sites,
                )?);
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

fn subtree_operations(
    source: &TreePath,
    move_root: Option<&Path>,
    baseline: &BaselineTree,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
    touches: &BTreeMap<Vec<String>, usize>,
    sites: &HashMap<Vec<String>, usize>,
) -> Option<Vec<FsOperation>> {
    let key = folded(source);
    if touches[&key] != 1 || (1..key.len()).any(|len| touches.contains_key(&key[..len])) {
        return None;
    }
    let mut indexes = touches
        .range(key.clone()..)
        .skip(1)
        .take_while(|(path, _)| path.starts_with(&key))
        .map(|(path, count)| (*count == 1).then(|| sites[path]))
        .collect::<Option<Vec<_>>>()?;
    indexes.sort_unstable();
    indexes.dedup();
    indexes
        .into_iter()
        .map(|index| {
            let op = &plan.ops[index];
            match op {
                FsOperation::Delete { path, .. } if source.is_strict_ancestor_of(path) => {}
                FsOperation::Move { from, to, .. } | FsOperation::Copy { from, to, .. } => {
                    let root = move_root?;
                    if !source.is_strict_ancestor_of(from)
                        || !source.is_strict_ancestor_of(to)
                        || baseline.get_by_path(from)?.kind != EntryKind::File
                        || baseline.get_by_path(&to.parent()?)?.kind != EntryKind::Dir
                        || [from, to].into_iter().any(|site| {
                            let key = folded(site);
                            (source.depth() + 1..key.len())
                                .any(|len| touches.contains_key(&key[..len]))
                        })
                        || overwrites.contains(to)
                        || !is_missing(root, to)
                    {
                        return None;
                    }
                }
                _ => return None,
            }
            Some(op.clone())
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
    apply: (&CommitReport, &[UndoStep]),
) -> Edits {
    let (report, receipts) = apply;
    let mut edits = Edits::default();
    if candidates.is_empty() || report.all_succeeded() {
        return edits;
    }
    let outcomes: HashMap<_, _> = report
        .results
        .iter()
        .map(|item| (endpoint(&item.op), item))
        .collect();
    let absolute_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let copies: HashMap<_, _> = receipts
        .iter()
        .filter_map(|step| match step {
            UndoStep::RemoveCopied {
                path,
                identity: Some(id),
                post,
                manifest: None,
            } => Some((absolute_tree_path(&absolute_root, path)?, (id, post))),
            _ => None,
        })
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
        let (_, destination) = paths(&candidate.operations[0]);
        if destination
            .is_some_and(|path| !available_destination(root, path, baseline, context, visible))
        {
            continue;
        }
        let Ok(current) = capture_save_directory(&candidate.source.to_fs_path(root)) else {
            continue;
        };
        let Some(pending) = candidate.verified_pending(&outcomes, &copies, &current) else {
            continue;
        };
        let source = entries[index];
        let rows = entries[index..].iter().take_while(|entry| {
            entry.path == candidate.source || candidate.source.is_strict_ancestor_of(&entry.path)
        });
        match &candidate.operations[0] {
            FsOperation::Move { from, to, .. } => {
                let Some(children) =
                    child_edits(pending.into_iter().skip(1), baseline, visible, from, to)
                else {
                    continue;
                };
                edits.operations.push(FsOperation::Move {
                    id: source.id,
                    from: from.clone(),
                    to: to.clone(),
                });
                for entry in rows {
                    edits
                        .changes
                        .insert(entry.id, Some(remap_descendant_path(&entry.path, from, to)));
                }
                edits.operations.extend(children.operations);
                edits.changes.extend(children.changes);
                edits.additions.extend(children.additions);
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

fn child_edits<'a>(
    pending: impl Iterator<Item = &'a FsOperation>,
    baseline: &BaselineTree,
    visible: &HashSet<&TreePath>,
    folder_from: &TreePath,
    folder_to: &TreePath,
) -> Option<Edits> {
    let mut edits = Edits::default();
    for op in pending {
        let (source, _) = paths(op);
        let source = source.filter(|path| visible.contains(path))?;
        let entry = baseline.get_by_path(source)?;
        edits.operations.push(match op {
            FsOperation::Move { from, to, .. } => {
                edits.changes.insert(
                    entry.id,
                    Some(remap_descendant_path(to, folder_from, folder_to)),
                );
                FsOperation::Move {
                    id: entry.id,
                    from: from.clone(),
                    to: to.clone(),
                }
            }
            FsOperation::Copy { from, to, .. } => {
                edits.additions.push((
                    remap_descendant_path(to, folder_from, folder_to),
                    Some(entry.id),
                    entry.kind,
                ));
                FsOperation::Copy {
                    src: entry.id,
                    from: from.clone(),
                    to: to.clone(),
                }
            }
            FsOperation::Delete { path, .. } => {
                edits.changes.insert(entry.id, None);
                FsOperation::Delete {
                    id: entry.id,
                    path: path.clone(),
                }
            }
            FsOperation::Create { .. } => return None,
        });
    }
    Some(edits)
}

impl Candidate {
    fn verified_pending(
        &self,
        outcomes: &HashMap<&TreePath, &OpResult>,
        copies: &HashMap<TreePath, (&FileIdentity, &Fingerprint)>,
        current: &SaveDirectorySnapshot,
    ) -> Option<Vec<&FsOperation>> {
        let mut pending = Vec::new();
        let mut removed = Vec::new();
        let mut expected = std::borrow::Cow::Borrowed(&self.snapshot);
        let relative =
            |path: &TreePath| TreePath::from_components(&path.components()[self.source.depth()..]);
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
                    removed.push(relative(path));
                }
                (OpOutcome::Success, FsOperation::Move { from, to, .. })
                    if self.source.is_strict_ancestor_of(from) =>
                {
                    expected
                        .to_mut()
                        .record_file_move(&relative(from), &relative(to))?;
                }
                (OpOutcome::Success, FsOperation::Copy { to, .. })
                    if self.source.is_strict_ancestor_of(to) =>
                {
                    let (id, post) = copies.get(to)?;
                    expected
                        .to_mut()
                        .record_file_copy(&relative(to), id, post)?;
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
        (!pending.is_empty() && expected.matches_after_deletes(current, &removed))
            .then_some(pending)
    }
}
