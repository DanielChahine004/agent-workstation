"""Normalisation rules for the golden HTTP files. Two captures of the same server must be byte-identical, so every
value that changes between runs is replaced by a placeholder. A rule lives here and nowhere else.

Principle: a mask may hide a value that truly varies between runs, never its type, unit, format, width, alignment or order.
So a placeholder names the field and carries the JSON type (`<pid:int>`, `<s:float>`, `<hash:str>`); a number keeps int vs float;
a date or time keeps its exact format; a date keeps its offset from the capture day, so order stays checkable.

What is replaced (in this order), and the placeholder:

  R1 paths      the fixture folder -> <FX>; the copy of the workstation source -> <SRC>; the scratch folder -> <TMP>;
                the real home folder (the server sees the fixture home there) -> <HOME>; the Windows-side mount
                (hidden from the server; its name still appears in the server's own messages) -> <WINMNT>, and
                <WINMNT>/Users/<name> -> <WINHOME>
  R2 endpoint   the server's host:port -> <HOST>   (the port is random each run)
  R3 job ids    a job id (NNNN-NNNNNN-xxxx) that is not one of the fixture's -> <JOBID1>, <JOBID2>, ... by first appearance
                in the capture (a new job's id is its start time). Within one answer, dict keys are visited in sorted order.
  R4 stamps     ?v=NNNNNNNNN (icon cache keys) -> ?v=<mtime>;  YYYYMMDD-HHMMSS- (upload names) -> 99999999-999999-;
                YYYY-MM-DD[ T]HH:MM[:SS[.fff]][Z|+hh:mm] (not 2099, the fixture's away date) -> the same text with every digit 9,
                so T vs space, seconds, fraction and zone stay checkable;
                YYYY-MM-DD (not 2099) within DATE_WINDOW_D days of the capture day -> <date:+Nd> (N = days from the capture day,
                UTC), so a list of days keeps its order; a date further away is a fixture constant and stays as written
  R5 hex        a run of 32 or more hex digits (tokens, keys, hashes of volatile content) -> <HEX>
  R6 epochs     in JSON, a number under a key in EPOCH_KEYS (fields known to hold epoch time) that lies within 30 days of the
                capture clock -> "<epoch-U:T:+Nh#k>": U = s (seconds) or ms (milliseconds), T = int or float, N = whole hours from
                the fixture's build time (what the fixture's own times are measured from; whole days, "+Nd", for the fields in
                FLOORED_KEYS, which the server rounds down to the hour), k = the rank of the value among the
                epoch fields of the same object (equal values share a rank), so "started <= ended" stays checkable.
                A null stays null. A number in the window under any other key is a capture error (a field to list).
  R7 keys       in JSON, a non-null value under a volatile key (VOLATILE_KEYS) -> "<name:type>"; null stays null
  R7b stamps    in JSON, every value under an `imgs` key (photo stamps made from file mtime and inode) -> "<stamp:str>"
  R8 shapes     in JSON, every value under the paths in SHAPE_PATHS (live machine readings: the machine block with its disks and
                GPU, history samples, the agent-scan call count, the project and unmanaged-process lists) -> "<num:int>",
                "<num:float>", "<str>", "<bool>"; null, key names and object nesting are kept. A list keeps one element per
                distinct shape when its elements are objects or lists (their number depends on the machine, not on the server's code); a list of plain values keeps its length.
  R9 lists      the history list (LIST_DEDUP) is reduced the same way: it grows with the clock; every element must have the
                same shape as the others or the capture records each distinct shape.
  R10 timings   non-null values under keys in ALWAYS_KEYS (timings; content hashes of volatile status blocks) -> "<name:type>";
                a key in BANDS (a field known to be in seconds) also carries "lt<limit>" or "ge<limit>" (<limit> in seconds), so
                milliseconds in a seconds field fail

Headers: every response header is recorded except Date, Server and Connection (DROP_HEADERS), which change with the run, the Python version and the HTTP library.
Content-Length is checked against the body the capture received and recorded as "<body-length>" (a mismatch is recorded as the
two numbers). ETag keeps its quoting and weak/strong form: "<etag>" or W/"<etag>" (the 304 round trip that proves the tag works is
recorded as its own file). The HTTP version of the status line is recorded as `http_version`.
"""
import datetime
import os
import re
import time

DROP_HEADERS = ("date", "server", "connection")   # change with every run, Python version or HTTP library (design section 8)

