/**
 * k230-flasher.js: write a full Kendryte K230 SPI-NAND image (.kdimg) from the browser over WebUSB.
 *
 * Interface used by the karpuzmining.com /flash/ page (assets/js/flash.js):
 *
 *   isSupported(): boolean
 *   connect(): Promise<USBDevice>
 *   flash(device, source, { sha256, size, kdimgSha256?, kdimgSize?, onProgress, onLog, signal }): Promise<void>
 *
 * connect() only asks the browser for the K230 (USB 29F1:0230). It does not open the device.
 * flash() opens and claims it, checks the source bytes, starts the loader, writes every
 * partition, and tells the device to reboot.
 *
 * The USB protocol is a port of k230_flash_py 1.4.0 (MIT, Copyright (c) 2025 Canaan INC.,
 * https://github.com/kendryte/k230_flash_py): BootROM loader handoff over EP0 plus one bulk pair,
 * then the KBURN command set spoken by the loader. Its transfer sequence is checked against
 * k230-flash 1.4.0 itself in test/ (byte for byte, against a simulated device).
 * loader_spi_nand.bin next to this file comes unchanged from that release; see
 * LICENSE.k230_flash_py and loader_spi_nand.bin.PROVENANCE.md.
 *
 * No dependencies and no build step. WebUSB exists only in Chromium-based desktop browsers.
 */

const VENDOR_ID = 0x29f1;
const PRODUCT_ID = 0x0230;

const LOADER_URL = new URL('./loader_spi_nand.bin', import.meta.url);
const LOADER_SHA256 = '685215d34c1567e39f919b8dfd462e276c167061293bbce74fcfd62d28bb9c1f';
const LOADER_SIZE = 427000;
const LOADER_ADDRESS = 0x80360000; // DEFAULT_LOADER_ADDRESS
const LOADER_PAGE_SIZE = 1000; // K230_SRAM_PAGE_SIZE

// EP0 vendor requests (usb_utils.py)
const EP0_GET_CPU_INFO = 0;
const EP0_SET_DATA_ADDRESS = 1;
const EP0_PROG_START = 4;
const STAGE_INVALID = 0;
const STAGE_BROM = 1;
const STAGE_UBOOT = 2;

// KBURN protocol (burners.py)
const KBURN_MEDIUM_SPI_NAND = 3;
const KBURN_CMD_NONE = 0x00;
const KBURN_CMD_REBOOT = 0x01;
const KBURN_CMD_DEV_PROBE = 0x10;
const KBURN_CMD_DEV_GET_INFO = 0x11;
const KBURN_CMD_WRITE_LBA = 0x21;
const CMD_FLAG_DEV_TO_HOST = 0x8000;
const PACKET_SIZE = 60;
const HEADER_SIZE = 6;
const MAX_DATA_SIZE = PACKET_SIZE - HEADER_SIZE;
const KBURN_RESULT_OK = 0x1;
const REBOOT_MARK = 0x52626f74n;

// Timeouts in ms, as in k230-flash 1.4.0
const USB_TIMEOUT = 1000;
const DATA_TIMEOUT = 15000;
const WRITE_ACK_TIMEOUT = 30000;
const DRAIN_TIMEOUT = 50;
const MAX_DRAIN_PACKETS = 4;
const LOADER_ENUMERATION_TIMEOUT = 15000;
const LOADER_FALLBACK_TIMEOUT = 5000;
const LOADER_BOOT_ATTEMPTS = 3;
const POLL_INTERVAL = 50;
const REBOOT_SETTLE = 2000;

// .kdimg container (kdimage.py)
const KDIMG_HEADER_MAGIC = 0x27cb8f93;
const KDIMG_PART_MAGIC = 0x91df6da4;
const KDIMG_HEADER_SIZE = 512;
const KDIMG_PART_SIZE = 256;
const MAX_PART_TBL_NUM = 512;

/* ------------------------------------------------------------------ public API */

/** True when WebUSB is available: a secure context with navigator.usb. */
export function isSupported() {
  return !!(globalThis.isSecureContext && globalThis.navigator && globalThis.navigator.usb);
}

/** Ask the browser for the K230 in flashing mode (USB 29F1:0230). Needs a user gesture. */
export function connect() {
  if (!isSupported()) {
    return Promise.reject(namedError('NotSupportedError', 'WebUSB is not available here. Use Chrome, Edge or Brave on a desktop computer, over https. On Windows the K230 also needs the WinUSB driver (install it with Zadig).'));
  }
  return navigator.usb.requestDevice({ filters: [{ vendorId: VENDOR_ID, productId: PRODUCT_ID }] });
}

