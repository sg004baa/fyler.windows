# Configuration

fyler reads user settings from `config.toml`. At startup, settings are loaded from that file if it
exists; missing files are not created automatically. Use `:config` to open the existing,
user-owned configuration file in your editor. If it does not exist, the command reports its path
and that it has not been created.

## Configuration file location

| Environment | Path |
|---|---|
| Any platform, when `XDG_CONFIG_HOME` is set | `$XDG_CONFIG_HOME/fyler/config.toml` |
| Windows | `%APPDATA%\fyler\config.toml` |
| Linux and other platforms | `~/.config/fyler/config.toml` |

If the file does not exist, fyler starts with the defaults. fyler only reads `config.toml`; it
does not create or rewrite it. Create the file yourself to customize settings.

For development and testing, `FYLER_CONFIG_DIR` overrides the configuration directory.
`FYLER_NVIM_EXE` selects the Neovim executable used by fyler.

When a value has the wrong type or is otherwise invalid, fyler falls back where possible and
ignores only the affected setting. Warnings are shown as in-app messages.

## State directory

The undo journal and the startup error log live in the state directory.

| Environment | Path |
|---|---|
| Any platform, when `XDG_STATE_HOME` is set | `$XDG_STATE_HOME/fyler/` |
| Windows | `%LOCALAPPDATA%\fyler\` |
| Linux and other platforms | `~/.local/state/fyler/` |

`FYLER_UNDO_DIR` overrides the undo journal directory for development and testing.

## Administrator permission prompt

On Windows, a permission failure during a save, pane transfer, paste, drop import,
ZIP extraction, or undo offers to open the affected directory in a separate
administrator fyler window. This includes copying symbolic links when Windows
requires the symbolic-link privilege. Missing files, occupied destinations, and
sharing violations do not trigger the prompt.

The native dialog defaults to **Cancel**. **OK** continues to Windows UAC.
Cancelling either dialog does not open an administrator window or retry an operation.
fyler reports UAC cancellation in the original window.

The failed operation is **not replayed automatically**. Other operations in the same
report may already have succeeded. Review that report before trying again.
The original window stays open. The elevation flow does not transfer or change its
editor state or unsaved edits. Normal operation reporting and reconciliation still apply.
The new window opens the directory from the failed request, even if you switch panes.

The elevated window runs fyler and its Neovim configuration with administrator
privileges. Use only trusted executables and configuration. Elevation does not
guarantee access to every file. A window that is already elevated does not offer
another elevation prompt. This behavior has no configuration setting.

## Complete example

```toml
# Show hidden files at startup
show_hidden = false

# Put directories first and sort by name in ascending order
sort = "dirs_first"
sort_key = "name"
sort_reverse = false
# Restore the last normally closed pane session on the next startup


# External terminal emulator used by :terminal
terminal = "auto"

# Show every operation in confirmation dialogs
confirm_detail = "full"

# Override the text font (icons always use the embedded font)
# TOML literal strings are convenient for Windows paths because backslashes need no escaping
font = 'C:\Windows\Fonts\meiryo.ttc'

# Leader must be a single vim-notation key. The default is a comma.
leader = ","

[bookmarks]
home = 'C:\Users\me'
projects = 'D:\projects'

