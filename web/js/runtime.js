// Boots the Rust runtime (crates/web): Win32 process emulation plus the x86
// recompiler that emits wasm modules at run time.  Guest threads run as
// WebAssembly.promising calls and block through JSPI (WebAssembly.Suspending).
import init, * as rt from '../pkg/popcap_web.js';

export function jspiSupported() {
  return typeof WebAssembly.Suspending === 'function' && typeof WebAssembly.promising === 'function';
}

export async function bootGame({ gameDir, gameExe, files, saves, trace = '', onLog, onPresent, onPersist, onExit }) {
  const wasm = await init();
  rt.rt_init(
    { wait: new WebAssembly.Suspending(rt.rt_wait), yield_: new WebAssembly.Suspending(rt.rt_yield) },
    {
      log: onLog,
      present: (w, h, ptr, pitch) => onPresent(wasm.memory.buffer, ptr, w, h, pitch),
      persist: onPersist,
      exit: onExit,
    },
  );
  rt.rt_new_process(gameDir);
  for (const [path, data] of files) rt.rt_add_file(path, data);
  for (const [path, data] of saves) rt.rt_restore_file(path, data);
  rt.rt_start(gameExe, trace);
  return {
    frame: () => rt.rt_frame(),
    input: (kind, a, b, c) => rt.rt_input(kind, a, b, c),
    stats: () => rt.rt_stats(),
  };
}

// rt_input kinds
export const INPUT = { MOVE: 0, DOWN: 1, UP: 2, WHEEL: 3, KEYDOWN: 4, KEYUP: 5, CHAR: 6 };
