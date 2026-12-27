//! fyler-core — 全レイヤーで共有する「型の正典」。
//!
//! 設計の正典は docs/DESIGN.md。このクレートには以下だけを置く:
//!
//! - エンジン非依存のエディタ抽象([`editor`]: `EditorEngine` / `EditorSnapshot` / `EditorCommand`)
//! - in-buffer ID方式のバッファ文法([`grammar`]: 実装済み。再実装禁止)
//! - Windowsの名前規則([`win_naming`]: 実装済み。再実装禁止)
//! - ツリー・差分・実行計画・結果の型([`tree`] / [`plan`] / [`report`] / [`validate`])
//! - 保存処理の状態機械([`save`])
//!
//! nvim・GUI・Win32 の型を持ち込まない。IPC の契約は serde で表現する。
pub mod editor;
pub mod feedback;
pub mod fileinfo;
pub mod gitstatus;
pub mod grammar;
pub mod grid;
pub mod id;
pub mod keymap;
pub mod operation_host;
pub mod options;
pub mod pane;
pub mod scanwarn;
pub mod search;
pub mod shell_menu;
pub mod undo;

pub mod path;
pub mod plan;
pub mod report;
pub mod save;
pub mod transfer;
pub mod tree;
pub mod validate;
pub mod win_naming;
pub mod window;

pub use editor::{EditorCommand, EditorEngine, EditorEvent, EditorLine, EditorSnapshot};
pub use gitstatus::GitBadge;
pub use id::{EntryId, IdAllocator};
pub use keymap::{BindingTarget, EditorAction, KeyBinding, KeySequence};
pub use pane::{FocusDirection, PaneAction, PaneId, PaneLayout, SplitDirection};
pub use path::TreePath;
pub use plan::{FsOperation, OperationPlan};
pub use report::{CommitReport, OpOutcome, OpResult};
pub use transfer::{TransferKind, TransferOp, TransferPlan};
pub use tree::{BaselineEntry, BaselineTree, DesiredEntry, DesiredTree, EditContext, EntryKind};
pub use undo::{UndoStep, UndoTransaction};
pub use validate::ValidateError;
pub use window::{StartupWindow, WindowGeometry};
