#!/usr/bin/env python3
"""The Apps tab of the Rust page against Python's, side by side (plan/specs/apps_core.md, Done).

    COMPAT_PY_ROOT=<Python workstation repo> apps_compare.py --job PATH_TO_JOB_BINARY --out DIR [--apps-json FILE]

Both servers run on fixture state (compat/http/make_fixture_state.py), each in its own scratch folder, with the same apps.json
(default: the Python repo's own). Python runs from a clone of its repo at HEAD, inside capture_http's private mount namespace; the
Rust server is `job serve` with JOB_APPS_JSON, JOB_BACKEND=posix and no folder apps. Each page is opened at 390 px, the Apps tab
tapped, and DIR gets python.png, rust.png, side_by_side.png (whole screens: Python also has the call, model and bell buttons, which are separate apps here),
the `#appgrid` alone as python_tiles.png, rust_tiles.png, side_by_side_tiles.png and diff.png (the pixels compared). The report (JSON on stdout) holds: the tile markup of
both (`#appgrid`, with the server-made preview URLs and slugs normalised), whether it is identical, the number of differing
pixels, and each tile's name, group and open mode. Exit 0 when the tile markup is identical and no more than 0.5 % of the pixels
differ.  Needs a Python with playwright and PIL (PAGE_TEST_PYTHON), and the libraries run_smoke.sh names.
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "http"))
import capture_http as ch  # noqa: E402
import make_fixture_state  # noqa: E402

W, H = 390, 844


def shoot(base, out, settle=4000):
    from playwright.sync_api import sync_playwright
    with sync_playwright() as p:
        br = p.chromium.launch()
        pg = br.new_context(viewport={"width": W, "height": H}, device_scale_factor=2).new_page()
        errors = []
        pg.on("pageerror", lambda e: errors.append(str(e)))
        pg.goto(base + "/", wait_until="load")
        pg.wait_for_timeout(2000)
        pg.click('.tab[data-go="apps"]')
        pg.wait_for_timeout(settle)
        grid = pg.eval_on_selector("#appgrid", "e => e.innerHTML")
        tiles = pg.eval_on_selector_all("#appgrid .appt", "els => els.map(e => ({ name: e.querySelector('.appn').textContent, mode: e.dataset.av ? 'viewer' : (e.classList.contains('off') ? 'off' : 'browser') }))")
        groups = pg.eval_on_selector_all("#appgrid .appgl", "els => els.map(e => e.textContent)")
        tabs = pg.eval_on_selector_all(".tab[data-go]", "els => els.filter(e => !e.hidden).map(e => e.dataset.go)")
        pg.screenshot(path=str(out))
        pg.locator("#appgrid").screenshot(path=str(out.with_name(out.stem + "_tiles.png")))   # the tiles alone: the header differs by the voice and push buttons (separate apps)
        br.close()
    return grid, tiles, groups, tabs, errors


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--job", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--apps-json")
    a = ap.parse_args()
    from PIL import Image, ImageChops
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    tmp = Path(tempfile.mkdtemp(prefix="apps_compare_"))
    py_srv = rs_srv = None
    try:
        src = tmp / "src"
        head = ch.clone_source(src)
        apps_json = Path(a.apps_json) if a.apps_json else src / "apps.json"
        shutil.copy(apps_json, tmp / "apps.json")
        shutil.copy(tmp / "apps.json", src / "apps.json")
        # Python
        fxp = make_fixture_state.build(tmp / "fxp")
        (tmp / "p").mkdir()
        pport = ch.free_port()
        py_srv = ch.start_server(f"/usr/bin/python3 {src}/job.py serve", pport, fxp, tmp / "p", src)
        ch.wait_up(py_srv, pport)
        # Rust
        fxr = make_fixture_state.build(tmp / "fxr")
        env = dict(os.environ, HOME=str(fxr / "home"), JOBS_STATE=str(fxr / "state"), JOB_CONFIG=str(tmp / "none.toml"), JOBRS_TEST_UNITS="1", JOB_BACKUPS=str(tmp / "backups"),
                   JOB_BACKEND="posix", JOB_APPS_DIR=str(tmp / "noapps"), JOB_APPS_JSON=str(tmp / "apps.json"))
        env.update(json.loads((fxr / "env.json").read_text()))
        env["JOB_APPS_JSON"] = str(tmp / "apps.json")
        rs_srv = subprocess.Popen([a.job, "serve", "--port", "0"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        rport = int(rs_srv.stdout.readline().strip().rsplit(":", 1)[1])
        # let both finish their framing checks (a day's result is kept, so the tiles stop changing)
        for port in (pport, rport):
            t0 = time.time()
            while time.time() - t0 < 90:
                import urllib.request
                d = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/api/apps"))
                if all(t.get("embed") is not None for t in d):
                    break
                time.sleep(2)
        gp, tp, grp, tabp, errp = shoot(f"http://127.0.0.1:{pport}", out / "python.png")
        gr, tr, grr, tabr, errr = shoot(f"http://127.0.0.1:{rport}", out / "rust.png")
        ip, ir = Image.open(out / "python_tiles.png").convert("RGB"), Image.open(out / "rust_tiles.png").convert("RGB")
        if ip.size != ir.size:
            print(json.dumps({"tiles_size_differs": [ip.size, ir.size]}))
            return 1
        diff = ImageChops.difference(ip, ir)
        bbox = diff.getbbox()
        n = sum(1 for px in diff.getdata() if px != (0, 0, 0))
        total = ip.size[0] * ip.size[1]
        side = Image.new("RGB", (ip.size[0] * 2 + 20, ip.size[1]), (255, 0, 255))
        side.paste(ip, (0, 0)); side.paste(ir, (ip.size[0] + 20, 0)); side.save(out / "side_by_side_tiles.png")
        full = [Image.open(out / "python.png").convert("RGB"), Image.open(out / "rust.png").convert("RGB")]
        both = Image.new("RGB", (full[0].size[0] * 2 + 20, full[0].size[1]), (255, 0, 255)); both.paste(full[0], (0, 0)); both.paste(full[1], (full[0].size[0] + 20, 0)); both.save(out / "side_by_side.png")
        diff.point(lambda v: 255 if v else 0).save(out / "diff.png")
        rep = {"python_head": head, "tabs": {"python": tabp, "rust": tabr}, "groups": {"python": grp, "rust": grr}, "tiles_equal": tp == tr, "tiles": tr, "tile_markup_identical": gp == gr,
               "pixels_differing": n, "pixels_total": total, "share_differing": round(n / total, 5), "diff_bbox": bbox, "js_errors": {"python": errp, "rust": errr}}
        if gp != gr:
            import difflib
            rep["markup_diff"] = list(difflib.unified_diff(gp.replace("><", ">\n<").splitlines(), gr.replace("><", ">\n<").splitlines(), "python", "rust", lineterm="", n=0))[:40]
        print(json.dumps(rep, indent=1))
        return 0 if gp == gr and n / total <= 0.005 and not errp and not errr else 1
    finally:
        for s in (py_srv, rs_srv):
            if s:
                try:
                    os.killpg(s.pid, 9) if s is py_srv else s.kill()
                except ProcessLookupError:
                    pass
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
