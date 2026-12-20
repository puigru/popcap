// The PopCap Arcade teaser, produced entirely in code:
//
//   node teaser/make.mjs [--out=teaser.mp4] [--recapture] [--installers=DIR]
//
//  1. lib/beat.mjs analyses the soundtrack (tempo, beats, bars, the drop).
//  2. capture.mjs replays each scene (scenes/*.json + their input files) on
//     the runtime's virtual clock: lossless, frame-exact gameplay with its
//     own audio, the same on any machine.
//  3. grid.mjs flies through the web app's library, one move per two beats,
//     landing on Plants vs. Zombies just before the drop.
//  4. ffmpeg assembles it on the bar grid: the music starts three bars before
//     its drop, every cut is on a downbeat, and each clip is placed so its
//     highlight (the "impact" mark from its input file) lands on a beat,
//     where the picture gets a short punch-in and flash.
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { analyse } from './lib/beat.mjs';
import { ffmpeg } from './lib/tools.mjs';
import { REPO } from './lib/games.mjs';

const opt = Object.fromEntries(process.argv.slice(2).map((a) => { const [k, ...v] = a.replace(/^--/, '').split('='); return [k, v.join('=') || '1']; }));
const HERE = path.join(REPO, 'teaser');
const CLIPS = path.join(HERE, '.cache/clips');
const OUT = path.resolve(opt.out ?? path.join(HERE, 'teaser.mp4'));
const MUSIC = path.resolve(opt.music ?? path.join(REPO, '..', '91476_Glorious_morning.mp3'));
const W = 1920, H = 1080, FPS = 60, LENGTH = 45;
const FONT = opt.font ?? '/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf';
const FONT_LIGHT = opt.fontLight ?? '/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf';
fs.mkdirSync(CLIPS, { recursive: true });

// the gameplay, in order, and its length in bars
const SEGMENTS = [
  { scene: 'pvz', bars: 3 },
  { scene: 'bejeweled3', bars: 2 },
  { scene: 'heavyweapon', bars: 2 },
  { scene: 'zumasrevenge', bars: 3 },
];
const INTRO_BARS = 3, OUTRO_BARS = 2;

const run = (cmd, args) => {
  const r = spawnSync(cmd, args, { stdio: 'inherit', cwd: REPO });
  if (r.status !== 0) throw new Error(path.basename(cmd) + ' failed');
};

// 1. the music
const m = analyse(MUSIC);
const P = m.period, BAR = 4 * P;
const musicStart = m.drop - INTRO_BARS * BAR;
console.log('music: ' + m.tempo.toFixed(1) + ' BPM, drop at ' + m.drop.toFixed(2) + ' s; the teaser starts the track at ' + musicStart.toFixed(2) + ' s');

// 2. the clips
for (const s of SEGMENTS) {
  const meta = path.join(CLIPS, s.scene + '.json');
  if (opt.recapture || !fs.existsSync(meta)) run(process.execPath, [path.join(HERE, 'capture.mjs'), path.join(HERE, 'scenes', s.scene + '.json'), '--out=' + CLIPS, ...(opt.installers ? ['--installers=' + opt.installers] : [])]);
  s.meta = JSON.parse(fs.readFileSync(meta, 'utf8'));
  s.title = s.meta.title;
}

// 3. the library flythrough: a move every two beats, then the first game
const introLen = INTRO_BARS * BAR;
const plan = [];
const moves = ['ArrowRight', 'ArrowDown', 'ArrowRight', 'ArrowRight', 'ArrowDown'];
moves.forEach((k, i) => plan.push([(i * 2 + 0.25) * P, k]));
plan.push([(moves.length * 2 + 0.25) * P, { focus: SEGMENTS[0].title }]);
if (opt.recapture || !fs.existsSync(path.join(CLIPS, 'grid.mkv')) || !fs.existsSync(path.join(CLIPS, 'grid.plan.json')) || fs.readFileSync(path.join(CLIPS, 'grid.plan.json'), 'utf8') !== JSON.stringify(plan)) {
  run(process.execPath, [path.join(HERE, 'grid.mjs'), '--out=' + CLIPS, '--seconds=' + (introLen + OUTRO_BARS * BAR + 0.5).toFixed(3), '--plan=' + JSON.stringify(plan)]);
  fs.writeFileSync(path.join(CLIPS, 'grid.plan.json'), JSON.stringify(plan));
}

