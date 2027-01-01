//! User scopes only intersect admitted roots. This parser never enrolls or opens a path.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use fyler_fsops::index_io::{explicit_path, within_path};

use super::ranking::NameQuery;
use crate::save_flow::filter::Query as Attributes;

pub(super) struct Query {
    pub(super) path: bool,
    pub(super) matcher: NameQuery,
    pub(super) attributes: Attributes,
    pub(super) has_attributes: bool,
    pub(super) attribute_source: String,
    pub(super) name_source: String,
    scope: Scope,
}

enum Scope {
    Pc,
    Registered,
    Descendants(PathBuf),
    Children(PathBuf),
}

fn token(text: &str) -> Result<(&str, &str)> {
    if let Some(text) = text.strip_prefix('"') {
        let (value, tail) = text.split_once('"').context("Close the scope quote")?;
        ensure!(
            tail.is_empty() || tail.starts_with(char::is_whitespace),
            "Separate scope and query"
        );
        Ok((value, tail.trim_start()))
    } else {
        let (value, tail) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        Ok((value, tail.trim_start()))
    }
}

impl Query {
    pub(super) fn parse(text: &str) -> Result<Self> {
        ensure!(text.len() <= 1200, "Search query is too long");
        let mut text = text.trim();
        let mut scope = None;
        let mut path = false;
        let mut fields = Vec::new();
        while let Some((kind, value)) = text.split_once(':') {
            match kind {
                "path" => {
                    ensure!(!path, "Specify path: once");
                    path = true;
                    text = value.trim_start();
                }
                "scope" | "drive" | "in" | "under" => {
                    ensure!(scope.is_none(), "Specify one index scope");
                    let (value, tail) = token(value)?;
                    scope = Some(match kind {
                        "scope" => match value {
                            "pc" => Scope::Pc,
                            "registered" => Scope::Registered,
                            _ => bail!("Use scope:pc or scope:registered"),
                        },
                        "drive" => {
                            let letter = value.strip_suffix(':').unwrap_or(value);
                            ensure!(
                                letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic(),
                                "Use a single drive letter"
                            );
                            Scope::Descendants(PathBuf::from(format!(
                                "{}:\\",
                                letter.to_ascii_uppercase()
                            )))
                        }
                        _ => {
                            let normalized = value.replace('/', "\\");
                            let path = explicit_path(&normalized)
                                .context("Use a literal absolute folder")?;
                            if kind == "in" {
                                Scope::Children(path)
                            } else {
                                Scope::Descendants(path)
                            }
                        }
                    });
                    text = tail;
                }
                "exact" | "contains" | "glob" | "re" => break,
                "ext" | "kind" | "type" | "size" | "age" | "modified" | "created" | "accessed"
                | "hidden" | "system" | "readonly" | "cloud" => {
                    let (field, tail) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
                    fields.push(field);
                    text = tail.trim_start();
                }
                _ if kind.len() == 1
                    && kind.as_bytes()[0].is_ascii_alphabetic()
                    && (value.is_empty() || value.starts_with(['/', '\\'])) =>
                {
                    break;
                }
                _ if kind.chars().any(char::is_whitespace) => {
                    bail!("Put scope and attributes before the name pattern")
                }
                _ => bail!("Unknown index query field"),
            }
        }
        let has_attributes = !fields.is_empty();
        let attribute_source = fields.join(" ");
        let attributes = Attributes::parse(&attribute_source)?;
        let name_source = text.trim().to_owned();
        let matcher = NameQuery::parse(&name_source)?;
        Ok(Self {
            path,
            matcher,
            attributes,
            has_attributes,
            attribute_source,
            name_source,
            scope: scope.unwrap_or(Scope::Pc),
        })
    }

    pub(super) fn includes_root(&self, root: &Path, registered: bool) -> bool {
        match &self.scope {
            Scope::Pc => true,
            Scope::Registered => registered,
            Scope::Descendants(path) => within_path(path, root) || within_path(root, path),
            Scope::Children(path) => within_path(path, root),
        }
    }

