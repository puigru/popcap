// PopCap Arcade: library (an endless grid of covers) and player.
import * as store from './js/store.js';
import { downloadInstaller, sha256Hex } from './js/download.js';
import { extractInstaller } from './js/extract.js';
import { createPresenter } from './js/presenter.js';
import { createGpu3d } from './js/gpu3d.js';
import { bootGame, jspiSupported, isJavaScriptCore, INPUT } from './js/runtime.js';
import { groupCatalog, groupKey, variantLabel } from './js/catalog.js';
import { createInfinityGrid } from './js/infinity-grid.js';
import { toggleMenu, closeMenu, menuOpen } from './js/menu.js';

const $ = (s) => document.querySelector(s);
const params = new URLSearchParams(location.search);
let catalog = [];
let cached = new Set();
let busy = false;

// ---------------------------------------------------------------- library ---

// per game: the chosen variant (installer name), remembered across visits
const prefs = JSON.parse(localStorage.getItem('arcade.variants') ?? '{}');
const savePrefs = () => localStorage.setItem('arcade.variants', JSON.stringify(prefs));
let games = [];
let flow = null;

function variantOf(game) {
  const want = prefs[game.key];
  return game.variants.find((v) => v.installer === want)
    ?? game.variants.find((v) => cached.has(v.installer))
    ?? game.variants[0];
}

function renderLibrary() {
  games = groupCatalog(catalog).map((g) => ({
    ...g,
    cover: 'covers/' + g.key + '.webp',
    search: (g.title + ' ' + g.variants.map((v) => v.installer + ' ' + v.game_dir).join(' ')).toLowerCase(),
  }));
  flow = createInfinityGrid($('#scene'), { onFocus: caption, onActivate: (g) => play(variantOf(g)) });
  flow.setItems(games);
  // the last game played, else the middle of the library (covers on both sides)
  const last = games.find((g) => g.key === localStorage.getItem('arcade.last')) ?? games[Math.floor(games.length / 2)];
  flow.focusData(last, true);
}

function caption(game) {
  if (!game) return;
  const v = variantOf(game);
  const isCached = cached.has(v.installer);
  $('#cap-title').textContent = game.title;
  const parts = [];
  if (game.variants.length > 1) parts.push(variantLabel(v.installer));
  parts.push(isCached ? 'Ready to play' : 'Downloads ' + store.mb(v.size) + ' from archive.org');
  $('#cap-meta').textContent = parts.join(' · ');
  $('#cap-play').lastElementChild.textContent = isCached ? 'Play' : 'Download & play';
  $('#cap-menu').hidden = game.variants.length < 2 && !isCached;
}

function gameMenu() {
  const game = flow.focused;
  if (!game) return;
  const v = variantOf(game);
  const entries = [];
  if (game.variants.length > 1) {
    for (const x of game.variants) {
      entries.push({
        label: variantLabel(x.installer),
        hint: cached.has(x.installer) ? 'cached' : store.mb(x.size),
        checked: x === v,
        onClick: () => { prefs[game.key] = x.installer; savePrefs(); caption(game); },
      });
    }
  }
  if (cached.has(v.installer)) {
    if (entries.length) entries.push({ sep: true });
    entries.push({
      label: 'Remove download',
      hint: store.mb(v.size),
      danger: true,
      onClick: async () => { await store.removeInstaller(v.installer); cached.delete(v.installer); caption(game); },
    });
  }
  toggleMenu($('#cap-menu'), entries);
}

async function libraryMenu() {
  const usage = await store.storageSummary();
  const note = document.createElement('span');
  note.append('The original installers from the ');
  const a = Object.assign(document.createElement('a'), { href: 'https://archive.org/details/PopCap-Games', target: '_blank', rel: 'noopener', textContent: 'archive.org PopCap collection' });
  note.append(a, ', downloaded once and kept in this browser.');
  toggleMenu($('#lib-menu'), [
    { label: 'Open installer…', hint: '.exe', onClick: () => $('#local-file').click() },
    { sep: true },
    { note: cached.size + ' installer' + (cached.size === 1 ? '' : 's') + ' downloaded' + (usage ? ' · ' + usage : '') },
    { note },
    { note: 'Cover art from Steam, SteamGridDB and the games themselves.' },
  ], { align: 'end' });
}

function applySearch() {
  const q = $('#search').value.trim().toLowerCase();
  const n = flow.filter((g) => !q || g.search.includes(q));
  $('#empty').hidden = n > 0;
  $('.caption').style.visibility = n ? '' : 'hidden';
}

