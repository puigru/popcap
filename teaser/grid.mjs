// The library part of the teaser: the real web app's infinity grid in headless
// Chrome, flown through on a virtual clock.  Each output frame advances the
// page's clock by exactly 1/60 s (CDP virtual time) before it is captured, so
// the motion is perfectly smooth however long rendering takes.
//
//   node teaser/grid.mjs [--out=DIR] [--seconds=8] [--size=1920x1080]
//
// --plan: [[seconds, "ArrowRight" | { focus: "Game title" }], ...], the camera's moves.
import fs from 'node:fs';
import path from 'node:path';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import puppeteer from 'puppeteer-core';
import { REPO } from './lib/games.mjs';
import { chrome, ffmpeg } from './lib/tools.mjs';

const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const [k, ...v] = a.replace(/^--/, '').split('='); return [k, v.join('=') || '1']; }));
const outDir = path.resolve(opt.out ?? path.join(REPO, 'teaser/.cache/clips'));
fs.mkdirSync(outDir, { recursive: true });
const SECONDS = Number(opt.seconds ?? 8);
const [W, H] = (opt.size ?? '1920x1080').split('x').map(Number);
const FPS = 60;

// a static server for web/ (the app runs as plain files)
const MIME = { '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css', '.json': 'application/json', '.webp': 'image/webp', '.wasm': 'application/wasm', '.svg': 'image/svg+xml', '.webmanifest': 'application/json' };
const server = http.createServer((req, res) => {
  const p = path.join(REPO, 'web', decodeURIComponent(new URL(req.url, 'http://x').pathname));
  if (!p.startsWith(path.join(REPO, 'web')) || !fs.existsSync(p) || fs.statSync(p).isDirectory()) {
    const idx = path.join(REPO, 'web/index.html');
    if (req.url === '/' ) { res.writeHead(200, { 'content-type': 'text/html' }); return res.end(fs.readFileSync(idx)); }
    res.writeHead(404); return res.end();
  }
  res.writeHead(200, { 'content-type': MIME[path.extname(p)] ?? 'application/octet-stream' });
  res.end(fs.readFileSync(p));
});
server.listen(0);
await once(server, 'listening');
const url = 'http://127.0.0.1:' + server.address().port + '/';

const browser = await puppeteer.launch({
  executablePath: chrome(), headless: true,
  args: ['--no-first-run', '--hide-scrollbars', '--force-device-scale-factor=1', '--window-size=' + W + ',' + H, '--enable-gpu-rasterization', '--ignore-gpu-blocklist'],
  defaultViewport: { width: W, height: H, deviceScaleFactor: 1 },
});
const page = await browser.newPage();
await page.goto(url, { waitUntil: 'networkidle0' });
await page.waitForSelector('.tile');
// the teaser's look: no chrome around the grid, the cursor hidden
await page.addStyleTag({ content: 'header.top, footer.caption { opacity: 0 !important; } * { cursor: none !important; }' });
// every cover decoded before the clock starts
await page.evaluate(async () => { await Promise.all([...document.images].map((i) => i.decode().catch(() => {}))); });
await new Promise((r) => setTimeout(r, 1500));

// the grid's animation on a stepped clock: exactly 1/60 s per frame
await page.evaluate(() => window.arcade.flow().manualClock());
const plan = JSON.parse(opt.plan ?? '[[0.2,"ArrowRight"],[0.9,"ArrowRight"],[1.6,"ArrowDown"],[2.3,"ArrowRight"],[3.0,"ArrowRight"],[3.7,"ArrowDown"],[4.4,"ArrowLeft"],[5.1,"ArrowDown"],[5.8,"ArrowRight"]]');
const ff = spawn(ffmpeg(), ['-v', 'error', '-y', '-f', 'image2pipe', '-framerate', String(FPS), '-c:v', 'png', '-i', '-', '-c:v', 'ffv1', '-level', '3', '-pix_fmt', 'bgr0', path.join(outDir, 'grid.mkv')], { stdio: ['pipe', 'inherit', 'inherit'] });
let next = 0;
for (let f = 0; f < SECONDS * FPS; f++) {
  const t = f / FPS;
  while (next < plan.length && plan[next][0] <= t) {
    const step = plan[next++][1];
    if (typeof step === 'string') await page.keyboard.press(step);
    else await page.evaluate((title) => { const g = window.arcade.games().find((x) => x.title === title); window.arcade.flow().focusData(g); }, step.focus);
  }
  await page.evaluate((ms) => window.arcade.flow().step(ms), 1000 / FPS);
  const shot = await page.screenshot({ type: 'png', optimizeForSpeed: true });
  if (!ff.stdin.write(shot)) await once(ff.stdin, 'drain');
  if (f % 60 === 0) console.log('grid frame', f);
}
ff.stdin.end();
await once(ff, 'close');
await browser.close();
server.close();
console.log('grid.mkv:', SECONDS * FPS, 'frames', W + 'x' + H);
