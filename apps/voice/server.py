"""Voice call add-on server: answers GET /api/state for inject.js (the dashboard page's call button and connector card).

Started by the workstation as this app's `command`; listens on 127.0.0.1:$PORT (a port the core picks) and answers only a call that carries
$JOB_APP_SECRET as `X-Job-App-Secret` (the core's proxy adds it), so no web page, DNS-rebinding trick or other local program can read it. Reads two things from the workstation's state
folder and nothing else: `voice.json` (the voice server's address) and the connector's files in `connector/`.
The state folder comes from $JOB_STATE_DIR, else `.job.json` in this folder (written by `job app install`). Python 3 standard library only.
Every fault is answered in the block it belongs to, as {"error": why}; nothing is guessed and no default is substituted.
"""
import hmac
import http.server
import json
import os
import time
import urllib.parse
from pathlib import Path

SECRET = os.environ["JOB_APP_SECRET"]   # set by the core for the command; a missing one stops the server (KeyError)
APP = Path(os.environ.get("JOB_APP_DIR") or Path(__file__).resolve().parent)


def state_dir():
    """The state folder, or raises ValueError naming where it was looked for."""
    env = os.environ.get("JOB_STATE_DIR")
    if env:
        return Path(env)
    f = APP / ".job.json"
    try:
        d = json.loads(f.read_text(encoding="utf-8")).get("state_dir")
    except FileNotFoundError:
        raise ValueError(f"no state folder: $JOB_STATE_DIR is not set and {f} does not exist (install the app with `job app install`)")
    except (OSError, ValueError, AttributeError) as e:
        raise ValueError(f"{f} could not be read: {e}")
    if not isinstance(d, str) or not d:
        raise ValueError(f"{f}: \"state_dir\" must be a path")
    return Path(d)


def voice_block(state):
    """None when voice.json is absent (no call button); {"error": why} when it is unreadable or its url is not one https origin
    (http only for localhost); else {"url"}. As the Python dashboard's `voice` status block."""
    p = state / "voice.json"
    try:
        v = json.loads(p.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return None
    except (OSError, ValueError) as e:
        return {"error": f"{p} could not be read: {e}"}
    url = v.get("url") if isinstance(v, dict) else None
    u = urllib.parse.urlsplit(url) if isinstance(url, str) else None
    local = u is not None and u.hostname in ("localhost", "127.0.0.1")
    if u is None or u.scheme not in (("https", "http") if local else ("https",)) or not u.hostname or u.path or u.query or u.fragment \
            or u.username or url != f"{u.scheme}://{u.netloc}":
        return {"error": f"{p}: \"url\" must be the voice server's origin, like https://pc.tailnet.ts.net:8445 (no path or slash); got {url!r}"}
    return {"url": url}


def read_rec(d, name):
    """A connector file as a dict: {} when absent; ValueError when it exists but is not a JSON object."""
    p = d / name
    try:
        v = json.loads(p.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as e:
        raise ValueError(f"{p} could not be read: {e}")
    if not isinstance(v, dict):
        raise ValueError(f"{p} is not a JSON object")
    return v


def connector_block(state):
    """The pending request and the connection, never tokens or hashes (connector.py `dash_status`). None when the connector has
    no folder; {"error"} when one of its files is unreadable."""
    d = state / "connector"
    if not d.is_dir():
        return None
    t = time.time()
    try:
        p, tok, a, vq, tq, lf, base = (read_rec(d, n) for n in ("pending.json", "tokens.json", "act.json", "voiceq.json", "tapq.json", "lastfile.json", "public.json"))
    except ValueError as e:
        return {"error": str(e)}
    on_answer = vq.get("on") if (d / "voiceq.json").exists() else True   # on until the user turns it off
    if not isinstance(on_answer, bool):
        return {"error": f"{d / 'voiceq.json'} has no true or false \"on\""}
    on_tap = tq.get("on") if (d / "tapq.json").exists() else False   # off until the user turns it on
    if not isinstance(on_tap, bool):
        return {"error": f"{d / 'tapq.json'} has no true or false \"on\""}
    pend = {k: p.get(k) for k in ("req_id", "client_name", "redirect_host", "t_created", "t_expires")} if p.get("req_id") and (p.get("t_expires") or 0) > t else None
    conn = {k: tok.get(k) for k in ("client_name", "approved_t", "last_call_t")} if (tok.get("refresh_exp") or 0) > t else None
    last = {k: lf.get(k) for k in ("path", "size", "t")} if isinstance(lf.get("path"), str) and isinstance(lf.get("t"), (int, float)) else None
    return {"pending": pend, "connected": conn, "act": {"on": a.get("on") is True, "by": a.get("by"), "t": a.get("t")},
            "answer_by_voice": {"on": on_answer, "by": vq.get("by"), "t": vq.get("t")},
            "answer_by_tap": {"on": on_tap, "by": tq.get("by"), "t": tq.get("t")}, "base": base.get("base"), "last_file": last}


def answer():
    try:
        s = state_dir()
    except ValueError as e:
        return {"t": time.time(), "voice": {"error": str(e)}, "connector": {"error": str(e)}}
    return {"t": time.time(), "voice": voice_block(s), "connector": connector_block(s)}


class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def do_GET(self):
        if not hmac.compare_digest(self.headers.get("X-Job-App-Secret", "").encode(), SECRET.encode()):
            self.send_error(403, "this add-on answers the workstation's core only")
            return
        if self.path.split("?")[0] != "/api/state":
            self.send_error(404, "only /api/state")
            return
        b = json.dumps(answer()).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(b)

    def log_message(self, *a):
        pass


if __name__ == "__main__":
    server = http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H)
    print(f"listening on 127.0.0.1:{server.server_address[1]}", flush=True)
    server.serve_forever()
