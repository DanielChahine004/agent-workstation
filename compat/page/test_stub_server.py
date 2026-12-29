#!/usr/bin/env python3
"""The page tests' stand-in server (stub_server.py) refuses to start when a golden it serves is missing or unusable, and serves
the recorded answers when all are there. Each case runs a copy of the stand-in beside a copy of the goldens.

    python3 -B compat/page/test_stub_server.py
"""
import json, shutil, subprocess, sys, tempfile, unittest, urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
GOLD = HERE.parent / "http" / "golden"


class StandIn(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="test_stub_server_"))
        self.addCleanup(shutil.rmtree, self.tmp)
        (self.tmp / "page").mkdir()
        shutil.copy(HERE / "stub_server.py", self.tmp / "page")
        self.gold = self.tmp / "http" / "golden"
        shutil.copytree(GOLD, self.gold)

    def start(self):
        """The stand-in started on the copy: (process, its first output line, "" when it ended without serving)."""
        p = subprocess.Popen([sys.executable, "-B", str(self.tmp / "page" / "stub_server.py"), str(self.tmp)],
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

        def stop():
            p.kill()
            p.communicate()
        self.addCleanup(stop)
        return p, p.stdout.readline()

    def refused(self, *names):
        p, line = self.start()
        self.assertEqual(line, "", "the stand-in serves although a golden is unusable")
        _, err = p.communicate(timeout=20)
        self.assertNotEqual(p.returncode, 0)
        for n in names:
            self.assertIn(n, err)

    def test_every_missing_golden_is_named(self):
        (self.gold / "023_apps.json").unlink()
        (self.gold / "025_repos.json").unlink()
        self.refused("023_apps.json", "025_repos.json")

    def test_unparsable_golden_is_named(self):
        (self.gold / "023_apps.json").write_text("{not json")
        self.refused("023_apps.json")

    def test_golden_without_an_answer_is_named(self):
        f = self.gold / "023_apps.json"
        d = json.loads(f.read_text())
        del d["body_json"]
        f.write_text(json.dumps(d))
        self.refused("023_apps.json")

    def test_all_present_serves_the_recorded_apps(self):
        p, line = self.start()
        self.assertTrue(line.startswith("serving on http://127.0.0.1:"), line)
        with urllib.request.urlopen(line.split()[-1] + "/api/apps", timeout=20) as r:
            body = json.load(r)
        self.assertEqual(body, json.loads((GOLD / "023_apps.json").read_text())["body_json"])


if __name__ == "__main__":
    unittest.main()
