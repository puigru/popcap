// node tools/profsum.mjs FILE.cpuprofile [fromSeconds] [toSeconds]
// Self time per function (and per script) within a time window.
import fs from 'node:fs';
const [file, from = '0', to = '1e9'] = process.argv.slice(2);
const p = JSON.parse(fs.readFileSync(file));
const nodes = new Map(p.nodes.map((n) => [n.id, n]));
const self = new Map(), byUrl = new Map();
let t = 0, total = 0;
for (let i = 0; i < p.samples.length; i++) {
  t += p.timeDeltas[i];
  const s = t / 1e6;
  if (s < Number(from) || s > Number(to)) continue;
  const n = nodes.get(p.samples[i]);
  const cf = n.callFrame;
  const name = (cf.functionName || '(anon)') + ' ' + (cf.url.split('/').pop() || '') ;
  const dt = p.timeDeltas[i] / 1000;
  total += dt;
  self.set(name, (self.get(name) ?? 0) + dt);
  const kind = cf.url.includes('wasm') ? (/^\$?f$|^wasm-function/.test(cf.functionName) || cf.url.startsWith('wasm://wasm/') && !cf.url.includes('popcap') ? 'jit/wasm module ' + cf.url.split('/').pop() : 'wasm') : (cf.url || cf.functionName);
  byUrl.set(kind, (byUrl.get(kind) ?? 0) + dt);
}
const top = (m, n) => [...m].sort((a, b) => b[1] - a[1]).slice(0, n).map(([k, v]) => (v / total * 100).toFixed(1).padStart(5) + '%  ' + k).join('\n');
console.log('window', from, '-', to, 's, sampled ms', total.toFixed(0));
console.log(top(self, 30));
console.log('--- by script');
console.log(top(byUrl, 12));
