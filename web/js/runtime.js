// Boots the Rust runtime (crates/web): Win32 process emulation plus the x86
// recompiler that emits wasm modules at run time.  Guest threads run as
// WebAssembly.promising calls and block through JSPI (WebAssembly.Suspending).
import init, * as rt from '../pkg/popcap_web.js';
import { getTier2, getTier2Many, putTier2, loadCodeCache, putCodeCache, settleWithin } from './store.js';
import { createAudio } from './audio.js';

export function jspiSupported() {
  return typeof WebAssembly.Suspending === 'function' && typeof WebAssembly.promising === 'function';
}

/// JavaScriptCore (Safari, and every browser on iOS) crashes on wasm tail
/// calls into other module instances and gives JSPI stacks about 400 KB:
/// the recompiler then emits bounded-stack code (x86jit Options::tail_calls).
export function isJavaScriptCore() {
  const ua = globalThis.navigator?.userAgent ?? '';
  return /AppleWebKit/.test(ua) && !/Chrome\/|Chromium\//.test(ua);
}

/// Tier 2 (LLVM) runs in a worker; functions whose hot counter (calls + loop
/// iterations) reaches this value are recompiled there in the background.
export const TIER2_THRESHOLD = 5000;
/// The LLVM toolchain (~100 MB of wasm) is loaded only after the game has
/// been running for a while: compiling it competes with game startup.
export const TIER2_START_DELAY_MS = 20000;
/// An idle LLVM worker is stopped after this long: the toolchain holds several
/// hundred MB (iOS ends a tab past 2 GB); new hot functions start it again.
export const TIER2_IDLE_MS = 15000;

