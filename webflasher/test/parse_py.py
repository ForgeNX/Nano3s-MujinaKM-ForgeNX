"""Partition table of a .kdimg as k230-flash 1.4.0 reads it (KburnKdImage), with every payload
SHA-256 verified, as JSON. The Node tests compare their own write audit against this.

    python parse_py.py IMAGE.kdimg OUT.json
"""
import json
import sys

from loguru import logger

logger.remove()
from k230_flash.kdimage import KburnKdImage

img = KburnKdImage(sys.argv[1])
rows = []
for it in img.items().data:
    img.verify_part_sha256(it)  # raises on a bad payload
    rows.append({
        "name": it.partName,
        "offset": it.partOffset,
        "size": it.partSize,
        "content_offset": it.partContentOffset,
        "content_size": it.partContentSize,
        "write_size": it.writeSize,
        "sha256": it.expectedSha256,
    })
json.dump({"max_offset": img.max_offset(), "parts": rows}, open(sys.argv[2], "w"), indent=1)
print(json.dumps({"parts": len(rows), "max_offset": img.max_offset()}))
