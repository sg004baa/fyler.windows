//! エンジン非依存のエディタ抽象(DESIGN.md「EditorEngineトレイト」)。
//!
//! **絶対ルール2**: nvim固有のAPI・概念(keycode表記、msgpack-RPC、autocmd名等)を
//! このモジュールの型に持ち込まないこと。ここにある型はすべて、将来の方式B
//! (自前vimサブセット実装)でもそのまま使える語彙で定義する。

use std::sync::Arc;

use crate::pane::PaneAction;
use crate::transfer::TransferKind;

/// 編集エンジンの抽象(snapshot + command channel型)。
///
/// - GUIスレッドはRPC完了を**同期待ちしない**。入力は [`EditorEngine::send`] で
///   channelへ投げ、描画は常に [`EditorEngine::snapshot`] の単一の整合した
///   スナップショットを使う
/// - lines / cursor / mode を別々に取得すると異なるrevisionが混ざるため、
///   必ずsnapshotとして一括で受け取る
pub trait EditorEngine: Send + Sync {
    /// 入力・コマンドをエンジンへ送る(ノンブロッキング)。
    /// エンジンタスクが終了している場合はエラー。
    fn send(&self, cmd: EditorCommand) -> anyhow::Result<()>;

    /// 現在のスナップショットを返す(ロックフリーで常に即座に返ること)。
    fn snapshot(&self) -> Arc<EditorSnapshot>;

    /// Return the current immutable rendering grid when the editor has one.
    fn grid(&self) -> Option<Arc<crate::grid::Grid>> {
        None
    }

    /// SnapshotUpdated通知の消費をエンジンへ伝える。
    ///
    /// エンジンは未消費の通知がある間、追加のSnapshotUpdatedを送らずにcoalesceしてよい。
    /// 表示側はSnapshotUpdatedを処理したら(次のsnapshot()読み出し前に)これを呼ぶ。
    /// 既定実装はno-op(coalesceしないエンジン/テストダブル用)。
    fn acknowledge_snapshot_update(&self) {}

    /// GridUpdated notification acknowledgement.
    fn acknowledge_grid_update(&self) {}
}

/// A single viewport event must stay within bounded, fixed editor work.
pub const MAX_VIEWPORT_SCROLL_LINES: i16 = 48;

