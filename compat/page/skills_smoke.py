#!/usr/bin/env python3
"""The Skills panel at the bottom of the Machine tab, on a made-up Claude home: both groups, the count sentence, the preload label, no
sideways scroll and no text under 11 px at 390 and 1280 px, scroll position kept and nothing redrawn across the status polls. Also on
the Machine tab: the line that says how old another tool's history file is (`analytics_history`), here last written 62 h ago.

    skills_smoke.py --job JOB [--shots DIR]
"""
import argparse, datetime, json, os, subprocess, sys, tempfile, time
from pathlib import Path
from playwright.sync_api import sync_playwright


def put(path: Path, text: str) -> None:
    """Write a file, with its folders."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def made_up_home(home: Path) -> None:
    """A Claude folder of 22 skills, an agent type that preloads one, and a transcript with two loads of another."""
    names = ["a-rather-long-made-up-skill-name", "quiet-helper"] + [f"idle-{i:02d}" for i in range(20)]
    for i, name in enumerate(names):
        put(home / "skills" / name / "SKILL.md", f"---\nname: {name}\ndescription: Made-up skill number {i}.\n---\n" + "text " * (50 + 200 * i))
    put(home / "agents/painter.md", "---\nname: painter\nskills:\n  - quiet-helper\n---\nPaints.\n")
    now = datetime.datetime.now(datetime.timezone.utc).isoformat()
    calls = [("t1", "Skill", {"skill": names[0]}), ("t2", "Skill", {"skill": names[0]}), ("t3", "Agent", {"subagent_type": "painter"})]
    put(home / "projects/p/one.jsonl", "".join(json.dumps({"type": "assistant", "timestamp": now, "message": {"content": [
        {"type": "tool_use", "id": i, "name": n, "input": inp}]}}) + "\n" for i, n, inp in calls))


JS = """() => { const s = document.getElementById('sec-skills');
  const texts = [...s.querySelectorAll('*')].filter(e => e.checkVisibility() && [...e.childNodes].some(n => n.nodeType === 3 && n.textContent.trim()));
  return {w: document.documentElement.scrollWidth, minPx: Math.min(...texts.map(e => parseFloat(getComputedStyle(e).fontSize))),
          head: s.querySelector('.pl-h').textContent, groups: [...s.querySelectorAll('.sk-g')].map(e => e.textContent),
          names: [...s.querySelectorAll('.sk-row:not(.sk-head) .sk-name')].map(e => e.textContent),
          loads: s.querySelector('.sk-row:not(.sk-head) .lo').textContent, chips: [...s.querySelectorAll('.sk-ag')].map(e => e.textContent),
          axisGap: (([a, b]) => b.getBoundingClientRect().left - a.getBoundingClientRect().right)(s.querySelectorAll('.sk-axis span')),
          last: [...document.querySelectorAll('section[data-tab="storage"]')].pop().id} }"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots")
    a = ap.parse_args()
    bad = []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    with tempfile.TemporaryDirectory() as t:
        t = Path(t)
        (t / "home").mkdir()
        (t / "code").mkdir()
        made_up_home(t / "claude")
        put(t / "state/analytics/history.jsonl", "{}\n")
        os.utime(t / "state/analytics/history.jsonl", (time.time() - 62 * 3600,) * 2)
        (t / "config.toml").write_text(f'state_dir = "{t}/state"\nproject_roots = ["{t}/code"]\nclaude_homes = ["{t}/claude"]\n')
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JOB_", "JOBS_", "CLAUDE"))}
        env.update(JOBS_STATE=str(t / "state"), JOB_CONFIG=str(t / "config.toml"), HOME=str(t / "home"), JOB_DU_ROOT=str(t))
        srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        try:
            base = "http://127.0.0.1:" + srv.stdout.readline().strip().rsplit(":", 1)[1]
            errors = []
            with sync_playwright() as pw:
                br = pw.chromium.launch()
                for width in (375, 390, 1280):
                    pg = br.new_context(viewport={"width": width, "height": 800}, device_scale_factor=2 if width < 400 else 1).new_page()
                    pg.on("pageerror", lambda e: errors.append(str(e)))
                    pg.goto(base + "/#storage", wait_until="load")
                    pg.wait_for_selector("#sec-skills .sk-g", timeout=20000)
                    pg.wait_for_selector("#analytics-age", timeout=20000)
                    said = pg.inner_text("#analytics-age")
                    want(said == "Analytics history last written 2 d 14 h ago", f"{width} px: the old history file's age: {said!r}")
                    m = pg.evaluate(JS)
                    want(m["head"].startswith("21 of 22 skills had no load"), f"{width} px: count sentence: {m['head']!r}")
                    want(m["groups"] == ["Loaded, by full size × loads", "No load, by full size"], f"{width} px: both groups: {m['groups']}")
                    want(m["names"][:2] == ["a-rather-long-made-up-skill-name", "idle-19"] and len(m["names"]) == 22, f"{width} px: loaded first, then by size: {m['names'][:3]}")
                    want(m["loads"] == "2", f"{width} px: two loads of the first: {m['loads']}")
                    want(m["chips"] == ["painter preloads: 1 start"], f"{width} px: preload label: {m['chips']}")
                    want(m["last"] == "sec-skills", f"{width} px: below the other Machine panels: {m['last']}")
                    want(m["w"] <= width, f"{width} px: no sideways scroll ({m['w']})")
                    want(m["axisGap"] >= 4, f"{width} px: the two ends of the token scale stand apart: {m['axisGap']:.1f} px")
                    want(m["minPx"] >= 11, f"{width} px: smallest text {m['minPx']} px")
                    pg.evaluate("""() => { window.scrollTo(0, 300); window.__draws = 0;
                        new MutationObserver(() => window.__draws++).observe(document.getElementById('sk-body'), {childList: true, subtree: true}); }""")
                    y = pg.evaluate("window.scrollY")
                    pg.wait_for_timeout(3500)   # several status polls
                    after = pg.evaluate("() => [window.scrollY, window.__draws]")
                    want(y > 0 and after == [y, 0], f"{width} px: scroll kept at {y} and no redraw across polls: {after}")
                    if a.shots:
                        pg.evaluate("window.scrollTo(0, 0)")
                        pg.locator("#disks").screenshot(path=str(Path(a.shots) / f"analytics_age_{width}.png"))
                        pg.locator("#sec-skills").screenshot(path=str(Path(a.shots) / f"skills_{width}.png"))
                br.close()
            want(not errors, f"no page errors: {errors}")
        finally:
            srv.terminate()
            srv.wait()
    print("skills_smoke: " + ("passed" if not bad else f"{len(bad)} failed"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
