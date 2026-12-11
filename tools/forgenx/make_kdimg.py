#!/usr/bin/env python3
"""Builds the ForgeNX USB flash image (.kdimg) for the Avalon Nano 3S.

It starts from Karpuz Mining's release image and changes only:

  app_ubi   /mntapp/release/linux/app/mujina_display_startup.sh  (Ethernet)
            /mntapp/release/linux/app/fb_button
  data      /data/mujina-minerd
            /data/nano3s_ui
  uboot_a   the power-on picture (stock U-Boot only, via
  uboot_b   rtos_core/tools/pack_nano3s_release.py's patch_uboot)

Everything else (boot chain, kernel, rootfs, Core 1 program, BLE setup,
the data partition's empty config) is Ryan's, byte for byte.

The two UBI partitions are rebuilt with the settings ubi_reader reads from
Ryan's own (mkfs.ubifs, ubinize from mtd-utils), owners squashed to root as
in his, filled to the same length with empty erase blocks as in his. Each rebuilt partition is read
back and compared file by file, and the finished image is checked with
pack_nano3s_release.verify_release_image.

Needs: python3 with Pillow, ubi_reader (pip), mtd-utils, and root: ubi_reader
sets a file's owner before its mode, so as another user every file comes
out without its permissions (and would go back in that way).

  python3 tools/forgenx/make_kdimg.py --base nano3s-mujinakm-v5.2.0-14.kdimg \\
      --minerd out/mujina-minerd --nano3s-ui out/nano3s_ui --fb-button out/fb_button \\
      --startup deploy/mujina_display_startup.sh \\
      --splash nano3s_ui/tools/assets/forgenx-logo.png --out out/forgenx-nano3s.kdimg
"""

import argparse
import configparser
import filecmp
import hashlib
import os
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "rtos_core" / "tools"))
import pack_nano3s_release as R  # noqa: E402

KDIMG_MAGIC = 0x27CB8F93
ENTRY_TAG = 0x91DF6DA4


def read_kdimg(path):
    blob = Path(path).read_bytes()
    header = bytearray(blob[: R.KDIMG_HEADER_SIZE])
    magic, crc, _, version, count, table_crc = struct.unpack_from("<6I", header)
    if magic != KDIMG_MAGIC or version != 1 or crc != R.header_crc(header):
        raise SystemExit(f"{path}: not a Nano 3S .kdimg")
    table = blob[R.KDIMG_HEADER_SIZE : R.KDIMG_HEADER_SIZE + count * R.KDIMG_ENTRY_SIZE]
    if zlib.crc32(table) != table_crc:
        raise SystemExit(f"{path}: partition table checksum is wrong")
    parts = []
    for i in range(count):
        entry = bytearray(table[i * R.KDIMG_ENTRY_SIZE : (i + 1) * R.KDIMG_ENTRY_SIZE])
        tag, _, _, _, _, _, offset, length = struct.unpack_from("<8I", entry)
        name = entry[64:96].split(b"\0", 1)[0].decode("ascii")
        if tag != ENTRY_TAG:
            raise SystemExit(f"{path}: bad entry {i}")
        data = blob[offset : offset + length]
        if hashlib.sha256(data).digest() != entry[32:64]:
            raise SystemExit(f"{path}: {name} doesn't match its hash")
        parts.append({"name": name, "entry": entry, "data": data})
    return header, parts


def write_kdimg(header, parts, out):
    offset = R.KDIMG_HEADER_SIZE + len(parts) * R.KDIMG_ENTRY_SIZE
    table = bytearray()
    for p in parts:
        e = bytearray(p["entry"])
        tag, dest, write, erase, limit, flags, _, length = struct.unpack_from("<8I", e)
        n = len(p["data"])
        if n != length:
            write = n  # Ryan's entries all have write == length
        struct.pack_into("<8I", e, 0, tag, dest, write, erase, limit, flags, offset, n)
        e[32:64] = hashlib.sha256(p["data"]).digest()
        table += e
        offset += n
    header = bytearray(header)
    struct.pack_into("<I", header, 20, zlib.crc32(table))
    struct.pack_into("<I", header, 4, R.header_crc(header))
    with open(out, "wb") as f:
        f.write(header)
        f.write(table)
        for p in parts:
            f.write(p["data"])


