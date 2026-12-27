#!/usr/bin/env python3
"""Stand-in for the helper's `vpn view`: made-up frames on stdout, every stdin line kept in DIR/received. Never a browser.

    vpn_view_standin.py DIR vpn view --token HEX

The token must be the one in DIR/vpn-view-token, which is removed as it is read (good once; else exit 3). DIR/view_mode, if there:
`silent` (no frame), `bad` (a line that is no frame), `echo_bad` (on a text, repeat it in a bad line and on stderr), `stubborn`
(ignores close and the end of stdin, and has a child of its own), `slow_eof` (1.5 s after the end of stdin, writes DIR/eof_done), `orphan` (a child in a session of its own), `exit` (ends at once), `closed:REASON` (one frame, then the
helper's last line). DIR/frame.b64 replaces the picture.
"""
import json, os, signal, subprocess, sys, threading, time
from pathlib import Path

# 1x1 grey JPEG
PIXEL = ("/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////"
         "wgALCAABAAEBAREA/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxA=")


def main() -> int:
    d = Path(sys.argv[1])
    token = sys.argv[sys.argv.index("--token") + 1]
    held = d / "vpn-view-token"
    if not held.exists() or held.read_text() != token:
        print("the token is not the one in the file", file=sys.stderr)
        return 3
    held.unlink()
    with open(d / "view_tokens", "a") as f:
        f.write(token + "\n")
    mode = (d / "view_mode").read_text().strip() if (d / "view_mode").exists() else ""
    pids = [os.getpid()]
    if mode == "stubborn":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        pids.append(subprocess.Popen(["sleep", "120"]).pid)
    if mode == "orphan":
        quiet = subprocess.DEVNULL
        pids.append(subprocess.Popen(["sleep", "120"], start_new_session=True, stdin=quiet, stdout=quiet, stderr=quiet).pid)
    (d / "view_pid.tmp").write_text(" ".join(map(str, pids)))
    os.replace(d / "view_pid.tmp", d / "view_pid")
    if mode == "exit":
        return 0

    def say(line: str) -> None:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()

    def picture() -> str:
        return (d / "frame.b64").read_text().strip() if (d / "frame.b64").exists() else PIXEL

    def frames() -> None:
        while True:
            say(json.dumps({"frame": picture(), "w": 780, "h": 1200}))
            time.sleep(0.3)

    if mode == "bad":
        say('{"picture": "not a frame"}')
    elif mode.startswith("closed:"):
        say(json.dumps({"frame": picture(), "w": 780, "h": 1200}))
        time.sleep(1)
        say(json.dumps({"closed": mode.split(":", 1)[1]}))
        return 0
    elif mode != "silent":
        threading.Thread(target=frames, daemon=True).start()
    for line in sys.stdin:
        with open(d / "received", "a") as f:
            f.write(line)
        got = json.loads(line)
        if mode == "stubborn":
            continue
        if "close" in got:
            say(json.dumps({"closed": "closed_by_user"}))
            return 0
        if mode == "echo_bad" and "text" in got:
            print(got["text"], file=sys.stderr, flush=True)
            say(json.dumps({"error": got["text"]}))
    if mode == "stubborn":
        time.sleep(120)
    if mode == "slow_eof":
        time.sleep(1.5)
        (d / "eof_done").write_text("1")
    return 0


if __name__ == "__main__":
    sys.exit(main())
