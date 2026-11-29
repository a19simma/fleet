#!/usr/bin/env python3
"""Fail on a polling loop that has no deadline, attempt cap or timeout.

A Rust `loop` or `while` polls when its header or body calls `sleep(`, `.tick()` or `interval(`.
A shell `while` or `until` polls when it calls `sleep`. A polling loop passes when its header or
body names a bound: deadline, timeout, attempt, retry, tries, budget, limit, elapsed, remaining
or a `max` or `MAX` name. A loop that must run unbounded is listed in `infra/poll-loops.allow`
with a reason.

A Rust loop inside the argument of a `timeout`- or `within`-named call is bounded by that call.

Files under docs/research/ and infra/fixtures/ are skipped.

Usage: check-poll-loops.py [--allow FILE] ROOT
"""
import os
import re
import sys

PRUNE = {".git", "target", "node_modules", ".workmux"}
SKIP = ("docs/research/", "infra/fixtures/")
POLL_RS = re.compile(r"\bsleep\(|\.tick\(\)|\binterval\(|\binterval_at\(")
POLL_SH = re.compile(r"\bsleep\b")
BOUND = re.compile(
    r"deadline|timeout|attempt|retr(?:y|ies)|\btries\b|budget|limit|elapsed|remaining|max|MAX"
    r"|\bstop\b|shutdown|cancel|\bhalt\b|[<>]=?\s*\d{2,}|\.take\(|Instant::now",
    re.IGNORECASE,
)
RS_HEAD = re.compile(r"^\s*(?:'[A-Za-z_]+:\s*)?(?:loop|while\b[^;{]*?)\s*\{?\s*$|^\s*(?:'[A-Za-z_]+:\s*)?(?:loop|while)\b.*\{\s*$")
SH_HEAD = re.compile(r"^\s*(while|until)\b")
SH_OPEN = re.compile(r"^\s*(while|until|for)\b")
SH_CLOSE = re.compile(r"^\s*done\b")


def strip_rust(text):
    """Blank comments, strings and char literals, keeping every newline and offset."""
    out = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        two = text[i : i + 2]
        if two == "//":
            j = text.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        elif two == "/*":
            j = text.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(re.sub(r"[^\n]", " ", text[i:j]))
            i = j
        elif c == "r" and re.match(r'r#*"', text[i:]):
            m = re.match(r'r(#*)"', text[i:])
            end = '"' + m.group(1)
            j = text.find(end, i + m.end())
            j = n if j < 0 else j + len(end)
            out.append(re.sub(r"[^\n]", " ", text[i:j]))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            j = min(j + 1, n)
            out.append(re.sub(r"[^\n]", " ", text[i:j]))
            i = j
        elif c == "'" and re.match(r"'(?:\\.[^']*|[^\\'])'", text[i:]):
            m = re.match(r"'(?:\\.[^']*|[^\\'])'", text[i:])
            out.append(" " * m.end())
            i += m.end()
        else:
            out.append(c)
            i += 1
    return "".join(out)


def inside_timeout(clean, at):
    """True when an unclosed `(` before `at` opens a call whose name holds `timeout` or `within`."""
    depth, j = 0, at - 1
    while j >= 0:
        c = clean[j]
        if c in ")}":
            depth += 1
        elif c in "({":
            if depth == 0:
                if c == "(" and re.search(r"(?:timeout|within)\w*\s*$", clean[max(0, j - 40) : j]):
                    return True
            else:
                depth -= 1
        j -= 1
    return False


def rust_loops(path, raw):
    clean = strip_rust(raw)
    lines = clean.split("\n")
    raw_lines = raw.split("\n")
    starts = [0]
    for line in lines:
        starts.append(starts[-1] + len(line) + 1)
    for idx, line in enumerate(lines):
        m = re.match(r"^\s*(?:'[A-Za-z_]+:\s*)?(loop|while)\b", line)
        if not m:
            continue
        open_at = clean.find("{", starts[idx] + m.end())
        if open_at < 0:
            continue
        depth, j = 0, open_at
        while j < len(clean):
            if clean[j] == "{":
                depth += 1
            elif clean[j] == "}":
                depth -= 1
                if depth == 0:
                    break
            j += 1
        span = clean[starts[idx] : j + 1]
        if inside_timeout(clean, starts[idx]):
            continue
        yield idx + 1, raw_lines[idx].strip(), span, POLL_RS


def shell_loops(path, raw):
    lines = raw.split("\n")
    for idx, line in enumerate(lines):
        if not SH_HEAD.match(line):
            continue
        depth, j = 0, idx
        while j < len(lines):
            code = lines[j].split("#", 1)[0] if not lines[j].lstrip().startswith("#!") else ""
            if SH_OPEN.match(code):
                depth += 1
            elif SH_CLOSE.match(code):
                depth -= 1
                if depth == 0:
                    break
            j += 1
        span = "\n".join(l.split("#", 1)[0] for l in lines[idx : j + 1])
        yield idx + 1, line.strip(), span, POLL_SH


def load_allow(path):
    entries = {}
    if not path:
        return entries
    for number, line in enumerate(open(path).read().split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) != 3 or not parts[2].strip():
            sys.exit(f"{path}:{number}: want path<TAB>loop header<TAB>reason")
        entries[(parts[0], parts[1])] = 0
    return entries


def tracked(root):
    found = []
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in PRUNE]
        for name in files:
            if name.endswith((".rs", ".sh")):
                found.append(os.path.relpath(os.path.join(base, name), root))
    return sorted(found)


def main(argv):
    allow_path = None
    if argv[:1] == ["--allow"]:
        allow_path, argv = argv[1], argv[2:]
    root = argv[0]
    allow = load_allow(allow_path)
    bad = []
    for rel in tracked(root):
        if rel.startswith(SKIP):
            continue
        try:
            raw = open(f"{root}/{rel}", encoding="utf-8").read()
        except (OSError, UnicodeDecodeError):
            continue
        finder = rust_loops if rel.endswith(".rs") else shell_loops
        for line, header, span, poll in finder(rel, raw):
            if not poll.search(span) or BOUND.search(span):
                continue
            key = (rel, header)
            if key in allow:
                allow[key] += 1
                continue
            bad.append(f"{rel}:{line}: polling loop without a deadline, attempt cap or timeout: {header}")
    stale = [f"{p}\t{h}" for (p, h), used in allow.items() if used == 0]
    for message in bad:
        print(message)
    for entry in stale:
        print(f"stale allow entry (no such loop): {entry}")
    return 1 if bad or stale else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
