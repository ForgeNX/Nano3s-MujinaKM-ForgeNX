#!/usr/bin/env python3
"""Print a sorted file manifest of DIR: type mode size sha256 path [-> link target].
Ownership is not listed: every image file system is built with mkfs.ubifs -U (all root:root)."""
import hashlib, os, stat, sys

root = sys.argv[1]
rows = []
for d, dirs, files in os.walk(root):
    for n in dirs + files:
        p = os.path.join(d, n)
        st = os.lstat(p)
        rel = os.path.relpath(p, root)
        m = stat.S_IMODE(st.st_mode)
        if stat.S_ISLNK(st.st_mode):
            rows.append(f"l {m:04o} - - {rel} -> {os.readlink(p)}")
        elif stat.S_ISDIR(st.st_mode):
            rows.append(f"d {m:04o} - - {rel}")
        elif stat.S_ISREG(st.st_mode):
            h = hashlib.sha256(open(p, "rb").read()).hexdigest()
            rows.append(f"f {m:04o} {st.st_size} {h} {rel}")
        else:
            rows.append(f"s {st.st_mode:o} - - {rel}")
print("\n".join(sorted(rows, key=lambda r: r.split(" ", 4)[4])))
