// Bejeweled 3 player for capture.mjs --record.  It reads the game's own
// board from memory: Board = [[0x887f34]+0xbe0], its 8x8 Piece pointers at
// +0xf4 (row-major), each Piece with column +0x8, row +0xc, position +0x10/+0x14
// (floats, 128 units a cell) and colour +0x220 (0 red, 1 white, 2 green,
// 3 yellow, 4 purple, 5 orange, 6 blue).  It moves only when every gem rests on
// its cell, preferring matches of five, L/T shapes and fours (they make the
// Hypercubes, Star Gems and Flame Gems that explode), then the lowest match.
//
// Forced state for the teaser, kept to what a good player builds in a
// Lightning round: at the frame in STAGES (once the board rests) three gems of
// the most common colour hold Flame Gems (Piece +0x228 bit 1) and a neighbour
// of one of them a Hypercube (bit 2), as if made by the fours and fives just
// played; then it swaps the Hypercube in: that colour clears and the three
// Flame Gems explode.
export const BOARD = '0x887f34,0xbe0';
export const CELLS = 0xf4, COL = 0x8, ROW = 0xc, PX = 0x10, PY = 0x14, COLOR = 0x220, FLAGS = 0x228;
export const FLAME = 1, HYPERCUBE = 2;
// rigged detonations: at the first resting board from this frame on (then no other moves)
export const STAGES = [20 * 60];
const PLAY = true;       // ordinary moves before the stage
const DEBUG = process.env.BJDEBUG === '1';
const X0 = 294, Y0 = 98, CELL = 64, N = 8;
const GAP = 24;           // frames between moves at least
const STILL = 12;         // frames the board must rest (colours, flags, positions)

export function readBoard(mem) {
  const board = mem.read(BOARD);
  if (!board) return null;
  const gems = [];
  let settled = true;
  for (let i = 0; i < 64; i++) {
    const p = mem.u32(board + CELLS + 4 * i);
    if (!p) { gems.push(null); settled = false; continue; }
    const c = i % 8, r = i >> 3;
    if (mem.f32(p + PX) !== c * 128 || mem.f32(p + PY) !== r * 128 || mem.u32(p + COL) !== c || mem.u32(p + ROW) !== r) settled = false;
    gems.push({ p, color: mem.u32(p + COLOR), flags: mem.u32(p + FLAGS) });
  }
  return { board, gems, settled };
}

function run(b, r, c, k, dr, dc) {
  let n = 0;
  for (let i = 1; ; i++) { const rr = r + dr * i, cc = c + dc * i; if (rr < 0 || cc < 0 || rr >= N || cc >= N || b[rr * N + cc] !== k) break; n++; }
  return n;
}
function score(b, r, c) {
  const k = b[r * N + c];
  const h = 1 + run(b, r, c, k, 0, -1) + run(b, r, c, k, 0, 1);
  const v = 1 + run(b, r, c, k, -1, 0) + run(b, r, c, k, 1, 0);
  if (h < 3 && v < 3) return 0;
  let s = 0;
  if (h >= 3) s += h === 3 ? 10 : h === 4 ? 60 : 200;
  if (v >= 3) s += v === 3 ? 10 : v === 4 ? 60 : 200;
  if (h >= 3 && v >= 3) s += 120;
  return s + r * 2;
}
export function bestMove(b) {
  let top = null;
  for (let r = 0; r < N; r++) for (let c = 0; c < N; c++) {
    for (const [dr, dc] of [[0, 1], [1, 0]]) {
      const r2 = r + dr, c2 = c + dc;
      if (r2 >= N || c2 >= N) continue;
      const t = b.slice();
      [t[r * N + c], t[r2 * N + c2]] = [t[r2 * N + c2], t[r * N + c]];
      const s = score(t, r, c) + score(t, r2, c2);
      if (s && (!top || s > top.s)) top = { s, r, c, r2, c2 };
    }
  }
  return top;
}

export function swapEvents(m, note) {
  const [x1, y1, x2, y2] = [X0 + CELL * m.c, Y0 + CELL * m.r, X0 + CELL * m.c2, Y0 + CELL * m.r2];
  const ev = [[0, { kind: 'move', x: x1, y: y1, note }], [2, { kind: 'down', x: x1, y: y1 }]];
  for (let k = 1; k <= 6; k++) ev.push([3 + k, { kind: 'move', x: Math.round(x1 + (x2 - x1) * k / 6), y: Math.round(y1 + (y2 - y1) * k / 6) }]);
  ev.push([11, { kind: 'up', x: x2, y: y2 }]);
  return ev;
}

