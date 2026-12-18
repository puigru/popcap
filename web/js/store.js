// Browser-side persistence.
//  - Installers: Cache API ("popcap-installers-v1"), one entry per installer,
//    keyed by a same-origin URL; the response carries the verified sha256.
//  - Game saves (files the game writes, registry.tsv): IndexedDB, keyed [gameDir, path].

const CACHE = 'popcap-installers-v1';
const key = (name) => new Request(new URL('installer-cache/' + encodeURIComponent(name), location.href));

export async function cachedInstallers() {
  const cache = await caches.open(CACHE);
  const names = new Set();
  for (const req of await cache.keys()) names.add(decodeURIComponent(new URL(req.url).pathname.split('/').pop()));
  return names;
}

export async function loadInstaller(name) {
  const cache = await caches.open(CACHE);
  const res = await cache.match(key(name));
  if (!res) return null;
  return { bytes: new Uint8Array(await res.arrayBuffer()), sha256: res.headers.get('x-sha256') };
}

export async function storeInstaller(name, bytes, sha256) {
  const cache = await caches.open(CACHE);
  await cache.put(key(name), new Response(bytes, {
    headers: { 'content-type': 'application/octet-stream', 'content-length': String(bytes.length), 'x-sha256': sha256 },
  }));
}

export async function removeInstaller(name) {
  const cache = await caches.open(CACHE);
  await cache.delete(key(name));
}

export async function storageSummary() {
  if (!navigator.storage?.estimate) return '';
  const { usage, quota } = await navigator.storage.estimate();
  return mb(usage) + ' used of ' + mb(quota);
}

export async function requestPersistence() {
  try { return await navigator.storage?.persist?.(); } catch { return false; }
}

export const mb = (n) => (n / 1048576).toFixed(n < 10 * 1048576 ? 1 : 0) + ' MB';

// ------------------------------------------------------------------ saves ---

let dbPromise;
function db() {
  dbPromise ??= new Promise((resolve, reject) => {
    const open = indexedDB.open('popcap-web', 1);
    open.onupgradeneeded = () => open.result.createObjectStore('saves');
    open.onsuccess = () => resolve(open.result);
    open.onerror = () => reject(open.error);
  });
  return dbPromise;
}

function tx(mode, fn) {
  return db().then((d) => new Promise((resolve, reject) => {
    const t = d.transaction('saves', mode);
    const out = fn(t.objectStore('saves'));
    t.oncomplete = () => resolve(out?.result ?? out);
    t.onerror = () => reject(t.error);
  }));
}

export function putSave(gameDir, path, data) {
  return tx('readwrite', (s) => data.length ? s.put(data.slice(), [gameDir, path]) : s.delete([gameDir, path]));
}

export async function loadSaves(gameDir) {
  const range = IDBKeyRange.bound([gameDir, ''], [gameDir, '\uffff']);
  const [keys, values] = await Promise.all([
    tx('readonly', (s) => s.getAllKeys(range)),
    tx('readonly', (s) => s.getAll(range)),
  ]);
  return keys.map((k, i) => [k[1], values[i]]);
}