VOLATILE_KEYS = {   # key name -> placeholder name (non-null values only); the placeholder is "<name:type>"
    "pid": "pid", "unit_pid": "pid", "boot_id": "boot", "token": "token", "port": "port", "elapsed": "s",
}
EPOCH_KEYS = {   # fields that hold epoch time (seconds, or milliseconds): R6
    "t", "ts", "tt", "t0", "start", "end", "now", "since", "live_since", "submitted", "started", "ended", "server_started",
    "idle_since", "sized_t", "snooze_until", "rush_until", "checked", "ok_at", "checked_t", "written",
    "t_created", "t_expires", "approved_t", "last_call_t", "head_t", "created", "claimed_t", "started_t", "done_t",
}
FLOORED_KEYS = {"since", "t0"}   # epoch fields the server rounds down to a whole hour: their offset is kept in days only (an hour offset would flip with the minute)
ALWAYS_KEYS = {   # key name -> placeholder name, replaced when not null: timings and content hashes that change with the run
    "idle_for_s": "s", "age_s": "s",
    "call_ms_avg": "ms", "first_ms": "ms", "refresh_ms": "ms", "refresh_ms_max": "ms", "sum_ms": "ms",
    "github_ver": "hash", "plan_docs_ver": "hash", "slow_ver": "hash", "static": "hash", "sv": "hash",
    "agents_ver": "hash", "spec_projects_ver": "hash",
    "session_go_ver": "hash", "nodes_ver": "hash", "storage_ver": "hash", "voice_acts_ver": "hash", "commands_ver": "hash",
}
BANDS = {"elapsed": 1e4, "idle_for_s": 1e3, "age_s": 1e3}   # known-seconds fields: limit in seconds; a value over it reads "ge<limit>"
ROUTE_KEYS = {"/api/push/key": {"key": "key"}, "/api/chat": {"v": "hash"}}   # route -> volatile key names that matter on that route only

# route -> key paths whose values are live machine readings (R8). Everything else in the body, numbers included, comes from the fixture.
SHAPE_PATHS = {
    "/api/status": ("machine", "history", "agents_perf.calls", "projects.cpu_now", "projects.mem", "projects.unmanaged_cpu", "unmanaged"),
}
# route -> top-level keys left out of the recorded body: a block a background thread adds only when its first reading has finished
# (a control run of the same Python build recorded `plan_usage` in some captures and not in others, scope.md finding). The Rust
# build's own block is judged when stage 5 builds it.
DROP_KEYS = {
    "/api/status": ("plan_usage",),
}
LIST_DEDUP = {   # route -> key paths whose list keeps one element per distinct masked shape (R9)
    "/api/status": ("history",),
}

DATE_WINDOW_D = 60
JOBID = re.compile(r"\b\d{4}-\d{6}-[0-9a-f]{4}\b")
STAMP = re.compile(r"\b\d{8}-\d{6}-")
MTIME = re.compile(r"\?v=\d{9,}\b")   # the whole value: a hex hash may start with 9+ digits (R5 masks it)
DATE = re.compile(r"\b(?!2099)(\d{4}-\d\d-\d\d)\b")
WINMNT = "/mnt" + "/c"   # built in two parts: this repo carries no such path as text
DATETIME = re.compile(r"\b(?!2099)\d{4}-\d\d-\d\d[T ]\d\d:\d\d(?::\d\d(?:\.\d+)?)?(?:Z|[+-]\d\d:?\d\d)?")
HEX = re.compile(r"\b[0-9a-f]{32,}\b")


def kind(v):
    """The JSON type of v as a word; int and float are told apart."""
    if isinstance(v, bool):
        return "bool"
    if isinstance(v, int):
        return "int"
    if isinstance(v, float):
        return "float"
    if isinstance(v, str):
        return "str"
    if isinstance(v, list):
        return "list"
    if isinstance(v, dict):
        return "object"
    raise TypeError(f"not a JSON value: {v!r}")


def mask(name, v, band=None):
    """The placeholder "<name:type>" for a non-null value; a known-seconds field adds "lt<limit>" or "ge<limit>"."""
    tag = f"<{name}:{kind(v)}"
    if band is not None:
        if not isinstance(v, (int, float)) or isinstance(v, bool):
            raise SystemExit(f"normalise: a seconds field holds {v!r}, not a number")
        tag += (":lt" if v < band else ":ge") + f"{band:g}"
    return tag + ">"


