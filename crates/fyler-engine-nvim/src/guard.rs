//! 事故防止(DESIGN.md「事故防止(想定外画面遷移の防止)」)。
//!
//! 防御対象は「知らないうちに想定外の画面状態・保存経路に入ること」のみ。
//! `:lua` 等の意図的な破壊操作への防御はスコープ外(脅威モデル参照)。
//! cmdline(`:` / `/`)はユーザーに開放する(`:%s` バルクリネームは中核機能)。

use anyhow::Context;
use fyler_core::editor::{Key, Modifiers};
use fyler_core::keymap::{BindingTarget, EditorAction, KeyBinding};
use nvim_rs::compat::tokio::Compat;
use nvim_rs::{Buffer, Neovim};
use rmpv::Value;
use tokio::process::ChildStdin;

use crate::translate::{sequence_to_lhs, to_nvim_keycodes};

type NvimWriter = Compat<ChildStdin>;
type Nvim = Neovim<NvimWriter>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BindingPayload {
    kind: &'static str,
    arg: Option<&'static str>,
    modes: &'static [&'static str],
}

fn binding_payload(action: EditorAction) -> BindingPayload {
    use EditorAction::*;
    let (kind, arg, modes): (_, _, &'static [&'static str]) = match action {
        Activate => ("activate", None, &["n", "x"]),
        NavigateParent => ("navigate_parent", None, &["n"]),
        NavigateInto => ("navigate_into", None, &["n"]),
        ToggleHidden => ("toggle_hidden", None, &["n"]),
        FoldClose => ("fold", Some("close"), &["n"]),
        FoldOpen => ("fold", Some("open"), &["n"]),
        FoldToggle => ("fold", Some("toggle"), &["n"]),
        FoldCloseRecursive => ("fold", Some("close_rec"), &["n"]),
        FoldOpenRecursive => ("fold", Some("open_rec"), &["n"]),
        FoldCloseAll => ("fold", Some("close_all"), &["n"]),
        FoldOpenAll => ("fold", Some("open_all"), &["n"]),
        FilePicker => ("file_picker", None, &["n"]),
        YankPath => ("yank_path", None, &["n"]),
        OpenWith => ("open_with", None, &["n"]),
        TransferMove => ("transfer", Some("move"), &["n", "x"]),
        TransferCopy => ("transfer", Some("copy"), &["n", "x"]),
        ClipboardCopy => ("clipboard", Some("copy"), &["n", "x"]),
        ClipboardCut => ("clipboard", Some("cut"), &["n", "x"]),
        ClipboardPaste => ("clipboard", Some("paste"), &["n", "x"]),
        ToggleDockFocus => ("dock_focus", None, &["n"]),
        ToggleAnchor => ("anchor", None, &["n"]),
        MoveTabWindow => ("move_tab_window", None, &["n"]),
        Help => ("help", None, &["n"]),
        Preview => ("preview", Some("side"), &["n"]),
        PreviewPopup => ("preview", Some("popup"), &["n"]),
        PreviewFocus => ("preview", Some("focus"), &["n"]),
        PaneSplitHorizontal => ("pane", Some("split_horizontal"), &["n"]),
        PaneSplitVertical => ("pane", Some("split_vertical"), &["n"]),
        PaneFocusLeft => ("pane", Some("focus_left"), &["n"]),
        PaneFocusDown => ("pane", Some("focus_down"), &["n"]),
        PaneFocusUp => ("pane", Some("focus_up"), &["n"]),
        PaneFocusRight => ("pane", Some("focus_right"), &["n"]),
        PaneFocusNext => ("pane", Some("focus_next"), &["n"]),
        PaneFocusPrevious => ("pane", Some("focus_previous"), &["n"]),
        PaneClose => ("pane", Some("close"), &["n"]),
        TabNew => ("pane", Some("tab_new"), &["n"]),
        TabNext => ("pane", Some("tab_next"), &["n"]),
        TabPrevious => ("pane", Some("tab_previous"), &["n"]),
        TabMoveLeft => ("pane", Some("tab_move_left"), &["n"]),
        TabMoveRight => ("pane", Some("tab_move_right"), &["n"]),
        TabClose => ("pane", Some("tab_close"), &["n"]),

        HistoryBack => ("history", Some("back"), &["n"]),
        HistoryForward => ("history", Some("forward"), &["n"]),
        Refresh => ("refresh", None, &["n"]),
        Undo => ("undo", None, &["n"]),
        DirSize => ("dir_size", None, &["n"]),
    };
    BindingPayload { kind, arg, modes }
}

fn payload_value(payload: BindingPayload) -> Value {
    let mut fields = vec![
        (Value::from("kind"), Value::from(payload.kind)),
        (
            Value::from("modes"),
            Value::Array(
                payload
                    .modes
                    .iter()
                    .map(|mode| Value::from(*mode))
                    .collect(),
            ),
        ),
    ];
    if let Some(arg) = payload.arg {
        fields.push((Value::from("arg"), Value::from(arg)));
    }
    Value::Map(fields)
}

fn is_ctrl_w(binding: &KeyBinding) -> bool {
    binding.sequence.0.first().is_some_and(|stroke| {
        stroke.key == Key::Char('w')
            && stroke.mods
                == Modifiers {
                    ctrl: true,
                    alt: false,
                    shift: false,
                }
    })
}

