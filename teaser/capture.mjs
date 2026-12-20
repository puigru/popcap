// Deterministic gameplay capture.
//
//   node teaser/capture.mjs teaser/scenes/pvz.json [--out=DIR] [--peek=T1,T2,...] [--until=SECS]
//                           [--installers=DIR] [--hash]
//
// The game runs on the runtime's virtual clock (rt_virtual_clock): guest time
// advances exactly 1/60 s per video frame however long the machine takes to
// emulate it, timers and vsync waits resolve on that clock, and audio is mixed
// in step (800 samples at 48 kHz per frame).  The same scene and timeline
// therefore give the same frames, bit for bit, on a fast machine or a slow,
// busy one; the clip window is encoded losslessly (FFV1) with its game audio.
//
// A scene (JSON) names the installer, the desktop size, files to put in place
// before the game starts (forced game state: saves, settings), the input
// timeline (see lib/timeline.mjs) and the clip window:
//   { "title": "...", "installer": "PlantsVsZombiesSetup.exe", "screen": "800x600",
//     "restore": { "C:\\ProgramData\\...\\user1.dat": "pvz/user1.dat" },
//     "timeline": "pvz.input", "clip": { "start": 60, "seconds": 8 } }
//
// Recording: a scene may name a bot ("bot": "bejeweled3/bot.mjs", with
// "botFrom"/"botUntil" seconds) that looks at each frame and plays.  With
// --record the bot plays and its input is written to the timeline file named
// by "botTimeline"; without it, that file is replayed like any other, so the
// clip comes from the recorded input file alone.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import init, * as rt from '../web/pkg/popcap_web.js';
import { ensureGame, REPO } from './lib/games.mjs';
import { parseTimeline, FPS } from './lib/timeline.mjs';
import { pngFromBGRA } from './lib/png.mjs';
import { ffmpeg } from './lib/tools.mjs';

const args = process.argv.slice(2);
const sceneFile = path.resolve(args.find((a) => !a.startsWith('--')) ?? '');
const opt = Object.fromEntries(args.filter((a) => a.startsWith('--')).map((a) => { const [k, ...v] = a.slice(2).split('='); return [k, v.length ? v.join('=') : '1']; }));
const scene = JSON.parse(fs.readFileSync(sceneFile, 'utf8'));
const sceneDir = path.dirname(sceneFile);
const name = path.basename(sceneFile, '.json');
const cacheDir = path.join(REPO, 'teaser/.cache');
const outDir = path.resolve(opt.out ?? path.join(cacheDir, 'clips'));
fs.mkdirSync(outDir, { recursive: true });

const AUDIO_RATE = 48000;
const SAMPLES = AUDIO_RATE / FPS;
const clipStart = Math.round((scene.clip?.start ?? 0) * FPS);
const clipFrames = Math.round((scene.clip?.seconds ?? 0) * FPS);
const encode = clipFrames > 0 && !opt.until && !opt.noencode;
const lastFrame = opt.until ? Math.round(Number(opt.until) * FPS) : clipStart + clipFrames;
const peeks = new Set((opt.peek ?? '').split(',').filter(Boolean).map((t) => Math.round(Number(t) * FPS)));
const timeline = scene.timeline ? parseTimeline(path.resolve(sceneDir, scene.timeline)) : new Map();
const botFile = scene.botTimeline && path.resolve(sceneDir, scene.botTimeline);
const recording = Boolean(opt.record && scene.bot);
if (botFile && !recording && fs.existsSync(botFile)) parseTimeline(botFile, 0, timeline);
const bot = recording ? await import(path.resolve(sceneDir, scene.bot)) : null;
const recorded = [];
if (recording) console.log('recording', scene.bot, 'into', botFile);

const { dir, exe } = await ensureGame(scene.installer, { cacheDir, installersDir: opt.installers });
const wasm = await init({ module_or_path: fs.readFileSync(path.join(REPO, 'web/pkg/popcap_web_bg.wasm')) });
const t0 = performance.now();
const log = (...a) => console.log(((performance.now() - t0) / 1000).toFixed(1).padStart(7), ...a);

