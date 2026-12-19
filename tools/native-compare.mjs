// Native-speed comparison: each game's frame rate under Wine on this machine
// (its own 2D renderer, as the runtime uses without a GPU) against the
// runtime (run-node.mjs, LLVM tier 2 with a compile cache), both for the same
// time without input. One JSON line per game.
//   node tools/native-compare.mjs [--seconds=45] [--only=Zuma] > reports/native.jsonl
// --baseline=reports/native-X.jsonl reuses that report's Wine numbers (runtime only).
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';

const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const m = a.replace(/^--/, '').match(/^([^=]+)(?:=(.*))?$/); return [m[1], m[2] ?? '1']; }));
const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const seconds = Number(opt.seconds ?? 45);
const games = path.join(opt.work ?? '/tmp/compat', 'games');
const catalog = JSON.parse(fs.readFileSync(path.join(root, 'web/catalog.json'))).installers;
const wineEnv = { ...process.env, DISPLAY: process.env.DISPLAY ?? ':99', WINEDEBUG: '-all,fps' };
const userReg = path.join(process.env.HOME, '.wine/user.reg');

// PopCap games keep their settings under HKCU\Software\PopCap\<name>: turn 3D off
// everywhere (Wine), and give the runtime the same setting (a registry.tsv preload)
const tsv = '/tmp/native-compare-registry.tsv';
function no3d() {
  const keys = new Set([...fs.readFileSync(userReg, 'latin1').matchAll(/^\[Software\\\\PopCap\\\\([^\\\]]+)\]/gm)].map((m) => m[1]));
  for (const k of keys) spawnSync('wine', ['reg', 'add', 'HKCU\\Software\\PopCap\\' + k, '/v', 'Is3D', '/t', 'REG_DWORD', '/d', '0', '/f'], { env: wineEnv, stdio: 'ignore' });
  spawnSync('wineserver', ['-w'], { env: wineEnv });
  fs.writeFileSync(tsv, [...keys].map((k) => ['hkey_current_user', 'software', 'popcap', k.toLowerCase()].join('\\') + '\tis3d\t4\t00000000\n').join(''));
  return keys.size;
}

function wineFps(dir, exe, secs) {
  const r = spawnSync('timeout', [String(secs), 'wine', exe], { cwd: dir, env: wineEnv, encoding: 'latin1', maxBuffer: 256 << 20 });
  spawnSync('wineserver', ['-k'], { env: wineEnv });
  const lines = ((r.stdout ?? '') + (r.stderr ?? '')).split('\n').filter((l) => l.includes('approx'));
  const key = ['ddraw_surface_update_frontbuffer', 'wined3d_cs_exec_present', 'wglSwapBuffers'].find((k) => lines.some((l) => l.includes(k)));
  const v = lines.filter((l) => key && l.includes(key)).map((l) => Number(/approx ([0-9.]+)fps/.exec(l)[1]));
  const tail = v.slice(Math.floor(v.length / 2)).sort((a, b) => a - b);
  return tail.length ? tail[Math.floor(tail.length / 2)] : null;
}

function ourFps(dir, exe, secs) {
  const r = spawnSync('node', [path.join(root, 'web/run-node.mjs'), dir, exe, '--seconds=' + secs, '--out=/tmp/native-compare-out', '--restore=' + tsv + '@registry.tsv', '--tier2=5000', '--tier2cache=' + path.join(opt.work ?? '/tmp/compat', 'tier2cache')], { encoding: 'utf8', maxBuffer: 256 << 20 });
  const m = /load: busy (\d+)% \(peak (\d+)%\), (\d+) fps/.exec(r.stdout ?? '');
  return m ? { fps: Number(m[3]), busy: Number(m[1]) } : null;
}

const seen = new Set();
const baseline = opt.baseline ? new Map(fs.readFileSync(opt.baseline, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l)).map((e) => [e.game, e])) : null;
for (const e of catalog) {
  const dir = path.join(games, e.game_dir);
  if (seen.has(e.game_dir) || !fs.existsSync(path.join(dir, e.game_exe))) continue;
  seen.add(e.game_dir);
  if (opt.only && !e.game_dir.toLowerCase().includes(opt.only.toLowerCase())) continue;
  let native;
  if (baseline) {
    if (!baseline.has(e.game_dir)) continue;
    native = baseline.get(e.game_dir).nativeFps;
  } else {
    // a short first run creates the game's registry key, then 3D goes off
    wineFps(dir, e.game_exe, 12);
    no3d();
    native = wineFps(dir, e.game_exe, seconds);
  }
  const ours = ourFps(dir, e.game_exe, seconds);
  console.log(JSON.stringify({ game: e.game_dir, exe: e.game_exe, nativeFps: native, fps: ours?.fps ?? null, busy: ours?.busy ?? null,
    ratio: native && ours ? Number((ours.fps / native).toFixed(2)) : null }));
}
