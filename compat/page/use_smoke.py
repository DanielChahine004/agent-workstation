#!/usr/bin/env python3
"""The use counts, page side: each tab switch, sheet and dialog opened posts one `/api/use` with a name on the list of
src/web/usecount.rs and nothing else; a failing post changes nothing a person sees.

    use_smoke.py [--web DIR]

The server is stub_server.py (it needs no `job` binary); `/api/use` is answered here. --web takes the page from another folder
(to run the check on another version of web/index.html).
"""
import argparse, http.client, json, re, subprocess, sys, time, urllib.error, urllib.request
from pathlib import Path
from typing import NewType

HERE = Path(__file__).resolve().parent
Name = NewType("Name", str)      # a tab or sheet name as posted, e.g. "tab:map"
AWAY = "http://dash.example.test"   # not a host `job serve` answers to


def listed() -> set[Name]:
    """The names the server accepts, read from the Rust source so that the two cannot drift."""
    src = (HERE.parents[1] / "src" / "web" / "usecount.rs").read_text()
    m = re.search(r"pub const PAGE_NAMES: \[&str; (\d+)\] = \[(.*?)\];", src, re.S)
    assert m, "no PAGE_NAMES in src/web/usecount.rs"
    names = re.findall(r'"([^"]+)"', m.group(2))
    assert len(names) == int(m.group(1)) == len(set(names)), names
    return {Name(n) for n in names}


