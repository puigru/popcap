
import puppeteer from 'puppeteer-core';
const [w, h, out, ...steps] = process.argv.slice(2);
const browser = await puppeteer.launch({ executablePath: '/usr/bin/google-chrome', headless: true, args: ['--no-first-run', '--window-size=' + w + ',' + h], defaultViewport: { width: Number(w), height: Number(h), deviceScaleFactor: 1 } });
const page = await browser.newPage();
page.on('pageerror', (e) => console.log('PAGEERROR', e.message));
page.on('console', (m) => { if (m.type() === 'error') console.log('console error', m.text()); });
await page.goto('http://localhost:8080/', { waitUntil: 'networkidle0' });
await page.waitForSelector('.tile');
await new Promise((r) => setTimeout(r, 1200));
let i = 0;
for (const s of steps) {
  const [cmd, arg] = s.split('=');
  if (cmd === 'key') await page.keyboard.press(arg);
  else if (cmd === 'type') await page.keyboard.type(arg, { delay: 60 });
  else if (cmd === 'click') await page.click(arg);
  else if (cmd === 'wait') await new Promise((r) => setTimeout(r, Number(arg)));
  else if (cmd === 'shot') { await page.screenshot({ path: out + '-' + arg + '.png' }); console.log('shot', arg); }
  else if (cmd === 'eval') console.log(await page.evaluate(arg));
}
await page.screenshot({ path: out + '.png' });
await browser.close();