// 4. the edit: where each segment starts in the teaser and in its clip
let t = introLen;
for (const s of SEGMENTS) {
  s.at = t;
  s.len = s.bars * BAR;
  const D = s.meta.frames / FPS, mark = s.meta.marks.impact ?? D / 2;
  // the highlight on a beat: a downbeat if the clip allows, the latest
  // beat that still fits otherwise
  const fits = (j) => mark - j * P >= 0 && mark - j * P + s.len <= D + 0.05;
  const beats = [...Array(Math.floor(s.len / P)).keys()];
  const j = beats.filter((b) => b % 4 === 0 && fits(b)).at(-1) ?? beats.filter(fits).at(-1) ?? Math.max(0, Math.round((mark - (D - s.len)) / P));
  s.from = Math.max(0, mark - j * P);
  s.impact = j * P;
  t += s.len;
  console.log(s.title.padEnd(20), 'at ' + s.at.toFixed(2) + ' s, ' + s.len.toFixed(2) + ' s from clip ' + s.from.toFixed(2) + ' s, highlight on beat ' + j);
}
const outroAt = t, outroLen = LENGTH - outroAt;

const esc = (s) => s.replace(/\\/g, '\\\\').replace(/:/g, '\\:').replace(/'/g, '\u2019');
const inputs = [];
const filters = [];
const input = (args) => { inputs.push(...args); return inputs.filter((a) => a === '-i').length - 1; };
const grid = input(['-i', path.join(CLIPS, 'grid.mkv')]);
const music = input(['-ss', musicStart.toFixed(3), '-t', String(LENGTH), '-i', MUSIC]);

// the intro: the grid, then the wordmark and a line over it
const fadeText = (a, b, f = 0.35) => 'if(lt(t,' + a + '),0,if(lt(t,' + (a + f) + '),(t-' + a + ')/' + f + ',if(lt(t,' + (b - f) + '),1,if(lt(t,' + b + '),(' + b + '-t)/' + f + ',0))))';
const t1 = BAR, t2 = BAR + 2 * P, tEnd = introLen - 2.2 * P;
filters.push('[' + grid + ':v]trim=0:' + introLen.toFixed(4) + ',setpts=PTS-STARTPTS,fps=' + FPS + ',format=rgb24,' +
  "drawbox=x=0:y=ih/2-170:w=iw:h=340:color=black@0.55:t=fill:enable='between(t," + (t1 - 0.2) + ',' + tEnd + ")'," +
  "drawtext=fontfile=" + FONT + ":text='PopCap Arcade':fontsize=128:fontcolor=white:x=(w-tw)/2:y=h/2-120:alpha='" + fadeText(t1, tEnd) + "'," +
  "drawtext=fontfile=" + FONT_LIGHT + ":text='" + esc('41 PopCap classics, playing in your browser') + "':fontsize=46:fontcolor=white@0.85:x=(w-tw)/2:y=h/2+50:alpha='" + fadeText(t2, tEnd) + "'" +
  ',format=yuv420p[v_intro]');

// gameplay: the game large in the middle over a blurred copy of itself,
// a punch-in and a flash on the highlight, the title in the corner
SEGMENTS.forEach((s, i) => {
  const k = input(['-i', path.join(CLIPS, s.scene + '.mkv')]);
  s.audio = input(['-i', path.join(CLIPS, s.scene + '.wav')]);
  const [cw, ch] = s.meta.size;
  const fh = 960, fw = Math.round(fh * cw / ch / 2) * 2;
  const ti = s.impact.toFixed(4);
  const punch = '(1+0.05*gte(t,' + ti + ')*exp(-(t-' + ti + ')*7))';
  const flash = '0.28*gte(t,' + ti + ')*exp(-(t-' + ti + ')*14)';
  filters.push('[' + k + ':v]trim=' + s.from.toFixed(4) + ':' + (s.from + s.len).toFixed(4) + ',setpts=PTS-STARTPTS,tpad=stop_mode=clone:stop_duration=1,trim=0:' + s.len.toFixed(4) + ',fps=' + FPS + ',format=rgb24,split[g' + i + 'a][g' + i + 'b]');
  filters.push('[g' + i + 'a]scale=' + W + ':' + Math.round(W * ch / cw) + ',crop=' + W + ':' + H + ',boxblur=40:2,eq=brightness=-0.22:saturation=1.15[bg' + i + ']');
  // the flash before the punch-in: eq needs frames of one size
  filters.push('[g' + i + "b]eq=brightness='" + flash + "':eval=frame,scale=w=" + "'2*trunc(" + fw + '*' + punch + "/2)':h='2*trunc(" + fh + '*' + punch + "/2)':eval=frame:flags=lanczos[fg" + i + ']');
  filters.push('[bg' + i + '][fg' + i + "]overlay=x='(W-w)/2':y='(H-h)/2':eval=frame," +
    "drawtext=fontfile=" + FONT + ":text='" + esc(s.title) + "':fontsize=40:fontcolor=white:shadowcolor=black@0.6:shadowx=2:shadowy=2:x=60:y=h-100:alpha='" + fadeText(0.15, s.len - 0.05, 0.25) + "'" +
    ',format=yuv420p[v' + i + ']');
});

// the outro: the library behind the wordmark and the address
const oa = introLen + 0.25;
filters.push('[' + grid + ':v]trim=' + oa.toFixed(4) + ':' + (oa + outroLen).toFixed(4) + ',setpts=PTS-STARTPTS,fps=' + FPS + ',format=rgb24,boxblur=10:1,eq=brightness=-0.3,' +
  "drawtext=fontfile=" + FONT + ":text='PopCap Arcade':fontsize=128:fontcolor=white:x=(w-tw)/2:y=h/2-130:alpha='" + fadeText(0.1, outroLen + 1, 0.4) + "'," +
  "drawtext=fontfile=" + FONT_LIGHT + ":text='puigru.github.io/popcap':fontsize=54:fontcolor=white@0.9:x=(w-tw)/2:y=h/2+40:alpha='" + fadeText(P, outroLen + 1, 0.4) + "'," +
  "fade=t=out:st=" + (outroLen - 0.9).toFixed(3) + ':d=0.9,format=yuv420p[v_outro]');
filters.push('[v_intro]' + SEGMENTS.map((_, i) => '[v' + i + ']').join('') + '[v_outro]concat=n=' + (SEGMENTS.length + 2) + ':v=1:a=0[v]');

// the sound: the music, with each game's own sound under it
const gameTracks = SEGMENTS.map((s, i) => {
  filters.push('[' + s.audio + ':a]atrim=' + s.from.toFixed(4) + ':' + (s.from + s.len).toFixed(4) + ',asetpts=PTS-STARTPTS,apad,atrim=0:' + s.len.toFixed(4) + ',afade=t=in:d=0.03,afade=t=out:st=' + (s.len - 0.05).toFixed(3) + ':d=0.05,volume=0.5,adelay=' + Math.round(s.at * 1000) + ':all=1[ga' + i + ']');
  return '[ga' + i + ']';
});
filters.push('[' + music + ':a]aresample=48000,afade=t=in:d=0.2,afade=t=out:st=' + (LENGTH - 2.5) + ':d=2.5[mus]');
filters.push('[mus]' + gameTracks.join('') + 'amix=inputs=' + (gameTracks.length + 1) + ':normalize=0:duration=first,alimiter=limit=0.95,loudnorm=I=-14:TP=-1.5:LRA=11,aresample=48000,atrim=0:' + LENGTH + '[a]');

const args = ['-v', 'error', '-stats', '-y', ...inputs, '-filter_complex', filters.join(';\n'), '-map', '[v]', '-map', '[a]',
  '-c:v', 'libx264', '-preset', 'slow', '-crf', '17', '-profile:v', 'high', '-pix_fmt', 'yuv420p', '-r', String(FPS), '-g', String(FPS),
  '-c:a', 'aac', '-b:a', '256k', '-ar', '48000', '-movflags', '+faststart', '-t', String(LENGTH), OUT];
fs.writeFileSync(path.join(CLIPS, 'edit.txt'), filters.join(';\n') + '\n');
fs.writeFileSync(path.join(CLIPS, 'edit.args.json'), JSON.stringify(args));
run(ffmpeg(), args);
console.log('teaser:', OUT);
