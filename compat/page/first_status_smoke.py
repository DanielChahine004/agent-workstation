#!/usr/bin/env python3
"""The first status request after a pause, asked as the page asks: it must not take far longer than the ones that follow.

With nobody watching, the server's kept answer goes stale, so the first request of a page load builds one while the browser waits.
What that build costs grows with the projects: here a private `job serve` over made-up projects, each with a loop and a long
research tree (the tree of a project with a loop is read at every build). It failed by over 1 s when each time in a tree
compiled its pattern anew.

    first_status_smoke.py --job JOB [--pause S]     a private server over the made-up projects
    first_status_smoke.py --url http://HOST:PORT    a server that runs already (GET only; counts as someone watching)

Fails when the median first request after a pause takes over LIMIT_MS more than the median of the requests that follow.
"""
import argparse, http.client, json, os, statistics, subprocess, sys, tempfile, time
from pathlib import Path
from typing import NewType
from urllib.parse import urlsplit

Millis = NewType("Millis", float)
Seconds = NewType("Seconds", float)
LIMIT_MS = Millis(100.0)
ROUNDS, FOLLOWING = 3, 10
# 15 s until the server stops counting the last asker as watching (VIEWER_S), then its last build (over 1 s on the slow server this
# check is for), then 3 s until that build is too old (MAX_AGE); the rest is margin
PAUSE_S = Seconds(25.0)
PROJECTS, STEPS = 8, 120


def wait_ms(host: str, port: int) -> Millis:
    """One GET /api/status as the page sends it: the time to the first byte of the answer."""
    c = http.client.HTTPConnection(host, port, timeout=60)
    c.connect()
    t0 = time.perf_counter()
    c.request("GET", "/api/status", headers={"Accept-Encoding": "gzip"})
    r = c.getresponse()
    ms = Millis((time.perf_counter() - t0) * 1000)
    body = r.read()
    c.close()
    if r.status != 200:
        raise SystemExit(f"GET /api/status: HTTP {r.status}: {body[:200]!r}")
    return ms


def measure(host: str, port: int, pause: Seconds) -> bool:
    """ROUNDS pauses, each followed by the first request and FOLLOWING more; print them and say whether the check holds."""
    first: list[Millis] = []
    following: list[Millis] = []
    for i in range(ROUNDS):
        time.sleep(pause)
        first.append(wait_ms(host, port))
        for _ in range(FOLLOWING):
            time.sleep(0.05)
            following.append(wait_ms(host, port))
        print(f"round {i}: first after a {pause:g} s pause {first[-1]:.0f} ms", flush=True)
    a, b = statistics.median(first), statistics.median(following)
    ok = a - b <= LIMIT_MS
    print(f"{'ok  ' if ok else 'BAD '} the first status request after a pause: median {a:.0f} ms, the following ones {b:.0f} ms "
          f"(limit: {LIMIT_MS:.0f} ms more)")
    return ok


def make_world(root: Path) -> dict[str, str]:
    """PROJECTS projects with a plan, a tree of STEPS steps and a loop under `root`; the environment of a server that reads them."""
    home, state = root / "home", root / "state"
    state.mkdir()
    loops = {}
    for p in range(PROJECTS):
        d = home / "Code" / f"project{p}"
        (d / "plan").mkdir(parents=True)
        (d / "correspondence.md").write_text(f"# project{p}\n\n## Session\nNow: made up.\n")
        steps = [{"id": f"s{i}", "parent": None if i == 0 else f"s{(i - 1) // 3}", "state": "kept", "short": f"Step {i}?", "title": f"Step {i}",
                  "result": "yes", "question": f"Does step {i} hold?", "written": "2026-01-02T03:04:05Z", "date": "2026-01-02"} for i in range(STEPS)]
        (d / "plan" / "tree.jsonl").write_text("".join(json.dumps(s) + "\n" for s in steps))
        loops[d.name] = {"dir": str(d), "on": False, "since": 0.0, "until": 0.0, "passes": 40, "used": 0}
    (state / "loops.json").write_text(json.dumps({"projects": loops}))
    (root / "config.toml").write_text(f'state_dir = "{state}"\nproject_roots = ["{home}/Code"]\nwin_code = "{root}/no-windows"\nopt_root = "{root}/no-opt"\n')
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE", "XDG_CONFIG"))}
    env.update(HOME=str(home), JOBS_STATE=str(state), JOB_CONFIG=str(root / "config.toml"), JOB_BACKEND="posix", JOB_BACKUPS=str(root / "backups"),
               JOBRS_TEST_UNITS="1", JOB_DISK_WARN="0", JOB_DISK_FLOOR="0", no_proxy="127.0.0.1")
    return env


def main() -> None:
    """Measure the server named, or a private one; exit 1 when the check fails."""
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    where = ap.add_mutually_exclusive_group(required=True)
    where.add_argument("--job")
    where.add_argument("--url")
    ap.add_argument("--pause", type=float, default=PAUSE_S)
    a = ap.parse_args()
    if a.url:
        u = urlsplit(a.url)
        ok = measure(u.hostname, u.port, Seconds(a.pause))
    else:
        with tempfile.TemporaryDirectory(prefix="first_status_smoke_") as t:
            env = make_world(Path(t))
            srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            try:
                port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
                assert port != 8765
                ok = measure("127.0.0.1", port, Seconds(a.pause))
            finally:
                srv.terminate()
                srv.wait(timeout=30)
    print("first_status_smoke: " + ("ok" if ok else "FAILED"))
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
