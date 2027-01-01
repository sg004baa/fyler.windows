use super::Leaf;
use fyler_core::tree::EntryKind;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Immutable search view over either an in-progress build or a sealed base
/// with its small generation-local delta.
pub(in crate::global_index) struct Candidates {
    rows: Rows,
    len: usize,
}

enum Rows {
    Building(Vec<BuildingRow>),
    Mapped {
        base: Arc<super::packed::Packed>,
        removed: Vec<usize>,
        added: Vec<BuildingRow>,
        base_len: usize,
    },
}

struct BuildingRow {
    relative: String,
    kind: EntryKind,
}

impl Candidates {
    pub(in crate::global_index) fn len(&self) -> usize {
        self.len
    }

    pub(in crate::global_index) fn is_sorted_base(&self, index: usize) -> bool {
        match &self.rows {
            Rows::Building(_) => true,
            Rows::Mapped { base_len, .. } => index < *base_len,
        }
    }

    pub(in crate::global_index) fn parts(&self, index: usize) -> (&str, &str, EntryKind) {
        assert!(index < self.len, "candidate index out of bounds");
        match &self.rows {
            Rows::Building(rows) => split_parts(&rows[index].relative, rows[index].kind),
            Rows::Mapped {
                base,
                removed,
                added,
                base_len,
            } => {
                if index >= *base_len {
                    let row = &added[index - base_len];
                    split_parts(&row.relative, row.kind)
                } else {
                    let physical = physical_index(index, removed);
                    base.parts(physical)
                }
            }
        }
    }

    /// Materialize a path only for output, comparisons, and tests.
    pub(in crate::global_index) fn relative(&self, index: usize) -> String {
        let (directory, basename, _) = self.parts(index);
        let mut relative = String::with_capacity(directory.len() + basename.len());
        relative.push_str(directory);
        relative.push_str(basename);
        relative
    }
}

pub(super) fn building(leaves: impl Iterator<Item = Leaf>) -> Candidates {
    let mut rows = leaves
        .map(|leaf| BuildingRow {
            relative: leaf.relative,
            kind: leaf.kind,
        })
        .collect::<Vec<_>>();
    rows.sort_unstable_by(|a, b| a.relative.as_bytes().cmp(b.relative.as_bytes()));
    let len = rows.len();
    Candidates {
        rows: Rows::Building(rows),
        len,
    }
}

pub(super) fn mapped(
    base: Arc<super::packed::Packed>,
    removed: &BTreeSet<usize>,
    added: impl Iterator<Item = Leaf>,
) -> Candidates {
    let base_len = base.len().saturating_sub(removed.len());
    let mut added = added
        .map(|leaf| BuildingRow {
            relative: leaf.relative,
            kind: leaf.kind,
        })
        .collect::<Vec<_>>();
    added.sort_unstable_by(|a, b| a.relative.as_bytes().cmp(b.relative.as_bytes()));
    let len = base_len + added.len();
    Candidates {
        rows: Rows::Mapped {
            base,
            added,
            removed: removed
                .iter()
                .enumerate()
                .map(|(rank, &index)| index - rank)
                .collect(),
            base_len,
        },
        len,
    }
}
fn physical_index(logical: usize, removed_offsets: &[usize]) -> usize {
    logical + removed_offsets.partition_point(|&offset| offset <= logical)
}

fn split_parts(relative: &str, kind: EntryKind) -> (&str, &str, EntryKind) {
    match relative.rsplit_once('/') {
        Some((directory, basename)) => (&relative[..=directory.len()], basename, kind),
        None => ("", relative, kind),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use fyler_core::fileinfo::EntryMeta;
    use fyler_core::undo::FileIdentity;
    use std::time::UNIX_EPOCH;

    fn leaf(relative: &str) -> Leaf {
        Leaf {
            relative: relative.to_owned(),
            kind: EntryKind::File,
            id: FileIdentity { volume: 1, file: 1 },
            meta: EntryMeta {
                modified: Some(UNIX_EPOCH),
                ..EntryMeta::default()
            },
        }
    }

    #[test]
    fn mapped_rows_skip_removed_indices_and_append_sorted_overlays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("generation.pack");
        let base = Arc::new(
            super::super::packed::Packed::write(
                &path,
                1,
                ["a", "b", "c", "d", "e", "f", "g", "h"]
                    .into_iter()
                    .map(leaf),
            )
            .unwrap(),
        );
        let removed = [0, 1, 3, 6, 7].into_iter().collect();
        let candidates = mapped(base, &removed, [leaf("z"), leaf("i")].into_iter());
        let paths = (0..candidates.len())
            .map(|index| candidates.relative(index))
            .collect::<Vec<_>>();
        assert_eq!(paths, ["c", "e", "f", "i", "z"]);
        assert!(candidates.is_sorted_base(0));
        assert!(candidates.is_sorted_base(2));
        assert!(!candidates.is_sorted_base(3));
    }

    #[test]
    fn building_rows_are_sorted_base_rows() {
        let candidates = building([leaf("z"), leaf("a")].into_iter());
        assert_eq!(candidates.relative(0), "a");
        assert!(candidates.is_sorted_base(0));
        assert!(candidates.is_sorted_base(1));
    }
}