// gpu: Direct3D on the GPU (gpu3d.js), with onGpuFrame(w, h) for frames it presents
// tailCalls: null picks by engine (off on JavaScriptCore)
// ramMb: the RAM games are told about (they pick their art by it)
export async function bootGame({ gameDir, gameExe, files, saves, trace = '', tier2 = true, sound = true, gpu = null, gpuStats = false, screenSize = null, tailCalls = null, ramMb = 1024, onLog, onPresent, onGpuFrame, onPersist, onExit }) {
  const wasm = await init();
  rt.rt_set_tail_calls(tailCalls ?? !isJavaScriptCore());
  rt.rt_set_ram_mb(ramMb);
  const jobs = new Map();
  let worker = null;
  let seq = 0;
  const counters = { cached: 0, compiled: 0 };
  // tier-1 code cache: translations of earlier sessions (loaded before the
  // game starts, since lookups are synchronous); new ones are written in batches
  const codeVersion = rt.rt_code_cache_version();
  const codeCache = await settleWithin(loadCodeCache(gameDir, gameExe, codeVersion), 5000, new Map());
  let codeNew = [];
  const flushCode = () => {
    if (!codeNew.length) return;
    putCodeCache(gameDir, gameExe, codeVersion, codeNew).catch(() => {});
    codeNew = [];
  };
  setInterval(flushCode, 5000);
  addEventListener('pagehide', flushCode);
  // functions that reached tier 2 in earlier sessions (address -> module key)
  // and their cached modules, preloaded so they install synchronously
  const hotKey = 'hot2:' + gameDir + ':' + gameExe;
  const hot = new Map();
  const preloaded = new Map();
  let hotBefore = 0;
  const toolchain = rt.tier2_toolchain();
  const queued = [];
  // The LLVM worker starts only when a module is missing from the cache, and
  // not before the game has run for a while (compiling the toolchain competes
  // with game startup).
  let workerAllowed = false;
  let idleTimer = 0;
  const stopWhenIdle = () => {
    clearTimeout(idleTimer);
    idleTimer = setTimeout(() => {
      if (worker && jobs.size === 0 && queued.length === 0) {
        worker.terminate();
        worker = null;
      }
    }, TIER2_IDLE_MS);
  };
  const startWorker = () => {
    worker = new Worker(new URL('./tier2-worker.js', import.meta.url), { type: 'module' });
    worker.onmessage = ({ data }) => {
      const job = jobs.get(data.id);
      jobs.delete(data.id);
      if (!data.ok) onLog?.('tier 2: ' + job.addr.toString(16) + ' failed: ' + data.error);
      else {
        counters.compiled++;
        putTier2(job.key, data.wasm.slice()).catch(() => {});
      }
      rt.rt_tier2_done(job.addr, data.ok ? data.wasm : new Uint8Array(0), data.ms);
      if (jobs.size === 0) stopWhenIdle();
    };
    worker.onerror = (e) => onLog?.('tier 2 worker error: ' + e.message);
  };
  const compileQueued = () => {
    if (!queued.length) return;
    if (!worker) startWorker();
    for (const { id, addr, ll, key } of queued.splice(0)) {
      jobs.set(id, { addr, key });
      worker.postMessage({ id, addr, ll, args: { clang: toolchain.clang, ld: toolchain.ld } });
    }
  };
  if (tier2) setTimeout(() => { workerAllowed = true; compileQueued(); }, TIER2_START_DELAY_MS);
  // modules compiled in earlier sessions (IndexedDB; position independent, so
  // installed as they are), else the LLVM worker
  const requestTier2 = async (id, addr, key, ll) => {
    // never answer inside the runtime's call (it is still busy with this request)
    await null;
    const hit = preloaded.get(key) ?? await settleWithin(getTier2(key), 5000, undefined);
    if (hit instanceof Uint8Array && hit.length > 8) {
      counters.cached++;
      rt.rt_tier2_done(addr, hit, 0);
      return;
    }
    queued.push({ id, addr, ll, key });
    if (workerAllowed) compileQueued();
  };
  rt.rt_init(
    { wait: new WebAssembly.Suspending(rt.rt_wait), yield_: new WebAssembly.Suspending(rt.rt_yield) },
    {
      log: onLog,
      present: (w, h, ptr, pitch) => onPresent(wasm.memory.buffer, ptr, w, h, pitch),
      gpu: gpu ? gpu.callbacks(() => wasm.memory.buffer, onGpuFrame, { stats: gpuStats }) : undefined,
      persist: onPersist,
      exit: onExit,
      tier2: (addr, idx, key, ll) => {
        if (!tier2) return false;
        hot.set(addr, key);
        requestTier2(++seq, addr, key, ll);
        return true;
      },
      // modules of functions that ran in tier 2 before, loaded at startup
      tier2Lookup: (key) => {
        const m = preloaded.get(key);
        if (m) counters.cached++;
        return m ?? null;
      },
      codeGet: (key) => codeCache.get(key) ?? null,
      codePut: (key, data) => {
        const copy = data.slice();
        codeCache.set(key, copy);
        codeNew.push([key, copy]);
      },
    },
  );
  rt.rt_new_process(gameDir);
  if (screenSize) rt.rt_set_screen(screenSize[0], screenSize[1]);
  // audio: the device rate must be known before the game creates sound buffers
  let audio = null;
  if (sound) try {
    audio = await createAudio((frames) => rt.rt_audio_render(frames));
    rt.rt_audio_init(audio.rate);
  } catch (e) {
    onLog?.('audio unavailable: ' + (e.message ?? e));
  }
  // functions that reached tier 2 in earlier sessions: their cached modules
  // install as soon as tier 1 compiles them (loading code runs optimized)
  if (tier2) {
    const saved = await settleWithin(getTier2(hotKey), 5000, null);
    const entries = Array.isArray(saved) ? saved : [];
    const modules = await settleWithin(getTier2Many(entries.map(([, key]) => key)), 8000, []);
    entries.forEach(([addr, key], i) => {
      hot.set(addr, key);
      const m = modules[i];
      if (m instanceof Uint8Array && m.length > 8) preloaded.set(key, m);
    });
    hotBefore = hot.size;
    rt.rt_enable_tier2(TIER2_THRESHOLD, Uint32Array.from(hot.keys()));
    setInterval(() => { if (hot.size !== hotBefore) { hotBefore = hot.size; putTier2(hotKey, [...hot]).catch(() => {}); } }, 15000);
  }
  for (const [path, data] of files) rt.rt_add_file(path, data);
  for (const [path, data] of saves) rt.rt_restore_file(path, data);
  rt.rt_start(gameExe, trace);
  return {
    frame: () => rt.rt_frame(),
    input: (kind, a, b, c) => rt.rt_input(kind, a, b, c),
    cursorGen: () => rt.rt_cursor_gen(),
    cursor: () => rt.rt_cursor(),
    stats: () => rt.rt_stats(),
    tier2: counters,
    audio,
  };
}

// rt_input kinds
export const INPUT = { MOVE: 0, DOWN: 1, UP: 2, WHEEL: 3, KEYDOWN: 4, KEYUP: 5, CHAR: 6 };