/**
 * Write `source` (a Blob of the published .kdimg.gz or .kdimg bytes, or a same-origin URL) to
 * the SPI NAND of the K230 behind `device`, then reboot it.
 */
export async function flash(device, source, options = {}) {
  const { sha256, size, kdimgSha256, kdimgSize, onProgress, onLog, signal } = options;
  const log = (line) => { if (typeof onLog === 'function') { try { onLog(String(line)); } catch (e) { /* page error */ } } };
  const progress = (done, total, phase) => {
    if (typeof onProgress === 'function') { try { onProgress(done, total, phase); } catch (e) { /* page error */ } }
  };
  const ctx = { log, progress, signal };

  if (!isSupported()) throw namedError('NotSupportedError', 'WebUSB is not available in this browser.');
  if (!device || typeof device.open !== 'function') throw new TypeError('flash(): device must be the USBDevice returned by connect().');
  if (device.vendorId !== VENDOR_ID || device.productId !== PRODUCT_ID) {
    throw namedError('DeviceError', 'That USB device is not a K230 in flashing mode (expected 29F1:0230).');
  }
  if (typeof sha256 !== 'string' || !/^[0-9a-fA-F]{64}$/.test(sha256)) throw new TypeError('flash(): sha256 must be 64 hex characters.');
  if (!Number.isSafeInteger(size) || size <= 0) throw new TypeError('flash(): size must be a positive integer.');
  // Optional: the unpacked .kdimg (catalog kdimg_sha256 / kdimg_size). Checked after gunzip when given.
  if (kdimgSha256 != null && (typeof kdimgSha256 !== 'string' || !/^[0-9a-fA-F]{64}$/.test(kdimgSha256))) {
    throw new TypeError('flash(): kdimgSha256 must be 64 hex characters when given.');
  }
  if (kdimgSize != null && (!Number.isSafeInteger(kdimgSize) || kdimgSize <= 0)) throw new TypeError('flash(): kdimgSize must be a positive integer when given.');
  checkAbort(signal);

  // 1. verify: the published bytes, then the kdimg inside them. Nothing touches the device yet.
  const unpacked = { sha256: kdimgSha256 ? kdimgSha256.toLowerCase() : null, size: kdimgSize || null };
  const image = await loadImage(source, sha256.toLowerCase(), size, unpacked, ctx);

  // 2. loader: open the device; if it is still in BootROM, push the loader and wait for it.
  let dev = await openDevice(device);
  let stage = await readStage(dev);
  if (stage === STAGE_BROM) {
    dev = await bootLoaderAndWait(dev, ctx);
  } else if (stage === STAGE_UBOOT) {
    log('The device is already running the flashing loader.');
  } else {
    throw namedError('DeviceError', 'The device did not answer as a K230 in flashing mode. Power it off, hold BOOT while powering on, and try again.');
  }

  // 3. probe, write, finish (reboot).
  const burner = new UbootBurner(dev, ctx);
  await burner.init();
  await writeImage(burner, image, ctx);
  progress(0, 1, 'finish');
  await burner.reboot();
  progress(1, 1, 'finish');
  log('Done. The device was told to reboot. Unplug power and the USB cable before putting the Wi-Fi dongle back.');
}

/* ------------------------------------------------------------------ errors and helpers */

function namedError(name, message, extra) {
  const err = new Error(message);
  err.name = name;
  if (extra) Object.assign(err, extra);
  return err;
}

function abortError(extra) {
  const err = new DOMException('The flash was cancelled.', 'AbortError');
  if (extra) { try { Object.assign(err, extra); } catch (e) { /* frozen */ } }
  return err;
}

function checkAbort(signal, extra) {
  if (signal && signal.aborted) throw abortError(extra);
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const hex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
const hex32 = (n) => '0x' + (n >>> 0).toString(16).toUpperCase().padStart(8, '0');
const asBytes = (dv) => new Uint8Array(dv.buffer, dv.byteOffset, dv.byteLength);
const fmtMiB = (n) => (n / 1048576).toFixed(1) + ' MiB';

/** Race a USB promise against a timeout. WebUSB cannot cancel a transfer, so a timeout is fatal. */
function usbCall(promise, ms, what) {
  promise.catch(() => {});
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(namedError('TimeoutError', what + ': no answer from the device within ' + ms + ' ms.')), ms);
  });
  return Promise.race([promise, timeout]).then(
    (r) => { clearTimeout(timer); return r; },
    (e) => {
      clearTimeout(timer);
      if (e && (e.name === 'TimeoutError' || e.name === 'AbortError')) throw e;
      throw namedError('USBError', what + ' failed: ' + (e && e.message ? e.message : e));
    },
  );
}