    pub(super) fn includes(&self, path: &Path) -> bool {
        match &self.scope {
            Scope::Pc | Scope::Registered => true,
            Scope::Descendants(prefix) => {
                within_path(path, prefix) && path.components().count() > prefix.components().count()
            }
            Scope::Children(prefix) => path
                .parent()
                .is_some_and(|parent| within_path(parent, prefix) && within_path(prefix, parent)),
        }
    }
    /// Return the path scope and whether it includes all descendants.
    pub(super) fn folder(&self) -> Option<(&Path, bool)> {
        match &self.scope {
            Scope::Descendants(path) => Some((path, true)),
            Scope::Children(path) => Some((path, false)),
            Scope::Pc | Scope::Registered => None,
        }
    }
}

/// Only explicitly used or submitted valid queries enter the bounded in-memory MRU.
/// It stores syntax (scope + mode included), not candidate names, counts or leases.
#[derive(Default)]
pub(crate) struct History {
    rows: VecDeque<String>,
    cursor: Option<usize>,
    draft: String,
}
impl History {
    pub(crate) fn remember(&mut self, query: &str) {
        let query = query.trim();
        if !query.is_empty() && Query::parse(query).is_ok() {
            self.rows.retain(|q| q != query);
            self.rows.push_front(query.to_owned());
            self.rows.truncate(20);
        }
        self.reset();
    }
    pub(crate) fn reset(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }
    pub(crate) fn recall(&mut self, query: &str, older: bool) -> Option<String> {
        if older {
            let next = self.cursor.map_or(0, |i| i + 1);
            let entry = self.rows.get(next)?.clone();
            if self.cursor.is_none() {
                self.draft = query.to_owned();
            }
            self.cursor = Some(next);
            Some(entry)
        } else {
            let index = self.cursor?;
            self.cursor = index.checked_sub(1);
            Some(
                self.cursor
                    .map_or_else(|| std::mem::take(&mut self.draft), |i| self.rows[i].clone()),
            )
        }
    }
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_or_broadening_syntax() {
        for query in [
            "scope:any",
            "drive:\\\\server",
            "in:relative",
            "under:C:\\..",
            "scope:registered drive:C",
            "path:path:foo",
            "glob:",
            "exact:",
            "contains:",
            "re:[",
            "in:\"C:\\with spaces",
            "in:\"C:\\with spaces\"tail",
            "foo ext:pdf",
        ] {
            assert!(Query::parse(query).is_err(), "{query}");
        }
        for query in [
            "drive:c: ext:pdf,jpg size:>1KB",
            "scope:registered path:contains:場所",
            "in:\"C:\\with spaces\" exact:名前.txt",
            "under:\\\\server\\share\\folder re:^報告",
            "scope:pc glob:*.png",
        ] {
            assert!(Query::parse(query).is_ok(), "{query}");
        }
    }
    #[test]
    fn folder_scope_exposes_recursive_and_direct_folder_modes() {
        assert_eq!(
            Query::parse("under:C:\\work name").unwrap().folder(),
            Some((Path::new("C:\\work"), true))
        );
        assert_eq!(
            Query::parse("in:C:\\work name").unwrap().folder(),
            Some((Path::new("C:\\work"), false))
        );
        assert_eq!(
            Query::parse("drive:D name").unwrap().folder(),
            Some((Path::new("D:\\"), true))
        );
        assert_eq!(Query::parse("scope:pc name").unwrap().folder(), None);
        let slash_scope = Query::parse("under:\"C:/with spaces\" name").unwrap();
        assert_eq!(
            slash_scope.folder(),
            Some((Path::new("C:\\with spaces"), true))
        );
        assert!(!Query::parse("name").unwrap().has_attributes);
        assert!(Query::parse("ext:txt name").unwrap().has_attributes);
    }
    #[test]
    fn mru_restores_draft_but_retains_no_invalid_query() {
        let mut history = History::default();
        history.remember("scope:registered glob:*.pdf");
        history.remember("drive:D exact:報告");
        history.remember("glob:");
        assert_eq!(
            history.recall("draft", true).as_deref(),
            Some("drive:D exact:報告")
        );
        assert_eq!(
            history.recall("", true).as_deref(),
            Some("scope:registered glob:*.pdf")
        );
        assert_eq!(
            history.recall("", false).as_deref(),
            Some("drive:D exact:報告")
        );
        assert_eq!(history.recall("", false).as_deref(), Some("draft"));
        history.clear();
        assert_eq!(history.recall("", true), None);
    }
}
