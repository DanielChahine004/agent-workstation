#!/usr/bin/env python3
"""Golden answer of the agents scan: run the Python workstation's `Agents` on the fixture of tests/data/agents/ and write what it returns.

    COMPAT_PY_ROOT=<Python workstation checkout> agents_golden.py [--out tests/data/agents/golden.json]

The fixture (a made-up Claude home, project folder and jobs) is in tests/data/agents/; the registry file needs a live process, so a
`sleep` is started and its pid and kernel start time are written into the registry copy. Timestamps in the answer are the fixture's own
(fixed `now`); the pids are replaced by "<pid-a>", "<pid-b>", "<pid-c>" (the order of the registry templates). The Rust test (tests/agents.rs) runs the same fixture and compares.
"""
import argparse, importlib.util, json, os, re, shutil, subprocess, sys, tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = HERE.parent / "tests" / "data" / "agents"
NOW = 1797402000.0   # 2026-12-16 06:20:00 UTC: a little after the last fixture line


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=str(DATA / "golden.json"))
    a = ap.parse_args()
    root = os.environ.get("COMPAT_PY_ROOT")
    if not root:
        sys.exit("agents_golden: COMPAT_PY_ROOT is not set (the Python workstation checkout)")
    tmp = Path(tempfile.mkdtemp(prefix="agents_golden_", dir="/dev/shm"))   # a path with no tmp/plan/scratch part: Python reads such parts as notes, not work
    os.environ["JOBS_OPT"] = ""        # no ~/opt and no Windows project scan in Python's doc_extras
    os.environ["JOBS_WIN_CODE"] = ""
    os.environ["JOBS_STATE"] = str(tmp / "state")
    spec = importlib.util.spec_from_file_location("job", Path(root) / "job.py")
    job = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(job)
    home = tmp / "home"
    shutil.copytree(DATA / "home", home)
    # the fixture says @HOME@ for this machine's home and _SLUG_ for the folder Claude names after a working directory
    slug = re.sub(r"[^A-Za-z0-9]", "-", f"{home}/Code/alpha")
    (home / ".claude" / "projects" / "_SLUG_").rename(home / ".claude" / "projects" / slug)
    (home / ".claude" / "projects" / "_SLUGB_").rename(home / ".claude" / "projects" / re.sub(r"[^A-Za-z0-9]", "-", f"{home}/Code/beta"))
    for f in home.rglob("*"):
        if f.is_file():
            f.write_text(f.read_text().replace("@HOME@", str(home)))
            os.utime(f)   # every fixture file was just written: the scan reads a subagent file only if it is recent
    (home / ".claude" / "sessions" / "d.key").write_text("not a secret")   # a registry *.key file: the scan must never open it (made here, not kept in Git)
    templates = sorted((home / ".claude" / "sessions").glob("*.json.in"))
    sleepers = [subprocess.Popen(["sleep", "600"]) for _ in templates]   # a registry file is named by the pid of its process
    pidname = {}
    try:
        for f, sl in zip(templates, sleepers):
            st = Path(f"/proc/{sl.pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
            d = json.loads(f.read_text())
            d["pid"], d["procStart"] = sl.pid, st
            (f.parent / f"{sl.pid}.json").write_text(json.dumps(d))
            pidname[sl.pid] = f.name[0]
            f.unlink()
        job.HOME = home
        job._RE_LNXP = re.compile(r"(?:" + re.escape(str(home)) + r"|~|\$HOME|\$\{HOME\})/(Code|opt)/" + job._PNAME)   # Python's own pattern names one fixed home folder
        job.CODE = home / "Code"
        job.WSL_CLAUDE = home / ".claude"
        job.WIN_CLAUDE = tmp / "no-windows"
        job.DESK_SESS = tmp / "no-desktop"
        job.STATE.mkdir(parents=True, exist_ok=True)
        ag = job.Agents()
        ag.desk_root = job.DESK_SESS
        jobs = json.loads((DATA / "jobs.json").read_text())
        recs, coll = ag.scan(jobs, NOW)
        recs, coll = ag.scan(jobs, NOW + 3)   # a second call: the transcripts are read in the second phase of a refresh
        recs = json.loads(json.dumps(recs))
        for r in recs:
            if r.get("pid") in pidname:
                r["pid"] = "<pid-" + pidname[r["pid"]] + ">"
        # `job who` over the same fixture: the doc tracking says when the Alpha section last changed; the roster is the fixture's
        job.DOC_EXTRA.clear()   # Python's own list of extra project folders names this machine's
        (job.STATE / "doc_track.json").write_text(json.dumps({"alpha": {"secs": {"Alpha": {"tt": NOW - 7200}, "Alpha › Alpha session": {"tt": NOW - 3600}}}}))
        roster = job.who_roster(DATA / "roster.md")
        heads = job.who_headings()
        live = [(r["name"], r["id"], len(r["compactions"])) for r in recs if not r.get("closed")]
        rows = job.who_rows(roster, heads, live, NOW + 3)
        who = {"headings": [{k: h[k] for k in ("title", "sid", "now", "t")} for h in heads], "rows": rows, "lines": [job.who_line(r, NOW + 3) for r in rows]}
        out = {"now": NOW + 3, "who": who, "agents": recs, "collisions": coll, "headline": job.make_headline(recs, jobs, NOW + 3),
               "questions": job.open_questions(recs)}
        text = json.dumps(out, indent=1, sort_keys=True, default=str).replace(str(home), "@HOME@")
        Path(a.out).write_text(text + "\n")
        print(f"agents_golden: {len(recs)} records written to {a.out}")
    finally:
        for sl in sleepers:
            sl.kill()
            sl.wait()
        shutil.rmtree(tmp, ignore_errors=True)


main()
