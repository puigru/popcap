// End-to-end browser test: library -> download/cache -> extract -> run -> input.
//   node e2e.mjs [--installer=PlantsVsZombiesSetup.exe] [--out=/tmp/e2e] [--clicks=x,y,delay;...] [--seconds=N] [--fresh]
import puppeteer from 'puppeteer-core';
import fs from 'node:fs';

const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const m = a.replace(/^--/, '').match(/^([^=]+)(?:=(.*))?$/); return [m[1], m[2] ?? '1']; }));
const installer = opt.installer ?? 'PlantsVsZombiesSetup.exe';
const out = opt.out ?? '/tmp/e2e';
const profile = opt.profile ?? '/tmp/popcap-chrome-profile';
fs.mkdirSync(out, { recursive: true });
if (opt.fresh) fs.rmSync(profile, { recursive: true, force: true });

const browser = await puppeteer.launch({
  executablePath: '/usr/bin/google-chrome',
  headless: !opt.headful,
  userDataDir: profile,
  defaultViewport: { width: 1280, height: 900 },
  args: ['--enable-unsafe-webgpu', '--ignore-gpu-blocklist', '--enable-features=Vulkan', '--no-first-run', '--window-size=1280,1000'],
});
const page = (await browser.pages())[0] ?? (await browser.newPage());
const t0 = Date.now();
const stamp = () => ((Date.now() - t0) / 1000).toFixed(1).padStart(6);
const logLines = [];
page.on('console', (m) => { const s = stamp() + ' [' + m.type() + '] ' + m.text(); logLines.push(s); if (!/^\s*[\d.]+ \[log\]\s+[\d.]+ /.test(s) || opt.verbose) console.log(s); });
page.on('pageerror', (e) => console.log(stamp(), 'PAGEERROR', e.message));
const shot = async (name) => { await page.screenshot({ path: out + '/' + name + '.png' }); console.log(stamp(), 'screenshot', name); };
const canvasShot = async (name) => { const c = await page.$('#screen'); await c.screenshot({ path: out + '/' + name + '.png' }); console.log(stamp(), 'canvas screenshot', name); };

await page.goto(opt.url ?? 'http://localhost:8080/', { waitUntil: 'networkidle0' });
await page.waitForSelector('.card');
await shot('01-library');

// pick the card + variant and press Play
await page.evaluate((inst) => {
  for (const card of document.querySelectorAll('.card')) {
    const sel = card.querySelector('.lang');
    if ([...sel.options].some((o) => o.value === inst)) { sel.value = inst; sel.dispatchEvent(new Event('change')); card.scrollIntoView(); card.querySelector('.play').click(); return; }
  }
  throw new Error('installer not in catalog');
}, installer);
let lastPct = -1;
const started = Date.now();
for (;;) {
  const s = await page.evaluate(() => ({ text: document.querySelector('#overlay-text')?.textContent, hidden: document.querySelector('#overlay').hidden, player: !document.querySelector('#player').hidden }));
  const pct = s.text?.match(/(\d+)%/)?.[1];
  if (pct && Number(pct) >= lastPct + 25) { lastPct = Number(pct); console.log(stamp(), s.text); if (lastPct >= 25 && lastPct < 50) await shot('02-downloading'); }
  if (s.text?.startsWith('Failed') || s.text?.startsWith('The game has exited')) { console.log(stamp(), s.text); break; }
  if (s.player && s.hidden) { console.log(stamp(), 'first frame on screen'); break; }
  if (Date.now() - started > 600000) { console.log('timeout waiting for the game'); break; }
  await new Promise((r) => setTimeout(r, 250));
}
await new Promise((r) => setTimeout(r, Number(opt.settle ?? 15) * 1000));
await shot('03-player');
await canvasShot('04-canvas');
let n = 5;
for (const step of (opt.clicks ?? '').split(';').filter(Boolean)) {
  const [x, y, delay] = step.split(',').map(Number);
  const box = await (await page.$('#screen')).boundingBox();
  const [fw, fh] = await page.evaluate(() => [window.popcap?.frameW ?? 800, window.popcap?.frameH ?? 600]);
  await page.mouse.move(box.x + (x / fw) * box.width, box.y + (y / fh) * box.height, { steps: 5 });
  await new Promise((r) => setTimeout(r, 200));
  await page.mouse.down();
  await new Promise((r) => setTimeout(r, 120));
  await page.mouse.up();
  await new Promise((r) => setTimeout(r, (delay || 3) * 1000));
  await canvasShot(String(n++).padStart(2, '0') + '-after-click-' + x + '-' + y);
}
await new Promise((r) => setTimeout(r, Number(opt.seconds ?? 0) * 1000));
const status = await page.evaluate(() => document.querySelector('#player-status')?.textContent);
console.log(stamp(), 'frame sample:', await page.evaluate(() => window.popcap?.sample?.()));
const stats = await page.evaluate(() => window.popcap?.runtime?.stats());
console.log(stamp(), 'status:', status);
console.log(stats);
fs.writeFileSync(out + '/console.log', logLines.join('\n'));
fs.writeFileSync(out + '/game.log', await page.evaluate(() => document.querySelector('#log').textContent));
await shot(String(n).padStart(2, '0') + '-final');
await browser.close();
