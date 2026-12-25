#!/usr/bin/env python3
"""capture_http.py refuses, by name, a source checkout under the home folder, which the capture hides from the server.
Run: python3 compat/http/test_capture_http.py"""
import os
import subprocess
import sys
import tempfile
from pathlib import Path

script = Path(__file__).resolve().parent / "capture_http.py"
with tempfile.TemporaryDirectory() as d:
    home = Path(d).resolve() / "home"
    src = home / "made-up-src"
    src.mkdir(parents=True)
    out = Path(d) / "out"
    r = subprocess.run([sys.executable, "-B", str(script), "--src", str(src), "--out", str(out)], env={**os.environ, "HOME": str(home)}, capture_output=True, text=True, timeout=60)
    assert r.returncode != 0, r.stdout
    want = f"capture_http: --src {src} is under the home folder, which the capture hides; copy it elsewhere"
    assert r.stderr.strip() == want, r.stderr
    assert not out.exists(), "refused before anything is made"
print("ok")
