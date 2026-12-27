#!/usr/bin/env python3
"""Reject obvious one-off styling in the native GPUI renderer.

This intentionally narrow source check is not a Rust parser or a visual test.
The palette/token and geometry-model modules are the sources of values. The
renderers can use token expressions, measured geometry and GPUI's common
spacing helpers. The trailing test blocks may contain literal fixtures.
"""
import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
APP = ROOT / "crates/fyler-app/src"

# Match the start of a literal even when followed by arithmetic (e.g. font zoom).
NUMBER = r"(?:\d+(?:\.\d*)?|\.\d+)(?![\w.])"
STYLE = re.compile(
    r"\.(?:text_size|rounded|size|[wh]|min_[wh]|max_[wh]|gap|[pm][xytrlb]?|top|right|bottom|left)"
    r"\s*\(\s*(?:gpui::)?px\s*\(\s*(" + NUMBER + r")"
)
FRACTION = re.compile(
    r"\.(?:[wh]|min_[wh]|max_[wh])\s*\(\s*relative\s*\(\s*(" + NUMBER + r")"
)
RAW_HEX = re.compile(r"\b0x(?:[0-9a-fA-F]_?){6,8}\b")
RAW_FONT = re.compile(r'\.font_family\s*\(\s*"')
RAW_MODAL = re.compile(r'\bmodal_panel\s*\(\s*"[^"]+"\s*,\s*' + NUMBER)
SPACING = re.compile(r"\.(?:[pm][xytrlb]?|gap)_([0-9]+)\s*\(")
# 4px steps supported by the design system; GPUI uses numbered rem helpers.
SPACING_STEPS = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14}


def violations(source: str):
    # Test-only fixture functions/modules are deliberately at the end of
    # these renderer files. Do not treat their comparison colors as UI styles.
    source = re.split(r"(?m)^#\[cfg\(test\)\]\s*\n", source, maxsplit=1)[0]
    # Preserve newlines so reported locations remain accurate. Match across
    # line breaks for normal rustfmt formatting; don't inspect doc comments.
    source = re.sub(r"(?m)^[ \t]*//[^\n]*", "", source)
    def line_at(match):
        return source.count("\n", 0, match.start()) + 1

    found = []
    for match in STYLE.finditer(source):
        if float(match.group(1)) != 0:
            found.append((line_at(match), "use a named pixel token or calculated geometry"))
    for match in FRACTION.finditer(source):
        if float(match.group(1)) not in (0, 1):
            found.append((line_at(match), "use a named layout proportion"))
    for pattern, reason in (
        (RAW_HEX, "use a semantic color role"),
        (RAW_FONT, "use a font role"),
        (RAW_MODAL, "use a named dialog width"),
    ):
        found.extend((line_at(match), reason) for match in pattern.finditer(source))
    for match in SPACING.finditer(source):
        if int(match.group(1)) not in SPACING_STEPS:
            found.append((line_at(match), "use a spacing ramp step"))
    yield from sorted(set(found))


def self_test():
    bad = [
        "div().text_size(px(17.))",
        "div().text_size(\n    px(17.)\n)",
        "div().rounded(px(7.0))",
        "div().w(px(289. + zoom))",
        "div().max_w(relative(0.42))",
        "div().bg(rgb(0x123456))",
        "div().bg(rgba(0x1914_2064))",
        'div().font_family("Something Else")',
        'modal_panel("test", 681.)',
        "div().px_11()",
    ]
    good = [
        "div().text_size(px(typography::GRID))",
        "div().w(px(measured_width))",
        "div().top(px(0.))",
        "div().max_w(relative(1.0))",
        "div().bg(rgb(palette.workspace))",
        "div().px_3().gap_2()",
        "let shift = px(60.);",
        'modal_panel("test", geometry::DIALOG_WIDTH)',
        "#[cfg(test)]\nmod tests { fn t() { rgb(0x123456); } }",
    ]
    for code in bad:
        assert list(violations(code)), f"missed style: {code}"
    for code in good:
        assert not list(violations(code)), f"rejected valid style: {code}"
    print("Token guard self-test passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
    files = [APP / "workspace_window.rs", *sorted((APP / "workspace_window").rglob("*.rs"))]
    findings = [
        f"{file.relative_to(ROOT)}:{line}: {reason}"
        for file in files
        for line, reason in violations(file.read_text(encoding="utf-8"))
    ]
    if findings:
        print("\n".join(findings), file=sys.stderr)
        return 1
    print(f"Design token check passed ({len(files)} native GPUI renderer files).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