#[derive(Default)]
struct TrieNode {
    leaf: Option<BindingPayload>,
    children: std::collections::BTreeMap<String, TrieNode>,
}

fn binding_values(bindings: &[KeyBinding]) -> (Value, Value, Value) {
    let mut normal = Vec::new();
    let mut keys = Vec::new();
    let mut ctrl_w = TrieNode::default();
    for binding in bindings {
        match &binding.target {
            BindingTarget::Action(action) => {
                let payload = binding_payload(*action);
                if is_ctrl_w(binding) {
                    let mut node = &mut ctrl_w;
                    for stroke in &binding.sequence.0[1..] {
                        node = node.children.entry(to_nvim_keycodes(stroke)).or_default();
                    }
                    debug_assert!(node.leaf.is_none() && node.children.is_empty());
                    if node.leaf.is_none() && node.children.is_empty() {
                        node.leaf = Some(payload);
                    }
                } else {
                    let mut value = match payload_value(payload) {
                        Value::Map(fields) => fields,
                        _ => unreachable!(),
                    };
                    value.push((
                        Value::from("lhs"),
                        Value::from(sequence_to_lhs(&binding.sequence)),
                    ));
                    normal.push(Value::Map(value));
                }
            }
            BindingTarget::Keys(target_keys) => {
                // resolve_bindingsがCtrl+W始まりのKeysバインドを既に拒否している
                // (trieはAction専用)。ここでは前提を裏切っていないことだけ確認する。
                debug_assert!(!is_ctrl_w(binding));
                keys.push(Value::Map(vec![
                    (
                        Value::from("lhs"),
                        Value::from(sequence_to_lhs(&binding.sequence)),
                    ),
                    (
                        Value::from("rhs"),
                        Value::from(sequence_to_lhs(target_keys)),
                    ),
                ]));
            }
        }
    }
    (Value::Array(normal), Value::Array(keys), trie_value(ctrl_w))
}

fn trie_value(node: TrieNode) -> Value {
    if let Some(leaf) = node.leaf {
        return payload_value(leaf);
    }
    Value::Map(
        node.children
            .into_iter()
            .map(|(key, child)| (Value::from(key), trie_value(child)))
            .collect(),
    )
}

/// fylerバッファの架空URIスキーム。バッファ名は `filer://C:/Users/...` 形式。
pub const BUFFER_URI_SCHEME: &str = "filer://";

/// fylerバッファの `buftype`。`acwrite` により `:w` が `BufWriteCmd` を発火する。
pub const BUFTYPE: &str = "acwrite";

/// 網羅的にハンドルする保存系autocmdイベント。
///
/// - `BufWriteCmd`: `:w` → 保存状態機械(`fyler_core::save`)の入口
/// - `FileWriteCmd` / `FileAppendCmd`: 部分書き込み・別名書き込み
/// - `BufFilePre`: `:file` / `:saveas`
///
/// BufWriteCmd以外は同一経路へ誘導するか、明示的にエラーにする(黙って無視しない)。
pub const HANDLED_WRITE_AUTOCMDS: &[&str] =
    &["BufWriteCmd", "FileWriteCmd", "FileAppendCmd", "BufFilePre"];

