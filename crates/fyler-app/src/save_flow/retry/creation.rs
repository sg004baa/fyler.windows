//! Retry candidates for a subtree whose only planned changes are creations.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome};
use fyler_core::tree::{BaselineTree, EditContext, EntryKind};
use fyler_core::undo::{FileIdentity, UndoStep};
use fyler_fsops::identity::capture_move_parent;

use super::{endpoint, folded, is_missing};

pub(super) struct CreationTree {
    parent: VerifiedDirectory,
    operations: Vec<(TreePath, EntryKind)>,
}

#[derive(Clone)]
struct VerifiedDirectory {
    path: TreePath,
    identity: FileIdentity,
}

impl VerifiedDirectory {
    fn matches(&self, root: &Path) -> bool {
        directory_identity(root, &self.path).as_ref() == Some(&self.identity)
    }
}

struct Addition {
    path: TreePath,
    kind: EntryKind,
    directory: VerifiedDirectory,
}

#[derive(Default)]
pub(in crate::save_flow) struct CreationRetry {
    additions: Vec<Addition>,
    // Only directories created by this save and needed to display an addition.
    directories: BTreeMap<TreePath, FileIdentity>,
}

impl CreationRetry {
    pub(in crate::save_flow) fn is_empty(&self) -> bool {
        self.additions.is_empty()
    }

    pub(in crate::save_flow) fn verified_directories<'a>(
        &'a self,
        root: &'a Path,
    ) -> impl Iterator<Item = &'a TreePath> + 'a {
        self.directories.iter().filter_map(move |(path, identity)| {
            (directory_identity(root, path).as_ref() == Some(identity)).then_some(path)
        })
    }

    pub(super) fn visible_additions<'a>(
        &'a self,
        root: &Path,
        baseline: &BaselineTree,
        context: &EditContext,
        visible: &HashSet<&TreePath>,
    ) -> Vec<(&'a TreePath, EntryKind)> {
        let mut verified = HashMap::new();
        let mut new_dirs = HashSet::new();
        let mut additions = Vec::new();
        for addition in &self.additions {
            let Some(parent) = addition.path.parent() else {
                continue;
            };
            let parent_exists = *verified.entry(&addition.directory.path).or_insert_with(|| {
                let path = &addition.directory.path;
                let visible_dir = path.is_root()
                    || (visible.contains(path)
                        && baseline.get_by_path(path).is_some_and(|entry| {
                            entry.kind == EntryKind::Dir
                                && !context.collapsed_dirs.contains(&entry.id)
                        }));
                visible_dir && addition.directory.matches(root)
            });
            if !parent_exists
                || (parent != addition.directory.path && !new_dirs.contains(&parent))
                || !is_missing(root, &addition.path)
            {
                continue;
            }
            additions.push((&addition.path, addition.kind));
            if addition.kind == EntryKind::Dir {
                new_dirs.insert(addition.path.clone());
            }
        }
        additions
    }
}

pub(super) fn capture(
    root: &Path,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
    touches: &BTreeMap<Vec<String>, usize>,
) -> Vec<CreationTree> {
    let creations: BTreeMap<_, _> = plan
        .ops
        .iter()
        .filter_map(|op| match op {
            FsOperation::Create { path, kind } => Some((folded(path), (path, *kind))),
            _ => None,
        })
        .collect();
    creations
        .iter()
        .filter_map(|(key, (dir, kind))| {
            // Only the outermost new dir is eligible. Another operation on an
            // ancestor (for example a move) makes the whole subtree dependent.
            if *kind != EntryKind::Dir
                || (1..key.len()).any(|len| touches.contains_key(&key[..len]))
            {
                return None;
            }
            let operations = touches
                .range(key.clone()..)
                .take_while(|(path, _)| path.starts_with(key))
                .map(|(path, count)| {
                    let &(created, kind) = creations.get(path)?;
                    (*count == 1
                        && matches!(kind, EntryKind::File | EntryKind::Dir)
                        && !overwrites.contains(created)
                        && (created == *dir || dir.is_strict_ancestor_of(created)))
                    .then(|| (created.clone(), kind))
                })
                .collect::<Option<Vec<_>>>()?;
            if operations.len() < 2 || !is_missing(root, dir) {
                return None;
            }
            let path = dir.parent()?;
            let identity = directory_identity(root, &path)?;
            Some(CreationTree {
                parent: VerifiedDirectory { path, identity },
                operations,
            })
        })
        .collect()
}

pub(super) fn retain(
    root: &Path,
    trees: &[CreationTree],
    report: &CommitReport,
    receipts: &[UndoStep],
) -> CreationRetry {
    let mut retry = CreationRetry::default();
    if trees.is_empty() || report.all_succeeded() {
        return retry;
    }
    let outcomes: HashMap<_, _> = report
        .results
        .iter()
        .map(|item| (endpoint(&item.op), item))
        .collect();
    let root_absolute = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let receipts: HashMap<_, _> = receipts
        .iter()
        .filter_map(|step| match step {
            UndoStep::RemoveCreated {
                path,
                identity: Some(identity),
                post,
            } if post.kind == EntryKind::Dir => Some((path.as_path(), identity)),
            _ => None,
        })
        .collect();

    for tree in trees {
        let has_unapplied = tree.operations.iter().any(|(path, _)| {
            outcomes.get(path).is_some_and(|result| {
                matches!(
                    result.outcome,
                    OpOutcome::Skipped { .. } | OpOutcome::Failed { progress: None, .. }
                )
            })
        });
        if !has_unapplied || !tree.parent.matches(root) {
            continue;
        }
        let mut usable = HashMap::from([(tree.parent.path.clone(), tree.parent.clone())]);
        for (path, kind) in &tree.operations {
            let Some(parent) = path.parent() else {
                continue;
            };
            let Some(directory) = usable.get(&parent).cloned() else {
                continue;
            };
            let Some(result) = outcomes.get(path) else {
                continue;
            };
            if !matches!(&result.op, FsOperation::Create { path: target, kind: target_kind }
                if target == path && target_kind == kind)
            {
                continue;
            }
            match &result.outcome {
                OpOutcome::Success if *kind == EntryKind::Dir && directory.path == parent => {
                    let absolute = path.to_fs_path(&root_absolute);
                    if let Some(&identity) = receipts.get(absolute.as_path())
                        && directory_identity(root, path).as_ref() == Some(identity)
                    {
                        usable.insert(
                            path.clone(),
                            VerifiedDirectory {
                                path: path.clone(),
                                identity: identity.clone(),
                            },
                        );
                    }
                }
                OpOutcome::Skipped { .. } | OpOutcome::Failed { progress: None, .. }
                    if is_missing(root, path) =>
                {
                    // Expand the chain of verified new parents to display this
                    // edit, even on the shallow scan used by the ordinary UI.
                    let mut ancestor = directory.path.clone();
                    while ancestor != tree.parent.path {
                        let Some(verified) = usable.get(&ancestor) else {
                            break;
                        };
                        retry
                            .directories
                            .insert(ancestor.clone(), verified.identity.clone());
                        let Some(parent) = ancestor.parent() else {
                            break;
                        };
                        ancestor = parent;
                    }
                    retry.additions.push(Addition {
                        path: path.clone(),
                        kind: *kind,
                        directory: directory.clone(),
                    });
                    if *kind == EntryKind::Dir {
                        usable.insert(path.clone(), directory);
                    }
                }
                _ => {}
            }
        }
    }
    retry
}

fn directory_identity(root: &Path, path: &TreePath) -> Option<FileIdentity> {
    capture_move_parent(&path.to_fs_path(root)).ok()
}
