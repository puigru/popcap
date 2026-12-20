// Plants vs. Zombies player for capture.mjs --record: reads the board from
// memory (teaser/re) and plays like a person would at the end of 3-9.
//  - collects sun as it lands (Coin array at Board+0xfc, count +0x100, 0xd8
//    bytes each: x +0x24, y +0x28 (floats), dead +0x38, type +0x58 (4 = sun));
//    sun already flying to the bank (rising) is left alone
//  - when the final wave crowds a lane, plants the Jalapeno there (the bar's
//    sixth packet: the game charges its 125 sun and starts its recharge)
// Zombies: Board+0xa8, count +0xac, 0x168 bytes each: x +0x8, row +0x1c, dead +0xec.
const BOARD = '0x729670,0x868';
const SUN = 0x5578;
const PACKET_X = [117, 176, 235, 294, 353, 412], PACKET_Y = 42;
const JALAPENO = 5, LILYPAD = 1;
const ROW_Y = [130, 215, 310, 395, 480, 560];
let busyUntil = 0, burned = false, cursor = [400, 300];
const lastY = new Map();

function glide(events, at, x, y, frames, note) {
  const [x0, y0] = cursor;
  for (let k = 1; k <= frames; k++) {
    const a = k / frames, e = a * a * (3 - 2 * a);
    events.push([at + k, { kind: 'move', x: Math.round(x0 + (x - x0) * e), y: Math.round(y0 + (y - y0) * e), note: k === 1 ? note : undefined }]);
  }
  cursor = [x, y];
  return at + frames;
}
function click(events, at, x, y, frames, note) {
  const t = glide(events, at, x, y, frames, note);
  events.push([t + 1, { kind: 'down', x, y }], [t + 3, { kind: 'up', x, y }]);
  return t + 3;
}

function lanes(mem, board, x0) {
  const zb = mem.u32(board + 0xa8), zn = mem.u32(board + 0xac), n = [0, 0, 0, 0, 0, 0];
  for (let i = 0; i < zn; i++) {
    const z = zb + i * 0x168, x = mem.i32(z + 0x8), row = mem.i32(z + 0x1c);
    if (!mem.u8(z + 0xec) && x > x0 && x < 800 && row >= 0 && row < 6) n[row]++;
  }
  return n;
}

export function step({ frame, mem, log }) {
  const board = mem.read(BOARD);
  if (!board) return [];
  const cb = mem.u32(board + 0xfc), cn = mem.u32(board + 0x100);
  const rising = new Set();
  for (let i = 0; i < cn; i++) {
    const c = cb + i * 0xd8, y = mem.f32(c + 0x28);
    if (lastY.has(c) && y < lastY.get(c) - 0.01) rising.add(c);
    lastY.set(c, y);
  }
  if (frame % 300 === 0) log('lanes', lanes(mem, board, 0).join(','), 'sun', mem.i32(board + SUN));
  if (frame < busyUntil) return [];
  const ev = [];
  if (!burned && mem.i32(board + SUN) >= 150) {
    const n = lanes(mem, board, 430);
    const row = n.indexOf(Math.max(...n));
    if (n[row] >= 4) {
      burned = true;
      // column 7, just past the Tall-nuts; a pool lane needs a Lily Pad first
      const X = 640;
      let t = 0;
      if (row === 2 || row === 3) {
        t = click(ev, t, PACKET_X[LILYPAD], PACKET_Y, 10, 'Lily Pad for the Jalapeno');
        t = click(ev, t + 4, X, ROW_Y[row], 14);
        t += 6;
      }
      t = click(ev, t, PACKET_X[JALAPENO], PACKET_Y, 10, 'Jalapeno: lane ' + row + ' has ' + n[row] + ' zombies');
      t = click(ev, t + 4, X, ROW_Y[row], 14, 'burn the lane');
      ev.push([t + 75, { kind: 'mark', name: 'impact' }]);   // it bursts about 1.2 s after planting
      busyUntil = frame + t + 4;
      log('jalapeno into lane', row, 'with', n[row], 'zombies');
      return ev;
    }
  }
  let best = null;
  for (let i = 0; i < cn; i++) {
    const c = cb + i * 0xd8;
    if (mem.u8(c + 0x38) || mem.i32(c + 0x58) !== 4 || rising.has(c)) continue;
    const x = mem.f32(c + 0x24) + 40, y = mem.f32(c + 0x28) + 40;
    if (y < 150 || y > 590 || x < 40 || x > 780) continue;
    const d = Math.hypot(x - cursor[0], y - cursor[1]);
    if (!best || d < best.d) best = { x: Math.round(x), y: Math.round(y), d };
  }
  if (!best) return [];
  const t = click(ev, 0, best.x, best.y, Math.max(6, Math.min(16, Math.round(best.d / 40))), 'collect sun');
  busyUntil = frame + t + 2;
  return ev;
}
