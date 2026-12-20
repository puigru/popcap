// Beat analysis of the soundtrack, in code: decode to mono PCM (ffmpeg),
// an onset envelope from short-time energy in two bands, the tempo by
// autocorrelation, the beat phase that best lines up with onsets, the bar
// phase from the low band (kick drum), and the drop: the bar where loudness
// rises the most.
import { execFileSync } from 'node:child_process';
import { ffmpeg } from './tools.mjs';

export function analyse(file, rate = 22050) {
  const raw = execFileSync(ffmpeg(), ['-v', 'error', '-i', file, '-ac', '1', '-ar', String(rate), '-f', 's16le', '-'], { maxBuffer: 1 << 30 });
  const x = new Float32Array(raw.length / 2);
  for (let i = 0; i < x.length; i++) x[i] = raw.readInt16LE(i * 2) / 32768;
  const duration = x.length / rate;
  const hop = 256, fr = rate / hop, n = Math.floor(x.length / hop);
  // full band and low band (one-pole low-pass at ~150 Hz) energy per hop
  const a = Math.exp(-2 * Math.PI * 150 / rate);
  const full = new Float32Array(n), low = new Float32Array(n);
  let lp = 0;
  for (let h = 0; h < n; h++) {
    let ef = 0, el = 0;
    for (let i = h * hop; i < (h + 1) * hop; i++) { lp = a * lp + (1 - a) * x[i]; ef += x[i] * x[i]; el += lp * lp; }
    full[h] = Math.log1p(ef * 100); low[h] = Math.log1p(el * 400);
  }
  // onset envelope: positive change, minus its local mean
  const onset = new Float32Array(n);
  for (let h = 1; h < n; h++) onset[h] = Math.max(0, full[h] - full[h - 1]) + Math.max(0, low[h] - low[h - 1]);
  const env = new Float32Array(n);
  for (let h = 0; h < n; h++) {
    let s = 0, c = 0;
    for (let k = Math.max(0, h - 16); k < Math.min(n, h + 16); k++) { s += onset[k]; c++; }
    env[h] = Math.max(0, onset[h] - s / c);
  }
  // tempo: autocorrelation peak between 60 and 120 BPM (the felt pulse, not double time), refined to a fraction of a hop
  const ac = (lag) => { let s = 0; for (let h = 0; h + lag < n; h++) s += env[h] * env[h + lag]; return s; };
  let best = 0, bestLag = 0;
  for (let lag = Math.floor(fr * 60 / 120); lag <= Math.ceil(fr * 60 / 60); lag++) { const s = ac(lag); if (s > best) { best = s; bestLag = lag; } }
  const y0 = ac(bestLag - 1), y1 = best, y2 = ac(bestLag + 1);
  const lag = bestLag + 0.5 * (y0 - y2) / (y0 - 2 * y1 + y2 || 1);
  const period = lag / fr;
  // phase: the beat grid that collects the most onset energy
  const at = (t) => env[Math.min(n - 1, Math.max(0, Math.round(t * fr)))] + env[Math.min(n - 1, Math.max(0, Math.round(t * fr) + 1))];
  let phase = 0, ps = -1;
  for (let p = 0; p < period; p += 1 / fr) { let s = 0; for (let t = p; t < duration; t += period) s += at(t); if (s > ps) { ps = s; phase = p; } }
  // on the beat or half a beat off: the grid where the kicks land
  const lowAt = (t) => { let s = 0; for (let h = Math.round(t * fr); h < Math.round((t + 0.12) * fr) && h < n; h++) s += lowRise(h); return s; };
  const lowRise = (h) => (h > 0 ? Math.max(0, low[h] - low[h - 1]) : 0);
  const grid = (p) => { let s = 0; for (let t = p; t < duration; t += period) s += lowAt(t); return s; };
  if (grid(phase + period / 2) > grid(phase)) phase += period / 2;
  if (phase >= period) phase -= period;
  const beats = [];
  for (let t = phase; t < duration - period / 2; t += period) beats.push(t);
  // bar phase: which beat of four carries the most low-band energy
  const score = [0, 0, 0, 0];
  beats.forEach((t, i) => (score[i % 4] += lowAt(t)));
  const bar0 = score.indexOf(Math.max(...score));
  const bars = beats.filter((_, i) => i % 4 === bar0);
  // the drop: the downbeat after which the next bar is much louder than the bar before
  const loud = (t0, t1) => { let s = 0, c = 0; for (let i = Math.floor(t0 * rate); i < Math.min(x.length, t1 * rate); i++) { s += x[i] * x[i]; c++; } return Math.sqrt(s / Math.max(1, c)); };
  let drop = bars[1], jump = 0;
  for (let i = 1; i + 1 < bars.length; i++) {
    const r = loud(bars[i], bars[i + 1]) / Math.max(1e-4, loud(bars[i - 1], bars[i]));
    if (r > jump) { jump = r; drop = bars[i]; }
  }
  return { duration, tempo: 60 / period, period, beats, bars, drop, jump };
}