/// エンジンへ送るコマンド(DESIGN.mdの `EditorCommand` そのまま)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorCommand {
    /// Resize an attached renderer's grid.
    ResizeGrid {
        columns: u16,
        rows: u16,
    },
    /// Scroll one editor viewport without executing user mappings.
    /// Positive lines move toward the end of the listing.
    ScrollViewport {
        lines: i16,
    },
    /// 通常のキー入力。
    Key(KeyInput),
    /// IME確定文字列・日本語入力。`Key` だけではWindows IME・デッドキーに
    /// 対応できないため、確定文字列はこちらで流す。
    Text(String),
    /// 遅れて届いたIME確定文字列。エンジン側でも入力モードを再確認する。
    ImeCommit(String),
    /// ペースト(NvimEngineでは `nvim_paste` 経由)。
    Paste(String),
    /// reconcile等でバッファ全体を差し替える。投入後は `dirty=false` に戻す。
    ///
    /// `cursor_line` は差し替え後にカーソルを置く0始まりの行番号。`None` なら
    /// 先頭行。折りたたみトグルのように「操作した行に留まる」べき差し替えで使う
    /// (行数を超える指定は最終行へクランプする)。
    SetLines {
        lines: Vec<EditorLine>,
        cursor_line: Option<usize>,
    },
    /// Set the confirmed filesystem baseline, then restore pending edits as one undoable change.
    ReconcileWithEdits {
        baseline: Vec<EditorLine>,
        edited: Vec<EditorLine>,
        cursor_line: Option<usize>,
    },
    /// Present the exact journal inverse as one native, undoable buffer change.
    /// The live clean buffer must still match the reviewed revision and rows.
    StageUndo {
        changedtick: u64,
        expected: Vec<EditorLine>,
        edited: Vec<EditorLine>,
    },
    /// バッファ内容を変更せず、カーソルを0始まりの指定行へ移動する。
    /// 行数を超える指定は最終行へクランプする。
    SetCursorLine(usize),
    /// バッファの `modifiable` を設定する。保存フロー中のユーザー編集すり抜けを
    /// 防ぐ(状態機械 [`crate::save`] の`SetModifiable`効果の実行系)。
    SetModifiable(bool),
    /// `:w` 相当のトリガ(保存状態機械 [`crate::save`] の入口)。
    RequestCommit,
    Undo,
    Redo,
    /// Exact, nonadjacent top-level files from an external launch, in request order.
    /// Neovim must check the expected names and not widen this into a Visual range.
    SelectFiles(Vec<(usize, String)>),
    /// Shift+click等でlinewise Visual選択を行う。`anchor`はclick前のカーソル行、
    /// `head`はclick対象行(共に0始まり)。行数を超える指定は最終行へクランプする。
    /// 前方(anchor < head)・後方(anchor > head)どちらの選択方向にも対応する。
    SelectLines {
        anchor: usize,
        head: usize,
    },
    /// 対象行の名前部分(IDプレフィックス・インデントの直後)にカーソルを置き、
    /// Insert modeで編集を開始する。IDプレフィックス・インデントは変更しない。
    /// 実FSへは一切触れない(バッファ編集のみ)。`line`は0始まり。
    BeginNameEdit {
        line: usize,
    },
    /// バッファから該当表示行を1行除去する。実FSへは一切触れず、通常の
    /// dirty → `:w` → 確認 → apply経路に乗せる(collapsed dirの行削除は
    /// 配下ごとDELETE planになる、既存文法どおり)。`line`は0始まり。
    DeleteLine {
        line: usize,
    },
    /// Nested under an ordinary pane publication. Refuse a changed row or a
    /// buffer edited since publication; only :w may create a filesystem plan.
    EditCheckedRow {
        line: usize,
        expected: String,
        edit: IndexedEdit,
    },
    /// Replace the configured buffer-local key bindings.
    ConfigureBindings(Vec<crate::keymap::KeyBinding>),
}
/// エンジン状態の整合スナップショット。GUIはこれだけを描画する。
#[derive(Debug, Clone)]
pub struct EditorSnapshot {
    /// Rust側で単調増加するリビジョン。
    pub revision: u64,
    /// エンジン側の変更カウンタ(NvimEngineでは `b:changedtick`)。
    /// 保存状態機械が「どの時点のバッファをplanしたか」の照合に使う。
    pub changedtick: u64,
    pub lines: Arc<[EditorLine]>,
    pub cursor: Cursor,
    pub mode: Mode,
    /// Visual系モード中の選択起点(0始まり)。Visual系モード以外では`None`。
    pub visual_start: Option<Cursor>,
    /// Block selection's ordered, per-row raw-buffer spans. Other modes use `None`.
    pub block_selection: Option<Arc<[BlockSelectionSpan]>>,
    /// 未保存の変更があるか(`modified` 相当)。
    pub dirty: bool,
    /// 現在ハイライトすべき検索状態(`/` 検索 + hlsearch/incsearch)。
    /// GUIはこれを使って可視行のマッチを描画する。検索なし・`:noh`後は`None`。
    pub search: Option<SearchHighlight>,
}

impl EditorSnapshot {
    /// エンジン起動前・初期化用の空スナップショット。
    pub fn empty() -> Self {
        Self {
            revision: 0,
            changedtick: 0,
            lines: Arc::from(Vec::new()),
            cursor: Cursor::default(),
            mode: Mode::Normal,
            visual_start: None,
            block_selection: None,
            dirty: false,
            search: None,
        }
    }
}

/// 現在の検索ハイライト状態(エンジン非依存)。
///
/// - `pattern`: マッチさせる文字列。GUIはこれを**リテラル部分文字列**として
///   可視行に照合する(ファイル名検索用途。full Vim regexは解釈しない)。
///   `\c` / `\C` の大文字小文字フラグは [`SearchHighlight::resolve`] で
///   解釈・除去済み
/// - `case_sensitive`: smartcase / ignorecase / `\c` / `\C` を解決した実効値
///
/// nvim語彙(`@/` / `v:hlsearch` / `&smartcase`)には触れない。エンジン実装が
/// それらを読んで [`SearchHighlight::resolve`] に渡す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHighlight {
    pub pattern: String,
    pub case_sensitive: bool,
}

