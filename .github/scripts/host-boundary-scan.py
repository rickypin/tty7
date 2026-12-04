#!/usr/bin/env python3
"""The scanner behind check-host-boundary.sh: pattern hits in Rust sources,
outside test-only items, comments and literals.

Usage: host-boundary-scan.py --pattern REGEX [--allow TEXT] [--min-files N] PATH...

PATH is a `.rs` file or a directory to walk for them. On a clean scan prints
the number of files scanned and exits 0. On hits prints `PATH:LINE:CODE`
lines and exits 1; CODE is the line with its comments blanked. The pattern
is matched with string and character literals blanked too, so text inside
them never counts as a hit. Also exits 1, naming it, for an allowlist entry
that exempted nothing. Exits 2, saying why, when it cannot scan everything
it was given.

Skipped: every top-level item gated on `cfg(test)` or `cfg(all(..., test,
...))`, from its first attribute to its end, and whole files with an inner
`#![cfg(test)]`. `any(...)` and `not(test)` are production code somewhere,
so they are scanned. What is skipped is each match inside such an item, not
its lines: on a line shared with production code, the production code is
still scanned, and the test code still is not.

Items are delimited by tokenizing, because what ends an item (a `;` or a
closing `}` at depth 0) is only structure outside comments and literals. A
line-based guess can be walked past production code by a `}` in a raw
string or a `} // tests`.

It lexes as Rust 2021 and later do (raw lifetimes, C strings, reserved
prefixes), the editions of the crates it is pointed at.

Anything it cannot tokenize or delimit stops the scan with exit 2: an
unterminated literal or comment, a stray `'`, a closer that does not match
its opener, an attribute with no item, an inner attribute after an item,
frontmatter, an unreadable or non-UTF-8 file, an unlistable directory, a
symlinked directory it would not descend into, a file name that would make
the output ambiguous, or a PATH with no `.rs` files. Guessing past such
input could hide production code.

--allow TEXT holds `PATH|SUBSTRING` and `PATH:N|SUBSTRING` lines (`#`
comments, blank lines ignored). A line of PATH is not reported when every
pattern match on it lies inside an occurrence of one of PATH's SUBSTRINGs,
so an exempted call does not cover a second, different one beside it. An
occurrence counts only as a whole token run: `std::fs::read` does not cover
`std::fs::read_dir`. SUBSTRINGs are looked for in the line with comments
blanked, so one that appears only in a comment exempts nothing, while one
may spell out a literal (`Command::new("open")`) to exempt that call and no
other.

Each entry is pinned to the number of lines it exempts a match on: one, or
N when written `PATH:N|...`. An entry that exempts a different number is
reported, so a new call written the same way as an exempted one, on a line
of its own, is not exempted along with it. The count cannot tell a second
such call on a line already counted, or a call moved elsewhere in the file:
those are for review of the diff. One that exempts nothing at all, because
its code is gone or changed or its file was renamed, is reported as such:
left in place, it would quietly exempt whatever is written there next.
`PATH|*` exempts the whole file, takes no count, and is reported only when
the file has no match at all.

Lines are matched one at a time, so a construct the pattern spells across a
line break (`fs` and `as` on two lines, or a comment between `p.exists` and
`()`) is not seen. rustfmt, which CI enforces, joins the usual shapes, but
not one split by a comment; review of the diff has to catch that.
"""

import argparse
import bisect
import os
import re
import sys

