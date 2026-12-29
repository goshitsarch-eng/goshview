#!/usr/bin/env python3
"""Makes the PNG, .ico and .icns files of packaging/icon from its two drawings.

Needs ImageMagick with librsvg. The results are committed, so that building
goshview needs neither.
"""

import pathlib
import struct
import subprocess

ICONS = pathlib.Path(__file__).resolve().parent.parent / "packaging" / "icon"
# Up to this size, the drawing with the heavier lines.
SMALL = 32


def png(size, margin):
    """The icon `size` pixels wide, `margin` of 1024 left clear on each side."""
    drawing = "goshview-small.svg" if size <= SMALL else "goshview.svg"
    extra = 1024 * margin / (1024 - 2 * margin)
    side = 1024 + 2 * extra
    svg = (ICONS / drawing).read_text().replace(
        'viewBox="0 0 1024 1024"',
        f'viewBox="{-extra} {-extra} {side} {side}" width="{size}" height="{size}"',
        1,
    )
    return subprocess.run(
        ["magick", "-background", "none", "svg:-", "-strip",
         "-define", "png:exclude-chunks=date,time", "png32:-"],
        input=svg.encode(), capture_output=True, check=True,
    ).stdout


def plain(size):
    """For Linux and Windows, where small icons use every pixel."""
    return png(size, 0 if size <= SMALL else 32)


def ico(sizes):
    """A Windows icon whose images are PNGs."""
    images = [(size, plain(size)) for size in sizes]
    offset = 6 + 16 * len(images)
    entries = b""
    for size, data in images:
        side = size % 256  # 0 stands for 256.
        entries += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    header = struct.pack("<HHH", 0, 1, len(images))
    return header + entries + b"".join(data for _, data in images)


def icns():
    """A macOS icon, on Apple's grid: 824 of 1024 is the tile."""
    types = [
        (b"icp4", 16), (b"icp5", 32), (b"ic07", 128), (b"ic08", 256),
        (b"ic09", 512), (b"ic10", 1024), (b"ic11", 32), (b"ic12", 64),
        (b"ic13", 256), (b"ic14", 512),
    ]
    body = b""
    for kind, size in types:
        data = png(size, 100)
        body += kind + struct.pack(">I", 8 + len(data)) + data
    return b"icns" + struct.pack(">I", 8 + len(body)) + body


def main():
    pngs = ICONS / "png"
    pngs.mkdir(exist_ok=True)
    for size in (16, 24, 32, 48, 64, 128, 256, 512):
        (pngs / f"{size}.png").write_bytes(plain(size))
    (ICONS / "goshview.ico").write_bytes(ico((16, 20, 24, 32, 40, 48, 64, 256)))
    (ICONS / "goshview.icns").write_bytes(icns())


if __name__ == "__main__":
    main()
