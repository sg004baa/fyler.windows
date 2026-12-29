//! Shared UTF-8-safe editing and presentation helpers for search prompts.
use gpui::{Div, div, prelude::*};

/// Insert printable text at a byte-offset caret, respecting a character limit.
pub(super) fn insert(query: &mut String, cursor: &mut usize, text: &str, max_chars: usize) -> bool {
    let available = max_chars.saturating_sub(query.chars().count());
    let filtered: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(available)
        .collect();
    if filtered.is_empty() {
        return false;
    }
    let at = boundary(query, *cursor);
    query.insert_str(at, &filtered);
    *cursor = at + filtered.len();
    true
}

pub(super) fn left(query: &str, cursor: &mut usize) -> bool {
    let at = boundary(query, *cursor);
    if at == 0 {
        return false;
    }
    *cursor = query[..at].char_indices().next_back().map_or(0, |(i, _)| i);
    true
}

pub(super) fn right(query: &str, cursor: &mut usize) -> bool {
    let at = boundary(query, *cursor);
    if at == query.len() {
        return false;
    }
    *cursor = at + query[at..].chars().next().unwrap().len_utf8();
    true
}

pub(super) fn backspace(query: &mut String, cursor: &mut usize) -> bool {
    let at = boundary(query, *cursor);
    if at == 0 {
        return false;
    }
    let start = query[..at].char_indices().next_back().map_or(0, |(i, _)| i);
    query.replace_range(start..at, "");
    *cursor = start;
    true
}

pub(super) fn delete(query: &mut String, cursor: usize) -> bool {
    let at = boundary(query, cursor);
    if at == query.len() {
        return false;
    }
    let end = at + query[at..].chars().next().unwrap().len_utf8();
    query.replace_range(at..end, "");
    true
}

fn boundary(query: &str, cursor: usize) -> usize {
    let mut at = cursor.min(query.len());
    while !query.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// Start a result page near the selection while keeping the final page full.
pub(super) fn result_page_start(
    selected: usize,
    len: usize,
    page_size: usize,
    offset: usize,
) -> usize {
    selected
        .saturating_sub(offset)
        .min(len.saturating_sub(page_size))
}

#[cfg(test)]
mod result_page_tests {
    use super::result_page_start;

    #[test]
    fn short_and_final_pages_keep_the_selection_visible() {
        assert_eq!(result_page_start(3, 8, 15, 7), 0);
        assert_eq!(result_page_start(25, 30, 12, 5), 18);
        assert_eq!(result_page_start(29, 30, 12, 5), 18);
    }

    #[test]
    fn page_advances_as_selection_traverses_rows() {
        let starts: Vec<_> = (0..20)
            .map(|selected| result_page_start(selected, 20, 12, 5))
            .collect();
        assert_eq!(&starts[..6], &[0, 0, 0, 0, 0, 0]);
        assert_eq!(starts[6], 1);
        assert_eq!(starts[19], 8);
    }
}

/// Shared search-prompt rendering. The caret is placed at a UTF-8 cursor offset.
pub(super) fn prompt(query: &str, cursor: usize, blink_on: bool, caret: Option<Div>) -> Div {
    let at = boundary(query, cursor);
    let before = &query[..at];
    let after = &query[at..];
    div()
        .flex()
        .min_w_0()
        .overflow_hidden()
        .child("> ")
        .child(div().min_w_0().truncate().child(before.to_owned()))
        .children(caret.map(|bar| {
            bar.when(blink_on, |bar| {
                bar.bg(gpui::rgb(crate::design_tokens::color::FOCUS))
            })
        }))
        .child(div().min_w_0().truncate().child(after.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_editing_tracks_caret_and_bounds() {
        let mut query = "a資z".to_owned();
        let mut cursor = "a資".len();
        assert!(insert(&mut query, &mut cursor, "𠮷x", 5));
        assert_eq!((&*query, cursor), ("a資𠮷xz", "a資𠮷x".len()));
        assert!(left(&query, &mut cursor));
        assert_eq!(cursor, "a資𠮷".len());
        assert!(backspace(&mut query, &mut cursor));
        assert_eq!(query, "a資xz");
        assert_eq!(cursor, "a資".len());
        assert!(insert(&mut query, &mut cursor, "b", 5));
        assert_eq!(query, "a資bxz");
        assert!(!insert(&mut query, &mut cursor, "d", 5));
    }

    #[test]
    fn delete_and_movement_respect_utf8_boundaries() {
        let mut query = "a資料z".to_owned();
        let mut cursor = 1;
        assert!(right(&query, &mut cursor));
        assert_eq!(cursor, "a資".len());
        assert!(delete(&mut query, cursor));
        assert_eq!(query, "a資z");
    }
}
