#!/usr/bin/env bash
# Run the k230-flash 1.4.0 reference against the simulated K230, then the WebUSB module, and
# compare. Needs python3 with k230-flash==1.4.0 (and its pyusb, loguru) and Node 20+.
#
#   webflasher/test/run_all.sh STOCK.kdimg IMAGE.kdimg IMAGE.kdimg.gz OUTDIR [PYTHON]
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
STOCK=$1 IMG=$2 GZ=$3 OUT=$4 PY=${5:-python3}
mkdir -p "$OUT"
cd "$HERE"
"$PY" -c 'import importlib.metadata as m; v=m.version("k230-flash"); assert v=="1.4.0", v'
"$PY" run_py.py "$STOCK" "$OUT/py-stock-brom.jsonl" | tee "$OUT/py-stock-brom.json"
"$PY" run_py.py "$IMG" "$OUT/py-img-brom.jsonl" | tee "$OUT/py-img-brom.json"
"$PY" run_py.py "$IMG" "$OUT/py-img-uboot.jsonl" --start uboot | tee "$OUT/py-img-uboot.json"
"$PY" parse_py.py "$IMG" "$OUT/py-img-parse.json"
node run_tests.mjs --stock "$STOCK" --kdimg "$IMG" --gz "$GZ" --py-logs "$OUT" --out "$OUT"