impl SearchHighlight {
    /// nvimの検索状態から実効ハイライトを解決する。
    ///
    /// - `raw_pattern`: `@/` レジスタまたはincsearch中のcmdline内容
    /// - `ignorecase` / `smartcase`: `&ignorecase` / `&smartcase`
    ///
    /// 大文字小文字の決定順(Vim準拠):
    /// 1. パターン中の `\C` → 常にcase-sensitive、`\c` → 常にcase-insensitive
    ///    (`\C` が優先)。フラグはパターンから除去する
    /// 2. フラグなし: `ignorecase` が偽ならcase-sensitive
    /// 3. `ignorecase` かつ `smartcase`: パターンに大文字が含まれれば
    ///    case-sensitive、なければcase-insensitive
    /// 4. `ignorecase` かつ `smartcase` でない: case-insensitive
    ///
    /// パターンが空になる場合は `None`(ハイライト対象なし)。
    pub fn resolve(raw_pattern: &str, ignorecase: bool, smartcase: bool) -> Option<Self> {
        let (pattern, forced) = strip_case_flags(raw_pattern);
        if pattern.is_empty() {
            return None;
        }
        let case_sensitive = match forced {
            Some(force) => force,
            None => {
                if !ignorecase {
                    true
                } else if smartcase {
                    pattern.chars().any(|c| c.is_uppercase())
                } else {
                    false
                }
            }
        };
        Some(Self {
            pattern,
            case_sensitive,
        })
    }

    /// `text` 中のパターンのマッチを、非重複・左から順に半開区間の
    /// バイトオフセット `(start, end)` で返す。
    ///
    /// リテラル部分文字列照合。case-insensitive時はUnicode小文字化で比較し、
    /// 返すオフセットは常に `text` の元バイト境界に乗る。
    pub fn match_spans(&self, text: &str) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        if self.pattern.is_empty() {
            return spans;
        }
        let mut cursor = 0;
        while cursor < text.len() {
            match self.match_at(&text[cursor..]) {
                Some(len) if len > 0 => {
                    spans.push((cursor, cursor + len));
                    cursor += len;
                }
                _ => {
                    // 次のUTF-8文字境界へ進める。
                    cursor += text[cursor..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(1);
                }
            }
        }
        spans
    }

    /// `text` の先頭がパターンに一致する場合、その一致バイト長を返す。
    fn match_at(&self, text: &str) -> Option<usize> {
        let mut text_chars = text.char_indices();
        let mut pattern_chars = self.pattern.chars();
        let mut end = 0;
        loop {
            let Some(pattern_char) = pattern_chars.next() else {
                return Some(end);
            };
            let (offset, text_char) = text_chars.next()?;
            if !chars_match(text_char, pattern_char, self.case_sensitive) {
                return None;
            }
            end = offset + text_char.len_utf8();
        }
    }
}

/// パターン中の `\c` / `\C` を除去し、強制ケースを返す。
/// `\C` が1つでもあれば `Some(true)`、なければ `\c` があれば `Some(false)`、
/// どちらもなければ `None`。他のバックスラッシュ列はそのまま残す。
fn strip_case_flags(pattern: &str) -> (String, Option<bool>) {
    let mut result = String::with_capacity(pattern.len());
    let mut forced_sensitive = false;
    let mut forced_insensitive = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek().copied() {
                Some('c') => {
                    forced_insensitive = true;
                    chars.next();
                    continue;
                }
                Some('C') => {
                    forced_sensitive = true;
                    chars.next();
                    continue;
                }
                Some(next) => {
                    result.push(c);
                    result.push(next);
                    chars.next();
                    continue;
                }
                None => {
                    result.push(c);
                    continue;
                }
            }
        }
        result.push(c);
    }
    let forced = if forced_sensitive {
        Some(true)
    } else if forced_insensitive {
        Some(false)
    } else {
        None
    };
    (result, forced)
}

/// 1文字ずつの一致判定。case-insensitive時はUnicode小文字化で比較する。
fn chars_match(a: char, b: char, case_sensitive: bool) -> bool {
    if a == b {
        return true;
    }
    if case_sensitive {
        return false;
    }
    a.to_lowercase().eq(b.to_lowercase())
}

