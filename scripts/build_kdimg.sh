#!/usr/bin/env bash
# Build a full, flashable Avalon Nano 3S image (.kdimg) for a Mujina release,
# or a Canaan stock-restore image. Runs unprivileged (re-executes under fakeroot).
#
#   scripts/build_kdimg.sh --version v5.2.0-Nano3s-MujinaKM.14 --name nano3s-mujinakm-v5.2.0-14 \
#     --minerd path/to/mujina-minerd [options]
#   scripts/build_kdimg.sh --stock-restore [options]
#
# Options
#   --companions DIR  tree holding the built companions at their cargo/build paths
#                     (default: this repo). Each one must be byte-identical to the copy
#                     embedded in --minerd, so the first boot does not re-sync or reboot.
#   --name BASE       output file name without .kdimg (default: nano3s-mujina-<version>);
#                     use the release asset name so the files need no renaming
#   --out DIR         output directory (default: ./kdimg-out/<version>)
#   --work DIR        scratch directory (default: <out>/work, removed unless --keep-work)
#   --inputs DIR      download cache for pinned inputs (default: <out>/../inputs)
#   --deny-file F     extra literals that must not appear anywhere (keep it OUTSIDE the repo)
#   --epoch N         timestamp for every file in the image (default: HEAD commit time)
#   --harden-ssh      set PermitEmptyPasswords no (stock and IX images allow root SSH with an
#                     empty password)
#   --with-doom       also ship nano3s_doom + doom1.wad from the base image (off: licence)
#   --keep-work       keep the scratch tree
#
# Layout and base: the partition table, U-Boot SPL/U-Boot/env, RT-Smart and Linux kernel
# partitions come unchanged from IX Tech's public v5.1.0 kdimg (verified equal to Canaan's
# SDK sysimages plus zero padding). rootfs_ubi is rebuilt from Canaan's SDK rootfs with the
# Mujina rcS; app_ubi is IX's v5.1.0 file set with this release's companions; data is built
# from scratch and holds no user state. See docs/nano3s-kdimg.md.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/.." && pwd)
T="$HERE/nano3s-image"
PEB=131072

die() { echo "error: $*" >&2; exit 1; }
log() { echo "[kdimg] $*"; }

VERSION= NAME= MINERD= COMPANIONS=$REPO OUT= WORK= INPUTS= DENY= EPOCH= HARDEN=0 DOOM=0 KEEP=0 STOCK=0
while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION=$2; shift 2;;
    --name) NAME=$2; shift 2;;
    --minerd) MINERD=$(readlink -f "$2"); shift 2;;
    --companions) COMPANIONS=$(readlink -f "$2"); shift 2;;
    --out) OUT=$2; shift 2;;
    --work) WORK=$2; shift 2;;
    --inputs) INPUTS=$2; shift 2;;
    --deny-file) DENY=$(readlink -f "$2"); shift 2;;
    --epoch) EPOCH=$2; shift 2;;
    --harden-ssh) HARDEN=1; shift;;
    --with-doom) DOOM=1; shift;;
    --keep-work) KEEP=1; shift;;
    --stock-restore) STOCK=1; shift;;
    -h|--help) sed -n '2,30p' "$0"; exit 0;;
    *) die "unknown option $1";;
  esac
done

if [ "$STOCK" = 1 ]; then VERSION=${VERSION:-canaan-sdk-2025012001}; fi
[ -n "$VERSION" ] || die "--version is required"
[[ "$VERSION" =~ ^[A-Za-z0-9._-]+$ ]] || die "bad --version"
NAME=${NAME:-nano3s-mujina-$VERSION}
[[ "$NAME" =~ ^[A-Za-z0-9._-]+$ ]] || die "bad --name"
[ "$STOCK" = 1 ] || [ -f "${MINERD:-}" ] || die "--minerd FILE is required"
OUT=$(readlink -m "${OUT:-$PWD/kdimg-out/$VERSION}")
WORK=$(readlink -m "${WORK:-$OUT/work}")
INPUTS=$(readlink -m "${INPUTS:-$OUT/../inputs}")
EPOCH=${EPOCH:-$(git -C "$REPO" log -1 --format=%ct 2>/dev/null || date +%s)}

