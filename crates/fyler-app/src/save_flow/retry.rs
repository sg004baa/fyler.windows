use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::ops::Bound::{Excluded, Unbounded};
use std::path::Path;

use fyler_core::editor::EditorLine;
use fyler_core::id::EntryId;
use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome};
use fyler_core::tree::{BaselineEntry, BaselineTree, DesiredTree, EditContext, EntryKind};
use fyler_core::undo::{FileIdentity, Fingerprint, UndoStep};
use fyler_core::validate::ValidateError;
use fyler_fsops::{
    identity::{capture_identity, capture_move_parent, observe_move_file},
    long_path,
};

use super::path_to_line;

mod creation;
mod dependent;
mod recursive;

pub(super) use creation::CreationRetry;

#[derive(Debug)]
pub(super) struct VisibleOverwrite {
    target: EntryId,
    operation: FsOperation,
    evidence: (FileIdentity, Fingerprint),
}

// Reconciliation leaves the visible target row in the buffer. Normalize only
// the exact two rows for the retained edit, and let preflight request overwrite
// approval without adding a separate Delete for the target.
pub(super) fn build_plan(
    root: &Path,
    baseline: &BaselineTree,
    context: &EditContext,
    desired: &DesiredTree,
    retained: &[VisibleOverwrite],
) -> Result<OperationPlan, Vec<ValidateError>> {
    let mut normalized = Cow::Borrowed(desired);
    let mut replacements = Vec::new();
    for overwrite in retained {
        let (_, destination) = paths(&overwrite.operation);
        let Some(path) = destination else { continue };
        let mut rows = desired.entries.iter().filter(|row| row.path == *path);
        let target_row = rows.clone().any(|row| row.id == Some(overwrite.target));
        let replacement_id = match overwrite.operation {
            FsOperation::Move { id, .. } => Some(id),
            FsOperation::Copy { src, .. } => Some(src),
            _ => None,
        };
        if target_row
            && rows.any(|row| row.id == replacement_id)
            && desired
                .entries
                .iter()
                .filter(|row| row.id == Some(overwrite.target))
                .count()
                == 1
        {
            if observe_move_file(&path.to_fs_path(root))
                .ok()
                .flatten()
                .as_ref()
                != Some(&overwrite.evidence)
            {
                return Err(vec![ValidateError::DuplicateName { path: path.clone() }]);
            }
            normalized
                .to_mut()
                .entries
                .retain(|row| row.id != Some(overwrite.target));
            replacements.push((path, overwrite));
        }
    }
    let errors = fyler_pipeline::validate::validate(baseline, &normalized, context);
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut plan = fyler_pipeline::diff::build_plan(baseline, &normalized, context)?;
    for (path, overwrite) in &replacements {
        plan.ops.retain(|op| {
            !matches!(op, FsOperation::Delete { id, path: deleted }
            if *id == overwrite.target && deleted == *path)
        });
    }
    for (path, overwrite) in replacements {
        let key = folded(path);
        let mut related = plan.ops.iter().filter(|op| {
            let (source, destination) = paths(op);
            source.into_iter().chain(destination).any(|site| {
                let site = folded(site);
                site.starts_with(&key) || key.starts_with(&site)
            })
        });
        if related.next() != Some(&overwrite.operation) || related.next().is_some() {
            return Err(vec![ValidateError::DuplicateName { path: path.clone() }]);
        }
    }
    Ok(plan)
}

#[derive(Default)]
pub(super) struct PendingEdits {
    candidates: HashMap<TreePath, Candidate>,
    creation_trees: Vec<creation::CreationTree>,
    recursive: Vec<recursive::Candidate>,
    dependent: Vec<dependent::Candidate>,
}

struct Candidate {
    operation: FsOperation,
    identities: Vec<(TreePath, FileIdentity)>,
    overwrite: Option<(FileIdentity, Fingerprint)>,
}