[keymap.normal]
"<leader>f" = "file_picker"
"<leader>h" = "toggle_hidden"
"g/" = "none"
"gW" = "pane_focus_next"
";" = ":"
```

## Settings reference

| Setting | Type | Default | Values and behavior |
|---|---|---|---|
| `show_hidden` | boolean | `false` | Show hidden files at startup |
| `sort` | string | `"dirs_first"` | `"dirs_first"` or `"mixed"` |
| `sort_key` | string | `"name"` | `"name"`, `"date"`, `"size"`, or `"ext"` |
| `sort_reverse` | boolean | `false` | Reverse the selected sort key |
| `restore_session` | boolean | `false` | Restore pane layout, roots, cursor hints, folds, and per-pane display settings |
| `startup_workspace` | string | unset | Name saved with `:FylerWorkspace save NAME`, preferred to session restore |
| `external_open` | string | `"tab"` | Forwarded paths: `"tab"`, `"pane"` (one clean unpinned pane) or `"window"` (second window) |
| `terminal` | string | `"auto"` | `"auto"`, `"windows_terminal"`, `"powershell"`, or `"cmd"` |
| `confirm_detail` | string | `"full"` | `"full"` or `"summary"` |
| `font` | string | unset | Absolute path to a text font that overrides the built-in default; icons are unaffected |
| `leader` | string | `","` | One unmodified vim-notation key used to expand `<leader>` bindings |
| `[bookmarks]` | table | empty | Bookmark names mapped to absolute paths |
| `[keymap.normal]` | table | built-in keymap | Key sequences mapped to actions or other key sequences |
| `[statusline]` | table | see below | `left`/`right` arrays of status item names |

### Display and sorting

`show_hidden = true` shows dot-prefixed entries and entries with the Windows hidden attribute at
startup. The `toggle_hidden` action (`g.` by default) can also change this while fyler is running.

`sort` controls how directories and files are grouped:

- `dirs_first`: place all directories before files
- `mixed`: sort directories and files together

`sort_key` controls comparison within those groups:

- `name`: the same logical ordering as Windows Explorer. On Windows this calls the shell's
  `StrCmpLogicalW`, the very function Explorer sorts with; other platforms use a reproduction of
  it for development builds. The order is case-insensitive, compares numeric segments by value
  (`file2` before `file10`), and otherwise sorts symbols before digits, and digits before letters
  (`.ssh` → `3D Objects` → `AppData`; `~temp` before `alpha`). Like Explorer's word sort, `-` and
  `'` are ignored except as a final tiebreaker, so `ab` sorts before `a-b`.
- `date`: modification time
- `size`: file size
- `ext`: file extension

`sort_reverse = true` reverses the selected key. Directory grouping remains controlled separately
by `sort`. At runtime, use `:sort name|date|size|ext`; add `!` to the command for descending order.

When a pane's root is your Windows **Downloads** known folder, fyler matches Explorer and defaults
that pane to date order, newest first, instead of `sort_key`/`sort_reverse`. This applies only to
the Downloads folder. Once you run `:sort` in a pane, your explicit choice wins for the rest of the
session and the Downloads default is no longer applied there, even after navigating away and back.
On non-Windows platforms there is no Downloads known folder, so this default never applies.

### Statusline

The bottom statusline is built from two ordered clusters. `[statusline].left` fills from the left
and `[statusline].right` fills from the right, each listing item names in display order:

```toml
[statusline]
left = ["mode", "branch", "path"]
right = ["line", "column", "percent"]
```

Available items: `mode`, `branch` (only shown inside a Git repository), `path`, `line`, `column`,
`percent` (cursor position through the file), `size`, and `modified` (cursor entry size and
modified time). The defaults are the two arrays shown above. Unknown item names and non-array
values are ignored with a warning. Pending-change and health indicators (`[offline]`,
`[! N unreadable]`) always appear regardless of configuration.

### Session and window restoration

The default is one tab with one pane. Set `restore_session = true` to reopen the
last normally closed layout, or `startup_workspace = "Work"` to open a named
snapshot created with `:FylerWorkspace save Work`. A named snapshot takes
precedence. A missing or damaged snapshot warns and opens one pane instead of
restoring an unrelated session. Normal shutdown never updates a named snapshot.

Explicit command-line locations take precedence over both settings. These
one-off launches do not replace the last session. Window geometry can still
be restored independently. Otherwise, normal shutdown records display state
in `session.toml` beside `config.toml`: tab and split layouts, roots, active
pane, root-relative cursor and fold hints, display settings, and geometry.
Dirty buffer text, jobs, clipboard, Neovim state and Undo are not in the layout.

An unavailable restored location stays at its original path in read-only mode.
Check the destination before using `:refresh` to reopen it, or choose another
location with `:cd`. Neither an ancestor nor a replacement drive is opened
automatically in response to a missing startup path.

Session writes use a same-directory temporary file, flush it, and atomically rename it only during
normal shutdown. A truncated temporary write therefore does not replace the previous session.
Window geometry follows the same normal-shutdown atomic session contract. Before a persisted
window exists, fyler opens centered at 70% of the current display's width and height.


### External terminal

`terminal` selects the external terminal emulator opened by `:terminal`. The command uses the
selected directory as its working directory. Supported values are `"auto"` (the default),
`"windows_terminal"`, `"powershell"`, and `"cmd"`. On Windows, `"auto"` tries Windows Terminal,
PowerShell, and cmd in that order. Non-Windows builds use `x-terminal-emulator` for development.

### Context menu

Right-clicking a tree row opens a context menu; each item is also available as a command so it
can be bound to a key or typed directly. Disabled items show why in a tooltip (offline pane,
stopped engine, wrong entry kind, and so on).

