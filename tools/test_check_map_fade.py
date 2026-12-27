#!/usr/bin/env python3
"""Cases of check_map_fade.py, expected results written by hand. Run: python3 tools/test_check_map_fade.py"""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parent / "check_map_fade.py"
REAL = TOOL.parent.parent / "web" / "map.js"

KILL = """#sec-map .mn.ent, #sec-map .mn.ent :is(.bg, .seg, .mchair) { transition: none !important; }
#sec-map .mws.ent { transition: none !important; }
#sec-map .mn { transition: transform .5s; }
#sec-map .mn .bg { fill: red; transition: width .5s; }
"""


def script(css: str, more: str = "") -> str:
    """A script that makes one style element holding css, followed by more script."""
    return 'const css = document.createElement("style");\ncss.textContent = `\n' + css + "`;\n" + more


def lint(js: str) -> tuple[int, str]:
    """Run the check on a scratch map.js: (exit code, all output)."""
    with tempfile.TemporaryDirectory() as d:
        path = Path(d) / "map.js"
        path.write_text(js, encoding="utf-8")
        o = subprocess.run([sys.executable, str(TOOL), str(path)], capture_output=True, text=True)
        return o.returncode, o.stdout + o.stderr


class MapFade(unittest.TestCase):
    def assert_fails(self, js: str, *say: str) -> None:
        """The check exits 1 on js and its output holds every string of say."""
        code, out = lint(js)
        self.assertEqual(code, 1, out)
        for text in say:
            self.assertIn(text, out)

    def test_covered_parts_pass(self) -> None:
        css = KILL + "#sec-map .mn .seg.ov { transition: opacity 1s; }\n#sec-map .mn .other { transition: none; }\n"
        code, out = lint(script(css))
        self.assertEqual(code, 0, out)

    def test_part_missing_from_the_list(self) -> None:
        self.assert_fails(script(KILL + "#sec-map .mn .newpart { transition: opacity .3s; }\n"), "map.js:7: #sec-map .mn .newpart")

    def test_every_way_to_miss_the_list(self) -> None:
        for sel in ["#sec-map .mn rect", "#sec-map .mn .bg > path", "#sec-map .mn *", "#sec-map .mn :is(.bg, .newpart)",
                    "#sec-map .mn .x:not(.bg)", "#sec-map .newpart", "#sec-map .bg", "#sec-map .mn ~ .bg", "#sec-map .mws .fl",
                    "#sec-map .mws .bg"]:
            with self.subTest(sel=sel):
                self.assert_fails(script(KILL + sel + " { transition-duration: .3s; }\n"), sel)

    def test_universal_after_ent_or_exit(self) -> None:
        for sel in ["#sec-map .mn.ent *", "#sec-map .mws.exit *", "#sec-map .mn.ent > *", "#sec-map .mn.ent :is(*)",
                    "#sec-map .mn.exit :not(.a)", "#sec-map .ent g *"]:
            with self.subTest(sel=sel):
                self.assert_fails(script(KILL + sel + " { opacity: 0; }\n"), sel, "every element")

    def test_important_transition_beats_the_list(self) -> None:
        self.assert_fails(script(KILL + "#sec-map .mn .bg { transition: fill 1s !important; }\n"), "!important")

    def test_box_rules_must_stay(self) -> None:
        self.assert_fails(script(KILL.replace("#sec-map .mws.ent { transition: none !important; }", "")), ".mws.ent")
        self.assert_fails(script(KILL.replace("#sec-map .mn.ent, ", "")), ".mn.ent")

    def test_rules_added_to_the_css_later_are_read(self) -> None:
        self.assert_fails(script(KILL, "css.textContent += `\n#sec-map .mn .late { transition: fill 1s; }`;\n"), ".late")
        joined = 'const more = [\n  `#sec-map .mn .joined { transition: fill 1s; }`,\n].join("\\n");\ncss.textContent += more;\n'
        self.assert_fails(script(KILL, joined), "map.js:9: #sec-map .mn .joined")
        built = 'const more = [\n  `#sec-map .mn .${k} { transition: fill 1s; }`,\n].join("\\n");\ncss.textContent += more;\n'
        self.assert_fails(script(KILL, built), ".__built")

    def test_transition_set_from_script(self) -> None:
        for line in ['ne.bg.style.transition = "width 1s";', 'ne.g.style.setProperty("transition", "width 1s");',
                     'ne.g.innerHTML = `<rect style="transition: width 1s"/>`;', 'ne.g.style.transitionDuration = "1s";']:
            with self.subTest(line=line):
                self.assert_fails(script(KILL, line + "\n"), "map.js:8:")

    def test_what_cannot_be_read_fails_loudly(self) -> None:
        for js in ["", script(KILL, "css.textContent += build();\n"), script(KILL, "css.textContent += missing;\n"),
                   script(KILL + "${x} { y: 1 }\n{ {\n"), "head.append(document.createElement('style'));\n"]:
            with self.subTest(js=js):
                code, out = lint(js)
                self.assertEqual(code, 2, out)

    def test_the_real_map(self) -> None:
        js = REAL.read_text(encoding="utf-8")
        code, out = lint(js)
        self.assertEqual(code, 0, out)
        anchor = "  #sec-map .mn .bg {"
        self.assertIn(anchor, js)
        self.assert_fails(js.replace(anchor, "  #sec-map .mn .newpart { transition: opacity .3s; }\n" + anchor, 1), "#sec-map .mn .newpart")

    def test_allow_lists_are_not_stale(self) -> None:
        sys.path.insert(0, str(TOOL.parent))
        import check_map_fade
        js = REAL.read_text(encoding="utf-8")
        for entry in [*check_map_fade.OUTSIDE, *check_map_fade.INSIDE_MN, *check_map_fade.SCRIPT_SET]:
            with self.subTest(entry=entry):
                self.assertIn(entry, js)


if __name__ == "__main__":
    unittest.main()
