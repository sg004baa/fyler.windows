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

fn next(line: &str, at: usize) -> Option<(char, usize)> {
    let c = line.get(at..)?.chars().next()?;
    Some((c, at + c.len_utf8()))
}
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub fn highlights(line: &str, syntax: Syntax) -> Vec<(Range<usize>, Style)> {
    let mut out = Vec::new();
    if syntax == Syntax::Plain {
        return out;
    }
    let mut at = 0;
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
            || (syntax == Syntax::Config && line[..start].trim().is_empty() && c == ';')
        {
            out.push((start..line.len(), Style::Comment));
            break;
        }
        if (code || sql) && tail.starts_with("/*") {
            at = tail[2..].find("*/").map_or(line.len(), |i| start + i + 4);
            out.push((start..at, Style::Comment));
        } else if c == '"'
            || (c == '\'' && (hash || sql || line[at..].starts_with(|c: char| !word(c))))
        {
            while let Some((d, end)) = next(line, at) {
                at = end;
                if d == '\\' {
                    if let Some((_, skipped)) = next(line, at) {
                        at = skipped;
                    }
                } else if d == c {
                    break;
                }
            }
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
}