# Re-exec under fakeroot so ubireader can restore modes/owners and mkfs sees root files.
if [ "$(id -u)" != 0 ] && [ -z "${FAKEROOTKEY:-}" ]; then
  command -v fakeroot >/dev/null || die "fakeroot not found (apt install fakeroot)"
  args=(--version "$VERSION" --name "$NAME" --out "$OUT" --work "$WORK" --inputs "$INPUTS" --epoch "$EPOCH" --companions "$COMPANIONS")
  [ -n "$MINERD" ] && args+=(--minerd "$MINERD")
  [ -n "$DENY" ] && args+=(--deny-file "$DENY")
  [ "$HARDEN" = 1 ] && args+=(--harden-ssh)
  [ "$DOOM" = 1 ] && args+=(--with-doom)
  [ "$KEEP" = 1 ] && args+=(--keep-work)
  [ "$STOCK" = 1 ] && args+=(--stock-restore)
  exec fakeroot -- "$0" "${args[@]}"
fi

for c in python3 curl sha256sum gzip mkfs.ubifs ubinize; do
  command -v "$c" >/dev/null || PATH=$PATH:/usr/sbin:/sbin
  command -v "$c" >/dev/null || die "$c not found (apt install mtd-utils curl python3 gzip)"
done
if ! command -v ubireader_extract_files >/dev/null; then
  if [ ! -x "$INPUTS/venv/bin/ubireader_extract_files" ]; then
    log "installing ubi_reader 0.8.16 into $INPUTS/venv"
    python3 -m venv "$INPUTS/venv" && "$INPUTS/venv/bin/pip" -q install ubi_reader==0.8.16
  fi
  PATH=$INPUTS/venv/bin:$PATH
fi

rm -rf "$WORK"; mkdir -p "$WORK" "$OUT" "$INPUTS"
export SOURCE_DATE_EPOCH=$EPOCH

fetch() {  # fetch NAME -> path on stdout
  local name=$1 line sha size url f
  line=$(awk -v n="$name" '$1==n' "$T/inputs.lock"); [ -n "$line" ] || die "no $name in inputs.lock"
  read -r _ sha size url <<<"$line"
  f="$INPUTS/$(basename "$url")"
  if [ ! -f "$f" ] || [ "$(sha256sum "$f" | cut -d' ' -f1)" != "$sha" ]; then
    log "downloading $name" >&2
    curl -fsSL --retry 3 -o "$f.part" "$url" && mv "$f.part" "$f"
  fi
  [ "$(stat -c%s "$f")" = "$size" ] || die "$name: size mismatch"
  [ "$(sha256sum "$f" | cut -d' ' -f1)" = "$sha" ] || die "$name: SHA-256 mismatch"
  echo "$f"
}

ubi_extract() {  # ubi_extract IMG DESTDIR -> prints the volume root
  ubireader_extract_files -k -o "$2" "$1" >"$2.log" 2>&1 || { cat "$2.log"; die "ubireader failed on $1"; }
  grep -qi error "$2.log" && { cat "$2.log"; die "ubireader reported errors on $1"; }
  local d; d=$(find "$2" -mindepth 2 -maxdepth 2 -type d | head -1); [ -n "$d" ] || die "empty UBI $1"
  echo "$d"
}

stamp() { find "$1" -exec touch -h -d "@$EPOCH" {} +; }

mkubi() {  # mkubi NAME SRCDIR MAX_LEB PEBS SEQ VOLNAME MODE(autoresize|fixed:<bytes>) OUTIMG
  local name=$1 src=$2 maxleb=$3 pebs=$4 seq=$5 vol=$6 mode=$7 out=$8
  stamp "$src"
  mkfs.ubifs -r "$src" -m 2048 -e 126976 -c "$maxleb" -x zlib -U -F -o "$WORK/$name.ubifs"
  python3 "$T/ubi.py" set-uuid "$WORK/$name.ubifs" \
    "$(printf 'mujina-nano3s/%s/%s' "$VERSION" "$name" | sha256sum | cut -c1-32)"
  python3 "$T/ubi.py" set-times "$WORK/$name.ubifs" "$EPOCH"
  {
    echo "[$vol]"; echo "mode=ubi"; echo "image=$WORK/$name.ubifs"; echo "vol_id=0"
    echo "vol_type=dynamic"; echo "vol_name=$vol"
    if [ "$mode" = autoresize ]; then echo "vol_flags=autoresize"; else echo "vol_size=${mode#fixed:}"; fi
  } >"$WORK/$name.ini"
  ubinize -o "$WORK/$name.raw.ubi" -p $PEB -m 2048 -s 2048 -Q "$seq" "$WORK/$name.ini"
  python3 "$T/ubi.py" pad "$WORK/$name.raw.ubi" "$out" "$pebs" "$seq"
  python3 "$T/ubi.py" verify "$out" "$pebs" "$seq" "$vol" "${mode%%:*}"
}

