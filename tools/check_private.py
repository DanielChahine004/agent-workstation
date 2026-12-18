#!/usr/bin/env python3
"""Fail when a tracked file holds a private term.

Terms: one regex per line in the file named by $JOB_PRIVATE_TERMS (blank lines and lines starting with # are skipped); the file lives outside
the repo. Scans the files `git ls-files` lists, except `plan/` (the private plan folder, not part of the public tree) and `tests/fixtures/ci/`
(public CI logs). Exit 0 clean, 1 hits (one `file:line:term` per hit), 2 bad usage or an unreadable terms file. With the variable unset it
says so and exits 0.
Usage: check_private.py [REPO_DIR]  (default: the current folder)"""
import os
import re
import subprocess
import sys

SKIP = ("plan/", "tests/fixtures/ci/")


def main(argv):
    if len(argv) > 2:
        print(__doc__, file=sys.stderr)
        return 2
    path = os.environ.get("JOB_PRIVATE_TERMS")
    if not path:
        print("skipped: JOB_PRIVATE_TERMS not set")
        return 0
    try:
        lines = open(path, encoding="utf-8").read().splitlines()
    except OSError as e:
        print(f"check_private: cannot read the terms file {path}: {e}", file=sys.stderr)
        return 2
    terms = []
    for l in lines:
        if l.strip() and not l.startswith("#"):
            try:
                terms.append((l, re.compile(l)))
            except re.error as e:
                print(f"check_private: bad regex {l!r} in {path}: {e}", file=sys.stderr)
                return 2
    repo = argv[1] if len(argv) == 2 else "."
    files = subprocess.run(["git", "-C", repo, "ls-files", "-z"], check=True, capture_output=True).stdout.decode().split("\0")
    hits = []
    for f in filter(None, files):
        if f.startswith(SKIP):
            continue
        try:
            text = open(os.path.join(repo, f), encoding="utf-8").read()
        except UnicodeDecodeError:
            continue  # a binary file (picture, font, archive) holds no text term
        for n, line in enumerate(text.splitlines(), 1):
            for src, rx in terms:
                if rx.search(line):
                    hits.append(f"{f}:{n}:{src}")
    print("\n".join(hits) if hits else f"clean: {len(terms)} terms, no hit")
    return 1 if hits else 0


sys.exit(main(sys.argv))
