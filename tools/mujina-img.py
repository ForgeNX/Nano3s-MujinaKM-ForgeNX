#!/usr/bin/env python3
"""Convert a PNG/JPEG into an MJIMG001 container for PUT /api/v0/display/image.

Usage:
  mujina-img.py in.png out.mjimg [--no-zlib] [--zoom 1.0] [--pan-x 0] [--pan-y 0]
  curl -X PUT --data-binary @out.mjimg http://<nano>/api/v0/display/image

Needs Pillow (pip install pillow). The dashboard does the same conversion in
the browser and needs nothing installed.
"""
import argparse
import struct
import sys
import zlib

MAGIC = b"MJIMG001"
W = H = 240
FRAME_BYTES = W * H * 2
MAX_CONTAINER = 120 * 1024


def to_rgb565_le(img):
    px = img.convert("RGB").tobytes()
    out = bytearray(FRAME_BYTES)
    for i in range(W * H):
        r, g, b = px[3 * i], px[3 * i + 1], px[3 * i + 2]
        v = ((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)
        out[2 * i] = v & 0xFF
        out[2 * i + 1] = v >> 8
    return bytes(out)


def fit(img, zoom, pan_x, pan_y):
    from PIL import Image
    scale = max(W / img.width, H / img.height) * zoom
    nw, nh = max(1, round(img.width * scale)), max(1, round(img.height * scale))
    resized = img.convert("RGB").resize((nw, nh), Image.LANCZOS)
    canvas = Image.new("RGB", (W, H), (0, 0, 0))
    canvas.paste(resized, (int((W - nw) / 2 + pan_x), int((H - nh) / 2 + pan_y)))
    return canvas


def pack(frame, use_zlib=True):
    payload, fmt = frame, 1
    if use_zlib:
        z = zlib.compress(frame, 9)
        if len(z) < len(frame):
            payload, fmt = z, 2
    crc = zlib.crc32(frame) & 0xFFFFFFFF
    return MAGIC + struct.pack("<HHHII", W, H, fmt, len(payload), crc) + payload


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("input")
    ap.add_argument("output")
    ap.add_argument("--no-zlib", action="store_true")
    ap.add_argument("--zoom", type=float, default=1.0)
    ap.add_argument("--pan-x", type=float, default=0)
    ap.add_argument("--pan-y", type=float, default=0)
    a = ap.parse_args()
    try:
        from PIL import Image
    except ImportError:
        sys.exit("Pillow is required: pip install pillow")
    img = Image.open(a.input)
    frame = to_rgb565_le(fit(img, a.zoom, a.pan_x, a.pan_y))
    c = pack(frame, not a.no_zlib)
    if len(c) > MAX_CONTAINER:
        sys.exit(f"container is {len(c)} bytes, limit {MAX_CONTAINER}")
    with open(a.output, "wb") as f:
        f.write(c)
    fmt = struct.unpack_from("<H", c, 12)[0]
    print(f"wrote {a.output}: {len(c)} bytes ({'zlib' if fmt == 2 else 'raw'})")


if __name__ == "__main__":
    main()
