import puppeteer from 'puppeteer-core';
const extra = (process.env.ARGS ?? '').split(' ').filter(Boolean);
const browser = await puppeteer.launch({ executablePath: '/usr/bin/google-chrome', headless: !process.env.HEADFUL,
  args: ['--enable-unsafe-webgpu', '--ignore-gpu-blocklist', '--no-first-run', ...extra] });
const page = await browser.newPage();
await page.goto('http://localhost:8080/catalog.json');
const info = await page.evaluate(async () => {
  document.body.innerHTML = '<canvas id=c width=200 height=200 style="background:#000"></canvas>';
  const a = await navigator.gpu.requestAdapter();
  const d = await a.requestDevice();
  const ctx = c.getContext('webgpu');
  ctx.configure({ device: d, format: navigator.gpu.getPreferredCanvasFormat(), alphaMode: 'opaque' });
  const draw = () => {
    const e = d.createCommandEncoder();
    e.beginRenderPass({ colorAttachments: [{ view: ctx.getCurrentTexture().createView(), loadOp: 'clear', storeOp: 'store', clearValue: [1, 0, 0, 1] }] }).end();
    d.queue.submit([e.finish()]);
  };
  draw();
  setInterval(draw, 16);
  await new Promise((r) => setTimeout(r, 500));
  return { vendor: a.info.vendor, arch: a.info.architecture, desc: a.info.description, fmt: navigator.gpu.getPreferredCanvasFormat(), fb: a.isFallbackAdapter };
});
console.log(info);
await page.screenshot({ path: '/tmp/gpuprobe.png', clip: { x: 0, y: 0, width: 220, height: 220 } });
await browser.close();
