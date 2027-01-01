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
            Self::Fuzzy { pattern, folded } => pattern
                .score(match_text(candidate, wide), matcher)
                .or_else(|| {
                    if candidate.is_ascii() {
                        return None;
                    }
                    let pattern = folded.as_ref()?;
                    folded_text.clear();
                    folded_text.extend(fuzzy_fold(candidate));
                    pattern.score(match_text(folded_text, wide), matcher)
                }),
        }
    }
}

#[cfg(test)]
pub(super) type Rank = (Reverse<u32>, usize, PathBuf, String);

pub(super) struct Ranker {
    matcher: Matcher,
    wide: Vec<char>,
    folded: String,
    full: String,
    relative: String,
    root: PathBuf,
    prefix_len: usize,
}

impl Ranker {
    pub(super) fn new() -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            wide: Vec::new(),
            folded: String::new(),
            full: String::new(),
            relative: String::new(),
            root: PathBuf::new(),
            prefix_len: 0,
        }
    }

    pub(super) fn score(
        &mut self,
        parsed: &Query,
        root: &IndexRoot,
        relative: &str,
    ) -> Option<u32> {
        let (directory, basename) = relative
            .rsplit_once('/')
            .map_or(("", relative), |(directory, basename)| {
                (&relative[..=directory.len()], basename)
            });
        self.score_parts(parsed, root, directory, basename)
    }

    pub(super) fn score_parts(
        &mut self,
        parsed: &Query,
        root: &IndexRoot,
        directory: &str,
        basename: &str,
    ) -> Option<u32> {
        if matches!(parsed.matcher, NameQuery::Fuzzy { .. }) {
            self.prepare_full_path(root);
            self.full.push_str(directory);
            self.full.push_str(basename);
            return parsed.matcher.score(
                &self.full,
                &mut self.matcher,
                &mut self.wide,
                &mut self.folded,
            );
        }
        if parsed.path {
            self.relative.clear();
            self.relative.push_str(directory);
            self.relative.push_str(basename);
            parsed.matcher.score(
                &self.relative,
                &mut self.matcher,
                &mut self.wide,
                &mut self.folded,
            )
        } else {
            parsed.matcher.score(
                basename,
                &mut self.matcher,
                &mut self.wide,
                &mut self.folded,
            )
        }
    }

    fn prepare_full_path(&mut self, root: &IndexRoot) {
        if self.root.as_os_str() != root.path.as_os_str() || self.prefix_len == 0 {
            self.root.clone_from(&root.path);
            self.full = root.path.to_string_lossy().replace('\\', "/");
            self.full.truncate(self.full.trim_end_matches('/').len());
            self.full.push('/');
            self.prefix_len = self.full.len();
        }
        self.full.truncate(self.prefix_len);
    }

    #[cfg(test)]
    pub(super) fn rank(
        &mut self,
        parsed: &Query,
        root: &IndexRoot,
        relative: &str,
    ) -> Option<Rank> {
        let score = self.score(parsed, root, relative)?;
        let length = if matches!(parsed.matcher, NameQuery::Fuzzy { .. }) {
            self.full.len()
        } else {
            0
        };
        Some((
            Reverse(score),
            length,
            root.path.clone(),
            relative.to_owned(),
        ))
    }
}

pub(crate) struct QueryContext {
    parsed: Query,
    ranker: Ranker,
    previewable: bool,
    indices: Vec<u32>,
    folded_text: String,
    index_map: Vec<std::ops::Range<usize>>,
    offsets: Vec<std::ops::Range<usize>>,
    ranges: Vec<std::ops::Range<usize>>,
}

impl QueryContext {
    pub(crate) fn new(text: &str) -> Option<Self> {
        let parsed = Query::parse(text).ok()?;
        let previewable = Self::previewable(text, &parsed);
        Some(Self {
            parsed,
            ranker: Ranker::new(),
            previewable,
            indices: Vec::new(),
            folded_text: String::new(),
            index_map: Vec::new(),
            offsets: Vec::new(),
            ranges: Vec::new(),
        })
    }

    pub(crate) fn update(&mut self, text: &str) -> bool {
        let Ok(parsed) = Query::parse(text) else {
            return false;
        };
        self.previewable = Self::previewable(text, &parsed);
        self.parsed = parsed;
        true
    }

