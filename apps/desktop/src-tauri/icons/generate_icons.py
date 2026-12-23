#!/usr/bin/env python3
"""Generate placeholder VirtualBurn icons (amber disc on transparent).

Pure stdlib (zlib/struct) so it runs anywhere Python 3 does:

    python3 generate_icons.py

Produces the PNG set Tauri expects, plus icon.ico (PNG-embedded, for the
Windows NSIS bundle) and icon.icns (PNG chunks, for completeness).
Replace with real artwork before release; keep the same filenames.
"""

import math
import struct
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent


def disc_pixel(x: int, y: int, size: int) -> tuple[int, int, int, int]:
    """RGBA for one pixel: an amber optical disc with a centre hole."""
    cx = cy = (size - 1) / 2.0
    dx, dy = x - cx, y - cy
    dist = math.hypot(dx, dy)
    radius = size * 0.48
    hole = size * 0.13
    hub = size * 0.20
    if dist > radius or dist < hole:
        return (0, 0, 0, 0)
    # Anti-alias the outer rim and the hole edge.
    alpha = 255
    edge = min(radius - dist, dist - hole)
    if edge < 1.0:
        alpha = max(0, min(255, int(255 * edge)))
    if dist < hub:
        # Dark hub ring around the hole.
        return (41, 36, 31, alpha)
    # Amber disc with a soft radial sheen sweeping from the top-left.
    angle = math.atan2(dy, dx)
    sheen = 0.5 + 0.5 * math.cos(angle + 2.2)
    radial = dist / radius
    r = int(217 + 38 * sheen - 30 * radial)
    g = int(119 + 39 * sheen - 18 * radial)
    b = int(6 + 14 * sheen)
    # Faint data rings.
    if int(dist / max(1.0, size * 0.045)) % 2 == 0:
        r, g, b = int(r * 0.94), int(g * 0.94), int(b * 0.94)
    return (max(0, min(255, r)), max(0, min(255, g)), max(0, min(255, b)), alpha)


def png_bytes(size: int) -> bytes:
    raw = bytearray()
    for y in range(size):
        raw.append(0)  # filter: none
        for x in range(size):
            raw.extend(disc_pixel(x, y, size))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)  # 8-bit RGBA
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )


def write_ico(path: Path, sizes: list[int]) -> None:
    """ICO container with PNG-compressed entries (valid on Windows Vista+)."""
    images = [(s, png_bytes(s)) for s in sizes]
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = len(header) + 16 * len(images)
    entries = b""
    payload = b""
    for size, data in images:
        entries += struct.pack(
            "<BBBBHHII",
            0 if size >= 256 else size,  # width byte (0 = 256)
            0 if size >= 256 else size,  # height byte
            0,  # palette colours
            0,  # reserved
            1,  # colour planes
            32,  # bits per pixel
            len(data),
            offset,
        )
        payload += data
        offset += len(data)
    path.write_bytes(header + entries + payload)


def write_icns(path: Path) -> None:
    """Minimal ICNS with PNG chunks: ic07=128, ic08=256, ic09=512."""
    chunks = b""
    for tag, size in ((b"ic07", 128), (b"ic08", 256), (b"ic09", 512)):
        data = png_bytes(size)
        chunks += tag + struct.pack(">I", len(data) + 8) + data
    path.write_bytes(b"icns" + struct.pack(">I", len(chunks) + 8) + chunks)


def main() -> None:
    pngs = {
        "32x32.png": 32,
        "128x128.png": 128,
        "128x128@2x.png": 256,
        "icon.png": 512,
    }
    for name, size in pngs.items():
        (HERE / name).write_bytes(png_bytes(size))
        print(f"wrote {name} ({size}x{size})")
    write_ico(HERE / "icon.ico", [16, 32, 48, 256])
    print("wrote icon.ico (16/32/48/256 PNG entries)")
    write_icns(HERE / "icon.icns")
    print("wrote icon.icns (128/256/512 PNG chunks)")


if __name__ == "__main__":
    main()
