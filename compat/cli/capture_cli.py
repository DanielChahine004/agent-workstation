#!/usr/bin/env python3
"""Golden CLI transcript of `job`: run it against a fresh scratch JOBS_STATE, record every step.

Usage:  capture_cli.py OUT.json [--update-golden] [--compare GOLDEN.json [--allow-other-commit]]
Env:    COMPAT_PY_ROOT  REQUIRED. Folder of the Python build (a git checkout holding job.py). Its HEAD commit is
                        recorded in the output; with COMPAT_JOB_CMD unset the CLI is `python3 $COMPAT_PY_ROOT/job.py`.
        COMPAT_JOB_CMD  the CLI command to test (split like a shell line); default as above.
Output: OUT.json = {"python_workstation_commit", "python_workstation_dirty", "steps": [{"name", "argv", "exit",
        "stdout", "stderr"}, ...]}, normalised by normalise.py (rules in its docstring).
        OUT.json inside compat/cli/golden/ is written only with --update-golden.
--compare GOLDEN.json: after the capture, diff the steps against GOLDEN.json; exit 1 on any difference of a strict step
        (compat/strict.toml, `[cli] strict`: "all" or a list of step names; a difference of any other step is printed as
        NOT-YET and does not fail the run).
        Refuses (exit 2) when the two files record different commits, unless --allow-other-commit.
        In this mode a step whose exit code is not the one listed in the plan, or that needs the job ID of a step that failed, is
        reported as a difference and the capture goes on (stage 2b fix of the open finding "a step with a fixed exit code raises").
--check-state: before the scratch state is removed, run state/check_state.py on it; any invalid or unreadable file fails the run
        (exit 1), so every file the tool under test wrote is validated after each compat run.
Fails loudly: without --compare, a step whose exit code is not the one listed in the plan stops the capture.
"""
import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import normalise  # noqa: E402

HERE = Path(__file__).resolve().parent
GOLDEN_DIR = HERE / "golden"
STRICT_FILE = HERE.parent / "strict.toml"
CHECK_STATE = HERE.parent / "state" / "check_state.py"
HELP_SUBS = ["run", "ls", "wait", "logs", "stop", "pause", "resume", "hold-ok", "start", "again", "repoint", "top"]
RUN_FLAGS = ["--why", "compat capture", "--by", "compat", "--eta", "1m", "--mem", "1G"]
ID_RE = normalise.ID_RE

