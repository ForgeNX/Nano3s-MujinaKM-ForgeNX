"""Simulated K230 (BootROM + SPI-NAND loader) for running k230-flash 1.4.0 without hardware.

Every completed USB transfer is appended to a log in the same canonical form as
fake_k230.mjs, so the Python reference run and the WebUSB module can be compared line
by line. Bulk payloads up to 64 bytes are logged in full, larger ones by SHA-256.
"""
import hashlib
import json
import struct
from array import array

import usb.core

OK = 1


class TimeoutErr(usb.core.USBTimeoutError):
    def __init__(self):
        super().__init__("Operation timed out", errno=110)


class GoneErr(usb.core.USBError):
    def __init__(self):
        super().__init__("No such device", errno=19)


def payload(rec, data):
    rec["len"] = len(data)
    if len(data) <= 64:
        rec["data"] = bytes(data).hex()
    else:
        rec["sha256"] = hashlib.sha256(bytes(data)).hexdigest()
    return rec


class Model:
    def __init__(self, spec, start="brom"):
        self.spec = spec
        self.log = []
        self.timeouts = 0
        u = spec["uboot"]
        self.flash = bytearray(b"\xff") * u["capacity"]
        self.serial = 0
        self.devices = []
        self.plug(start)

    def emit(self, rec):
        self.log.append(json.dumps(rec, separators=(",", ":")))

    def plug(self, stage):
        self.serial += 1
        dev = Dev(self, stage, self.serial)
        self.devices = [dev]
        self.emit({"op": "attach", "stage": stage})
        return dev

    def unplug(self, dev):
        dev.connected = False
        self.devices = [d for d in self.devices if d is not dev]
        self.emit({"op": "detach", "stage": dev.stage})


class Dev:
    """Device-side behaviour shared by both fakes (see fake_k230.mjs)."""

    def __init__(self, model, stage, n):
        self.m = model
        self.stage = stage
        self.connected = True
        self.config = 0
        self.sram = bytearray()
        self.data_addr = None
        self.queue = []
        self.mode = "cmd"
        self.probed = False
        s = model.spec[stage]
        self.ep_in, self.ep_out = s["ep_in"], s["ep_out"]

    # -- requests -------------------------------------------------------------
    def control(self, bm, req, val, idx, data, length):
        if not self.connected:
            raise GoneErr()
        rec = {"op": "ctrl", "bm": bm, "req": req, "val": val, "idx": idx}
        if bm == 0x00 and req == 9:
            self.config = val
            self.m.emit(payload(rec, b""))
            return b""
        if bm == 0xC0 and req == 0:
            info = self.m.spec[self.stage]["cpu_info"].encode()[:length]
            self.m.emit(payload(rec, info))
            return info
        if bm == 0x40 and self.stage == "brom" and req == 1:
            self.data_addr = (val << 16) | idx
            self.sram = bytearray()
            self.m.emit(payload(rec, data or b""))
            return b""
        if bm == 0x40 and self.stage == "brom" and req == 4:
            self.m.emit(payload(rec, data or b""))
            addr = (val << 16) | idx
            ok = addr == self.m.spec["loader_address"] == self.data_addr
            ok = ok and hashlib.sha256(self.sram).hexdigest() == self.m.spec["loader_sha256"]
            if not ok:
                raise RuntimeError("fake: PROG_START without the expected loader in SRAM (addr %#x data_addr %r sram %d %s)" % (addr, self.data_addr, len(self.sram), hashlib.sha256(self.sram).hexdigest()))
            self.m.unplug(self)
            self.m.plug("uboot")
            return b""
        raise usb.core.USBError("Pipe error (fake: unexpected control request)", errno=32)

    def bulk_out(self, ep, data):
        if not self.connected:
            raise GoneErr()
        if self.config == 0 or ep != self.ep_out:
            raise usb.core.USBError("fake: bulk OUT on wrong endpoint or unconfigured", errno=32)
        data = bytes(data)
        self.m.emit(payload({"op": "out", "ep": ep}, data))
        if self.stage == "brom":
            self.sram += data
            return len(data)
        u = self.m.spec["uboot"]
        if self.mode == "cmd":
            self.command(data)
        elif self.mode == "data":
            if not 0 < len(data) <= u["out_chunk_size"] or len(data) > self.remaining:
                raise RuntimeError("fake: bad data chunk of %d bytes" % len(data))
            o = self.w_off + self.w_size - self.remaining
            self.m.flash[o:o + len(data)] = data
            self.remaining -= len(data)
            if self.remaining == 0:
                if self.w_size % u["out_chunk_size"] == 0:
                    self.mode = "zlp"
                else:
                    self.respond(0x21, OK, b"WRITE DONE")
                    self.mode = "cmd"
        elif self.mode == "zlp":
            if data:
                raise RuntimeError("fake: expected a zero-length packet")
            self.respond(0x21, OK, b"WRITE DONE")
            self.mode = "cmd"
        return len(data)

    def bulk_in(self, ep, size):
        if not self.connected:
            raise GoneErr()
        if self.config == 0 or ep != self.ep_in:
            raise usb.core.USBError("fake: bulk IN on wrong endpoint or unconfigured", errno=32)
        if not self.queue:
            self.m.timeouts += 1
            raise TimeoutErr()
        pkt = self.queue.pop(0)[:size]
        self.m.emit(payload({"op": "in", "ep": ep}, pkt))
        return pkt

    # -- KBURN ----------------------------------------------------------------
    def respond(self, cmd, result, data):
        hdr = struct.pack("<HHH", cmd | 0x8000, result, len(data))
        self.queue.append(hdr + data.ljust(54, b"\0"))

    def command(self, pkt):
        if len(pkt) != 60:
            raise RuntimeError("fake: command packet of %d bytes" % len(pkt))
        cmd, _res, size = struct.unpack("<HHH", pkt[:6])
        d = pkt[6:6 + size]
        u = self.m.spec["uboot"]
        if cmd == 0x00:
            self.respond(cmd, OK, bytes(16))
        elif cmd == 0x10:
            if d[0] != 3:
                self.respond(cmd, 2, b"PROBE FAILED")
            else:
                self.probed = True
                self.respond(cmd, OK, struct.pack("<QQ", u["out_chunk_size"], u["in_chunk_size"]))
        elif cmd == 0x11:
            self.respond(cmd, OK, struct.pack("<QQQQ", u["capacity"], u["blk_size"], u["erase_size"], u["bitfields"]))
        elif cmd == 0x21:
            off, size1, size2, _flags = struct.unpack("<QQQQ", d)
            if not self.probed or off % u["blk_size"] or off + size1 > u["capacity"] or size1 != size2 or size1 == 0:
                self.respond(cmd, 2, b"WRITE ARGS INVALID")
                return
            self.w_off, self.w_size, self.remaining = off, size1, size1
            self.mode = "data"
            self.respond(cmd, OK, bytes(8))
        elif cmd == 0x01:
            if d != struct.pack("<Q", 0x52626F74):
                raise RuntimeError("fake: bad reboot mark")
            self.m.unplug(self)
        else:
            self.respond(cmd, 3, b"UNKNOWN CMD")


