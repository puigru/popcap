// PopCap Arcade: library UI and player.
import * as store from './js/store.js';
import { downloadInstaller, sha256Hex } from './js/download.js';
import { extractInstaller } from './js/extract.js';
import { createPresenter } from './js/presenter.js';
import { createGpu3d } from './js/gpu3d.js';
import { bootGame, jspiSupported, INPUT } from './js/runtime.js';

const $ = (s) => document.querySelector(s);
const params = new URLSearchParams(location.search);
let catalog = [];
let cached = new Set();
let busy = false;

// ---------------------------------------------------------------- catalog ---

const LANGS = { de: 'Deutsch', en: 'English', es: 'Español', fr: 'Français', it: 'Italiano' };

function variantLabel(installer) {
  const tail = installer.replace(/\.exe$/i, '').replace(/^.*?Setup/i, '').replace(/^[^_-]*?(?=_\d)/, '');
  let m;
  if (!tail) return 'Standard';
  if ((m = tail.match(/^-(\w\w)$/)) && LANGS[m[1]]) return LANGS[m[1]];
  if ((m = tail.match(/^_(\d{4})(\d\d)(\d\d)(?:_(.*))?$/))) return m[1] + '-' + m[2] + '-' + m[3] + (m[4] ? ' ' + m[4].replace(/_/g, ' ') : '');
  if ((m = tail.match(/^_(\d+)_(\d+)$/))) return 'Build ' + m[1] + '.' + m[2];
  return tail.replace(/^[_-]/, '').replace(/_/g, ' ');
}

function groupCatalog(entries) {
  const groups = new Map();
  for (const e of entries) {
    const base = e.installer.replace(/(Setup.*|_\d.*)\.exe$/i, '');
    if (!groups.has(base)) groups.set(base, []);
    groups.get(base).push(e);
  }
  const out = [];
  for (const variants of groups.values()) {
    const rank = (e) => (/Setup\.exe$/i.test(e.installer) ? 0 : /-en\.exe$/i.test(e.installer) ? 1 : 2);
    variants.sort((a, b) => rank(a) - rank(b) || variantLabel(a.installer).localeCompare(variantLabel(b.installer)));
    out.push({ title: variants[0].game_dir, variants });
  }
  return out.sort((a, b) => a.title.localeCompare(b.title));
}

async function renderLibrary() {
  const grid = $('#games');
  grid.textContent = '';
  const tpl = $('#card');
  for (const game of groupCatalog(catalog)) {
    const card = tpl.content.firstElementChild.cloneNode(true);
    card.dataset.search = (game.title + ' ' + game.variants.map((v) => v.installer + ' ' + v.game_dir).join(' ')).toLowerCase();
    card.querySelector('.name').textContent = game.title;
    const sel = card.querySelector('.lang');
    for (const v of game.variants) {
      const o = document.createElement('option');
      o.value = v.installer;
      o.textContent = variantLabel(v.installer) + (cached.has(v.installer) ? ' ✓' : '');
      sel.append(o);
    }
    const firstCached = game.variants.find((v) => cached.has(v.installer));
    if (firstCached) sel.value = firstCached.installer;
    if (game.variants.length === 1) sel.disabled = true;
    const entry = () => catalog.find((e) => e.installer === sel.value);
    const refresh = () => {
      const e = entry();
      const isCached = cached.has(e.installer);
      card.classList.toggle('cached', isCached);
      card.querySelector('.size').textContent = store.mb(e.size);
      card.querySelector('.state').textContent = isCached ? 'Installer cached in this browser' : 'Downloads from archive.org';
      card.querySelector('.play').textContent = isCached ? 'Play' : 'Download & play';
    };
    sel.onchange = refresh;
    refresh();
    card.querySelector('.play').onclick = () => play(entry(), card);
    card.querySelector('.remove').onclick = async () => {
      await store.removeInstaller(entry().installer);
      cached.delete(entry().installer);
      [...sel.options].forEach((o) => (o.textContent = o.textContent.replace(/ ✓$/, '') + (cached.has(o.value) ? ' ✓' : '')));
      refresh();
      updateStorage();
    };
    grid.append(card);
  }
  applySearch();
}

function applySearch() {
  const q = $('#search').value.trim().toLowerCase();
  for (const c of $('#games').children) c.hidden = q && !c.dataset.search.includes(q);
}

async function updateStorage() {
  $('#storage').textContent = cached.size ? cached.size + ' installer(s) cached · ' + (await store.storageSummary()) : '';
}

// ------------------------------------------------------------ installers ---

