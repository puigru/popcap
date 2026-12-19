// node tools/covers/build.mjs [--only=Key] [--games=../games] [--cache=/tmp/covers-cache]
// Builds web/covers/<key>.webp (600x900) from tools/covers/spec.mjs, and a contact
// sheet of all covers (cache dir/contact.png) for review. Needs ImageMagick, ffmpeg
// and python3; game assets come from games extracted with target/release/popcap
// (missing ones are extracted from ../installers).
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { covers } from './spec.mjs';
import { groupKey } from '../../web/js/catalog.js';

const here = path.dirname(new URL(import.meta.url).pathname);
const root = path.resolve(here, '../..');
const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const m = a.replace(/^--/, '').match(/^([^=]+)(?:=(.*))?$/); return [m[1], m[2] ?? '1']; }));
const games = path.resolve(opt.games ?? path.join(root, '../games'));
const installers = path.resolve(opt.installers ?? path.join(root, '../installers'));
const cache = path.resolve(opt.cache ?? '/tmp/covers-cache');
const outDir = path.join(root, 'web/covers');
fs.mkdirSync(cache, { recursive: true });
fs.mkdirSync(outDir, { recursive: true });
const W = 600, H = 900;
const im = (...args) => execFileSync('convert', args.flat(), { stdio: ['ignore', 'ignore', 'inherit'] });
const size = (f) => execFileSync('identify', ['-format', '%w %h', f + '[0]']).toString().split(' ').map(Number);

const catalog = JSON.parse(fs.readFileSync(path.join(root, 'web/catalog.json'), 'utf8')).installers;
function gameDir(key) {
  const dir = path.join(games, key);
  if (fs.existsSync(dir)) return dir;
  const e = catalog.filter((x) => groupKey(x) === key).sort((a, b) => (/Setup\.exe$/i.test(b.installer) ? 1 : 0) - (/Setup\.exe$/i.test(a.installer) ? 1 : 0))[0];
  execFileSync(path.join(root, 'target/release/popcap'), ['extract', path.join(installers, e.installer), dir], { stdio: 'ignore' });
  return dir;
}

// a local PNG/JPEG for a source reference
async function fetchTo(url, file) {
  if (fs.existsSync(file)) return file;
  const r = await fetch(url);
  if (!r.ok) throw new Error(url + ': HTTP ' + r.status);
  fs.writeFileSync(file, Buffer.from(await r.arrayBuffer()));
  return file;
}
const py = (script, ...args) => execFileSync('python3', [path.join(here, script), ...args], { stdio: 'ignore' });
async function resolve(ref) {
  const [kind, rest] = [ref.slice(0, ref.indexOf(':')), ref.slice(ref.indexOf(':') + 1)];
  const safe = (s) => s.replace(/[^\w.-]+/g, '_');
  if (kind === 'steam') return fetchTo('https://cdn.cloudflare.steamstatic.com/steam/apps/' + rest, path.join(cache, 'steam_' + safe(rest)));
  if (kind === 'sgdb') return fetchTo('https://cdn2.steamgriddb.com/' + rest, path.join(cache, 'sgdb_' + safe(rest)));
  if (kind !== 'game') throw new Error('unknown source ' + ref);
  const key = rest.slice(0, rest.indexOf('/')), sub = rest.slice(rest.indexOf('/') + 1);
  const dir = gameDir(key);
  const out = path.join(cache, 'game_' + key + '_' + safe(sub) + '.png');
  if (fs.existsSync(out)) return out;
  if (sub.startsWith('bbk:')) {
    // Retro64 image bank (.bbk index + .dat pixels)
    const bbk = fs.readdirSync(dir).find((f) => /\.bbk$/i.test(f) && !/8\.bbk$/i.test(f));
    const x = path.join(cache, 'bbk_' + key);
    if (!fs.existsSync(x)) py('bbk.py', path.join(dir, bbk), x);
    const name = sub.slice(4);
    const mask = path.join(x, 'mask_' + name + '.png');
    if (fs.existsSync(mask)) im(path.join(x, name + '.png'), mask, '-alpha', 'off', '-compose', 'CopyOpacity', '-composite', out);
    else fs.copyFileSync(path.join(x, name + '.png'), out);
  } else if (sub.startsWith('z:')) {
    // gf engine archive (data/*.z)
    const z = fs.readdirSync(path.join(dir, 'data')).find((f) => f.endsWith('.z'));
    const x = path.join(cache, 'z_' + key);
    const name = sub.slice(2);
    if (!fs.existsSync(path.join(x, name))) py('unz.py', path.join(dir, 'data', z), x, '^' + name.replace(/\./g, '\\.') + '$');
    im(path.join(x, name), out);
  } else if (key === 'CosmicBugs' && sub === 'logo') {
    // the title logo with the gear the game spins in place of the "o" (animations/main.xml)
    const logo = await resolve('game:CosmicBugs/bbk:logo_cosmicbugs');
    const anim = path.join(dir, 'animations');
    const g = path.join(cache, 'cb_gear.png'), gm = path.join(cache, 'cb_gear_mask.png');
    execFileSync('ffmpeg', ['-v', 'error', '-y', '-i', path.join(anim, 'o_gear_.flc'), '-frames:v', '1', g]);
    execFileSync('ffmpeg', ['-v', 'error', '-y', '-i', path.join(anim, 'mask_o_gear_.flc'), '-frames:v', '1', gm]);
    im(logo, '(', g, gm, '-alpha', 'off', '-compose', 'CopyOpacity', '-composite', ')', '-geometry', '+79+113', '-compose', 'over', '-composite', out);
  } else if (sub === 'drm-logo') {
    // the logo of the purchase screen: drm/logo.jpg with the alpha of drm/logo_.gif
    im(path.join(dir, 'drm/logo.jpg'), path.join(dir, 'drm/logo_.gif'), '-alpha', 'off', '-compose', 'CopyOpacity', '-composite', out);
  } else {
    // a file of the game, or of its .pak (PopCap archive)
    let f = path.join(dir, sub);
    if (!fs.existsSync(f)) {
      const pak = fs.readdirSync(dir).find((n) => n.toLowerCase().endsWith('.pak'));
      if (pak && !fs.existsSync(path.join(cache, 'pak_' + key))) py('unpak.py', path.join(dir, pak), path.join(cache, 'pak_' + key));
      f = path.join(cache, 'pak_' + key, sub);
    }
    im(f + '[0]', out);
  }
  return out;
}

