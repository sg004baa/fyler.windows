//! Planning for ordinary path-only CLI requests. No command language or
//! second-guessing a missing path by opening an ancestor.
use anyhow::{Context, ensure};
use fyler_core::{EditorCommand, PaneId, PaneLayout, pane::Tab};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    pub root: PathBuf,
    pub files: Vec<OsString>,
    pub reveal_hidden: bool,
}

#[cfg(any(test, windows))]
#[derive(Clone, Copy)]
pub(crate) enum Handoff {
    Unsent,
    Started,
}

#[cfg(any(test, windows))]
impl Handoff {
    pub(crate) fn can_reveal(self, from_shell: bool) -> bool {
        from_shell && matches!(self, Self::Unsent)
    }
}

pub(crate) struct Request {
    pub locations: Vec<Location>,
    pub warnings: Vec<String>,
}

impl Request {
    pub fn resolve(
        paths: impl IntoIterator<Item = OsString>,
        limit: usize,
    ) -> anyhow::Result<Self> {
        let mut locations = Vec::<Location>::new();
        let mut warnings = Vec::new();
        for (i, arg) in paths.into_iter().enumerate() {
            ensure!(i < 256, "Too many paths (maximum 256)");
            let path = Path::new(&arg);
            let (root, file, hidden) = match resolve(path) {
                Ok(pair) => pair,
                Err(e) => {
                    warnings.push(format!("Cannot open {}: {e:#}", path.display()));
                    continue;
                }
            };
            let index = locations.iter().position(|item| item.root == root);
            let location = if let Some(index) = index {
                &mut locations[index]
            } else {
                if locations.len() >= limit {
                    warnings.push(format!(
                        "Not opened: {} (current workspace limit: {limit} panes)",
                        path.display()
                    ));
                    continue;
                }
                locations.push(Location {
                    root,
                    files: Vec::new(),
                    reveal_hidden: false,
                });
                locations.last_mut().expect("just inserted")
            };
            location.reveal_hidden |= hidden;
            if let Some(file) = file
                && !location.files.contains(&file)
            {
                location.files.push(file);
            }
        }
        ensure!(
            !locations.is_empty() || warnings.is_empty(),
            "{}",
            warnings.join("\n")
        );
        Ok(Self {
            locations,
            warnings,
        })
    }

    pub fn layout(&self) -> Option<PaneLayout> {
        PaneLayout::from_tabs(
            (1..=self.locations.len())
                .map(|i| {
                    let active = PaneId::new(i as u64);
                    Tab {
                        active,
                        layout: PaneLayout::leaf(active),
                    }
                })
                .collect(),
        )
    }
}

fn resolve(path: &Path) -> anyhow::Result<(PathBuf, Option<OsString>, bool)> {
    ensure!(!path.as_os_str().is_empty(), "Empty path");
    let path = std::path::absolute(path)?;
    let metadata = std::fs::metadata(&path)?;
    if metadata.is_dir() {
        return Ok((path, None, false));
    }
    ensure!(metadata.is_file(), "Not a regular file or folder");
    let name = path.file_name().context("Missing name")?;
    Ok((
        path.parent().context("Missing parent")?.into(),
        Some(name.into()),
        fyler_fsops::scan::is_hidden(name, &metadata),
    ))
}

impl Location {
    pub fn select_visible(
        &self,
        source: &crate::save_flow::SaveController,
        warnings: &mut Vec<String>,
    ) -> Option<EditorCommand> {
        if self.files.is_empty() {
            return None;
        }
        // Build the displayed rows once, not once per command-line argument.
        let rows = source.visible_lines();
        let by_name: std::collections::HashMap<_, _> = rows
            .iter()
            .enumerate()
            .filter_map(|(row, line)| {
                let fyler_core::grammar::PrefixParse::WithId { rest, .. } =
                    fyler_core::grammar::split_id_prefix(&line.text)
                else {
                    return None;
                };
                let (depth, raw) = fyler_core::grammar::split_indent(rest);
                let (name, is_dir) = fyler_core::grammar::split_dir_suffix(raw);
                (depth == 0 && !is_dir).then_some((std::ffi::OsStr::new(name), row))
            })
            .collect();
        self.selection(|name| by_name.get(name).copied(), warnings)
    }

    fn selection(
        &self,
        mut find: impl FnMut(&std::ffi::OsStr) -> Option<usize>,
        warnings: &mut Vec<String>,
    ) -> Option<EditorCommand> {
        let mut wanted = Vec::new();
        let mut lines = Vec::new();
        for file in &self.files {
            if let Some(name) = file.to_str()
                && let Some(line) = find(file)
            {
                lines.push(line);
                wanted.push((line, name.to_owned()));
            } else {
                warnings.push(format!("Not visible: {}", self.root.join(file).display()));
            }
        }
        let first = *lines.first()?;
        lines.sort_unstable();
        lines.dedup();
        if lines.len() == 1 {
            return Some(EditorCommand::SetCursorLine(first));
        }
        if lines.windows(2).all(|pair| pair[1] - pair[0] == 1) {
            return Some(EditorCommand::SelectLines {
                anchor: lines[0],
                head: *lines.last()?,
            });
        }
        Some(EditorCommand::SelectFiles(wanted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_requests_are_grouped_in_argument_order_without_splits_or_unrequested_fallbacks() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a 日本語");
        let b = temp.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        for path in [b.join("two"), b.join("one")] {
            std::fs::write(path, b"").unwrap();
        }
        let paths = [
            b.join("two"),
            a.clone(),
            b.join("missing"),
            b.clone(),
            b.join("one"),
            b.join("two"),
        ];
        let req = Request::resolve(paths.map(PathBuf::into_os_string), 4).unwrap();
        assert_eq!(req.locations.len(), 2);
        assert_eq!(req.warnings.len(), 1);
        assert_eq!(req.locations[0].root, b);
        assert_eq!(req.locations[1].root, a);
        assert_eq!(req.locations[0].files, ["two", "one"]);
        assert!(matches!(req.layout(), Some(PaneLayout::Tabs(_))));
        assert!(Request::resolve([b.join("missing").into_os_string()], 4).is_err());
        let req = Request::resolve([], 4).unwrap();
        assert!(req.layout().is_none());
    }
    #[test]
    fn explorer_failover_requires_proof_that_no_request_started() {
        assert!(Handoff::Unsent.can_reveal(true));
        assert!(!Handoff::Unsent.can_reveal(false));
        assert!(!Handoff::Started.can_reveal(true));
        assert!(!Handoff::Started.can_reveal(false));
    }
    #[test]
    fn visual_selection_never_includes_an_unrequested_neighbor() {
        let loc = Location {
            root: PathBuf::from("test"),
            files: vec!["B".into(), "A".into()],
            reveal_hidden: false,
        };
        let mut warnings = Vec::new();
        assert!(matches!(
            loc.selection(|n| Some(if n == "B" { 3 } else { 2 }), &mut warnings),
            Some(EditorCommand::SelectLines { anchor: 2, head: 3 })
        ));
        assert!(warnings.is_empty());
        assert!(matches!(
            loc.selection(|n| Some(if n == "B" { 3 } else { 1 }), &mut warnings),
            Some(EditorCommand::SelectFiles(rows)) if rows == [(3,"B".into()),(1,"A".into())]
        ));
        assert!(warnings.is_empty());
        assert!(matches!(
            loc.selection(|n| (n == "A").then_some(1), &mut warnings),
            Some(EditorCommand::SetCursorLine(1))
        ));
        assert_eq!(warnings.len(), 1);
    }
}
