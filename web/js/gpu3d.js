// Direct3D on the GPU with WebGL2: the host side of crates/emu/src/gpu.rs.
// Every DirectDraw surface Direct3D touches gets an RGBA8 texture (top row
// first: Direct3D's y runs down the texture's rows), used as a render target
// and as a texture. The shader implements texture stage 0 of the fixed-function
// pipeline like the CPU rasterizer (crates/emu/src/d3d.rs); blending is WebGL's.
// The same context presents frames: CPU frames (BGRX in wasm memory) and
// frames rendered here, straight from their texture.

const F = { BLEND: 1, ALPHA_TEST: 2, LINEAR: 4, CLAMP_U: 8, CLAMP_V: 16, KEYED: 32, KILL: 64, FLAT: 128, TEXTURE: 256, TARGET_ALPHA: 512 };
// state word indexes (gpu::state)
const S = { TARGET_W: 0, TARGET_H: 1, FLAGS: 2, SRC_BLEND: 3, DST_BLEND: 4, ALPHA_FUNC: 5, ALPHA_REF: 6, COLOR_OP: 7, COLOR_ARG1: 8, COLOR_ARG2: 9, ALPHA_OP: 10, ALPHA_ARG1: 11, ALPHA_ARG2: 12, KEY_LO: 13, KEY_HI: 14, TEX_W: 15, TEX_H: 16, CLIP_X0: 17, CLIP_Y0: 18, CLIP_X1: 19, CLIP_Y1: 20, TFACTOR: 21, MIRROR: 22, WORDS: 23 };
const VERTEX_FLOATS = 10;

const DRAW_VS = (flat) => `#version 300 es
in vec4 aPos;
in vec2 aUv;
in vec4 aCol;
uniform vec2 uTarget;
out vec2 vUv;
${flat ? 'flat ' : ''}out vec4 vCol;
void main() {
  // Direct3D pixel centres are at integer coordinates, WebGL's at +0.5
  float w = 1.0 / aPos.w;
  vec2 ndc = (aPos.xy + 0.5) / uTarget * 2.0 - 1.0;
  gl_Position = vec4(ndc * w, 0.0, w);
  vUv = aUv;
  vCol = aCol;
}`;

