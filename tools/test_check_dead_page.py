#!/usr/bin/env python3
"""Cases of check_dead_page.py, expected hits written by hand. Run: python3 tools/test_check_dead_page.py"""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parent / "check_dead_page.py"


def lint(page: str, map_js: str = "", inject: str = "") -> tuple[int, str]:
    """Write a made-up page into a scratch repo and run the check on it: (exit code, all output)."""
    with tempfile.TemporaryDirectory() as d:
        (Path(d) / "web").mkdir()
        (Path(d) / "apps" / "a").mkdir(parents=True)
        (Path(d) / "web" / "index.html").write_text(page)
        (Path(d) / "web" / "map.js").write_text(map_js)
        (Path(d) / "apps" / "a" / "inject.js").write_text(inject)
        o = subprocess.run([sys.executable, str(TOOL), d], capture_output=True, text=True)
        return o.returncode, o.stdout + o.stderr


class DeadPage(unittest.TestCase):
    def test_dead_names_are_listed_with_their_lines(self) -> None:
        code, out = lint("<p>\n<script>\nfunction deadOne() { }\n  const deadTwo = () => 1;\nif (1) { let deadThree = 2 }\n</script>\n")
        self.assertEqual(code, 1, out)
        for want in ["index.html:3: deadOne", "index.html:4: deadTwo", "index.html:5: deadThree"]:
            self.assertIn(want, out)

    def test_used_names_pass(self) -> None:
        page = """<button onclick="fromAttr()">x</button>
<script>
function fromAttr() {}
function called() {}
const inMap = 1;
let inAddon = 2;
window.hook = function ownName() {};
const { destructured } = called();
const ab = 1;
</script>
"""
        code, out = lint(page, "use(inMap);\n", "use(inAddon);\n")
        self.assertEqual(code, 0, out)

    def test_dead_id_is_listed(self) -> None:
        code, out = lint('<style>\n#gone:not([hidden]) { x: 1 }\n</style><div data-id="gone"></div><script>const kept = 1; kept;</script>')
        self.assertEqual(code, 1, out)
        self.assertIn("index.html:2: #gone", out)

    def test_made_ids_and_hex_colours_pass(self) -> None:
        page = """<style>
#attr, #dot, #looked, #query, #row-7, #pre-x { color: #fff; border-color: #a0b1c2 }
a[href="#nothing"] { x: 1 }
@media (max-width: 1px) { #attr .x { color: #abcdef } }
</style>
<div id="attr"></div>
<script>
el.id = "dot";
document.getElementById("looked");
document.querySelector("#query .x");
const html = (n) => `<i id="row-${n}"></i>`;
el.id = "pre-" + html(1);
</script>
"""
        code, out = lint(page)
        self.assertEqual(code, 0, out)

    def test_css_in_an_addon_is_read(self) -> None:
        js = 'const css = document.createElement("style");\ncss.textContent = `\n#nowhere { x: 1 }`;\n'
        code, out = lint("<script>const used = 1; used;</script>", inject=js)
        self.assertEqual(code, 1, out)
        self.assertIn("inject.js:3: #nowhere", out)

    def test_nothing_to_read_fails_loudly(self) -> None:
        self.assertEqual(lint("<p></p>")[0], 2)
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(subprocess.run([sys.executable, str(TOOL), d], capture_output=True).returncode, 2)


if __name__ == "__main__":
    unittest.main()
