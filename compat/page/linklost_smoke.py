#!/usr/bin/env python3
"""A `link-lost` cluster job in the page at 390 px: exactly one card for it while it goes link-lost, running and link-lost again;
on the Map it stays on its machine as a run with the words "link lost", the local job waiting for it says so, and with the VPN
down the VPN words are in the warning colour. No JavaScript error.

    linklost_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR]
"""
import argparse, json, shutil, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from vpn_smoke import nodes_answer, server

LOST, DEP = "1201-090000-0c03", "1201-090000-0c04"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save linklost_map_390.png here")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright, TimeoutError as PlaywrightTimeout
    tmp = Path(tempfile.mkdtemp(prefix="linklost_smoke_"))
    bad, errors = [], []

    def want(ok, what):
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    srv, base = server(a.job, tmp, "s", 'cluster_nodes = ["node1", "node2"]\n[vpn]\nprocess = "tunnel"\n', json.dumps({"process_start": None}))
    try:
        jobs = tmp / "s" / "state" / "jobs"
        jobs.mkdir(exist_ok=True)
        t = time.time()
        common = {"project": "demo", "cwd": "/tmp", "by": "s", "why": "demo", "threads": 1, "gpu": False, "submitted": t - 700}
        lost = dict(common, id=LOST, name="fit.py", name_set=True, on="node1", state="link-lost", cmd="ssh node1 x", run_cmd="python fit.py", started=t - 600,
                    link={"dropped_at": t - 60, "attempts": 1, "events": []})
        rec = jobs / (LOST + ".json")
        rec.write_text(json.dumps(lost))
        (jobs / (DEP + ".json")).write_text(json.dumps(dict(common, id=DEP, name="plot.py", name_set=True, state="waiting", cmd="python plot.py", after=[LOST])))
        with sync_playwright() as p:
            br = p.chromium.launch()
            ctx = br.new_context(viewport={"width": 390, "height": 844}, service_workers="block")
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.route("**/api/cluster/nodes*", nodes_answer(True))
            pg.goto(base + "/#map", wait_until="load")
            pg.wait_for_selector("#cl-map svg", timeout=60000)
            on_node = f'#cl-map g[data-node="node1"] g.cl-job[data-jid="{LOST}"]'
            # the jobs reach the Map with a later poll, which a loaded machine is slow to give
            pg.wait_for_selector(on_node, state="attached", timeout=60000)

            def until(js: str, arg: object) -> None:
                """Waits up to 40 s for `js`, saying how long it took; the check after it says what the page then shows."""
                t0 = time.time()
                try:
                    pg.wait_for_function(js, arg=arg, timeout=40000)
                    print(f"     the page followed after {time.time() - t0:.1f} s", flush=True)
                except PlaywrightTimeout:
                    print("     the page did not follow within 40 s", flush=True)

            until("""(on) => (document.querySelector(on)?.textContent || "").includes("link lost")
                  && document.querySelector("#sec-map").textContent.includes("(link lost)")
                  && document.querySelectorAll("#cl-map .cl-vpnt.warn").length === 1""", on_node)
            seen = pg.eval_on_selector_all(on_node, "a => a.map((e) => e.textContent)")
            want(len(seen) == 1 and "link lost" in seen[0], f"the Map shows the run on its machine as link lost: {seen}")
            said = pg.eval_on_selector("#sec-map", "e => e.textContent")
            want("after fit" in said and "(link lost)" in said, "the waiting job says what it waits for")
            warn = pg.eval_on_selector_all("#cl-map .cl-vpnt.warn", "a => a.length")
            want(warn == 1, f"VPN off is a warning with a link-lost job: {warn}")
            if a.shots:
                pg.locator("#cl-map").screenshot(path=str(Path(a.shots) / "linklost_map_390.png"))
            pg = ctx.new_page()
            pg.on("pageerror", lambda e: errors.append(str(e)))
            pg.goto(f"{base}/#job-{LOST}", wait_until="load")
            pg.wait_for_selector(f'[id="job-{LOST}"]', state="attached", timeout=60000)
            for state in ("link-lost", "running", "link-lost"):
                rec.write_text(json.dumps(dict(lost, state=state)))
                # the page polls every 1 s, every 5 s once its round trips pass 300 ms, and the server's answer may be 3 s old
                until("""([id, lost]) => { const c = document.querySelectorAll(`[id="job-${id}"]`);
                      return c.length === 1 && c[0].textContent.includes("Link lost since") === lost; }""", [LOST, state == "link-lost"])
                cards = pg.eval_on_selector_all(f'[id="job-{LOST}"]', "a => a.map((e) => e.textContent)")
                want(len(cards) == 1 and ("Link lost since" in cards[0]) == (state == "link-lost"), f"one card when {state}: {len(cards)} {[c[:90] for c in cards]}")
            br.close()
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)
    want(not errors, f"no JavaScript error: {errors}")
    print("linklost_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
