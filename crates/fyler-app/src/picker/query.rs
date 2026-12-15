//! Parsing and matching run on the search lanes, never in the paint callback.
//! Only names and kinds can be cheaply excluded using the catalog. Size,
//! cloud and timestamp checks use metadata from the live identity probe.
use super::*;
use crate::save_flow::filter::Query as Attributes;
use anyhow::{Result, bail, ensure};
use regex::{Regex, RegexBuilder};
use std::time::SystemTime;

enum Mode {
    Fuzzy(Pattern),
    Explicit(Regex),
}
pub(super) struct Query {
    pub path: bool,
    attrs: Attributes,
    mode: Mode,
}
impl Query {
    pub fn parse(input: &str) -> Result<Self> {
        ensure!(input.len() <= 2048, "Query exceeds 2048 bytes");
        let mut rest = input.trim_start();
        let mut path = false;
        let mut fields = Vec::new();
        let mut words = Vec::new();
        let mut explicit = None;
        while !rest.is_empty() {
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
                    .case_insensitive(true)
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
                Some(("age" | "size" | "ext" | "kind" | "type" | "cloud", _)) => fields.push(word),
                Some(_) => bail!("Unknown search field"),
                None => words.push(word),
            }
            rest = next.trim_start();
        }
        let attrs = Attributes::parse(&fields.join(" "))?;
        let mode = explicit.unwrap_or_else(|| {
            Mode::Fuzzy(Pattern::parse(
                &words.join(" "),
                CaseMatching::Ignore,
                Normalization::Smart,
            ))
        });
        Ok(Self { path, attrs, mode })
    }

    pub fn empty(&self) -> bool {
        matches!(&self.mode,Mode::Fuzzy(pattern) if pattern.atoms.is_empty())
    }

    pub fn eligible(&self, candidate: &SearchCandidate) -> bool {
        self.attrs
            .matches_name(basename(&candidate.display), candidate.kind)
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
        let (identity, metadata) =
            fyler_fsops::catalog::current_candidate(root, relative, kind, hidden)?;
        (self.attrs.matches_name(basename(relative), kind)
            && self
                .attrs
                .matches_metadata(kind, Some(&metadata), SystemTime::now()))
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
    fn size_is_verified_on_every_check_even_if_identity_survives() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("same.txt");
        std::fs::write(&file, b"abc").unwrap();
        let q = Query::parse("ext:txt size:>=3B kind:file age:<1d same").unwrap();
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