const DRAW_FS = (flat) => `#version 300 es
precision highp float;
precision highp int;
in vec2 vUv;
${flat ? 'flat ' : ''}in vec4 vCol;
uniform highp sampler2D uTex;
uniform ivec2 uTexSize;
uniform int uFlags, uMirror;
uniform int uColorOp, uColorArg1, uColorArg2, uAlphaOp, uAlphaArg1, uAlphaArg2;
uniform int uAlphaFunc;
uniform float uAlphaRef;
uniform vec3 uKeyLo, uKeyHi;
uniform vec4 uTFactor;
out vec4 oColor;

int addr(int c, int n, bool clampMode, bool mirror) {
  if (c >= 0 && c < n) return c;
  if (clampMode) return clamp(c, 0, n - 1);
  if (mirror) { int p = c % (2 * n); if (p < 0) p += 2 * n; return p >= n ? 2 * n - 1 - p : p; }
  int p = c % n; if (p < 0) p += n; return p;
}
vec4 texel(int x, int y) {
  ivec2 c = ivec2(addr(x, uTexSize.x, (uFlags & ${F.CLAMP_U}) != 0, (uMirror & 1) != 0),
                  addr(y, uTexSize.y, (uFlags & ${F.CLAMP_V}) != 0, (uMirror & 2) != 0));
  vec4 t = texelFetch(uTex, c, 0);
  if ((uFlags & ${F.KEYED}) != 0) {
    vec3 k = floor(t.rgb * 255.0 + 0.5);
    if (all(greaterThanEqual(k, uKeyLo)) && all(lessThanEqual(k, uKeyHi))) return vec4(0.0);
  }
  return t;
}
vec4 sampleTex(vec2 uv) {
  // without a colour key the sampler (filter and addressing set per draw) does it
  if ((uFlags & ${F.KEYED}) == 0) return texture(uTex, uv);
  vec2 p = uv * vec2(uTexSize);
  if ((uFlags & ${F.LINEAR}) == 0) return texel(int(floor(p.x)), int(floor(p.y)));
  vec2 f = p - 0.5;
  vec2 f0 = floor(f);
  vec2 t = f - f0;
  ivec2 i = ivec2(f0);
  return mix(mix(texel(i.x, i.y), texel(i.x + 1, i.y), t.x), mix(texel(i.x, i.y + 1), texel(i.x + 1, i.y + 1), t.x), t.y);
}
vec4 arg(int sel, vec4 diffuse, vec4 cur, vec4 tex) {
  int s = sel & 15;
  vec4 v = s == 0 ? diffuse : s == 2 ? tex : s == 3 ? uTFactor : cur;
  if ((sel & 32) != 0) v = vec4(v.a);
  if ((sel & 16) != 0) v = 1.0 - v;
  return v;
}
vec4 op(int o, vec4 a, vec4 b, vec4 diffuse, vec4 tex, vec4 cur) {
  vec4 r;
  if (o == 2) r = a;
  else if (o == 3) r = b;
  else if (o == 5) r = a * b * 2.0;
  else if (o == 6) r = a * b * 4.0;
  else if (o == 7) r = a + b;
  else if (o == 8) r = a + b - 0.5;
  else if (o == 9) r = (a + b - 0.5) * 2.0;
  else if (o == 10) r = a - b;
  else if (o == 11) r = a + b - a * b;
  else if (o == 12) r = a * diffuse.a + b * (1.0 - diffuse.a);
  else if (o == 13) r = a * tex.a + b * (1.0 - tex.a);
  else if (o == 14) r = a * uTFactor.a + b * (1.0 - uTFactor.a);
  else if (o == 15) r = a + b * (1.0 - tex.a);
  else if (o == 16) r = a * cur.a + b * (1.0 - cur.a);
  else if (o == 18) r = a + a.a * b;
  else if (o == 20) r = a + (1.0 - a.a) * b;
  else if (o == 21) r = (1.0 - a) * b + a.a;
  else r = a * b;
  return clamp(r, 0.0, 1.0);
}
bool cmp(int f, float a, float b) {
  return f == 1 ? false : f == 2 ? a < b : f == 3 ? a == b : f == 4 ? a <= b : f == 5 ? a > b : f == 6 ? a != b : f == 7 ? a >= b : true;
}
void main() {
  vec4 diffuse = vCol;
  vec4 cur = diffuse;
  if (uColorOp > 1) {
    vec4 tex = (uFlags & ${F.TEXTURE}) != 0 ? sampleTex(vUv) : vec4(0.0, 0.0, 0.0, 1.0);
    if ((uFlags & ${F.KILL}) != 0 && tex.a == 0.0) discard;
    vec4 c = op(uColorOp, arg(uColorArg1, diffuse, cur, tex), arg(uColorArg2, diffuse, cur, tex), diffuse, tex, cur);
    float a = uAlphaOp <= 1 ? cur.a : op(uAlphaOp, arg(uAlphaArg1, diffuse, cur, tex), arg(uAlphaArg2, diffuse, cur, tex), diffuse, tex, cur).a;
    cur = vec4(c.rgb, a);
  }
  if ((uFlags & ${F.ALPHA_TEST}) != 0 && !cmp(uAlphaFunc, cur.a, uAlphaRef)) discard;
  oColor = cur;
}`;

// a full-screen triangle showing a region of a texture; uv (0, 0) = top left
const BLIT_VS = `#version 300 es
out vec2 uv;
void main() {
  vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
  uv = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
  gl_Position = vec4(p, 0.0, 1.0);
}`;
const BLIT_FS = `#version 300 es
precision highp float;
in vec2 uv;
uniform sampler2D uSrc;
uniform vec4 uRect;
uniform vec2 uSize;
uniform int uBgrx;
out vec4 color;
void main() {
  vec4 c = texture(uSrc, (uRect.xy + uv * uRect.zw) / uSize);
  color = vec4(uBgrx == 1 ? c.bgr : c.rgb, 1.0);
}`;

