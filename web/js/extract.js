// Promise wrapper around the extraction worker.
let worker;
let seq = 0;
const pending = new Map();

export function extractInstaller(bytes) {
  if (!worker) {
    worker = new Worker(new URL('./extract-worker.js', import.meta.url), { type: 'module' });
    worker.onmessage = ({ data }) => {
      const p = pending.get(data.id);
      pending.delete(data.id);
      if (data.ok) p.resolve(data.result); else p.reject(new Error(data.error));
    };
    worker.onerror = (e) => { for (const p of pending.values()) p.reject(new Error(e.message)); pending.clear(); };
  }
  const id = ++seq;
  // give the worker its own copy so the caller keeps the cached bytes
  const copy = bytes.slice();
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject });
    worker.postMessage({ id, bytes: copy }, [copy.buffer]);
  });
}
