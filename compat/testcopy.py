#!/usr/bin/env python3
"""A standing copy of the dashboard on made-up data, to try the product as a person would. Stays up until stopped (Ctrl-C, SIGTERM).

    testcopy.py PORT [DIR] [--job PATH_TO_JOB_BINARY]

PORT: any free port but 8765, the live dashboard's (0: the system picks). DIR: a folder that does not exist yet (default: a new one
under the temp folder); everything the copy reads and writes is in it, and it stays after the stop. --job: the binary to serve
(default: `job` on PATH). Prints `test copy ready: http://127.0.0.1:PORT` once it is all there. Linux only.

It holds what compat/http/make_fixture_state.py makes (six jobs, project alpha, two pull requests, the connector's files),
made-up jobs for the chain a job waits on (MORE_JOBS: a failed run whose rerun succeeds, one whose rerun fails at once, a job
waiting on two), and:
three sessions (`Alpha session` with a running helper; `Figure work`, whose question is held for a tap; `Data tidy-up`, a local
agent that takes messages in its inbox) and one waiting and one planned step of alpha's decision tree. Start, Queue, Run again and a blocked job's buttons act: they
start tiny real jobs (`true`, `echo`) that live in the folder and end with the copy.

The server's environment is built from nothing: no variable of the caller's reaches it, and the programs that would leave the folder
(claude, gh, tailscale, ssh, systemctl, tmux ...) are stand-ins that fail.
"""
import argparse
import ctypes
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixture_env

LIVE_PORT = 8765
STUBS = ["claude", "gh", "tailscale", "ssh", "ssh-keygen", "ssh-copy-id", "systemctl", "systemd-run", "journalctl", "tmux"]
HOLD = "10m"   # as live: each request is held ten minutes, then posted again
TAKE_S = 8      # how long the stand-in session is in taking a tapped answer, so the page's state in between can be seen
TOUCH_S = 300   # a helper counts as running while its transcript changed in the last 30 minutes
ALPHA_SID = "00000000-0000-4000-8000-0000000000a1"   # the session the fixture's jobs and correspondence.md name
FIGURE_SID = "00000000-0000-4000-8000-0000000000b2"
TIDY_SID = "00000000-0000-4000-8000-0000000000c3"


DAY = 86400
# id -> (state, name, command, the runs it waits for, how long ago it ended in seconds)
MORE_JOBS = {
    # ended days ago, so the status lists it only because a held job waits for it
    "0102-100000-bbb1": ("failed", "made-up-flaky", "true", [], 3 * DAY),
    "0102-100100-bbb2": ("held", "made-up-after-flaky", "echo made-up result", ["0102-100000-bbb1"], None),
    "0102-100200-bbb3": ("failed", "made-up-broken", "echo made-up fault: no input file; exit 3", [], 1200),
    "0102-100300-bbb4": ("held", "made-up-after-broken", "echo never", ["0102-100200-bbb3"], None),
    "0102-100400-bbb5": ("waiting", "made-up-two", "echo two", ["0102-100100-bbb2", "0102-100300-bbb4"], None),
}


class Stop(BaseException):
    pass


def die_with_parent():
    if ctypes.CDLL(None, use_errno=True).prctl(1, signal.SIGKILL) != 0:   # PR_SET_PDEATHSIG
        raise OSError(ctypes.get_errno(), "prctl")


def own_processes(fx):
    """The live processes whose HOME or JOBS_STATE is the copy's: the server, its jobs and the sessions' stand-ins."""
    marks = {f"HOME={fx}/home".encode(), f"JOBS_STATE={fx}/state".encode()}
    found = []
    for p in Path("/proc").iterdir():
        if not p.name.isdigit() or int(p.name) == os.getpid():
            continue
        try:
            env = (p / "environ").read_bytes()
        except (PermissionError, FileNotFoundError, ProcessLookupError):   # another user's, or gone
            continue
        if marks & set(env.split(b"\0")):
            found.append(int(p.name))
    return found


def base_env(fx):
    """The whole environment of the copy, before fixture_env.server_env adds the state's."""
    stubs = fx / "stubs"
    return {"PATH": f"{stubs}:/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8", "HOME": str(fx / "home"), "TMPDIR": str(fx / "tmp"),
            "JOBS_CLAUDE_WSL": str(stubs / "claude"), "JOB_BACKEND": "posix", "JOB_TAP_HOLD": HOLD,
            "JOBRS_TEST_RUNTIME_BASE": str(fx / "run"),   # no user bus: nothing here reaches the real systemd
            "JOB_DISK_WARN": "0", "JOB_DISK_FLOOR": "0",
            "JOB_RELEASES_API": "https://example.invalid/releases", "JOB_SETUP_INSTALLER_URL": "https://example.invalid/install.sh"}


