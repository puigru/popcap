// Zuma's Revenge player for capture.mjs --record.  Reads the game from memory
// (ZumasRevenge.exe, found by reverse engineering, see teaser/re):
//   Board  = [[0x9f9df0]+0x834]          Gun = [Board+0x68c]
//   Gun+0x130 / +0x134  loaded / next Bullet (colour +0x14)
//   Gun+0x1e4, +0x1e8   frog centre (floats)
//   curves: Level = [Board+0x9c], [Level+0x16c + 4i] -> CurveMgr (vtable 0x961c70),
//   its balls in a list with sentinel CurveMgr+0x60, nodes { next, prev, ball }
//   Ball: colour +0x14 (0 blue, 1 yellow, 2 red, 3 green, ...), path
//   distance +0x1c, centre +0x2c, +0x30 (screen pixels)
// Plays like a person: shoots the loaded ball into the visible group of its
// colour that is furthest along (closest to the skull), the bigger the
// better; swaps (right click) when only the next ball has a match; never
// faster than a shot every 0.3 s.
const CURVE_VT = 0x961c70, BALL_VT = 0x95dc48;
let nextShot = 0, lastSwap = -1e9;

function chains(mem) {
  const out = [];
  const lvl = mem.read('0x9f9df0,0x834,0x9c');
  if (!lvl) return out;
  for (let i = 0; i < 6; i++) {
    const cm = mem.u32(lvl + 0x16c + 4 * i);
    if (!cm || mem.u32(cm) !== CURVE_VT) break;
    const sent = cm + 0x60, balls = [];
    for (let n = mem.u32(sent), k = 0; n && n !== sent && k < 400; n = mem.u32(n), k++) {
      const b = mem.u32(n + 8);
      if (!b || mem.u32(b) !== BALL_VT) continue;
      balls.push({ c: mem.u32(b + 0x14), d: mem.f32(b + 0x1c), x: mem.f32(b + 0x2c), y: mem.f32(b + 0x30) });
    }
    balls.sort((a, b) => a.d - b.d);
    out.push(balls);
  }
  return out;
}

function groups(balls) {
  const g = [];
  for (const b of balls) {
    const last = g.at(-1);
    if (last && last.c === b.c && b.d - last.balls.at(-1).d < 40) last.balls.push(b);
    else g.push({ c: b.c, balls: [b] });
  }
  return g;
}

function visible(fx, fy, t, all) {
  const dx = t.x - fx, dy = t.y - fy, len = Math.hypot(dx, dy);
  for (const o of all) {
    if (o === t) continue;
    const px = o.x - fx, py = o.y - fy, along = (px * dx + py * dy) / len;
    if (along < 20 || along > len - 24) continue;
    if (Math.abs(px * dy - py * dx) / len < 30) return false;
  }
  return true;
}

function pick(colour, gs, all, fx, fy) {
  let best = null;
  for (const g of gs) {
    if (g.c !== colour) continue;
    const t = g.balls[Math.floor(g.balls.length / 2)];
    if (t.x < 15 || t.x > 785 || t.y < 15 || t.y > 585 || !visible(fx, fy, t, all)) continue;
    const s = (g.balls.length >= 2 ? 1000 : 0) + g.balls.length * 50 + t.d * 0.05;
    if (!best || s > best.s) best = { s, t, n: g.balls.length };
  }
  return best;
}

let hadBalls = false, marked = false;
export function step({ frame, mem, log }) {
  // the clip's highlight: the moment the last ball of the level is cleared
  if (!marked && frame % 2 === 0) {
    const n = chains(mem).flat().length;
    if (n) hadBalls = true;
    else if (hadBalls) { marked = true; log('level cleared'); return [[0, { kind: 'mark', name: 'impact' }]]; }
  }
  if (frame < nextShot) return [];
  const board = mem.read('0x9f9df0,0x834');
  if (!board) return [];
  const gun = mem.u32(board + 0x68c);
  if (!gun) return [];
  const cur = mem.u32(gun + 0x130), nxt = mem.u32(gun + 0x134);
  if (!cur) return [];
  const colour = mem.u32(cur + 0x14), colour2 = nxt ? mem.u32(nxt + 0x14) : -1;
  const fx = mem.f32(gun + 0x1e4), fy = mem.f32(gun + 0x1e8);
  const cs = chains(mem);
  const all = cs.flat();
  if (!all.length) return [];
  const gs = cs.flatMap(groups);
  let p = pick(colour, gs, all, fx, fy);
  if ((!p || p.n < 2) && frame - lastSwap > 60) {
    const q = pick(colour2, gs, all, fx, fy);
    if (q && q.n >= 2) {
      lastSwap = frame;
      nextShot = frame + 12;
      return [[0, { kind: 'down', x: 400, y: 300, right: true, note: 'swap: the next ball has a match' }], [3, { kind: 'up', x: 400, y: 300, right: true }]];
    }
  }
  if (!p) {
    // no group of that colour in sight: drop it in a gap near the front of the chain
    const back = all.filter((b) => b.x > 15 && b.x < 785 && b.y > 15 && b.y < 585 && visible(fx, fy, b, all)).sort((a, b) => a.d - b.d)[0];
    if (!back) return [];
    p = { t: back, n: 0 };
  }
  nextShot = frame + 18;
  const x = Math.round(p.t.x), y = Math.round(p.t.y);
  return [[0, { kind: 'move', x, y, note: 'shoot colour ' + colour + ' at a group of ' + p.n }], [4, { kind: 'down', x, y }], [7, { kind: 'up', x, y }]];
}
