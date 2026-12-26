# Repository guidance

## UI changes (FYLER native GPUI)

Before designing, editing, or reviewing user-facing UI, read [DESIGN.md](DESIGN.md)
and use the repository skill [fyler-ui-design](.agents/skills/fyler-ui-design/SKILL.md).
Reuse the named tokens and shared view components; do not add arbitrary style
literals or reintroduce removed UI. The requested change, not the design guide,
determines implementation scope. Preserve file-operation safety and Vim behavior.

Run `python3 scripts/check-design-tokens.py`, formatting and relevant tests.
Render the actual changed UI and inspect screenshots when a Windows MSVC
environment is available; otherwise report that visual/native acceptance is
unverified. A mockup or cross-compile is not runtime evidence.