/// バッファの1行。生テキスト(IDプレフィックス含む)を保持する。
///
/// 未変更行のpayloadをsnapshot世代間で共有するため、テキストは
/// [`Arc<str>`](std::sync::Arc)で保持する。プレフィックスの解釈・隠蔽は
/// [`crate::grammar`] 経由で行うこと。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorLine {
    /// snapshot世代間で共有される、IDプレフィックスを含む生テキスト。
    pub text: Arc<str>,
}

impl EditorLine {
    /// 共有可能な行payloadを保持する。
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        Self { text: text.into() }
    }
}

/// カーソル位置。**生のバッファ座標**(conceal補正前)。
///
/// - `line`: 0始まりの行番号
/// - `col`: 行内のUTF-8バイトオフセット、0始まり
///
/// GUIは描画時に表示列へ変換し、IDプレフィックスの隠蔽ぶんを
/// オフセット補正する(fyler-gui::conceal)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    pub line: usize,
    pub col: usize,
}

/// One row of a block selection, with half-open endpoints in raw-buffer coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSelectionSpan {
    pub line: usize,
    pub start: BlockSelectionPoint,
    pub end: BlockSelectionPoint,
}

/// A byte boundary, or a cell boundary within a multi-cell composed character.
///
/// `byte` and `character_end` are zero-based UTF-8 byte boundaries. For a plain
/// boundary they are equal and `cell_offset` is zero. Otherwise `character_end`
/// bounds the complete composed character and `cell_offset / cell_width` locates
/// the boundary within its rendered width. `cell_width` is always nonzero.
/// At end-of-line both byte fields equal the line length; offsets count virtual
/// cells beyond it and may exceed `cell_width` (which is one there).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSelectionPoint {
    pub byte: usize,
    pub character_end: usize,
    pub cell_offset: usize,
    pub cell_width: usize,
}

/// エディタのモード(エンジン非依存の語彙)。
/// NvimEngineが `mode()` の戻り値からこのenumへ正規化する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    Replace,
    Visual,
    VisualLine,
    VisualBlock,
    OperatorPending,
    /// cmdline(`:` / `/` / `?`)入力中。内容は [`EditorEvent::CmdlineShow`] で届く。
    Cmdline,
    /// 未知のモード。正規化できなかった生のモード名を保持する(描画は生文字列)。
    Other(String),
}

