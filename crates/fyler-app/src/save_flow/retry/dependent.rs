//! Reconstruct file edits whose paths are shared with other operations.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use fyler_core::path::TreePath;
use fyler_core::plan::{FsOperation, OperationPlan};
use fyler_core::report::{CommitReport, OpOutcome};
use fyler_core::tree::{BaselineTree, EditContext, EntryKind};
use fyler_core::undo::{FileIdentity, Fingerprint, UndoStep};
use fyler_fsops::identity::{capture_move_parent, observe_move_file};

use super::{Edits, folded, isolated_namespace, paths, visible_parent};

type Evidence = (FileIdentity, Fingerprint);
type Occupied = HashMap<TreePath, Occupant>;

#[derive(Clone)]
struct Occupant {
    evidence: Evidence,
    origin: Option<TreePath>,
}

pub(super) struct Candidate {
    operations: Vec<(usize, FsOperation)>,
    initial: Occupied,
    sites: HashSet<TreePath>,
    parents: HashMap<TreePath, FileIdentity>,
}

pub(super) fn capture(
    root: &Path,
    baseline: &BaselineTree,
    plan: &OperationPlan,
    overwrites: &HashSet<TreePath>,
    touches: &BTreeMap<Vec<String>, usize>,
) -> Vec<Candidate> {
    let mut by_path = HashMap::<Vec<String>, Vec<usize>>::new();
    for (index, op) in plan.ops.iter().enumerate() {
        let (source, destination) = paths(op);
        for path in source.into_iter().chain(destination) {
            by_path.entry(folded(path)).or_default().push(index);
        }
    }

    let mut seen_operations = HashSet::new();
    let mut seen_paths = HashSet::new();
    let mut candidates = Vec::new();
    for start in 0..plan.ops.len() {
        let mut queued = vec![start];
        let mut component = Vec::new();
        while let Some(index) = queued.pop() {
            if !seen_operations.insert(index) {
                continue;
            }
            let op = &plan.ops[index];
            component.push((index, op.clone()));
            let (source, destination) = paths(op);
            for path in source.into_iter().chain(destination) {
                let key = folded(path);
                if seen_paths.insert(key.clone()) {
                    queued.extend(by_path[&key].iter().copied());
                }
            }
        }
        if component.len() < 2 {
            continue;
        }
        component.sort_by_key(|(index, _)| *index);
        if let Some(candidate) = Candidate::capture(root, baseline, component, overwrites, touches)
        {
            candidates.push(candidate);
        }
    }
    candidates
}

impl Candidate {
    fn capture(
        root: &Path,
        baseline: &BaselineTree,
        operations: Vec<(usize, FsOperation)>,
        overwrites: &HashSet<TreePath>,
        touches: &BTreeMap<Vec<String>, usize>,
    ) -> Option<Self> {
        let mut sites = HashSet::new();
        for (_, op) in &operations {
            let (source, destination) = paths(op);
            if source.is_some_and(|path| {
                baseline
                    .get_by_path(path)
                    .is_none_or(|entry| entry.kind != EntryKind::File)
            }) || destination.is_some_and(|path| overwrites.contains(path))
                || matches!(op, FsOperation::Create { kind, .. } if *kind != EntryKind::File)
            {
                return None;
            }
            sites.extend(source.into_iter().chain(destination).cloned());
        }
        // Mixed spellings or an operation on an ancestor make the physical
        // namespace ambiguous. Those plans keep their existing retry behavior.
        if sites.iter().map(folded).collect::<HashSet<_>>().len() != sites.len()
            || sites.iter().any(|path| !isolated_namespace(path, touches))
        {
            return None;
        }

        let mut initial = HashMap::new();
        let mut parents = HashMap::new();
        for site in &sites {
            let parent = site.parent()?;
            if let std::collections::hash_map::Entry::Vacant(entry) = parents.entry(parent) {
                let identity = capture_move_parent(&entry.key().to_fs_path(root)).ok()?;
                entry.insert(identity);
            }
            if let Some(evidence) = observe_move_file(&site.to_fs_path(root)).ok()? {
                initial.insert(
                    site.clone(),
                    Occupant {
                        evidence,
                        origin: Some(site.clone()),
                    },
                );
            }
        }
        let mut occupied: HashSet<_> = initial.keys().cloned().collect();
        for (_, op) in &operations {
            let (source, _) = paths(op);
            if source.is_some_and(|path| !initial.contains_key(path)) {
                return None;
            }
            if let FsOperation::Move { from, to, .. } = op
                && parents.get(&from.parent()?)?.volume != parents.get(&to.parent()?)?.volume
            {
                return None;
            }
            update_occupancy(&mut occupied, op)?;
        }
        Some(Self {
            operations,
            initial,
            sites,
            parents,
        })
    }
}