| Command | Menu item | Description |
|---|---|---|
| `<CR>` / double-click | Open / Enter directory | Open the entry with the OS default application, or expand/collapse a directory |
| | Open with... | Choose a Shell-registered application to open the entry with |
| `:admin` | Open as administrator | Open a file with an elevated (UAC) process. Files only; the OS handles the UAC prompt, so there is no confirmation dialog |
| `<C-c>` | Copy | Copy the selected entries to the Windows clipboard |
| `<C-x>` | Cut | Cut the selected entries to the Windows clipboard |
| `<C-v>` | Paste | Paste the clipboard contents at the cursor, with a confirmation dialog before any file is touched |
| | Rename | Start editing the entry's name in the buffer (no filesystem change until `:w`) |
| | Mark for deletion | Remove the buffer line (no filesystem change until `:w`) |
| `:extract` | Extract here | Extract a `.zip` archive into a sibling directory named after the archive, after a confirmation dialog showing the entry count and approximate size. `.zip` files only |
| `:shortcut` | Create shortcut | Create a `.lnk` shortcut next to the entry, after a confirmation dialog. Filesystem writes happen only after approval |
| | Copy path | Copy the entry's absolute path to the OS clipboard |
| `:terminal` | Open terminal here | Open an external terminal (see below) |
| `:reload` | Reload configuration | Reload runtime settings from `config.toml` across panes |
| `:refresh` | Re-scan the pane's root from disk | |


### Help, search, and window commands

The help view supports `j`/`k` scrolling and `/` search. It opens centered at 30% of the window width and 70% of its height; filtering does not shrink the modal.
Search with `/` and press `n` to move to the next match; search results center the cursor.

| Command | Description |
|---|---|
| `:q` | Close fyler |
| `:max` | Maximize the window |
| `:min` | Minimize the window |

On Windows, the toolbar stays integrated into the titlebar. Fyler paints the minimize, maximize/restore, and close glyphs over an opaque 34-logical-point caption strip (extended only when native caption geometry requires more height); the strip is flush with the client right edge, and Windows retains nonclient click processing. The visual hover fill spans the toolbar, but click activation retains the OS-native caption area.
The full-height hover fill is neutral gray for minimize and maximize/restore, and standard Windows red for close; glyphs are white. Drag a window edge or corner to resize it, or the blank toolbar area to move it. Modal dimming leaves the caption strip undimmed.
Navigation controls use two-thirds of one native caption-cell width, with a one-point gap and an opaque neutral-gray hover highlight.
Non-Windows development builds use the platform's standard window decorations and reduce navigation width to two-thirds of the fallback cell width.

### Confirmation dialogs

`confirm_detail` controls how save-operation plans appear before they are applied:

- `full`: show every operation
- `summary`: summarize plans containing more than five operations by operation type; plans of five
  operations or fewer still show each operation

This setting applies to save confirmations only. Transfer confirmations use their own display and
are not summarized by `confirm_detail`.


### Fonts and icons

The GPUI editor and status line use the bundled **Moralerspace Argon HW**
(SIL OFL 1.1). `font` overrides the text face; use a local fixed-pitch font
with Japanese coverage for alignment with the Neovim grid. For example:

```toml
font = 'C:\Windows\Fonts\consola.ttf'
```

A missing or invalid file falls back to the bundled face with a notice.
The grid is measured from the chosen font. Windows font fallback supplies
missing glyphs. Fonts are loaded into the application only, never installed.
Use `:reload` to switch the configured path. The two windows share a cache of
four custom font paths (32 MiB per file); restart to replace an already loaded
font in place or free registered faces.

### Bookmarks

Define bookmark names and absolute paths under `[bookmarks]`. fyler preserves their definition
order when displaying the bookmark list.

```toml
[bookmarks]
home = 'C:\Users\me'
work = 'D:\work'
downloads = 'C:\Users\me\Downloads'
```

Use `:b` to list bookmarks and `:b home` to open one. A unique name prefix also works. Relative
paths and non-string values are ignored with a warning.

fyler stores up to ten recently used roots in `recent.toml` in the same configuration directory
and includes them in the `:b` candidates. fyler manages this file, so it normally should not be
edited manually.

## Keymap

Keymaps use Vim-style notation (`gd`, `<leader>f`, `<C-r>`). The notation looks like Neovim's own
key notation, but fyler implements it independently of the embedded Neovim editor — it is not an
alias for Neovim's mapping syntax. `[keymap.normal]` is currently the only supported section.
Unsupported sections such as `[keymap.visual]` are ignored with a warning.