// Direct3D blend factors (D3DBLEND_*) as WebGL factors
const blendFactor = (gl, f) => [0, gl.ZERO, gl.ONE, gl.SRC_COLOR, gl.ONE_MINUS_SRC_COLOR, gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA,
  gl.DST_ALPHA, gl.ONE_MINUS_DST_ALPHA, gl.DST_COLOR, gl.ONE_MINUS_DST_COLOR, gl.SRC_ALPHA_SATURATE][f] ?? gl.ONE;

function program(gl, vs, fs) {
  const p = gl.createProgram();
  for (const [type, src] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
    const s = gl.createShader(type);
    gl.shaderSource(s, src);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s));
    gl.attachShader(p, s);
  }
  gl.bindAttribLocation(p, 0, 'aPos');
  gl.bindAttribLocation(p, 1, 'aUv');
  gl.bindAttribLocation(p, 2, 'aCol');
  gl.linkProgram(p);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p));
  const u = {};
  for (let i = 0, n = gl.getProgramParameter(p, gl.ACTIVE_UNIFORMS); i < n; i++) {
    const name = gl.getActiveUniform(p, i).name;
    u[name] = gl.getUniformLocation(p, name);
  }
  return { p, u };
}

// A WebGL2 that rasterizes in software (SwiftShader, llvmpipe, or a remote or
// emulated GPU; renderer names are not reliable) is slower than the runtime's
// own rasterizer and the games' 2D renderers. Unless "force", a short
// benchmark on a scratch canvas decides: a real GPU draws its million
// blended, textured pixels in a few milliseconds.
const BENCH_LIMIT_MS = 25;

function benchmark() {
  const scratch = typeof OffscreenCanvas === 'function' ? new OffscreenCanvas(256, 256) : Object.assign(document.createElement('canvas'), { width: 256, height: 256 });
  const g = createGpu3d(scratch, { force: true });
  const mem = new ArrayBuffer(1 << 20);
  const cb = g.callbacks(() => mem, null);
  const tex = cb.create(64, 64);
  new Uint8Array(mem, 65536, 64 * 64 * 4).forEach((_, i, a) => (a[i] = (i * 37) & 255));
  cb.upload(tex, 64, 64, 65536);
  const target = cb.create(256, 256);
  // modulate texture and diffuse, alpha blend, bilinear
  new Uint32Array(mem, 0, S.WORDS).set([256, 256, F.BLEND | F.LINEAR | F.TEXTURE, 5, 6, 8, 0, 4, 2, 0, 4, 2, 0, 0, 0, 64, 64, 0, 0, 256, 256, 0xFFFFFFFF, 0]);
  const v = new Float32Array(mem, 4096, 6 * VERTEX_FLOATS);
  [[0, 0], [1, 0], [0, 1], [1, 0], [1, 1], [0, 1]].forEach(([x, y], i) => v.set([x * 256 - 0.5, y * 256 - 0.5, 0, 1, x, y, 1, 1, 1, 0.75], i * VERTEX_FLOATS));
  const pass = (quads) => {
    for (let q = 0; q < quads; q++) cb.draw(target, tex, 0, 4096, 6);
    cb.read(target, 1, 1, 8192); // waits for the GPU
  };
  pass(1); // shader compilation and first use
  const t0 = performance.now();
  pass(16);
  const ms = performance.now() - t0;
  scratch.getContext('webgl2')?.getExtension('WEBGL_lose_context')?.loseContext();
  return ms;
}

