#!/usr/bin/env python3
"""Colours of our own work beside other users' on the Map's cluster machines, at 1440x900, light and dark, on a made-up status.

A cluster job of ours is never drawn in grey, which there means other users: not when its session is idle (the job runs in
another folder than the session's project), not when no session or project can be named, and neither is our load on a machine
that has no job of ours. A session's job has the colour of the session's card. The measure is tools/check_palette.py's
(OKLab chroma, and Delta E OK from the other-users colour). No JavaScript error.

    colour_smoke.py --job PATH_TO_JOB_BINARY [--shots DIR] [--web DIR]

--web: draw index.html and map.js from that folder instead of the server's own page (to see the check fail on an old page).
"""
import argparse, json, math, re, shutil, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from vpn_smoke import server
from check_palette import MIN_APART, MIN_CHROMA, oklab_rgb

IDLE, BUSY = "00000000-0000-0000-0000-00000000001d", "00000000-0000-0000-0000-00000000000b"
GB = 2 ** 30


def agent(aid: str, name: str, status: str, since: int, label: str) -> dict:
    return {"id": aid, "name": name, "host": "wsl", "entrypoint": "cli", "cwd": "/made/up/code", "status": status, "status_since": since,
            "status_t": time.time() - since, "started": time.time() - 90000, "project_label": label, "waits_on": [], "waiting_job": None,
            "waiting_bg": False, "needs_you": False, "compactions": [], "helpers": [], "jobs": [], "asks": [], "user_waits": [], "projects": [], "rel": [], "home": []}


def job(jid: str, node: str, **more: object) -> dict:
    return {"id": jid, "name": "sweep " + jid[-1], "state": "running", "on": node, "node": node, "cmd": "true", "cwd": "/made/up/code",
            "submitted": time.time() - 600, "started": time.time() - 590, "elapsed": 590, "eta": "1h", "threads": 4, "gpu": False,
            "cpu_now": 0, "mem_now": 0, **more}


TIED, LOOSE, OTHER, BUSYJOB = "0101-090000-0a01", "0101-090000-0a02", "0101-090000-0a03", "0101-090000-0a04"
WAITING = "0101-090000-0a05"


def status_answer(pg) -> None:
    """The page's status with the made-up sessions and cluster jobs in place of the server's (none of its own)."""
    def handle(route):
        r = route.fetch(url=route.request.url.split("?")[0], headers={k: v for k, v in route.request.headers.items() if k != "if-none-match"})
        st = r.json()
        st["agents"] = [agent(IDLE, "Night sweep", "idle", 4000, "Toy study"), agent(BUSY, "Bench run", "busy", 30, "Bench")]
        st["jobs"] = [job(TIED, "node1", session=IDLE, by="Night sweep", project="toy_runs", project_label="Toy runs"),
                      job(LOOSE, "node1", by="someone gone", project=""),
                      job(OTHER, "node2", by="someone gone", project="(other)"),
                      dict(job(WAITING, "node3", session=IDLE, by="Night sweep", project="toy_runs", project_label="Toy runs"), state="queued", node_place=1),
                      job(BUSYJOB, "node2", session=BUSY, by="Bench run", project="bench_runs", project_label="Bench runs")]
        route.fulfill(response=r, json=st)
    pg.route(re.compile(r"/api/status(\?|$)"), handle)


def served(kind: str, body: str):
    return lambda route: route.fulfill(status=200, content_type=kind + "; charset=utf-8", body=body)


def nodes(route) -> None:
    def node(users: float) -> dict:
        return {"ok": True, "load": 40.0, "threads": 64, "mem_total": 256 * GB, "mem_free": 150 * GB, "disks": [], "shared": [], "cpu_model": "Example CPU",
                "users": ["you", "alex"], "gpus": [], "cpu_users": [["you", users], ["alex", 1600.0]], "mem_users": [["you", 30 * GB], ["alex", 60 * GB]],
                "last_seen": time.time()}
    names = ["node1", "node2", "node3"]
    route.fulfill(status=200, content_type="application/json",
                  body=json.dumps({"t": time.time(), "nodes": {n: node(1200.0) for n in names}, "cluster_nodes": names, "cluster_label": "LAB CLUSTER"}))