let frameDone = null;
let exited = null;
let shown = null;            // the last presented frame: { w, h, pitch, data }
let presents = 0;
const saved = path.join(outDir, name + '-saved');
rt.rt_init({ wait: new WebAssembly.Suspending(rt.rt_wait), yield_: new WebAssembly.Suspending(rt.rt_yield) }, {
  log: (s) => { if (opt.verbose) log(s); },
  present: (w, h, ptr, pitch) => {
    presents++;
    shown = { w, h, pitch, data: Buffer.from(new Uint8Array(wasm.memory.buffer, ptr, pitch * h)) };
  },
  // what the game writes (saves, settings): kept to build forced states from
  persist: (p, data) => {
    fs.mkdirSync(saved, { recursive: true });
    fs.writeFileSync(path.join(saved, encodeURIComponent(p)), data);
  },
  exit: (why) => { exited = why.split('\n')[0]; frameDone?.(); },
  vframe: () => frameDone?.(),
  tier2: () => false,
  tier2Lookup: () => null,
  codeGet: () => null,
  codePut: () => {},
});
rt.rt_new_process(path.basename(dir));
const [sw, sh] = (scene.screen ?? '1024x768').split('x').map(Number);
rt.rt_set_screen(sw, sh);
for (const f of walk(dir)) if (!f.endsWith('.extracted')) rt.rt_add_file(path.relative(dir, f), fs.readFileSync(f));
for (const [win, host] of Object.entries(scene.restore ?? {})) rt.rt_restore_file(win, fs.readFileSync(path.resolve(sceneDir, host)));
rt.rt_audio_init(AUDIO_RATE);
rt.rt_virtual_clock(0);
rt.rt_start(exe, opt.trace ?? '');

// the executable's writable sections (where "paths" may start)
const staticData = (() => {
  const pe = fs.readFileSync(path.join(dir, exe));
  const at = pe.readUInt32LE(0x3c), nsec = pe.readUInt16LE(at + 6), opt = pe.readUInt16LE(at + 20);
  const base = pe.readUInt32LE(at + 24 + 28);
  const out = [];
  for (let i = 0; i < nsec; i++) {
    const sh = at + 24 + opt + i * 40;
    const va = pe.readUInt32LE(sh + 12), size = pe.readUInt32LE(sh + 8), ch = pe.readUInt32LE(sh + 36);
    if (ch & 0x80000000) out.push([base + va, base + va + size]);
  }
  return out;
})();
// guest memory, for forced state (poke/freeze) and inspection (peek)
const view = () => new DataView(wasm.memory.buffer, rt.rt_guest_base());
function resolve(spec) {
  const parts = spec.split(',').map((s) => parseInt(s, 16));
  let a = parts[0];
  for (const off of parts.slice(1)) a = view().getUint32(a, true) + off;
  return a;
}
// what bots read: the game's own state (typed reads at guest addresses or
// pointer paths; null when an address falls outside guest memory)
const mem = {
  resolve: (spec) => typeof spec === 'number' ? spec : resolve(spec),
  read(spec, type = 'u32') {
    try { const a = mem.resolve(spec); return view()[ACCESS[type][0]](a, true); } catch { return null; }
  },
  u8: (a) => mem.read(a, 'u8'), u16: (a) => mem.read(a, 'u16'), u32: (a) => mem.read(a, 'u32'),
  i32: (a) => mem.read(a, 'i32'), f32: (a) => mem.read(a, 'f32'), f64: (a) => mem.read(a, 'f64'),
  bytes: (a, n) => new Uint8Array(wasm.memory.buffer, rt.rt_guest_base() + a, n).slice(),
  write(spec, value, type = 'u32') { const a = mem.resolve(spec); view()[ACCESS[type][1]](a, value, true); },
  /** all of guest memory, live (no copy) */
  all: () => new Uint8Array(wasm.memory.buffer, rt.rt_guest_base()),
};
const ACCESS = {
  u8: ['getUint8', 'setUint8'], u16: ['getUint16', 'setUint16'], u32: ['getUint32', 'setUint32'], i32: ['getInt32', 'setInt32'],
  f32: ['getFloat32', 'setFloat32'], f64: ['getFloat64', 'setFloat64'],
};

// the encoders: lossless video (FFV1) and 16-bit PCM of the clip window
let video = null;
let clipW = 0, clipH = 0;
const audio = [];
const marks = {};
const stats = [];
const hash = crypto.createHash('sha256');
async function encodeFrame(f) {
  if (!shown) return;
  if (!video) {
    [clipW, clipH] = scene.size ? scene.size.split('x').map(Number) : [shown.w, shown.h];
    video = spawn(ffmpeg(), ['-v', 'error', '-y', '-f', 'rawvideo', '-pix_fmt', 'bgra', '-s', clipW + 'x' + clipH, '-r', String(FPS), '-i', '-',
      '-c:v', 'ffv1', '-level', '3', '-pix_fmt', 'bgr0', path.join(outDir, name + '.mkv')], { stdio: ['pipe', 'inherit', 'inherit'] });
  }
  const buf = fitted(shown, clipW, clipH);
  hash.update(buf);
  stats.push(frameStats(buf, clipW, clipH));
  if (!video.stdin.write(buf)) await once(video.stdin, 'drain');
}