# ---- pyusb facade ------------------------------------------------------------
class _EP:
    def __init__(self, addr):
        self.bEndpointAddress = addr
        self.bmAttributes = 2  # bulk


class PyDev:
    """Just enough of usb.core.Device for k230_flash 1.4.0."""

    def __init__(self, dev):
        self.d = dev
        self.bus = 1
        self.address = 10 + dev.m.serial
        self.port_numbers = (3,)
        self.idVendor = dev.m.spec["vendorId"]
        self.idProduct = dev.m.spec["productId"]

    def set_configuration(self, configuration=None):
        self.d.control(0x00, 9, self.d.m.spec["configurationValue"], 0, None, 0)

    def get_active_configuration(self):
        return [[_EP(self.d.ep_in), _EP(self.d.ep_out)]]

    def ctrl_transfer(self, bmRequestType, bRequest, wValue=0, wIndex=0, data_or_wLength=None, timeout=None):
        if bmRequestType & 0x80:
            return array("B", self.d.control(bmRequestType, bRequest, wValue, wIndex, None, data_or_wLength))
        data = bytes(data_or_wLength or b"")
        self.d.control(bmRequestType, bRequest, wValue, wIndex, data, len(data))
        return len(data)

    def write(self, endpoint, data, timeout=None):
        return self.d.bulk_out(endpoint, data)

    def read(self, endpoint, size_or_buffer, timeout=None):
        return array("B", self.d.bulk_in(endpoint, size_or_buffer))


def install(model):
    """Point pyusb and k230_flash's device discovery at the model."""
    import k230_flash.usb_utils as uu

    wrappers = {}

    def find(find_all=False, backend=None, idVendor=None, idProduct=None, **kw):
        devs = []
        for d in model.devices:
            if d.connected and d.m.spec["vendorId"] == idVendor and d.m.spec["productId"] == idProduct:
                devs.append(wrappers.setdefault(id(d), PyDev(d)))
        return devs if find_all else (devs[0] if devs else None)

    usb.core.find = find
    uu.usb.core.find = find
    uu.fresh_usb_backend = lambda: None
