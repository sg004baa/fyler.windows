//! Parsing and matching run on the search lanes, never in the paint callback.
//! Attribute filters use immutable metadata captured by the catalog.
use super::*;
use crate::save_flow::filter::Query as Attributes;
use anyhow::{Result, bail, ensure};
use regex::{Regex, RegexBuilder};
use std::time::SystemTime;

enum Mode {
    Fuzzy(Pattern),
    Explicit(Regex),
}
/// Restrict the current catalog. These strings never become filesystem
/// arguments; a scope cannot cause another root to be scanned.
struct DirectoryScope {
    prefix: String,
    recursive: bool,
}
impl DirectoryScope {
    fn parse(text: &str, recursive: bool) -> Result<(Self, &str)> {
        let (raw, next) = if let Some(quoted) = text.strip_prefix('"') {
            let (raw, tail) = quoted
                .split_once('"')
                .ok_or_else(|| anyhow::anyhow!("Close the directory quote"))?;
            ensure!(
                tail.is_empty() || tail.starts_with(char::is_whitespace),
                "Separate the directory and query"
            );
            (raw, tail)
        } else {
            text.split_once(char::is_whitespace).unwrap_or((text, ""))
        };
        let mut prefix = raw.replace('\\', "/");
        if prefix == "." {
            prefix.clear();
        } else {
            ensure!(
                !prefix.contains([':', '"'])
                    && prefix
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | "..")),
                "Use a root-relative folder or ."
            );
            prefix.push('/');
        }
        Ok((Self { prefix, recursive }, next.trim_start()))
    }
    fn includes(&self, relative: &str) -> bool {
        relative
            .strip_prefix(&self.prefix)
            .is_some_and(|tail| !tail.is_empty() && (self.recursive || !tail.contains('/')))
    }
}

pub(super) struct Query {
    scope: Option<DirectoryScope>,
    pub path: bool,
    attrs: Option<Attributes>,
    mode: Mode,
    parsed_at: SystemTime,
}
impl Query {
    pub fn parse(input: &str) -> Result<Self> {
        ensure!(input.len() <= 2048, "Query exceeds 2048 bytes");
        let mut rest = input.trim_start();
        let mut path = false;
        let mut scope = None;
        let mut fields = Vec::new();
        let mut words = Vec::new();
        let mut explicit = None;
        while !rest.is_empty() {
            if let Some((mode @ ("in" | "under"), text)) = rest.split_once(':') {
                ensure!(scope.is_none(), "Specify just one directory scope");
                let (directory, next) = DirectoryScope::parse(text, mode == "under")?;
                scope = Some(directory);
                rest = next;
                continue;
            }
            if let Some(next) = rest.strip_prefix("path:") {
                ensure!(!path, "Specify path: once");
                path = true;
                rest = next.trim_start();
                continue;
            }
            if let Some((mode, raw)) = rest.split_once(':')
                && matches!(mode, "exact" | "contains" | "glob" | "re")
            {
                ensure!(
                    words.is_empty(),
                    "Place attributes before the matching mode"
                );
                ensure!(!raw.is_empty(), "Enter a pattern after {mode}:");
                let case = smart_case(raw);
                let expression = match mode {
                    "exact" => format!(r"\A{}\z", regex::escape(raw)),
                    "contains" => regex::escape(raw),
                    "glob" => format!(
                        r"\A{}\z",
                        regex::escape(raw).replace(r"\*", ".*").replace(r"\?", ".")
                    ),
                    _ => raw.to_owned(),
                };
                let pattern = RegexBuilder::new(&expression)
                    .case_insensitive(case == CaseMatching::Ignore)
                    .size_limit(1 << 20)
                    .dfa_size_limit(1 << 20)
                    .nest_limit(32)
                    .build()
                    .map_err(|_| anyhow::anyhow!("Invalid or overly complex search pattern"))?;
                explicit = Some(Mode::Explicit(pattern));
                break;
            }
            let (word, next) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            match word.split_once(':') {
                Some((
                    "age" | "modified" | "created" | "accessed" | "hidden" | "system" | "readonly"
                    | "size" | "ext" | "kind" | "type" | "cloud",
                    _,
                )) => fields.push(word),
                Some(_) => bail!("Unknown search field"),
                None => words.push(word),
            }
            rest = next.trim_start();
        }
        let attrs = (!fields.is_empty())
            .then(|| Attributes::parse(&fields.join(" ")))
            .transpose()?;
        let mode = explicit.unwrap_or_else(|| {
            let words = words.join(" ");
            // A slash in the fuzzy pattern opts into the relative path.
            // Do not reinterpret regex/glob/exact modes or directory fields.
            let mut chars = words.chars().peekable();
            let mut normalized = String::with_capacity(words.len());
            while let Some(ch) = chars.next() {
                // Preserve Nucleo's escaped whitespace and atom operators.
                // Other backslashes act as Windows directory separators.
                // Forward slash remains unambiguous before a special name.
                let escape = matches!(chars.peek(), Some(' ' | '!' | '^' | '\'' | '$'));
                let separator = ch == '/' || (ch == '\\' && !escape);
                path |= separator;
                normalized.push(if separator { '/' } else { ch });
            }
            Mode::Fuzzy(Pattern::parse(
                &normalized,
                smart_case(&normalized),
                Normalization::Smart,
            ))
        });
        Ok(Self {
            scope,
            path,
            attrs,
            mode,
            parsed_at: SystemTime::now(),
        })
    }

