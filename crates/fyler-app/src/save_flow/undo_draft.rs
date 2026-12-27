//! A journal inverse is rendered as a draft, never interpreted as ordinary
//! create/delete text: restoring a backup is not creating an empty file.
use super::*;

#[derive(Debug, Clone)]
pub(crate) struct Draft {
    pub transaction: UndoTransaction,
    pub clean: Vec<EditorLine>,
    pub edited: Vec<EditorLine>,
}

#[derive(Clone)]
struct Row {
    path: TreePath,
    id: Option<EntryId>,
    kind: EntryKind,
    expanded: bool,
}

impl Draft {
    pub(super) fn build(
        controller: &SaveController,
        transaction: &UndoTransaction,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            controller.root == transaction.root && !controller.filtered(),
            "Undo is not representable in this view. Use :FylerUndo from the original folder."
        );
        let statuses = fyler_fsops::preflight_undo(transaction);
        anyhow::ensure!(
            !statuses.is_empty() && statuses.iter().all(|v| matches!(v, UndoStepStatus::Ready)),
            "Undo requires additional review. Use :FylerUndo for the exact journal operations."
        );
        let clean = controller.visible_lines();
        let mut rows = visible_entries(&controller.baseline, &controller.context)
            .into_iter()
            .map(|entry| Row {
                path: entry.path.clone(),
                id: Some(entry.id),
                kind: entry.kind,
                expanded: entry.kind == EntryKind::Dir
                    && !controller.context.collapsed_dirs.contains(&entry.id)
                    && !controller.baseline.is_unloaded(&entry.path)
                    && !controller
                        .baseline
                        .incomplete_dirs()
                        .contains_key(&entry.path),
            })
            .collect::<Vec<_>>();
        let relative =
            |path: &Path| {
                absolute_tree_path(&controller.root, path).filter(|path| !path.is_root()).context(
                "Undo affects another folder. Use :FylerUndo for the exact journal operations.")
            };
        for step in transaction.steps.iter().rev() {
            match step {
                UndoStep::RemoveCreated { path, .. } | UndoStep::RemoveCopied { path, .. } => {
                    let path = relative(path)?;
                    remove_rows(&mut rows, &path)?;
                }
                UndoStep::MoveBack { from, to, .. } => {
                    let old = relative(to)?;
                    let new = relative(from)?;
                    let position = rows.iter().position(|row| row.path == old).context(
                        "The undo source is not visible. Expand its folder or use :FylerUndo.",
                    )?;
                    let mut moved = remove_rows(&mut rows, &old)?;
                    for row in &mut moved {
                        row.path = remap_descendant_path(&row.path, &old, &new);
                    }
                    insert_rows(
                        &mut rows,
                        &new,
                        moved,
                        (old.parent() == new.parent()).then_some(position),
                    )?;
                }
                UndoStep::RestoreDeleted { path, backup, .. }
                | UndoStep::RestoreOverwritten { path, backup } => {
                    let path = relative(path)?;
                    let restored = Row {
                        path: path.clone(),
                        id: None,
                        kind: backup.kind,
                        expanded: false,
                    };
                    insert_rows(&mut rows, &path, vec![restored], None)?;
                }
                UndoStep::RestoreMediaTransfer(_) => anyhow::bail!(
                    "This transfer cannot be represented by one buffer. Use :FylerUndo."
                ),
            }
        }
        let edited = rows
            .into_iter()
            .map(|row| path_to_line(&row.path, row.id, row.kind))
            .collect::<Vec<_>>();
        anyhow::ensure!(
            clean != edited,
            "Undo is not visible in this listing. Use :FylerUndo."
        );
        Ok(Self {
            transaction: transaction.clone(),
            clean,
            edited,
        })
    }
}

/// Neovim represents an empty buffer by one empty line.
pub(super) fn same_lines(a: &[EditorLine], b: &[EditorLine]) -> bool {
    fn empty(lines: &[EditorLine]) -> bool {
        lines.is_empty() || (lines.len() == 1 && lines[0].text.is_empty())
    }
    a == b || (empty(a) && empty(b))
}

fn remove_rows(rows: &mut Vec<Row>, path: &TreePath) -> anyhow::Result<Vec<Row>> {
    anyhow::ensure!(
        rows.iter().any(|row| &row.path == path),
        "The undo source is not visible. Expand its folder or use :FylerUndo."
    );
    let mut removed = Vec::new();
    rows.retain(|row| {
        if &row.path == path || path.is_strict_ancestor_of(&row.path) {
            removed.push(row.clone());
            false
        } else {
            true
        }
    });
    Ok(removed)
}

fn insert_rows(
    rows: &mut Vec<Row>,
    path: &TreePath,
    added: Vec<Row>,
    preferred: Option<usize>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !rows.iter().any(|row| &row.path == path),
        "Undo target is already visible. Use :FylerUndo."
    );
    let parent = path.parent().context("Undo target has no parent")?;
    let position = if parent.is_root() {
        rows.len()
    } else {
        let p = rows
            .iter()
            .position(|row| row.path == parent && row.expanded)
            .context("The undo target folder is not expanded. Expand it or use :FylerUndo.")?;
        rows.iter()
            .enumerate()
            .skip(p + 1)
            .find(|(_, row)| !parent.is_strict_ancestor_of(&row.path))
            .map_or(rows.len(), |(i, _)| i)
    };
    rows.splice(
        preferred.unwrap_or(position).min(rows.len())
            ..preferred.unwrap_or(position).min(rows.len()),
        added,
    );
    Ok(())
}
