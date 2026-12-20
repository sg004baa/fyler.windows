//! Shell commands that can be represented in fyler's context menu.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShellMenuEntry {
    pub label: String,
    pub verb: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ShellIcon {
    Folder {
        expanded: bool,
    },
    FileType(String),
    Individual {
        pane: u64,
        /// Do not reuse a late response after the buffer was reconciled.
        #[serde(default)]
        changedtick: Option<u64>,
        entry: crate::id::EntryId,
        extension: String,
    },
    Anchor(crate::editor::AnchorLocation),
}

pub const SHELL_ICON_EDGE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellSelection {
    Rows { first: usize, last: usize },
    Background,
}
