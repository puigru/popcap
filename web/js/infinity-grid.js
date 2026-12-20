// The library as an endless grid of covers. The grid continues in every
// direction (the games repeat on a lattice that keeps copies of one cover far
// apart); the cover at the centre of the view is the selected one and zooms
// in, its neighbours make room, and the grid curves gently away towards the
// edges. Moves with keys, wheel or trackpad, drag (with a flick), or a click.
// With few games (a search) the grid is finite instead of repeating.
const clamp = (v, a, b) => Math.min(b, Math.max(a, v));
const mod = (a, n) => ((a % n) + n) % n;
const ZOOM = 1.6;

// the row shift k of the lattice cell (c, r) -> game (c + k r) mod n that keeps
// two copies of a cover furthest apart (ratio: column pitch / row pitch)
function bestShift(n, ratio) {
  let best = 1, bestD = -1;
  for (let k = 1; k < n; k++) {
    let minD = n * ratio;
    for (let b = 1; b <= n && minD > bestD; b++) {
      const a0 = mod(-k * b, n);
      minD = Math.min(minD, Math.hypot(a0 * ratio, b), Math.hypot((a0 - n) * ratio, b));
    }
    if (minD > bestD) { bestD = minD; best = k; }
  }
  return best;
}

export function createInfinityGrid(scene, { onFocus, onActivate }) {
  const plane = document.createElement('div');
  plane.className = 'ig-plane';
  scene.append(plane);
  let items = [];            // { data, img }
  let shown = [];            // item indices that match the search
  let wrap = true, k = 1, cols = 1, rows = 1;
  let W = 200, H = 300, SX = 228, SY = 330;
  let cx = 0, cy = 0, tx = 0, ty = 0; // camera (cell units) and its target
  let focusKey = null;
  const tiles = new Map();   // "c,r" -> element
  let raf = 0, last = 0, drag = null, snapTimer = 0;

  const n = () => shown.length;
  // the game shown in cell (c, r), or -1
  function at(c, r) {
    if (!n()) return -1;
    if (wrap) return mod(c + k * r, n());
    if (c < 0 || r < 0 || c >= cols || r >= rows) return -1;
    const i = r * cols + c;
    return i < n() ? i : -1;
  }
  // the nearest cell that shows a game
  function nearest(c, r) {
    c = Math.round(c); r = Math.round(r);
    if (wrap) return [c, r];
    r = clamp(r, 0, rows - 1);
    c = clamp(c, 0, Math.min(cols, n() - r * cols) - 1);
    return [c, r];
  }

  function tile(data) {
    const el = document.createElement('div');
    el.className = 'tile';
    let h = 0;
    for (const ch of data.title) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
    el.style.setProperty('--hue', String(h % 360));
    const label = () => { const s = document.createElement('span'); s.textContent = data.title; el.classList.add('nocover'); el.append(s); };
    if (data.cover) {
      const img = new Image();
      img.alt = '';
      img.draggable = false;
      img.decoding = 'async';
      img.onerror = () => { img.remove(); label(); };
      img.src = data.cover;
      el.append(img);
    } else label();
    return el;
  }

  function measure() {
    const r = scene.getBoundingClientRect();
    if (!r.width || !r.height) return;
    H = clamp(Math.min(r.height / 3.7, (r.width / 2.5) * 1.5), 110, 330);
    W = (H * 2) / 3;
    SX = W * 1.16;
    SY = H * 1.15;
    plane.style.setProperty('--w', W.toFixed(1) + 'px');
    plane.style.setProperty('--h', H.toFixed(1) + 'px');
    kick();
  }

  function layout() {
    wrap = n() >= 20;
    if (wrap) k = bestShift(n(), 1.16 / 1.12 * 2 / 3);
    else { cols = n() <= 3 ? Math.max(1, n()) : Math.ceil(Math.sqrt(n() * 1.7)); rows = Math.ceil(n() / cols); }
    for (const el of tiles.values()) el.remove();
    tiles.clear();
    focusKey = null;
  }

  function render() {
    const r = scene.getBoundingClientRect();
    const halfW = r.width / 2, halfH = r.height / 2;
    const c0 = Math.floor(cx - halfW / SX) - 2, c1 = Math.ceil(cx + halfW / SX) + 2;
    const r0 = Math.floor(cy - halfH / SY) - 2, r1 = Math.ceil(cy + halfH / SY) + 2;
    const seen = new Set();
    const [fc, fr] = nearest(cx, cy);
    for (let row = r0; row <= r1; row++) {
      for (let col = c0; col <= c1; col++) {
        const i = at(col, row);
        if (i < 0) continue;
        const key = col + ',' + row;
        seen.add(key);
        let el = tiles.get(key);
        if (!el) {
          el = tile(items[shown[i]].data);
          el.dataset.c = col; el.dataset.r = row;
          tiles.set(key, el);
          plane.append(el);
        }
        const dx = col - cx, dy = row - cy;
        const d = Math.hypot(dx, dy);
        // the lens: the centre cover zooms, its neighbours move out of the way
        const g = Math.exp(-(d * d) / 0.3);
        const s = 1 + (ZOOM - 1) * g;
        const m = d > 1e-4 ? ((ZOOM - 1) / 2) * (1 - Math.exp(-(d * d) / 0.45)) * 1.08 / d : 0;
        const x = dx * SX + dx * m * W, y = dy * SY + dy * m * H;
        // and the plane curves away towards the edges
        const z = -0.00022 * (x * x + y * y) + g * 40;
        el.style.transform = 'translate3d(' + x.toFixed(1) + 'px,' + y.toFixed(1) + 'px,' + z.toFixed(1) + 'px) rotateX(' + (-y * 0.007).toFixed(2) + 'deg) rotateY(' + (x * 0.007).toFixed(2) + 'deg) scale(' + s.toFixed(4) + ')';
        el.style.zIndex = String(1000 - Math.round(d * 20));
        el.style.setProperty('--dim', clamp(d * 0.21 - 0.04, 0, 0.7).toFixed(3));
        el.style.setProperty('--lift', g.toFixed(3));
        el.classList.toggle('focused', col === fc && row === fr);
      }
    }
    for (const [key, el] of tiles) if (!seen.has(key)) { el.remove(); tiles.delete(key); }
    const fk = fc + ',' + fr;
    if (fk !== focusKey && at(fc, fr) >= 0) {
      focusKey = fk;
      onFocus(items[shown[at(fc, fr)]].data);
    }
  }

  function tick(t) {
    const dt = Math.min(0.05, Math.max(0.001, (t - last) / 1000));
    last = t;
    if (!drag) {
      const e = 1 - Math.exp(-dt * 10);
      cx += (tx - cx) * e;
      cy += (ty - cy) * e;
    }
    const moving = drag || Math.abs(tx - cx) > 0.0005 || Math.abs(ty - cy) > 0.0005;
    if (!moving) { cx = tx; cy = ty; }
    render();
    raf = moving ? requestAnimationFrame(tick) : 0;
  }
  function kick() {
    if (manual) return;
    if (!raf) { last = performance.now(); raf = requestAnimationFrame(tick); }
  }
  // stepped time (the teaser's renderer): the animation advances only by step()
  let manual = false;
  function goTo(c, r, instant = false) {
    [tx, ty] = nearest(c, r);
    if (instant) { cx = tx; cy = ty; }
    kick();
  }
  const snap = () => goTo(tx, ty);

  scene.addEventListener('wheel', (e) => {
    if (!n()) return;
    e.preventDefault();
    const f = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 400 : 1;
    // a mouse wheel scrolls rows, a trackpad pans both ways
    tx += (e.deltaX * f) / SX;
    ty += (e.deltaY * f) / SY;
    if (!wrap) { tx = clamp(tx, -0.4, cols - 0.6); ty = clamp(ty, -0.4, rows - 0.6); }
    kick();
    clearTimeout(snapTimer);
    snapTimer = setTimeout(snap, 160);
  }, { passive: false });

  scene.addEventListener('pointerdown', (e) => {
    if (e.button !== 0 || !n()) return;
    drag = { x0: e.clientX, y0: e.clientY, cx0: cx, cy0: cy, moved: false, vx: 0, vy: 0, lx: e.clientX, ly: e.clientY, lt: e.timeStamp, id: e.pointerId };
  });
  scene.addEventListener('pointermove', (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const dx = e.clientX - drag.x0, dy = e.clientY - drag.y0;
    if (!drag.moved && Math.hypot(dx, dy) > 6) {
      drag.moved = true;
      scene.setPointerCapture(e.pointerId);
      scene.classList.add('dragging');
      kick();
    }
    if (!drag.moved) return;
    const dt = Math.max(1, e.timeStamp - drag.lt);
    drag.vx = 0.7 * drag.vx + 0.3 * ((e.clientX - drag.lx) / dt);
    drag.vy = 0.7 * drag.vy + 0.3 * ((e.clientY - drag.ly) / dt);
    drag.lx = e.clientX; drag.ly = e.clientY; drag.lt = e.timeStamp;
    cx = tx = drag.cx0 - dx / SX;
    cy = ty = drag.cy0 - dy / SY;
    if (!wrap) { cx = tx = clamp(cx, -0.5, cols - 0.5); cy = ty = clamp(cy, -0.5, rows - 0.5); }
  });
  const release = (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const d = drag;
    drag = null;
    scene.classList.remove('dragging');
    if (d.moved) {
      // a flick carries on in the direction it was thrown
      goTo(cx - (d.vx * 200) / SX, cy - (d.vy * 200) / SY);
      return;
    }
    if (e.type === 'pointercancel') return;
    const el = e.target.closest?.('.tile');
    if (!el) return;
    const c = Number(el.dataset.c), r = Number(el.dataset.r);
    const [fc, fr] = nearest(cx, cy);
    if (c === fc && r === fr && Math.abs(tx - c) < 0.01 && Math.abs(ty - r) < 0.01) onActivate(items[shown[at(c, r)]].data);
    else goTo(c, r);
  };
  scene.addEventListener('pointerup', release);
  scene.addEventListener('pointercancel', release);
  new ResizeObserver(measure).observe(scene);

  // the cell nearest the camera that shows game i
  function cellOf(i) {
    if (!wrap) return [i % cols, Math.floor(i / cols)];
    const r = Math.round(ty);
    let c = Math.round(tx) + mod(i - k * r - Math.round(tx), n());
    if (c - tx > n() / 2) c -= n();
    return [c, r];
  }

  return {
    setItems(list) {
      items = list.map((data) => ({ data }));
      // decode every cover once: tiles come and go while the grid moves
      for (const it of items) if (it.data.cover) { const im = new Image(); im.src = it.data.cover; it.img = im; }
      shown = items.map((_, i) => i);
      layout();
      measure();
    },
    // keep the selected game when it still matches, else the first match
    filter(pred) {
      const cur = this.focused;
      shown = [];
      items.forEach((it, i) => { if (pred(it.data)) shown.push(i); });
      layout();
      if (n()) {
        const j = shown.findIndex((i) => items[i].data === cur);
        tx = ty = 0;
        const [c, r] = cellOf(Math.max(0, j));
        goTo(c, r, true);
      }
      render();
      return n();
    },
    focusData(data, instant = false) {
      const j = shown.findIndex((i) => items[i].data === data);
      if (j < 0) return;
      const [c, r] = cellOf(j);
      goTo(c, r, instant);
    },
    move(dc, dr) { if (n()) goTo(Math.round(tx) + dc, Math.round(ty) + dr); },
    home() { if (n()) this.focusData(items[shown[0]].data); },
    end() { if (n()) this.focusData(items[shown[n() - 1]].data); },
    activate() { const f = this.focused; if (f) onActivate(f); },
    /** Drive the animation by hand: step(ms) advances it by exactly ms. */
    manualClock() { manual = true; if (raf) cancelAnimationFrame(raf); raf = 0; last = 0; },
    step(ms) { const t = last + ms; if (!last) last = t - ms; tick(t); if (raf) { cancelAnimationFrame(raf); raf = 0; } },
    get camera() { return { cx, cy, tx, ty }; },
    get focused() {
      if (!n()) return null;
      const [c, r] = nearest(tx, ty);
      const i = at(c, r);
      return i < 0 ? null : items[shown[i]].data;
    },
  };
}

