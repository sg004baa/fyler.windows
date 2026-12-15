//! Reorder row indices only. Never filter the underlying Shell snapshot:
//! whole-bin confirmation must freeze the complete original set.
use crate::save_flow::filter::Comparison;
use anyhow::{Result, ensure};
use fyler_fsops::recycle::RecycleEntry;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Deleted,
    Name,
    Location,
    Size,
    Kind,
}
impl Sort {
    pub fn next(self) -> Self {
        match self {
            Self::Deleted => Self::Name,
            Self::Name => Self::Location,
            Self::Location => Self::Size,
            Self::Size => Self::Kind,
            Self::Kind => Self::Deleted,
        }
    }
}

enum Term<'a> {
    Text(&'a str),
    Name(&'a str),
    Parent(&'a str),
    Kind(&'a str),
    Deleted(&'a str),
    Size(Comparison),
}

impl<'a> Term<'a> {
    fn parse(word: &'a str) -> Result<Self> {
        let Some((field, value)) = word.split_once(':') else {
            return Ok(Self::Text(word));
        };
        if field.len() == 1 || !field.chars().all(|c| c.is_ascii_alphabetic()) {
            return Ok(Self::Text(word));
        }
        ensure!(!value.is_empty(), "Enter a value after {field}:");
        Ok(match field {
            "name" => Self::Name(value),
            "path" => Self::Parent(value),
            "kind" => Self::Kind(value),
            "deleted" => Self::Deleted(value),
            "size" => Self::Size(Comparison::parse(value, false)?),
            _ => anyhow::bail!("Use name:, path:, kind:, deleted: or size:"),
        })
    }
    fn matches(&self, row: &RecycleEntry) -> bool {
        let name = |q: &str| row.name.to_lowercase().contains(q);
        let parent = |q: &str| {
            row.original_parent
                .to_string_lossy()
                .to_lowercase()
                .contains(q)
        };
        let kind = |q: &str| {
            row.kind
                .as_ref()
                .is_some_and(|s| s.to_lowercase().contains(q))
        };
        let date = |q: &str| {
            row.deleted_at
                .as_ref()
                .is_some_and(|s| s.to_lowercase().contains(q))
        };
        match self {
            Self::Text(q) => {
                name(q)
                    || parent(q)
                    || kind(q)
                    || date(q)
                    || row.size_bytes.is_some_and(|n| n.to_string().contains(*q))
            }
            Self::Name(q) => name(q),
            Self::Parent(q) => parent(q),
            Self::Kind(q) => kind(q),
            Self::Deleted(q) => date(q),
            Self::Size(test) => row.size_bytes.is_some_and(|n| test.matches(n)),
        }
    }
}

pub fn visible(rows: &[RecycleEntry], raw: &str, sort: Sort, reverse: bool) -> Result<Vec<usize>> {
    ensure!(raw.len() <= 2048, "Filter exceeds 2048 bytes");
    let text = raw.to_lowercase();
    let terms = text
        .split_whitespace()
        .map(Term::parse)
        .collect::<Result<Vec<_>>>()?;
    let mut indices: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| terms.iter().all(|t| t.matches(row)).then_some(i))
        .collect();
    match sort {
        // Shell enumeration is already sorted by deletion time, newest first.
        Sort::Deleted => {}
        Sort::Name => indices.sort_by_cached_key(|&i| rows[i].name.to_lowercase()),
        Sort::Location => {
            indices.sort_by(|&a, &b| rows[a].original_parent.cmp(&rows[b].original_parent))
        }
        Sort::Size => indices.sort_by_key(|&i| rows[i].size_bytes),
        Sort::Kind => indices.sort_by(|&a, &b| rows[a].kind.cmp(&rows[b].kind)),
    }
    if reverse {
        indices.reverse();
    }
    Ok(indices)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sorting_and_filtering_preserve_shell_ordinals_and_do_not_guess_unknown_size() -> Result<()> {
        let row = |id: u16, name: &str, size: Option<u64>| -> RecycleEntry {
            serde_json::from_value(serde_json::json!({
            "name":name,"original_parent":"C:\\日本語","kind":"Text","deleted_at":"2026-10-31T04:00:00Z",
            "size_bytes":size,"identity":[id]
        })).unwrap()
        };
        let rows = [
            row(1, "b.txt", None),
            row(2, "a.txt", Some(1024)),
            row(3, "a.txt", Some(20)),
        ];
        assert_eq!(
            visible(
                &rows,
                "name:a path:日本語 size:>=1KB kind:text deleted:2026",
                Sort::Deleted,
                false
            )?,
            [1]
        );
        assert_eq!(visible(&rows, "size:<2kb", Sort::Size, false)?, [2, 1]);
        assert_eq!(visible(&rows, r"C:\日本語", Sort::Size, true)?, [1, 2, 0]);
        assert_eq!(visible(&rows, "", Sort::Deleted.next(), false)?, [1, 2, 0]);
        assert_eq!(rows[0].shell_id(), [1]);
        assert!(visible(&rows, "size:1MBb", Sort::Name, false).is_err());
        assert!(visible(&rows, "unknown:text", Sort::Name, false).is_err());
        Ok(())
    }
}
