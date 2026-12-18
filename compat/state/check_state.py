#!/usr/bin/env python3
"""Validate a state directory against compat/state/schemas. Stdlib only.

  python3 check_state.py STATE_DIR [--quiet]

Each file under STATE_DIR is matched to a kind by kinds.json (pattern: `<x>` = one path segment part, `*` = any run, no `/`).
json files: parsed and validated; jsonl: every line; text/lock/binary/sqlite: existence only (sqlite: opened and `calls` read).
Files that match no kind, and kinds of status scratch/legacy/outside-scope, are listed separately, never failed.
Exit 1 on any validation error or unreadable file. Reads only; prints no values (paths, JSON pointers and error kinds).
Validator subset: type, enum, required, properties, additionalProperties(bool|schema), items, minItems, maxItems, pattern, minimum.
"""
import json, re, sqlite3, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
TYPES = {"string": str, "integer": int, "number": (int, float), "boolean": bool, "object": dict, "array": list, "null": type(None)}


def _is(v, t):
    if t == "integer":
        return isinstance(v, int) and not isinstance(v, bool)
    if t == "number":
        return isinstance(v, (int, float)) and not isinstance(v, bool)
    return isinstance(v, TYPES[t])


def validate(v, s, ptr=""):
    """List of (json pointer, message); messages never contain the value."""
    errs = []
    if "type" in s:
        ts = s["type"] if isinstance(s["type"], list) else [s["type"]]
        if not any(_is(v, t) for t in ts):
            return [(ptr or "/", f"expected {'|'.join(ts)}, got {type(v).__name__}")]
    if "enum" in s and v not in s["enum"]:
        errs.append((ptr or "/", "not in enum"))
    if isinstance(v, str) and "pattern" in s and not re.search(s["pattern"], v):
        errs.append((ptr or "/", "does not match pattern"))
    if isinstance(v, (int, float)) and not isinstance(v, bool) and "minimum" in s and v < s["minimum"]:
        errs.append((ptr or "/", "below minimum"))
    if isinstance(v, dict):
        for k in s.get("required", []):
            if k not in v:
                errs.append((ptr or "/", f"missing required key {k!r}"))
        props, ap = s.get("properties", {}), s.get("additionalProperties", True)
        for k, x in v.items():
            if k in props:
                errs += validate(x, props[k], f"{ptr}/{k}")
            elif ap is False:
                errs.append((f"{ptr}/{k}", "unexpected key"))
            elif isinstance(ap, dict):
                errs += validate(x, ap, f"{ptr}/*")
    if isinstance(v, list):
        if "minItems" in s and len(v) < s["minItems"]:
            errs.append((ptr or "/", "too few items"))
        if "maxItems" in s and len(v) > s["maxItems"]:
            errs.append((ptr or "/", "too many items"))
        if "items" in s:
            for i, x in enumerate(v):
                errs += validate(x, s["items"], f"{ptr}/{i}")
    return errs


def pat_re(pattern):
    out = ""
    for part in re.split(r"(<[^>]*>|\*)", pattern):
        out += "[^/]+" if part.startswith("<") else "[^/]*" if part == "*" else re.escape(part)
    return re.compile("^" + out + "$")


def load_kinds():
    ks = json.loads((HERE / "kinds.json").read_text())
    out = []
    for k in ks:
        for p in [x.strip() for x in k["pattern"].split("|")]:
            out.append((pat_re(p), k))
    return out


def main(argv):
    quiet = "--quiet" in argv
    args = [a for a in argv if not a.startswith("--")]
    if len(args) != 1:
        sys.exit(__doc__)
    root = Path(args[0])
    if not root.is_dir():
        sys.exit(f"check_state: not a directory: {root}")
    kinds = load_kinds()
    # longest pattern first so `*.bak-*` does not shadow a real kind
    kinds.sort(key=lambda pk: (pk[1]["status"] == "scratch", -len(pk[0].pattern)))
    counts, errors, unmatched = {}, [], []
    for f in sorted(p for p in root.rglob("*") if p.is_file() or p.is_symlink()):
        rel = f.relative_to(root).as_posix()
        k = next((k for r, k in kinds if r.match(rel)), None)
        if k is None:
            unmatched.append(rel)
            continue
        c = counts.setdefault(k["kind"], [0, 0, k["status"]])
        c[0] += 1
        if k["status"] in ("scratch", "legacy", "outside-scope") or not k["schema"] and k["format"] not in ("sqlite",):
            continue
        try:
            if k["format"] == "sqlite":
                con = sqlite3.connect(f"file:{f}?mode=ro", uri=True)
                con.execute("select count(*) from calls").fetchone()
                con.close()
                continue
            schema = json.loads((HERE / k["schema"]).read_text())
            if k["format"] == "json":
                errs = validate(json.loads(f.read_text()), schema)
            else:   # jsonl
                errs = []
                for n, line in enumerate(f.read_text().splitlines(), 1):
                    if line.strip():
                        errs += [(f"line {n}{p}", m) for p, m in validate(json.loads(line), schema)]
        except (OSError, ValueError, sqlite3.Error) as e:
            errs = [("/", f"unreadable: {type(e).__name__}")]
        if errs:
            c[1] += 1
            errors.append((rel, errs))
    if not quiet:
        for kind, (n, bad, st) in sorted(counts.items()):
            print(f"{kind:28} files={n:5} invalid={bad:4} [{st}]")
        print(f"unmatched files (no kind): {len(unmatched)}")
        for u in unmatched[:20]:
            print("  ", u)
    for rel, errs in errors[:50]:
        uniq = sorted(set(errs))[:5]
        print(f"INVALID {rel}: " + "; ".join(f"{p}: {m}" for p, m in uniq))
    bad = len(errors) + len(unmatched)
    print(f"check_state: {sum(c[0] for c in counts.values())} files matched, {len(errors)} invalid, {len(unmatched)} unmatched")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
