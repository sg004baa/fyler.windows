use super::*;
use nucleo_matcher::chars::graphemes;
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
#[cfg(test)]
use std::cmp::Reverse;
use unicode_segmentation::UnicodeSegmentation;

pub(super) enum NameQuery {
    Fuzzy {
        pattern: Pattern,
        folded: Option<Pattern>,
        literal: Option<String>,
    },
    Exact {
        text: String,
        folded: String,
        case: CaseMatching,
    },
    Contains {
        text: String,
        folded: String,
        case: CaseMatching,
    },
    Regex(regex::Regex),
    Glob(regex::Regex),
}

pub(super) fn plain_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Build a conservative ASCII LIKE prefilter for fuzzy path matching.
/// Characters that may be consumed by an absolute root are never required.
pub(super) fn fuzzy_sql_filter<'a>(
    text: &str,
    roots: impl Iterator<Item = &'a Path>,
) -> Option<String> {
    if text.len() < 3
        || !text.is_ascii()
        || text.bytes().any(|b| {
            b.is_ascii_whitespace()
                || matches!(
                    b,
                    b'%' | b'_' | b'!' | b'^' | b'\'' | b'$' | b'|' | b'*' | b'?'
                )
        })
    {
        return None;
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && matches!(chars.peek(), Some(' ' | '!' | '^' | '\'' | '$')) {
            return None;
        }
        normalized.push(if ch == '\\' { '/' } else { ch });
    }
    let mut offset = 0;
    for root in roots {
        let root = root.to_str().filter(|root| root.is_ascii())?;
        let mut needle = normalized.bytes().peekable();
        for byte in root.bytes().chain(std::iter::once(b'/')) {
            let byte = if byte == b'\\' { b'/' } else { byte };
            needle.next_if(|candidate| candidate.eq_ignore_ascii_case(&byte));
        }
        offset = offset.max(normalized.len() - needle.len());
    }
    let text = &normalized[offset..];
    (text.len() >= 3).then(|| {
        let mut pattern = String::with_capacity(text.len() * 2 + 1);
        pattern.push('%');
        for byte in text.bytes() {
            pattern.push((byte as char).to_ascii_lowercase());
            pattern.push('%');
        }
        pattern
    })
}

fn fuzzy_fold_char(ch: char) -> impl Iterator<Item = char> {
    std::iter::once(ch)
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
}

fn fuzzy_fold(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(fuzzy_fold_char)
}

fn match_text<'a>(text: &'a str, wide: &'a mut Vec<char>) -> Utf32Str<'a> {
    if text.is_ascii() {
        return Utf32Str::Ascii(text.as_bytes());
    }
    wide.clear();
    wide.extend(graphemes(text));
    Utf32Str::Unicode(wide)
}

impl NameQuery {
    pub(super) fn parse(text: &str) -> Result<Self> {
        ensure!(
            !["exact:", "contains:", "re:", "glob:"].contains(&text),
            "Enter a search pattern"
        );
        let case = crate::picker::smart_case(text);
        let query = if let Some(exact) = text.strip_prefix("exact:") {
            Self::Exact {
                folded: exact.to_lowercase(),
                text: exact.to_owned(),
                case,
            }
        } else if let Some(p) = text.strip_prefix("contains:") {
            Self::Contains {
                folded: p.to_lowercase(),
                text: p.to_owned(),
                case,
            }
        } else if let Some(p) = text.strip_prefix("re:") {
            Self::Regex(
                regex::RegexBuilder::new(p)
                    .size_limit(256 * 1024)
                    .case_insensitive(case == CaseMatching::Ignore)
                    .build()?,
            )
        } else if let Some(p) = text.strip_prefix("glob:") {
            let mut pattern = String::from("^");
            for c in p.chars() {
                match c {
                    '*' => pattern.push_str(".*"),
                    '?' => pattern.push('.'),
                    _ => pattern.push_str(&regex::escape(&c.to_string())),
                }
            }
            pattern.push('$');
            Self::Glob(
                regex::RegexBuilder::new(&pattern)
                    .size_limit(256 * 1024)
                    .case_insensitive(case == CaseMatching::Ignore)
                    .build()?,
            )
        } else {
            let mut chars = text.chars().peekable();
            let mut normalized = String::with_capacity(text.len());
            while let Some(ch) = chars.next() {
                let separator = ch == '/'
                    || (ch == '\\' && !matches!(chars.peek(), Some(' ' | '!' | '^' | '\'' | '$')));
                normalized.push(if separator { '/' } else { ch });
            }
            let folded =
                case == CaseMatching::Ignore && !normalized.contains(['!', '^', '\'', '$']);
            Self::Fuzzy {
                pattern: Pattern::parse(&normalized, case, Normalization::Smart),
                folded: folded.then(|| {
                    Pattern::parse(
                        &fuzzy_fold(&normalized).collect::<String>(),
                        case,
                        Normalization::Smart,
                    )
                }),
                literal: plain_name(&normalized).then(|| normalized.to_ascii_lowercase()),
            }
        };
        Ok(query)
    }

