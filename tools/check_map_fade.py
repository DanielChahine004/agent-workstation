#!/usr/bin/env python3
"""Fail when a part inside a Map box or figure could animate while the box is born, or a `.ent *` rule comes back.

web/map.js gives a new element the class `ent` for one frame, and `.mn.ent :is(<parts>)` turns the transitions of a new box's
parts off. The parts are named because `.ent *` makes Chrome restyle every element of every subtree that loses .ent
(commit d674560). So: a part inside `.mn` with a CSS transition must be in that list; nothing inside `.mws` may have one.

Read: every CSS string map.js puts into a style element (`textContent =`, `+=`, and a joined array of strings).
A rule with a transition is decided by its selector: `.mn ...` is inside a box, `.mws ...` inside a figure; a selector naming
neither must be in OUTSIDE or INSIDE_MN below, else it fails. A transition written anywhere else in map.js fails unless its
line is in SCRIPT_SET. CSS in other files (web/index.html) is not read.
Usage: check_map_fade.py [FILE] (default: web/map.js next to tools/).
Exit 0 clean, 1 hits (file:line: selector: why), 2 something could not be read."""
import re
import sys
from pathlib import Path
from typing import Iterator, NamedTuple, NewType

from check_root_has import CSS_TOKEN, STYLE_MADE, STYLE_NAMED, Line, Unreadable, line_at, split_top

Selector = NewType("Selector", str)  # one selector of a rule, comments out, spaces single
Pos = NewType("Pos", int)            # offset in the script

# Selectors with a transition that name neither .mn nor .mws: where the element is, and why the list need not hold it.
OUTSIDE: dict[Selector, str] = {
    Selector("#sec-map .cap"): "captions are appended to the #map-caps layer, not into a box or figure",
    Selector("#sec-map .me"): "edge paths are appended to the edge and band layers, not into a box or figure",
}
# The same, but the element is inside a .mn box: its class must be in the list.
INSIDE_MN: dict[Selector, str] = {
    Selector("#sec-map .mdesk .mchair"): "draw() builds the desk (.mdesk) inside an agent's .mn box",
}
# Lines of map.js that set a transition from script, and why the list need not cover it.
SCRIPT_SET: dict[str, str] = {
    'p.style.transition = "d .5s ease, opacity .5s, stroke-width .5s";': "p is an edge path in an edge layer, not in a box or figure",
}

TEMPLATE = re.compile(r"`((?:\\.|[^`\\])*)`")
SET_ELSEWHERE = re.compile(r"""(?<![\w-])transition(?:-[a-z]+)?["']?\s*:|style\s*\.\s*transition\w*\s*=|setProperty\(\s*["'`]transition""")
SPACE = " \t\r\n\f"


class Span(NamedTuple):
    """The inside of one string literal of the script that holds CSS."""
    start: Pos
    end: Pos


class Rule(NamedTuple):
    """One selector of a style rule and the declarations of that rule."""
    line: Line
    selector: Selector
    declarations: tuple[str, ...]


class Hit(NamedTuple):
    """One thing wrong."""
    line: Line
    what: str
    why: str


def style_sheets(js: str) -> list[list[Span]]:
    """For each style element the script makes, the string literals that together are its CSS, in order."""
    names: list[str] = []
    for made in STYLE_MADE.finditer(js):
        named = STYLE_NAMED.search(js, 0, made.start())
        if not named:
            raise Unreadable(f"line {line_at(js, made.start())}: a style element is made without `name = document.createElement(...)`")
        names.append(named[1])
    if not names:
        raise Unreadable("no style element found")
    sheets: list[list[Span]] = []
    for name in sorted(set(names)):
        for put in re.finditer(rf"(?<![\w$.]){re.escape(name)}\.textContent\s*\+?=\s*", js):
            where = f"line {line_at(js, put.start())}"
            literal = TEMPLATE.match(js, put.end())
            if literal:
                sheets.append([Span(Pos(literal.start(1)), Pos(literal.end(1)))])
                continue
            variable = re.compile(r"([A-Za-z_$][\w$]*)\s*;").match(js, put.end())
            if not variable:
                raise Unreadable(f"{where}: CSS is put into a style element as neither a template string nor a variable")
            array = re.search(rf"const {re.escape(variable[1])} = \[\n(.*?)\n\s*\]\.join\(", js, re.S)
            if not array:
                raise Unreadable(f"{where}: no `const {variable[1]} = [ ... ].join(` found, so its CSS cannot be read")
            spans = [Span(Pos(m.start(1)), Pos(m.end(1))) for m in TEMPLATE.finditer(js, array.start(1), array.end(1))]
            if not spans:
                raise Unreadable(f"{where}: the array `{variable[1]}` holds no template string")
            sheets.append(spans)
    if not sheets:
        raise Unreadable("no CSS is put into any style element")
    return sheets


