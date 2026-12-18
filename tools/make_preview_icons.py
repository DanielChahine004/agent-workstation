#!/usr/bin/env python3
"""Make assets/icons/preview-*.png from the three dashboard icons: red-tinted, with a white "P" on a red disc.
Pure standard library (zlib): decodes 8-bit RGBA non-interlaced PNG only, and fails on anything else."""
import struct, sys, zlib
from pathlib import Path

ICONS = Path(__file__).resolve().parent.parent / "assets" / "icons"
GLYPH = ["XXXX.", "X...X", "X...X", "XXXX.", "X....", "X....", "X...."]  # a 5x7 "P"


def decode(data):
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG"
    pos, idat, w = 8, b"", None
    while pos < len(data):
        n, kind = struct.unpack(">I4s", data[pos:pos + 8])
        body = data[pos + 8:pos + 8 + n]
        pos += 12 + n
        if kind == b"IHDR":
            w, h, depth, ctype, _, _, inter = struct.unpack(">IIBBBBB", body)
            assert (depth, ctype, inter) == (8, 6, 0), "need 8-bit RGBA, not interlaced"
        elif kind == b"IDAT":
            idat += body
    raw, stride, rows, prev = zlib.decompress(idat), w * 4, [], bytearray(w * 4)
    for y in range(h):
        f, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride):
            a = line[i - 4] if i >= 4 else 0
            b, c = prev[i], (prev[i - 4] if i >= 4 else 0)
            if f == 1: line[i] = (line[i] + a) & 255
            elif f == 2: line[i] = (line[i] + b) & 255
            elif f == 3: line[i] = (line[i] + (a + b) // 2) & 255
            elif f == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
            else: assert f == 0, f"bad filter {f}"
        rows.append(line)
        prev = line
    return w, h, rows


def encode(w, h, rows):
    def chunk(k, b): return struct.pack(">I", len(b)) + k + b + struct.pack(">I", zlib.crc32(k + b))
    raw = b"".join(b"\0" + bytes(r) for r in rows)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")


def make(src, dst):
    w, h, rows = decode(src.read_bytes())
    for r in rows:  # red tint: keep luminance, move it into the red channel
        for x in range(w):
            R, G, B, A = r[4 * x:4 * x + 4]
            lum = (R * 3 + G * 6 + B) // 10
            r[4 * x:4 * x + 4] = bytes([min(255, 90 + lum), lum // 3, lum // 3, A])
    cx, cy, rad = w // 2, h // 2, int(w * 0.30)
    cell = max(1, int(w * 0.34) // 7)
    gx, gy = cx - 5 * cell // 2, cy - 7 * cell // 2
    for y in range(h):
        for x in range(w):
            if (x - cx) ** 2 + (y - cy) ** 2 <= rad * rad:
                rows[y][4 * x:4 * x + 4] = bytes([200, 20, 20, 255])
    for j, line in enumerate(GLYPH):
        for i, ch in enumerate(line):
            if ch == "X":
                for y in range(gy + j * cell, gy + (j + 1) * cell):
                    for x in range(gx + i * cell, gx + (i + 1) * cell):
                        rows[y][4 * x:4 * x + 4] = bytes([255, 255, 255, 255])
    dst.write_bytes(encode(w, h, rows))


for name in ("icon-192", "icon-512", "icon-maskable-512"):
    make(ICONS / f"{name}.png", ICONS / f"preview-{name[5:]}.png")
    print("wrote", f"preview-{name[5:]}.png", file=sys.stderr)
