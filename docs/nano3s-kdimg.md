# Avalon Nano 3S: full flash image (.kdimg)

`scripts/build_kdimg.sh` builds a complete SPI-NAND image for a Mujina release that can
be written over USB from the K230 BootROM. A unit that has never run Mujina, or one that
no longer boots, needs this image. Units already running Mujina are updated over the
network with the OTA bundle (`POST /api/v0/firmware/bundle`).

The build runs unprivileged on x86_64 Linux and is byte-reproducible: the same inputs
and `--epoch` always produce the same SHA-256.

```
sudo apt install mtd-utils fakeroot curl python3      # Debian/Ubuntu
scripts/build_kdimg.sh \
    --version v5.2.0-Nano3s-MujinaKM.14 \
    --name nano3s-mujinakm-v5.2.0-14 \
    --minerd path/to/mujina-minerd-v5.2.0-Nano3s-MujinaKM.14 \
    --companions path/to/built/tree \
    --out kdimg-out/v5.2.0-Nano3s-MujinaKM.14 \
    --deny-file ~/private/deny.txt          # optional, keep it outside the repo
```

The script writes these outputs:
- `<name>.kdimg` and `<name>.kdimg.gz` (gzip `-9 -n`). `--name` defaults to `nano3s-mujina-<version>`; releases use the asset name, for example `nano3s-mujinakm-v5.2.0-14`.
- `SHA256SUMS`
- `build-info.json`, which records the input and output hashes
- `partitions.txt`
- `manifest-{rootfs_ubi,app_ubi,data}.txt`, the sorted type, mode, size, sha256 and path of every file in each UBI volume
- `scan.txt`

The `--companions` tree must contain these build outputs at their usual paths:
- `nano3s_ui`, `fb_button` and `ble_setup` (cargo release builds)
- `rtos_core/build/rtos_core.elf`
- `deploy/mujina_display_startup.sh`

The script checks that each one is byte-identical to the copy embedded in `--minerd`.
If they matched only loosely, minerd's companion sync would rewrite them on first boot,
and a changed `rtos_core.elf` triggers a reboot.

## Inputs

All inputs are pinned by SHA-256 and size in `scripts/nano3s-image/inputs.lock`. They are
downloaded into `--inputs` (default `<out>/../inputs`) and re-verified on every run.

| input | used for |
|---|---|
| IX Tech `nano-mujina-v5.1.0-release.kdimg` | Partition table. Boot partitions (verified equal to the Canaan SDK binaries below plus zero padding). The app_ubi file set. |
| Canaan `Avalon_Nano3s` @ 04c84d3 `sysimages_2025012001_21e0e59.tar.gz` | Clean rootfs, and the cross-check of the boot partitions. |
| Canaan `app_25012001_85ce93f.tar.gz`, `tools_2025012201.tar.gz` | Stock-restore image (Canaan genimage and its config). |
| Debian `libssl1.1_1.1.1w-0+deb11u1_amd64.deb` | Stock-restore only. Canaan's prebuilt genimage links libcrypto 1.1. The package is unpacked into the work dir and never installed. |

## What goes into each partition

| # | partition | flash offset | source |
|---|---|---|---|
| 0-1 | uboot_spl_a/b | 0x0 / 0x80000 | Canaan SDK 2025012001 (via the IX base, verified) |
| 2-3 | uboot_a/b | 0x100000 / 0x300000 | same |
| 4-5 | uboot_env_a/b | 0x500000 / 0x580000 | same (`bootcmd=k230_usb_up && k230_boot auto auto_boot`) |
| 6 | rtt | 0x600000 | same |
| 7 | linux | 0xa00000 | same |
| 8 | rootfs_ubi (mtd8) | 0x1200000 | Canaan SDK rootfs plus `overlay/rootfs` (see below) |
| 9 | app_ubi (mtd9, /mntapp) | 0x4200000 | IX v5.1.0 app file set; `fb_button`, `mujina_display_startup.sh` and `rtt/rtos_core.elf` from this release; `fb_page` removed |
| 10 | data (mtd10, /data) | 0xc800000 | Built from scratch. Holds `mujina-minerd`, `nano3s_ui`, `ble_setup`, a blank `userconfig/wpa_supplicant.conf`, and empty `userconfig/`, `factory/` and `userdata/{core,log/biglog,nano}` |

The rootfs overlay contains two files:
- `etc/init.d/rcS`: the rcS shipped in IX v5.1.0. It attaches app and data, runs the board bring-up scripts, and starts `mujina_display_startup.sh`, which starts minerd, the UI and BLE setup. The copy in `rtos_core/tools/rcS` has drifted (it calls a `hardware_bringup.sh` that no image ships), so it is not used.
- `etc/wpa_supplicant.conf`: only `ctrl_interface` and `update_config`. Canaan's file contains their factory test network and PSK.

