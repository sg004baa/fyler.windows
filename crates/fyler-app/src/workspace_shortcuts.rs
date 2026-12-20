//! Workspace-owned chords and the listing-only Neovim Space preview fallback.
use fyler_core::{editor::Mode, pane::PaneAction};

pub(crate) fn tab_action(
    key: &str,
    control: bool,
    shift: bool,
    modifier_count: usize,
) -> Option<PaneAction> {
    if !control || modifier_count != 1 + usize::from(shift) {
        return None;
    }
    match (key, shift) {
        ("tab", false) => Some(PaneAction::TabNext),
        ("tab", true) => Some(PaneAction::TabPrevious),
        ("w" | "W", false) => Some(PaneAction::TabClose),
        _ => None,
    }
}

pub(crate) fn allows_tab_action(mode: &Mode, command_open: bool) -> bool {
    !command_open && *mode != Mode::Cmdline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_shortcuts_only_match_exact_tab_chords_and_never_own_command_text() {
        assert_eq!(tab_action("tab", true, false, 1), Some(PaneAction::TabNext));
        assert_eq!(
            tab_action("tab", true, true, 2),
            Some(PaneAction::TabPrevious)
        );
        assert_eq!(tab_action("w", true, false, 1), Some(PaneAction::TabClose));
        assert_eq!(tab_action("tab", false, true, 1), None);
        assert_eq!(tab_action("tab", true, true, 3), None);
        assert_eq!(tab_action("W", true, true, 2), None);
        assert_eq!(tab_action("space", false, false, 0), None);
        assert!(allows_tab_action(&Mode::Insert, false));
        assert!(allows_tab_action(&Mode::Normal, false));
        assert!(!allows_tab_action(&Mode::Normal, true));
        assert!(!allows_tab_action(&Mode::Cmdline, false));
    }
}
