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

// Generic type icons only: never hand the Shell the item's physical path
// or ask it to open deleted application content for an individual icon.
#[cfg(any(test, all(windows, target_env = "msvc")))]
pub fn icon_key(row: &RecycleEntry) -> fyler_core::shell_menu::ShellIcon {
    use fyler_core::shell_menu::ShellIcon;
    match row.is_folder {
        Some(true) => ShellIcon::Folder { expanded: false },
        Some(false) => {
            let extension = std::path::Path::new(&row.name)
                .extension()
                .and_then(|s| s.to_str())
                .filter(|s| s.len() <= 16 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
                .unwrap_or("")
                .to_ascii_lowercase();
            ShellIcon::FileType(extension)
        }
        None => ShellIcon::FileType(String::new()),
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
// Coalesce external Recycle Bin changes without modifying a frozen plan.
// The caller owns one timer and at most one bounded isolated Shell query.
use std::time::{Duration, Instant};

const DELAY: Duration = Duration::from_millis(700);
const MIN_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct Refresh {
    due: Option<Instant>,
    last_started: Option<Instant>,
    in_flight: bool,
}

impl Refresh {
    pub fn invalidate(&mut self, now: Instant, manual: bool) {
        // Keep the first deadline; a continual burst cannot starve refresh.
        let due = if manual {
            now
        } else {
            self.due.unwrap_or(now + DELAY)
        };
        self.due = Some(due);
    }
    pub fn begin(&mut self, now: Instant, frozen: bool) -> bool {
        if frozen
            || self.in_flight
            || self.due.is_none_or(|due| due > now)
            || self
                .last_started
                .is_some_and(|started| now.saturating_duration_since(started) < MIN_INTERVAL)
        {
            return false;
        }
        self.due = None;
        self.last_started = Some(now);
        self.in_flight = true;
        true
    }
    /// False means a later change arrived while this query was reading.
    pub fn finish(&mut self) -> bool {
        let started = std::mem::take(&mut self.in_flight);
        started && self.due.is_none()
    }
    pub fn stale(&self) -> bool {
        self.in_flight || self.due.is_some()
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    #[test]
    fn notification_refresh_waits_for_fixed_set_review_and_discards_late_listing() {
        let base = Instant::now();
        let mut refresh = Refresh::default();
        refresh.invalidate(base, true);
        assert!(refresh.begin(base, false));
        assert!(refresh.finish());
        assert!(!refresh.stale());
        refresh.invalidate(base + DELAY, false);
        let due = base + 2 * DELAY;
        assert!(refresh.stale());
        assert!(!refresh.begin(due, true)); // confirmation or active job
        refresh.invalidate(due, false);
        assert!(refresh.begin(due, false));
        assert!(!refresh.begin(due + MIN_INTERVAL, false));
        refresh.invalidate(due, true);
        assert!(!refresh.finish()); // old response must not restore a ready view
        assert!(!refresh.begin(due + DELAY, false));
        assert!(refresh.begin(due + MIN_INTERVAL, false));
        assert!(refresh.finish());
        assert!(!refresh.finish());
    }
}

/// Reuse a cursor/mark only for the same uniquely matched Shell identity.
/// A reused path or an incomplete marked set must not silently become a
/// different target for a destructive action.
#[cfg(any(test, all(windows, target_env = "msvc")))]
pub fn remap(
    previous: &[RecycleEntry],
    next: &[RecycleEntry],
    cursor: Option<usize>,
    marked: &std::collections::BTreeSet<usize>,
) -> (Option<usize>, std::collections::BTreeSet<usize>) {
    use std::collections::{BTreeSet, HashMap};
    let mut lookup = HashMap::with_capacity(next.len());
    for (i, row) in next.iter().enumerate() {
        lookup
            .entry(row.shell_id())
            .and_modify(|slot| *slot = None)
            .or_insert(Some((i, row)));
    }
    let check = |i: usize| {
        let old = previous.get(i)?;
        let (j, new) = lookup.get(old.shell_id()).copied().flatten()?;
        if old.name != new.name
            || old.original_parent != new.original_parent
            || old.deleted_at != new.deleted_at
        {
            return None;
        }
        #[cfg(windows)]
        if old.target.is_none() || old.target != new.target {
            return None;
        }
        Some(j)
    };
    let Some(marks) = marked
        .iter()
        .copied()
        .map(check)
        .collect::<Option<BTreeSet<_>>>()
    else {
        return (None, BTreeSet::new());
    };
    (cursor.and_then(check), marks)
}

#[cfg(test)]
#[test]
fn refreshing_never_falls_back_to_same_path_or_subset_of_a_marked_set() {
    use std::collections::BTreeSet;
    let row = |n: u16| -> RecycleEntry {
        let value = serde_json::json!({
            "name":"same.txt","original_parent":"C:\\test","deleted_at":null,
            "size_bytes":1,"kind":null,"identity":[n],
            "target":{
                "shell_id":[n],
                "identity":{"volume":1,"file":u128::from(n).to_le_bytes()},
                "physical_path":format!("C:\\bin\\{n}"),
                "volume":"C:\\",
                "original":"C:\\test\\same.txt",
                "restore_parent":null
            }
        });
        serde_json::from_value(value).unwrap()
    };
    let [a, b, c] = [row(1), row(2), row(3)];
    #[cfg(windows)]
    {
        let mut replaced = a.clone();
        replaced.target = c.target.clone();
        assert_eq!(
            remap(
                std::slice::from_ref(&a),
                &[replaced],
                Some(0),
                &BTreeSet::from([0])
            ),
            (None, BTreeSet::new())
        );
    }
    assert_eq!(
        remap(
            &[a.clone(), b.clone()],
            &[b.clone(), a.clone()],
            Some(0),
            &BTreeSet::from([0])
        ),
        (Some(1), BTreeSet::from([1]))
    );
    assert_eq!(
        remap(
            &[a.clone(), b.clone()],
            &[a.clone(), c],
            Some(0),
            &BTreeSet::from([0, 1])
        ),
        (None, BTreeSet::new())
    );
    assert_eq!(
        remap(
            std::slice::from_ref(&a),
            &[a.clone(), a.clone()],
            Some(0),
            &BTreeSet::new()
        ),
        (None, BTreeSet::new())
    );
}

#[cfg(test)]
#[test]
fn recycle_icon_requests_do_not_treat_a_folder_with_an_extension_as_a_file() {
    use fyler_core::shell_menu::ShellIcon;
    let row = |folder: Option<bool>, name: &str| -> RecycleEntry {
        serde_json::from_value(serde_json::json!({
            "name":name,"original_parent":"C:\\generated","identity":[1],"is_folder":folder
        }))
        .unwrap()
    };
    assert_eq!(
        icon_key(&row(Some(true), "folder.exe")),
        ShellIcon::Folder { expanded: false }
    );
    assert_eq!(
        icon_key(&row(None, "unknown.exe")),
        ShellIcon::FileType(String::new())
    );
    assert_eq!(
        icon_key(&row(Some(false), "sample.TXT")),
        ShellIcon::FileType("txt".into())
    );
}