async function getInstaller(entry, report) {
  const hit = await store.loadInstaller(entry.installer);
  if (hit && hit.sha256 === entry.sha256 && hit.bytes.length === entry.size) {
    report('Loaded installer from browser cache');
    return hit.bytes;
  }
  report('Downloading ' + entry.installer + ' from archive.org…', 0);
  const t0 = performance.now();
  const { bytes, sha256 } = await downloadInstaller(entry, (f) => report('Downloading ' + entry.installer + ' · ' + Math.round(f * 100) + '% of ' + store.mb(entry.size), f));
  const secs = (performance.now() - t0) / 1000;
  report('Downloaded ' + store.mb(entry.size) + ' in ' + secs.toFixed(1) + ' s, sha256 verified; caching…', 1);
  await store.requestPersistence();
  await store.storeInstaller(entry.installer, bytes, sha256);
  cached.add(entry.installer);
  return bytes;
}

async function play(entry, card) {
  if (busy) return;
  busy = true;
  const state = card?.querySelector('.state');
  const bar = card?.querySelector('.progress');
  const report = (msg, frac) => {
    if (state) state.textContent = msg;
    if (bar) { bar.hidden = frac === undefined; if (frac !== undefined) bar.value = frac; }
    overlay(msg, frac);
  };
  try {
    if (!jspiSupported()) throw new Error('This browser lacks WebAssembly JSPI (Chrome 137 or newer is needed).');
    const bytes = await getInstaller(entry, report);
    await launch(bytes, entry, report);
  } catch (e) {
    console.error(e);
    report('Failed: ' + (e.message ?? e));
    busy = false;
  }
}

async function playLocalFile(file) {
  if (busy) return;
  busy = true;
  try {
    const bytes = new Uint8Array(await file.arrayBuffer());
    const sha = await sha256Hex(bytes);
    const known = catalog.find((e) => e.sha256 === sha);
    if (known) { await store.storeInstaller(known.installer, bytes, sha); cached.add(known.installer); }
    await launch(bytes, known ?? { installer: file.name }, (m, f) => overlay(m, f));
  } catch (e) {
    overlay('Failed: ' + (e.message ?? e));
    busy = false;
  }
}

// ---------------------------------------------------------------- player ---

function overlay(msg, frac) {
  $('#overlay').hidden = msg == null;
  $('#overlay-text').textContent = msg ?? '';
  const p = $('#overlay-progress');
  p.hidden = frac === undefined;
  if (frac !== undefined) p.value = frac;
}

function log(line) {
  const el = $('#log');
  el.textContent += line + '\n';
  if (el.textContent.length > 200000) el.textContent = el.textContent.slice(-150000);
  el.scrollTop = el.scrollHeight;
}

