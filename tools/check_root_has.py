#!/usr/bin/env python3
"""Fail on a CSS `:has()` applied to the root: html, body or :root, alone or with classes, attributes and pseudos.

The browser re-checks such a rule after every DOM change and restyles the whole page (commit b4a9a35: a tap took 592 ms, 354 ms
without three of them). Set an attribute on <html> from the script instead. `:has()` below the root (`html .card:has(img)`) is fine.

Read: <style> blocks of .html files, .css files, and in .js files and <script> blocks the template string given to the
textContent of each createElement("style"). A style element filled any other way is an error, not skipped.
Usage: check_root_has.py [PATH ...] (files, or folders searched at any depth; default: web and apps next to tools/).
Exit 0 clean, 1 hits (file:line: selector), 2 something could not be read."""
import re
import sys
from pathlib import Path
from typing import Iterator, NamedTuple, NewType

Line = NewType("Line", int)  # 1-based line of the file


class Css(NamedTuple):
    """One piece of CSS and the file line it starts on."""
    text: str
    line: Line


class Hit(NamedTuple):
    """One selector with `:has()` on the root."""
    path: Path
    line: Line
    selector: str


class Unreadable(Exception):
    """CSS that exists but cannot be read by this check, or nothing to check."""


HTML_PART = re.compile(r"<!--.*?-->|<(script|style)\b[^>]*>(.*?)</\1\s*>|<(?:!--|script\b|style\b)", re.S | re.I)
STYLE_MADE = re.compile(r"""createElement\(\s*["'`]style["'`]\s*\)""", re.I)
STYLE_NAMED = re.compile(r"(?<![\w$.])([A-Za-z_$][\w$]*)\s*=\s*document\s*\.\s*$")
TEMPLATE = r"(?<![\w$.]){name}\.textContent\s*=\s*(?:String\.raw\s*)?`((?:\\.|[^`\\])*)`"
CSS_TOKEN = re.compile(r"""/\*.*?\*/|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|\\.|/\*|.""", re.S)
ROOT = re.compile(r"(?:\*?\|)?(?:(?:html|body)(?![\w-])|:root(?![\w-]))", re.I)


def line_at(text: str, pos: int, first: Line = Line(1)) -> Line:
    """The file line of position pos in a text that starts on line first."""
    return Line(first + text.count("\n", 0, pos))


def css_of_js(js: str, first: Line) -> Iterator[Css]:
    """The CSS template string of each style element a script makes."""
    for made in STYLE_MADE.finditer(js):
        where = f"line {line_at(js, made.start(), first)}"
        named = STYLE_NAMED.search(js, 0, made.start())
        if not named:
            raise Unreadable(f"{where}: a style element is made without `name = document.createElement(...)`, so its CSS cannot be found")
        template = re.compile(TEMPLATE.format(name=re.escape(named[1]))).search(js, made.end())
        if not template:
            raise Unreadable(f"{where}: no `{named[1]}.textContent = `...`` template string follows, so its CSS cannot be read")
        # a ${value} inside a declaration does not change any selector; one that holds braces cannot be followed
        text = re.sub(r"\$\{[^{}]*\}(?!\s*\{)", "0", template[1])
        if "${" in text:
            raise Unreadable(f"{where}: the CSS template builds a selector or nests braces in ${{...}}; write the selector out")
        yield Css(text, line_at(js, template.start(1), first))


def css_of(path: Path) -> list[Css]:
    """The pieces of CSS in one .css, .js or .html file."""
    text = path.read_text(encoding="utf-8")
    if path.suffix == ".css":
        return [Css(text, Line(1))]
    if path.suffix == ".js":
        return list(css_of_js(text, Line(1)))
    found: list[Css] = []
    for part in HTML_PART.finditer(text):
        if part[1] is None:
            if part[0].startswith("<!--") and part[0].endswith("-->"):
                continue
            raise Unreadable(f"line {line_at(text, part.start())}: {part[0]} is never closed")
        line = line_at(text, part.start(2))
        found += [Css(part[2], line)] if part[1].lower() == "style" else css_of_js(part[2], line)
    return found


