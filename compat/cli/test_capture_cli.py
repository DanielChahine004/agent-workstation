#!/usr/bin/env python3
"""A compare run in a user namespace says why `job` could not read its test jobs' counters. Run: python3 compat/cli/test_capture_cli.py"""
import sys

sys.dont_write_bytecode = True
import capture_cli  # noqa: E402
import normalise  # noqa: E402

denied = [{"stderr": "job: fallback #1 (process io counters): /proc/<PID>/io: Permission denied (os error 13); using no reading\n"}]
host, inside = "         0          0 4294967295\n", "         0       1000          1\n"
assert "user namespace" in capture_cli.userns_note(denied, inside)
assert capture_cli.userns_note(denied, host) is None      # not in a namespace: the refusal has another cause
assert capture_cli.userns_note([{"stderr": ""}], inside) is None
print("ok")


# `top` line 1 says why the GPU is throttled only while it is: the machine's state at that second, not the tool's output
top = "CPU 5% of 22 threads, load 0.5  |  RAM 1.0G/2.0G, swap 0B  |  GPU 3% 1.0G/8.0G 45°C"
reduce = lambda line: normalise.reduce_top(line + "\n", normalise.Ids(), {"work"})
for why in (" throttled: power cap", " throttled: hardware thermal, software thermal, hardware slowdown, power brake, power cap"):
    assert reduce(top + why) == reduce(top), why
for other in (" throttled: cosmic rays", " throttled: ", " throttle: power cap"):
    assert reduce(top + other) != reduce(top), other

# a difference shows both texts, so that one seen once can be traced
step = {"name": "run-exit97", "argv": ["job"], "exit": 1, "stdout": "", "stderr": ""}
said = capture_cli.diff_steps({"steps": [step]}, {"steps": [{**step, "stderr": "job: fallback #1 (x): y\n"}]})
assert said == [("run-exit97", "step run-exit97: stderr differs: golden '' now 'job: fallback #1 (x): y\\n'")], said
print("ok")