def run(cmd, cwd=None):
    subprocess.run(cmd, cwd=cwd, check=True, stdout=subprocess.DEVNULL)


def volume_root(extract_dir):
    roots = [p for p in Path(extract_dir).glob("*/*") if p.is_dir()]
    if len(roots) != 1:
        raise SystemExit(f"expected one UBI volume, found {len(roots)}")
    return roots[0]


def tree(root):
    out = {}
    for dirpath, dirnames, filenames in os.walk(root):
        for name in dirnames + filenames:
            p = Path(dirpath) / name
            st = p.lstat()
            out[str(p.relative_to(root))] = (st.st_mode, st.st_size if p.is_file() else 0)
    return out


def same_files(a, b, skip=()):
    ta, tb = tree(a), tree(b)
    if ta.keys() != tb.keys():
        return f"different files: {sorted(ta.keys() ^ tb.keys())[:5]}"
    for rel, (mode, size) in ta.items():
        if rel in skip:
            continue
        if (mode, size) != tb[rel]:
            return f"{rel}: mode/size {oct(mode)}/{size} vs {oct(tb[rel][0])}/{tb[rel][1]}"
        pa = Path(a) / rel
        if pa.is_file() and not filecmp.cmp(pa, Path(b) / rel, shallow=False):
            return f"{rel}: contents differ"
    return None


