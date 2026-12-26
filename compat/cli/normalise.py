"""Normaliser for the CLI transcript (own copy, used only by capture_cli.py).

Principle: a mask may hide a value that truly varies between runs, never its type, unit, format, width, alignment
or order. Rules, applied in this order to every stdout/stderr text (argv words and `--help` text get only rules 1, 2,
via `plain`):
 1. The scratch state dir -> <STATE>; the scratch working dir -> <CWD>; the scratch root -> <TMP>.
 2. Job IDs (`\\d{4}-\\d{6}-[0-9a-f]{4}`) -> <ID1>, <ID2>, ... in order of first appearance in the whole transcript.
 3. Wall-clock timestamps (ISO `2026-12-16T23:18:52.5Z`, `2026-12-16 23:18:52`, HH:MM:SS): every digit -> 9
    (`9999-99-99T99:99:99.9Z`), so `T` vs space, seconds, fraction and `Z` vs offset stay visible.
 4. Durations and ages (`12s`, `3m`, `1m05s`, `1h02m`, `0.4s`): the leading number collapses to one 9 (its width
    varies), a zero-padded minutes/seconds part and a fraction keep their digit count: `9s`, `9m`, `9m99s`, `9h99m`, `9.9s`.
 5. Process IDs written as `pid 123`, `pid=123`, `"pid": 123` -> pid <PID>.
 Trailing whitespace is kept.
`ls` (table), `ls_table`: the "unmanaged heavy processes" line is dropped (machine-wide: processes outside `job`). Each
TIME, CORES and MEM cell is masked by digit shape inside its own cell and right-aligned to the same column end
(TIME `9s`/`9m99s`/`9h99m`, CORES `9.9`, MEM `9U` = digits and a unit letter); a state word longer than the STATE
column (`cancelled`) shifts the cells to its right, and the shift is applied. A "-" cell stays "-" except on live rows
(running/paused/starting/queued/waiting), where a sample may or may not exist yet: there "-" and a number both become
the shape token. Job IDs become <IDn> padded to the ID's width.
`top`, `reduce_top`: line 1 (machine-wide) loses a final " throttled: <known reasons>" and keeps its labels and punctuation; sizes become `9U`, other decimals `9.9`,
other integers `9`. Project rows keep name, RUNNING, QUEUED, PAUSED (fixture values) and mask CORES, MEM, UNMANAGED by
shape. Rows outside `job`, which the code builds only from unmanaged processes (no running, queued or paused job:
all three counts 0, including the "(other)" row), are dropped: the scratch state's own project always has a live job in
the steps that run `top`. The job table is handled like `ls`. Any other line raises.
The capture cannot run in a private PID namespace: `job run` needs systemd-run, which fails there ("Failed to connect to
bus"), so the rows above are the only ones dropped.
`ls --json`, `json_text`: null stays null and bool stays bool; a non-null number under an EPOCH_KEYS key becomes
`<epoch-s:int:+0d>` / `<epoch-ms:float:+0d>` (unit by magnitude, any other magnitude raises; int vs float; day offset
from the capture start `START`; a time outside the run itself, before `START` - 2 s or after now + 2 s, gets `!outside-run` after
its day offset, so a time-zone slip or a wrong clock shows although the day offset is still +0d: stage 2b fix of the open finding
"epochs keep only the day offset"; a time inside the run keeps the token of the frozen golden); `check_epoch_order` raises if submitted > started or started > ended in one record; a
non-null value under another JSON_VOLATILE key becomes `<v:int>`, `<v:float>` or `<v:str>`; the rest passes rules 1-5.
"""
import json
import re
import time

ID_RE = re.compile(r"\b\d{4}-\d{6}-[0-9a-f]{4}\b")
START = None   # capture start (epoch seconds), set by capture_cli.py; day offsets of epochs count from it
RUN_SLACK_S = 2.0   # a record time may lie this far before START or after now and still count as inside the run
ISO_RE = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?")
CLOCK_RE = re.compile(r"\b\d{2}:\d{2}:\d{2}\b")
DUR_RE = re.compile(r"(?<![\w.<-])(?:\d+(?:\.\d+)?[dhms])+(?![\w>])")
PID_RE = re.compile(r"(?i)(\bpid\b[\"']?\s*[:= ]\s*)\d+")

# keys known to hold epoch seconds (job record times)
EPOCH_KEYS = {"submitted", "started", "ended", "t_submit", "t_start", "t_end", "stalled", "heartbeat", "last_seen",
              "updated", "mtime", "created", "start_time", "end_time"}
JSON_VOLATILE = EPOCH_KEYS | {
    "pid", "pgid", "ppid", "ts", "time", "elapsed", "dur", "duration", "cpu", "cores", "mem", "peak", "rss",
    "age", "host", "boot", "written_bytes", "read_bytes",
}


