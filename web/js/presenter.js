// Puts guest frames on screen with the GPU.
// The emulated DirectDraw primary surface is 32-bit BGRX in wasm memory.  Each
// present uploads it into a GPU texture (no CPU-side conversion) and draws a
// full-screen triangle that scales it to the canvas, with linear or nearest
// filtering.  WebGPU is preferred when the browser exposes a hardware adapter;
// with only a software (SwiftShader) adapter, WebGL2 is used instead, since it
// is usually still GPU-backed through ANGLE.  ?gfx=webgpu / ?gfx=webgl2 force one.

const WGSL = /* wgsl */ `
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
struct VOut { @builtin(position) pos: vec4f, @location(0) uv: vec2f };
@vertex fn vs(@builtin(vertex_index) i: u32) -> VOut {
  var p = array<vec2f, 3>(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
  var o: VOut;
  o.pos = vec4f(p[i], 0.0, 1.0);
  o.uv = vec2f((p[i].x + 1.0) * 0.5, (1.0 - p[i].y) * 0.5);
  return o;
}
@fragment fn fs(v: VOut) -> @location(0) vec4f {
  return vec4f(textureSample(tex, samp, v.uv).rgb, 1.0);
}`;

export async function createPresenter(canvas, { prefer, offscreen = false } = {}) {
  if (prefer !== 'webgl2' && navigator.gpu) {
    try {
      return await webgpu(canvas, prefer === 'webgpu', offscreen);
    } catch (e) {
      console.warn('WebGPU not used:', e.message ?? e);
    }
  }
  return webgl2(canvas);
}

