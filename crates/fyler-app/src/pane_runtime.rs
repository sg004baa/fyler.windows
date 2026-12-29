//! 複数paneのセッション所有とイベント配線。

#[cfg(any(windows, test))]
mod external;
mod workspaces;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::Context;
use fyler_core::editor::{EditorCommand, EditorEngine, EditorEvent, FoldOp, MessageKind};
use fyler_core::feedback::{FeedbackPayload, validate_body};
use fyler_core::gitstatus::GitBadge;
use fyler_core::grammar::PrefixParse;
use fyler_core::id::{EntryId, IdAllocator};
use fyler_core::keymap::{
    BindingTarget, EditorAction, HelpEntry, HelpSection, KeyBinding, KeySequence,
};
use fyler_core::options::SortKey;
use fyler_core::pane::{FocusDirection, PaneAction, PaneId, PaneLayout, SplitDirection};
use fyler_core::path::TreePath;
use fyler_core::plan::OperationPlan;
use fyler_core::report::{ApplyProgress, CommitReport, OpOutcome, OpResult};
use fyler_core::shell_menu::ShellSelection;
use fyler_core::transfer::{DragOutcome, DropEffect, ImportPlan, TransferKind};
use fyler_core::tree::{BaselineTree, EntryKind};
use fyler_core::undo::UndoTransaction;
use fyler_core::{StartupWindow, WindowGeometry};
use fyler_engine_nvim::{NvimConfig, NvimEngine};
use fyler_fsops::scan::ScanOptions;
use fyler_fsops::watch::{FsWatcher, WatchEvent};
use fyler_gui::app::{
    FeedbackResultKind, GuiAction, GuiEvent, GuiOptions, PickerAction, TreeContextItem,
    TreeRowClickKind,
};
use fyler_gui::confirm::ConfirmChoice;

use super::drag_flow::{self, CleanupChoiceResult, DragOutController, DragOutFlowResult};
use super::extract_flow::{
    self, ArchivePlan, ArchiveRun, ExtractController, ExtractFlowResult, ExtractPreflightOwner,
};
use super::feedback::{FeedbackOutcome, resolve_endpoint, send_feedback};
use super::import_flow::{self, ImportController, ImportFlowResult};
use super::nvim_locate;
use super::picker::{ActivePicker, CatalogService, FilenameIndexStartupGuard, PickerSearchWorker};
use super::save_flow::{FoldResult, SaveController, SaveFlowResult};
use super::save_host;
use super::session::{self, SessionPane, SessionState};
use super::shell_host::{self, Dialog};
use super::transfer_flow::{
    TransferController, TransferFlowResult, TransferPaneState, build_plan, destination_directory,
    resolve_selection, resolve_target, start_rejection,
};
use super::{
    ActivateOutcome, AppEvent, BookmarkResolution, GitRefresher, after_root_change,
    bookmark_list_message, default_root, dir_size_message, format_drive_paths,
    handle_activate_line, handle_begin_name_edit, handle_clipboard_copy_or_cut,
    handle_create_shortcut, handle_external_change, handle_mark_for_deletion, handle_open_as_admin,
    handle_open_file_picker, handle_open_terminal, handle_picker_select, handle_yank_path,
    normalize_root, parse_sort_query, resolve_bookmark_query, resolve_cd_target, send_gui_message,
    send_save_result, send_view_state, sort_state_message, tree_edit_rejection,
};
use super::{undo_format, undo_journal};
use crate::queue_stats::{CountingSender, QueueGauge};

pub(super) const MAX_PANES: usize = 4;

pub(super) struct EjectPlan {
    device: fyler_fsops::eject::Removal,
    roots: BTreeMap<PaneId, PathBuf>,
    affected: BTreeSet<PaneId>,
}

impl EjectPlan {
    fn prepare(owner: PaneId, roots: BTreeMap<PaneId, PathBuf>) -> anyhow::Result<Self> {
        let root = roots.get(&owner).context("The source pane has closed")?;
        let device = fyler_fsops::eject::Removal::capture(root)?;
        let affected = roots
            .iter()
            .map(|(&id, root)| Ok(device.affects(root)?.then_some(id)))
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<BTreeSet<_>>();
        anyhow::ensure!(affected.contains(&owner), "The source pane changed storage");
        Ok(Self {
            device,
            roots,
            affected,
        })
    }

    fn matches(&self, panes: &BTreeMap<PaneId, PaneSession>) -> bool {
        panes.len() == self.roots.len()
            && panes
                .iter()
                .all(|(id, pane)| self.roots.get(id) == Some(&pane.root))
    }
}

fn available_for_navigation(pane: &PaneSession) -> bool {
    let snapshot = pane.engine.snapshot();
    !pane.crashed
        && !pane.save_controller.is_offline()
        && !pane.save_controller.filtered()
        && pane.offline_scan.is_none()
        && pane.save_controller.is_idle()
        && !snapshot.dirty
        && snapshot.mode == fyler_core::editor::Mode::Normal
}

struct PendingShellQuery {
    running: u64,
    latest: Option<(u64, ShellSelection)>,
}

/// 1 paneが独立所有する実行状態。
struct PaneSession {
    tab: fyler_core::pane::TabDetails,
    nvim: Arc<NvimEngine>,
    id: PaneId,
    root: PathBuf,
    engine: Arc<dyn EditorEngine>,
    save_controller: SaveController,
    watcher: Option<FsWatcher>,
    watch_tx: mpsc::Sender<WatchEvent>,
    watch_degraded: bool,
    offline_scan: Option<Arc<()>>,
    next_offline_retry: Option<std::time::Instant>,
    offline_retry_delay: Duration,
    git_badges: HashMap<EntryId, GitBadge>,
    raw_git_statuses: HashMap<PathBuf, GitBadge>,
    git_branch: Option<String>,
    deferred_changes: BTreeSet<PathBuf>,
    undo_slot: Option<UndoTransaction>,
    crashed: bool,
    restoration_warnings: Vec<String>,
    unavailable: Option<SessionPane>,
    history: NavigationHistory,
    /// カーソル行dirサイズ計算(issue #38フォローアップ、案B)で完了済みの
    /// 上書きoverlay。baselineが変わる操作でクリアする(古いサイズを残さない)。
    computed_dir_sizes: HashMap<EntryId, u64>,
    /// 実行中のdir sizeジョブ(pane毎に同時1本まで)。再要求・root変更・refresh・
    /// pane close・shutdownでキャンセルする。
    dir_size_job: Option<DirSizeJob>,
    /// 現在のrootが、dirを指すsymlinkをEnter/gdで追従して入った場所かどうか。
    /// `NavigateParent`の意味論をhistory backへ切り替える判定に使う
    /// (`finish_session_root_change`が`RootChangeIntent`に応じて更新する)。
    root_entered_via_link: bool,
    /// config由来の既定ソート`(key, reverse)`。pane作成時に渡され、Downloads既知
    /// フォルダの自動既定を適用しないルートで使う基準値(root変更時も参照する)。
    config_sort: (SortKey, bool),
    /// このpaneで`:sort`が明示実行されたか。`true`のときはDownloadsの自動既定を
    /// 適用しない(ユーザー指定が勝つ)。セッション中はsticky(root変更でクリアしない)。
    sort_explicit: bool,
}

/// [`PaneSession::dir_size_job`] の1エントリ。完了イベントの`cancel`との
/// ポインタ一致で「まだ有効な結果か」を判定する(再要求でsupersedeされた
/// 完了を無視するため)。
struct DirSizeJob {
    cancel: Arc<AtomicBool>,
}

/// pane別navigation historyの1エントリ。root変更前の地点を表す。
///
/// sort/hiddenはpane state側に属し、entry毎に複製しない(session全体で共有)。
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryEntry {
    /// 離れる時点の表示ルート絶対path。
    root: PathBuf,
    /// このrootへ戻った時にカーソルを合わせるトップレベルエントリ名。
    /// `NavigateParent`の子復元と同じ機構(`SaveController::find_top_level_line`)で使う。
    cursor_target: Option<OsString>,
    /// このrootへ戻った時に復元するcollapsed dir(root相対path基準)。
    collapsed: Vec<TreePath>,
    /// このentryを離れた時点で、そのrootがsymlink追従で入った場所だったか。
    /// history back/forwardで戻る際、`PaneSession::root_entered_via_link`へ
    /// そのまま復元する(link先rootへの往復で`<BS>`=戻る挙動を保持するため)。
    entered_via_link: bool,
}

/// pane毎のback/forward navigation history(純粋ロジック)。
///
/// 上限pane毎100件。back/forwardスタックの隣接末尾が同一rootならpushしない
/// (連続重複除去)。
#[derive(Debug, Default)]
struct NavigationHistory {
    back: VecDeque<HistoryEntry>,
    forward: VecDeque<HistoryEntry>,
}

const NAVIGATION_HISTORY_CAP: usize = 100;

impl NavigationHistory {
    fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// 通常のroot変更(NavigateInto/NavigateParent/:cd/bookmark/recent/drive)成功時、
    /// 遷移前の地点をbackへ積みforwardをclearする。backの末尾と同一rootなら積まない。
    fn record_normal(&mut self, from: HistoryEntry) {
        if self.back.back().is_none_or(|top| top.root != from.root) {
            push_capped(&mut self.back, from);
        }
        self.forward.clear();
    }

    /// back navigation成功時、遷移前の地点をforwardへ積む。popは呼び出し元が先に行う。
    fn record_history_back(&mut self, from: HistoryEntry) {
        push_capped(&mut self.forward, from);
    }

    /// forward navigation成功時、遷移前の地点をbackへ積む。popは呼び出し元が先に行う。
    fn record_history_forward(&mut self, from: HistoryEntry) {
        push_capped(&mut self.back, from);
    }

    /// backスタックから直近のentryを取り出す。無効なentryは呼び出し元が
    /// 通知して捨てるだけでよく、このスタックへ戻さない。
    fn pop_back(&mut self) -> Option<HistoryEntry> {
        self.back.pop_back()
    }

    fn pop_forward(&mut self) -> Option<HistoryEntry> {
        self.forward.pop_back()
    }

    /// gateで拒否された等、実際には移動しなかった場合にpopしたentryを戻す。
    /// popとの対で使う。capは既にpop前に満たしていたので再チェック不要。
    fn restore_back(&mut self, entry: HistoryEntry) {
        self.back.push_back(entry);
    }

    fn restore_forward(&mut self, entry: HistoryEntry) {
        self.forward.push_back(entry);
    }
}

fn push_capped(stack: &mut VecDeque<HistoryEntry>, entry: HistoryEntry) {
    stack.push_back(entry);
    if stack.len() > NAVIGATION_HISTORY_CAP {
        stack.pop_front();
    }
}

/// app全体で同時に1本だけ実行する列挙workerの所有状態。
struct LoaderOwner {
    pane_id: PaneId,
    root: PathBuf,
    kind: LoaderKind,
    cancel: Arc<AtomicBool>,
}

/// root変更要求の意図。History Back/Forwardは通常navigateと異なるhistory更新と
/// collapsed復元を行うため、loader経由の2相(request→gate→worker→再ゲート→swap)を
/// 跨いでLoaderKindへ保持し、完了時(finish_session_root_change)に参照する。
#[derive(Debug, Clone, PartialEq, Eq)]
enum RootChangeIntent {
    /// gd/^/:cd/bookmark/recent/drive等の通常のroot変更。
    Normal,
    /// Same navigation/history semantics, but present the pending scan in the footer.
    #[cfg_attr(not(any(all(windows, target_env = "msvc"), test)), allow(dead_code))]
    Anchor,
    Indexed {
        target: Box<fyler_core::editor::IndexedLocation>,
        edit: Option<(fyler_core::editor::IndexedEdit, u64)>,
    },
    #[cfg(any(windows, test))]
    External {
        location: crate::launch::Location,
        changedtick: u64,
    },
    /// dirを指すsymlinkをEnter/gdで追従して入った(`Normal`と同じhistory記録だが、
    /// 到達先で`PaneSession::root_entered_via_link`を立てる)。
    FollowLink,
    /// `:back` / `Ctrl+P`によるhistory back navigation。
    HistoryBack {
        collapsed: Vec<TreePath>,
        entered_via_link: bool,
    },
    /// `:forward` / `Ctrl+N`によるhistory forward navigation。
    HistoryForward {
        collapsed: Vec<TreePath>,
        entered_via_link: bool,
    },
}

enum LoaderKind {
    Root {
        cursor_target: Option<OsString>,
        intent: RootChangeIntent,
        /// scanに使ったソート設定。ルート確定時に同じ値をSaveControllerへ適用し、
        /// scan時と表示時のずれ(二重計算)を防ぐ。
        scan_options: ScanOptions,
    },
    Directory {
        dir: TreePath,
        line: usize,
    },
    Recursive {
        dirs: Vec<TreePath>,
        line: usize,
        op: FoldOp,
    },
    PickerReveal {
        target: TreePath,
        action: fyler_gui::app::PickerAction,
        dir: TreePath,
    },
}

impl LoaderOwner {
    fn loads_directory(&self) -> bool {
        !matches!(self.kind, LoaderKind::Root { .. })
    }

    // Describes ownership of the existing dialog protocol, even when a
    // navigation scan is presented quietly in the footer.
    fn owns_loader_dialog(&self) -> bool {
        !matches!(
            self.kind,
            LoaderKind::Directory { .. } | LoaderKind::PickerReveal { .. }
        )
    }
}

/// Explorerは`Downloads`既知フォルダを更新日時の降順で既定表示する。ルートがその
/// 既知フォルダなら既定ソートを`date`降順`(SortKey::Date, true)`にし、それ以外は
/// `config_default`をそのまま使う。
///
/// `root`・`downloads`はいずれも[`normalize_root`]済みの絶対パス前提。既知フォルダ解決
/// だけがプラットフォーム依存で、`downloads`が`None`(非Windows / 解決失敗)なら常に
/// `config_default`を返す。パス比較はWindowsで大小無視、非Windowsで厳密一致とし、
/// 比較ロジックはこの関数(と補助の[`root_paths_equal`])に閉じ込める。
fn default_sort_for_root(
    root: &Path,
    downloads: Option<&Path>,
    config_default: (SortKey, bool),
) -> (SortKey, bool) {
    match downloads {
        Some(downloads) if root_paths_equal(root, downloads) => (SortKey::Date, true),
        _ => config_default,
    }
}

/// [`default_sort_for_root`]専用のルートパス比較。Windowsは大小無視(NTFSの既定の
/// 大小無視挙動に合わせる)、非Windowsは厳密一致。
///
/// `normalize_root`は[`std::path::absolute`]なので末尾の区切りや重複区切りが残り得る
/// (`C:\Users\me\Downloads\`)。文字列比較ではこれを取り逃すため、component単位で比較する。
fn root_paths_equal(a: &Path, b: &Path) -> bool {
    let mut left = a.components();
    let mut right = b.components();
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(left), Some(right)) => {
                if !components_equal(left, right) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

#[cfg(windows)]
fn components_equal(left: Component<'_>, right: Component<'_>) -> bool {
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

#[cfg(not(windows))]
fn components_equal(left: Component<'_>, right: Component<'_>) -> bool {
    left == right
}

/// pane作成・root変更で使う、最終的な[`ScanOptions`]を決める配線用ヘルパ。
///
/// `sort_explicit`(このpaneで`:sort`が明示実行された)なら`base`をそのまま使い、
/// そうでなければ[`default_sort_for_root`]でDownloadsの自動既定を適用して`key`/`reverse`
/// だけ差し替える(`show_hidden`/`sort`は維持)。scan時と表示確定時で同じ結果を得るため、
/// この関数を単一の決定点として両者から呼ぶ。
fn resolve_scan_options(
    sort_explicit: bool,
    base: ScanOptions,
    root: &Path,
    downloads: Option<&Path>,
    config_sort: (SortKey, bool),
) -> ScanOptions {
    if sort_explicit {
        return base;
    }
    let (key, reverse) = default_sort_for_root(root, downloads, config_sort);
    ScanOptions {
        key,
        reverse,
        ..base
    }
}

#[allow(clippy::too_many_arguments)]
fn create_pane(
    runtime: &tokio::runtime::Handle,
    id: PaneId,
    root: PathBuf,
    nvim_exe: &Path,
    bindings: &[KeyBinding],
    scan_options: ScanOptions,
    config_sort: (SortKey, bool),
    sort_explicit: bool,
    shared_ids: Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    nvim_diagnostics: Option<&[String]>,
    restored: Option<&SessionPane>,
) -> anyhow::Result<PaneSession> {
    // Downloads既知フォルダの自動既定を適用する(明示`:sort`されていないpaneのみ)。
    // 以降のscanとSaveControllerの両方でこの同一値を使い、二重計算を避ける。
    let scan_options = resolve_scan_options(
        sort_explicit,
        scan_options,
        &root,
        fyler_fsops::known_folders::downloads_dir(),
        config_sort,
    );
    // Keep Neovim initialization serialized even when an indexed
    // destination is being prepared off the owner loop. Slow filesystem
    // enumeration and watcher setup must not hold this gate.
    static INIT: Mutex<()> = Mutex::new(());
    let init = INIT
        .lock()
        .map_err(|_| anyhow::anyhow!("Neovim initialization lock is poisoned"))?;
    let engine_config = NvimConfig {
        nvim_exe: nvim_exe.to_path_buf(),
        root: root.clone(),
        bindings: bindings.to_vec(),
    };
    let engine_start = if cfg!(all(windows, target_env = "msvc")) {
        runtime.block_on(NvimEngine::start_with_grid(engine_config, 100, 30))
    } else {
        runtime.block_on(NvimEngine::start(engine_config))
    };
    drop(init);
    let (engine, mut engine_events) = engine_start
        .map_err(|error| {
            let Some(diagnostics) = nvim_diagnostics else {
                return error;
            };
            error.context(format!(
                "Failed to start Neovim.\nSearch results:\n{}\n\nReinstall fyler, install Neovim and add it to PATH, or specify the executable with FYLER_NVIM_EXE.",
                diagnostics.join("\n")
            ))
        })?;
    let mut restoration_warnings = Vec::new();
    let mut unavailable = None;
    let baseline = {
        let scanned = fyler_fsops::scan::scan_baseline_shallow_cancellable_with(
            &root,
            |_| {
                let mut ids = shared_ids
                    .lock()
                    .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
                Ok(ids.allocate())
            },
            &scan_options,
            |_| {},
            &AtomicBool::new(false),
        )
        .and_then(|value| value.context("New pane scan was stopped"));
        let mut baseline = match scanned {
            Ok(baseline) => baseline,
            Err(error) if restored.is_some() => {
                unavailable = restored.cloned();
                restoration_warnings.push(format!(
                    "{} is unavailable: {error:#}. :refresh to open that path again, or :cd to choose another folder.", root.display()));
                BaselineTree::new(&root)
            }
            Err(error) => return Err(error),
        };
        if let Some(restored) = restored {
            let mut ids = shared_ids
                .lock()
                .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
            let mut expanded = restored.expanded.clone();
            expanded.sort_by_key(TreePath::depth);
            for directory in expanded {
                if !baseline.is_unloaded(&directory) {
                    continue;
                }
                match fyler_fsops::scan::load_directory(
                    &root,
                    &directory,
                    &mut ids,
                    &baseline,
                    &scan_options,
                ) {
                    Ok(loaded) => baseline = loaded,
                    Err(error) => restoration_warnings.push(format!(
                        "Could not restore expanded folder {}: {error:#}",
                        directory
                    )),
                }
            }
        }
        baseline
    };
    let save_engine: Arc<dyn EditorEngine> = engine.clone();
    let mut save_controller = SaveController::new_shared_with_scan_options(
        root.clone(),
        shared_ids,
        baseline,
        Arc::clone(&save_engine),
        scan_options,
    );
    if let Some(restored) = restored {
        save_controller.restore_collapsed_paths(&restored.collapsed);
    } else {
        save_controller.collapse_all_dirs();
    }
    engine.set_initial_lines(save_controller.visible_lines())?;
    if let Some(cursor_line) = restored
        .and_then(|restored| restored.cursor.as_ref())
        .and_then(|cursor| save_controller.visible_line_for_path(cursor))
    {
        engine.send(EditorCommand::SetCursorLine(cursor_line))?;
    }

    // scanと初期行投入が成功した後にwatcherを作る。ここまでのどこかが失敗すれば
    // sessionを返さず、生成済みengineもdropされる。
    let (watch_tx, watch_rx) = mpsc::channel();
    let watcher = if unavailable.is_some() {
        save_controller.enter_offline("Restored location unavailable".into());
        None
    } else {
        match fyler_fsops::watch::watch(&root, watch_tx.clone()) {
            Ok(watcher) => Some(watcher),
            Err(error) if restored.is_some() => {
                restoration_warnings.push(format!(
                    "Cannot watch {}: {error:#}. Use :refresh to retry.",
                    root.display()
                ));
                None
            }
            Err(error) => return Err(error),
        }
    };

    let editor_event_tx = app_event_tx.clone();
    thread::Builder::new()
        .name(format!("fyler-engine-events-{id}"))
        // blocking_recvからapp channelへ転送するだけの非再帰ループ。
        .stack_size(256 * 1024)
        .spawn(move || {
            while let Some(event) = engine_events.blocking_recv() {
                if editor_event_tx.send(AppEvent::Editor(id, event)).is_err() {
                    return;
                }
            }
        })
        .map_err(|error| anyhow::anyhow!("Failed to start editor event forwarding: {error}"))?;

    let watch_event_tx = app_event_tx.clone();
    thread::Builder::new()
        .name(format!("fyler-watch-events-{id}"))
        // recvからapp channelへ転送するだけの非再帰ループ。
        .stack_size(256 * 1024)
        .spawn(move || {
            while let Ok(event) = watch_rx.recv() {
                let event = match event {
                    WatchEvent::Changed(change) => AppEvent::ExternalChange(id, change),
                    WatchEvent::Degraded(error) => AppEvent::WatchDegraded(id, error),
                };
                if watch_event_tx.send(event).is_err() {
                    return;
                }
            }
        })
        .map_err(|error| {
            anyhow::anyhow!("Failed to start file watcher event forwarding: {error}")
        })?;

    Ok(PaneSession {
        tab: restored.map(|s| s.tab.clone()).unwrap_or_default(),
        nvim: engine,
        id,
        root,
        engine: save_engine,
        save_controller,
        watch_degraded: watcher.is_none(),
        watcher,
        watch_tx,
        unavailable,
        offline_scan: None,
        next_offline_retry: None,
        offline_retry_delay: Duration::from_secs(5),
        git_badges: HashMap::new(),
        raw_git_statuses: HashMap::new(),
        git_branch: None,
        deferred_changes: BTreeSet::new(),
        undo_slot: None,
        crashed: false,
        restoration_warnings,
        history: NavigationHistory::default(),
        computed_dir_sizes: HashMap::new(),
        dir_size_job: None,
        root_entered_via_link: false,
        config_sort,
        sort_explicit,
    })
}

fn help_entries(bindings: &[KeyBinding]) -> Vec<HelpEntry> {
    let mut actions = Vec::<(EditorAction, Vec<String>)>::new();
    let mut keys_entries = Vec::<HelpEntry>::new();
    for binding in bindings {
        match &binding.target {
            BindingTarget::Action(action) => {
                if let Some((_, sequences)) =
                    actions.iter_mut().find(|(existing, _)| existing == action)
                {
                    sequences.push(binding.sequence.to_string());
                } else {
                    actions.push((*action, vec![binding.sequence.to_string()]));
                }
            }
            BindingTarget::Keys(keys) => {
                keys_entries.push(HelpEntry {
                    section: HelpSection::Custom,
                    command: binding.sequence.to_string(),
                    description: format!("Feed keys: {keys}"),
                });
            }
        }
    }
    let mut entries = actions
        .into_iter()
        .map(|(action, sequences)| HelpEntry {
            section: action.help_section(),
            command: sequences.join(" / "),
            description: action.description().to_owned(),
        })
        .collect::<Vec<_>>();
    entries.extend(keys_entries);
    entries.extend([
        HelpEntry {
            section: HelpSection::Find,
            command: "in:. / under:folder".into(),
            description: "Search direct children / recursively".into(),
        },
        HelpEntry {
            section: HelpSection::Find,
            command: "workspace:".into(),
            description: "Search open pane roots".into(),
        },
        HelpEntry {
            section: HelpSection::Find,
            command: "path:".into(),
            description: "Match relative paths".into(),
        },
        HelpEntry {
            section: HelpSection::Tabs,
            command: ":FylerTab".into(),
            description: "Directory: open / background / split / vsplit / window".into(),
        },
        HelpEntry {
            section: HelpSection::Tabs,
            command: ":FylerTab goto N / ratio 20..80".into(),
            description: "Go to tab N / set pane ratio".into(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":FylerExplorer".into(),
            description: "Inspect Explorer integration and recovery options".into(),
        },
        HelpEntry {
            section: HelpSection::Files,
            command: ":w".to_owned(),
            description: "Save changes".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Navigation,
            command: ":cd".to_owned(),
            description: "Change root".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Navigation,
            command: ":b".to_owned(),
            description: "Bookmarks / Recent roots".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":terminal".to_owned(),
            description: "Open terminal here".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Files,
            command: ":admin".to_owned(),
            description: "Open as administrator".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Files,
            command: ":shortcut".to_owned(),
            description: "Create shortcut".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Files,
            command: ":extract".to_owned(),
            description: "Extract a .zip archive here".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":feedback".to_owned(),
            description: "Send anonymous feedback".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":config".to_owned(),
            description: "Open the user configuration file".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Files,
            command: ":refresh".to_owned(),
            description: "Refresh the file list".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":reload".to_owned(),
            description: "Reload configuration".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":q".to_owned(),
            description: "Close the application".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":max".to_owned(),
            description: "Maximize the window".to_owned(),
        },
        HelpEntry {
            section: HelpSection::Application,
            command: ":min".to_owned(),
            description: "Minimize the window".to_owned(),
        },
    ]);
    entries
}

fn make_gui_options(config: &super::config::Config) -> GuiOptions {
    GuiOptions {
        confirm_detail: config.confirm_detail,
        font_path: config.font.clone(),
        help_entries: help_entries(&config.bindings),
        dock_focus_bindings: config
            .bindings
            .iter()
            .filter(|binding| {
                binding.target == BindingTarget::Action(EditorAction::ToggleDockFocus)
            })
            .map(|binding| KeySequence(binding.sequence.0.clone()))
            .collect(),
        anchor_bindings: config
            .bindings
            .iter()
            .filter(|binding| binding.target == BindingTarget::Action(EditorAction::ToggleAnchor))
            .map(|binding| binding.sequence.clone())
            .collect(),
        bookmarks: config.bookmarks.clone(),
        recent_roots: super::config::load_recent_roots(),
        drives: fyler_fsops::drives::list_drives(),
        statusline_left: config.statusline_left.clone(),
        statusline_right: config.statusline_right.clone(),
    }
}

fn config_reload_pane_rejection(
    crashed: bool,
    offline: bool,
    dirty: bool,
    idle: bool,
) -> Option<&'static str> {
    if crashed {
        Some("Cannot reload configuration while a pane is crashed")
    } else if offline {
        Some("Cannot reload configuration while a pane is offline")
    } else if dirty {
        Some("Buffer has unsaved changes; save or discard before reloading configuration")
    } else if !idle {
        Some("Cannot reload configuration while a pane operation is in progress")
    } else {
        None
    }
}

fn config_reload_rejection(
    panes: &BTreeMap<PaneId, PaneSession>,
    globally_busy: bool,
) -> Option<&'static str> {
    if globally_busy {
        return Some("Cannot reload configuration while another operation is in progress");
    }
    panes.values().find_map(|session| {
        config_reload_pane_rejection(
            session.crashed,
            session.save_controller.is_offline(),
            session.engine.snapshot().dirty,
            session.save_controller.is_idle(),
        )
    })
}

fn should_restore_session(explicit_root: bool, restore_session: bool) -> bool {
    !explicit_root && restore_session
}

/// window geometryはpane session復元のゲート([`should_restore_session`])から独立
/// して常に読み込む。pane復元が無効(明示root起動や`restore_session=false`)でも、
/// 直前に保存されたwindow位置・サイズ・maximizedはそのまま使う。
fn resolve_initial_window(loaded_session: Option<&SessionState>) -> Option<WindowGeometry> {
    loaded_session.and_then(|session| session.window)
}

/// 保存されたwindow geometryをGUI起動用の[`fyler_core::StartupWindow`]へ変換する。
/// 保存先モニタが切断されている場合はオフスクリーンガードで位置を捨て、
/// サイズ・maximizedだけ復元する(DESIGN.md「オフスクリーンガード」)。
fn resolve_startup_window(geometry: Option<WindowGeometry>) -> Option<StartupWindow> {
    geometry.map(|geometry| StartupWindow {
        geometry,
        apply_position: window_position_is_onscreen(geometry),
    })
}

#[cfg(windows)]
fn window_position_is_onscreen(geometry: WindowGeometry) -> bool {
    !fyler_fsops::display::is_offscreen(geometry.physical_outer_rect())
}

#[cfg(not(windows))]
fn window_position_is_onscreen(_geometry: WindowGeometry) -> bool {
    // オフスクリーン判定はWindows専用API(`MonitorFromRect`)に依存し、
    // `fyler_fsops::display`はcfg(windows)限定でしか存在しない。fylerは
    // Windows専用アプリのため非Windows向けの実行パスは存在せず、常に
    // 保存位置をそのまま使ってよい。
    true
}

fn capture_session(
    panes: &BTreeMap<PaneId, PaneSession>,
    layout: PaneLayout,
    active: PaneId,
    window: Option<WindowGeometry>,
) -> SessionState {
    let panes = panes
        .iter()
        .map(|(id, pane)| {
            if let Some(saved) = &pane.unavailable {
                return (
                    *id,
                    SessionPane {
                        tab: pane.tab.clone(),
                        ..saved.clone()
                    },
                );
            }
            let snapshot = pane.engine.snapshot();
            let cursor = pane
                .save_controller
                .resolve_line(&snapshot.lines, snapshot.cursor.line)
                .map(|(path, _)| path);
            let (collapsed, expanded) = pane.save_controller.session_directory_state();
            (
                *id,
                SessionPane {
                    tab: pane.tab.clone(),
                    root: pane.root.clone(),
                    cursor,
                    collapsed,
                    expanded,
                    scan_options: pane.save_controller.scan_options(),
                },
            )
        })
        .collect();
    SessionState {
        layout,
        active,
        panes,
        secondary: None,
        window,
    }
}

pub(super) fn run() -> anyhow::Result<()> {
    let paths: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(windows)]
    {
        use crate::launch_broker::{self, Instance};
        let mode = paths.first().and_then(|path| path.to_str());
        if mode == Some(launch_broker::EXPLORER_REVEAL) {
            return launch_broker::reveal_here(&paths[1..]);
        }
        let from_shell = mode == Some(launch_broker::SHELL_OPEN);
        let paths = if from_shell {
            launch_broker::checked_shell_paths(&paths[1..])?
        } else {
            paths
        };
        // Only copy the non-path command classification before moving paths.
        let mode = if from_shell {
            None
        } else {
            paths.first().and_then(|path| path.to_str())
        };
        if mode == Some(launch_broker::EXIT_RESIDENT) && paths.len() == 1 {
            return launch_broker::exit_resident();
        }
        let only_resident = mode == Some(launch_broker::START_RESIDENT) && paths.len() == 1;
        let elevated = fyler_fsops::privilege::is_elevated()?;
        anyhow::ensure!(
            !from_shell || !elevated,
            "Shell handler will not start an elevated desktop"
        );
        let can_reside = cfg!(target_env = "msvc") && !elevated;
        if only_resident && !(can_reside && super::config::load().0.keep_running) {
            // Opting into logon startup never implicitly enables residency.
            return Ok(());
        }
        if elevated {
            return run_session(super::launch::Request::resolve(paths, MAX_PANES)?, None);
        }
        let broker = match launch_broker::start(&paths, only_resident, from_shell)? {
            Instance::Forwarded => return Ok(()),
            Instance::Owner(broker) => broker,
        };
        let first = if only_resident {
            broker
                .next(super::config::load().0.win_e_while_running)?
                .map(|envelope| envelope.request)
        } else {
            match super::launch::Request::resolve(paths.iter().cloned(), MAX_PANES) {
                Ok(request) => Some(Ok(request)),
                Err(error) if from_shell => {
                    launch_broker::reveal_later(&paths).with_context(|| format!("{error:#}"))?;
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        };
        let mut next = first;
        while let Some(launch) = next {
            let result = launch
                .map_err(anyhow::Error::msg)
                .and_then(|request| run_session(request, Some(&broker)));
            // Default after closing the last window is still process exit.
            if !can_reside || !super::config::load().0.keep_running {
                return result;
            }
            if let Err(error) = result {
                super::report_startup_error(&error);
            }
            next = broker
                .next(super::config::load().0.win_e_while_running)?
                .map(|envelope| envelope.request);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    run_session(super::launch::Request::resolve(paths, MAX_PANES)?)
}

fn run_session(
    launch: super::launch::Request,
    #[cfg(windows)] broker: Option<&crate::launch_broker::Broker>,
) -> anyhow::Result<()> {
    // 一回性イベントを落とさないためunboundedのまま保ち、滞留は計測する。
    let app_event_gauge = Arc::new(QueueGauge::new());
    let (app_event_inner_tx, app_event_rx) = mpsc::channel();
    let app_event_tx = CountingSender::new(app_event_inner_tx, Arc::clone(&app_event_gauge));

    // The broker already owns election. Attaching this session only installs
    // its event channel, not a second listener or a second management owner.
    #[cfg(windows)]
    let desktop = broker.map(|b| b.attach(app_event_tx.clone())).transpose()?;
    let explicit = !launch.locations.is_empty();
    let fallback_root = normalize_root(&default_root()?)?;
    let (config, config_warnings) = super::config::load();
    let mut startup_warnings = launch.warnings.clone();
    let loaded_session = match session::load() {
        Ok(session) => {
            startup_warnings.extend(session.warning);
            session.state
        }
        Err(error) => {
            startup_warnings.push(format!(
                "Could not restore the previous session; starting with one pane: {error:#}"
            ));
            None
        }
    };
    // window geometryはpane session復元のゲート(`should_restore_session`)から独立
    // して常に読み込む(明示root起動や`restore_session=false`でも位置は復元する)。
    // pane layout/rootの復元だけ従来どおりゲートする。
    let initial_window = resolve_initial_window(loaded_session.as_ref());
    let restored_session =
        loaded_session.filter(|_| should_restore_session(explicit, config.restore_session));
    let book = session::WindowBook::default();
    if let Ok(mut current) = book.primary.lock() {
        *current = restored_session
            .as_ref()
            .and_then(|s| s.window)
            .or(initial_window);
    }
    let window_geometry = book.primary.clone();
    #[cfg(all(windows, target_env = "msvc"))]
    let gui_book = book.clone();
    let startup_window = resolve_startup_window(
        restored_session
            .as_ref()
            .and_then(|s| s.window)
            .or(initial_window),
    );
    let mut feedback_endpoint = resolve_endpoint(
        config.feedback_url.as_deref(),
        option_env!("FYLER_FEEDBACK_URL"),
    );
    #[cfg(windows)]
    let mut external_open = config.external_open;
    #[cfg(windows)]
    let mut win_e_config = (config.win_e_while_running, config.win_e_open);
    #[cfg(windows)]
    let normal_desktop = broker.is_some();
    let mut picker_prefix = config.picker_prefix;
    let mut terminal_kind = config.terminal;
    let mut scan_options = ScanOptions {
        show_hidden: config.show_hidden,
        sort: config.sort,
        key: config.sort_key,
        reverse: config.sort_reverse,
    };
    // config由来のソート既定。Downloads自動既定を適用しないpane/rootで使う基準値。
    let mut config_sort = (config.sort_key, config.sort_reverse);
    let mut bindings = config.bindings.clone();
    let gui_options = make_gui_options(&config);
    let mut bookmarks = config.bookmarks.clone();
    let resolved_nvim = nvim_locate::resolve();
    let nvim_exe = resolved_nvim.path.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        // pane最大4個のnvim RPC非同期I/Oをホストする。CPU bound処理は載せない。
        .worker_threads(2)
        .enable_all()
        .build()?;

    let retry_event_tx = app_event_tx.clone();
    thread::Builder::new()
        .name("fyler-offline-retry".to_owned())
        // 5秒待機してtickを送るだけの非再帰ループ。
        .stack_size(256 * 1024)
        .spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(5));
                if retry_event_tx
                    .send(AppEvent::OfflineRetryTick {
                        storage_changed: false,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|error| anyhow::anyhow!("Failed to start offline retry ticker: {error}"))?;
    let shared_ids = Arc::new(Mutex::new(IdAllocator::new()));
    let mut startup_panes = BTreeMap::new();
    let (requested_layout, requested_active) = match &restored_session {
        Some(restored) => (restored.layout.clone(), restored.active),
        None => {
            let id = PaneId::new(1);
            (launch.layout().unwrap_or_else(|| PaneLayout::leaf(id)), id)
        }
    };
    for id in requested_layout.leaves() {
        let restored = restored_session
            .as_ref()
            .and_then(|session| session.panes.get(&id));
        let location = id
            .get()
            .checked_sub(1)
            .and_then(|index| launch.locations.get(index as usize));
        let requested_root = location
            .map(|l| l.root.as_path())
            .or_else(|| restored.map(|pane| pane.root.as_path()))
            .unwrap_or(&fallback_root);
        let candidate = requested_root.to_path_buf();
        let mut pane_options = restored.map_or(scan_options, |pane| pane.scan_options);
        pane_options.show_hidden |= location.is_some_and(|l| l.reveal_hidden);
        // 復元値がconfig既定と異なる場合のみ明示指定扱い(復元値が勝つ)。config既定と
        // 同じなら`:sort`されていないので、Downloadsの自動既定を適用する。
        let sort_explicit = restored
            .is_some_and(|pane| (pane.scan_options.key, pane.scan_options.reverse) != config_sort);
        let created = create_pane(
            runtime.handle(),
            id,
            candidate.clone(),
            &nvim_exe,
            &bindings,
            pane_options,
            config_sort,
            sort_explicit,
            Arc::clone(&shared_ids),
            &app_event_tx,
            Some(&resolved_nvim.diagnostics),
            restored,
        );
        match created {
            Ok(pane) => {
                if let Some(location) = location
                    && let Some(cmd) =
                        location.select_visible(&pane.save_controller, &mut startup_warnings)
                    && let Err(e) = pane.engine.send(cmd)
                {
                    startup_warnings.push(format!("Cannot select requested files: {e:#}"));
                }
                startup_panes.insert(id, pane);
            }
            Err(error) if explicit => {
                startup_warnings.push(format!("Cannot open {}: {error:#}", candidate.display()))
            }
            Err(error) if restored_session.is_some() => startup_warnings.push(format!(
                "Pane {id} could not be restored and was removed: {error:#}"
            )),
            Err(error) => return Err(error),
        }
    }
    if startup_panes.is_empty() {
        anyhow::ensure!(!explicit, "{}", startup_warnings.join("\n"));
        let id = PaneId::new(1);
        startup_panes.insert(
            id,
            create_pane(
                runtime.handle(),
                id,
                fallback_root.clone(),
                &nvim_exe,
                &bindings,
                scan_options,
                config_sort,
                false,
                Arc::clone(&shared_ids),
                &app_event_tx,
                Some(&resolved_nvim.diagnostics),
                None,
            )?,
        );
    }
    let available = startup_panes.keys().copied().collect::<BTreeSet<_>>();
    let initial_layout = session::retain_available_layout(&requested_layout, &available)
        .unwrap_or_else(|| PaneLayout::leaf(*available.first().expect("pane exists")));
    let initial_active = if available.contains(&requested_active) {
        requested_active
    } else {
        *initial_layout
            .leaves()
            .first()
            .expect("layout contains pane")
    };
    let next_pane_id = available
        .iter()
        .map(|id| id.get())
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let (journal, journal_warning) = match undo_journal::UndoJournal::open() {
        Ok(journal) => (Some(journal), None),
        Err(error) => (
            None,
            Some(format!(
                "Failed to open undo journal. File list saves are disabled: {error:#}"
            )),
        ),
    };
    let (pending_recovery, recovery_warning, recovery_waiting) = match &journal {
        Some(journal) => match journal.scan_on_startup() {
            Ok(entries) => (entries, None, false),
            Err(error) if undo_journal::UndoJournal::is_host_busy(&error) => (
                Vec::new(),
                Some(
                    "Waiting for the Operation Host to finish before reviewing recovery records"
                        .into(),
                ),
                true,
            ),
            Err(error) => (
                Vec::new(),
                Some(format!("Failed to scan undo journal at startup: {error:#}")),
                false,
            ),
        },
        None => (Vec::new(), None, false),
    };

    let (action_tx, action_rx) = mpsc::channel();
    let action_event_tx = app_event_tx.clone();
    let action_bridge = thread::Builder::new()
        .name("fyler-gui-actions".to_owned())
        // GUI actionをapp eventへ変換するだけの非再帰ループ。
        .stack_size(256 * 1024)
        .spawn(move || {
            while let Ok(action) = action_rx.recv() {
                let event = match action {
                    GuiAction::ZipKeepBoth(_pane) => {
                        #[cfg(windows)]
                        {
                            AppEvent::ZipKeepBoth(_pane)
                        }
                        #[cfg(not(windows))]
                        {
                            continue;
                        }
                    }
                    GuiAction::Confirm(choice) => AppEvent::Confirm(choice),
                    GuiAction::DiscardAndClose => AppEvent::DiscardAndClose,
                    GuiAction::Editor { pane_id, event } => AppEvent::Editor(pane_id, event),
                    GuiAction::LoaderCancel => AppEvent::LoaderCancel,
                    GuiAction::PickerSelect {
                        pane_id,
                        target,
                        action,
                    } => AppEvent::PickerSelect {
                        pane_id,
                        target,
                        action,
                    },
                    GuiAction::PickerQuery {
                        pane_id,
                        request_id,
                        query,
                    } => AppEvent::PickerQuery {
                        pane_id,
                        request_id,
                        query,
                    },
                    GuiAction::PickerClosed { pane_id } => AppEvent::PickerClosed(pane_id),
                    GuiAction::FeedbackSubmit { kind, body } => {
                        AppEvent::FeedbackSubmit { kind, body }
                    }
                    GuiAction::FeedbackClosed => AppEvent::FeedbackClosed,
                    GuiAction::FilesDropped {
                        pane_id,
                        line,
                        paths,
                        effect,
                        native_id,
                    } => AppEvent::FilesDropped {
                        pane_id,
                        line,
                        paths,
                        effect,
                        native_id,
                    },
                    GuiAction::ResolvePreview {
                        pane_id,
                        request,
                        revision,
                        line,
                    } => AppEvent::ResolvePreview {
                        pane_id,
                        request,
                        revision,
                        line,
                    },
                    GuiAction::DesktopReady => {
                        #[cfg(windows)]
                        {
                            AppEvent::DesktopReady
                        }
                        #[cfg(not(windows))]
                        {
                            continue;
                        }
                    }
                    GuiAction::RequestPaneFocus { pane_id } => AppEvent::RequestPaneFocus(pane_id),
                    GuiAction::TreeRowClicked {
                        pane_id,
                        line,
                        kind,
                    } => AppEvent::TreeRowClicked {
                        pane_id,
                        line,
                        kind,
                    },
                    GuiAction::ShellIconRequest(key) => AppEvent::ShellIconRequest(key),
                    GuiAction::TreeShellQuery {
                        pane_id,
                        selection,
                        request,
                    } => AppEvent::TreeShellQuery {
                        pane_id,
                        selection,
                        request,
                    },
                    GuiAction::TreeShellInvoke {
                        pane_id,
                        selection,
                        request,
                        index,
                    } => AppEvent::TreeShellInvoke {
                        pane_id,
                        selection,
                        request,
                        index,
                    },
                    GuiAction::TreeContextAction {
                        pane_id,
                        line,
                        item,
                    } => AppEvent::TreeContextAction {
                        pane_id,
                        line,
                        item,
                    },
                    GuiAction::TreeDragOut { pane_id, line } => {
                        AppEvent::TreeDragOut { pane_id, line }
                    }
                    GuiAction::TreeDragDrop {
                        source_pane,
                        source_line,
                        target_pane,
                        target_line,
                        copy,
                    } => AppEvent::TreeDragDrop {
                        source_pane,
                        source_line,
                        target_pane,
                        target_line,
                        copy,
                    },
                };
                if action_event_tx.send(event).is_err() {
                    return;
                }
            }
        })
        .map_err(|error| {
            anyhow::anyhow!("Failed to start confirmation result forwarding: {error}")
        })?;

    let gui_event_gauge = Arc::new(QueueGauge::new());
    let (gui_event_inner_tx, gui_event_rx) = mpsc::channel();
    let gui_event_tx = CountingSender::new(gui_event_inner_tx, Arc::clone(&gui_event_gauge));
    let picker_search = PickerSearchWorker::new(gui_event_tx.clone())?;
    for pane in startup_panes.values_mut() {
        gui_event_tx.send(GuiEvent::AddPane {
            pane_id: pane.id,
            engine: Arc::clone(&pane.engine),
            root: pane.root.clone(),
        })?;
        gui_event_tx.send(workspaces::details(pane))?;
        startup_warnings.append(&mut pane.restoration_warnings);
    }
    gui_event_tx.send(GuiEvent::LayoutChanged {
        layout: initial_layout.clone(),
        active: initial_active,
    })?;

    if let Some(group) = restored_session
        .as_ref()
        .and_then(|state| state.secondary.as_ref())
        && group.fits(&initial_layout)
    {
        gui_event_tx.send(GuiEvent::MoveGroup(
            group.members.iter().copied().collect(),
            resolve_startup_window(group.geometry),
        ))?;
    }
    let storage_events = app_event_tx.clone();
    let _volume_notifications = fyler_fsops::eject::VolumeNotifications::register(move || {
        fyler_fsops::index_io::note_discontinuity();
        let _ = storage_events.send(AppEvent::OfflineRetryTick {
            storage_changed: true,
        });
    })
    .ok();
    let event_tx = app_event_tx.clone();
    let event_loop_gauge = Arc::clone(&app_event_gauge);
    let (shutdown_result_tx, shutdown_result_rx) = mpsc::sync_channel(1);
    // rescanを含むapp event loopは再帰深度が読めないため既定stackを維持する。
    let event_bridge = thread::Builder::new()
        .name("fyler-app-events".to_owned())
        .spawn(move || {
            let mut panes = startup_panes;
            #[cfg(windows)]
            let mut hook = None;
            #[cfg(windows)]
            let mut desktop_ready = false;
            let mut layout = initial_layout;
            let mut active = initial_active;
            let mut last_active = initial_active;
            let mut next_pane_id = next_pane_id;
            let mut closed_tabs=VecDeque::new();
            let mut pending_events = VecDeque::new();
            #[cfg(windows)]
            let mut deferred_launches=VecDeque::new();
            let mut git = GitRefresher::new(event_tx.clone());
            let mut catalogs = CatalogService::new(event_tx.clone());
            let startup_guard = Arc::new(FilenameIndexStartupGuard::new(gui_event_tx.clone()));
            for (pane_id, pane) in &panes {
                if pane.unavailable.is_none() {
                    catalogs.register_initial_pane(
                        *pane_id,
                        pane.root.clone(),
                        pane.save_controller.bound_root_identity(),
                        Arc::clone(&startup_guard),
                    );
                }
            }
            drop(startup_guard);

            let mut active_picker: Option<ActivePicker> = None;
            let mut picker_selection_pending = false;
            let mut dialog_owner = None;
            let mut feedback_open = false;
            let mut apply_owner = None;
            let mut save_host_recovery = recovery_warning.clone().or_else(|| journal_warning.clone());
            let mut elevation_pending = false;
            let mut loader_owner: Option<LoaderOwner> = None;
            let mut eject_preparing = false;
            let mut eject_running = false;
            let mut pending_eject: Option<(PaneId, EjectPlan)> = None;
            let mut waiting_eject: Option<(PaneId, PathBuf)> = None;
            let mut transfer = TransferController::new();
            let mut import = ImportController::new();
            let mut preflight = TransferPreflight { pending: false, events: event_tx.clone() };
            let mut archive_owner: Option<ExtractPreflightOwner> = None;
            let mut extract = ExtractController::new();
            let mut drag_out = DragOutController::new();
            let mut pending_recovery = pending_recovery;
            let mut startup_recovery = None;
            if recovery_waiting && let Some(journal) = journal.clone() {
                let events = event_tx.clone();
                if let Err(error) = thread::Builder::new().name("fyler-host-recovery".into()).spawn(move || {
                    let result = loop {
                        match journal.scan_on_startup() {
                            Err(error) if undo_journal::UndoJournal::is_host_busy(&error) => {
                                thread::sleep(Duration::from_millis(300));
                            }
                            result => break result.map_err(|error| format!("Could not read Operation Host recovery records: {error:#}")),
                        }
                    };
                    let _ = events.send(AppEvent::StartupRecoveryReady(result));
                }) {
                    save_host_recovery = Some(format!("Could not start Operation Host recovery: {error}"));
                }
            }
            let checkpoint_store = super::config::state_dir()
                .and_then(|dir| super::dirty_checkpoint::Store::open(dir.join("edit-checkpoints")));
            let mut checkpoint_ticks = HashMap::<PaneId, (PathBuf, u64)>::new();
            let mut save_before_close = VecDeque::new();
            let mut window_close_requested=false;
            let mut tab_token=0_u64;
            let mut tab_review:Option<workspaces::Review>=None;
            let mut saving_tabs:Option<workspaces::Review>=None;
            let mut saved_tabs:Option<workspaces::Settling>=None;
            let (icon_tx, icon_rx) = mpsc::sync_channel::<(_, Option<PathBuf>)>(64);
            let icon_events = gui_event_tx.clone();
            let _ = thread::Builder::new().name("fyler-shell-icons".into()).spawn(move || {
                while let Ok((key, path)) = icon_rx.recv() {
                    let rgba = shell_host::render_icon(&key, path.as_deref()).ok();
                    if icon_events.send(GuiEvent::ShellIcon { key, rgba }).is_err() {
                        break;
                    }
                }
            });
            let mut drag_cleanup = None;
            let mut native_drop = None;
            let mut cut_clipboard = None;
            #[cfg(windows)]
            let mut indexed_cut = None::<IndexedCut>;

            #[cfg(windows)]
            let mut indexed_placement_pending = false;
            let mut shell_dialogs = BTreeSet::new();
            let mut shell_queries: HashMap<PaneId, PendingShellQuery> = HashMap::new();
            let mut shell_menus = HashMap::new();
            let mut pending_shortcut: Option<(PaneId, PathBuf, PathBuf)> = None;

            for (pane_id, pane) in &mut panes {
                if send_view_state(
                    &gui_event_tx,
                    *pane_id,
                    &mut pane.save_controller,
                    &pane.computed_dir_sizes,
                )
                .is_err()
                {
                    return;
                }
                if pane.unavailable.is_none() { git.request(*pane_id, pane.root.clone()); }
            }
            let initial_id = active;
            if !config_warnings.is_empty()
                && send_gui_message(
                    &gui_event_tx,
                    initial_id,
                    MessageKind::Warn,
                    format!("Configuration: {}", config_warnings.join(" / ")),
                )
                .is_err()
            {
                return;
            }
            if !startup_warnings.is_empty()
                && send_gui_message(
                    &gui_event_tx,
                    initial_id,
                    MessageKind::Warn,
                    format!("Session: {}", startup_warnings.join(" / ")),
                )
                .is_err()
            {
                return;
            }
            if let Some(warning) = &journal_warning
                && send_gui_message(&gui_event_tx, initial_id, MessageKind::Warn, warning)
                    .is_err()
            {
                return;
            }
            if let Some(warning) = &recovery_warning
                && send_gui_message(&gui_event_tx, initial_id, MessageKind::Warn, warning)
                    .is_err()
            {
                return;
            }
            if let Err(error) = &checkpoint_store {
                let _ = send_gui_message(&gui_event_tx, initial_id, MessageKind::Warn,
                    format!("Could not open edit checkpoints: {error:#}"));
            } else if let Ok(store) = &checkpoint_store
                && store.find(&panes[&initial_id].root).is_ok_and(|record| record.is_some())
            {
                let _ = send_gui_message(&gui_event_tx, initial_id, MessageKind::Info,
                    "Unsaved edits are available. Use :FylerRecover to restore them for review.");
            }
            if let Err(error) = super::config::record_recent_root(&panes[&initial_id].root)
                && send_gui_message(
                    &gui_event_tx,
                    initial_id,
                    MessageKind::Warn,
                    format!("Failed to record recent root: {error:#}"),
                )
                .is_err()
            {
                return;
            }
            if undo_format::should_show_undo_recovery(&pending_recovery)
                && gui_event_tx
                    .send(GuiEvent::ShowUndoRecovery {
                        descriptions: undo_format::recovery_descriptions(&pending_recovery),
                    })
                    .is_err()
            {
                return;
            }

            loop {
                if pending_eject.as_ref().is_some_and(|(owner, _)| dialog_owner != Some(*owner)) {
                    pending_eject = None;
                }
                let removal_busy = preflight.pending || extract.is_preparing() || eject_preparing || eject_running
                    || pending_eject.is_some() || apply_owner.is_some() || dialog_owner.is_some()
                    || loader_owner.is_some() || feedback_open || active_picker.is_some()
                    || transfer.is_awaiting() || transfer.is_running()
                    || import.is_awaiting() || import.is_running()
                    || extract.is_awaiting() || extract.is_running() || drag_out.is_busy();
                if !removal_busy && let Some(records) = startup_recovery.take() {
                    pending_recovery = records;
                    save_host_recovery = None;
                    if undo_format::should_show_undo_recovery(&pending_recovery)
                        && gui_event_tx.send(GuiEvent::ShowUndoRecovery {
                            descriptions: undo_format::recovery_descriptions(&pending_recovery),
                        }).is_err()
                    {
                        return;
                    }
                }
                if let Some((owner, requested_root)) = waiting_eject.as_ref() {
                    if panes.get(owner).is_none_or(|pane| pane.root != *requested_root) {
                        waiting_eject = None;
                    } else if !removal_busy
                        && panes.get(owner).is_some_and(|pane| pane.save_controller.is_idle())
                    {
                        pending_events.push_front(AppEvent::Editor(*owner, EditorEvent::EjectRequested));
                        waiting_eject = None;
                    }
                }
                if !preflight.pending && !import.is_awaiting() && !import.is_running()
                    && let Some(id) = native_drop.take()
                    && gui_event_tx.send(GuiEvent::NativeDropFinished { id, success: false }).is_err()
                {
                    return;
                }
                if !preflight.pending && !import.is_awaiting() && !import.is_running() {
                    cut_clipboard = None;
                }
                #[cfg(windows)]
                if !removal_busy && let Some(request)=deferred_launches.pop_front(){
                    pending_events.push_back(request);
                }
                // The apply result precedes Nvim's asynchronous reconcile.
                // Wait for the snapshots, not on the GUI or application thread.
                let mut approval = None;
                if !removal_busy && saved_tabs.as_ref().is_some_and(|saved|saved.ready(&panes))
                    && let Some(saved)=saved_tabs.take() {
                    let (event,decision)=saved.into_event(active);
                    pending_events.push_front(event);
                    approval=Some(decision);
                }
                let event = match pending_events.pop_front() {
                    Some(event) => event,
                    None if saved_tabs.is_some() && !removal_busy => match app_event_rx.recv_timeout(Duration::from_millis(20)) {
                        Ok(event)=>{event_loop_gauge.dequeue();event}
                        Err(mpsc::RecvTimeoutError::Timeout)=>continue,
                        Err(mpsc::RecvTimeoutError::Disconnected)=>return,
                    },
                    None => match app_event_rx.recv() {
                        Ok(event) => {
                            event_loop_gauge.dequeue();
                            event
                        }
                        Err(_) => return,
                    },
                };
                let event = match event {
                    AppEvent::Editor(id,EditorEvent::ReviewedTabs{token,decision})=>{
                        use fyler_core::editor::TabDecision;
                        if token!=tab_token || tab_review.as_ref().is_none_or(|review|review.source!=id) {
                            continue;
                        }
                        let Some(review)=tab_review.take() else {continue;};
                        if decision==TabDecision::Cancel {continue;}
                        if removal_busy || !save_before_close.is_empty() || saved_tabs.is_some()
                            || !review.current(&panes,&layout,active)
                            || !review.same_window(&book,&layout) {
                            let _ = send_gui_message(&gui_event_tx,id,MessageKind::Warn,"Tabs changed or are busy. All edits were kept.");
                            continue;
                        }
                        if decision==TabDecision::Save {
                            if save_host_recovery.is_some() || !pending_recovery.is_empty()
                                || review.dirty().any(|pane| !review.unchanged(pane,&panes[&pane])) {
                                let _ = send_gui_message(&gui_event_tx,id,MessageKind::Warn,"Reconnect edited folders and review recovery before saving.");
                                continue;
                            }
                            window_close_requested=false;
                            save_before_close.extend(review.dirty());
                            saving_tabs=Some(review);
                            AppEvent::ContinueSaveAndClose
                        } else {
                            let event=review.command_event();
                            approval=Some(workspaces::Approval::Discard(review));
                            event
                        }
                    }
                    AppEvent::Editor(id,EditorEvent::PaneAction(PaneAction::TabClose))
                        if id==active && layout.visible(id).leaves().len()<panes.len()
                            && layout.visible(id).leaves().iter().any(|p|panes[p].engine.snapshot().dirty) =>
                    {
                        AppEvent::Editor(id,EditorEvent::TabCommand{command:"tab close".into()})
                    }
                    AppEvent::Editor(id, EditorEvent::SelectedFiles { changedtick, action, lines }) => {
                        let Some(pane) = panes.get(&id) else { continue; };
                        let snap = pane.engine.snapshot();
                        if id != active || snap.dirty || snap.changedtick != changedtick
                            || lines.iter().any(|&n| n >= snap.lines.len()) {
                            let _ = send_gui_message(&gui_event_tx, id, MessageKind::Warn,
                                "Selection changed; no files transferred");
                            continue;
                        }
                        AppEvent::Editor(id, match action {
                            EditorAction::ClipboardCopy => EditorEvent::ClipboardCopyRequested { lines },
                            EditorAction::ClipboardCut => EditorEvent::ClipboardCutRequested { lines },
                            EditorAction::TransferMove => EditorEvent::TransferRequested { kind: TransferKind::Move, lines },
                            EditorAction::TransferCopy => EditorEvent::TransferRequested { kind: TransferKind::Copy, lines },
                            _ => continue,
                        })
                    }
                    other => other,
                };
                match event {
                    #[cfg(windows)]
                    AppEvent::DesktopReady => {
                        desktop_ready = normal_desktop;
                        if desktop_ready && win_e_config.0 && hook.is_none() {
                            match start_win_e(&event_tx) {
                                Ok(running) => hook = Some(running),
                                Err(error) => {
                                    let _ = send_gui_message(&gui_event_tx, active, MessageKind::Warn, format!("Win+E unchanged: {error:#}"));
                                }
                            }
                        }
                    }
                    #[cfg(windows)]
                    AppEvent::WinE(pending) => {
                        pending.store(false, std::sync::atomic::Ordering::Release);
                        if !hook.as_ref().is_some_and(|(_, token)| Arc::ptr_eq(token, &pending)) || !win_e_config.0 || removal_busy {
                            continue;
                        }
                        let source = fyler_fsops::display::foreground_monitor().map_or(active, |monitor| {
                            book.external_focus(&layout, active, |geometry| {
                                fyler_fsops::display::intersecting_monitor(geometry.physical_outer_rect())
                                    .is_some_and(|(observed, _)| observed == monitor)
                            })
                        });
                        if win_e_config.1 == crate::config::WinEOpen::Activate {
                            if gui_event_tx.send(GuiEvent::ActivateWindow(source)).is_err() { return; }
                            continue;
                        }
                        let new_window = win_e_config.1 == crate::config::WinEOpen::Window;
                        if new_window && book.has_live_secondary() {
                            let _=send_gui_message(&gui_event_tx,source,MessageKind::Warn,"Win+E: no additional window available");
                            continue;
                        }
                        if dialog_owner.is_some() || window_close_requested {
                            let _=send_gui_message(&gui_event_tx,source,MessageKind::Warn,"Win+E: finish the current dialog before opening another tab");
                            continue;
                        }
                        let previous_active = active;
                        active = source;
                        let before = panes.len();
                        if handle_pane_action(PaneAction::TabNew,source,&runtime,&nvim_exe,&bindings,scan_options,config_sort,&shared_ids,&event_tx,&gui_event_tx,&mut panes,&mut layout,&mut active,&mut last_active,&mut next_pane_id,&mut git,&mut catalogs,dialog_owner,&book,false).is_err() {
                            return;
                        }
                        if panes.len() > before {
                            if new_window && gui_event_tx.send(GuiEvent::MoveGroup(vec![active], None)).is_err() {
                                return;
                            }
                            if gui_event_tx.send(GuiEvent::ActivateWindow(active)).is_err() {
                                return;
                            }
                        } else {
                            active = previous_active;
                        }
                    }
                    #[cfg(windows)]
                    AppEvent::ExternalLaunch{request,foreground_monitor,permit}=>{
                        if removal_busy {
                            deferred_launches.push_back(AppEvent::ExternalLaunch{request,foreground_monitor,permit});
                            continue;
                        }
                        let source = match foreground_monitor {
                            Some(monitor) => book.external_focus(&layout, active, |geometry| {
                                fyler_fsops::display::intersecting_monitor(geometry.physical_outer_rect())
                                    .is_some_and(|(observed, _)| observed == monitor)
                            }),
                            None => active,
                        };
                        let result=match request{
                            Ok(request)=>external::open(request,external_open,source,&book,&mut loader_owner,&mut dialog_owner,&runtime,&nvim_exe,&bindings,scan_options,config_sort,&shared_ids,&event_tx,&gui_event_tx,&mut panes,&mut layout,&mut active,&mut last_active,&mut next_pane_id,&mut git,&mut catalogs),
                            Err(error)=>send_gui_message(&gui_event_tx,active,MessageKind::Warn,error),
                        };
                        drop(permit);
                        if result.is_err(){return;}
                    }
                    AppEvent::StartupRecoveryReady(result) => match result {
                        Ok(records) => startup_recovery = Some(records),
                        Err(error) => {
                            save_host_recovery = Some(error.clone());
                            if send_gui_message(&gui_event_tx, active, MessageKind::Warn, error).is_err() {
                                return;
                            }
                        }
                    },
                    AppEvent::OfferElevation { pane_id, root } => {
                        if elevation_pending {
                            continue;
                        }
                        elevation_pending = true;
                        let worker_tx = event_tx.clone();
                        if let Err(error) = thread::Builder::new()
                            .name("fyler-elevation".to_owned())
                            .spawn(move || {
                                let result = fyler_fsops::privilege::offer_elevation(&root);
                                let _ = worker_tx.send(AppEvent::ElevationFinished(pane_id, result));
                            })
                        {
                            elevation_pending = false;
                            let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Error,
                                format!("Failed to start administrator prompt: {error}"));
                        }
                    }
                    AppEvent::ElevationFinished(pane_id, result) => {
                        use fyler_fsops::privilege::ElevationOutcome;
                        elevation_pending = false;
                        let (kind, message) = match result {
                            Ok(ElevationOutcome::Unavailable | ElevationOutcome::AlreadyElevated) => continue,
                            Ok(ElevationOutcome::Declined) => (MessageKind::Info, "Administrator window cancelled. No operation was retried.".to_owned()),
                            Ok(ElevationOutcome::UacCancelled) => (MessageKind::Warn, "Windows UAC was cancelled. No administrator window was opened and no operation was retried.".to_owned()),
                            Ok(ElevationOutcome::Opened) => (MessageKind::Info, "Opened a separate administrator fyler window. No operation was retried; this editor stays open.".to_owned()),
                            Err(error) => (MessageKind::Error, format!("Could not open an administrator fyler window: {error:#}")),
                        };
                        let _ = send_gui_message(&gui_event_tx, pane_id, kind, message);
                    }
                    AppEvent::Editor(pane_id,EditorEvent::TabCommand{command})=>{
                        if removal_busy || !save_before_close.is_empty() || saved_tabs.is_some(){
                            let _=send_gui_message(&gui_event_tx,pane_id,MessageKind::Warn,"Finish the current job or dialog before changing tabs");
                            continue;
                        }
                        if let Err(e)=workspaces::run(&command,pane_id,&runtime,&nvim_exe,&bindings,config_sort,&shared_ids,&event_tx,&gui_event_tx,&mut panes,&mut layout,&mut active,&mut last_active,&mut next_pane_id,&mut git,&mut catalogs,&mut closed_tabs,approval,checkpoint_store.as_ref().ok(),&book){
                            if let Some(review)=e.downcast_ref::<workspaces::Review>() {
                                tab_token=tab_token.wrapping_add(1);
                                if gui_event_tx.send(review.dialog(tab_token)).is_err() {return;}
                                tab_review=Some(review.clone());
                            } else {
                                checkpoint_ticks.retain(|id,_|panes.get(id).is_some_and(|p|!p.engine.snapshot().dirty));
                                let _=send_gui_message(&gui_event_tx,pane_id,MessageKind::Warn,format!("Tab: {e:#}"));
                            }
                        } else {
                            checkpoint_ticks.retain(|id,_|panes.contains_key(id));
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::PaneAction(action)) => {
                        let closing=(action==PaneAction::TabClose && pane_id==active).then(||workspaces::snapshot(&layout,active,&panes));
                        if handle_pane_action(
                            action,
                            pane_id,
                            &runtime,
                            &nvim_exe,
                            &bindings,
                            scan_options,
                            config_sort,
                            &shared_ids,
                            &event_tx,
                            &gui_event_tx,
                            &mut panes,
                            &mut layout,
                            &mut active,
                            &mut last_active,
                            &mut next_pane_id,
                            &mut git,
                            &mut catalogs,
                            dialog_owner,
                            &book,
                            apply_owner.is_some()
                                || transfer.is_awaiting()
                                || transfer.is_running()
                                || import.is_awaiting() || extract.is_awaiting()
                                || import.is_running() || extract.is_running()
                                || loader_owner.is_some()
                                || drag_out.is_busy(),
                        )
                        .is_err()
                        {
                            return;
                        }
                        if let Some(closed)=closing && !panes.contains_key(&pane_id){
                            if closed_tabs.len()==10{closed_tabs.pop_front();}
                            closed_tabs.push_back(closed);
                        }
                        if active_picker
                            .as_ref()
                            .is_some_and(|picker| !panes.contains_key(&picker.pane_id))
                        {
                            active_picker = None;
                            picker_search.invalidate_pending();
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::EngineCrashed { reason }) => {
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        session.crashed = true;
                        if loader_owner
                            .as_ref()
                            .is_some_and(|owner| owner.pane_id == pane_id)
                        {
                            let owner = loader_owner.as_ref().expect("checked loader owner");
                            owner.cancel.store(true, Ordering::Relaxed);
                            if owner.owns_loader_dialog() && dialog_owner == Some(pane_id) {
                                dialog_owner = None;
                                if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                    return;
                                }
                            }
                        }
                        if active_picker
                            .as_ref()
                            .is_some_and(|picker| picker.pane_id == pane_id)
                        {
                            active_picker = None;
                            picker_search.invalidate_pending();
                        }
                        if dialog_owner == Some(pane_id) {
                            if let SaveFlowResult::UndoCancelled { transaction } =
                                session.save_controller.on_choice(ConfirmChoice::Cancel)
                            {
                                session.undo_slot = Some(transaction);
                            }
                            dialog_owner = None;
                            if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                return;
                            }
                        }
                        if transfer.invalidate_if_involves(pane_id)
                            && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                        {
                            return;
                        }
                        if import.invalidate_if_involves(pane_id)
                            && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                        {
                            return;
                        }
                        if extract.invalidate_if_involves(pane_id)
                            && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                        {
                            return;
                        }
                        if drag_out.invalidate_if_involves(pane_id)
                            && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                        {
                            return;
                        }
                        if gui_event_tx
                            .send(GuiEvent::Editor {
                                pane_id,
                                event: EditorEvent::EngineCrashed { reason },
                            })
                            .is_err()
                        {
                            return;
                        }
                        if panes.values().all(|pane| pane.crashed)
                            && gui_event_tx
                                .send(GuiEvent::FatalError(
                                    "All editor engines have stopped".to_owned(),
                                ))
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::Editor(
                        pane_id,
                        EditorEvent::TransferRequested { kind, lines },
                    ) => {
                        if pane_id != active {
                            continue;
                        }
                        if handle_transfer_request(
                            pane_id,
                            kind,
                            &lines,
                            last_active,
                            layout.visible(pane_id),
                            &panes,
                            preflight.pending || apply_owner.is_some()
                                || dialog_owner.is_some()
                                || transfer.is_awaiting()
                                || transfer.is_running()
                                || import.is_awaiting() || extract.is_awaiting()
                                || import.is_running() || extract.is_running()
                                || drag_out.is_busy(),
                            &mut preflight,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::YankText(text)) => {
                        if pane_id == active {
                            let _ = gui_event_tx.send(GuiEvent::CopyText(text));
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::ClipboardCopyRequested { lines }) => {
                        if pane_id != active {
                            continue;
                        }
                        let Some(session) = panes.get(&pane_id) else {
                            continue;
                        };
                        let snapshot = session.engine.snapshot();
                        let pane_state = TransferPaneState {
                            dirty: snapshot.dirty,
                            idle: session.save_controller.is_idle(),
                            crashed: session.crashed,
                            offline: session.save_controller.is_offline(),
                        };
                        let globally_busy = apply_owner.is_some()
                            || dialog_owner.is_some()
                            || transfer.is_awaiting()
                            || transfer.is_running()
                            || import.is_awaiting() || extract.is_awaiting()
                            || import.is_running() || extract.is_running()
                            || drag_out.is_busy();
                        if let Some(reason) =
                            import_flow::start_rejection(pane_state, globally_busy)
                        {
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info, reason)
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if handle_clipboard_copy_or_cut(
                            pane_id,
                            &session.save_controller,
                            session.engine.as_ref(),
                            &session.root,
                            DropEffect::Copy,
                            &lines,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::ClipboardCutRequested { lines }) => {
                        if pane_id != active {
                            continue;
                        }
                        let Some(session) = panes.get(&pane_id) else {
                            continue;
                        };
                        let snapshot = session.engine.snapshot();
                        let pane_state = TransferPaneState {
                            dirty: snapshot.dirty,
                            idle: session.save_controller.is_idle(),
                            crashed: session.crashed,
                            offline: session.save_controller.is_offline(),
                        };
                        let globally_busy = apply_owner.is_some()
                            || dialog_owner.is_some()
                            || transfer.is_awaiting()
                            || transfer.is_running()
                            || import.is_awaiting() || extract.is_awaiting()
                            || import.is_running() || extract.is_running()
                            || drag_out.is_busy();
                        if let Some(reason) =
                            import_flow::start_rejection(pane_state, globally_busy)
                        {
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info, reason)
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if handle_clipboard_copy_or_cut(
                            pane_id,
                            &session.save_controller,
                            session.engine.as_ref(),
                            &session.root,
                            DropEffect::Move,
                            &lines,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    #[cfg(windows)]
                    AppEvent::Editor(pane_id, EditorEvent::StageIndexedCut(tickets)) => {
                        if pane_id == active && tickets.is_empty() {
                            indexed_cut = None;
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                "Indexed cut cleared").is_err() { return; }
                            continue;
                        }
                        let clean = indexed_cut_sources_clean(&panes, &tickets);
                        if pane_id != active || tickets.is_empty() || tickets.len() > 60 || !clean
                            || tickets.iter().any(|ticket| !ticket.permit.current() || ticket.kind != EntryKind::File)
                        {
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                "Indexed cut refused; the selection or a related pane changed").is_err() { return; }
                            continue;
                        }
                        indexed_cut = Some(IndexedCut { clipboard: fyler_fsops::clipboard::sequence(), tickets });
                        if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                            "Cut staged. Open the destination folder and use Paste to review the move.").is_err() { return; }
                    }
                    AppEvent::Editor(pane_id, request @ (EditorEvent::ClipboardPasteRequested { .. } | EditorEvent::ClipboardPasteIntoRootRequested)) => {
                        if pane_id != active {
                            continue;
                        }
                        let line = match request {
                            EditorEvent::ClipboardPasteRequested { line } => Some(line),
                            _ => None,
                        };
                        #[cfg(windows)]
                        if let Some(cut) = indexed_cut.take()
                            && cut.clipboard == fyler_fsops::clipboard::sequence() {
                            cut_clipboard = None;
                            if handle_indexed_paste(
                                pane_id, line, cut, &panes,
                                dialog_owner.is_some() || loader_owner.is_some() || apply_owner.is_some()
                                    || transfer.is_awaiting() || transfer.is_running() || import.is_awaiting()
                                    || import.is_running() || extract.is_awaiting() || extract.is_running() || drag_out.is_busy(),
                                &mut preflight, &gui_event_tx,
                            ).is_err() {return}
                            continue;
                        }
                        if handle_clipboard_paste_request(
                            pane_id,
                            line,
                            &panes,
                            preflight.pending || apply_owner.is_some()
                                || dialog_owner.is_some()
                                || transfer.is_awaiting()
                                || transfer.is_running()
                                || import.is_awaiting() || extract.is_awaiting()
                                || import.is_running() || extract.is_running()
                                || drag_out.is_busy(),
                            &mut preflight,
                            &mut cut_clipboard,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::FilesDropped {
                        pane_id,
                        line,
                        paths,
                        effect,
                        native_id,
                    } => {
                        let already_preparing = preflight.pending;
                        if handle_files_dropped(
                            pane_id,
                            line,
                            paths,
                            effect,
                            &panes,
                            preflight.pending || apply_owner.is_some()
                                || dialog_owner.is_some()
                                || transfer.is_awaiting()
                                || transfer.is_running()
                                || import.is_awaiting() || extract.is_awaiting()
                                || import.is_running() || extract.is_running()
                                || drag_out.is_busy(),
                            active_picker.is_some(),
                            &mut preflight,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                        if let Some(id) = native_id {
                            if !already_preparing && preflight.pending {
                                native_drop = Some(id);
                            } else if gui_event_tx.send(GuiEvent::NativeDropFinished { id, success: false }).is_err() {
                                return;
                            }
                        }
                    }
                    AppEvent::TreeDragOut { pane_id, line } => {
                        if handle_tree_drag_out(
                            pane_id,
                            line,
                            &panes,
                            apply_owner.is_some()
                                || dialog_owner.is_some()
                                || transfer.is_awaiting()
                                || transfer.is_running()
                                || import.is_awaiting()
                                || import.is_running()
                                || drag_out.is_busy(),
                            &mut drag_out,
                            &event_tx,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::TreeDragFinished {
                        pane_id,
                        outcome,
                        existing,
                        cleanup,
                        error,
                    } => {
                        if let Some(error) = error
                            && send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Error,
                                format!("Drag-and-drop failed: {error}"),
                            )
                            .is_err()
                        {
                            return;
                        }
                        match drag_out.on_outcome(pane_id, outcome, existing) {
                        DragOutFlowResult::NeedsCleanupConfirm { pane_id, remaining } => {
                            drag_cleanup = Some(cleanup);
                            dialog_owner = Some(pane_id);
                            if gui_event_tx
                                .send(GuiEvent::ShowDragCleanupConfirm { paths: remaining })
                                .is_err()
                            {
                                return;
                            }
                        }
                        DragOutFlowResult::Done | DragOutFlowResult::Ignored => {}
                        }
                    }
                    AppEvent::TreeDragCleanupFinished { pane_id, mut errors } => {
                        drag_out.finish_cleanup(pane_id);
                        if let Some(session) = panes.get_mut(&pane_id) {
                            // dragによるmoveでbaselineが変わり得るため、カーソル行dirサイズの
                            // overlayを破棄する(issue #38フォローアップ、案B)。
                            session.computed_dir_sizes.clear();
                            if let Err(error) = session.save_controller.reconcile_after_transfer()
                            {
                                errors.push(format!("pane {pane_id}: {error:#}"));
                            }
                            if !session.save_controller.is_offline() {
                                let _ = session.engine.send(EditorCommand::SetModifiable(true));
                            }
                            if send_view_state(
                                &gui_event_tx, pane_id, &mut session.save_controller, &session.computed_dir_sizes,
                            ).is_err() {
                                return;
                            }
                        }
                        if !errors.is_empty()
                            && send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Error,
                                format!(
                                    "Failed to finish moving dragged items: {}",
                                    errors.join(" / ")
                                ),
                            )
                            .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::TreeDragDrop {
                        source_pane,
                        source_line,
                        target_pane,
                        target_line,
                        copy,
                    } => {
                        if handle_tree_drag_drop(
                            source_pane,
                            source_line,
                            target_pane,
                            target_line,
                            copy,
                            &panes,
                            preflight.pending || apply_owner.is_some()
                                || dialog_owner.is_some()
                                || transfer.is_awaiting()
                                || transfer.is_running()
                                || import.is_awaiting()
                                || import.is_running()
                                || drag_out.is_busy(),
                            &mut preflight,
                            &gui_event_tx,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::OpenConfigRequested) => {
                        let result = super::config::config_path().and_then(|path| {
                            if !path.is_file() {
                                anyhow::bail!(
                                    "Configuration file {} does not exist. Fyler does not create or write this user-owned file.",
                                    path.display()
                                );
                            }
                            fyler_fsops::open::open_with_default_app(&path)
                        });
                        if let Err(error) = result
                            && send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Warn,
                                format!("Could not open configuration: {error:#}"),
                            )
                            .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::ReloadConfigRequested) => {
                        let busy = !save_before_close.is_empty() || saved_tabs.is_some()
                            || feedback_open || apply_owner.is_some()
                            || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running()
                            || extract.is_awaiting() || extract.is_running()
                            || loader_owner.is_some() || dialog_owner.is_some()
                            || active_picker.is_some()
                            || pending_shortcut.is_some() || drag_out.is_busy();
                        if let Some(reason) = config_reload_rejection(&panes, busy) {
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info, reason).is_err() {
                                return;
                            }
                            continue;
                        }
                        let (loaded, warnings) = super::config::load();
                        let next_options = ScanOptions {
                            show_hidden: loaded.show_hidden, sort: loaded.sort,
                            key: loaded.sort_key, reverse: loaded.sort_reverse,
                        };
                        let next_sort = (loaded.sort_key, loaded.sort_reverse);
                        let downloads = fyler_fsops::known_folders::downloads_dir();
                        let changes=panes.values().filter_map(|session|{
                            let options = resolve_scan_options(
                                session.sort_explicit, next_options, &session.root,downloads,next_sort,
                            );
                            (session.save_controller.scan_options()!=options).then_some((session.id,options))
                        }).collect::<BTreeMap<_,_>>();
                        let changed=changes.keys().copied().collect::<Vec<_>>();
                        let mut gates=match workspaces::lock_for_reload(&runtime,&panes,&changed) {
                            Ok(guard)=>guard,
                            Err(error)=>{
                                let _=send_gui_message(&gui_event_tx,pane_id,MessageKind::Warn,format!("Reload cancelled: {error:#}"));
                                continue;
                            }
                        };
                        let mut scan_errors = Vec::new();
                        for session in panes.values_mut() {
                            session.config_sort = next_sort;
                            let Some(&options)=changes.get(&session.id) else {continue;};
                            if let Err(error) = session.save_controller.reload_scan_options(options) {
                                gates.keep_offline(session);
                                scan_errors.push(format!("Pane {}: {error:#}", session.id));
                            }
                            if send_view_state(
                                &gui_event_tx,
                                session.id,
                                &mut session.save_controller,
                                &session.computed_dir_sizes,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                        for session in panes.values_mut() {
                            if let Err(error) = session.engine.send(EditorCommand::ConfigureBindings(loaded.bindings.clone()))
                                && send_gui_message(
                                    &gui_event_tx, pane_id, MessageKind::Error,
                                    format!("Could not reload key bindings: {error:#}"),
                                ).is_err() {
                                return;
                            }
                        }
                        let runtime_config = loaded;
                        bookmarks = runtime_config.bookmarks.clone();
                        scan_options = next_options;
                        config_sort = next_sort;
                        bindings = runtime_config.bindings.clone();
                        #[cfg(windows)]
                        {
                            external_open = runtime_config.external_open;
                            win_e_config = (runtime_config.win_e_while_running, runtime_config.win_e_open);
                            if !win_e_config.0 {
                                hook = None;
                            } else if desktop_ready && hook.is_none() {
                                match start_win_e(&event_tx) {
                                    Ok(running) => hook = Some(running),
                                    Err(error) => { let _ = send_gui_message(&gui_event_tx, active, MessageKind::Warn, format!("Win+E unchanged: {error:#}")); }
                                }
                            }
                        }
                        picker_prefix = runtime_config.picker_prefix;
                        terminal_kind = runtime_config.terminal;
                        feedback_endpoint = resolve_endpoint(
                            runtime_config.feedback_url.as_deref(), option_env!("FYLER_FEEDBACK_URL"),
                        );
                        if gui_event_tx.send(GuiEvent::ReloadOptions(Box::new(make_gui_options(&runtime_config)))).is_err() {
                            return;
                        }
                        if !warnings.is_empty() && send_gui_message(
                            &gui_event_tx, pane_id, MessageKind::Warn,
                            format!("Configuration: {}", warnings.join(" / ")),
                        ).is_err() {
                            return;
                        }
                        if !scan_errors.is_empty()
                            && send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Error,
                                format!(
                                    "Configuration loaded, but rescanning failed: {}",
                                    scan_errors.join(" / ")
                                ),
                            )
                            .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::SaveAndCloseRequested) => {
                        if eject_running || !save_before_close.is_empty() || saved_tabs.is_some() || dialog_owner.is_some() || apply_owner.is_some()
                            || loader_owner.is_some() || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running() || extract.is_awaiting()
                            || extract.is_running() || drag_out.is_busy() {
                            let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                "Finish the current operation before saving and closing.");
                            continue;
                        }
                        if save_host_recovery.is_some() || !pending_recovery.is_empty()
                            || panes.values().any(|pane| pane.engine.snapshot().dirty && (pane.crashed || pane.save_controller.is_offline())) {
                            let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                "Review recovery and reconnect any edited folders before saving and closing.");
                            continue;
                        }
                        let review=workspaces::Review::window(active,&layout,&panes);
                        save_before_close.extend(review.dirty());
                        saving_tabs=Some(review);
                        window_close_requested=true;
                        pending_events.push_back(AppEvent::ContinueSaveAndClose);
                    }
                    AppEvent::DiscardAndClose => {
                        if !save_before_close.is_empty() || saved_tabs.is_some() {
                            let _=send_gui_message(&gui_event_tx,active,MessageKind::Warn,"Finish saving before closing.");
                            continue;
                        }
                        if eject_running {
                            if send_gui_message(&gui_event_tx, active, MessageKind::Info,
                                "Wait for Windows to finish safe removal before closing").is_err() {
                                return;
                            }
                            continue;
                        }
                        if apply_owner.is_some() || dialog_owner.is_some() || loader_owner.is_some()
                            || transfer.is_awaiting() || transfer.is_running() || import.is_awaiting()
                            || import.is_running() || extract.is_awaiting() || extract.is_running() || drag_out.is_busy()
                        {
                            let _ = send_gui_message(&gui_event_tx, active, MessageKind::Info,
                                "Finish the current operation before discarding edits and closing.");
                            continue;
                        }
                        if let Ok(store) = &checkpoint_store {
                            let retired = panes.keys().try_for_each(|pane| store.retire(pane.get()));
                            if let Err(error) = retired {
                                let _ = send_gui_message(&gui_event_tx, active, MessageKind::Warn,
                                    format!("Could not discard the window's edit checkpoints: {error:#}"));
                                continue;
                            }
                        }
                        save_before_close.clear(); saving_tabs=None; window_close_requested=false;
                        if gui_event_tx.send(GuiEvent::CloseAfterDiscard).is_err() { return; }
                    }
                    AppEvent::ContinueSaveAndClose => {
                        let Some(&pane_id) = save_before_close.front() else {
                            if std::mem::take(&mut window_close_requested) {
                                saving_tabs=None;
                                if gui_event_tx.send(GuiEvent::CloseAfterSave).is_err() {return;}
                            } else if let Some(review)=saving_tabs.take() {
                                saved_tabs=Some(workspaces::Settling::new(review,false));
                            }
                            continue;
                        };
                        let Some(session) = panes.get_mut(&pane_id) else {
                            workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close); window_close_requested=false;
                            continue;
                        };
                        let Some(review)=saving_tabs.as_ref() else {
                            save_before_close.clear();
                            window_close_requested=false;
                            continue;
                        };
                        let result = match review.save_plan(&runtime,pane_id,session) {
                            Ok(result)=>result,
                            Err(error)=>{
                                workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close);
                                window_close_requested=false;
                                let _=send_gui_message(&gui_event_tx,pane_id,MessageKind::Warn,format!("Remaining saves stopped: {error:#}"));
                                continue;
                            }
                        };
                        match &result {
                            SaveFlowResult::ShowPlan { .. } => dialog_owner = Some(pane_id),
                            SaveFlowResult::ShowUndoPlan { .. } => {
                                session.undo_slot = None;
                                dialog_owner = Some(pane_id);
                            }
                            SaveFlowResult::NoChanges => {
                                save_before_close.pop_front();
                                pending_events.push_back(AppEvent::ContinueSaveAndClose);
                            }
                            _ => {workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close);window_close_requested=false;},
                        }
                        if send_save_result(&gui_event_tx, pane_id, result).is_err() { return; }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::EjectRequested) => {
                        if waiting_eject.as_ref().is_some_and(|(owner, _)| *owner == pane_id) {
                            waiting_eject = None;
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                "Cancelled the pending safe removal request").is_err() {
                                return;
                            }
                            continue;
                        }
                        let Some(pane) = panes.get(&pane_id) else { continue; };
                        if removal_busy || !pane.save_controller.is_idle() {
                            if waiting_eject.is_some() {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                    "Another device is already waiting for safe removal").is_err() {
                                    return;
                                }
                            } else {
                                waiting_eject = Some((pane_id, pane.root.clone()));
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                    "Safe removal will ask for confirmation after operations stop. Cancel the current operation to stop sooner, or request removal again to cancel the wait.").is_err() {
                                    return;
                                }
                            }
                            continue;
                        }
                        let roots = panes.iter().map(|(&id, pane)| (id, pane.root.clone())).collect();
                        let events = event_tx.clone();
                        match thread::Builder::new().name("fyler-device-probe".into()).spawn(move || {
                            let result = EjectPlan::prepare(pane_id, roots).map_err(|error| format!("{error:#}"));
                            let _ = events.send(AppEvent::EjectPrepared { owner: pane_id, result });
                        }) {
                            Ok(_) => eject_preparing = true,
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Error,
                                    format!("Could not inspect the storage device: {error}")).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::EjectPrepared { owner, result } => {
                        eject_preparing = false;
                        if !panes.contains_key(&owner) {
                            continue;
                        }
                        let result = result.and_then(|plan| {
                            if preflight.pending || extract.is_preparing() || !plan.matches(&panes) || apply_owner.is_some()
                                || dialog_owner.is_some() || loader_owner.is_some() || transfer.is_running() || import.is_running()
                                || extract.is_running() || drag_out.is_busy()
                            {
                                Err("The device scope or pending operations changed. Retry safe removal when idle.".to_owned())
                            } else {
                                Ok(plan)
                            }
                        });
                        match result {
                            Ok(plan) => {
                                let lines = plan.affected.iter().map(|id| plan.roots[id].display().to_string()).collect();
                                if gui_event_tx.send(GuiEvent::ShowActionConfirm {
                                    zip_keep_both:None,
                                    title: "Safely remove device".to_owned(),
                                    approve_label: "Remove device".to_owned(),
                                    lines,
                                }).is_err() {
                                    return;
                                }
                                pending_eject = Some((owner, plan));
                                dialog_owner = Some(owner);
                            }
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, owner, MessageKind::Warn, error).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::EjectFinished { owner, result } => {
                        eject_running = false;
                        let (kind, message) = match result {
                            Ok(()) => (MessageKind::Info, "Windows confirmed safe removal".to_owned()),
                            Err(error) => (MessageKind::Warn, error),
                        };
                        if panes.contains_key(&owner)
                            && send_gui_message(&gui_event_tx, owner, kind, message).is_err()
                        {
                            return;
                        }
                    }
                    #[cfg(windows)]
                    AppEvent::Editor(pane_id, EditorEvent::PlaceIndexed { target, placement }) => {
                        if indexed_placement_pending || pane_id != active || dialog_owner.is_some()
                            || loader_owner.is_some() || apply_owner.is_some()
                            || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running()
                            || extract.is_awaiting() || extract.is_running() || drag_out.is_busy()
                        {
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                "Finish the current operation before opening an indexed result").is_err() { return; }
                            continue;
                        }
                        indexed_placement_pending = match start_indexed_placement(
                            runtime.handle(), &nvim_exe, &bindings, target, placement, pane_id,
                            &mut next_pane_id, &panes, &layout, &shared_ids, &event_tx, &book,
                        ) {
                            Ok(()) => true,
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                    format!("Could not prepare indexed result: {error:#}")).is_err() { return; }
                                false
                            }
                        };
                    }
                    #[cfg(windows)]
                    AppEvent::IndexedPanePrepared(prepared) => {
                        indexed_placement_pending = false;
                        if active != prepared.source || dialog_owner.is_some() || loader_owner.is_some()
                            || apply_owner.is_some() || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running() || extract.is_awaiting()
                            || extract.is_running() || drag_out.is_busy()
                        {
                            if send_gui_message(&gui_event_tx, prepared.source, MessageKind::Warn,
                                "Indexed placement expired; no existing pane was changed").is_err() { return; }
                            continue;
                        }
                        if finish_indexed_placement(*prepared, &mut panes, &mut layout, &mut active,
                            &mut last_active, &gui_event_tx, &book, &mut git, &mut catalogs,
                        ).is_err() { return; }
                    }
                    #[cfg(windows)]
                    AppEvent::Editor(pane_id, EditorEvent::ActOnIndexed { target, action }) => {
                        let Some(pane) = panes.get(&pane_id) else { continue; };
                        let prepared = (|| -> anyhow::Result<_> {
                            anyhow::ensure!(
                                !pane.engine.snapshot().dirty
                                    && !pane.save_controller.is_offline() && pane.save_controller.is_idle(),
                                "Save or discard edits in the active pane before using a search result"
                            );
                            anyhow::ensure!(!shell_dialogs.contains(&pane_id) && dialog_owner.is_none()
                                && apply_owner.is_none() && loader_owner.is_none()
                                && !transfer.is_awaiting() && !transfer.is_running()
                                && !import.is_awaiting() && !import.is_running()
                                && !extract.is_awaiting() && !extract.is_running() && !drag_out.is_busy(),
                                "Another file operation or dialog is in progress");
                            let (root, leaf) = indexed_path(&target).context("Indexed result expired")?;
                            let path = root.join(leaf.context("This action requires an ordinary local file")?);
                            anyhow::ensure!(
                                !panes.values().any(|other| other.id != pane_id && other.engine.snapshot().dirty
                                    && shell_paths_related(&path, &other.root)),
                                "Save or discard edits in the related pane before opening a Windows action"
                            );
                            Ok(path)
                        })();
                        match prepared {
                            Ok(path) => {
                                let events = event_tx.clone();
                                let spawned = thread::Builder::new().name("fyler-indexed-file-action".into()).spawn(move || {
                                    use fyler_core::editor::IndexedFileAction;
                                    let observed = (|| -> anyhow::Result<_> {
                                        anyhow::ensure!(indexed_destination(&target).is_some(), "Indexed result changed before dispatch");
                                        fyler_fsops::index_io::with_pinned_local_file(&path, &target.destination_id, &target.item_id, || {
                                            anyhow::ensure!(target.permit.current(), "Indexed result expired");
                                            Ok(super::shell_history::record(
                                                match &action {
                                                    IndexedFileAction::Open => "open-indexed",
                                                    IndexedFileAction::Properties => "properties-indexed",
                                                    IndexedFileAction::ShellMenu(item) => &item.verb,
                                                },
                                                std::slice::from_ref(&path),
                                                || match &action {
                                                    IndexedFileAction::Open => fyler_fsops::open::open_with_default_app(&path),
                                                    IndexedFileAction::Properties => shell_host::show(Dialog::Properties, std::slice::from_ref(&path)),
                                                    IndexedFileAction::ShellMenu(item) => {
                                                        anyhow::ensure!(item.enabled && fyler_fsops::shell_menu::supports_external(&item.verb),
                                                            "Shell item must use the reviewed file operation flow");
                                                        shell_host::invoke_menu(std::slice::from_ref(&path), false,
                                                            std::slice::from_ref(&target.item_id), item)
                                                    }
                                                },
                                            ))
                                        })
                                    })();
                                    let (result, history_error, paths) = match observed {
                                        Ok((result, history_error)) => (result, history_error, [path].into_iter().collect()),
                                        Err(error) => (Err(error), None, Default::default()),
                                    };
                                    let _ = events.send(AppEvent::ShellDialogFinished {
                                        pane_id, paths,
                                        result: result.map_err(|error| format!("{error:#}")), history_error,
                                    });
                                });
                                match spawned {
                                    Ok(_) => { shell_dialogs.insert(pane_id); }
                                    Err(error) => {
                                        if send_gui_message(&gui_event_tx, pane_id, MessageKind::Error,
                                            format!("Could not open indexed action: {error}")).is_err() { return; }
                                    }
                                }
                            }
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                    format!("{error:#}")).is_err() { return; }
                            }
                        }
                    }
                    AppEvent::Editor(pane_id, request @ (EditorEvent::OpenWith { .. } | EditorEvent::Properties { .. } | EditorEvent::RootProperties)) => {
                        let Some(pane) = panes.get(&pane_id) else {
                            continue;
                        };
                        let (dialog, selection) = match request {
                            EditorEvent::OpenWith { line } => (Dialog::OpenWith, ShellSelection::Rows { first: line, last: line }),
                            EditorEvent::Properties { first, last } => (Dialog::Properties, ShellSelection::Rows { first, last }),
                            EditorEvent::RootProperties => (Dialog::Properties, ShellSelection::Background),
                            _ => unreachable!(),
                        };
                        let busy = shell_dialogs.contains(&pane_id)
                            || dialog_owner.is_some() || apply_owner.is_some() || loader_owner.is_some()
                            || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running()
                            || extract.is_awaiting() || extract.is_running() || drag_out.is_busy();
                        let result = (|| -> anyhow::Result<()> {
                            anyhow::ensure!(!busy, "Another operation is in progress");
                            let paths = shell_dialog_targets(pane, dialog, selection)?;
                            anyhow::ensure!(
                                !panes.values().any(|other| other.id != pane_id
                                    && other.engine.snapshot().dirty
                                    && paths.iter().any(|path| shell_paths_related(path, &other.root))),
                                "Save or discard edits in the related pane before opening a Windows dialog"
                            );
                            let events = event_tx.clone();
                            thread::Builder::new().name("fyler-shell-dialog".into()).spawn(move || {
                                let (result, history_error) = super::shell_history::record(
                                    dialog.argument(), &paths, || shell_host::show(dialog, &paths),
                                );
                                let _ = events.send(AppEvent::ShellDialogFinished {
                                    pane_id, paths: paths.into_iter().collect(),
                                    result: result.map_err(|error| format!("{error:#}")), history_error,
                                });
                            })?;
                            Ok(())
                        })();
                        match result {
                            Ok(()) => { shell_dialogs.insert(pane_id); }
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Error, format!("{error:#}")).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::ShellDialogFinished { pane_id, paths, result, history_error } => {
                        shell_dialogs.remove(&pane_id);
                        if panes.contains_key(&pane_id)
                            && let Err(error) = result
                            && send_gui_message(&gui_event_tx, pane_id, MessageKind::Error, error).is_err()
                        {
                            return;
                        }
                        if panes.contains_key(&pane_id)
                            && let Some(error) = history_error
                            && send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn, error).is_err()
                        {
                            return;
                        }
                        for (id, pane) in &panes {
                            let paths = paths.iter()
                                .filter(|path| shell_paths_related(path, &pane.root))
                                .cloned().collect::<BTreeSet<_>>();
                            if !paths.is_empty() {
                                pending_events.push_back(AppEvent::ExternalChange(*id, fyler_fsops::watch::ExternalChange { paths }));
                            }
                        }
                    }
                    AppEvent::Editor(pane_id, EditorEvent::ShellDeleteRequested { first, last, changedtick }) => {
                        let Some(pane) = panes.get(&pane_id) else {
                            continue;
                        };
                        let snapshot = pane.engine.snapshot();
                        let busy = shell_dialogs.contains(&pane_id)
                            || dialog_owner.is_some()
                            || apply_owner.is_some()
                            || loader_owner.is_some()
                            || transfer.is_awaiting()
                            || transfer.is_running()
                            || import.is_awaiting()
                            || import.is_running()
                            || extract.is_awaiting()
                            || extract.is_running()
                            || drag_out.is_busy()
                            || !save_before_close.is_empty();
                        let result = (|| -> anyhow::Result<Vec<fyler_core::editor::EditorLine>> {
                            anyhow::ensure!(!busy, "Another operation is in progress");
                            anyhow::ensure!(snapshot.changedtick == changedtick, "The tree changed after the delete menu opened");
                            anyhow::ensure!(
                                !snapshot.dirty
                                    && !pane.crashed
                                    && !pane.save_controller.is_offline()
                                    && pane.save_controller.is_idle(),
                                "Shell delete requires a clean, online, idle pane"
                            );
                            let saved_lines = pane.save_controller.visible_lines();
                            anyhow::ensure!(
                                saved_lines.iter().map(|line| &line.text)
                                    .eq(snapshot.lines.iter().map(|line| &line.text)),
                                "The displayed tree no longer matches its saved entries"
                            );
                            anyhow::ensure!(
                                valid_saved_line_range(first, last, saved_lines.len()),
                                "The selected tree rows are no longer available"
                            );
                            let mut roots = Vec::with_capacity(last - first + 1);
                            for line in first..=last {
                                let (path, _) = pane.save_controller
                                    .resolve_line(&saved_lines, line)
                                    .ok_or_else(|| anyhow::anyhow!("Select saved entries for shell delete"))?;
                                roots.push(path);
                            }
                            let targets = roots.iter()
                                .map(|path| path.to_fs_path(&pane.root))
                                .collect::<Vec<_>>();
                            anyhow::ensure!(
                                !panes.values().any(|other| other.id != pane_id
                                    && other.engine.snapshot().dirty
                                    && targets.iter().any(|path| shell_paths_related(path, &other.root))),
                                "Save or discard edits in the related pane before deleting"
                            );
                            Ok(delete_saved_roots(&saved_lines, &pane.save_controller, &roots))
                        })();
                        match result {
                            Ok(lines) => pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::CommitRequested { changedtick, lines: lines.into() },
                            )),
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info, format!("{error:#}")).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::Editor(pane_id, event) => {
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        if session.crashed
                            && !matches!(
                                event,
                                EditorEvent::OpenFilePicker
                                    | EditorEvent::FeedbackRequested
                                    | EditorEvent::WindowCloseRequested
                                    | EditorEvent::WindowMaximizeRequested
                                    | EditorEvent::WindowMinimizeRequested
                                    | EditorEvent::CenterCursor { .. }
                            )
                        {
                            continue;
                        }
                        match event {
                            EditorEvent::FeedbackRequested => {
                                if let Some(reason) = feedback_start_rejection(
                                    dialog_owner.is_some() || feedback_open,
                                ) {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        reason,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                if feedback_endpoint.is_none() {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Warn,
                                        "Feedback is currently unavailable. Details: https://github.com/sg004baa/fyler.windows/blob/main/docs/PRIVACY.md / GitHub Issues: https://github.com/sg004baa/fyler.windows/issues",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                feedback_open = true;
                                if gui_event_tx.send(GuiEvent::ShowFeedback).is_err() {
                                    return;
                                }
                            }
                            EditorEvent::OpenFilePicker => {
                                if picker_selection_pending {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "Wait for the current search selection check to finish.",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let opened = match handle_open_file_picker(
                                    pane_id, picker_prefix,
                                    &session.save_controller,
                                    session.crashed,
                                    dialog_owner.is_some(),
                                    apply_owner.is_some(),
                                    transfer.is_awaiting() || import.is_awaiting() || extract.is_awaiting(),
                                    transfer.is_running() || import.is_running() || extract.is_running() || drag_out.is_busy(),
                                    &gui_event_tx,
                                ) {
                                    Ok(opened) => opened,
                                    Err(_) => return,
                                };
                                if opened {
                                    let root = session.root.clone();
                                    let include_hidden =
                                        session.save_controller.scan_options().show_hidden;
                                    catalogs.ensure_for(pane_id);
                                    picker_search.invalidate_pending();
                                    let other_roots=panes.iter()
                                        .filter(|(id,pane)|**id!=pane_id && pane.root!=root && available_for_navigation(pane))
                                        .map(|(&id,pane)|(id,pane.root.clone(),pane.save_controller.scan_options().show_hidden))
                                        .collect();
                                    active_picker = Some(ActivePicker {
                                        other_roots,
                                        pane_id,
                                        request_id: None,
                                        root,
                                        query: String::new(),
                                        include_hidden,
                                    });
                                }
                            }
                            EditorEvent::OpenRecycleBin { drive: _drive } => {
                                #[cfg(all(windows, target_env = "msvc"))]
                                if gui_event_tx.send(GuiEvent::ShowRecycleBin { drive: _drive }).is_err() {
                                    return;
                                }
                                #[cfg(not(all(windows, target_env = "msvc")))]
                                if send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Info,
                                    "The Recycle Bin view is only available in Windows MSVC builds.",
                                ).is_err() {
                                    return;
                                }
                            }
                            EditorEvent::CommitRequested { changedtick, lines } => {
                                if !save_before_close.is_empty() {
                                    let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                        "A save-and-close operation is waiting for its result.");
                                    continue;
                                }
                                if let Some(reason) = save_host_recovery.as_deref().or(
                                    (!pending_recovery.is_empty()).then_some("A recovery record is awaiting review"),
                                ) {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        format!("Review save recovery before saving again: {reason}"),
                                    ).is_err() {
                                        return;
                                    }
                                    continue;
                                }
                                if apply_owner.is_some()
                                    || dialog_owner.is_some()
                                    || transfer.is_awaiting()
                                    || transfer.is_running()
                                    || import.is_awaiting() || extract.is_awaiting()
                                    || import.is_running() || extract.is_running()
                                    || drag_out.is_busy()
                                {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "Another save is in progress",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let staged_undo = session.save_controller.has_undo_draft();
                                if staged_undo && !matches!(runtime.block_on(async {
                                    tokio::time::timeout(Duration::from_secs(2), session.nvim.lock_for_commit(changedtick)).await
                                }), Ok(Ok(true))) {
                                    let _ = session.engine.send(EditorCommand::SetModifiable(true));
                                    let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                        "Undo draft changed before save; review it and run :w again.");
                                    continue;
                                }
                                let result = session.save_controller.on_commit(changedtick, &lines);
                                if staged_undo && !matches!(result, SaveFlowResult::ShowUndoPlan { .. })
                                    && !session.save_controller.is_offline() {
                                    let _ = session.engine.send(EditorCommand::SetModifiable(true));
                                }
                                if matches!(result, SaveFlowResult::ShowPlan { .. } | SaveFlowResult::ShowUndoPlan { .. }) {
                                    if matches!(result, SaveFlowResult::ShowUndoPlan { .. }) {
                                        session.undo_slot = None;
                                    }
                                    dialog_owner = Some(pane_id);
                                }
                                if send_save_result(&gui_event_tx, pane_id, result).is_err() {
                                    return;
                                }
                            }
                            EditorEvent::RecoverEditsRequested => {
                                let result = (|| -> anyhow::Result<bool> {
                                    anyhow::ensure!(save_host_recovery.is_none()
                                        && pending_recovery.is_empty()
                                        && apply_owner.is_none()
                                        && dialog_owner.is_none()
                                        && loader_owner.is_none()
                                        && !transfer.is_running() && !import.is_running()
                                        && !extract.is_running() && !drag_out.is_busy(),
                                        "Finish the current operation or review its recovery record first");
                                    let store = checkpoint_store.as_ref().map_err(|error| anyhow::anyhow!("{error:#}"))?;
                                    let Some(record) = store.find(&session.root)? else { return Ok(false); };
                                    let tick = session.engine.snapshot().changedtick;
                                    session.save_controller.restore_checkpoint(store, pane_id.get(), &record)?;
                                    checkpoint_ticks.insert(pane_id, (session.root.clone(), tick));
                                    Ok(true)
                                })();
                                let (kind, message) = match result {
                                    Ok(true) => (MessageKind::Info, "Unsaved edits restored. Review them before saving.".to_owned()),
                                    Ok(false) => (MessageKind::Info, "No saved edit checkpoint for this folder.".to_owned()),
                                    Err(error) => (MessageKind::Warn, format!("Could not restore unsaved edits: {error:#}")),
                                };
                                if send_view_state(&gui_event_tx, pane_id, &mut session.save_controller, &session.computed_dir_sizes).is_err()
                                    || send_gui_message(&gui_event_tx, pane_id, kind, message).is_err() { return; }
                            }
                            EditorEvent::UndoRequested | EditorEvent::UndoStageRequested { .. } => {
                                let stage_tick = match event {
                                    EditorEvent::UndoStageRequested { changedtick } => Some(changedtick),
                                    _ => None,
                                };
                                if let Some(reason) = save_host_recovery.as_deref().or(
                                    (!pending_recovery.is_empty()).then_some("A recovery record is awaiting review"),
                                ) {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        format!("Review save recovery before undoing file operations: {reason}"),
                                    ).is_err() {
                                        return;
                                    }
                                    continue;
                                }
                                if session.undo_slot.is_none()
                                    && !session.engine.snapshot().dirty
                                    && session.save_controller.is_idle()
                                    && !session.save_controller.is_offline()
                                    && let Some(journal) = &journal
                                {
                                    match journal.latest_for_root(&session.root) {
                                        Ok(slot) => session.undo_slot = slot,
                                        Err(error) => {
                                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Error,
                                                format!("Could not read file operations for undo: {error:#}")).is_err() {
                                                return;
                                            }
                                            continue;
                                        }
                                    }
                                }
                                if let Some(reason) = undo_rejection(
                                    session.engine.snapshot().dirty,
                                    session.undo_slot.is_none(),
                                    session.save_controller.is_offline(),
                                    apply_owner.is_some()
                                        || dialog_owner.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running()
                                        || drag_out.is_busy(),
                                ) {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        reason,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let Some(transaction) = session.undo_slot.as_ref().cloned() else {
                                    continue;
                                };
                                let tick = stage_tick.unwrap_or_else(||session.engine.snapshot().changedtick);
                                match session.save_controller.prepare_undo_draft(&transaction) {
                                    Ok(draft) => {
                                        let result = session.save_controller.install_undo_draft(draft, tick, |tick, expected, edited| {
                                            runtime.block_on(async {
                                                tokio::time::timeout(Duration::from_secs(2), session.nvim.stage_undo_checked(tick, expected, edited)).await?
                                            })
                                        });
                                        let (kind, message) = match result {
                                            Ok(()) => (MessageKind::Info, "Undo staged. Save with :w or revert the draft with u.".to_owned()),
                                            Err(error) => (MessageKind::Warn, format!("Could not stage Undo: {error:#}")),
                                        };
                                        if send_gui_message(&gui_event_tx, pane_id, kind, message).is_err() { return; }
                                        continue;
                                    }
                                    Err(error) if stage_tick.is_some() || session.save_controller.has_undo_draft() => {
                                        if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                            format!("Could not stage Undo: {error:#}")).is_err() { return; }
                                        continue;
                                    }
                                    // Explicit recovery command may review an opaque
                                    // transaction that a single listing cannot show.
                                    Err(_) => {
                                        if let Err(error) = session.save_controller.verify_root_identity() {
                                            let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn, error.to_string());
                                            continue;
                                        }
                                    }
                                }
                                session.undo_slot = None;
                                let restore_transaction = transaction.clone();
                                let result = session.save_controller.request_undo(transaction);
                                match &result {
                                    SaveFlowResult::ShowUndoPlan { .. } => {
                                        dialog_owner = Some(pane_id);
                                    }
                                    SaveFlowResult::UndoNothingLeft { .. } => {
                                        if let Some(journal) = &journal
                                            && let Err(error) =
                                                journal.discard_committed(&restore_transaction.id)
                                        {
                                            eprintln!(
                                                "Failed to discard undo journal: {error:#}"
                                            );
                                        }
                                    }
                                    SaveFlowResult::Ignored => {
                                        session.undo_slot = Some(restore_transaction);
                                    }
                                    _ => {
                                        session.undo_slot = Some(restore_transaction);
                                    }
                                }
                                if send_save_result(&gui_event_tx, pane_id, result).is_err() {
                                    return;
                                }
                            }
                            EditorEvent::ActivateLine { line } => {
                                let outcome = match handle_activate_line(
                                    pane_id,
                                    &mut session.save_controller,
                                    session.engine.as_ref(),
                                    &session.root,
                                    line,
                                    &gui_event_tx,
                                    &session.computed_dir_sizes,
                                ) {
                                    Ok(outcome) => outcome,
                                    Err(_) => return,
                                };
                                match outcome {
                                    ActivateOutcome::Done => {}
                                    ActivateOutcome::Toggled => {
                                        // 折りたたみ/展開で可視行が変わったので、キャッシュ済み
                                        // statusからgit badgeを再マップして祖先ロールアップを追従させる。
                                        if send_git_badges_from_cache(
                                            pane_id,
                                            session,
                                            &gui_event_tx,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    ActivateOutcome::Load(dir) => {
                                        if request_directory_load(
                                            pane_id,
                                            dir,
                                            line,
                                            session,
                                            &shared_ids,
                                            &event_tx,
                                            &mut loader_owner,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    ActivateOutcome::FollowLink(new_root) => {
                                        if request_session_root_change(
                                            pane_id,
                                            new_root,
                                            None,
                                            RootChangeIntent::FollowLink,
                                            session,
                                            &shared_ids,
                                            &event_tx,
                                            &gui_event_tx,
                                            &mut loader_owner,
                                            &mut dialog_owner,
                                            feedback_open
                                                || apply_owner.is_some()
                                                || transfer.is_awaiting()
                                                || transfer.is_running()
                                                || import.is_awaiting()
                                                || extract.is_awaiting()
                                                || import.is_running()
                                                || extract.is_running()
                                                || drag_out.is_busy(),
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                            }
                            EditorEvent::NavigateInto { line } => {
                                let snapshot = session.engine.snapshot();
                                let Some(editor_line) = snapshot.lines.get(line) else {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        "Line to navigate to was not found",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                };
                                if !matches!(
                                    fyler_core::grammar::split_id_prefix(&editor_line.text),
                                    PrefixParse::WithId { .. }
                                ) {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "This is not a saved directory line",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let (new_root, root_change_intent) = match session
                                    .save_controller
                                    .resolve_line(&snapshot.lines, line)
                                {
                                    Some((path, EntryKind::Dir)) => (
                                        path.to_fs_path(&session.root),
                                        RootChangeIntent::Normal,
                                    ),
                                    Some((path, EntryKind::Symlink)) => {
                                        let fs_path = path.to_fs_path(&session.root);
                                        match fyler_fsops::link::resolve_link_dir(&fs_path) {
                                            Ok(Some(dir)) => (dir, RootChangeIntent::FollowLink),
                                            Ok(None) => {
                                                if send_gui_message(
                                                    &gui_event_tx,
                                                    pane_id,
                                                    MessageKind::Info,
                                                    "Link does not point to a directory",
                                                )
                                                .is_err()
                                                {
                                                    return;
                                                }
                                                continue;
                                            }
                                            Err(error) => {
                                                if send_gui_message(
                                                    &gui_event_tx,
                                                    pane_id,
                                                    MessageKind::Error,
                                                    format!(
                                                        "Failed to resolve link: {error:#}"
                                                    ),
                                                )
                                                .is_err()
                                                {
                                                    return;
                                                }
                                                continue;
                                            }
                                        }
                                    }
                                    Some((_, EntryKind::File)) | None => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Info,
                                            "This is not a directory line",
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        continue;
                                    }
                                };
                                if request_session_root_change(
                                    pane_id,
                                    new_root,
                                    None,
                                    root_change_intent,
                                    session,
                                    &shared_ids,
                                    &event_tx,
                                    &gui_event_tx,
                                    &mut loader_owner,
                                    &mut dialog_owner,
                                    feedback_open
                                        || apply_owner.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running()
                                        || drag_out.is_busy(),
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::OpenTerminal { line } => {
                                let snapshot = session.engine.snapshot();
                                if handle_open_terminal(
                                    pane_id,
                                    &session.save_controller,
                                    &snapshot.lines,
                                    &session.root,
                                    line,
                                    terminal_kind,
                                    session.crashed,
                                    dialog_owner.is_some(),
                                    apply_owner.is_some(),
                                    transfer.is_awaiting() || import.is_awaiting() || extract.is_awaiting(),
                                    transfer.is_running() || import.is_running() || extract.is_running() || drag_out.is_busy(),
                                    &gui_event_tx,
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::OpenAsAdmin { line } => {
                                let snapshot = session.engine.snapshot();
                                if handle_open_as_admin(
                                    pane_id,
                                    &session.save_controller,
                                    &snapshot.lines,
                                    &session.root,
                                    line,
                                    session.crashed,
                                    dialog_owner.is_some(),
                                    apply_owner.is_some(),
                                    transfer.is_awaiting() || import.is_awaiting() || extract.is_awaiting(),
                                    transfer.is_running() || import.is_running() || extract.is_running() || drag_out.is_busy(),
                                    &gui_event_tx,
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::CreateShortcut { line } => {
                                let rejection = tree_edit_rejection(
                                    dialog_owner.is_some() || pending_shortcut.is_some(),
                                    apply_owner.is_some(),
                                    transfer.is_awaiting(),
                                    transfer.is_running() || drag_out.is_busy(),
                                    session.crashed,
                                    session.save_controller.is_idle(),
                                );
                                let snapshot = session.engine.snapshot();
                                match handle_create_shortcut(
                                    pane_id,
                                    &session.save_controller,
                                    &snapshot.lines,
                                    &session.root,
                                    line,
                                    rejection,
                                    &gui_event_tx,
                                ) {
                                    Ok(Some(pending)) => pending_shortcut = Some(pending),
                                    Ok(None) => {}
                                    Err(_) => return,
                                }
                            }
                            EditorEvent::ExtractArchive { line } => {
                                let snapshot = session.engine.snapshot();
                                let pane_state = TransferPaneState {
                                    dirty: snapshot.dirty,
                                    idle: session.save_controller.is_idle(),
                                    crashed: session.crashed,
                                    offline: session.save_controller.is_offline(),
                                };
                                if handle_extract_request(
                                    pane_id,
                                    &session.save_controller,
                                    &snapshot.lines,
                                    &session.root,
                                    snapshot.changedtick,
                                    line,
                                    pane_state,
                                    apply_owner.is_some()
                                        || dialog_owner.is_some()
                                        || loader_owner.is_some()
                                        || preflight.pending
                                        || pending_eject.is_some()
                                        || active_picker.is_some()
                                        || picker_selection_pending
                                        || feedback_open
                                        || !pending_recovery.is_empty()
                                        || save_host_recovery.is_some()
                                        || !save_before_close.is_empty()
                                        || waiting_eject.is_some()
                                        || eject_preparing
                                        || eject_running
                                        || pending_shortcut.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting()
                                        || import.is_running()
                                        || extract.is_awaiting()
                                        || extract.is_running()
                                        || drag_out.is_busy(),
                                    &mut extract,
                                    &mut archive_owner,
                                    &event_tx,
                                    &gui_event_tx,
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::CompressArchive { lines, destination } => {
                                #[cfg(windows)]
                                {
                                    let snapshot = session.engine.snapshot();
                                    let pane_state = TransferPaneState {
                                        dirty: snapshot.dirty,
                                        idle: session.save_controller.is_idle(),
                                        crashed: session.crashed,
                                        offline: session.save_controller.is_offline(),
                                    };
                                    if handle_compress_request(
                                        pane_id,
                                        &session.save_controller,
                                        &snapshot.lines,
                                        &session.root,
                                        snapshot.changedtick,
                                        &lines,
                                        destination,
                                        pane_state,
                                        apply_owner.is_some()
                                            || dialog_owner.is_some()
                                            || loader_owner.is_some()
                                            || preflight.pending
                                            || pending_eject.is_some()
                                            || active_picker.is_some()
                                            || picker_selection_pending
                                            || feedback_open
                                            || !pending_recovery.is_empty()
                                            || save_host_recovery.is_some()
                                            || !save_before_close.is_empty()
                                            || waiting_eject.is_some()
                                            || eject_preparing
                                            || eject_running
                                            || pending_shortcut.is_some()
                                            || transfer.is_awaiting()
                                            || transfer.is_running()
                                            || import.is_awaiting()
                                            || import.is_running()
                                            || extract.is_awaiting()
                                            || extract.is_running()
                                            || drag_out.is_busy(),
                                        &mut extract,
                                        &mut archive_owner,
                                        &event_tx,
                                        &gui_event_tx,
                                    ).is_err() {
                                        return;
                                    }
                                }
                                #[cfg(not(windows))]
                                {
                                    let _ = (lines, destination);
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "ZIP compression is only supported on Windows",
                                    ).is_err() {
                                        return;
                                    }
                                }
                            }
                            EditorEvent::YankPath { line } => {
                                if handle_yank_path(
                                    pane_id,
                                    &session.save_controller,
                                    session.engine.as_ref(),
                                    &session.root,
                                    line,
                                    &gui_event_tx,
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::NavigateParent => {
                                if session.root_entered_via_link {
                                    if perform_history_back(
                                        pane_id,
                                        session,
                                        &shared_ids,
                                        &event_tx,
                                        &gui_event_tx,
                                        &mut loader_owner,
                                        &mut dialog_owner,
                                        feedback_open
                                            || apply_owner.is_some()
                                            || transfer.is_awaiting()
                                            || transfer.is_running()
                                            || import.is_awaiting() || extract.is_awaiting()
                                            || import.is_running() || extract.is_running()
                                            || drag_out.is_busy(),
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let cursor_target = session.root.file_name().map(OsStr::to_owned);
                                let Some(new_root) = session.root.parent().map(Path::to_path_buf)
                                else {
                                    let drives = fyler_fsops::drives::list_drives();
                                    let message = if drives.len() >= 2 {
                                        format!(
                                            "No parent directory | Drives: {} (use :cd to navigate)",
                                            format_drive_paths(&drives)
                                        )
                                    } else {
                                        "No parent directory".to_owned()
                                    };
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        message,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                };
                                if request_session_root_change(
                                    pane_id,
                                    new_root,
                                    cursor_target,
                                    RootChangeIntent::Normal,
                                    session,
                                    &shared_ids,
                                    &event_tx,
                                    &gui_event_tx,
                                    &mut loader_owner,
                                    &mut dialog_owner,
                                    feedback_open
                                        || apply_owner.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running()
                                        || drag_out.is_busy(),
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::HistoryBack => {
                                if perform_history_back(
                                    pane_id,
                                    session,
                                    &shared_ids,
                                    &event_tx,
                                    &gui_event_tx,
                                    &mut loader_owner,
                                    &mut dialog_owner,
                                    feedback_open
                                        || apply_owner.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running()
                                        || drag_out.is_busy(),
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::HistoryForward => {
                                if !session.history.can_go_forward() {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "No later location in history",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let entry = session
                                    .history
                                    .pop_forward()
                                    .expect("checked can_go_forward");
                                let restore = entry.clone();
                                let outcome = request_session_root_change(
                                    pane_id,
                                    entry.root,
                                    entry.cursor_target,
                                    RootChangeIntent::HistoryForward {
                                        collapsed: entry.collapsed,
                                        entered_via_link: entry.entered_via_link,
                                    },
                                    session,
                                    &shared_ids,
                                    &event_tx,
                                    &gui_event_tx,
                                    &mut loader_owner,
                                    &mut dialog_owner,
                                    feedback_open
                                        || apply_owner.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running()
                                        || drag_out.is_busy(),
                                );
                                match outcome {
                                    Ok(RootChangeRequestOutcome::Started) => {}
                                    Ok(RootChangeRequestOutcome::Rejected) => {
                                        session.history.restore_forward(restore);
                                    }
                                    Err(_) => return,
                                }
                                if send_history_state(&gui_event_tx, pane_id, session).is_err() {
                                    return;
                                }
                            }
                            indexed @ (EditorEvent::RevealIndexed(_) | EditorEvent::EditIndexed { .. }) => {
                                let (target, edit) = match indexed {
                                    EditorEvent::RevealIndexed(target) => (target, None),
                                    EditorEvent::EditIndexed { target, edit } =>
                                        (target, Some((edit, session.engine.snapshot().changedtick))),
                                    _ => unreachable!(),
                                };
                                let Some((new_root, leaf)) = indexed_path(&target) else {
                                    if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                        "Indexed result changed or is unavailable. No action was taken.").is_err() {return}
                                    continue;
                                };
                                if request_session_root_change(
                                    pane_id, new_root, leaf, RootChangeIntent::Indexed { target, edit },
                                    session, &shared_ids, &event_tx, &gui_event_tx,
                                    &mut loader_owner, &mut dialog_owner,
                                    feedback_open || apply_owner.is_some() || transfer.is_awaiting()
                                        || transfer.is_running() || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running() || drag_out.is_busy(),
                                ).is_err() {return}
                            }
                            EditorEvent::NavigateAnchor { from, location } => {
                                #[cfg(all(windows, target_env = "msvc"))]
                                {
                                    use fyler_core::editor::{AnchorLocation, Mode};
                                    let snapshot = session.engine.snapshot();
                                    if active != pane_id || session.root != from
                                        || snapshot.dirty || snapshot.mode != Mode::Normal
                                        || !available_for_navigation(session) {
                                        continue;
                                    }
                                    let busy = feedback_open || apply_owner.is_some() || transfer.is_awaiting()
                                        || transfer.is_running() || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running() || drag_out.is_busy();
                                    if location == AnchorLocation::RecycleBin {
                                        if !busy && loader_owner.is_none() && dialog_owner.is_none()
                                            && gui_event_tx.send(GuiEvent::ShowRecycleBin { drive: None }).is_err()
                                        {
                                            return;
                                        }
                                        continue;
                                    }
                                    let Some(target) = fyler_fsops::known_folders::anchor_path(location) else {
                                        if send_gui_message(&gui_event_tx, pane_id, MessageKind::Info,
                                            format!("{} is not available on this PC.", location.label()),
                                        ).is_err() { return; }
                                        continue;
                                    };
                                    if target != session.root && request_session_root_change(
                                        pane_id, target, None, RootChangeIntent::Anchor, session,
                                        &shared_ids, &event_tx, &gui_event_tx, &mut loader_owner,
                                        &mut dialog_owner, busy,
                                    ).is_err() { return; }
                                }
                                #[cfg(not(all(windows, target_env = "msvc")))]
                                let _ = (from, location);
                            }
                            EditorEvent::NavigateTrail { from, target } => {
                                if active != pane_id {
                                    continue;
                                }
                                let snapshot = session.engine.snapshot();
                                let Some(target) = crate::workspace_studio::trail_navigation(
                                    &session.root, &from, &target, &snapshot,
                                    session.save_controller.baseline(),
                                ) else {
                                    if send_gui_message(
                                        &gui_event_tx, pane_id, MessageKind::Info,
                                        "Trail selection is no longer current; choose it again.",
                                    ).is_err() { return; }
                                    continue;
                                };
                                if request_session_root_change(
                                    pane_id,
                                    target,
                                    None,
                                    RootChangeIntent::Normal,
                                    session,
                                    &shared_ids,
                                    &event_tx,
                                    &gui_event_tx,
                                    &mut loader_owner,
                                    &mut dialog_owner,
                                    feedback_open || apply_owner.is_some() || transfer.is_awaiting()
                                        || transfer.is_running() || import.is_awaiting()
                                        || extract.is_awaiting() || import.is_running()
                                        || extract.is_running() || drag_out.is_busy(),
                                ).is_err() { return; }
                            }
                            EditorEvent::ChangeDirectory { query } => {
                                let Some(query) = query else {
                                    let drives = fyler_fsops::drives::list_drives();
                                    let message = if drives.len() >= 2 {
                                        format!(
                                            "Current: {} | Drives: {}",
                                            session.root.display(),
                                            format_drive_paths(&drives)
                                        )
                                    } else {
                                        format!("Current: {}", session.root.display())
                                    };
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        message,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                };
                                let home = std::env::home_dir();
                                let Some(new_root) =
                                    resolve_cd_target(&query, &session.root, home.as_deref())
                                else {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        format!("Failed to resolve path: {query}"),
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                };
                                if request_session_root_change(
                                    pane_id,
                                    new_root,
                                    None,
                                    RootChangeIntent::Normal,
                                    session,
                                    &shared_ids,
                                    &event_tx,
                                    &gui_event_tx,
                                    &mut loader_owner,
                                    &mut dialog_owner,
                                    feedback_open
                                        || apply_owner.is_some()
                                        || transfer.is_awaiting()
                                        || transfer.is_running()
                                        || import.is_awaiting() || extract.is_awaiting()
                                        || import.is_running() || extract.is_running()
                                        || drag_out.is_busy(),
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::JumpBookmark { query } => {
                                let recent = super::config::load_recent_roots();
                                let Some(query) = query else {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        bookmark_list_message(&bookmarks, &recent),
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                };
                                match resolve_bookmark_query(&query, &bookmarks, &recent) {
                                    BookmarkResolution::Resolved(new_root) => {
                                        if request_session_root_change(
                                            pane_id,
                                            new_root,
                                            None,
                                            RootChangeIntent::Normal,
                                            session,
                                            &shared_ids,
                                            &event_tx,
                                            &gui_event_tx,
                                            &mut loader_owner,
                                            &mut dialog_owner,
                                            feedback_open
                                                || apply_owner.is_some()
                                                || transfer.is_awaiting()
                                                || transfer.is_running()
                                                || import.is_awaiting() || extract.is_awaiting()
                                                || import.is_running() || extract.is_running()
                                                || drag_out.is_busy(),
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    BookmarkResolution::Ambiguous(names) => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Error,
                                            format!(
                                                "Bookmark name is ambiguous: {query} ({})",
                                                names.join(", ")
                                            ),
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    BookmarkResolution::NotFound => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Error,
                                            format!(
                                                "Bookmark or recent root was not found: {query}"
                                            ),
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                            }
                            EditorEvent::ToggleHidden => {
                                if session.engine.snapshot().dirty {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "Cannot toggle hidden files while editing. Save or discard changes.",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                let lines = match session.save_controller.toggle_hidden() {
                                    Ok(lines) => lines,
                                    Err(error) => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Error,
                                            format!(
                                                "Failed to toggle hidden files: {error:#}"
                                            ),
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        if session.save_controller.is_offline()
                                            && send_view_state(
                                                &gui_event_tx,
                                                pane_id,
                                                &mut session.save_controller,
                                                &session.computed_dir_sizes,
                                            )
                                            .is_err()
                                        {
                                            return;
                                        }
                                        continue;
                                    }
                                };
                                // 隠しファイル表示切替はrescanでbaselineが変わり得るため、
                                // カーソル行dirサイズのoverlayを破棄する(issue #38フォローアップ、案B)。
                                session.computed_dir_sizes.clear();
                                if let Err(error) = session.engine.send(EditorCommand::SetLines {
                                    lines,
                                    cursor_line: None,
                                }) && send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Error,
                                    format!("Failed to update hidden-file view: {error:#}"),
                                )
                                .is_err()
                                {
                                    return;
                                }
                                if send_view_state(
                                    &gui_event_tx,
                                    pane_id,
                                    &mut session.save_controller,
                                    &session.computed_dir_sizes,
                                )
                                .is_err()
                                {
                                    return;
                                }
                                git.request(pane_id, session.root.clone());
                            }
                            EditorEvent::RefreshRequested => {
                                // baselineを再同期する操作のため、カーソル行dirサイズの
                                // overlayと実行中ジョブを破棄する(issue #38フォローアップ、案B)。
                                invalidate_dir_size_overlay(
                                    &mut session.dir_size_job,
                                    &mut session.computed_dir_sizes,
                                );
                                let snapshot = session.engine.snapshot();
                                let cursor_target = session
                                    .save_controller
                                    .resolve_line(&snapshot.lines, snapshot.cursor.line)
                                    .map(|(path, _)| path);
                                let globally_busy = feedback_open
                                    || apply_owner.is_some()
                                    || transfer.is_awaiting()
                                    || transfer.is_running()
                                    || loader_owner.is_some()
                                    || dialog_owner.is_some();
                                match refresh_gate(
                                    session.crashed,
                                    session.save_controller.is_offline(),
                                    snapshot.dirty,
                                    session.save_controller.is_idle(),
                                    globally_busy,
                                ) {
                                    RefreshGate::Reject(message) => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Info,
                                            message,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    RefreshGate::RetryOffline => {
                                        if !eject_running {
                                            start_folder_scan(session, &event_tx, FolderScanReason::Retry { interactive: true });
                                        }
                                    }
                                    RefreshGate::Allow => {
                                        match session.save_controller.refresh(cursor_target.as_ref())
                                        {
                                            Ok(()) => {
                                                if session.watch_degraded {
                                                    match fyler_fsops::watch::watch(
                                                        &session.root,
                                                        session.watch_tx.clone(),
                                                    ) {
                                                        Ok(watcher) => {
                                                            session.watcher = Some(watcher);
                                                            session.watch_degraded = false;
                                                        }
                                                        Err(error) => {
                                                            if send_gui_message(
                                                                &gui_event_tx,
                                                                pane_id,
                                                                MessageKind::Warn,
                                                                format!(
                                                                    "Failed to restart the file watcher: {error:#}"
                                                                ),
                                                            )
                                                            .is_err()
                                                            {
                                                                return;
                                                            }
                                                        }
                                                    }
                                                }
                                                if send_view_state(
                                                    &gui_event_tx,
                                                    pane_id,
                                                    &mut session.save_controller,
                                                    &session.computed_dir_sizes,
                                                )
                                                .is_err()
                                                {
                                                    return;
                                                }
                                                git.request(pane_id, session.root.clone());
                                            }
                                            Err(error) => {
                                                if send_save_result(
                                                    &gui_event_tx,
                                                    pane_id,
                                                    SaveFlowResult::WentOffline(error.to_string()),
                                                )
                                                .is_err()
                                                {
                                                    return;
                                                }
                                                if send_view_state(
                                                    &gui_event_tx,
                                                    pane_id,
                                                    &mut session.save_controller,
                                                    &session.computed_dir_sizes,
                                                )
                                                .is_err()
                                                {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            EditorEvent::DirSizeRequested { line } => {
                                if request_dir_size(pane_id, line, session, &gui_event_tx, &event_tx)
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            EditorEvent::Fold { op, line } => {
                                let snapshot = session.engine.snapshot();
                                if snapshot.dirty {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "Cannot change folds while editing. Save with :w or undo the changes.",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }

                                match session.save_controller.fold(&snapshot.lines, line, op) {
                                    FoldResult::Applied { lines, cursor_line } => {
                                        if let Err(error) =
                                            session.engine.send(EditorCommand::SetLines {
                                                lines,
                                                cursor_line,
                                            })
                                        {
                                            if send_gui_message(
                                                &gui_event_tx,
                                                pane_id,
                                                MessageKind::Error,
                                                format!(
                                                    "Failed to update folded view: {error:#}"
                                                ),
                                            )
                                            .is_err()
                                            {
                                                return;
                                            }
                                            continue;
                                        }
                                        if send_view_state(
                                            &gui_event_tx,
                                            pane_id,
                                            &mut session.save_controller,
                                            &session.computed_dir_sizes,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        if send_git_badges_from_cache(
                                            pane_id,
                                            session,
                                            &gui_event_tx,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    FoldResult::NotFound => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Info,
                                            "Failed to resolve the entry on this line",
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    FoldResult::CannotExpandIncomplete => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Info,
                                            "Cannot expand: directory could not be read (access denied or unavailable)",
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    FoldResult::NeedsLoad { dir } => {
                                        if request_directory_load(
                                            pane_id,
                                            dir,
                                            line,
                                            session,
                                            &shared_ids,
                                            &event_tx,
                                            &mut loader_owner,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    FoldResult::NeedsLoadRecursive { dirs } => {
                                        if request_recursive_load(
                                            pane_id,
                                            dirs,
                                            line,
                                            op,
                                            session,
                                            &shared_ids,
                                            &event_tx,
                                            &gui_event_tx,
                                            &mut loader_owner,
                                            &mut dialog_owner,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    FoldResult::NoOp | FoldResult::Busy => {}
                                }
                            }
                            EditorEvent::Filter(query) => {
                                if pane_id != active || removal_busy || session.crashed { continue; }
                                let result = session.save_controller.install_filter(&query, |tick| {
                                    runtime.block_on(async {
                                        tokio::time::timeout(Duration::from_secs(2),session.nvim.lock_for_commit(tick)).await?
                                    })
                                });
                                let (kind,text) = match result {
                                    Ok(count) => {
                                        if send_view_state(&gui_event_tx, pane_id, &mut session.save_controller, &session.computed_dir_sizes).is_err() {return;}
                                        (MessageKind::Info, if query.is_empty() { "Filter cleared".to_owned() } else {
                                            format!("Filter: {count} rows · :Filter clears · directories read-only")
                                        })
                                    }
                                    Err(e) => (MessageKind::Warn,format!("Filter: {e:#}")),
                                };
                                if send_gui_message(&gui_event_tx,pane_id,kind,text).is_err() {return;}
                            }
                            EditorEvent::ChangeSort { query } => {
                                let Some(query) = query else {
                                    let (key, reverse) =
                                        session.save_controller.sort_state();
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        sort_state_message(key, reverse),
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                };

                                let (key, reverse) = match parse_sort_query(&query) {
                                    Ok(sort) => sort,
                                    Err(error) => {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Error,
                                            error,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        continue;
                                    }
                                };
                                if session.engine.snapshot().dirty {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "Cannot change sorting while editing. Save or discard changes.",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                if !session.save_controller.is_idle() {
                                    continue;
                                }

                                let lines =
                                    match session.save_controller.change_sort(key, reverse) {
                                        Ok(lines) => lines,
                                        Err(error) => {
                                            if send_gui_message(
                                                &gui_event_tx,
                                                pane_id,
                                                MessageKind::Error,
                                                format!(
                                                    "Failed to change sorting: {error:#}"
                                                ),
                                            )
                                            .is_err()
                                            {
                                                return;
                                            }
                                            if session.save_controller.is_offline()
                                                && send_view_state(
                                                    &gui_event_tx,
                                                    pane_id,
                                                    &mut session.save_controller,
                                                    &session.computed_dir_sizes,
                                                )
                                                .is_err()
                                            {
                                                return;
                                            }
                                            continue;
                                        }
                                    };
                                // 明示`:sort`が成立したのでDownloadsの自動既定を以後適用しない
                                // (セッション中はsticky。root変更でもクリアしない)。
                                session.sort_explicit = true;
                                // 並び替えはrescanでbaselineが変わり得るため、カーソル行dir
                                // サイズのoverlayを破棄する(issue #38フォローアップ、案B)。
                                session.computed_dir_sizes.clear();
                                if let Err(error) = session.engine.send(EditorCommand::SetLines {
                                    lines,
                                    cursor_line: None,
                                }) {
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        format!("Failed to update sorted view: {error:#}"),
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    continue;
                                }
                                if send_view_state(
                                    &gui_event_tx,
                                    pane_id,
                                    &mut session.save_controller,
                                    &session.computed_dir_sizes,
                                )
                                .is_err()
                                    || send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        sort_state_message(key, reverse),
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            event => {
                                if gui_event_tx
                                    .send(GuiEvent::Editor { pane_id, event })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::ResolvePreview{pane_id,request,revision,line}=>{
                        let source=panes.get(&pane_id).filter(|pane|pane_id==active&&!pane.crashed&&!pane.save_controller.is_offline()).and_then(|pane|{
                            let snapshot=pane.engine.snapshot();
                            if snapshot.dirty || snapshot.revision!=revision{return None}
                            let (path,EntryKind::File|EntryKind::Dir)=pane.save_controller.resolve_line(&snapshot.lines,line)? else{return None};
                            Some(Box::new(fyler_gui::app::PreviewAddress{
                                path:path.to_fs_path(&pane.root),
                                root:pane.root.clone(),
                                identity:pane.save_controller.bound_root_identity()?,
                            }))
                        });
                        if gui_event_tx.send(GuiEvent::PreviewSource{pane_id,request,source}).is_err(){return;}
                    }
                    AppEvent::RequestPaneFocus(pane_id) => {
                        if pane_id != active && panes.contains_key(&pane_id) {
                            let visible=layout.visible(pane_id);
                            last_active=if visible.contains(active) {active} else {visible.sibling_leaf(pane_id).unwrap_or(pane_id)};
                            active = pane_id;
                            layout.remember(active);
                            if gui_event_tx
                                .send(GuiEvent::LayoutChanged {
                                    layout: layout.clone(),
                                    active,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::TreeRowClicked {
                        pane_id,
                        line,
                        kind,
                    } => {
                        let was_active = pane_id == active;
                        if !was_active {
                            if !panes.contains_key(&pane_id) {
                                continue;
                            }
                            let visible=layout.visible(pane_id);
                            last_active=if visible.contains(active) {active} else {visible.sibling_leaf(pane_id).unwrap_or(pane_id)};
                            active = pane_id;
                            layout.remember(active);
                            if gui_event_tx
                                .send(GuiEvent::LayoutChanged {
                                    layout: layout.clone(),
                                    active,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        let Some(session) = panes.get(&pane_id) else {
                            continue;
                        };
                        if session.crashed {
                            continue;
                        }
                        // inactiveだったpaneのclickは focus切替+カーソル移動までで、
                        // double/shift相当の副作用は起こさない(仕様通り単発click扱い)。
                        if !was_active {
                            if let Err(error) =
                                session.engine.send(EditorCommand::SetCursorLine(line))
                                && send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Error,
                                    format!("Failed to move cursor: {error:#}"),
                                )
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        match kind {
                            TreeRowClickKind::Single => {
                                if let Err(error) =
                                    session.engine.send(EditorCommand::SetCursorLine(line))
                                    && send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        format!("Failed to move cursor: {error:#}"),
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            TreeRowClickKind::Double => {
                                // 既存のEditorEvent::ActivateLine経路をそのまま再利用する
                                // (handle_activate_lineの再実装禁止)。
                                pending_events.push_front(AppEvent::Editor(
                                    pane_id,
                                    EditorEvent::ActivateLine { line },
                                ));
                            }
                            TreeRowClickKind::Shift => {
                                // anchorはclick前(このイベント処理時点)のカーソル行。
                                let anchor = session.engine.snapshot().cursor.line;
                                if let Err(error) = session
                                    .engine
                                    .send(EditorCommand::SelectLines { anchor, head: line })
                                    && send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Error,
                                        format!("Failed to select lines: {error:#}"),
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::ShellIconRequest(key) => {
                        let path = match &key {
                            fyler_core::shell_menu::ShellIcon::Individual { pane, changedtick, entry, .. } =>
                                panes.get(&PaneId::new(*pane)).and_then(|pane| {
                                    let snap=pane.engine.snapshot();
                                    if snap.dirty || changedtick.is_some_and(|tick|tick!=snap.changedtick) {
                                        return None;
                                    }
                                    pane.save_controller.icon_path(*entry)
                                }),
                            _ => None,
                        };
                        if let Err(mpsc::TrySendError::Full((key, _)) | mpsc::TrySendError::Disconnected((key, _))) = icon_tx.try_send((key, path)) {
                            let _ = gui_event_tx.send(GuiEvent::ShellIcon { key, rgba: None });
                        }
                    }
                    AppEvent::TreeShellQuery { pane_id, selection, request } => {
                        shell_menus.remove(&pane_id);
                        if let Some(query) = shell_queries.get_mut(&pane_id) {
                            // Keep the already-bounded Host work running. Revalidate only the
                            // newest selection once the worker slot becomes available.
                            query.latest = Some((request, selection));
                            continue;
                        }
                        let paths = panes.get(&pane_id).and_then(|pane| {
                            shell_dialog_targets(pane, Dialog::Properties, selection).ok()
                        });
                        let Some(paths) = paths else {
                            if gui_event_tx.send(GuiEvent::TreeShellMenu {
                                pane_id, request, entries: None,
                            }).is_err() {
                                return;
                            }
                            continue;
                        };
                        let events = event_tx.clone();
                        if thread::Builder::new().name("fyler-shell-menu".into()).spawn(move || {
                            let snapshot = shell_host::list_menu(&paths, selection == ShellSelection::Background).ok();
                            let _ = events.send(AppEvent::TreeShellLoaded { pane_id, request, paths, snapshot });
                        }).is_ok() {
                            shell_queries.insert(pane_id, PendingShellQuery { running: request, latest: None });
                        } else if gui_event_tx.send(GuiEvent::TreeShellMenu {
                            pane_id, request, entries: None,
                        }).is_err() {
                            return;
                        }
                    }
                    AppEvent::TreeShellLoaded { pane_id, request, paths, snapshot } => {
                        if shell_queries.get(&pane_id).is_none_or(|query| query.running != request) {
                            continue;
                        }
                        let query = shell_queries.remove(&pane_id).expect("running query was checked");
                        if let Some((request, selection)) = query.latest {
                            pending_events.push_front(AppEvent::TreeShellQuery { pane_id, selection, request });
                            continue;
                        }
                        if !panes.contains_key(&pane_id) {
                            continue;
                        }
                        let entries = snapshot.as_ref().map(|menu| menu.entries.clone());
                        if let Some(snapshot) = snapshot {
                            shell_menus.insert(pane_id, (request, paths, snapshot));
                        }
                        if gui_event_tx.send(GuiEvent::TreeShellMenu { pane_id, request, entries }).is_err() {
                            return;
                        }
                    }
                    AppEvent::TreeShellInvoke { pane_id, selection, request, index } => {
                        // An obsolete context-menu click must never consume a newer snapshot.
                        if shell_menus.get(&pane_id).is_none_or(|(owner, _, _)| *owner != request) {
                            continue;
                        }
                        let Some((owner, paths, menu)) = shell_menus.remove(&pane_id) else { continue; };
                        let Some(pane) = panes.get(&pane_id) else { continue; };
                        let Some(item) = menu.entries.get(index).cloned().filter(|item| item.enabled) else {
                            continue;
                        };
                        let busy = shell_dialogs.contains(&pane_id) || dialog_owner.is_some()
                            || apply_owner.is_some() || loader_owner.is_some()
                            || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running()
                            || extract.is_awaiting() || extract.is_running() || drag_out.is_busy();
                        let result = (|| -> anyhow::Result<()> {
                            anyhow::ensure!(!busy && owner == request, "The Windows Shell menu is no longer current");
                            let targets = shell_dialog_targets(pane, Dialog::Properties, selection)?;
                            anyhow::ensure!(targets == paths,
                                "The selected row changed after the Windows Shell menu opened");
                            anyhow::ensure!(
                                !panes.values().any(|other| other.id != pane_id && other.engine.snapshot().dirty
                                    && paths.iter().any(|path| shell_paths_related(path, &other.root))),
                                "Save or discard edits in the related pane before running a Windows action"
                            );
                            let events = event_tx.clone();
                            thread::Builder::new().name("fyler-shell-action".into()).spawn(move || {
                                let (result, history_error) = super::shell_history::record(
                                    &item.verb, &paths,
                                    || shell_host::invoke_menu(&paths, selection == ShellSelection::Background, &menu.identities, &item),
                                );
                                let _ = events.send(AppEvent::ShellDialogFinished {
                                    pane_id, paths: paths.into_iter().collect(),
                                    result: result.map_err(|error| format!("{error:#}")), history_error,
                                });
                            })?;
                            Ok(())
                        })();
                        match result {
                            Ok(()) => { shell_dialogs.insert(pane_id); }
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Error, format!("{error:#}")).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::TreeContextAction {
                        pane_id,
                        line,
                        item,
                    } => match item {
                        TreeContextItem::Open => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::ActivateLine { line },
                            ));
                        }
                        TreeContextItem::OpenWith => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::OpenWith { line },
                            ));
                        }
                        TreeContextItem::Properties => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::Properties { first: line, last: line },
                            ));
                        }
                        TreeContextItem::Eject => {
                            pending_events.push_front(AppEvent::Editor(pane_id, EditorEvent::EjectRequested));
                        }
                        TreeContextItem::OpenAsAdmin => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::OpenAsAdmin { line },
                            ));
                        }
                        TreeContextItem::CopyPath => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::YankPath { line },
                            ));
                        }
                        TreeContextItem::OpenTerminal => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::OpenTerminal { line },
                            ));
                        }
                        TreeContextItem::ClipboardCopy => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::ClipboardCopyRequested { lines: vec![line] },
                            ));
                        }
                        TreeContextItem::ClipboardCut => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::ClipboardCutRequested { lines: vec![line] },
                            ));
                        }
                        TreeContextItem::ClipboardPaste => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::ClipboardPasteRequested { line },
                            ));
                        }
                        TreeContextItem::Rename => {
                            let Some(session) = panes.get(&pane_id) else {
                                continue;
                            };
                            let rejection = tree_edit_rejection(
                                dialog_owner.is_some(),
                                apply_owner.is_some(),
                                transfer.is_awaiting(),
                                transfer.is_running(),
                                session.crashed,
                                session.save_controller.is_idle(),
                            );
                            if handle_begin_name_edit(
                                pane_id,
                                session.engine.as_ref(),
                                line,
                                rejection,
                                &gui_event_tx,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                        TreeContextItem::MarkForDeletion => {
                            let Some(session) = panes.get(&pane_id) else {
                                continue;
                            };
                            let rejection = tree_edit_rejection(
                                dialog_owner.is_some(),
                                apply_owner.is_some(),
                                transfer.is_awaiting(),
                                transfer.is_running(),
                                session.crashed,
                                session.save_controller.is_idle(),
                            );
                            if handle_mark_for_deletion(
                                pane_id,
                                session.engine.as_ref(),
                                line,
                                rejection,
                                &gui_event_tx,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                        TreeContextItem::Extract => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::ExtractArchive { line },
                            ));
                        }
                        TreeContextItem::Compress => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::CompressArchive {
                                    lines: vec![line],
                                    destination: None,
                                },
                            ));
                        }
                        TreeContextItem::CreateShortcut => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::CreateShortcut { line },
                            ));
                        }
                        TreeContextItem::Refresh => {
                            pending_events.push_front(AppEvent::Editor(
                                pane_id,
                                EditorEvent::RefreshRequested,
                            ));
                        }
                    },
                    AppEvent::PickerSelect {
                        pane_id,
                        target,
                        action,
                    } => {
                        if picker_selection_pending {
                            continue;
                        }
                        let Some(picker) = active_picker.as_ref() else {
                            continue;
                        };
                        if picker.pane_id!=pane_id {continue}
                        let owner=pane_id;
                        let destination=picker.owner(&target.root);
                        let query=picker.query.clone();
                        active_picker=None;
                        picker_search.invalidate_pending();
                        let Some((pane_id,include_hidden))=destination else {continue};
                        if !panes.get(&pane_id).is_some_and(|pane|
                            pane.root==target.root.as_ref()
                            && pane.save_controller.scan_options().show_hidden==include_hidden
                            && (owner==pane_id || available_for_navigation(pane)))
                        {
                            if send_gui_message(&gui_event_tx,owner,MessageKind::Warn,"The search destination changed. No action was taken.").is_err(){return}
                            continue;
                        }
                        picker_selection_pending = true;
                        let root = target.root.clone();
                        let catalog = catalogs.get_for(pane_id,&root);
                        let relative = target.path.to_string();
                        let expected_kind = target.kind;
                        let worker_events = event_tx.clone();
                        let completion_target = target.clone();
                        let spawn = thread::Builder::new()
                            .name("fyler-picker-selection-check".to_owned())
                            .spawn(move || {
                                let result = catalog.and_then(|source|source.check_selection(
                                    &root,
                                    &relative,
                                    expected_kind,
                                    include_hidden,
                                    &query,
                                ));
                                let _ = worker_events.send(AppEvent::PickerSelectionChecked {
                                    owner,
                                    include_hidden,
                                    pane_id,
                                    target: completion_target,
                                    action,
                                    result: Ok(result),
                                });
                            });
                        if let Err(error) = spawn
                            && event_tx
                                .send(AppEvent::PickerSelectionChecked {
                                    owner,
                                    include_hidden,
                                    pane_id,
                                    target,
                                    action,
                                    result: Err(format!(
                                        "Failed to start selection check worker: {error}"
                                    )),
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::PickerSelectionChecked {
                        owner,
                        include_hidden,
                        pane_id,
                        target,
                        action,
                        result,
                    } => {
                        if !picker_selection_pending {
                            continue;
                        }
                        picker_selection_pending = false;
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        if session.save_controller.scan_options().show_hidden!=include_hidden
                            || (owner!=pane_id && !available_for_navigation(session))
                            || active != owner
                            || !catalogs.get_for(pane_id,&target.root).is_some_and(|catalog|catalog.owns(&target.root))
                            || session.root != target.root.as_ref()
                            || session.crashed
                            || session.save_controller.is_offline()
                        {
                            if send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Warn,
                                "Search selection was rejected because the pane or folder changed.",
                            )
                            .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        match result {
                            Err(error) => {
                                if send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Error,
                                    error,
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            Ok(observed)
                                if !picker_selection_identity_matches(
                                    &target.identity,
                                    observed.as_ref(),
                                ) =>
                            {
                                if send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Warn,
                                    "Search candidate is stale or access was denied. No action was taken.",
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            Ok(_) => {
                                if owner!=pane_id && action==PickerAction::Jump {
                                    active=pane_id;
                                    last_active=layout.visible(active).sibling_leaf(active).unwrap_or(active);
                                    layout.remember(active);
                                    if gui_event_tx.send(GuiEvent::LayoutChanged{layout:layout.clone(),active}).is_err()
                                        || gui_event_tx.send(GuiEvent::ActivateWindow(active)).is_err(){return}
                                }
                                if action == PickerAction::Jump
                                    && session
                                        .save_controller
                                        .baseline()
                                        .get_by_path(&target.path)
                                        .is_none()
                                    && let Some(dir) = super::next_picker_reveal_directory(
                                        session.save_controller.baseline(),
                                        &target.path,
                                    )
                                {
                                    if let Some(message) = picker_reveal_start_rejection(
                                        session.engine.snapshot().dirty,
                                        loader_owner.is_some()
                                            || dialog_owner.is_some()
                                            || apply_owner.is_some()
                                            || transfer.is_awaiting()
                                            || transfer.is_running()
                                            || import.is_awaiting()
                                            || extract.is_awaiting()
                                            || import.is_running()
                                            || extract.is_running()
                                            || drag_out.is_busy(),
                                        session.crashed,
                                        session.save_controller.is_idle(),
                                    ) {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Info,
                                            message,
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        continue;
                                    }
                                    request_picker_reveal_load(
                                        pane_id,
                                        target.path,
                                        action,
                                        dir,
                                        session,
                                        &shared_ids,
                                        &event_tx,
                                        &mut loader_owner,
                                    );
                                    continue;
                                }
                                let engine = Arc::clone(&session.engine);
                                let root = session.root.clone();
                                if handle_picker_select(
                                    pane_id,
                                    target.path,
                                    action,
                                    &mut session.save_controller,
                                    engine.as_ref(),
                                    &root,
                                    &gui_event_tx,
                                    &session.computed_dir_sizes,
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::PickerQuery { pane_id, request_id, query } => {
                        let Some(picker) = active_picker.as_mut() else {
                            continue;
                        };
                        if picker.pane_id != pane_id {
                            continue;
                        }
                        picker.request_id = Some(request_id);
                        picker.query=query;
                        picker.refresh(&catalogs,&picker_search);
                    }
                    AppEvent::PickerClosed(pane_id) => {
                        if active_picker.as_ref().is_some_and(|picker| picker.pane_id == pane_id) {
                            active_picker = None;
                            picker_search.invalidate_pending();
                        }
                    }
                    AppEvent::CatalogChanged { root, error } => {
                        if let Some(error) = error
                            && catalogs.current_source(active, &root)
                            && send_gui_message(&gui_event_tx, active, MessageKind::Warn, error)
                                .is_err()
                        {
                            return;
                        }
                        let Some(picker) = active_picker.as_ref() else {
                            continue;
                        };
                        if picker
                            .owner(&root)
                            .is_some_and(|(owner, _)| catalogs.current_source(owner, &root))
                        {
                            picker.refresh(&catalogs, &picker_search);
                        }
                    }
                    AppEvent::Confirm(choice) => {
                        if pending_eject.as_ref().is_some_and(|(owner, _)| dialog_owner == Some(*owner))
                            && let Some((owner, plan)) = pending_eject.take()
                        {
                            dialog_owner = None;
                            if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                return;
                            }
                            if choice != ConfirmChoice::Approve {
                                continue;
                            }
                            let busy = preflight.pending || !plan.matches(&panes) || apply_owner.is_some() || loader_owner.is_some()
                                || transfer.is_awaiting() || transfer.is_running()
                                || import.is_awaiting() || import.is_running()
                                || extract.is_awaiting() || extract.is_running() || drag_out.is_busy()
                                || plan.affected.iter().any(|id| {
                                    let pane = &panes[id];
                                    pane.offline_scan.is_some() || pane.dir_size_job.is_some()
                                        || !pane.save_controller.is_idle() || shell_dialogs.contains(id)
                                });
                            if busy {
                                if send_gui_message(&gui_event_tx, owner, MessageKind::Warn,
                                    "The device is still in use. Wait for current operations or cancel them, then retry.").is_err() {
                                    return;
                                }
                                continue;
                            }
                            let mut watchers = Vec::new();
                            for id in &plan.affected {
                                let pane = panes.get_mut(id).expect("the approved pane scope was verified");
                                if let Some(watcher) = pane.watcher.take() {
                                    watchers.push(watcher);
                                }
                                let result = pane.save_controller.enter_offline("Preparing the device for safe removal".into());
                                if send_save_result(&gui_event_tx, *id, result).is_err()
                                    || send_view_state(&gui_event_tx, *id, &mut pane.save_controller, &pane.computed_dir_sizes).is_err()
                                {
                                    return;
                                }
                            }
                            let events = event_tx.clone();
                            match thread::Builder::new().name("fyler-device-eject".into()).spawn(move || {
                                drop(watchers);
                                let result = (|| {
                                    let journal = crate::undo_journal::UndoJournal::open()?;
                                    journal.request_safe_removal(|| plan.device.request())
                                })().map_err(|error| format!("{error:#}"));
                                let _ = events.send(AppEvent::EjectFinished { owner, result });
                            }) {
                                Ok(_) => eject_running = true,
                                Err(error) => {
                                    if send_gui_message(&gui_event_tx, owner, MessageKind::Error,
                                        format!("Could not start safe removal: {error}")).is_err() {
                                        return;
                                    }
                                }
                            }
                            continue;
                        }
                        if choice == ConfirmChoice::Cancel
                            && save_before_close.front().is_some_and(|pane| dialog_owner == Some(*pane) || apply_owner == Some(*pane)) {
                            workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close); window_close_requested=false;
                        }
                        if let Some((owner, target, lnk_path)) = pending_shortcut.take() {
                            if choice == ConfirmChoice::Approve {
                                let result = fyler_fsops::shortcut::create_shortcut(&target, &lnk_path);
                                if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                    return;
                                }
                                if let Err(error) = result
                                    && send_gui_message(
                                        &gui_event_tx,
                                        owner,
                                        MessageKind::Error,
                                        format!("Failed to create shortcut: {error:#}"),
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                            } else if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                return;
                            }
                            continue;
                        }
                        if !pending_recovery.is_empty() {
                            if choice == ConfirmChoice::Approve
                                && let Some(journal) = &journal
                            {
                                if let Err(error) = journal.archive_recovery(&pending_recovery) {
                                    save_host_recovery = Some(format!("Could not archive recovery records: {error:#}"));
                                }
                            } else {
                                save_host_recovery = Some("A recovery record was kept for manual review".into());
                            }
                            pending_recovery.clear();
                            if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                return;
                            }
                            continue;
                        }
                        if choice == ConfirmChoice::Approve
                            && (transfer.is_awaiting() || import.is_awaiting())
                            && (save_host_recovery.is_some() || !pending_recovery.is_empty())
                        {
                            if transfer.is_awaiting() {
                                transfer.on_choice(ConfirmChoice::Cancel);
                            } else {
                                import.on_choice(ConfirmChoice::Cancel);
                            }
                            if gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                                || send_gui_message(&gui_event_tx, active, MessageKind::Error,
                                    "Review the outstanding recovery record before transferring files").is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if transfer.is_awaiting() || transfer.is_running() {
                            match transfer.on_choice(choice) {
                                TransferFlowResult::StartApply {
                                    source,
                                    target,
                                    plan,
                                    overwrites: _overwrites,
                                    approval,
                                    cancel,
                                } => {
                                    discard_all_undo_slots(&mut panes, journal.as_ref());
                                    for pane_id in [source, target] {
                                        if let Some(session) = panes.get(&pane_id) {
                                            let _ = session
                                                .engine
                                                .send(EditorCommand::SetModifiable(false));
                                        }
                                    }
                                    if gui_event_tx
                                        .send(GuiEvent::ShowApplyProgress {
                                            total: plan.ops.len(),
                                        })
                                        .is_err()
                                    {
                                        return;
                                    }
                                    let worker_plan = plan.clone();
                                    let worker_event_tx = event_tx.clone();
                                    // copy/moveは再帰深度が読めないため既定stackを維持する。
                                    let spawn_result = thread::Builder::new()
                                        .name("fyler-transfer".to_owned())
                                        .spawn(move || {
                                            let report = if let Some(managed) = approval.managed {
                                                let (report, receipt) = managed.apply(&worker_plan.ops, &cancel, |progress| {
                                                    worker_event_tx.send(AppEvent::TransferProgress(progress)).is_ok()
                                                });
                                                if let Some(receipt) = receipt {
                                                    let _ = worker_event_tx.send(AppEvent::ManagedTransferReceipt(target, receipt));
                                                }
                                                report
                                            } else {
                                                #[cfg(windows)]
                                                {
                                                    let (report, receipt) = approval.apply_media_copy(&worker_plan.ops, &cancel, |progress| {
                                                        worker_event_tx.send(AppEvent::TransferProgress(progress)).is_ok()
                                                    });
                                                    if let Some(receipt) = receipt {
                                                        let _ = worker_event_tx.send(AppEvent::ManagedTransferReceipt(target, receipt));
                                                    }
                                                    report
                                                }
                                                #[cfg(not(windows))]
                                                fyler_fsops::apply::apply_transfer_plan_guarded(
                                                    &worker_plan, &_overwrites, &cancel,
                                                    &mut |progress| {
                                                        let _ = worker_event_tx.send(AppEvent::TransferProgress(progress));
                                                    },
                                                    |index| approval.verify(index),
                                                )
                                            };
                                            let permission_denied = report.permission_denied;
                                            let _ = worker_event_tx
                                                .send(AppEvent::TransferFinished(report));
                                            super::request_elevation_if_needed(
                                                permission_denied, target, &worker_plan.to_root, &worker_event_tx,
                                            );
                                        });
                                    if let Err(error) = spawn_result {
                                        let error =
                                            format!("Failed to start transfer worker: {error}");
                                        let report = CommitReport {
                                            permission_denied: false,
                                            results: plan
                                                .ops
                                                .into_iter()
                                                .map(|op| OpResult {
                                                    op,
                                                    outcome: OpOutcome::Failed {
                                                        error: error.clone(),
                                                        progress: None,
                                                    },
                                                })
                                                .collect(),
                                        };
                                        if event_tx
                                            .send(AppEvent::TransferFinished(report))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                                TransferFlowResult::Cancelled => {
                                    if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                        return;
                                    }
                                }
                                TransferFlowResult::CancelRequested => {
                                    if gui_event_tx
                                        .send(GuiEvent::ApplyCancelRequested)
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                TransferFlowResult::Finished { .. }
                                | TransferFlowResult::Ignored => {}
                            }
                            continue;
                        }
                        if import.is_awaiting() || import.is_running() {
                            match import.on_choice(choice) {
                                ImportFlowResult::StartApply {
                                    pane,
                                    plan,
                                    overwrites: _overwrites,
                                    approval,
                                    cancel,
                                } => {
                                    discard_all_undo_slots(&mut panes, journal.as_ref());
                                    if let Some(session) = panes.get(&pane) {
                                        let _ = session
                                            .engine
                                            .send(EditorCommand::SetModifiable(false));
                                    }
                                    if gui_event_tx
                                        .send(GuiEvent::ShowApplyProgress {
                                            total: plan.ops.len(),
                                        })
                                        .is_err()
                                    {
                                        return;
                                    }
                                    let worker_plan = plan.clone();
                                    let worker_event_tx = event_tx.clone();
                                    // copy/moveは再帰深度が読めないため既定stackを維持する。
                                    let spawn_result = thread::Builder::new()
                                        .name("fyler-import".to_owned())
                                        .spawn(move || {
                                            let report = if let Some(managed) = approval.managed {
                                                let (report, receipt) = managed.apply(&worker_plan.ops, &cancel, |progress| {
                                                    worker_event_tx.send(AppEvent::ImportProgress(progress)).is_ok()
                                                });
                                                if let Some(receipt) = receipt {
                                                    let _ = worker_event_tx.send(AppEvent::ManagedTransferReceipt(pane, receipt));
                                                }
                                                report
                                            } else {
                                                #[cfg(windows)]
                                                {
                                                    let (report, receipt) = approval.apply_media_copy(&worker_plan.ops, &cancel, |progress| {
                                                        worker_event_tx.send(AppEvent::ImportProgress(progress)).is_ok()
                                                    });
                                                    if let Some(receipt) = receipt {
                                                        let _ = worker_event_tx.send(AppEvent::ManagedTransferReceipt(pane, receipt));
                                                    }
                                                    report
                                                }
                                                #[cfg(not(windows))]
                                                fyler_fsops::apply::apply_import_plan_guarded(
                                                    &worker_plan, &_overwrites, &cancel,
                                                    &mut |progress| {
                                                        let _ = worker_event_tx.send(AppEvent::ImportProgress(progress));
                                                    },
                                                    |index| approval.verify(index),
                                                )
                                            };
                                            let permission_denied = report.permission_denied;
                                            let _ = worker_event_tx
                                                .send(AppEvent::ImportFinished(report));
                                            super::request_elevation_if_needed(
                                                permission_denied, pane, &worker_plan.destination, &worker_event_tx,
                                            );
                                        });
                                    if let Err(error) = spawn_result {
                                        let error =
                                            format!("Failed to start import worker: {error}");
                                        let report = CommitReport {
                                            permission_denied: false,
                                            results: plan
                                                .ops
                                                .into_iter()
                                                .map(|op| OpResult {
                                                    op,
                                                    outcome: OpOutcome::Failed {
                                                        error: error.clone(),
                                                        progress: None,
                                                    },
                                                })
                                                .collect(),
                                        };
                                        if event_tx
                                            .send(AppEvent::ImportFinished(report))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                                ImportFlowResult::Cancelled => {
                                    if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                        return;
                                    }
                                }
                                ImportFlowResult::CancelRequested => {
                                    if gui_event_tx
                                        .send(GuiEvent::ApplyCancelRequested)
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                ImportFlowResult::Finished { .. }
                                | ImportFlowResult::Ignored => {}
                            }
                            continue;
                        }
                        if extract.is_awaiting()
                            && choice == ConfirmChoice::Approve
                            && let Some(owner) = archive_owner.as_ref()
                            && (active != owner.pane
                                || panes.get(&owner.pane).is_none_or(|session| {
                                    let snapshot = session.engine.snapshot();
                                    session.root != owner.root
                                        || snapshot.changedtick != owner.changedtick
                                        || snapshot.dirty
                                        || !session.save_controller.is_idle()
                                        || session.save_controller.is_offline()
                                        || session.crashed
                                }))
                        {
                            extract.on_choice(ConfirmChoice::Cancel);
                            archive_owner = None;
                            if gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                                || send_gui_message(
                                    &gui_event_tx,
                                    active,
                                    MessageKind::Info,
                                    "Archive operation expired because the active pane changed. Request it again.",
                                ).is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if extract.is_awaiting() || extract.is_running() {
                            match extract.on_choice(choice) {
                                ExtractFlowResult::StartApply { pane, plan, cancel } => {
                                    archive_owner = None;
                                    match *plan {
                                        ArchivePlan::Extract(plan) => {
                                            if let Some(session) = panes.get(&pane) {
                                                let _ = session.engine.send(EditorCommand::SetModifiable(false));
                                            }
                                            if gui_event_tx.send(GuiEvent::ShowApplyProgress {
                                                total: plan.ops.len(),
                                            }).is_err() {
                                                return;
                                            }
                                            let worker_plan = plan.clone();
                                            let worker_event_tx = event_tx.clone();
                                            let spawn_result = thread::Builder::new()
                                                .name("fyler-extract".to_owned())
                                                .spawn(move || {
                                                    let run = super::save_host::extract::apply(
                                                        &worker_plan,
                                                        &cancel,
                                                        |progress| {
                                                            worker_event_tx
                                                                .send(AppEvent::ExtractProgress(progress))
                                                                .is_ok()
                                                        },
                                                    );
                                                    let permission_denied = run.report.permission_denied;
                                                    let recovery_required = run.recovery.is_some();
                                                    let _ = worker_event_tx.send(AppEvent::ArchiveFinished(ArchiveRun::Extract(run)));
                                                    if !recovery_required {
                                                        super::request_elevation_if_needed(
                                                            permission_denied,
                                                            pane,
                                                            worker_plan.archive.parent().unwrap_or(&worker_plan.dest_dir),
                                                            &worker_event_tx,
                                                        );
                                                    }
                                                });
                                            if let Err(error) = spawn_result {
                                                let run = super::extract_job::failure(
                                                    &plan,
                                                    format!("Failed to start extract worker: {error}"),
                                                );
                                                if event_tx.send(AppEvent::ArchiveFinished(ArchiveRun::Extract(run))).is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        #[cfg(windows)]
                                        ArchivePlan::Compress(plan) => {
                                            if let Some(session) = panes.get(&pane) {
                                                let _ = session.engine.send(EditorCommand::SetModifiable(false));
                                            }
                                            if gui_event_tx.send(GuiEvent::ShowApplyProgress { total: 1 }).is_err() {
                                                return;
                                            }
                                            let target = plan.target().to_path_buf();
                                            let worker_event_tx = event_tx.clone();
                                            if let Err(error) = thread::Builder::new()
                                                .name("fyler-compress".to_owned())
                                                .spawn(move || {
                                                    let run = plan.apply(&cancel, |progress| {
                                                        worker_event_tx.send(AppEvent::CompressProgress(progress)).is_ok()
                                                    });
                                                    let _ = worker_event_tx.send(AppEvent::ArchiveFinished(ArchiveRun::Compress(run)));
                                                })
                                            {
                                                let run = super::compress_flow::CompressionRun {
                                                    target,
                                                    outcome: super::compress_flow::CompressionOutcome::Stopped(
                                                        format!("Failed to start compression worker: {error}"),
                                                    ),
                                                };
                                                if event_tx.send(AppEvent::ArchiveFinished(ArchiveRun::Compress(run))).is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                }
                                ExtractFlowResult::Cancelled => {
                                    archive_owner = None;
                                    if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                        return;
                                    }
                                }
                                ExtractFlowResult::CancelRequested => {
                                    if gui_event_tx.send(GuiEvent::ApplyCancelRequested).is_err() {
                                        return;
                                    }
                                }
                                ExtractFlowResult::Finished { .. } | ExtractFlowResult::Ignored => {}
                            }
                            continue;
                        }
                        if drag_out.is_confirming() {
                            match drag_out.on_choice(choice) {
                                CleanupChoiceResult::Approved { pane_id, remaining } => {
                                    dialog_owner = None;
                                    if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                        return;
                                    }
                                    let cleanup = drag_cleanup.take();
                                    let session = panes.get(&pane_id);
                                    let blocked = cleanup.is_none() || save_host_recovery.is_some()
                                        || !pending_recovery.is_empty() || session.is_none_or(|session| {
                                            session.engine.snapshot().dirty || session.crashed
                                                || session.save_controller.is_offline()
                                        });
                                    if blocked {
                                        drag_out.finish_cleanup(pane_id);
                                        if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                            "The source or recovery state changed. Dragged files were left in place.").is_err() {
                                            return;
                                        }
                                        continue;
                                    }
                                    discard_all_undo_slots(&mut panes, journal.as_ref());
                                    if let Some(session) = panes.get(&pane_id) {
                                        let _ = session.engine.send(EditorCommand::SetModifiable(false));
                                    }
                                    let cleanup = cleanup.expect("approved drag cleanup");
                                    let cleanup_event_tx = event_tx.clone();
                                    let spawn_result = thread::Builder::new()
                                        .name("fyler-drag-cleanup".to_owned())
                                        .spawn(move || {
                                            let (report, receipt) = cleanup.apply_cleanup(&remaining);
                                            if let Some(receipt) = receipt {
                                                let _ = cleanup_event_tx.send(AppEvent::ManagedTransferReceipt(pane_id, receipt));
                                            }
                                            let errors = report.results.into_iter().filter_map(|result| {
                                                match result.outcome {
                                                    OpOutcome::Success => None,
                                                    OpOutcome::Failed { error, .. } => Some(error),
                                                    OpOutcome::Skipped { reason } => Some(reason),
                                                }
                                            }).collect();
                                            let _ = cleanup_event_tx.send(
                                                AppEvent::TreeDragCleanupFinished { pane_id, errors },
                                            );
                                        });
                                    if spawn_result.is_err()
                                        && event_tx.send(AppEvent::TreeDragCleanupFinished {
                                            pane_id, errors: vec!["Failed to start cleanup worker".to_owned()],
                                        }).is_err()
                                    {
                                        return;
                                    }
                                }
                                CleanupChoiceResult::Cancelled { pane_id } => {
                                    drag_cleanup = None;
                                    dialog_owner = None;
                                    if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                        return;
                                    }
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Info,
                                        "Left dragged items in place",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                }
                                CleanupChoiceResult::Ignored => {}
                            }
                            continue;
                        }
                        let Some(pane_id) = dialog_owner.or(apply_owner) else {
                            continue;
                        };
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        let result = session.save_controller.on_choice(choice);
                        match result {
                            SaveFlowResult::StartApply {
                                plan,
                                overwrites,
                                approval,
                                cancel,
                            } => {
                                dialog_owner = None;
                                apply_owner = Some(pane_id);
                                if gui_event_tx
                                    .send(GuiEvent::ShowApplyProgress {
                                        total: plan.ops.len(),
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                                let worker_root = session.root.clone();
                                let worker_plan = plan.clone();
                                let worker_event_tx = event_tx.clone();
                                let spawn_result = thread::Builder::new()
                                    .name("fyler-save-host-client".to_owned())
                                    .spawn(move || {
                                        let outcome = save_host::apply(
                                            &worker_root,
                                            &worker_plan,
                                            overwrites,
                                            approval,
                                            &cancel,
                                            |progress| {
                                                worker_event_tx.send(
                                                    AppEvent::ApplyProgress(pane_id, progress),
                                                ).is_ok()
                                            },
                                        );
                                        let (report, transaction, recovery) = match outcome {
                                            save_host::Outcome::Finished(report, transaction) => (report, Some(transaction), None),
                                            save_host::Outcome::Rejected(reason) => (unapplied_save_report(worker_plan, reason), None, None),
                                            save_host::Outcome::RecoveryRequired(reason) => {
                                                (unverified_save_report(worker_plan, &reason), None, Some(reason))
                                            }
                                        };
                                        let permission_denied = report.permission_denied;
                                        let _ = worker_event_tx.send(AppEvent::ApplyFinished(
                                            pane_id,
                                            report,
                                            transaction,
                                            recovery,
                                        ));
                                        super::request_elevation_if_needed(
                                            permission_denied, pane_id, &worker_root, &worker_event_tx,
                                        );
                                    });
                                if let Err(error) = spawn_result {
                                    let report = unapplied_save_report(
                                        plan,
                                        format!("Failed to start apply worker: {error}"),
                                    );
                                    if event_tx
                                        .send(AppEvent::ApplyFinished(pane_id, report, None, None))
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                            SaveFlowResult::StartUndo {
                                transaction,
                                cancel,
                            } => {
                                dialog_owner = None;
                                apply_owner = Some(pane_id);
                                if gui_event_tx
                                    .send(GuiEvent::ShowApplyProgress {
                                        total: transaction.steps.len(),
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                                let worker_transaction = transaction.clone();
                                let worker_event_tx = event_tx.clone();
                                let worker_journal = journal.clone();
                                // undoの復元処理は再帰深度が読めないため既定stackを維持する。
                                let spawn_result = thread::Builder::new()
                                    .name("fyler-undo".to_owned())
                                    .spawn(move || {
                                        let execution = (|| -> anyhow::Result<_> {
                                            let journal = worker_journal.as_ref().context("Undo journal is unavailable")?;
                                            let _lock = journal.begin_undo(&worker_transaction)?;
                                            let report = fyler_fsops::apply_undo_cancellable(
                                                &worker_transaction, &cancel, &mut |progress| {
                                                    let _ = worker_event_tx.send(AppEvent::UndoProgress(pane_id, progress));
                                                },
                                            );
                                            let recovery = match journal.finish_undo(&worker_transaction.id, &report) {
                                                Err(error) => Some(format!("Could not record undo result {}: {error:#}", worker_transaction.id)),
                                                Ok(()) if !report.all_succeeded() => Some(format!("Undo {} is incomplete. Its recovery data was preserved.", worker_transaction.id)),
                                                Ok(()) => None,
                                            };
                                            Ok((report, recovery))
                                        })();
                                        let (report, recovery) = execution.unwrap_or_else(|error| (CommitReport {
                                            permission_denied: false,
                                            results: worker_transaction.steps.iter().cloned().map(|op| OpResult {
                                                op,
                                                outcome: OpOutcome::Skipped { reason: format!("Could not start undo: {error:#}") },
                                            }).collect(),
                                        }, None));
                                        let permission_denied = report.permission_denied;
                                        let _ = worker_event_tx
                                            .send(AppEvent::UndoFinished(pane_id, report, recovery));
                                        super::request_elevation_if_needed(
                                            permission_denied, pane_id, &worker_transaction.root, &worker_event_tx,
                                        );
                                    });
                                if let Err(error) = spawn_result {
                                    let error = format!("Failed to start undo worker: {error}");
                                    let report = CommitReport {
                                        permission_denied: false,
                                        results: transaction
                                            .steps
                                            .into_iter()
                                            .map(|op| OpResult {
                                                op,
                                                outcome: OpOutcome::Failed {
                                                    error: error.clone(),
                                                    progress: None,
                                                },
                                            })
                                            .collect(),
                                    };
                                    if event_tx
                                        .send(AppEvent::UndoFinished(pane_id, report, None))
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                            SaveFlowResult::ApplyCancelRequested => {
                                if gui_event_tx
                                    .send(GuiEvent::ApplyCancelRequested)
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            SaveFlowResult::UndoCancelled { transaction } => {
                                if save_before_close.front() == Some(&pane_id) {
                                    workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close);
                                    window_close_requested=false;
                                }
                                session.undo_slot = Some(transaction.clone());
                                dialog_owner = None;
                                if send_save_result(
                                    &gui_event_tx,
                                    pane_id,
                                    SaveFlowResult::UndoCancelled { transaction },
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            SaveFlowResult::UndoInvalidated {
                                transaction,
                                message,
                            } => {
                                if save_before_close.front() == Some(&pane_id) {
                                    workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close);
                                    window_close_requested=false;
                                }
                                session.undo_slot = Some(transaction.clone());
                                dialog_owner = None;
                                if send_save_result(
                                    &gui_event_tx,
                                    pane_id,
                                    SaveFlowResult::UndoInvalidated {
                                        transaction,
                                        message,
                                    },
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                            result => {
                                if !matches!(result, SaveFlowResult::Ignored) {
                                    dialog_owner = None;
                                }
                                if send_save_result(&gui_event_tx, pane_id, result).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::LoaderCancel => {
                        let Some(owner) = &loader_owner else {
                            continue;
                        };
                        if !owner.cancel.swap(true, Ordering::Relaxed)
                            && owner.owns_loader_dialog()
                            && gui_event_tx
                                .send(GuiEvent::LoaderCancelRequested)
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::LoaderProgress(pane_id, entries) => {
                        if loader_owner.as_ref().is_some_and(|owner| {
                            owner.pane_id == pane_id && owner.owns_loader_dialog()
                        }) && gui_event_tx
                            .send(GuiEvent::LoaderProgress { entries })
                            .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::LoaderFinished {
                        pane_id,
                        root,
                        result,
                    } => {
                        let Some(owner) = loader_owner.take() else {
                            continue;
                        };
                        if owner.pane_id != pane_id || owner.root != root {
                            loader_owner = Some(owner);
                            continue;
                        }
                        let owned_dialog = owner.owns_loader_dialog();
                        let loads_directory = owner.loads_directory();
                        let picker_reveal = matches!(owner.kind, LoaderKind::PickerReveal { .. });
                        // Root loadはswap前で session.root が旧rootのままなので、
                        // 新rootとの不一致を root_changed 扱いすると必ず破棄されてしまう。
                        // loader_owner排他により競合root変更は起き得ないため除外する。
                        let is_root_load = matches!(owner.kind, LoaderKind::Root { .. });
                        let load_target = match &owner.kind {
                            LoaderKind::Root { .. } => root.clone(),
                            LoaderKind::Directory { dir, .. } => dir.to_fs_path(&root),
                            LoaderKind::Recursive { dirs, .. } => dirs
                                .first()
                                .map(|dir| dir.to_fs_path(&root))
                                .unwrap_or_else(|| root.clone()),
                            LoaderKind::PickerReveal { dir, .. } => dir.to_fs_path(&root),
                        };
                        let pane_stale = panes.get(&pane_id).is_none_or(|session| {
                            loader_completion_is_stale(
                                false,
                                session.crashed,
                                loader_root_changed(is_root_load, &session.root, &root),
                                session.engine.snapshot().dirty,
                                session.save_controller.is_idle(),
                            )
                        });
                        let other_busy = apply_owner.is_some()
                            || transfer.is_awaiting()
                            || transfer.is_running()
                            || import.is_awaiting() || extract.is_awaiting()
                            || import.is_running() || extract.is_running()
                            || drag_out.is_busy()
                            || if owned_dialog {
                                dialog_owner != Some(pane_id)
                            } else {
                                dialog_owner.is_some()
                            };

                        if !pane_stale && !other_busy {
                            match classify_loader_result(result) {
                                LoaderResult::Ready(baseline) => {
                                    let session = panes.get_mut(&pane_id).expect("checked pane");
                                    let finish = match owner.kind {
                                        LoaderKind::Root {
                                            cursor_target,
                                            intent,
                                            scan_options,
                                        } => {
                                            finish_session_root_change(
                                                &runtime,
                                                pane_id,
                                                root,
                                                cursor_target.as_deref(),
                                                intent,
                                                baseline,
                                                scan_options,
                                                session,
                                                &gui_event_tx,
                                                &mut git,
                                                &mut catalogs,
                                            )
                                        }
                                        LoaderKind::PickerReveal {
                                            target, action, ..
                                        } => {
                                            let next = match finish_picker_reveal_load(
                                                pane_id,
                                                &target,
                                                action,
                                                baseline,
                                                session,
                                                &gui_event_tx,
                                            ) {
                                                Ok(next) => next,
                                                Err(_) => return,
                                            };
                                            if let Some(dir) = next {
                                                request_picker_reveal_load(
                                                    pane_id,
                                                    target,
                                                    action,
                                                    dir,
                                                    session,
                                                    &shared_ids,
                                                    &event_tx,
                                                    &mut loader_owner,
                                                );
                                            }
                                            Ok(())
                                        }
                                        kind => finish_directory_load(
                                            pane_id,
                                            kind,
                                            baseline,
                                            session,
                                            &gui_event_tx,
                                        ),
                                    };
                                    if finish.is_err() {
                                        return;
                                    }
                                    if !is_root_load {
                                        git.request(pane_id, session.root.clone());
                                    }
                                }
                                LoaderResult::Cancelled => {
                                    if owned_dialog
                                        && send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Info,
                                            "Loading cancelled",
                                        )
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                LoaderResult::Failed(error) => {
                                    if picker_reveal {
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            MessageKind::Warn,
                                            "Search candidate was not found. It may have changed externally.",
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                        eprintln!(
                                            "Failed to load picker reveal directory {}: {error:#}",
                                            load_target.display()
                                        );
                                    } else {
                                        let kind = if loads_directory {
                                            MessageKind::Warn
                                        } else {
                                            MessageKind::Error
                                        };
                                        if send_gui_message(
                                            &gui_event_tx,
                                            pane_id,
                                            kind,
                                            format!(
                                                "Failed to load {}: {error:#}",
                                                load_target.display()
                                            ),
                                        )
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        if owned_dialog && dialog_owner == Some(pane_id) {
                            dialog_owner = None;
                            if gui_event_tx.send(GuiEvent::CloseDialog).is_err() {
                                return;
                            }
                        }
                        if loads_directory
                            && loader_owner.is_none()
                            && let Some(session) = panes.get_mut(&pane_id)
                            && !session.deferred_changes.is_empty()
                            && apply_owner.is_none()
                            && !transfer.is_running()
                            && !import.is_running()
                            && !extract.is_running()
                            && !drag_out.is_busy()
                        {
                            let changed_paths = std::mem::take(&mut session.deferred_changes);
                            if handle_external_change(
                                pane_id,
                                &changed_paths,
                                &mut session.save_controller,
                                &gui_event_tx,
                                &mut git,
                                &session.root,
                                &mut session.computed_dir_sizes,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::ApplyProgress(pane_id, progress) => {
                        if apply_owner == Some(pane_id)
                            && gui_event_tx
                                .send(GuiEvent::ApplyProgress(progress))
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::FeedbackSubmit { kind, body } => {
                        let Some(endpoint) = feedback_endpoint.clone() else {
                            continue;
                        };
                        if !feedback_open || validate_body(&body).is_err() {
                            if feedback_open
                                && gui_event_tx
                                    .send(GuiEvent::FeedbackResult {
                                        outcome: FeedbackResultKind::Invalid,
                                        message: FeedbackOutcome::Invalid.message(),
                                    })
                                    .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        let payload = FeedbackPayload {
                            kind,
                            body,
                            app_version: env!("CARGO_PKG_VERSION").to_owned(),
                            os: std::env::consts::OS.to_owned(),
                            arch: std::env::consts::ARCH.to_owned(),
                        };
                        let json = payload.to_json();
                        let feedback_event_tx = event_tx.clone();
                        if thread::Builder::new()
                            .name("fyler-feedback".to_owned())
                            .spawn(move || {
                                let outcome = send_feedback(
                                    &endpoint,
                                    &json,
                                    std::time::Duration::from_secs(10),
                                );
                                let _ =
                                    feedback_event_tx.send(AppEvent::FeedbackFinished(outcome));
                            })
                            .is_err()
                            && event_tx
                                .send(AppEvent::FeedbackFinished(FeedbackOutcome::Network))
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::FeedbackClosed => {
                        feedback_open = false;
                    }
                    AppEvent::FeedbackFinished(outcome) => {
                        if feedback_open
                            && gui_event_tx
                                .send(GuiEvent::FeedbackResult {
                                    outcome: feedback_result_kind(outcome),
                                    message: outcome.message(),
                                })
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::ApplyFinished(pane_id, report, transaction, recovery) => {
                        if apply_owner != Some(pane_id) {
                            continue;
                        }
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        if let Some(reason) = recovery {
                            save_host_recovery = Some(reason);
                        }
                        let any_success = report
                            .results
                            .iter()
                            .any(|result| matches!(result.outcome, OpOutcome::Success));
                        if any_success {
                            discard_undo_slot(session, journal.as_ref());
                            if let Some(transaction) = transaction {
                                if transaction.steps.is_empty() {
                                    save_host_recovery = Some("Save Host completed without an undo receipt".into());
                                    if send_gui_message(
                                        &gui_event_tx,
                                        pane_id,
                                        MessageKind::Warn,
                                        "Undo record for this apply is empty. It cannot be undone.",
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                } else {
                                    if let Some(journal) = &journal
                                        && let Err(error) = journal.commit(&transaction)
                                    {
                                        save_host_recovery = Some(format!("Could not finalize save {}: {error:#}", transaction.id));
                                        eprintln!(
                                            "Failed to update undo journal to Committed: {error:#}"
                                        );
                                    }
                                    session.undo_slot = Some(transaction);
                                }
                            } else if send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Warn,
                                "This apply has no undo record and cannot be undone",
                            )
                            .is_err()
                            {
                                return;
                            }
                        } else if let Some(transaction) = transaction
                            && let Some(journal) = &journal
                            && let Err(error) = journal.discard(&transaction.id)
                        {
                            eprintln!("Failed to discard undo journal for failed apply: {error:#}");
                        }
                        let save_succeeded = report.all_succeeded() && save_host_recovery.is_none();
                        let receipts = session.undo_slot.as_ref().map_or(&[][..], |transaction| transaction.steps.as_slice());
                        let result = session.save_controller.on_apply_finished_with_receipts(report, receipts);
                        if save_succeeded && matches!(&result, SaveFlowResult::ShowReport(_))
                            && let Ok(store) = &checkpoint_store {
                            checkpoint_ticks.insert(pane_id, (session.root.clone(), session.engine.snapshot().changedtick));
                            if let Err(error) = store.retire(pane_id.get()) {
                                let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                    format!("Could not retire the saved edit checkpoint: {error:#}"));
                            }
                        }
                        if save_before_close.front() == Some(&pane_id) {
                            if save_succeeded && matches!(&result, SaveFlowResult::ShowReport(_)) {
                                save_before_close.pop_front();
                                pending_events.push_back(AppEvent::ContinueSaveAndClose);
                            } else {
                                workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close); window_close_requested=false;
                            }
                        }
                        // applyはReconcileでbaselineが変わり得るため、カーソル行dir
                        // サイズのoverlayを破棄する(issue #38フォローアップ、案B)。
                        session.computed_dir_sizes.clear();
                        if super::send_save_result_with_review(&gui_event_tx, pane_id, result, save_host_recovery.clone()).is_err()
                            || send_view_state(
                                &gui_event_tx,
                                pane_id,
                                &mut session.save_controller,
                                &session.computed_dir_sizes,
                            )
                            .is_err()
                        {
                            return;
                        }
                        git.request(pane_id, session.root.clone());
                        apply_owner = None;

                        let pane_ids = panes.keys().copied().collect::<Vec<_>>();
                        for deferred_id in pane_ids {
                            let Some(deferred) = panes.get_mut(&deferred_id) else {
                                continue;
                            };
                            if deferred.deferred_changes.is_empty() {
                                continue;
                            }
                            let changed_paths = std::mem::take(&mut deferred.deferred_changes);
                            if handle_external_change(
                                deferred_id,
                                &changed_paths,
                                &mut deferred.save_controller,
                                &gui_event_tx,
                                &mut git,
                                &deferred.root,
                                &mut deferred.computed_dir_sizes,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::UndoProgress(pane_id, progress) => {
                        if apply_owner == Some(pane_id) {
                            let current = progress
                                .current
                                .as_ref()
                                .map(undo_format::undo_step_label);
                            if gui_event_tx
                                .send(GuiEvent::UndoProgress(ApplyProgress {
                                    completed: progress.completed,
                                    total: progress.total,
                                    current,
                                }))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::UndoFinished(pane_id, report, recovery) => {
                        if apply_owner != Some(pane_id) {
                            continue;
                        }
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        if let Some(reason) = recovery {
                            save_host_recovery = Some(reason.clone());
                            if send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn, reason).is_err() {
                                return;
                            }
                        }
                        let undo_succeeded = report.all_succeeded() && save_host_recovery.is_none();
                        let result = session.save_controller.on_undo_finished(report);
                        if save_before_close.front() == Some(&pane_id) {
                            if undo_succeeded && matches!(&result, SaveFlowResult::ShowUndoReport(_)) {
                                save_before_close.pop_front();
                                pending_events.push_back(AppEvent::ContinueSaveAndClose);
                            } else {
                                workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close);
                                window_close_requested=false;
                            }
                        }
                        // undoもbaselineを変え得るため、カーソル行dirサイズの
                        // overlayを破棄する(issue #38フォローアップ、案B)。
                        session.computed_dir_sizes.clear();
                        if super::send_save_result_with_review(&gui_event_tx, pane_id, result, save_host_recovery.clone()).is_err()
                            || send_view_state(
                                &gui_event_tx,
                                pane_id,
                                &mut session.save_controller,
                                &session.computed_dir_sizes,
                            )
                            .is_err()
                        {
                            return;
                        }
                        git.request(pane_id, session.root.clone());
                        apply_owner = None;

                        let pane_ids = panes.keys().copied().collect::<Vec<_>>();
                        for deferred_id in pane_ids {
                            let Some(deferred) = panes.get_mut(&deferred_id) else {
                                continue;
                            };
                            if deferred.deferred_changes.is_empty() {
                                continue;
                            }
                            let changed_paths = std::mem::take(&mut deferred.deferred_changes);
                            if handle_external_change(
                                deferred_id,
                                &changed_paths,
                                &mut deferred.save_controller,
                                &gui_event_tx,
                                &mut git,
                                &deferred.root,
                                &mut deferred.computed_dir_sizes,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::TransferProgress(progress) => {
                        if transfer.is_running()
                            && gui_event_tx
                                .send(GuiEvent::TransferProgress(progress))
                                .is_err()
                        {
                            return;
                        }
                    }
                    #[cfg(windows)]
                    AppEvent::ZipKeepBoth(pane)=>{
                        let Some(owner)=archive_owner.as_ref().filter(|owner|owner.pane==pane).cloned() else{continue;};
                        let Some(plan)=extract.rechoose_zip(pane) else{continue;};
                        archive_owner=None;
                        if gui_event_tx.send(GuiEvent::CloseDialog).is_err(){return;}
                        let events=event_tx.clone();
                        match thread::Builder::new().name("fyler-zip-alternate-name".into()).spawn(move||{
                            let result=plan.keep_both().map(ArchivePlan::Compress);
                            let _=events.send(AppEvent::ArchivePrepared(result));
                        }){
                            Ok(_)=>extract.begin_preflight(owner),
                            Err(error)=>{
                                let _=send_gui_message(&gui_event_tx,pane,MessageKind::Error,format!("Could not choose another ZIP name: {error}"));
                            }
                        }
                    }
                    AppEvent::ArchivePrepared(result) => {
                        let Some(owner) = extract.take_preflight() else { continue; };
                        archive_owner = Some(owner.clone());
                        let stale = panes.get(&owner.pane).is_none_or(|pane| {
                            let snapshot = pane.engine.snapshot();
                            pane.root != owner.root || !pane.save_controller.is_idle()
                                || pane.save_controller.is_offline() || pane.crashed
                                || snapshot.dirty || snapshot.changedtick != owner.changedtick
                        });
                        if stale || active != owner.pane || active_picker.is_some() || picker_selection_pending || feedback_open || apply_owner.is_some()
                            || dialog_owner.is_some() || loader_owner.is_some() || eject_preparing
                            || eject_running || pending_eject.is_some() || waiting_eject.is_some()
                            || !save_before_close.is_empty() || !pending_recovery.is_empty() || preflight.pending
                            || save_host_recovery.is_some() || pending_shortcut.is_some()
                            || transfer.is_awaiting() || transfer.is_running()
                            || import.is_awaiting() || import.is_running()
                            || drag_out.is_busy()
                        {
                            archive_owner = None;
                            if send_gui_message(&gui_event_tx, owner.pane, MessageKind::Info,
                                "Archive preparation expired. Request the operation again.").is_err() {
                                return;
                            }
                            continue;
                        }
                        let pane_id = owner.pane;
                        let plan = match result {
                            Ok(plan) => plan,
                            Err(error) => {
                                archive_owner = None;
                                if send_gui_message(&gui_event_tx, pane_id, MessageKind::Error,
                                    format!("Cannot prepare archive operation: {error:#}")).is_err() {
                                    return;
                                }
                                continue;
                            }
                        };
                        let (title, approve_label, dialog_lines) = match &plan {
                            ArchivePlan::Extract(plan) => (
                                "Extract archive",
                                "Extract (y)",
                                extract_flow::confirm_lines(plan),
                            ),
                            #[cfg(windows)]
                            ArchivePlan::Compress(plan) => (
                                "Create ZIP archive",
                                if plan.overwrites() { "Overwrite ZIP (y)" } else { "Create ZIP (y)" },
                                plan.confirm_lines(),
                            ),
                        };
                        #[cfg(windows)]
                        let zip_keep_both=match &plan{
                            ArchivePlan::Compress(plan) if plan.overwrites()=>Some(pane_id),
                            _=>None
                        };
                        #[cfg(not(windows))]
                        let zip_keep_both=None;
                        extract.begin(pane_id, plan);
                        if gui_event_tx.send(GuiEvent::ShowActionConfirm {
                            zip_keep_both,
                            title: title.to_owned(),
                            approve_label: approve_label.to_owned(),
                            lines: dialog_lines,
                        }).is_err() {
                            return;
                        }
                    }
                    AppEvent::TransferPrepared(prepared) => {
                        preflight.pending = false;
                        let PreparedTransfer { owner, draft, result } = *prepared;
                        let pane_matches = |id, root: &Path| panes.get(&id).is_some_and(|pane| {
                            pane.root == root && pane.save_controller.is_idle()
                                && !pane.save_controller.is_offline() && !pane.crashed
                                && !pane.engine.snapshot().dirty
                        });
                        let stale = match &draft {
                            TransferDraft::Between { source, target, plan } =>
                                !pane_matches(*source, &plan.from_root) || !pane_matches(*target, &plan.to_root),
                            TransferDraft::Import { pane, pane_root, .. } => !pane_matches(*pane, pane_root),
                        };
                        #[cfg(windows)]
                        let stale = stale || matches!(&draft, TransferDraft::Import { indexed: Some((tickets, _)), .. }
                            if !indexed_cut_sources_clean(&panes, tickets));
                        if stale || active_picker.is_some() || feedback_open || apply_owner.is_some()
                            || dialog_owner.is_some() || loader_owner.is_some() || eject_preparing || eject_running
                            || transfer.is_awaiting() || transfer.is_running() || import.is_awaiting()
                            || import.is_running() || extract.is_awaiting() || extract.is_running() || drag_out.is_busy()
                        {
                            if send_gui_message(&gui_event_tx, owner, MessageKind::Info,
                                "The transfer preparation expired. Request the transfer again.").is_err() {
                                return;
                            }
                            continue;
                        }
                        let (overwrites, approval) = match result {
                            Ok(result) => result,
                            Err(error) => {
                                if send_gui_message(&gui_event_tx, owner, MessageKind::Error, error).is_err() {
                                    return;
                                }
                                continue;
                            }
                        };
                        let shown = match draft {
                            TransferDraft::Between { source, target, plan } => {
                                transfer.begin_prepared(source, target, plan.clone(), overwrites.clone(), approval);
                                GuiEvent::ShowTransferPlan { plan, target, overwrites }
                            }
                            TransferDraft::Import { pane, plan, .. } => {
                                import.begin_prepared(pane, plan.clone(), overwrites.clone(), approval);
                                GuiEvent::ShowImportPlan { pane_id: pane, plan, overwrites }
                            }
                        };
                        if gui_event_tx.send(shown).is_err() {
                            return;
                        }
                    }
                    AppEvent::ManagedTransferReceipt(pane_id, receipt) => {
                        use super::transfer_approval::Receipt;
                        match receipt {
                            Receipt::RecoveryRequired(reason) => save_host_recovery = Some(reason),
                            Receipt::Applied(transaction) => {
                                let owner_root = panes.get(&pane_id)
                                    .map_or(transaction.root.as_path(), |pane| pane.root.as_path());
                                let result = journal.as_ref().context("Undo journal is unavailable")
                                    .and_then(|journal| journal.commit_for_root(&transaction, owner_root));
                                match result {
                                    Ok(()) => {
                                        if let Some(pane) = panes.get_mut(&pane_id) {
                                            pane.undo_slot = (!transaction.steps.is_empty()).then_some(transaction);
                                        }
                                    }
                                    Err(error) => {
                                        save_host_recovery = Some(format!("Transfer receipt could not be finalized: {error:#}"));
                                    }
                                }
                            }
                        }
                        if let Some(reason) = &save_host_recovery
                            && send_gui_message(&gui_event_tx, pane_id, MessageKind::Error, reason.clone()).is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::TransferFinished(report) => {
                        let TransferFlowResult::Finished {
                            source,
                            target,
                            report,
                        } = transfer.on_finished(report)
                        else {
                            continue;
                        };
                        for pane_id in [source, target] {
                            if let Some(session) = panes.get_mut(&pane_id) {
                                session.deferred_changes.clear();
                                start_folder_scan(session, &event_tx, FolderScanReason::Transfer);
                            }
                        }
                        if gui_event_tx.send(GuiEvent::ShowTransferReport(report)).is_err() {
                            return;
                        }
                        let pane_ids = panes.keys().copied().collect::<Vec<_>>();
                        for deferred_id in pane_ids {
                            let Some(deferred) = panes.get_mut(&deferred_id) else {
                                continue;
                            };
                            if deferred.deferred_changes.is_empty() {
                                continue;
                            }
                            let changed_paths = std::mem::take(&mut deferred.deferred_changes);
                            if handle_external_change(
                                deferred_id,
                                &changed_paths,
                                &mut deferred.save_controller,
                                &gui_event_tx,
                                &mut git,
                                &deferred.root,
                                &mut deferred.computed_dir_sizes,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::ImportProgress(progress) => {
                        if import.is_running()
                            && gui_event_tx
                                .send(GuiEvent::ImportProgress(progress))
                                .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::ImportFinished(report) => {
                        let ImportFlowResult::Finished {
                            pane,
                            effect,
                            report,
                        } = import.on_finished(report)
                        else {
                            continue;
                        };
                        if let Some(id) = native_drop.take()
                            && gui_event_tx.send(GuiEvent::NativeDropFinished { id, success: report.all_succeeded() && save_host_recovery.is_none() }).is_err()
                        {
                            return;
                        }
                        if let Some(sequence) = cut_clipboard.take()
                            && report.all_succeeded() && save_host_recovery.is_none()
                        {
                            let notices = gui_event_tx.clone();
                            let _ = thread::Builder::new().name("fyler-clipboard-completion".into()).spawn(move || {
                                if let Err(error) = fyler_fsops::clipboard::complete_move(sequence) {
                                    let _ = send_gui_message(&notices, pane, MessageKind::Warn,
                                        format!("Files moved, but Windows clipboard completion failed: {error:#}"));
                                }
                            });
                        }
                        if let Some(session) = panes.get_mut(&pane) {
                            session.deferred_changes.clear();
                            start_folder_scan(session, &event_tx, FolderScanReason::Transfer);
                        }
                        if gui_event_tx.send(GuiEvent::ShowImportReport { report, effect }).is_err() {
                            return;
                        }
                        let pane_ids = panes.keys().copied().collect::<Vec<_>>();
                        for deferred_id in pane_ids {
                            let Some(deferred) = panes.get_mut(&deferred_id) else {
                                continue;
                            };
                            if deferred.deferred_changes.is_empty() {
                                continue;
                            }
                            let changed_paths = std::mem::take(&mut deferred.deferred_changes);
                            if handle_external_change(
                                deferred_id,
                                &changed_paths,
                                &mut deferred.save_controller,
                                &gui_event_tx,
                                &mut git,
                                &deferred.root,
                                &mut deferred.computed_dir_sizes,
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::ExtractProgress(progress) => {
                        if extract.is_running() {
                            let progress = ApplyProgress {
                                completed: progress.completed,
                                total: progress.total,
                                current: progress.current.map(|op| op.name),
                            };
                            if gui_event_tx.send(GuiEvent::ExtractProgress(progress)).is_err() {
                                return;
                            }
                        }
                    }
                    #[cfg(windows)]
                    AppEvent::CompressProgress(progress) => {
                        if extract.is_running()
                            && gui_event_tx.send(GuiEvent::CompressProgress(progress)).is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::ArchiveFinished(run) => {
                        let ExtractFlowResult::Finished { pane, run } = extract.on_finished(run)
                        else {
                            continue;
                        };
                        archive_owner = None;
                        match run {
                            ArchiveRun::Extract(run) => {
                                if let Some(recovery) = &run.recovery {
                                    save_host_recovery = Some(recovery.clone());
                                }
                                let recovery_required = run.recovery.is_some();
                                let (mut lines, mut any_failed) = extract_flow::report_lines(&run.report);
                                if recovery_required {
                                    lines.push("Recovery review is required at startup; do not replay this extraction.".into());
                                    any_failed = true;
                                }
                                let mut reconcile_error = None;
                                if let Some(session) = panes.get_mut(&pane) {
                                    if let Err(error) = session.save_controller.reconcile_after_transfer() {
                                        reconcile_error = Some(format!("pane {pane}: {error:#}"));
                                    }
                                    session.computed_dir_sizes.clear();
                                    if !session.save_controller.is_offline() {
                                        let _ = session.engine.send(EditorCommand::SetModifiable(true));
                                    }
                                    if send_view_state(&gui_event_tx, pane, &mut session.save_controller,
                                        &session.computed_dir_sizes).is_err() {
                                        return;
                                    }
                                    git.request(pane, session.root.clone());
                                }
                                if gui_event_tx.send(GuiEvent::ShowActionReport {
                                    title: "Extract result".to_owned(),
                                    lines,
                                    any_failed,
                                    review: reconcile_error.clone(),
                                }).is_err() {
                                    return;
                                }
                                if let Some(recovery) = run.recovery
                                    && send_gui_message(
                                        &gui_event_tx,
                                        pane,
                                        MessageKind::Error,
                                        format!("Extraction recovery record requires manual review at startup: {recovery}"),
                                    ).is_err() {
                                    return;
                                }
                                if let Some(error) = reconcile_error
                                    && send_gui_message(&gui_event_tx, pane, MessageKind::Error,
                                        format!("A folder became offline or unreachable after extract and will retry automatically: {error}")).is_err() {
                                    return;
                                }
                            }
                            #[cfg(windows)]
                            ArchiveRun::Compress(run) => {
                                let (lines, any_failed, recovery_message) = match run.outcome {
                                    super::compress_flow::CompressionOutcome::Published => (
                                        vec![format!("OK  ZIP published at {}", run.target.display())],
                                        false,
                                        None,
                                    ),
                                    super::compress_flow::CompressionOutcome::Stopped(reason) => (
                                        vec![format!("NG  ZIP creation stopped: {reason}")],
                                        true,
                                        None,
                                    ),
                                    super::compress_flow::CompressionOutcome::RecoveryRequired(reason) => {
                                        save_host_recovery = Some(reason.clone());
                                        (
                                            vec![format!("NG  ZIP publication requires recovery: {reason}")],
                                            true,
                                            Some(reason),
                                        )
                                    }
                                };
                                if let Some(session) = panes.get_mut(&pane) {
                                    session.deferred_changes.clear();
                                    start_folder_scan(session, &event_tx, FolderScanReason::Transfer);
                                    session.computed_dir_sizes.clear();
                                    if !session.save_controller.is_offline() {
                                        let _ = session.engine.send(EditorCommand::SetModifiable(true));
                                    }
                                    if send_view_state(&gui_event_tx, pane, &mut session.save_controller,
                                        &session.computed_dir_sizes).is_err() {
                                        return;
                                    }
                                    git.request(pane, session.root.clone());
                                }
                                if gui_event_tx.send(GuiEvent::ShowActionReport {
                                    title: "Create ZIP result".to_owned(),
                                    lines,
                                    any_failed,
                                    review: recovery_message.clone(),
                                }).is_err() {
                                    return;
                                }
                                if let Some(reason) = recovery_message
                                    && send_gui_message(&gui_event_tx, pane, MessageKind::Error, reason).is_err()
                                {
                                    return;
                                }
                            }
                        }
                        let pane_ids = panes.keys().copied().collect::<Vec<_>>();
                        for deferred_id in pane_ids {
                            let Some(deferred) = panes.get_mut(&deferred_id) else { continue; };
                            if deferred.deferred_changes.is_empty() { continue; }
                            let changed_paths = std::mem::take(&mut deferred.deferred_changes);
                            if handle_external_change(deferred_id, &changed_paths,
                                &mut deferred.save_controller, &gui_event_tx, &mut git,
                                &deferred.root, &mut deferred.computed_dir_sizes).is_err() {
                                return;
                            }
                        }
                    }
                    AppEvent::ExternalChange(pane_id, change) => {
                        let mut by_pane = BTreeMap::<PaneId, BTreeSet<PathBuf>>::new();
                        by_pane.entry(pane_id).or_default().extend(change.paths);
                        while let Ok(queued_event) = app_event_rx.try_recv() {
                            event_loop_gauge.dequeue();
                            match queued_event {
                                AppEvent::ExternalChange(queued_id, change) => {
                                    by_pane.entry(queued_id).or_default().extend(change.paths);
                                }
                                event => pending_events.push_back(event),
                            }
                        }
                        for source in catalogs.update_sources(&by_pane) {
                            if let Some(picker)=active_picker.as_ref()
                                && picker.owner(&source).is_some_and(|(owner,_)|catalogs.current_source(owner,&source))
                            {
                                picker.refresh(&catalogs,&picker_search);
                            }
                        }
                        for (changed_id, changed_paths) in by_pane {
                            let Some(session) = panes.get_mut(&changed_id) else {
                                continue;
                            };
                            if session.offline_scan.is_some() || should_defer_external_change(
                                apply_owner.is_some(),
                                transfer.is_running() || import.is_running() || extract.is_running() || drag_out.is_busy(),
                                loader_owner.as_ref().is_some_and(|owner| {
                                    owner.pane_id == changed_id && owner.loads_directory()
                                }),
                            )
                            {
                                session.deferred_changes.extend(changed_paths);
                            } else {
                                let transfer_invalidated =
                                    transfer.invalidate_if_involves(changed_id);
                                if transfer_invalidated
                                    && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                                {
                                    return;
                                }
                                if transfer_invalidated
                                    && send_gui_message(
                                        &gui_event_tx,
                                        changed_id,
                                        MessageKind::Warn,
                                        "Transfer was cancelled because files changed externally. Review the changes and try again.",
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                                let import_invalidated =
                                    import.invalidate_if_involves(changed_id);
                                if import_invalidated
                                    && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                                {
                                    return;
                                }
                                if import_invalidated
                                    && send_gui_message(
                                        &gui_event_tx,
                                        changed_id,
                                        MessageKind::Warn,
                                        "Paste was cancelled because files changed externally. Review the changes and try again.",
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                                let extract_invalidated =
                                    extract.invalidate_if_involves(changed_id);
                                if extract_invalidated
                                    && gui_event_tx.send(GuiEvent::CloseDialog).is_err()
                                {
                                    return;
                                }
                                if extract_invalidated
                                    && send_gui_message(
                                        &gui_event_tx,
                                        changed_id,
                                        MessageKind::Warn,
                                        "Extract was cancelled because files changed externally. Review the changes and try again.",
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                                let outcome = match handle_external_change(
                                    changed_id,
                                    &changed_paths,
                                    &mut session.save_controller,
                                    &gui_event_tx,
                                    &mut git,
                                    &session.root,
                                    &mut session.computed_dir_sizes,
                                ) {
                                    Ok(outcome) => outcome,
                                    Err(_) => return,
                                };
                                if let Some(transaction) = outcome.undo_transaction {
                                    session.undo_slot = Some(transaction);
                                }
                                if outcome.invalidated_dialog && dialog_owner == Some(changed_id) {
                                    dialog_owner = None;
                                    if save_before_close.front() == Some(&changed_id) {
                                        workspaces::interrupt(&mut saving_tabs,&mut saved_tabs,&mut save_before_close); window_close_requested=false;
                                    }
                                }
                            }
                        }
                    }
                    AppEvent::WatchDegraded(pane_id, error) => {
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        let root = session.root.clone();
                        catalogs.invalidate(pane_id);
                        // 背景indexを冷めさせないよう、picker表示の有無に関わらず再起動する。
                        catalogs.ensure_for(pane_id);
                        if let Some(picker)=active_picker.as_ref()
                            && picker.owner(&root).is_some(){
                            picker.refresh(&catalogs,&picker_search);
                        }
                        if !session.watch_degraded {
                            session.watch_degraded = true;
                            if send_gui_message(
                                &gui_event_tx,
                                pane_id,
                                MessageKind::Warn,
                                format!(
                                    "File watching stopped and will retry automatically: {error}"
                                ),
                            )
                            .is_err()
                            {
                                return;
                            }
                        }
                    }
                    AppEvent::OfflineScanFinished { pane_id, request, result, watcher, reason, initial_identity } => {
                        let after_transfer = matches!(reason, FolderScanReason::Transfer);
                        let interactive = matches!(reason, FolderScanReason::Retry { interactive: true });
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        if !session.offline_scan.as_ref().is_some_and(|active| Arc::ptr_eq(active, &request)) {
                            continue;
                        }
                        session.offline_scan = None;
                        let moved_root = result.as_ref().ok()
                            .map(|baseline| &baseline.root)
                            .filter(|root| **root != session.root)
                            .cloned();
                        if let Err(error) = &result {
                            let wait = session.offline_retry_delay;
                            session.next_offline_retry = Some(std::time::Instant::now() + wait);
                            session.offline_retry_delay = (wait * 2).min(Duration::from_secs(60));
                            if interactive && send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                format!("Could not reconnect: {error:#}")).is_err() {
                                return;
                            }
                        } else {
                            session.next_offline_retry = None;
                            session.offline_retry_delay = Duration::from_secs(5);
                        }
                        let result = if let (Some(identity),Some(hint)) = (initial_identity,session.unavailable.as_ref()) {
                            session.save_controller.finish_initial_retry(result, identity, hint)
                        } else if after_transfer {
                            session.save_controller.finish_transfer_rescan(result)
                        } else {
                            session.save_controller.finish_offline_scan(result)
                        };
                        let reconnected = matches!(result, SaveFlowResult::Reconnected(_));
                        let updated = reconnected || matches!(result, SaveFlowResult::ExternalChanged);
                        if send_save_result(&gui_event_tx, pane_id, result).is_err() {
                            return;
                        }
                        if updated {
                            if session.unavailable.take().is_some() {
                                catalogs.register_pane(pane_id,session.root.clone(),session.save_controller.bound_root_identity());
                            }
                            session.computed_dir_sizes.clear();
                            if reconnected || moved_root.is_some() || session.watcher.is_none() || session.watch_degraded {
                                session.watch_degraded = watcher.is_none();
                                if watcher.is_some() || moved_root.is_some() {
                                    session.watcher = watcher;
                                }
                            }
                            if let Some(root) = moved_root {
                                session.root = root;
                                // Keep the old undo receipt on disk under its original root.
                                session.undo_slot = None;
                                session.git_branch = None;
                                session.git_badges.clear();
                                session.raw_git_statuses.clear();
                                catalogs.register_pane(pane_id, session.root.clone(),session.save_controller.bound_root_identity());
                                if after_root_change(
                                    pane_id, &gui_event_tx, &mut session.save_controller,
                                    &mut git, &session.root, &session.computed_dir_sizes,
                                ).is_err() {
                                    return;
                                }
                                continue;
                            }
                            if send_view_state(
                                &gui_event_tx, pane_id, &mut session.save_controller,
                                &session.computed_dir_sizes,
                            ).is_err() {
                                return;
                            }
                            git.request(pane_id, session.root.clone());
                            if !session.deferred_changes.is_empty() && !eject_running {
                                session.deferred_changes.clear();
                                start_folder_scan(session, &event_tx, FolderScanReason::Transfer);
                            }
                        } else if after_transfer && send_view_state(
                            &gui_event_tx, pane_id, &mut session.save_controller, &session.computed_dir_sizes,
                        ).is_err() {
                            return;
                        }
                    }
                    AppEvent::OfflineRetryTick { storage_changed } => {
                        if storage_changed && let Some((owner, _)) = waiting_eject.take()
                            && send_gui_message(&gui_event_tx, owner, MessageKind::Info,
                                "Storage changed while removal was waiting. Request removal again.").is_err()
                        {
                            return;
                        }
                        if eject_running || apply_owner.is_some()
                            || transfer.is_running()
                            || import.is_running()
                            || extract.is_running()
                            || drag_out.is_busy()
                        {
                            continue;
                        }
                        if let Ok(store) = &checkpoint_store {
                            for (id, error) in store.errors.try_iter() {
                                if let Some(pane_id) = panes.keys().copied().find(|pane| pane.get() == id) {
                                    checkpoint_ticks.remove(&pane_id);
                                    let _ = send_gui_message(&gui_event_tx, pane_id, MessageKind::Warn,
                                        format!("Could not record unsaved edits: {error:#}"));
                                }
                            }
                            for (&pane_id, session) in &panes {
                                if session.crashed || !session.save_controller.is_idle() || session.save_controller.is_offline() {
                                    continue;
                                }
                                let snapshot = session.engine.snapshot();
                                let previous = checkpoint_ticks.get(&pane_id);
                                if previous.is_some_and(|(root, tick)| *root == session.root && *tick == snapshot.changedtick)
                                    || (!snapshot.dirty && previous.is_none()) {
                                    continue;
                                }
                                if snapshot.dirty && session.save_controller.has_undo_draft() {
                                    // A deleted-file undo is a backup restore, not a
                                    // normal unsaved create. Never persist it as text.
                                    if store.retire(pane_id.get()).is_ok() {
                                        checkpoint_ticks.remove(&pane_id);
                                    }
                                } else if snapshot.dirty {
                                    let checkpoint = session.save_controller.checkpoint_snapshot(Arc::clone(&snapshot.lines));
                                    if store.enqueue(pane_id.get(), checkpoint) {
                                        checkpoint_ticks.insert(pane_id, (session.root.clone(), snapshot.changedtick));
                                    }
                                } else if store.retire(pane_id.get()).is_ok() {
                                    checkpoint_ticks.remove(&pane_id);
                                }
                            }
                        }
                        let pane_ids = panes.keys().copied().collect::<Vec<_>>();
                        for pane_id in pane_ids {
                            let Some(session) = panes.get_mut(&pane_id) else {
                                continue;
                            };
                            if session.offline_scan.is_some() {
                                continue;
                            }
                            if session.save_controller.is_offline() {
                                if storage_changed {
                                    session.next_offline_retry = None;
                                }
                                start_folder_scan(session, &event_tx, FolderScanReason::Retry { interactive: false });
                            } else if session.watch_degraded {
                                let Ok(watcher) = fyler_fsops::watch::watch(
                                    &session.root,
                                    session.watch_tx.clone(),
                                ) else {
                                    continue;
                                };
                                session.watcher = Some(watcher);
                                session.watch_degraded = false;
                                let outcome = handle_external_change(
                                    pane_id,
                                    &BTreeSet::new(),
                                    &mut session.save_controller,
                                    &gui_event_tx,
                                    &mut git,
                                    &session.root,
                                    &mut session.computed_dir_sizes,
                                );
                                if outcome.is_err() {
                                    return;
                                }
                            } else if let Some(paths) = incomplete_probe_paths(
                                &session.save_controller,
                                dialog_owner.is_some(),
                                session.crashed,
                            ) {
                                // 恒久的に読めないdirだけを差分rescanへ流す。未回復なら
                                // carryされて無音、回復した範囲だけmarkerと表示を更新する。
                                let outcome = handle_external_change(
                                    pane_id,
                                    &paths,
                                    &mut session.save_controller,
                                    &gui_event_tx,
                                    &mut git,
                                    &session.root,
                                    &mut session.computed_dir_sizes,
                                );
                                if outcome.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::GitStatus {
                        pane_id,
                        root,
                        branch,
                        statuses,
                    } => {
                        if let Some(next_root) = git.on_finished(pane_id) {
                            git.request(pane_id, next_root);
                        }
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        if session.root != root {
                            continue;
                        }
                        session.raw_git_statuses = statuses;
                        session.git_branch = branch;
                        session.git_badges = session
                            .save_controller
                            .map_git_badges(&session.raw_git_statuses);
                        if gui_event_tx
                            .send(GuiEvent::GitBadges {
                                pane_id,
                                branch: session.git_branch.clone(),
                                badges: session.git_badges.clone(),
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    AppEvent::DirSizeComputed {
                        pane_id,
                        id,
                        path,
                        cancel,
                        result,
                    } => {
                        let Some(session) = panes.get_mut(&pane_id) else {
                            continue;
                        };
                        let is_current = session
                            .dir_size_job
                            .as_ref()
                            .is_some_and(|job| Arc::ptr_eq(&job.cancel, &cancel));
                        if !is_current {
                            // 再要求やroot変更でsupersedeされた完了。無視する。
                            continue;
                        }
                        session.dir_size_job = None;
                        match result {
                            Ok(None) => {
                                // キャンセル済み。再要求や無効化操作自体が既にユーザーへ
                                // フィードバックしているため、ここでは何も表示しない。
                            }
                            Ok(Some(outcome)) => {
                                session.computed_dir_sizes.insert(id, outcome.total);
                                let name = path.name().unwrap_or("(root)");
                                if send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Info,
                                    dir_size_message(name, &outcome),
                                )
                                .is_err()
                                    || send_view_state(
                                        &gui_event_tx,
                                        pane_id,
                                        &mut session.save_controller,
                                        &session.computed_dir_sizes,
                                    )
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(error) => {
                                if send_gui_message(
                                    &gui_event_tx,
                                    pane_id,
                                    MessageKind::Error,
                                    format!("Failed to compute directory size: {error:#}"),
                                )
                                .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                    AppEvent::Shutdown {
                        save_session,
                        window,
                    } => {
                        // 終了時は実行中のdir size計算をすべて打ち切る(issue #38
                        // フォローアップ、案B)。結果は破棄されるだけなので送信先の有無は問わない。
                        for session in panes.values_mut() {
                            cancel_dir_size_job(&mut session.dir_size_job);
                        }
                        // A one-off Shell or command-line selection must not replace the previous session.
                        let result = if save_session && !explicit {
                            session::save(&book.capture(capture_session(&panes, layout, active, window),true))
                        } else {
                            Ok(())
                        };
                        let _ = shutdown_result_tx.send(result);
                        return;
                    }
                }
            }
        })
        .map_err(|error| anyhow::anyhow!("Failed to start GUI event forwarding: {error}"))?;

    let gui_dequeue_gauge = Arc::clone(&gui_event_gauge);
    #[cfg(all(windows, not(target_env = "msvc")))]
    let native_caption_factory: Option<fyler_core::window::NativeWindowCaptionFactory> =
        Some(Box::new(|hwnd, repaint, background_rgb| {
            fyler_fsops::window_caption::install(hwnd, repaint, background_rgb)
        }));
    #[cfg(not(windows))]
    let native_caption_factory = None;
    #[cfg(all(windows, not(target_env = "msvc")))]
    let native_drop_factory: Option<fyler_core::window::NativeFileDropFactory> =
        Some(Box::new(fyler_fsops::drop_target::attach));
    #[cfg(not(windows))]
    let native_drop_factory = None;
    #[cfg(all(windows, target_env = "msvc"))]
    let gui_result = super::workspace_window::run(
        gui_event_rx,
        action_tx,
        gui_options,
        Arc::new(move || gui_dequeue_gauge.dequeue()),
        startup_window,
        gui_book,
    );
    #[cfg(not(all(windows, target_env = "msvc")))]
    let gui_result = fyler_gui::app::run(
        gui_event_rx,
        action_tx,
        gui_options,
        Arc::new(move || gui_dequeue_gauge.dequeue()),
        startup_window,
        Arc::clone(&window_geometry),
        fyler_gui::app::NativeWindowFactories {
            caption: native_caption_factory,
            file_drop: native_drop_factory,
        },
    );
    let final_window = window_geometry.lock().ok().and_then(|window| *window);
    #[cfg(windows)]
    drop(desktop);
    let _ = app_event_tx.send(AppEvent::Shutdown {
        save_session: gui_result.is_ok(),
        window: final_window,
    });
    let _ = event_bridge.join();
    let _ = action_bridge.join();
    if std::env::var_os("FYLER_QUEUE_STATS").as_deref() == Some(OsStr::new("1")) {
        eprintln!(
            "fyler queue high-water: app_event={} gui_event={}",
            app_event_gauge.high_water(),
            gui_event_gauge.high_water()
        );
    }
    gui_result?;
    if let Ok(result) = shutdown_result_rx.try_recv() {
        result?;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) struct PreparedIndexedPlacement {
    source: PaneId,
    target: Box<fyler_core::editor::IndexedLocation>,
    placement: fyler_core::editor::IndexedPlacement,
    pane: anyhow::Result<PaneSession>,
}

#[cfg(any(windows, test))]
fn indexed_placement_layout(
    placement: fyler_core::editor::IndexedPlacement,
    source: PaneId,
    id: PaneId,
    layout: &PaneLayout,
    book: &session::WindowBook,
) -> anyhow::Result<PaneLayout> {
    use fyler_core::editor::IndexedPlacement;
    let open = layout.leaves();
    anyhow::ensure!(open.contains(&source), "Source pane closed");
    anyhow::ensure!(
        open.len() < MAX_PANES,
        "No free pane; close a tab before opening another"
    );
    anyhow::ensure!(
        placement != IndexedPlacement::Window || !book.has_live_secondary(),
        "A secondary window is already open"
    );
    anyhow::ensure!(
        placement != IndexedPlacement::Split || layout.visible(source).leaves().len() < 2,
        "This tab already has two panes"
    );
    match placement {
        IndexedPlacement::Tab | IndexedPlacement::Window => layout.with_tab(source, id),
        IndexedPlacement::Split => layout.split(source, SplitDirection::Vertical, id),
    }
    .context("Requested placement is no longer available")
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn start_indexed_placement(
    runtime: &tokio::runtime::Handle,
    nvim_exe: &Path,
    bindings: &[KeyBinding],
    target: Box<fyler_core::editor::IndexedLocation>,
    placement: fyler_core::editor::IndexedPlacement,
    source: PaneId,
    next_pane_id: &mut u64,
    panes: &BTreeMap<PaneId, PaneSession>,
    layout: &PaneLayout,
    ids: &Arc<Mutex<IdAllocator>>,
    events: &CountingSender<AppEvent>,
    book: &session::WindowBook,
) -> anyhow::Result<()> {
    let id = PaneId::new(*next_pane_id);
    indexed_placement_layout(placement, source, id, layout, book)?;
    *next_pane_id = next_pane_id
        .checked_add(1)
        .context("Pane identifiers exhausted")?;
    let origin = &panes[&source];
    let scan = origin.save_controller.scan_options();
    let (config_sort, sort_explicit) = (origin.config_sort, origin.sort_explicit);
    let runtime = runtime.clone();
    let nvim = nvim_exe.to_owned();
    let bindings = bindings.to_vec();
    let ids = ids.clone();
    let events = events.clone();
    thread::Builder::new()
        .name("fyler-indexed-placement".into())
        .spawn(move || {
            let pane = (|| -> anyhow::Result<_> {
                let (root, name) = indexed_destination(&target)
                    .context("Indexed result was replaced or expired")?;
                let pane = create_pane(
                    &runtime,
                    id,
                    root.clone(),
                    &nvim,
                    &bindings,
                    scan,
                    config_sort,
                    sort_explicit,
                    ids,
                    &events,
                    None,
                    None,
                )?;
                anyhow::ensure!(
                    indexed_destination(&target).as_ref() == Some(&(root, name.clone()))
                        && pane.save_controller.bound_root_identity().as_ref()
                            == Some(&target.destination_id),
                    "Indexed destination changed during initialization"
                );
                if let Some(name) = name {
                    let row = pane
                        .save_controller
                        .find_top_level_line(&name)
                        .context("The selected file is not visible under current pane options")?;
                    pane.engine.send(EditorCommand::SetCursorLine(row))?;
                }
                anyhow::ensure!(target.permit.current(), "Indexed result expired");
                Ok(pane)
            })();
            let prepared = PreparedIndexedPlacement {
                source,
                target,
                placement,
                pane,
            };
            let _ = events.send(AppEvent::IndexedPanePrepared(Box::new(prepared)));
        })?;
    Ok(())
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn finish_indexed_placement(
    prepared: PreparedIndexedPlacement,
    panes: &mut BTreeMap<PaneId, PaneSession>,
    layout: &mut PaneLayout,
    active: &mut PaneId,
    last_active: &mut PaneId,
    gui: &CountingSender<GuiEvent>,
    book: &session::WindowBook,
    git: &mut GitRefresher,
    catalogs: &mut CatalogService,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    use fyler_core::editor::IndexedPlacement;
    let PreparedIndexedPlacement {
        source,
        target,
        placement,
        pane,
    } = prepared;
    let planned = (|| -> anyhow::Result<_> {
        let mut pane = pane?;
        let new = indexed_placement_layout(placement, source, pane.id, layout, book)?;
        anyhow::ensure!(
            target.permit.current(),
            "Indexed result expiry or coverage changed"
        );
        if placement == IndexedPlacement::Split {
            pane.tab = panes[&source].tab.clone();
        }
        Ok((new, pane))
    })();
    let (projected, mut pane) = match planned {
        Ok(plan) => plan,
        Err(error) => {
            return send_gui_message(
                gui,
                source,
                MessageKind::Warn,
                format!("Could not open indexed result: {error:#}"),
            );
        }
    };
    let id = pane.id;
    gui.send(GuiEvent::AddPane {
        pane_id: id,
        engine: pane.engine.clone(),
        root: pane.root.clone(),
    })?;
    gui.send(workspaces::details(&pane))?;
    send_view_state(gui, id, &mut pane.save_controller, &pane.computed_dir_sizes)?;
    git.request(id, pane.root.clone());
    catalogs.register_pane(
        id,
        pane.root.clone(),
        pane.save_controller.bound_root_identity(),
    );
    panes.insert(id, pane);
    *layout = projected;
    workspaces::pinned_first(layout, panes);
    *last_active = layout.visible(id).sibling_leaf(id).unwrap_or(id);
    *active = id;
    gui.send(if placement == IndexedPlacement::Tab {
        GuiEvent::LayoutChangedAlongside {
            layout: layout.clone(),
            active: id,
            source,
            added: vec![id],
        }
    } else {
        GuiEvent::LayoutChanged {
            layout: layout.clone(),
            active: id,
        }
    })?;
    if placement == IndexedPlacement::Window {
        gui.send(GuiEvent::MoveGroup(vec![id], None))?;
    }
    gui.send(GuiEvent::ActivateWindow(id))
}

#[cfg(windows)]
fn start_win_e(
    events: &CountingSender<AppEvent>,
) -> anyhow::Result<(
    fyler_fsops::win_e::RunningWinE,
    Arc<std::sync::atomic::AtomicBool>,
)> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let token = Arc::new(AtomicBool::new(false));
    let pending = token.clone();
    let events = events.clone();
    let hook = fyler_fsops::win_e::RunningWinE::start(move || {
        if pending.swap(true, Ordering::AcqRel) {
            return false;
        }
        let accepted = events.send(AppEvent::WinE(pending.clone())).is_ok();
        if !accepted {
            pending.store(false, Ordering::Release);
        }
        accepted
    })?;
    Ok((hook, token))
}

#[allow(clippy::too_many_arguments)]
fn handle_pane_action(
    action: PaneAction,
    source: PaneId,
    runtime: &tokio::runtime::Runtime,
    nvim_exe: &Path,
    bindings: &[KeyBinding],
    scan_options: ScanOptions,
    config_sort: (SortKey, bool),
    shared_ids: &Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
    panes: &mut BTreeMap<PaneId, PaneSession>,
    layout: &mut PaneLayout,
    active: &mut PaneId,
    last_active: &mut PaneId,
    next_pane_id: &mut u64,
    git: &mut GitRefresher,
    catalogs: &mut CatalogService,
    dialog_owner: Option<PaneId>,
    window_book: &session::WindowBook,
    workspace_applying: bool,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if source != *active {
        return Ok(());
    }
    match action {
        PaneAction::TabNext
        | PaneAction::TabPrevious
        | PaneAction::TabMoveLeft
        | PaneAction::TabMoveRight => {
            let Some(scope) = window_book.tab_scope(layout, source) else {
                return Ok(());
            };
            if let Some(id) = crate::window_layout::change_tab_in_window(
                layout,
                source,
                &scope,
                matches!(action, PaneAction::TabNext | PaneAction::TabMoveRight),
                matches!(action, PaneAction::TabMoveLeft | PaneAction::TabMoveRight),
            ) {
                workspaces::pinned_first(layout, panes);
                *active = id;
                *last_active = layout.visible(id).sibling_leaf(id).unwrap_or(id);
                gui_event_tx.send(GuiEvent::LayoutChanged {
                    layout: layout.clone(),
                    active: id,
                })?;
            }
        }
        PaneAction::TabNew | PaneAction::SplitHorizontal | PaneAction::SplitVertical => {
            if action != PaneAction::TabNew && layout.visible(source).leaves().len() >= 2 {
                return send_gui_message(
                    gui_event_tx,
                    source,
                    MessageKind::Info,
                    "A tab supports two panes. Use Ctrl+T for another tab.",
                );
            }
            if workspace_applying {
                return send_gui_message(
                    gui_event_tx,
                    source,
                    MessageKind::Info,
                    "Cannot split a pane during apply or transfer",
                );
            }
            if panes.len() >= MAX_PANES {
                return send_gui_message(
                    gui_event_tx,
                    source,
                    MessageKind::Info,
                    "A maximum of four panes is allowed",
                );
            }
            let Some(root) = panes.get(&source).map(|pane| pane.root.clone()) else {
                return Ok(());
            };
            let new_id = PaneId::new(*next_pane_id);
            let new_session = match create_pane(
                runtime.handle(),
                new_id,
                root,
                nvim_exe,
                bindings,
                scan_options,
                config_sort,
                false,
                Arc::clone(shared_ids),
                app_event_tx,
                None,
                None,
            ) {
                Ok(session) => session,
                Err(error) => {
                    return send_gui_message(
                        gui_event_tx,
                        source,
                        MessageKind::Error,
                        format!("Failed to add pane: {error:#}"),
                    );
                }
            };
            let direction = if action == PaneAction::SplitHorizontal {
                SplitDirection::Horizontal
            } else {
                SplitDirection::Vertical
            };
            let next = if action == PaneAction::TabNew {
                layout.with_tab(source, new_id)
            } else {
                layout.split(source, direction, new_id)
            };
            let Some(new_layout) = next else {
                return Ok(());
            };
            *next_pane_id += 1;
            gui_event_tx.send(GuiEvent::AddPane {
                pane_id: new_session.id,
                engine: Arc::clone(&new_session.engine),
                root: new_session.root.clone(),
            })?;
            let mut new_session = new_session;
            if action != PaneAction::TabNew {
                new_session.tab = panes[&source].tab.clone();
            }
            gui_event_tx.send(workspaces::details(&new_session))?;
            send_view_state(
                gui_event_tx,
                new_session.id,
                &mut new_session.save_controller,
                &new_session.computed_dir_sizes,
            )?;
            git.request(new_session.id, new_session.root.clone());
            panes.insert(new_id, new_session);
            catalogs.register_pane(
                new_id,
                panes[&new_id].root.clone(),
                panes[&new_id].save_controller.bound_root_identity(),
            );
            *layout = new_layout;
            workspaces::pinned_first(layout, panes);
            *last_active = if action == PaneAction::TabNew {
                new_id
            } else {
                *active
            };
            *active = new_id;
            gui_event_tx.send(if action == PaneAction::TabNew {
                GuiEvent::LayoutChangedAlongside {
                    layout: layout.clone(),
                    active: *active,
                    source,
                    added: vec![new_id],
                }
            } else {
                GuiEvent::LayoutChanged {
                    layout: layout.clone(),
                    active: *active,
                }
            })?;
        }
        PaneAction::Close | PaneAction::TabClose => {
            let closing = if action == PaneAction::TabClose {
                layout.visible(source).leaves()
            } else {
                vec![source]
            };
            if workspace_applying || dialog_owner.is_some() {
                return send_gui_message(
                    gui_event_tx,
                    source,
                    MessageKind::Info,
                    "Finish the current job or dialog before closing",
                );
            }
            if action == PaneAction::TabClose && closing.len() == panes.len() {
                return gui_event_tx.send(GuiEvent::Editor {
                    pane_id: source,
                    event: EditorEvent::WindowCloseRequested,
                });
            }
            // Check the entire tab before taking down even one of its engines.
            let mut next = layout.clone();
            let mut focus = source;
            for &id in &closing {
                let Some(session) = panes.get(&id) else {
                    return Ok(());
                };
                if let Some(reason) = close_rejection(
                    session.engine.snapshot().dirty,
                    session.save_controller.is_idle(),
                    workspace_applying,
                    panes.len() == 1,
                    session.crashed,
                ) {
                    return send_gui_message(gui_event_tx, source, MessageKind::Info, reason);
                }
                let Some(target) = next.sibling_leaf(id) else {
                    return Ok(());
                };
                let Some(after) = next.close(id) else {
                    return Ok(());
                };
                focus = target;
                next = after;
            }
            if closing.iter().all(|id| !panes[id].crashed)
                && let Err(error) = workspaces::freeze_clean(runtime, panes, &closing)
            {
                return send_gui_message(
                    gui_event_tx,
                    source,
                    MessageKind::Warn,
                    format!("Tab kept open: {error:#}"),
                );
            }
            for id in closing {
                if let Some(mut session) = panes.remove(&id) {
                    // Pane ownership ends here, not durable Undo ownership.
                    cancel_dir_size_job(&mut session.dir_size_job);
                }
                catalogs.remove_pane(id);
                git.remove(id);
                gui_event_tx.send(GuiEvent::RemovePane(id))?;
            }
            *layout = next;
            layout.remember(focus);
            *active = focus;
            *last_active = layout.visible(focus).sibling_leaf(focus).unwrap_or(focus);
            gui_event_tx.send(GuiEvent::LayoutChanged {
                layout: layout.clone(),
                active: focus,
            })?;
        }
        action => {
            let target = match action {
                PaneAction::FocusLeft => layout.focus_neighbor(source, FocusDirection::Left),
                PaneAction::FocusRight => layout.focus_neighbor(source, FocusDirection::Right),
                PaneAction::FocusUp => layout.focus_neighbor(source, FocusDirection::Up),
                PaneAction::FocusDown => layout.focus_neighbor(source, FocusDirection::Down),
                PaneAction::FocusNext => cycle_focus(layout, source, true),
                PaneAction::FocusPrevious => cycle_focus(layout, source, false),
                _ => None,
            };
            if let Some(target) = target {
                *last_active = *active;
                *active = target;
                layout.remember(target);
                gui_event_tx.send(GuiEvent::LayoutChanged {
                    layout: layout.clone(),
                    active: *active,
                })?;
            }
        }
    }
    Ok(())
}

struct TransferPreflight {
    pending: bool,
    events: CountingSender<AppEvent>,
}

enum TransferDraft {
    Between {
        source: PaneId,
        target: PaneId,
        plan: fyler_core::transfer::TransferPlan,
    },
    Import {
        pane: PaneId,
        pane_root: PathBuf,
        plan: ImportPlan,
        #[cfg(windows)]
        indexed: Option<(
            Vec<fyler_core::editor::IndexedLocation>,
            fyler_core::undo::FileIdentity,
        )>,
    },
}

pub(super) struct PreparedTransfer {
    owner: PaneId,
    draft: TransferDraft,
    result: Result<(Vec<PathBuf>, super::transfer_approval::TransferApproval), String>,
}

impl TransferPreflight {
    fn start(
        &mut self,
        owner: PaneId,
        draft: TransferDraft,
        gui: &CountingSender<GuiEvent>,
    ) -> Result<(), mpsc::SendError<GuiEvent>> {
        if self.pending {
            return send_gui_message(
                gui,
                owner,
                MessageKind::Info,
                "Another transfer is being prepared",
            );
        }
        let events = self.events.clone();
        let worker = thread::Builder::new()
            .name("fyler-transfer-preflight".into())
            .spawn(move || {
                use super::transfer_approval::TransferApproval;
                let check =
                    |blocked: Vec<PathBuf>,
                     overwrites: Vec<PathBuf>,
                     evidence: &dyn Fn(&[PathBuf]) -> TransferApproval| {
                        if blocked.is_empty() {
                            let approval = evidence(&overwrites);
                            Ok((overwrites, approval))
                        } else {
                            let blocked = blocked
                                .iter()
                                .map(|path| path.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ");
                            Err(format!("Some paths cannot be transferred: {blocked}"))
                        }
                    };
                let result = match &draft {
                    TransferDraft::Between { plan, .. } => {
                        let paths = fyler_fsops::preflight_transfer(plan);
                        check(paths.blocked, paths.overwritable, &|paths| {
                            TransferApproval::for_transfer(plan, paths)
                        })
                    }
                    TransferDraft::Import { plan, .. } => {
                        let paths = fyler_fsops::preflight_import(plan);
                        #[cfg(windows)]
                        if let TransferDraft::Import {
                            indexed: Some((tickets, destination)),
                            ..
                        } = &draft
                        {
                            let verified = (|| -> anyhow::Result<_> {
                                anyhow::ensure!(
                                    paths.blocked.is_empty() && paths.overwritable.is_empty(),
                                    "Indexed cut does not overwrite. Choose a vacant destination."
                                );
                                let expected = tickets
                                    .iter()
                                    .map(|ticket| {
                                        let (parent, name) = indexed_destination(ticket)
                                            .context("A cut source changed or expired")?;
                                        Ok((
                                            parent.join(
                                                name.context("Cut requires an ordinary file")?,
                                            ),
                                            ticket.item_id.clone(),
                                            ticket.destination_id.clone(),
                                        ))
                                    })
                                    .collect::<anyhow::Result<Vec<_>>>()?;
                                let approval = TransferApproval::for_indexed_cut(
                                    plan,
                                    &expected,
                                    destination,
                                )?;
                                Ok((vec![], approval))
                            })();
                            verified.map_err(|e| format!("{e:#}"))
                        } else {
                            check(paths.blocked, paths.overwritable, &|paths| {
                                TransferApproval::for_import(plan, paths)
                            })
                        }
                        #[cfg(not(windows))]
                        check(paths.blocked, paths.overwritable, &|paths| {
                            TransferApproval::for_import(plan, paths)
                        })
                    }
                };
                let _ = events.send(AppEvent::TransferPrepared(Box::new(PreparedTransfer {
                    owner,
                    draft,
                    result,
                })));
            });
        match worker {
            Ok(_) => {
                self.pending = true;
                send_gui_message(gui, owner, MessageKind::Info, "Preparing transfer")
            }
            Err(error) => send_gui_message(
                gui,
                owner,
                MessageKind::Error,
                format!("Could not start transfer preparation: {error}"),
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_transfer_request(
    source: PaneId,
    kind: TransferKind,
    selected_lines: &[usize],
    last_active: PaneId,
    visible: &PaneLayout,
    panes: &BTreeMap<PaneId, PaneSession>,
    globally_busy: bool,
    preflight: &mut TransferPreflight,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    let Some(target) = resolve_target(source, last_active, visible.leaves()) else {
        return send_gui_message(
            gui_event_tx,
            source,
            MessageKind::Info,
            "There is no destination pane for transfer. Split a pane first.",
        );
    };
    let Some(source_session) = panes.get(&source) else {
        return Ok(());
    };
    let Some(target_session) = panes.get(&target) else {
        return Ok(());
    };
    let source_snapshot = source_session.engine.snapshot();
    let target_snapshot = target_session.engine.snapshot();
    let source_state = TransferPaneState {
        dirty: source_snapshot.dirty,
        idle: source_session.save_controller.is_idle(),
        crashed: source_session.crashed,
        offline: source_session.save_controller.is_offline(),
    };
    let target_state = TransferPaneState {
        dirty: target_snapshot.dirty,
        idle: target_session.save_controller.is_idle(),
        crashed: target_session.crashed,
        offline: target_session.save_controller.is_offline(),
    };
    if let Some(reason) = start_rejection(source_state, target_state, globally_busy) {
        return send_gui_message(gui_event_tx, source, MessageKind::Info, reason);
    }

    let selected = match resolve_selection(
        &source_session.save_controller,
        &source_snapshot.lines,
        selected_lines,
    ) {
        Ok(selected) => selected,
        Err(super::transfer_flow::SelectionError::UnsavedLine) => {
            return send_gui_message(
                gui_event_tx,
                source,
                MessageKind::Info,
                "Cannot transfer because the selection contains an unsaved new line. Save first.",
            );
        }
        Err(super::transfer_flow::SelectionError::Empty) => {
            return send_gui_message(
                gui_event_tx,
                source,
                MessageKind::Info,
                "No transfer target is selected",
            );
        }
        Err(super::transfer_flow::SelectionError::MissingLine) => {
            return send_gui_message(
                gui_event_tx,
                source,
                MessageKind::Error,
                "Transfer target line was not found",
            );
        }
        Err(super::transfer_flow::SelectionError::UnknownId) => {
            return send_gui_message(
                gui_event_tx,
                source,
                MessageKind::Error,
                "Failed to resolve transfer target in the current file list",
            );
        }
    };

    let target_empty = target_session.save_controller.visible_lines().is_empty();
    let resolved_target = target_session
        .save_controller
        .resolve_line(&target_snapshot.lines, target_snapshot.cursor.line);
    let Some(destination) = destination_directory(target_empty, resolved_target) else {
        return send_gui_message(
            gui_event_tx,
            source,
            MessageKind::Error,
            "Failed to resolve cursor position in destination pane",
        );
    };
    let plan = build_plan(
        kind,
        source_session.root.clone(),
        target_session.root.clone(),
        &destination,
        selected,
    );
    if plan.is_empty() {
        return send_gui_message(
            gui_event_tx,
            source,
            MessageKind::Info,
            "No transfer targets",
        );
    }
    preflight.start(
        source,
        TransferDraft::Between {
            source,
            target,
            plan,
        },
        gui_event_tx,
    )
}

#[derive(Clone, Copy)]
pub(super) enum FolderScanReason {
    Retry { interactive: bool },
    Transfer,
}

fn start_folder_scan(
    session: &mut PaneSession,
    events: &CountingSender<AppEvent>,
    reason: FolderScanReason,
) {
    let after_transfer = matches!(reason, FolderScanReason::Transfer);
    let interactive = matches!(reason, FolderScanReason::Retry { interactive: true });
    // An unavailable restored root has no trusted identity. Only an explicit
    // retry may bind this path; a device notification must never open it.
    if (session.unavailable.is_some() && !interactive)
        || session.offline_scan.is_some()
        || session.crashed
        || !session.save_controller.is_idle()
        || (!after_transfer
            && !interactive
            && session
                .next_offline_retry
                .is_some_and(|next| next > std::time::Instant::now()))
    {
        return;
    }
    let initial = session.unavailable.clone();
    let scan = session.save_controller.offline_scan();
    let request = Arc::new(());
    let token = Arc::clone(&request);
    let pane_id = session.id;
    let watch_tx = session.watch_tx.clone();
    let keep_watcher = after_transfer && session.watcher.is_some() && !session.watch_degraded;
    let original_root = session.root.clone();
    let events = events.clone();
    match thread::Builder::new()
        .name("fyler-folder-scan".into())
        .spawn(move || {
            let mut initial_identity = None;
            let result = if let Some(saved) = initial {
                scan.retry_missing(saved.expanded)
                    .map(|(identity, baseline)| {
                        initial_identity = Some(identity);
                        baseline
                    })
            } else {
                scan.run(interactive)
            };
            let watcher = result
                .as_ref()
                .ok()
                .filter(|baseline| !keep_watcher || baseline.root != original_root)
                .and_then(|baseline| fyler_fsops::watch::watch(&baseline.root, watch_tx).ok());
            let _ = events.send(AppEvent::OfflineScanFinished {
                initial_identity,
                pane_id,
                request: token,
                result,
                watcher,
                reason,
            });
        }) {
        Ok(_) => {
            session.offline_scan = Some(request);
            if after_transfer {
                session.save_controller.mark_transfer_rescan_started();
            }
        }
        Err(error) => {
            eprintln!("Could not start folder scan: {error}");
            if after_transfer {
                session
                    .save_controller
                    .enter_offline(format!("Could not start transfer rescan: {error}"));
            }
        }
    }
}

/// True when a displayed path is one of the selected roots or beneath one.
fn delete_path_selected(path: &TreePath, roots: &[TreePath]) -> bool {
    roots
        .iter()
        .any(|root| root == path || root.is_strict_ancestor_of(path))
}

fn delete_saved_roots(
    lines: &[fyler_core::editor::EditorLine],
    save_controller: &SaveController,
    roots: &[TreePath],
) -> Vec<fyler_core::editor::EditorLine> {
    lines
        .iter()
        .enumerate()
        .filter(|(line, _)| {
            !save_controller
                .resolve_line(lines, *line)
                .is_some_and(|(path, _)| delete_path_selected(&path, roots))
        })
        .map(|(_, line)| line.clone())
        .collect()
}

fn valid_saved_line_range(first: usize, last: usize, line_count: usize) -> bool {
    first <= last && last < line_count
}

fn shell_paths_related(path: &Path, root: &Path) -> bool {
    path.ancestors()
        .any(|ancestor| root_paths_equal(ancestor, root))
        || root
            .ancestors()
            .any(|ancestor| root_paths_equal(ancestor, path))
}

fn shell_dialog_targets(
    pane: &PaneSession,
    dialog: Dialog,
    selection: ShellSelection,
) -> anyhow::Result<Vec<PathBuf>> {
    let snapshot = pane.engine.snapshot();
    anyhow::ensure!(
        !snapshot.dirty
            && !pane.crashed
            && !pane.save_controller.is_offline()
            && pane.save_controller.is_idle(),
        "Windows dialogs require a clean, online pane"
    );
    let ShellSelection::Rows { first, last } = selection else {
        return Ok(vec![pane.root.clone()]);
    };
    anyhow::ensure!(
        last >= first && last - first < dialog.max_targets(),
        "Select up to {} saved entries",
        dialog.max_targets()
    );
    let lines = (first..=last).collect::<Vec<_>>();
    let selected = resolve_selection(&pane.save_controller, &snapshot.lines, &lines)
        .map_err(|_| anyhow::anyhow!("Select saved entries for the Windows dialog"))?;
    selected
        .into_iter()
        .map(|(path, kind)| {
            anyhow::ensure!(
                !matches!(dialog, Dialog::OpenWith) || kind != EntryKind::Dir,
                "Open with is for files only"
            );
            Ok(path.to_fs_path(&pane.root))
        })
        .collect()
}

#[cfg(windows)]
struct IndexedCut {
    clipboard: u32,
    tickets: Vec<fyler_core::editor::IndexedLocation>,
}

#[cfg(windows)]
fn indexed_cut_sources_clean(
    panes: &BTreeMap<PaneId, PaneSession>,
    tickets: &[fyler_core::editor::IndexedLocation],
) -> bool {
    tickets.iter().all(|ticket| {
        indexed_path(ticket).is_some_and(|(root, name)| {
            name.is_some_and(|name| {
                let path = root.join(name);
                !panes.values().any(|pane| {
                    pane.engine.snapshot().dirty && shell_paths_related(&path, &pane.root)
                })
            })
        })
    })
}

#[cfg(windows)]
fn handle_indexed_paste(
    pane: PaneId,
    line: Option<usize>,
    cut: IndexedCut,
    panes: &BTreeMap<PaneId, PaneSession>,
    busy: bool,
    preflight: &mut TransferPreflight,
    gui: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    let checked = (|| -> anyhow::Result<_> {
        let target = panes.get(&pane).context("Paste pane was closed")?;
        let snapshot = target.engine.snapshot();
        let state = TransferPaneState {
            dirty: snapshot.dirty,
            idle: target.save_controller.is_idle(),
            crashed: target.crashed,
            offline: target.save_controller.is_offline(),
        };
        if let Some(reason) = import_flow::start_rejection(state, busy || preflight.pending) {
            anyhow::bail!(reason);
        }
        anyhow::ensure!(
            indexed_cut_sources_clean(panes, &cut.tickets),
            "Cut selection expired or a related pane is being edited"
        );
        let resolved =
            line.and_then(|line| target.save_controller.resolve_line(&snapshot.lines, line));
        let dir = destination_directory(line.is_none() || snapshot.lines.is_empty(), resolved)
            .context("No paste destination")?;
        anyhow::ensure!(
            dir.is_root(),
            "Open the exact destination folder before pasting an indexed cut"
        );
        let destination = target
            .save_controller
            .bound_root_identity()
            .context("Cannot verify destination folder")?;
        let sources = cut
            .tickets
            .iter()
            .map(|ticket| {
                let (parent, name) = indexed_path(ticket).context("A cut source expired")?;
                Ok(parent.join(name.context("Cut requires an ordinary file")?))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let plan = ImportPlan::build(sources, target.root.clone(), DropEffect::Move);
        anyhow::ensure!(
            !plan.is_empty() && plan.ops.len() == cut.tickets.len(),
            "Cut cannot move this selection to its current location or to duplicate names"
        );
        Ok(TransferDraft::Import {
            pane,
            pane_root: target.root.clone(),
            plan,
            indexed: Some((cut.tickets, destination)),
        })
    })();
    match checked {
        Ok(draft) => preflight.start(pane, draft, gui),
        Err(error) => send_gui_message(
            gui,
            pane,
            MessageKind::Warn,
            format!("Indexed paste refused: {error:#}. Select Cut again."),
        ),
    }
}

fn handle_clipboard_paste_request(
    pane_id: PaneId,
    line: Option<usize>,
    panes: &BTreeMap<PaneId, PaneSession>,
    globally_busy: bool,
    preflight: &mut TransferPreflight,
    cut_clipboard: &mut Option<u32>,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    let Some(session) = panes.get(&pane_id) else {
        return Ok(());
    };
    let snapshot = session.engine.snapshot();
    let pane_state = TransferPaneState {
        dirty: snapshot.dirty,
        idle: session.save_controller.is_idle(),
        crashed: session.crashed,
        offline: session.save_controller.is_offline(),
    };
    if let Some(reason) = import_flow::start_rejection(pane_state, globally_busy) {
        return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, reason);
    }
    let clipboard = match fyler_fsops::clipboard::read() {
        Ok(Some(files)) => files,
        Ok(None) => {
            return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, "Nothing to paste");
        }
        Err(error) => {
            return send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Error,
                format!("Failed to read the clipboard: {error:#}"),
            );
        }
    };
    let target_is_empty = line.is_none() || session.save_controller.visible_lines().is_empty();
    let resolved =
        line.and_then(|line| session.save_controller.resolve_line(&snapshot.lines, line));
    start_import(
        pane_id,
        clipboard.paths,
        clipboard.effect,
        target_is_empty,
        resolved,
        &session.root,
        preflight,
        gui_event_tx,
    )?;
    if preflight.pending && clipboard.effect == DropEffect::Move {
        *cut_clipboard = Some(clipboard.sequence);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_files_dropped(
    pane_id: PaneId,
    line: Option<usize>,
    paths: Vec<PathBuf>,
    effect: DropEffect,
    panes: &BTreeMap<PaneId, PaneSession>,
    globally_busy: bool,
    picker_open: bool,
    preflight: &mut TransferPreflight,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if paths.is_empty() {
        return Ok(());
    }
    let Some(session) = panes.get(&pane_id) else {
        return Ok(());
    };
    if picker_open {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Info,
            "Close the open dialog before dropping files",
        );
    }
    let snapshot = session.engine.snapshot();
    let pane_state = TransferPaneState {
        dirty: snapshot.dirty,
        idle: session.save_controller.is_idle(),
        crashed: session.crashed,
        offline: session.save_controller.is_offline(),
    };
    if let Some(reason) = import_flow::start_rejection(pane_state, globally_busy) {
        return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, reason);
    }
    let target_is_empty = line.is_none();
    let resolved =
        line.and_then(|line| session.save_controller.resolve_line(&snapshot.lines, line));
    start_import(
        pane_id,
        paths,
        effect,
        target_is_empty,
        resolved,
        &session.root,
        preflight,
        gui_event_tx,
    )
}

#[allow(clippy::too_many_arguments)]
fn start_import(
    pane_id: PaneId,
    sources: Vec<PathBuf>,
    effect: DropEffect,
    target_is_empty: bool,
    resolved: Option<(TreePath, EntryKind)>,
    root: &Path,
    preflight: &mut TransferPreflight,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    let Some(destination_tp) = destination_directory(target_is_empty, resolved) else {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            "Failed to resolve cursor position for paste",
        );
    };
    let destination = destination_tp.to_fs_path(root);
    let plan = ImportPlan::build(sources, destination, effect);
    if plan.is_empty() {
        return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, "Nothing to paste");
    }
    preflight.start(
        pane_id,
        TransferDraft::Import {
            pane: pane_id,
            pane_root: root.to_owned(),
            plan,
            #[cfg(windows)]
            indexed: None,
        },
        gui_event_tx,
    )
}

/// zip展開の確認前段。read-only preflightはevent loop外で行い、完了時に元のpane状態を再検証する。
#[allow(clippy::too_many_arguments)]
fn handle_extract_request(
    pane_id: PaneId,
    save_controller: &SaveController,
    lines: &[fyler_core::editor::EditorLine],
    root: &Path,
    changedtick: u64,
    line: usize,
    pane_state: TransferPaneState,
    globally_busy: bool,
    extract: &mut ExtractController,
    archive_owner: &mut Option<ExtractPreflightOwner>,
    event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if extract.is_preparing() {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Info,
            "Archive preparation is already running",
        );
    }
    if let Some(reason) = extract_flow::start_rejection(pane_state, globally_busy) {
        return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, reason);
    }
    let Some((path, EntryKind::File)) = save_controller.resolve_line(lines, line) else {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Info,
            "Extract is for .zip archive files only",
        );
    };
    let archive = path.to_fs_path(root);
    if !archive
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
    {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Info,
            "Extract is for .zip archive files only",
        );
    }
    let Some(parent) = archive.parent() else {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            "Cannot resolve the extraction destination",
        );
    };
    let Some(stem) = archive.file_stem().and_then(|stem| stem.to_str()) else {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            "Archive name is not valid Unicode",
        );
    };
    let dest_dir = parent.join(stem);
    let owner = extract_flow::ExtractPreflightOwner {
        pane: pane_id,
        root: root.to_path_buf(),
        changedtick,
    };
    let events = event_tx.clone();
    match thread::Builder::new()
        .name("fyler-extract-preflight".to_owned())
        .spawn(move || {
            let result = fyler_fsops::extract::preflight_extract(&archive, &dest_dir)
                .map(ArchivePlan::Extract);
            let _ = events.send(AppEvent::ArchivePrepared(result));
        }) {
        Ok(_) => {
            *archive_owner = Some(owner.clone());
            extract.begin_preflight(owner);
            send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Info,
                "Preparing archive operation…",
            )
        }
        Err(error) => send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            format!("Could not start archive preparation: {error}"),
        ),
    }
}

/// ZIP圧縮の確認前段。選択とpane状態をevent loopで確定し、filesystem preflightはworkerで行う。
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn handle_compress_request(
    pane_id: PaneId,
    save_controller: &SaveController,
    lines: &[fyler_core::editor::EditorLine],
    root: &Path,
    changedtick: u64,
    selected_lines: &[usize],
    destination: Option<String>,
    pane_state: TransferPaneState,
    globally_busy: bool,
    extract: &mut ExtractController,
    archive_owner: &mut Option<ExtractPreflightOwner>,
    event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if extract.is_preparing() {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Info,
            "Archive preparation is already running",
        );
    }
    if let Some(reason) = extract_flow::start_rejection(pane_state, globally_busy) {
        return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, reason);
    }
    let items = match resolve_selection(save_controller, lines, selected_lines) {
        Ok(items) => items,
        Err(error) => {
            let message = match error {
                super::transfer_flow::SelectionError::MissingLine => {
                    "A selected row no longer exists"
                }
                super::transfer_flow::SelectionError::UnsavedLine => {
                    "Save or discard changes before compressing"
                }
                super::transfer_flow::SelectionError::UnknownId => {
                    "A selected row could not be resolved"
                }
                super::transfer_flow::SelectionError::Empty => {
                    "Select at least one item to compress"
                }
            };
            return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, message);
        }
    };
    let owner = ExtractPreflightOwner {
        pane: pane_id,
        root: root.to_path_buf(),
        changedtick,
    };
    let worker_root = root.to_path_buf();
    let events = event_tx.clone();
    match thread::Builder::new()
        .name("fyler-compress-preflight".to_owned())
        .spawn(move || {
            let result = super::compress_flow::prepare(&worker_root, items, destination)
                .map(ArchivePlan::Compress);
            let _ = events.send(AppEvent::ArchivePrepared(result));
        }) {
        Ok(_) => {
            *archive_owner = Some(owner.clone());
            extract.begin_preflight(owner);
            send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Info,
                "Preparing ZIP archive…",
            )
        }
        Err(error) => send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            format!("Could not start ZIP preparation: {error}"),
        ),
    }
}

/// OLE drag-outを開始する。実FSは一切変更しない
/// (`fyler_fsops::drag::perform_drag`のcontract)。
fn handle_tree_drag_out(
    pane_id: PaneId,
    line: usize,
    panes: &BTreeMap<PaneId, PaneSession>,
    globally_busy: bool,
    drag_out: &mut DragOutController,
    event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    let Some(session) = panes.get(&pane_id) else {
        return Ok(());
    };
    let snapshot = session.engine.snapshot();
    let pane_state = TransferPaneState {
        dirty: snapshot.dirty,
        idle: session.save_controller.is_idle(),
        crashed: session.crashed,
        offline: session.save_controller.is_offline(),
    };
    if let Some(reason) = drag_flow::start_rejection(pane_state, globally_busy) {
        return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, reason);
    }
    let selected = match resolve_selection(&session.save_controller, &snapshot.lines, &[line]) {
        Ok(selected) => selected,
        // GUIがhas_id(保存済み行)を確認済みなので通常到達しない。
        Err(_) => return Ok(()),
    };
    let root = session.root.clone();
    let paths: Vec<PathBuf> = selected
        .iter()
        .map(|(path, _)| path.to_fs_path(&root))
        .collect();
    if paths.is_empty() {
        return Ok(());
    }
    drag_out.begin(pane_id);
    let drag_event_tx = event_tx.clone();
    // DoDragDropはdrag終了までblockするため使い捨てSTAスレッドで実行する
    // (`perform_drag`が呼び出しスレッドでOleInitialize/OleUninitializeする)。
    let spawn_result = thread::Builder::new()
        .name("fyler-drag-out".to_owned())
        .spawn(move || {
            let cleanup = super::transfer_approval::ManagedTransfer::cleanup(
                &root,
                &selected
                    .into_iter()
                    .map(|(path, _)| path)
                    .collect::<Vec<_>>(),
            );
            let (outcome, error) = match fyler_fsops::drag::perform_drag(&paths) {
                Ok(outcome) => (outcome, None),
                // 失敗もdrag不成立としてbusyは解除するが、silent fallbackに
                // しないためエラー文言をapp層へ運びユーザーへ表示する。
                Err(error) => (DragOutcome::Cancelled, Some(format!("{error:#}"))),
            };
            let existing = paths.into_iter().filter(|path| path.exists()).collect();
            let _ = drag_event_tx.send(AppEvent::TreeDragFinished {
                pane_id,
                outcome,
                existing,
                cleanup,
                error,
            });
        });
    if spawn_result.is_err() {
        drag_out.invalidate_if_involves(pane_id);
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            "Failed to start drag-and-drop",
        );
    }
    Ok(())
}

/// GUI window内で完結したtree行drag(pane間)を、既存のpane間transfer経路
/// (`gm`/`gc`と同じ`TransferController`)へ合流させる。
#[allow(clippy::too_many_arguments)]
fn handle_tree_drag_drop(
    source_pane: PaneId,
    source_line: usize,
    target_pane: PaneId,
    target_line: Option<usize>,
    copy: bool,
    panes: &BTreeMap<PaneId, PaneSession>,
    globally_busy: bool,
    preflight: &mut TransferPreflight,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if source_pane == target_pane {
        return Ok(());
    }
    let Some(source_session) = panes.get(&source_pane) else {
        return Ok(());
    };
    let Some(target_session) = panes.get(&target_pane) else {
        return Ok(());
    };
    let source_snapshot = source_session.engine.snapshot();
    let target_snapshot = target_session.engine.snapshot();
    let source_state = TransferPaneState {
        dirty: source_snapshot.dirty,
        idle: source_session.save_controller.is_idle(),
        crashed: source_session.crashed,
        offline: source_session.save_controller.is_offline(),
    };
    let target_state = TransferPaneState {
        dirty: target_snapshot.dirty,
        idle: target_session.save_controller.is_idle(),
        crashed: target_session.crashed,
        offline: target_session.save_controller.is_offline(),
    };
    if start_rejection(source_state, target_state, globally_busy).is_some() {
        // dragはclickのような明示的な起点を経ないため、拒否理由はメッセージで
        // 出さず静かに無視する(drop先の視覚feedbackで十分)。
        return Ok(());
    }
    let selected = match resolve_selection(
        &source_session.save_controller,
        &source_snapshot.lines,
        &[source_line],
    ) {
        Ok(selected) => selected,
        Err(_) => return Ok(()),
    };
    let target_is_empty = target_line.is_none();
    let resolved_target = target_line.and_then(|line| {
        target_session
            .save_controller
            .resolve_line(&target_snapshot.lines, line)
    });
    let Some(destination) = destination_directory(target_is_empty, resolved_target) else {
        return Ok(());
    };
    let kind = if copy {
        TransferKind::Copy
    } else {
        TransferKind::Move
    };
    let plan = build_plan(
        kind,
        source_session.root.clone(),
        target_session.root.clone(),
        &destination,
        selected,
    );
    if plan.is_empty() {
        return Ok(());
    }
    preflight.start(
        source_pane,
        TransferDraft::Between {
            source: source_pane,
            target: target_pane,
            plan,
        },
        gui_event_tx,
    )
}

fn cycle_focus(layout: &PaneLayout, active: PaneId, forward: bool) -> Option<PaneId> {
    let leaves = layout.visible(active).leaves();
    if leaves.len() < 2 {
        return None;
    }
    let index = leaves.iter().position(|id| *id == active)?;
    let next = if forward {
        (index + 1) % leaves.len()
    } else {
        (index + leaves.len() - 1) % leaves.len()
    };
    Some(leaves[next])
}

fn close_rejection(
    dirty: bool,
    idle: bool,
    applying: bool,
    last_pane: bool,
    crashed: bool,
) -> Option<&'static str> {
    if last_pane {
        Some("The last pane cannot be closed")
    } else if applying {
        Some("A pane cannot be closed during apply")
    } else if !crashed && dirty {
        Some("A pane being edited cannot be closed")
    } else if !crashed && !idle {
        Some("A pane that is saving cannot be closed")
    } else {
        None
    }
}

fn unapplied_save_report(plan: OperationPlan, error: String) -> CommitReport {
    failed_save_report(plan, &error, None)
}

fn unverified_save_report(plan: OperationPlan, error: &str) -> CommitReport {
    failed_save_report(
        plan,
        error,
        Some("File system result could not be verified"),
    )
}

fn failed_save_report(plan: OperationPlan, error: &str, progress: Option<&str>) -> CommitReport {
    CommitReport {
        permission_denied: false,
        results: plan
            .ops
            .into_iter()
            .map(|op| OpResult {
                op,
                outcome: OpOutcome::Failed {
                    error: error.to_owned(),
                    progress: progress.map(str::to_owned),
                },
            })
            .collect(),
    }
}

fn undo_rejection(
    dirty: bool,
    slot_empty: bool,
    offline: bool,
    busy: bool,
) -> Option<&'static str> {
    if busy {
        Some("Another save is in progress")
    } else if offline {
        Some("Cannot undo while the folder is offline or unreachable")
    } else if dirty {
        Some("Cannot undo while editing. Save or discard changes.")
    } else if slot_empty {
        Some("No operations are available to undo")
    } else {
        None
    }
}

fn feedback_start_rejection(dialog_open: bool) -> Option<&'static str> {
    dialog_open.then_some("Close the other dialog before opening feedback")
}

fn incomplete_probe_paths(
    save_controller: &SaveController,
    dialog_open: bool,
    crashed: bool,
) -> Option<BTreeSet<PathBuf>> {
    if dialog_open || crashed {
        None
    } else {
        save_controller.incomplete_probe_paths()
    }
}

fn feedback_result_kind(outcome: FeedbackOutcome) -> FeedbackResultKind {
    match outcome {
        FeedbackOutcome::Accepted => FeedbackResultKind::Accepted,
        FeedbackOutcome::Invalid => FeedbackResultKind::Invalid,
        FeedbackOutcome::RateLimited => FeedbackResultKind::RateLimited,
        FeedbackOutcome::ServerError => FeedbackResultKind::ServerError,
        FeedbackOutcome::Network => FeedbackResultKind::Network,
        FeedbackOutcome::Timeout => FeedbackResultKind::Timeout,
    }
}

fn discard_all_undo_slots(
    panes: &mut BTreeMap<PaneId, PaneSession>,
    journal: Option<&undo_journal::UndoJournal>,
) {
    for session in panes.values_mut() {
        discard_undo_slot(session, journal);
    }
}

fn discard_undo_slot(session: &mut PaneSession, journal: Option<&undo_journal::UndoJournal>) {
    let Some(transaction) = session.undo_slot.take() else {
        return;
    };
    if let Some(journal) = journal
        && let Err(error) = journal.discard_committed(&transaction.id)
    {
        eprintln!("Failed to discard undo journal: {error:#}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootChangeRequestOutcome {
    /// gateを通過し、非同期loaderを起動した。
    Started,
    /// gateで拒否された(dirty/busy/offline等)。呼び出し元は消費済みのhistory
    /// entryを戻す必要がある操作(pop等)を行っていないことを保証すること。
    Rejected,
}

fn indexed_path(
    target: &fyler_core::editor::IndexedLocation,
) -> Option<(PathBuf, Option<OsString>)> {
    if !target.permit.current()
        || !target.scope.is_absolute()
        || !fyler_fsops::index_io::safe_relative(&target.relative)
        || !matches!(target.kind, EntryKind::File | EntryKind::Dir)
    {
        return None;
    }
    let item = target
        .relative
        .split('/')
        .fold(target.scope.clone(), |p, c| p.join(c));
    if target.kind == EntryKind::Dir && !target.select_in_parent {
        Some((item, None))
    } else {
        Some((
            item.parent()?.to_owned(),
            Some(item.file_name()?.to_owned()),
        ))
    }
}

fn indexed_destination(
    target: &fyler_core::editor::IndexedLocation,
) -> Option<(PathBuf, Option<OsString>)> {
    let (path, name) = indexed_path(target)?;
    if fyler_fsops::catalog::current_root_identity(&target.scope).as_ref() != Some(&target.scope_id)
    {
        return None;
    }
    let (id, attrs) = fyler_fsops::catalog::current_candidate(
        &target.scope,
        &target.relative,
        target.kind,
        true,
    )?;
    if id != target.item_id
        || attrs.is_placeholder
        || fyler_fsops::catalog::current_root_identity(&path).as_ref()
            != Some(&target.destination_id)
        || fyler_fsops::catalog::current_root_identity(&target.scope).as_ref()
            != Some(&target.scope_id)
    {
        return None;
    }
    target.permit.current().then_some((path, name))
}

fn root_loader_progress(root: PathBuf, intent: &RootChangeIntent) -> GuiEvent {
    GuiEvent::ShowLoaderProgress {
        title: "Loading folder".to_owned(),
        path: root,
        quiet: matches!(intent, RootChangeIntent::Anchor),
    }
}

#[allow(clippy::too_many_arguments)]
fn request_session_root_change(
    pane_id: PaneId,
    new_root: PathBuf,
    cursor_target: Option<OsString>,
    intent: RootChangeIntent,
    session: &PaneSession,
    shared_ids: &Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
    loader_owner: &mut Option<LoaderOwner>,
    dialog_owner: &mut Option<PaneId>,
    globally_busy: bool,
) -> Result<RootChangeRequestOutcome, mpsc::SendError<GuiEvent>> {
    let new_root = match normalize_root(&new_root) {
        Ok(root) => root,
        Err(error) => {
            send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Error,
                format!("Failed to normalize root ({}): {error}", new_root.display()),
            )?;
            return Ok(RootChangeRequestOutcome::Rejected);
        }
    };
    match loader_start_gate(
        session.engine.snapshot().dirty,
        session.save_controller.is_offline(),
        session.save_controller.is_idle(),
        globally_busy || dialog_owner.is_some(),
        loader_owner.is_some(),
    ) {
        LoaderStartGate::Allow => {}
        LoaderStartGate::RejectSilently => return Ok(RootChangeRequestOutcome::Rejected),
        LoaderStartGate::Reject(message) => {
            send_gui_message(gui_event_tx, pane_id, MessageKind::Info, message)?;
            return Ok(RootChangeRequestOutcome::Rejected);
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let quiet = matches!(intent, RootChangeIntent::Anchor);
    gui_event_tx.send(root_loader_progress(new_root.clone(), &intent))?;
    // sort_explicitでなければDownloadsの自動既定を適用する。scan時とルート確定後の
    // SaveControllerへ同一値を運ぶため、ここで一度だけ決めてLoaderKind::Rootに載せる。
    let scan_options = resolve_scan_options(
        session.sort_explicit,
        session.save_controller.scan_options(),
        &new_root,
        fyler_fsops::known_folders::downloads_dir(),
        session.config_sort,
    );
    *dialog_owner = Some(pane_id);
    let indexed = match &intent {
        RootChangeIntent::Indexed { target, .. } => Some(target.clone()),
        _ => None,
    };
    *loader_owner = Some(LoaderOwner {
        pane_id,
        root: new_root.clone(),
        kind: LoaderKind::Root {
            cursor_target,
            intent,
            scan_options,
        },
        cancel: Arc::clone(&cancel),
    });

    let worker_ids = Arc::clone(shared_ids);
    let worker_event_tx = app_event_tx.clone();
    let worker_root = new_root.clone();
    let spawn_result = thread::Builder::new()
        .name("fyler-loader".to_owned())
        // network share上の列挙は再帰し得るため既定stackを維持する。
        .spawn(move || {
            let progress_tx = worker_event_tx.clone();
            let result = (|| -> anyhow::Result<_> {
                if let Some(target) = &indexed {
                    anyhow::ensure!(
                        indexed_destination(target).is_some(),
                        "Indexed location changed before loading"
                    );
                }
                let baseline = fyler_fsops::scan::scan_baseline_shallow_cancellable_with(
                    &worker_root,
                    move |_| {
                        let mut ids = worker_ids
                            .lock()
                            .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
                        Ok(ids.allocate())
                    },
                    &scan_options,
                    move |entries| {
                        if !quiet {
                            let _ = progress_tx.send(AppEvent::LoaderProgress(pane_id, entries));
                        }
                    },
                    &cancel,
                )?;
                // Probe the path and exact object again after the potentially
                // slow enumeration, but never block the editor event loop.
                if let Some(target) = &indexed {
                    anyhow::ensure!(
                        indexed_destination(target).is_some(),
                        "Indexed location changed during loading"
                    );
                }
                Ok(baseline)
            })();
            let _ = worker_event_tx.send(AppEvent::LoaderFinished {
                pane_id,
                root: worker_root,
                result,
            });
        });
    if let Err(error) = spawn_result {
        let _ = app_event_tx.send(AppEvent::LoaderFinished {
            pane_id,
            root: new_root,
            result: Err(anyhow::anyhow!("Failed to start loader worker: {error}")),
        });
    }
    Ok(RootChangeRequestOutcome::Started)
}

/// `NavigateParent`がlink追従で入ったrootにいる時に代わりに呼ばれる、および
/// `EditorEvent::HistoryBack`本体。history entryをpopしてroot変更を要求し、
/// gateで拒否されたらpopしたentryを戻し、最後にhistory状態をGUIへ送る。
#[allow(clippy::too_many_arguments)]
fn perform_history_back(
    pane_id: PaneId,
    session: &mut PaneSession,
    shared_ids: &Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
    loader_owner: &mut Option<LoaderOwner>,
    dialog_owner: &mut Option<PaneId>,
    globally_busy: bool,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if !session.history.can_go_back() {
        send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Info,
            "No earlier location in history",
        )?;
        return Ok(());
    }
    let entry = session.history.pop_back().expect("checked can_go_back");
    let restore = entry.clone();
    let outcome = request_session_root_change(
        pane_id,
        entry.root,
        entry.cursor_target,
        RootChangeIntent::HistoryBack {
            collapsed: entry.collapsed,
            entered_via_link: entry.entered_via_link,
        },
        session,
        shared_ids,
        app_event_tx,
        gui_event_tx,
        loader_owner,
        dialog_owner,
        globally_busy,
    )?;
    match outcome {
        RootChangeRequestOutcome::Started => {}
        RootChangeRequestOutcome::Rejected => {
            session.history.restore_back(restore);
        }
    }
    send_history_state(gui_event_tx, pane_id, session)
}

/// カーソル行dirサイズの背景計算を打ち切る(結果は捨てる)。同一paneでの
/// 再要求・root変更・refresh・pane close・shutdown時に呼ぶ。
fn cancel_dir_size_job(job: &mut Option<DirSizeJob>) {
    if let Some(job) = job.take() {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

/// baselineが変わる操作(refresh・root変更)でoverlayとジョブの両方を破棄する。
/// 古いサイズを表示に残さないため保守的にクリアする。
fn invalidate_dir_size_overlay(
    job: &mut Option<DirSizeJob>,
    computed_dir_sizes: &mut HashMap<EntryId, u64>,
) {
    cancel_dir_size_job(job);
    computed_dir_sizes.clear();
}

/// カーソル行のディレクトリのサイズを背景スレッドで再帰計算する
/// (issue #38フォローアップ、案B)。対象がディレクトリでなければ拒否メッセージを
/// 出すだけで終了する。同一paneで既に実行中のジョブがあればcancelして置き換える。
/// [`request_dir_size`]の行解決結果。カーソル行がdirを指しているかどうかの
/// 判定を`SaveController`だけで単体テストできるよう切り出す。
enum DirSizeLineResolution {
    /// dirへ解決できた。
    Directory(fyler_core::tree::BaselineEntry),
    /// IDが埋め込まれていない・stale ID等で現在のbaselineへ解決できなかった。
    LineNotFound,
    /// 解決はできたがファイル・symlink行だった。
    NotADirectory,
}

fn resolve_dir_size_line(
    save_controller: &SaveController,
    lines: &[fyler_core::editor::EditorLine],
    line: usize,
) -> DirSizeLineResolution {
    let Some(entry) = save_controller.resolve_line_entry(lines, line) else {
        return DirSizeLineResolution::LineNotFound;
    };
    if entry.kind != EntryKind::Dir {
        return DirSizeLineResolution::NotADirectory;
    }
    DirSizeLineResolution::Directory(entry)
}

fn request_dir_size(
    pane_id: PaneId,
    line: usize,
    session: &mut PaneSession,
    gui_event_tx: &CountingSender<GuiEvent>,
    app_event_tx: &CountingSender<AppEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    let snapshot = session.engine.snapshot();
    let entry = match resolve_dir_size_line(&session.save_controller, &snapshot.lines, line) {
        DirSizeLineResolution::Directory(entry) => entry,
        DirSizeLineResolution::LineNotFound => {
            return send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Error,
                "File for this line was not found in the current tree",
            );
        }
        DirSizeLineResolution::NotADirectory => {
            return send_gui_message(gui_event_tx, pane_id, MessageKind::Info, "Not a directory");
        }
    };

    cancel_dir_size_job(&mut session.dir_size_job);
    let cancel = Arc::new(AtomicBool::new(false));
    session.dir_size_job = Some(DirSizeJob {
        cancel: Arc::clone(&cancel),
    });

    let name = entry.path.name().unwrap_or("(root)").to_owned();
    send_gui_message(
        gui_event_tx,
        pane_id,
        MessageKind::Info,
        format!("Calculating size of {name}\u{2026}"),
    )?;

    let worker_path = entry.path.to_fs_path(&session.root);
    let worker_id = entry.id;
    let worker_tree_path = entry.path.clone();
    let worker_cancel = Arc::clone(&cancel);
    let worker_event_tx = app_event_tx.clone();
    let spawn_result = thread::Builder::new()
        .name("fyler-dir-size".to_owned())
        // 深いディレクトリ木の再帰列挙は読めない深さになり得るため既定stackを維持する。
        .spawn(move || {
            let result = fyler_fsops::dirsize::dir_size_cancellable(&worker_path, &worker_cancel);
            let _ = worker_event_tx.send(AppEvent::DirSizeComputed {
                pane_id,
                id: worker_id,
                path: worker_tree_path,
                cancel: worker_cancel,
                result,
            });
        });
    if let Err(error) = spawn_result {
        session.dir_size_job = None;
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            format!("Failed to start directory size worker: {error}"),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn request_directory_load(
    pane_id: PaneId,
    dir: TreePath,
    line: usize,
    session: &PaneSession,
    shared_ids: &Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    loader_owner: &mut Option<LoaderOwner>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if loader_owner.is_some() {
        return Ok(());
    }
    let root = session.root.clone();
    let previous = session.save_controller.baseline().clone();
    let options = session.save_controller.scan_options();
    let cancel = Arc::new(AtomicBool::new(false));
    *loader_owner = Some(LoaderOwner {
        pane_id,
        root: root.clone(),
        kind: LoaderKind::Directory {
            dir: dir.clone(),
            line,
        },
        cancel: Arc::clone(&cancel),
    });
    let worker_ids = Arc::clone(shared_ids);
    let worker_event_tx = app_event_tx.clone();
    let worker_root = root.clone();
    let spawn_result = thread::Builder::new()
        .name("fyler-loader".to_owned())
        .spawn(move || {
            let result = worker_ids
                .lock()
                .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))
                .and_then(|mut ids| {
                    fyler_fsops::scan::load_directory(
                        &worker_root,
                        &dir,
                        &mut ids,
                        &previous,
                        &options,
                    )
                    .map(Some)
                });
            let _ = worker_event_tx.send(AppEvent::LoaderFinished {
                pane_id,
                root: worker_root,
                result,
            });
        });
    if let Err(error) = spawn_result {
        let _ = app_event_tx.send(AppEvent::LoaderFinished {
            pane_id,
            root,
            result: Err(anyhow::anyhow!("Failed to start loader worker: {error}")),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn request_picker_reveal_load(
    pane_id: PaneId,
    target: TreePath,
    action: fyler_gui::app::PickerAction,
    dir: TreePath,
    session: &PaneSession,
    shared_ids: &Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    loader_owner: &mut Option<LoaderOwner>,
) {
    debug_assert!(loader_owner.is_none());
    let root = session.root.clone();
    let previous = session.save_controller.baseline().clone();
    let options = session.save_controller.scan_options();
    let cancel = Arc::new(AtomicBool::new(false));
    *loader_owner = Some(LoaderOwner {
        pane_id,
        root: root.clone(),
        kind: LoaderKind::PickerReveal {
            target,
            action,
            dir: dir.clone(),
        },
        cancel: Arc::clone(&cancel),
    });
    let worker_ids = Arc::clone(shared_ids);
    let worker_event_tx = app_event_tx.clone();
    let worker_root = root.clone();
    let spawn_result = thread::Builder::new()
        .name("fyler-loader".to_owned())
        .spawn(move || {
            let result = worker_ids
                .lock()
                .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))
                .and_then(|mut ids| {
                    fyler_fsops::scan::load_directory(
                        &worker_root,
                        &dir,
                        &mut ids,
                        &previous,
                        &options,
                    )
                    .map(Some)
                });
            let _ = worker_event_tx.send(AppEvent::LoaderFinished {
                pane_id,
                root: worker_root,
                result,
            });
        });
    if let Err(error) = spawn_result {
        let _ = app_event_tx.send(AppEvent::LoaderFinished {
            pane_id,
            root,
            result: Err(anyhow::anyhow!("Failed to start loader worker: {error}")),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn request_recursive_load(
    pane_id: PaneId,
    dirs: Vec<TreePath>,
    line: usize,
    op: FoldOp,
    session: &PaneSession,
    shared_ids: &Arc<Mutex<IdAllocator>>,
    app_event_tx: &CountingSender<AppEvent>,
    gui_event_tx: &CountingSender<GuiEvent>,
    loader_owner: &mut Option<LoaderOwner>,
    dialog_owner: &mut Option<PaneId>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if loader_owner.is_some() || dialog_owner.is_some() {
        return Ok(());
    }
    let root = session.root.clone();
    let previous = session.save_controller.baseline().clone();
    let options = session.save_controller.scan_options();
    let cancel = Arc::new(AtomicBool::new(false));
    let display_path = dirs
        .first()
        .map(|dir| dir.to_fs_path(&root))
        .unwrap_or_else(|| root.clone());
    gui_event_tx.send(GuiEvent::ShowLoaderProgress {
        title: "Loading folders".to_owned(),
        path: display_path,
        quiet: false,
    })?;
    *dialog_owner = Some(pane_id);
    *loader_owner = Some(LoaderOwner {
        pane_id,
        root: root.clone(),
        kind: LoaderKind::Recursive {
            dirs: dirs.clone(),
            line,
            op,
        },
        cancel: Arc::clone(&cancel),
    });
    let worker_ids = Arc::clone(shared_ids);
    let worker_event_tx = app_event_tx.clone();
    let worker_root = root.clone();
    let spawn_result = thread::Builder::new()
        .name("fyler-loader".to_owned())
        // 再帰directory loadは深さが読めないため既定stackを維持する。
        .spawn(move || {
            let mut current = previous;
            let mut result = Ok(Some(current.clone()));
            let mut completed = 0_usize;
            for dir in &dirs {
                if cancel.load(Ordering::Relaxed) {
                    result = Ok(None);
                    break;
                }
                let mut local_progress = 0_usize;
                let progress_tx = worker_event_tx.clone();
                let loaded = fyler_fsops::scan::load_directory_recursive_cancellable(
                    &worker_root,
                    dir,
                    |_| {
                        let mut ids = worker_ids
                            .lock()
                            .map_err(|_| anyhow::anyhow!("ID allocator lock is poisoned"))?;
                        Ok(ids.allocate())
                    },
                    &current,
                    &options,
                    |entries| {
                        local_progress = entries;
                        let _ = progress_tx
                            .send(AppEvent::LoaderProgress(pane_id, completed + entries));
                    },
                    &cancel,
                );
                match loaded {
                    Ok(Some(baseline)) => {
                        current = baseline;
                        completed += local_progress;
                        result = Ok(Some(current.clone()));
                    }
                    Ok(None) => {
                        result = Ok(None);
                        break;
                    }
                    Err(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }
            let _ = worker_event_tx.send(AppEvent::LoaderFinished {
                pane_id,
                root: worker_root,
                result,
            });
        });
    if let Err(error) = spawn_result {
        let _ = app_event_tx.send(AppEvent::LoaderFinished {
            pane_id,
            root,
            result: Err(anyhow::anyhow!("Failed to start loader worker: {error}")),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoaderStartGate {
    Allow,
    RejectSilently,
    Reject(&'static str),
}

fn loader_start_gate(
    dirty: bool,
    offline: bool,
    idle: bool,
    globally_busy: bool,
    loader_active: bool,
) -> LoaderStartGate {
    if dirty && !offline {
        return LoaderStartGate::Reject(
            "You are editing. Save or discard changes before changing directories.",
        );
    }
    if !idle {
        return LoaderStartGate::RejectSilently;
    }
    if globally_busy || loader_active {
        return LoaderStartGate::Reject("Another operation is in progress");
    }
    LoaderStartGate::Allow
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshGate {
    Allow,
    /// offlineから即座にretry_offline済み(5秒tickを待たせない)。
    RetryOffline,
    Reject(&'static str),
}

/// `:refresh` / `Ctrl+R`(manual refresh)の実行可否を判定する。既存のroot変更gate
/// (`loader_start_gate`)と違い、busy/apply/undo/transfer/loader中の拒否はcoalesce
/// せず必ずMessageを出す(設計決定済み)。
fn refresh_gate(
    crashed: bool,
    offline: bool,
    dirty: bool,
    idle: bool,
    globally_busy: bool,
) -> RefreshGate {
    if crashed {
        return RefreshGate::Reject("Cannot refresh a crashed pane");
    }
    if offline {
        return RefreshGate::RetryOffline;
    }
    if dirty {
        return RefreshGate::Reject("Buffer has unsaved changes; save or discard before refresh");
    }
    if !idle || globally_busy {
        return RefreshGate::Reject("Another operation is in progress");
    }
    RefreshGate::Allow
}

enum LoaderResult<T, E> {
    Ready(T),
    Cancelled,
    Failed(E),
}

fn classify_loader_result<T, E>(result: Result<Option<T>, E>) -> LoaderResult<T, E> {
    match result {
        Ok(Some(value)) => LoaderResult::Ready(value),
        Ok(None) => LoaderResult::Cancelled,
        Err(error) => LoaderResult::Failed(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_session_root_change(
    _runtime: &tokio::runtime::Runtime,
    pane_id: PaneId,
    new_root: PathBuf,
    cursor_target: Option<&OsStr>,
    intent: RootChangeIntent,
    new_baseline: BaselineTree,
    scan_options: ScanOptions,
    session: &mut PaneSession,
    gui_event_tx: &CountingSender<GuiEvent>,
    git: &mut GitRefresher,
    catalogs: &mut CatalogService,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if let RootChangeIntent::Indexed { target, .. } = &intent
        && indexed_path(target).is_none_or(|(expected, _)| expected != new_root)
    {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Warn,
            "Indexed location changed while loading. No action was taken.",
        );
    }
    #[cfg(any(windows, test))]
    let indexed_edit = if let RootChangeIntent::Indexed {
        edit: Some((edit, tick)),
        target,
    } = &intent
    {
        match external::lock_current(_runtime, session, *tick) {
            Ok(lock) => Some((*edit, target.clone(), lock)),
            Err(error) => {
                return send_gui_message(
                    gui_event_tx,
                    pane_id,
                    MessageKind::Warn,
                    format!("Indexed edit was not applied: {error:#}"),
                );
            }
        }
    } else {
        None
    };
    let new_watcher = match fyler_fsops::watch::watch(&new_root, session.watch_tx.clone()) {
        Ok(watcher) => watcher,
        Err(error) => {
            send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Error,
                format!("Failed to watch root ({}): {error:#}", new_root.display()),
            )?;
            return Ok(());
        }
    };
    #[cfg(any(windows, test))]
    let selection = if let RootChangeIntent::External {
        location,
        changedtick,
    } = &intent
    {
        match external::lock_current(_runtime, session, *changedtick) {
            Ok(lock) => Some((location.clone(), lock)),
            Err(error) => {
                return send_gui_message(
                    gui_event_tx,
                    pane_id,
                    MessageKind::Warn,
                    format!("Could not switch to {}: {error:#}", new_root.display()),
                );
            }
        }
    } else {
        None
    };
    #[cfg(any(windows, test))]
    let intent = match intent {
        RootChangeIntent::External { .. } => RootChangeIntent::Normal,
        other => other,
    };
    // rootが実際に切り替わる直前の地点をhistory用に捕捉する。以降の
    // change_root_preserving_allocatorでsession.root/save_controllerが
    // 新rootのものへ差し替わるため、必ずこれより前に取ること。
    let from = capture_history_entry(session);
    if let Err(error) = session
        .save_controller
        .change_root_preserving_allocator(new_root.clone(), new_baseline)
    {
        send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            format!("Failed to change root: {error:#}"),
        )?;
        return Ok(());
    }
    // scan時に使ったソート設定をそのまま適用し、scanと表示のずれを防ぐ
    // (sort_explicitのpaneでは現状値と同一なので実質no-op)。
    session.save_controller.set_scan_options(scan_options);
    match intent {
        #[cfg(any(windows, test))]
        RootChangeIntent::External { .. } => {
            unreachable!("external launches use normal navigation history")
        }
        RootChangeIntent::Normal | RootChangeIntent::Anchor | RootChangeIntent::Indexed { .. } => {
            session.save_controller.collapse_all_dirs();
            session.history.record_normal(from);
            session.root_entered_via_link = false;
        }
        RootChangeIntent::FollowLink => {
            session.save_controller.collapse_all_dirs();
            session.history.record_normal(from);
            session.root_entered_via_link = true;
        }
        RootChangeIntent::HistoryBack {
            collapsed,
            entered_via_link,
        } => {
            session.save_controller.restore_collapsed_paths(&collapsed);
            session.history.record_history_back(from);
            session.root_entered_via_link = entered_via_link;
        }
        RootChangeIntent::HistoryForward {
            collapsed,
            entered_via_link,
        } => {
            session.save_controller.restore_collapsed_paths(&collapsed);
            session.history.record_history_forward(from);
            session.root_entered_via_link = entered_via_link;
        }
    }
    let cursor_line =
        cursor_target.and_then(|name| session.save_controller.find_top_level_line(name));
    let new_lines = session.save_controller.visible_lines();
    session.offline_scan = None;
    session.next_offline_retry = None;
    session.offline_retry_delay = Duration::from_secs(5);
    session.unavailable = None;
    session.root = new_root;
    session.watcher = Some(new_watcher);
    session.watch_degraded = false;
    session.raw_git_statuses.clear();
    session.git_branch = None;
    session.git_badges.clear();
    // root変更は別ディレクトリのbaselineへ切り替わるため、カーソル行dirサイズの
    // overlayと実行中ジョブを破棄する(issue #38フォローアップ、案B)。
    invalidate_dir_size_overlay(&mut session.dir_size_job, &mut session.computed_dir_sizes);
    #[cfg(any(windows, test))]
    let edit_expected =
        cursor_line.and_then(|line| new_lines.get(line).map(|entry| (line, entry.text.clone())));
    let shown = session.engine.send(EditorCommand::SetLines {
        lines: new_lines,
        cursor_line,
    });
    #[cfg(any(windows, test))]
    let published = shown.is_ok();
    if let Err(error) = shown {
        send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            format!("Failed to display new directory: {error:#}"),
        )?;
    }
    #[cfg(any(windows, test))]
    if let Some((edit, target, lock)) = indexed_edit {
        // The engine queue sees updated lines, unlock, then an atomic
        // expected-row check before any edit. No operation bypasses :w/review.
        drop(lock);
        let eligible = edit_expected.filter(|_| published && target.permit.current());
        if let Some((line, expected)) = eligible
            && let Some(name) = cursor_target
            && session
                .save_controller
                .bind_indexed_edit(name, target.item_id, target.destination_id)
                .is_ok()
        {
            if let Err(error) = session.engine.send(EditorCommand::EditCheckedRow {
                line,
                expected: expected.to_string(),
                edit,
            }) {
                send_gui_message(
                    gui_event_tx,
                    pane_id,
                    MessageKind::Warn,
                    format!("Indexed edit refused: {error:#}"),
                )?;
            }
        } else {
            send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Warn,
                "Indexed edit refused: selected file is no longer visible or current",
            )?;
        }
    }
    #[cfg(any(windows, test))]
    if let Some((location, _lock)) = selection {
        let mut warnings = Vec::new();
        external::select(session, &location, &mut warnings);
        if !warnings.is_empty() {
            send_gui_message(
                gui_event_tx,
                pane_id,
                MessageKind::Warn,
                warnings.join(" · "),
            )?;
        }
    }
    catalogs.register_pane(
        pane_id,
        session.root.clone(),
        session.save_controller.bound_root_identity(),
    );
    if let Err(error) = super::config::record_recent_root(&session.root) {
        send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Warn,
            format!("Failed to record recent root: {error:#}"),
        )?;
    }
    send_history_state(gui_event_tx, pane_id, session)?;
    after_root_change(
        pane_id,
        gui_event_tx,
        &mut session.save_controller,
        git,
        &session.root,
        &session.computed_dir_sizes,
    )
}

/// history entry用に、現在のpane state(root/cursor/collapsed)をpath基準で捕捉する。
/// root変更を確定させる直前(sessionが新rootへ差し替わる前)に呼ぶこと。
fn capture_history_entry(session: &PaneSession) -> HistoryEntry {
    let snapshot = session.engine.snapshot();
    let cursor_target = session
        .save_controller
        .resolve_line(&snapshot.lines, snapshot.cursor.line)
        .and_then(|(path, _)| {
            path.components()
                .first()
                .map(|name| OsString::from(name.clone()))
        });
    let (collapsed, _expanded) = session.save_controller.session_directory_state();
    HistoryEntry {
        root: session.root.clone(),
        cursor_target,
        collapsed,
        entered_via_link: session.root_entered_via_link,
    }
}

/// paneのnavigation history状態(back/forward可用性)をGUIのtoolbarへ反映する。
fn send_history_state(
    gui_event_tx: &CountingSender<GuiEvent>,
    pane_id: PaneId,
    session: &PaneSession,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    gui_event_tx.send(GuiEvent::HistoryState {
        pane_id,
        can_go_back: session.history.can_go_back(),
        can_go_forward: session.history.can_go_forward(),
    })
}

fn send_git_badges_from_cache(
    pane_id: PaneId,
    session: &mut PaneSession,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    session.git_badges = session
        .save_controller
        .map_git_badges(&session.raw_git_statuses);
    gui_event_tx.send(GuiEvent::GitBadges {
        pane_id,
        branch: session.git_branch.clone(),
        badges: session.git_badges.clone(),
    })
}

fn finish_directory_load(
    pane_id: PaneId,
    kind: LoaderKind,
    baseline: BaselineTree,
    session: &mut PaneSession,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<(), mpsc::SendError<GuiEvent>> {
    if let Err(error) = session
        .save_controller
        .replace_baseline_after_load(baseline)
    {
        return send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Warn,
            format!("Loaded directory result was stale: {error:#}"),
        );
    }
    let snapshot = session.engine.snapshot();
    let (lines, cursor_line) = match kind {
        LoaderKind::Directory { dir, line } => {
            match session
                .save_controller
                .toggle_collapse(&snapshot.lines, line)
            {
                super::save_flow::ToggleCollapseResult::Toggled(lines) => (lines, Some(line)),
                _ => {
                    return send_gui_message(
                        gui_event_tx,
                        pane_id,
                        MessageKind::Warn,
                        format!("Loaded directory is no longer expandable: {dir}"),
                    );
                }
            }
        }
        LoaderKind::Recursive { dirs, line, op } => {
            match session.save_controller.fold(&snapshot.lines, line, op) {
                FoldResult::Applied { lines, cursor_line } => (lines, cursor_line),
                FoldResult::NoOp => (session.save_controller.visible_lines(), Some(line)),
                _ => {
                    return send_gui_message(
                        gui_event_tx,
                        pane_id,
                        MessageKind::Warn,
                        format!(
                            "Loaded directories are no longer expandable: {}",
                            dirs.len()
                        ),
                    );
                }
            }
        }
        LoaderKind::PickerReveal { .. } => {
            unreachable!("picker reveal load has a separate completion path")
        }
        LoaderKind::Root { .. } => unreachable!("root load has a separate completion path"),
    };
    if let Err(error) = session
        .engine
        .send(EditorCommand::SetLines { lines, cursor_line })
    {
        send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Error,
            format!("Failed to display loaded directory: {error:#}"),
        )?;
    }
    // ロード直後もキャッシュ済みstatusから即座に再マップし、直後のgit.request
    // (新鮮な結果)が届くまでの展開行のbadge表示ギャップを埋める。
    send_git_badges_from_cache(pane_id, session, gui_event_tx)?;
    send_view_state(
        gui_event_tx,
        pane_id,
        &mut session.save_controller,
        &session.computed_dir_sizes,
    )
}

fn finish_picker_reveal_load(
    pane_id: PaneId,
    target: &TreePath,
    action: PickerAction,
    baseline: BaselineTree,
    session: &mut PaneSession,
    gui_event_tx: &CountingSender<GuiEvent>,
) -> Result<Option<TreePath>, mpsc::SendError<GuiEvent>> {
    if let Err(error) = session
        .save_controller
        .replace_baseline_after_load(baseline)
    {
        send_gui_message(
            gui_event_tx,
            pane_id,
            MessageKind::Warn,
            format!("Loaded search result was stale: {error:#}"),
        )?;
        return Ok(None);
    }

    if session
        .save_controller
        .baseline()
        .get_by_path(target)
        .is_some()
    {
        let engine = Arc::clone(&session.engine);
        let root = session.root.clone();
        handle_picker_select(
            pane_id,
            target.clone(),
            action,
            &mut session.save_controller,
            engine.as_ref(),
            &root,
            gui_event_tx,
            &session.computed_dir_sizes,
        )?;
        return Ok(None);
    }

    if let Some(dir) =
        super::next_picker_reveal_directory(session.save_controller.baseline(), target)
    {
        return Ok(Some(dir));
    }

    send_gui_message(
        gui_event_tx,
        pane_id,
        MessageKind::Warn,
        "Search candidate was not found. It may have changed externally.",
    )?;
    Ok(None)
}

fn loader_completion_is_stale(
    pane_missing: bool,
    crashed: bool,
    root_changed: bool,
    dirty: bool,
    idle: bool,
) -> bool {
    pane_missing || crashed || root_changed || dirty || !idle
}

/// ロード完了時にpaneのrootが「別のroot」へ移ったかを判定する。
///
/// Root load自体はswapがこの判定より後に走るため session.root は旧rootのままで、
/// 新rootとの不一致を変更扱いすると必ずstaleになる。loader_owner排他により
/// Root load中に競合するroot変更は起き得ないので、Root loadでは常にfalse。
/// Directory/Recursive/PickerReveal loadはsession.rootを基準に列挙したため、
/// その間にrootが変わっていたらstaleとして破棄する。
fn loader_root_changed(is_root_load: bool, session_root: &Path, loaded_root: &Path) -> bool {
    !is_root_load && session_root != loaded_root
}

fn picker_selection_identity_matches(
    expected: &fyler_core::undo::FileIdentity,
    observed: Option<&fyler_core::undo::FileIdentity>,
) -> bool {
    observed == Some(expected)
}

fn picker_reveal_start_rejection(
    dirty: bool,
    busy: bool,
    crashed: bool,
    idle: bool,
) -> Option<&'static str> {
    if dirty {
        Some("Cannot reveal a folded search candidate while editing. Save or discard changes.")
    } else if busy || crashed || !idle {
        Some("Another operation is in progress")
    } else {
        None
    }
}

fn should_defer_external_change(applying: bool, transferring: bool, loading: bool) -> bool {
    applying || transferring || loading
}

#[cfg(test)]
mod tests {
    #[test]
    fn indexed_reveal_rejects_replaced_leaf_and_destination() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("generated");
        std::fs::create_dir(&folder)?;
        let leaf = folder.join("file.txt");
        std::fs::write(&leaf, b"generated")?;
        let target = fyler_core::editor::IndexedLocation {
            scope: temp.path().to_owned(),
            scope_id: fyler_fsops::catalog::current_root_identity(temp.path()).unwrap(),
            relative: "generated/file.txt".into(),
            kind: EntryKind::File,
            item_id: fyler_fsops::identity::capture_identity(&leaf)?,
            destination_id: fyler_fsops::catalog::current_root_identity(&folder).unwrap(),
            select_in_parent: false,
            permit: fyler_core::editor::IndexedPermit::new(|| true),
        };
        assert_eq!(
            indexed_destination(&target),
            Some((folder.clone(), Some("file.txt".into())))
        );
        std::fs::rename(&leaf, folder.join("preserved.txt"))?;
        std::fs::write(&leaf, b"replacement")?;
        assert!(indexed_destination(&target).is_none());
        std::fs::rename(&folder, temp.path().join("original-folder"))?;
        std::fs::create_dir(&folder)?;
        std::fs::hard_link(temp.path().join("original-folder/preserved.txt"), &leaf)?;
        assert!(
            indexed_destination(&target).is_none(),
            "same file ID in new directory is not approved"
        );
        Ok(())
    }

    #[test]
    fn indexed_placement_admits_only_requested_layout_without_replacing_existing_panes() {
        use fyler_core::editor::IndexedPlacement;
        let source = PaneId::new(1);
        let next = PaneId::new(2);
        let book = session::WindowBook::default();
        let old = PaneLayout::leaf(source);
        let split =
            indexed_placement_layout(IndexedPlacement::Split, source, next, &old, &book).unwrap();
        assert_eq!(old.leaves(), [source]);
        assert_eq!(split.visible(source).leaves(), [source, next]);
        assert!(
            indexed_placement_layout(
                IndexedPlacement::Split,
                source,
                PaneId::new(3),
                &split,
                &book
            )
            .is_err()
        );
        let tab =
            indexed_placement_layout(IndexedPlacement::Tab, source, next, &old, &book).unwrap();
        assert_eq!(tab.visible(source).leaves(), [source]);
        assert_eq!(tab.visible(next).leaves(), [next]);
        book.project([next].into_iter().collect(), false);
        assert!(
            indexed_placement_layout(
                IndexedPlacement::Window,
                source,
                PaneId::new(3),
                &tab,
                &book
            )
            .is_err()
        );
        assert!(
            indexed_placement_layout(IndexedPlacement::Tab, PaneId::new(99), next, &old, &book)
                .is_err()
        );
    }

    #[test]
    fn picker_selection_rejects_same_path_replacement_identity() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let file = root.join("item.txt");
        std::fs::write(&file, b"item").unwrap();
        let observe = || {
            fyler_fsops::catalog::current_candidate_identity(
                root,
                "item.txt",
                EntryKind::File,
                false,
            )
        };
        let displayed = observe().unwrap();
        assert!(picker_selection_identity_matches(
            &displayed,
            observe().as_ref()
        ));
        std::fs::rename(&file, root.join("aside.txt")).unwrap();
        std::fs::write(&file, b"item").unwrap();
        let replacement = observe().unwrap();
        assert!(!picker_selection_identity_matches(
            &displayed,
            Some(&replacement)
        ));
        assert!(!picker_selection_identity_matches(&displayed, None));
    }
    use super::*;

    use fyler_core::options::SortOrder;

    #[test]
    fn transfer_preflight_hands_off_only_one_prepared_plan_at_a_time() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source");
        let destination = fixture.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(&source, b"source").unwrap();
        let pane = PaneId::new(1);
        let draft = || TransferDraft::Import {
            pane,
            pane_root: destination.clone(),
            plan: ImportPlan::build([source.clone()], destination.clone(), DropEffect::Copy),
            #[cfg(windows)]
            indexed: None,
        };
        let (events, work) = mpsc::channel();
        let event_gauge = Arc::new(QueueGauge::new());
        let (ui, notices) = mpsc::channel();
        let gui = CountingSender::new(ui, Arc::new(QueueGauge::new()));
        let mut preparation = TransferPreflight {
            pending: false,
            events: CountingSender::new(events, Arc::clone(&event_gauge)),
        };
        preparation.start(pane, draft(), &gui).unwrap();
        assert!(preparation.pending);
        preparation.start(pane, draft(), &gui).unwrap();

        let AppEvent::TransferPrepared(prepared) =
            work.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected the prepared transfer");
        };
        assert_eq!(prepared.owner, pane);
        let (overwrites, approval) = prepared.result.unwrap();
        assert!(overwrites.is_empty());
        assert!(approval.verify(0).is_ok());
        assert_eq!(event_gauge.depth(), 1);
        assert_eq!(notices.try_iter().count(), 2);
        assert!(!destination.join("source").exists());
    }

    #[test]
    fn downloads_root_defaults_to_date_descending() {
        let downloads = Path::new("/home/u/Downloads");
        let config = (SortKey::Name, false);
        assert_eq!(
            default_sort_for_root(downloads, Some(downloads), config),
            (SortKey::Date, true)
        );
    }

    #[test]
    fn downloads_root_matches_despite_trailing_separator() {
        // normalize_root は std::path::absolute なので末尾区切りが残り得る。
        let downloads = Path::new("/home/u/Downloads");
        let config = (SortKey::Name, false);
        assert_eq!(
            default_sort_for_root(Path::new("/home/u/Downloads/"), Some(downloads), config),
            (SortKey::Date, true)
        );
    }

    #[test]
    fn non_downloads_root_uses_config_default() {
        let downloads = Path::new("/home/u/Downloads");
        let other = Path::new("/home/u/Documents");
        let config = (SortKey::Size, true);
        assert_eq!(
            default_sort_for_root(other, Some(downloads), config),
            config
        );
    }

    #[test]
    fn unresolved_downloads_uses_config_default() {
        let root = Path::new("/home/u/Downloads");
        let config = (SortKey::Name, false);
        assert_eq!(default_sort_for_root(root, None, config), config);
    }

    #[cfg(windows)]
    #[test]
    fn downloads_root_matches_case_insensitively_on_windows() {
        let downloads = Path::new(r"C:\Users\u\Downloads");
        let root = Path::new(r"c:\users\u\downloads");
        let config = (SortKey::Name, false);
        assert_eq!(
            default_sort_for_root(root, Some(downloads), config),
            (SortKey::Date, true)
        );
    }

    #[test]
    fn explicit_sort_keeps_base_even_in_downloads() {
        let downloads = Path::new("/home/u/Downloads");
        let base = ScanOptions {
            show_hidden: true,
            sort: SortOrder::Mixed,
            key: SortKey::Name,
            reverse: false,
        };
        let config = (SortKey::Name, false);
        assert_eq!(
            resolve_scan_options(true, base, downloads, Some(downloads), config),
            base
        );
    }

    #[test]
    fn implicit_sort_applies_downloads_default_preserving_hidden_and_order() {
        let downloads = Path::new("/home/u/Downloads");
        let base = ScanOptions {
            show_hidden: true,
            sort: SortOrder::Mixed,
            key: SortKey::Name,
            reverse: false,
        };
        let config = (SortKey::Name, false);
        let resolved = resolve_scan_options(false, base, downloads, Some(downloads), config);
        assert_eq!(resolved.key, SortKey::Date);
        assert!(resolved.reverse);
        assert!(resolved.show_hidden);
        assert_eq!(resolved.sort, SortOrder::Mixed);
    }

    #[test]
    fn implicit_sort_outside_downloads_uses_config() {
        let downloads = Path::new("/home/u/Downloads");
        let root = Path::new("/home/u/Documents");
        let base = ScanOptions {
            show_hidden: false,
            sort: SortOrder::DirsFirst,
            key: SortKey::Name,
            reverse: false,
        };
        let config = (SortKey::Size, true);
        let resolved = resolve_scan_options(false, base, root, Some(downloads), config);
        assert_eq!(resolved.key, SortKey::Size);
        assert!(resolved.reverse);
    }

    struct ProbeEngine;

    impl EditorEngine for ProbeEngine {
        fn send(&self, _command: EditorCommand) -> anyhow::Result<()> {
            Ok(())
        }

        fn snapshot(&self) -> Arc<fyler_core::editor::EditorSnapshot> {
            Arc::new(fyler_core::editor::EditorSnapshot::empty())
        }
    }

    // AT-18: consume the real editor events without opening an external
    // terminal. The exact selected cwd is checked in a generated Git tree.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires compatible Neovim and Git; no terminal emulator is started"]
    async fn generated_navigation_preserves_git_and_selected_terminal_directory()
    -> anyhow::Result<()> {
        use fyler_core::editor::{Key, KeyInput, Modifiers};
        use fyler_fsops::gitstatus;
        use tokio::time::{sleep, timeout};
        const LIMIT: Duration = Duration::from_secs(5);
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().join("project");
        let child = root.join("child");
        std::fs::create_dir_all(&child)?;
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["init", "--quiet", "--template=", "--initial-branch=at-18"])
            .status()?;
        assert!(git.success());
        std::fs::write(child.join("item.fylerfixture"), "generated")?;
        std::fs::write(root.join("control.fylerfixture"), "outside")?;
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let (engine, mut events) = NvimEngine::start(NvimConfig::new(exe, root.clone())).await?;
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline(&root, &mut ids)?;
        let mut controller = SaveController::new(root.clone(), ids, baseline, engine.clone());
        controller.collapse_all_dirs();
        let initial = controller.visible_lines();
        engine.set_initial_lines(initial.clone())?;
        timeout(LIMIT, async {
            while engine.snapshot().lines.as_ref() != initial {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let type_keys = |keys: &str| -> anyhow::Result<()> {
            for c in keys.chars() {
                let key = if c == '\n' { Key::Enter } else { Key::Char(c) };
                engine.send(EditorCommand::Key(KeyInput {
                    key,
                    mods: Modifiers::default(),
                }))?;
            }
            Ok(())
        };
        type_keys(":FylerBookmark proj\n")?;
        let query = timeout(LIMIT, async {
            loop {
                if let EditorEvent::JumpBookmark { query: Some(query) } =
                    events.recv().await.unwrap()
                {
                    break query;
                }
            }
        })
        .await?;
        assert!(
            matches!(resolve_bookmark_query(&query,&[("project".into(),root.clone())],&[]),BookmarkResolution::Resolved(path) if path==root)
        );
        type_keys("g/")?;
        timeout(LIMIT, async {
            while !matches!(events.recv().await.unwrap(), EditorEvent::OpenFilePicker) {}
        })
        .await?;
        let (tx, _rx) = mpsc::channel();
        let gui = CountingSender::new(tx, Arc::new(QueueGauge::new()));
        let target = TreePath::parse("child/item.fylerfixture");
        crate::handle_picker_select_with(
            PaneId::new(1),
            target.clone(),
            PickerAction::Jump,
            &mut controller,
            engine.as_ref(),
            &root,
            &gui,
            &HashMap::new(),
            &mut |_| panic!("Jump must not open an external file"),
        )
        .unwrap();
        timeout(LIMIT, async {
            loop {
                let snap = engine.snapshot();
                if snap
                    .lines
                    .get(snap.cursor.line)
                    .is_some_and(|row| row.text.ends_with("item.fylerfixture"))
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        type_keys(":terminal\n")?;
        let line = timeout(LIMIT, async {
            loop {
                if let EditorEvent::OpenTerminal { line } = events.recv().await.unwrap() {
                    break line;
                }
            }
        })
        .await?;
        let cwd = crate::resolve_terminal_cwd(&controller, &engine.snapshot().lines, line, &root);
        assert_eq!(cwd, child);
        assert_eq!(gitstatus::branch(&cwd).as_deref(), Some("at-18"));
        let badges = gitstatus::status_badges(&cwd)?;
        assert_eq!(badges.len(), 1);
        assert_eq!(
            badges.get(Path::new("item.fylerfixture")),
            Some(&GitBadge::Untracked)
        );
        assert_eq!(
            std::fs::read_to_string(cwd.join("item.fylerfixture"))?,
            "generated"
        );
        assert!(!engine.snapshot().dirty);
        Ok(())
    }

    // AT-20. The same persisted file must drive Help and the live mapping,
    // both after replacement and in a new editor with no inherited keymaps.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires compatible Neovim; uses a generated configuration"]
    async fn config_reload_and_restart_keep_help_and_neovim_in_sync() -> anyhow::Result<()> {
        use fyler_core::editor::{Key, KeyInput, Modifiers};
        let root = tempfile::tempdir()?;
        let file = root.path().join("config.toml");
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let text = r#"leader = ","
[keymap.normal]
"g/" = "none"
"<leader>f" = "file_picker"
"#;
        for restart in [false, true] {
            let (initial, warnings) = crate::config::load_file(&file);
            assert!(warnings.is_empty(), "{warnings:?}");
            let mut config = NvimConfig::new(exe.clone(), root.path().into());
            config.bindings = initial.bindings.clone();
            let (engine, mut events) = NvimEngine::start(config).await?;
            let loaded = if restart {
                initial
            } else {
                std::fs::write(&file, text)?;
                let (loaded, warnings) = crate::config::load_file(&file);
                assert!(warnings.is_empty(), "{warnings:?}");
                engine.send(EditorCommand::ConfigureBindings(loaded.bindings.clone()))?;
                loaded
            };
            let help = help_entries(&loaded.bindings);
            assert!(
                help.iter()
                    .any(|h| h.description == EditorAction::FilePicker.description()
                        && h.command == ",f"),
                "{help:?}"
            );
            let key = |c| {
                engine.send(EditorCommand::Key(KeyInput {
                    key: Key::Char(c),
                    mods: Modifiers::default(),
                }))
            };
            key(',')?;
            key('f')?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(events.recv().await.unwrap(), EditorEvent::OpenFilePicker) {}
            })
            .await?;
            assert!(
                tokio::time::timeout(Duration::from_millis(150), async {
                    while !matches!(events.recv().await.unwrap(), EditorEvent::OpenFilePicker) {}
                })
                .await
                .is_err(),
                "Duplicate activation after the configured chord"
            );
            assert_eq!(std::fs::read_to_string(&file)?, text);
        }
        Ok(())
    }

    #[test]
    fn help_reflects_default_custom_and_unmapped_bindings() {
        let defaults = fyler_core::keymap::default_bindings(fyler_core::keymap::default_leader());
        let default_entries = help_entries(&defaults);
        assert!(default_entries.iter().any(|entry| {
            entry.command == "<CR>"
                && entry.description == EditorAction::Activate.description()
                && entry.section == HelpSection::Navigation
        }));

        let mut customized = defaults
            .into_iter()
            .filter(|binding| binding.target != BindingTarget::Action(EditorAction::ToggleHidden))
            .collect::<Vec<_>>();
        customized.push(KeyBinding {
            sequence: fyler_core::keymap::parse_key_sequence("x", None).unwrap(),
            target: BindingTarget::Action(EditorAction::FilePicker),
        });
        customized.push(KeyBinding {
            sequence: fyler_core::keymap::parse_key_sequence(";", None).unwrap(),
            target: BindingTarget::Keys(fyler_core::keymap::parse_key_sequence(":", None).unwrap()),
        });
        let custom_entries = help_entries(&customized);
        assert!(
            !custom_entries
                .iter()
                .any(|entry| { entry.description == EditorAction::ToggleHidden.description() })
        );
        assert!(custom_entries.iter().any(|entry| {
            entry.command == "g/ / x"
                && entry.description == EditorAction::FilePicker.description()
                && entry.section == HelpSection::Find
        }));
        assert!(custom_entries.iter().any(|entry| {
            entry.command == ";"
                && entry.description == "Feed keys: :"
                && entry.section == HelpSection::Custom
        }));
        for command in [":config", ":refresh", ":reload", ":q", ":max", ":min"] {
            assert!(custom_entries.iter().any(|entry| entry.command == command));
        }
    }

    #[test]
    fn config_reload_gate_rejects_unsafe_panes_and_allows_idle_clean_panes() {
        assert_eq!(
            config_reload_pane_rejection(true, false, false, true),
            Some("Cannot reload configuration while a pane is crashed")
        );
        assert_eq!(
            config_reload_pane_rejection(false, true, false, true),
            Some("Cannot reload configuration while a pane is offline")
        );
        assert_eq!(
            config_reload_pane_rejection(false, false, true, true),
            Some("Buffer has unsaved changes; save or discard before reloading configuration")
        );
        assert_eq!(
            config_reload_pane_rejection(false, false, false, false),
            Some("Cannot reload configuration while a pane operation is in progress")
        );
        assert_eq!(
            config_reload_pane_rejection(false, false, false, true),
            None
        );
    }

    #[test]
    fn close_rejects_last_dirty_busy_and_applying_panes() {
        assert_eq!(
            close_rejection(false, true, false, true, false),
            Some("The last pane cannot be closed")
        );
        assert_eq!(
            close_rejection(true, true, false, false, false),
            Some("A pane being edited cannot be closed")
        );
        assert_eq!(
            close_rejection(false, false, false, false, false),
            Some("A pane that is saving cannot be closed")
        );
        assert_eq!(
            close_rejection(false, true, true, false, false),
            Some("A pane cannot be closed during apply")
        );
        assert_eq!(close_rejection(false, true, false, false, false), None);
    }

    #[test]
    fn crashed_pane_can_close_even_if_snapshot_is_dirty_or_save_is_busy() {
        assert_eq!(close_rejection(true, false, false, false, true), None);
    }

    #[test]
    fn undo_rejects_busy_dirty_and_empty_slot() {
        assert_eq!(
            undo_rejection(false, false, false, true),
            Some("Another save is in progress")
        );
        assert_eq!(
            undo_rejection(true, false, false, false),
            Some("Cannot undo while editing. Save or discard changes.")
        );
        assert_eq!(
            undo_rejection(false, true, false, false),
            Some("No operations are available to undo")
        );
        assert_eq!(
            undo_rejection(false, false, true, false),
            Some("Cannot undo while the folder is offline or unreachable")
        );
        assert_eq!(undo_rejection(false, false, false, false), None);
    }

    #[test]
    fn feedback_start_gate_only_rejects_an_existing_dialog() {
        assert_eq!(feedback_start_rejection(false), None);
        assert_eq!(
            feedback_start_rejection(true),
            Some("Close the other dialog before opening feedback")
        );
    }

    #[test]
    fn incomplete_probe_pauses_while_dialog_is_open() {
        let root = PathBuf::from("C:/root");
        let mut baseline = fyler_core::tree::BaselineTree::new(&root);
        baseline.mark_incomplete(
            fyler_core::path::TreePath::parse("blocked"),
            fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
        );
        let controller = SaveController::new(
            root.clone(),
            IdAllocator::new(),
            baseline,
            Arc::new(ProbeEngine),
        );

        assert_eq!(
            incomplete_probe_paths(&controller, false, false),
            Some(BTreeSet::from([root.join("blocked")]))
        );
        assert!(incomplete_probe_paths(&controller, true, false).is_none());
    }

    #[test]
    fn root_change_loader_classifies_success_and_cancel_without_committing_cancelled_data() {
        assert!(matches!(
            classify_loader_result::<_, ()>(Ok(Some("new-root"))),
            LoaderResult::Ready("new-root")
        ));
        assert!(matches!(
            classify_loader_result::<(), ()>(Ok(None)),
            LoaderResult::Cancelled
        ));
    }

    #[test]
    fn loader_completion_discards_missing_crashed_changed_dirty_and_busy_panes() {
        assert!(loader_completion_is_stale(true, false, false, false, true));
        assert!(loader_completion_is_stale(false, true, false, false, true));
        assert!(loader_completion_is_stale(false, false, true, false, true));
        assert!(loader_completion_is_stale(false, false, false, true, true));
        assert!(loader_completion_is_stale(
            false, false, false, false, false
        ));
        assert!(!loader_completion_is_stale(
            false, false, false, false, true
        ));
    }

    #[test]
    fn anchor_loader_is_presented_quietly_without_losing_dialog_ownership() {
        let root = PathBuf::from("fixture");
        let event = root_loader_progress(root.clone(), &RootChangeIntent::Anchor);
        assert!(matches!(event, GuiEvent::ShowLoaderProgress {
            path, quiet: true, ..
        } if path == root));
        let ordinary = root_loader_progress(root.clone(), &RootChangeIntent::Normal);
        assert!(matches!(
            ordinary,
            GuiEvent::ShowLoaderProgress { quiet: false, .. }
        ));

        let owner = LoaderOwner {
            pane_id: PaneId::new(1),
            root,
            kind: LoaderKind::Root {
                cursor_target: None,
                intent: RootChangeIntent::Anchor,
                scan_options: ScanOptions::default(),
            },
            cancel: Arc::new(AtomicBool::new(false)),
        };
        assert!(owner.owns_loader_dialog());
        assert!(!owner.loads_directory());
    }

    #[test]
    fn root_load_completion_is_not_stale_despite_pending_root_swap() {
        let old_root = Path::new("C:/Users");
        let new_root = Path::new("C:/");
        // Root loadはswap前で session.root(旧) != loaded_root(新)。ここでstale扱い
        // すると gd/^/:cd/bookmark/recent/drive の移動が全て黙って破棄される(regression)。
        assert!(!loader_root_changed(true, old_root, new_root));
        // Directory/PickerReveal loadはsession.rootを基準に列挙したため、rootが
        // 変わっていたら破棄する。同一rootなら破棄しない。
        assert!(loader_root_changed(false, old_root, new_root));
        assert!(!loader_root_changed(false, old_root, old_root));
    }

    #[test]
    fn picker_reveal_start_rejects_dirty_and_busy_loader_owner() {
        assert_eq!(
            picker_reveal_start_rejection(true, false, false, true),
            Some("Cannot reveal a folded search candidate while editing. Save or discard changes.")
        );
        assert_eq!(
            picker_reveal_start_rejection(false, true, false, true),
            Some("Another operation is in progress")
        );
        assert_eq!(
            picker_reveal_start_rejection(false, false, false, true),
            None
        );
    }

    #[test]
    fn root_change_start_gate_preserves_existing_dirty_and_busy_rules() {
        assert_eq!(
            loader_start_gate(true, false, true, false, false),
            LoaderStartGate::Reject(
                "You are editing. Save or discard changes before changing directories."
            )
        );
        assert_eq!(
            loader_start_gate(false, false, false, false, false),
            LoaderStartGate::RejectSilently
        );
        assert_eq!(
            loader_start_gate(false, false, true, false, true),
            LoaderStartGate::Reject("Another operation is in progress")
        );
        assert_eq!(
            loader_start_gate(false, false, true, false, false),
            LoaderStartGate::Allow
        );
    }

    #[test]
    fn directory_loader_participates_in_external_change_deferral() {
        assert!(should_defer_external_change(false, false, true));
        assert!(should_defer_external_change(true, false, false));
        assert!(should_defer_external_change(false, true, false));
        assert!(!should_defer_external_change(false, false, false));
    }

    #[test]
    fn parent_navigation_cursor_target_finds_the_previous_child_in_shallow_baseline() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("child")).unwrap();
        let mut ids = IdAllocator::new();
        let baseline = fyler_fsops::scan::scan_baseline_shallow_with(
            root.path(),
            &mut ids,
            &ScanOptions::default(),
        )
        .unwrap();
        let controller = SaveController::new(
            root.path().to_path_buf(),
            ids,
            baseline,
            Arc::new(ProbeEngine),
        );

        assert_eq!(
            controller.find_top_level_line(std::ffi::OsStr::new("child")),
            Some(0)
        );
    }

    #[test]
    fn explicit_root_and_disabled_setting_bypass_session_restore() {
        assert!(!should_restore_session(true, true));
        assert!(!should_restore_session(false, false));
        assert!(should_restore_session(false, true));
    }

    #[test]
    fn window_geometry_restores_independent_of_pane_session_restore_gate() {
        let window = WindowGeometry::new(1280.0, 720.0, 12.0, 34.0, false, 1.5).unwrap();
        let pane_id = PaneId::new(1);
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\root")
        } else {
            PathBuf::from("/tmp/root")
        };
        let session = SessionState {
            layout: PaneLayout::leaf(pane_id),
            active: pane_id,
            panes: BTreeMap::from([(
                pane_id,
                SessionPane {
                    tab: Default::default(),
                    root,
                    cursor: None,
                    collapsed: Vec::new(),
                    expanded: Vec::new(),
                    scan_options: ScanOptions::default(),
                },
            )]),
            secondary: None,
            window: Some(window),
        };
        let loaded_session = Some(session);
        for (explicit_root, restore_session) in [(true, true), (false, false), (true, false)] {
            assert!(!should_restore_session(explicit_root, restore_session));
            let restored_session = if should_restore_session(explicit_root, restore_session) {
                loaded_session.clone()
            } else {
                None
            };
            assert!(
                restored_session.is_none(),
                "pane restore gate must stay disabled here"
            );
            assert_eq!(
                resolve_initial_window(loaded_session.as_ref()),
                Some(window),
                "window geometry must restore even when pane session restore is disabled"
            );
        }
    }

    #[test]
    fn resolve_startup_window_carries_geometry_and_position_flag() {
        let window = WindowGeometry::new(1280.0, 720.0, 12.0, 34.0, false, 1.5).unwrap();
        assert!(resolve_startup_window(None).is_none());
        let startup = resolve_startup_window(Some(window)).unwrap();
        assert_eq!(startup.geometry, window);
        // 非Windows(このテストの実行環境)にはオフスクリーン判定手段が存在せず、
        // fyler-fsopsのdisplayモジュール自体がcfg(windows)限定のため常に位置を適用する。
        assert!(startup.apply_position);
    }

    #[test]
    fn cycle_focus_wraps_in_both_directions() {
        let first = PaneId::new(1);
        let second = PaneId::new(2);
        let layout = PaneLayout::leaf(first)
            .split(first, SplitDirection::Vertical, second)
            .unwrap();
        assert_eq!(cycle_focus(&layout, second, true), Some(first));
        assert_eq!(cycle_focus(&layout, first, false), Some(second));
    }

    fn history_entry(root: &str) -> HistoryEntry {
        HistoryEntry {
            root: PathBuf::from(root),
            cursor_target: None,
            collapsed: Vec::new(),
            entered_via_link: false,
        }
    }

    #[test]
    fn history_dedupes_consecutive_same_root_pushes() {
        let mut history = NavigationHistory::default();
        history.record_normal(history_entry("a"));
        history.record_normal(history_entry("a"));
        assert_eq!(history.back.len(), 1);
        history.record_normal(history_entry("b"));
        assert_eq!(history.back.len(), 2);
    }

    #[test]
    fn history_back_stack_is_capped_and_evicts_oldest() {
        let mut history = NavigationHistory::default();
        for index in 0..(NAVIGATION_HISTORY_CAP + 5) {
            history.record_normal(history_entry(&format!("root-{index}")));
        }
        assert_eq!(history.back.len(), NAVIGATION_HISTORY_CAP);
        assert_eq!(
            history.back.back().unwrap().root,
            PathBuf::from(format!("root-{}", NAVIGATION_HISTORY_CAP + 4))
        );
        assert_eq!(history.back.front().unwrap().root, PathBuf::from("root-5"));
    }

    #[test]
    fn history_normal_navigation_clears_the_forward_stack() {
        let mut history = NavigationHistory::default();
        history.record_history_back(history_entry("future"));
        assert!(history.can_go_forward());
        history.record_normal(history_entry("current"));
        assert!(!history.can_go_forward());
        assert!(history.can_go_back());
    }

    #[test]
    fn history_back_and_forward_swap_entries_symmetrically() {
        let mut history = NavigationHistory::default();
        history.record_normal(history_entry("a"));
        assert!(history.can_go_back());
        assert!(!history.can_go_forward());

        let popped = history.pop_back().unwrap();
        assert_eq!(popped.root, PathBuf::from("a"));
        history.record_history_back(history_entry("b"));
        assert!(!history.can_go_back());
        assert!(history.can_go_forward());

        let popped_forward = history.pop_forward().unwrap();
        assert_eq!(popped_forward.root, PathBuf::from("b"));
        history.record_history_forward(history_entry("a"));
        assert!(history.can_go_back());
        assert!(!history.can_go_forward());
    }

    #[test]
    fn history_pop_without_restore_discards_the_entry() {
        let mut history = NavigationHistory::default();
        history.record_normal(history_entry("a"));
        history.record_normal(history_entry("b"));
        assert_eq!(history.back.len(), 2);
        let popped = history.pop_back().unwrap();
        assert_eq!(popped.root, PathBuf::from("b"));
        // 無効なentry(削除済みroot等)はgate拒否/load失敗の後、呼び出し元が
        // restore_backを呼ばずに捨てる。stackへ戻らず、forwardへも移らない。
        assert_eq!(history.back.len(), 1);
        assert!(!history.can_go_forward());
    }

    #[test]
    fn history_restore_back_returns_the_popped_entry() {
        let mut history = NavigationHistory::default();
        history.record_normal(history_entry("a"));
        let popped = history.pop_back().unwrap();
        assert!(!history.can_go_back());
        history.restore_back(popped.clone());
        assert!(history.can_go_back());
        assert_eq!(history.pop_back(), Some(popped));
    }

    #[test]
    fn refresh_gate_rejects_crashed_dirty_busy_and_defers_offline_to_retry() {
        assert_eq!(
            refresh_gate(true, false, false, true, false),
            RefreshGate::Reject("Cannot refresh a crashed pane")
        );
        assert_eq!(
            refresh_gate(false, true, false, true, false),
            RefreshGate::RetryOffline
        );
        assert_eq!(
            refresh_gate(false, false, true, true, false),
            RefreshGate::Reject("Buffer has unsaved changes; save or discard before refresh")
        );
        assert_eq!(
            refresh_gate(false, false, false, false, false),
            RefreshGate::Reject("Another operation is in progress")
        );
        assert_eq!(
            refresh_gate(false, false, false, true, true),
            RefreshGate::Reject("Another operation is in progress")
        );
        assert_eq!(
            refresh_gate(false, false, false, true, false),
            RefreshGate::Allow
        );
    }

    #[test]
    fn resolve_dir_size_line_accepts_directory_and_rejects_file_or_missing_line() {
        let root = PathBuf::from("C:/root");
        let mut baseline = fyler_core::tree::BaselineTree::new(&root);
        baseline.insert(fyler_core::tree::BaselineEntry {
            id: EntryId(1),
            path: TreePath::parse("dir"),
            kind: EntryKind::Dir,
        });
        baseline.insert(fyler_core::tree::BaselineEntry {
            id: EntryId(2),
            path: TreePath::parse("file.txt"),
            kind: EntryKind::File,
        });
        let controller =
            SaveController::new(root, IdAllocator::new(), baseline, Arc::new(ProbeEngine));
        let lines = controller.visible_lines();
        let dir_line = lines
            .iter()
            .position(|line| {
                matches!(
                    fyler_core::grammar::split_id_prefix(&line.text),
                    PrefixParse::WithId { id, .. } if id == EntryId(1)
                )
            })
            .unwrap();
        let file_line = lines
            .iter()
            .position(|line| {
                matches!(
                    fyler_core::grammar::split_id_prefix(&line.text),
                    PrefixParse::WithId { id, .. } if id == EntryId(2)
                )
            })
            .unwrap();

        match resolve_dir_size_line(&controller, &lines, dir_line) {
            DirSizeLineResolution::Directory(entry) => {
                assert_eq!(entry.path, TreePath::parse("dir"));
            }
            _ => panic!("expected a directory to resolve"),
        }
        assert!(matches!(
            resolve_dir_size_line(&controller, &lines, file_line),
            DirSizeLineResolution::NotADirectory
        ));
        assert!(matches!(
            resolve_dir_size_line(&controller, &lines, lines.len()),
            DirSizeLineResolution::LineNotFound
        ));
    }

    #[test]
    fn cancel_dir_size_job_stops_and_clears_the_job_but_leaves_none_untouched() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut job = Some(DirSizeJob {
            cancel: Arc::clone(&cancel),
        });

        cancel_dir_size_job(&mut job);

        assert!(job.is_none());
        assert!(cancel.load(Ordering::Relaxed));

        // Noneに対する呼び出しはno-op(panicしない)。
        cancel_dir_size_job(&mut job);
        assert!(job.is_none());
    }

    #[test]
    fn invalidate_dir_size_overlay_cancels_the_job_and_clears_computed_sizes() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut job = Some(DirSizeJob {
            cancel: Arc::clone(&cancel),
        });
        let mut computed_dir_sizes = HashMap::new();
        computed_dir_sizes.insert(EntryId(1), 42_u64);

        invalidate_dir_size_overlay(&mut job, &mut computed_dir_sizes);

        assert!(job.is_none());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(computed_dir_sizes.is_empty());
    }
    #[test]
    fn shell_delete_selects_only_root_and_descendants() {
        let roots = [TreePath::parse("dir")];
        assert!(delete_path_selected(&TreePath::parse("dir"), &roots));
        assert!(delete_path_selected(
            &TreePath::parse("dir/child.txt"),
            &roots
        ));
        assert!(!delete_path_selected(
            &TreePath::parse("directory/other.txt"),
            &roots
        ));
        assert!(!delete_path_selected(&TreePath::parse("other.txt"), &roots));
    }

    #[test]
    fn shell_delete_line_range_rejects_eof_and_reversed_ranges() {
        assert!(valid_saved_line_range(0, 2, 3));
        assert!(!valid_saved_line_range(0, 3, 3));
        assert!(!valid_saved_line_range(2, 1, 3));
    }
}
