// Fetch one installer out of the PopCap.tar on archive.org.
// archive.org sends no CORS headers, so requests go through the server's
// same-origin range proxy (/ia/<item>/<file>).  The installer is a byte range
// of the tar; it is fetched as several concurrent ranged streams, reassembled
// and verified against the catalog's sha256 before it is cached.

const ITEM = 'PopCap-Games';
const TAR = 'PopCap.tar';
const CHUNK = 4 << 20;   // bytes per range request
const STREAMS = 4;       // concurrent range requests
const RETRIES = 4;

export async function downloadInstaller(entry, onProgress, signal) {
  const out = new Uint8Array(entry.size);
  const chunks = [];
  for (let off = 0; off < entry.size; off += CHUNK) chunks.push([off, Math.min(entry.size, off + CHUNK)]);
  let done = 0;
  let next = 0;
  const url = 'ia/' + ITEM + '/' + TAR;

  async function fetchChunk([start, end]) {
    for (let attempt = 1; ; attempt++) {
      try {
        const first = entry.offset + start;
        const res = await fetch(url, { headers: { Range: 'bytes=' + first + '-' + (entry.offset + end - 1) }, signal, cache: 'no-store' });
        if (res.status !== 206) throw new Error('archive.org answered HTTP ' + res.status);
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
        return;
      } catch (e) {
        if (signal?.aborted || attempt >= RETRIES) throw e;
        await new Promise((r) => setTimeout(r, 500 * attempt));
      }
    }
  }

  async function worker() {
    while (next < chunks.length) await fetchChunk(chunks[next++]);
  }
  await Promise.all(Array.from({ length: STREAMS }, worker));

  const sha256 = await sha256Hex(out);
  if (sha256 !== entry.sha256) throw new Error('checksum mismatch for ' + entry.installer + ' (got ' + sha256 + ')');
  return { bytes: out, sha256 };
}

export async function sha256Hex(bytes) {
  const d = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes));
  return Array.from(d, (b) => b.toString(16).padStart(2, '0')).join('');
}
