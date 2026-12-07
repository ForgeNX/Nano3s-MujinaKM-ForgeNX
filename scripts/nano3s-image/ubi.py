#!/usr/bin/env python3
"""UBI/UBIFS helpers for Nano 3S images (SPI NAND, PEB 128 KiB, page 2 KiB).

  ubi.py pad      IN.ubi OUT.img PEBS IMAGE_SEQ   pad an ubinize image to PEBS full blocks,
                                                  each extra block an empty PEB with a valid EC header
  ubi.py verify   IMG PEBS IMAGE_SEQ VOLNAME [autoresize|fixed]
  ubi.py set-uuid UBIFS_IMG HEX32                 replace the random mkfs.ubifs UUID (reproducible builds)
  ubi.py set-times UBIFS_IMG EPOCH                set every inode atime/ctime/mtime to EPOCH (ctime cannot
                                                  be set from userspace, so mkfs.ubifs output varies per run)

Every PEB of a partition must carry a valid EC header with the same image_seq: the K230
loader writes the whole partition, so 0xFF padding would be programmed as data pages.
"""
import struct, sys, zlib

PEB = 131072
VID_OFF = 2048
DATA_OFF = 4096
UBI_EC_MAGIC = b"UBI#"
UBI_VID_MAGIC = b"UBI!"
LAYOUT_VOL_ID = 0x7FFFEFFF
UBIFS_MAGIC = 0x06101831
UBIFS_SB_NODE = 6


def ubi_crc(data):
    # Linux crc32_le seeded with 0xFFFFFFFF and no final xor (UBI_CRC32_INIT / UBIFS_CRC32_INIT)
    return (~zlib.crc32(data)) & 0xFFFFFFFF


def ec_header(image_seq, ec=0):
    h = bytearray(64)
    h[0:4] = UBI_EC_MAGIC
    h[4] = 1  # UBI_VERSION
    struct.pack_into(">QIII", h, 8, ec, VID_OFF, DATA_OFF, image_seq)
    struct.pack_into(">I", h, 60, ubi_crc(bytes(h[:60])))
    return bytes(h)


def empty_peb(image_seq):
    return ec_header(image_seq) + b"\xff" * (PEB - 64)


def check_ec(peb, idx):
    if peb[:4] != UBI_EC_MAGIC:
        raise SystemExit(f"PEB {idx}: missing UBI# EC header")
    if struct.unpack_from(">I", peb, 60)[0] != ubi_crc(peb[:60]):
        raise SystemExit(f"PEB {idx}: EC header CRC mismatch")
    return struct.unpack_from(">I", peb, 24)[0]


def pad(src, dst, pebs, seq):
    raw = open(src, "rb").read()
    if len(raw) % PEB:
        raise SystemExit("input is not a whole number of PEBs")
    have = len(raw) // PEB
    if have > pebs:
        raise SystemExit(f"UBI image needs {have} PEBs, partition has {pebs}")
    # sanity: our own EC header must match what ubinize wrote for the first PEB
    if raw[:64] != ec_header(seq):
        raise SystemExit("EC header self-check failed (ubinize -Q / -e 0 expected)")
    out = raw + empty_peb(seq) * (pebs - have)
    open(dst, "wb").write(out)
    print(f"{dst}: {have} data PEBs + {pebs - have} empty PEBs = {len(out)} bytes")


