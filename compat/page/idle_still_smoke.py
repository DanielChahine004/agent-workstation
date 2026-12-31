#!/usr/bin/env python3
"""An idle session whose events age past the 30 minute window is not named by the changes of the status poll; a new event names it
again. A private `job serve` over one made-up session, in real time (about 40 s).

    idle_still_smoke.py --job JOB
"""
import argparse, json, subprocess, sys, tempfile, time
from pathlib import Path

from delta_live_smoke import World, get, line

AGE_S = 25   # how long after the start the oldest event passes its window


def edit(w: World, sid: str, n: int, name: str, at: float) -> str:
    """The two transcript lines of one Edit of `name` at time `at`."""
    t = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(at))
    call = {"type": "tool_use", "id": f"t{n}", "name": "Edit", "input": {"file_path": f"{w.work}/{name}", "old_string": "a", "new_string": "b"}}
    return (line({"type": "assistant", "uuid": f"a{n}", "timestamp": t, "requestId": f"r{n}", "cwd": str(w.work),
                  "message": {"model": "claude-opus-5-5", "id": f"m{n}", "role": "assistant", "content": [call], "usage": {"input_tokens": 100}}})
            + line({"type": "user", "uuid": f"u{n}", "timestamp": t, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": f"t{n}", "content": "ok"}]}}))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    a = ap.parse_args()
    bad: list[str] = []

    def want(ok: bool, what: str) -> None:
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        w = World(Path(t))
        srv = None
        try:
            s = w.add(turns=0)
            sid, tx = s.sid, w.tx / f"{s.sid}.jsonl"
            now = time.time()
            with tx.open("a") as f:
                f.write(edit(w, sid, 2, "half.py", now - 1800 + AGE_S) + edit(w, sid, 3, "kept.py", now - 1500))
            w.set_status(s, "idle", ago=1400)
            srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=w.env(a.job), stdout=subprocess.PIPE, stderr=(Path(t) / "serve.log").open("w"), text=True)
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            assert not base.endswith(":8765"), base

            def record(st: dict) -> dict:
                return next(x for x in st["agents"] if x["id"] == sid)

            end = time.time() + 20
            while True:
                first = get(base)
                if any(x["id"] == sid and len(x.get("edits") or {}) == 2 for x in first.get("agents") or []):
                    break
                assert time.time() < end, "the server never read the made-up transcript"
                time.sleep(0.5)
            counts = lambda st: [p["n"] for p in record(st)["projects"]]
            assert counts(first) == [2], f"the events had aged before the first answer: {record(first)['projects']}"
            ver = first["agents_ver"]
            named: list[str] = []

            def poll() -> None:
                nonlocal ver
                st = get(base, f"?adelta=1&ahave={ver}")
                assert "agents" not in st, "the whole list was sent for a version the server had just given"
                for x in (st.get("agents_delta") or {}).get("changed", []):
                    named.append(x["id"])
                ver = st["agents_ver"]

            while time.time() < now + AGE_S + 10:
                poll()
                time.sleep(1)
            # a loaded machine samples the sessions late: the event leaves at the first sample after its window
            late = time.time() + 40
            while counts(aged := get(base)) != [1] and time.time() < late:
                poll()
                time.sleep(1)
            want(counts(aged) == [1], f"an event left the 30 minute window: {record(aged)['projects']}")
            want(sid not in named and ver == first["agents_ver"], f"the idle session kept its version as its event aged: named {len(named)} times")
            with tx.open("a") as f:
                f.write(edit(w, sid, 4, "new.py", time.time()))
            w.register(s)
            end = time.time() + 30
            while sid not in named and time.time() < end:
                poll()
                time.sleep(0.5)
            want(sid in named, "a new event names the session again")
        finally:
            if srv is not None:
                srv.kill()
                srv.wait()
            w.close()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
