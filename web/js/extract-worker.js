// Runs the Rust installer extractor (crates/installer, compiled to wasm) off
// the main thread.  Input: installer bytes.  Output: the game folder layout
// and its files, transferred without copies.
import init, { extract_installer } from '../pkg/popcap_web.js';

const ready = init();

self.onmessage = async ({ data: { id, bytes } }) => {
  try {
    await ready;
    const t0 = performance.now();
    const r = extract_installer(new Uint8Array(bytes));
    const ms = performance.now() - t0;
    const result = { gameDir: r.gameDir, gameExe: r.gameExe, sha256: r.sha256, files: r.files, ms };
    self.postMessage({ id, ok: true, result }, r.files.map((f) => f[1].buffer));
  } catch (e) {
    self.postMessage({ id, ok: false, error: String(e?.message ?? e) });
  }
};
