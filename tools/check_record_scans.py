#!/usr/bin/env python3
"""No code under src/web reads every job record for itself: it reads them through App::records (the server's one kept cache).

A thread that parses thousands of records keeps tens of MB of free heap pinned in its malloc arena, so a dashboard whose request
threads each do so grows towards 1 GB. A cache of one's own (JobCache, SharedJobs, a Sampler given one) parses them all again, and
`live_jobs` reads them all. The same holds for a job's runner (src/run), one process per job for as long as the job: it reads
through `run::jobscan::runner_jobs`. Usage: check_record_scans.py SRC_DIR. Test modules are not looked at. A hit is allowed only with a comment
`// record-scan: <reason>` on its line: the accessor itself and a user's tap on a card.
Seen only in the files named: a call into other code that scans is not followed.
"""
import pathlib
import re
import sys

SCANS = re.compile(r"\ball_jobs\b|\.jobs\(\)|\bfacts::(?:read|records)\b|\b(?:JobCache|PickCache|SharedJobs)::(?:new|default)\b|\blive_jobs\s*\(|\bSampler::new\b")
TEST_CFG = re.compile(r"#\[cfg\((?:all\()?test\b")
ALLOWED = re.compile(r"//\s*record-scan:\s*\S")


def main(argv):
    if len(argv) != 2:
        print("usage: check_record_scans.py SRC_DIR", file=sys.stderr)
        return 2
    files = sorted(pathlib.Path(argv[1]).rglob("*.rs"))
    if not files:
        print(f"no .rs file under {argv[1]}", file=sys.stderr)
        return 2
    hits = []
    for f in files:
        lines = f.read_text(encoding="utf-8").splitlines()
        for n, line in enumerate(lines, 1):
            if TEST_CFG.match(line) and n < len(lines) and lines[n].startswith("mod "):
                break
            if not line.lstrip().startswith("//") and SCANS.search(line) and not ALLOWED.search(line):
                hits.append(f"{f}:{n}: {line.strip()}")
    for h in hits:
        print(h)
    if hits:
        print(f"{len(hits)} line(s) read every job record outside the shared cache: use App::records() (src/web) or run::jobscan::runner_jobs (src/run)", file=sys.stderr)
    return 1 if hits else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
