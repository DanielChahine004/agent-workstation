#!/usr/bin/env python3
"""No code under src/web reads every job record for itself: it reads them through App::records (the server's one kept cache).

A thread that parses thousands of records keeps tens of MB of free heap pinned in its malloc arena, so a dashboard whose request
threads each do so grows towards 1 GB. Usage: check_record_scans.py SRC_WEB_DIR. No allow-list: a hit is fixed, not excused.
Seen only in the files named: a call into other code that scans is not followed.
"""
import pathlib
import re
import sys

SCANS = re.compile(r"\ball_jobs\b|\.jobs\(\)|\bfacts::(?:read|records)\b|\b(?:JobCache|PickCache)::new\b")


def main(argv):
    if len(argv) != 2:
        print("usage: check_record_scans.py SRC_WEB_DIR", file=sys.stderr)
        return 2
    files = sorted(pathlib.Path(argv[1]).rglob("*.rs"))
    if not files:
        print(f"no .rs file under {argv[1]}", file=sys.stderr)
        return 2
    hits = []
    for f in files:
        for n, line in enumerate(f.read_text(encoding="utf-8").splitlines(), 1):
            if not line.lstrip().startswith("//") and SCANS.search(line):
                hits.append(f"{f}:{n}: {line.strip()}")
    for h in hits:
        print(h)
    if hits:
        print(f"{len(hits)} line(s) read every job record outside the shared cache: use App::records()", file=sys.stderr)
    return 1 if hits else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
