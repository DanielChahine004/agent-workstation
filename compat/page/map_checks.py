"""Page checks of the Map added after the 5223754 reference, ported from ~/opt/jobs `tests/page_driver.py` (`mappaused_check`,
`clustermap_check`) and their assertions in `tests/test_page.py` (`test_map_everything_else_leaves_out_memory_held_by_paused_jobs`,
`test_map_cluster_columns`), commits 8a4e653 and 72a736d. Each check mocks /api/status (and /api/cluster/nodes) on a new page of the
given browser context and returns the list of failures (empty = pass). The expected values are Python's assertions, not read back from
the page code."""
import json
import time

GB = 2 ** 30
POLL_WAIT_MS = 2600   # the page polls /api/status every 2 s; Python's `polls(page, n)` waits for n polls


def _polls(v, n):
    v.wait_for_timeout(POLL_WAIT_MS * n)


def _status_patch(v, patch):
    def status(route):
        try:
            d = route.fetch().json()
            patch(d)
            route.fulfill(status=200, body=json.dumps(d), content_type="application/json")
        except Exception:
            pass   # a poll answered while the page closes
    v.route("**/api/status*", status)


def paused_memory(ctx, base):
    """Three paused jobs hold 10.5 of the 14 GB in use and nothing runs: the Map's "Everything else" box may claim only the 3.5 GB no job holds."""
    def patch(d):
        t = d["t"]
        live = ("running", "waiting", "queued", "paused", "starting")
        d["jobs"] = [j for j in d["jobs"] if j["state"] not in live] + [
            {"id": f"1218-00000{i}-aaa{i}", "project": "demo", "state": "paused", "cmd": "python x.py", "why": "paused demo", "submitted": t - 3600,
             "started": t - 3600, "mem_now": int(m * GB), "cpu_now": 0, "threads": 2, "gpu": False} for i, m in enumerate((0.3, 2.4, 7.8))]
        d["machine"] = dict(d["machine"], mem_total=20 * GB, mem_avail=6 * GB, cpu_busy=1)
    v = ctx.new_page()
    _status_patch(v, patch)
    v.goto(base + "/", wait_until="load")
    v.wait_for_selector('button.tab[data-go="map"]')
    v.locator('button.tab[data-go="map"]').click()
    _polls(v, 2)
    boxes = v.evaluate("""() => [...document.querySelectorAll('#map-nodes g.mn')].filter((g) => !g.classList.contains('exit'))
      .map((g) => [...g.querySelectorAll(':scope > .tx text')].map((t) => t.textContent).join(' ')).filter((t) => t.startsWith('Everything else'))""")
    v.close()
    bad = []
    if len(boxes) != 1:
        bad.append(f"paused memory: {len(boxes)} Everything-else boxes: {boxes}")
    elif "3.5 GB m" not in boxes[0]:   # "3.5 GB memory", which the page cuts to "3.5 GB m…" when the box is narrow; the bug showed 14 GB
        bad.append(f"paused memory: the box is not only the memory no job holds: {boxes[0]}")
    return bad


