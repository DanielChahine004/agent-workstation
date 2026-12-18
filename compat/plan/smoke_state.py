#!/usr/bin/env python3
"""State files for the page smoke test with the Claude plan gauges filled: a plan reading and its history, a token log with calls in the
current plan week, and one transcript. Usage: smoke_state.py OUT_DIR   (OUT_DIR is copied over the scratch state folder and the scratch
Claude home by page_smoke.py --state-extra). Times are relative to now, so the page shows live-looking gauges."""
import json
import sqlite3
import sys
import time
from pathlib import Path

out = Path(sys.argv[1])
now = time.time()
st = out / "state"
(st / "tokenlog").mkdir(parents=True)
H = 3600.0
week_resets = now + 3 * 86400
json.dump({"t": now - 60, "five_hour": {"pct": 37.0, "resets": now + 2 * H}, "week": {"pct": 62.0, "resets": week_resets}, "error": None, "attempt": now - 60, "stop": None},
          open(st / "plan_usage.json", "w"))
json.dump([[now - 30 * H, 20.0, now - 20 * H, 40.0, week_resets], [now - 10 * H, 30.0, now - 5 * H, 55.0, week_resets], [now - 60, 37.0, now + 2 * H, 62.0, week_resets]],
          open(st / "plan_usage_history.json", "w"))
SCHEMA = ("CREATE TABLE calls (msg_id TEXT PRIMARY KEY, t REAL, ts TEXT, sid TEXT, model TEXT, proc TEXT, task TEXT, how TEXT, proj TEXT, sub INTEGER, "
          "agent_type TEXT, turn TEXT, trig TEXT, inp INTEGER, out INTEGER, cw INTEGER, cr INTEGER, w REAL, ctx INTEGER, src TEXT)")
iso = time.gmtime(now)
db = sqlite3.connect(st / "tokenlog" / f"calls-{iso.tm_year}-W{time.strftime('%V', iso)}.sqlite")
db.execute(SCHEMA)
for i in range(12):
    db.execute("INSERT INTO calls VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
               (f"m{i}", now - (i + 1) * H, "", f"sess{i % 4}", "claude-opus-5-5" if i % 3 else "claude-sonnet-5-5", "main" if i % 2 else "subagent", "coding", "x",
                f"proj{i % 3}", i % 2, "", f"t{i}", "message from another session" if i % 5 == 0 else "user", 100, 50, 10, 1000, (12 - i) * 1e6, 1000 + i * 30000, "f"))
db.commit()
db.close()
(st / "tokenlog" / "state.json").write_text("{}")
home = out / "home" / ".claude" / "projects" / "p"
home.mkdir(parents=True)
(home / "s1.jsonl").write_text(json.dumps({"type": "assistant", "sessionId": "s1", "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(now - 1800)),
                                           "cwd": "/home/x/Code/alpha", "message": {"id": "m1", "model": "claude-opus-5-5", "usage": {"input_tokens": 1000, "output_tokens": 500}}}) + "\n")
