//! Presentation-only state for the native, in-window context menu. A pending
//! request is invisible; a terminal result never changes under the pointer.
use crate::design_tokens::geometry;
use fyler_core::shell_menu::ShellMenuEntry;

pub(super) const WAIT_LIMIT: std::time::Duration = std::time::Duration::from_millis(4500);
pub(super) const MARGIN: f32 = geometry::MENU_MARGIN;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum ShellItems<T> {
    #[default]
    Pending,
    Ready(T),
    Unavailable,
}

impl<T> ShellItems<T> {
    pub(super) fn finish(&mut self, result: Option<T>) -> bool {
        if !matches!(self, Self::Pending) {
            return false;
        }
        *self = result.map_or(Self::Unavailable, Self::Ready);
        true
    }
}

pub(super) fn menu_size(width: f32, height: f32) -> (f32, f32) {
    (
        (width - 2. * MARGIN).clamp(1., geometry::MENU_MAX_WIDTH),
        (height - 2. * MARGIN).clamp(1., geometry::MENU_MAX_HEIGHT),
    )
}

/// Shell entries keep their original label and canonical verb for invocation.
/// Only the text painted in fyler changes. Nonstandard IDs aren't translations.
pub(super) fn shell_english_label(entry: &ShellMenuEntry) -> String {
    let verb = entry.verb.trim();
    match verb.to_ascii_lowercase().as_str() {
        "edit" => "Edit".into(),
        "print" => "Print".into(),
        "share" => "Share".into(),
        "editwithnotepad" => "Edit with Notepad".into(),
        "openwithcode" | "vscode" => "Open with Visual Studio Code".into(),
        "addtofavorites" => "Add to favorites".into(),
        _ => {
            // Exact aliases for the native labels seen on the Japanese
            // desktop. Do not substring-match arbitrary vendor captions.
            match strip_mnemonic(entry.label.trim()) {
                "編集" => return "Edit".into(),
                "メモ帳で編集" | "メモ帳で開く" | "Notepad で編集" => {
                    return "Edit with Notepad".into();
                }
                "Code で開く" | "Codeで開く" | "Visual Studio Code で開く" => {
                    return "Open with Visual Studio Code".into();
                }
                "お気に入りに追加" => return "Add to favorites".into(),
                "サクラエディタで開く" | "サクラエディタで編集" => {
                    return "Open with SAKURA Editor".into();
                }
                "SAKURA Editor で開く" | "SAKURA Editorで開く" => {
                    return "Open with SAKURA Editor".into();
                }
                "共有" => return "Share".into(),
                _ => {}
            }
            // COM already requires an ASCII canonical ID. Keep a bounded
            // diagnostic ID instead of importing foreign display strings.
            let name: String = verb
                .chars()
                .filter(char::is_ascii_graphic)
                .take(72)
                .collect();
            if name.is_empty() {
                "Windows Shell action".into()
            } else {
                format!("Windows Shell action: {name}")
            }
        }
    }
}

fn strip_mnemonic(text: &str) -> &str {
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some((label, suffix)) = text.strip_suffix(close).and_then(|s| s.rsplit_once(open)) {
            let mut chars = suffix.chars();
            if chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == 'エ')
                && chars.next().is_none()
            {
                return label.trim_end();
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_or_completion_is_terminal_and_never_reopens() {
        let mut waiting = ShellItems::<Vec<String>>::Pending;
        assert_ne!(waiting, ShellItems::Ready(vec![]));
        assert!(waiting.finish(None));
        assert!(!waiting.finish(Some(vec!["late action".into()])));
        assert_eq!(waiting, ShellItems::Unavailable);
        let mut empty = ShellItems::Pending;
        assert!(empty.finish(Some(Vec::<String>::new())));
        assert_eq!(empty, ShellItems::Ready(vec![]));
        assert!(!empty.finish(None));
        assert!(WAIT_LIMIT >= std::time::Duration::from_secs(4));
    }

    #[test]
    fn menu_bounds_never_exceed_the_viewport_with_room_for_both_margins() {
        assert_eq!(menu_size(1320., 720.), (260., 560.));
        assert_eq!(menu_size(206., 94.), (198., 86.));
        assert_eq!(menu_size(1., 1.), (1., 1.));
    }

    #[test]
    fn labels_do_not_mutate_or_translate_the_original_invocation() {
        let entry = ShellMenuEntry {
            label: "編集".into(),
            verb: "EDIT".into(),
            enabled: true,
        };
        assert_eq!(shell_english_label(&entry), "Edit");
        assert_eq!(entry.label, "編集");
        assert_eq!(entry.verb, "EDIT");
        let unknown = ShellMenuEntry {
            label: "名前と別の動作".into(),
            verb: "vendor.test".into(),
            enabled: true,
        };
        for (label, expected) in [
            ("編集(E)", "Edit"),
            ("Code で開く", "Open with Visual Studio Code"),
            ("お気に入りに追加（F）", "Add to favorites"),
            ("サクラエディタで開く", "Open with SAKURA Editor"),
            ("SAKURA Editorで開く(E)", "Open with SAKURA Editor"),
        ] {
            let alias = ShellMenuEntry {
                label: label.into(),
                ..unknown.clone()
            };
            assert_eq!(shell_english_label(&alias), expected);
            assert_eq!(alias.label, label);
        }
        assert_eq!(
            shell_english_label(&unknown),
            "Windows Shell action: vendor.test"
        );
    }
}
