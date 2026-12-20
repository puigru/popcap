// Heavy Weapon player for capture.mjs --record.  Reads the game from memory
// (found in HeavyWeapon.exe, see teaser/re):
//   App [static 0x56b1a0], Level = [App+0x920]
//   Level+0x90   tank x (double; screen x = world + 320)
//   Level+0x1f4  enemy craft:      list head, nodes { object +0, next +4 },
//   Level+0x214  enemy ordnance    object x +8, y +0x10 (doubles; x world)
//                (bombs: x +0x18, y +0x10 falling)
//   Level+0x234  friendly choppers (never shot)
// Plays like a person: holds the fire button, sweeps the crosshair to the
// craft that threatens most (low and close), slides the tank (it follows the
// cursor's x) out from under falling ordnance, and drops the nuke (right
// button) once the sky is crowded.
// The rush right after the mission's second wave starts is the teaser clip
// (mark 'impact' on the first big kill streak).
const APP = 0x56b1a0;
let cursor = [320, 200], held = false, marked = false, kills = [];
const prev = new Map();

function list(mem, level, off) {
  const head = mem.u32(level + off), out = [];
  for (let n = mem.u32(head + 4), k = 0; n && n !== head && k < 100; n = mem.u32(n + 4), k++) {
    const c = mem.u32(n);
    if (!c) continue;
    const x = mem.f64(c + 8) + 320, y = mem.f64(c + 0x10);
    if (Number.isFinite(x) && Number.isFinite(y) && Math.abs(x) < 2000) out.push({ c, x, y });
  }
  return out;
}

export function step({ frame, mem, log }) {
  const level = mem.u32(APP + 0x920);
  if (!level) return [];
  const ev = [];
  if (!held) { ev.push([0, { kind: 'down', x: cursor[0], y: cursor[1], note: 'hold fire' }]); held = true; }
  const craft = list(mem, level, 0x1f4).filter((t) => t.x > 0 && t.x < 640 && t.y > 30 && t.y < 400);
  const bombs = list(mem, level, 0x214).filter((b) => b.y > 150 && b.y < 470);
  const tank = mem.f64(level + 0x90) + 320;
  // aim
  let target = null;
  for (const t of craft) {
    const s = t.y * 1.2 - Math.abs(t.x - tank) * 0.5;
    if (!target || s > target.s) target = { ...t, s };
  }
  let tx = tank, ty = 180;
  if (target) {
    const p = prev.get(target.c);
    const vx = p ? target.x - p[0] : 0;
    const lead = (440 - target.y) / 14;
    tx = target.x + 30 + vx * lead;
    ty = target.y + 15;
  }
  // dodge: ordnance falling within reach of the tank pulls the aim point away
  for (const b of bombs) {
    const dx = tank - b.x;
    if (Math.abs(dx) < 60) tx = tank + (dx >= 0 ? 1 : -1) * 120;
  }
  // kill streak: craft gone from the list while on screen (not off the edge)
  for (const [c, [x, y]] of prev) if (!craft.some((t) => t.c === c) && x > 40 && x < 600) kills.push(frame);
  kills = kills.filter((f) => frame - f < 90);
  if (!marked && kills.length >= 3) { marked = true; ev.push([0, { kind: 'mark', name: 'impact' }]); log('streak at', (frame / 60).toFixed(2)); }
  prev.clear();
  for (const t of craft) prev.set(t.c, [t.x, t.y]);
  tx = Math.max(20, Math.min(620, tx)); ty = Math.max(50, Math.min(380, ty));
  const dx = tx - cursor[0], dy = ty - cursor[1], d = Math.hypot(dx, dy), k = d > 36 ? 36 / d : 1;
  cursor = [Math.round(cursor[0] + dx * k), Math.round(cursor[1] + dy * k)];
  ev.push([0, { kind: 'move', x: cursor[0], y: cursor[1] }]);
  return ev;
}