# ---------------------------------------------------------------- stock restore
if [ "$STOCK" = 1 ]; then
  S=$WORK/sdk; mkdir -p "$S"
  for n in canaan_sysimages canaan_app canaan_tools; do tar xzf "$(fetch $n)" -C "$S"; done
  if ! ldd "$S/tools/genimage" | grep -q 'libcrypto.so.1.1 => /'; then
    mkdir -p "$WORK/ssl11"
    ( cd "$WORK/ssl11" && ar x "$(fetch debian_libssl11)" && python3 -c 'import glob,tarfile; tarfile.open(glob.glob("data.tar.*")[0]).extractall(".")' ) || die "unpacking libssl1.1 failed"
    export LD_LIBRARY_PATH=$WORK/ssl11/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
  fi
  log "running Canaan genimage (tools/gen_image_cfg/genimage-spinand.cfg, unchanged)"
  ( cd "$S" && ./tools/genimage --rootpath "$S" --tmppath "$WORK/gtmp" --inputpath "$S" \
      --outputpath "$S" --config tools/gen_image_cfg/genimage-spinand.cfg >"$WORK/genimage.log" 2>&1 ) \
    || { cat "$WORK/genimage.log"; die "genimage failed (needs libconfuse2, mtd-utils, x86_64)"; }
  IMG=$OUT/nano3s-stock-$VERSION.kdimg
  mv "$S/sysimage-spinand256m.kdimg" "$IMG"
  python3 "$T/kdimg.py" info "$IMG" | tee "$OUT/partitions.txt"
  python3 "$T/kdimg.py" extract "$IMG" "$WORK/check" >/dev/null
  for p in uboot_spl_a:fn_u-boot-spl.bin uboot_a:fn_ug_u-boot.bin uboot_env_a:spinand.env rtt:rtt_system.bin linux:linux_system.bin rootfs_ubi:rootfs.ubi; do
    python3 - "$WORK/check/"*"_${p%%:*}.bin" "$S/sysimages/${p#*:}" <<'PY' || die "stock ${p%%:*} differs from Canaan sysimages"
import sys
part, src = (open(f, "rb").read() for f in sys.argv[1:3])
tail = part[len(src):]  # genimage pads each part up to 4 KiB
sys.exit(0 if part[:len(src)] == src and tail.strip(b"\0") == b"" and len(tail) < 4096 else 1)
PY
  done
  gzip -9 -n -k -f "$IMG"
  ( cd "$OUT" && sha256sum "$(basename "$IMG")" "$(basename "$IMG").gz" >SHA256SUMS )
  log "stock-restore image: $IMG"; cat "$OUT/SHA256SUMS"
  [ "$KEEP" = 1 ] || rm -rf "$WORK"
  exit 0
fi

# ---------------------------------------------------------------- Mujina image
log "version $VERSION, epoch $EPOCH"
python3 - "$MINERD" <<'PY' || die "minerd check failed"
import struct, sys
b = open(sys.argv[1], "rb").read()
assert b[:4] == b"\x7fELF", "not ELF"
assert struct.unpack_from("<H", b, 18)[0] == 243, "not RISC-V"
phoff, = struct.unpack_from("<Q", b, 32); phentsz, phnum = struct.unpack_from("<HH", b, 54)
assert all(struct.unpack_from("<I", b, phoff + i * phentsz)[0] != 3 for i in range(phnum)), "has PT_INTERP (must be static)"
assert b"nano3s_ipc_" in b, "built without the nano3s feature"
PY

declare -A COMP=(
  [nano3s_ui]=nano3s_ui/target/riscv64gc-unknown-linux-gnu/release/nano3s_ui
  [fb_button]=fb_hijack/target/riscv64gc-unknown-linux-gnu/release/fb_button
  [rtos_core.elf]=rtos_core/build/rtos_core.elf
  [mujina_display_startup.sh]=deploy/mujina_display_startup.sh
  [ble_setup]=target/riscv64gc-unknown-linux-gnu/release/ble_setup.stripped
)
for k in "${!COMP[@]}"; do
  f=$COMPANIONS/${COMP[$k]}; [ -f "$f" ] || die "companion $k missing: $f"
  python3 -c "import sys;sys.exit(0 if open(sys.argv[2],'rb').read() in open(sys.argv[1],'rb').read() else 1)" \
    "$MINERD" "$f" || die "companion $k ($f) is not the copy embedded in minerd; rebuild or pass --companions"
done
log "all 5 companions match the copies embedded in minerd"