async function sha256Hex(bytes) {
  return hex(new Uint8Array(await crypto.subtle.digest('SHA-256', bytes)));
}

const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();

function crc32(bytes) {
  let c = 0xffffffff;
  for (let i = 0; i < bytes.length; i++) c = CRC_TABLE[(c ^ bytes[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

/* ------------------------------------------------------------------ image: verify phase */

async function readSourceBytes(source, signal) {
  if (typeof Blob !== 'undefined' && source instanceof Blob) {
    return new Uint8Array(await source.arrayBuffer());
  }
  if (typeof source === 'string' || source instanceof URL) {
    const base = globalThis.location && globalThis.location.href;
    if (!base) throw new TypeError('flash(): URL sources need a page location; pass a Blob instead.');
    const url = new URL(String(source), base);
    const origin = new URL(base).origin;
    if (url.origin !== origin) throw namedError('SecurityError', 'The image URL is not on this site, so it will not be fetched.');
    const res = await fetch(url.href, { credentials: 'same-origin', cache: 'no-store', signal });
    if (!res.ok) throw namedError('NetworkError', 'The image download failed (HTTP ' + res.status + ').');
    if (res.url && new URL(res.url).origin !== origin) throw namedError('SecurityError', 'The image URL redirected to another site. Not flashing.');
    return new Uint8Array(await res.arrayBuffer());
  }
  throw new TypeError('flash(): source must be a Blob (or a same-origin URL).');
}

/** gzip ISIZE trailer: the unpacked length mod 2^32 (exact for anything under 4 GiB). */
function gzipISize(bytes) {
  if (bytes.length < 18) return 0;
  const o = bytes.length - 4;
  return (bytes[o] | (bytes[o + 1] << 8) | (bytes[o + 2] << 16) | (bytes[o + 3] << 24)) >>> 0;
}

const MAX_PREALLOC = 1024 * 1048576;

/**
 * Gunzip `blob` into one buffer. `hint` (catalog kdimg_size, else the gzip trailer) sizes the
 * buffer up front so the image is never held twice (chunk list plus copy) while it is unpacked.
 */
async function gunzip(blob, hint, signal) {
  if (typeof DecompressionStream !== 'function') throw namedError('NotSupportedError', 'This browser cannot decompress .gz images.');
  const stream = blob.stream().pipeThrough(new DecompressionStream('gzip'));
  const reader = stream.getReader();
  let out = new Uint8Array(hint > 0 && hint <= MAX_PREALLOC ? hint : 16 * 1048576);
  let total = 0;
  try {
    for (;;) {
      checkAbort(signal);
      const { done, value } = await reader.read();
      if (done) break;
      if (total + value.length > out.length) {
        if (total + value.length > 4 * MAX_PREALLOC) throw new Error('unpacked image is implausibly large');
        const grown = new Uint8Array(Math.max(out.length * 2, total + value.length));
        grown.set(out.subarray(0, total), 0);
        out = grown;
      }
      out.set(value, total);
      total += value.length;
    }
  } catch (e) {
    reader.cancel().catch(() => {});
    if (e && e.name === 'AbortError') throw e;
    throw namedError('ImageError', 'The .gz image could not be decompressed: ' + (e && e.message ? e.message : e) + '. Nothing was written.');
  }
  return total === out.length ? out : out.slice(0, total);
}

/** Parse and validate a .kdimg the way kdimage.py does. Returns { header, items, maxOffset }. */
function parseKdimg(bytes) {
  const bad = (m) => namedError('ImageError', 'Not a valid .kdimg: ' + m);
  if (bytes.length < KDIMG_HEADER_SIZE) throw bad('shorter than its header');
  const dv = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const text = (off, len) => {
    let end = off + len;
    while (end > off && bytes[end - 1] === 0) end--;
    return new TextDecoder().decode(bytes.subarray(off, end));
  };
  const magic = dv.getUint32(0, true);
  if (magic !== KDIMG_HEADER_MAGIC) throw bad('wrong header magic ' + hex32(magic));
  const header = {
    crc32: dv.getUint32(4, true),
    flag: dv.getUint32(8, true),
    version: dv.getUint32(12, true),
    partCount: dv.getUint32(16, true),
    partTableCrc32: dv.getUint32(20, true),
    imageInfo: text(24, 32),
    chipInfo: text(56, 32),
    boardInfo: text(88, 64),
  };
  const hdr = bytes.slice(0, KDIMG_HEADER_SIZE);
  hdr.fill(0, 4, 8);
  if (crc32(hdr) !== header.crc32) throw bad('header CRC32 mismatch');
  if (header.partCount > MAX_PART_TBL_NUM) throw bad('implausible partition count ' + header.partCount);
  const tblEnd = KDIMG_HEADER_SIZE + header.partCount * KDIMG_PART_SIZE;
  if (bytes.length < tblEnd) throw bad('partition table is truncated');
  if (crc32(bytes.subarray(KDIMG_HEADER_SIZE, tblEnd)) !== header.partTableCrc32) throw bad('partition table CRC32 mismatch');

  const items = [];
  let maxOffset = 0;
  for (let i = 0; i < header.partCount; i++) {
    const o = KDIMG_HEADER_SIZE + i * KDIMG_PART_SIZE;
    const p = { magic: dv.getUint32(o, true), offset: dv.getUint32(o + 4, true), size: dv.getUint32(o + 8, true),
      eraseSize: dv.getUint32(o + 12, true), maxSize: dv.getUint32(o + 16, true) };
    let q;
    if (header.version >= 2) { // "<5I4xQII32s32s"
      p.flag = Number(dv.getBigUint64(o + 24, true));
      q = o + 32;
    } else { // "<8I32s32s"
      p.flag = dv.getUint32(o + 20, true);
      q = o + 24;
    }
    p.contentOffset = dv.getUint32(q, true);
    p.contentSize = dv.getUint32(q + 4, true);
    p.sha256 = hex(bytes.subarray(q + 8, q + 40));
    p.name = text(q + 40, 32);
    if (p.magic !== KDIMG_PART_MAGIC) throw bad('wrong magic for part ' + i);
    p.writeSize = Math.max(p.contentSize, p.size);
    maxOffset = Math.max(maxOffset, p.offset + p.maxSize);
    items.push(p);
  }
  items.sort((a, b) => a.offset - b.offset); // stable, like list.sort()
  return { header, items, maxOffset };
}

async function loadImage(source, sha256, size, unpacked, ctx) {
  const { log, progress, signal } = ctx;
  progress(0, size, 'verify');
  let published = await readSourceBytes(source, signal);
  checkAbort(signal);
  if (published.length !== size) {
    throw namedError('ImageError', 'The image is ' + published.length + ' bytes but should be ' + size + '. Nothing was written.');
  }
  const got = await sha256Hex(published);
  if (got !== sha256) throw namedError('ImageError', 'SHA-256 mismatch: expected ' + sha256 + ', got ' + got + '. Nothing was written.');
  log('Image bytes match the catalog (' + size + ' bytes, SHA-256 ' + sha256.slice(0, 16) + '...).');

  let bytes = published;
  if (published.length >= 2 && published[0] === 0x1f && published[1] === 0x8b) {
    log('Decompressing the .gz image in the browser...');
    // Stream from the caller's Blob when there is one, and drop our copy of the packed bytes.
    const packed = typeof Blob !== 'undefined' && source instanceof Blob ? source : new Blob([published]);
    const hint = unpacked.size || gzipISize(published);
    published = null;
    bytes = null;
    bytes = await gunzip(packed, hint, signal);
    log('Decompressed to ' + bytes.length + ' bytes.');
  }
  checkAbort(signal);
  if (unpacked.size && bytes.length !== unpacked.size) {
    throw namedError('ImageError', 'The unpacked image is ' + bytes.length + ' bytes but should be ' + unpacked.size + '. Nothing was written.');
  }
  if (unpacked.sha256) {
    const got2 = await sha256Hex(bytes);
    if (got2 !== unpacked.sha256) throw namedError('ImageError', 'Unpacked image SHA-256 mismatch: expected ' + unpacked.sha256 + ', got ' + got2 + '. Nothing was written.');
    log('Unpacked image matches the catalog (' + bytes.length + ' bytes, SHA-256 ' + unpacked.sha256.slice(0, 16) + '...).');
  }

  const image = parseKdimg(bytes);
  const { header, items } = image;
  log('Image: ' + header.imageInfo + ', chip ' + header.chipInfo + ', board ' + header.boardInfo + ', ' + items.length + ' partitions.');
  const total = items.reduce((n, p) => n + p.contentSize, 0);
  let done = 0;
  for (const p of items) {
    checkAbort(signal);
    if (p.contentOffset + p.contentSize > bytes.length) {
      throw namedError('ImageError', 'Partition ' + p.name + ' runs past the end of the image. Nothing was written.');
    }
    const digest = await sha256Hex(bytes.subarray(p.contentOffset, p.contentOffset + p.contentSize));
    if (digest !== p.sha256) {
      throw namedError('ImageError', 'Partition ' + p.name + ' fails its SHA-256 check. Nothing was written.');
    }
    done += p.contentSize;
    progress(done, total, 'verify');
  }
  log('All ' + items.length + ' partition checksums verified.');
  image.bytes = bytes;
  return image;
}

async function loadLoader() {
  const res = await fetch(LOADER_URL.href, { cache: 'no-cache' });
  if (!res.ok) throw namedError('NetworkError', 'Could not load loader_spi_nand.bin (HTTP ' + res.status + ').');
  const bytes = new Uint8Array(await res.arrayBuffer());
  if (bytes.length !== LOADER_SIZE || (await sha256Hex(bytes)) !== LOADER_SHA256) {
    throw namedError('ImageError', 'loader_spi_nand.bin on this site does not match the expected file. Not flashing.');
  }
  return bytes;
}

/* ------------------------------------------------------------------ device access */

/**
 * pyusb's dev.set_configuration(), plus claiming the interfaces that hold the bulk pair.
 * WebUSB issues SET_CONFIGURATION every time and drops claims, so claim again after each call.
 */
async function configure(dev, tolerant) {
  const value = dev.configurations && dev.configurations[0] ? dev.configurations[0].configurationValue : 1;
  try {
    await dev.selectConfiguration(value);
  } catch (e) {
    if (!tolerant) throw namedError('USBError', 'Could not configure the USB device: ' + (e && e.message ? e.message : e));
  }
  const ep = { in: null, out: null, ifaces: [] };
  const cfg = dev.configuration;
  if (cfg) {
    for (const iface of cfg.interfaces) {
      for (const e of (iface.alternate || iface.alternates[0]).endpoints) {
        if (e.type !== 'bulk') continue;
        if (e.direction === 'in' && !ep.in) { ep.in = e.endpointNumber; ep.ifaces.push(iface.interfaceNumber); }
        if (e.direction === 'out' && !ep.out) { ep.out = e.endpointNumber; ep.ifaces.push(iface.interfaceNumber); }
      }
    }
  }
  if (!ep.in || !ep.out) throw namedError('DeviceError', 'The device has no bulk endpoint pair. It may still be restarting; try again.');
  for (const n of new Set(ep.ifaces)) {
    try {
      await dev.claimInterface(n);
    } catch (e) {
      if (e && e.name === 'SecurityError') {
        throw namedError('SecurityError', 'The browser will not let this page use the K230 interface (protected USB class).');
      }
      throw namedError('USBError', 'Could not claim the USB interface. Close other programs that use the device (k230-flash, burning tools). '
        + 'On Windows, install the WinUSB driver for 29F1:0230 with Zadig. (' + (e && e.message ? e.message : e) + ')');
    }
  }
  return ep;
}

async function openDevice(dev) {
  if (!dev.opened) {
    try {
      await dev.open();
    } catch (e) {
      throw namedError('USBError', 'Could not open the USB device. On Windows, install the WinUSB driver for 29F1:0230 with Zadig; '
        + 'on Linux, add the udev rule from the instructions. (' + (e && e.message ? e.message : e) + ')');
    }
  }
  await configure(dev, false); // init_device()
  return dev;
}

async function readStage(dev) {
  let r;
  try {
    r = await usbCall(dev.controlTransferIn({ requestType: 'vendor', recipient: 'device', request: EP0_GET_CPU_INFO, value: 0, index: 0 }, 32),
      USB_TIMEOUT, 'GET_CPU_INFO');
  } catch (e) {
    return STAGE_INVALID;
  }
  if (r.status !== 'ok' || !r.data) return STAGE_INVALID;
  const info = new TextDecoder().decode(asBytes(r.data)).trim();
  if (info.includes('Uboot Stage')) return STAGE_UBOOT;
  if (info.includes('K230')) return STAGE_BROM;
  return STAGE_INVALID;
}

async function ctrlOut(dev, request, address, what) {
  const r = await usbCall(dev.controlTransferOut({ requestType: 'vendor', recipient: 'device', request,
    value: (address >>> 16) & 0xffff, index: address & 0xffff }), USB_TIMEOUT, what);
  if (r.status !== 'ok') throw namedError('USBError', what + ' failed: status ' + r.status);
}

/** handle_bootrom_mode() + _boot_loader_and_wait(). Returns the loader-stage USBDevice. */
async function bootLoaderAndWait(dev, ctx) {
  const { log, progress, signal } = ctx;
  const loader = await loadLoader();
  let lastError = null;
  for (let attempt = 1; attempt <= LOADER_BOOT_ATTEMPTS; attempt++) {
    checkAbort(signal);
    log('Device is in BootROM. Sending the SPI NAND loader (' + loader.length + ' bytes)...');
    const ep = await configure(dev, true); // K230BROMBurner(): set_configuration errors are only logged
    await ctrlOut(dev, EP0_SET_DATA_ADDRESS, LOADER_ADDRESS, 'SET_DATA_ADDRESS');
    const pages = Math.ceil(loader.length / LOADER_PAGE_SIZE);
    for (let page = 0; page < pages; page++) {
      checkAbort(signal); // safe: the device stays in BootROM until PROG_START
      const chunk = loader.subarray(page * LOADER_PAGE_SIZE, (page + 1) * LOADER_PAGE_SIZE);
      const r = await usbCall(dev.transferOut(ep.out, chunk), USB_TIMEOUT, 'Loader upload');
      if (r.status !== 'ok' || r.bytesWritten !== chunk.length) {
        throw namedError('USBError', 'Loader upload was short: ' + r.bytesWritten + ' of ' + chunk.length + ' bytes.');
      }
      progress(Math.min((page + 1) * LOADER_PAGE_SIZE, loader.length), loader.length, 'loader');
    }
    checkAbort(signal);
    await ctrlOut(dev, EP0_PROG_START, LOADER_ADDRESS, 'PROG_START');
    log('Loader started. Waiting for the device to come back in loader mode...');
    try { await dev.close(); } catch (e) { /* already gone */ }

    const next = await waitForStage(STAGE_UBOOT, LOADER_ENUMERATION_TIMEOUT, signal);
    if (next) { log('Loader is running.'); return next; }
    lastError = 'it did not reappear within ' + LOADER_ENUMERATION_TIMEOUT / 1000 + ' s';
    if (attempt >= LOADER_BOOT_ATTEMPTS) break;
    const brom = await waitForStage(STAGE_BROM, LOADER_FALLBACK_TIMEOUT, signal);
    if (!brom) break;
    log('The device fell back to BootROM. Retrying the loader (attempt ' + (attempt + 1) + ' of ' + LOADER_BOOT_ATTEMPTS + ').');
    dev = brom;
  }
  throw namedError('ReconnectRequiredError',
    'The device restarted into its flashing loader, but the browser needs your permission again (' + lastError + '). '
    + 'Press Connect, choose the device again, then press Flash. Nothing has been written yet. '
    + 'If no device is listed, power the miner off and start again from the BOOT button step.');
}

/**
 * wait_for_device_mode(): poll the devices this page may already use until one answers EP0 in
 * the expected stage. A device without a serial number loses its permission when it
 * re-enumerates, so it will not show up here and the caller asks the user to connect again.
 */
async function waitForStage(expected, timeoutMs, signal) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    checkAbort(signal);
    let devices = [];
    try { devices = await navigator.usb.getDevices(); } catch (e) { devices = []; }
    for (const d of devices) {
      if (d.vendorId !== VENDOR_ID || d.productId !== PRODUCT_ID) continue;
      try {
        if (!d.opened) await d.open();
        if ((await readStage(d)) === expected) {
          await configure(d, false); // dev.set_configuration() once ready
          return d;
        }
      } catch (e) { /* mid-reboot */ }
      try { await d.close(); } catch (e) { /* ignore */ }
    }
    await sleep(POLL_INTERVAL);
  }
  return null;
}

/** K230UBOOTBurner: the KBURN command protocol spoken by the loader. */
class UbootBurner {
  constructor(dev, ctx) {
    this.dev = dev;
    this.ctx = ctx;
    this.pendingIn = null; // a bulk IN that outlived a drain timeout; the next read reuses it
  }

  async init() {
    this.ep = await configure(this.dev, false); // set_configuration() + _discover_endpoints()
    this.ctx.progress(0, 2, 'probe');
    await this.probe();
    this.ctx.progress(1, 2, 'probe');
    await this.getCapacity();
    this.ctx.progress(2, 2, 'probe');
  }

  /** Bulk IN of one 60-byte packet. Returns null on timeout and keeps the transfer for the next read. */
  async readPacket(timeoutMs) {
    if (!this.pendingIn) {
      this.pendingIn = this.dev.transferIn(this.ep.in, PACKET_SIZE);
      this.pendingIn.catch(() => {});
    }
    const p = this.pendingIn;
    let timer;
    const t = new Promise((resolve) => { timer = setTimeout(() => resolve(null), timeoutMs); });
    let r;
    try {
      r = await Promise.race([p, t]);
    } catch (e) {
      clearTimeout(timer);
      this.pendingIn = null;
      throw namedError('USBError', 'USB read failed: ' + (e && e.message ? e.message : e));
    }
    clearTimeout(timer);
    if (r === null) return null;
    this.pendingIn = null;
    if (r.status !== 'ok' || !r.data) throw namedError('USBError', 'USB read failed: status ' + r.status);
    return asBytes(r.data);
  }

  async writeOut(data, timeoutMs, what) {
    const r = await usbCall(this.dev.transferOut(this.ep.out, data), timeoutMs, what);
    if (r.status !== 'ok' || r.bytesWritten !== data.length) {
      throw namedError('USBError', what + ' was short: ' + r.bytesWritten + ' of ' + data.length + ' bytes.');
    }
  }

  async sendCmd(cmd, data, expectedLength) {
    if (data.length > MAX_DATA_SIZE) throw new RangeError('command data too large');
    const packet = new Uint8Array(PACKET_SIZE);
    const dv = new DataView(packet.buffer);
    dv.setUint16(0, cmd, true);
    dv.setUint16(2, 0, true);
    dv.setUint16(4, data.length, true);
    packet.set(data, HEADER_SIZE);
    await this.writeOut(packet, USB_TIMEOUT, 'Command 0x' + cmd.toString(16));
    if (expectedLength === 0) return null;
    const resp = await this.readPacket(USB_TIMEOUT);
    if (resp === null) throw namedError('TimeoutError', 'No answer to command 0x' + cmd.toString(16) + '.');
    if (resp.length < HEADER_SIZE) throw namedError('USBError', 'Response too short (' + resp.length + ' bytes).');
    const rv = new DataView(resp.buffer, resp.byteOffset, resp.byteLength);
    const rCmd = rv.getUint16(0, true);
    const rResult = rv.getUint16(2, true);
    const rSize = rv.getUint16(4, true);
    if (rCmd !== (cmd | CMD_FLAG_DEV_TO_HOST)) {
      throw namedError('USBError', 'Response out of step: got 0x' + rCmd.toString(16) + ' for command 0x' + cmd.toString(16) + '.');
    }
    if (rResult !== KBURN_RESULT_OK && cmd !== KBURN_CMD_NONE) {
      const reason = new TextDecoder().decode(resp.subarray(HEADER_SIZE, HEADER_SIZE + rSize)).trim();
      throw namedError('DeviceError', 'The device reported error 0x' + rResult.toString(16) + (reason ? ': ' + reason : '. Is the flash chip present?'));
    }
    if (rSize !== expectedLength) {
      throw namedError('USBError', 'Response length ' + rSize + ', expected ' + expectedLength + '.');
    }
    return resp.slice(HEADER_SIZE, HEADER_SIZE + rSize);
  }

  /** kburn_nop(): drain stale packets, then KBURN_CMD_NONE. */
  async nop() {
    for (let i = 0; i < MAX_DRAIN_PACKETS; i++) {
      let r;
      try { r = await this.readPacket(DRAIN_TIMEOUT); } catch (e) { break; }
      if (r === null) break;
    }
    await this.sendCmd(KBURN_CMD_NONE, new Uint8Array(0), 16);
  }

  async probe() {
    await this.nop();
    const resp = await this.sendCmd(KBURN_CMD_DEV_PROBE, new Uint8Array([KBURN_MEDIUM_SPI_NAND, 0xff]), 16);
    const dv = new DataView(resp.buffer, resp.byteOffset, resp.byteLength);
    this.outChunkSize = Number(dv.getBigUint64(0, true));
    this.inChunkSize = Number(dv.getBigUint64(8, true));
    if (!(this.outChunkSize > 0)) throw namedError('DeviceError', 'The loader returned an invalid chunk size.');
  }

  async getCapacity() {
    const resp = await this.sendCmd(KBURN_CMD_DEV_GET_INFO, new Uint8Array(0), 32);
    const dv = new DataView(resp.buffer, resp.byteOffset, resp.byteLength);
    this.capacity = Number(dv.getBigUint64(0, true));
    this.blkSize = Number(dv.getBigUint64(8, true));
    this.eraseSize = Number(dv.getBigUint64(16, true));
    this.ctx.log('Flash: ' + fmtMiB(this.capacity) + ', block ' + this.blkSize + ' bytes, erase block ' + this.eraseSize + ' bytes.');
  }

  async writeStart(offset, size) {
    if (this.blkSize && offset % this.blkSize !== 0) throw namedError('ImageError', 'Partition offset ' + hex32(offset) + ' is not block aligned.');
    if (this.capacity && offset + size > this.capacity) throw namedError('ImageError', 'Write past the end of the flash.');
    await this.nop();
    const cfg = new Uint8Array(32);
    const dv = new DataView(cfg.buffer);
    dv.setBigUint64(0, BigInt(offset), true);
    dv.setBigUint64(8, BigInt(size), true);
    dv.setBigUint64(16, BigInt(size), true);
    dv.setBigUint64(24, 0n, true);
    await this.sendCmd(KBURN_CMD_WRITE_LBA, cfg, 8);
  }

  async writeEnd() {
    const resp = await this.readPacket(WRITE_ACK_TIMEOUT);
    if (resp === null) throw namedError('TimeoutError', 'The device did not confirm the write.');
    if (resp.length < HEADER_SIZE) throw namedError('USBError', 'Write confirmation too short.');
    const rv = new DataView(resp.buffer, resp.byteOffset, resp.byteLength);
    const rCmd = rv.getUint16(0, true);
    const rResult = rv.getUint16(2, true);
    const msg = new TextDecoder().decode(resp.subarray(HEADER_SIZE, HEADER_SIZE + rv.getUint16(4, true)));
    if (rCmd !== (KBURN_CMD_WRITE_LBA | CMD_FLAG_DEV_TO_HOST)) throw namedError('USBError', 'Write confirmation out of step.');
    if (rResult !== KBURN_RESULT_OK) throw namedError('DeviceError', 'The device reported a write failure: ' + msg);
  }

  /** reboot(): nop, KBURN_CMD_REBOOT, then give the device time. A USB error here is expected. */
  async reboot() {
    try {
      await this.nop();
      const cfg = new Uint8Array(8);
      new DataView(cfg.buffer).setBigUint64(0, REBOOT_MARK, true);
      await this.sendCmd(KBURN_CMD_REBOOT, cfg, 0);
    } catch (e) {
      this.ctx.log('Reboot command: ' + (e && e.message ? e.message : e) + ' (the device may already be restarting).');
    }
    await sleep(REBOOT_SETTLE);
    try { await this.dev.close(); } catch (e) { /* gone */ }
  }
}

/** write_kdimg(): every partition in offset order, payload then 0xFF padding to its size. */
async function writeImage(burner, image, ctx) {
  const { log, progress, signal } = ctx;
  const { items, bytes, maxOffset } = image;
  if (maxOffset > burner.capacity) throw namedError('ImageError', 'The image is larger than the flash (' + fmtMiB(maxOffset) + ' > ' + fmtMiB(burner.capacity) + ').');
  for (const p of items) {
    if (p.offset + p.writeSize > burner.capacity) throw namedError('ImageError', 'Partition ' + p.name + ' runs past the end of the flash.');
  }
  checkAbort(signal); // last point where nothing has been written

  const total = items.reduce((n, p) => n + p.writeSize, 0);
  const chunkSize = burner.outChunkSize;
  const started = Date.now();
  let done = 0;
  const written = [];
  progress(0, total, 'write');
  for (const p of items) {
    if (signal && signal.aborted) {
      log('Stopped after ' + written.length + ' of ' + items.length + ' partitions. The miner will not boot until a full flash completes.');
      throw abortError({ partitionsWritten: written.slice() });
    }
    log('Writing ' + p.name + ' at ' + hex32(p.offset) + ' (' + p.writeSize + ' bytes)...');
    let warned = false;
    await burner.writeStart(p.offset, p.writeSize);
    for (let sent = 0; sent < p.writeSize;) {
      if (signal && signal.aborted && !warned) {
        warned = true;
        log('Cancel requested. Finishing ' + p.name + ' first so the device stays in a known state...');
      }
      const n = Math.min(chunkSize, p.writeSize - sent);
      await burner.writeOut(paddedChunk(bytes, p, sent, n), DATA_TIMEOUT, 'Write ' + p.name);
      sent += n;
      done += n;
      progress(done, total, 'write');
    }
    if (p.writeSize % chunkSize === 0) await burner.writeOut(new Uint8Array(0), DATA_TIMEOUT, 'Write ' + p.name); // ZLP
    await burner.writeEnd();
    written.push(p.name);
  }
  const secs = (Date.now() - started) / 1000;
  log('All ' + items.length + ' partitions written in ' + secs.toFixed(1) + ' s.');
}

/** `n` bytes of partition `p` from `pos`: payload, then 0xFF. */
function paddedChunk(bytes, p, pos, n) {
  const contentLeft = p.contentSize - pos;
  if (contentLeft >= n) return bytes.subarray(p.contentOffset + pos, p.contentOffset + pos + n);
  const out = new Uint8Array(n).fill(0xff);
  if (contentLeft > 0) out.set(bytes.subarray(p.contentOffset + pos, p.contentOffset + p.contentSize), 0);
  return out;
}
