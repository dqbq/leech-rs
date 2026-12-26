#!/usr/bin/env python3
"""Generate the Leech app icon PNGs (stdlib only, no PIL).

Draws the same blood drop the app paints (the cubic-Bezier outline
of `drop_outline` in src/engine/material.rs, wine gradient of
`paint_drop` in src/engine/render.rs) on the near-black rounded
square of the window background, and writes every `.iconset` size
so the release workflow can run `iconutil -c icns` on the result.

Usage: make_icon.py OUTPUT_DIR
Writes icon_16x16.png ... icon_512x512@2x.png into OUTPUT_DIR.
Rendering is scanline fill at 2x supersampling for the 1024 master,
then exact box downsampling, so small sizes stay smooth.
"""

import struct
import sys
import zlib
from pathlib import Path

# Palette from src/engine/material.rs / render.rs paint_drop.
BG_TOP = (0x2A, 0x21, 0x23)      # LIFTED_HEX
BG_BOTTOM = (0x0B, 0x08, 0x09)   # BG_HEX
WINE_TOP = (0xF0, 0x22, 0x3C)    # liquid surface
WINE_BOTTOM = (0x3D, 0x02, 0x09)  # sunk wine
FACE = (0xFF, 0x7A, 0x6A)        # band under the surface
RIM = (0xD8, 0x45, 0x5A)
HIGHLIGHT = (0xFF, 0xC9, 0xC4)

MASTER = 1024
SS = 2  # supersampling factor for the master render


def drop_outline(width, height):
    """Same four cubic Beziers as material::drop_outline."""
    w, h = float(width), float(height)
    tip = (w * 0.5, 0.0)
    right = (w, h * 0.68)
    bottom = (w * 0.5, h)
    left = (0.0, h * 0.68)
    segments = [
        (tip, (w * 0.56, h * 0.30), (w * 0.98, h * 0.44), right),
        (right, (w * 1.0, h * 0.90), (w * 0.78, h), bottom),
        (bottom, (w * 0.22, h), (0.0, h * 0.90), left),
        (left, (w * 0.02, h * 0.44), (w * 0.44, h * 0.30), tip),
    ]
    points = []
    for p0, p1, p2, p3 in segments:
        for step in range(48):
            t = step / 48.0
            u = 1.0 - t
            points.append((
                u**3 * p0[0] + 3 * u * u * t * p1[0]
                + 3 * u * t * t * p2[0] + t**3 * p3[0],
                u**3 * p0[1] + 3 * u * u * t * p1[1]
                + 3 * u * t * t * p2[1] + t**3 * p3[1],
            ))
    return points


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def blend(base, over, alpha):
    return tuple(round(base[i] + (over[i] - base[i]) * alpha) for i in range(3))


def row_spans(polygon, y):
    """Sorted x intersections of polygon edges with scanline y."""
    xs = []
    n = len(polygon)
    for i in range(n):
        x0, y0 = polygon[i]
        x1, y1 = polygon[(i + 1) % n]
        if (y0 <= y < y1) or (y1 <= y < y0):
            xs.append(x0 + (y - y0) * (x1 - x0) / (y1 - y0))
    xs.sort()
    return [(xs[i], xs[i + 1]) for i in range(0, len(xs) - 1, 2)]


def render_master():
    """RGBA rows at MASTER*SS, drop centred with icon padding."""
    size = MASTER * SS
    # macOS icon grid: artwork inset ~10% with ~22% corner radius.
    inset = size * 0.10
    radius = size * 0.225
    # Drop box: taller than wide, as the in-app logo (30x34 header).
    drop_h = size * 0.68
    drop_w = drop_h * 0.74
    drop_x = (size - drop_w) / 2.0
    drop_y = (size - drop_h) / 2.0
    polygon = [(drop_x + x, drop_y + y) for x, y in drop_outline(drop_w, drop_h)]
    # Highlight ellipse, upper-left shoulder of the belly.
    hl_cx, hl_cy = drop_x + drop_w * 0.34, drop_y + drop_h * 0.58
    hl_rx, hl_ry = drop_w * 0.09, drop_h * 0.15

    rows = []
    for py in range(size):
        y = py + 0.5
        v = py / size
        bg = lerp(BG_TOP, BG_BOTTOM, v)
        # Rounded-square horizontal span for this row.
        if inset <= y <= size - inset:
            dy = min(y - inset, size - inset - y)
            if dy >= radius:
                x_lo, x_hi = inset, size - inset
            else:
                dx = radius - (radius * radius - (radius - dy) ** 2) ** 0.5
                x_lo, x_hi = inset + dx, size - inset - dx
        else:
            x_lo = x_hi = -1.0
        spans = row_spans(polygon, y) if drop_y <= y <= drop_y + drop_h else []
        dv = (y - drop_y) / drop_h if drop_h else 0.0
        wine = lerp(WINE_TOP, WINE_BOTTOM, min(max(dv, 0.0), 1.0) ** 0.6)
        if 0.0 <= dv < 0.08:
            wine = blend(wine, FACE, (1.0 - dv / 0.08) * 0.45)
        row = bytearray(size * 4)
        for px in range(size):
            x = px + 0.5
            if not (x_lo <= x <= x_hi):
                continue  # transparent outside the rounded square
            color = bg
            for a, b in spans:
                if a <= x <= b:
                    color = wine
                    edge = min(x - a, b - x)
                    if edge < size * 0.004:
                        color = blend(color, RIM, 0.55)
                    # Soft shoulder highlight inside the drop.
                    d = ((x - hl_cx) / hl_rx) ** 2 + ((y - hl_cy) / hl_ry) ** 2
                    if d < 1.0:
                        color = blend(color, HIGHLIGHT, 0.18 * (1.0 - d))
                    break
            o = px * 4
            row[o:o + 4] = bytes((*color, 255))
        rows.append(bytes(row))
    return rows


def downsample(rows, factor):
    """Exact box downsample by an integer factor (premultiplied-safe:
    alpha is 0 or 255 in the master, averaged like the colours)."""
    size = len(rows)
    out_size = size // factor
    out = []
    area = factor * factor
    for oy in range(out_size):
        row = bytearray(out_size * 4)
        for ox in range(out_size):
            acc = [0, 0, 0, 0]
            for dy in range(factor):
                src = rows[oy * factor + dy]
                base = ox * factor * 4
                for dx in range(factor):
                    o = base + dx * 4
                    acc[0] += src[o]
                    acc[1] += src[o + 1]
                    acc[2] += src[o + 2]
                    acc[3] += src[o + 3]
            o = ox * 4
            for c in range(4):
                row[o + c] = acc[c] // area
        out.append(bytes(row))
    return out


def write_png(path, rows):
    size = len(rows)
    raw = b"".join(b"\x00" + row for row in rows)

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(
            ">I", zlib.crc32(body) & 0xFFFFFFFF)

    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )
    path.write_bytes(png)


def main(argv):
    if len(argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    out_dir = Path(argv[1])
    out_dir.mkdir(parents=True, exist_ok=True)
    # levels[pixels] = rows; master is MASTER*SS, halve down to 16.
    levels = {}
    rows = render_master()
    levels[len(rows)] = rows
    while len(rows) > 16:
        rows = downsample(rows, 2)
        levels[len(rows)] = rows
    # iconutil iconset naming: points @1x and @2x.
    for points in (16, 32, 128, 256, 512):
        write_png(out_dir / f"icon_{points}x{points}.png", levels[points])
        write_png(out_dir / f"icon_{points}x{points}@2x.png", levels[points * 2])
    print(f"iconset written to {out_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
