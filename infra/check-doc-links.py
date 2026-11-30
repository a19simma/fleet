#!/usr/bin/env python3
"""Fail on a duplicated link target in one Markdown list or table, and on a repeated ADR number.

A list is a run of items of one marker kind (`-`, `*`, `+`, `1.` or `1)`, or a table pipe) at one
indent, with indented continuation lines kept in the item. Blank lines between items keep one
list, a nested list is its own list, and a fence of backticks or `~~~` hides its lines. A file
that is not valid UTF-8 is reported as a problem, not skipped. A target repeated in one list
fails, even when the link texts differ. Targets compare with any `#fragment` kept, so two
sections of one page do not clash.

ADR numbers must be unique in two places: the rows of `docs/adr/README.md` and the `NNNN-`
prefixes of the files in `docs/adr/`.

Files under docs/research/ and infra/fixtures/ are skipped.

Usage: check-doc-links.py ROOT
"""
import os
import re
import sys

PRUNE = {".git", "target", "node_modules", ".workmux"}
LINK = re.compile(r"\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
ITEM = re.compile(r"^(\s*)(?:([-*+])|\d+([.)]))\s|^(\s*)(\|)")
FENCE = re.compile(r"^\s*(`{3,}|~{3,})")
ADR_ROW = re.compile(r"^\|\s*\[(\d{4})\]\(")
ADR_FILE = re.compile(r"^(\d{4})-.*\.md$")


def markdown_files(root):
    found = []
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in PRUNE]
        for name in files:
            if name.endswith(".md"):
                found.append(os.path.relpath(os.path.join(base, name), root))
    return sorted(p for p in found if not p.startswith(("docs/research/", "infra/fixtures/")))


def item_kind(line):
    """Return (indent, kind) for a list item or table row, else None."""
    m = ITEM.match(line)
    if not m:
        return None
    if m.group(5):
        return len(m.group(4)), "|"
    return len(m.group(1)), m.group(2) or m.group(3)


def duplicate_targets(text):
    """Yield (line, target) for each target seen twice in one list.

    A list is one marker kind at one indent. Blank lines inside it keep it a single (loose) list. A
    deeper item opens a nested list with its own targets, and returning to a shallower indent
    closes the nested one.
    """
    stack, fence, after_blank = [], None, False
    for number, line in enumerate(text.split("\n"), 1):
        opening = FENCE.match(line)
        if fence:
            if opening and opening.group(1)[0] == fence[0] and len(opening.group(1)) >= fence[1]:
                fence = None
            continue
        if opening:
            fence = (opening.group(1)[0], len(opening.group(1)))
            if not line.startswith((" ", "\t")):
                stack = []
            continue
        if not line.strip():
            after_blank = True
            continue
        item = item_kind(line)
        indented = line.startswith((" ", "\t"))
        if item:
            indent, kind = item
            while stack and stack[-1][0] > indent:
                stack.pop()
            if stack and stack[-1][0] == indent and stack[-1][1] != kind:
                stack.pop()
            if not stack or stack[-1][0] < indent:
                stack.append((indent, kind, {}))
        elif not (indented and stack):
            stack = []
            after_blank = False
            continue
        after_blank = False
        block = stack[-1][2]
        seen_here = set()
        for target in LINK.findall(line):
            if target.startswith(("http://", "https://", "mailto:")) or target in seen_here:
                continue
            seen_here.add(target)
            if target in block:
                yield number, target
            block.setdefault(target, number)


def read_text(path):
    """Return (text, None), or (None, reason) when the file cannot be read as UTF-8."""
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read(), None
    except UnicodeDecodeError:
        return None, "is not valid UTF-8"
    except OSError:
        return None, "cannot be read"


def number_clashes(root):
    index = os.path.join(root, "docs", "adr", "README.md")
    if os.path.exists(index):
        rows = {}
        text, reason = read_text(index)
        if reason:
            yield f"docs/adr/README.md: file {reason}"
            text = ""
        for number, line in enumerate(text.split("\n"), 1):
            m = ADR_ROW.match(line)
            if m:
                if m.group(1) in rows:
                    yield f"docs/adr/README.md:{number}: ADR {m.group(1)} is already listed on line {rows[m.group(1)]}"
                rows.setdefault(m.group(1), number)
    folder = os.path.join(root, "docs", "adr")
    if os.path.isdir(folder):
        files = {}
        for name in sorted(os.listdir(folder)):
            m = ADR_FILE.match(name)
            if m:
                files.setdefault(m.group(1), []).append(name)
        for adr, names in files.items():
            if len(names) > 1:
                yield f"docs/adr: ADR {adr} is used by {', '.join(names)}"


def main(argv):
    root = argv[0]
    problems = []
    for rel in markdown_files(root):
        text, reason = read_text(os.path.join(root, rel))
        if reason:
            problems.append(f"{rel}: file {reason}")
            continue
        for line, target in duplicate_targets(text):
            problems.append(f"{rel}:{line}: {target} is linked twice in one list")
    problems.extend(number_clashes(root))
    for problem in problems:
        print(problem)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