# Rust's whitespace (Pattern_White_Space): ASCII's, plus five non-ASCII
# characters that must not be read as part of an identifier.
WS = r"\t\n\x0b\x0c\r\x20\x85\u200e\u200f\u2028\u2029"
NON_ASCII = r"[^\x00-\x7f\x85\u200e\u200f\u2028\u2029]"
IDENT_START = rf"(?:[A-Za-z_]|{NON_ASCII})"
IDENT_CONT = rf"(?:\w|{NON_ASCII})"
# A literal may carry an identifier suffix (`1u8`, and in macro input any
# identifier at all, `""r`). Consumed with the literal, so it is never read
# as the prefix of the next one.
SUFFIX = re.compile(rf"{IDENT_START}{IDENT_CONT}*")
TOKEN = re.compile(
    rf"""
      (?P<ws>[{WS}]+)
    | (?P<line_comment>//[^\n]*)
    | (?P<block_comment>/\*)
    | (?P<raw_str>(?:br|cr|r)(?P<hashes>\#*)")
    | (?P<str>[bc]?")
    | (?P<char>b?'(?:\\(?:x[0-9a-fA-F]{{2}}|u\{{[0-9a-fA-F_]*\}}|.)|[^\\'\n])')
    | (?P<lifetime>'(?:r\#)?{IDENT_START}{IDENT_CONT}*)
    | (?P<ident>(?:r\#)?{IDENT_START}{IDENT_CONT}*)
    | (?P<number>[0-9]{IDENT_CONT}*)
    | (?P<punct>.)
    """,
    re.VERBOSE | re.DOTALL,
)
STRING_BODY = re.compile(r'(?:[^"\\]|\\.)*"', re.DOTALL)
BLOCK_COMMENT_PART = re.compile(r"/\*|\*/")
# Doc comments, which rustc does not skip when deciding whether `#!` opens a
# shebang: `///` but not `////`, `//!`, `/**` but not `/***` or `/**/`, `/*!`.
DOC_COMMENT = re.compile(r"///(?!/)|//!|/\*\*(?![*/])|/\*!")
OPEN = {"(": ")", "[": "]", "{": "}"}
CLOSE = set(OPEN.values())


class Refused(Exception):
    def __init__(self, offset, message):
        super().__init__(message)
        self.offset = offset


def block_comment_end(src, start, pos):
    """End of the (nested) block comment opened at `start`; `pos` is past
    its `/*`."""
    depth = 1
    while depth:
        part = BLOCK_COMMENT_PART.search(src, pos)
        if not part:
            raise Refused(start, "block comment never closes")
        depth += 1 if part.group() == "/*" else -1
        pos = part.end()
    return pos


def is_shebang(src, pos):
    """rustc's rule: `#!` at `pos` starts a shebang line unless the first
    token after it, skipping whitespace and comments other than doc comments,
    is `[`, which makes it an inner attribute."""
    if not src.startswith("#!", pos):
        return False
    pos += 2
    while pos < len(src):
        m = TOKEN.match(src, pos)
        kind = m.lastgroup
        if kind == "ws":
            pos = m.end()
        elif kind in ("line_comment", "block_comment") and not DOC_COMMENT.match(src, pos):
            pos = m.end() if kind == "line_comment" else block_comment_end(src, pos, m.end())
        else:
            return m.group() != "["
    return True


def tokenize(src):
    """Returns (tokens, comments, literals): tokens as (text, start, end) with
    literals as the placeholder `<lit>`; comments, and string and character
    literals, as (start, end) spans. A leading byte order mark and a shebang
    line count as comments."""
    tokens, comments, literals = [], [], []
    pos, n = 0, len(src)
    if src.startswith("\ufeff"):
        comments.append((0, 1))
        pos = 1
    if is_shebang(src, pos):
        start, pos = pos, src.find("\n", pos)
        pos = n if pos < 0 else pos
        comments.append((start, pos))
    frontmatter = re.compile(rf"[{WS}]*---").match(src, pos)
    if frontmatter:
        raise Refused(frontmatter.end() - 3, "frontmatter is not supported")
    while pos < n:
        m = TOKEN.match(src, pos)
        kind = m.lastgroup
        if kind == "hashes":  # the named group inside raw_str
            kind = "raw_str"
        start, pos = pos, m.end()
        if kind == "ws":
            continue
        if kind == "line_comment":
            comments.append((start, pos))
            continue
        if kind == "block_comment":
            pos = block_comment_end(src, start, pos)
            comments.append((start, pos))
            continue
        if kind == "raw_str":
            close = '"' + m.group("hashes")
            end = src.find(close, pos)
            if end < 0:
                raise Refused(start, "raw string never closes")
            pos = end + len(close)
        elif kind == "str":
            body = STRING_BODY.match(src, pos)
            if not body:
                raise Refused(start, "string literal never closes")
            pos = body.end()
        if kind in ("raw_str", "str", "char", "number"):
            if kind != "number":
                suffix = SUFFIX.match(src, pos)
                if suffix:
                    pos = suffix.end()
            tokens.append(("<lit>", start, pos))
            if kind != "number":
                literals.append((start, pos))
        else:  # lifetime, ident, punct
            if m.group() == "'":
                raise Refused(start, "a `'` that starts no character literal or lifetime")
            tokens.append((m.group(), start, pos))
    return tokens, comments, literals