// offscreen (tests): draw into a texture of the canvas size instead of the canvas
async function webgpu(canvas, force, offscreen) {
  const adapter = await navigator.gpu.requestAdapter({ powerPreference: 'high-performance' });
  if (!adapter) throw new Error('no WebGPU adapter');
  const software = adapter.info?.isFallbackAdapter || adapter.isFallbackAdapter || adapter.info?.architecture === 'swiftshader';
  if (software && !force) throw new Error('only a software WebGPU adapter is available');
  const device = await adapter.requestDevice();
  let errors = 0;
  device.addEventListener('uncapturederror', (e) => { if (errors++ < 5) console.warn('WebGPU error:', e.error.message); });
  const format = offscreen ? 'rgba8unorm' : navigator.gpu.getPreferredCanvasFormat();
  const targetUsage = GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC;
  let ctx;
  if (offscreen) {
    let t = null;
    ctx = { getCurrentTexture: () => (t && t.width === canvas.width && t.height === canvas.height ? t : (t = device.createTexture({ size: [canvas.width, canvas.height], format, usage: targetUsage }))) };
  } else {
    ctx = canvas.getContext('webgpu');
    ctx.configure({ device, format, alphaMode: 'opaque', usage: targetUsage });
  }
  const module = device.createShaderModule({ code: WGSL });
  const pipeline = device.createRenderPipeline({
    layout: 'auto',
    vertex: { module, entryPoint: 'vs' },
    fragment: { module, entryPoint: 'fs', targets: [{ format }] },
    primitive: { topology: 'triangle-list' },
  });
  const samplers = {
    linear: device.createSampler({ magFilter: 'linear', minFilter: 'linear' }),
    nearest: device.createSampler({ magFilter: 'nearest', minFilter: 'nearest' }),
  };
  let tex = null, w = 0, h = 0, groups = null, smooth = true;
  let lost = false;
  device.lost.then((info) => { lost = true; console.warn('WebGPU device lost', info.message); });

  return {
    kind: software ? 'WebGPU (software)' : 'WebGPU',
    set smooth(v) { smooth = v; },
    // test hook: the canvas pixels as RGBA, read back right after present()
    async readback() {
      const t = ctx.getCurrentTexture();
      const bpr = Math.ceil((t.width * 4) / 256) * 256;
      const buf = device.createBuffer({ size: bpr * t.height, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
      const enc = device.createCommandEncoder();
      enc.copyTextureToBuffer({ texture: t }, { buffer: buf, bytesPerRow: bpr }, [t.width, t.height]);
      device.queue.submit([enc.finish()]);
      await buf.mapAsync(GPUMapMode.READ);
      const src = new Uint8Array(buf.getMappedRange());
      const out = new Uint8Array(t.width * t.height * 4);
      for (let y = 0; y < t.height; y++) out.set(src.subarray(y * bpr, y * bpr + t.width * 4), y * t.width * 4);
      buf.unmap();
      if (format === 'bgra8unorm') for (let i = 0; i < out.length; i += 4) [out[i], out[i + 2]] = [out[i + 2], out[i]];
      return { width: t.width, height: t.height, rgba: out };
    },
    present(buffer, ptr, fw, fh, pitch) {
      if (lost) return;
      if (!tex || fw !== w || fh !== h) {
        tex?.destroy();
        w = fw; h = fh;
        tex = device.createTexture({ size: [w, h], format: 'bgra8unorm', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST });
        const view = tex.createView();
        groups = Object.fromEntries(Object.entries(samplers).map(([k, s]) => [k, device.createBindGroup({
          layout: pipeline.getBindGroupLayout(0),
          entries: [{ binding: 0, resource: view }, { binding: 1, resource: s }],
        })]));
      }
      device.queue.writeTexture({ texture: tex }, buffer, { offset: ptr, bytesPerRow: pitch, rowsPerImage: h }, [w, h]);
      const enc = device.createCommandEncoder();
      const pass = enc.beginRenderPass({ colorAttachments: [{ view: ctx.getCurrentTexture().createView(), loadOp: 'clear', storeOp: 'store', clearValue: [0, 0, 0, 1] }] });
      pass.setPipeline(pipeline);
      pass.setBindGroup(0, groups[smooth ? 'linear' : 'nearest']);
      pass.draw(3);
      pass.end();
      device.queue.submit([enc.finish()]);
    },
  };
}

function webgl2(canvas) {
  const gl = canvas.getContext('webgl2', { alpha: false, antialias: false, depth: false, preserveDrawingBuffer: false });
  if (!gl) throw new Error('neither WebGPU nor WebGL2 is available');
  const vs = `#version 300 es
  out vec2 uv;
  void main() {
    vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
    uv = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    gl_Position = vec4(p, 0.0, 1.0);
  }`;
  // bytes are B,G,R,X: uploaded as RGBA and swizzled here
  const fs = `#version 300 es
  precision mediump float;
  in vec2 uv; uniform sampler2D tex; out vec4 color;
  void main() { color = vec4(texture(tex, uv).bgr, 1.0); }`;
  const prog = gl.createProgram();
  for (const [type, src] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
    const s = gl.createShader(type);
    gl.shaderSource(s, src);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s));
    gl.attachShader(prog, s);
  }
  gl.linkProgram(prog);
  gl.useProgram(prog);
  gl.bindVertexArray(gl.createVertexArray());
  const tex = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  let w = 0, h = 0, smooth = true;
  return {
    kind: 'WebGL2',
    set smooth(v) { smooth = v; },
    // test hook: the canvas pixels as RGBA (top row first), read right after present()
    async readback() {
      const w = canvas.width, h = canvas.height, px = new Uint8Array(w * h * 4), out = new Uint8Array(w * h * 4);
      gl.readPixels(0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, px);
      for (let y = 0; y < h; y++) out.set(px.subarray((h - 1 - y) * w * 4, (h - y) * w * 4), y * w * 4);
      return { width: w, height: h, rgba: out };
    },
    present(buffer, ptr, fw, fh, pitch) {
      const filter = smooth ? gl.LINEAR : gl.NEAREST;
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, pitch >> 2);
      const data = new Uint8Array(buffer, ptr, pitch * (fh - 1) + fw * 4);
      if (fw !== w || fh !== h) {
        w = fw; h = fh;
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, w, h, 0, gl.RGBA, gl.UNSIGNED_BYTE, data);
      } else {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, data);
      }
      gl.viewport(0, 0, canvas.width, canvas.height);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
    },
  };
}
