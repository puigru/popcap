// External programs: ffmpeg (FFMPEG or PATH) and a headless Chrome (CHROME,
// or teaser/.cache/chrome from "npx @puppeteer/browsers install chrome-headless-shell").
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { REPO } from './games.mjs';

export function ffmpeg() {
  return process.env.FFMPEG ?? 'ffmpeg';
}
export function ffprobe() {
  return process.env.FFPROBE ?? (process.env.FFMPEG ? path.join(path.dirname(process.env.FFMPEG), 'ffprobe') : 'ffprobe');
}

export function chrome() {
  if (process.env.CHROME) return process.env.CHROME;
  const root = path.join(REPO, 'teaser/.cache/chrome');
  const find = (d) => {
    if (!fs.existsSync(d)) return null;
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, e.name);
      if (e.isDirectory()) { const r = find(p); if (r) return r; } else if (e.name === 'chrome-headless-shell') return p;
    }
    return null;
  };
  let bin = find(root);
  if (!bin) {
    execFileSync('npx', ['-y', '@puppeteer/browsers', 'install', 'chrome-headless-shell@stable', '--path', root], { stdio: 'inherit' });
    bin = find(root);
  }
  return bin;
}