def split_args(toks):
    """The comma-separated arguments of a cfg predicate's token list."""
    args, depth, current = [], 0, []
    for t in toks:
        if t in OPEN:
            depth += 1
        elif t in CLOSE:
            depth -= 1
        if t == "," and depth == 0:
            args.append(current)
            current = []
        else:
            current.append(t)
    if current:
        args.append(current)
    return args


def predicate_is_test_only(toks):
    """`test` itself, or an `all(...)` with such an argument."""
    if toks == ["test"]:
        return True
    if len(toks) >= 3 and toks[0] == "all" and toks[1] == "(" and toks[-1] == ")":
        return any(predicate_is_test_only(arg) for arg in split_args(toks[2:-1]))
    return False


def attribute_is_test_only(toks):
    """`toks` is what sits between an attribute's brackets."""
    return (
        len(toks) >= 3
        and toks[0] == "cfg"
        and toks[1] == "("
        and toks[-1] == ")"
        and predicate_is_test_only(toks[2:-1])
    )


def test_spans(tokens):
    """(start, end) character ranges of the top-level test-only items, or
    None when an inner attribute makes the whole file test-only."""
    spans = []
    i, n = 0, len(tokens)
    seen_item = False
    whole_file_test_only = False

    def text(k):
        return tokens[k][0] if k < n else None

    def group_end(k):
        """Index just past the group whose opener is at `k`."""
        stack = []
        while k < n:
            t = text(k)
            if t in OPEN:
                stack.append(OPEN[t])
            elif t in CLOSE:
                if not stack or stack.pop() != t:
                    raise Refused(tokens[k][1], f"`{t}` does not match its opener")
                if not stack:
                    return k + 1
            k += 1
        raise Refused(tokens[n - 1][1], "a bracket never closes")

    while i < n:
        item_start = None
        test_only = False
        attributes = 0
        # `#[...]` on the item, or `#![...]` on the enclosing module.
        while text(i) == "#" and (text(i + 1) == "[" or (text(i + 1) == "!" and text(i + 2) == "[")):
            inner = text(i + 1) == "!"
            opener = i + (2 if inner else 1)
            end = group_end(opener)
            body = [t for t, _, _ in tokens[opener + 1 : end - 1]]
            if inner:
                # Only the file's leading attributes apply to the file. One
                # anywhere else is not valid there, so nothing is assumed.
                if seen_item or item_start is not None:
                    raise Refused(tokens[i][1], "inner attribute after an item")
                whole_file_test_only = whole_file_test_only or attribute_is_test_only(body)
            else:
                if item_start is None:
                    item_start = tokens[i][1]
                attributes += 1
                test_only = test_only or attribute_is_test_only(body)
            i = end
        if i >= n:
            if attributes:
                raise Refused(item_start, "file ends on an attribute with no item")
            break
        if item_start is None:
            item_start = tokens[i][1]
        # The item runs to a `;` at depth 0, or through a top-level group
        # closed by `}` — extended to a `;` right after it (`use a::{b};`,
        # `const S: T = T { .. };`) or through a method call or `?` on it.
        j = i
        while True:
            if j >= n:
                raise Refused(tokens[i][1], "item never ends")
            t = text(j)
            if t in CLOSE:
                raise Refused(tokens[j][1], f"`{t}` closes nothing")
            if t == ";":
                break
            if t in OPEN:
                j = group_end(j)
                if text(j - 1) == "}":
                    following = text(j)
                    if following == ";":
                        break
                    if following not in (".", "?"):
                        j -= 1
                        break
                continue
            j += 1
        if test_only:
            spans.append((item_start, tokens[j][2]))
        seen_item = True
        i = j + 1
    # Delimited to the end even when the whole file is test-only, so input it
    # cannot read is refused there too.
    return None if whole_file_test_only else spans