Each entry under `[keymap.normal]` maps a key sequence (the table key) to a value that is resolved
in this order:

1. `"none"` (case-insensitive) — removes the binding for that key sequence.
2. An action name (see [Available actions](#available-actions)) — binds the sequence to that
   action.
3. Anything else — parsed as a vim-notation key sequence and fed as literal keystrokes when the
   binding fires, without going through remapping (like `:noremap` / `vim.keymap.set` without
   `remap = true`). This lets you bind arbitrary keys to other keys, not just to built-in actions.
   An entry that fails both interpretations produces a warning and is ignored.

```toml
leader = ","

[keymap.normal]
"<leader>f" = "file_picker" # Expands to ,f
"gd" = "help"               # Reassign an existing sequence
"g." = "none"                # Remove an existing binding
";" = ":"                    # Feed ":" whenever ";" is pressed — bind to any key, not just an action
```

`activate`, `transfer_move`, `transfer_copy`, `clipboard_copy`, `clipboard_cut`, and
`clipboard_paste` are mapped in both Normal and Visual modes. All other actions, and every
key-to-key binding from rule 3 above, are mapped in Normal mode only.

`clipboard_paste` is bound to `<C-v>` by default, which shadows Neovim's built-in Visual Block
mode (`Ctrl-V` in Normal mode). If you rely on Visual Block selection, rebind or remove
`clipboard_paste`:

```toml
[keymap.normal]
"<C-v>" = "none"           # Restore native Visual Block mode
```

### Key notation

Strokes are concatenated directly, with no separator: `gd` is the two strokes `g` then `d`. Raw
whitespace inside a key sequence is rejected; write `<Space>` instead. Angle brackets denote a
special key, a modified key, or `<leader>`:

```toml
[keymap.normal]
"gd" = "navigate_into"
"gV" = "pane_split_vertical"
"<C-A-F5>" = "file_picker"
"<leader>f" = "file_picker"
```

Modifier and named-key names inside `<...>` are case-insensitive. Bare printable characters
(outside `<...>`) are case-sensitive.

- Modifiers: `<C-x>` (Ctrl), `<A-x>` (Alt; `<M-x>` is accepted as a synonym), `<S-x>` (Shift,
  named keys only — see below). Combine them in a single stroke, e.g. `<C-S-F5>`.
- Named keys: `<CR>` (or `<Enter>`), `<Esc>`, `<BS>`, `<Tab>`, `<Space>`, `<Del>`
- Navigation keys: `<Up>`, `<Down>`, `<Left>`, `<Right>`, `<Home>`, `<End>`, `<PageUp>`,
  `<PageDown>`
- Function keys: `<F1>` through `<F12>`
- Leader reference: `<leader>`
- Escaped `<`: `<lt>`
- Any other single printable character, such as `g`, `?`, or `V`, written bare (no brackets)

Rules and limitations:

- `V` is an uppercase character and is distinct from `v`.
- Modified ASCII letters are normalized to lowercase, so `<C-w>` and `<c-w>` are equivalent.
- Do not apply `<S-...>` to a printable character. Write `V`, not `<S-v>`.
- `leader` itself must be one unmodified vim-notation key (or the special-case literal single
  space `" "`, matching the vimrc convention of `let mapleader = " "`).
- An invalid `leader` falls back to `,` when expanding `<leader>` bindings.
- In the GPUI listing, Ctrl+W closes the entire current tab and is reserved along with Ctrl+Tab
  and Ctrl+Shift+Tab. Move GPUI remaps starting with `<C-w>` to another prefix, such as `gW`.
- In other hosts that still forward Ctrl+W to Neovim, explicit `<C-w>`-prefixed action remaps
  remain supported. A bare `<C-w>` remap, overlapping prefixes, and key-to-key mappings starting
  with `<C-w>` are not supported.
- Invalid keys, unknown actions or key sequences, duplicates, and `none` entries with no binding
  to remove produce warnings.
- Use `:reload` to reload runtime settings from the configuration file across panes; restart fyler
  to apply startup-only settings such as `restore_session`.

### Available actions

| Action | Description | Default key |
|---|---|---|
| `activate` | Toggle a directory or open a file | `<CR>` |
| `navigate_parent` | Go to the parent directory | `<BS>` |
| `navigate_into` | Enter the selected directory | `gd` |
| `toggle_hidden` | Toggle hidden files | `g.` |
| `fold_close` | Collapse a directory | `zc` |
| `fold_open` | Expand a directory | `zo` |
| `fold_toggle` | Toggle a directory fold | `za` |
| `fold_close_recursive` | Recursively collapse descendants | `zC` |
| `fold_open_recursive` | Recursively expand descendants | `zO` |
| `fold_close_all` | Collapse all directories | `zM` |
| `fold_open_all` | Expand all directories | `zR` |
| `file_picker` | Find a file | `g/` |
| `yank_path` | Copy the selected path | `gy` |
| `open_with` | Choose an application and open the entry | `go` |
| `transfer_move` | Move entries to another pane | `gm` |
| `transfer_copy` | Copy entries to another pane | `gc` |
| `dir_size` | Compute the size of the directory under the cursor | `gs` |
| `clipboard_copy` | Copy selected entries to the Windows clipboard | `<C-c>` |
| `clipboard_cut` | Cut selected entries to the Windows clipboard | `<C-x>` |
| `clipboard_paste` | Paste files from the Windows clipboard | `<C-v>` |
| `toggle_dock_focus` | Open the GPUI location picker | `<leader>e` |
| `toggle_anchor` | Toggle the Anchor sidebar and focus it when opened | `<leader>a` |
| `help` | Show help | `?` |
| `preview` | Toggle the side panel without moving focus | `<A-p>` |
| `preview_popup` | Open a focused popup | `<Space>`, `<leader>p` |
| `preview_focus` | Open and focus the side panel | `<leader>P` |
| `move_tab_window` | Move the current tab to the other window | `<leader>w` |
| `tab_new` | New tab at the current directory | `<C-t>` |
| `tab_next` | Select the next tab | `gt`, Ctrl+Tab (GPUI) |
| `tab_previous` | Select the previous tab | `gT`, Ctrl+Shift+Tab (GPUI) |
| `tab_move_left` | Move the tab left | `<leader>H` |
| `tab_move_right` | Move the tab right | `<leader>L` |
| `tab_close` | Close the current tab | `<leader>q`, Ctrl+W (GPUI) |
| `pane_split_horizontal` | Split the pane horizontally | `:FylerPaneSplit` |
| `pane_split_vertical` | Split the pane vertically | `:FylerPaneVSplit` |
| `pane_focus_left` | Focus the pane to the left | `:FylerPaneLeft` |
| `pane_focus_down` | Focus the pane below | `:FylerPaneDown` |
| `pane_focus_up` | Focus the pane above | `:FylerPaneUp` |
| `pane_focus_right` | Focus the pane to the right | `:FylerPaneRight` |
| `pane_focus_next` | Focus the next pane | `:FylerPaneNext` |
| `pane_focus_previous` | Focus the previous pane | `:FylerPanePrevious` |
| `pane_close` | Close the current pane | `:FylerPaneClose` |
| `history_back` | Go back in navigation history | `<C-p>` |
| `history_forward` | Go forward in navigation history | `<C-n>` |
| `refresh` | Re-scan the current root from disk | `<C-r>` |

In Normal mode, bare Space opens the popup without a leader-key delay with the default comma
leader. If you explicitly use Space as your leader or prefix for a longer mapping, Neovim waits
for its usual mapping timeout before running the bare-Space fallback. This does not change
Insert or command-line Space.

`none` is not an action. It is a special value that removes the binding for the specified key
sequence.

The help dialog opened with `?` is generated from the resolved built-in and user bindings. It
omits actions with no remaining bindings, reflects added or reassigned keys, and lists each
key-to-key binding (rule 3 above) as its own entry, described as "Feed keys: ...".

Operations retain the cursor position of the affected pane.

In the GPUI location picker, type to narrow locations and use `<C-j>` / `<C-k>` or
the arrow keys to move. `<CR>` changes the active root and `<Esc>` dismisses the picker.
In the file picker, `workspace:` expands the search to other open, clean and available
roots. Use `path:` to include relative paths. Uncommitted IME text is not a query.
After selecting a result, use Ctrl+P / Ctrl+N in that pane's picker to recall
older/newer queries. The current draft comes back after the newest entry.
Only query text is kept for the life of that pane in the window (up to 20
entries); results are searched again, never restored from history or saved to disk.

The top-level setting `picker_scope = "root"` searches recursively below the
active root. Alternatives are `"direct"` and `"workspace"`: these prefill
`in:. ` and `workspace: ` respectively. The prefix is visible and editable.
Use `:reload` and reopen the picker to apply changes.

- `in:.` limits matches to immediate children. `in:"日本語 folder" ext:txt`
  selects direct children of a folder whose name contains a space.
- `under:src glob:*.rs` searches a subtree. Spell the relative directory as
  displayed; either path separator works. This never opens a new root.
  Absolute paths, parent traversal and multiple directory scopes are rejected.
- `workspace: in:. kind:file exact:notes.txt` applies the restriction to each
  participating root. Put `workspace:` first and use at most one explicit
  pattern (`exact:`, `glob:`, `contains:` or `re:`) last. Otherwise the
  picker matches fuzzy terms. This is not an index of all drives.

The picker and `:Filter` share metadata predicates. For example,
`kind:file ext:rs,toml size:<1MB modified:<7d readonly:false` uses AND
between fields, OR within each field. `age:` is an alias for `modified:`.
`created:`, `modified:` and `accessed:` are elapsed times in seconds, minutes,
hours or days (`s`, `m`, `h`, `d`); last-access updates can be delayed or
disabled by the filesystem. `cloud:`, `hidden:`, `readonly:` and `system:`
take `true` or `false`. Unknown attributes do not match even a negative
predicate. Hidden items still require showing hidden files first. The picker
checks live metadata before publishing and selecting; `:Filter` works on
scanned rows, not on unread subtrees.

In a popup preview, `j` / `k` move the listing cursor to the next / previous file
without closing the popup. Directories are skipped and the list does not wrap.
Arrow keys still pan or scroll the preview, and `n` / `p` still turn PDF pages.

The side preview keeps the editor active until you click the panel or issue
`:FylerPreview focus`. Use `<Esc>` to return to the list.

### Navigation history and manual refresh

Root changes (`^`, `gd`, `:cd`, bookmarks, recent roots, and drive selection) are tracked in a
per-pane back/forward history, capped at 100 entries per direction. `:back` (`<C-p>` by default)
and `:forward` (`<C-n>`) step through it; both are rejected while editing, offline, or during
another operation, and an entry pointing at a since-removed root is discarded with a message
instead of being retried. `:refresh` (`<C-r>`) re-scans the current root from disk without writing
anything; it is also rejected while editing or busy, except on an offline pane, where it retries
the connection immediately instead of waiting for the periodic retry. `:reload` reloads runtime
settings from `config.toml` across panes and refreshes those panes; unlike `:refresh`, it reloads
settings as well as rescanning.

`<C-r>` normally performs Neovim's built-in redo, and `<C-p>` / `<C-n>` normally move the
cursor up/down like `k` / `j`. Fyler's default keymap shadows all three inside fyler buffers;
rebind or remove `history_back` / `history_forward` / `refresh` (assign `"none"`) if you need the
native behavior back.

When the current root was entered by following a symlink to a directory (via `activate` on
`<CR>` or `navigate_into`/`gd`), `navigate_parent` (`<BS>` by default) steps back to the
previous location instead of moving to the filesystem parent of the link target — effectively
behaving like `history_back` for that one root. Any other root change (`navigate_into`, `:cd`,
a drive switch, etc.) clears this and restores the normal parent-directory behavior. Entering or
leaving that root via `history_back` / `history_forward` (`<C-p>` / `<C-n>`) preserves it.

`u` splits on buffer state: while the buffer has unsaved text edits (`'modified'` is set), `u`
performs Neovim's built-in text undo, so in-progress typos can still be reverted. Once the buffer
is clean, `u` instead requests fyler's file-operation undo (the `:FylerUndo` behavior), which
prompts a confirmation dialog before restoring from the Recycle Bin or a backup. `<C-r>` is
unaffected and stays bound to `refresh` as described above; a text redo remains available via the
`:redo` ex command. `u` is the only key remapped here, so `:undo`/`:redo` always work directly.

Use `:FylerSaveAndClose` to review and save the edited panes before closing the window. If you
cancel a plan or a save fails, the window stays open and the unapplied edits remain available.
The close dialog also lets you discard the edits or return to the window. Saving is unavailable
while an edited folder is offline.

While editing, fyler periodically checkpoints the file-list buffer in the local state directory.
After a crash, open the same folder and run `:FylerRecover`. Fyler verifies the folder and its visible
entries before restoring the editable list. Review the restored edits and use `:w` to approve and
save them. The checkpoint contains file names and editor text.
