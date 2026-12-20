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
// --notail: Safari's bounded-stack code (no tail calls); pair with
// --wasm-stack-switching-stack-size=400 to match its JSPI stacks
if (opt.notail) rt.rt_set_tail_calls(false);
const suspenders = {
  wait: new WebAssembly.Suspending(rt.rt_wait),
  yield_: new WebAssembly.Suspending(rt.rt_yield),
};
let frames = 0;
const t0 = performance.now();
const outDir = opt.out ?? '/tmp/popcap-out';
fs.mkdirSync(outDir, { recursive: true });
const savesDir = opt.saves;
if (savesDir) fs.mkdirSync(savesDir, { recursive: true });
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
// the LLVM worker starts at the first module missing from the cache
const getWorker = () => {
  if (worker) return worker;
  worker = new Worker(new URL('./js/tier2-worker.js', import.meta.url));
  worker.unref();
  worker.on('message', (data) => {
    const job = jobs.get(data.id);
    jobs.delete(data.id);
    if (!data.ok) console.log('tier 2 failed for', job.addr.toString(16), data.error.slice(0, 500));
    else if (opt.tier2log) console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'tier 2:', job.addr.toString(16), data.wasm.length, 'bytes in', data.ms.toFixed(0), 'ms');
    if (data.ok && cacheDir) fs.writeFileSync(path.join(cacheDir, job.key + '.wasm'), data.wasm);
    rt.rt_tier2_done(job.addr, data.ok ? data.wasm : new Uint8Array(0), data.ms);
  });
  return worker;
};
// frame dumps: every --frames=N presents, plus the last frame at exit
// (games that redraw only on change may present fewer than N frames)
let lastPresent = null;
let lastDumped = 0;
function dumpFrame({ w, h, ptr, pitch, n }, name = 'frame-' + String(n).padStart(5, '0')) {
  try {
    const mem = new Uint8Array(wasm.memory.buffer, ptr, pitch * h);
    fs.writeFileSync(path.join(outDir, name + '.bgra'), mem);
    fs.writeFileSync(path.join(outDir, 'frame.meta'), JSON.stringify({ w, h, pitch }));
    if (name.startsWith('frame-')) lastDumped = n;
  } catch (e) { console.log('frame dump failed', e); }
}
rt.rt_init(suspenders, {
  log: (s) => console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), s),
  present: (w, h, ptr, pitch) => {
    frames++;
    lastPresent = { w, h, ptr, pitch, n: frames };
    if (opt.frames && frames % Number(opt.frames) === 0) dumpFrame(lastPresent);
  },
  persist: (p, data) => {
    fs.writeFileSync(path.join(outDir, 'saved-' + p.replace(/[\\/:]/g, '_')), data);
    // --saves=DIR keeps what the game writes across runs, like the browser's
    // IndexedDB store (an empty write deletes the entry there too)
    if (savesDir) {
      const f = path.join(savesDir, encodeURIComponent(p));
      if (data.length) fs.writeFileSync(f, data);
      else if (fs.existsSync(f)) fs.unlinkSync(f);
    }
  },
  exit: (why) => { console.log('EXIT:', why.split(String.fromCharCode(10))[0]); finish(); },
  // tier 2: linked, position-independent modules cached by the runtime's key of their IR
  tier2: (addr, idx, key, ll) => {
    if (!tier2) return false;
    hot.add(addr);
    const id = ++seq;
    const file = cacheDir && path.join(cacheDir, key + '.wasm');
    if (file && fs.existsSync(file)) {
      cacheHits++;
      const wasm = new Uint8Array(fs.readFileSync(file));
      setImmediate(() => rt.rt_tier2_done(addr, wasm, 0));
      return true;
    }
    jobs.set(id, { addr, key });
    if (opt.dumpll) fs.writeFileSync(path.join(outDir, 'x86_' + addr.toString(16) + '.ll'), ll);
    getWorker().postMessage({ id, addr, ll, args: { clang: toolchain.clang, ld: toolchain.ld } });
    return true;
  },
  // a cached module for a function that ran in tier 2 before, needed now
  tier2Lookup: (key) => {
    const file = cacheDir && path.join(cacheDir, key + '.wasm');
    if (!file || !fs.existsSync(file)) return null;
    cacheHits++;
    return new Uint8Array(fs.readFileSync(file));
  },
  // tier-1 code cache (translations from earlier sessions), see codeBundle below
  codeGet: (key) => codeCache.get(key) ?? null,
  codePut: (key, data) => { codeCache.set(key, data.slice()); codeDirty = true; },
});
rt.rt_new_process(path.basename(dir));
// --screen=WxH: the desktop size (default 1024x768)
if (opt.screen) rt.rt_set_screen(...opt.screen.split('x').map(Number));
if (opt.quantum) rt.rt_set_shared_quantum(Number(opt.quantum));
// functions that reached tier 2 in earlier sessions of this game (kept with
// the cache): their cached modules install as soon as tier 1 compiles them
const exeHash = crypto.createHash('sha256').update(fs.readFileSync(path.join(dir, exe))).digest('hex').slice(0, 16);
const hotFile = cacheDir && path.join(cacheDir, 'hot-' + exeHash + '.json');
const hot = new Set(hotFile && fs.existsSync(hotFile) && !opt.cold ? JSON.parse(fs.readFileSync(hotFile)) : []);
const hotBefore = hot.size;
// tier-1 code cache: one bundle per executable and recompiler build next to
// the tier-2 modules (--nocodecache: compile everything again)
const codeBundle = cacheDir && !opt.nocodecache && path.join(cacheDir, 'code1-' + exeHash + '-' + rt.rt_code_cache_version() + '.bin');
const codeCache = codeBundle && fs.existsSync(codeBundle) ? readBundle(fs.readFileSync(codeBundle)) : new Map();
let codeDirty = false;
function readBundle(buf) {
  const m = new Map();
  for (let at = 0; at + 6 <= buf.length;) {
    const kl = buf.readUInt16LE(at); const key = buf.toString('latin1', at + 2, at + 2 + kl); at += 2 + kl;
    const n = buf.readUInt32LE(at); at += 4;
    m.set(key, new Uint8Array(buf.buffer, buf.byteOffset + at, n)); at += n;
  }
  return m;
}
function writeBundle(file, m) {
  const parts = [];
  for (const [k, v] of m) {
    const h = Buffer.alloc(6 + k.length);
    h.writeUInt16LE(k.length, 0); h.write(k, 2, 'latin1'); h.writeUInt32LE(v.length, 2 + k.length);
    parts.push(h, v);
  }
  fs.writeFileSync(file + '.tmp', Buffer.concat(parts));
  fs.renameSync(file + '.tmp', file);
}
if (tier2 > 0) rt.rt_enable_tier2(tier2, Uint32Array.from(hot));
// audio: pull 20 ms of mixed output every 20 ms (like the browser's audio
// clock); --wav=FILE keeps it for inspection
const AUDIO_RATE = Number(opt.rate ?? 44100); // --rate=48000: the browser's usual device rate
rt.rt_audio_init(AUDIO_RATE);
const audioChunks = [];
let audioFrames = 0;
setInterval(() => {
  const pcm = rt.rt_audio_render(AUDIO_RATE / 50);
  if (opt.wav) audioChunks.push(Buffer.from(Int16Array.from(pcm, (s) => Math.round(s * 32767)).buffer));
  audioFrames += AUDIO_RATE / 50;
}, 20).unref();
function writeWav(file) {
  const data = Buffer.concat(audioChunks);
  const h = Buffer.alloc(44);
  h.write('RIFF', 0); h.writeUInt32LE(36 + data.length, 4); h.write('WAVE', 8); h.write('fmt ', 12);
  h.writeUInt32LE(16, 16); h.writeUInt16LE(1, 20); h.writeUInt16LE(2, 22); h.writeUInt32LE(AUDIO_RATE, 24);
  h.writeUInt32LE(AUDIO_RATE * 4, 28); h.writeUInt16LE(4, 32); h.writeUInt16LE(16, 34); h.write('data', 36); h.writeUInt32LE(data.length, 40);
  fs.writeFileSync(file, Buffer.concat([h, data]));
  let peak = 0, sum = 0;
  const s16 = new Int16Array(data.buffer, data.byteOffset, data.length / 2);
  for (const v of s16) { peak = Math.max(peak, Math.abs(v)); sum += v * v; }
  console.log('audio:', (s16.length / 2 / AUDIO_RATE).toFixed(1), 's written to', file, 'peak', peak, 'rms', Math.sqrt(sum / Math.max(1, s16.length)).toFixed(0));
}
let count = 0;
for (const f of walk(dir)) { rt.rt_add_file(path.relative(dir, f), fs.readFileSync(f)); count++; }
console.log('added', count, 'files');
// --restore=HOSTFILE@C:\\path[;...] preloads files the game saved earlier
for (const spec of (opt.restore ?? '').split(';').filter(Boolean)) {
  const [host, win] = spec.split('@');
  rt.rt_restore_file(win, fs.readFileSync(host));
}
let restored = 0;
for (const f of savesDir ? fs.readdirSync(savesDir) : []) {
  rt.rt_restore_file(decodeURIComponent(f), fs.readFileSync(path.join(savesDir, f)));
  restored++;
}
if (savesDir) console.log('restored', restored, 'saved files from', savesDir);
rt.rt_start(exe, opt.trace ?? '');
// --unpaced: release vsync waits immediately (throughput benchmark)
if (opt.unpaced) {
  const spin = () => { rt.rt_frame(); setImmediate(spin); };
  setImmediate(spin);
} else {
  setInterval(() => rt.rt_frame(), Number(opt.vsync ?? 16)).unref();
}
if (opt.fps) {
  let last = 0;
  // --shots: the last presented frame once per second as shot-SS (wall clock,
  // to line up with tools/wine-timeline.sh)
  if (opt.shots) {
    let sec = 0;
    setInterval(() => { sec++; if (lastPresent) dumpFrame(lastPresent, 'shot-' + String(sec).padStart(2, '0')); }, 1000).unref();
  }
  setInterval(() => { console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'fps', frames - last, 'busy', (100 * (loads.at(-1) ?? 0)).toFixed(0) + '%'); last = frames; }, 1000).unref();
}
// load: the share of each second spent running (the rest waits for the
// display refresh or game timers). A game keeps native speed while < 100%.
const loads = [];
let eluPrev = performance.eventLoopUtilization();
const framesPerSecond = [];
let framesPrev = 0;
setInterval(() => {
  const now = performance.eventLoopUtilization();
  loads.push(performance.eventLoopUtilization(now, eluPrev).utilization);
  eluPrev = now;
  framesPerSecond.push(frames - framesPrev);
  framesPrev = frames;
}, 1000).unref();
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
// --moves=t,x,y;...: pointer moves without a click
for (const step of (opt.moves ?? '').split(';').filter(Boolean)) {
  const [t, x, y] = step.split(',').map(Number);
  setTimeout(() => rt.rt_input(0, x, y, 0), t * 1000).unref();
}
// --cursor: log the pointer the page would show whenever it changes
if (opt.cursor) {
  let gen = -1;
  setInterval(() => {
    const g = rt.rt_cursor_gen();
    if (g === gen) return;
    gen = g;
    const c = rt.rt_cursor();
    console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'cursor', c.css ?? 'image ' + c.w + 'x' + c.h + ' hot ' + c.hx + ',' + c.hy);
  }, 50).unref();
}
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
// --sample=MS: histogram of thread wait states sampled every MS milliseconds
const samples = new Map();
if (opt.sample) {
  setInterval(() => {
    const lines = rt.rt_threads().split('\n');
    const running = /running Some\((\w+)\)/.exec(lines[0])?.[1] ?? 'none';
    const waits = lines.slice(1).filter((l) => l.includes('wait') && !l.includes('exited Some')).map((l) => l.trim().split(':')[0].replace('thread ', '') + '=' + (/wait (\w+)/.exec(l)?.[1] ?? '?'));
    const key = 'running ' + running + ' | ' + waits.join(' ');
    samples.set(key, (samples.get(key) ?? 0) + 1);
    // --samplelog: every sample with its time (find what a stretch waits for)
    if (opt.samplelog) console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'sample', key);
    if (opt.samplelog === 'full') console.log(lines.join(String.fromCharCode(10)));
  }, Number(opt.sample)).unref();
}
function finish() {
  clearTimeout(timer);
  console.log('frames presented:', frames);
  const tail = (a) => a.slice(-Math.min(10, a.length));
  const mean = (a) => a.reduce((s, v) => s + v, 0) / Math.max(1, a.length);
  console.log('load: busy ' + (100 * mean(tail(loads))).toFixed(0) + '% (peak ' + (100 * Math.max(0, ...tail(loads))).toFixed(0) + '%), ' + mean(tail(framesPerSecond)).toFixed(0) + ' fps over the last ' + tail(loads).length + ' s');
  if (opt.frames && lastPresent && lastDumped !== lastPresent.n) dumpFrame(lastPresent);
  if (opt.wav) writeWav(opt.wav);
  if (tier2) console.log('tier 2 cache hits:', cacheHits);
  if (hotFile && hot.size !== hotBefore) fs.writeFileSync(hotFile, JSON.stringify([...hot]));
  if (codeBundle && codeDirty) writeBundle(codeBundle, codeCache);
  console.log(rt.rt_stats());
  // --memstat: memory a browser tab holds for the game: resident pages (taken
  // before the scan below reads every page) and the non-zero ones
  if (opt.memstat) {
    const u = process.memoryUsage();
    // Linux: the mappings holding the most resident memory
    let top = [];
    try {
      let cur = null;
      for (const line of fs.readFileSync('/proc/self/smaps', 'utf8').split('\n')) {
        let m;
        if (/^[0-9a-f]+-[0-9a-f]+ /.test(line)) top.push((cur = { name: line.split(/\s+/).slice(5).join(' ') || 'anonymous', size: 0, rss: 0 }));
        else if (cur && (m = /^Size:\s+(\d+)/.exec(line))) cur.size = Number(m[1]) * 1024;
        else if (cur && (m = /^Rss:\s+(\d+)/.exec(line))) cur.rss = Number(m[1]) * 1024;
      }
      top = top.sort((x, y) => y.rss - x.rss).slice(0, 4);
    } catch {}
    const mem = new Uint8Array(wasm.memory.buffer);
    let used = 0;
    for (let p = 0; p < mem.length; p += 4096) {
      for (let i = p; i < p + 4096; i += 8) if (mem[i] | mem[i + 4]) { used += 4096; break; }
    }
    const mb = (n) => (n / 1048576).toFixed(0) + ' MB';
    console.log('memstat: wasm memory ' + mb(mem.length) + ', non-zero pages ' + mb(used) + '; process resident ' + mb(u.rss) + ' (JS heap ' + mb(u.heapUsed) + '); largest mappings: ' + top.map((t) => mb(t.rss) + ' of ' + mb(t.size) + ' ' + t.name).join(', '));
  }
  if ((opt.trace ?? '').includes('threads')) console.log(rt.rt_threads());
  if (opt.sample) for (const [k, v] of [...samples].sort((a, b) => b[1] - a[1]).slice(0, 12)) console.log(String(v).padStart(5), k);
  if ((opt.trace ?? '').includes('blocks')) console.log(rt.rt_trace_dump(Number(opt.dump ?? 60)));
  // --memdump=HEXADDR:HEXLEN:FILE writes guest memory (e.g. an unpacked DLL image)
  if (opt.memdump) {
    const [a, n, file] = opt.memdump.split(':');
    fs.writeFileSync(file, new Uint8Array(wasm.memory.buffer, rt.rt_guest_base() + parseInt(a, 16), parseInt(n, 16)));
    console.log('dumped', n, 'bytes at', a, 'to', file);
  }
  process.exit(0);
}
function* walk(d) {
  for (const e of fs.readdirSync(d, { withFileTypes: true })) {
    const p = path.join(d, e.name);
    if (e.isDirectory()) yield* walk(p); else yield p;
  }
}
