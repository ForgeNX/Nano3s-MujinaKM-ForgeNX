"""Reference run: k230-flash 1.4.0 (the real package) against the simulated K230.

    python run_py.py IMAGE.kdimg LOG.jsonl [--start brom|uboot]

Equivalent to `k230-flash -m SPI_NAND --auto-reboot IMAGE.kdimg`. Writes the transfer log and
prints a JSON summary with the simulated flash's SHA-256.
"""
import argparse
import hashlib
import json
import os
import sys
import time

from loguru import logger

import fake_k230

ap = argparse.ArgumentParser()
ap.add_argument("image")
ap.add_argument("log")
ap.add_argument("--start", default="brom", choices=["brom", "uboot"])
a = ap.parse_args()

logger.remove()
logger.add(sys.stderr, level="WARNING")
spec = json.load(open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake-device.json")))
model = fake_k230.Model(spec, a.start)
fake_k230.install(model)

import k230_flash
import k230_flash.burners as burners

burners.do_sleep = lambda ms: None  # reboot settle time; not a USB transfer
from k230_flash import api

t = time.time()
api.flash_kdimg(a.image, media_type="SPI_NAND", auto_reboot=True, progress_callback=lambda c, t: None)
open(a.log, "w").write("\n".join(model.log) + "\n")
print(json.dumps({
    "k230_flash": getattr(k230_flash, "__version__", "1.4.0"),
    "transfers": len(model.log),
    "drain_timeouts": model.timeouts,
    "flash_sha256": hashlib.sha256(model.flash).hexdigest(),
    "log_sha256": hashlib.sha256(open(a.log, "rb").read()).hexdigest(),
    "seconds": round(time.time() - t, 1),
}))