// a Piece field as a pointer path (recorded as a "poke" in the input file)
const field = (i, off) => BOARD + ',0x' + (CELLS + 4 * i).toString(16) + ',0x' + off.toString(16);

// rig the board (see above); returns the pokes and the detonating swap
function stage(s, mem, log) {
  const pokes = [];
  const count = new Map();
  for (const g of s.gems) if (!g.flags) count.set(g.color, (count.get(g.color) ?? 0) + 1);
  const target = [...count].sort((a, b) => b[1] - a[1])[0][0];
  let cube = null;
  // three of them, spread over the board (lowest first: their blasts cascade)
  const picks = s.gems.map((g, i) => [g, i]).filter(([g]) => g.color === target && !g.flags).sort((a, b) => b[1] - a[1]);
  const chosen = [];
  for (const [g, i] of picks) if (chosen.length < 3 && chosen.every((j) => Math.abs((j >> 3) - (i >> 3)) + Math.abs((j % 8) - (i % 8)) > 2)) chosen.push(i);
  for (const i of chosen) pokes.push({ kind: 'poke', addr: field(i, FLAGS), value: FLAME, type: 'u32' });
  s.gems.forEach((g, i) => {
    if (g.color !== target) return;
    const r = i >> 3, c = i % 8;
    // the Hypercube goes on a non-target neighbour, as low on the board as possible
    for (const [dr, dc] of [[0, 1], [0, -1], [1, 0], [-1, 0]]) {
      const r2 = r + dr, c2 = c + dc;
      if (r2 < 0 || c2 < 0 || r2 >= N || c2 >= N || s.gems[r2 * N + c2].color === target) continue;
      if (!cube || r2 > cube.r2) cube = { r: r2, c: c2, r2: r, c2: c };
    }
  });
  pokes.push({ kind: 'poke', addr: field(cube.r * N + cube.c, FLAGS), value: HYPERCUBE, type: 'u32' });
  log('rigged', chosen.length, 'Flame Gems of colour', target, 'and a Hypercube at', cube.r + ',' + cube.c);
  return { pokes, from: cube };
}

let lastMove = -1e9, still = 0, staged = 0, lastKey = '';
export function step({ frame, mem, log }) {
  const s = readBoard(mem);
  const key = s ? s.gems.map((g) => g ? g.p.toString(36) + g.color + g.flags : '-').join() : '';
  still = s?.settled && key === lastKey ? still + 1 : 0;
  lastKey = key;
  if (!s || still < STILL || frame - lastMove < GAP) return [];
  // the game is still resolving a match (or a cascade): wait for it
  const colors = s.gems.map((g) => g.color);
  for (let i = 0; i < 64; i++) if (score(colors, i >> 3, i % 8)) return [];
  if (staged < STAGES.length && frame >= STAGES[staged]) {
    staged++;
    const m = stage(s, mem, log);
    lastMove = frame + 30;
    // a beat to let the rigged gems show, then the Hypercube goes in
    const [x1, y1, x2, y2] = [X0 + CELL * m.from.c, Y0 + CELL * m.from.r, X0 + CELL * m.from.c2, Y0 + CELL * m.from.r2];
    const ev = m.pokes.map((p) => [0, p]);
    ev.push([0, { kind: 'move', x: x1, y: y1, note: 'rigged board: Hypercube into the Flame Gems' }]);
    ev.push([24, { kind: 'down', x: x1, y: y1 }]);
    for (let k = 1; k <= 6; k++) ev.push([25 + k, { kind: 'move', x: Math.round(x1 + (x2 - x1) * k / 6), y: Math.round(y1 + (y2 - y1) * k / 6) }]);
    ev.push([33, { kind: 'up', x: x2, y: y2 }, ]);
    ev.push([33, { kind: 'mark', name: 'impact', note: 'detonation' }]);
    return ev;
  }
  if (!PLAY) return [];
  if (DEBUG) log('board', s.gems.map((g) => g.color).join('').match(/.{8}/g).join(' '));
  const m = bestMove(s.gems.map((g) => g.color));
  if (!m) return [];
  lastMove = frame;
  return swapEvents(m, 'swap ' + m.r + ',' + m.c + ' ' + (m.r2 > m.r ? 'down' : 'right') + ' (score ' + m.s + ')');
}
