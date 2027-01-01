#!/usr/bin/env python3
"""Page smoke of the decision-tree view: the project page's "Decision tree" button, the tree drawn from plan/tree.jsonl, zoom changing
the level of detail, a tap opening the node sheet, pan and zoom surviving the page's 1 s redraw, and a bad file showing its line;
the Objective panel's "Working notes" link, a project with no tree opening its notes, and the project page without Progress and Results.

    tree_smoke.py --job PATH_TO_JOB_BINARY [--shot-out FILE] [--shot-in FILE]

Builds the fixture state of compat/http/make_fixture_state.py in a scratch folder and adds to it: alpha/plan/{page.json,tree.jsonl}
(a made-up tree of 21 steps, all three states), a project gamma with a tree file whose line 3 is bad
(before the rest, its file is rewritten to show that a bad line never leaves the view blank), delta with notes and no tree,
and epsilon with notes and a page file but no tree. Starts `job serve --port 0`
(never port 8765). Phone size (390 px). Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
# id, parent, state, short (<= 28), title (<= 32), result (<= 32)
STEPS = [
    ("r", None, "kept", "Can samples predict error?", "Widget model: samples to error", "error table"),
    ("a", "r", "dead", "Does a smarter fit help?", "A smarter fit", "no gain"),
    ("b", "r", "kept", "Does table noise matter?", "Table noise", "matters only at the edge"),
    ("c", "r", "kept", "Why is the edge too deep?", "Edge too deep on method X", "cause: the fit"),
    ("c2", "c", "kept", "Is calibration the cause?", "Three-point calibration", "is the cause"),
    ("c3", "c2", "dead", "Does a refit fix it?", "Light-part refit", "misses the limit"),
    ("c4", "c3", "dead", "Do 20 repeats fix it?", "20 repeats", "still above the limit"),
    ("c5", "c3", "kept", "Does a correction pass?", "+ extended correction", "sealed test passed"),
    ("c7", "c2", "kept", "How far does the edge move?", "Edge shift", "0.19 to 0.08 mm"),
    ("c8", "c7", "kept", "Do early/late tables help?", "Early and late tables", "error down"),
    ("d", "r", "kept", "Is version 2 better?", "Version 2 check", "+27 to +69 %"),
    ("e", "r", "dead", "Does the old recipe port?", "Port the old recipe to 3D", "error up"),
    ("e1", "e", "kept", "Is the table the cause?", "Why: the table", "found"),
    ("e2", "e", "dead", "Does an escape fix help?", "Sideways-escape fix", "still worse"),
    ("f", "r", "kept", "Can 3D fit the lateral?", "3D: own lateral model", "target 2.5 to 3.2 %"),
    ("f1", "f", "kept", "Does it hold in a head?", "Head phantom", "2.07 % against 2.99 %"),
    ("f2", "f", "kept", "Can it see delivery error?", "Delivery error test", "0.3 against 2.3 mm"),
    ("f3", "f", "dead", "Does per-list tissue work?", "Per-list tissue calibration", "fails the rule"),
    ("f4", "f", "dead", "Do textbook beams work?", "Textbook beam numbers", "count worse"),
    ("f5", "f", "open", "Is there count bias?", "Count bias per tissue?", "3 runs on the cluster"),
    ("f6", "f5", "open", "Did the cluster run end?", "Cluster run", "queued"),
    ("f7", "f", "planned", "Will one image do?", "One static image", None),
    ("f8", "f", "kept", "Can we build a blind app?", "Blind validation app", "built"),
]


def lines(steps):
    out = []
    for i, (id, parent, state, short, title, result) in enumerate(steps):
        o = {"id": id, "parent": parent, "state": state, "short": short, "title": title}
        if result is not None:
            o["result"] = result
        if id == "f7":
            o.update(question="Does one static image do as well as the time frames?", plan="Rerun the made-up fields with one summed image.", decides="Whether the method needs time frames.")
        if id == "f1":
            o["ok"] = {"at": "2026-12-01T00:00:00Z"}   # approved while planned, then run and kept: the approval stays as history
        if id == "c7":   # an answered question that was cleared (`--clear-wait`): the reply stays and no "wait" does
            o["reply"] = {"text": "Go on", "at": "2026-12-01T00:00:00Z", "to": "Shall the made-up edge run?"}
        if id == "f8":
            o.update(wait="Say whether to send the made-up app to the made-up collaborator.", options=["Yes, send it", "Not now"])
        if id == "f2":
            o.update(question="Does the fit find a 2 mm shift of the made-up beam better than the plan alone?", note="notes/delivery.md#Result", tried="Shift the made-up beam by 2 mm and refit.", found="The fit finds the shift to 0.3 mm against 2.3 mm for the plan alone; kept.",
                     figs=[{"path": "plan/widget.png", "caption": "First made-up picture."}, {"path": "plan/widget.png", "caption": "Second made-up picture."}], runs=["2026-01-01-000000-abcd"], date="2026-12-01",
                     was=[{"result": "1.1 against 2.3 mm", "found": "The first made-up fit found the shift to 1.1 mm.", "until": "2026-11-02"},
                          {"result": "0.6 against 2.3 mm", "found": "Averylongunbrokenmadeupwordthatmustwrapinsteadofscrollingsidewaysonaphonescreen, then more.", "until": "2026-11-20"}])
        if id == "f5":
            o["revises"] = ["f2"]
        out.append(json.dumps(o))
    return "\n".join(out) + "\n"


# What the tree view shows: the drawn steps, the refusal, and whether the refusal lies inside the window and on top.
SEEN = """() => { const e = document.getElementById('tr-err'), s = document.getElementById('tr-svg'), r = e.getBoundingClientRect();
  const top = e.hidden ? null : document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
  return {nodes: s.querySelectorAll('.trn').length, err: e.hidden ? '' : e.innerText.replace(/\\n/g, ' '), canvas: getComputedStyle(s).display !== 'none',
    in_view: !e.hidden && r.width > 0 && r.height > 0 && r.left >= 0 && r.top >= 0 && r.right <= innerWidth && r.bottom <= innerHeight && e.contains(top)}; }"""


def fault_cases(br, base, tree_file, errors):
    """The tree view is never blank: gamma's file is rewritten for each case and the view opened anew, at two phone sizes. Returns each
    case as seen and the names of those that failed."""
    good = lines(STEPS).splitlines()
    at = next(i for i, l in enumerate(good) if json.loads(l)["id"] == "c3")   # a step with steps under it
    long = json.loads(good[at])
    long["title"] = "x" * 33
    one_bad = good[:at] + [json.dumps(long)] + good[at + 1:]
    refused = "The tree file is not valid. plan/tree.jsonl line "
    cases = {
        "cleared_question": ("\n".join(good) + "\n", lambda s: s["nodes"] == len(STEPS) and s["err"] == "" and s["canvas"]),
        "one_bad_line": ("\n".join(one_bad) + "\n", lambda s: s["nodes"] == len(STEPS) - 1 and s["canvas"] and s["in_view"]
                         and s["err"] == refused + f'{at + 1}: "title" is 33 characters; at most 32 (step "c3")'),
        "nothing_drawable": ("not json\n", lambda s: s["nodes"] == 0 and not s["canvas"] and s["in_view"] and s["err"] == refused + "1: not valid JSON"),
    }
    seen, failed = {}, []
    for size in ((390, 844), (450, 1000)):
        ctx = br.new_context(viewport={"width": size[0], "height": size[1]}, has_touch=True, color_scheme="dark")
        pg = ctx.new_page()
        pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
        for name, (text, right) in cases.items():
            tree_file.write_text(text)
            pg.goto("about:blank")
            pg.goto(base + "/#tree-gamma", wait_until="load")
            pg.wait_for_selector("#tr-svg .trn, #tr-err:not([hidden])", state="attached", timeout=10000)
            key = f"{name}_{size[0]}"
            seen[key] = pg.evaluate(SEEN)
            if not right(seen[key]):
                failed.append(key)
        ctx.close()
    return seen, failed


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shot-out", help="save the zoomed-out 390 px screenshot here")
    ap.add_argument("--shot-in", help="save the zoomed-in 390 px screenshot here")
    ap.add_argument("--shot-was", help="save the 390 px screenshot of a revised step with its old answers opened here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="tree_smoke_"))
    fx = tmp / "fx"
    subprocess.run([sys.executable, str(HERE.parent / "http" / "make_fixture_state.py"), str(fx)], check=True, stdout=subprocess.DEVNULL)
    alpha, gamma = fx / "home/Code/alpha", fx / "home/Code/gamma"
    (alpha / "plan/page.json").write_text("{}\n")
    (alpha / "plan/tree.jsonl").write_text(lines(STEPS))
    # two ended jobs of step f2: its sheet counts them from the records, its card does not
    for jid, state in (("0101-090000-bbb1", "done"), ("0101-090000-bbb2", "failed")):
        rec = {"id": jid, "name": jid, "state": state, "step": "f2", "project": "alpha", "cwd": str(alpha), "submitted": time.time() - 7500, "ended": time.time() - 7400}
        (fx / "state/jobs" / f"{jid}.json").write_text(json.dumps(rec))
    (alpha / "CLAUDE.md").write_text("# Alpha\n\n## Objective\nObjective: Build the made-up widget.\nConstraints: Made-up limits.\nMeasures: Made-up error below 5.\nDone: Made-up sign-off.\nNon-goals: Made-up extras.\n")
    for name, page in (("delta", None), ("epsilon", {"roadmap": [{"id": "a", "title": "Made-up milestone", "status": "now"}], "results": []})):
        (fx / "home/Code" / name / "plan").mkdir(parents=True)
        (fx / "home/Code" / name / "correspondence.md").write_text(f"# {name.title()} project\n\n## {name.title()} session\nNow: the made-up {name} notes are here.\n")
        if page:
            (fx / "home/Code" / name / "plan/page.json").write_text(json.dumps(page))
    (alpha / "notes").mkdir()
    (alpha / "notes/delivery.md").write_text("# Setup\nmade-up setup text\n\n# Result\nmade-up delivery note\n\n## Detail\nmade-up detail\n\n# Later\nmade-up later text\n")
    for d in ("plan",):
        (gamma / d).mkdir(parents=True)
    (gamma / "correspondence.md").write_text("# Gamma project\n\n## Gamma session\nNow: a made-up project with a bad tree file.\n")
    good = lines(STEPS[:2]).splitlines()
    (gamma / "plan/tree.jsonl").write_text("\n".join(good[:2] + ['{"id": "x", "parent": "nowhere", "state": "kept", "short": "x", "title": "x", "result": "x"}']) + "\n")
    rec_p = fx / "state/jobs/0101-100500-aaa6.json"   # its folder as this server sees it (the fixture records the bind-mounted path)
    rec = json.loads(rec_p.read_text()); rec["cwd"] = str(alpha); rec_p.write_text(json.dumps(rec, indent=1))
    # a waiting job whose log has curves (two passes) and a picture: the opened card draws them
    with open(fx / "state/logs/0101-100500-aaa6.log", "a") as f:
        f.write("PROGRESS 0/2 outer pass\nPROGRESS 5/300 nll 510.5 rO 1 flat 3\nPROGRESS 10/300 nll 509.1 rO 1.4 flat 3\nPROGRESS 15/300 nll 508.9 rO 2.2 flat 3\n"
                "PROGRESS 1/2 outer pass\nPROGRESS 5/300 nll 482.7 rO 1 flat 3\nPROGRESS 10/300 nll=482.0 rO=1.3 flat=3\nVIEW plan/widget.png\n")
    env = dict(os.environ, HOME=str(fx / "home"), JOBS_STATE=str(fx / "state"), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"), JOB_BACKEND="posix")
    env.update(json.loads((fx / "env.json").read_text()))
    srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    errors, rep = [], {}
    try:
        port = int(srv.stdout.readline().strip().rsplit(":", 1)[1])
        assert port != 8765
        base = f"http://127.0.0.1:{port}"
        with sync_playwright() as p:
            br = p.chromium.launch()
            gamma_text = (gamma / "plan/tree.jsonl").read_text()
            seen, failed = fault_cases(br, base, gamma / "plan/tree.jsonl", errors)
            (gamma / "plan/tree.jsonl").write_text(gamma_text)
            print(json.dumps({"fault_cases": seen, "failed": failed}, indent=1))
            ctx = br.new_context(viewport={"width": 390, "height": 844}, has_touch=True, color_scheme="dark", permissions=["clipboard-read", "clipboard-write"])
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(f"page error: {e}"))
            pg.on("console", lambda m: errors.append(f"console {m.type}: {m.text}") if m.type == "error" and "Failed to load resource" not in m.text else None)

            def open_page(name):
                pg.goto(base + "/#activity", wait_until="load")
                pg.wait_for_selector(".ppgo", state="attached", timeout=10000)
                pg.evaluate("n => { const c = [...document.querySelectorAll('article[data-doc]')].find((x) => x.dataset.doc === n); if (!c) throw new Error('no card ' + n); c.querySelector('.plhead').click(); }", name)
                pg.wait_for_selector(f'article[data-doc="{name}"] .ppgo:not([hidden])', timeout=10000)
                pg.click(f'article[data-doc="{name}"] .ppgo')
                pg.wait_for_selector("#pp-body .ppfoot", timeout=10000)

            # (beside the tree) a "Waiting on you" toggle comes first in its agent's tab, though the file has a finding before it
            pg.goto(base + "/#activity", wait_until="load")
            pg.wait_for_selector('article[data-doc="alpha"] .plhead', timeout=10000)
            pg.click('article[data-doc="alpha"] .plhead')
            pg.wait_for_selector('article[data-doc="alpha"] details.pdtab', state="attached", timeout=10000)
            rep["wait_first"] = pg.eval_on_selector('article[data-doc="alpha"] details.pdtab', "t => { const k = [...t.children].filter((x) => x.tagName !== 'SUMMARY'); return k.length > 1 && k[0].classList.contains('pdwait'); }")
            pg.click('article[data-doc="alpha"] .plhead')
            # (beside the tree) an opened job card draws its log's curves and its VIEW picture
            pg.goto(base + "/", wait_until="load")
            pg.wait_for_timeout(1500)
            pg.evaluate("(() => { const b = document.createElement('button'); b.dataset.sh = 'jobs'; document.body.append(b); b.click(); b.remove(); })()")
            pg.wait_for_selector("#job-0101-100500-aaa6 .jp", state="attached", timeout=10000)
            pg.evaluate("document.querySelector('#job-0101-100500-aaa6 .jp').click()")
            pg.wait_for_function("(() => { const i = document.querySelector('#job-0101-100500-aaa6 .jvin img'); return i && i.complete && i.naturalWidth > 0; })()", timeout=10000)
            rep["viz_curves"] = pg.eval_on_selector_all("#job-0101-100500-aaa6 .jvk", "els => els.map((e) => e.textContent)")
            rep["viz_passes"] = pg.eval_on_selector_all("#job-0101-100500-aaa6 .jvs .jvl", "els => els.length")
            pg.wait_for_timeout(4000)   # a poll redraws the job list: the same picture element stays
            rep["viz_kept"] = pg.evaluate("(() => { const i = document.querySelector('#job-0101-100500-aaa6 .jvin img'); return !!i && i.complete && i.naturalWidth > 0 && document.querySelectorAll('#job-0101-100500-aaa6 .jvs').length === 2; })()")
            # a project with a tree opens on its map, not on its page sheet
            pg.goto(base + "/#activity", wait_until="load")
            pg.wait_for_selector('article[data-doc="alpha"] .plhead', timeout=10000)
            pg.click('article[data-doc="alpha"] .plhead')
            pg.wait_for_selector('article[data-doc="alpha"] .ppgo:not([hidden])', timeout=10000)
            pg.click('article[data-doc="alpha"] .ppgo:not(.pptr)')
            pg.wait_for_selector("#tr-svg .trn", timeout=5000)
            # a #tree-<project> link opens the map straight away
            pg.goto("about:blank"); pg.goto(base + "/#tree-alpha", wait_until="load")
            pg.wait_for_selector("#tr-svg .trn", timeout=10000)
            pg.wait_for_function("document.getElementById('tr-title').textContent === 'Alpha'", timeout=8000)
            rep["deep_link"] = pg.eval_on_selector("#tree", "e => !e.hidden")
            pg.click("#tr-back")
            pg.goto(base + "/#activity", wait_until="load")
            pg.wait_for_selector('article[data-doc="alpha"] .plhead', timeout=10000)
            if pg.eval_on_selector('article[data-doc="alpha"] .ppgo:not(.pptr)', "e => e.hidden"):
                pg.click('article[data-doc="alpha"] .plhead')
                pg.wait_for_selector('article[data-doc="alpha"] .ppgo:not([hidden])', timeout=10000)
            pg.click('article[data-doc="alpha"] .ppgo:not(.pptr)')
            pg.wait_for_selector("#tr-svg .trn", timeout=5000)
            rep["opens_on_map"] = pg.eval_on_selector("#tree", "e => !e.hidden") and not pg.evaluate("!!document.querySelector('#pp-body') && document.querySelector('#pp-body').getClientRects().length > 0")
            rep["head"] = pg.inner_text("#tree .trhead").replace("\n", " | ")
            # the objective link opens the objective in the sheet, a second tap closes it
            pg.click("#tr-obj")
            pg.wait_for_selector("#tr-node:not([hidden])", timeout=3000)
            pg.wait_for_function("!document.getElementById('tr-node').innerText.includes('Loading')", timeout=5000)
            rep["objective"] = " | ".join(x for x in pg.inner_text("#tr-node").split("\n") if x.strip())[:40]
            pg.click("#tr-obj")
            # the waiting step is amber with a halo; a planned step not yet approved needs the user too, and is purple once approved
            rep["halo"] = pg.eval_on_selector_all("#tr-svg [data-n=f8] .trhalo", "els => els.length")
            rep["f7_class"] = pg.eval_on_selector("#tr-svg [data-n=f7]", "e => e.getAttribute('class')")
            vp = pg.evaluate("({w: innerWidth, sw: document.documentElement.scrollWidth})")
            rep["fits_width"] = vp["sw"] <= vp["w"] + 1
            rep["nodes"] = pg.eval_on_selector_all("#tr-svg .trn", "els => els.length")
            rep["states"] = sorted({c for c in pg.eval_on_selector_all("#tr-svg .trn", "els => els.map(e => e.getAttribute('class').split(' ')[1])")})
            rep["edges"] = pg.eval_on_selector_all("#tr-svg .tre", "els => els.length")
            rep["zoomed_out_mode"] = pg.eval_on_selector_all("#tr-svg .trdot", "els => els.length")
            rep["zoomed_out_cards"] = pg.eval_on_selector_all("#tr-svg .trcard", "els => els.length")
            rep["labels"] = pg.eval_on_selector_all("#tr-svg .trsh", "els => els.map(e => e.textContent)")[:3]
            # zoomed out, labels keep a readable screen size and never overlap
            rep["label_px"] = round(pg.evaluate("() => parseFloat(document.querySelector('#tr-svg .trsh').style.fontSize) * document.getElementById('tr-g').getScreenCTM().a"), 1)
            rep["label_overlaps"] = pg.evaluate("""() => { const r = [...document.querySelectorAll('#tr-svg .trsh')].map((e) => e.getBoundingClientRect()); let n = 0;
              for (let i = 0; i < r.length; i++) for (let j = i + 1; j < r.length; j++) if (r[i].left < r[j].right && r[j].left < r[i].right && r[i].top + 2.5 < r[j].bottom - 2.5 && r[j].top + 2.5 < r[i].bottom - 2.5) n++; return n; }""")   # 2.5 px: the line box's room above and below the letters
            # the whole tree is inside the canvas at the start
            rep["fitted"] = pg.evaluate("""() => { const s = document.getElementById('tr-svg').getBoundingClientRect(), g = document.getElementById('tr-g').getBoundingClientRect();
              return g.left >= s.left - 1 && g.right <= s.right + 1 && g.top >= s.top - 1 && g.bottom <= s.bottom + 1; }""")
            if a.shot_out:
                pg.screenshot(path=a.shot_out)
            # zoom in until the cards show: the level of detail changes; text on screen at least 11 px
            for _ in range(8):
                if pg.eval_on_selector_all("#tr-svg .trcard", "els => els.length"):
                    break
                pg.click("#tr-plus")
            rep["zoomed_in_cards"] = pg.eval_on_selector_all("#tr-svg .trcard", "els => els.length")
            rep["evidence_marks"] = pg.eval_on_selector_all("#tr-svg .trev", "els => els.length")
            rep["zoomed_in_dots"] = pg.eval_on_selector_all("#tr-svg .trdot", "els => els.length")
            rep["card_text_px"] = round(pg.evaluate("() => parseFloat(getComputedStyle(document.querySelector('#tr-svg .trre')).fontSize) * document.getElementById('tr-g').getScreenCTM().a"), 1)
            # pan with a drag, then centre the 3D branch: drag so that node f2 is in view
            box = pg.eval_on_selector("#tr-svg", "e => { const r = e.getBoundingClientRect(); return [r.left, r.top, r.width, r.height]; }")
            tx0 = pg.evaluate("document.getElementById('tr-g').getAttribute('transform')")
            pg.mouse.move(box[0] + 100, box[1] + 300); pg.mouse.down(); pg.mouse.move(box[0] + 60, box[1] + 240, steps=6); pg.mouse.up()
            tx1 = pg.evaluate("document.getElementById('tr-g').getAttribute('transform')")
            rep["pan_changed_view"] = tx0 != tx1
            rep["pan_did_not_open_node"] = pg.eval_on_selector("#tr-node", "e => e.hidden")
            # bring f2 into view (fit, then zoom in; drag if needed), then tap it
            f2 = pg.evaluate("() => { const r = document.querySelector('[data-n=f2] .trcard, [data-n=f2] .trhit').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }")
            if not (box[0] < f2[0] < box[0] + box[2] and box[1] < f2[1] < box[1] + box[3]):
                pg.click("#tr-fit"); pg.click("#tr-plus"); pg.click("#tr-plus")
                f2 = pg.evaluate("() => { const r = document.querySelector('[data-n=f2] .trcard, [data-n=f2] .trhit').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }")
            rep["f2_on_screen"] = box[1] < f2[1] < box[1] + box[3]
            if not (rep["f2_on_screen"] and box[0] < f2[0] < box[0] + box[2]):   # drag a point beside f2 to the middle (a drag that starts on a node would open it)
                sx, sy = min(max(f2[0], box[0] + 5), box[0] + box[2] - 5), min(max(f2[1], box[1] + 5), box[1] + box[3] - 5)
                pg.mouse.move(sx, sy); pg.mouse.down(); pg.mouse.move(sx + box[0] + box[2] / 2 - f2[0], sy + box[1] + box[3] / 2 - f2[1], steps=8); pg.mouse.up()
                f2 = pg.evaluate("() => { const r = document.querySelector('[data-n=f2] .trcard, [data-n=f2] .trhit').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }")
            rep["f2_card_in_view"] = box[1] < f2[1] < box[1] + box[3] and box[0] < f2[0] < box[0] + box[2]
            # centre the 3D branch (the card f and its child f2) for the zoomed-in screenshot, then tap f2
            mid = pg.evaluate("""() => { const c = (id) => { const r = document.querySelector(`[data-n=${id}]`).getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; };
              const a = c('f'), b = c('f2'); return [(a[0] + b[0]) / 2, (a[1] + b[1]) / 2]; }""")
            if a.shot_in:
                cx, cy = box[0] + box[2] / 2, box[1] + box[3] / 2
                pg.mouse.move(cx, cy); pg.mouse.down(); pg.mouse.move(2 * cx - mid[0], 2 * cy - mid[1], steps=8); pg.mouse.up()
                pg.screenshot(path=a.shot_in)
                f2 = pg.evaluate("() => { const r = document.querySelector('[data-n=f2] .trcard, [data-n=f2] .trhit').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }")
                rep["f2_card_in_view"] = box[1] < f2[1] < box[1] + box[3] and box[0] < f2[0] < box[0] + box[2]
            pg.mouse.click(f2[0], f2[1])
            pg.wait_for_selector("#tr-node:not([hidden])", timeout=3000)
            pg.wait_for_selector("#tr-node .trago:not(:empty)", timeout=8000)
            rep["sheet_facts"] = pg.inner_text("#tr-node .trfa")
            rep["sheet"] = " | ".join(x for x in pg.inner_text("#tr-node").split("\n") if x.strip())
            rep["sheet_has_fig"] = pg.eval_on_selector_all("#tr-node img", "els => els.length")
            pg.click('#tr-node [data-tr="fi"][data-i="1"]')
            rep["second_caption"] = pg.inner_text("#tr-node .trcap")
            pg.click('#tr-node [data-tr="fi"][data-i="0"]')
            rep["sheet_note_link"] = pg.eval_on_selector("#tr-node a.flink", "e => e.dataset.fp")
            rep["sheet_run_link"] = pg.eval_on_selector("#tr-node a[data-tr-run]", "e => e.dataset.trRun")
            rep["selected"] = pg.eval_on_selector_all("#tr-svg .trsel", "els => els.length")
            # a revised step: one small mark on its node, its old answers in a fold closed at first, newest first, under the current one
            rep["revised_marks"] = pg.eval_on_selector_all("#tr-svg .trrv", "els => els.map((e) => e.closest('[data-n]').dataset.n)")
            rep["changed_by"] = pg.eval_on_selector_all("#tr-node .trby", "els => els.map((e) => e.textContent)")
            rep["old_closed"] = pg.eval_on_selector_all("#tr-node details.trwas:not([open])", "els => els.length")
            pg.click("#tr-node details.trwas summary")
            rep["old_text"] = " | ".join(x for x in pg.inner_text("#tr-node details.trwas").split("\n") if x.strip())
            rep["old_under_answer"] = pg.evaluate("() => { const a = document.querySelector('#tr-node .trans').getBoundingClientRect(), w = document.querySelector('#tr-node details.trwas').getBoundingClientRect(); return w.top >= a.bottom - 1; }")
            rep["no_sideways"] = pg.evaluate("() => { const n = document.getElementById('tr-node'); return n.scrollWidth <= n.clientWidth + 1 && document.documentElement.scrollWidth <= innerWidth + 1; }")
            if a.shot_was:
                pg.evaluate("document.querySelector('#tr-node details.trwas').scrollIntoView({block: 'end'})")
                pg.screenshot(path=a.shot_was)
            # the page redraws every second: view and open node stay (3 s covers three redraws and a 5 s refetch is not needed)
            before = [pg.evaluate("document.getElementById('tr-g').getAttribute('transform')"), pg.inner_text("#tr-node")]
            pg.wait_for_timeout(6500)
            after = [pg.evaluate("document.getElementById('tr-g').getAttribute('transform')"), pg.inner_text("#tr-node")]
            rep["survives_redraw"] = before == after and pg.eval_on_selector_all("#tr-svg .trsel", "els => els.length") == 1
            # the note link opens the file viewer over the tree
            pg.click("#tr-node a.flink")
            pg.wait_for_selector("#filedlg[open]", timeout=5000)
            pg.wait_for_function("document.getElementById('fv-body').innerText.includes('made-up delivery note')", timeout=5000)
            body = pg.inner_text("#fv-body")
            rep["note_opened"] = "made-up detail" in body and "setup text" not in body and "later text" not in body and "Whole file" in body   # only the Result section, with its sub-section
            pg.click("#fv-back")
            pg.wait_for_function("!document.getElementById('filedlg').open", timeout=5000)
            rep["tree_still_open"] = pg.eval_on_selector("#tree", "e => !e.hidden")
            # close the sheet by a tap on empty canvas, then Back closes the tree and returns to the page sheet
            # the 5 s refetch rewrites the open sheet when the file changed: the fold stays open and the sheet stays scrolled
            scroll_was = pg.eval_on_selector("#tr-node", "e => { e.scrollTop = 90; return e.scrollTop; }")
            tree_file = alpha / "plan/tree.jsonl"
            tree_file.write_text(tree_file.read_text().replace("the plan alone; kept.", "the plan alone; still kept."))
            pg.wait_for_function("document.getElementById('tr-node').innerText.includes('still kept')", timeout=9000)
            rep["old_stays_open"] = pg.eval_on_selector_all("#tr-node details.trwas[open]", "els => els.length") == 1
            rep["scroll_kept"] = scroll_was > 0 and pg.eval_on_selector("#tr-node", "e => e.scrollTop") == scroll_was
            pg.click("#tr-node .trx")
            rep["sheet_closed"] = pg.eval_on_selector("#tr-node", "e => e.hidden")
            # the facts are loaded (the sheet had them) and no card carries a job count, an end state or an age
            for _ in range(8):
                if pg.eval_on_selector_all("#tr-svg [data-n=f2] .trcard", "els => els.length"):
                    break
                pg.click("#tr-plus")
            rep["cards_with_facts_loaded"] = pg.eval_on_selector_all("#tr-svg [data-n=f2] .trcard", "els => els.length")
            rep["card_job_counts"] = pg.eval_on_selector_all("#tr-svg .trn", r"els => els.map(e => e.textContent).filter(t => /\d+ (jobs?|done|failed|running|queued|not placed)|\bago\b/.test(t))")
            pg.click("#tr-back")
            pg.wait_for_function("document.getElementById('tree').hidden", timeout=3000)
            rep["back_closed"] = pg.eval_on_selector("#tree", "e => e.hidden")
            # planned step: Approve writes "ok" to the file (Back left the Activity tab with alpha's card open)
            pg.wait_for_selector('article[data-doc="alpha"] .plhead', timeout=10000)
            if pg.eval_on_selector('article[data-doc="alpha"] .ppgo:not(.pptr)', "e => e.hidden"):
                pg.click('article[data-doc="alpha"] .plhead')
            pg.wait_for_selector('article[data-doc="alpha"] .ppgo:not([hidden])', timeout=10000)
            pg.click('article[data-doc="alpha"] .ppgo:not(.pptr)')
            pg.wait_for_selector("#tr-svg .trn", timeout=5000)
            def tap(nid):
                c = pg.evaluate(f"() => {{ const r = document.querySelector('[data-n={nid}] .trcard, [data-n={nid}] .trhit').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }}")
                pg.mouse.click(c[0], c[1])
                pg.wait_for_selector("#tr-node:not([hidden])", timeout=3000)
                return " | ".join(x for x in pg.inner_text("#tr-node").split("\n") if x.strip())
            rep["planned_sheet"] = tap("f7")
            pg.click('#tr-node [data-tr="cp"]')
            pg.wait_for_function("document.querySelector('#tr-node [data-tr=cp]').textContent !== 'Copy'", timeout=3000)
            rep["copied"] = pg.evaluate("navigator.clipboard.readText()")
            pg.click('#tr-node [data-tr="ok"]')
            pg.wait_for_function("document.getElementById('tr-node').innerText.includes('Approved') || document.getElementById('tr-node').innerText.includes('Not saved')", timeout=8000)
            rep["approved"] = "Approved" in pg.inner_text("#tr-node")
            step = lambda i: next(json.loads(l) for l in (alpha / "plan/tree.jsonl").read_text().splitlines() if l.strip() and json.loads(l)["id"] == i)
            rep["file_ok"] = isinstance(step("f7").get("ok"), dict)
            pg.click("#tr-node .trx")
            rep["wait_sheet"] = tap("f8")
            pg.click('#tr-node [data-tr="ans"][data-v="Yes, send it"]')
            pg.wait_for_function("document.getElementById('tr-node').innerText.includes('You answered') || document.getElementById('tr-node').innerText.includes('Not saved')", timeout=8000)
            rep["answered"] = "You answered: Yes, send it" in pg.inner_text("#tr-node")
            rep["file_reply"] = (step("f8").get("reply") or {}).get("text")
            rep["halo_after"] = pg.eval_on_selector_all("#tr-svg [data-n=f8] .trhalo", "els => els.length")
            rep["f7_approved_class"] = pg.get_attribute("#tr-svg [data-n=f7]", "class")
            # no Notes button: the notes are one link on the last line of the Objective panel
            rep["no_notes_button"] = pg.eval_on_selector_all("#tr-notes", "els => els.length") == 0
            pg.click("#tr-node .trx")
            pg.click("#tr-obj")
            pg.wait_for_selector('#tr-node [data-tr="notes"]', timeout=5000)
            panel = pg.inner_text("#tr-node").lower()
            rep["five_lines"] = all(x in panel for x in ("objective", "build the made-up widget", "constraints", "made-up limits", "measures", "made-up error below 5", "done when", "made-up sign-off", "out of scope", "made-up extras"))
            rep["notes_last"] = pg.eval_on_selector("#tr-node", "e => e.lastElementChild.innerText.trim()")
            rep["notes_line_px"] = pg.eval_on_selector("#tr-node", "e => e.lastElementChild.offsetHeight")
            # the link survives the redraws: the same element, and the panel stays scrolled (a short screen makes it scroll)
            pg.set_viewport_size({"width": 390, "height": 420})
            scrolled = pg.eval_on_selector("#tr-node", "e => { e.scrollTop = e.scrollHeight; e.querySelector('[data-tr=notes]').dataset.same = '1'; return e.scrollTop; }")
            pg.wait_for_timeout(6500)
            rep["notes_link_kept"] = scrolled > 0 and pg.eval_on_selector("#tr-node", "e => e.scrollTop") == scrolled and pg.eval_on_selector_all('#tr-node [data-tr="notes"][data-same="1"]', "els => els.length") == 1
            pg.set_viewport_size({"width": 390, "height": 844})
            shown = lambda name, text: pg.wait_for_function("([n, t]) => { const v = document.querySelector(`article[data-doc=\"${n}\"] .pdview`); return !!v && !v.hidden && v.getClientRects().length > 0 && v.textContent.includes(t); }", arg=[name, text], timeout=8000)
            pg.click('#tr-node [data-tr="notes"]')
            pg.wait_for_function("document.getElementById('tree').hidden", timeout=3000)
            shown("alpha", "checking the made-up widget")
            rep["notes_opened"] = True
            # a project with no tree and no page file: its card opens on its notes
            pg.goto(base + "/#activity", wait_until="load")
            pg.wait_for_selector('article[data-doc="delta"] .plhead', timeout=10000)
            pg.click('article[data-doc="delta"] .plhead')
            shown("delta", "the made-up delta notes are here")
            rep["no_tree_opens"] = pg.eval_on_selector_all('article[data-doc="delta"] .ppgo:not([hidden])', "els => els.length") == 0
            # a project page has no Progress or Results section; its "Working notes" link opens the notes
            pg.click('article[data-doc="epsilon"] .plhead')
            pg.wait_for_selector('article[data-doc="epsilon"] .ppgo:not([hidden])', timeout=10000)
            pg.click('article[data-doc="epsilon"] .ppgo:not(.pptr)')
            pg.wait_for_selector("#pp-body .ppfoot", timeout=10000)
            body = pg.inner_text("#pp-body").lower()
            rep["page_cut"] = "progress" not in body and "results" not in body and "made-up milestone" not in body and "now" in body and "the made-up epsilon notes" in body
            pg.click('#pp-body [data-pp="corr"]')
            pg.wait_for_function("!document.body.classList.contains('sh-open')", timeout=3000)
            shown("epsilon", "the made-up epsilon notes are here")
            # the bad file: the error names the file, its line and the step, in view, and the steps are still drawn
            # gamma has no project page: its card's own "Decision tree" button opens the tree
            pg.goto(base + "/#activity", wait_until="load")
            pg.wait_for_selector('article[data-doc="gamma"] .plhead', timeout=10000)
            pg.click('article[data-doc="gamma"] .plhead')
            rep["card_button"] = pg.text_content('article[data-doc="gamma"] .pptr:not([hidden])', timeout=10000)
            rep["card_no_page_button"] = pg.eval_on_selector('article[data-doc="gamma"] .ppgo:not(.pptr)', "e => e.hidden")
            pg.click('article[data-doc="gamma"] .pptr')
            pg.wait_for_selector("#tr-err:not([hidden])", timeout=5000)
            rep["error"] = pg.inner_text("#tr-err").replace("\n", " ")
            rep["error_seen"] = pg.evaluate(SEEN)   # a broken parent link: the step stands on its own, the others are drawn
            br.close()
        ok = (rep["copied"] == "alpha step f7: Does one static image do as well as the time frames?" and rep["deep_link"] and rep["opens_on_map"] and rep["head"].endswith("Objective") and rep["no_notes_button"] and rep["five_lines"] and rep["notes_last"] == "Working notes" and rep["notes_line_px"] <= 24 and rep["notes_link_kept"] and rep["objective"].startswith("Close | OBJECTIVE") and rep["halo"] == 1 and rep["f7_class"].startswith("trn trw") and rep["f7_approved_class"].startswith("trn trp") and "2 need you" in rep["head"]
              and rep["planned_sheet"].startswith("Close | QUESTION | Does one static image do as well as the time frames? | Copy | needs you · ") and "PLAN | Rerun" in rep["planned_sheet"] and "Approve this step" in rep["planned_sheet"]
              and rep["approved"] and rep["file_ok"] and rep["wait_sheet"].startswith("Close | Blind validation app | Copy | needs you · ") and rep["answered"] and rep["file_reply"] == "Yes, send it" and not rep["halo_after"]
              and rep["fits_width"] and rep["nodes"] == len(STEPS) and rep["states"] == ["trd", "trk", "tro", "trw"] and rep["edges"] == len(STEPS) - 1
              and rep["label_px"] == 12 and rep["label_overlaps"] == 0 and rep["zoomed_out_mode"] == len(STEPS) and rep["zoomed_out_cards"] == 0 and rep["fitted"]
              and rep["zoomed_in_cards"] == len(STEPS) and rep["zoomed_in_dots"] == 0 and rep["card_text_px"] >= 11
              and rep["pan_changed_view"] and rep["pan_did_not_open_node"] and rep["f2_card_in_view"]
              and rep["sheet"].startswith("Close | QUESTION | Does the fit find a 2 mm shift of the made-up beam better than the plan alone? | Copy | kept · ")
              and "METHOD | Shift the made-up beam" in rep["sheet"] and "RESULT | The fit finds" in rep["sheet"] and "ANSWER | 0.3 against 2.3 mm" in rep["sheet"]
              and rep["second_caption"] == "Second made-up picture." and rep["evidence_marks"] == 1 and rep["sheet_has_fig"] == 1 and rep["sheet_note_link"] == "notes/delivery.md"
              and rep["sheet_run_link"] == "2026-01-01-000000-abcd" and rep["selected"] == 1 and rep["survives_redraw"]
              and rep["note_opened"] and rep["tree_still_open"] and rep["sheet_closed"] and rep["back_closed"] and rep.get("notes_opened") and rep["no_tree_opens"] and rep["page_cut"]
              and rep["error"] == "The tree file is not valid. plan/tree.jsonl line 3: parent \"nowhere\" is not an id in the file (step \"x\")" and rep["error_seen"]["in_view"] and rep["error_seen"]["canvas"] and rep["error_seen"]["nodes"] == 3
              and rep["wait_first"] and rep["viz_curves"] == ["nll, change from each pass's start", "rO", "Live picture"] and rep["viz_passes"] == 4 and rep["viz_kept"] and rep["card_button"] == "Decision tree ›" and rep["card_no_page_button"]
              and rep["revised_marks"] == ["f2"] and rep["changed_by"] == ["Changed by: Is there count bias?"] and rep["old_closed"] == 1 and rep["old_under_answer"] and rep["no_sideways"]
              and rep["old_text"] == "2 old answers | until 20 Nov | 0.6 against 2.3 mm | Averylongunbrokenmadeupwordthatmustwrapinsteadofscrollingsidewaysonaphonescreen, then more. | until 2 Nov | 1.1 against 2.3 mm | The first made-up fit found the shift to 1.1 mm."
              and rep["old_stays_open"] and rep["scroll_kept"]
              and rep["sheet_facts"] == "1 done · 1 failed · last 2 h ago" and rep["cards_with_facts_loaded"] == 1 and rep["card_job_counts"] == [])
        rep["js_errors"] = errors
        print(json.dumps(rep, indent=1))
        return 0 if ok and not errors and not failed else 1
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
