// Run k230-flasher.js inside real headless Chrome against the simulated K230 (fake_k230.mjs),
// with the image fetched from a same-origin mirror path exactly as the /flash/ page does.
//
//   PUPPETEER_CORE=/path/to/node_modules/puppeteer-core/lib/puppeteer/puppeteer-core.js \
//   node run_chrome.mjs --kdimg IMG.kdimg --gz IMG.kdimg.gz --version V --py-logs DIR --out DIR [--chrome /usr/bin/google-chrome]
import http from 'node:http';
import { readFileSync, writeFileSync, readdirSync, mkdirSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { dirname, join, resolve, basename } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const args = Object.fromEntries(process.argv.slice(2).reduce((a, v, i, l) => (v.startsWith('--') ? [...a, [v.slice(2), l[i + 1]]] : a), []));
for (const k of ['kdimg', 'gz', 'version', 'py-logs', 'out']) if (!args[k]) { console.error('missing --' + k); process.exit(2); }
mkdirSync(args.out, { recursive: true });
const puppeteer = (await import(process.env.PUPPETEER_CORE || 'puppeteer-core')).default;
const sha = (b) => createHash('sha256').update(b).digest('hex');

const gz = readFileSync(args.gz);
const kd = readFileSync(args.kdimg);
const file = basename(args.gz);
const mirrorPath = '/wp-content/uploads/mujina/' + args.version + '/' + file;
let mode = 'correct';
const routes = {
  '/flash/': [join(here, 'page.html'), 'text/html; charset=utf-8'],
  '/js/k230-flasher.js': [args.flasher || resolve(here, '../../assets/js/k230-flasher.js'), 'text/javascript'],
  '/js/loader_spi_nand.bin': [resolve(here, '../../assets/js/loader_spi_nand.bin'), 'application/octet-stream'],
  '/test/fake_k230.mjs': [resolve(here, '../fake_k230.mjs'), 'text/javascript'],
  '/test/fake-device.json': [resolve(here, '../fake-device.json'), 'application/json'],
  '/test/chrome/sha256-shim.mjs': [join(here, 'sha256-shim.mjs'), 'text/javascript'],
};
const server = http.createServer((req, res) => {
  const path = new URL(req.url, 'http://x').pathname;
  if (path === mirrorPath) {
    const h = { 'Content-Type': 'application/gzip', 'Content-Length': gz.length, 'Cache-Control': 'no-store' };
    if (mode === 'content-encoding') h['Content-Encoding'] = 'gzip'; // the misconfiguration to avoid
    res.writeHead(200, h);
    return res.end(gz);
  }
  const r = routes[path];
  if (!r) { res.writeHead(404); return res.end('not found'); }
  res.writeHead(200, { 'Content-Type': r[1], 'Cache-Control': 'no-store' });
  res.end(readFileSync(r[0]));
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const origin = 'http://localhost:' + server.address().port; // localhost is a secure context

let browserPid = 0;
function rendererRss() {
  // Sum VmRSS of Chrome renderer processes under this browser.
  const ppid = new Map();
  const procs = readdirSync('/proc').filter((d) => /^\d+$/.test(d));
  for (const pid of procs) {
    try { ppid.set(Number(pid), Number(readFileSync('/proc/' + pid + '/stat', 'utf8').split(') ')[1].split(' ')[1])); } catch (e) { /* gone */ }
  }
  const under = (pid) => { for (let p = pid, n = 0; p > 1 && n < 20; p = ppid.get(p) || 0, n++) if (p === browserPid) return true; return false; };
  let total = 0;
  for (const pid of procs) {
    try {
      if (!under(Number(pid))) continue;
      const cmd = readFileSync('/proc/' + pid + '/cmdline', 'utf8');
      if (!cmd.includes('--type=renderer')) continue;
      const m = /VmRSS:\s+(\d+) kB/.exec(readFileSync('/proc/' + pid + '/status', 'utf8'));
      if (m) total += Number(m[1]) * 1024;
    } catch (e) { /* gone */ }
  }
  return total;
}

const browser = await puppeteer.launch({ executablePath: args.chrome || '/usr/bin/google-chrome', headless: true,
  args: ['--no-sandbox'] });
browserPid = browser.process().pid;
const version = await browser.version();
const asset = {
  mirror_url: origin + mirrorPath, size: gz.length, sha256: sha(gz), kdimg_size: kd.length, kdimg_sha256: sha(kd),
};
// Expected: k230-flash 1.4.0's transfer log for the same image from BootROM, and each part padded.
const pyLogSha = sha(readFileSync(join(args['py-logs'], 'py-img-brom.jsonl')));
const nParts = kd.readUInt32LE(16);
const expected = [];
for (let i = 0; i < nParts; i++) {
  const o = 512 + i * 256;
  const off = kd.readUInt32LE(o + 4), size = kd.readUInt32LE(o + 8), co = kd.readUInt32LE(o + 24), cs = kd.readUInt32LE(o + 28);
  const ws = Math.max(size, cs);
  const b = Buffer.alloc(ws, 0xff); kd.copy(b, 0, co, co + cs);
  expected.push({ offset: off, size: ws, sha256: sha(b) });
}
expected.sort((a, b) => a.offset - b.offset);

const results = [];
async function run(name, cfg, check) {
  const page = await browser.newPage();
  await page.goto(origin + '/flash/');
  await page.waitForFunction('window.ready === true');
  let peak = 0;
  const timer = setInterval(() => { peak = Math.max(peak, rendererRss()); }, 50);
  const base = rendererRss();
  const r = await page.evaluate((c) => window.runFlash(c), { asset, ...cfg });
  clearInterval(timer);
  await page.close();
  r.renderer_rss_base_mib = Math.round(base / 1048576);
  r.renderer_rss_peak_mib = Math.round(peak / 1048576);
  let ok = true, why = '';
  try { check(r); } catch (e) { ok = false; why = e.message; }
  results.push({ name, pass: ok, why, ...r, lines: r.lines.slice(-6), flash_ok: r.ok });
  console.log(ok ? 'PASS' : 'FAIL', name, why ? '\n    ' + why : '', r.error ? '\n    ' + r.error : '');
}
const assert = (c, m) => { if (!c) throw new Error(m); };

mode = 'correct';
await run('Chrome: mirrored .kdimg.gz (application/gzip, no Content-Encoding), BootROM start, page download flow', { start: 'brom', passUnpacked: true }, (r) => {
  assert(r.ok, 'flash failed: ' + r.error);
  assert(r.secure, 'not a secure context');
  assert(r.logSha === pyLogSha, 'transfer log differs from k230-flash 1.4.0 (' + r.logSha + ' vs ' + pyLogSha + ')');
  assert(r.phases.join(',') === 'verify,loader,probe,write,finish', 'phases ' + r.phases);
  assert(r.writes.length === expected.length, r.writes.length + ' writes');
  r.writes.forEach((w, i) => {
    const e = expected[i];
    assert(w.offset === e.offset && w.size === e.size && w.sent === e.size && w.done, 'write ' + i + ' geometry');
    assert(w.flashSha === e.sha256, 'write ' + i + ' flash bytes');
  });
});
mode = 'content-encoding';
await run('Chrome: misconfigured server (Content-Encoding: gzip on the .gz) is refused before any USB transfer', { start: 'brom' }, (r) => {
  assert(!r.ok && /download is 129232128 bytes/.test(r.error), 'expected the size refusal, got ' + r.error);
});

await browser.close();
server.close();
writeFileSync(join(args.out, 'chrome-results.json'), JSON.stringify({ chrome: version, py_log_sha256: pyLogSha, results }, null, 1) + '\n');
const failed = results.filter((r) => !r.pass).length;
console.log(`${results.length - failed}/${results.length} passed (${version})`);
process.exit(failed ? 1 : 0);
