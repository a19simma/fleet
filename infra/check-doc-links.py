#!/usr/bin/env python3
"""Fail on a duplicated link target in one Markdown list or table, and on a repeated ADR number.

A list is a run of consecutive lines that start with a list marker (`-`, `*`, `+` or `1.`) or
a table pipe, with indented continuation lines kept in the item. A target repeated in one list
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
ITEM = re.compile(r"^\s*(?:[-*+]|\d+\.)\s|^\s*\|")
CONTINUED = re.compile(r"^\s{2,}\S")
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


def duplicate_targets(text):
    """Yield (line, target) for each target seen twice in one list."""
    block, fenced = {}, False
    for number, line in enumerate(text.split("\n"), 1):
        if line.lstrip().startswith("```"):
            fenced = not fenced
            block = {}
            continue
        if fenced:
            continue
        if ITEM.match(line):
            pass
        elif CONTINUED.match(line) and block:
            pass
        else:
            block = {}
            continue
        seen_here = set()
        for target in LINK.findall(line):
            if target.startswith(("http://", "https://", "mailto:")) or target in seen_here:
                continue
            seen_here.add(target)
            if target in block:
                yield number, target
            block.setdefault(target, number)


def number_clashes(root):
    index = os.path.join(root, "docs", "adr", "README.md")
    if os.path.exists(index):
        rows = {}
        for number, line in enumerate(open(index, encoding="utf-8").read().split("\n"), 1):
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
        text = open(os.path.join(root, rel), encoding="utf-8").read()
        for line, target in duplicate_targets(text):
            problems.append(f"{rel}:{line}: {target} is linked twice in one list")
    problems.extend(number_clashes(root))
    for problem in problems:
        print(problem)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
