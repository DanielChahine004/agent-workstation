#!/usr/bin/env python3
"""Fail on silent fallbacks in Rust source: a pattern that turns an error or a missing value into a default.

Forms caught (spacing and line breaks between tokens do not matter): unwrap_or*, map_or*, or_else, is_ok, is_err, `let _ =`, `let _name =`,
`_ = expr;`, drop(..), any `.ok()` (but not `.ok().ok_or..`), `if let Ok/Err`, `let Ok(..) = .. else`, `let Some(..) = .. else {return <default>}`, `drop(<call>)`,
`if let Some(..) {..} else {<default or nothing>}`, every `Err(e) =>` arm and `if let Err(e)` block that does not use `e` (or binds `_`),
`_ =>` and `None =>` arms that yield a default value (not `None => None`), `.flatten()`, `filter_map(Result::ok)`.
A hit is allowed only if its line, or the comment-only line above, carries a real comment `// fallback: <reason>` of at least
4 different words (text inside a string literal is not a comment). Code inside `#[cfg(test)]` items is not checked: the item runs from
the attribute to its closing brace, or to its `;` for a one-line item, so code after a one-line item is checked.
Usage: check_fallbacks.py [SRC_DIR ...] (default: src next to tools/). Exit 0 clean, 1 hits (file:line: text), 2 bad usage."""
import re
import sys
from pathlib import Path

# Spacing between tokens is free in Rust, so every pattern allows whitespace (also line breaks) where Rust does, and the scan runs over the
# whole source with strings and comments blanked, then maps each match to its line.
S = r"\s*"
DEFAULT = r"(?:-?\d[\w.]*|None|String::new\(\)|Vec::new\(\)|vec!\[\]|Default::default\(\)|\"\")"  # a value that stands in for the missing one
PATTERNS = [
    r"unwrap_or_default", r"\bunwrap_or\b", r"\bunwrap_or_else\b", r"\bmap_or\b", r"\bmap_or_else\b", r"\bor_else\s*\(\s*\|\s*(?:_\w*)?\s*\|\s*Ok\b", r"\bis_ok\b", r"\bis_err\b",
    r"\blet\s+_\s*=(?![=>])", r"\blet\s+_\w+\s*(?::[^=;]*)?=(?![=>])(?![^;]*(?:\?|\.\s*expect\s*\(|\.\s*unwrap\s*\())", r"(?:^|[;{}])\s*_\s*=(?![=>])", r"\bdrop\s*\(\s*[^()]*\w\s*\(", r"\b(?:if|while)\s+let\s+Ok\s*\(", r"\b(?:if|while)\s+let\s+Err\s*\(\s*(?:_\w*|\.\.)\s*\)",
    r"\blet\s+Ok\s*\([^;]*?\belse\b", r"\.\s*flatten\s*\(\s*\)", r"filter_map\s*\(\s*Result\s*::\s*ok", r"\bResult\s*::\s*ok\b",
    r"\.\s*ok\s*\(\s*\)(?!\s*\.\s*ok_or)",
    rf"\blet\s+(?:Some|Err)\s*\([^;]*?\)\s*=[^;]*?\belse\s*\{{\s*return\s+{DEFAULT}\s*;?\s*\}}",
]
HIT = re.compile("|".join(PATTERNS))
# a `_ =>` or `None =>` arm that yields a default value, in a match that also has an `Ok(..)`, `Err(..)` or `Some(..)` arm: the error or the
# absence is swallowed (a plain mapping of names to values has no such arm)
DEFAULT_ARM = re.compile(rf"\b_\s*=>\s*{DEFAULT}\s*[,}}]|\bNone\s*=>\s*(?!None\b){DEFAULT}\s*[,}}]")
VALUE_ARM = re.compile(r"\b(?:Ok|Err|Some)\s*\([^=;{}]*\)\s*(?:if\b[^=]*)?=>")
# an else block that only yields a default value or skips: the error or absence is swallowed
TRIVIAL = re.compile(r"(?:return\s+)?(?:None|Ok\(\(\)\)|false|true|-?\d[\w.]*|String::new\(\)|Vec::new\(\)|vec!\[\]|Default::default\(\)|continue|break|return|\(\))?;?")
IFSOME = re.compile(r"\bif\s+let\s+Some\s*\(")
# an `Err` arm or `if let Err(e)` block swallows the error when it binds no name (`_`, `_e`, `..`) or never uses the name it binds; a
# pattern that names one error (`Err(Errno::INTR)`) is a deliberate match, not a swallow
IFLET_ERR = re.compile(r"\b(?:if|while)\s+let\s+Err\s*\(\s*([a-z]\w*)\s*\)[^{;]*\{")
ERR_PAT = re.compile(r"\bErr\s*\(\s*(_\w*|\.\.|[a-z]\w*)\s*\)\s*(?:if\b[^=]*)?=>")
CFG_TEST = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
NOTE = re.compile(r"//\s*fallback:\s*(.*)")
MIN_WORDS = 4