def make_more_jobs(fx, env):
    """MORE_JOBS as records, and every held job's saved environment, without which it cannot start."""
    now, state = time.time(), fx / "state"
    like = json.loads((state / "jobs" / "0101-100200-aaa3.json").read_text())
    for jid, (st, name, cmd, after, ago) in MORE_JOBS.items():
        rec = dict(like, id=jid, name=name, why=name.replace("-", " "), cmd=cmd, after=after, state=st, log=str(state / "logs" / f"{jid}.log"))
        if ago is None:
            rec.pop("unit_prefix", None)
        else:
            rec.update(started=now - ago - 1, ended=now - ago, submitted=now - ago - 2, exit=3 if "exit 3" in cmd else 1)
        if st == "waiting":
            rec.pop("unit_prefix", None)
            rec.pop("backend", None)
        else:
            rec.update(unit_prefix="jobrs-test-", backend="posix")
        (state / "jobs" / f"{jid}.json").write_text(json.dumps(rec, indent=1))
        if ago is not None:
            (state / "logs" / f"{jid}.log").write_text(f"### job {jid}\nmade-up fault: no input file\n")
    for p in (state / "jobs").glob("*.json"):
        rec = json.loads(p.read_text())
        if rec["state"] == "held":
            p.write_text(json.dumps(dict(rec, mem_limit="100M"), indent=1))
            (state / "env").mkdir(exist_ok=True)
            (state / "env" / f"{rec['id']}.json").write_text(json.dumps(env))


def make_folder(fx):
    """The fixture and the copy's own additions to it."""
    # the fixture builder refuses a folder that exists, so its environment is made before the folders are
    fixture_env.build(fx, env=base_env(fx))
    # The server's buttons act only on records marked as its own (a test server's posix jobs), so the made-up ones get those
    # marks; not the waiting one, which the server would then find without a process and end.
    for p in (fx / "state" / "jobs").glob("*.json"):
        rec = json.loads(p.read_text())
        if rec["state"] != "waiting":
            p.write_text(json.dumps(dict(rec, unit_prefix="jobrs-test-", backend="posix"), indent=1))
    (fx / "tmp").mkdir()
    (fx / "stubs").mkdir()
    for name in STUBS:
        p = fx / "stubs" / name
        p.write_text(f'#!/bin/sh\necho "test copy: there is no {name} here" >&2\nexit 2\n')
        p.chmod(0o755)
    (fx / "home" / "Code" / "alpha" / "plan" / "tree.jsonl").write_text("".join(json.dumps(s) + "\n" for s in fixture_env.tree_steps()))
    (fx / "state" / "connector" / "tapq.json").write_text(json.dumps({"on": True, "by": "test copy", "t": time.time()}))


def make_sessions(fx, env, procs):
    """The three sessions, each with a sleeping process as its own. Returns the helper's transcript and the asking one's."""
    def pid():
        procs.append(subprocess.Popen(["sleep", "infinity"], env=env, preexec_fn=die_with_parent))
        return procs[-1].pid

    claude, local = fx / "home" / ".claude", fx / "state" / "agents" / "local"
    alpha = fx / "home" / "Code" / "alpha"
    main = fixture_env.session(claude, ALPHA_SID, pid(), "Alpha session", alpha, "claude-desktop", "claude-opus-5-5", status="busy", since=240)
    subs = main.with_suffix("") / "subagents"
    subs.mkdir(parents=True)
    helper = subs / "agent-abc123.jsonl"
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())
    helper.write_text(json.dumps({"type": "user", "uuid": "h1", "timestamp": stamp, "isSidechain": True, "agentId": "abc123",
                                  "message": {"role": "user", "content": "Made-up search."}}) + "\n")
    (subs / "agent-abc123.meta.json").write_text(json.dumps({"description": "Search the made-up runs", "agentType": "Explore"}))
    asking = fixture_env.session(claude, FIGURE_SID, pid(), "Figure work", alpha, "claude-desktop", "claude-opus-5-5", fixture_env.ONE, since=600)
    fixture_env.session(local, TIDY_SID, pid(), "Data tidy-up", alpha, "local-agent", "local/made-up", status="idle", since=1800)
    (local / "inbox").mkdir()
    (local / "inbox" / f"{TIDY_SID}.jsonl").write_text("")
    registry = claude / "sessions" / f"{procs[-2].pid}.json"   # Figure work's process is the one before the local agent's
    return helper, asking, registry


