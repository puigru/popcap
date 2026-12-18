// node tools/bgra2png.mjs DIR [frame-numbers...]  ->  DIR/frame-N.png (BGRX dumps from run-node.mjs)
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';

const [dir, ...want] = process.argv.slice(2);
const { w, h, pitch } = JSON.parse(fs.readFileSync(path.join(dir, 'frame.meta')));
const files = fs.readdirSync(dir).filter((f) => f.endsWith('.bgra')).filter((f) => !want.length || want.some((n) => f.includes(String(n).padStart(5, '0'))));
const crcTable = Array.from({ length: 256 }, (_, n) => { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; return c >>> 0; });
const crc = (buf) => { let c = 0xffffffff; for (const b of buf) c = crcTable[(c ^ b) & 255] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0; };
const chunk = (type, data) => { const t = Buffer.from(type); const len = Buffer.alloc(4); len.writeUInt32BE(data.length); const c = Buffer.alloc(4); c.writeUInt32BE(crc(Buffer.concat([t, data]))); return Buffer.concat([len, t, data, c]); };
for (const f of files) {
  const src = fs.readFileSync(path.join(dir, f));
  const raw = Buffer.alloc((w * 3 + 1) * h);
  for (let y = 0; y < h; y++) {
    raw[y * (w * 3 + 1)] = 0;
    for (let x = 0; x < w; x++) {
      const s = y * pitch + x * 4, d = y * (w * 3 + 1) + 1 + x * 3;
      raw[d] = src[s + 2]; raw[d + 1] = src[s + 1]; raw[d + 2] = src[s];
    }
  }
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0); ihdr.writeUInt32BE(h, 4); ihdr[8] = 8; ihdr[9] = 2;
  const png = Buffer.concat([Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]), chunk('IHDR', ihdr), chunk('IDAT', zlib.deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
  fs.writeFileSync(path.join(dir, f.replace('.bgra', '.png')), png);
}
console.log('converted', files.length);