The script verifies that the rootfs differs from Canaan's only in these two files, or also in `etc/ssh/sshd_config` with `--harden-ssh`.

There is deliberately no user state in the image:
- no wallet, pool, pool user or Wi-Fi network
- no SSH host keys (they are generated on first boot by `S50sshd`, `ssh-keygen -A`)
- no `authorized_keys`, API token or dashboard config
- no logs
- no donor `/data/factory` calibration, `board_id_cache`, `efuse_info.txt` or `activation.ini`

`--with-doom` adds IX's `nano3s_doom` and `doom1.wad`. They are off by default because the licence is unclear.

UBI parameters match the device:

| | |
|---|---|
| PEB | 128 KiB |
| LEB | 126976 |
| min I/O and sub-page | 2048 |
| image_seq | kept from the base image: rootfs 1810368370, app 248013053, data 590221451 |
| filesystem | UBIFS, zlib |

Every PEB in each partition gets a valid erase-counter header. The UBIFS UUID and all inode timestamps (including ctime, which mkfs.ubifs takes from the build host) are rewritten deterministically.

## Verification done by the build

1. It re-extracts the packed image and checks:
   - the header and table CRCs and each part's SHA-256;
   - that the boot partitions equal Canaan's binaries;
   - that every UBI region has the right PEB count, uniform image_seq, valid EC/VID CRCs, two layout volumes and the right volume name and type;
   - that the file manifest of each UBIFS volume equals the staged tree.
2. `scan_image.py` runs over the three extracted trees and the raw image. It fails on any of:
   - SSH key files or `authorized_keys`;
   - a complete PEM private-key block;
   - a bech32 or base58check-valid Bitcoin address;
   - `ssid=`, `psk=` or `network={` lines;
   - any file under `/data/userconfig` other than the blank wpa file, or anything under `/data/factory`;
   - logs, or files in `/root`;
   - donor calibration files;
   - any literal from `--deny-file`;
   - any RFC1918 address not on the allow list.

   The allow list holds only four vendor defaults that appear inside Canaan binaries and scripts: 10.100.106.101, 10.99.105.1, 192.168.0.20 and 192.168.0.254.

The deny file is how private values (your own LAN addresses, pool users) are checked without writing them into the repository.

## Stock-restore image

```
scripts/build_kdimg.sh --stock-restore --out kdimg-out/stock
```

This runs Canaan's own `genimage` with their unchanged `genimage-spinand.cfg` over the SDK 2025012001 resources and produces `nano3s-stock-canaan-sdk-2025012001.kdimg`. Limits:

- It is SDK build 2025012001 (MM319), which may be older than the firmware a unit left the factory with. A unit can update itself from Canaan's app afterwards. UNVERIFIED.
- It has no `data` partition. Flashing it leaves mtd10 (/data) as it is, so Mujina's files stay there unused. Stock rcS still mounts mtd10.
- It contains Canaan's factory test Wi-Fi network in `/etc/wpa_supplicant.conf`, exactly as Canaan published it.
- It is not byte-reproducible, because genimage runs mkfs.ubifs with a random UUID.
- Redistribution terms for these Canaan binaries are not stated in that repository. Link to Canaan's source rather than re-hosting them. Canaan's newer MIT-licensed `canaan_sdk_for_linux` (`./build.sh nano3s`) is the long-term clean base.

## Before the first flash: back up /data/factory

Flashing the Mujina image rewrites the whole `data` partition. That partition includes `/data/factory`, where stock firmware keeps the unit's own calibration (`hashrate_cali.ini` and friends). Mujina does not need it, but going back to stock may. While the unit still runs stock firmware with SSH on:

```
ssh root@<miner-ip> 'tar cf - /data/factory /data/userconfig' > nano3s-<serial>-factory.tar
```

This is UNVERIFIED: stock SSH accepts root with an empty password (`PermitEmptyPasswords yes`), but whether SSH is reachable depends on the stock build.

## Flashing over USB (BootROM)

Hardware:
- a USB-A to USB-A data cable (charge-only cables will not enumerate);
- a pin or paperclip;
- the unit's own DC supply.

1. Unplug power and remove the Wi-Fi dongle from the Nano's USB-A port.
2. Connect the Nano's USB-A port to the computer.
3. Press and hold the recessed BOOT/recovery button next to the USB port, plug in DC power, keep holding about 3 s, then release. The screen stays dark.
4. The computer should now see USB device `29F1:0230` (K230 BootROM).
5. Flash:

```
python3 -m pip install k230-flash==1.4.0        # MIT, github.com/kendryte/k230_flash_py
gunzip -k nano3s-mujinakm-v5.2.0-14.kdimg.gz
k230-flash --list-devices
k230-flash -m SPI_NAND nano3s-mujinakm-v5.2.0-14.kdimg
```

k230-flash sends `loader_spi_nand.bin` to the BootROM. The device re-enumerates with the same ID, and the tool then writes the 11 partitions. Expect a few minutes. When it finishes:
- unplug DC power and the cable;
- refit the Wi-Fi dongle;
- power on.

The unit comes up with no Wi-Fi configured. Set it up over BLE (`nan3s_XXXX`, Avalon app) and then set the pool in the dashboard.

Host notes:
- Linux: either run as root or add `/etc/udev/rules.d/99-k230.rules` containing `SUBSYSTEM=="usb", ATTR{idVendor}=="29f1", ATTR{idProduct}=="0230", MODE="0666"`, then run `sudo udevadm control --reload` and replug.
- macOS: no driver needed (libusb from Homebrew if pyusb finds no backend: `brew install libusb`).
- Windows:
  - Run Zadig, choose Options > List All Devices, select the `29F1:0230` device, choose WinUSB, then Install/Replace Driver. Repeat after the loader re-enumerates if the second stage is not found.
  - Canaan's K230BurningTool (Medium: SPI NAND, part: all) is an alternative that does not need Python.

To write only some partitions, use `--kdimg-select`, for example `--kdimg-select rootfs_ubi app_ubi`. To keep a unit's existing /data, leave out `data`.

Status:
- k230-flash 1.4.0 parses this image and its write path was exercised against a simulated 256 MiB flash on the build host. All 11 parts landed at the right offsets, and all three UBI regions verify.
- The first write of a box-built image to a real Nano 3S is UNVERIFIED.
- The Zadig second-stage note, the 3 s hold and the macOS libusb note are UNVERIFIED for this tool.
- The IX v5.1.0 image, which has the same layout and boot chain, has been flashed on hardware.

## Security findings (for the record)

- IX Tech's public `nano-mujina-v5.1.0-release.kdimg` rootfs is a device dump. It contains a donor unit's SSH host private keys (`/etc/ssh/ssh_host_{dsa,ecdsa,ed25519,rsa}_key`). Every unit flashed with it shares those keys. This build does not use that rootfs.
- Canaan's SDK rootfs, and therefore stock and IX images, ships their factory test Wi-Fi network and PSK in `/etc/wpa_supplicant.conf`.
- Stock and IX images allow root SSH with an empty password. `--harden-ssh` sets `PermitEmptyPasswords no`. It is off by default so that existing recovery habits keep working.

## Web flasher (sketch)

Everything k230-flash does uses vendor control transfers on EP0 (`EP0_SET_DATA_ADDRESS`, `EP0_PROG_START`) and one bulk IN/OUT pair: loader download, then KBURN probe/info/erase/write/reboot. Those all map onto WebUSB (`controlTransferOut`, `transferOut`, `transferIn`). Browser support:
- Chrome, Edge and other Chromium browsers on desktop only.
- Firefox and Safari do not implement WebUSB.
- Windows still needs the WinUSB driver (Zadig) once.
- Linux needs the udev rule above.
- UNVERIFIED: whether the BootROM's interface class is one Chrome allows (vendor-specific 0xFF is fine).

Parts:
1. A JS port of the BootROM stage: send `loader_spi_nand.bin` (MIT via k230_flash_py, 427000 bytes) and boot it at 0x80360000.
2. Wait for re-enumeration and re-request the device. The user may need to pick it a second time.
3. A JS port of the KBURN stage: packet framing, probe and medium SPI_NAND, capacity check, per-part write start/chunks/end, reboot.
4. A kdimg parser (512 B header plus 256 B entries, CRC32, per-part SHA-256 via WebCrypto) that streams each part padded with 0xFF.
5. Optional, later: KBURN READ is defined in the protocol but not implemented in k230_flash_py. If the loader implements it, the page could back up /data before writing. UNVERIFIED.

Hosting:
- Serve the page from karpuzmining.com over HTTPS (WebUSB requires a secure context).
- Fetch the `.kdimg.gz` and `SHA256SUMS` from the GitHub Release or a same-origin mirror. GitHub release asset downloads redirect to a host that does not send CORS headers, so either proxy or mirror the files on the site with `Access-Control-Allow-Origin` set for the page origin.
- Decompress in the browser with `DecompressionStream('gzip')`, verify the SHA-256 against `SHA256SUMS` before writing, and list available images from a `releases.json` (version, file, size, sha256, notes).