def cluster_columns(ctx, base):
    """One column per node, the next waiting job lowest, a cluster job only in its node's column, a tap opening the machine page with the
    hardware model in the bottom sheet (kind node, titled with the machine; kept over redraws and scroll; closed by Escape, a swipe down or the back button), the node icons being the Map's own CPU/Memory/GPU card icons, and no answer from the nodes shown as one muted line."""
    gpu = {"i": "0", "name": "Example GPU", "util": 71, "used": 6500, "total": 46000, "who": [["you", 5500], ["bob", 1000]]}
    node = lambda name, **kw: dict({"ok": True, "load": 49.0, "threads": 64, "mem_total": 256 * GB, "mem_free": 200 * GB, "disks": [], "shared": [],
                                    "cpu_model": "Example CPU", "users": ["you"], "gpus": [gpu], "cpu_users": [["you", 4800], ["bob", 100]],
                                    "mem_users": [["you", 12 * GB]], "last_seen": time.time()}, **kw)
    reach = {"on": True}
    cfg_nodes = ["node1", "node2", "node3", "node4"]

    def nodes(route):
        nd = {n: node(n) for n in ("node1", "node2", "node3", "node4")}
        if not reach["on"]:
            nd = {n: {"ok": False, "err": "timed out", "last_seen": time.time() - 600} for n in nd}
        route.fulfill(status=200, body=json.dumps({"t": time.time(), "nodes": nd, "cluster_nodes": cfg_nodes, "cluster_label": "LAB CLUSTER"}), content_type="application/json")

    def patch(d):
        t = d["t"]
        live = ("running", "waiting", "queued", "paused", "starting", "held")
        mk = lambda i, state, place=None, **kw: dict({"id": f"1218-00000{i}-cc0{i}", "project": "demo", "state": state, "cmd": "ssh node1 run.sh", "node": "node1",
            "why": "cluster demo", "name": f"clusterjob{i}", "submitted": t - 600 + i, "started": t - 300, "elapsed": 300, "eta": "20m", "threads": 1, "gpu": False,
            "cpu_now": 5, "mem_now": 10 ** 7}, **({"node_place": place} if place else {}), **kw)
        d["jobs"] = [j for j in d["jobs"] if j["state"] not in live] + [mk(1, "running"), mk(2, "waiting", 1), mk(3, "waiting", 2)]

    out = {}
    v = ctx.new_page()
    _status_patch(v, patch)
    v.route("**/api/cluster/nodes", nodes)
    v.goto(base + "/", wait_until="load")
    v.wait_for_selector('button.tab[data-go="map"]')
    v.locator('button.tab[data-go="map"]').click()
    try:
        v.wait_for_selector("#cl-map .cln", timeout=15000)
    except Exception as e:   # a page without the cluster columns: reported as a failure, not a crash
        v.close()
        return [f"cluster columns: no column drawn within 15 s ({type(e).__name__})"]
    _polls(v, 2)
    out["cols"] = v.evaluate("() => [...document.querySelectorAll('#cl-map .cln')].map((g) => g.dataset.node)")
    out["queue"] = v.evaluate("() => [...document.querySelectorAll('#cl-map .cln[data-node=node1] .cl-wait + text')].map((t) => [t.textContent.trim().split(/\\s+/)[0], +t.getAttribute('y')])")
    out["in_pc"] = v.evaluate("() => document.getElementById('map-svg').textContent.includes('clusterjob')")
    out["no_overflow"] = v.evaluate("() => document.documentElement.scrollWidth <= document.documentElement.clientWidth")
    out["icons"] = v.evaluate("""() => {
      const src = (lab) => [...document.querySelectorAll('.mini .mlabel svg.part')].find((e) => e.parentElement.textContent.trim().startsWith(lab)).innerHTML;
      const uniq = (h) => h.replace(/-[cd]\\d+(?=["\\)])/g, '');
      const got = [...document.querySelectorAll('#cl-map .cln[data-node=node1] svg.cl-ic')].map((e) => uniq(e.innerHTML));
      return { want: [src('CPU'), src('GPU'), src('Memory')], got };
    }""")
    wide = v.evaluate("() => matchMedia('(min-width: 720px)').matches")
    # a tap on a cluster job opens that job's sheet, as on the PC's map (18 Dec 2026); a tap on the machine card opens the machine
    v.locator("#cl-map .cln[data-node=node1] .cl-job").first.click()
    _polls(v, 1)
    out["job_tap"] = v.evaluate("() => { const sh = document.getElementById('sh'); return [!!sh && sh.classList.contains('on'), sh && sh.dataset.k]; }")
    v.go_back()
    _polls(v, 1)
    v.locator("#cl-map .cln[data-node=node1] > rect.cl-card").click()
    _polls(v, 2)
    sheet = """() => { const sh = document.getElementById('sh'); return { open: !!sh && !sh.hidden && sh.classList.contains('on'), kind: sh && sh.dataset.k,
      title: document.getElementById('sh-title').textContent, text: document.getElementById('node-body').textContent,
      icons: [...document.querySelectorAll('#node-body svg.cl-ic')].length, map_shown: getComputedStyle(document.getElementById('map-box')).display } }"""
    out["detail"] = v.evaluate(sheet)
    out["inline_gone"] = v.evaluate("() => document.getElementById('cl-detail') === null && document.getElementById('cl-back') === null")
    # the page keeps updating and keeps its scroll: scroll the sheet body (when it can scroll), wait two polls
    out["scroll"] = v.evaluate("() => { const b = document.getElementById('sh-body'); if (b.scrollHeight <= b.clientHeight + 4) return null; b.scrollTop = 40; return b.scrollTop; }")
    _polls(v, 2)
    out["scroll_after"] = v.evaluate("() => document.getElementById('sh-body').scrollTop")
    # keyboard: close with Escape, open again with Enter on the focused card
    v.keyboard.press("Escape")
    _polls(v, 1)
    out["esc"] = v.evaluate(sheet)
    v.locator("#cl-map .cln[data-node=node2]").focus()
    v.keyboard.press("Enter")
    _polls(v, 1)
    out["enter"] = v.evaluate(sheet)
    if wide:   # a wide screen's side sheet has no swipe; the X closes it
        v.locator("#sh-x").click()
    else:      # a swipe down on the sheet's head, as touch events
        v.evaluate("""() => { const h = document.getElementById('sh-head'), mk = (y) => new Touch({ identifier: 1, target: h, clientX: 100, clientY: y });
          const fire = (t, y) => h.dispatchEvent(new TouchEvent(t, { bubbles: true, cancelable: true, touches: t === 'touchend' ? [] : [mk(y)], changedTouches: [mk(y)] }));
          fire('touchstart', 300); fire('touchmove', 340); fire('touchmove', 440); fire('touchend', 440); }""")
    _polls(v, 1)
    out["swipe"] = v.evaluate(sheet)
    v.locator("#cl-map .cln[data-node=node3] > rect.cl-card").click()
    _polls(v, 1)
    out["again"] = v.evaluate(sheet)
    v.go_back()   # the browser's back button closes the sheet, as for every sheet
    _polls(v, 1)
    out["back"] = v.evaluate(sheet + " ")
    out["back_cols"] = v.evaluate("() => document.querySelectorAll('#cl-map .cln').length")
    out["label"] = v.evaluate("() => document.getElementById('cl-map').textContent.includes('LAB CLUSTER')")
    reach["on"] = False
    v.wait_for_function("() => document.querySelector('#cl-map .cl-off')", timeout=15000)
    out["off"] = v.evaluate("() => ({ text: document.getElementById('cl-map').textContent, cols: document.querySelectorAll('#cl-map .cln').length })")
    reach["on"], cfg_nodes[:] = True, []   # no cluster_nodes configured: the view shows nothing
    v.wait_for_function("() => document.getElementById('cl-map').textContent.trim() === ''", timeout=15000)
    out["none"] = v.evaluate("() => document.querySelectorAll('#cl-map .cln, #cl-map .cl-off').length")
    v.close()
    bad = []
    c = out
    chk = lambda ok, msg: None if ok else bad.append("cluster columns: " + msg)
    chk(c["cols"] == ["node1", "node2", "node3", "node4"], f"columns {c['cols']}")
    chk([q[0] for q in c["queue"]] == ["1", "2"], f"queue numbered by place: {c['queue']}")
    chk(len(c["queue"]) == 2 and c["queue"][0][1] > c["queue"][1][1], f"the next job to start is not the lowest card: {c['queue']}")
    chk(not c["in_pc"], "a cluster job is in the PC scene")
    chk(c["no_overflow"], "sideways scroll")
    want = c["icons"]["want"]
    chk(len(c["icons"]["got"]) == 3 and sorted(c["icons"]["got"]) == sorted(want), f"node icons differ from the local machine cards' (got {len(c['icons']['got'])})")
    chk(c["job_tap"] == [True, "job"], f"a tap on a cluster job did not open its job sheet: {c['job_tap']}")
    d = c["detail"]
    chk(d["open"] and d["kind"] == "node" and d["title"] == "node1", f"tap did not open the node sheet on node1: {d['open']} {d['kind']} {d['title']}")
    chk(c["inline_gone"], "the inline machine page (#cl-detail / #cl-back) is still in the page")
    chk(d["icons"] == 3, f"the machine page has {d['icons']} hardware icons, want 3")
    for part in ("Example CPU", "Example GPU", "bob"):
        chk(part in d["text"], f"the machine page lacks {part}")
    chk(d["map_shown"] != "none", "the Map is gone under the sheet (it is covered, not replaced)")
    chk(c["scroll"] is None or c["scroll_after"] == c["scroll"], f"the sheet lost its scroll over redraws: {c['scroll']} -> {c['scroll_after']}")
    chk(not c["esc"]["open"], "Escape did not close the node sheet")
    chk(c["enter"]["open"] and c["enter"]["title"] == "node2", f"Enter on a card did not open its sheet: {c['enter']['open']} {c['enter']['title']}")
    chk(not c["swipe"]["open"], "closing by " + ("the X" if wide else "a swipe down") + " failed")
    chk(c["again"]["open"] and c["again"]["title"] == "node3", f"reopening on node3: {c['again']['open']} {c['again']['title']}")
    chk(not c["back"]["open"] and c["back_cols"] == 4, f"the back button did not close the sheet: {c['back']['open']}, {c['back_cols']} columns")
    chk("cluster not reachable · last seen" in c["off"]["text"], f"no muted line when the nodes do not answer: {c['off']['text'][:80]}")
    chk(c["off"]["cols"] == 0, "columns drawn with no answer")
    chk(c["label"], "the configured cluster_label is not drawn")
    chk(c["none"] == 0, "the view shows something with no cluster_nodes configured")
    return bad