# (name, argv, expected exit codes[, extra env]). `{X}` in argv = first job ID printed by step X.
# Names starting with "@" are not CLI calls: "@running" waits until the job {arg} runs, "@stall" marks it "may be
# stuck" in the scratch state (what the dashboard server does), "@release" creates the file `release` in the
# working directory (the stalled job waits for it, then ends). "@spawn" starts a step ([name, *argv]) in the
# background; "@hold-stalled" checks that the job is still stalled and the spawned step still waiting after 4 s
# (more than one poll of `wait`), so the wait really passes through a stall; "@reap" records the spawned step.
SESS_A = {"CLAUDE_CODE_SESSION_ID": "compat-session-a"}
SESS_B = {"CLAUDE_CODE_SESSION_ID": "compat-session-b"}
PLAN = (
    [("help-" + s, [s, "--help"], (0,)) for s in HELP_SUBS]
    + [
        ("run-no-why", ["run", "--", "echo", "x"], (1, 2)),
        ("run-echo", ["run", "--wait", *RUN_FLAGS, "--", "echo", "hello compat"], (0,)),
        ("logs-echo", ["logs", "{run-echo}"], (0,)),
        ("run-sleep1", ["run", "--wait", *RUN_FLAGS, "--", "sleep", "1"], (0,)),
        ("run-fail", ["run", "--wait", "--check", *RUN_FLAGS, "--", "sh", "-c", "echo bad >&2; exit 3"], (1, 3)),
        ("logs-fail", ["logs", "{run-fail}"], (0,)),
        ("run-bg", ["run", *RUN_FLAGS, "--", "sleep", "60"], (0,)),
        ("@running", ["{run-bg}"], None),
        ("ls-running", ["ls"], (0,)),
        ("top-running", ["top"], (0,)),
        ("pause", ["pause", "{run-bg}"], (0,)),
        ("ls-paused", ["ls"], (0,)),
        ("resume", ["resume", "{run-bg}"], (0,)),
        ("stop", ["stop", "{run-bg}"], (0,)),
        ("wait-stopped", ["wait", "{run-bg}"], None),
        ("logs-stopped", ["logs", "-n", "5", "{run-bg}"], (0,)),
        ("hold", ["run", "--hold", *RUN_FLAGS, "--out", "out.txt", "--disk", "1G", "--", "echo", "held"], (0,)),
        ("hold-second", ["run", "--hold", *RUN_FLAGS, "--out", "out.txt", "--disk", "1G", "--after", "{hold}",
                         "--", "echo", "second"], (0,)),
        ("ls-held", ["ls"], (0,)),
        ("repoint-none", ["repoint", "{hold-second}", "--none"], (0,)),
        ("repoint-after", ["repoint", "{hold-second}", "--after", "{hold}"], (0,)),
        ("hold-ok", ["hold-ok", "{hold}"], (0,)),
        ("needs-ok", ["needs-ok", "{hold}"], (0,)),
        ("start", ["start", "{hold}"], (0,)),
        ("wait-held", ["wait", "{hold}"], (0,)),
        ("again", ["again", "{hold}"], (0,)),
        ("ls-after-again", ["ls"], (0,)),
        ("stop-held", ["stop", "{again}"], (0,)),
        ("ls-all", ["ls", "-a"], (0,)),
        ("ls-json", ["ls", "--json"], (0,)),
        ("ls-by", ["ls", "--by", "compat"], (0,)),
        ("ls-by-none", ["ls", "--by", "nobody"], (0,)),
        ("ls-since", ["ls", "--since", "1h"], (0,)),
        ("ls-since-future", ["ls", "--since", "2099-01-01"], (0,)),
        ("ls-since-bad", ["ls", "--since", "not-a-time"], None),
        ("ls-project", ["ls", "--project", "work"], (0,)),
        ("ls-project-none", ["ls", "--project", "nowhere"], (0,)),
        ("ls-json-project", ["ls", "--json", "--project", "work", "--since", "1h"], (0,)),
        ("top", ["top"], (0,)),
        # follow
        ("run-follow", ["run", "--follow", *RUN_FLAGS, "--", "sh", "-c", "echo followed; sleep 1; echo end"], (0,)),
        ("run-logs-f", ["run", *RUN_FLAGS, "--", "sh", "-c", "echo line1; sleep 2; echo line2"], (0,)),
        ("logs-f", ["logs", "-f", "{run-logs-f}"], (0,)),
        ("logs-f-ended", ["logs", "-f", "-n", "1", "{run-logs-f}"], (0,)),
        # wait: exit 97 = still running and may be stuck; --through-stall keeps waiting; a job that itself exits 97
        ("run-stall", ["run", *RUN_FLAGS, "--", "sh", "-c", "while [ ! -e release ]; do sleep 0.2; done"], (0,)),
        ("@running", ["{run-stall}"], None),
        ("@stall", ["{run-stall}"], None),
        ("wait-stalled", ["wait", "{run-stall}"], (97,)),
        ("@spawn", ["wait-through-stall", "wait", "--through-stall", "{run-stall}"], (0,)),
        ("@hold-stalled", ["{run-stall}"], None),
        ("@release", ["{run-stall}"], None),
        ("@reap", ["wait-through-stall"], (0,)),
        ("run-exit97", ["run", "--wait", "--check", *RUN_FLAGS, "--", "sh", "-c", "exit 97"], (1,)),
        # another session's job: refused without --force, allowed with it
        ("run-other", ["run", *RUN_FLAGS, "--", "sleep", "60"], (0,), SESS_A),
        ("@running", ["{run-other}"], None),
        ("stop-other-refused", ["stop", "{run-other}"], (1,), SESS_B),
        ("pause-other-refused", ["pause", "{run-other}"], (1,), SESS_B),
        ("pause-other-force", ["pause", "--force", "{run-other}"], (0,), SESS_B),
        ("resume-other", ["resume", "{run-other}"], (0,), SESS_B),
        ("stop-own", ["stop", "{run-other}"], (0,), SESS_A),
        ("run-other2", ["run", *RUN_FLAGS, "--", "sleep", "60"], (0,), SESS_A),
        ("@running", ["{run-other2}"], None),
        ("stop-other-force", ["stop", "--force", "{run-other2}"], (0,), SESS_B),
        ("wait-unknown", ["wait", "9999-999999-ffff"], None),
        ("stop-unknown", ["stop", "9999-999999-ffff"], None),
        ("logs-unknown", ["logs", "9999-999999-ffff"], None),
        ("start-unknown", ["start", "9999-999999-ffff"], None),
        ("again-unknown", ["again", "9999-999999-ffff"], None),
    ]
)
JSON_STEPS = {"ls-json", "ls-json-project"}