BASE=$(fetch ix_base_kdimg)
SYSIMG=$(fetch canaan_sysimages)
mkdir -p "$WORK/base" "$WORK/sdk"
python3 "$T/kdimg.py" extract "$BASE" "$WORK/base" >/dev/null
tar xzf "$SYSIMG" -C "$WORK/sdk"
# Base boot chain must be Canaan's SDK binaries plus zero padding.
python3 - "$WORK/base" "$WORK/sdk/sysimages" <<'PY' || die "base boot partitions are not Canaan SDK sysimages"
import sys, glob
b, s = sys.argv[1:]
for part, f in [("uboot_spl_a", "fn_u-boot-spl.bin"), ("uboot_spl_b", "fn_u-boot-spl.bin"), ("uboot_a", "fn_ug_u-boot.bin"),
                ("uboot_b", "fn_ug_u-boot.bin"), ("uboot_env_a", "spinand.env"), ("uboot_env_b", "spinand.env"),
                ("rtt", "rtt_system.bin"), ("linux", "linux_system.bin")]:
    x = open(glob.glob(f"{b}/*_{part}.bin")[0], "rb").read(); y = open(f"{s}/{f}", "rb").read()
    assert x[:len(y)] == y and x[len(y):].strip(b"\0\xff") == b"", part
print("[kdimg] boot partitions = Canaan SDK 2025012001 sysimages + padding")
PY

# rootfs: Canaan SDK rootfs + Mujina rcS, factory Wi-Fi network removed, no host keys.
ROOT=$(ubi_extract "$WORK/sdk/sysimages/rootfs.ubi" "$WORK/x-stock-rootfs")
python3 "$T/manifest.py" "$ROOT" >"$WORK/stock-rootfs.manifest"
install -m 0755 "$T/overlay/rootfs/etc/init.d/rcS" "$ROOT/etc/init.d/rcS"
install -m 0644 "$T/overlay/rootfs/etc/wpa_supplicant.conf" "$ROOT/etc/wpa_supplicant.conf"
if [ "$HARDEN" = 1 ]; then
  sed -i -E 's/^#?PermitEmptyPasswords.*/PermitEmptyPasswords no/' "$ROOT/etc/ssh/sshd_config"
fi
mkubi rootfs "$ROOT" 330 352 1810368370 ubi_rootfs_part autoresize "$WORK/rootfs_ubi.img"

# app: IX v5.1.0 app partition file set + this release's companions.
APP=$(ubi_extract "$WORK/base/09_app_ubi.bin" "$WORK/x-base-app")
install -m 0755 "$COMPANIONS/${COMP[fb_button]}" "$APP/release/linux/app/fb_button"
install -m 0755 "$COMPANIONS/${COMP[mujina_display_startup.sh]}" "$APP/release/linux/app/mujina_display_startup.sh"
install -m 0755 "$COMPANIONS/${COMP[rtos_core.elf]}" "$APP/release/rtt/rtos_core.elf"
rm -f "$APP/release/linux/app/fb_page"
mkubi app "$APP" 83 96 248013053 ubi_app_part fixed:10539008 "$WORK/app_ubi.img"

# data: built from scratch. No pools, wallets, Wi-Fi, tokens, logs or factory calibration.
D=$WORK/stage-data; mkdir -p "$D"/{userconfig,factory,userdata/core,userdata/log/biglog,userdata/nano}
install -m 0755 "$MINERD" "$D/mujina-minerd"
install -m 0755 "$COMPANIONS/${COMP[nano3s_ui]}" "$D/nano3s_ui"
install -m 0755 "$COMPANIONS/${COMP[ble_setup]}" "$D/ble_setup"
install -m 0644 "$T/overlay/data/userconfig/wpa_supplicant.conf" "$D/userconfig/wpa_supplicant.conf"
if [ "$DOOM" = 1 ]; then
  BD=$(ubi_extract "$WORK/base/10_data.bin" "$WORK/x-base-data")
  install -m 0755 "$BD/nano3s_doom" "$D/nano3s_doom"; install -m 0644 "$BD/doom1.wad" "$D/doom1.wad"
fi
chmod 0755 $(find "$D" -type d)
mkubi data "$D" 404 448 590221451 ubi_data_part autoresize "$WORK/data.img"

# Assemble with the base partition table.
python3 - "$WORK" <<'PY'
import json, sys, shutil
w = sys.argv[1]; lay = json.load(open(f"{w}/base/layout.json"))
for p in lay["parts"]:
    p["file"] = f"base/{p['file']}"
    p["file"] = {"rootfs_ubi": "rootfs_ubi.img", "app_ubi": "app_ubi.img", "data": "data.img"}.get(p["name"], p["file"])
    p.pop("sha256", None); p.pop("sha_ok", None); p.pop("content_offset", None); p.pop("content_size", None)
json.dump(lay, open(f"{w}/layout.json", "w"), indent=1)
PY
IMG=$OUT/$NAME.kdimg
python3 "$T/kdimg.py" pack "$WORK/layout.json" "$IMG"

