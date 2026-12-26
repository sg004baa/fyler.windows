//! Bounded language-aware highlighting for the immutable Preview surface.
//! It only annotates visible UTF-8 byte ranges. Never evaluates file text.
use fyler_fsops::preview::Syntax;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Comment,
    Keyword,
    String,
    Number,
}

/// An immutable preview line. Ranges are relative to its rendered text, not
/// the source buffer or a line-number prefix.
pub(crate) struct TextLine {
    pub text: String,
    pub colors: Vec<(Range<usize>, Style)>,
}

/// Keep the existing preview display limits, and compute highlighting only
/// for the visible text (never execute, load or interpret the source file).
pub(crate) fn visible_text(body: &str, partial: bool, syntax: Syntax) -> (bool, Vec<TextLine>) {
    const MAX_LINES: usize = 400;
    const MAX_LINE_CHARS: usize = 500;
    let mut lines = Vec::new();
    let mut truncated = partial;
    for (index, line) in body.lines().take(MAX_LINES + 1).enumerate() {
        if index == MAX_LINES {
            truncated = true;
            break;
        }
        let end = line
            .char_indices()
            .nth(MAX_LINE_CHARS)
            .map_or(line.len(), |(at, _)| {
                truncated = true;
                at
            });
        let text = line[..end].to_owned();
        lines.push(TextLine {
            colors: highlights(&text, syntax),
            text,
        });
    }
    (truncated, lines)
}

fn next(line: &str, at: usize) -> Option<(char, usize)> {
    let c = line.get(at..)?.chars().next()?;
    Some((c, at + c.len_utf8()))
}
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}
fn quoted_end(line: &str, mut at: usize, quote: char) -> Option<usize> {
    while let Some((c, end)) = next(line, at) {
        at = end;
        if c == '\\' {
            at = next(line, at)?.1;
        } else if c == quote {
            return Some(at);
        }
    }
    None
}

