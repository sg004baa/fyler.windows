---
name: fyler-ui-design
description: Design, implement, or review fyler.windows native GPUI UI changes, including layout, typography, spacing, colors, icons, tabs, panes, search, previews, menus and modals. Use for visual polish or UI regressions, not unrelated engine or filesystem changes.
---

# FYLER UI design

1. Read the current repository root `DESIGN.md` before editing. Check the latest
   source, not an older mockup. Its product decisions override generic Fluent
   examples or previously superseded designs.
2. Identify the affected view, reuse `workspace_window/components.rs` and
   `workspace_window/components/workspace.rs`, and keep presentation separate
   from file-operation state. Styled values belong in `design_tokens.rs`;
   dynamic editor colors belong in `workspace_palette.rs`. Use the existing
   spacing ramp rather than inventing values at call sites. For a genuinely new
   role, justify and name it in the token catalog and update DESIGN.md.
3. Preserve keyboard-first flows, Windows-native file/closed-folder and caption
   icons, FYLER's original open-folder and monochrome Anchor glyphs, layout
   hitboxes, Neovim grid/caret/IME agreement, and all review/error/recovery boundaries.
   Do not resurrect named workspaces, docked preview, decorative status or
   extra buttons unless requested. Do not replace the user's design with a
   web dashboard or a Fluent clone.
4. Run the token guard, formatting and affected tests. Follow DESIGN.md's
   visual verification matrix. When a safe Windows runtime is available,
   launch the real build against disposable fixture files, capture screenshots,
   inspect alignment/spacing/hierarchy/overflow/focus, and correct only issues
   in scope. Never test destructive operations on real documents. Do not
   claim screenshot acceptance from code, a mock or cross-compilation.
5. Report what changed and what was actually verified. If a native environment
   is unavailable, record the specific outstanding visual checks rather than
   inventing evidence or hiding the blocker. See `scripts/verify-104-windows.ps1`
   for the existing native test harness.
