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

# a loaded machine lets `nvidia-smi` time out: that one reading, in its two real forms (27 Dec 2026, gate 1227-111654-f591)
ERR = ('job: fallback #1 (gpu reading): "/usr/lib/wsl/lib/nvidia-smi" timed out after 4 s; using the last good reading for up to 30 s, then none\n')
OUT = 'GPU not read: "/usr/lib/wsl/lib/nvidia-smi" timed out after 4 s\n'
assert capture_cli.tolerate("ls-paused", "x\n", ERR) == ("x\n", "", 1)
assert capture_cli.tolerate("top", "CPU 1%\n" + OUT + "Disk\n", "") == ("CPU 1%\nDisk\n", "", 1)
assert capture_cli.tolerate("top-running", OUT, ERR + "kept\n") == ("", "kept\n", 2)
# anything else stays, and so still fails the compare: another fallback, another cause, another command, another step's output
for other in ("job: fallback #1 (end-of-run readings): no cgroup readings for x; using cpu_sec and mem_peak null\n",
              ERR.replace("timed out after 4 s", "nvidia-smi failed: no devices"), ERR.replace("nvidia-smi", "rsync"),
              ERR.replace("then none", "then zero")):
    assert capture_cli.tolerate("ls", "", other) == ("", other, 0), other
for other in ('GPU not read: nvidia-smi printed nothing\n', OUT.replace("nvidia-smi", "rsync"), OUT.replace("4 s", "4 s, twice")):
    assert capture_cli.tolerate("top", other, "") == (other, "", 0), other
assert capture_cli.tolerate("logs-ok", OUT, "") == (OUT, "", 0)
# `top` without its reading has no GPU part in line 1: the golden's is left out for that step only
gold = {"steps": [{"name": "top", "stdout": "CPU 9%  |  swap 9U  |  GPU 9% 9U/9U 9°C\nx\n", "argv": [], "exit": 0, "stderr": ""}]}
now = {"steps": [{**gold["steps"][0], "stdout": "CPU 9%  |  swap 9U\nx\n"}]}
assert capture_cli.diff_steps(gold, now) and not capture_cli.diff_steps(gold, now, {"top"})
print("ok")
