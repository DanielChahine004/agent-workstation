#!/usr/bin/env python3
"""Checks of normalise.py's text rules on made-up values. Run: python3 compat/http/test_normalise.py"""
import sys

sys.dont_write_bytecode = True
import normalise  # noqa: E402

text = normalise.Ctx("/made-up/fx", "/made-up/src", "/made-up/tmp", 1, [], 0, now=0).text
# an icon's cache key is a number
assert text("/icon-192.png?v=1234101607") == "/icon-192.png?v=<mtime>"
# a 40-digit hash is one hex value even when it starts with 10 decimal digits (the page's build hash, 24 Dec 2026)
got = text('src="/map.js?v=6256838297bb7dc33800a934809a0ca88dd217c2"')
assert got == 'src="/map.js?v=<HEX>"', got
print("ok")
