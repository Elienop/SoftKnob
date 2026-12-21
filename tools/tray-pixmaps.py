#!/usr/bin/env python3
"""Regenerate app/src/tray-pixmap-<size>.argb from the two small tray icon files in packaging/.

The tray item carries these pixmaps as the picture a tray shows when the icon files are not
installed in any icon folder (see the comment at `fn icon_pixmaps` in app/src/tray.rs). Each is
a raw ARGB32 image, 4 bytes per pixel, in the byte order the StatusNotifierItem specification
asks for (alpha, red, green, blue; not premultiplied). Nothing is drawn here: the shapes are
rendered from the installed icon files, once at their own size and once at twice that.

    sizes 16 and 32   from  packaging/icons/hicolor/16x16/apps/io.github.elienop.SoftKnob-symbolic.svg
    sizes 22 and 44   from  packaging/icons/hicolor/22x22/apps/io.github.elienop.SoftKnob-symbolic.svg

A pixmap cannot follow the desktop's colour scheme the way the installed icon does, so it is
painted in the app's accent colour, a mid-tone that shows on a light panel and, more weakly, on
a dark one.

Needs `rsvg-convert` (librsvg) and Python 3; nothing else. Run it from the repository root:

    python3 tools/tray-pixmaps.py
"""
import re
import struct
import subprocess
import sys
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ICONS = ROOT / "packaging/icons/hicolor"
NAME = "io.github.elienop.SoftKnob-symbolic.svg"
ACCENT = "#B82C58"
# (cut, pixel size): the cut is the folder whose file is rendered
JOBS = [("16x16", 16), ("22x22", 22), ("16x16", 32), ("22x22", 44)]


def render(svg: str, size: int) -> bytes:
    run = subprocess.run(
        ["rsvg-convert", "--format=png", f"--width={size}", f"--height={size}"],
        input=svg.encode(), stdout=subprocess.PIPE, check=True)
    return run.stdout


def decode_png(data: bytes):
    """8-bit RGBA, not interlaced: what rsvg-convert writes. Returns (w, h, rows of RGBA bytes)."""
    assert data[:8] == b"\x89PNG\r\n\x1a\n"
    pos, idat, head = 8, b"", None
    while pos < len(data):
        (length,) = struct.unpack(">I", data[pos:pos + 4])
        kind, body = data[pos + 4:pos + 8], data[pos + 8:pos + 8 + length]
        if kind == b"IHDR":
            head = struct.unpack(">IIBBBBB", body)
        elif kind == b"IDAT":
            idat += body
        pos += 12 + length
    w, h, depth, colour, _, _, interlace = head
    assert (depth, colour, interlace) == (8, 6, 0), head
    raw, stride, rows, prev = zlib.decompress(idat), w * 4, [], bytearray(w * 4)
    for y in range(h):
        kind, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride):
            a = line[i - 4] if i >= 4 else 0
            b = prev[i]
            c = prev[i - 4] if i >= 4 else 0
            if kind == 1:
                line[i] = (line[i] + a) & 255
            elif kind == 2:
                line[i] = (line[i] + b) & 255
            elif kind == 3:
                line[i] = (line[i] + (a + b) // 2) & 255
            elif kind == 4:
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(bytes(line))
        prev = line
    return w, h, rows


def main() -> int:
    for cut, size in JOBS:
        svg = (ICONS / cut / "apps" / NAME).read_text()
        svg, hits = re.subn(r"color:#[0-9A-Fa-f]{6};", f"color:{ACCENT};", svg)
        assert hits == 1, f"{cut}: expected one colour declaration, found {hits}"
        w, h, rows = decode_png(render(svg, size))
        assert (w, h) == (size, size)
        out = bytearray()
        for row in rows:
            for i in range(0, len(row), 4):
                r, g, b, a = row[i:i + 4]
                out += bytes((a, r, g, b))
        # rsvg-convert writes straight (not premultiplied) alpha, as the specification wants
        target = ROOT / f"app/src/tray-pixmap-{size}.argb"
        target.write_bytes(out)
        print(f"{target.relative_to(ROOT)}: {size}x{size}, {len(out)} bytes, from {cut}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