def verify(path, pebs, seq, volname, mode):
    raw = open(path, "rb").read()
    if len(raw) != pebs * PEB:
        raise SystemExit(f"{path}: size {len(raw)} != {pebs * PEB}")
    layout = []
    for i in range(pebs):
        peb = raw[i * PEB:(i + 1) * PEB]
        s = check_ec(peb, i)
        if s != seq:
            raise SystemExit(f"PEB {i}: image_seq {s:#x} != {seq:#x}")
        if peb[VID_OFF:VID_OFF + 4] == UBI_VID_MAGIC:
            vol_id = struct.unpack_from(">I", peb, VID_OFF + 8)[0]
            if vol_id == LAYOUT_VOL_ID:
                rec = peb[DATA_OFF:DATA_OFF + 172]
                reserved = struct.unpack_from(">I", rec, 0)[0]
                nlen = struct.unpack_from(">H", rec, 14)[0]
                name = rec[16:16 + nlen].decode()
                flags = rec[144]
                layout.append((i, reserved, name, flags))
    if len(layout) != 2:
        raise SystemExit(f"expected 2 layout-volume PEBs, found {len(layout)}")
    for i, reserved, name, flags in layout:
        if name != volname:
            raise SystemExit(f"volume name {name!r} != {volname!r}")
        if mode == "autoresize" and flags != 1:
            raise SystemExit(f"{name}: autoresize flag missing")
        if mode == "fixed" and flags != 0:
            raise SystemExit(f"{name}: unexpected volume flags {flags}")
    print(f"{path}: {pebs} PEBs OK, image_seq={seq:#x}, volume {volname!r} "
          f"reserved={layout[0][1]} {'autoresize' if layout[0][3] else 'fixed'}")


def set_uuid(path, hexuuid):
    img = bytearray(open(path, "rb").read())
    magic, crc, _sq, ln, ntype = struct.unpack_from("<IIQIB", img, 0)
    if magic != UBIFS_MAGIC or ntype != UBIFS_SB_NODE:
        raise SystemExit("not a UBIFS image (superblock node not at offset 0)")
    if crc != ubi_crc(bytes(img[8:ln])):
        raise SystemExit("superblock CRC self-check failed")
    img[108:124] = bytes.fromhex(hexuuid)
    struct.pack_into("<I", img, 4, ubi_crc(bytes(img[8:ln])))
    open(path, "wb").write(img)


UBIFS_LEB = 126976
UBIFS_INO_NODE, UBIFS_PAD_NODE = 0, 5


def set_times(path, epoch):
    """Walk every node of every LEB of a mkfs.ubifs image and normalise inode timestamps.

    Index nodes reference children by (lnum, offs, len) only, so rewriting inode node
    fields in place and recomputing their CRC keeps the file system consistent.
    """
    img = bytearray(open(path, "rb").read())
    if len(img) % UBIFS_LEB:
        raise SystemExit("image size is not a multiple of the LEB size")
    n = 0
    for leb in range(0, len(img), UBIFS_LEB):
        off = 0
        while off + 24 <= UBIFS_LEB:
            p = leb + off
            magic, crc, _sq, ln, ntype = struct.unpack_from("<IIQIB", img, p)
            if magic != UBIFS_MAGIC:
                break  # free space (0xFF) up to the end of this LEB
            if ln < 24 or off + ln > UBIFS_LEB or crc != ubi_crc(bytes(img[p + 8:p + ln])):
                raise SystemExit("bad node at LEB %d offset %d" % (leb // UBIFS_LEB, off))
            if ntype == UBIFS_INO_NODE:
                # atime_sec@56 ctime_sec@64 mtime_sec@72, atime_nsec@80 ctime_nsec@84 mtime_nsec@88
                struct.pack_into("<QQQIII", img, p + 56, epoch, epoch, epoch, 0, 0, 0)
                struct.pack_into("<I", img, p + 4, ubi_crc(bytes(img[p + 8:p + ln])))
                n += 1
            if ntype == UBIFS_PAD_NODE:
                ln += struct.unpack_from("<I", img, p + 24)[0]
            off += (ln + 7) & ~7
    open(path, "wb").write(img)
    print("%s: %d inode timestamps set to %d" % (path, n, epoch))


if __name__ == "__main__":
    a = sys.argv[1:]
    if not a:
        print(__doc__); sys.exit(2)
    if a[0] == "pad":
        pad(a[1], a[2], int(a[3]), int(a[4]))
    elif a[0] == "verify":
        verify(a[1], int(a[2]), int(a[3]), a[4], a[5] if len(a) > 5 else "any")
    elif a[0] == "set-uuid":
        set_uuid(a[1], a[2])
    elif a[0] == "set-times":
        set_times(a[1], int(a[2]))
    else:
        print(__doc__); sys.exit(2)