// keys: arrows/Home/End/Page move, Enter plays, "/" or typing searches
function libraryKeys(e) {
  if ($('#library').hidden || menuOpen() || e.metaKey || e.ctrlKey || e.altKey) return;
  const inSearch = document.activeElement === $('#search');
  if (inSearch) {
    if (e.key === 'Escape') { $('#search').value = ''; applySearch(); $('#scene').focus(); e.preventDefault(); }
    else if (e.key === 'Enter' || e.key === 'ArrowDown') { $('#scene').focus(); if (e.key === 'Enter') flow.activate(); e.preventDefault(); }
    return;
  }
  const moves = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1], PageUp: [-4, 0], PageDown: [4, 0] };
  if (moves[e.key]) { flow.move(...moves[e.key]); e.preventDefault(); }
  else if (e.key === 'Home') { flow.home(); e.preventDefault(); }
  else if (e.key === 'End') { flow.end(); e.preventDefault(); }
  else if (e.key === 'Enter' && document.activeElement?.tagName !== 'BUTTON') { flow.activate(); e.preventDefault(); }
  else if (e.key === '/' || (e.key.length === 1 && /\S/.test(e.key) && document.activeElement?.tagName !== 'INPUT')) {
    $('#search').focus();
    if (e.key === '/') e.preventDefault();
  } else if (e.key === 'Escape' && $('#search').value) { $('#search').value = ''; applySearch(); }
}

// ------------------------------------------------------------ installers ---

async function getInstaller(entry, report) {
  const hit = await store.loadInstaller(entry.installer);
  if (hit && hit.sha256 === entry.sha256 && hit.bytes.length === entry.size) {
    report('Loading from this browser…');
    return hit.bytes;
  }
  report('Downloading from archive.org…', 0);
  const { bytes, sha256 } = await downloadInstaller(entry, (f) => report('Downloading · ' + Math.round(f * 100) + '% of ' + store.mb(entry.size), f));
  report('Saving for next time…', 1);
  await store.requestPersistence();
  await store.storeInstaller(entry.installer, bytes, sha256);
  cached.add(entry.installer);
  return bytes;
}

// the player opens at once, the cover blurred behind the progress
function showPlayer(entry) {
  closeMenu();
  const key = entry?.installer ? groupKey(entry) : null;
  if (key) localStorage.setItem('arcade.last', key);
  $('#library').hidden = true;
  $('#player').hidden = false;
  $('#player-title').textContent = entry?.game_dir ?? entry?.installer ?? '';
  $('#overlay-art').style.backgroundImage = key ? 'url("covers/' + key + '.webp")' : '';
  if (entry?.installer) history.replaceState(null, '', '#play=' + encodeURIComponent(entry.installer));
}

async function play(entry) {
  if (busy || !entry) return;
  busy = true;
  showPlayer(entry);
  try {
    if (!jspiSupported()) throw new Error('This browser lacks WebAssembly JSPI (Chrome 137 or newer is needed).');
    const bytes = await getInstaller(entry, overlay);
    await launch(bytes, entry, overlay);
  } catch (e) {
    console.error(e);
    failed(e);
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
    showPlayer(known ?? { installer: file.name });
    await launch(bytes, known ?? { installer: file.name }, overlay);
  } catch (e) {
    failed(e);
  }
}

function failed(e) {
  overlay('Could not start the game: ' + (e.message ?? e));
  $('#overlay-back').hidden = false;
}

// ---------------------------------------------------------------- player ---

function overlay(msg, frac) {
  $('#overlay').hidden = msg == null;
  $('#overlay-text').textContent = msg ?? '';
  const p = $('#overlay-progress');
  p.hidden = frac === undefined;
  if (frac !== undefined) p.firstElementChild.style.width = (frac * 100).toFixed(1) + '%';
}

function log(line) {
  const el = $('#log');
  el.textContent += line + '\n';
  if (el.textContent.length > 200000) el.textContent = el.textContent.slice(-150000);
  el.scrollTop = el.scrollHeight;
}

// player settings, remembered across visits
const settings = { smooth: true, muted: false, ...JSON.parse(localStorage.getItem('arcade.settings') ?? '{}') };
const saveSettings = () => localStorage.setItem('arcade.settings', JSON.stringify(settings));
let playerDetail = '';
let applySmooth = () => {};
let applyMute = () => {};

function setMuted(m) {
  settings.muted = m;
  saveSettings();
  $('#mute').setAttribute('aria-pressed', String(m));
  $('#mute').firstElementChild.firstElementChild.setAttribute('href', m ? '#i-muted' : '#i-sound');
  applyMute();
}

function playerMenu() {
  toggleMenu($('#player-menu'), [
    { label: 'Smooth scaling', checked: settings.smooth, onClick: () => { settings.smooth = !settings.smooth; saveSettings(); applySmooth(); } },
    { label: 'Show log', checked: !$('#log').hidden, onClick: () => ($('#log').hidden = !$('#log').hidden) },
    ...(playerDetail ? [{ sep: true }, { note: playerDetail }] : []),
  ], { align: 'end' });
}

