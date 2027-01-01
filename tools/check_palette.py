#!/usr/bin/env python3
"""No colour the page gives to one of our own sessions, projects or jobs looks like grey, which on the Map means other people's
use, outside the manager or unknown. Reads web/index.html (or the file given), in the light and both dark blocks.

Measure: OKLab (B. Ottosson, 2020). Each colour of --a0..--a7, --s1..--s8 and --ours (a job with no session or project named)
needs a chroma of at least MIN_CHROMA and a distance (Delta E OK) of at least MIN_APART from every neutral of its theme;
--ours is also at least MIN_APART from every session and project colour, so it reads as none of them. Neutrals:
--faint, --muted, and the other-users colour of the cluster drawing (--ink 38% mixed into --panel in sRGB, web/map.js .cl-oth).

    check_palette.py [INDEX_HTML]
"""
import math, re, sys
from pathlib import Path

MIN_CHROMA = 0.08
MIN_APART = 0.10
OWN = [f"--a{i}" for i in range(8)] + [f"--s{i}" for i in range(1, 9)] + ["--ours"]
OTHERS_INK = 0.38


def lin(c: float) -> float:
    return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4


def oklab_rgb(r: float, g: float, b: float) -> tuple[float, float, float]:
    r, g, b = lin(r), lin(g), lin(b)
    l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b) ** (1 / 3)
    m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b) ** (1 / 3)
    s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b) ** (1 / 3)
    return (0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
            1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
            0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s)


def hex_rgb(v: str) -> tuple[float, float, float]:
    m = re.fullmatch(r"#([0-9a-fA-F]{6})", v)
    if not m:
        raise SystemExit(f"check_palette: not a #rrggbb colour: {v!r}")
    return tuple(int(m[1][i:i + 2], 16) / 255 for i in (0, 2, 4))


def painted(l: float, a: float, b: float) -> tuple[float, float, float]:
    """The colour a screen paints for this OKLab value: each sRGB channel clipped to what sRGB holds."""
    x = (l + 0.3963377774 * a + 0.2158037573 * b) ** 3
    y = (l - 0.1055613458 * a - 0.0638541728 * b) ** 3
    z = (l - 0.0894841775 * a - 1.2914855480 * b) ** 3
    rgb = (4.0767416621 * x - 3.3077115913 * y + 0.2309699292 * z,
           -1.2684380046 * x + 2.6097574011 * y - 0.3413193965 * z,
           -0.0041960863 * x - 0.7034186147 * y + 1.7076147010 * z)
    return oklab_rgb(*(c * 12.92 if c <= 0.0031308 else 1.055 * c ** (1 / 2.4) - 0.055 for c in (min(1.0, max(0.0, c)) for c in rgb)))


def oklab(v: str) -> tuple[float, float, float]:
    m = re.fullmatch(r"oklch\(([\d.]+) ([\d.]+) ([\d.]+)\)", v)
    if m:
        l, c, h = float(m[1]), float(m[2]), math.radians(float(m[3]))
        return painted(l, c * math.cos(h), c * math.sin(h))
    return oklab_rgb(*hex_rgb(v))


def themes(html: str) -> dict[str, dict[str, str]]:
    """The three colour blocks of the page's CSS, each over the light one: {theme: {variable: value}}."""
    heads = {"light": r"^:root \{", "dark (system)": r'^@media \(prefers-color-scheme: dark\) \{ :root:not\(\[data-theme="light"\]\) \{',
             "dark (chosen)": r'^:root\[data-theme="dark"\] \{'}
    out: dict[str, dict[str, str]] = {}
    for name, head in heads.items():
        m = re.search(head + r"([^}]*)\}", html, re.M)
        if not m:
            raise SystemExit(f"check_palette: no {name} colour block in the page")
        out[name] = dict(out.get("light", {}), **{k: v.strip() for k, v in re.findall(r"(--[\w-]+):\s*([^;}]+)", m[1])})
    return out


def faults(html: str) -> list[str]:
    bad = []
    for theme, v in themes(html).items():
        missing = [k for k in OWN + ["--faint", "--muted", "--ink", "--panel"] if k not in v]
        if missing:
            raise SystemExit(f"check_palette: {theme} lacks {', '.join(missing)}")
        mix = [OTHERS_INK * i + (1 - OTHERS_INK) * p for i, p in zip(hex_rgb(v["--ink"]), hex_rgb(v["--panel"]))]
        neutrals = {"--faint": oklab(v["--faint"]), "--muted": oklab(v["--muted"]), "other users": oklab_rgb(*mix)}
        for k in OWN:
            c = oklab(v[k])
            chroma = math.hypot(c[1], c[2])
            if chroma < MIN_CHROMA:
                bad.append(f"{theme}: {k} {v[k]} is near grey (chroma {chroma:.3f} < {MIN_CHROMA})")
            for name, n in (neutrals | ({o: oklab(v[o]) for o in OWN if o != k} if k == "--ours" else {})).items():
                d = math.dist(c, n)
                if d < MIN_APART:
                    bad.append(f"{theme}: {k} {v[k]} is too close to {name} (Delta E {d:.3f} < {MIN_APART})")
    return bad


def main() -> None:
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[1] / "web" / "index.html"
    bad = faults(path.read_text())
    for b in bad:
        print(b)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