#[derive(Default)]
struct Edits {
    operations: Vec<FsOperation>,
    changes: HashMap<EntryId, Option<TreePath>>,
    additions: Vec<(TreePath, Option<EntryId>, EntryKind)>,
}

impl PendingEdits {
    pub(super) fn capture(
        root: &Path,
        baseline: &BaselineTree,
        plan: &OperationPlan,
        overwrites: &HashSet<TreePath>,
    ) -> Self {
        if plan.ops.len() < 2 {
            return Self::default();
        }

        // A failed operation can only be reconstructed on its own if there are
        // no other operations down, up, or at either of its paths.
        let mut touches = BTreeMap::<Vec<String>, usize>::new();
        for op in &plan.ops {
            let (source, destination) = paths(op);
            for path in source.into_iter().chain(destination) {
                *touches.entry(folded(path)).or_default() += 1;
            }
        }
        let mut identities = HashMap::new();
        let candidates = plan
            .ops
            .iter()
            .filter_map(|op| {
                let (source, destination) = paths(op);
                if let Some(source) = source
                    && baseline.get_by_path(source)?.kind != EntryKind::File
                {
                    return None;
                }
                if let FsOperation::Create { kind, .. } = op
                    && !matches!(kind, EntryKind::File | EntryKind::Dir)
                {
                    return None;
                }
                let overwrite = match destination {
                    Some(destination) if overwrites.contains(destination) => {
                        if baseline.get_by_path(destination).is_some()
                            || matches!(
                                op,
                                FsOperation::Create {
                                    kind: EntryKind::Dir,
                                    ..
                                }
                            )
                        {
                            return None;
                        }
                        capture_move_parent(&destination.parent()?.to_fs_path(root)).ok()?;
                        Some(observe_move_file(&destination.to_fs_path(root)).ok()??)
                    }
                    Some(destination) if !is_missing(root, destination) => return None,
                    _ => None,
                };
                let endpoints: Vec<_> = source.into_iter().chain(destination).collect();
                let mut evidence = Vec::new();
                for path in &endpoints {
                    if !independent_path(path, &touches) {
                        return None;
                    }
                    let parent = path.parent()?;
                    let identity = identities
                        .entry(parent.clone())
                        .or_insert_with(|| capture_identity(&parent.to_fs_path(root)).ok())
                        .clone()?;
                    evidence.push((parent, identity));
                }
                if let Some(source) = source {
                    evidence.push((
                        source.clone(),
                        capture_identity(&source.to_fs_path(root)).ok()?,
                    ));
                }
                Some((
                    endpoint(op).clone(),
                    Candidate {
                        operation: op.clone(),
                        identities: evidence,
                        overwrite,
                    },
                ))
            })
            .collect();
        let creation_trees = creation::capture(root, plan, overwrites, &touches);
        let recursive = recursive::capture(root, baseline, plan, overwrites, &touches);
        let dependent = dependent::capture(root, baseline, plan, overwrites, &touches);
        Self {
            candidates,
            creation_trees,
            recursive,
            dependent,
        }
    }

    pub(super) fn retry_creations(
        &self,
        root: &Path,
        report: &CommitReport,
        receipts: &[fyler_core::undo::UndoStep],
    ) -> CreationRetry {
        creation::retain(root, &self.creation_trees, report, receipts)
    }

    pub(super) fn moved_retry_directories(
        &self,
        root: &Path,
        report: &CommitReport,
        receipts: &[UndoStep],
    ) -> std::collections::BTreeSet<TreePath> {
        recursive::moved_directories(&self.recursive, root, report, receipts)
    }

