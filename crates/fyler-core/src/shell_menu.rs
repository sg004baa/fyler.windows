//! Shell commands that can be represented in fyler's context menu.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShellMenuEntry {
    pub label: String,
    pub verb: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ShellIcon {
    Folder { expanded: bool },
    FileType(String),
}

pub const SHELL_ICON_EDGE: usize = 32;