    #[cfg(test)]
    pub(super) fn matches(&self, candidate: &str) -> bool {
        self.score(
            candidate,
            &mut Matcher::new(Config::DEFAULT.match_paths()),
            &mut Vec::new(),
            &mut String::new(),
        )
        .is_some()
    }

    fn score(
        &self,
        candidate: &str,
        matcher: &mut Matcher,
        wide: &mut Vec<char>,
        folded_text: &mut String,
    ) -> Option<u32> {
        match self {
            Self::Regex(re) | Self::Glob(re) => re.is_match(candidate).then_some(1),
            Self::Exact { text, folded, case } => {
                if *case == CaseMatching::Respect {
                    (candidate == text).then_some(1)
                } else {
                    folded_text.clear();
                    folded_text.extend(candidate.chars().flat_map(char::to_lowercase));
                    (folded_text == folded).then_some(1)
                }
            }
            Self::Contains { text, folded, case } => {
                if *case == CaseMatching::Respect {
                    candidate.contains(text).then_some(1)
                } else {
                    folded_text.clear();
                    folded_text.extend(candidate.chars().flat_map(char::to_lowercase));
                    folded_text.contains(folded).then_some(1)
                }
            }
            Self::Fuzzy {
                pattern,
                folded,
                literal,
                ..
            } => {
                let score = pattern
                    .score(match_text(candidate, wide), matcher)
                    .or_else(|| {
                        if candidate.is_ascii() {
                            return None;
                        }
                        let pattern = folded.as_ref()?;
                        folded_text.clear();
                        folded_text.extend(fuzzy_fold(candidate));
                        pattern.score(match_text(folded_text, wide), matcher)
                    })?;
                let contiguous = literal.as_ref().is_some_and(|literal| {
                    candidate
                        .as_bytes()
                        .windows(literal.len())
                        .any(|window| window.eq_ignore_ascii_case(literal.as_bytes()))
                });
                Some(score.saturating_add(if contiguous { 1 << 24 } else { 0 }))
            }
        }
    }
}

#[cfg(test)]
pub(super) type Rank = (Reverse<u32>, PathBuf, String);

pub(super) struct Ranker {
    matcher: Matcher,
    wide: Vec<char>,
    folded: String,
    full: String,
    root: PathBuf,
    normalized_root: String,
}

impl Ranker {
    pub(super) fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            wide: Vec::new(),
            folded: String::new(),
            full: String::new(),
            root: PathBuf::new(),
            normalized_root: String::new(),
        }
    }

    pub(super) fn score(
        &mut self,
        parsed: &Query,
        root: &IndexRoot,
        relative: &str,
    ) -> Option<u32> {
        if matches!(parsed.matcher, NameQuery::Fuzzy { .. }) {
            self.full_path(root, relative);
            return parsed.matcher.score(
                &self.full,
                &mut self.matcher,
                &mut self.wide,
                &mut self.folded,
            );
        }
        let candidate = if parsed.path {
            relative
        } else {
            relative.rsplit('/').next().unwrap_or(relative)
        };
        parsed.matcher.score(
            candidate,
            &mut self.matcher,
            &mut self.wide,
            &mut self.folded,
        )
    }

    fn full_path(&mut self, root: &IndexRoot, relative: &str) {
        if self.root != root.path {
            self.root.clone_from(&root.path);
            self.normalized_root = root.path.to_string_lossy().replace('\\', "/");
        }
        self.full.clear();
        self.full
            .push_str(self.normalized_root.trim_end_matches('/'));
        self.full.push('/');
        self.full.push_str(relative);
    }

    #[cfg(test)]
    pub(super) fn rank(
        &mut self,
        parsed: &Query,
        root: &IndexRoot,
        relative: &str,
    ) -> Option<Rank> {
        self.score(parsed, root, relative)
            .map(|score| (Reverse(score), root.path.clone(), relative.to_owned()))
    }
}

