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
