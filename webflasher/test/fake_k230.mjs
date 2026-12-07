// Simulated K230 behind a fake navigator.usb, for running k230-flasher.js in Node.
// Device behaviour and the transfer log format mirror fake_k230.py line for line, so the
// two logs can be compared byte for byte.
import { createHash } from 'node:crypto';

const OK = 1;
const sha = (b) => createHash('sha256').update(b).digest('hex');
const hexOf = (b) => Buffer.from(b.buffer, b.byteOffset, b.byteLength).toString('hex');

function toBytes(data) {
  if (data === undefined || data === null) return new Uint8Array(0);
  if (data instanceof ArrayBuffer) return new Uint8Array(data.slice(0));
  return new Uint8Array(data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength));
}

function payload(rec, data) {
  rec.len = data.length;
  if (data.length <= 64) rec.data = hexOf(data);
  else rec.sha256 = sha(data);
  return rec;
}

function domErr(name, msg) { return new DOMException(msg, name); }

export class Model {
  /**
   * @param spec fake-device.json
   * @param opts.start 'brom' | 'uboot'
   * @param opts.keepPermission true: the re-enumerated device is still permitted (as for a device
   *        with a serial number); false: it is not (no serial number, the likely real case).
   */
  constructor(spec, { start = 'brom', keepPermission = true } = {}) {
    this.spec = spec;
    this.keepPermission = keepPermission;
    this.log = [];
    this.flash = new Uint8Array(spec.uboot.capacity).fill(0xff);
    this.serial = 0;
    this.devices = [];
    this.permitted = new Set();
    this.listeners = {};
    this.plug(start, true);
  }

  emit(rec) { this.log.push(JSON.stringify(rec)); }

  plug(stage, permitted) {
    this.serial += 1;
    const d = new FakeUSBDevice(this, stage);
    this.devices = [d];
    if (permitted) this.permitted.add(d);
    this.emit({ op: 'attach', stage });
    return d;
  }

  unplug(d) {
    d.connected = false;
    d.opened = false;
    this.devices = this.devices.filter((x) => x !== d);
    this.permitted.delete(d);
    for (const r of d.reads.splice(0)) r.reject(domErr('NotFoundError', 'The device was disconnected.'));
    this.emit({ op: 'detach', stage: d.stage });
  }

  /** navigator.usb */
  usb() {
    const m = this;
    return {
      async requestDevice({ filters }) {
        const f = filters && filters[0];
        const d = m.devices.find((x) => x.connected && f && x.vendorId === f.vendorId && x.productId === f.productId);
        if (!d) throw domErr('NotFoundError', 'No device selected.');
        m.permitted.add(d);
        return d;
      },
      async getDevices() { return m.devices.filter((d) => d.connected && m.permitted.has(d)); },
      addEventListener() {},
      removeEventListener() {},
    };
  }
}

class FakeUSBDevice {
  constructor(m, stage) {
    this.m = m;
    this.stage = stage;
    this.connected = true;
    this.opened = false;
    this.vendorId = m.spec.vendorId;
    this.productId = m.spec.productId;
    this.productName = stage === 'brom' ? 'K230 BootROM (simulated)' : 'K230 loader (simulated)';
    this.serialNumber = null;
    const s = m.spec[stage];
    this.epIn = s.ep_in;
    this.epOut = s.ep_out;
    const ep = (a) => ({ endpointNumber: a & 0x7f, direction: a & 0x80 ? 'in' : 'out', type: 'bulk', packetSize: 512 });
    const alt = { alternateSetting: 0, interfaceClass: m.spec.interfaceClass, interfaceSubclass: 0, interfaceProtocol: 0, endpoints: [ep(this.epIn), ep(this.epOut)] };
    this.configurations = [{ configurationValue: m.spec.configurationValue, interfaces: [{ interfaceNumber: m.spec.interfaceNumber, alternate: alt, alternates: [alt], claimed: false }] }];
    this.configuration = null;
    this.config = 0;
    this.sram = [];
    this.sramLen = 0;
    this.dataAddr = null;
    this.queue = [];
    this.reads = [];
    this.mode = 'cmd';
    this.probed = false;
  }

