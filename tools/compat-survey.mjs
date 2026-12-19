// Compatibility survey: for one installer per game in web/catalog.json,
// extract it with the Rust CLI, run the game headless for N seconds with the
// same runtime as the browser, and record what happened.
//   node tools/compat-survey.mjs [--seconds=25] [--only=Zuma] > reports/compat.jsonl
// --monkey: play past the title screens with seeded random clicks every 1.5 s
// and a typed name now and then (new-user dialogs), to reach menus and play.
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';

const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const m = a.replace(/^--/, '').match(/^([^=]+)(?:=(.*))?$/); return [m[1], m[2] ?? '1']; }));
const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const seconds = Number(opt.seconds ?? 25);
const work = opt.work ?? '/tmp/compat';
const installers = '/home/user/workspace/installers';
const catalog = JSON.parse(fs.readFileSync(path.join(root, 'web/catalog.json'))).installers;

// one variant per game: plain "XSetup.exe", else "-en", else the first
const groups = new Map();
for (const e of catalog) {
  const base = e.installer.replace(/(Setup.*|_\d.*)\.exe$/i, '');
  const rank = /Setup\.exe$/i.test(e.installer) ? 0 : /-en\.exe$/i.test(e.installer) ? 1 : 2;
  const cur = groups.get(base);
  if (!cur || rank < cur.rank) groups.set(base, { rank, e });
}
for (const [base, { e }] of groups) {
  if (opt.only && !base.toLowerCase().includes(opt.only.toLowerCase())) continue;
  // the CLI extracts the game folder's contents straight into OUTDIR
  const dir = path.join(work, base);
  const out = path.join(work, base + '-frames');
  fs.mkdirSync(out, { recursive: true });
  // frame dumps from an earlier run would be mistaken for this one's
  for (const f of fs.readdirSync(out)) if (f.endsWith('.bgra')) fs.rmSync(path.join(out, f));
  if (!fs.existsSync(path.join(dir, e.game_exe))) {
    execFileSync(path.join(root, 'target/release/popcap'), ['extract', path.join(installers, e.installer), dir], { stdio: 'ignore' });
  }
  const t0 = Date.now();
  // run-node names the virtual game folder after the directory: use the real one
  const gameDir = path.join(work, 'games', e.game_dir);
  fs.mkdirSync(path.dirname(gameDir), { recursive: true });
  if (!fs.existsSync(gameDir)) fs.symlinkSync(dir, gameDir);
  let input = ['--clicks=' + [seconds * 0.6, seconds * 0.8].map((t) => t.toFixed(0) + ',400,300').join(';')];
  if (opt.monkey) {
    let seed = [...base].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7);
    const rnd = (n) => { seed = (seed * 1103515245 + 12345) >>> 0; return (seed >>> 8) % n; };
    const clicks = [];
    for (let t = 8; t < seconds - 1; t += 1.5) clicks.push(t.toFixed(1) + ',' + (20 + rnd(600)) + ',' + (20 + rnd(440)));
    const keys = [];
    for (let t = 14; t < seconds - 1; t += 9) keys.push(t + ',Codex\\n');
    input = ['--clicks=' + clicks.join(';'), '--keys=' + keys.join(';')];
  }
  const r = spawnSync('timeout', [String(seconds + 60), 'node', path.join(root, 'web/run-node.mjs'), gameDir, e.game_exe,
    '--seconds=' + seconds, '--out=' + out, '--frames=60', ...input,
    // --tier2=N: LLVM tier 2 as in the browser (threshold 5000 there), with a compile cache
    ...(opt.tier2 ? ['--tier2=' + opt.tier2, '--tier2cache=' + path.join(work, 'tier2cache')] : []),
    ...(opt.trace ? ['--trace=' + opt.trace] : []),
    // --screen=WxH: the desktop size (a widescreen desktop changes what the games pick)
    ...(opt.screen ? ['--screen=' + opt.screen] : [])],
    { encoding: 'utf8', maxBuffer: 64 << 20 });
  const log = (r.stdout ?? '') + (r.stderr ?? '');
  if (opt.log) {
    const keep = log.split('\n').filter((l) => !/returns flags|GetProcAddress/.test(l));
    process.stderr.write('== ' + base + ' (' + e.game_exe + ')\n' + keep.slice(-Number(opt.log === '1' ? 15 : opt.log)).join('\n') + '\n');
  }
  const frames = Number(/frames presented: (\d+)/.exec(log)?.[1] ?? 0);
  // busy share of wall time over the last 10 s (100% = cannot keep up)
  const load = /load: busy (\d+)% \(peak (\d+)%\), (\d+) fps/.exec(log);
  const stop = /STOP: (.*)|EXIT: (.*)|PANIC: (.*)|trapped: (.*)/.exec(log);
  const unimplemented = [...new Set([...log.matchAll(/unimplemented API ([\w.!:]+)/g)].map((m) => m[1]))];
  const dumps = fs.readdirSync(out).filter((f) => f.endsWith('.bgra')).sort();
  let distinct = 0;
  if (dumps.length) {
    const b = fs.readFileSync(path.join(out, dumps[dumps.length - 1]));
    const seen = new Set();
    for (let i = 0; i < b.length; i += 4 * 97) seen.add(b[i] | (b[i + 1] << 8) | (b[i + 2] << 16));
    distinct = seen.size;
  }
  const status = stop ? 'stopped' : frames === 0 ? 'no frames' : distinct < 8 ? 'blank screen' : 'runs';
  console.log(JSON.stringify({ game: e.game_dir, installer: e.installer, exe: e.game_exe, status, frames, colours: distinct,
    busy: load ? Number(load[1]) : null, peakBusy: load ? Number(load[2]) : null, fps: load ? Number(load[3]) : null,
    stop: stop ? (stop[1] ?? stop[2] ?? stop[3] ?? stop[4]).slice(0, 300) : null, unimplemented, ms: Date.now() - t0,
    lastFrame: dumps.length ? path.join(out, dumps[dumps.length - 1]) : null }));
}
