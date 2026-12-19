// Tier-2 compiler: LLVM (clang -O2 + wasm-ld, themselves compiled to
// WebAssembly by YoWASP) turns the runtime's LLVM IR for hot guest functions
// into optimized wasm modules.  Runs in a Web Worker (browser) or a
// worker_threads worker (Node), one compile at a time.
const isNode = typeof process === 'object' && !!process.versions?.node;
let post;
let toolchain;
let chain = Promise.resolve();

if (isNode) {
  const { parentPort } = await import('node:worker_threads');
  post = (m, t) => parentPort.postMessage(m, t);
  parentPort.on('message', (m) => (chain = chain.then(() => handle(m))));
} else {
  post = (m, t) => self.postMessage(m, t);
  self.onmessage = (e) => (chain = chain.then(() => handle(e.data)));
}

// "obj": a cached object file for this IR; only the (region-specific) link runs.
// Replies carry the object so callers can cache it independently of the region.
async function handle({ id, addr, ll, obj, args }) {
  const t0 = performance.now();
  try {
    toolchain ??= await import(new URL('../vendor/yowasp-clang/bundle.js', import.meta.url).href);
    const name = 'x86_' + addr.toString(16).padStart(8, '0');
    let log = '';
    const stderr = (b) => { if (b) log += new TextDecoder().decode(b); };
    const o = obj ? { 'f.o': obj } : await toolchain.commands.clang([...args.clang, 'f.ll', '-o', 'f.o'], { 'f.ll': ll }, { stdout: null, stderr });
    const w = await toolchain.commands['wasm-ld']([...args.ld, '--export=' + name, 'f.o', '-o', 'f.wasm'], { 'f.o': o['f.o'] }, { stdout: null, stderr });
    const wasm = w['f.wasm'];
    const object = new Uint8Array(o['f.o']);
    post({ id, ok: true, wasm, obj: object, linkedOnly: !!obj, ms: performance.now() - t0 }, [wasm.buffer, object.buffer]);
  } catch (e) {
    post({ id, ok: false, error: String(e?.message ?? e).slice(0, 2000), ms: performance.now() - t0 });
  }
}