def py_root():
    r = os.environ.get("COMPAT_PY_ROOT")
    if not r:
        sys.exit("capture_cli: COMPAT_PY_ROOT is not set (folder of the Python build, a git checkout with job.py)")
    r = Path(r).expanduser().resolve()
    if not (r / "job.py").is_file():
        sys.exit("capture_cli: %s has no job.py" % r)
    return r


def py_commit(root):
    def git(*a):
        p = subprocess.run(["git", "-C", str(root), *a], capture_output=True, text=True)
        if p.returncode:
            sys.exit("capture_cli: git %s failed in %s: %s" % (" ".join(a), root, p.stderr.strip()))
        return p.stdout.strip()
    return git("rev-parse", "HEAD"), bool(git("status", "--porcelain", "--untracked-files=no", "--", "job.py"))


def job_cmd():
    c = os.environ.get("COMPAT_JOB_CMD")
    if not c:
        return ["python3", str(py_root() / "job.py")]
    return [os.path.expanduser(w) for w in shlex.split(c)]


def clean_env(state):
    env = {k: v for k, v in os.environ.items() if not (k.startswith("JOB_") or k.startswith("JOBS_")
                                                         or k.startswith("COMPAT_") or k == "CLAUDE_CODE_SESSION_ID")}
    # the owner's own config (a lockout key, say) must not change what is compared: a config file that does not exist
    env.update(JOBS_STATE=str(state), JOB_CONFIG=str(state / "no-config.toml"), JOB_BY="compat", PYTHONWARNINGS="ignore", TZ="UTC", LC_ALL="C.UTF-8",
               COLUMNS="100", JOB_DISK_FLOOR="0", JOB_DISK_WARN="0", JOB_HOST_RESERVE="0",  # a full disk here must not change what is compared
               JOB_CORES_LOCAL="1",  # nor a dashboard of this machine, whose reading the CLI would otherwise ask for
               JOBRS_TEST_UNITS="1")  # test units in the test slice: nothing here reads or runs in the live jobs.slice
    return env


def run_job(argv, env, cwd, timeout=120, extra=None):
    p = subprocess.run(job_cmd() + argv, env={**env, **(extra or {})}, cwd=cwd, capture_output=True, text=True, timeout=timeout,
                       stdin=subprocess.DEVNULL)
    return p.returncode, p.stdout, p.stderr


def takes_step(env, cwd):
    """True for a CLI whose `job run` requires --step (the Rust tool); Python's has no such option."""
    rc, out, err = run_job(["run", "--help"], env, cwd)
    if rc:
        raise RuntimeError("job run --help: exit %s: %s" % (rc, err))
    return "--step ID" in out


def with_step(argv):
    """`run ...` with `--step none` (the scratch folder has no tree); the golden's argv stays without it."""
    return ["run", "--step", "none", *argv[1:]] if argv[0] == "run" else argv


def drop_step(out):
    """A JSON listing without the `step` of each row, which Python's rows do not have. Every row of a run must say none."""
    rows = json.loads(out)
    for row in rows:
        if row.pop("step", None) != "none":
            raise ValueError("a row of a `job run --step none` has no step \"none\": %s" % row.get("id"))
    return json.dumps(rows)


def wait_running(jid, env, cwd):
    for _ in range(60):
        _, out, _ = run_job(["ls"], env, cwd)
        for line in out.splitlines():
            if line.startswith(jid) and re.search(r"\brunning\b", line):
                return
        time.sleep(0.5)
    raise RuntimeError("job %s never reached running" % jid)


def mark_stalled(jid, state):
    """What the dashboard server writes for a quiet job past its --eta: record["stalled"] = start of the silence."""
    import fcntl
    p = state / "jobs" / (jid + ".json")
    with open(state / "db.lock", "w") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        rec = json.loads(p.read_text())
        if rec.get("state") != "running":
            raise RuntimeError("job %s is %s, not running: cannot mark it stalled" % (jid, rec.get("state")))
        rec["stalled"] = time.time()
        tmp = p.with_name(p.name + ".compat.tmp")
        tmp.write_text(json.dumps(rec, indent=1))
        os.replace(tmp, p)


def check_still_stalled(jid, state, proc):
    time.sleep(4)   # `job wait` polls every 3 s: at least one poll sees the stall
    if proc.poll() is not None:
        raise RuntimeError("wait --through-stall ended (exit %s) while the job was still stalled" % proc.returncode)
    rec = json.loads((state / "jobs" / (jid + ".json")).read_text())
    if rec.get("state") != "running" or not rec.get("stalled"):
        raise RuntimeError("job %s is no longer running and stalled: %s" % (jid, rec.get("state")))