def lex(text: str):
    """Split Rust source into (code, comments): same length as text, strings/chars/comments blanked in code, only comments kept in comments."""
    n = len(text)
    code = list(text)
    com = [" " if c != "\n" else "\n" for c in text]
    i = 0

    def blank(a, b, to_comment):
        for k in range(a, b):
            if text[k] != "\n":
                code[k] = " "
                if to_comment:
                    com[k] = text[k]

    while i < n:
        c = text[i]
        if text.startswith("//", i):
            j = text.find("\n", i)
            j = n if j < 0 else j
            blank(i, j, True)
            i = j
        elif text.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth += 1
                    j += 2
                elif text.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j, True)
            i = j
        elif c == "r" and re.match(r'r#*"', text[i:i + 12]) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            h = len(re.match(r"r(#*)", text[i:]).group(1))
            end = text.find('"' + "#" * h, i + 2 + h)
            j = n if end < 0 else end + 1 + h
            blank(i, j, False)
            i = j
        elif c == '"':
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            blank(i, j + 1, False)
            i = j + 1
        elif c == "'":
            m = re.match(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^\\'])'", text[i:i + 14])
            if m:
                blank(i, i + m.end(), False)
                i += m.end()
            else:
                i += 1  # a lifetime
        else:
            i += 1
    return "".join(code), "".join(com)


def note_ok(comment_line: str) -> bool:
    """A real reason: at least 4 different words of 2 or more letters ("a a a a" is not one)."""
    m = NOTE.search(comment_line)
    if not m:
        return False
    words = {w.lower() for w in re.findall(r"[A-Za-z0-9]{2,}", m.group(1))}
    return len(words) >= MIN_WORDS


def match_end(code_t: str, i: int) -> int:
    """Index just after the bracket group that opens at code_t[i]."""
    depth = 0
    for k in range(i, len(code_t)):
        depth += code_t[k] in "{([" 
        depth -= code_t[k] in "})]"
        if depth == 0:
            return k + 1
    return len(code_t)


def enclosing_open(code_t: str, i: int):
    """Index of the `{` that encloses code_t[i], or None."""
    depth = 0
    for k in range(i - 1, -1, -1):
        c = code_t[k]
        if c in "})]":
            depth += 1
        elif c in "{([":
            if depth == 0:
                return k if c == "{" else None
            depth -= 1
    return None


def test_spans(code_t: str):
    """(start, end) of every item marked #[cfg(test)]: from the attribute to the item's closing brace, or to its `;`."""
    spans = []
    for m in CFG_TEST.finditer(code_t):
        k = m.end()
        while True:  # more attributes on the same item
            a = re.compile(r"\s*#\s*\[").match(code_t, k)
            if not a:
                break
            k = match_end(code_t, a.end() - 1)
        depth = 0
        while k < len(code_t):
            c = code_t[k]
            if c in "([":
                depth += 1
            elif c in ")]":
                depth -= 1
            elif c == "{" and depth == 0:
                k = match_end(code_t, k)
                break
            elif c == ";" and depth == 0:
                k += 1
                break
            k += 1
        spans.append((m.start(), k))
    return spans


def arm_span(code_t: str, i: int):
    """(start, end) of the match arm whose body starts at code_t[i]."""
    while i < len(code_t) and code_t[i].isspace():
        i += 1
    if code_t[i:i + 1] == "{":
        return i, match_end(code_t, i)
    depth, k = 0, i
    while k < len(code_t):
        c = code_t[k]
        if c in "{([":
            depth += 1
        elif c in "})]":
            if depth == 0:
                break
            depth -= 1
        elif c == "," and depth == 0:
            break
        k += 1
    return i, k


def err_arm_hits(code_t: str, text: str):
    """Start offsets of `Err(name) =>` arms and `if let Err(name) = .. {` blocks that never use the error."""
    for m in ERR_PAT.finditer(code_t):
        name, (a, b) = m.group(1), arm_span(code_t, m.end())
        # the body is searched with its strings: an inline format argument `{e}` uses the error
        if name.startswith("_") or name == ".." or not re.search(rf"\b{name}\b", text[a:b]):
            yield m.start()
    for m in IFLET_ERR.finditer(code_t):
        name, a = m.group(1), m.end() - 1
        if not re.search(rf"\b{name}\b", text[a:match_end(code_t, a)]):
            yield m.start()


def scan(path: Path):
    text = path.read_text()
    code_t, com_t = lex(text)
    code, com, orig = code_t.split("\n"), com_t.split("\n"), text.split("\n")
    line_of = lambda off: code_t.count("\n", 0, off) + 1
    hits = set()
    # if let Some(..) { .. } else: the matching close brace of the block is followed by `else`
    for m in IFSOME.finditer(code_t):
        j = code_t.find("{", m.end())
        if j < 0:
            continue
        k = match_end(code_t, j) - 1
        e = re.match(r"\s*else\s*\{", code_t[k + 1:k + 40])
        if e:
            body_start = k + 1 + e.end()
            body_end = code_t.find("}", body_start)
            if TRIVIAL.fullmatch(code_t[body_start:body_end].strip()):
                hits.add(line_of(m.start()))
    for m in HIT.finditer(code_t):
        hits.add(line_of(m.start()))
    for m in DEFAULT_ARM.finditer(code_t):
        a = enclosing_open(code_t, m.start())
        if a is not None and VALUE_ARM.search(code_t, a, m.start()):
            hits.add(line_of(m.start()))
    for off in err_arm_hits(code_t, text):
        hits.add(line_of(off))
    spans = test_spans(code_t)
    for n in sorted(hits):
        if any(line_of(a) <= n <= line_of(b - 1) for a, b in spans):
            continue
        above_ok = n > 1 and not code[n - 2].strip() and note_ok(com[n - 2])
        if not (note_ok(com[n - 1]) or above_ok):
            yield n, orig[n - 1].strip()


def main(argv):
    roots = [Path(a) for a in argv] or [Path(__file__).resolve().parent.parent / "src"]
    bad = total = 0
    for root in roots:
        files = sorted(root.rglob("*.rs"))
        if not files:
            print(f"check_fallbacks: no .rs files under {root}", file=sys.stderr)
            return 2
        for f in files:
            total += 1
            for n, text in scan(f):
                print(f"{f}:{n}: {text}")
                bad += 1
    print(f"check_fallbacks: {bad} unannotated hits in {total} files")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
