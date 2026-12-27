"""What the page scripts of compat/page and the standing test copy (compat/testcopy.py) share: the made-up state of
compat/http/make_fixture_state.py, the environment a server on it needs, its start, and the shapes of a made-up session, question
and decision tree. Every value is made up."""
import json
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

MAKE_STATE = Path(__file__).resolve().parent / "http" / "make_fixture_state.py"
# one selector question with options, as a Claude session asks it
ONE = [{"question": "The tap-answer branch passes its tests. Merge it into main now?", "header": "Merge", "multiSelect": False, "options": [
    {"label": "Merge now (Recommended)", "description": "Main gets the change today; the full check runs after."},
    {"label": "Wait for the full check", "description": "Runs the whole suite first, about 40 minutes."},
    {"label": "Keep the branch open", "description": "No merge yet; two more changes are coming."}]}]


def build(fx, env=None):
    """The made-up state in the new folder `fx`. `env`: the builder's environment (default: this process's); its HOME is the
    folder the made-up job records and Go cards name."""
    subprocess.run([sys.executable, str(MAKE_STATE), str(fx)], check=True, stdout=subprocess.DEVNULL, env=env)


def server_env(base, fx, backups, config):
    """`base` with what a server on the built state `fx` needs, every key of its env.json last."""
    env = dict(base, HOME=str(fx / "home"), JOBS_STATE=str(fx / "state"), JOB_CONFIG=str(config), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(backups))
    env.update(json.loads((fx / "env.json").read_text()))
    return env


def start_server(cmd, env, **kw):
    """Starts `cmd`, which prints `serving on http://HOST:PORT` first: (process, port). Never port 8765."""
    srv = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, text=True, **kw)
    line = srv.stdout.readline()
    try:
        port = int(line.strip().rsplit(":", 1)[1])
    except (IndexError, ValueError):
        srv.kill()
        raise RuntimeError(f"the server printed no address (exit {srv.wait()}): {line!r}") from None
    if port == 8765:
        srv.kill()
        raise RuntimeError("the server took port 8765, the live dashboard's")
    return srv, port


def session(home, sid, pid, name, cwd, entrypoint, model, questions=None, status="waiting", since=0):
    """The files of one session of the Claude home `home`, run by the live process `pid`: a transcript and a registry entry with
    `status` set `since` seconds ago. With `questions`, its AskUserQuestion (tool use `toolu_<sid>`) is pending."""
    now = time.time()
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(now))
    start = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
    (home / "sessions").mkdir(parents=True, exist_ok=True)
    slug = "".join(c if c.isalnum() else "-" for c in str(cwd))
    (home / "projects" / slug).mkdir(parents=True, exist_ok=True)
    base = {"parentUuid": None, "isSidechain": False, "sessionId": sid, "timestamp": stamp, "cwd": str(cwd), "entrypoint": entrypoint}
    content = [{"type": "tool_use", "id": "toolu_" + sid, "name": "AskUserQuestion", "input": {"questions": questions}}] if questions else [{"type": "text", "text": "Made-up reply."}]
    lines = [dict(base, type="user", uuid=sid + "u", message={"role": "user", "content": "go"}),
             dict(base, type="assistant", uuid=sid + "a", requestId="r" + sid, message={"id": "m" + sid, "role": "assistant", "model": model, "content": content,
                  "usage": {"input_tokens": 1, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}})]
    transcript = home / "projects" / slug / f"{sid}.jsonl"
    transcript.write_text("".join(json.dumps(x, separators=(",", ":")) + "\n" for x in lines))
    at = (now - since) * 1000
    (home / "sessions" / f"{pid}.json").write_text(json.dumps({"sessionId": sid, "pid": pid, "procStart": start, "cwd": str(cwd), "status": status,
        "statusUpdatedAt": at, "startedAt": at, "entrypoint": entrypoint, "kind": "interactive", "name": name}))
    return transcript


def ask_question(base, sid, tool_use_id, questions, timeout=None):
    """The question hook: posts a selector question and stays open until the server replies; the reply."""
    body = json.dumps({"session_id": sid, "tool_use_id": tool_use_id, "questions": questions}).encode()
    req = urllib.request.Request(base + "/api/voice-question/ask", data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def tree_steps():
    """A decision tree with one step that waits on the user and one planned step."""
    return [{"id": "r", "parent": None, "state": "kept", "title": "Start", "short": "Start", "result": "ok"},
            {"id": "w", "parent": "r", "state": "open", "title": "Grid", "short": "Which grid?", "result": "built", "wait": "Which made-up grid?"},
            {"id": "p", "parent": "r", "state": "planned", "title": "A made-up plan", "short": "Finer grid?", "plan": "Rerun the made-up fit.", "decides": "which grid"}]