export function createGpu3d(canvas, { force = false } = {}) {
  if (!force) {
    const ms = benchmark();
    if (ms > BENCH_LIMIT_MS) throw new Error('WebGL2 drew a million pixels in ' + ms.toFixed(0) + ' ms: rendering in software');
  }
  const gl = canvas.getContext('webgl2', { alpha: false, antialias: false, depth: false, stencil: false, preserveDrawingBuffer: false });
  if (!gl) throw new Error('WebGL2 is not available');
  const draw = [program(gl, DRAW_VS(false), DRAW_FS(false)), program(gl, DRAW_VS(true), DRAW_FS(true))];
  const blit = program(gl, BLIT_VS, BLIT_FS);
  const vao = gl.createVertexArray();
  const vbo = gl.createBuffer();
  gl.bindVertexArray(vao);
  gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
  const stride = VERTEX_FLOATS * 4;
  gl.enableVertexAttribArray(0);
  gl.vertexAttribPointer(0, 4, gl.FLOAT, false, stride, 0);
  gl.enableVertexAttribArray(1);
  gl.vertexAttribPointer(1, 2, gl.FLOAT, false, stride, 16);
  gl.enableVertexAttribArray(2);
  gl.vertexAttribPointer(2, 4, gl.FLOAT, false, stride, 24);
  const emptyVao = gl.createVertexArray();
  gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  gl.pixelStorei(gl.PACK_ALIGNMENT, 1);

  // samplers by filter and addressing: [linear][u mode][v mode], modes 0 wrap, 1 mirror, 2 clamp
  const wrapModes = [gl.REPEAT, gl.MIRRORED_REPEAT, gl.CLAMP_TO_EDGE];
  const samplers = [0, 1].map((linear) => wrapModes.map((wu) => wrapModes.map((wv) => {
    const smp = gl.createSampler();
    const f = linear ? gl.LINEAR : gl.NEAREST;
    gl.samplerParameteri(smp, gl.TEXTURE_MIN_FILTER, f);
    gl.samplerParameteri(smp, gl.TEXTURE_MAG_FILTER, f);
    gl.samplerParameteri(smp, gl.TEXTURE_WRAP_S, wu);
    gl.samplerParameteri(smp, gl.TEXTURE_WRAP_T, wv);
    return smp;
  })));
  const textures = new Map();
  let nextId = 1;
  let smooth = true;
  // CPU frames: BGRX uploaded as RGBA and swizzled by the blit shader
  const cpuTex = gl.createTexture();
  let cpuW = 0, cpuH = 0;
  const framebuffer = (t) => {
    if (!t.fb) {
      t.fb = gl.createFramebuffer();
      gl.bindFramebuffer(gl.FRAMEBUFFER, t.fb);
      gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, t.tex, 0);
    }
    gl.bindFramebuffer(gl.FRAMEBUFFER, t.fb);
    return t.fb;
  };
  // queued draws and clears, and the vertices of the queued draws
  let queue = [];
  let verts = new Float32Array(1 << 16);
  let used = 0;
  // bound to unit 0 for draws without a texture (never a render target)
  const blank = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, blank);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4));
  const rgb = (v) => [(v >>> 16) & 255, (v >>> 8) & 255, v & 255];
  const runDraw = ({ target, tex, s, first, n }) => {
    const t = textures.get(target);
    if (!t) return;
    framebuffer(t);
    gl.viewport(0, 0, t.w, t.h);
    gl.enable(gl.SCISSOR_TEST);
    gl.scissor(s[S.CLIP_X0], s[S.CLIP_Y0], Math.max(0, s[S.CLIP_X1] - s[S.CLIP_X0]), Math.max(0, s[S.CLIP_Y1] - s[S.CLIP_Y0]));
    const flags = s[S.FLAGS];
    if (flags & F.BLEND) {
      gl.enable(gl.BLEND);
      const [sb, db] = [s[S.SRC_BLEND], s[S.DST_BLEND]];
      // BOTHSRCALPHA / BOTHINVSRCALPHA set both factors from the source
      if (sb === 12) gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
      else if (sb === 13) gl.blendFunc(gl.ONE_MINUS_SRC_ALPHA, gl.SRC_ALPHA);
      else gl.blendFunc(blendFactor(gl, sb), blendFactor(gl, db));
    } else {
      gl.disable(gl.BLEND);
    }
    gl.colorMask(true, true, true, (flags & F.TARGET_ALPHA) !== 0);
    const prog = draw[flags & F.FLAT ? 1 : 0];
    gl.useProgram(prog.p);
    const u = prog.u;
    gl.uniform2f(u.uTarget, t.w, t.h);
    gl.uniform1i(u.uFlags, flags);
    gl.uniform1i(u.uMirror, s[S.MIRROR]);
    gl.uniform1i(u.uColorOp, s[S.COLOR_OP]);
    gl.uniform1i(u.uColorArg1, s[S.COLOR_ARG1]);
    gl.uniform1i(u.uColorArg2, s[S.COLOR_ARG2]);
    gl.uniform1i(u.uAlphaOp, s[S.ALPHA_OP]);
    gl.uniform1i(u.uAlphaArg1, s[S.ALPHA_ARG1]);
    gl.uniform1i(u.uAlphaArg2, s[S.ALPHA_ARG2]);
    gl.uniform1i(u.uAlphaFunc, s[S.ALPHA_FUNC]);
    gl.uniform1f(u.uAlphaRef, s[S.ALPHA_REF] / 255);
    gl.uniform3f(u.uKeyLo, ...rgb(s[S.KEY_LO]));
    gl.uniform3f(u.uKeyHi, ...rgb(s[S.KEY_HI]));
    const tf = s[S.TFACTOR];
    gl.uniform4f(u.uTFactor, ((tf >>> 16) & 255) / 255, ((tf >>> 8) & 255) / 255, (tf & 255) / 255, (tf >>> 24) / 255);
    gl.activeTexture(gl.TEXTURE0);
    gl.uniform1i(u.uTex, 0);
    const tt = tex ? textures.get(tex) : null;
    if (tt) {
      gl.bindTexture(gl.TEXTURE_2D, tt.tex);
      gl.uniform2i(u.uTexSize, tt.w, tt.h);
      const mode = (clampBit, mirrorBit) => (flags & clampBit ? 2 : s[S.MIRROR] & mirrorBit ? 1 : 0);
      gl.bindSampler(0, samplers[flags & F.LINEAR ? 1 : 0][mode(F.CLAMP_U, 1)][mode(F.CLAMP_V, 2)]);
    } else {
      gl.bindTexture(gl.TEXTURE_2D, blank);
    }
    gl.drawArrays(gl.TRIANGLES, first, n);
  };
  const runClear = ({ target, rects, argb, alpha }) => {
    const t = textures.get(target);
    if (!t) return;
    framebuffer(t);
    gl.enable(gl.SCISSOR_TEST);
    gl.colorMask(true, true, true, alpha);
    gl.clearColor(((argb >>> 16) & 255) / 255, ((argb >>> 8) & 255) / 255, (argb & 255) / 255, (argb >>> 24) / 255);
    for (let i = 0; i < rects.length / 4; i++) {
      const x0 = Math.max(0, rects[4 * i]), y0 = Math.max(0, rects[4 * i + 1]), x1 = Math.min(t.w, rects[4 * i + 2]), y1 = Math.min(t.h, rects[4 * i + 3]);
      if (x1 <= x0 || y1 <= y0) continue;
      gl.scissor(x0, y0, x1 - x0, y1 - y0);
      gl.clear(gl.COLOR_BUFFER_BIT);
    }
  };
  const flush = () => {
    if (!queue.length) return;
    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
    gl.bufferData(gl.ARRAY_BUFFER, verts.subarray(0, used), gl.STREAM_DRAW);
    for (const c of queue) (c.draw ? runDraw : runClear)(c);
    queue = [];
    used = 0;
  };
  const show = (tex, x, y, w, h, tw, th, bgrx) => {
    gl.bindSampler(0, null);
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    gl.disable(gl.BLEND);
    gl.disable(gl.SCISSOR_TEST);
    gl.colorMask(true, true, true, true);
    gl.viewport(0, 0, canvas.width, canvas.height);
    gl.useProgram(blit.p);
    gl.bindVertexArray(emptyVao);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, tex);
    const filter = smooth ? gl.LINEAR : gl.NEAREST;
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
    gl.uniform1i(blit.u.uSrc, 0);
    gl.uniform4f(blit.u.uRect, x, y, w, h);
    gl.uniform2f(blit.u.uSize, tw, th);
    gl.uniform1i(blit.u.uBgrx, bgrx ? 1 : 0);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  };

  return {
    kind: 'WebGL2 · Direct3D on the GPU',
    set smooth(v) { smooth = v; },
    // CPU frames (DirectDraw without Direct3D)
    present(buffer, ptr, w, h, pitch) {
      flush();
      gl.bindTexture(gl.TEXTURE_2D, cpuTex);
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, pitch >> 2);
      const data = new Uint8Array(buffer, ptr, pitch * (h - 1) + w * 4);
      if (w !== cpuW || h !== cpuH) {
        cpuW = w; cpuH = h;
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, w, h, 0, gl.RGBA, gl.UNSIGNED_BYTE, data);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      } else {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, data);
      }
      gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
      show(cpuTex, 0, 0, w, h, w, h, true);
    },
    // test hook: the canvas pixels as RGBA (top row first), read right after a present
    async readback() {
      const w = canvas.width, h = canvas.height, px = new Uint8Array(w * h * 4), out = new Uint8Array(w * h * 4);
      gl.bindFramebuffer(gl.FRAMEBUFFER, null);
      gl.readPixels(0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, px);
      for (let y = 0; y < h; y++) out.set(px.subarray((h - 1 - y) * w * 4, (h - y) * w * 4), y * w * 4);
      return { width: w, height: h, rgba: out };
    },
    // the runtime's callbacks.gpu; "memory" returns the current wasm memory
    // buffer, "onFrame(w, h)" is told about frames presented from a texture
    callbacks(memory, onFrame, { stats = false } = {}) {
      const calls = {

        create(w, h) {
          const tex = gl.createTexture();
          gl.bindTexture(gl.TEXTURE_2D, tex);
          gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA8, w, h);
          gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
          gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
          gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
          gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
          const id = nextId++;
          textures.set(id, { tex, fb: null, w, h });
          return id;
        },
        destroy(id) {
          flush();
          const t = textures.get(id);
          if (!t) return;
          gl.deleteTexture(t.tex);
          if (t.fb) gl.deleteFramebuffer(t.fb);
          textures.delete(id);
        },
        upload(id, w, h, ptr) {
          flush();
          const t = textures.get(id);
          gl.bindTexture(gl.TEXTURE_2D, t.tex);
          gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(memory(), ptr, w * h * 4));
        },
        read(id, w, h, ptr) {
          flush();
          framebuffer(textures.get(id));
          gl.readPixels(0, 0, w, h, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(memory(), ptr, w * h * 4));
        },
        // draws and clears are queued (state and vertices copied) and run in
        // order by flush(): one vertex upload per batch instead of one per draw
        draw(target, tex, statePtr, vertsPtr, n) {
          const mem = memory();
          const need = (used + n * VERTEX_FLOATS);
          if (need > verts.length) {
            const grown = new Float32Array(Math.max(need, verts.length * 2));
            grown.set(verts.subarray(0, used));
            verts = grown;
          }
          verts.set(new Float32Array(mem, vertsPtr, n * VERTEX_FLOATS), used);
          queue.push({ draw: true, target, tex, s: new Uint32Array(mem, statePtr, S.WORDS).slice(), first: used / VERTEX_FLOATS, n });
          used = need;
        },
        clear(target, rectsPtr, n, argb, alpha) {
          queue.push({ draw: false, target, rects: new Int32Array(memory(), rectsPtr, n * 4).slice(), argb, alpha });
        },
        present(id, x, y, w, h) {
          flush();
          const t = textures.get(id);
          show(t.tex, x, y, w, h, t.w, t.h, false);
          // back to texel fetches for Direct3D
          gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
          gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
          onFrame?.(w, h);
        },
      };
      if (!stats) return calls;
      // ?gpustats: milliseconds and counts per call, logged every 2 s
      const t = {};
      let last = performance.now();
      for (const [k, f] of Object.entries(calls)) {
        calls[k] = (...a) => {
          const t0 = performance.now();
          const r = f(...a);
          const e = (t[k] ??= [0, 0]);
          e[0] += performance.now() - t0;
          e[1]++;
          if (t0 - last > 2000) {
            console.log('gpu calls: ' + Object.entries(t).map(([n, [ms, c]]) => n + ' ' + c + 'x ' + ms.toFixed(0) + 'ms').join(', '));
            for (const k2 in t) delete t[k2];
            last = t0;
          }
          return r;
        };
      }
      return calls;
    },
  };
}

