#!/usr/bin/env python3
"""
Packs mujina-minerd and/or the harness binary into one file for
POST /api/v0/firmware/bundle -- applies both in a single reboot instead
of uploading each separately (which reboots once per upload).

Format (see post_firmware_bundle's parser in mujina-miner/src/api/v0.rs):
    8 bytes   magic "MJBUNDL1"
    4 bytes   mujina-minerd section length, little-endian (0 = omitted)
    N bytes   mujina-minerd binary (if length > 0)
    4 bytes   harness section length, little-endian (0 = omitted)
    M bytes   harness binary (if length > 0)

Usage:
    python pack_firmware_bundle.py --out bundle.bin \
        --mujina-minerd ../../target/riscv64gc-unknown-linux-gnu/release/mujina-minerd.stripped \
        --harness mujina_test_harness

Either --mujina-minerd or --harness may be omitted (but not both) to
build a bundle that only touches one binary while still going through
the single-reboot bundle endpoint.

ForgeNX build: --nano3s-ui and --fb-button add the screen and front-button
programs. A bundle with either of them is written as "MJBUNDL2" (four
sections: mujina-minerd, harness, nano3s_ui, fb_button), which only a
miner already running the ForgeNX build accepts. Without them the bundle
stays "MJBUNDL1", which every Mujina build accepts.

Then upload it:
    curl -X POST --data-binary @bundle.bin \
        -H "Content-Type: application/octet-stream" \
        http://<device>/api/v0/firmware/bundle
"""
import argparse
import struct
import sys

MAGIC = b"MJBUNDL1"
MAGIC_V2 = b"MJBUNDL2"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="Output bundle file path")
    ap.add_argument("--mujina-minerd", metavar="PATH", help="Path to the mujina-minerd binary to include")
    ap.add_argument("--harness", metavar="PATH", help="Path to the mujina_test_harness binary to include")
    ap.add_argument("--nano3s-ui", metavar="PATH", help="Path to the nano3s_ui (screen) binary to include")
    ap.add_argument("--fb-button", metavar="PATH", help="Path to the fb_button (front button) binary to include")
    args = ap.parse_args()

    sections = [
        ("mujina-minerd", args.mujina_minerd),
        ("harness", args.harness),
        ("nano3s_ui", args.nano3s_ui),
        ("fb_button", args.fb_button),
    ]
    if not any(path for _, path in sections):
        print("error: need at least one of --mujina-minerd / --harness / --nano3s-ui / --fb-button", file=sys.stderr)
        sys.exit(1)

    v2 = bool(args.nano3s_ui or args.fb_button)
    if not v2:
        sections = sections[:2]

    def read_or_empty(path):
        if not path:
            return b""
        with open(path, "rb") as f:
            data = f.read()
        if data[:4] != b"\x7fELF":
            print(f"error: {path} is not an ELF binary", file=sys.stderr)
            sys.exit(1)
        return data

    blobs = [(name, read_or_empty(path)) for name, path in sections]
    magic = MAGIC_V2 if v2 else MAGIC
    with open(args.out, "wb") as f:
        f.write(magic)
        for _, data in blobs:
            f.write(struct.pack("<I", len(data)))
            f.write(data)

    total = len(magic) + sum(4 + len(data) for _, data in blobs)
    print(f"Wrote {args.out} ({total} bytes, {magic.decode()})")
    for name, data in blobs:
        if data:
            print(f"  {name + ':':15}{len(data)} bytes")


if __name__ == "__main__":
    main()