    pub(super) fn reconcile(
        &self,
        root: &Path,
        baseline: &BaselineTree,
        context: &EditContext,
        entries: &[&BaselineEntry],
        apply: (&CommitReport, &[UndoStep]),
        creation_retry: &CreationRetry,
    ) -> Option<(Vec<EditorLine>, Vec<VisibleOverwrite>)> {
        let (report, receipts) = apply;
        let visible: HashSet<_> = entries.iter().map(|entry| &entry.path).collect();
        let mut retries = HashSet::new();
        let mut changed = HashMap::new();
        let mut additions = Vec::new();
        let mut overwrites = HashSet::new();
        let mut visible_overwrites = Vec::new();
        for (path, kind) in creation_retry.visible_additions(root, baseline, context, &visible) {
            retries.insert(FsOperation::Create {
                path: path.clone(),
                kind,
            });
            additions.push((path.clone(), None, kind));
        }
        let directory_edits = recursive::retain(
            &self.recursive,
            root,
            baseline,
            context,
            entries,
            &visible,
            apply,
        );
        let dependent_edits = dependent::retain(
            &self.dependent,
            root,
            baseline,
            context,
            &visible,
            report,
            receipts,
        );
        for edits in [directory_edits, dependent_edits] {
            retries.extend(edits.operations);
            changed.extend(edits.changes);
            additions.extend(edits.additions);
        }
        for result in &report.results {
            if !matches!(
                result.outcome,
                OpOutcome::Failed { progress: None, .. } | OpOutcome::Skipped { .. }
            ) {
                continue;
            }
            let Some(candidate) = self.candidates.get(endpoint(&result.op)) else {
                continue;
            };
            if candidate.operation != result.op
                || candidate.identities.iter().any(|(path, expected)| {
                    capture_identity(&path.to_fs_path(root)).ok().as_ref() != Some(expected)
                })
            {
                continue;
            }

            let (source, destination) = paths(&result.op);
            let source_entry = source
                .filter(|path| visible.contains(path))
                .and_then(|path| baseline.get_by_path(path));
            if source.is_some() && source_entry.is_none_or(|entry| entry.kind != EntryKind::File) {
                continue;
            }
            if let Some(path) = destination {
                if let Some(expected) = &candidate.overwrite {
                    if !visible_parent(path, baseline, context, &visible)
                        || baseline.get_by_path(path).is_some_and(|target| {
                            target.kind != EntryKind::File || !visible.contains(path)
                        })
                        || path.parent().is_none_or(|parent| {
                            capture_move_parent(&parent.to_fs_path(root)).is_err()
                        })
                        || observe_move_file(&path.to_fs_path(root))
                            .ok()
                            .flatten()
                            .as_ref()
                            != Some(expected)
                    {
                        continue;
                    }
                    overwrites.insert(path.clone());
                } else if !available_destination(root, path, baseline, context, &visible) {
                    continue;
                }
            }

            // Rescanning may assign a fresh row ID. Bind the retry to the
            // verified source's current ID before rebuilding the buffer.
            let retry = match (&result.op, source_entry) {
                (FsOperation::Move { from, to, .. }, Some(entry)) => {
                    changed.insert(entry.id, Some(to.clone()));
                    FsOperation::Move {
                        id: entry.id,
                        from: from.clone(),
                        to: to.clone(),
                    }
                }
                (FsOperation::Copy { from, to, .. }, Some(entry)) => {
                    additions.push((to.clone(), Some(entry.id), entry.kind));
                    FsOperation::Copy {
                        src: entry.id,
                        from: from.clone(),
                        to: to.clone(),
                    }
                }
                (FsOperation::Delete { path, .. }, Some(entry)) => {
                    changed.insert(entry.id, None);
                    FsOperation::Delete {
                        id: entry.id,
                        path: path.clone(),
                    }
                }
                (FsOperation::Create { path, kind }, _) => {
                    additions.push((path.clone(), None, *kind));
                    result.op.clone()
                }
                _ => continue,
            };
            if let Some(path) = destination
                && let Some(evidence) = &candidate.overwrite
                && let Some(target) = baseline.get_by_path(path)
            {
                visible_overwrites.push(VisibleOverwrite {
                    target: target.id,
                    operation: retry.clone(),
                    evidence: evidence.clone(),
                });
            }
            retries.insert(retry);
        }
        if retries.is_empty() {
            return None;
        }

        let mut children = HashMap::<TreePath, Vec<_>>::new();
        for entry in entries {
            let path = match changed.get(&entry.id) {
                Some(Some(path)) => path,
                Some(None) => continue,
                None => &entry.path,
            };
            children
                .entry(path.parent()?)
                .or_default()
                .push((path, Some(entry.id), entry.kind));
        }
        for (path, id, kind) in &additions {
            children
                .entry(path.parent()?)
                .or_default()
                .push((path, *id, *kind));
        }
        let mut stack = children.remove(&TreePath::root()).unwrap_or_default();
        stack.reverse();
        let mut edited = Vec::new();
        while let Some((path, id, kind)) = stack.pop() {
            edited.push(path_to_line(path, id, kind));
            if let Some(descendants) = children.remove(path) {
                stack.extend(descendants.into_iter().rev());
            }
        }

        // Verify the normal save pipeline sees exactly these edits. Visibility,
        // ancestry and duplicate-ID rules can affect the reconstructed plan.
        let parsed = fyler_pipeline::parse::parse(&edited);
        let desired = fyler_pipeline::parse::to_desired_tree(&parsed).ok()?;
        let plan = build_plan(root, baseline, context, &desired, &visible_overwrites).ok()?;
        let conflicts = fyler_fsops::preflight::scan_plan_conflicts(root, &plan);
        (retries.len() == plan.ops.len()
            && conflicts.blocked.is_empty()
            && overwrites == conflicts.overwritable.into_iter().collect()
            && plan.ops.iter().all(|op| retries.contains(op)))
        .then_some((edited, visible_overwrites))
    }
}