/// キー入力(エンジン非依存)。GUI層がOS/eguiのキーイベントをこの形に正規化し、
/// NvimEngine内部(translateモジュール)でnvim keycode表記へ変換する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyInput {
    pub key: Key,
    pub mods: Modifiers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// 印字可能文字(Shift適用済みの文字を入れる。`A` はShift+aではなく `Char('A')`)。
    Char(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// ファンクションキー F1..=F12
    F(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    /// 印字可能文字では通常 `Key::Char` に反映済みのため不要。特殊キー用。
    pub shift: bool,
}

/// z系折りたたみコマンドの操作種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldOp {
    /// zc: カーソル行を含む折りたたみを閉じる。
    Close,
    /// zo: カーソル行のディレクトリを開く。
    Open,
    /// za: カーソル行の折りたたみ状態を切り替える。
    Toggle,
    /// zC: 対象ディレクトリと子孫ディレクトリをすべて閉じる。
    CloseRecursive,
    /// zO: 対象ディレクトリと子孫ディレクトリをすべて開く。
    OpenRecursive,
    /// zM: 全ディレクトリを閉じる。
    CloseAll,
    /// zR: 全ディレクトリを開く。
    OpenAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabDecision {
    Save,
    Discard,
    Cancel,
}

/// Volatile in-process liveness proof. Cannot be serialized, synthesized from
/// a path or replayed after a producer drops its underlying observation.
#[derive(Clone)]
pub struct IndexedPermit(std::sync::Arc<dyn Fn() -> bool + Send + Sync>);
impl IndexedPermit {
    pub fn new(current: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(current))
    }
    pub fn current(&self) -> bool {
        (self.0)()
    }
}
impl std::fmt::Debug for IndexedPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexedPermit").finish_non_exhaustive()
    }
}
impl PartialEq for IndexedPermit {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for IndexedPermit {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexedFileAction {
    Open,
    Properties,
    ShellMenu(crate::shell_menu::ShellMenuEntry),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedEdit {
    Rename,
    MarkDeletion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedPlacement {
    Tab,
    Split,
    Window,
}

/// Live identity ticket checked independently by the index and pane loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedLocation {
    pub scope: std::path::PathBuf,
    pub scope_id: crate::undo::FileIdentity,
    pub relative: String,
    pub kind: crate::tree::EntryKind,
    pub item_id: crate::undo::FileIdentity,
    pub destination_id: crate::undo::FileIdentity,
    pub select_in_parent: bool,
    pub permit: IndexedPermit,
}

/// Stable destinations in the Anchor sidebar; not listing rows or raw shell commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AnchorLocation {
    System,
    Profile,
    Desktop,
    Downloads,
    Documents,
    Pictures,
    OneDrive,
    Wsl,
    RecycleBin,
}

impl AnchorLocation {
    pub const ALL: [Self; 9] = [
        Self::System,
        Self::Profile,
        Self::Desktop,
        Self::Downloads,
        Self::Documents,
        Self::Pictures,
        Self::OneDrive,
        Self::Wsl,
        Self::RecycleBin,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System drive",
            Self::Profile => "User",
            Self::Desktop => "Desktop",
            Self::Downloads => "Downloads",
            Self::Documents => "Documents",
            Self::Pictures => "Pictures",
            Self::OneDrive => "OneDrive",
            Self::Wsl => "WSL",
            Self::RecycleBin => "Recycle Bin",
        }
    }
}

/// エンジンからGUI/アプリ層へ届くイベント(エンジン非依存の語彙)。
///
/// NvimEngineでは BufWriteCmd / ext_cmdline / ext_messages / プロセス監視から
/// 生成されるが、その対応関係はエンジン実装の内部事情であり、ここには書かない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    ToggleAnchor,
    NavigateAnchor {
        from: std::path::PathBuf,
        location: AnchorLocation,
    },
    /// スナップショットが更新された(GUIは再描画すればよい)。
    SnapshotUpdated,
    /// The immutable renderer grid was published.
    GridUpdated,
    /// ユーザーが指定行のエントリを開くよう要求した。`line` は0始まり。
    ///
    /// 行テキストの解釈と、ファイル・ディレクトリごとの動作選択はapp層が行う。
    ActivateLine {
        line: usize,
    },
    /// ユーザーが指定行のファイルを開くアプリ選択を要求した。`line` は0始まり。
    ///
    /// 行テキストの解釈、候補列挙、実際の起動はapp層が行う。
    OpenWith {
        line: usize,
    },
    /// Delete selected filesystem rows after validating the saved snapshot generation.
    ShellDeleteRequested {
        first: usize,
        last: usize,
        changedtick: u64,
    },
    Properties {
        first: usize,
        last: usize,
    },
    RootProperties,
    EjectRequested,
    /// ユーザーが指定行のエントリの絶対パスをコピーするよう要求した。
    /// `line`は0始まり。行の解釈とパス解決はapp層が行う。
    YankPath {
        line: usize,
    },
    /// Text yanked from the listing's unnamed register, for copying to the OS clipboard.
    YankText(String),
    /// ユーザーが指定行のディレクトリを新しい表示ルートにするよう要求した。
    /// `line`は0始まり。行の解釈とパス解決はapp層が行う。
    NavigateInto {
        line: usize,
    },
    /// ユーザーが指定行を基準にterminalを開くよう要求した。
    /// `line`は0始まり。行の解釈とcwd解決はapp層が行う。
    OpenTerminal {
        line: usize,
    },
    /// ユーザーが指定行のファイルを管理者権限で開くよう要求した。
    /// `line`は0始まり。行の解釈とパス解決はapp層が行う。
    OpenAsAdmin {
        line: usize,
    },
    /// ユーザーが指定行のエントリへのショートカット(.lnk)作成を要求した。
    /// `line`は0始まり。行の解釈・lnkパスの衝突回避・確認はapp層が行う。
    CreateShortcut {
        line: usize,
    },
    /// The user requested ZIP compression for the selected rows. `lines` are zero-based;
    /// `destination` is an optional output path supplied to the command.
    CompressArchive {
        lines: Vec<usize>,
        destination: Option<String>,
    },
    /// ユーザーが指定行のzipアーカイブの展開を要求した。
    /// `line`は0始まり。行の解釈・展開先解決・確認はapp層が行う。
    ExtractArchive {
        line: usize,
    },
    /// ユーザーが現在の表示ルートの親ディレクトリへの移動を要求した。
    NavigateParent,
    /// ユーザーがnavigation historyを1つ戻る移動を要求した。
    HistoryBack,
    /// ユーザーがnavigation historyを1つ進む移動を要求した。
    HistoryForward,
    /// ユーザーがパス指定での表示ルート変更を要求した。
    /// `query`は生パス文字列。`None`は現在ルートと候補の表示要求。
    /// パスの解決(絶対/相対/`~`)はapp層が行う。
    ChangeDirectory {
        query: Option<String>,
    },
    /// A Trail selection collected under the displayed pane root.
    NavigateTrail {
        from: std::path::PathBuf,
        target: TrailTarget,
    },
    RevealIndexed(Box<IndexedLocation>),
    ActOnIndexed {
        target: Box<IndexedLocation>,
        action: IndexedFileAction,
    },
    EditIndexed {
        target: Box<IndexedLocation>,
        edit: IndexedEdit,
    },
    StageIndexedCut(Vec<IndexedLocation>),
    PlaceIndexed {
        target: Box<IndexedLocation>,
        placement: IndexedPlacement,
    },

