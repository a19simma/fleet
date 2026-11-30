#!/usr/bin/env python3
"""Fail on a polling loop that has no deadline, attempt cap or timeout.

A Rust `loop` or `while`, anywhere on a line, polls when its own header or body calls `sleep(`,
`.tick()` or `interval(`. A shell `while` or `until`, including a one-line `while ...; do ...; done`,
polls when its own body calls `sleep`. A loop's own text excludes every loop nested in it, so a
bound that belongs to an inner loop never passes the outer one.

A polling loop passes when its own code (comments and string contents removed) names a bound: an
identifier with a deadline, timeout, attempt, retry, tries, budget, limit, elapsed, remaining,
max, stop, shutdown, cancel or halt part, a `.take(n)` call, or a comparison with a number of two
or more digits or with `Instant::now()`. A loop that must run unbounded is listed in `infra/poll-loops.allow` with a reason.

A Rust loop inside the argument of a `timeout`- or `within`-named call is bounded by that call.

Allow file columns, tab separated: path, enclosing function (`-` for none), loop header as
written, an 8 character content hash, reason. A moved loop (other function) or a changed loop
(other hash) loses its allowance; the failure line prints the key to paste after a review.

Files under docs/research/ and infra/fixtures/ are skipped.

Usage: check-poll-loops.py [--allow FILE] ROOT
"""
import hashlib
import os
import re
import sys

PRUNE = {".git", "target", "node_modules", ".workmux"}
SKIP = ("docs/research/", "infra/fixtures/")
POLL_RS = re.compile(r"\bsleep\(|\.tick\(\)|\binterval\(|\binterval_at\(")
POLL_SH = re.compile(r"\bsleep\b")
BOUND_PARTS = {
    "deadline", "timeout", "timeouts", "attempt", "attempts", "retry", "retries", "tries",
    "budget", "limit", "limits", "elapsed", "remaining", "max", "stop", "stopped", "shutdown",
    "cancel", "cancelled", "canceled", "halt",
}
IDENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
PARTS = re.compile(r"[A-Z]+(?![a-z])|[A-Z]?[a-z]+")
NUMERIC_RS = re.compile(
    r"(?<![-=])[<>]=?\s*\d{2,}|\.take\(\s*[^)\s]"
    r"|Instant::now\(\)\s*[<>]=?|(?<![-=])[<>]=?\s*(?:tokio::time::)?Instant::now\(\)"
)
NUMERIC_SH = re.compile(r"-(?:lt|le|gt|ge)\s+\$?\{?\w*\d\w*")
SH_TOKEN = re.compile(
    r"(?:^|[;&|({)]|\b(?:then|do|else|elif)\b)[ \t]*(while|until|for|done)\b", re.MULTILINE
)
SH_FUNC = re.compile(r"^[ \t]*(?:function[ \t]+)?([A-Za-z_][\w-]*)[ \t]*\(\)[ \t]*\{", re.MULTILINE)
RS_KEYWORD = re.compile(r"(?<![\w.])(loop|while)\b")
RS_FN = re.compile(r"\bfn\s+([A-Za-z_]\w*)")


class Loop:
    def __init__(self, start, end, kind):
        self.start, self.end, self.kind = start, end, kind


def has_bound(code, numeric):
    for ident in IDENT.findall(code):
        if any(part.lower() in BOUND_PARTS for part in PARTS.findall(ident)):
            return True
    return bool(numeric.search(code))


def blank(text):
    return re.sub(r"[^\n]", " ", text)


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


def match_brace(clean, open_at):
    depth, j = 0, open_at
    while j < len(clean):
        if clean[j] == "{":
            depth += 1
        elif clean[j] == "}":
            depth -= 1
            if depth == 0:
                return j
        j += 1
    return len(clean) - 1


def body_open(clean, at):
    """Index of the `{` that opens the block after `at`, or -1 when a `;` comes first."""
    depth = 0
    for j in range(at, len(clean)):
        c = clean[j]
        if c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
        elif depth == 0 and c == "{":
            return j
        elif depth == 0 and c == ";":
            return -1
    return -1


def rust_functions(clean):
    found = []
    for m in RS_FN.finditer(clean):
        open_at = body_open(clean, m.end())
        if open_at >= 0:
            found.append((m.start(), match_brace(clean, open_at), m.group(1)))
    return found