  ensure(needClaim) {
    if (!this.connected) throw domErr('NotFoundError', 'The device was disconnected.');
    if (!this.opened) throw domErr('InvalidStateError', 'The device must be opened first.');
    if (needClaim && !(this.configuration && this.configuration.interfaces[0].claimed)) {
      throw domErr('InvalidStateError', 'The specified endpoint is not part of a claimed and selected alternate interface.');
    }
  }

  async open() { if (!this.connected) throw domErr('NotFoundError', 'The device was disconnected.'); this.opened = true; }

  async close() {
    if (!this.connected) throw domErr('NotFoundError', 'The device was disconnected.');
    this.opened = false;
    if (this.configuration) this.configuration.interfaces[0].claimed = false;
  }

  async selectConfiguration(value) {
    this.ensure(false);
    const c = this.configurations.find((x) => x.configurationValue === value);
    if (!c) throw domErr('NotFoundError', 'The configuration value provided is not supported by the device.');
    this.control(0x00, 9, value, 0, new Uint8Array(0), 0); // SET_CONFIGURATION, as the spec requires
    this.configuration = c;
    c.interfaces[0].claimed = false;
  }

  async claimInterface(n) {
    this.ensure(false);
    if (!this.configuration) throw domErr('InvalidStateError', 'The device must have a configuration selected.');
    const i = this.configuration.interfaces.find((x) => x.interfaceNumber === n);
    if (!i) throw domErr('NotFoundError', 'The interface number provided is not supported by the device in its current configuration.');
    i.claimed = true;
  }

  async releaseInterface(n) { this.ensure(false); this.configuration.interfaces[0].claimed = false; }

  static bm(setup, dirIn) {
    const t = { standard: 0x00, class: 0x20, vendor: 0x40 }[setup.requestType];
    const r = { device: 0, interface: 1, endpoint: 2, other: 3 }[setup.recipient];
    return (dirIn ? 0x80 : 0) | t | r;
  }

  async controlTransferIn(setup, length) {
    this.ensure(false);
    const data = this.control(FakeUSBDevice.bm(setup, true), setup.request, setup.value, setup.index, null, length);
    return { status: 'ok', data: new DataView(data.buffer, data.byteOffset, data.byteLength) };
  }

  async controlTransferOut(setup, data) {
    this.ensure(false);
    const b = toBytes(data);
    this.control(FakeUSBDevice.bm(setup, false), setup.request, setup.value, setup.index, b, b.length);
    return { status: 'ok', bytesWritten: b.length };
  }

  async transferOut(epNum, data) {
    this.ensure(true);
    const b = toBytes(data);
    const n = this.bulkOut(epNum, b);
    return { status: 'ok', bytesWritten: n };
  }

  transferIn(epNum, length) {
    try { this.ensure(true); } catch (e) { return Promise.reject(e); }
    if ((this.epIn & 0x7f) !== epNum) return Promise.reject(domErr('NotFoundError', 'bad endpoint'));
    return new Promise((resolve, reject) => {
      this.reads.push({ resolve, reject, length });
      this.pump();
    });
  }

  pump() {
    while (this.reads.length && this.queue.length) {
      const r = this.reads.shift();
      const pkt = this.queue.shift().slice(0, r.length);
      this.m.emit(payload({ op: 'in', ep: this.epIn }, pkt));
      r.resolve({ status: 'ok', data: new DataView(pkt.buffer, pkt.byteOffset, pkt.byteLength) });
    }
  }

  // -- device side (same rules as fake_k230.py) ---------------------------------
  control(bm, req, val, idx, data, length) {
    const rec = { op: 'ctrl', bm, req, val, idx };
    if (bm === 0x00 && req === 9) { this.config = val; this.m.emit(payload(rec, new Uint8Array(0))); return new Uint8Array(0); }
    if (bm === 0xc0 && req === 0) {
      const info = new TextEncoder().encode(this.m.spec[this.stage].cpu_info).slice(0, length);
      this.m.emit(payload(rec, info));
      return info;
    }
    if (bm === 0x40 && this.stage === 'brom' && req === 1) {
      this.dataAddr = ((val << 16) | idx) >>> 0;
      this.sram = [];
      this.sramLen = 0;
      this.m.emit(payload(rec, data || new Uint8Array(0)));
      return new Uint8Array(0);
    }
    if (bm === 0x40 && this.stage === 'brom' && req === 4) {
      this.m.emit(payload(rec, data || new Uint8Array(0)));
      const addr = ((val << 16) | idx) >>> 0;
      const h = createHash('sha256');
      for (const c of this.sram) h.update(c);
      if (addr !== this.m.spec.loader_address || this.dataAddr !== addr || h.digest('hex') !== this.m.spec.loader_sha256) {
        throw new Error('fake: PROG_START without the expected loader in SRAM');
      }
      this.m.unplug(this);
      this.m.plug('uboot', this.m.keepPermission);
      return new Uint8Array(0);
    }
    throw domErr('NetworkError', 'A transfer error has occurred (fake: unexpected control request).');
  }

