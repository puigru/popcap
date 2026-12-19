// Small popover menus anchored to a button: options stay out of the way
// until asked for. Entries: { label, hint, checked, onClick, keep } or
// { note } (text or a node) or { sep: true }.
let open = null;

export function closeMenu() {
  if (!open) return;
  open.el.remove();
  open.anchor.setAttribute('aria-expanded', 'false');
  document.removeEventListener('pointerdown', open.outside, true);
  document.removeEventListener('keydown', open.keys, true);
  const anchor = open.anchor;
  open = null;
  return anchor;
}

export const menuOpen = () => open !== null;

export function toggleMenu(anchor, entries, { align = 'center' } = {}) {
  if (open?.anchor === anchor) { closeMenu(); return; }
  closeMenu();
  const el = document.createElement('div');
  el.className = 'menu';
  el.setAttribute('role', 'menu');
  for (const e of entries) {
    if (e.sep) { el.append(Object.assign(document.createElement('hr'), {})); continue; }
    if (e.note !== undefined) {
      const p = document.createElement('div');
      p.className = 'menu-note';
      p.append(e.note);
      el.append(p);
      continue;
    }
    const b = document.createElement('button');
    b.type = 'button';
    b.setAttribute('role', e.checked === undefined ? 'menuitem' : 'menuitemcheckbox');
    if (e.checked !== undefined) b.setAttribute('aria-checked', String(!!e.checked));
    const mark = document.createElement('span');
    mark.className = 'menu-check';
    mark.textContent = e.checked ? '✓' : '';
    const label = document.createElement('span');
    label.className = 'menu-label';
    label.textContent = e.label;
    b.append(mark, label);
    if (e.hint) {
      const h = document.createElement('span');
      h.className = 'menu-hint';
      h.textContent = e.hint;
      b.append(h);
    }
    if (e.danger) b.classList.add('danger');
    b.onclick = () => {
      if (!e.keep) closeMenu();
      e.onClick?.();
    };
    el.append(b);
  }
  document.body.append(el);
  // below the anchor, or above it when there is no room
  const r = anchor.getBoundingClientRect();
  const m = el.getBoundingClientRect();
  let left = align === 'end' ? r.right - m.width : align === 'start' ? r.left : r.left + r.width / 2 - m.width / 2;
  left = Math.max(8, Math.min(innerWidth - m.width - 8, left));
  const below = r.bottom + 8 + m.height < innerHeight;
  el.style.left = left + 'px';
  el.style.top = (below ? r.bottom + 8 : r.top - 8 - m.height) + 'px';
  el.classList.add(below ? 'from-top' : 'from-bottom');
  anchor.setAttribute('aria-expanded', 'true');
  const outside = (ev) => { if (!el.contains(ev.target) && !anchor.contains(ev.target)) closeMenu(); };
  const keys = (ev) => {
    const buttons = [...el.querySelectorAll('button')];
    const i = buttons.indexOf(document.activeElement);
    if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); closeMenu()?.focus(); }
    else if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') {
      ev.preventDefault(); ev.stopPropagation();
      const n = buttons.length;
      buttons[(i + (ev.key === 'ArrowDown' ? 1 : n - 1) + (i < 0 && ev.key === 'ArrowDown' ? 0 : 0)) % n]?.focus();
    } else if (ev.key === 'ArrowLeft' || ev.key === 'ArrowRight') ev.stopPropagation();
  };
  document.addEventListener('pointerdown', outside, true);
  document.addEventListener('keydown', keys, true);
  open = { el, anchor, outside, keys };
  el.querySelector('button')?.focus({ preventScroll: true });
}

