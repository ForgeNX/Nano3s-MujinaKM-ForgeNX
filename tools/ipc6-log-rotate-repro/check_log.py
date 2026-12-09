#!/usr/bin/env python3
"""Checks a log written by writer.c after rotations.
usage: check_log.py LOG LAST_SEQ  -> prints a summary, exit 1 on a problem."""
import re, sys

data = open(sys.argv[1], "rb").read()
last = int(sys.argv[2])
nul = data.count(b"\0")
lines = data.split(b"\n")
torn = 0
rotated = 0
seqs = []
for l in lines:
    if not l:
        continue
    if l.startswith(b"[minerd] ipc6.log rotated"):
        rotated += 1
        continue
    m = re.fullmatch(rb"STATUS ghsmm=6175 ghsspd=6090 seq=(\d{10}) pad=0123456789abcdef0123456789abcdef", l)
    if not m:
        torn += 1
        continue
    seqs.append(int(m.group(1)))
desc = sum(1 for a, b in zip(seqs, seqs[1:]) if b < a)
print(f"size={len(data)} nul_bytes={nul} torn_lines={torn} rotated_lines={rotated} "
      f"reordered={desc} first_seq={seqs[0] if seqs else None} last_seq={seqs[-1] if seqs else None} writer_last={last}")
bad = nul or torn or (seqs and seqs[-1] != last)
sys.exit(1 if bad else 0)