# ---------------------------------------------------------------- verify
log "verifying: re-extract the image and compare with the staged trees"
python3 "$T/kdimg.py" info "$IMG" | tee "$OUT/partitions.txt"
python3 "$T/kdimg.py" extract "$IMG" "$WORK/check" >/dev/null
for p in uboot_spl_a uboot_spl_b uboot_a uboot_b uboot_env_a uboot_env_b rtt linux; do
  cmp "$WORK/check/"*"_$p.bin" "$WORK/base/"*"_$p.bin" || die "$p changed"
done
declare -A STAGED=([08_rootfs_ubi]=$ROOT [09_app_ubi]=$APP [10_data]=$D)
declare -A FINAL
for k in 08_rootfs_ubi 09_app_ubi 10_data; do
  FINAL[$k]=$(ubi_extract "$WORK/check/$k.bin" "$WORK/x-check-$k")
  python3 "$T/manifest.py" "${STAGED[$k]}" >"$WORK/$k.staged.manifest"
  python3 "$T/manifest.py" "${FINAL[$k]}" >"$OUT/manifest-${k#*_}.txt"
  diff -u "$WORK/$k.staged.manifest" "$OUT/manifest-${k#*_}.txt" >/dev/null || die "$k: unpacked image differs from staging"
done
# rootfs may differ from Canaan's only in the two overlay files (and hardened sshd_config).
diff <(sed -E 's/^(. [0-7]+ [0-9-]+ [0-9a-f-]+ )//' "$WORK/stock-rootfs.manifest") \
     <(sed -E 's/^(. [0-7]+ [0-9-]+ [0-9a-f-]+ )//' "$OUT/manifest-rootfs_ubi.txt") >/dev/null \
  || die "rootfs file list differs from Canaan's"
CHANGED=$( { diff <(cut -d' ' -f1-5 "$WORK/stock-rootfs.manifest") <(cut -d' ' -f1-5 "$OUT/manifest-rootfs_ubi.txt") || true; } \
  | { grep '^>' || true; } | awk '{print $6}' | sort | tr '\n' ' ')
log "rootfs vs Canaan SDK: changed files: ${CHANGED:-none}"
[ "$CHANGED" = "etc/init.d/rcS etc/wpa_supplicant.conf " ] || [ "$HARDEN" = 1 ] || die "unexpected rootfs changes"

log "privacy scan"
SCAN=(--rootfs "${FINAL[08_rootfs_ubi]}" --app "${FINAL[09_app_ubi]}" --data "${FINAL[10_data]}" --raw "$IMG"
  --allow-ip 10.100.106.101   # Canaan cgminer web UI: commented sample pool
  --allow-ip 10.99.105.1      # Canaan /etc/ota.conf: vendor OTA server (unused by Mujina)
  --allow-ip 192.168.0.20 --allow-ip 192.168.0.254)   # busybox applet usage text
[ -n "$DENY" ] && SCAN+=(--deny-file "$DENY")
python3 "$T/scan_image.py" "${SCAN[@]}" | tee "$OUT/scan.txt"

gzip -9 -n -k -f "$IMG"
python3 - "$OUT" "$VERSION" "$EPOCH" "$MINERD" "$COMPANIONS" "$HARDEN" "$DOOM" "$T/inputs.lock" "$IMG" <<'PY'
import hashlib, json, os, sys
out, ver, epoch, minerd, comp, harden, doom, lock, img = sys.argv[1:]
h = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
info = {
  "version": ver, "model": "avalon-nano-3s", "chip": "K230", "medium": "SPI_NAND",
  "epoch": int(epoch), "harden_ssh": harden == "1", "with_doom": doom == "1",
  "kdimg": {"file": os.path.basename(img), "size": os.path.getsize(img), "sha256": h(img)},
  "kdimg_gz": {"file": os.path.basename(img) + ".gz", "size": os.path.getsize(img + ".gz"), "sha256": h(img + ".gz")},
  "minerd": {"size": os.path.getsize(minerd), "sha256": h(minerd)},
  "inputs": [dict(zip(("name", "sha256", "size", "url"), l.split())) for l in open(lock) if l.strip() and not l.startswith("#")],
}
json.dump(info, open(f"{out}/build-info.json", "w"), indent=1)
PY
( cd "$OUT" && sha256sum "$NAME.kdimg" "$NAME.kdimg.gz" >SHA256SUMS )
[ "$KEEP" = 1 ] || rm -rf "$WORK"
log "done"; cat "$OUT/SHA256SUMS"; ls -l "$OUT"