async function launch(bytes, entry, report) {
  $('#library').hidden = true;
  $('#player').hidden = false;
  $('#player-title').textContent = entry.game_dir ?? entry.installer;
  if (entry.installer) history.replaceState(null, '', '#play=' + encodeURIComponent(entry.installer));

  report('Extracting installer (CAB + LZX + stage-2 decoder in WebAssembly)…');
  const game = await extractInstaller(bytes);
  log('extracted ' + game.files.length + ' files to "' + game.gameDir + '" in ' + game.ms.toFixed(0) + ' ms; ' + game.gameExe + ' sha256 ' + game.sha256);
  if (entry.exe_sha256 && entry.exe_sha256 !== game.sha256) throw new Error('extracted game exe does not match the catalog checksum');

  const canvas = $('#screen');
  // Direct3D on the GPU (WebGL2), which then also presents. ?d3d=cpu keeps it
  // on the CPU; ?d3d=gpu uses even a software WebGL2 renderer.
  let gpu3d = null;
  if (params.get('d3d') !== 'cpu') {
    try {
      gpu3d = createGpu3d(canvas, { force: params.get('d3d') === 'gpu' });
    } catch (e) {
      log('Direct3D on the GPU unavailable: ' + (e.message ?? e));
    }
  }
  const presenter = gpu3d ?? await createPresenter(canvas, { prefer: params.get('gfx') });
  presenter.smooth = $('#smooth').checked;
  $('#smooth').onchange = () => (presenter.smooth = $('#smooth').checked);
  let frameW = 800, frameH = 600, presents = 0, shown = false, last = null;
  const fit = () => {
    const stage = $('#stage').getBoundingClientRect();
    const scale = Math.min(stage.width / frameW, stage.height / frameH);
    const cw = Math.floor(frameW * scale), ch = Math.floor(frameH * scale);
    canvas.style.width = cw + 'px';
    canvas.style.height = ch + 'px';
    canvas.width = Math.round(cw * devicePixelRatio);
    canvas.height = Math.round(ch * devicePixelRatio);
  };
  new ResizeObserver(fit).observe($('#stage'));
  fit();

  const saves = await store.loadSaves(game.gameDir);
  if (saves.length) log('restored ' + saves.length + ' saved file(s)');
  report('Starting ' + game.gameExe + '…');
  let running = true;
  const t0 = performance.now();
  const framePresented = (w, h) => {
    if (w !== frameW || h !== frameH) { frameW = w; frameH = h; fit(); }
    presents++;
    if (!shown) { shown = true; overlay(null); canvas.focus(); }
  };
  const runtime = await bootGame({
    gameDir: game.gameDir,
    gameExe: game.gameExe,
    files: game.files,
    saves,
    trace: params.get('trace') ?? '',
    tier2: params.get('tier2') !== '0',
    sound: params.get('audio') !== '0',
    gpu: gpu3d,
    gpuStats: params.has('gpustats'),
    screenSize: desktopSize(),
    onGpuFrame: framePresented,
    onLog: (s) => {
      const line = ((performance.now() - t0) / 1000).toFixed(2).padStart(7) + ' ' + s;
      log(line);
      if (params.has('console')) console.log(line);
    },
    onPresent: (buffer, ptr, w, h, pitch) => {
      last = { buffer, ptr, w, h, pitch };
      presenter.present(buffer, ptr, w, h, pitch);
      framePresented(w, h);
    },
    onPersist: (path, data) => {
      if (/^image-/.test(path)) return;
      store.putSave(game.gameDir, path, data).catch((e) => log('save failed: ' + e));
    },
    onExit: (why) => {
      running = false;
      log('process exited: ' + why);
      overlay('The game has exited. ' + why.split('\n')[0]);
    },
  });
  window.popcap = {
    runtime, presenter, game,
    get frameW() { return frameW; }, get frameH() { return frameH; }, get presents() { return presents; },
    // debug: a few BGRX pixels of the last presented frame
    sample() {
      if (!last) return null;
      const m = new Uint8Array(last.buffer.byteLength ? last.buffer : new ArrayBuffer(0));
      const px = (x, y) => Array.from(m.subarray(last.ptr + y * last.pitch + x * 4, last.ptr + y * last.pitch + x * 4 + 4)).join(',');
      return { ptr: last.ptr, w: last.w, h: last.h, pitch: last.pitch, detached: last.buffer.byteLength === 0, at: [px(10, 10), px(400, 300), px(700, 500)] };
    },
  };
  // browsers start audio only after a user gesture
  const audio = runtime.audio;
  if (audio) {
    const wake = () => audio.state !== 'running' && audio.resume();
    wake();
    canvas.addEventListener('pointerdown', wake);
    canvas.addEventListener('keydown', wake);
    $('#mute').onchange = () => (audio.muted = $('#mute').checked);
  }

  // display-rate pacing: each animation frame releases threads waiting on vsync
  const followCursor = cursorFollower(canvas, runtime, () => frameW);
  const tick = () => { if (running) { runtime.frame(); followCursor(); requestAnimationFrame(tick); } };
  requestAnimationFrame(tick);
  let lastPresents = 0, lastT = performance.now();
  setInterval(() => {
    const now = performance.now();
    const fps = ((presents - lastPresents) * 1000) / (now - lastT);
    lastPresents = presents; lastT = now;
    const st = runtime.stats();
    const fn = /functions compiled: (\d+)/.exec(st)?.[1] ?? '?';
    const t2 = /(\d+) installed/.exec(st)?.[1] ?? '0';
    $('#player-status').textContent = fps.toFixed(0) + ' fps · ' + presenter.kind + ' · ' + fn + ' functions recompiled · ' + t2 + ' optimized by LLVM';
  }, 1000);
  bindInput(canvas, runtime, () => [frameW, frameH]);
}