    fn previewable(text: &str, parsed: &Query) -> bool {
        let drive_path = text.as_bytes().get(1) == Some(&b':')
            && text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && text
                .as_bytes()
                .get(2)
                .is_some_and(|byte| matches!(byte, b'/' | b'\\'));
        !text.chars().any(char::is_whitespace)
            && (!text.contains(':') || drive_path)
            && matches!(&parsed.matcher, &NameQuery::Fuzzy { .. })
            && !parsed.has_attributes
            && !parsed.path
    }

    /// Filter the last completed page using the indexer's path scorer and tie
    /// ordering. Equal final keys retain source order.
    pub(crate) fn refine(&mut self, source: &[Hit]) -> Arc<[Hit]> {
        if !self.previewable {
            return Arc::from([]);
        }
        let mut ranked = Vec::new();
        for (index, hit) in source.iter().enumerate() {
            if let Some(score) = self.ranker.score(&self.parsed, &hit.root, &hit.relative) {
                ranked.push((score, index));
            }
        }
        ranked.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                let left = &source[a.1];
                let right = &source[b.1];
                let tie = if left.root.path == right.root.path {
                    crate::picker::compare_fuzzy_display(&left.relative, &right.relative)
                } else {
                    let length = |hit: &Hit| {
                        let root = hit.root.path.as_os_str().as_encoded_bytes();
                        root.len()
                            + usize::from(!matches!(root.last(), Some(b'/' | b'\\')))
                            + hit.relative.len()
                    };
                    length(left)
                        .cmp(&length(right))
                        .then_with(|| left.root.path.cmp(&right.root.path))
                        .then_with(|| left.relative.cmp(&right.relative))
                };
                tie.then_with(|| a.1.cmp(&b.1))
            })
        });
        Arc::from(
            ranked
                .into_iter()
                .map(|(_, index)| source[index].clone())
                .collect::<Vec<_>>(),
        )
    }

    pub(crate) fn highlight_ranges(&mut self, path: &Path) -> &[std::ops::Range<usize>] {
        self.indices.clear();
        self.index_map.clear();
        self.offsets.clear();
        self.ranges.clear();
        let candidate = path.to_string_lossy().replace('\\', "/");
        let NameQuery::Fuzzy {
            pattern, folded, ..
        } = &self.parsed.matcher
        else {
            literal_highlight_ranges(&self.parsed.matcher, &candidate, &mut self.ranges);
            return &self.ranges;
        };
        if pattern
            .indices(
                match_text(&candidate, &mut self.ranker.wide),
                &mut self.ranker.matcher,
                &mut self.indices,
            )
            .is_none()
        {
            self.indices.clear();
            let Some(folded) = folded else {
                return &self.ranges;
            };
            self.folded_text.clear();
            for (byte, grapheme) in candidate.grapheme_indices(true) {
                let end = byte + grapheme.len();
                let first = grapheme.chars().next().expect("graphemes are non-empty");
                let lower = fuzzy_fold_char(first).collect::<String>();
                self.folded_text.push_str(&lower);
                self.index_map.extend(graphemes(&lower).map(|_| byte..end));
            }
            if folded
                .indices(
                    match_text(&self.folded_text, &mut self.ranker.wide),
                    &mut self.ranker.matcher,
                    &mut self.indices,
                )
                .is_none()
            {
                self.index_map.clear();
                return &self.ranges;
            }
            for index in self.indices.iter().map(|index| *index as usize) {
                if let Some(range) = self.index_map.get(index) {
                    self.ranges.push(range.clone());
                }
            }
        } else {
            self.offsets.extend(
                candidate
                    .grapheme_indices(true)
                    .map(|(byte, grapheme)| byte..byte + grapheme.len()),
            );
            for index in self.indices.iter().map(|index| *index as usize) {
                if let Some(range) = self.offsets.get(index) {
                    self.ranges.push(range.clone());
                }
            }
        }
        self.ranges.sort_unstable_by_key(|range| range.start);
        &self.ranges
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

fn literal_highlight_ranges(
    query: &NameQuery,
    candidate: &str,
    ranges: &mut Vec<std::ops::Range<usize>>,
) {
    match query {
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
        NameQuery::Fuzzy { .. } => {}
    }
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

    fn hit(relative: &str) -> Hit {
        Hit {
            root: root("C:/work"),
            relative: relative.to_owned(),
        }
    }

    fn names(rows: &[Hit]) -> Vec<&str> {
        rows.iter().map(|hit| hit.relative.as_str()).collect()
    }

    #[test]
    fn fuzzy_matches_and_ranks_the_full_root_and_relative_path() {
        let query = Query::parse("src/main").unwrap();
        let mut ranker = Ranker::new();
        let project = root("C:/work/project");
        assert!(ranker.score(&query, &project, "src/main.rs").is_some());
        assert!(ranker.score(&query, &project, "src/mains.rs").is_some());
        assert!(ranker.score(&query, &project, "bin/other.rs").is_none());
        let drive = Query::parse("c:/work/proj").unwrap();
        assert!(ranker.score(&drive, &project, "src/main.rs").is_some());
    }

    #[test]
    fn fuzzy_path_score_remains_the_primary_order() {
        let query = Query::parse("fb").unwrap();
        let root = root("/work");
        let mut ranker = Ranker::new();
        let path_scheme_match = ranker.score(&query, &root, "foo-bar.txt").unwrap();
        let weak_match = ranker.score(&query, &root, "xxxfb.txt").unwrap();
        assert!(path_scheme_match > weak_match);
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
    fn literal_highlights_stay_on_filename_and_keep_utf8_offsets() {
        let path = Path::new("/foo/other.txt");
        let normalized = "/foo/other.txt";
        for query in ["exact:other", "contains:other", "glob:other*"] {
            let mut context = QueryContext::new(query).unwrap();
            let ranges = context.highlight_ranges(path);
            assert!(!ranges.is_empty());
            assert!(ranges.iter().all(|range| range.start >= "/foo/".len()));
            assert!(ranges.iter().all(|range| range.end <= normalized.len()));
        }
        let path = Path::new("C:\\work\\Σigma\\file.rs");
        let normalized = "C:/work/Σigma/file.rs";
        let mut context = QueryContext::new("σig file").unwrap();
        let ranges = context.highlight_ranges(path);
        assert!(ranges.iter().any(|range| &normalized[range.clone()] == "Σ"));
        assert!(ranges.iter().any(|range| &normalized[range.clone()] == "f"));
        let mut context = QueryContext::new("C:/work").unwrap();
        assert!(
            context
                .highlight_ranges(path)
                .iter()
                .any(|range| &normalized[range.clone()] == "C")
        );
        let mut context = QueryContext::new("b").unwrap();
        assert_eq!(context.highlight_ranges(Path::new("a\u{301}b")), &[3..4]);
    }

    #[test]
    fn pending_narrowing_and_backspace_refine_the_last_completed_page() {
        let source = [
            hit("src/main.rs"),
            hit("src/mains.rs"),
            hit("docs/manual.txt"),
        ];
        let mut narrow = QueryContext::new("src/mai").unwrap();
        assert_eq!(
            names(&narrow.refine(&source)),
            ["src/main.rs", "src/mains.rs"]
        );
        let mut backspace = QueryContext::new("src/").unwrap();
        assert_eq!(
            names(&backspace.refine(&source)),
            ["src/main.rs", "src/mains.rs"]
        );
    }

    #[test]
    fn stale_results_use_fuzzy_ties_and_invalid_queries_never_provision_rows() {
        let source = [hit("foo-baz.txt"), hit("foo-bar.txt"), hit("xxxfb.txt")];
        let mut context = QueryContext::new("fb").unwrap();
        assert_eq!(
            names(&context.refine(&source)),
            ["foo-bar.txt", "foo-baz.txt", "xxxfb.txt"]
        );

        let source = [hit("src/main.rs")];
        for text in [
            "re:[",
            "exact:main",
            "contains:main",
            "scope:pc main",
            "in:C:/work main",
        ] {
            assert!(
                QueryContext::new(text)
                    .map_or(true, |mut context| { context.refine(&source).is_empty() })
            );
        }
    }
}
