// Draw-throughput benchmark of web/js/gpu3d.js: N blended textured quads per frame.
//   node gpubench.mjs [--quads=200] [--size=800x600] [--frames=10]
import puppeteer from 'puppeteer-core';
const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const m = a.replace(/^--/, '').match(/^([^=]+)(?:=(.*))?$/); return [m[1], m[2] ?? '1']; }));
const browser = await puppeteer.launch({ executablePath: '/usr/bin/google-chrome', headless: true, args: ['--enable-unsafe-webgpu', '--ignore-gpu-blocklist', '--enable-features=Vulkan', '--no-first-run', ...(opt.args ?? '').split(' ').filter(Boolean)] });
const page = await browser.newPage();
page.on('console', (m) => console.log('[page]', m.text()));
await page.goto('http://localhost:8080/tests/presenter.html');
const result = await page.evaluate(async ({ quads, size, frames, simple }) => {
  const { createGpu3d } = await import('/js/gpu3d.js');
  const [W, H] = size.split('x').map(Number);
  const canvas = document.createElement('canvas');
  canvas.width = W; canvas.height = H;
  document.body.append(canvas);
  const g = createGpu3d(canvas, { force: true });
  const mem = new ArrayBuffer(64 << 20);
  const cb = g.callbacks(() => mem, () => {});
  const tex = cb.create(512, 512);
  const pix = new Uint8Array(mem, 1 << 20, 512 * 512 * 4);
  for (let i = 0; i < pix.length; i++) pix[i] = (i * 37) & 255;
  cb.upload(tex, 512, 512, 1 << 20);
  const target = cb.create(W, H);
  const state = new Uint32Array(mem, 0, 23);
  state.set([W, H, simple ? 256 : 1 | 4 | 8 | 16 | 256, 5, 6, 8, 0, 4, 2, 0, 4, 2, 0, 0, 0, 512, 512, 0, 0, W, H, 0xFFFFFFFF, 0]);
  const v = new Float32Array(mem, 4096, 60);
  const corner = (i, x, y, u, vv) => v.set([x, y, 0, 1, u, vv, 1, 1, 1, 0.8], i * 10);
  corner(0, -0.5, -0.5, 0, 0); corner(1, W - 0.5, -0.5, 1, 0); corner(2, -0.5, H - 0.5, 0, 1);
  corner(3, W - 0.5, -0.5, 1, 0); corner(4, W - 0.5, H - 0.5, 1, 1); corner(5, -0.5, H - 0.5, 0, 1);
  const out = new ArrayBuffer(4);
  const times = [];
  for (let f = 0; f < frames; f++) {
    const t0 = performance.now();
    for (let q = 0; q < quads; q++) cb.draw(target, tex, 0, 4096, 6);
    cb.present(target, 0, 0, W, H);
    cb.read(target, 1, 1, 8 << 20); // waits for the GPU
    times.push(performance.now() - t0);
  }
  const ext = document.createElement('canvas').getContext('webgl2');
  const i = ext.getExtension('WEBGL_debug_renderer_info');
  return { renderer: ext.getParameter(i.UNMASKED_RENDERER_WEBGL), msPerFrame: times.map((t) => t.toFixed(1)).join(' ') };
}, { quads: Number(opt.quads ?? 200), size: opt.size ?? '800x600', frames: Number(opt.frames ?? 10), simple: !!opt.simple });
console.log(result);
await browser.close();

