#!/usr/bin/env python3
"""Privacy and user-state scan for an unpacked Nano 3S image.

  scan_image.py [--deny-file F] [--allow-ip IP ...] --data DATA_DIR --app APP_DIR --rootfs ROOT_DIR [--raw IMG]

Fails (exit 1) on:
  - SSH host keys, authorized_keys, .ssh dirs, PEM private keys anywhere
  - real Bitcoin addresses (bech32/bech32m and base58check checksums are validated)
  - Wi-Fi credentials (ssid= / psk= / network={ in any text file)
  - user state on /data: anything in userconfig/ except a credential-free
    wpa_supplicant.conf, any file under factory/, logs, API token, pool configs
  - donor factory files (hashrate_cali.ini, efuse_info.txt, board_id_cache, activation.ini)
  - any string from --deny-file (one literal per line; keep that file outside the repo)
  - RFC 1918 IPv4 literals not covered by --allow-ip
"""
import argparse, hashlib, os, re, sys

B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
B32 = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"


def b58check(s):
    n = 0
    for c in s:
        n = n * 58 + B58.index(c)
    raw = n.to_bytes((n.bit_length() + 7) // 8, "big")
    raw = b"\0" * (len(s) - len(s.lstrip("1"))) + raw
    if len(raw) != 25 or raw[0] not in (0x00, 0x05, 0x6F, 0xC4):
        return False
    return hashlib.sha256(hashlib.sha256(raw[:-4]).digest()).digest()[:4] == raw[-4:]


def bech32_ok(s):
    s = s.lower()
    hrp, _, data = s.rpartition("1")
    if hrp not in ("bc", "tb", "bcrt") or len(data) < 6 or any(c not in B32 for c in data):
        return False
    gen = [0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3]
    chk = 1
    for v in [ord(x) >> 5 for x in hrp] + [0] + [ord(x) & 31 for x in hrp] + [B32.index(c) for c in data]:
        b = chk >> 25
        chk = (chk & 0x1FFFFFF) << 5 ^ v
        for i in range(5):
            chk ^= gen[i] if (b >> i) & 1 else 0
    return chk in (1, 0x2BC830A3)


RE_B32 = re.compile(rb"\b(?:bc|tb|bcrt)1[ac-hj-np-z02-9]{8,87}\b", re.I)
RE_B58 = re.compile(rb"\b[123mn][1-9A-HJ-NP-Za-km-z]{25,34}\b")
# A real key block: BEGIN marker, a base64 body, END marker. Bare markers are string
# constants inside ssh/ssh-keygen/libgio and are not keys.
RE_PEM = re.compile(rb"-----BEGIN [A-Z ]*PRIVATE KEY-----[A-Za-z0-9+/=\s:,-]{64,}?-----END [A-Z ]*PRIVATE KEY-----")
RE_IP = re.compile(rb"(?<![0-9.])(?:10\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01])|192\.168)\.\d{1,3}\.\d{1,3}(?![0-9])")
RE_WIFI = re.compile(rb"^\s*(?:ssid|psk|wep_key\d|password)\s*=|network\s*=\s*\{", re.M | re.I)

DONOR = {"hashrate_cali.ini", "efuse_info.txt", "board_id_cache", "activation.ini"}


def walk(root):
    for d, dirs, files in os.walk(root):
        for f in files + [x for x in dirs if os.path.islink(os.path.join(d, x))]:
            p = os.path.join(d, f)
            yield os.path.relpath(p, root), p


def is_text(b):
    return b"\0" not in b[:4096]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--data"); ap.add_argument("--app"); ap.add_argument("--rootfs")
    ap.add_argument("--raw", action="append", default=[])
    ap.add_argument("--deny-file")
    ap.add_argument("--allow-ip", action="append", default=[])
    a = ap.parse_args()
    deny = []
    if a.deny_file:
        deny = [l.strip().encode() for l in open(a.deny_file) if l.strip() and not l.startswith("#")]
    allow_ip = {x.encode() for x in a.allow_ip}
    bad, notes = [], {}

    def flag(where, msg):
        bad.append(f"{where}: {msg}")

    trees = [(n, p) for n, p in (("data", a.data), ("app", a.app), ("rootfs", a.rootfs)) if p]
    for tname, root in trees:
        for rel, p in walk(root):
            where = f"{tname}:/{rel}"
            base = os.path.basename(rel)
            if base in DONOR:
                flag(where, "donor factory file")
            if base.startswith("ssh_host_") or base in ("authorized_keys", "authorized_keys2", "known_hosts") \
                    or "/.ssh/" in "/" + rel + "/":
                flag(where, "SSH key material")
            if base.endswith(".log") or ".log." in base:
                flag(where, "log file")
            if tname == "data":
                top = rel.split("/")[0]
                if top == "factory":
                    flag(where, "file under /data/factory")
                if top == "userconfig" and rel != "userconfig/wpa_supplicant.conf":
                    flag(where, "user config file")
                if base in ("api_token", "pool.conf", "pools.conf", "cgminer.conf", "psu.conf"):
                    flag(where, "user config file")
            if tname == "rootfs" and rel.split("/")[0] == "root":
                flag(where, "file in /root")
            if os.path.islink(p) or not os.path.isfile(p):
                continue
            b = open(p, "rb").read()
            if RE_PEM.search(b):
                flag(where, "PEM/OpenSSH private key block")
            for m in RE_B32.finditer(b):
                if bech32_ok(m.group().decode()):
                    flag(where, "valid bech32 Bitcoin address")
            for m in RE_B58.finditer(b):
                s = m.group().decode()
                if s[0] in "13mn2" and b58check(s):
                    flag(where, "valid base58check Bitcoin address")
            if is_text(b) and RE_WIFI.search(b):
                flag(where, "Wi-Fi credential line (ssid=/psk=/network={)")
            for d in deny:
                if d in b:
                    flag(where, "deny-list literal")
            for m in set(RE_IP.findall(b)):
                if m not in allow_ip:
                    notes.setdefault(m.decode(), []).append(where)
    for img in a.raw:
        b = open(img, "rb").read()
        if RE_PEM.search(b):
            flag(img, "private key block in raw image")
        for d in deny:
            if d in b:
                flag(img, "deny-list literal in raw image")
        for m in RE_B32.finditer(b):
            if bech32_ok(m.group().decode()):
                flag(img, "valid bech32 address in raw image")
    for ip, wh in sorted(notes.items()):
        flag(",".join(sorted(set(wh)))[:200], f"RFC1918 literal {ip} (add --allow-ip if it is a vendor default)")
    if bad:
        print("SCAN FAILED")
        for x in bad:
            print("  " + x)
        sys.exit(1)
    print(f"scan clean: {', '.join(t for t, _ in trees)}"
          f"{' + raw ' + str(len(a.raw)) + ' image(s)' if a.raw else ''}; deny-list entries {len(deny)}; "
          f"allowed IPs {sorted(x.decode() for x in allow_ip) or 'none'}")


if __name__ == "__main__":
    main()