def rebuild_ubi(name, data, replace, work):
    """replace: {relative path in the volume: source file}. Returns new bytes."""
    w = Path(work) / name
    w.mkdir()
    src = w / "orig.ubi"
    src.write_bytes(data)
    run(["ubireader_utils_info", "-o", str(w / "info"), str(src)])
    scripts = list((w / "info").rglob("create_ubi_*.sh"))
    inis = list((w / "info").rglob("*.ini"))
    if len(scripts) != 1 or len(inis) != 1:
        raise SystemExit(f"{name}: unexpected UBI layout")
    lines = [l for l in scripts[0].read_text().splitlines() if l.strip() and not l.startswith("#")]
    mkfs = shlex.split(next(l for l in lines if "mkfs.ubifs" in l))
    ubinize = shlex.split(next(l for l in lines if "ubinize" in l))
    ini = configparser.ConfigParser()
    ini.read(inis[0])
    if len(ini.sections()) != 1:
        raise SystemExit(f"{name}: expected one UBI volume")
    vol = ini[ini.sections()[0]]

    run(["ubireader_extract_files", "-k", "-o", str(w / "orig"), str(src)])
    orig_root = volume_root(w / "orig")
    # Ryan's files must have come out with their own modes (executables 755).
    if not any(os.stat(orig_root / rel).st_mode & 0o111 for rel in replace):
        raise SystemExit(f"{name}: extracted files lost their permissions (not run as root?)")
    new_root = w / "root"
    shutil.copytree(orig_root, new_root, symlinks=True)
    for rel, source in replace.items():
        target = new_root / rel
        if not target.is_file():
            raise SystemExit(f"{name}: {rel} isn't in the base image (has its layout changed?)")
        shutil.copyfile(source, target)
        os.chmod(target, 0o755)

    # mkfs.ubifs with ubi_reader's settings, our tree, owners squashed to root.
    i = mkfs.index("-r")
    mkfs[i + 1] = str(new_root)
    fs = w / "new.ubifs"
    mkfs[-1] = str(fs)
    run([Path(mkfs[0]).name] + ["-U"] + mkfs[1:])

    vol["image"] = str(fs)
    if vol.get("vol_flags") == "autoresize":
        vol.pop("vol_size", None)  # grows to the partition on first attach
    elif vol.get("vol_flags") == "0":
        vol.pop("vol_flags")  # ubi_reader's "no flags"; ubinize wants it left out
    new_ini = w / "new.ini"
    with open(new_ini, "w") as f:
        ini.write(f)
    i = ubinize.index("-o")
    out = w / "new.ubi"
    ubinize[i + 1] = str(out)
    ubinize[-1] = str(new_ini)
    run([Path(ubinize[0]).name] + ubinize[1:])

    new = out.read_bytes()
    if len(new) > len(data):
        raise SystemExit(f"{name}: rebuilt partition is {len(new)} bytes, more than Ryan's {len(data)}")
    # Fill the rest with empty erase blocks as Ryan's image has them: the
    # erase-counter header (as ubinize wrote it) and 0xFF after it, so no
    # raw 0xFF pages get programmed into NAND.
    peb = int(ubinize[ubinize.index("-p") + 1])
    if len(new) % peb or len(data) % peb or new[:4] != b"UBI#":
        raise SystemExit(f"{name}: unexpected UBI block size")
    empty = new[:64] + b"\xff" * (peb - 64)
    new += empty * ((len(data) - len(new)) // peb)

    # Read it back: every file as we meant it, and nothing else changed.
    check = w / "check.ubi"
    check.write_bytes(new)
    run(["ubireader_extract_files", "-k", "-o", str(w / "back"), str(check)])
    back_root = volume_root(w / "back")
    problem = same_files(new_root, back_root)
    if problem:
        raise SystemExit(f"{name}: read-back differs: {problem}")
    problem = same_files(orig_root, back_root, skip=set(replace))
    if problem:
        raise SystemExit(f"{name}: unexpected change: {problem}")
    print(f"  {name}: rebuilt, {len(replace)} files replaced, read back OK")
    return new


def splash_pixels(png):
    from PIL import Image

    with Image.open(png) as im:
        im = im.convert("RGBA")
        if im.size != R.SCREEN_SIZE:
            raise SystemExit(f"{png} must be {R.SCREEN_SIZE[0]}x{R.SCREEN_SIZE[1]}")
        flat = Image.new("RGBA", im.size, (0, 0, 0, 255))
        flat.alpha_composite(im)
        raw = flat.convert("RGB").tobytes()
    return b"".join(
        struct.pack(">H", (raw[i] >> 3) << 11 | (raw[i + 1] >> 2) << 5 | (raw[i + 2] >> 3))
        for i in range(0, len(raw), 3)
    )


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--base", required=True, help="Karpuz Mining's release .kdimg")
    ap.add_argument("--minerd", required=True)
    ap.add_argument("--nano3s-ui", required=True)
    ap.add_argument("--fb-button", required=True)
    ap.add_argument("--startup", required=True, help="mujina_display_startup.sh")
    ap.add_argument("--splash", required=True, help="240x240 power-on picture")
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    if os.geteuid() != 0:
        raise SystemExit("run as root (sudo): ubi_reader only keeps file permissions as root")

    header, parts = read_kdimg(a.base)
    byname = {p["name"]: p for p in parts}
    for need in ("app_ubi", "data", *R.UBOOT_SLOTS):
        if need not in byname:
            raise SystemExit(f"{a.base}: no {need} partition")

    with tempfile.TemporaryDirectory() as work:
        print("Rebuilding partitions:")
        byname["app_ubi"]["data"] = rebuild_ubi(
            "app_ubi",
            byname["app_ubi"]["data"],
            {
                "release/linux/app/mujina_display_startup.sh": a.startup,
                "release/linux/app/fb_button": a.fb_button,
            },
            work,
        )
        byname["data"]["data"] = rebuild_ubi(
            "data",
            byname["data"]["data"],
            {"mujina-minerd": a.minerd, "nano3s_ui": a.nano3s_ui},
            work,
        )
        pixels = splash_pixels(a.splash)
        for slot in R.UBOOT_SLOTS:
            byname[slot]["data"] = R.patch_uboot(byname[slot]["data"], pixels, slot)
            print(f"  {slot}: power-on picture replaced")

    write_kdimg(header, parts, a.out)
    hashes = {n: hashlib.sha256(byname[n]["data"]).digest() for n in ("app_ubi", "data", *R.UBOOT_SLOTS)}
    R.verify_release_image(Path(a.out), hashes)
    # The parts we didn't touch are Ryan's, byte for byte.
    _, check = read_kdimg(a.out)
    _, base = read_kdimg(a.base)
    for b, c in zip(base, check):
        if b["name"] not in hashes and b["data"] != c["data"]:
            raise SystemExit(f"{b['name']} changed but shouldn't have")
    print(f"Wrote {a.out} ({Path(a.out).stat().st_size} bytes), verified")


if __name__ == "__main__":
    main()
