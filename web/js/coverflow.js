// Coverflow on a grid: covers stand in rows; the focused column faces the
// viewer and the columns beside it turn towards it like the pages of an open
// book, receding into the distance. Moves with keys, wheel, drag or a click.
const clamp = (v, a, b) => Math.min(b, Math.max(a, v));

export function createCoverflow(scene, { onFocus, onActivate }) {
  const grid = document.createElement('div');
  grid.className = 'cf-grid';
  scene.append(grid);
  let items = []; // { el, data }
  let shown = []; // item indices in grid order (column by column)
  let rows = 3, W = 240, H = 180;
  let focus = -1; // index into shown
  let pos = 0, target = 0, frow = 0, trow = 0;
  let raf = 0, last = 0, drag = null, snapTimer = 0;

  const lastCol = () => Math.max(0, Math.ceil(shown.length / rows) - 1);
  const colOf = (i) => Math.floor(i / rows);

  function tile(data) {
    const el = document.createElement('button');
    el.type = 'button';
    el.className = 'tile';
    el.tabIndex = -1;
    el.setAttribute('aria-label', data.title);
    if (data.cover) {
      const img = new Image();
      img.onerror = () => { img.remove(); el.classList.add('nocover'); el.append(label(data.title)); };
      img.src = data.cover;
      img.alt = '';
      img.decoding = 'async';
      img.draggable = false;
      el.append(img);
    } else {
      // no cover: the name on a colour of its own
      el.classList.add('nocover');
      el.append(label(data.title));
    }
    let h = 0;
    for (const ch of data.title) h = (h * 31 + ch.charCodeAt(0)) >>> 0;
    el.style.setProperty('--hue', String(h % 360));
    return el;
  }
  function label(text) {
    const s = document.createElement('span');
    s.textContent = text;
    return s;
  }

  // covers are 2:3; rows follow the height of the scene (1 to 3)
  function measure() {
    const r = scene.getBoundingClientRect();
    if (!r.width || !r.height) return;
    const before = rows;
    rows = r.height > 1050 ? 3 : r.height > 430 && shown.length > 4 ? 2 : 1;
    H = Math.min((r.height * 0.88) / (rows * 1.08), (r.width * 0.2) * 1.5, 420);
    W = (H * 2) / 3;
    if (rows !== before && focus >= 0) target = colOf(focus);
    grid.style.setProperty('--w', W.toFixed(1) + 'px');
    grid.style.setProperty('--h', H.toFixed(1) + 'px');
    relayout();
  }

  // rows changed or the filter changed: who sits on the floor (reflection)
  function relayout() {
    shown.forEach((idx, i) => items[idx].el.classList.toggle('floor', i % rows === rows - 1 || i === shown.length - 1));
    if (focus >= 0) { target = colOf(focus); trow = focus % rows; }
    kick();
  }

  function render() {
    const mid = (rows - 1) / 2;
    for (let i = 0; i < shown.length; i++) {
      const el = items[shown[i]].el;
      const col = colOf(i), row = i % rows;
      const d = col - pos, ad = Math.abs(d);
      const far = ad > 6.5;
      if (far !== el.classList.contains('far')) el.classList.toggle('far', far);
      if (far) continue;
      const s = clamp(d, -1, 1), as = Math.abs(s);
      const pop = (1 - as) * Math.max(0, 1 - Math.abs(row - frow));
      // the focused column faces the viewer; the others turn like pages
      const x = d * W * 0.42 + s * W * 0.78;
      const y = (row - mid) * H * 1.08;
      const z = -as * W * 0.7 + pop * W * 0.14;
      const ry = -s * 64;
      const rx = -(row - mid) * 4 * (1 - as * 0.5);
      el.style.transform = 'translate3d(' + x.toFixed(1) + 'px,' + y.toFixed(1) + 'px,' + z.toFixed(1) + 'px) rotateY(' + ry.toFixed(2) + 'deg) rotateX(' + rx.toFixed(2) + 'deg)';
      el.style.zIndex = String(1000 - Math.round(ad * 40) + Math.round(pop * 20));
      el.style.opacity = clamp(1 - (ad - 4.2) * 0.5, 0, 1).toFixed(3);
      el.style.setProperty('--dim', Math.min(0.66, as * 0.22 + ad * 0.06 + (1 - pop) * (1 - as) * 0.28).toFixed(3));
    }
  }

  function tick(t) {
    const dt = Math.min(0.05, Math.max(0.001, (t - last) / 1000));
    last = t;
    if (!drag) pos += (target - pos) * (1 - Math.exp(-dt * 9));
    frow += (trow - frow) * (1 - Math.exp(-dt * 12));
    const moving = drag || Math.abs(target - pos) > 0.0004 || Math.abs(trow - frow) > 0.0004;
    if (!moving) { pos = target; frow = trow; }
    render();
    raf = moving ? requestAnimationFrame(tick) : 0;
  }
  function kick() {
    if (!raf) { last = performance.now(); raf = requestAnimationFrame(tick); }
  }

  // follow: also slide the grid to the focused column
  function select(i, follow = true) {
    if (!shown.length) return;
    i = clamp(i, 0, shown.length - 1);
    if (focus >= 0 && focus < shown.length) items[shown[focus]].el.classList.remove('focused');
    const changed = i !== focus || !items[shown[i]].el.classList.contains('focused');
    focus = i;
    const el = items[shown[i]].el;
    el.classList.add('focused');
    if (follow) target = colOf(i);
    trow = i % rows;
    kick();
    if (changed) onFocus(items[shown[i]].data);
  }

  function move(dc, dr) {
    if (!shown.length) return;
    const col = colOf(focus), row = focus % rows;
    const c = clamp(col + dc, 0, lastCol());
    const r = clamp(row + dr, 0, rows - 1);
    select(Math.min(c * rows + r, shown.length - 1));
  }

  // a continuous position (wheel, drag): focus the nearest column, same row
  function scrollTo(p) {
    target = clamp(p, -0.35, lastCol() + 0.35);
    const c = clamp(Math.round(target), 0, lastCol());
    const i = Math.min(c * rows + (focus % rows), shown.length - 1);
    if (i !== focus) select(i, false);
    kick();
  }

  scene.addEventListener('wheel', (e) => {
    if (!shown.length) return;
    e.preventDefault();
    const d = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : e.deltaY;
    const px = e.deltaMode === 1 ? d * 40 : e.deltaMode === 2 ? d * 400 : d;
    scrollTo(target + px / (W * 0.9));
    clearTimeout(snapTimer);
    snapTimer = setTimeout(() => { target = clamp(Math.round(target), 0, lastCol()); kick(); }, 140);
  }, { passive: false });

  scene.addEventListener('pointerdown', (e) => {
    if (e.button !== 0 || !shown.length) return;
    drag = { x0: e.clientX, y0: e.clientY, pos0: pos, moved: false, v: 0, lx: e.clientX, lt: e.timeStamp, id: e.pointerId };
    kick();
  });
  scene.addEventListener('pointermove', (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const dx = e.clientX - drag.x0;
    if (!drag.moved && Math.hypot(dx, e.clientY - drag.y0) > 7) {
      drag.moved = true;
      scene.setPointerCapture(e.pointerId);
      scene.classList.add('dragging');
    }
    if (!drag.moved) return;
    const dt = Math.max(1, e.timeStamp - drag.lt);
    drag.v = 0.7 * drag.v + 0.3 * ((e.clientX - drag.lx) / dt);
    drag.lx = e.clientX; drag.lt = e.timeStamp;
    pos = clamp(drag.pos0 - dx / (W * 0.72), -0.45, lastCol() + 0.45);
    scrollTo(pos);
  });
  const release = (e) => {
    if (!drag || e.pointerId !== drag.id) return;
    const d = drag;
    drag = null;
    scene.classList.remove('dragging');
    if (d.moved) {
      // a flick carries on in the direction it was thrown
      const fling = (-d.v * 220) / (W * 0.72);
      target = clamp(Math.round(pos + fling), 0, lastCol());
      scrollTo(target);
      return;
    }
    if (e.type === 'pointercancel') return;
    const el = e.target.closest?.('.tile');
    const i = el ? shown.findIndex((idx) => items[idx].el === el) : -1;
    if (i < 0) return;
    if (i === focus) onActivate(items[shown[i]].data);
    else select(i);
  };
  scene.addEventListener('pointerup', release);
  scene.addEventListener('pointercancel', release);
  new ResizeObserver(measure).observe(scene);

  return {
    setItems(list) {
      grid.textContent = '';
      items = list.map((data) => ({ data, el: tile(data) }));
      for (const it of items) grid.append(it.el);
      shown = items.map((_, i) => i);
      focus = -1;
      measure();
    },
    // keep the focused game when it still matches, else the first match
    filter(pred) {
      const cur = focus >= 0 ? shown[focus] : -1;
      shown = [];
      items.forEach((it, i) => {
        const ok = pred(it.data);
        it.el.hidden = !ok;
        if (ok) shown.push(i);
      });
      if (focus >= 0 && cur >= 0) items[cur].el.classList.remove('focused');
      focus = -1;
      measure();
      if (shown.length) select(Math.max(0, shown.indexOf(cur)));
      return shown.length;
    },
    focusData(data, instant = false) {
      const i = shown.findIndex((idx) => items[idx].data === data);
      if (i < 0) return;
      select(i);
      if (instant) { pos = target; frow = trow; render(); }
    },
    move,
    page: (n) => move(n, 0),
    home: () => select(0),
    end: () => select(shown.length - 1),
    activate: () => focus >= 0 && onActivate(items[shown[focus]].data),
    get focused() { return focus >= 0 ? items[shown[focus]].data : null; },
  };
}