def enclosing(functions, at):
    name = "-"
    for start, end, fn in functions:
        if start < at <= end:
            name = fn
    return name


def rust_scan(raw):
    clean = strip_rust(raw)
    loops = []
    for m in RS_KEYWORD.finditer(clean):
        open_at = body_open(clean, m.end())
        if open_at < 0:
            continue
        if m.group(1) == "loop" and clean[m.end() : open_at].strip():
            continue
        loops.append(Loop(m.start(), match_brace(clean, open_at) + 1, m.group(1)))
    functions = rust_functions(clean)
    return clean, loops, functions


def strip_shell(text):
    """Blank comments and string contents, keeping `$name` expansions in double quotes."""
    out = []
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c == "\\":
            out.append(text[i : i + 2])
            i += 2
        elif c == "#" and (i == 0 or text[i - 1] in " \t\n;&|("):
            j = text.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        elif c == "'":
            j = text.find("'", i + 1)
            j = n if j < 0 else j + 1
            out.append(blank(text[i:j]))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            j = min(j + 1, n)
            inner = text[i:j]
            kept = list(blank(inner))
            for m in re.finditer(r"\$\{?\w+\}?", inner):
                kept[m.start() : m.end()] = list(m.group())
            out.append("".join(kept))
            i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


def shell_scan(raw):
    clean = strip_shell(raw)
    loops, stack = [], []
    for m in SH_TOKEN.finditer(clean):
        word = m.group(1)
        if word == "done":
            if stack:
                opener = stack.pop()
                if opener.kind != "for":
                    opener.end = m.end(1)
                    loops.append(opener)
        else:
            stack.append(Loop(m.start(1), len(clean), word))
    loops.extend(opener for opener in stack if opener.kind != "for")
    functions = []
    for m in SH_FUNC.finditer(clean):
        close = re.compile(r"^\}", re.MULTILINE).search(clean, m.end())
        functions.append((m.start(), close.end() if close else len(clean), m.group(1)))
    return clean, sorted(loops, key=lambda l: l.start), functions


def own_text(clean, loop, loops):
    chars = list(clean[loop.start : loop.end])
    for other in loops:
        if other is not loop and loop.start <= other.start and other.end <= loop.end:
            lo, hi = other.start - loop.start, other.end - loop.start
            chars[lo:hi] = list(blank("".join(chars[lo:hi])))
    return "".join(chars)


def digest(clean, loop):
    squeezed = " ".join(clean[loop.start : loop.end].split())
    return hashlib.sha256(squeezed.encode()).hexdigest()[:8]


def header_of(raw, loop):
    end = raw.find("\n", loop.start)
    return raw[loop.start : len(raw) if end < 0 else end].strip()


def find_loops(rel, raw):
    """Yield (line, key, own text, poll regex, numeric regex, bound regex source) per loop."""
    is_rust = rel.endswith(".rs")
    clean, loops, functions = rust_scan(raw) if is_rust else shell_scan(raw)
    for loop in loops:
        if is_rust and inside_timeout(clean, loop.start):
            continue
        key = (rel, enclosing(functions, loop.start), header_of(raw, loop), digest(clean, loop))
        line = raw.count("\n", 0, loop.start) + 1
        yield line, key, own_text(clean, loop, loops), POLL_RS if is_rust else POLL_SH, NUMERIC_RS if is_rust else NUMERIC_SH


def load_allow(path):
    entries = {}
    if not path:
        return entries
    for number, line in enumerate(open(path).read().split("\n"), 1):
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) != 5 or not parts[4].strip():
            sys.exit(f"{path}:{number}: want path<TAB>function<TAB>loop header<TAB>hash<TAB>reason")
        entries[tuple(parts[:4])] = 0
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
        for line, key, own, poll, numeric in find_loops(rel, raw):
            if not poll.search(own) or has_bound(own, numeric):
                continue
            if key in allow:
                allow[key] += 1
                continue
            bad.append(
                f"{rel}:{line}: polling loop without a deadline, attempt cap or timeout: {key[2]}"
                f" (allow key: {chr(9).join(key)})"
            )
    stale = ["\t".join(key) for key, used in allow.items() if used == 0]
    for message in bad:
        print(message)
    for entry in stale:
        print(f"stale allow entry (no such loop): {entry}")
    return 1 if bad or stale else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
