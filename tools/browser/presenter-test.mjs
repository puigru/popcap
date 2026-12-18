import puppeteer from 'puppeteer-core';
const browser = await puppeteer.launch({ executablePath: '/usr/bin/google-chrome', headless: true, args: ['--enable-unsafe-webgpu', '--ignore-gpu-blocklist', '--no-first-run'] });
const page = await browser.newPage();
page.on('console', (m) => console.log('[' + m.type() + ']', m.text()));
await page.goto('http://localhost:8080/tests/presenter.html');
await page.waitForFunction(() => document.title === 'done', { timeout: 30000 });
console.log(await page.$eval('#out', (e) => e.textContent));
await browser.close();