def css_text(js: str, spans: list[Span]) -> str:
    """The script with all but the spans blanked, so CSS lines keep their numbers. `${...}` becomes the name __built."""
    out, at = [], 0
    for span in spans:
        out.append(re.sub(r"[^\n]", " ", js[at:span.start]))
        out.append(re.sub(r"\$\{[^{}]*\}", "__built", js[span.start:span.end]))
        at = span.end
    text = "".join(out)
    if "${" in text:
        raise Unreadable(f"line {line_at(js, spans[0].start)}: a ${{...}} nests braces; write the CSS out")
    return text


def rules(css: str) -> Iterator[Rule]:
    """Every selector of every style rule with the declarations of its block; @keyframes steps are not style rules."""
    stack: list[tuple[str, Line, list[str]]] = []  # per open brace: prelude, its line, declarations
    piece: list[str] = []
    start = 0

    def declaration() -> None:
        text = "".join(piece).strip()
        if text and stack:
            stack[-1][2].append(text)

    for token in CSS_TOKEN.finditer(css):
        t = token[0]
        if t == "/*":
            raise Unreadable(f"line {line_at(css, token.start())}: a CSS comment is never closed")
        if t.startswith("/*"):
            piece.append("\n" * t.count("\n") or " ")
            continue
        if t not in "{};":
            piece.append(t)
            continue
        if t == "{":
            prelude = "".join(piece)
            lead = len(prelude) - len(prelude.lstrip())
            stack.append((prelude, Line(line_at(css, start) + prelude.count("\n", 0, lead)), []))
        else:
            declaration()
            if t == "}":
                if not stack:
                    raise Unreadable(f"line {line_at(css, token.start())}: a `}}` closes nothing")
                prelude, line, declarations = stack.pop()
                head = prelude.strip()
                if not head.startswith("@") and not any(p.strip().startswith("@keyframes") for p, _, _ in stack):
                    first = len(prelude) - len(prelude.lstrip())
                    for at, one in split_top(prelude, ","):
                        lead = at + len(one) - len(one.lstrip())
                        yield Rule(Line(line + prelude.count("\n", first, lead)), Selector(" ".join(one.split())), tuple(declarations))
        piece, start = [], token.end()
    if stack:
        raise Unreadable(f"{len(stack)} `{{` never closed")


def compounds(selector: str) -> list[str]:
    """The compound selectors, outermost first; combinators are dropped."""
    return [c.strip() for _, c in split_top(selector, SPACE + ">+~")]


def outer(compound: str) -> str:
    """The compound without anything in () or []."""
    out, depth = [], 0
    for token in CSS_TOKEN.finditer(compound):
        t = token[0]
        if t in "([":
            depth += 1
        elif t in ")]":
            depth -= 1
        elif depth == 0:
            out.append(t)
    return "".join(out)


def classes(compound: str) -> set[str]:
    """The classes the compound itself requires."""
    return set(re.findall(r"\.([\w-]+)", outer(compound)))


def arguments(compound: str, pseudo: str) -> list[str] | None:
    """The choices of the first `pseudo(...)` in the compound, or None when it has none."""
    at = compound.find(pseudo + "(")
    if at < 0:
        return None
    depth, begin = 0, at + len(pseudo)
    for token in CSS_TOKEN.finditer(compound, begin):
        depth += {"(": 1, ")": -1}.get(token[0], 0)
        if depth == 0:
            return [p.strip() for _, p in split_top(compound[begin + 1:token.start()], ",")]
    raise Unreadable(f"{compound}: a `(` is never closed")


def universal(compound: str) -> bool:
    """True when the compound names no element type, class or id, also inside :is() and :where()."""
    plain = outer(compound)
    if re.match(r"[A-Za-z]", plain) or re.search(r"[.#][\w-]", plain):
        return False
    for pseudo in (":is", ":where"):
        choices = arguments(compound, pseudo)
        if choices is not None:
            return any(universal(compounds(c)[-1]) for c in choices)
    return True


def moves(declaration: str) -> bool:
    """True for a declaration that gives a transition (not `none`)."""
    name, _, value = declaration.partition(":")
    return name.strip().lower().startswith("transition") and value.replace("!important", "").strip().lower() != "none"


