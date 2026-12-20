// Input timelines (.input files): what the player does, on the virtual clock.
//
// One event per line, "#" starts a comment.  The first field is the time:
// seconds ("12.5"), frames ("f750") or relative to the previous event ("+0.4").
//
//   move X Y                 pointer move (game coordinates)
//   click X Y [HOLD_MS]      move, press, release (left button; HOLD defaults to 60)
//   rclick X Y [HOLD_MS]     the same with the right button
//   down X Y / up X Y        left button press / release
//   drag X1 Y1 X2 Y2 SECS    press, glide to X2 Y2 over SECS, release
//   glide X1 Y1 X2 Y2 SECS   pointer glide without a button
//   key NAME [HOLD_MS]       key press (ENTER, ESC, SPACE, LEFT, A, F1, 0x41...)
//   keydown NAME / keyup NAME
//   type TEXT                characters (WM_CHAR), "\n" = Enter
//   call FUNC [REG=V...] [ARGS...]  call a game function: registers (ecx=, esi=, ...) and stack
//                            arguments; V is a number or "PATH," to read a pointer
//   poke ADDR VALUE [TYPE]   write guest memory once (TYPE u8, u16, u32, i32, f32, f64)
//   freeze ADDR VALUE [TYPE] UNTIL_SECS   write it again every frame until then
//   peek ADDR [TYPE]         log the value
//   scan VALUE [TYPE]        find the addresses holding VALUE (again: among the previous ones)
//   paths ADDR [DEPTH]       pointer paths from the executable's static data to ADDR
//   refs ADDR [RANGE]        find the words pointing into ADDR-RANGE..ADDR (hex, default 1000)
//   shot NAME                save the frame as NAME.png next to the clip
//   dump NAME                save guest memory as NAME.mem (and the frame) for offline searches
//   mark NAME                a named moment in the clip (the editor aligns "impact" to the beat)
//   include FILE             another timeline, times relative to this line
//
// ADDR is an address or a pointer path in Cheat Engine notation:
// "0x6A9EC0,0x768,0x5560" = [[0x6A9EC0]+0x768]+0x5560.
import fs from 'node:fs';
import path from 'node:path';

export const FPS = 60;

const VK = {
  BACK: 8, TAB: 9, ENTER: 13, RETURN: 13, SHIFT: 16, CTRL: 17, CONTROL: 17, ALT: 18, MENU: 18, PAUSE: 19,
  ESC: 27, ESCAPE: 27, SPACE: 32, PGUP: 33, PGDN: 34, END: 35, HOME: 36, LEFT: 37, UP: 38, RIGHT: 39, DOWN: 40,
  INSERT: 45, DELETE: 46,
};
export function vk(name) {
  const n = name.toUpperCase();
  if (VK[n]) return VK[n];
  if (/^0X[0-9A-F]+$/.test(n)) return parseInt(n, 16);
  if (/^F([1-9]|1[0-2])$/.test(n)) return 111 + Number(n.slice(1));
  if (/^[A-Z0-9]$/.test(n)) return n.charCodeAt(0);
  throw new Error('unknown key ' + name);
}