// The page's pointer follows the game's cursor: hidden while the game draws
// its own (SetCursor(NULL), ShowCursor(FALSE)), the matching CSS cursor for
// system cursors, and an image for cursors the game created. Created cursors
// are scaled with the canvas so they match the game's pixels.
function cursorFollower(canvas, runtime, frameWidth) {
  let gen = -1, scale = 0, look = null;
  const images = new Map();
  // CSS pixels per game pixel, in half steps (cursor images are cached per scale)
  const cssScale = () => Math.max(1, Math.round((canvas.getBoundingClientRect().width / Math.max(1, frameWidth())) * 2) / 2);
  const css = (c) => {
    if (c.css) return c.css;
    const s = scale;
    const key = c.id + '@' + s;
    if (!images.has(key)) {
      const src = document.createElement('canvas');
      src.width = c.w; src.height = c.h;
      src.getContext('2d').putImageData(new ImageData(new Uint8ClampedArray(c.rgba), c.w, c.h), 0, 0);
      const dst = document.createElement('canvas');
      dst.width = Math.round(c.w * s); dst.height = Math.round(c.h * s);
      const g = dst.getContext('2d');
      g.imageSmoothingEnabled = false;
      g.drawImage(src, 0, 0, dst.width, dst.height);
      images.set(key, 'url(' + dst.toDataURL() + ') ' + Math.round(c.hx * s) + ' ' + Math.round(c.hy * s) + ', default');
    }
    return images.get(key);
  };
  return () => {
    const g = runtime.cursorGen();
    const s = cssScale();
    if (g === gen && s === scale) return;
    gen = g; scale = s;
    look = runtime.cursor();
    canvas.style.cursor = css(look);
  };
}

function bindInput(canvas, runtime, frameSize) {
  const pos = (e) => {
    const r = canvas.getBoundingClientRect();
    const [w, h] = frameSize();
    return [Math.floor(((e.clientX - r.left) / r.width) * w), Math.floor(((e.clientY - r.top) / r.height) * h)];
  };
  canvas.addEventListener('contextmenu', (e) => e.preventDefault());
  canvas.addEventListener('pointermove', (e) => runtime.input(INPUT.MOVE, ...pos(e), 0));
  canvas.addEventListener('pointerdown', (e) => {
    canvas.focus();
    canvas.setPointerCapture(e.pointerId);
    if (e.button === 0 || e.button === 2) runtime.input(INPUT.DOWN, ...pos(e), e.button === 2 ? 1 : 0);
  });
  canvas.addEventListener('pointerup', (e) => {
    if (e.button === 0 || e.button === 2) runtime.input(INPUT.UP, ...pos(e), e.button === 2 ? 1 : 0);
  });
  // a pointer the browser takes over (touch gesture, lost capture) releases its button
  canvas.addEventListener('pointercancel', (e) => runtime.input(INPUT.UP, ...pos(e), 0));
  canvas.addEventListener('wheel', (e) => {
    e.preventDefault();
    runtime.input(INPUT.WHEEL, ...pos(e), e.deltaY < 0 ? 120 : -120);
  }, { passive: false });
  const CHAR_KEYS = { Enter: 13, Backspace: 8, Escape: 27, Tab: 9 };
  canvas.addEventListener('keydown', (e) => {
    if (e.key === 'F11' || e.key === 'F12' || (e.ctrlKey && e.key.length === 1 && 'rRvVcC'.includes(e.key))) return;
    e.preventDefault();
    runtime.input(INPUT.KEYDOWN, e.keyCode, 0, 0);
    if (e.key.length === 1 && !e.ctrlKey && !e.metaKey) runtime.input(INPUT.CHAR, e.key.codePointAt(0), 0, 0);
    else if (CHAR_KEYS[e.key]) runtime.input(INPUT.CHAR, CHAR_KEYS[e.key], 0, 0);
  });
  canvas.addEventListener('keyup', (e) => { e.preventDefault(); runtime.input(INPUT.KEYUP, e.keyCode, 0, 0); });
}

// ------------------------------------------------------------------ boot ---

$('#search').oninput = applySearch;
$('#local-file').onchange = (e) => e.target.files[0] && playLocalFile(e.target.files[0]);
$('#quit').onclick = () => { history.replaceState(null, '', location.pathname + location.search); location.reload(); };
// The emulated desktop is the player's screen in device pixels (?screen=WxH
// overrides it), so a fullscreen game can render at the screen's full size.
function desktopSize() {
  const m = /^(\d+)x(\d+)$/.exec(params.get('screen') ?? '');
  if (m) return [Number(m[1]), Number(m[2])];
  const w = Math.round(screen.width * devicePixelRatio), h = Math.round(screen.height * devicePixelRatio);
  // a portrait screen still gets a landscape desktop (the games are landscape)
  return w >= h ? [w, h] : [h, w];
}

$('#fullscreen').onclick = () => $('#stage').requestFullscreen?.();
$('#toggle-log').onclick = () => ($('#log').hidden = !$('#log').hidden);

catalog = (await (await fetch('catalog.json')).json()).installers;
cached = await store.cachedInstallers();
await renderLibrary();
updateStorage();

const auto = decodeURIComponent(location.hash.match(/^#play=(.+)$/)?.[1] ?? '');
const autoEntry = catalog.find((e) => e.installer === auto);
if (autoEntry) play(autoEntry, null);
