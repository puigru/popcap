// Headless runner: the same runtime and JSPI scheduling as the browser, on Node.
//   node web/run-node.mjs <game folder> <exe> [--trace=Api1,Api2] [--seconds=N]
import fs from 'node:fs';
import path from 'node:path';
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
});
rt.rt_new_process(path.basename(dir));
let count = 0;
for (const f of walk(dir)) { rt.rt_add_file(path.relative(dir, f), fs.readFileSync(f)); count++; }
console.log('added', count, 'files');
rt.rt_start(exe, opt.trace ?? '');
setInterval(() => rt.rt_frame(), 16).unref();
if (opt.fps) {
  let last = 0;
  setInterval(() => { console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'fps', frames - last); last = frames; }, 1000).unref();
}
// scripted input: --clicks=t,x,y;t,x,y  (seconds since start, game coordinates)
for (const step of (opt.clicks ?? '').split(';').filter(Boolean)) {
  const [t, x, y] = step.split(',').map(Number);
  setTimeout(() => {
    console.log(((performance.now() - t0) / 1000).toFixed(2).padStart(7), 'INPUT click', x, y);
    rt.rt_input(0, x, y, 0);
    rt.rt_input(1, x, y, 0);
    setTimeout(() => rt.rt_input(2, x, y, 0), 100);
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
