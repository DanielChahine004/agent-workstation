#!/usr/bin/env python3
"""A compare run in a user namespace says why `job` could not read its test jobs' counters. Run: python3 compat/cli/test_capture_cli.py"""
import sys

sys.dont_write_bytecode = True
import capture_cli  # noqa: E402

denied = [{"stderr": "job: fallback #1 (process io counters): /proc/<PID>/io: Permission denied (os error 13); using no reading\n"}]
host, inside = "         0          0 4294967295\n", "         0       1000          1\n"
assert "user namespace" in capture_cli.userns_note(denied, inside)
assert capture_cli.userns_note(denied, host) is None      # not in a namespace: the refusal has another cause
assert capture_cli.userns_note([{"stderr": ""}], inside) is None
print("ok")