/** Parse a timeline into { frame: [event, ...] } (events at the start of that frame). */
export function parseTimeline(file, base = 0, out = new Map()) {
  let last = base;
  const add = (t, ev) => {
    const f = Math.round(t * FPS);
    if (!out.has(f)) out.set(f, []);
    out.get(f).push(ev);
  };
  const lines = fs.readFileSync(file, 'utf8').split('\n');
  lines.forEach((raw, i) => {
    const line = raw.replace(/(^|\s)#.*$/, '').trim();
    if (!line) return;
    const where = path.basename(file) + ':' + (i + 1);
    const [ts, cmd, ...args] = line.split(/\s+/);
    let t;
    if (ts.startsWith('+')) t = last + Number(ts.slice(1));
    else if (ts.startsWith('f')) t = base + Number(ts.slice(1)) / FPS;
    else t = base + Number(ts);
    if (!Number.isFinite(t)) throw new Error(where + ': bad time ' + ts);
    last = t;
    const num = (k) => {
      const v = Number(args[k]);
      if (!Number.isFinite(v)) throw new Error(where + ': expected a number for ' + cmd);
      return v;
    };
    switch (cmd) {
      case 'move': add(t, { kind: 'move', x: num(0), y: num(1) }); break;
      case 'down': add(t, { kind: 'down', x: num(0), y: num(1) }); break;
      case 'up': add(t, { kind: 'up', x: num(0), y: num(1) }); break;
      case 'click': case 'rclick': {
        const right = cmd === 'rclick';
        const hold = args[2] ? num(2) / 1000 : 0.06;
        add(t, { kind: 'move', x: num(0), y: num(1) });
        add(t + 1 / FPS, { kind: 'down', x: num(0), y: num(1), right });
        add(t + 1 / FPS + hold, { kind: 'up', x: num(0), y: num(1), right });
        break;
      }
      case 'drag': case 'glide': {
        const [x1, y1, x2, y2, secs] = [0, 1, 2, 3, 4].map(num);
        const n = Math.max(1, Math.round(secs * FPS));
        add(t, { kind: 'move', x: x1, y: y1 });
        if (cmd === 'drag') add(t + 1 / FPS, { kind: 'down', x: x1, y: y1 });
        for (let k = 1; k <= n; k++) {
          const a = k / n, e = a * a * (3 - 2 * a);
          add(t + (k + 1) / FPS, { kind: 'move', x: Math.round(x1 + (x2 - x1) * e), y: Math.round(y1 + (y2 - y1) * e) });
        }
        if (cmd === 'drag') add(t + (n + 2) / FPS, { kind: 'up', x: x2, y: y2 });
        last = t + (n + 2) / FPS;
        break;
      }
      case 'keydown': add(t, { kind: 'keydown', vk: vk(args[0]) }); break;
      case 'keyup': add(t, { kind: 'keyup', vk: vk(args[0]) }); break;
      case 'key': {
        const code = vk(args[0]);
        const hold = args[1] ? num(1) / 1000 : 0.06;
        add(t, { kind: 'keydown', vk: code });
        add(t + hold, { kind: 'keyup', vk: code });
        break;
      }
      case 'type': add(t, { kind: 'type', text: line.slice(line.indexOf('type') + 5).replace(/\\n/g, '\r') }); break;
      case 'call': add(t, { kind: 'call', target: args[0], args: args.slice(1) }); break;
      case 'poke': add(t, { kind: 'poke', addr: args[0], value: Number(args[1]), type: args[2] ?? 'u32' }); break;
      case 'freeze': {
        const until = Number(args.at(-1));
        const type = args.length > 3 ? args[2] : 'u32';
        for (let tt = t; tt <= base + until + 1e-9; tt += 1 / FPS) add(tt, { kind: 'poke', addr: args[0], value: Number(args[1]), type, quiet: true });
        break;
      }
      case 'peek': add(t, { kind: 'peek', addr: args[0], type: args[1] ?? 'u32' }); break;
      case 'paths': add(t, { kind: 'paths', addr: args[0], depth: Number(args[1] ?? 3) }); break;
      case 'scan': add(t, { kind: 'scan', value: Number(args[0]), type: args[1] ?? 'u32' }); break;
      case 'refs': add(t, { kind: 'refs', addr: args[0], range: args[1] ? parseInt(args[1], 16) : 0x1000 }); break;
      case 'shot': add(t, { kind: 'shot', name: args[0] }); break;
      case 'dump': add(t, { kind: 'dump', name: args[0] }); break;
      case 'mark': add(t, { kind: 'mark', name: args[0] }); break;
      case 'include': parseTimeline(path.resolve(path.dirname(file), args[0]), t, out); break;
      default: throw new Error(where + ': unknown command ' + cmd);
    }
  });
  return out;
}
