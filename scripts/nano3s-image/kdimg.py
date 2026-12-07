#!/usr/bin/env python3
"""Minimal Kendryte .kdimg reader/writer (format per kendryte/k230_flash_py kdimage.md).

  kdimg.py info    IMG
  kdimg.py extract IMG OUTDIR          -> OUTDIR/<NN>_<name>.bin (content only) + layout.json
  kdimg.py pack    LAYOUT.json OUT     -> rebuild from layout.json (paths relative to its dir)
"""
import hashlib, json, os, struct, sys, zlib

IMG_MAGIC = 0x27CB8F93
PART_MAGIC = 0x91DF6DA4
HDR = 512
PART = 256
ALIGN = 1  # IX and Canaan genimage images pack contents back to back


def cstr(b):
    return b.split(b"\0", 1)[0].decode("ascii", "replace")


def parse(raw):
    magic, hcrc, flag, ver, n, tcrc = struct.unpack_from("<6I", raw, 0)
    if magic != IMG_MAGIC:
        raise SystemExit(f"bad image magic {magic:#x}")
    hdr = bytearray(raw[:HDR]); struct.pack_into("<I", hdr, 4, 0)
    if zlib.crc32(hdr) & 0xFFFFFFFF != hcrc:
        raise SystemExit("header CRC mismatch")
    tbl = raw[HDR:HDR + n * PART]
    if zlib.crc32(tbl) & 0xFFFFFFFF != tcrc:
        raise SystemExit("part table CRC mismatch")
    info = dict(flag=flag, version=ver,
                image_info=cstr(raw[24:56]), chip_info=cstr(raw[56:88]), board_info=cstr(raw[88:152]))
    parts = []
    for i in range(n):
        o = HDR + i * PART
        pm, off, size, esz, msz = struct.unpack_from("<5I", raw, o)
        if pm != PART_MAGIC:
            raise SystemExit(f"bad part magic in entry {i}")
        if ver >= 2:
            pflag, = struct.unpack_from("<Q", raw, o + 20); p = o + 28
        else:
            pflag, = struct.unpack_from("<I", raw, o + 20); p = o + 24
        coff, csz = struct.unpack_from("<2I", raw, p)
        sha = raw[p + 8:p + 40]
        name = cstr(raw[p + 40:p + 72])
        content = raw[coff:coff + csz]
        ok = hashlib.sha256(content).digest() == sha
        parts.append(dict(name=name, offset=off, size=size, erase_size=esz, max_size=msz,
                          flag=pflag, content_offset=coff, content_size=csz,
                          sha256=sha.hex(), sha_ok=ok))
    return info, parts


def cmd_info(path):
    raw = open(path, "rb").read()
    info, parts = parse(raw)
    print(json.dumps(info))
    print(f"{'#':>2} {'name':14} {'flash_off':>10} {'size':>10} {'erase':>10} {'max':>10} {'content':>10} sha_ok")
    for i, p in enumerate(parts):
        print(f"{i:2} {p['name']:14} {p['offset']:#10x} {p['size']:#10x} {p['erase_size']:#10x} "
              f"{p['max_size']:#10x} {p['content_size']:10} {p['sha_ok']}")


def cmd_extract(path, outdir):
    raw = open(path, "rb").read()
    info, parts = parse(raw)
    os.makedirs(outdir, exist_ok=True)
    for i, p in enumerate(parts):
        fn = f"{i:02d}_{p['name']}.bin"
        open(os.path.join(outdir, fn), "wb").write(raw[p['content_offset']:p['content_offset'] + p['content_size']])
        p['file'] = fn
    json.dump(dict(header=info, parts=parts), open(os.path.join(outdir, "layout.json"), "w"), indent=1)
    print(f"extracted {len(parts)} parts to {outdir}")


def cmd_pack(layout_path, out):
    base = os.path.dirname(os.path.abspath(layout_path))
    lay = json.load(open(layout_path))
    h, parts = lay["header"], lay["parts"]
    ver = h["version"]
    n = len(parts)
    data_off = HDR + n * PART
    data_off = (data_off + ALIGN - 1) // ALIGN * ALIGN
    blobs, tbl = [], bytearray()
    cur = data_off
    for p in parts:
        blob = open(os.path.join(base, p["file"]), "rb").read()
        if len(blob) > p["size"]:
            raise SystemExit(f"{p['name']}: content {len(blob)} > part size {p['size']}")
        e = bytearray(PART)
        struct.pack_into("<5I", e, 0, PART_MAGIC, p["offset"], p["size"], p["erase_size"], p["max_size"])
        if ver >= 2:
            struct.pack_into("<Q", e, 20, p["flag"]); q = 28
        else:
            struct.pack_into("<I", e, 20, p["flag"]); q = 24
        struct.pack_into("<2I", e, q, cur, len(blob))
        e[q + 8:q + 40] = hashlib.sha256(blob).digest()
        nm = p["name"].encode()[:31]
        e[q + 40:q + 40 + len(nm)] = nm
        tbl += e
        blobs.append((cur, blob))
        cur = (cur + len(blob) + ALIGN - 1) // ALIGN * ALIGN
    hdr = bytearray(HDR)
    struct.pack_into("<6I", hdr, 0, IMG_MAGIC, 0, h["flag"], ver, n, zlib.crc32(tbl) & 0xFFFFFFFF)
    for o, ln, k in ((24, 32, "image_info"), (56, 32, "chip_info"), (88, 64, "board_info")):
        s = h[k].encode()[:ln - 1]; hdr[o:o + len(s)] = s
    struct.pack_into("<I", hdr, 4, zlib.crc32(hdr) & 0xFFFFFFFF)
    img = bytearray(cur)
    img[:HDR] = hdr
    img[HDR:HDR + len(tbl)] = tbl
    for o, b in blobs:
        img[o:o + len(b)] = b
    open(out, "wb").write(img)
    parse(bytes(img))  # self-check CRCs and SHAs
    print(f"wrote {out} ({len(img)} bytes)")


if __name__ == "__main__":
    a = sys.argv[1:]
    if not a:
        print(__doc__); sys.exit(2)
    {"info": lambda: cmd_info(a[1]), "extract": lambda: cmd_extract(a[1], a[2]),
     "pack": lambda: cmd_pack(a[1], a[2])}[a[0]]()