    pub fn empty(&self) -> bool {
        matches!(&self.mode,Mode::Fuzzy(pattern) if pattern.atoms.is_empty())
    }

    pub fn eligible(&self, candidate: &SearchCandidate) -> bool {
        self.scope
            .as_ref()
            .is_none_or(|scope| scope.includes(&candidate.display))
            && self.attrs.as_ref().is_none_or(|attrs| {
                attrs.matches_name(basename(&candidate.display), candidate.kind)
                    && attrs.matches_metadata(
                        candidate.kind,
                        candidate.meta.as_ref(),
                        self.parsed_at,
                    )
            })
    }
    pub fn is_fuzzy(&self) -> bool {
        matches!(&self.mode, Mode::Fuzzy(_))
    }

    pub fn score(
        &self,
        candidate: &SearchCandidate,
        text: nucleo_matcher::Utf32Str<'_>,
        matcher: &mut Matcher,
    ) -> Option<u32> {
        match &self.mode {
            Mode::Fuzzy(pattern) => pattern.score(text, matcher),
            Mode::Explicit(pattern) => {
                let name = if self.path {
                    &candidate.display
                } else {
                    basename(&candidate.display)
                };
                pattern.is_match(name).then_some(1)
            }
        }
    }

    pub fn check(
        &self,
        root: &Path,
        relative: &str,
        kind: EntryKind,
        hidden: bool,
    ) -> Option<FileIdentity> {
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !scope.includes(relative))
        {
            return None;
        }
        let (identity, metadata) =
            fyler_fsops::catalog::current_candidate(root, relative, kind, hidden)?;
        self.attrs
            .as_ref()
            .is_none_or(|attrs| {
                attrs.matches_name(basename(relative), kind)
                    && attrs.matches_metadata(kind, Some(&metadata), SystemTime::now())
            })
            .then_some(identity)
    }
}
fn basename(relative: &str) -> &str {
    relative.rsplit('/').next().unwrap_or(relative)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_fallback_to_broader_search_after_input_errors() {
        for q in [
            "in:",
            "in:/tmp",
            "in:../other",
            "under:C:/temp",
            "under:a//b",
            "in:. under:foo",
            "under:\"unterminated",
            "in:\"dir\"tail",
            "in:\"\"",
            "unknown:foo",
            "size:",
            "kind:video",
            "re:[",
            "glob:",
            "contains:",
            "path:path:item",
            "query exact:test",
            "re:(a{1000}){1000}",
        ] {
            assert!(Query::parse(q).is_err(), "{q}");
        }
    }

    #[test]
    fn metadata_search_does_not_override_hidden_policy() {
        let root = tempfile::tempdir().unwrap();
        let name = ".control.txt";
        std::fs::write(root.path().join(name), "data").unwrap();
        let q = Query::parse("hidden:true readonly:false exact:.control.txt").unwrap();
        assert!(q.check(root.path(), name, EntryKind::File, false).is_none());
        assert!(q.check(root.path(), name, EntryKind::File, true).is_some());
        assert!(
            Query::parse("hidden:false")
                .unwrap()
                .check(root.path(), name, EntryKind::File, true)
                .is_none()
        );
    }

    #[test]
    fn size_is_verified_on_every_check_even_if_identity_survives() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("same.txt");
        std::fs::write(&file, b"abc").unwrap();
        let outside = Query::parse("under:subfolder").unwrap();
        assert_eq!(
            outside.check(dir.path(), "same.txt", EntryKind::File, false),
            None
        );
        let q = Query::parse("in:. ext:txt size:>=3B kind:file age:<1d same").unwrap();
        let check = || q.check(dir.path(), "same.txt", EntryKind::File, false);
        let first = check().unwrap();
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            fyler_fsops::catalog::current_candidate_identity(
                dir.path(),
                "same.txt",
                EntryKind::File,
                false
            ),
            Some(first)
        );
        assert_eq!(check(), None);
    }
}