# a loaded machine lets `nvidia-smi` time out, which says nothing of the change under test. Its two lines, whole, and no other:
_SMI = r'''"[^"\n]*nvidia-smi" timed out after \d+ s'''
GPU_FALLBACK_RE = re.compile(r"^job: fallback #\d+ \(gpu reading\): %s; using the last good reading for up to 30 s, then none\n" % _SMI, re.M)
GPU_TOP_RE = re.compile(r"^GPU not read: %s\n" % _SMI, re.M)


def tolerate(name, stdout, stderr):
    """(stdout, stderr, how many lines were left out): a step's output without the lines of a GPU reading that timed out."""
    stderr, n = GPU_FALLBACK_RE.subn("", stderr)
    stdout, m = GPU_TOP_RE.subn("", stdout) if name.startswith("top") else (stdout, 0)
    return stdout, stderr, n + m


def diff_steps(a, b, no_gpu=frozenset()):
    """[(step name or None, text)] of the differences between two transcripts. `no_gpu`: the `top` steps whose GPU reading timed
    out; where line 1 has no GPU part, the golden's is left out too."""
    out = []
    sa, sb = a["steps"], b["steps"]
    if [s["name"] for s in sa] != [s["name"] for s in sb]:
        out.append((None, "step names differ"))
    for x, y in zip(sa, sb):
        if x["name"] in no_gpu and "  |  GPU " not in y["stdout"].split("\n", 1)[0]:
            x = {**x, "stdout": re.sub(r"\A([^\n]*?)  \|  GPU [^\n]*", r"\1", x["stdout"])}
        for k in ("argv", "exit", "stdout", "stderr"):
            if x[k] != y[k]:
                out.append((x["name"], "step %s: %s differs: golden %.300r now %.300r" % (x["name"], k, x[k], y[k])))
    return out


def userns_note(steps, uid_map):
    """The closing line for a run whose `job` was refused its test jobs' counters from inside a user namespace, else None."""
    if uid_map.split() == ["0", "0", "4294967295"] or not any("(process io counters)" in s["stderr"] for s in steps):
        return None
    return ("CAUSE this run is in a user namespace (a job that hides held-out folders from itself), so /proc/PID/io of the test jobs, "
            "which run outside it, is refused: move such folders out of the project (`job show` of this job lists them) and run again")


