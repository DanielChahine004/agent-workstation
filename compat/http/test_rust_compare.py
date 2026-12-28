#!/usr/bin/env python3
"""The last lines of rust_compare.py name what they count: a gate that shows only the tail still says which request.
Run: python3 compat/http/test_rust_compare.py"""
import sys

sys.dont_write_bytecode = True
import rust_compare  # noqa: E402

skipped = [("tailnet_host", 1, "answers another route"), ("new_thing", 7, "not yet built")]
assert rust_compare.tail_lines(skipped, []) == ["requests not yet built: 2: tailnet_host (route 1: answers another route), new_thing (route 7)"]
got = rust_compare.tail_lines([], [("apps", ["a"]), ("status line of GET /x", ["b"])])
assert got == ["requests not yet built: 0", "DIFFERENT in 2: apps, status line of GET /x"], got
print("ok")

# the conditional request: a version that moved between the answer and the request is asked for again with its new tag
def server(versions):
    """A stand-in: each call finds the next version; 304 when the sent tag is that version's."""
    left = list(versions)

    def ask(tag):
        v = left.pop(0)
        return (304, {"etag": v}, b"") if tag == v else (200, {"etag": v}, b"body")
    return ask


assert rust_compare.conditional(server(["a"]), "a")[0] == 304
assert rust_compare.conditional(server(["b", "b"]), "a")[0] == 304        # the breakdown refreshed in between
assert rust_compare.conditional(server(["b", "c", "d", "e"]), "a")[0] == 200   # never the same twice: a difference
assert rust_compare.conditional(lambda tag: (200, {"etag": tag}, b"body"), "a")[0] == 200   # same tag answered 200: a difference
print("ok conditional")

# no timer of the server under test may fire during a compare: the upstream poll rewrote the fixture when a run crossed a quarter hour
import json
import re
import tempfile
from pathlib import Path

src = Path(__file__).resolve().parents[2] / "src" / "web"
timers = set(re.findall(r'name: "([a-z-]+)",\s*(?:\n\s*)?schedule:', (src / "server.rs").read_text() + (src / "upstream" / "handlers.rs").read_text()))
assert "upstream" in timers and "health" in timers, timers
with tempfile.TemporaryDirectory() as d:
    rust_compare.quiet_timers(Path(d), 1000.0)
    got = json.loads((Path(d) / "timers.json").read_text())
# src/web/timers.rs `due`: a timer fires only when `last` is before its latest scheduled time, so a `last` a day ahead never is
assert set(got) == timers and all(v == {"last": 87400.0} for v in got.values()), got
print("ok timers")

# `questions` is a slow part here and was not one in Python's build: the golden's `slow_keys` lacks it, and an answer to a held
# slow version (`shave`) leaves it out with the other slow parts
def status(body):
    return {"status": 200, "headers": {}, "body_json": body}


asks = {"open": []}
full = status({"slow_keys": ["away"], "away": 1, "questions": asks})
held = status({"slow_keys": ["away"], "questions": asks})
keys = ["away", "questions"]
got = rust_compare.compare_one(status({"slow_keys": keys, "away": 1, "questions": asks}), full, True)
assert got == ([], []), got
got = rust_compare.compare_one(status({"slow_keys": keys}), held, True)
assert got == ([], []), got
# sent with the other slow parts left in the golden, `questions` may not be missing
got = rust_compare.compare_one(status({"slow_keys": keys, "away": 1}), status(dict(full["body_json"])), True)
assert any(d.startswith("questions:") for d in got[0]), got
print("ok questions is a slow part")
