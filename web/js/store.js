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
    const open = indexedDB.open('popcap-web', 2);
    open.onupgradeneeded = () => {
      const names = open.result.objectStoreNames;
      if (!names.contains('saves')) open.result.createObjectStore('saves');
      // tier-2 (LLVM) modules keyed by the sha256 of their LLVM IR
      if (!names.contains('tier2')) open.result.createObjectStore('tier2');
    };
    open.onsuccess = () => resolve(open.result);
    open.onerror = () => reject(open.error);
  });
  return dbPromise;
}

function tx(mode, fn, storeName = 'saves') {
  return db().then((d) => new Promise((resolve, reject) => {
    const t = d.transaction(storeName, mode);
    const out = fn(t.objectStore(storeName));
    t.oncomplete = () => resolve(out instanceof IDBRequest ? out.result : out);
    t.onerror = () => reject(t.error);
  }));
}

export const getTier2 = (key) => tx('readonly', (s) => s.get(key), 'tier2');
/// Several records in one transaction (undefined where missing).
export const getTier2Many = (keys) => tx('readonly', (s) => {
  const out = new Array(keys.length);
  keys.forEach((k, i) => { s.get(k).onsuccess = (e) => (out[i] = e.target.result); });
  return out;
}, 'tier2');
export const putTier2 = (key, bytes) => tx('readwrite', (s) => s.put(bytes, key), 'tier2');
export const clearTier2 = () => tx('readwrite', (s) => s.clear(), 'tier2');
export const countTier2 = () => tx('readonly', (s) => s.count(), 'tier2');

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

// ------------------------------------------------------------ code cache ---
// Tier-1 translations from earlier sessions (see Emu::compile), one record
// per function in the "tier2" store under "code1:<game>:<exe>:<build>:<key>".

const codePrefix = (gameDir, exe) => 'code1:' + gameDir + ':' + exe + ':';

/// "p", or "fallback" if it has not settled after "ms" (a transaction left
/// open by a web process iOS ended can hold a store for minutes; a game then
/// starts without its caches).
export function settleWithin(p, ms, fallback) {
  return Promise.race([p.catch(() => fallback), new Promise((r) => setTimeout(() => r(fallback), ms))]);
}

/// The entries of this game's executable made by recompiler build "version"
/// (key -> bytes); entries of other builds are deleted.
export async function loadCodeCache(gameDir, exe, version) {
  const game = codePrefix(gameDir, exe);
  const keep = game + version + ':';
  const range = IDBKeyRange.bound(keep, keep + '\uffff');
  const [keys, values] = await Promise.all([
    tx('readonly', (s) => s.getAllKeys(range), 'tier2'),
    tx('readonly', (s) => s.getAll(range), 'tier2'),
  ]);
  // other builds' entries go afterwards (not in the way of the game's start)
  tx('readwrite', (s) => {
    const req = s.openKeyCursor(IDBKeyRange.bound(game, game + '\uffff'));
    req.onsuccess = () => {
      const c = req.result;
      if (!c) return;
      if (!String(c.key).startsWith(keep)) s.delete(c.key);
      c.continue();
    };
  }, 'tier2').catch(() => {});
  return new Map(keys.map((k, i) => [String(k).slice(keep.length), values[i]]));
}

/// Store new entries ([key, bytes] pairs) in one transaction.
export function putCodeCache(gameDir, exe, version, entries) {
  const p = codePrefix(gameDir, exe) + version + ':';
  return tx('readwrite', (s) => { for (const [k, v] of entries) s.put(v, p + k); }, 'tier2');
}