    /// ユーザーがソート条件の変更、または現在条件の表示を要求した。
    /// `query`は`date` / `date!` / `name`などの生引数文字列。
    /// `None`は現在のソート条件表示要求。
    ChangeSort {
        query: Option<String>,
    },
    /// ユーザーが隠しファイル表示の切り替えを要求した。
    ToggleHidden,
    Filter(String),
    /// Open the configuration file.
    OpenConfigRequested,
    /// Reload configuration from disk.
    ReloadConfigRequested,
    /// Request normal application shutdown.
    WindowCloseRequested,
    /// Move the active tab intact between native windows.
    MoveTabWindow,
    TabCommand {
        command: String,
    },
    /// Maximize the application window.
    WindowMaximizeRequested,
    /// Minimize the application window.
    WindowMinimizeRequested,
    /// Center the view on the current cursor line after a successful search.
    CenterCursor {
        line: usize,
    },
    /// User requested a filesystem refresh.
    RefreshRequested,
    /// `line`は0始まり。
    Fold {
        op: FoldOp,
        line: usize,
    },
    /// ユーザーが指定行のディレクトリのサイズを背景スレッドで再帰計算するよう
    /// 要求した。`line`は0始まり。対象がディレクトリかどうかの判定、実行、
    /// キャンセル、結果の反映はapp層が行う。
    DirSizeRequested {
        line: usize,
    },
    /// ユーザーがブックマークまたは最近使ったルートへのジャンプ、
    /// あるいは候補一覧の表示を要求した。
    JumpBookmark {
        /// 指定名または番号。一覧表示要求の場合は`None`。
        query: Option<String>,
    },
    /// ファイルpickerを開くよう要求した。
    OpenFilePicker,
    /// Open the Windows Recycle Bin, optionally restricted to a drive.
    OpenRecycleBin {
        drive: Option<char>,
    },
    /// 匿名フィードバックモーダルを開くよう要求した。
    FeedbackRequested,
    /// 左ナビゲーションドックへfocusを移す、またはエディタへ戻すよう要求した。
    ToggleDockFocus,
    /// ユーザーがヘルプ表示を要求した。
    ShowHelp,
    /// Open read-only Explorer status. No Neovim input can enable registration.
    ExplorerSettings,
    /// Generated by the local review dialog, never decoded from Neovim.
    ReviewedTabs {
        token: u64,
        decision: TabDecision,
    },
    /// Open the popup. A context menu may target a
    /// specific verified row instead of the current cursor.
    Preview {
        line: Option<usize>,
    },
    /// ユーザーがpaneの分割・focus移動・closeを要求した。
    PaneAction(PaneAction),
    /// File-specific selection, not a Vim range. Reject after any buffer revision.
    SelectedFiles {
        changedtick: u64,
        action: crate::keymap::EditorAction,
        lines: Vec<usize>,
    },
    /// ユーザーが指定行のエントリを別paneへ移動またはコピーするよう要求した。
    /// `lines`は要求時点の0始まり行番号で、visual選択では範囲内の全行を含む。
    TransferRequested {
        kind: TransferKind,
        lines: Vec<usize>,
    },
    /// ユーザーが指定行のエントリをclipboardへコピーするよう要求した(実FS非変更)。
    /// `lines`は要求時点の0始まり行番号で、visual選択では範囲内の全行を含む
    /// (`TransferRequested`と同形)。
    ClipboardCopyRequested {
        lines: Vec<usize>,
    },
    /// ユーザーが指定行のエントリをclipboardへ切り取るよう要求した(実FS非変更。
    /// 実際の移動はpaste側が行う)。`lines`は`ClipboardCopyRequested`と同形。
    ClipboardCutRequested {
        lines: Vec<usize>,
    },
    /// ユーザーがclipboardの内容をカーソル行の位置へ貼り付けるよう要求した。
    /// `line`は0始まり。destination解決(dir/file/empty root)はapp層が行う。
    ClipboardPasteIntoRootRequested,
    ClipboardPasteRequested {
        line: usize,
    },
    /// ユーザーが保存(`:w` 相当)を要求した。`lines` は保存要求時点のsnapshotに
    /// 属する行で、後続編集で更新されたsnapshotを誤ってplanしないため同梱する。
    /// [`crate::save::SaveEvent::CommitRequested`] へ接続する。
    CommitRequested {
        changedtick: u64,
        lines: Arc<[EditorLine]>,
    },
    /// Explicit journal undo command; opaque transactions retain their exact review.
    UndoRequested,
    /// Clean-buffer u requests a reversible draft, not an immediate filesystem operation.
    UndoStageRequested {
        changedtick: u64,
    },
    /// `:FylerRecover` requests an inactive edit checkpoint for this folder.
    RecoverEditsRequested,
    /// Save the current file list and close the window only after success.
    SaveAndCloseRequested,
    /// cmdline表示の更新(`:` / `/` 入力中の内容)。GUIが自前描画する。
    CmdlineShow(CmdlineState),
    CmdlineHide,
    /// 補完候補リストの表示。GUIが自前描画する。
    PopupmenuShow(PopupmenuState),
    /// 補完候補リストの選択行更新。`None`は未選択。
    PopupmenuSelect {
        selected: Option<usize>,
    },
    /// 補完候補リストの非表示。
    PopupmenuHide,
    /// エディタからのメッセージ(例: `E486: Pattern not found`)。GUIが自前描画する。
    Message(EditorMessage),
    /// エンジンプロセスのクラッシュ・異常終了(M1: GUIに通知して操作を止める)。
    EngineCrashed {
        reason: String,
    },
}

