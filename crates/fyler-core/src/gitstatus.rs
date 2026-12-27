//! Git status の描画装飾に使う共有型。

use crate::{EntryId, grammar::PrefixParse};
use std::collections::HashMap;

/// porcelain v1 のXYコードから写像するGit状態バッジ。
///
/// GUIはこの値をバッファ文字列へ混ぜず、装飾列にASCII 1文字で描く。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitBadge {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

impl GitBadge {
    pub fn for_line(raw: &str, git_badges: &HashMap<EntryId, GitBadge>) -> Option<GitBadge> {
        let PrefixParse::WithId { id, .. } = crate::grammar::split_id_prefix(raw) else {
            return None;
        };
        git_badges.get(&id).copied()
    }

    pub fn character(self) -> &'static str {
        match self {
            GitBadge::Modified => "M",
            GitBadge::Added => "A",
            GitBadge::Deleted => "D",
            GitBadge::Renamed => "R",
            GitBadge::Untracked => "?",
            GitBadge::Conflicted => "!",
        }
    }
}