def strict_steps(path):
    """None = every step is strict, else the set of strict step names (compat/strict.toml, `[cli] strict`)."""
    s = tomllib.loads(Path(path).read_text()).get("cli", {}).get("strict")
    if s == "all":
        return None
    if isinstance(s, list) and all(isinstance(x, str) for x in s):
        return set(s)
    raise SystemExit("capture_cli: %s: [cli] strict must be \"all\" or a list of step names" % path)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("out")
    ap.add_argument("--update-golden", action="store_true")
    ap.add_argument("--compare")
    ap.add_argument("--allow-other-commit", action="store_true")
    ap.add_argument("--check-state", action="store_true", help="validate the scratch state with state/check_state.py before it is removed")
    ap.add_argument("--strict", default=str(STRICT_FILE), help="file naming the strict steps (default: compat/strict.toml)")
    args = ap.parse_args()
    out_path = Path(args.out)
    if GOLDEN_DIR in out_path.resolve().parents and not args.update_golden:
        sys.exit("capture_cli: %s is inside the golden folder; pass --update-golden to overwrite it" % out_path)
    root = py_root()
    commit, dirty = py_commit(root)
    if args.compare:
        gold = json.loads(Path(args.compare).read_text())
        if gold.get("python_workstation_commit") != commit and not args.allow_other_commit:
            sys.stderr.write("capture_cli: golden was taken at %s, the Python build is at %s; "
                             "pass --allow-other-commit to compare anyway\n" % (gold.get("python_workstation_commit"), commit))
            sys.exit(2)
    tmp = Path(tempfile.mkdtemp(prefix="compat_cli_")).resolve()
    state, cwd = tmp / "state", tmp / "work"
    state.mkdir()
    cwd.mkdir()
    env = clean_env(state)
    paths = [(str(state), "<STATE>"), (str(cwd), "<CWD>"), (str(tmp), "<TMP>")]
    normalise.START = time.time()
    ids, first_id, steps, spawned, problems = normalise.Ids(), {}, [], {}, []
    projects = {cwd.name}
    state_bad = False
    tolerated, no_gpu = 0, set()
    try:
        step = takes_step(env, cwd)
        for entry in PLAN:
            try:
                name, argv, ok = entry[:3]
                extra = entry[3] if len(entry) > 3 else None
                real = [re.sub(r"\{([\w-]+)\}", lambda m: first_id[m.group(1)], a) for a in argv]
                if name == "@running":
                    wait_running(real[0], env, cwd)
                    continue
                if name == "@release":
                    (cwd / "release").write_text("")
                    continue
                if name == "@stall":
                    mark_stalled(real[0], state)
                    continue
                if name == "@spawn":
                    spawned[real[0]] = (real[1:], subprocess.Popen(
                        job_cmd() + real[1:], env={**env, **(extra or {})}, cwd=cwd, stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE, text=True, stdin=subprocess.DEVNULL))
                    continue
                if name == "@hold-stalled":
                    check_still_stalled(real[0], state, next(iter(spawned.values()))[1])
                    continue
                if name == "@reap":
                    name = real[0]
                    real, proc = spawned.pop(name)
                    so, se = proc.communicate(timeout=120)
                    rc = proc.returncode
                else:
                    # run-no-why stays bare: its point is the refusal
                    sent = with_step(real) if step and name != "run-no-why" else real
                    rc, so, se = run_job(sent, env, cwd, extra=extra)
                    if step and name in JSON_STEPS:
                        so = drop_step(so)
                so, se, n = tolerate(name, so, se)
                for _ in range(n):
                    print("tolerated: %s: gpu reading timed out" % name)
                tolerated += n
                if n and name.startswith("top"):
                    no_gpu.add(name)
                if ok is not None and rc not in ok:
                    msg = "step %s: exit %s not in %s\nstdout: %s\nstderr: %s" % (name, rc, ok, so, se)
                    if not args.compare:
                        raise RuntimeError(msg)
                    problems.append((name, msg.splitlines()[0]))
                m = ID_RE.search(so)
                if m and name not in first_id:
                    first_id[name] = m.group(0)
                if name.startswith("top"):
                    so = normalise.reduce_top(so, ids, projects)
                elif name.startswith("ls") and name not in JSON_STEPS and not name.startswith(("ls-by", "ls-since", "ls-project")):
                    so = normalise.ls_table(so, ids)
                if name.startswith("help-"):
                    so = normalise.plain(so, ids, paths)
                else:
                    so = (normalise.json_text if name in JSON_STEPS else normalise.text)(so, ids, paths)
                se = normalise.plain(se, ids, paths) if name.startswith("help-") else normalise.text(se, ids, paths)
                argv_n = [normalise.plain(a, ids, paths) for a in real]
                steps.append({"name": name, "argv": ["job"] + argv_n, "exit": rc, "stdout": so, "stderr": se})
            except (RuntimeError, KeyError, ValueError, subprocess.TimeoutExpired) as e:
                if not args.compare:
                    raise
                problems.append((entry[0], "step %s: %s" % (entry[0], (str(e).splitlines() or [repr(e)])[0] if not isinstance(e, KeyError) else
                                                            "needs the job ID printed by step %s, which did not print one" % e)))
        # a leftover background job must not outlive the capture
        for jid in first_id.values():
            run_job(["stop", "--force", jid], env, cwd)
        if args.check_state:
            r = subprocess.run([sys.executable, str(CHECK_STATE), str(state), "--quiet"], capture_output=True, text=True)
            print((r.stdout + r.stderr).strip())
            if r.returncode:
                state_bad = True
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    result = {"python_workstation_commit": commit, "python_workstation_dirty": dirty, "steps": steps}
    out_path.write_text(json.dumps(result, indent=1, ensure_ascii=False) + "\n")
    print("wrote %s: %d steps, commit %s%s" % (out_path, len(steps), commit, " (job.py modified)" if dirty else ""))
    failed = state_bad
    if state_bad:
        print("DIFF the state folder holds an invalid or unreadable file (check_state.py)")
    if args.compare:
        strict = strict_steps(args.strict)
        diffs = diff_steps(gold, result, no_gpu) + problems
        for name, line in diffs:
            hard = strict is None or name is None or name in strict
            print(("DIFF " if hard else "NOT-YET ") + line)
            failed = failed or hard
        print("compare: %d difference(s), %d tolerated (gpu reading timed out)" % (len(diffs), tolerated))
        uid_map = Path("/proc/self/uid_map")
        note = userns_note(result["steps"], uid_map.read_text()) if diffs and uid_map.exists() else None
        if note:
            print(note)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