def stops(rule: Rule) -> bool:
    """True when the rule declares `transition: none !important`."""
    return any(re.fullmatch(r"transition\s*:\s*none\s*!important", d) for d in rule.declarations)


def why_wrong(rule: Rule, listed: set[str]) -> str | None:
    """Why a rule that gives a transition can animate a part of a new box or figure, or None."""
    parts = compounds(rule.selector)
    named = [classes(c) for c in parts]
    subject = named[-1]
    in_figure = any("mws" in c for c in named)
    in_box = any("mn" in c for c in named)
    if len(split_top(rule.selector, "+~")) > 1:
        return "a sibling combinator: whether it is inside a box cannot be told"
    if subject & {"mn", "mws"}:
        return None  # the box or figure itself: `.mn.ent` / `.mws.ent` stop it
    if in_figure:
        return "a part inside a figure (.mws) has a transition; `.mws.ent` stops only the figure itself"
    if not in_box and rule.selector in OUTSIDE:
        return None
    if not in_box and rule.selector not in INSIDE_MN:
        return "cannot tell whether this is inside .mn or .mws: write `.mn ` in the selector, or add it to an allow-list in this check"
    if subject & listed:
        return None
    return "a part inside a box (.mn) has a transition and is missing from the `.mn.ent :is(...)` list"


def check(js: str) -> tuple[list[Hit], int]:
    """All hits in the script, and how many rules with a transition were read."""
    sheets = style_sheets(js)
    every = [r for spans in sheets for r in rules(css_text(js, spans))]
    listed: set[str] = set()
    box_stopped, figure_stopped = False, False
    for r in every:
        if not stops(r):
            continue
        parts = compounds(r.selector)
        if classes(parts[-1]) == {"mn", "ent"}:
            box_stopped = True
        if classes(parts[-1]) == {"mws", "ent"}:
            figure_stopped = True
        if len(parts) > 1 and classes(parts[-2]) == {"mn", "ent"}:
            for choice in arguments(parts[-1], ":is") or []:
                if re.fullmatch(r"\.[\w-]+", choice):
                    listed.add(choice[1:])
    hits: list[Hit] = []
    for present, name in ((box_stopped, ".mn.ent"), (figure_stopped, ".mws.ent")):
        if not present:
            hits.append(Hit(Line(1), name, "no `" + name + " { transition: none !important }` rule: a new one would animate"))
    moving = 0
    for r in every:
        parts = compounds(r.selector)
        if any(classes(c) & {"ent", "exit"} for c in parts[:-1]) and universal(parts[-1]):
            hits.append(Hit(r.line, r.selector, "a rule on every element under .ent/.exit restyles whole subtrees; name the parts"))
        if not any(moves(d) for d in r.declarations):
            continue
        moving += 1
        if any(moves(d) and "!important" in d for d in r.declarations):
            hits.append(Hit(r.line, r.selector, "a transition marked !important can beat the `transition: none` of a new box"))
        why = why_wrong(r, listed)
        if why:
            hits.append(Hit(r.line, r.selector, why))
    spans = [s for sheet in sheets for s in sheet]
    for found in SET_ELSEWHERE.finditer(js):
        if any(s.start <= found.start() < s.end for s in spans):
            continue
        begin, end = js.rfind("\n", 0, found.start()) + 1, js.find("\n", found.start())
        text = js[begin:end if end >= 0 else len(js)].strip()
        if text not in SCRIPT_SET:
            hits.append(Hit(line_at(js, found.start()), text[:120], "a transition set outside the style sheets; allow it in this check with a reason if it is not in a box or figure"))
    if not moving:
        raise Unreadable("no rule with a transition found")
    return hits, moving


def main(args: list[str]) -> int:
    """Check one script and print what is wrong."""
    path = Path(args[0]) if args else Path(__file__).resolve().parent.parent / "web" / "map.js"
    try:
        hits, moving = check(path.read_text(encoding="utf-8"))
    except (Unreadable, OSError) as e:
        print(f"check_map_fade: {path}: {e}", file=sys.stderr)
        return 2
    for h in hits:
        print(f"{path}:{h.line}: {h.what}: {h.why}")
    if hits:
        print(f"check_map_fade: {len(hits)} problem(s); a new Map box would animate its parts, or fade-in restyles whole subtrees")
        return 1
    print(f"check_map_fade: {moving} selectors with a transition read, each covered")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