/// 事故防止のremap・autocmdをfylerバッファへ導入する(M1)。
///
/// 実装契約:
/// - `<CR>`(ファイルを開く)等のアクションはバッファローカルmapで
///   `rpcnotify` に差し替える
/// - 想定外のバッファ(`gf` や `:e 実パス` によるもの)が開かれたことを
///   autocmd(BufEnter等)で検知したら即座に閉じ、fylerバッファへ戻す
/// - [`HANDLED_WRITE_AUTOCMDS`] を漏れなく登録する
/// - `BufWriteCmd` はハンドラ自身が書き込みを完了させる前提のイベントなので、
///   rpcnotify後の完了扱い(modified等)は保存状態機械の指示に従う
///
/// シグネチャはnvim-rsのクライアント型を受ける形で実装時に確定する
/// (nvim-rsの型はこのクレートの外に出さないこと)。
pub(crate) async fn install_guards(
    nvim: &Nvim,
    buffer: &Buffer<NvimWriter>,
    channel_id: i64,
    bindings: &[KeyBinding],
) -> anyhow::Result<()> {
    let buffer_number = buffer
        .get_number()
        .await
        .map_err(|error| anyhow::anyhow!("Failed to get fyler buffer number: {error}"))?;
    let write_events = HANDLED_WRITE_AUTOCMDS
        .iter()
        .map(|event| Value::from(*event))
        .collect();
    let (binding_values, keys_values, ctrl_w_trie) = binding_values(bindings);

    nvim.exec_lua(
        r#"
local buffer, channel, write_events, bindings, keys_bindings, ctrlw_trie = ...

vim.bo[buffer].buftype = "acwrite"
vim.bo[buffer].bufhidden = "hide"
vim.bo[buffer].swapfile = false
vim.bo[buffer].expandtab = false
-- インデントは o/O remap が明示的に管理するため、自動インデントは全て無効化する
-- (でないと現在行の先頭タブを autoindent がコピーし、remap分と二重になる)。
vim.bo[buffer].autoindent = false
vim.bo[buffer].smartindent = false
vim.bo[buffer].cindent = false
vim.bo[buffer].indentexpr = ""

local group = vim.api.nvim_create_augroup("fyler_guards", { clear = true })
for _, name in ipairs({ "FylerExplorer", "FylerConfig", "FylerRefresh", "FylerReload", "FylerQuit", "FylerMax", "FylerMin", "FylerBookmark", "FylerUndo", "FylerRecover", "FylerFeedback", "FylerCd", "FylerBack", "FylerForward", "FylerSort", "FylerFilter", "FylerTerminal", "FylerAdmin", "FylerShortcut", "FylerExtract", "FylerCompress", "FylerRecycleBin", "FylerPreview", "FylerMoveWindow", "FylerWorkspace", "FylerTab" }) do
  pcall(vim.api.nvim_buf_del_user_command, buffer, name)
end

local function line_depth(line)
  local prefix = line:match("^/%d+ ") or ""
  local rest = line:sub(#prefix + 1)
  local tabs = rest:match("^\t*")
  return #tabs
end

local function name_start_col(line)
  local prefix = line:match("^/%d+ ") or ""
  return #prefix + line_depth(line)
end

local function open_line_with_current_depth(command)
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  local line = vim.api.nvim_buf_get_lines(buffer, row, row + 1, false)[1] or ""
  local depth = line_depth(line)
  local name = line:sub(name_start_col(line) + 1)
  if command == "o" and #name > 1 and name:sub(-1) == "/" then
    local next_line = vim.fn.nextnonblank(row + 2)
    if next_line > 0 then
      local child = vim.api.nvim_buf_get_lines(buffer, next_line - 1, next_line, false)[1] or ""
      -- Inserting a sibling before visible children would orphan them.
      if line_depth(child) == depth + 1 then depth = depth + 1 end
    end
  end
  return command .. string.rep("\t", depth)
end

local function continue_line_with_current_depth()
  local row = vim.api.nvim_win_get_cursor(0)[1] - 1
  local line = vim.api.nvim_buf_get_lines(buffer, row, row + 1, false)[1] or ""
  local cr = vim.api.nvim_replace_termcodes("<CR>", true, false, true)
  return cr .. string.rep("\t", line_depth(line))
end
local installed = _G.__fyler_installed_maps or {}
_G.__fyler_installed_maps = installed
for _, map in ipairs(installed[buffer] or {}) do
  pcall(vim.keymap.del, map.mode, map.lhs, { buffer = buffer })
end
installed[buffer] = {}

-- o/O の dot-repeat は expr map の展開結果が再生されるため、別depthの行では
-- 初回実行時のタブ数が残る。現状は複雑な operator 化を避け、直接操作と
-- insert中<CR>のdepth維持を優先する。
vim.keymap.set("n", "o", function()
  return open_line_with_current_depth("o")
end, { buffer = buffer, expr = true, silent = true })

vim.keymap.set("n", "O", function()
  return open_line_with_current_depth("O")
end, { buffer = buffer, expr = true, silent = true })

vim.keymap.set("i", "<CR>", continue_line_with_current_depth, { buffer = buffer, expr = true, silent = true })

local function shift_lines(first, last, delta)
  local lines = vim.api.nvim_buf_get_lines(buffer, first, last + 1, false)
  local changed = false
  for i, line in ipairs(lines) do
    if line ~= "" then
      local prefix, rest = line:match("^(/%d+ )(.*)$")
      if not prefix then prefix, rest = "", line end
      if delta > 0 then
        lines[i] = prefix .. "\t" .. rest
        changed = true
      else
        local tabs, name = rest:match("^(\t*)(.*)$")
        if #tabs > 0 then
          lines[i] = prefix .. tabs:sub(2) .. name
          changed = true
        end
      end
    end
  end
  if changed then
    vim.api.nvim_buf_set_lines(buffer, first, last + 1, false, lines)
  end
end

_G.__fyler_shift_delta = 0
_G.__fyler_shift_op = function(_)
  local first = vim.api.nvim_buf_get_mark(0, "[")[1] - 1
  local last = vim.api.nvim_buf_get_mark(0, "]")[1] - 1
  shift_lines(first, last, _G.__fyler_shift_delta)
  vim.api.nvim_win_set_cursor(0, { first + 1, 0 })
end

for lhs, delta in pairs({ [">"] = 1, ["<"] = -1 }) do
  vim.keymap.set("n", lhs, function()
    _G.__fyler_shift_delta = delta
    vim.o.operatorfunc = "v:lua.__fyler_shift_op"
    return "g@"
  end, { buffer = buffer, expr = true, silent = true })
  vim.keymap.set("n", lhs .. lhs, function()
    _G.__fyler_shift_delta = delta
    vim.o.operatorfunc = "v:lua.__fyler_shift_op"
    return "g@_"
  end, { buffer = buffer, expr = true, silent = true })
  vim.keymap.set("x", lhs, function()
    local first = vim.fn.line("v") - 1
    local last = vim.api.nvim_win_get_cursor(0)[1] - 1
    if first > last then first, last = last, first end
    shift_lines(first, last, delta)
    vim.api.nvim_input("<Esc>")
    vim.api.nvim_win_set_cursor(0, { first + 1, 0 })
  end, { buffer = buffer, silent = true })
end

-- A Visual range cannot represent a sparse Shell selection. Keep the
-- selected names out of editable text, and never carry them across edits.
local ns = vim.api.nvim_create_namespace("fyler.exact_files")
vim.api.nvim_buf_clear_namespace(buffer, ns, 0, -1)
local selected
local draws_marks = vim.b[buffer].fyler_grid_file_marks == true
local function present_files()
  if draws_marks then
    vim.rpcnotify(channel, "fyler_listed_marks", vim.api.nvim_buf_get_changedtick(buffer), selected and selected.rows or {})
  end
end
-- Replacing guards (including :FylerReload) invalidates old visual marks.
present_files()
local function clear_files()
  if not selected then return end
  selected = nil
  vim.api.nvim_buf_clear_namespace(buffer, ns, 0, -1)
  present_files()
end
_G.__fyler_clear_files = clear_files
-- Never make a synchronous RPC before sending Esc: Neovim can be blocked
-- waiting for precisely that key (for example, after a native f command).
vim.on_key(function(key)
  if selected and key == string.char(27) then clear_files() end
end, ns)
_G.__fyler_select_files = function(wanted)
  clear_files()
  if vim.fn.mode() ~= "n" or vim.bo[buffer].modified or #wanted < 2 then return false end
  local rows = {}
  local column
  for _, item in ipairs(wanted) do
    local row, name = item[1], item[2]
    local line = vim.api.nvim_buf_get_lines(buffer, row, row + 1, false)[1]
    if not line or line:match("^/%d+ (.*)$") ~= name then return false end
    column = column or name_start_col(line)
    table.insert(rows, row)
  end
  vim.api.nvim_win_set_cursor(0, {rows[1] + 1, column})
  for _, row in ipairs(rows) do
    -- GPUI uses a typed, separate decoration. Keep the legacy Vim Visual
    -- fallback for clients that do not consume the native line grid.
    local options = {priority=200}
    if not draws_marks then options.line_hl_group = "Visual" end
    vim.api.nvim_buf_set_extmark(buffer, ns, row, 0, options)
  end
  selected = { rows=rows, tick=vim.api.nvim_buf_get_changedtick(buffer) }
  present_files()
  return true
end
local function valid_files()
  return selected and vim.fn.mode() == "n"
    and vim.api.nvim_buf_get_changedtick(buffer) == selected.tick
    and vim.api.nvim_win_get_cursor(0)[1] == selected.rows[1] + 1
end
vim.api.nvim_create_autocmd({"CursorMoved","ModeChanged","TextChanged","TextChangedI"}, {
  group = group, buffer = buffer,
  callback = function() if selected and not valid_files() then clear_files() end end,
})
local function send_files(action)
  if not selected then return false end
  if valid_files() then
    vim.rpcnotify(channel, "fyler_selected_files", action, selected.tick, selected.rows)
  else
    clear_files()
  end
  return true
end
local function request_transfer(kind, visual)
  if not visual and send_files("transfer_" .. kind) then return end
  local cursor = vim.api.nvim_win_get_cursor(0)[1] - 1
  local first, last = cursor, cursor
  if visual then
    local anchor = vim.fn.line("v") - 1
    first = math.min(anchor, cursor)
    last = math.max(anchor, cursor)
  end
  vim.rpcnotify(channel, "fyler_transfer", kind, first, last)
end

local function request_clipboard(kind, visual)
  local cursor = vim.api.nvim_win_get_cursor(0)[1] - 1
  if kind == "paste" then
    vim.rpcnotify(channel, "fyler_clipboard_paste", cursor)
    return
  end
  if not visual and send_files("clipboard_" .. kind) then return end
  local first, last = cursor, cursor
  if visual then
    local anchor = vim.fn.line("v") - 1
    first = math.min(anchor, cursor)
    last = math.max(anchor, cursor)
  end
  vim.rpcnotify(channel, "fyler_clipboard", kind, first, last)
end

local function dispatch(binding)
  local line = vim.api.nvim_win_get_cursor(0)[1] - 1
  if binding.kind == "activate" then
    vim.rpcnotify(channel, "fyler_open", line)
  elseif binding.kind == "navigate_parent" then
    vim.rpcnotify(channel, "fyler_parent")
  elseif binding.kind == "navigate_into" then
    vim.rpcnotify(channel, "fyler_navigate_into", line)
  elseif binding.kind == "toggle_hidden" then
    vim.rpcnotify(channel, "fyler_toggle_hidden")
  elseif binding.kind == "fold" then
    vim.rpcnotify(channel, "fyler_fold", binding.arg, line)
  elseif binding.kind == "file_picker" then
    vim.rpcnotify(channel, "fyler_open_picker")
  elseif binding.kind == "yank_path" then
    vim.rpcnotify(channel, "fyler_yank_path", line)
  elseif binding.kind == "open_with" then
    vim.rpcnotify(channel, "fyler_open_with", line)
  elseif binding.kind == "transfer" then
    request_transfer(binding.arg, vim.fn.mode():sub(1, 1) ~= "n")
  elseif binding.kind == "clipboard" then
    request_clipboard(binding.arg, vim.fn.mode():sub(1, 1) ~= "n")
  elseif binding.kind == "anchor" then
    vim.rpcnotify(channel, "fyler_anchor")
  elseif binding.kind == "dock_focus" then
    vim.rpcnotify(channel, "fyler_dock_focus")
  elseif binding.kind == "preview" then
    vim.rpcnotify(channel, "fyler_preview", binding.arg)
  elseif binding.kind == "move_tab_window" then
    vim.rpcnotify(channel, "fyler_move_tab_window")
  elseif binding.kind == "help" then
    vim.rpcnotify(channel, "fyler_help")
  elseif binding.kind == "pane" then
    vim.rpcnotify(channel, "fyler_pane", binding.arg)
  elseif binding.kind == "history" then
    vim.rpcnotify(channel, "fyler_history", binding.arg)
  elseif binding.kind == "refresh" then
    vim.rpcnotify(channel, "fyler_refresh")
  elseif binding.kind == "undo" then
    if vim.bo[buffer].modified then
      vim.cmd("silent! undo")
    else
      vim.rpcnotify(channel, "fyler_undo")
    end
  elseif binding.kind == "dir_size" then
    vim.rpcnotify(channel, "fyler_dir_size", line)
  end
end

local function make_callback(binding)
  return function()
    dispatch(binding)
  end
end

local function repeat_search(key)
  local count = vim.v.count1
  local ok, err = pcall(vim.cmd, "normal! " .. count .. key)
  if not ok then error(err) end
  vim.rpcnotify(channel, "fyler_search_post", vim.api.nvim_win_get_cursor(0)[1] - 1)
end
for _, key in ipairs({ "n", "N" }) do
  vim.keymap.set("n", key, function() repeat_search(key) end, { buffer = buffer, silent = true })
end
for _, binding in ipairs(bindings) do
  -- If Space is a custom leader or prefix, let longer mappings win over
  -- the standalone normal Space action.
  vim.keymap.set(binding.modes, binding.lhs, make_callback(binding),
    { buffer = buffer, silent = true, nowait = binding.lhs ~= "<Space>" })
  for _, mode in ipairs(binding.modes) do table.insert(installed[buffer], { mode = mode, lhs = binding.lhs }) end
end

-- Keysバインドはsilentを付けない: silentはNeovimの ext_cmdline 通知(cmdline_show)を
-- 抑制するため、rhsがcmdlineへ入る場合(例: ";" = ":")にGUIがcmdlineバーを
-- 描画できなくなる(実機検証で判明。msg_showcmdだけが飛びcmdline_showが来ない)。
for _, binding in ipairs(keys_bindings) do
  vim.keymap.set("n", binding.lhs, binding.rhs, { buffer = buffer, nowait = true })
  table.insert(installed[buffer], { mode = "n", lhs = binding.lhs })
end

vim.keymap.set("n", "<C-w>", function()
  local node = ctrlw_trie
  if next(node) == nil then
    vim.rpcnotify(channel, "fyler_action_blocked", "<C-w>")
    return
  end
  while true do
    local key = vim.fn.getcharstr()
    local next_node = nil
    for notation, child in pairs(node) do
      if key == vim.keycode(notation) then
        next_node = child
        break
      end
    end
    if next_node == nil then
      vim.rpcnotify(channel, "fyler_action_blocked", key)
      return
    end
    if next_node.kind ~= nil then
      dispatch(next_node)
      return
    end
    node = next_node
  end
end, { buffer = buffer, silent = true, nowait = true })

vim.api.nvim_buf_create_user_command(buffer, "FylerBookmark", function(opts)
  vim.rpcnotify(channel, "fyler_bookmark", opts.args)
end, { nargs = "?" })

for name, action in pairs({
  FylerPaneSplit = "split_horizontal",
  FylerPaneVSplit = "split_vertical",
  FylerPaneClose = "close",
  FylerPaneNext = "focus_next",
  FylerPanePrevious = "focus_previous",
  FylerPaneLeft = "focus_left",
  FylerPaneRight = "focus_right",
  FylerPaneUp = "focus_up",
  FylerPaneDown = "focus_down",
}) do
  vim.api.nvim_buf_create_user_command(buffer, name, function()
    vim.rpcnotify(channel, "fyler_pane", action)
  end, { force = true })
end

vim.api.nvim_buf_create_user_command(buffer, "FylerUndo", function()
  vim.rpcnotify(channel, "fyler_undo")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerOpenWith", function()
  vim.rpcnotify(channel, "fyler_open_with", vim.api.nvim_win_get_cursor(0)[1] - 1)
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerProperties", function(opts)
  vim.rpcnotify(channel, "fyler_properties", opts.line1 - 1, opts.line2 - 1)
end, { range = true })

vim.keymap.set({"n", "x"}, "<A-CR>", function()
  local cursor = vim.api.nvim_win_get_cursor(0)[1] - 1
  local anchor = vim.fn.mode() == "n" and cursor or vim.fn.line("v") - 1
  vim.rpcnotify(channel, "fyler_properties", math.min(cursor, anchor), math.max(cursor, anchor))
end, { buffer = buffer, silent = true })

vim.api.nvim_buf_create_user_command(buffer, "FylerEject", function()
  vim.rpcnotify(channel, "fyler_eject")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerRootProperties", function()
  vim.rpcnotify(channel, "fyler_root_properties")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerRecover", function()
  vim.rpcnotify(channel, "fyler_recover_edits")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerSaveAndClose", function()
  vim.rpcnotify(channel, "fyler_save_and_close")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerFeedback", function()
  vim.rpcnotify(channel, "fyler_feedback")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerCd", function(opts)
  vim.rpcnotify(channel, "fyler_cd", opts.args)
end, { nargs = "?", complete = "dir" })

vim.api.nvim_buf_create_user_command(buffer, "FylerBack", function()
  vim.rpcnotify(channel, "fyler_history", "back")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerForward", function()
  vim.rpcnotify(channel, "fyler_history", "forward")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerConfig", function()
  vim.rpcnotify(channel, "fyler_open_config")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerRefresh", function()
  vim.rpcnotify(channel, "fyler_refresh")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerReload", function()
  vim.rpcnotify(channel, "fyler_reload_config")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerQuit", function()
  vim.rpcnotify(channel, "fyler_close")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerMax", function()
  vim.rpcnotify(channel, "fyler_maximize")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerMin", function()
  vim.rpcnotify(channel, "fyler_minimize")
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerFilter", function(opts)
  vim.rpcnotify(channel, "fyler_filter", opts.args)
end, { nargs = "*" })
local sort_keys = { "name", "date", "size", "ext" }
vim.api.nvim_buf_create_user_command(buffer, "FylerSort", function(opts)
  local arg = opts.args
  if opts.bang and arg ~= "" then arg = arg .. "!" end
  vim.rpcnotify(channel, "fyler_sort", arg)
end, {
  nargs = "?",
  bang = true,
  complete = function(arg_lead)
    return vim.tbl_filter(function(key)
      return vim.startswith(key, arg_lead)
    end, sort_keys)
  end,
})

vim.api.nvim_buf_create_user_command(buffer, "FylerTerminal", function(opts)
  local line = vim.api.nvim_win_get_cursor(0)[1] - 1
  vim.rpcnotify(channel, "fyler_terminal", line, opts.args)
end, { nargs = "*", bang = true })

vim.api.nvim_buf_create_user_command(buffer, "FylerAdmin", function()
  local line = vim.api.nvim_win_get_cursor(0)[1] - 1
  vim.rpcnotify(channel, "fyler_admin", line)
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerShortcut", function()
  local line = vim.api.nvim_win_get_cursor(0)[1] - 1
  vim.rpcnotify(channel, "fyler_shortcut", line)
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerExtract", function()
  local line = vim.api.nvim_win_get_cursor(0)[1] - 1
  vim.rpcnotify(channel, "fyler_extract", line)
end, {})

vim.api.nvim_buf_create_user_command(buffer, "FylerCompress", function(opts)
  -- opts.fargs preserves a sole filesystem path containing spaces as one argument.
  local destination = opts.fargs[1]
  vim.rpcnotify(channel, "fyler_compress", opts.line1 - 1, opts.line2 - 1, destination)
end, { range = true, nargs = "?", complete = "file" })
vim.api.nvim_buf_create_user_command(buffer, "FylerWorkspace", function(opts)
  vim.rpcnotify(channel, "fyler_workspace", opts.args, opts.bang)
end, { nargs = "*", bang = true })
vim.api.nvim_buf_create_user_command(buffer, "FylerTab", function(opts)
  vim.rpcnotify(channel, "fyler_workspace", "tab " .. opts.args, false)
end, { nargs = "*" })
vim.api.nvim_buf_create_user_command(buffer, "FylerMoveWindow", function()
  vim.rpcnotify(channel, "fyler_move_tab_window")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerExplorer", function()
  vim.rpcnotify(channel, "fyler_explorer_status")
end, {})
vim.api.nvim_buf_create_user_command(buffer, "FylerPreview", function(opts)
  if opts.args == "focus" and not opts.bang then
    vim.rpcnotify(channel, "fyler_preview", "focus")
  elseif opts.args == "" then
    vim.rpcnotify(channel, "fyler_preview", opts.bang and "popup" or "side")
  else
    error("Use :FylerPreview, :FylerPreview focus, or :FylerPreview!")
  end
end, { bang = true, nargs = "?" })
vim.api.nvim_buf_create_user_command(buffer, "FylerRecycleBin", function(opts)
  vim.rpcnotify(channel, "fyler_recycle_bin", opts.args)
end, { nargs = "?" })


vim.o.wildcharm = 26
local command_aliases = { Filter = "FylerFilter", workspace = "FylerWorkspace", preview = "FylerPreview", b = "FylerBookmark", cd = "FylerCd", feedback = "FylerFeedback", RecycleBin = "FylerRecycleBin", recyclebin = "FylerRecycleBin", sort = "FylerSort", terminal = "FylerTerminal", back = "FylerBack", forward = "FylerForward", config = "FylerConfig", refresh = "FylerRefresh", reload = "FylerReload", q = "FylerQuit", max = "FylerMax", min = "FylerMin", admin = "FylerAdmin", shortcut = "FylerShortcut", extract = "FylerExtract", compress = "FylerCompress" }
-- nvim_paste経由ではcnoreabbrevが展開されないため、実行/補完直前に先頭語を正式コマンドへ書き換える。
local function rewrite_command_alias(executing)
  if vim.fn.getcmdtype() ~= ":" then return end
  local line = vim.fn.getcmdline()
  -- This is an application-owned acwrite listing, not a file to re-read.
  -- Use the same dirty/operation guards as the other Fyler refresh routes.
  -- Never reinterpret :edit! or :edit {path} as a normal refresh.
  local bare = vim.trim(line)
  if executing and (bare == "e" or bare == "edit") then
    vim.fn.setcmdline("FylerRefresh")
    return
  end
  local address, head, bang, rest = line:match("^('<,'>%s*)(%a+)(!?)(.*)$")
  if not address then
    address, head, bang, rest = line:match("^(%d+[,;]%d+%s*)(%a+)(!?)(.*)$")
  end
  if not address then
    head, bang, rest = line:match("^(%a+)(!?)(.*)$")
    address = ""
  end
  local target = head and command_aliases[head]
  if target and (rest == "" or rest:match("^%s")) then
    local pos = vim.fn.getcmdpos()
    vim.fn.setcmdline(address .. target .. bang .. rest, pos + #target - #head)
  end
end
vim.keymap.set("c", "<Tab>", function()
  rewrite_command_alias(false)
  return "<C-Z>"
end, { buffer = buffer, expr = true })
vim.keymap.set("c", "<CR>", function()
  rewrite_command_alias(true)
  return "<CR>"
end, { buffer = buffer, expr = true })

for _, lhs in ipairs({ "gf", "gF", "<C-]>" }) do
  vim.keymap.set({ "n", "x" }, lhs, function()
    vim.rpcnotify(channel, "fyler_action_blocked", lhs)
  end, { buffer = buffer, silent = true, nowait = true })
end

for _, event in ipairs(write_events) do
  local event_name = event
  vim.api.nvim_create_autocmd(event_name, {
    group = group,
    buffer = buffer,
    callback = function()
      if event_name == "BufWriteCmd" then
        vim.rpcnotify(channel, "fyler_commit_requested")
        return
      end

      vim.rpcnotify(channel, "fyler_write_blocked", event_name)
      error("fyler: unsupported write path: " .. event_name)
    end,
  })
end

local search_cmdline = false
vim.api.nvim_create_autocmd("CmdlineEnter", {
  group = group,
  callback = function()
    search_cmdline = vim.api.nvim_get_current_buf() == buffer
      and (vim.fn.getcmdtype() == "/" or vim.fn.getcmdtype() == "?")
    if search_cmdline then vim.v.errmsg = "" end
  end,
})
vim.api.nvim_create_autocmd("CmdlineLeave", {
  group = group,
  callback = function()
    if not search_cmdline then return end
    search_cmdline = false
    if vim.v.event.abort then return end
    vim.schedule(function()
      if vim.v.errmsg ~= "" then return end
      if vim.api.nvim_buf_is_valid(buffer) and vim.api.nvim_get_current_buf() == buffer then
        vim.rpcnotify(channel, "fyler_search_post", vim.api.nvim_win_get_cursor(0)[1] - 1)
      end
    end)
  end,
})

vim.api.nvim_create_autocmd({ "CursorMoved", "CursorMovedI" }, {
  group = group,
  buffer = buffer,
  callback = function()
    local pos = vim.api.nvim_win_get_cursor(0)
    local line = vim.api.nvim_buf_get_lines(buffer, pos[1] - 1, pos[1], false)[1] or ""
    local min_col = name_start_col(line)
    if pos[2] < min_col and #line > min_col then
      vim.api.nvim_win_set_cursor(0, { pos[1], min_col })
    end
  end,
})

vim.api.nvim_create_autocmd("BufEnter", {
  group = group,
  callback = function(args)
    if args.buf == buffer or not vim.api.nvim_buf_is_valid(buffer) then
      return
    end

    local unexpected = args.buf
    vim.schedule(function()
      if not vim.api.nvim_buf_is_valid(buffer) then
        return
      end
      if vim.api.nvim_get_current_buf() == unexpected then
        vim.api.nvim_set_current_buf(buffer)
      end
      if unexpected ~= buffer and vim.api.nvim_buf_is_valid(unexpected) then
        pcall(vim.api.nvim_buf_delete, unexpected, { force = true })
      end
      vim.rpcnotify(channel, "fyler_unexpected_buffer", unexpected)
    end)
  end,
})
"#,
        vec![
            Value::from(buffer_number),
            Value::from(channel_id),
            Value::Array(write_events),
            binding_values,
            keys_values,
            ctrl_w_trie,
        ],
    )
    .await
    .map_err(|error| anyhow::anyhow!("Failed to install safety guards: {error}"))
    .context("Failed to initialize Neovim guard")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_maps_to_the_existing_rpc_contract() {
        use EditorAction::*;
        let cases = [
            (Activate, "activate", None, &["n", "x"][..]),
            (NavigateParent, "navigate_parent", None, &["n"][..]),
            (NavigateInto, "navigate_into", None, &["n"][..]),
            (ToggleHidden, "toggle_hidden", None, &["n"][..]),
            (FoldClose, "fold", Some("close"), &["n"][..]),
            (FoldOpen, "fold", Some("open"), &["n"][..]),
            (FoldToggle, "fold", Some("toggle"), &["n"][..]),
            (FoldCloseRecursive, "fold", Some("close_rec"), &["n"][..]),
            (FoldOpenRecursive, "fold", Some("open_rec"), &["n"][..]),
            (FoldCloseAll, "fold", Some("close_all"), &["n"][..]),
            (FoldOpenAll, "fold", Some("open_all"), &["n"][..]),
            (FilePicker, "file_picker", None, &["n"][..]),
            (YankPath, "yank_path", None, &["n"][..]),
            (OpenWith, "open_with", None, &["n"][..]),
            (TransferMove, "transfer", Some("move"), &["n", "x"][..]),
            (TransferCopy, "transfer", Some("copy"), &["n", "x"][..]),
            (ClipboardCopy, "clipboard", Some("copy"), &["n", "x"][..]),
            (ClipboardCut, "clipboard", Some("cut"), &["n", "x"][..]),
            (ClipboardPaste, "clipboard", Some("paste"), &["n", "x"][..]),
            (ToggleDockFocus, "dock_focus", None, &["n"][..]),
            (ToggleAnchor, "anchor", None, &["n"][..]),
            (MoveTabWindow, "move_tab_window", None, &["n"][..]),
            (Help, "help", None, &["n"][..]),
            (Preview, "preview", Some("side"), &["n"][..]),
            (PreviewPopup, "preview", Some("popup"), &["n"][..]),
            (PreviewFocus, "preview", Some("focus"), &["n"][..]),
            (
                PaneSplitHorizontal,
                "pane",
                Some("split_horizontal"),
                &["n"][..],
            ),
            (
                PaneSplitVertical,
                "pane",
                Some("split_vertical"),
                &["n"][..],
            ),
            (PaneFocusLeft, "pane", Some("focus_left"), &["n"][..]),
            (PaneFocusDown, "pane", Some("focus_down"), &["n"][..]),
            (PaneFocusUp, "pane", Some("focus_up"), &["n"][..]),
            (PaneFocusRight, "pane", Some("focus_right"), &["n"][..]),
            (PaneFocusNext, "pane", Some("focus_next"), &["n"][..]),
            (
                PaneFocusPrevious,
                "pane",
                Some("focus_previous"),
                &["n"][..],
            ),
            (PaneClose, "pane", Some("close"), &["n"][..]),
            (TabNew, "pane", Some("tab_new"), &["n"][..]),
            (TabNext, "pane", Some("tab_next"), &["n"][..]),
            (TabPrevious, "pane", Some("tab_previous"), &["n"][..]),
            (TabMoveLeft, "pane", Some("tab_move_left"), &["n"][..]),
            (TabMoveRight, "pane", Some("tab_move_right"), &["n"][..]),
            (TabClose, "pane", Some("tab_close"), &["n"][..]),
            (HistoryBack, "history", Some("back"), &["n"][..]),
            (HistoryForward, "history", Some("forward"), &["n"][..]),
            (Refresh, "refresh", None, &["n"][..]),
            (Undo, "undo", None, &["n"][..]),
            (DirSize, "dir_size", None, &["n"][..]),
        ];
        for (action, kind, arg, modes) in cases {
            assert_eq!(
                binding_payload(action),
                BindingPayload { kind, arg, modes },
                "{}",
                action.config_name()
            );
        }
    }

    #[test]
    fn defaults_keep_only_normal_maps_until_ctrl_w_is_customized() {
        let bindings = fyler_core::keymap::default_bindings(fyler_core::keymap::default_leader());
        let (normal, _keys, trie) = binding_values(&bindings);
        assert_eq!(normal.as_array().unwrap().len(), 37);
        assert!(trie.as_map().unwrap().is_empty());
    }

    #[test]
    fn keys_target_bindings_carry_lhs_and_rhs_for_noremap_install() {
        let bindings = [KeyBinding {
            sequence: fyler_core::keymap::parse_key_sequence(";", None).unwrap(),
            target: fyler_core::keymap::BindingTarget::Keys(
                fyler_core::keymap::parse_key_sequence(":", None).unwrap(),
            ),
        }];
        let (normal, keys, trie) = binding_values(&bindings);
        assert!(normal.as_array().unwrap().is_empty());
        assert!(trie.as_map().unwrap().is_empty());
        let keys = keys.as_array().unwrap();
        assert_eq!(keys.len(), 1);
        let entry = keys[0].as_map().unwrap();
        let lookup = |name: &str| {
            entry
                .iter()
                .find(|(key, _)| key.as_str() == Some(name))
                .map(|(_, value)| value.as_str().unwrap())
        };
        assert_eq!(lookup("lhs"), Some(";"));
        assert_eq!(lookup("rhs"), Some(":"));
    }
}
