//! Plans edits against the IDs exposed by the projection of a baseline revision.

use std::collections::{HashMap, HashSet};

use fyler_core::{
    BaselineTree, EditContext, EditorLine, EntryId, FsOperation, OperationPlan, ValidateError,
};

use crate::{diff, parse, validate};

/// A non-directory row cannot encode the distinction between a regular
/// file and a link. A protected link is accepted only at its exact original
/// path, with its original ID, and never as a directory or editable source.
pub fn unchanged_context(
    original: &fyler_core::BaselineEntry,
    row: &fyler_core::tree::DesiredEntry,
) -> bool {
    row.id == Some(original.id)
        && original.path == row.path
        && (original.kind == row.kind
            || (original.kind == fyler_core::EntryKind::Symlink
                && row.kind == fyler_core::EntryKind::File))
}

/// Context-only ancestors may locate an edited row but must remain at their baseline paths.
/// Rows omitted from the projection reserve their paths and cannot become implicit deletes.
pub fn plan_visible_edit(
    baseline: &BaselineTree,
    lines: &[EditorLine],
    context: &EditContext,
    editable: &HashSet<EntryId>,
    ancestors: &HashSet<EntryId>,
) -> Result<OperationPlan, Vec<ValidateError>> {
    let desired = parse::to_desired_tree(&parse::parse(lines))?;
    plan_visible_desired(baseline, &desired, context, editable, ancestors)
}

