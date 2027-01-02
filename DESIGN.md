# FYLER design system

The source of truth for the native GPUI workspace (Windows MSVC).
This is **Quiet Modern**, informed by Fluent 2, not a Fluent skin. FYLER is a
keyboard-first file manager for people who use Vim, not a browser application.
The file listing, accurate editing and fast navigation are the product.

## 1. Foundation

We adopt Microsoft's [Fluent 2 layout](https://fluent2.microsoft.design/layout),
[design tokens](https://fluent2.microsoft.design/design-tokens),
[typography](https://fluent2.microsoft.design/typography) and
[color](https://fluent2.microsoft.design/color) principles: shared spacing,
semantic roles, contrast, clear alignment, and resize-aware composition.
The neutral charcoal design is the visual baseline, not Microsoft's brand colors.

We considered the other systems' layout foundations: [Apple HIG](https://developer.apple.com/design/human-interface-guidelines/layout)
has useful hierarchy and disclosure guidance but Apple-specific platform materials
are not a Windows desktop baseline; [Material 3](https://m3.material.io/foundations/layout/canonical-examples/overview)
focuses on adaptive app layouts, not the Vim grid; [Carbon](https://www.carbondesignsystem.com/building-blocks/foundations/spacing/overview)
supports information-dense UI; [Atlassian](https://atlassian.design/foundations/spacing/)
offers systematic spacing; [Ant Design](https://ant.design/docs/spec/layout/)
targets responsive enterprise screens. Do not combine their spacing scales,
component defaults or brand aesthetics. Fluent's Windows heritage and compact
spacing fit FYLER; use the other references for research, not additional tokens.

## 2. Visual identity and hierarchy

- **Content first.** File names and their tree relationships are primary. Date,
  type, size, relative line numbers and Git status are secondary but readable.
  The path is in each pane, not a detached app-level navigation bar.
- A neutral charcoal listing and breadcrumb with slightly lighter titlebar,
  Anchor, footer and popup surfaces.
  The selected tab uses a thin muted gray-blue underline; the cursor
  has a subtle row tint and rail. Explicit marks use warm amber independently
  of cursor, Vim Visual/search, Git states and IME.
- Keep native Windows Shell file/closed-folder icons and native caption glyphs.
  Expanded directories use an original filled open-folder glyph, with a slanted
  flap, because Windows 11 can return byte-identical open and closed stock icons.
  Its asynchronous fallback also has a distinct open outline based on canonical
  fold state. Anchor uses original FYLER monochrome navigation outlines with
  palette-derived color; render the nine destinations directly without Shell
  requests. Keep the custom expanded-folder glyph in the native folder color family;
  do not retint native file icons or swap them for a generic icon library.
- No gratuitous cards, gradient, badges, ornamental pills, large headings,
  shadows, extra descriptions, repeated toolbars or permanently visible hints.
  Keep explicit error, unavailable, progress, incomplete-result and destructive
  review information when required for safe decisions.
- Keep the current native dark/default palette and Neovim custom color
  compatibility. Text uses semantic role colors, not decorative status colors.
  The static modal palette is independent of the editor theme; do not claim
  OS high-contrast support until it is implemented and verified.

## 3. Tokens and measured layout

Canonical implementation:
- `crates/fyler-app/src/design_tokens.rs`: fixed geometry, typography, radius,
  semantic overlay/control/status colors and spacing.
- `crates/fyler-app/src/workspace_palette.rs`: workspace palette, actual grid
  theme adaptation, independent cursor/mark signals, contrast and column roles.
- `listing_viewport.rs`, `titlebar_layout.rs`, `grid_font.rs`: measured geometry
  and editor/caption constraints. These consume tokens; do not duplicate sizes.
- `workspace_window/components.rs` and `components/workspace.rs`: shared visual
  components. GPUI's numbered spacing helpers (`gap_1`, `px_2`, `py_3`, etc.)
  are the existing 4-logical-pixel spacing ramp at default rem size. Prefer
  these helpers or named pixel roles; do not add a competing spacing system.

Logical px, scaled by GPUI/Windows for DPI, never literal physical screen pixels.
Use 4px base spacing, dense 2px accents, then 8/12/16/20/24px gaps and insets.
When a layout measurement is coupled to a hitbox, text metrics or system chrome,
keep it in its named geometry role. Preserve the intentionally off-ramp values
(e.g. 34px titlebar, 46px native controls, 26px breadcrumb, 22px grid text,
5px row radius and 1.5px insert caret) until a specific change and measurement
justify a different value.

| Role | Current value |
| --- | --- |
| Tab starting inset / underline | 8 / 2px |
| Titlebar / native caption control width | 34 / 46px |
| Breadcrumb / file row / grid text box | 26 / 28 / 22px |
| Listing footer (all modes) | 32px (22px command surface, 4px vertical insets, 1px divider) |
| Grid font and popup body font | 15 / 14px |
| Chrome body / compact labels / metadata | 14 / 13 / 12px |
| Modal heading / review label | 15 / 13px |
| Modal body horizontal inset / footer top and bottom | 16 / 8 and 16px |
| Selectable popup / Anchor row minimum | 28px |
| Finder name and location columns | half available width each (when location exists) |
| Mark slot in Index and Bin / Anchor top inset | 16 / 8px |
| Control & popup radius / dialog radius / row radius | 8 / 16 / 5px |
| Native file icon / Anchor glyph | 22 / 16px |
| Original location and folder fallback stroke | 1.4px |
| File icon slot / minimum number gutter | 36 / 40px |
| Listing metadata full date / kind / size widths | 136 / 88 / 88px |
| Compact metadata date / kind / size widths | 88 / 56 / 80px |
| Listing metadata text / cell inset (full / compact) | 13 / 8 / 4px |
| Tree indent | 20px (`fyler_gui::tree_view::INDENT_UNIT_PX`) |
| Modal max width | 680px general & Help, 720px Index, 940px Bin |

In the file listing, right-align relative numbers in the editor face; center
Git symbols in their reserved slot. Use tabular monospace digits for dates
and right-aligned sizes, with a compact Segoe UI kind column. Keep the entire
row on one aligned selection surface (2px vertical inset where text fits),
with no separate metadata background, and clip the name area before reserved
columns (including during pane resize).
Git letters adapt their semantic color to the row background; no new labels
or chrome. The editor text, native icon size and row height stay unchanged.

Use Segoe UI for chrome where already specified, the configured/bundled
monospace editor face for actual grid and command-line text, Consolas for read-only
text previews and as the grid fallback, and the native caption glyph font
for system buttons. Weights: regular for body, semibold for current breadcrumb
and focused row number, not blanket bold. Keep native/default text inheritance
where a shared control intentionally inherits its caller's style.

Background roles (default dark) include workspace and breadcrumb #1b1b1b, title,
Anchor, footer and panel #202020, foreground #ececec, muted #bcbcbc, selection #333333.
Focus #a8b5b7 and mark #e8b17b
are semantic, not interchangeable. Default workspace and modal roles share
the same palette; light/custom editor colors retain their contrast-adaptive
behavior. Read code for exact role values; do not copy hex literals into views. Text contrast is at least 4.5:1 on the normal
backgrounds; meaningful focus/mark signals target at least 3:1 relative to
their surroundings. Maintain independent non-color cues (underline, cursor,
mark, text/error wording). Test contrast through palette tests; contrast alone
does not establish visual or accessibility acceptance.

Use the closest existing token according to its role. Add a new named token
only when an existing role cannot meet the requested requirement. Update
the contract and test impact, rather than sprinkling raw values or changing
unrelated roles to fit one screen. Do not create one-off generic exceptions.
Measured cell widths, relative proportions, PDF/image fit, scroll deltas,
timing, and native window hit testing are geometry/behavior rather than
arbitrary visual tokens. Preserve them when restyling.

## 4. Responsive desktop composition

Responsive means **resizable Windows windows and panes**, not mobile breakpoints.
The grid adapts continuously to available pane width; never apply a 12- or
24-column web grid. Keep native caption controls and a draggable region.
The default window is 1120 x 760 logical px and the floor is 260 x 96;
use the same minimum in both native windows. Keep the current one-pane layout
when splitting: each pane owns its row-aligned breadcrumb, listing and cursor;
a thin shared divider replaces an extra thick pane border. The compact 26px
breadcrumb lets a default-height pane fit one more visible file than the former
42px path, without altering the 28px row or command/footer height. No empty row
above the command line when content fits. The final partial row may render only
when the complete text and caret fit. Split any smaller leftover strip evenly
between the space above the breadcrumb and below the grid. Short directories
stay top-aligned; empty file slots are not padding.

Each pane measures available width, actual grid cell advance, number/icon/Git
gutters and the trailing inset before reserving detail columns:

- Prefer full date/time, kind and size when at least 24 editor cells remain.
- Otherwise use compact calendar date, kind and size if at least the grid
  minimum of 12 editor cells remains. Default two-pane and Anchor-open
  two-pane layouts should show **all three columns**.
- Only extremely narrow panes that cannot fit the compact layout alongside
  the minimum editable name grid omit metadata.
- Dirty or offline listings suppress unattested details. Do not expose
  stale metadata to fill space.

Anchor toggles, uses about 20% of the window and is capped at 35%; opening it
focuses it and Enter navigates while retaining that focus. Leave an 8px top
inset, use 28px rows, and present a pending folder scan quietly in the existing
footer, without a scrim or loading dialog. Retain loader ownership, error
reporting and cancellation; never let editing apply to a retiring root.
Keep icon slot/indent and focus behavior. The tab strip scrolls/truncates within the budget after
reserving caption controls and drag space. Single-tab naming stays visible.
Do not hide the active directory just because a pane is narrow.

Dialogs/popups stay within the usable window below the caption, with consistent
16px body insets and the existing 16px dialog / 8px popup radius. Long content
scrolls instead of clipping top/bottom or changing the native window.
Preview images preserve aspect ratio within the available area at base zoom;
zoomed content can scroll. Do not add side preview or named Workspace back.

## 5. Common components and interaction

- **Dialogs:** reusable panel/header/body/footer/button/row/scrim constructors.
  Same geometry/spacing, one primary action. Use concise sentence case. Body
  text uses Segoe UI 14px, secondary path/column labels 13px. Colored backdrop
  for ordinary modals, keep the existing transparent save-review and browsing
  preview exceptions; never replace the main window with a solid scrim. No ornamental
  operation badges or redundant close hints. Preserve review targets, warnings,
  apply/cancel, disabled state and ownership/focus gates.
- **Search:** Keep the shared concise headings “Find file”, “Filename index” and “Help”. Search prompts use the shared `> ` prompt and monospace styling. Real Neovim search and command modes, IME, and invocation keys are unchanged. Find File and Filename index show a blinking insertion bar. Left and Right move it through the query. Ctrl+V inserts text at the bar.
  Use a 28px minimum selectable row, a 5px rounded selection with a 2px vertical inset and a focus rail. Show the name first and the secondary location in its own column. Keep a fixed mark slot only where marking exists.
  Find File and Filename index have different result lifecycles. Find File ranks catalog snapshots and rechecks access and identity when you act on a result. Its visible results can update with catalog changes. Filename index searches full paths across indexed locations with fuzzy matching. Treat each displayed result page as a fixed search session. Filesystem changes do not add, remove, invalidate, rerank or move rows, and do not change the cursor or scroll position. A query change or explicit F5 refresh starts a new search session.
  Show incomplete index coverage while the initial build is in progress. Do not imply that zero matches means the whole scope was searched when coverage is incomplete. An explicitly requested unbuilt scope can be searched directly. Keep unavailable and actual search error states explicit.
  Filename index is a navigation feature. Enter opens the selected item's parent directory and selects the item in the ordinary file listing. If the item no longer exists, open its parent when possible. Do not expose file open, edit, delete, move, preview, or other direct file actions from Filename index. Ordinary file management owns those actions after navigation.
  `g/` remains the local file picker. It searches the active pane's catalog, and its `in:` and `under:` scopes are relative to that catalog's root. For example, `g/ in:src main` searches under `src` in the active root; `g/ under:src main` searches recursively. Filename index searches across indexed locations and does not change `g/` or `:Filter`.
  `Ctrl+L` explicitly registers a location. Registration removes default pruning at that root, while nested default exclusions still apply. It does not override hard user exclusions. `Ctrl+U` unregisters the location. Keep `g/` independent of the PC Filename index. Help describes the current keys and navigation behavior.
  Both Find File and Filename index show plain result text without styling matched characters. Preserve the name-first columns, muted secondary location, selection surface and focus rail. Do not add persistent key hints. Treat dots as ordinary characters.
- **Preview:** Space opens read-only popup, j/k traverses files and directories
  and Esc returns to the viewed entry; keep text syntax colors and image sizing.
  Directory/ZIP listings contain only direct names (folders indicated by a
  slash); no extraction, recursive reads or filename-driven execution.
  Unknown extensions can display strict Unicode text, not ambiguous binary data. No superfluous
  title/line numbers, except required PDF/status information. Do not relax
  access, lease or file identity checks to make rendering easier. Start reads
  immediately; show a muted wait message only when the worker actually takes
  longer than a brief interval. For a rooted popup, re-read and authorize
  bounded bytes before renewing an identical cryptographic rendering stamp;
  do not re-decode unchanged media or revive an expired texture. Development
  builds also optimize the specific image/thumbnail/hash dependencies so
  ordinary cargo run does not stall a valid preview on unoptimized decoder CPU. Keep one
  unbound warm single-request preview host so launching the full executable
  does not usually sit on the UI's latency path; never reuse a host after
  decoder execution.
- **Menu:** compact standard right-click items remain, native extras under
  Show more options; one complete, position-bounded menu without flicker.
  Preserve native ordinals and contextual actions (background Paste and
  selected-range Delete are not interchangeable with key bindings).
- **Editor:** Vim is the source of truth. Dirty `u` edits the buffer; clean
  `u` stages an appropriate inverse without disk change. `:w` uses ordinary
  save confirmation, with safe explicit recovery for unrepresentable Undo.
  No successful/running modal spam. Do not alter file-operation state,
  confirmation safety, revalidation, modal ownership, shell worker isolation,
  or key mappings as part of visual cleanup.

## 6. Verification before delivery

1. Read this document and the affected components. Inspect the diff against
   the latest branch; do not overwrite a newer user change.
2. Run from the repository root:
   - `python3 scripts/check-design-tokens.py` (CI also runs this)
   - `cargo fmt --all --check`
   - Relevant tests; for broad UI/token changes use
     `cargo test --locked --workspace --features fyler-app/sqlite-index-prototype`
     on Linux and `cargo check --locked --target x86_64-pc-windows-msvc -p fyler-app --all-targets`
     in a compatible MSVC toolchain.
3. If a safe Windows runtime is available, use the actual native build with
   matching Neovim/companions and disposable fixture files. Save screenshots
   of the affected states, inspect them, and fix in-scope problems. Test
   1120x760 and narrow/wide panes around measured full/compact thresholds, split
   and expanded folders, Anchor on/off, light/custom editor theme if touched,
   100% and 150% DPI where available. Do not resize the user's everyday
   windows or use real files for destructive testing.
4. Visual checklist: aligned text baselines, icon and grid alignment (including
   indentation), consistent margins/radii, hierarchy, first-tab inset,
   underline/mark/cursor independence, native icons, command/footer alignment,
   no clipping/overlap at smallest supported window, modal placement/scrim,
   selected/disabled/error states, search prompt and IME. For changed flows,
   exercise user-facing keys and clicks as well as appearances. In a file
   operation test, verify actual fixture content and cancel behavior.
5. `scripts/verify-104-windows.ps1` is the existing Windows acceptance harness.
   For staged Undo also run
   `cargo test --locked --target x86_64-pc-windows-msvc -p fyler-app --bin fyler real_neovim_clean_u_stages_deleted_file_and_write_restores_original_bytes -- --ignored`.
   In the real app verify that `u` brings the row back while the file stays
   absent, cancelling `:w` preserves this, and approval restores original bytes.
   Inspect all nine original Anchor glyphs (focus, light/dark and DPI), and
   verify the original open and native closed folder images in the real listing,
   including expanded empty folders; static shape tests do not establish visual acceptance.
6. If a Windows runtime or DPI/IME hardware is unavailable, record which
   checks were not run. Never present a screenshot of a mock or successful
   Linux/cross check as a screenshot of the product. Keep independent product
   release/acceptance work separate from the requested design change.


### Filename index result stability

The latest input owns the result page. Keep earlier rows provisional while
typing. When there are no earlier rows, a first preview may fill the empty
list. Never authorize provisional rows for the new request.
Rank fuzzy matches by continuity and word boundaries, then prefer shorter
paths on ties. Keep the complete fuzzy result set, including Unicode
normalization and explicit operators. An empty query clears immediately.
Apply ordinary changed subtrees without reranking unrelated name queries,
and invalidate on unavailable or
uncertain scopes. Expected rejected individual entries are not an incomplete-
scope warning. No additional persistent UI hints.