class Ids:
    """Maps real job IDs to <IDn> placeholders by order of first appearance."""

    def __init__(self):
        self.map = {}

    def sub(self, text):
        def one(m):
            return self.map.setdefault(m.group(0), "<ID%d>" % (len(self.map) + 1))
        return ID_RE.sub(one, text)


def _nines(m):
    return re.sub(r"\d", "9", m.group(0))


def _dur_shape(m):
    """`1m05s` -> `9m99s`: leading number -> one 9; a zero-padded minute/second part keeps its digits; a fraction too."""
    out, prev = "", None
    for num, unit in re.findall(r"(\d+(?:\.\d+)?)([dhms])", m.group(0)):
        whole, dot, frac = num.partition(".")
        if (prev, unit) in (("m", "s"), ("h", "m")):
            out += "9" * len(whole)
        else:
            out += "9"
        out += dot + "9" * len(frac) + unit
        prev = unit
    return out


def _paths(text, paths):
    # longest first so <STATE> inside <TMP> wins
    for real, label in sorted(paths, key=lambda p: -len(p[0])):
        text = text.replace(real, label)
    return text


def plain(s, ids, paths):
    """Rules 1, 2, 6 only: for argv words and `--help` text, which hold no times, durations or pids."""
    return ids.sub(_paths(s, paths))


def text(s, ids, paths):
    s = _paths(s, paths)
    s = ids.sub(s)
    s = ISO_RE.sub(_nines, s)
    s = CLOCK_RE.sub(_nines, s)
    s = DUR_RE.sub(_dur_shape, s)
    return PID_RE.sub(lambda m: m.group(1) + "<PID>", s)


def _jtype(v):
    return "int" if isinstance(v, int) else "float" if isinstance(v, float) else "str" if isinstance(v, str) else None