pub(crate) fn plan_visible_desired(
    baseline: &BaselineTree,
    desired: &fyler_core::tree::DesiredTree,
    context: &EditContext,
    editable: &HashSet<EntryId>,
    ancestors: &HashSet<EntryId>,
) -> Result<OperationPlan, Vec<ValidateError>> {
    let mut errors = Vec::new();
    let mut ancestor_counts = HashMap::new();
    let mut hidden_paths = HashSet::new();
    let mut parents_with_hidden = HashSet::new();
    for entry in baseline.entries() {
        if editable.contains(&entry.id) || ancestors.contains(&entry.id) {
            continue;
        }
        hidden_paths.insert(validate::case_fold_path(&entry.path));
        let mut parent = entry.path.parent();
        while let Some(path) = parent.filter(|path| !path.is_root()) {
            parent = path.parent();
            parents_with_hidden.insert(path);
        }
    }

    for entry in &desired.entries {
        let original = entry.id.and_then(|id| baseline.get(id));
        if let Some(id) = entry.id {
            let allowed = if ancestors.contains(&id) {
                *ancestor_counts.entry(id).or_insert(0) += 1;
                original.is_some_and(|original| unchanged_context(original, entry))
            } else {
                editable.contains(&id)
                    && original.is_some_and(|original| original.kind == entry.kind)
            };
            if !allowed {
                errors.push(ValidateError::OutsideEditableProjection {
                    path: entry.path.clone(),
                });
            }
        }
        if original.is_none_or(|original| original.path != entry.path)
            && hidden_paths.contains(&validate::case_fold_path(&entry.path))
        {
            errors.push(ValidateError::DuplicateName {
                path: entry.path.clone(),
            });
        }
    }
    for entry in baseline.entries() {
        if ancestors.contains(&entry.id) && ancestor_counts.get(&entry.id) != Some(&1) {
            errors.push(ValidateError::OutsideEditableProjection {
                path: entry.path.clone(),
            });
        }
    }
    errors.extend(validate::validate(baseline, desired, context));
    if !errors.is_empty() {
        return Err(errors);
    }
    let plan = diff::build_plan_with_scope(baseline, desired, context, Some(editable))?;
    for operation in &plan.ops {
        let source = match operation {
            FsOperation::Delete { path, .. } => path,
            FsOperation::Move { from, .. } | FsOperation::Copy { from, .. } => from,
            FsOperation::Create { .. } => continue,
        };
        if parents_with_hidden.contains(source) {
            errors.push(ValidateError::HiddenDescendants {
                path: source.clone(),
            });
        }
    }
    if errors.is_empty() {
        Ok(plan)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use fyler_core::{BaselineEntry, EntryKind, TreePath};

    use super::*;

    fn baseline() -> BaselineTree {
        let mut baseline = BaselineTree::new("fixture");
        for (id, path, kind) in [
            (1, "folder", EntryKind::Dir),
            (2, "folder/a.txt", EntryKind::File),
            (3, "folder/hidden.txt", EntryKind::File),
        ] {
            baseline.insert(BaselineEntry {
                id: EntryId(id),
                path: TreePath::parse(path),
                kind,
            });
        }
        baseline
    }

    fn plan(
        lines: &[&str],
        editable: &[u64],
        ancestors: &[u64],
    ) -> Result<OperationPlan, Vec<ValidateError>> {
        plan_visible_edit(
            &baseline(),
            &lines
                .iter()
                .map(|line| EditorLine::new(*line))
                .collect::<Vec<_>>(),
            &EditContext::default(),
            &editable.iter().copied().map(EntryId).collect(),
            &ancestors.iter().copied().map(EntryId).collect(),
        )
    }

    #[test]
    fn protected_link_only_survives_at_its_exact_original_path() {
        let mut tree = baseline();
        tree.insert(BaselineEntry {
            id: EntryId(4),
            path: TreePath::parse("shortcut"),
            kind: EntryKind::Symlink,
        });
        let evaluate = |line: &str| {
            plan_visible_edit(
                &tree,
                &[EditorLine::new(line)],
                &EditContext::default(),
                &HashSet::new(),
                &HashSet::from([EntryId(4)]),
            )
        };
        assert!(evaluate("/004 shortcut").unwrap().is_empty());
        for altered in [
            "/004 renamed",
            "/004 shortcut/",
            "/003 shortcut",
            "shortcut",
            "",
        ] {
            assert!(evaluate(altered).is_err());
        }
    }

    #[test]
    fn filtered_sibling_is_neither_deleted_nor_overwritten() {
        assert!(
            plan(&["/001 folder/", "/002 \ta.txt"], &[2], &[1])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            plan(&["/001 folder/", "/002 \tb.txt"], &[2], &[1])
                .unwrap()
                .ops,
            [FsOperation::Move {
                id: EntryId(2),
                from: TreePath::parse("folder/a.txt"),
                to: TreePath::parse("folder/b.txt"),
            }]
        );
        assert_eq!(
            plan(&["/001 folder/"], &[2], &[1]).unwrap().ops,
            [FsOperation::Delete {
                id: EntryId(2),
                path: TreePath::parse("folder/a.txt")
            }]
        );
        assert!(
            plan(&["/001 folder/", "/002 \tHIDDEN.TXT"], &[2], &[1])
                .unwrap_err()
                .contains(&ValidateError::DuplicateName {
                    path: TreePath::parse("folder/HIDDEN.TXT")
                })
        );
    }

    #[test]
    fn hidden_ids_and_implicit_recursive_mutations_are_rejected() {
        assert!(plan(&["/001 folder/", "/003 \tb.txt"], &[2], &[1]).is_err());
        assert!(plan(&["/001 renamed/", "/002 \ta.txt"], &[2], &[1]).is_err());
        assert!(
            plan(&[], &[1, 2], &[])
                .unwrap_err()
                .contains(&ValidateError::HiddenDescendants {
                    path: TreePath::parse("folder"),
                })
        );
    }

    #[test]
    fn several_visible_edits_share_one_operation_plan() {
        let operations = plan(
            &[
                "/001 folder/",
                "/002 \tb.txt",
                "/002 \tcopy.txt",
                "\tnew.txt",
            ],
            &[2],
            &[1],
        )
        .unwrap()
        .ops;
        assert_eq!(operations.len(), 3);
        assert!(operations.iter().any(|op| matches!(op, FsOperation::Move { to, .. } if to == &TreePath::parse("folder/b.txt"))));
        assert!(operations.iter().any(|op| matches!(op, FsOperation::Copy { to, .. } if to == &TreePath::parse("folder/copy.txt"))));
        assert!(operations.iter().any(|op| matches!(op, FsOperation::Create { path, .. } if path == &TreePath::parse("folder/new.txt"))));
    }
}
