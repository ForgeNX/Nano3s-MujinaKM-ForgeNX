// Node test harness for assets/js/k230-flasher.js against the simulated K230 (fake_k230.mjs).
//
//   node run_tests.mjs --stock STOCK.kdimg --kdimg IMG.kdimg --gz IMG.kdimg.gz --py-logs DIR --out DIR
//
// --py-logs holds the reference logs from run_py.py (k230-flash 1.4.0 itself):
//   py-stock-brom.jsonl, py-img-brom.jsonl, py-img-uboot.jsonl
import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { dirname, join, resolve } from 'node:path';
import { Model } from './fake_k230.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const args = Object.fromEntries(process.argv.slice(2).reduce((a, v, i, l) => (v.startsWith('--') ? [...a, [v.slice(2), l[i + 1]]] : a), []));
for (const k of ['stock', 'kdimg', 'gz', 'py-logs', 'out']) if (!args[k]) { console.error('missing --' + k); process.exit(2); }
mkdirSync(args.out, { recursive: true });
const spec = JSON.parse(readFileSync(join(here, 'fake-device.json'), 'utf8'));
const sha = (b) => createHash('sha256').update(b).digest('hex');

// ---- browser environment --------------------------------------------------------------
const ORIGIN = 'https://karpuzmining.com';
const served = new Map(); // same-origin path -> local file
globalThis.isSecureContext = true;
Object.defineProperty(globalThis, 'location', { value: new URL(ORIGIN + '/flash/'), configurable: true, writable: true });
const realFetch = globalThis.fetch;
let fetchLog = [];
globalThis.fetch = async (url, init = {}) => {
  const u = new URL(url);
  fetchLog.push(u.href);
  if (init.signal && init.signal.aborted) throw new DOMException('aborted', 'AbortError');
  if (u.protocol === 'file:') return new Response(readFileSync(fileURLToPath(u)));
  if (u.origin === ORIGIN && served.has(u.pathname)) return new Response(readFileSync(served.get(u.pathname)));
  if (u.origin === ORIGIN) return new Response('not found', { status: 404 });
  throw new Error('test fetch: refusing network access to ' + u.href);
};
let model;
function useModel(m) {
  model = m;
  Object.defineProperty(globalThis, 'navigator', { value: { usb: m.usb() }, configurable: true, writable: true });
}

const flasher = await import(pathToFileURL(resolve(here, '../assets/js/k230-flasher.js')).href);

// ---- helpers ---------------------------------------------------------------------------
const results = [];
async function test(name, fn) {
  const t = Date.now();
  try {
    const detail = await fn();
    results.push({ name, ok: true, ms: Date.now() - t, ...(detail || {}) });
    console.log('PASS', name);
  } catch (e) {
    results.push({ name, ok: false, ms: Date.now() - t, error: String(e && e.stack || e) });
    console.log('FAIL', name, '\n   ', e && e.message);
  }
}
function assert(c, m) { if (!c) throw new Error('assertion failed: ' + m); }
function blobOf(path) { return new Blob([readFileSync(path)]); }
function published(path) { const b = readFileSync(path); return { sha256: sha(b), size: b.length }; }
function opts(pub, extra = {}) {
  const phases = [];
  const lines = [];
  return {
    phases, lines,
    o: { ...pub, onLog: (l) => lines.push(l), onProgress: (d, t, p) => { if (phases[phases.length - 1] !== p) phases.push(p); }, ...extra },
  };
}
function readLog(p) { return readFileSync(p, 'utf8').split('\n').filter(Boolean); }
function compare(jsLines, pyLines, label) {
  const js = jsLines.join('\n') + '\n';
  const py = pyLines.join('\n') + '\n';
  writeFileSync(join(args.out, label + '.js.jsonl'), js);
  if (js !== py) {
    const n = Math.min(jsLines.length, pyLines.length);
    let i = 0;
    while (i < n && jsLines[i] === pyLines[i]) i++;
    throw new Error(label + ': logs differ at line ' + (i + 1) + '\n  js: ' + (jsLines[i] || '<end>').slice(0, 200) + '\n  py: ' + (pyLines[i] || '<end>').slice(0, 200));
  }
  return { transfers: jsLines.length, log_sha256: sha(js) };
}
function expectedFlash(path) {
  // Independent of both hosts: 0xFF everywhere, each part's payload at its offset, 0xFF padding.
  const img = readFileSync(path);
  const f = new Uint8Array(spec.uboot.capacity).fill(0xff);
  const n = img.readUInt32LE(16);
  for (let i = 0; i < n; i++) {
    const o = 512 + i * 256;
    f.set(img.subarray(img.readUInt32LE(o + 24), img.readUInt32LE(o + 24) + img.readUInt32LE(o + 28)), img.readUInt32LE(o + 4));
  }
  return sha(f);
}
async function rejects(p, check, label) {
  try { await p; } catch (e) { check(e); return e; }
  throw new Error(label + ': expected a rejection');
}
const pyDir = args['py-logs'];
const pyStock = readLog(join(pyDir, 'py-stock-brom.jsonl'));
const pyBrom = readLog(join(pyDir, 'py-img-brom.jsonl'));
const pyUboot = readLog(join(pyDir, 'py-img-uboot.jsonl'));
const flashSha = { stock: expectedFlash(args.stock), img: expectedFlash(args.kdimg) };

