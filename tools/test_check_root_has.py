#!/usr/bin/env python3
"""Cases of check_root_has.py, expected hits written by hand. Run: python3 tools/test_check_root_has.py"""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parent / "check_root_has.py"


def lint(files: dict[str, str]) -> tuple[int, str]:
    """Write the files into a scratch folder and run the check on it: (exit code, all output)."""
    with tempfile.TemporaryDirectory() as d:
        for name, text in files.items():
            (Path(d) / name).write_text(text)
        o = subprocess.run([sys.executable, str(TOOL), d], capture_output=True, text=True)
        return o.returncode, o.stdout + o.stderr


class RootHas(unittest.TestCase):
    def test_each_root_form_is_caught(self) -> None:
        for sel in ["html:has(a)", "body:has(a) .x", ":root:has(a)", "body.pcdown:has(section:not([hidden])) #n",
                    "html:not(.x):has(a)", "html[data-a='>']:has(a)", "body:not(:has(a))", "HTML:has(a)", "html body:has(a)",
                    ":root > body.x:has(a) p", ":is(body, .y):has(a)", ".shut, html:has(a) .v"]:
            with self.subTest(sel=sel):
                code, out = lint({"a.css": sel + " { color: red; }\n"})
                self.assertEqual(code, 1, out)

    def test_descendant_has_and_look_alikes_pass(self) -> None:
        css = """html .card:has(img) { x: 1 }
body > .a:has(b) { x: 1 }
.a:has(body) { x: 1 }
body-x:has(a), .body:has(a), #html:has(a), tbody:has(a) { x: 1 }
html.x .y:has(a) { content: "body:has(a) {" }
/* body:has(a) { } */
@media (max-width: 1px) { /* html:has(a) */ .z:has(a) { x: 1 } }
"""
        self.assertEqual(lint({"a.css": css})[0], 0, lint({"a.css": css})[1])

    def test_line_and_selector_are_named(self) -> None:
        html = "<!-- <style> -->\n<p>\n<style>\n/* two\nlines */\n@media print {\n  .a,\n  html:has(.b) .c { x: 1 }\n}\n</style>\n"
        code, out = lint({"p.html": html})
        self.assertEqual(code, 1, out)
        self.assertIn("p.html:8: html:has(.b) .c", out)

    def test_nested_ampersand_under_root(self) -> None:
        self.assertEqual(lint({"a.css": "body { &:has(a) { x: 1 } }"})[0], 1)

    def test_css_in_a_script_template(self) -> None:
        js = "const css = document.createElement(\"style\");\ncss.textContent = String.raw`\n.a { x: 1 }\nbody:has(.b) { x: 1 }`;\n"
        for name, text, line in [("i.js", js, 4), ("p.html", "<script>\n" + js + "</script>\n", 5)]:
            with self.subTest(name=name):
                code, out = lint({name: text})
                self.assertEqual(code, 1, out)
                self.assertIn(f"{name}:{line}: body:has(.b)", out)

    def test_what_cannot_be_read_fails_loudly(self) -> None:
        for files in [{}, {"a.js": "const s = document.createElement('style');\ns.textContent = build();\n"},
                      {"a.js": "head.append(document.createElement('style'));\n"},
                      {"a.js": "const s = document.createElement('style');\ns.textContent = `${x} { y: 1 }`;\n"},
                      {"p.html": "<style>\n.a { x: 1 }\n"}, {"a.css": "/* open\n.a { x: 1 }"}]:
            with self.subTest(files=files):
                code, out = lint(files)
                self.assertEqual(code, 2, out)


if __name__ == "__main__":
    unittest.main()
