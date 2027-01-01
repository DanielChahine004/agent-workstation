#!/usr/bin/env python3
"""Cases of tools/check_palette.py: the page's palette passes; a grey, a near-grey and the other-users colour in it are refused."""
import re, sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_palette import faults

PAGE = (Path(__file__).resolve().parents[1] / "web" / "index.html").read_text()


def main() -> None:
    bad = []
    if faults(PAGE):
        bad.append(f"the page's own palette is refused: {faults(PAGE)}")
    # grey (the light theme's --faint), a washed-out blue, and the dark theme's other-users colour as a session colour
    for value, why in (("#666d78", "near grey"), ("#8a97ab", "near grey"), ("#666b71", "other users")):
        page, n = re.subn(r"(--s3: )#[0-9a-f]{6}", lambda m: m[1] + value, PAGE)
        if not n or not any(why in f and "--s3" in f for f in faults(page)):
            bad.append(f"--s3: {value} is not refused as {why!r}")
    page, n = re.subn(r"(--ours: )oklch\([^)]*\)", lambda m: m[1] + "oklch(0.56 0.17 255)", PAGE, count=1)
    if not n or not any("--ours" in f and "--a0" in f for f in faults(page)):
        bad.append("--ours given the first session colour is not refused")
    for b in bad:
        print(b)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