fn case_insensitive_ranges(haystack: &str, needle: &str, all: bool) -> Vec<std::ops::Range<usize>> {
    let folded_needle = needle.to_lowercase();
    if folded_needle.is_empty() {
        return Vec::new();
    }
    let mut folded = String::with_capacity(haystack.len());
    let mut source = Vec::with_capacity(haystack.len());
    for (start, ch) in haystack.char_indices() {
        let end = start + ch.len_utf8();
        for lower in ch.to_lowercase() {
            let mut buf = [0; 4];
            let lower = lower.encode_utf8(&mut buf);
            folded.push_str(lower);
            source.extend(std::iter::repeat_n(start..end, lower.len()));
        }
    }
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(relative) = folded[from..].find(&folded_needle) {
        let start = from + relative;
        let end = start + folded_needle.len();
        if let (Some(first), Some(last)) = (source.get(start), source.get(end - 1)) {
            ranges.push(first.start..last.end);
        }
        if !all {
            break;
        }
        from = end;
    }
    ranges
}
pub(crate) fn highlight_ranges(text: &str, path: &Path) -> Vec<std::ops::Range<usize>> {
    let Ok(query) = Query::parse(text) else {
        return Vec::new();
    };
    let candidate = path.to_string_lossy().replace('\\', "/");
    let mut ranges = Vec::new();
    match &query.matcher {
        NameQuery::Fuzzy {
            pattern, folded, ..
        } => {
            let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
            let mut wide = Vec::new();
            let mut indices = Vec::new();
            let mut folded_text = String::new();
            let mut index_map = Vec::new();
            if pattern
                .indices(
                    match_text(&candidate, &mut wide),
                    &mut matcher,
                    &mut indices,
                )
                .is_none()
            {
                indices.clear();
                let Some(folded) = folded else {
                    return ranges;
                };
                for (byte, grapheme) in candidate.grapheme_indices(true) {
                    let end = byte + grapheme.len();
                    let first = grapheme.chars().next().expect("graphemes are non-empty");
                    let lower = fuzzy_fold_char(first).collect::<String>();
                    folded_text.push_str(&lower);
                    index_map.extend(graphemes(&lower).map(|_| byte..end));
                }
                if folded
                    .indices(
                        match_text(&folded_text, &mut wide),
                        &mut matcher,
                        &mut indices,
                    )
                    .is_none()
                {
                    indices.clear();
                    return ranges;
                }
                indices.sort_unstable();
                indices.dedup();
                for index in indices {
                    if let Some(range) = index_map.get(index as usize) {
                        ranges.push(range.clone());
                    }
                }
            } else {
                indices.sort_unstable();
                indices.dedup();
                let offsets = candidate
                    .grapheme_indices(true)
                    .map(|(byte, grapheme)| byte..byte + grapheme.len())
                    .collect::<Vec<_>>();
                for index in indices {
                    if let Some(range) = offsets.get(index as usize) {
                        ranges.push(range.clone());
                    }
                }
            }
        }
        NameQuery::Exact { text, case, .. } => {
            let offset = candidate.rfind('/').map_or(0, |index| index + 1);
            let filename = &candidate[offset..];
            if *case == CaseMatching::Respect {
                if let Some(start) = filename.find(text) {
                    ranges.push(offset + start..offset + start + text.len());
                }
            } else {
                ranges.extend(
                    case_insensitive_ranges(filename, text, false)
                        .into_iter()
                        .map(|range| offset + range.start..offset + range.end),
                );
            }
        }
        NameQuery::Contains { text, case, .. } => {
            let offset = candidate.rfind('/').map_or(0, |index| index + 1);
            let filename = &candidate[offset..];
            if *case == CaseMatching::Respect {
                ranges.extend(
                    filename
                        .match_indices(text)
                        .map(|(start, matched)| offset + start..offset + start + matched.len()),
                );
            } else {
                ranges.extend(
                    case_insensitive_ranges(filename, text, true)
                        .into_iter()
                        .map(|range| offset + range.start..offset + range.end),
                );
            }
        }
        NameQuery::Regex(regex) | NameQuery::Glob(regex) => {
            let offset = candidate.rfind('/').map_or(0, |index| index + 1);
            ranges.extend(
                regex
                    .find_iter(&candidate[offset..])
                    .map(|matched| offset + matched.start()..offset + matched.end()),
            );
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(path: &str) -> IndexRoot {
        IndexRoot {
            path: PathBuf::from(path),
            identity: fyler_core::undo::FileIdentity { volume: 0, file: 0 },
            volume: None,
        }
    }

    #[test]
    fn fuzzy_matches_and_ranks_the_full_root_and_relative_path() {
        let query = Query::parse("src/main").unwrap();
        let mut ranker = Ranker::new();
        assert!(
            ranker
                .score(&query, &root("C:/work/project"), "src/main.rs")
                .is_some()
        );
        assert!(
            ranker
                .score(&query, &root("C:/work/project"), "src/mains.rs")
                .is_some()
        );
        assert!(
            ranker
                .score(&query, &root("C:/work/project"), "bin/other.rs")
                .is_none()
        );
        let drive = Query::parse("c:/work/proj").unwrap();
        assert!(
            ranker
                .score(&drive, &root("C:/work/project"), "src/main.rs")
                .is_some()
        );
    }

    #[test]
    fn smart_case_and_extended_fuzzy_syntax_are_preserved() {
        assert!(NameQuery::parse("ReadMe").unwrap().matches("ReadMe.txt"));
        assert!(!NameQuery::parse("ReadMe").unwrap().matches("readme.txt"));
        assert!(NameQuery::parse("^read").unwrap().matches("readme"));
        assert!(NameQuery::parse("'me").unwrap().matches("readme"));
        assert!(NameQuery::parse("^read !foo").unwrap().matches("readme"));
        assert!(!NameQuery::parse("^read !foo").unwrap().matches("readfoo"));
        assert!(!NameQuery::parse("foo$bar").unwrap().matches("foobar"));
        assert!(NameQuery::parse("a.b").unwrap().matches("a.b"));
        assert!(!NameQuery::parse("a.b").unwrap().matches("axb"));
    }

    #[test]
    fn fuzzy_sql_filter_deducts_any_absolute_root_and_rejects_unsafe_text() {
        let roots = [Path::new("C:/work"), Path::new("D:/other")];
        assert_eq!(
            fuzzy_sql_filter("c:/work/foo", roots.iter().copied()),
            Some("%f%o%o%".to_owned())
        );
        assert_eq!(
            fuzzy_sql_filter("abc", [Path::new("C:/work")].iter().copied()),
            Some("%a%b%c%".to_owned())
        );
        assert_eq!(fuzzy_sql_filter("éclair", roots.iter().copied()), None);
        assert_eq!(fuzzy_sql_filter("^foo", roots.iter().copied()), None);
    }

    #[test]
    fn literal_highlights_stay_on_filename() {
        let path = Path::new("/foo/other.txt");
        let normalized = "/foo/other.txt";
        for query in ["exact:other", "contains:other", "glob:other*"] {
            let ranges = highlight_ranges(query, path);
            assert!(!ranges.is_empty());
            assert!(ranges.iter().all(|range| range.start >= "/foo/".len()));
            assert!(ranges.iter().all(|range| range.end <= normalized.len()));
        }
    }

    #[test]
    fn highlight_ranges_are_utf8_offsets_and_include_parent_and_drive() {
        let path = Path::new("C:\\work\\Σigma\\file.rs");
        let ranges = highlight_ranges("σig file", path);
        let normalized = "C:/work/Σigma/file.rs";
        assert!(ranges.iter().any(|range| &normalized[range.clone()] == "Σ"));
        assert!(ranges.iter().any(|range| &normalized[range.clone()] == "f"));
        assert!(
            highlight_ranges("C:/work", path)
                .iter()
                .any(|range| &normalized[range.clone()] == "C")
        );
    }

    #[test]
    fn fuzzy_highlight_offset_counts_graphemes_not_codepoints() {
        let path = Path::new("a\u{301}b");
        assert_eq!(highlight_ranges("b", path), vec![3..4]);
    }
}
