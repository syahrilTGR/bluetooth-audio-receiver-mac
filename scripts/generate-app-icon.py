#!/usr/bin/env python3
"""Generate AppIcon.icns for BT Audio Receiver SYH.

Pure-stdlib (zlib PNG writer, no Pillow): macOS-style rounded square with
a blue gradient and the same Bluetooth-rune + sound-arcs motif as the menu
bar template icon (apps/receiver/src/tray.rs render_template_icon_rgba).
Writes an .iconset directory, then calls iconutil to build the .icns.

Usage: generate-app-icon.py <output.icns>
"""

import math
import os
import struct
import subprocess
import sys
import tempfile
import zlib

# Motif geometry in 44x44 space, mirrored from tray.rs.
RUNE = [
    (14.0, 7.0, 14.0, 37.0),
    (14.0, 7.0, 26.0, 14.5),
    (26.0, 14.5, 14.0, 22.0),
    (14.0, 22.0, 26.0, 29.5),
    (26.0, 29.5, 14.0, 37.0),
]
RUNE_HALF_WIDTH = 1.9


def dist_to_segment(px, py, ax, ay, bx, by):
    dx, dy = bx - ax, by - ay
    len_sq = dx * dx + dy * dy
    t = 0.0 if len_sq == 0 else max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / len_sq))
    cx, cy = ax + t * dx, ay + t * dy
    return math.hypot(px - cx, py - cy)


def motif_covered(x, y):
    """x, y in 44x44 motif space."""
    if any(dist_to_segment(x, y, *seg) <= RUNE_HALF_WIDTH for seg in RUNE):
        return True
    cx, cy = 27.0, 22.0
    dist = math.hypot(x - cx, y - cy)
    angle = abs(math.atan2(y - cy, x - cx))
    return angle <= 0.95 and (abs(dist - 6.0) <= 1.5 or abs(dist - 11.0) <= 1.5)


def render_rgba(size):
    """Render one square RGBA image (bytes, row-major)."""
    ss = 3 if size <= 256 else 2  # supersamples per axis
    # Rounded-square body with macOS-ish margin and corner radius.
    margin = size * 0.09
    radius = size * 0.20
    body = size - 2 * margin
    # Motif occupies the central ~62% of the body.
    motif_span = body * 0.66
    motif_origin = margin + (body - motif_span) / 2
    scale = motif_span / 44.0

    top = (10, 132, 255)     # #0A84FF
    bottom = (0, 64, 221)    # deeper blue
    fg = (255, 255, 255)

    def inside_body(x, y):
        # Rounded rect SDF test.
        cx = min(max(x, margin + radius), size - margin - radius)
        cy = min(max(y, margin + radius), size - margin - radius)
        return math.hypot(x - cx, y - cy) <= radius

    rows = []
    for py in range(size):
        row = bytearray()
        # Vertical gradient by row center.
        t = py / max(1, size - 1)
        bg = tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3))
        for px in range(size):
            body_hits = 0
            motif_hits = 0
            for sy in range(ss):
                for sx in range(ss):
                    x = px + (sx + 0.5) / ss
                    y = py + (sy + 0.5) / ss
                    if inside_body(x, y):
                        body_hits += 1
                        mx = (x - motif_origin) / scale
                        my = (y - motif_origin) / scale
                        if 0 <= mx <= 44 and 0 <= my <= 44 and motif_covered(mx, my):
                            motif_hits += 1
            total = ss * ss
            alpha = round(255 * body_hits / total)
            if body_hits == 0:
                row += b"\x00\x00\x00\x00"
                continue
            frac = motif_hits / body_hits
            rgb = tuple(round(bg[i] + (fg[i] - bg[i]) * frac) for i in range(3))
            row += bytes((*rgb, alpha))
        rows.append(bytes(row))
    return rows


def write_png(path, size, rows):
    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    raw = b"".join(b"\x00" + row for row in rows)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )
    with open(path, "wb") as fh:
        fh.write(png)


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    output = os.path.abspath(sys.argv[1])
    # Standard iconset members: (filename, pixel size).
    members = [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
        ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
        ("icon_512x512@2x.png", 1024),
    ]
    cache = {}
    with tempfile.TemporaryDirectory(prefix="bt-icon-") as tmp:
        iconset = os.path.join(tmp, "AppIcon.iconset")
        os.makedirs(iconset)
        for name, size in members:
            if size not in cache:
                cache[size] = render_rgba(size)
            write_png(os.path.join(iconset, name), size, cache[size])
        os.makedirs(os.path.dirname(output), exist_ok=True)
        subprocess.run(
            ["iconutil", "-c", "icns", iconset, "-o", output],
            check=True,
        )
    print(f"AppIcon: {output}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
