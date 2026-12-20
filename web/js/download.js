// Fetch one installer out of the PopCap.tar on archive.org.
//
// Two routes, both verified against the catalog's sha256 before caching:
//  - proxy: the popcap-server's same-origin range proxy (/ia/<item>/<file>).
//    archive.org's raw item downloads send no CORS headers, so this is the
//    only way to read byte ranges of the tar; the installer is fetched as
//    several concurrent ranged streams and reassembled.
//  - direct: archive.org's in-tar viewer (download/<item>/<tar>/<member>)
//    sends CORS headers, so a static host (GitHub Pages) can fetch the
//    installer straight from archive.org.  It ignores Range, so it is one
//    stream per installer.
// The proxy is probed once; without it (a 404 from a static host) every
// download goes direct.

const ITEM = 'PopCap-Games';
const TAR = 'PopCap.tar';
const CHUNK = 4 << 20;   // bytes per range request
const STREAMS = 4;       // concurrent range requests
const RETRIES = 4;

let route = null;        // 'proxy' | 'direct', decided by the first download

export async function downloadInstaller(entry, onProgress, signal) {
  if (route !== 'direct') {
    try {
      const out = await viaProxy(entry, onProgress, signal);
      route = 'proxy';
      return verified(entry, out);
    } catch (e) {
      if (signal?.aborted || route === 'proxy' || !(e instanceof NoProxy)) throw e;
      route = 'direct';
    }
  }
  return verified(entry, await direct(entry, onProgress, signal));
}

class NoProxy extends Error {}

async function verified(entry, out) {
  const sha256 = await sha256Hex(out);
  if (sha256 !== entry.sha256) throw new Error('checksum mismatch for ' + entry.installer + ' (got ' + sha256 + ')');
  return { bytes: out, sha256 };
}

async function retrying(signal, fn) {
  for (let attempt = 1; ; attempt++) {
    try {
      return await fn();
    } catch (e) {
      if (signal?.aborted || e instanceof NoProxy || attempt >= RETRIES) throw e;
      await new Promise((r) => setTimeout(r, 500 * attempt));
    }
  }
}

async function viaProxy(entry, onProgress, signal) {
  const out = new Uint8Array(entry.size);
  const chunks = [];
  for (let off = 0; off < entry.size; off += CHUNK) chunks.push([off, Math.min(entry.size, off + CHUNK)]);
  let done = 0;
  let next = 0;
  const url = 'ia/' + ITEM + '/' + TAR;

  const fetchChunk = ([start, end]) => retrying(signal, async () => {
    const first = entry.offset + start;
    const res = await fetch(url, { headers: { Range: 'bytes=' + first + '-' + (entry.offset + end - 1) }, signal, cache: 'no-store' });
    // a static host answers 404 (or the page itself, 200) where the proxy would be
    if (route === null && res.status !== 206 && res.status < 500) throw new NoProxy('no range proxy (HTTP ' + res.status + ')');
    if (res.status !== 206) throw new Error('archive.org answered HTTP ' + res.status);
    route = 'proxy';
    const reader = res.body.getReader();
    let pos = start;
    for (;;) {
      const { done: eof, value } = await reader.read();
      if (eof) break;
      if (pos + value.length > end) throw new Error('range overrun');
      out.set(value, pos);
      pos += value.length;
      done += value.length;
      onProgress?.(done / entry.size);
    }
    if (pos !== end) throw new Error('short range: ' + (pos - start) + ' of ' + (end - start) + ' bytes');
  });

  // the first chunk alone settles whether the proxy exists
  if (chunks.length) await fetchChunk(chunks[next++]);
  async function worker() {
    while (next < chunks.length) await fetchChunk(chunks[next++]);
  }
  await Promise.all(Array.from({ length: STREAMS }, worker));
  return out;
}

function direct(entry, onProgress, signal) {
  const url = 'https://archive.org/download/' + ITEM + '/' + TAR + '/' + encodeURIComponent(entry.installer);
  return retrying(signal, async () => {
    const res = await fetch(url, { signal, cache: 'no-store', credentials: 'omit' });
    if (!res.ok) throw new Error('archive.org answered HTTP ' + res.status);
    const out = new Uint8Array(entry.size);
    const reader = res.body.getReader();
    let pos = 0;
    for (;;) {
      const { done: eof, value } = await reader.read();
      if (eof) break;
      if (pos + value.length > entry.size) throw new Error('download overrun');
      out.set(value, pos);
      pos += value.length;
      onProgress?.(pos / entry.size);
    }
    if (pos !== entry.size) throw new Error('short download: ' + pos + ' of ' + entry.size + ' bytes');
    return out;
  });
}

export async function sha256Hex(bytes) {
  const d = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
  return Array.from(d, (b) => b.toString(16).padStart(2, '0')).join('');
}