def main() -> None:
    """Switch every tab, open every sheet, then fail the post; exit 1 on any failed check."""
    ap = argparse.ArgumentParser()
    ap.add_argument("--web", default=str(HERE.parents[1] / "web"))
    a = ap.parse_args()
    from playwright.sync_api import sync_playwright
    names, bad, errors = listed(), [], []
    posts: list[tuple[str, dict, str]] = []   # method, headers, body of each /api/use
    answer = {"status": 200}

    def want(ok: bool, what: str) -> None:
        """Print one check and count a failure."""
        print(("ok   " if ok else "BAD  ") + what)
        if not ok:
            bad.append(what)

    def use(route) -> None:
        """Record the post and answer it as told."""
        r = route.request
        posts.append((r.method, r.headers, r.post_data or ""))
        route.fulfill(status=answer["status"], content_type="application/json", body="{}")

    def cluster(route) -> None:
        """One made-up cluster machine that does not answer (the stand-in server has no cluster): the node sheet needs one."""
        route.fulfill(status=200, content_type="application/json", body=json.dumps(
            {"cluster_nodes": ["made-up"], "cluster_label": "CLUSTER", "t": time.time(), "nodes": {"made-up": {"ok": False}}}))

    srv = subprocess.Popen([sys.executable, str(HERE / "stub_server.py"), a.web], stdout=subprocess.PIPE, text=True)
    try:
        base = srv.stdout.readline().split()[-1]
        assert base.startswith("http://127.0.0.1:") and not base.endswith(":8765"), base
        with sync_playwright() as p:
            br = p.chromium.launch()

            def open_page(url: str):
                """A new phone-sized page at `url`, once it has its first status."""
                ctx = br.new_context(viewport={"width": 390, "height": 800}, service_workers="block")
                ctx.route("**/api/use", use)
                ctx.route("**/api/cluster/nodes", cluster)
                if url.startswith(AWAY):
                    def away(route) -> None:
                        """Serve the stub's files under another host name."""
                        if route.request.url.endswith("/api/use"):
                            return use(route)
                        try:
                            with urllib.request.urlopen(route.request.url.replace(AWAY, base)) as r:
                                route.fulfill(status=r.status, content_type=r.headers["Content-Type"], body=r.read())
                        except urllib.error.HTTPError as e:
                            route.fulfill(status=e.code, body="")
                        except (OSError, http.client.HTTPException):   # the stand-in drops a route it cannot answer
                            route.fulfill(status=502, body="")
                    ctx.route(AWAY + "/**", away)
                pg = ctx.new_page()
                pg.on("pageerror", lambda e: errors.append(str(e)))
                pg.goto(url, wait_until="load")
                pg.wait_for_function("!!window.openSheet", timeout=30000)
                return pg

            pg = open_page(base + "/#map")
            pg.wait_for_function("!!window.__lastStatus", timeout=30000)
            pg.wait_for_timeout(500)
            want(not posts, f"loading the page on the Map posts nothing: {[x[2] for x in posts]}")

            def one(what: str, name: str, act) -> None:
                """Do `act`: exactly one post, of `name` alone."""
                first = len(posts)
                act()
                pg.wait_for_timeout(400)
                new = posts[first:]
                body = None
                if len(new) == 1:
                    body = json.loads(new[0][2])
                want(body == {"name": name} and name in names, f"{what}: one post of {name} alone, got {[x[2] for x in new]}")
                if len(new) == 1:
                    method, headers, _ = new[0]
                    want(method == "POST" and headers.get("x-requested-by") == "jobs-dashboard", f"{what}: a POST with the page's header")

            for t in ("activity", "apps", "storage", "map"):
                pg.wait_for_timeout(2000 if t == "map" else 0)
                one(f"tap on the {t} tab", f"tab:{t}", lambda: pg.click(f'.tab[data-go="{t}"]'))
            for t in ("setup", "versions"):
                one(f"a link to {t}", f"tab:{t}", lambda: pg.evaluate("(h) => { location.hash = h; }", t))
            pg.evaluate("() => { location.hash = 'map'; }")
            pg.wait_for_timeout(2100)

            agent = pg.evaluate("window.__lastStatus.agents[0].id")
            job = pg.evaluate("window.__lastStatus.jobs[0].id")
            sheets = [("agent", {"t": "agent", "id": agent}), ("job", {"t": "job", "id": job}),
                      *[(k, {"t": "machine", "key": k}) for k in ("cpu", "mem", "gpu")],
                      ("project", {"t": "project", "label": "alpha"}), ("bp", {"t": "bp"}),
                      *[(k, {"t": k}) for k in ("jobs", "q", "held", "plan", "wait", "ws", "away", "tok", "chat")],
                      ("page", {"t": "page", "name": "none", "label": "None"}), ("node", {"t": "node", "name": "made-up"})]
            pg.wait_for_function("document.querySelector('#cl-map').textContent.includes('not reachable')")   # the machine is known
            for kind, nav in sheets:
                one(f"the {kind} sheet", f"sheet:{kind}", lambda: pg.evaluate("(n) => window.openSheet(n)", nav))
                if kind == "node":   # a status poll redraws the open sheet: sent here, so that it does not depend on the poll's timing
                    pg.evaluate("window.dispatchEvent(new CustomEvent('status', { detail: window.__lastStatus }))")
                    drawn = pg.inner_text("#node-body")
                    want("made-up not reachable" in drawn, f"the node sheet shows its machine: {drawn!r}")

            # the dialogs beside the sheets, each through the page's own way in: a row, button or link made up and tapped
            def tap(html: str) -> None:
                """Put `html` in the body and tap its `data-tap` element."""
                pg.evaluate("""(h) => { const d = document.createElement('div'); d.id = 'made-up'; d.innerHTML = h;
                    document.getElementById('made-up')?.remove(); document.body.append(d); d.querySelector('[data-tap]').click(); }""", html)

            def shut() -> None:
                """Close what `tap` opened, so that the next starts from the page."""
                pg.evaluate("""() => { document.querySelectorAll('dialog[open]').forEach((d) => d.close());
                    for (const id of ['tree', 'lpv', 'lc']) document.getElementById(id).hidden = true; }""")
                pg.wait_for_timeout(400)

            # a tree for the step to open: the stand-in serves no plan file
            step = json.dumps({"id": "r", "short": "Made up?", "title": "Made up", "state": "kept", "result": "made up", "parent": None})
            pg.route("**/api/plan-doc/none/**", lambda route: route.fulfill(status=200, content_type="text/plain", body=step))
            pg.evaluate("window.closeSheet()")
            pg.wait_for_timeout(600)
            views = [("log", "<button data-tap data-openlog='none'>log</button>"),
                     ("shot", "<div><button data-tap class='shot'><img src='/none.png'><span>x</span></button></div>"),
                     ("file", "<a data-tap class='flink' data-pj='none' data-fp='none.md' href='#'>file</a>"),
                     ("loop", "<div id='plan-docs'><article data-doc='none'><button data-tap data-lp='list'>list</button></article></div>"),
                     ("tree", "<button data-tap data-wtree='none' data-step='none'>step</button>")]
            for kind, html in views:
                one(f"the {kind} view", f"view:{kind}", lambda: tap(html))
                shut()
            one("the local chat", "view:local-chat", lambda: pg.evaluate("window.openChat('made-up')"))
            shut()
            first = len(posts)
            pg.evaluate("window.openSheet({t: 'q'}); window.openSheet({t: 'q'})")
            pg.wait_for_timeout(2100)
            pg.evaluate("window.openSheet({t: 'q'}); window.openSheet({t: 'q'})")
            pg.wait_for_timeout(400)
            want(len(posts) - first <= 2 and len(posts) > first, f"one post a name in 2 s: {len(posts) - first} posts for two pairs of taps 2 s apart")
            sent = {json.loads(x[2])["name"] for x in posts if x[2]}
            want(sent == names, f"the page posts every name of the server's list and no other: missing {sorted(names - sent)}, extra {sorted(sent - names)}")

            answer["status"] = 500
            pg.evaluate("window.closeSheet()")
            pg.wait_for_timeout(2500)
            first = len(posts)
            pg.click('.tab[data-go="apps"]')
            pg.wait_for_timeout(600)
            seen = pg.evaluate("({tab: !document.querySelector('section[data-tab=apps]').hidden, toast: document.getElementById('toast').hidden, sheet: document.getElementById('sh').classList.contains('on')})")
            want(len(posts) == first + 1 and seen == {"tab": True, "toast": True, "sheet": False}, f"a post answered 500: the tab shows, no toast: {seen}, {len(posts) - first} post")
            pg.evaluate("window.openSheet({t: 'held'})")
            pg.wait_for_selector("#sh.on", state="attached", timeout=10000)
            want(True, "a post answered 500: the sheet opens")

            first = len(posts)
            other = open_page(AWAY + "/")
            other.click('.tab[data-go="apps"]')
            other.evaluate("window.openSheet({t: 'held'})")
            other.wait_for_timeout(600)
            want(len(posts) == first, f"a page on another host posts nothing: {[x[2] for x in posts[first:]]}")
            br.close()
    finally:
        srv.kill()
        srv.wait()
    want(not errors, f"no JavaScript error: {errors}")
    print("use_smoke: " + (f"FAILED {len(bad)}" if bad else "ok"))
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
