//! fyler-engine-nvim — `EditorEngine` のNeovim実装(方式A)。
//!
//! **このクレートだけが nvim-rs / nvim固有概念(keycode表記・changedtick・
//! autocmd・msgpack-RPC等)に依存してよい**(AGENTS.md 絶対ルール2)。
//! 公開シグネチャに nvim-rs の型を出さないこと。外へ出すのは
//! `fyler_core::editor` のエンジン非依存型のみ。
//!
//! NeovimはVim編集状態マシンと、GPUI向けのlinegrid描画データ供給に使う。
//! 他のフロントエンドでは従来どおりsemantic snapshotを利用する。

pub mod engine;
pub mod grid;
pub mod guard;
pub mod spawn;
pub mod translate;

pub use engine::NvimEngine;
pub use spawn::NvimConfig;