async function launch(bytes, entry, report) {
  report('Unpacking the installer…');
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
  applySmooth = () => (presenter.smooth = settings.smooth);
  applySmooth();
  let frameW = 800, frameH = 600, presents = 0, shown = false, last = null;
  const fit = () => {
    // the stage's layout box (its rotation in immersive portrait does not count)
    const stage = $('#stage');
    const scale = Math.min(stage.clientWidth / frameW, stage.clientHeight / frameH);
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
  report('Starting…');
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
    ramMb: memoryCapped() ? 512 : 1024,
    tailCalls: params.has('tailcalls') ? params.get('tailcalls') !== '0' : null,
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
  // the runtime has its own copies of the game's files
  game.files = null;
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
    applyMute = () => (audio.muted = settings.muted);
    applyMute();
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
    $('#player-status').textContent = fps.toFixed(0) + ' fps · ' + presenter.kind;
    playerDetail = fn + ' functions recompiled, ' + t2 + ' optimized by LLVM';
  }, 1000);
  bindInput(canvas, runtime, () => [frameW, frameH]);
  bindKeyboard(runtime);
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
    const [w, h] = frameSize();
    if (stageRotated()) {
      // the stage is turned 90° clockwise: its x runs down the screen, its y leftwards
      const s = $('#stage').getBoundingClientRect();
      const u = e.clientY - s.top - canvas.offsetLeft, v = s.right - e.clientX - canvas.offsetTop;
      return [Math.floor((u / canvas.offsetWidth) * w), Math.floor((v / canvas.offsetHeight) * h)];
    }
    const r = canvas.getBoundingClientRect();
    return [Math.floor(((e.clientX - r.left) / r.width) * w), Math.floor(((e.clientY - r.top) / r.height) * h)];
  };
  canvas.addEventListener('contextmenu', (e) => e.preventDefault());
  canvas.addEventListener('pointermove', (e) => runtime.input(INPUT.MOVE, ...pos(e), 0));
  canvas.addEventListener('pointerdown', (e) => {
    // with the soft keyboard open the hidden text field keeps the focus (a
    // typing game is played with taps and keys at once)
    if (document.activeElement === $('#kbd')) e.preventDefault();
    else canvas.focus();
    canvas.setPointerCapture(e.pointerId);
    if (e.button === 0 || e.button === 2) runtime.input(INPUT.DOWN, ...pos(e), e.button === 2 ? 1 : 0);
  });
  canvas.addEventListener('pointerup', (e) => {
    if (e.button === 0 || e.button === 2) runtime.input(INPUT.UP, ...pos(e), e.button === 2 ? 1 : 0);
  });
  // a pointer the browser takes over (touch gesture, lost capture) releases its button
  canvas.addEventListener('pointercancel', (e) => runtime.input(INPUT.UP, ...pos(e), 0));
  // no tap may move the focus off the hidden text field either
  canvas.addEventListener('touchend', (e) => { if (document.activeElement === $('#kbd')) e.preventDefault(); }, { passive: false });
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

// Touch screens type through the system keyboard: the keyboard buttons focus a
// hidden text field and its input becomes key presses and characters for the
// game (Win32 games give no sign of wanting text, so the player opens it).
function bindKeyboard(runtime) {
  const kbd = $('#kbd');
  const buttons = [$('#keyboard'), $('#stage-keyboard')];
  const touch = matchMedia('(pointer: coarse)').matches || navigator.maxTouchPoints > 0;
  for (const b of buttons) b.hidden = !touch;
  const press = (vk, ch) => {
    if (vk) runtime.input(INPUT.KEYDOWN, vk, 0, 0);
    if (ch) runtime.input(INPUT.CHAR, ch, 0, 0);
    if (vk) runtime.input(INPUT.KEYUP, vk, 0, 0);
  };
  const typeChar = (c) => {
    const up = c.toUpperCase();
    const vk = /^[A-Z0-9 ]$/.test(up) ? up.charCodeAt(0) : 0;
    press(vk, c.codePointAt(0));
  };
  const KEYS = { Backspace: [8, 8], Enter: [13, 13], Escape: [27, 27], Tab: [9, 9], ArrowLeft: [37], ArrowUp: [38], ArrowRight: [39], ArrowDown: [40], Delete: [46] };
  kbd.addEventListener('keydown', (e) => {
    const k = KEYS[e.key];
    if (!k) return;
    e.preventDefault();
    press(k[0], k[1]);
  });
  kbd.addEventListener('beforeinput', (e) => {
    e.preventDefault();
    if (e.inputType === 'deleteContentBackward') press(8, 8);
    else if (e.inputType === 'insertLineBreak' || e.inputType === 'insertParagraph') press(13, 13);
    else if (e.data) for (const c of e.data) typeChar(c);
  });
  // whatever got through (autocorrect replacements) is dropped
  kbd.addEventListener('input', () => (kbd.value = ''));
  const show = (on) => {
    for (const b of buttons) b.setAttribute('aria-pressed', String(on));
  };
  kbd.addEventListener('focus', () => show(true));
  kbd.addEventListener('blur', () => show(false));
  for (const b of buttons) {
    // keep the field focused when the button is tapped (a blur would close the keyboard first)
    b.addEventListener('pointerdown', (e) => e.preventDefault());
    b.addEventListener('click', () => (document.activeElement === kbd ? kbd.blur() : kbd.focus()));
  }
}

