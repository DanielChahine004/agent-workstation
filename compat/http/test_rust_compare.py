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