def scan_file(path, pattern, allowed):
    """Hits in one file, as (line number, code), and for each `allowed`
    entry the number of lines on which it exempted a match."""
    with open(path, encoding="utf-8", newline="") as f:
        src = f.read()
    tokens, comments, literals = tokenize(src)
    spans = test_spans(tokens)
    exempted = {}
    if spans is None:
        return [], exempted
    span_starts = [s for s, _ in spans]

    def in_test_item(at):
        k = bisect.bisect_right(span_starts, at) - 1
        return k >= 0 and at < spans[k][1]

    comments = (comments, [s for s, _ in comments])
    literals = (literals, [s for s, _ in literals])
    exempt_whole_file = "*" in allowed
    hits, offset = [], 0
    for number, line in enumerate(src.split("\n"), 1):
        line_start, offset = offset, offset + len(line) + 1
        # Blanking keeps every offset, so a match found in `code` lines up
        # with the allowed text found in `shown`, and with the test items.
        shown = blank(line, line_start, comments)
        code = blank(shown, line_start, literals)
        matches = [m for m in pattern.finditer(code) if not in_test_item(line_start + m.start())]
        if not matches:
            continue
        if exempt_whole_file:
            exempted["*"] = exempted.get("*", 0) + 1
            continue
        unexempted, by = exemptions(matches, shown, allowed)
        for sub in by:
            exempted[sub] = exempted.get(sub, 0) + 1
        if unexempted:
            hits.append((number, shown.rstrip()))
    return hits, exempted


def blank(line, line_start, spans_and_starts):
    """`line`, which starts at `line_start` in the file, with the parts that
    the sorted spans cover turned into spaces; `spans_and_starts` holds the
    spans and their start offsets."""
    spans, starts = spans_and_starts
    code = list(line)
    k = max(bisect.bisect_right(starts, line_start) - 1, 0)
    while k < len(spans) and spans[k][0] < line_start + len(line):
        lo = max(spans[k][0], line_start) - line_start
        hi = min(spans[k][1], line_start + len(line)) - line_start
        for c in range(lo, hi):
            code[c] = " "
        k += 1
    return "".join(code)


IDENT_CHAR = re.compile(IDENT_CONT)
# Characters a scanned path may not contain: `:` and line breaks separate the
# fields of a hit, and `|` those of an allowlist entry.
AMBIGUOUS = ":|\n\r"


def is_ident_char(c):
    """The tokenizer's notion, so a combining mark (U+0301) counts too."""
    return IDENT_CHAR.fullmatch(c) is not None


def exemptions(matches, shown, allowed):
    """Whether one of a line's pattern `matches` lies outside every
    occurrence in `shown` (the line, its literals left in) of the allowed
    substrings, and the set of substrings that covered one."""
    covers = []
    for sub in allowed:
        at = shown.find(sub)
        while at >= 0:
            end = at + len(sub)
            cut_before = at > 0 and is_ident_char(sub[0]) and is_ident_char(shown[at - 1])
            cut_after = end < len(shown) and is_ident_char(sub[-1]) and is_ident_char(shown[end])
            if not (cut_before or cut_after):
                covers.append((at, end, sub))
            at = shown.find(sub, at + 1)
    unexempted, used = False, set()
    for m in matches:
        by = [sub for lo, hi, sub in covers if lo <= m.start() and m.end() <= hi]
        used.update(by)
        unexempted = unexempted or not by
    return unexempted, used


def line_of(path, offset):
    with open(path, encoding="utf-8", newline="") as f:
        return f.read(offset).count("\n") + 1