# a CSS colour (any syntax the page uses) as sRGB 0..1, as the browser paints it
PAINT = """(css) => { const c = document.createElement('canvas').getContext('2d'), probe = document.createElement('i');
  probe.style.color = css; document.body.appendChild(probe); const v = getComputedStyle(probe).color; probe.remove();
  c.fillStyle = v; c.fillRect(0, 0, 1, 1); return [...c.getImageData(0, 0, 1, 1).data].slice(0, 3).map((x) => x / 255); }"""


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--shots", help="save colour_map_<scheme>.png here")
    ap.add_argument("--web")
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    tmp = Path(tempfile.mkdtemp(prefix="colour_smoke_"))
    bad, errors = [], []

    def want(ok: bool, what: str) -> None:
        print(("ok   " if ok else "BAD  ") + what, flush=True)
        if not ok:
            bad.append(what)

    srv, base = server(a.job, tmp, "s", 'cluster_nodes = ["node1", "node2", "node3"]\n', json.dumps({"process_start": None}))
    try:
        with sync_playwright() as p:
            br = p.chromium.launch()
            for scheme in ("dark", "light"):
                ctx = br.new_context(viewport={"width": 1440, "height": 900}, color_scheme=scheme, service_workers="block")
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                status_answer(pg)
                pg.route("**/api/cluster/nodes*", nodes)
                if a.web:
                    for name, url, kind in (("index.html", re.compile(r"^[^?#]*//[^/]+/(\?.*)?$"), "text/html"), ("map.js", re.compile(r"/map\.js(\?|$)"), "text/javascript")):
                        pg.route(url, served(kind, (Path(a.web) / name).read_text()))
                pg.goto(base + "/#map", wait_until="load", timeout=60000)
                pg.wait_for_selector(f'#cl-map g.cl-job[data-jid="{BUSYJOB}"]', state="attached", timeout=60000)
                pg.wait_for_timeout(1500)

                def lab(css: str) -> tuple[float, float, float]:
                    if not css:
                        raise RuntimeError("no CSS colour to measure: the browser would paint the default ink for it")
                    return oklab_rgb(*pg.evaluate(PAINT, css))

                def css_of(selector: str, prop: str) -> str:
                    # found and read in one page task: the page redraws on each poll, and an element replaced between two calls reads as ''
                    return pg.evaluate("([s, p]) => getComputedStyle(document.querySelector(s)).getPropertyValue(p)", [selector, prop])

                others = lab(css_of('#cl-map g[data-node="node1"] rect.cl-oth', "fill"))

                def ours(css: str, what: str) -> None:
                    c = lab(css)
                    chroma, apart = math.hypot(c[1], c[2]), math.dist(c, others)
                    want(chroma >= MIN_CHROMA and apart >= MIN_APART, f"{scheme}: {what} is not grey: {css} (chroma {chroma:.3f}, {apart:.3f} from other users')")

                card = lambda j: css_of(f'#cl-map g.cl-job[data-jid="{j}"] > rect:first-child', "stroke")
                for jid, what in ((TIED, "the idle session's cluster job"), (LOOSE, "a job with no session or project"), (OTHER, "a job of project (other)"), (BUSYJOB, "the busy session's job")):
                    ours(card(jid), what)
                stripe = f'#cl-map g.cl-job[data-jid="{WAITING}"] rect[width="3"]'
                want(pg.locator(stripe).count() == 1, f"{scheme}: a waiting cluster job has a colour stripe")
                if pg.locator(stripe).count():
                    ours(css_of(stripe, "fill"), "the waiting job's stripe")
                    want(math.dist(lab(css_of(stripe, "fill")), lab(card(TIED))) < 0.01, f"{scheme}: the waiting job has its session's colour")
                for node in ("node1", "node2", "node3"):
                    segs = pg.evaluate("s => [...document.querySelectorAll(s)].filter((e, i) => i === 0 || e.previousElementSibling.classList.contains('cl-trk')).map((e) => getComputedStyle(e).fill)",
                                       f'#cl-map g[data-node="{node}"] rect[height="7"]:not(.cl-trk)')
                    for i, s in enumerate(segs):
                        ours(s, f"our part of bar {i + 1} on {node}")
                if a.shots:
                    pg.locator("#cl-map").screenshot(path=str(Path(a.shots) / f"colour_map_{scheme}.png"))
                # twelve idle sessions, one project each: none gets the colour of "needs you" (amber) or "failed" (red)
                many = pg.evaluate("""() => { const st = structuredClone(window.__lastStatus), a = st.agents[0];
                    st.agents = [...Array(12).keys()].map((i) => ({ ...a, id: 'idle-' + i, name: 'Idle ' + i, project_label: 'Study ' + i })); st.jobs = [];
                    window.wsColors.update(st); const got = st.agents.map((x) => window.wsColors.agent(x));
                    window.wsColors.update(structuredClone(window.__lastStatus)); return got; }""")
                alarm = [c for c in many if c in ("var(--s4)", "var(--s8)", "var(--faint)")]
                want(not alarm, f"{scheme}: no idle session wears amber, red or grey: {many}")
                for sid, jid, who in ((IDLE, TIED, "idle"), (BUSY, BUSYJOB, "busy")):
                    pg.evaluate("(id) => window.openSheet({ t: 'agent', id })", sid)
                    pg.wait_for_selector(f'[id="agent-{sid}"]', state="attached", timeout=10000)
                    mine = css_of(f'[id="agent-{sid}"]', "--ac")
                    ours(mine, f"the {who} session's card")
                    apart = math.dist(lab(mine), lab(card(jid)))
                    want(apart < 0.01, f"{scheme}: the {who} session's job has its card's colour ({apart:.3f} apart)")
                    pg.evaluate("() => window.closeSheet && window.closeSheet()")
                ctx.close()
            br.close()
    finally:
        srv.kill()
        srv.wait()
        shutil.rmtree(tmp, ignore_errors=True)
    want(not errors, f"no JavaScript error: {errors}")
    print("colour_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