def split_top(selector: str, separators: str) -> list[tuple[int, str]]:
    """Cut at the separator characters outside (), [] and strings: (offset, piece) for each non-empty piece."""
    pieces, depth, start = [], 0, 0
    for token in CSS_TOKEN.finditer(selector):
        t = token[0]
        if t in "([":
            depth += 1
        elif t in ")]":
            depth -= 1
        elif depth == 0 and len(t) == 1 and t in separators:
            pieces.append((start, selector[start:token.start()]))
            start = token.end()
    pieces.append((start, selector[start:]))
    return [(at, p) for at, p in pieces if p.strip()]


def is_root(compound: str) -> bool:
    """html, body or :root, also as a choice inside a leading :is() or :where()."""
    if ROOT.match(compound):
        return True
    group = re.match(r":(?:is|where)\((.*)\)", compound, re.I | re.S)
    return bool(group) and any(is_root(p.strip()) for _, p in split_top(group[1], ","))


def root_has(selector: str, under_root: bool) -> bool:
    """True when a compound of the leading run of root compounds holds :has(. under_root: `&` stands for a root."""
    for _, compound in split_top(selector, " \t\r\n\f>+~"):
        if not (is_root(compound) or (under_root and compound.startswith("&"))):
            return False
        if ":has(" in compound.lower():
            return True
    return False


def selectors(css: Css) -> Iterator[tuple[Line, str, bool]]:
    """Each selector of each rule: (line, selector without comments, whether the enclosing rule names the root alone)."""
    open_blocks: list[bool] = []  # per open brace: does `&` inside it stand for a root
    prelude: list[str] = []
    start = 0
    for token in CSS_TOKEN.finditer(css.text):
        t = token[0]
        if t == "/*":
            raise Unreadable(f"line {line_at(css.text, token.start(), css.line)}: a CSS comment is never closed")
        if t.startswith("/*"):
            prelude.append("\n" * t.count("\n") or " ")
        elif t == "{":
            text = "".join(prelude)
            under = bool(open_blocks) and open_blocks[-1]
            if not text.strip().startswith("@"):
                under_here = False
                for at, piece in split_top(text, ","):
                    lead = at + len(piece) - len(piece.lstrip())
                    yield Line(line_at(css.text, start, css.line) + text.count("\n", 0, lead)), " ".join(piece.split()), under
                    parts = split_top(piece.strip(), " \t\r\n\f>+~")
                    under_here = under_here or all(is_root(c) for _, c in parts)
                under = under_here
            open_blocks.append(under)
            prelude, start = [], token.end()
        elif t in "};":
            if t == "}":
                if not open_blocks:
                    raise Unreadable(f"line {line_at(css.text, token.start(), css.line)}: a `}}` closes nothing")
                open_blocks.pop()
            prelude, start = [], token.end()
        else:
            prelude.append(t)
    if open_blocks:
        raise Unreadable(f"CSS from line {css.line}: {len(open_blocks)} `{{` never closed")


def files_of(path: Path) -> list[Path]:
    """The path itself, or every .html, .css and .js file under it."""
    if path.is_file():
        return [path]
    if not path.is_dir():
        raise Unreadable(f"{path}: no such file or folder")
    return sorted(p for p in path.rglob("*") if p.suffix in (".html", ".css", ".js") and p.is_file())


def check(paths: list[Path]) -> tuple[list[Hit], int]:
    """All hits under the paths, and how many selectors were read."""
    hits: list[Hit] = []
    read = 0
    for file in [f for p in paths for f in files_of(p)]:
        try:
            for css in css_of(file):
                for line, selector, under_root in selectors(css):
                    read += 1
                    if root_has(selector, under_root):
                        hits.append(Hit(file, line, selector))
        except Unreadable as e:
            raise Unreadable(f"{file}: {e}") from e
    if not read:
        raise Unreadable(f"no CSS rule found under: {', '.join(map(str, paths))}")
    return hits, read


def main(args: list[str]) -> int:
    repo = Path(__file__).resolve().parent.parent
    paths = [Path(a) for a in args] or [repo / "web", repo / "apps"]
    try:
        hits, read = check(paths)
    except Unreadable as e:
        print(f"check_root_has: {e}", file=sys.stderr)
        return 2
    for h in hits:
        print(f"{h.path}:{h.line}: {h.selector}")
    if hits:
        print(f"check_root_has: {len(hits)} selector(s) put :has() on the root, which restyles the whole page on every change; "
              "set an attribute on <html> from the script instead")
        return 1
    print(f"check_root_has: {read} selectors read, none puts :has() on the root")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