// ---- parity with k230-flash 1.4.0 -----------------------------------------------------------
await test('parity: stock .kdimg Blob, device in BootROM', async () => {
  useModel(new Model(spec, { start: 'brom' }));
  const dev = await flasher.connect();
  assert(!dev.opened, 'connect() must not open the device');
  const { o, phases } = opts(published(args.stock));
  await flasher.flash(dev, blobOf(args.stock), o);
  const r = compare(model.log, pyStock, 'stock-brom');
  assert(sha(model.flash) === flashSha.stock, 'simulated flash content');
  assert(phases.join(',') === 'verify,loader,probe,write,finish', 'phases ' + phases);
  return { ...r, flash_sha256: flashSha.stock, phases: phases.join(',') };
});

await test('parity: Mujina .kdimg.gz Blob (gunzip in module), device in BootROM', async () => {
  useModel(new Model(spec, { start: 'brom' }));
  const dev = await flasher.connect();
  const { o, phases, lines } = opts(published(args.gz));
  await flasher.flash(dev, blobOf(args.gz), o);
  const r = compare(model.log, pyBrom, 'img-gz-brom');
  assert(sha(model.flash) === flashSha.img, 'simulated flash content');
  assert(lines.some((l) => l.startsWith('Decompressing')), 'gunzip path used');
  return { ...r, flash_sha256: flashSha.img, phases: phases.join(',') };
});

await test('parity: Mujina raw .kdimg Blob, device already in loader stage', async () => {
  useModel(new Model(spec, { start: 'uboot' }));
  const dev = await flasher.connect();
  const { o, phases } = opts(published(args.kdimg));
  await flasher.flash(dev, blobOf(args.kdimg), o);
  const r = compare(model.log, pyUboot, 'img-uboot');
  assert(sha(model.flash) === flashSha.img, 'simulated flash content');
  assert(phases.join(',') === 'verify,probe,write,finish', 'phases ' + phases);
  return { ...r, phases: phases.join(',') };
});

await test('re-enumeration without kept permission: ReconnectRequiredError, then Connect + Flash again', async () => {
  useModel(new Model(spec, { start: 'brom', keepPermission: false }));
  const pub = published(args.gz);
  const blob = blobOf(args.gz);
  const t0 = Date.now();
  const err = await rejects(flasher.flash(await flasher.connect(), blob, opts(pub).o),
    (e) => assert(e.name === 'ReconnectRequiredError' && /Connect/.test(e.message), 'error ' + e.name), 'first flash');
  const waited = Date.now() - t0;
  const cut = pyBrom.indexOf('{"op":"attach","stage":"uboot"}');
  assert(model.log.join('\n') === pyBrom.slice(0, cut + 1).join('\n'), 'first leg equals k230-flash up to the re-enumeration');
  await flasher.flash(await flasher.connect(), blob, opts(pub).o);
  const r = compare(model.log, [...pyBrom.slice(0, cut + 1), ...pyUboot.slice(1)], 'img-reconnect');
  assert(sha(model.flash) === flashSha.img, 'simulated flash content');
  return { ...r, wait_before_prompt_ms: waited, message: err.message };
});

await test('same-origin URL source works; cross-origin URL is refused before any USB transfer', async () => {
  useModel(new Model(spec, { start: 'uboot' }));
  served.set('/wp-content/uploads/mujina/test/stock.kdimg', args.stock);
  const pub = published(args.stock);
  await rejects(flasher.flash(await flasher.connect(), 'https://github.com/x/y.kdimg', opts(pub).o),
    (e) => assert(e.name === 'SecurityError', e.name), 'cross-origin');
  assert(model.log.length === 1, 'no transfers after cross-origin refusal');
  await flasher.flash(await flasher.connect(), '/wp-content/uploads/mujina/test/stock.kdimg', opts(pub).o);
  assert(sha(model.flash) === flashSha.stock, 'flash content via URL source');
});

