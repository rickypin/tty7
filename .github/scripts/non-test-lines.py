#!/usr/bin/env python3
"""Print the lines of Rust source files that lie outside test-only items.

Usage: non-test-lines.py FILE...

For each FILE, prints `FILE:LINE:TEXT` for every line that is not wholly
inside a top-level item gated on `cfg(test)` (or `cfg(all(..., test, ...))`),
and nothing for a file whose inner attributes say `#![cfg(test)]`.
`check-host-boundary.sh` greps this instead of the raw files, so production
code is scanned wherever it sits — before, between or after test modules.

It tokenizes rather than matching lines, because what decides where an item
ends — braces, semicolons — is only structure outside comments, strings, raw
strings and char literals; a line-based guess can be led past production code
by a `}` in a raw string, or a `} // tests` comment. Lines are kept unless
every character on them is inside a test-only item, so a line shared with
production code is always scanned.

Exits 2, naming the file and line, on input it cannot tokenize or delimit (an
unterminated literal or comment, an unbalanced closer, an attribute with no
item): skipping to a guessed end could hide production code.
"""

import bisect
import re
import sys

TOKEN = re.compile(
    r"""
      (?P<ws>\s+)
    | (?P<line_comment>//[^\n]*)
    | (?P<block_comment>/\*)
    | (?P<raw_str>(?:br|cr|r)(?P<hashes>\#*)")
    | (?P<str>[bc]?")
    | (?P<char>b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]{1,6}\}|.)|[^\\'\n])')
    | (?P<lifetime>'(?:r\#)?[^\W\d]\w*)
    | (?P<ident>(?:r\#)?[^\W\d]\w*)
    | (?P<number>\d\w*)
    | (?P<punct>.)
    """,
    re.VERBOSE | re.DOTALL,
)
OPEN, CLOSE = set("([{"), set(")]}")
STRING_BODY = re.compile(r'(?:[^"\\]|\\.)*"', re.DOTALL)
BLOCK_COMMENT_PART = re.compile(r"/\*|\*/")


class Refused(Exception):
    def __init__(self, offset, message):
        super().__init__(message)
        self.offset = offset


def tokenize(src):
    """(text, start, end) for every token that is not whitespace or a comment.
    Literals come back as the placeholder text `<lit>`."""
    tokens = []
    pos, n = 0, len(src)
    while pos < n:
        m = TOKEN.match(src, pos)
        kind = m.lastgroup
        if kind == "hashes":  # the named group nested inside raw_str
            kind = "raw_str"
        start, pos = pos, m.end()
        if kind in ("ws", "line_comment"):
            continue
        if kind == "block_comment":
            depth = 1
            while depth:
                part = BLOCK_COMMENT_PART.search(src, pos)
                if not part:
                    raise Refused(start, "block comment never closes")
                depth += 1 if part.group() == "/*" else -1
                pos = part.end()
            continue
        if kind == "raw_str":
            close = '"' + m.group("hashes")
            end = src.find(close, pos)
            if end < 0:
                raise Refused(start, "raw string never closes")
            pos = end + len(close)
            tokens.append(("<lit>", start, pos))
        elif kind == "str":
            body = STRING_BODY.match(src, pos)
            if not body:
                raise Refused(start, "string literal never closes")
            pos = body.end()
            tokens.append(("<lit>", start, pos))
        elif kind in ("char", "number"):
            tokens.append(("<lit>", start, pos))
        else:  # lifetime, ident, punct
            tokens.append((m.group(), start, pos))
    return tokens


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
    """True when a cfg predicate can only hold under `cfg(test)`: `test`
    itself, or an `all(...)` with such an argument. `any(...)` and `not(...)`
    are production code somewhere, so they are not."""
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
    """(start, end) character ranges of the top-level test-only items, from
    their first attribute to their last token; or None when an inner
    attribute makes the whole file test-only."""
    spans = []
    i, n = 0, len(tokens)

    def text(k):
        return tokens[k][0] if k < n else None

    while i < n:
        item_start = None
        test_only = False
        attributes = 0
        # Attributes: `#[...]`, or `#![...]` for the enclosing module.
        while text(i) == "#" and (text(i + 1) == "[" or (text(i + 1) == "!" and text(i + 2) == "[")):
            inner = text(i + 1) == "!"
            k = i + (3 if inner else 2)
            depth, body = 1, []
            while k < n and depth:
                t = text(k)
                depth += t in OPEN
                depth -= t in CLOSE
                if depth:
                    body.append(t)
                k += 1
            if depth:
                raise Refused(tokens[i][1], "attribute never closes")
            if inner:
                if attribute_is_test_only(body):
                    return None
            else:
                if item_start is None:
                    item_start = tokens[i][1]
                attributes += 1
                test_only = test_only or attribute_is_test_only(body)
            i = k
        if i >= n:
            if attributes:
                raise Refused(item_start, "file ends on an attribute with no item")
            break
        if item_start is None:
            item_start = tokens[i][1]
        # The item runs to a `;` at depth 0, or to the `}` closing a
        # depth-0 group — extended to a `;` right after it (`use a::{b};`,
        # `const S: T = T { .. };`) or through a method call or `?` on it.
        depth, j = 0, i
        while True:
            if j >= n:
                raise Refused(tokens[i][1], "item never ends")
            t = text(j)
            if t in OPEN:
                depth += 1
            elif t in CLOSE:
                depth -= 1
                if depth < 0:
                    raise Refused(tokens[j][1], f"unbalanced `{t}`")
                if depth == 0 and t == "}":
                    following = text(j + 1)
                    if following == ";":
                        j += 1
                        break
                    if following not in (".", "?"):
                        break
            elif t == ";" and depth == 0:
                break
            j += 1
        if test_only:
            spans.append((item_start, tokens[j][2]))
        i = j + 1
    return spans


def kept_lines(path):
    with open(path, encoding="utf-8") as f:
        src = f.read()
    spans = test_spans(tokenize(src))
    lines = src.split("\n")
    if src.endswith("\n"):
        lines.pop()
    if spans is None:
        return
    starts = [s for s, _ in spans]
    offset = 0
    for number, line in enumerate(lines, 1):
        stripped = line.strip()
        first = offset + (len(line) - len(line.lstrip()))
        last = first + len(stripped) - 1
        offset += len(line) + 1
        if stripped:
            k = bisect.bisect_right(starts, first) - 1
            if k >= 0 and spans[k][0] <= first and last < spans[k][1]:
                continue
        yield number, line


def line_of(path, offset):
    with open(path, encoding="utf-8") as f:
        return f.read(offset).count("\n") + 1


def main(paths):
    out = sys.stdout
    failed = False
    for path in paths:
        try:
            for number, line in kept_lines(path):
                out.write(f"{path}:{number}:{line}\n")
        except Refused as e:
            print(f"{path}:{line_of(path, e.offset)}: {e}", file=sys.stderr)
            failed = True
        except (OSError, UnicodeDecodeError) as e:
            print(f"{path}: {e}", file=sys.stderr)
            failed = True
    out.flush()
    return 2 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