let scanSet = null;
let prevSample = null;
// mean luma and change from the previous frame (on a coarse grid): the editor
// looks for bright, busy moments
function frameStats(buf, w, h) {
  const xs = 64, ys = 36;
  const cur = new Float32Array(xs * ys);
  let sum = 0;
  for (let j = 0; j < ys; j++) for (let i = 0; i < xs; i++) {
    const o = (Math.floor((j + 0.5) * h / ys) * w + Math.floor((i + 0.5) * w / xs)) * 4;
    const l = 0.0722 * buf[o] + 0.7152 * buf[o + 1] + 0.2126 * buf[o + 2];
    cur[j * xs + i] = l;
    sum += l;
  }
  let diff = 0;
  if (prevSample) for (let k = 0; k < cur.length; k++) diff += Math.abs(cur[k] - prevSample[k]);
  prevSample = cur;
  return [+(sum / cur.length).toFixed(2), +(diff / cur.length).toFixed(2)];
}

// a frame of another size (the game switched modes) scaled into the clip
function fitted(fr, w, h) {
  if (fr.w === w && fr.h === h && fr.pitch === w * 4) return fr.data;
  const out = Buffer.alloc(w * h * 4);
  for (let y = 0; y < h; y++) {
    const sy = Math.min(fr.h - 1, Math.floor(y * fr.h / h));
    for (let x = 0; x < w; x++) {
      const sx = Math.min(fr.w - 1, Math.floor(x * fr.w / w));
      fr.data.copy(out, (y * w + x) * 4, sy * fr.pitch + sx * 4, sy * fr.pitch + sx * 4 + 4);
    }
  }
  return out;
}

function shot(fname) {
  if (!shown) return;
  fs.writeFileSync(path.join(outDir, fname + '.png'), pngFromBGRA(shown.w, shown.h, shown.data, shown.pitch));
}

