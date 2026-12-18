import puppeteer from 'puppeteer-core';
const extra = (process.env.ARGS ?? '').split(' ').filter(Boolean);
const browser = await puppeteer.launch({ executablePath: '/usr/bin/google-chrome', headless: true, args: ['--enable-unsafe-webgpu', '--no-first-run', ...extra] });
const page = await browser.newPage();
page.on('console', (m) => console.log('[' + m.type() + ']', m.text()));
await page.goto('http://localhost:8080/catalog.json');
console.log(await page.evaluate(async () => {
  try {
    const a = await navigator.gpu.requestAdapter();
    const d = await a.requestDevice();
    d.lost.then((i) => console.log('lost', i.reason, i.message));
    const t = d.createTexture({ size: [4, 4], format: 'rgba8unorm', usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC });
    d.queue.writeTexture({ texture: t }, new Uint8Array(64).fill(7), { bytesPerRow: 16 }, [4, 4]);
    const b = d.createBuffer({ size: 256 * 4, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
    const e = d.createCommandEncoder();
    e.copyTextureToBuffer({ texture: t }, { buffer: b, bytesPerRow: 256 }, [4, 4]);
    d.queue.submit([e.finish()]);
    await b.mapAsync(GPUMapMode.READ);
    return 'ok ' + new Uint8Array(b.getMappedRange())[0];
  } catch (e) { return 'ERR ' + e.message; }
}));
await browser.close();
