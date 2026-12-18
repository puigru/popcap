// Headless runner: the same runtime and JSPI scheduling as the browser, on Node.
//   node web/run-node.mjs <game folder> <exe> [--trace=Api1,Api2] [--seconds=N]
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { Worker } from 'node:worker_threads';
import init, * as rt from './pkg/popcap_web.js';

const [dir, exe] = process.argv.slice(2);
const opt = Object.fromEntries(process.argv.slice(4).map(a => a.replace(/^--/, '').split('=')));
const seconds = Number(opt.seconds ?? 20);

const wasm = await init({ module_or_path: fs.readFileSync(new URL('./pkg/popcap_web_bg.wasm', import.meta.url)) });
const suspenders = {
  wait: new WebAssembly.Suspending(rt.rt_wait),
  yield_: new WebAssembly.Suspending(rt.rt_yield),
};
let frames = 0;
const t0 = performance.now();
const outDir = opt.out ?? '/tmp/popcap-out';
fs.mkdirSync(outDir, { recursive: true });
// tier 2: --tier2=THRESHOLD compiles hot functions with LLVM in a worker thread
const tier2 = Number(opt.tier2 ?? 0);
// --tier2cache=DIR: compiled modules keyed by the sha256 of their LLVM IR
const cacheDir = opt.tier2cache;
if (cacheDir) fs.mkdirSync(cacheDir, { recursive: true });
let cacheHits = 0;
const toolchain = rt.tier2_toolchain();
const jobs = new Map();
let seq = 0;
let worker = null;
if (tier2 > 0) {
  worker = new Worker(new URL('./js/tier2-worker.js', import.meta.url));
  worker.unref();
  worker.on('message', (data) => {
    const job = jobs.get(data.id);
    jobs.delete(data.id);
    if (!data.ok) console.log('tier 2 failed for', job.addr.toString(16), data.error.slice(0, 500));
    else if (opt.tier2log) console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'tier 2:', job.addr.toString(16), data.wasm.length, 'bytes in', data.ms.toFixed(0), 'ms');
    rt.rt_tier2_done(job.addr, data.ok ? data.wasm : new Uint8Array(0), data.ms);
    if (data.ok && cacheDir) fs.writeFileSync(path.join(cacheDir, job.key + '.wasm'), data.wasm);
  });
}
rt.rt_init(suspenders, {
  log: (s) => console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), s),
  present: (w, h, ptr, pitch) => {
    frames++;
    if (opt.frames && frames % Number(opt.frames) === 0) {
      try {
      const mem = new Uint8Array(wasm.memory.buffer, ptr, pitch * h);
      fs.writeFileSync(path.join(outDir, 'frame-' + String(frames).padStart(5, '0') + '.bgra'), mem);
      fs.writeFileSync(path.join(outDir, 'frame.meta'), JSON.stringify({ w, h, pitch }));
      } catch (e) { console.log('frame dump failed', e); }
    }
  },
  persist: (p, data) => { fs.writeFileSync(path.join(outDir, 'saved-' + p.replace(/[\\/:]/g, '_')), data); },
  exit: (why) => { console.log('EXIT:', why.split(String.fromCharCode(10))[0]); finish(); },
  tier2: (addr, idx, ll) => {
    if (!worker) return false;
    const id = ++seq;
    const key = crypto.createHash('sha256').update(ll).digest('hex');
    if (cacheDir && fs.existsSync(path.join(cacheDir, key + '.wasm'))) {
      const bytes = fs.readFileSync(path.join(cacheDir, key + '.wasm'));
      cacheHits++;
      // install after the current guest call returns (the runtime is busy right now)
      setTimeout(() => rt.rt_tier2_done(addr, bytes, 0), 0);
      return true;
    }
    jobs.set(id, { addr, key });
    if (opt.dumpll) fs.writeFileSync(path.join(outDir, 'x86_' + addr.toString(16) + '.ll'), ll);
    worker.postMessage({ id, addr, ll, args: toolchain });
    return true;
  },
});
rt.rt_new_process(path.basename(dir));
if (tier2 > 0) rt.rt_enable_tier2(tier2);
let count = 0;
for (const f of walk(dir)) { rt.rt_add_file(path.relative(dir, f), fs.readFileSync(f)); count++; }
console.log('added', count, 'files');
rt.rt_start(exe, opt.trace ?? '');
// --unpaced: release vsync waits immediately (throughput benchmark)
if (opt.unpaced) {
  const spin = () => { rt.rt_frame(); setImmediate(spin); };
  setImmediate(spin);
} else {
  setInterval(() => rt.rt_frame(), 16).unref();
}
if (opt.fps) {
  let last = 0;
  setInterval(() => { console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'fps', frames - last); last = frames; }, 1000).unref();
}
// scripted input: --clicks=t,x,y[,hold];...  (seconds since start, game coordinates, hold in ms)
for (const step of (opt.clicks ?? '').split(';').filter(Boolean)) {
  const [t, x, y, hold = 100] = step.split(',').map(Number);
  setTimeout(() => {
    console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'INPUT click', x, y);
    rt.rt_input(0, x, y, 0);
    setTimeout(() => rt.rt_input(1, x, y, 0), 150);
    setTimeout(() => rt.rt_input(2, x, y, 0), 150 + hold);
  }, t * 1000).unref();
}
// scripted typing: --keys=t,text;t,text  (WM_CHAR for each character, "\n" = Enter)
for (const step of (opt.keys ?? '').split(';').filter(Boolean)) {
  const [t, ...rest] = step.split(',');
  const text = rest.join(',').replace(/\\n/g, String.fromCharCode(13));
  setTimeout(() => {
    console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'INPUT keys', JSON.stringify(text));
    for (const ch of text) {
      const vk = ch === String.fromCharCode(13) ? 13 : ch.toUpperCase().charCodeAt(0);
      rt.rt_input(4, vk, 0, 0);
      rt.rt_input(6, ch.charCodeAt(0), 0, 0);
      rt.rt_input(5, vk, 0, 0);
    }
  }, Number(t) * 1000).unref();
}
const timer = setTimeout(() => { console.log('time limit reached'); finish(); }, seconds * 1000);
function finish() {
  clearTimeout(timer);
  console.log('frames presented:', frames);
  if (tier2) console.log('tier 2 cache hits:', cacheHits);
  console.log(rt.rt_stats());
  if ((opt.trace ?? '').includes('blocks')) console.log(rt.rt_trace_dump(Number(opt.dump ?? 60)));
  process.exit(0);
}
function* walk(d) {
  for (const e of fs.readdirSync(d, { withFileTypes: true })) {
    const p = path.join(d, e.name);
    if (e.isDirectory()) yield* walk(p); else yield p;
  }
}