async function build(key, c) {
  const out = path.join(outDir, key + '.webp');
  const tmp = path.join(cache, 'out_' + key + '.png');
  if (c.src) {
    // fill 2:3 (the sources are 600x900 already, or very nearly)
    im(await resolve(c.src) + '[0]', '-resize', W + 'x' + H + '^', '-gravity', 'center', '-extent', W + 'x' + H, tmp);
  } else {
    const { bg, layers = [], logo, shade = 0.3 } = c.compose;
    // background: cover the canvas, horizontal focus bg.x (0..1)
    const bf = await resolve(bg.src);
    const [bw, bh] = size(bf);
    const s = Math.max(W / bw, H / bh) * (bg.zoom ?? 1);
    const sw = Math.round(bw * s), sh = Math.round(bh * s);
    const ox = Math.round(Math.min(sw - W, Math.max(0, (bg.x ?? 0.5) * sw - W / 2)));
    const oy = Math.round(Math.min(sh - H, Math.max(0, (bg.y ?? 0.5) * sh - H / 2)));
    const args = [bf + '[0]', '-filter', 'Lanczos', '-resize', sw + 'x' + sh + '!', '-crop', W + 'x' + H + '+' + ox + '+' + oy, '+repage'];
    for (const l of layers) {
      const lf = await resolve(l.src);
      args.push('(', lf, '-resize', 'x' + l.h, ')', '-geometry', (l.at[0] >= 0 ? '+' : '') + l.at[0] + (l.at[1] >= 0 ? '+' : '') + l.at[1], '-compose', 'over', '-composite');
    }
    // a soft dark band behind the logo at the top, and a faint vignette at the bottom
    args.push('(', '-size', W + 'x' + Math.round(H * 0.5), 'gradient:rgba(0,0,0,' + shade + ')-rgba(0,0,0,0)', ')', '-gravity', 'north', '-compose', 'over', '-composite');
    args.push('(', '-size', W + 'x' + Math.round(H * 0.3), 'gradient:rgba(0,0,0,0)-rgba(0,0,0,0.35)', ')', '-gravity', 'south', '-compose', 'over', '-composite');
    // logo: w (share of the width), y (share of the height from the top), a soft shadow
    const lf = await resolve(logo.src);
    // measure the logo as drawn (without its transparent margins)
    const trimmed = path.join(cache, 'trim_' + path.basename(lf) + '.png');
    im(lf, '-trim', '+repage', trimmed);
    const [lw, lh] = size(trimmed);
    let tw = Math.round(W * logo.w), th = Math.round((lh * tw) / lw);
    const maxh = H * (logo.maxh ?? 0.36);
    if (th > maxh) { th = Math.round(maxh); tw = Math.round((lw * th) / lh); }
    args.push('(', trimmed, '-filter', 'Lanczos', '-resize', tw + 'x' + th, '(', '+clone', '-background', 'black', '-shadow', '60x10+0+6', ')', '+swap', '-background', 'none', '-layers', 'merge', '+repage', ')',
      '-gravity', 'north', '-geometry', '+0+' + Math.round(H * logo.y), '-compose', 'over', '-composite');
    im(...args, '-gravity', 'northwest', tmp);
  }
  execFileSync('cwebp', ['-quiet', '-q', '84', '-m', '6', '-sharp_yuv', tmp, '-o', out]);
  return out;
}

const done = [];
for (const [key, c] of Object.entries(covers)) {
  if (opt.only && !opt.only.split(',').includes(key)) continue;
  try {
    const f = await build(key, c);
    done.push(key);
    console.log(key.padEnd(26), c.src ? 'src' : 'composed', (fs.statSync(f).size / 1024).toFixed(0) + ' KiB');
  } catch (e) {
    console.log(key.padEnd(26), 'FAILED', e.message);
  }
}
// contact sheet
const all = Object.keys(covers).map((k) => path.join(cache, 'out_' + k + '.png')).filter((f) => fs.existsSync(f));
execFileSync('montage', ['-label', '%t', ...all, '-tile', '9x', '-geometry', '200x300+4+4', '-pointsize', '11', '-fill', '#ccc', '-background', '#16171b', path.join(cache, 'contact.png')]);
console.log('contact sheet: ' + path.join(cache, 'contact.png'));