function apply(ev, f) {
  const t = (f / FPS).toFixed(2);
  switch (ev.kind) {
    case 'move': rt.rt_input(0, ev.x, ev.y, 0); break;
    case 'down': rt.rt_input(1, ev.x, ev.y, ev.right ? 1 : 0); break;
    case 'up': rt.rt_input(2, ev.x, ev.y, ev.right ? 1 : 0); break;
    case 'keydown': rt.rt_input(4, ev.vk, 0, 0); break;
    case 'keyup': rt.rt_input(5, ev.vk, 0, 0); break;
    case 'type':
      for (const ch of ev.text) {
        const code = ch === '\r' ? 13 : ch.toUpperCase().charCodeAt(0);
        rt.rt_input(4, code, 0, 0);
        rt.rt_input(6, ch.charCodeAt(0), 0, 0);
        rt.rt_input(5, code, 0, 0);
      }
      break;
    case 'call': {
      // values: numbers, or "PATH," to read a pointer ("0x887f34," = [0x887f34])
      const v = (x) => x.endsWith(',') ? view().getUint32(resolve(x.slice(0, -1)), true) : Number(x);
      const regs = new Uint32Array(7), stack = [];
      for (const a of ev.args) {
        const m = /^(eax|ecx|edx|ebx|esi|edi)=(.*)$/.exec(a);
        if (!m) { stack.push(v(a)); continue; }
        const k = ['eax', 'ecx', 'edx', 'ebx', 'esi', 'edi'].indexOf(m[1]);
        regs[0] |= 1 << k;
        regs[1 + k] = v(m[2]);
      }
      const tid = rt.rt_call(Number(ev.target), regs, Uint32Array.from(stack));
      log('call', ev.target, ev.args.join(' '), 'thread', tid.toString(16), '@', t);
      break;
    }
    case 'poke': {
      const a = resolve(ev.addr);
      view()[ACCESS[ev.type][1]](a, ev.value, true);
      if (!ev.quiet) log('poke', ev.addr, '=', ev.value, '@', t);
      break;
    }
    case 'peek': {
      const a = resolve(ev.addr);
      log('peek', ev.addr, '(' + a.toString(16) + ') =', view()[ACCESS[ev.type][0]](a, true), '@', t);
      break;
    }
    case 'scan': {
      // memory search for building forced states: every aligned word with
      // the value, then narrowed by later scans
      const v = view(), n = v.byteLength - 8, found = [];
      const [get] = ACCESS[ev.type];
      const cand = scanSet ?? null;
      if (cand) { for (const a of cand) if (v[get](a, true) === ev.value) found.push(a); }
      else for (let a = 0x10000; a < n; a += 4) if (v[get](a, true) === ev.value) found.push(a);
      scanSet = found;
      log('scan', ev.value, '@', t + ':', found.length, 'addresses', found.slice(0, 16).map((a) => a.toString(16)).join(' '));
      break;
    }
    case 'paths': {
      // backwards from the target: words pointing up to 0x1000 below it, then
      // words pointing at those, ... until a word in the executable image
      // (0x400000-0x1000000): Cheat Engine style paths "static,off1,off2"
      const v = view(), n = v.byteLength - 8;
      const words = new Uint32Array(v.buffer, v.byteOffset, Math.floor(n / 4));
      let frontier = [{ addr: resolve(ev.addr), path: [] }];
      const results = [];
      for (let d = 0; d < ev.depth && frontier.length && results.length < 20; d++) {
        const next = [];
        const sorted = frontier.slice(0, 20000).sort((x, y) => x.addr - y.addr);
        const addrs = Uint32Array.from(sorted, (x) => x.addr);
        const lo = addrs[0], hi = addrs[addrs.length - 1];
        for (let i = 0x4000; i < words.length; i++) {
          const w = words[i];
          if (w + 0x1000 < lo || w > hi) continue;
          let a0 = 0, a1 = addrs.length;
          while (a0 < a1) { const m = (a0 + a1) >> 1; if (addrs[m] < w) a0 = m + 1; else a1 = m; }
          for (let j = a0; j < addrs.length && addrs[j] - w <= 0x1000; j++) {
            const a = i * 4;
            const p = { addr: a, path: [addrs[j] - w, ...sorted[j].path] };
            if ((addrs[j] - w) % 4) continue;
            if (staticData.some(([s0, s1]) => a >= s0 && a < s1)) results.push('0x' + a.toString(16) + p.path.map((o) => ',0x' + o.toString(16)).join(''));
            else if (!(a >= 0x400000 && a < 0x1000000)) next.push(p);
          }
        }
        frontier = next;
      }
      log('paths to', ev.addr, '@', t + ':', results.slice(0, 20).join('  ') || 'none');
      break;
    }
    case 'refs': {
      const v = view(), n = v.byteLength - 8, target = resolve(ev.addr), found = [];
      for (let a = 0x10000; a < n; a += 4) { const w = v.getUint32(a, true); if (w >= target - ev.range && w <= target) found.push(a.toString(16) + '->' + w.toString(16) + '+' + (target - w).toString(16)); }
      log('refs', ev.addr, '(' + target.toString(16) + ') @', t + ':', found.length, found.slice(0, 24).join(' '));
      break;
    }
    case 'shot': shot(name + '-' + ev.name); break;
    case 'dump': {
      // guest memory (from 0) and the frame, for offline searches
      const file = path.join(outDir, name + '-' + ev.name);
      const all = new Uint8Array(wasm.memory.buffer, rt.rt_guest_base());
      const fd = fs.openSync(file + '.mem', 'w');
      for (let o = 0; o < all.length; o += 1 << 28) fs.writeSync(fd, all.subarray(o, Math.min(all.length, o + (1 << 28))));
      fs.closeSync(fd);
      shot(name + '-' + ev.name);
      log('dump', file + '.mem', (all.length / 1048576).toFixed(0), 'MB @', t);
      break;
    }
    case 'mark': marks[ev.name] = (f - clipStart) / FPS; log('mark', ev.name, '@', t); break;
  }
}