// ---- nothing is written unless everything checks out ------------------------------------
for (const [label, mutate, want] of [
  ['wrong sha256', (p) => ({ ...p, sha256: '0'.repeat(64) }), /SHA-256 mismatch/],
  ['wrong size', (p) => ({ ...p, size: p.size + 1 }), /bytes but should be/],
]) {
  await test('rejects ' + label + ' with no USB transfers', async () => {
    useModel(new Model(spec, { start: 'brom' }));
    await rejects(flasher.flash(await flasher.connect(), blobOf(args.stock), opts(mutate(published(args.stock))).o),
      (e) => assert(want.test(e.message), e.message), label);
    assert(model.log.length === 1, 'transfers happened: ' + model.log.length);
  });
}

await test('rejects a part whose payload fails its SHA-256 (outer hash valid) with no USB transfers', async () => {
  useModel(new Model(spec, { start: 'brom' }));
  const img = Buffer.from(readFileSync(args.stock));
  const o = 512 + 8 * 256; // rootfs_ubi entry
  img[img.readUInt32LE(o + 24) + 4096] ^= 0x01;
  const pub = { sha256: sha(img), size: img.length };
  await rejects(flasher.flash(await flasher.connect(), new Blob([img]), opts(pub).o),
    (e) => assert(/rootfs_ubi fails its SHA-256/.test(e.message), e.message), 'corrupt part');
  assert(model.log.length === 1, 'no transfers');
});

await test('rejects a corrupted kdimg header CRC with no USB transfers', async () => {
  useModel(new Model(spec, { start: 'brom' }));
  const img = Buffer.from(readFileSync(args.stock));
  img[40] ^= 0x01;
  await rejects(flasher.flash(await flasher.connect(), new Blob([img]), opts({ sha256: sha(img), size: img.length }).o),
    (e) => assert(/header CRC32/.test(e.message), e.message), 'crc');
  assert(model.log.length === 1, 'no transfers');
});

// ---- abort ----------------------------------------------------------------------------
await test('abort before start: DOMException AbortError, no transfers', async () => {
  useModel(new Model(spec, { start: 'brom' }));
  const ac = new AbortController();
  ac.abort();
  await rejects(flasher.flash(await flasher.connect(), blobOf(args.stock), opts(published(args.stock), { signal: ac.signal }).o),
    (e) => assert(e instanceof DOMException && e.name === 'AbortError', String(e)), 'abort');
  assert(model.log.length === 1, 'no transfers');
});

await test('abort during write: finishes the current partition, then AbortError', async () => {
  useModel(new Model(spec, { start: 'uboot' }));
  const ac = new AbortController();
  let fired = false;
  const { o } = opts(published(args.kdimg), { signal: ac.signal });
  const onP = o.onProgress;
  o.onProgress = (d, t, p) => { onP(d, t, p); if (p === 'write' && d > 50e6 && !fired) { fired = true; ac.abort(); } };
  const e = await rejects(flasher.flash(await flasher.connect(), blobOf(args.kdimg), o),
    (e) => assert(e instanceof DOMException && e.name === 'AbortError', String(e)), 'abort');
  const last = model.log[model.log.length - 1];
  assert(last.includes('"op":"in"') && last.includes('575249544520444f4e45'), 'last transfer is a WRITE DONE ack, got ' + last.slice(0, 80));
  assert(Array.isArray(e.partitionsWritten) && e.partitionsWritten.includes('rootfs_ubi') && !e.partitionsWritten.includes('data'), 'partitionsWritten ' + e.partitionsWritten);
  assert(!model.log.some((l) => l.includes('"stage":"uboot"') && l.includes('detach')), 'no reboot after abort');
  return { partitionsWritten: e.partitionsWritten.join(',') };
});

// ---- environment ----------------------------------------------------------------------------
await test('isSupported() and connect() outside a secure context or without a device', async () => {
  useModel(new Model(spec, { start: 'brom' }));
  assert(flasher.isSupported() === true, 'supported');
  globalThis.isSecureContext = false;
  assert(flasher.isSupported() === false, 'insecure context');
  globalThis.isSecureContext = true;
  model.unplug(model.devices[0]);
  await rejects(flasher.connect(), (e) => assert(e.name === 'NotFoundError', e.name), 'no device');
  assert(Object.keys(flasher).sort().join(',') === 'connect,flash,isSupported', 'exports ' + Object.keys(flasher));
});

writeFileSync(join(args.out, 'results.json'), JSON.stringify({ node: process.version, results }, null, 1) + '\n');
const failed = results.filter((r) => !r.ok).length;
console.log(`${results.length - failed}/${results.length} passed`);
process.exit(failed ? 1 : 0);