class Ctx:
    """What the rules need to know about one capture run."""

    def __init__(self, fx, src, tmp, port, known_ids, t0, now=None):
        self.paths = sorted([(str(fx), "<FX>"), (str(src), "<SRC>"), (str(tmp), "<TMP>")], key=lambda p: -len(p[0]))
        self.home = str(os.path.expanduser("~"))
        self.port = str(port)
        self.known_ids = set(known_ids)
        self.new_ids = {}
        self.t0 = t0     # the fixture's build time: the fixture's own times are offsets from it
        self.now = now if now is not None else time.time()   # the capture clock; the capture updates it before each answer
        self.unlisted = []   # paths of numbers in the epoch window under keys not in EPOCH_KEYS

    def jobid(self, m):
        if m in self.known_ids:
            return m
        return self.new_ids.setdefault(m, "<JOBID%d>" % (len(self.new_ids) + 1))

    def date(self, m):
        """<date:+Nd> for a date near the capture day (UTC), else the date itself."""
        d = datetime.date.fromisoformat(m.group(1))
        n = (d - datetime.datetime.fromtimestamp(self.now, datetime.timezone.utc).date()).days
        return "<date:%+dd>" % n if abs(n) <= DATE_WINDOW_D else m.group(0)

    def text(self, s):
        for p, ph in self.paths:
            s = s.replace(p, ph)
        s = re.sub(re.escape(WINMNT) + r"/Users/[^/\s\"']+", "<WINHOME>", s)
        s = s.replace(WINMNT, "<WINMNT>").replace(self.home, "<HOME>")
        s = re.sub(r"\b[A-Za-z]:\\Users\\[^\\\s\"']+", "<WINHOME>", s)   # the server shows the Windows home as C:\Users\<name>
        s = re.sub(r"(?:127\.0\.0\.1|localhost|\[::1\]):" + self.port + r"\b", "<HOST>", s)
        s = JOBID.sub(lambda m: self.jobid(m.group(0)), s)
        s = STAMP.sub(lambda m: re.sub(r"\d", "9", m.group(0)), s)
        s = MTIME.sub("?v=<mtime>", s)
        s = DATETIME.sub(lambda m: re.sub(r"\d", "9", m.group(0)), s)
        s = DATE.sub(self.date, s)
        s = HEX.sub("<HEX>", s)
        return s

    def unit(self, v):
        """"s" or "ms" when v is a number within 30 days of the capture clock in that unit, else None."""
        if isinstance(v, bool) or not isinstance(v, (int, float)):
            return None
        lo, hi = self.now - 30 * 86400, self.now + 30 * 86400
        if lo <= v <= hi:
            return "s"
        if lo * 1000 <= v <= hi * 1000:
            return "ms"
        return None

    def epochs(self, d):
        """{key: token} for the epoch fields of one object: unit, int or float, whole hours (days for FLOORED_KEYS) from the fixture's
        build time, and the rank among the object's own epoch fields."""
        vals = {k: (self.unit(x), x / 1000 if self.unit(x) == "ms" else x) for k, x in d.items() if k in EPOCH_KEYS and self.unit(x)}
        ranks = {x: i + 1 for i, x in enumerate(sorted({x for _, x in vals.values()}))}
        off = lambda k, x: "%+dd" % round((x - self.t0) / 86400) if k in FLOORED_KEYS else "%+dh" % round((x - self.t0) / 3600)
        return {k: "<epoch-%s:%s:%s#%d>" % (u, kind(d[k]), off(k, x), ranks[x]) for k, (u, x) in vals.items()}

    def leaf(self, v):
        """R8: a live reading reduced to its type."""
        if isinstance(v, (int, float)) and not isinstance(v, bool):
            return mask("num", v)
        return "<str>" if isinstance(v, str) else "<bool>"

    def json(self, v, route=None, trail=""):
        shaped = any(trail == p or trail.startswith(p + ".") for p in SHAPE_PATHS.get(route, ()))
        if isinstance(v, dict) and not trail:
            v = {k: x for k, x in v.items() if k not in DROP_KEYS.get(route, ())}
        if isinstance(v, dict):
            out = {}
            ep = self.epochs(v)
            for k, x in sorted(v.items()):
                k2 = self.text(k)
                sub = (trail + "." + k) if trail else k
                if k in ep:
                    out[k2] = ep[k]
                elif k in ALWAYS_KEYS and x is not None:
                    out[k2] = mask(ALWAYS_KEYS[k], x, BANDS.get(k))
                elif k in VOLATILE_KEYS and x is not None:
                    out[k2] = mask(VOLATILE_KEYS[k], x, BANDS.get(k))
                elif k in ROUTE_KEYS.get(route, {}) and x is not None:
                    out[k2] = mask(ROUTE_KEYS[route][k], x)
                elif k == "imgs" and isinstance(x, dict):   # photo stamps come from file mtime and inode
                    out[k2] = {self.text(n): "<stamp:str>" for n in x}
                else:
                    out[k2] = self.json(x, route, sub)
            return out
        if isinstance(v, list):
            rows = [self.json(x, route, trail) for x in v]
            if (shaped or trail in LIST_DEDUP.get(route, ())) and any(isinstance(x, (dict, list)) for x in v):
                return [r for i, r in enumerate(rows) if r not in rows[:i]]
            return rows
        if v is None:
            return None
        if shaped:
            return self.leaf(v)
        if isinstance(v, str):
            return self.text(v)
        if isinstance(v, (int, float)) and not isinstance(v, bool) and self.unit(v):
            self.unlisted.append((route, trail))
        return v

    def header(self, name, value, body_len=None):
        if name == "etag":
            m = re.fullmatch(r'(W/)?"(.*)"', value)
            return (m.group(1) or "") + '"<etag>"' if m else "<etag:unquoted>"
        if name == "content-length":
            return "<body-length>" if body_len is not None and value == str(body_len) else f"<mismatch:{value}!={body_len}>"
        return self.text(value)