// the runtime's wake-up port does not keep Node alive; this does, and reports
// a frame that never ends (the scheduler state shows what every thread waits for)
let frameStarted = performance.now();
const keepAlive = setInterval(() => {
  if (frameDone && performance.now() - frameStarted > 60000) {
    log('frame', f, 'has not ended after 60 s:\n' + rt.rt_threads());
    frameStarted = performance.now();
  }
}, 1000);
// the line of a recorded event in the timeline format
function line(ev, f) {
  const at = 'f' + f;
  switch (ev.kind) {
    case 'move': return at + ' move ' + ev.x + ' ' + ev.y;
    case 'down': return at + ' down ' + ev.x + ' ' + ev.y;
    case 'up': return at + ' up ' + ev.x + ' ' + ev.y;
    case 'keydown': return at + ' keydown 0x' + ev.vk.toString(16);
    case 'keyup': return at + ' keyup 0x' + ev.vk.toString(16);
    case 'mark': return at + ' mark ' + ev.name;
    case 'poke': return at + ' poke ' + ev.addr + ' ' + ev.value + ' ' + ev.type;
    default: return null;
  }
}
const pending = new Map();
let f = 0;
for (; f < lastFrame && !exited; f++) {
  for (const ev of timeline.get(f) ?? []) apply(ev, f);
  for (const ev of pending.get(f) ?? []) {
    apply(ev, f);
    const l = line(ev, f);
    if (l) recorded.push(l + (ev.note ? '    # ' + ev.note : ''));
  }
  pending.delete(f);
  const done = new Promise((r) => (frameDone = r));
  frameStarted = performance.now();
  rt.rt_vframe(((f + 1) * 1000) / FPS);
  await done;
  frameDone = null;
  const pcm = rt.rt_audio_render(SAMPLES);
  if (encode && f >= clipStart) {
    await encodeFrame(f);
    audio.push(Buffer.from(Int16Array.from(pcm, (s) => Math.max(-32768, Math.min(32767, Math.round(s * 32767)))).buffer));
  }
  if (peeks.has(f + 1)) shot(name + '-t' + ((f + 1) / FPS).toFixed(2));
  // the bot sees the frame just shown and schedules input for later frames
  if (bot && shown && f + 1 >= (scene.botFrom ?? 0) * FPS && f + 1 < (scene.botUntil ?? Infinity) * FPS) {
    for (const [df, ev] of bot.step({ frame: f + 1, image: shown, mem, log, rt }) ?? []) {
      const at = f + 1 + Math.max(0, df);
      if (!pending.has(at)) pending.set(at, []);
      pending.get(at).push(ev);
    }
  }
  if ((f + 1) % (FPS * 5) === 0) log('virtual', ((f + 1) / FPS).toFixed(0) + ' s,', presents, 'presents');
}
clearInterval(keepAlive);
if (recording) {
  fs.writeFileSync(botFile, '# recorded by capture.mjs --record with ' + scene.bot + ' (frames at 60 fps)\n' + recorded.join('\n') + '\n');
  log('recorded', recorded.length, 'events into', path.relative(REPO, botFile));
}
if (exited) log('the game exited:', exited);
if (opt.until) shot(name + '-t' + (f / FPS).toFixed(2));
if (video) {
  video.stdin.end();
  await once(video, 'close');
  writeWav(path.join(outDir, name + '.wav'), Buffer.concat(audio));
  const meta = { scene: name, title: scene.title, fps: FPS, frames: stats.length, size: [clipW, clipH], marks, stats, sha256: hash.digest('hex') };
  fs.writeFileSync(path.join(outDir, name + '.json'), JSON.stringify(meta));
  log('clip', name + '.mkv:', stats.length, 'frames', clipW + 'x' + clipH, 'sha256', meta.sha256.slice(0, 16));
}
log('done:', (f / FPS).toFixed(1), 's of game time in', ((performance.now() - t0) / 1000).toFixed(1), 's');
process.exit(0);

function writeWav(file, data) {
  const h = Buffer.alloc(44);
  h.write('RIFF', 0); h.writeUInt32LE(36 + data.length, 4); h.write('WAVE', 8); h.write('fmt ', 12);
  h.writeUInt32LE(16, 16); h.writeUInt16LE(1, 20); h.writeUInt16LE(2, 22); h.writeUInt32LE(AUDIO_RATE, 24);
  h.writeUInt32LE(AUDIO_RATE * 4, 28); h.writeUInt16LE(4, 32); h.writeUInt16LE(16, 34); h.write('data', 36); h.writeUInt32LE(data.length, 40);
  fs.writeFileSync(file, Buffer.concat([h, data]));
}
function* walk(d) {
  for (const e of fs.readdirSync(d, { withFileTypes: true })) {
    const p = path.join(d, e.name);
    if (e.isDirectory()) yield* walk(p); else yield p;
  }
}