  bulkOut(epNum, data) {
    if (this.config === 0 || (this.epOut & 0x7f) !== epNum) throw domErr('NetworkError', 'fake: bulk OUT on wrong endpoint or unconfigured');
    this.m.emit(payload({ op: 'out', ep: this.epOut }, data));
    if (this.stage === 'brom') { this.sram.push(data); this.sramLen += data.length; return data.length; }
    const u = this.m.spec.uboot;
    if (this.mode === 'cmd') {
      this.command(data);
    } else if (this.mode === 'data') {
      if (!(data.length > 0 && data.length <= u.out_chunk_size) || data.length > this.remaining) throw new Error('fake: bad data chunk of ' + data.length + ' bytes');
      const o = this.wOff + this.wSize - this.remaining;
      this.m.flash.set(data, o);
      this.remaining -= data.length;
      if (this.remaining === 0) {
        if (this.wSize % u.out_chunk_size === 0) this.mode = 'zlp';
        else { this.respond(0x21, OK, new TextEncoder().encode('WRITE DONE')); this.mode = 'cmd'; }
      }
    } else if (this.mode === 'zlp') {
      if (data.length) throw new Error('fake: expected a zero-length packet');
      this.respond(0x21, OK, new TextEncoder().encode('WRITE DONE'));
      this.mode = 'cmd';
    }
    this.pump();
    return data.length;
  }

  respond(cmd, result, data) {
    const pkt = new Uint8Array(60);
    const dv = new DataView(pkt.buffer);
    dv.setUint16(0, cmd | 0x8000, true);
    dv.setUint16(2, result, true);
    dv.setUint16(4, data.length, true);
    pkt.set(data, 6);
    this.queue.push(pkt);
  }

  command(pkt) {
    if (pkt.length !== 60) throw new Error('fake: command packet of ' + pkt.length + ' bytes');
    const dv = new DataView(pkt.buffer, pkt.byteOffset, pkt.byteLength);
    const cmd = dv.getUint16(0, true);
    const size = dv.getUint16(4, true);
    const d = pkt.subarray(6, 6 + size);
    const dd = new DataView(d.buffer, d.byteOffset, d.byteLength);
    const u = this.m.spec.uboot;
    const q = (...v) => { const b = new Uint8Array(v.length * 8); const w = new DataView(b.buffer); v.forEach((x, i) => w.setBigUint64(i * 8, BigInt(x), true)); return b; };
    const txt = (s) => new TextEncoder().encode(s);
    if (cmd === 0x00) this.respond(cmd, OK, new Uint8Array(16));
    else if (cmd === 0x10) {
      if (d[0] !== 3) this.respond(cmd, 2, txt('PROBE FAILED'));
      else { this.probed = true; this.respond(cmd, OK, q(u.out_chunk_size, u.in_chunk_size)); }
    } else if (cmd === 0x11) this.respond(cmd, OK, q(u.capacity, u.blk_size, u.erase_size, u.bitfields));
    else if (cmd === 0x21) {
      const off = Number(dd.getBigUint64(0, true)), s1 = Number(dd.getBigUint64(8, true)), s2 = Number(dd.getBigUint64(16, true));
      if (!this.probed || off % u.blk_size || off + s1 > u.capacity || s1 !== s2 || s1 === 0) { this.respond(cmd, 2, txt('WRITE ARGS INVALID')); return; }
      this.wOff = off; this.wSize = s1; this.remaining = s1;
      this.mode = 'data';
      this.respond(cmd, OK, new Uint8Array(8));
    } else if (cmd === 0x01) {
      if (dd.getBigUint64(0, true) !== 0x52626f74n) throw new Error('fake: bad reboot mark');
      this.m.unplug(this);
    } else this.respond(cmd, 3, txt('UNKNOWN CMD'));
  }
}
