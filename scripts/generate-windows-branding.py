#!/usr/bin/env python3
"""Generate Windows branding assets (.ico and DPI-aware Inno Setup .bmp files)
from the official Resonance vector SVGs using rsvg-convert and Python stdlib.

Outputs under packaging/windows/:
  - resonance.ico              (multi-size 16/24/32/48/64/128 DIB + 256 PNG)
  - wizard-sidebar-100.bmp     (164x314, 24-bit uncompressed BMP)
  - wizard-sidebar-150.bmp     (246x471, 24-bit uncompressed BMP)
  - wizard-sidebar-200.bmp     (328x628, 24-bit uncompressed BMP)
  - wizard-small-100.bmp       (55x55,   24-bit uncompressed BMP)
  - wizard-small-150.bmp       (83x83,   24-bit uncompressed BMP)
  - wizard-small-200.bmp       (110x110, 24-bit uncompressed BMP)
"""

from pathlib import Path
import re
import struct
import subprocess
import tempfile
import zlib

ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "packaging" / "windows"
APP_ICON_SVG = ROOT / "assets" / "icons" / "resonance-app-icon.svg"
STACKED_SVG = ROOT / "assets" / "readme" / "resonance-wordmark-stacked-dark.svg"


def decode_png_rgba(png_bytes: bytes) -> tuple[int, int, bytes]:
    """Decode an 8-bit non-interlaced RGBA/RGB PNG into (width, height, rgba_bytes)."""
    if png_bytes[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("Not a PNG image")
    pos = 8
    width = height = bit_depth = color_type = 0
    idat_parts = []
    while pos < len(png_bytes):
        length = struct.unpack(">I", png_bytes[pos : pos + 4])[0]
        ctype = png_bytes[pos + 4 : pos + 8]
        data = png_bytes[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(">IIBBBBB", data)
            if bit_depth != 8 or interlace != 0 or color_type not in (2, 6):
                raise ValueError(f"Unsupported PNG format: depth={bit_depth} type={color_type} interlace={interlace}")
        elif ctype == b"IDAT":
            idat_parts.append(data)
        elif ctype == b"IEND":
            break

    bpp = 4 if color_type == 6 else 3
    stride = width * bpp
    raw = zlib.decompress(b"".join(idat_parts))
    rows = []
    prev = bytearray(stride)
    idx = 0
    for _ in range(height):
        filt = raw[idx]
        idx += 1
        cur = bytearray(raw[idx : idx + stride])
        idx += stride
        if filt == 0:
            pass
        elif filt == 1:  # Sub
            for i in range(bpp, stride):
                cur[i] = (cur[i] + cur[i - bpp]) & 0xFF
        elif filt == 2:  # Up
            for i in range(stride):
                cur[i] = (cur[i] + prev[i]) & 0xFF
        elif filt == 3:  # Average
            for i in range(stride):
                left = cur[i - bpp] if i >= bpp else 0
                cur[i] = (cur[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif filt == 4:  # Paeth
            for i in range(stride):
                a = cur[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                cur[i] = (cur[i] + pr) & 0xFF
        else:
            raise ValueError(f"Unsupported PNG filter {filt}")
        prev = cur
        if bpp == 4:
            rows.append(bytes(cur))
        else:
            rgba_row = bytearray(width * 4)
            for x in range(width):
                rgba_row[x * 4 : x * 4 + 3] = cur[x * 3 : x * 3 + 3]
                rgba_row[x * 4 + 3] = 255
            rows.append(bytes(rgba_row))
    return width, height, b"".join(rows)


def render_svg_png(svg_path: Path, width: int, height: int) -> bytes:
    res = subprocess.run(
        ["rsvg-convert", "-w", str(width), "-h", str(height), str(svg_path)],
        check=True,
        capture_output=True,
    )
    return res.stdout


def write_bmp24(path: Path, width: int, height: int, rgba: bytes, bg_rgb: tuple[int, int, int]) -> None:
    """Write an uncompressed 24-bit bottom-up Windows BMP composited over bg_rgb."""
    br, bg, bb = bg_rgb
    row_pad = (4 - (width * 3) % 4) % 4
    row_size = width * 3 + row_pad
    pixel_data = bytearray(row_size * height)

    for y in range(height):
        src_row = (height - 1 - y) * width * 4
        dst_row = y * row_size
        for x in range(width):
            sp = src_row + x * 4
            r, g, b, a = rgba[sp], rgba[sp + 1], rgba[sp + 2], rgba[sp + 3]
            if a == 255:
                or_, og, ob = r, g, b
            elif a == 0:
                or_, og, ob = br, bg, bb
            else:
                inv = 255 - a
                or_ = (r * a + br * inv + 127) // 255
                og = (g * a + bg * inv + 127) // 255
                ob = (b * a + bb * inv + 127) // 255
            dp = dst_row + x * 3
            pixel_data[dp] = ob
            pixel_data[dp + 1] = og
            pixel_data[dp + 2] = or_

    file_size = 14 + 40 + len(pixel_data)
    header = struct.pack("<2sIHHI", b"BM", file_size, 0, 0, 54)
    dib = struct.pack(
        "<IiiHHIIiiII",
        40,
        width,
        height,
        1,
        24,
        0,
        len(pixel_data),
        2835,
        2835,
        0,
        0,
    )
    path.write_bytes(header + dib + bytes(pixel_data))


def build_ico_dib_frame(width: int, height: int, rgba: bytes) -> bytes:
    """Build a 32-bit BGRA DIB + 1-bit AND mask frame for a Windows .ico entry."""
    xor_data = bytearray(width * height * 4)
    for y in range(height):
        src_row = (height - 1 - y) * width * 4
        dst_row = y * width * 4
        for x in range(width):
            sp = src_row + x * 4
            dp = dst_row + x * 4
            xor_data[dp] = rgba[sp + 2]      # B
            xor_data[dp + 1] = rgba[sp + 1]  # G
            xor_data[dp + 2] = rgba[sp]      # R
            xor_data[dp + 3] = rgba[sp + 3]  # A

    and_row_bytes = ((width + 31) // 32) * 4
    and_mask = bytearray(and_row_bytes * height)
    for y in range(height):
        src_row = (height - 1 - y) * width * 4
        dst_row = y * and_row_bytes
        for x in range(width):
            if rgba[src_row + x * 4 + 3] < 128:
                and_mask[dst_row + (x // 8)] |= 0x80 >> (x % 8)

    bih = struct.pack(
        "<IiiHHIIiiII",
        40,
        width,
        height * 2,
        1,
        32,
        0,
        len(xor_data) + len(and_mask),
        0,
        0,
        0,
        0,
    )
    return bih + bytes(xor_data) + bytes(and_mask)


def write_multi_ico(svg_path: Path, out_ico: Path) -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256]
    frames: list[tuple[int, bytes]] = []
    for sz in sizes:
        png = render_svg_png(svg_path, sz, sz)
        if sz == 256:
            frames.append((sz, png))
        else:
            w, h, rgba = decode_png_rgba(png)
            frames.append((sz, build_ico_dib_frame(w, h, rgba)))

    header = struct.pack("<HHH", 0, 1, len(frames))
    dir_entries = bytearray()
    offset = 6 + 16 * len(frames)
    for sz, payload in frames:
        dim = 0 if sz == 256 else sz
        dir_entries.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
        offset += len(payload)

    out_ico.write_bytes(header + bytes(dir_entries) + b"".join(p for _, p in frames))


def build_sidebar_svg() -> str:
    """Compose a 328x628 dark obsidian Inno Setup wizard sidebar SVG using the official Resonance stacked emblem/wordmark."""
    stacked = STACKED_SVG.read_text(encoding="utf-8")
    defs_match = re.search(r"<defs>(.*?)</defs>", stacked, re.S)
    emblem_match = re.search(r"(<g id=\"emblem\".*</g>\s*<g id=\"layer-wordmark\".*</g>)", stacked, re.S)
    if not defs_match or not emblem_match:
        raise RuntimeError("Could not extract vector layers from stacked wordmark SVG")

    return f"""<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 328 628" fill="none">
  <defs>
    {defs_match.group(1)}
    <linearGradient id="bg-grad" x1="0" y1="0" x2="328" y2="628" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#0A0C12"/>
      <stop offset="52%" stop-color="#111625"/>
      <stop offset="100%" stop-color="#090B10"/>
    </linearGradient>
    <radialGradient id="glow-blue" cx="164" cy="210" r="185" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#3B82F6" stop-opacity="0.22"/>
      <stop offset="60%" stop-color="#22D3EE" stop-opacity="0.06"/>
      <stop offset="100%" stop-color="#090B10" stop-opacity="0"/>
    </radialGradient>
    <radialGradient id="glow-amber" cx="240" cy="140" r="110" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#F59E0B" stop-opacity="0.12"/>
      <stop offset="100%" stop-color="#090B10" stop-opacity="0"/>
    </radialGradient>
    <linearGradient id="accent-bar" x1="40" y1="0" x2="288" y2="0" gradientUnits="userSpaceOnUse">
      <stop offset="0%" stop-color="#6366F1"/>
      <stop offset="45%" stop-color="#3B82F6"/>
      <stop offset="80%" stop-color="#22D3EE"/>
      <stop offset="100%" stop-color="#F59E0B"/>
    </linearGradient>
  </defs>

  <rect width="328" height="628" fill="url(#bg-grad)"/>
  <rect width="328" height="628" fill="url(#glow-blue)"/>
  <rect width="328" height="628" fill="url(#glow-amber)"/>

  <!-- Subtle architectural grid rings -->
  <circle cx="164" cy="216" r="144" stroke="#3B82F6" stroke-opacity="0.09" stroke-width="1"/>
  <circle cx="164" cy="216" r="176" stroke="#22D3EE" stroke-opacity="0.05" stroke-width="1"/>

  <!-- Official Resonance stacked emblem + vector wordmark -->
  <g transform="translate(26, 126) scale(0.405)">
    {emblem_match.group(1)}
  </g>

  <!-- Subtle accent divider & footer tagline marks -->
  <rect x="44" y="424" width="240" height="2" rx="1" fill="url(#accent-bar)" opacity="0.85"/>

  <!-- Minimalist waveform motif near bottom -->
  <path d="M 44 562 L 106 562 L 118 544 L 132 580 L 148 528 L 164 590 L 178 546 L 190 562 L 284 562"
        stroke="url(#accent-bar)" stroke-width="2.2" stroke-opacity="0.45" stroke-linejoin="round" stroke-linecap="round"/>

  <!-- Right hairline edge -->
  <line x1="327.5" y1="0" x2="327.5" y2="628" stroke="#FFFFFF" stroke-opacity="0.08" stroke-width="1"/>
</svg>
"""


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)

    write_multi_ico(APP_ICON_SVG, OUT_DIR / "resonance.ico")

    # DPI-aware Inno Setup wizard sidebar images (100%, 150%, 200%)
    with tempfile.TemporaryDirectory() as tmpdir:
        sidebar_svg = Path(tmpdir) / "wizard-sidebar.svg"
        sidebar_svg.write_text(build_sidebar_svg(), encoding="utf-8")
        for scale, (w, h) in [("100", (164, 314)), ("150", (246, 471)), ("200", (328, 628))]:
            png = render_svg_png(sidebar_svg, w, h)
            pw, ph, rgba = decode_png_rgba(png)
            write_bmp24(OUT_DIR / f"wizard-sidebar-{scale}.bmp", pw, ph, rgba, (10, 12, 18))

    # DPI-aware Inno Setup wizard small header icons (100%, 150%, 200%) on clean white header
    for scale, sz in [("100", 55), ("150", 83), ("200", 110)]:
        png = render_svg_png(APP_ICON_SVG, sz, sz)
        pw, ph, rgba = decode_png_rgba(png)
        write_bmp24(OUT_DIR / f"wizard-small-{scale}.bmp", pw, ph, rgba, (255, 255, 255))

    print(f"Generated Windows branding assets in {OUT_DIR}:")
    for p in sorted(OUT_DIR.glob("*")):
        if p.suffix in (".ico", ".bmp"):
            print(f"  {p.name:26s} {p.stat().st_size:>8d} bytes")


if __name__ == "__main__":
    main()