pub(super) fn retain(
    candidates: &[Candidate],
    root: &Path,
    baseline: &BaselineTree,
    context: &EditContext,
    visible: &HashSet<&TreePath>,
    report: &CommitReport,
    receipts: &[UndoStep],
) -> Edits {
    let mut edits = Edits::default();
    if candidates.is_empty() || report.all_succeeded() {
        return edits;
    }
    let absolute_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let created: HashMap<_, _> = receipts
        .iter()
        .filter_map(|step| match step {
            UndoStep::RemoveCreated {
                path,
                identity: Some(id),
                post,
            }
            | UndoStep::RemoveCopied {
                path,
                identity: Some(id),
                post,
                ..
            } if post.kind == EntryKind::File => {
                let relative = super::super::absolute_tree_path(&absolute_root, path)?;
                Some((relative, (id.clone(), post.clone())))
            }
            _ => None,
        })
        .collect();
    for candidate in candidates {
        if let Some(group) = candidate.reconcile(root, baseline, context, visible, report, &created)
        {
            edits.operations.extend(group.operations);
            edits.changes.extend(group.changes);
            edits.additions.extend(group.additions);
        }
    }
    edits
}

impl Candidate {
    fn simulate<'a>(
        &'a self,
        report: &CommitReport,
        created: &HashMap<TreePath, Evidence>,
    ) -> Option<(Occupied, Vec<&'a FsOperation>)> {
        let mut current = self.initial.clone();
        let mut pending = Vec::new();
        for (index, op) in &self.operations {
            let result = report.results.get(*index)?;
            if result.op != *op {
                return None;
            }
            match result.outcome {
                OpOutcome::Skipped { .. } | OpOutcome::Failed { progress: None, .. } => {
                    pending.push(op);
                    continue;
                }
                OpOutcome::Failed { .. } => return None,
                OpOutcome::Success => {}
            }

            let (source, destination) = paths(op);
            if let Some(source) = source
                && current.get(source)?.origin.as_ref() != Some(source)
            {
                return None;
            }
            if destination.is_some_and(|path| current.contains_key(path)) {
                return None;
            }
            match op {
                FsOperation::Move { from, to, .. } => {
                    let occupant = current.remove(from)?;
                    current.insert(to.clone(), occupant);
                }
                FsOperation::Create { path, .. } | FsOperation::Copy { to: path, .. } => {
                    let evidence = created.get(path)?.clone();
                    current.insert(
                        path.clone(),
                        Occupant {
                            evidence,
                            origin: None,
                        },
                    );
                }
                FsOperation::Delete { path, .. } => {
                    current.remove(path)?;
                }
            }
        }
        (!pending.is_empty()).then_some((current, pending))
    }

    fn reconcile(
        &self,
        root: &Path,
        baseline: &BaselineTree,
        context: &EditContext,
        visible: &HashSet<&TreePath>,
        report: &CommitReport,
        created: &HashMap<TreePath, Evidence>,
    ) -> Option<Edits> {
        let (current, pending) = self.simulate(report, created)?;
        for (parent, identity) in &self.parents {
            if capture_move_parent(&parent.to_fs_path(root)).ok().as_ref() != Some(identity) {
                return None;
            }
        }
        for site in &self.sites {
            if observe_move_file(&site.to_fs_path(root)).ok()?.as_ref()
                != current.get(site).map(|entry| &entry.evidence)
            {
                return None;
            }
        }

        let origins: HashMap<_, _> = current
            .iter()
            .filter_map(|(path, occupant)| occupant.origin.as_ref().map(|origin| (origin, path)))
            .collect();
        let mut occupied: HashSet<_> = current.keys().cloned().collect();
        let mut edits = Edits::default();
        for op in pending {
            let (source, destination) = paths(op);
            if destination.is_some_and(|path| !visible_parent(path, baseline, context, visible)) {
                return None;
            }
            let source = match source {
                Some(before) => {
                    let location = *origins.get(before)?;
                    if (location != before && !matches!(op, FsOperation::Copy { .. }))
                        || !visible.contains(location)
                    {
                        return None;
                    }
                    let entry = baseline.get_by_path(location)?;
                    if entry.kind != EntryKind::File {
                        return None;
                    }
                    Some(entry)
                }
                None => None,
            };
            let operation = match (op, source) {
                (FsOperation::Move { to, .. }, Some(entry)) => {
                    edits.changes.insert(entry.id, Some(to.clone()));
                    FsOperation::Move {
                        id: entry.id,
                        from: entry.path.clone(),
                        to: to.clone(),
                    }
                }
                (FsOperation::Copy { to, .. }, Some(entry)) => {
                    edits
                        .additions
                        .push((to.clone(), Some(entry.id), entry.kind));
                    FsOperation::Copy {
                        src: entry.id,
                        from: entry.path.clone(),
                        to: to.clone(),
                    }
                }
                (FsOperation::Delete { .. }, Some(entry)) => {
                    edits.changes.insert(entry.id, None);
                    FsOperation::Delete {
                        id: entry.id,
                        path: entry.path.clone(),
                    }
                }
                (FsOperation::Create { path, kind }, _) => {
                    edits.additions.push((path.clone(), None, *kind));
                    op.clone()
                }
                _ => return None,
            };
            update_occupancy(&mut occupied, &operation)?;
            edits.operations.push(operation);
        }
        Some(edits)
    }
}

fn update_occupancy(occupied: &mut HashSet<TreePath>, op: &FsOperation) -> Option<()> {
    let (source, destination) = paths(op);
    if source.is_some_and(|path| !occupied.contains(path))
        || destination.is_some_and(|path| occupied.contains(path))
    {
        return None;
    }
    match op {
        FsOperation::Move { from, .. } | FsOperation::Delete { path: from, .. } => {
            occupied.remove(from);
        }
        _ => {}
    }
    if let Some(path) = destination {
        occupied.insert(path.clone());
    }
    Some(())
}
