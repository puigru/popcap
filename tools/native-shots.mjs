// Native screenshot comparison: each game under Wine (Xvfb :99, screenshot of
// the whole screen) and in the runtime (last presented frame), both after the
// same number of seconds without input; writes OUT/<n>-wine.png and
// OUT/<n>-ours.png and a pairs.png contact sheet (Wine left, runtime right).
//   node tools/native-shots.mjs [--seconds=25] [--out=/tmp/shots] [--only=Zuma]
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync, spawn } from 'node:child_process';

const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const m = a.replace(/^--/, '').match(/^([^=]+)(?:=(.*))?$/); return [m[1], m[2] ?? '1']; }));
const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const seconds = Number(opt.seconds ?? 25);
const out = opt.out ?? '/tmp/shots';
const games = path.join(opt.work ?? '/tmp/compat', 'games');
const catalog = JSON.parse(fs.readFileSync(path.join(root, 'web/catalog.json'))).installers;
const env = { ...process.env, DISPLAY: process.env.DISPLAY ?? ':99', WINEDEBUG: '-all' };
fs.mkdirSync(out, { recursive: true });
const sleep = (s) => new Promise((r) => setTimeout(r, s * 1000));
const seen = new Set();
let n = 0;
const list = [];
for (const e of catalog) {
  const dir = path.join(games, e.game_dir);
  if (seen.has(e.game_dir) || !fs.existsSync(path.join(dir, e.game_exe))) continue;
  seen.add(e.game_dir);
  if (opt.only && !e.game_dir.toLowerCase().includes(opt.only.toLowerCase())) continue;
  const id = String(n++).padStart(2, '0');
  const wine = spawn('wine', [e.game_exe], { cwd: dir, env, stdio: 'ignore' });
  await sleep(seconds);
  spawnSync('import', ['-window', 'root', path.join(out, id + '-wine.png')], { env });
  wine.kill();
  spawnSync('wineserver', ['-k'], { env });
  await sleep(1);
  const frames = path.join(out, id + '-frames');
  fs.rmSync(frames, { recursive: true, force: true });
  spawnSync('node', [path.join(root, 'web/run-node.mjs'), dir, e.game_exe, '--seconds=' + seconds, '--out=' + frames, '--frames=100000',
    '--restore=/tmp/native-compare-registry.tsv@registry.tsv', '--tier2=5000', '--tier2cache=' + path.join(opt.work ?? '/tmp/compat', 'tier2cache')], { stdio: 'ignore' });
  const last = fs.existsSync(frames) ? fs.readdirSync(frames).filter((f) => f.endsWith('.bgra')).sort().pop() : null;
  if (last) {
    spawnSync('node', [path.join(root, 'tools/bgra2png.mjs'), frames, String(Number(last.match(/\d+/)[0]))]);
    fs.copyFileSync(path.join(frames, last.replace('.bgra', '.png')), path.join(out, id + '-ours.png'));
  }
  list.push({ id, game: e.game_dir });
  console.log(JSON.stringify({ id, game: e.game_dir, ours: !!last }));
}
// contact sheet: rows of (wine | ours), 2 games per row
const tiles = [];
for (const { id, game } of list) {
  for (const side of ['wine', 'ours']) {
    const f = path.join(out, id + '-' + side + '.png');
    tiles.push(fs.existsSync(f) ? f : 'xc:gray');
  }
}
spawnSync('montage', [...tiles, '-tile', '4x', '-geometry', '256x192+2+2', '-background', '#222', path.join(out, 'pairs.png')]);
fs.writeFileSync(path.join(out, 'index.json'), JSON.stringify(list, null, 1));

