import puppeteer from 'puppeteer-core';
const headless = process.env.HEADFUL ? false : true;
const browser = await puppeteer.launch({
  executablePath: '/usr/bin/google-chrome', headless,
  args: ['--enable-unsafe-webgpu', '--ignore-gpu-blocklist', '--enable-features=Vulkan', '--no-first-run'],
});
const page = await browser.newPage();
await page.goto('http://localhost:8080/catalog.json');
const r = await page.evaluate(async () => {
  const out = { ua: navigator.userAgent, jspi: typeof WebAssembly.Suspending, gpu: !!navigator.gpu, coi: self.crossOriginIsolated };
  try { const a = await navigator.gpu.requestAdapter(); out.adapter = a ? JSON.stringify(a.info) : null; } catch (e) { out.adapterErr = String(e); }
  const c = document.createElement('canvas'); const gl = c.getContext('webgl2');
  out.webgl2 = gl ? gl.getParameter(gl.getExtension('WEBGL_debug_renderer_info')?.UNMASKED_RENDERER_WEBGL ?? gl.RENDERER) : null;
  return out;
});
console.log(r);
await browser.close();
