#!/usr/bin/env python3
"""Fail on dead code in the dashboard page: a script name nothing reads, or a CSS `#id` selector nothing creates.

Read together: web/index.html, web/map.js and apps/*/inject.js.
(a) `function NAME(`, `const NAME =` and `let NAME =` in the scripts whose NAME is nowhere else in those files (whole word, so
    an onclick="NAME()" attribute or `window.NAME` is a use). Names of one or two characters, destructuring and named function
    expressions are not looked at. A name that also appears in a comment or a string counts as used.
(b) `#id` in a selector of the page's CSS (read as tools/check_root_has.py reads it) with no `id="..."`, `.id = "..."`,
    `setAttribute("id", "...")`, `getElementById("...")` or `querySelector("#...")`, nor a template or `"prefix" +` that builds it.
ALLOW holds the true exceptions; an entry that no longer matches a hit in this repo is itself a failure.
Usage: check_dead_page.py [REPO] (default: the folder above tools/). Exit 0 clean, 1 hits (file:line: what), 2 something could not be read."""
import re
import sys
from pathlib import Path
from typing import NamedTuple, NewType

from check_root_has import CSS_TOKEN, HTML_PART, Line, Unreadable, css_of, line_at, selectors

Name = NewType("Name", str)  # a script name, or "#id" for a CSS id selector

ALLOW: dict[Name, str] = {}

DEFINITIONS = (
    # a function statement: after `=`, `(`, `,` or `:` it is an expression, whose own name nobody has to read
    re.compile(r"(?:^|[;{})]|\b(?:async|export))[ \t]*function\b[ \t]*\*?[ \t]*([A-Za-z_$][\w$]*)[ \t]*\(", re.M),
    re.compile(r"(?<![\w$.])(?:const|let)\s+([A-Za-z_$][\w$]*)\s*=(?![=>])"),
)
WORD = re.compile(r"[\w$]+")
ID_IN_SELECTOR = re.compile(r"#(-?[A-Za-z_][\w-]*)")
QUOTED = r"""(?:"([^"\n]*)"|'([^'\n]*)'|`([^`]*)`)"""
# each gives the id text, possibly with ${...}; the second group of patterns gives a selector that holds `#id`
MAKES_ID = (
    re.compile(r"(?<![\w\-\[.$])id=" + QUOTED),
    re.compile(r"(?<![\w\-\[.$])id=()()([A-Za-z_][\w-]*)(?=[\s>/])"),
    re.compile(r"\.id\s*=(?!=)\s*" + QUOTED),
    re.compile(r"""setAttribute\(\s*["']id["']\s*,\s*""" + QUOTED),
    re.compile(r"getElementById\(\s*" + QUOTED),
)
NAMES_ID = re.compile(r"(?:querySelector(?:All)?|\$)\(\s*" + QUOTED)
PREFIX_ID = re.compile(r"""(?:\.id\s*=(?!=)|getElementById\()\s*["']([\w-]+)["']\s*\+""")


class Source(NamedTuple):
    """One file of the page."""
    path: Path
    text: str


class Hit(NamedTuple):
    """One dead name."""
    path: Path
    line: Line
    name: Name


def sources(repo: Path) -> list[Source]:
    """The page's files; web/index.html and web/map.js must exist."""
    paths = [repo / "web" / "index.html", repo / "web" / "map.js", *sorted(repo.glob("apps/*/inject.js"))]
    for p in paths[:2]:
        if not p.is_file():
            raise Unreadable(f"{p}: no such file")
    return [Source(p, p.read_text(encoding="utf-8")) for p in paths]


def scripts(src: Source) -> list[tuple[str, Line]]:
    """The pieces of script in a file, each with the line it starts on."""
    if src.path.suffix == ".js":
        return [(src.text, Line(1))]
    return [(m[2], line_at(src.text, m.start(2))) for m in HTML_PART.finditer(src.text) if m[1] and m[1].lower() == "script"]


def unread_names(files: list[Source]) -> tuple[list[Hit], int]:
    """Defined names that occur only where they are defined, and how many definitions were read."""
    words: dict[str, int] = {}
    for src in files:
        for word in WORD.findall(src.text):
            words[word] = words.get(word, 0) + 1
    found: list[Hit] = []
    for src in files:
        for js, first in scripts(src):
            for pattern in DEFINITIONS:
                found += [Hit(src.path, line_at(js, m.start(1), first), Name(m[1])) for m in pattern.finditer(js)]
    defined: dict[Name, int] = {}
    for hit in found:
        defined[hit.name] = defined.get(hit.name, 0) + 1
    return [h for h in found if len(h.name) > 2 and words[h.name] == defined[h.name]], len(found)


def made_ids(files: list[Source]) -> tuple[set[str], list[re.Pattern[str]]]:
    """The ids the files write or look up: whole ones, and patterns for those built from a template or a prefix."""
    whole: set[str] = set()
    built: list[re.Pattern[str]] = []

    def add(text: str) -> None:
        parts = re.split(r"\$\{[^{}]*\}", text)
        if len(parts) == 1:
            whole.add(text)
        elif any(parts):  # `${x}` alone says nothing about which id it makes
            built.append(re.compile(".*".join(map(re.escape, parts))))

    for src in files:
        for pattern in MAKES_ID:
            for m in pattern.finditer(src.text):
                add(next((g for g in m.groups() if g), ""))
        for m in NAMES_ID.finditer(src.text):
            for named in re.findall(r"#((?:[\w-]|\$\{[^{}]*\})+)", next((g for g in m.groups() if g), "")):
                add(named)
        built += [re.compile(re.escape(m[1]) + ".*") for m in PREFIX_ID.finditer(src.text)]
    return whole, built


def unmade_ids(files: list[Source]) -> list[Hit]:
    """CSS id selectors whose id nothing creates or looks up."""
    whole, built = made_ids(files)
    hits: list[Hit] = []
    for src in files:
        try:
            for css in css_of(src.path):
                for line, selector, _ in selectors(css):
                    # strings and [attr] parts hold no id selector
                    bare = re.sub(r"\[[^\]]*\]", "", "".join(t for t in CSS_TOKEN.findall(selector) if t[0] not in "\"'"))
                    hits += [Hit(src.path, line, Name("#" + i)) for i in ID_IN_SELECTOR.findall(bare)
                             if i not in whole and not any(p.fullmatch(i) for p in built)]
        except Unreadable as e:
            raise Unreadable(f"{src.path}: {e}") from e
    return hits


def main(args: list[str]) -> int:
    own = Path(__file__).resolve().parent.parent
    repo = Path(args[0]).resolve() if args else own
    try:
        files = sources(repo)
        names, read = unread_names(files)
        hits = names + unmade_ids(files)
        if not read:
            raise Unreadable(f"no script definition found under {repo}")
    except Unreadable as e:
        print(f"check_dead_page: {e}", file=sys.stderr)
        return 2
    stale = sorted(set(ALLOW) - {h.name for h in hits}) if repo == own else []
    bad = sorted(h for h in hits if h.name not in ALLOW)
    for h in bad:
        print(f"{h.path.relative_to(repo)}:{h.line}: {h.name}")
    for name in stale:
        print(f"tools/check_dead_page.py: ALLOW entry {name} matches nothing; remove it")
    if bad or stale:
        print(f"check_dead_page: {len(bad)} dead name(s); remove the code, or add a true exception to ALLOW with its reason")
        return 1
    print(f"check_dead_page: {read} definitions read, nothing dead ({len(hits)} allowed)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