/// Explicit pane-local folder projection, not a filesystem index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrailTarget {
    Ancestor(std::path::PathBuf),
    /// Immediate directory from one clean committed listing, never a
    /// guessed name, editable line without an ID, or positional index alone.
    Child {
        line: usize,
        entry: crate::EntryId,
        changedtick: u64,
    },
}

/// cmdlineの表示状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdlineState {
    /// プロンプト文字(`:`, `/`, `?`)。
    pub prompt: char,
    pub content: String,
    /// content内のカーソル位置(バイトオフセット)。
    pub cursor: usize,
}

/// 補完候補リストの候補1件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupmenuItem {
    pub word: String,
    pub kind: String,
    pub menu: String,
}

/// 補完候補リストの表示状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupmenuState {
    pub items: Vec<PopupmenuItem>,
    /// 選択中インデックス。未選択は`None`。
    pub selected: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorMessage {
    pub kind: MessageKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// `/`検索のパターンと一致数。
    Search,
    Info,
    Warn,
    Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hl(pattern: &str, case_sensitive: bool) -> SearchHighlight {
        SearchHighlight {
            pattern: pattern.to_string(),
            case_sensitive,
        }
    }

    // ---- resolve: 空パターン ----
    #[test]
    fn resolve_empty_is_none() {
        assert_eq!(SearchHighlight::resolve("", false, false), None);
        // `\c` / `\C` のみ → 除去後に空 → None
        assert_eq!(SearchHighlight::resolve("\\c", false, false), None);
        assert_eq!(SearchHighlight::resolve("\\C", true, true), None);
    }

    // ---- resolve: ignorecase / smartcase マトリクス ----
    #[test]
    fn resolve_no_ignorecase_is_sensitive() {
        assert_eq!(
            SearchHighlight::resolve("foo", false, false),
            Some(hl("foo", true)),
        );
    }

    #[test]
    fn resolve_plain_ignorecase_ignores_uppercase() {
        // smartcaseなし: 大文字を含んでも case-insensitive
        assert_eq!(
            SearchHighlight::resolve("Foo", true, false),
            Some(hl("Foo", false)),
        );
    }

    #[test]
    fn resolve_smartcase_lowercase_is_insensitive() {
        assert_eq!(
            SearchHighlight::resolve("foo", true, true),
            Some(hl("foo", false)),
        );
    }

    #[test]
    fn resolve_smartcase_uppercase_is_sensitive() {
        assert_eq!(
            SearchHighlight::resolve("Foo", true, true),
            Some(hl("Foo", true)),
        );
    }

    // ---- resolve: フラグ優先順位(フラグはパターンから除去される)----
    #[test]
    fn resolve_lowercase_flag_forces_insensitive_and_strips() {
        // `\c` は ignorecase=false でも case-insensitive を強制し、フラグを除去
        assert_eq!(
            SearchHighlight::resolve("\\cFoo", false, false),
            Some(hl("Foo", false)),
        );
    }

    #[test]
    fn resolve_uppercase_flag_forces_sensitive_and_strips() {
        // `\C` は smartcase下でも case-sensitive を強制
        assert_eq!(
            SearchHighlight::resolve("\\Cfoo", true, true),
            Some(hl("foo", true)),
        );
    }

    #[test]
    fn resolve_uppercase_flag_wins_over_lowercase() {
        // `\c` と `\C` が両方 → `\C` が勝つ
        assert_eq!(
            SearchHighlight::resolve("\\c\\Cfoo", true, true),
            Some(hl("foo", true)),
        );
    }

    #[test]
    fn resolve_preserves_non_case_backslash() {
        // ケースフラグ以外のバックスラッシュ列はそのまま残る
        assert_eq!(
            SearchHighlight::resolve("a\\.b", false, false),
            Some(hl("a\\.b", true)),
        );
    }

    // ---- match_spans: リテラル・非重複・バイト境界 ----
    #[test]
    fn spans_case_sensitive_literal() {
        let h = SearchHighlight::resolve("foo", false, false).unwrap();
        let text = "foobar foo";
        let spans = h.match_spans(text);
        assert_eq!(spans, vec![(0, 3), (7, 10)]);
        assert_eq!(&text[spans[0].0..spans[0].1], "foo");
        assert_eq!(&text[spans[1].0..spans[1].1], "foo");
    }

    #[test]
    fn spans_case_insensitive_preserves_original_case() {
        let h = SearchHighlight::resolve("foo", true, false).unwrap();
        assert!(!h.case_sensitive);
        let text = "FOO Foo foo";
        let spans = h.match_spans(text);
        assert_eq!(spans, vec![(0, 3), (4, 7), (8, 11)]);
        // 返るスライスは元テキストのケース。小文字化したパターンではない
        let matched: Vec<&str> = spans.iter().map(|&(s, e)| &text[s..e]).collect();
        assert_eq!(matched, vec!["FOO", "Foo", "foo"]);
    }

    #[test]
    fn spans_non_overlapping() {
        let h = SearchHighlight::resolve("aa", false, false).unwrap();
        // 非重複: (1,3) は出さない
        assert_eq!(h.match_spans("aaaa"), vec![(0, 2), (2, 4)]);
    }

    #[test]
    fn spans_empty_text() {
        let h = SearchHighlight::resolve("foo", false, false).unwrap();
        assert_eq!(h.match_spans(""), Vec::<(usize, usize)>::new());
    }

    #[test]
    fn spans_multibyte_boundaries() {
        let h = SearchHighlight::resolve("abc", true, false).unwrap();
        let text = "あabcあ"; // あ = 3バイト
        let spans = h.match_spans(text);
        assert_eq!(spans, vec![(3, 6)]);
        assert_eq!(&text[spans[0].0..spans[0].1], "abc");
    }

    #[test]
    fn spans_case_insensitive_multibyte_letter() {
        // é(U+00E9) と É(U+00C9) は char::to_lowercase で一致 → マッチする
        let h = SearchHighlight::resolve("é", true, false).unwrap();
        assert!(!h.case_sensitive);
        let text = "xÉy"; // É = 2バイト
        let spans = h.match_spans(text);
        assert_eq!(spans, vec![(1, 3)]);
        assert_eq!(&text[spans[0].0..spans[0].1], "É");
    }
}
