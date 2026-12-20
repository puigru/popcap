// Promise wrapper around the extraction worker: one worker per installer,
// ended afterwards (its wasm memory grew to the installer and all its files,
// and a phone needs that memory for the game). The bytes move to the worker
// (the caller's array is left empty).
export function extractInstaller(bytes) {
  const worker = new Worker(new URL('./extract-worker.js', import.meta.url), { type: 'module' });
  return new Promise((resolve, reject) => {
    worker.onmessage = ({ data }) => (data.ok ? resolve(data.result) : reject(new Error(data.error)));
    worker.onerror = (e) => reject(new Error(e.message));
    worker.postMessage({ id: 1, bytes }, [bytes.buffer]);
  }).finally(() => worker.terminate());
}