def hold_question(base, transcript, registry, failed):
    """Holds Figure work's question as its hook does; the stand-in session takes a tapped answer:
    after TAKE_S it goes into the transcript, in the shape Claude writes, and the session is busy again."""
    try:
        reply = fixture_env.ask_question(base, FIGURE_SID, "toolu_" + FIGURE_SID, fixture_env.ONE)
        while reply["state"] == "held":   # as the hook: the same request again, until the ask ends
            reply = fixture_env.ask_question(base, FIGURE_SID, "toolu_" + FIGURE_SID, fixture_env.ONE)
        if reply["state"] == "answered":
            time.sleep(TAKE_S)
            line = {"parentUuid": FIGURE_SID + "a", "type": "user", "uuid": "ans", "sessionId": FIGURE_SID, "isSidechain": False, "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime()),
                    "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_" + FIGURE_SID, "content": json.dumps(reply["answers"])}]}}
            with transcript.open("a") as f:
                f.write(json.dumps(line, separators=(",", ":")) + "\n")
            entry = json.loads(registry.read_text())
            new = registry.with_suffix(".new")
            new.write_text(json.dumps(dict(entry, status="busy", statusUpdatedAt=time.time() * 1000)))
            os.replace(new, registry)
            print(f"test copy: Figure work's question was answered: {reply['answers']}", flush=True)
        elif reply["state"] == "released":   # "Show it there now": the person ended the hold
            print("test copy: the hold on Figure work's question was ended", flush=True)
        else:
            raise RuntimeError(f"the question was not held: {reply}")
    except Exception as e:   # said by the main thread, which ends the copy
        failed.append(e)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("port", type=int)
    ap.add_argument("dir", nargs="?")
    ap.add_argument("--job")
    a = ap.parse_args()
    if a.port == LIVE_PORT or not 0 <= a.port <= 65535:
        sys.exit(f"testcopy: port {a.port} refused: give 0 to 65535, and not {LIVE_PORT} (the live dashboard's)")
    if not sys.platform.startswith("linux"):
        sys.exit("testcopy: Linux only (the made-up sessions are read from /proc)")
    job = shutil.which(a.job or "job")
    if job is None:
        sys.exit(f"testcopy: no job binary at {a.job or 'PATH'}: build one (cargo build) and give it with --job")
    job = os.path.abspath(job)
    if a.dir and os.path.lexists(a.dir):
        sys.exit(f"testcopy: {a.dir} exists; give a new folder")
    fx = Path(a.dir).resolve() if a.dir else Path(tempfile.mkdtemp(prefix="job-testcopy-")).resolve() / "copy"

    def stop(*_):
        raise Stop

    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(s, stop)
    procs, log = [], None
    try:
        make_folder(fx)
        env = fixture_env.server_env(base_env(fx), fx, fx / "backups", fx / "config.toml")
        make_more_jobs(fx, env)
        helper, asking, registry = make_sessions(fx, env, procs)
        log = (fx / "serve.log").open("w")
        srv, port = fixture_env.start_server([job, "serve", "--port", str(a.port)], env, stderr=log, preexec_fn=die_with_parent)
        procs.append(srv)
        base = f"http://127.0.0.1:{port}"
        failed = []
        threading.Thread(target=hold_question, args=(base, asking, registry, failed), daemon=True).start()
        print(f"test copy ready: {base}  (folder {fx}, binary {job}; Ctrl-C stops it)", flush=True)
        touched = time.monotonic()
        while srv.poll() is None and not failed:
            time.sleep(0.5)
            if time.monotonic() - touched > TOUCH_S:
                os.utime(helper)
                touched = time.monotonic()
        why = f"holding the question failed: {failed[0]}" if failed else f"the server ended (exit {srv.returncode})"
        sys.exit(f"testcopy: {why}; see {fx}/serve.log")
    except Stop:
        return 0
    finally:
        for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(s, signal.SIG_IGN)
        for p in procs:
            p.terminate()
        for p in procs:
            try:
                p.wait(30)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
        for pid in own_processes(fx):   # jobs started in the copy outlive the server
            print(f"test copy: ending process {pid}, started in the copy", flush=True)
            os.kill(pid, signal.SIGKILL)
        if log:
            log.close()


if __name__ == "__main__":
    sys.exit(main())