def rust_files(root):
    """`.rs` files under a directory, sorted; refuses what it cannot list."""
    found = []

    def fail(error):
        raise Refused(None, f"cannot list {error.filename}: {error.strerror}")

    for dirpath, dirnames, filenames in os.walk(root, onerror=fail):
        dirnames.sort()
        for d in dirnames:
            if os.path.islink(os.path.join(dirpath, d)):
                raise Refused(None, f"{os.path.join(dirpath, d)} is a symlinked directory, which the scan does not follow")
        found.extend(os.path.join(dirpath, f) for f in sorted(filenames) if f.endswith(".rs"))
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--pattern", required=True)
    parser.add_argument("--allow", default="")
    parser.add_argument("--min-files", type=int, default=1)
    parser.add_argument("paths", nargs="+")
    args = parser.parse_args()
    pattern = re.compile(args.pattern)
    # path -> substrings, and (path, substring) -> (entry as written, the
    # number of lines it is pinned to), in the order written.
    allow, pinned = {}, {}
    for entry in args.allow.split("\n"):
        entry = entry.strip()
        if not entry or entry.startswith("#"):
            continue
        target, sep, sub = entry.partition("|")
        path, colon, count = target.partition(":")
        if not sep or not sub or not path or colon and (sub == "*" or not re.fullmatch(r"[1-9][0-9]{0,5}", count)):
            print(f"host-boundary-scan: malformed allowlist entry {entry!r}", file=sys.stderr)
            return 2
        if (path, sub) in pinned:
            print(f"host-boundary-scan: allowlist entry {entry!r} repeats {pinned[path, sub][0]!r}", file=sys.stderr)
            return 2
        allow.setdefault(path, []).append(sub)
        pinned[path, sub] = (entry, int(count) if colon else 1)

    ambiguous = "a ':', '|' or line break in the name would make the output or the allowlist ambiguous"
    files, problems = [], []
    for path in args.paths:
        # Before the path is looked up, so a name that cannot be scanned is
        # refused as such whether it exists or not.
        if any(c in path for c in AMBIGUOUS):
            problems.append(f"{path!r}: {ambiguous}")
            continue
        try:
            if os.path.isdir(path):
                found = rust_files(path)
                if not found:
                    raise Refused(None, "no .rs files under it")
                files.extend(found)
            elif os.path.isfile(path):
                files.append(path)
            else:
                raise Refused(None, "no such file or directory")
        except Refused as e:
            problems.append(f"{path}: {e}")
    for path in files:
        if any(c in path for c in AMBIGUOUS):
            problems.append(f"{path!r}: {ambiguous}")
    if not problems and len(files) < args.min_files:
        problems.append(f"only {len(files)} files to scan, fewer than {args.min_files}: the paths look wrong")

    hits, exempted = [], {}
    if not problems:
        for path in files:
            try:
                found, by = scan_file(path, pattern, allow.get(path, []))
                hits.extend((path, n, code) for n, code in found)
                exempted.update(((path, sub), lines) for sub, lines in by.items())
            except Refused as e:
                where = f"{path}:{line_of(path, e.offset)}" if e.offset is not None else path
                problems.append(f"{where}: {e}")
            except (OSError, UnicodeDecodeError) as e:
                problems.append(f"{path}: {e}")
    if problems:
        for p in problems:
            print(f"host-boundary-scan: {p}", file=sys.stderr)
        return 2
    for path, n, code in hits:
        print(f"{path}:{n}:{code}")
    stale = 0
    for key, (entry, want) in pinned.items():
        got = exempted.get(key, 0)
        if got == 0:
            print(f"{entry}: allowlist entry exempts nothing; remove it")
        elif got != want and key[1] != "*":
            lines = "line" if got == 1 else "lines"
            print(f"{entry}: allowlist entry exempts {got} {lines}, not {want}: review each and update its count")
        else:
            continue
        stale += 1
    if hits or stale:
        return 1
    print(len(files))
    return 0


if __name__ == "__main__":
    sys.exit(main())