def _epoch_token(key, v):
    if not isinstance(v, (int, float)) or isinstance(v, bool):
        raise ValueError("epoch key %r holds a non-number: %r" % (key, v))
    if START is None:
        raise ValueError("normalise.START (capture start) is not set")
    if 1e9 <= v < 1e11:
        unit, sec = "s", v
    elif 1e12 <= v < 1e14:
        unit, sec = "ms", v / 1000
    else:
        raise ValueError("epoch key %r holds %r: neither seconds nor milliseconds" % (key, v))
    outside = "" if START - RUN_SLACK_S <= sec <= time.time() + RUN_SLACK_S else "!outside-run"
    return "<epoch-%s:%s:%+dd%s>" % (unit, _jtype(v), int(sec // 86400) - int(START // 86400), outside)


def check_epoch_order(rec):
    """submitted <= started <= ended, for the numeric ones present in one record."""
    prev = None
    for k in ("submitted", "started", "ended"):
        v = rec.get(k)
        if isinstance(v, (int, float)) and not isinstance(v, bool):
            if prev is not None and v < prev[1]:
                raise ValueError("%s (%r) is before %s (%r)" % (k, v, prev[0], prev[1]))
            prev = (k, v)


def _mask_json(o):
    if isinstance(o, dict):
        check_epoch_order(o)
        out = {}
        for k, v in o.items():
            if k in JSON_VOLATILE and v is not None and not isinstance(v, (dict, list, bool)):
                if k in EPOCH_KEYS:
                    out[k] = _epoch_token(k, v)
                elif _jtype(v):
                    out[k] = "<v:%s>" % _jtype(v)
                else:
                    raise ValueError("volatile key %r holds a value of no known JSON type: %r" % (k, v))
            else:
                out[k] = _mask_json(v)
        return out
    if isinstance(o, list):
        return [_mask_json(v) for v in o]
    return o


def json_text(s, ids, paths):
    """Mask volatile keys, then rules 1-5 on the re-serialised JSON."""
    try:
        o = json.loads(s)
    except ValueError as e:
        raise ValueError("stdout declared JSON but is not: %s" % e)
    return text(json.dumps(_mask_json(o), indent=1, sort_keys=True) + "\n", ids, paths)


def _cols(header, widths):
    """{name: (start, end)} of right-aligned columns, from the end of each name in the header."""
    r = {}
    for name, w in widths.items():
        i = header.find(name)
        if i < 0:
            raise ValueError("column %s not in header %r" % (name, header))
        r[name] = (i + len(name) - w, i + len(name))
    return r


SIZE_RE = re.compile(r"\d+(?:\.\d)?[BKMGT]")
DUR_FORMS = ((re.compile(r"\d+s"), "9s"), (re.compile(r"\d+m\d\ds"), "9m99s"), (re.compile(r"\d+h\d\dm"), "9h99m"))


class _UnknownForm(ValueError):
    pass


def _cell_token(name, cell, live):
    """Digit-shape token of one table cell. A "-" stays "-" except on live rows (a sample may not exist yet)."""
    if name == "TIME":
        if cell == "-":
            return "-"
        for rx, tok in DUR_FORMS:
            if rx.fullmatch(cell):
                return tok
        raise _UnknownForm("TIME cell %r has no known duration form" % cell)
    if name == "MEM":
        tok, ok = "9U", SIZE_RE.fullmatch(cell)
    elif name == "WRITTEN":
        tok, ok = "9U tree", re.fullmatch(SIZE_RE.pattern + " (?:tree|cgrp)", cell)
    elif name in ("CORES", "UNMANAGED"):
        tok, ok = "9.9", re.fullmatch(r"\d+\.\d", cell)
    else:
        raise ValueError("no mask for column %s" % name)
    if cell == "-" and not live:
        return "-"
    if cell == "-" or ok:
        return tok
    raise _UnknownForm("%s cell %r has no known form" % (name, cell))


def _mask_cells(line, cols, live, shift=0):
    for name, (a, b) in cols.items():
        a, b = a + shift, b + shift
        if len(line) < b:
            raise ValueError("row shorter than its header (%s): %r" % (name, line))
        if a > 0 and line[a - 1] != " ":
            continue   # the cell runs into the column to its left: keep it as it is, so the difference reaches the comparison
        raw = line[a:b]
        if raw != raw.rstrip():
            continue   # not right-aligned: keep the cell as it is, so the difference reaches the comparison
        try:
            tok = _cell_token(name, raw.strip(), live)
        except _UnknownForm:
            continue   # a cell of no known form: keep it as it is, so the difference reaches the comparison
        line = line[:a] + tok.rjust(b - a) + line[b:]
    return line


JOB_COLS = {"TIME": 7, "CORES": 5, "MEM": 6}
# `top` alone: the bytes each job wrote and their source
TOP_COLS = {**JOB_COLS, "WRITTEN": 10}
PROJ_COLS = {"CORES": 6, "MEM": 7, "UNMANAGED": 9}
STATE_W = 8   # width of the STATE column (`{state:<8}`); a longer word pushes the cells to its right


def _pad_ids(line, ids):
    return ID_RE.sub(lambda m: ids.sub(m.group(0)).ljust(len(m.group(0))), line)


def _table_lines(lines, ids):
    """Job-table block: header starts with 'ID ', rows follow until a blank line."""
    out, cols, hdr = [], None, None
    for line in lines:
        if line.startswith("ID ") and "PROJECT" in line and "STATE" in line:
            hdr, cols = line, _cols(line, TOP_COLS if "WRITTEN" in line else JOB_COLS)
            out.append(line)
        elif cols is not None and line.strip():
            si = hdr.find("STATE")
            word = line[si:].split()[0]
            live = word in ("running", "paused", "starting", "queued", "waiting")
            out.append(_pad_ids(_mask_cells(line, cols, live, max(0, len(word) - STATE_W)), ids))
        else:
            cols = None
            out.append(line)
    return out


# why the GPU is throttled, the CPU line's optional end: present only while it is. A closed list (job.py `_THROTTLE`).
_WHY = "(?:hardware thermal|software thermal|hardware slowdown|power brake|power cap)"
THROTTLE_RE = re.compile(r" throttled: %s(?:, %s)*$" % (_WHY, _WHY))


def _top_line1(line):
    line = THROTTLE_RE.sub("", line)
    line = SIZE_RE.sub("\x01", line)
    line = re.sub(r"\d+\.\d+", "\x02", line)
    line = re.sub(r"\d+", "9", line)
    return line.replace("\x01", "9U").replace("\x02", "9.9")


def reduce_top(s, ids, projects):
    """`top`: see the module docstring. `projects` = names of the projects in the scratch state."""
    lines = s.split("\n")
    out, i = [], 0
    pcols = None
    while i < len(lines):
        line = lines[i]
        if line.startswith("CPU "):
            out.append(_top_line1(line))
        elif line.startswith("PROJECT "):
            pcols = _cols(line, PROJ_COLS)
            out.append(line)
        elif line.startswith("ID ") and "PROJECT" in line and "STATE" in line:
            pcols = None
            rest = []
            while i < len(lines) and lines[i].strip():
                rest.append(lines[i])
                i += 1
            out.extend(_table_lines(rest, ids))
            continue
        elif line.startswith("unmanaged heavy processes"):
            pass
        elif not line.strip():
            out.append("")
        elif pcols is not None:
            name = line.split()[0]
            counts = line[:pcols["CORES"][0]].split()[-3:]
            if counts == ["0", "0", "0"]:
                pass   # built only from processes outside `job` (job.py: the `unmanaged` loop); machine-wide
            elif name in projects:
                out.append(_mask_cells(line, pcols, live=True))
            else:
                raise ValueError("top: a project row that is not in the scratch state: %r" % line)
        else:
            raise ValueError("top: unknown line %r" % line)
        i += 1
    return "\n".join(out).rstrip("\n") + "\n"


def ls_table(s, ids):
    """Apply before `text`. See the module docstring."""
    out = [l for l in s.split("\n") if not l.startswith("unmanaged heavy processes")]
    return "\n".join(_table_lines(out, ids)).rstrip("\n") + "\n"   # the dropped line leaves a varying trailing blank line