pub fn highlights(line: &str, syntax: Syntax) -> Vec<(Range<usize>, Style)> {
    let mut out = Vec::new();
    if syntax == Syntax::Plain {
        return out;
    }
    let mut at = 0;
    let mut last_non_whitespace = None;
    while let Some((c, end)) = next(line, at) {
        let start = at;
        at = end;
        let tail = &line[start..];
        let code = matches!(syntax, Syntax::Code | Syntax::Data);
        let hash = matches!(syntax, Syntax::Script | Syntax::Config);
        let sql = syntax == Syntax::Sql;
        if (code && tail.starts_with("//"))
            || (sql && tail.starts_with("--"))
            || (hash && c == '#')
            || (syntax == Syntax::Config && c == ';' && last_non_whitespace.is_none())
        {
            out.push((start..line.len(), Style::Comment));
            break;
        }
        if (code || sql) && tail.starts_with("/*") {
            at = tail[2..].find("*/").map_or(line.len(), |i| start + i + 4);
            out.push((start..at, Style::Comment));
        } else if c == '"' || (c == '\'' && (hash || sql)) {
            at = quoted_end(line, at, c).unwrap_or(line.len());
            out.push((start..at, Style::String));
        } else if c == '\''
            && syntax == Syntax::Code
            && !matches!(last_non_whitespace, Some('<' | '&'))
            && let Some(end) = quoted_end(line, at, c)
        {
            at = end;
            out.push((start..at, Style::String));
        } else if word(c) {
            while let Some((_, end)) = next(line, at).filter(|(d, _)| word(*d)) {
                at = end;
            }
            let w = &line[start..at];
            if w.as_bytes().iter().all(u8::is_ascii_digit) {
                out.push((start..at, Style::Number));
            } else if matches!(w, "true" | "false" | "null" | "True" | "False" | "None")
                || (syntax == Syntax::Sql
                    && matches!(
                        w.to_ascii_lowercase().as_str(),
                        "select"
                            | "from"
                            | "where"
                            | "join"
                            | "and"
                            | "or"
                            | "as"
                            | "order"
                            | "group"
                            | "by"
                            | "limit"
                            | "null"
                    ))
                || (matches!(syntax, Syntax::Code | Syntax::Script)
                    && matches!(
                        w,
                        "fn" | "pub"
                            | "let"
                            | "mut"
                            | "struct"
                            | "enum"
                            | "impl"
                            | "trait"
                            | "use"
                            | "mod"
                            | "async"
                            | "await"
                            | "def"
                            | "class"
                            | "import"
                            | "from"
                            | "const"
                            | "var"
                            | "function"
                            | "return"
                            | "for"
                            | "while"
                            | "if"
                            | "else"
                            | "elif"
                            | "match"
                            | "switch"
                            | "case"
                            | "break"
                            | "continue"
                            | "raise"
                            | "try"
                            | "catch"
                    ))
            {
                out.push((start..at, Style::Keyword));
            }
        }
        if !c.is_whitespace() {
            last_non_whitespace = Some(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tokens(line: &str, syntax: Syntax) -> Vec<(&str, Style)> {
        highlights(line, syntax)
            .into_iter()
            .map(|(range, style)| (&line[range], style))
            .collect()
    }
    #[test]
    fn literal_delimiters_do_not_create_comments_and_utf8_is_not_split() {
        assert_eq!(
            tokens(
                r#"let 意味 = "//報告"; let n = 12; // comment"#,
                Syntax::Code
            ),
            [
                ("let", Style::Keyword),
                ("\"//報告\"", Style::String),
                ("let", Style::Keyword),
                ("12", Style::Number),
                ("// comment", Style::Comment)
            ]
        );
        assert_eq!(
            tokens(
                r#"def 日本語(): return '#escaped' # actual"#,
                Syntax::Script
            ),
            [
                ("def", Style::Keyword),
                ("return", Style::Keyword),
                ("'#escaped'", Style::String),
                ("# actual", Style::Comment)
            ]
        );
        assert!(tokens("pub fn plain text", Syntax::Plain).is_empty());
        assert_eq!(
            tokens("中 /* some */ return", Syntax::Code),
            [("/* some */", Style::Comment), ("return", Style::Keyword)]
        );
    }
    #[test]
    fn visible_text_preserves_blank_lines_and_reports_display_truncation() {
        let (partial, lines) = visible_text("let n = 42;\n\ntext", false, Syntax::Code);
        assert!(!partial);
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0].colors,
            [(0..3, Style::Keyword), (8..10, Style::Number)]
        );
        assert!(lines[1].text.is_empty());
        assert!(lines[1].colors.is_empty());
        assert_eq!(lines[2].text, "text");

        let long = format!("//{}", "語".repeat(501));
        let (partial, lines) = visible_text(&long, false, Syntax::Code);
        assert!(partial);
        assert_eq!(lines[0].text.chars().count(), 500);
        assert_eq!(lines[0].colors, [(0..lines[0].text.len(), Style::Comment)]);
        assert!(visible_text(&"line\n".repeat(401), false, Syntax::Plain).0);
        assert_eq!(
            visible_text(&"line\n".repeat(401), false, Syntax::Plain)
                .1
                .len(),
            400
        );
        assert!(visible_text("complete displayed line", true, Syntax::Plain).0);
    }

    #[test]
    fn syntax_from_preview_header_controls_coloring_without_adding_text() {
        for (syntax, body, expected) in [
            (
                Syntax::Sql,
                "SELECT 123 -- comment",
                vec![
                    (0..6, Style::Keyword),
                    (7..10, Style::Number),
                    (11..21, Style::Comment),
                ],
            ),
            (
                Syntax::Data,
                r#"{ "x": true }"#,
                vec![(2..5, Style::String), (7..11, Style::Keyword)],
            ),
            (Syntax::Plain, "SELECT 123 -- comment", Vec::new()),
        ] {
            let (partial, lines) = visible_text(body, false, syntax);
            assert!(!partial);
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0].text, body);
            assert_eq!(lines[0].colors, expected);
        }
    }
    #[test]
    fn code_single_quoted_strings_hide_comment_and_keyword_delimiters() {
        assert_eq!(
            tokens(
                r#"let url = 'https://example.com'; let text = 'let // x';"#,
                Syntax::Code
            ),
            [
                ("let", Style::Keyword),
                ("'https://example.com'", Style::String),
                ("let", Style::Keyword),
                ("'let // x'", Style::String),
            ]
        );
        assert_eq!(
            tokens(r#"let text = 'it\'s // text'; // actual"#, Syntax::Code),
            [
                ("let", Style::Keyword),
                (r#"'it\'s // text'"#, Style::String),
                ("// actual", Style::Comment)
            ]
        );
        assert_eq!(
            tokens(
                "fn borrow<'a>(value: &'a str) { let text = 'let // x'; }",
                Syntax::Code
            ),
            [
                ("fn", Style::Keyword),
                ("let", Style::Keyword),
                ("'let // x'", Style::String)
            ]
        );
    }

    #[test]
    fn visible_text_handles_utf8_crlf_and_exact_display_boundaries() {
        let (truncated, lines) = visible_text(
            &format!("{}\r\nlast", "語".repeat(501)),
            false,
            Syntax::Plain,
        );
        assert!(truncated);
        assert_eq!(lines[0].text, "語".repeat(500));
        assert_eq!(lines[1].text, "last");

        let (truncated, lines) = visible_text(&"x\n".repeat(400), false, Syntax::Plain);
        assert!(!truncated);
        assert_eq!(lines.len(), 400);
        let (truncated, lines) = visible_text(&"x\n".repeat(401), false, Syntax::Plain);
        assert!(truncated);
        assert_eq!(lines.len(), 400);

        assert_eq!(
            tokens("   ; comment", Syntax::Config),
            [("; comment", Style::Comment)]
        );
        assert!(tokens(" key; value", Syntax::Config).is_empty());
    }
}