// Fullscreen: the Fullscreen API (landscape where the browser can lock it),
// else (iPhone) the immersive player, turned sideways in a portrait viewport.
const stageRotated = () => $('#player').classList.contains('immersive') && matchMedia('(orientation: portrait)').matches;
function setImmersive(on) {
  $('#player').classList.toggle('immersive', on);
  if (!on) $('#kbd').blur();
}
async function enterFullscreen() {
  const stage = $('#stage');
  if (document.fullscreenEnabled && stage.requestFullscreen) {
    await stage.requestFullscreen({ navigationUI: 'hide' }).catch(() => {});
    screen.orientation?.lock?.('landscape').catch(() => {});
  } else {
    setImmersive(true);
  }
}
function exitFullscreen() {
  if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
  setImmersive(false);
}
// the visible viewport's height: the player stays above a soft keyboard
const trackViewport = () => {
  const vv = window.visualViewport;
  document.documentElement.style.setProperty('--vvh', (vv ? vv.height : innerHeight) + 'px');
};
window.visualViewport?.addEventListener('resize', trackViewport);
addEventListener('resize', trackViewport);
trackViewport();

// ------------------------------------------------------------------ boot ---

$('#search').oninput = applySearch;
$('#local-file').onchange = (e) => e.target.files[0] && playLocalFile(e.target.files[0]);
$('#lib-menu').onclick = libraryMenu;
$('#cap-menu').onclick = gameMenu;
$('#cap-play').onclick = () => flow.activate();
$('#player-menu').onclick = playerMenu;
$('#mute').onclick = () => setMuted(!settings.muted);
setMuted(settings.muted);
document.addEventListener('keydown', libraryKeys);
// the runtime cannot be torn down: back to the library is a reload
const toLibrary = () => { history.replaceState(null, '', location.pathname + location.search); location.reload(); };
$('#quit').onclick = toLibrary;
$('#overlay-back').onclick = toLibrary;
// The emulated desktop is the player's screen in device pixels (?screen=WxH
// overrides it), so a fullscreen game can render at the screen's full size.
function desktopSize() {
  const m = /^(\d+)x(\d+)$/.exec(params.get('screen') ?? '');
  if (m) return [Number(m[1]), Number(m[2])];
  const w = Math.round(screen.width * devicePixelRatio), h = Math.round(screen.height * devicePixelRatio);
  // a portrait screen still gets a landscape desktop (the games are landscape)
  let [dw, dh] = w >= h ? [w, h] : [h, w];
  // no wider than 16:10: games of the late PopCap framework (Zuma's Revenge,
  // Bejeweled 3) widen their picture up to 16:10 and stretch it over a wider
  // desktop; the player shows the frame at its own shape with bars instead
  if (dw * 10 > dh * 16) dw = Math.round((dh * 16) / 10);
  // at most 1080 lines there, same shape
  if (memoryCapped() && dh > MOBILE_DESKTOP_LINES) {
    dw = Math.round((dw * MOBILE_DESKTOP_LINES) / dh);
    dh = MOBILE_DESKTOP_LINES;
  }
  return [dw, dh];
}
const MOBILE_DESKTOP_LINES = 1080;
// iPhone and iPad: iOS ends a tab past 2 GB, so games are steered to their
// standard art (a smaller desktop, 512 MB of RAM as they see it)
const memoryCapped = () => isJavaScriptCore() && navigator.maxTouchPoints > 0;

$('#fullscreen').onclick = enterFullscreen;
$('#stage-exit').onclick = exitFullscreen;

catalog = (await (await fetch('catalog.json')).json()).installers;
cached = await store.cachedInstallers();
renderLibrary();

const auto = decodeURIComponent(location.hash.match(/^#play=(.+)$/)?.[1] ?? '');
const autoEntry = catalog.find((e) => e.installer === auto);
if (autoEntry) play(autoEntry);
else $('#scene').focus();
// for tests and the console
window.arcade = { play: (installer) => play(catalog.find((e) => e.installer === installer)), flow: () => flow, games: () => games };
