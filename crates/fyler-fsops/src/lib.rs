//! fyler-fsops — Windowsファイル操作層(DESIGN.md「Windowsファイル操作層(FsOps)」)。
//!
//! - **絶対ルール1**: 実FSへの書き込みは [`apply`] モジュールだけが行い、
//!   保存状態機械の `Applying`(= 確認ダイアログ承認後)からのみ呼ばれる
//! - **絶対ルール3**: Windowsの拡張長パス変換は [`long_path`] モジュールの
//!   1か所に閉じ込める
//! - Win32 API(windowsクレート)に触れてよいのはこのクレートだけ。
//!   公開シグネチャには std のパス型と fyler-core の型だけを出す

pub mod apply;
pub mod backup;
pub mod case;
pub mod catalog;
pub mod classify;
pub mod clipboard;
pub mod compress;
#[cfg(windows)]
pub mod copy_to_new_file;
pub mod dialog;
#[cfg(windows)]
mod directory_page;
pub mod dirsize;
#[cfg(windows)]
pub mod display;
pub mod drag;
pub mod drives;
#[cfg(windows)]
pub mod drop_target;
pub mod eject;
#[cfg(windows)]
pub mod explorer_com;
#[cfg(windows)]
pub mod explorer_registry;
#[cfg(windows)]
pub mod explorer_reveal;
pub mod extract;
pub mod gitstatus;
#[cfg(windows)]
pub mod host_pipe;
pub mod identity;
#[cfg(any(windows, test))]
mod index_acl;
#[cfg(windows)]
pub mod index_cache;
pub mod index_io;
pub mod info;
pub mod known_folders;
pub mod link;
pub mod long_path;
#[cfg(windows)]
pub mod network;
pub mod onedrive;
pub mod open;
pub mod openwith;
pub mod preflight;
pub mod preview;
pub mod privilege;
pub mod recycle;
pub mod scan;
pub mod shell_icon;
pub mod shell_menu;
pub mod shortcut;
pub mod terminal;
pub mod undo;
pub mod watch;
#[cfg(any(test, windows))]
pub mod win_e;
#[cfg(windows)]
pub mod window_caption;

mod winattr;

pub use apply::{apply_import_plan_cancellable, apply_transfer_plan_cancellable};
pub use preflight::{ImportPreflight, TransferPreflight, preflight_import, preflight_transfer};
pub use undo::{UndoRecorder, apply_undo_cancellable, preflight_undo};