fn independent_path(path: &TreePath, touches: &BTreeMap<Vec<String>, usize>) -> bool {
    touches[&folded(path)] == 1 && isolated_namespace(path, touches)
}

fn isolated_namespace(path: &TreePath, touches: &BTreeMap<Vec<String>, usize>) -> bool {
    let key = folded(path);
    !(1..key.len()).any(|len| touches.contains_key(&key[..len]))
        && !touches
            .range::<[String], _>((Excluded(key.as_slice()), Unbounded))
            .next()
            .is_some_and(|(next, _)| next.starts_with(&key))
}

fn available_destination(
    root: &Path,
    path: &TreePath,
    baseline: &BaselineTree,
    context: &EditContext,
    visible: &HashSet<&TreePath>,
) -> bool {
    is_missing(root, path) && visible_parent(path, baseline, context, visible)
}

fn visible_parent(
    path: &TreePath,
    baseline: &BaselineTree,
    context: &EditContext,
    visible: &HashSet<&TreePath>,
) -> bool {
    path.parent().is_some_and(|parent| {
        parent.is_root()
            || (visible.contains(&parent)
                && baseline.get_by_path(&parent).is_some_and(|entry| {
                    entry.kind == EntryKind::Dir && !context.collapsed_dirs.contains(&entry.id)
                }))
    })
}

fn paths(op: &FsOperation) -> (Option<&TreePath>, Option<&TreePath>) {
    match op {
        FsOperation::Create { path, .. } => (None, Some(path)),
        FsOperation::Move { from, to, .. } | FsOperation::Copy { from, to, .. } => {
            (Some(from), Some(to))
        }
        FsOperation::Delete { path, .. } => (Some(path), None),
    }
}

fn endpoint(op: &FsOperation) -> &TreePath {
    match op {
        FsOperation::Create { path, .. } | FsOperation::Delete { path, .. } => path,
        FsOperation::Move { to, .. } | FsOperation::Copy { to, .. } => to,
    }
}

fn folded(path: &TreePath) -> Vec<String> {
    path.components()
        .iter()
        .map(|name| name.to_lowercase())
        .collect()
}

fn is_missing(root: &Path, path: &TreePath) -> bool {
    fs::symlink_metadata(long_path::to_fs(&path.to_fs_path(root)))
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
}
