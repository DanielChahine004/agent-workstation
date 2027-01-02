#!/usr/bin/env python3
"""A stand-in dashboard server for the page smoke test: serves a page folder and answers the API from the Python reference
goldens (compat/http/golden), un-masked (placeholders like "<num:int>" become numbers, "<epoch-s:...>" become times near now).
Gives the page every status block (agents, github, approvals, calendar, ...) that the Rust server does not build yet, so the
page's code paths for them run. It serves the goldens named in SERVED, and does not start when one of them is missing or unusable.

    stub_server.py PAGE_DIR [--port 0]      prints "serving on http://127.0.0.1:PORT"
"""
import gzip, http.server, json, re, sys, time
from pathlib import Path

GOLD = Path(__file__).resolve().parent.parent / "http" / "golden"
# Every golden the stand-in answers from. Named, not globbed: a glob cannot tell that a file is gone. A route the page starts to
# need is added here.
SERVED = ("006_manifest.json", "023_apps.json", "025_repos.json", "026_workspaces.json", "027_claude_files.json", "030_bugs.json",
          "032_exp_build.json", "035_usage.json", "036_tokens.json", "037_usage_breakdown.json", "040_pr_view.json",
          "041_pr_view_waiting.json", "049_nudge_template.json", "050_status.json", "070_project_page.json", "072_chat.json",
          "074_job_news.json", "244_session_go_list.json")

# The versions /api/status names of the side routes' answers (`session_go_ver` ...); None: a server that names none. A test sets
# these, and SIDE, on the imported module.
SIDE_VERS = {"session_go_ver": "v1", "nodes_ver": "v1", "storage_ver": "v1", "voice_acts_ver": "v1", "commands_ver": "v1"}
# The answers of the side routes (Rust only, so no golden): nothing waits.
SIDE = {"/api/commands": {"cards": []},   # the command cards: none
        "/api/session-go": {"records": [], "wsl_cli": {"version": "2.1.345"}, "new_dir": "/made/up/folder"},   # the Go card: none proposed
        "/api/voice-acts": {"acts": [], "recent": [], "now": 0},   # the acts voice waits to run: none
        "/api/cluster/nodes": {"cluster_nodes": [], "cluster_label": "CLUSTER"},   # no cluster
        "/api/storage": {"pc": None, "machines_listed": False, "cluster": {"machines": {}, "disks": {}, "error": None}}}   # nothing measured


def unmask(v, now):
    if isinstance(v, dict):
        return {k: unmask(x, now) for k, x in v.items()}
    if isinstance(v, list):
        return [unmask(x, now) for x in v]
    if isinstance(v, str):
        m = re.fullmatch(r"<epoch-s:(float|int):([+-]\d+)h#\d+>", v)
        if m:
            t = now + int(m.group(2)) * 3600 - 5
            return t if m.group(1) == "float" else int(t)
        if v == "<num:int>":
            return 1000
        if v == "<num:float>":
            return 12.5
        if v == "<str>":
            return "text"
        if v == "<HEX>":
            return "0123456789abcdef"
    return v


def goldens():
    """The SERVED goldens by (path, query); exits naming every one that is missing or unusable."""
    out, bad = {}, []
    for name in SERVED:
        try:
            d = json.loads((GOLD / name).read_text())
            if d["status"] != 200 or d["method"] != "GET" or "body_json" not in d:
                raise ValueError("not a GET answered 200 with a JSON body")
            key = (d["path"], json.dumps(d["query"], sort_keys=True))
        except (OSError, ValueError, KeyError) as e:
            bad.append(f"  {GOLD / name}: {type(e).__name__}: {e}")
            continue
        if key in out:
            bad.append(f"  {GOLD / name}: same request as another golden in SERVED")
        out[key] = d
    if bad:
        sys.exit("stub_server: cannot serve, unusable goldens:\n" + "\n".join(bad))
    return out


def handler(page: Path, gold: dict) -> type:
    """The stand-in's request handler over the page folder `page`, answering the API from `gold`."""
    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def send(self, code, body, ctype):
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            path, _, qs = self.path.partition("?")
            from urllib.parse import parse_qs
            q = json.dumps({k: v for k, v in parse_qs(qs).items()}, sort_keys=True)
            if path in ("/", "/index.html"):
                return self.send(200, (page / "index.html").read_bytes(), "text/html; charset=utf-8")
            if path == "/map.js":
                return self.send(200, (page / "map.js").read_bytes(), "text/javascript; charset=utf-8")
            if path == "/sw.js":
                return self.send(200, (page / "sw.js").read_bytes(), "text/javascript; charset=utf-8")
            if path.startswith("/fonts/") and (page / path[1:]).is_file():
                return self.send(200, (page / path[1:]).read_bytes(), "font/woff2")
            if path == "/api/status":
                d = json.loads(json.dumps(gold[("/api/status", "{}")]["body_json"]))
                body = unmask(d, time.time())
                body["t"] = time.time()
                now = body["t"]
                for w in body.get("waiting", []):   # the Python goldens predate `kind`: their records are correspondence items
                    w.setdefault("kind", "item")
                # the reference fixture has no agent session; one made-up record makes the page draw an agent card
                body["agents"] = [{"id": "00000000-0000-4000-8000-0000000000a1", "name": "Alpha session", "cwd": "/home/x/Code/alpha", "host": "pc", "entrypoint": "cli",
                                   "pid": 123, "started": now - 3600, "status_t": now, "model": "claude-opus-4", "ctx": 50000, "ctx_limit": 200000, "state": "working",
                                   "activity": {}, "jobs": [], "summary": "made-up work", "closed": False, "project": "alpha", "last_t": now - 5}]
                for k in ("session_go_ver", "nodes_ver", "storage_ver", "voice_acts_ver", "commands_ver"):
                    body.pop(k, None)   # the golden's own: a test names them, or none does (an older server)
                body.update(SIDE_VERS or {})
                return self.send(200, json.dumps(body).encode(), "application/json")
            if path == "/api/say-all":   # the message to every session (Rust only)
                return self.send(200, b'{"to": [], "not": [], "last": null}', "application/json")
            if path in SIDE:
                body = dict(SIDE[path], **({"now": time.time()} if path == "/api/voice-acts" else {}))
                return self.send(200, json.dumps(body).encode(), "application/json")
            if path == "/api/addons":   # the add-ons list (apps branch, not in the goldens): none installed
                return self.send(200, b"[]", "application/json")
            if path == "/api/skills":   # the Skills panel (Rust only): not counted yet
                return self.send(200, b'{"ready": false}', "application/json")
            g = gold.get((path, q)) or gold.get((path, "{}"))
            if g:
                body = unmask(g["body_json"], time.time())
                if path == "/api/pr-view":   # the reference fixture's pushes carry no commit subjects; real ones do
                    for r in body.get("revs", []):
                        r.setdefault("subjects", ["made-up commit"])
                return self.send(200, json.dumps(body).encode(), "application/json")
            return self.send(404, b"not found", "text/plain")
    return H


def main():
    page = Path(sys.argv[1])
    port = int(sys.argv[sys.argv.index("--port") + 1]) if "--port" in sys.argv else 0
    gold = goldens()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), handler(page, gold))
    print(f"serving on http://127.0.0.1:{srv.server_address[1]}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
