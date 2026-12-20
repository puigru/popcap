// Games for the teaser: each scenario names an installer from web/catalog.json.
// The installer comes from a local folder of installers when there is one
// (--installers), else straight from archive.org (the same in-tar URL the
// static web app uses); it is checked against the catalog's sha256 and
// extracted with our own extractor (target/release/popcap extract) into
// teaser/.cache/games/<installer>.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { execFileSync } from 'node:child_process';

export const REPO = path.resolve(new URL('../..', import.meta.url).pathname);
const CATALOG = JSON.parse(fs.readFileSync(path.join(REPO, 'web/catalog.json'), 'utf8'));

export function catalogEntry(installer) {
  const e = CATALOG.installers.find((x) => x.installer === installer);
  if (!e) throw new Error(installer + ' is not in web/catalog.json');
  return e;
}

const sha256 = (buf) => crypto.createHash('sha256').update(buf).digest('hex');

async function installerBytes(entry, installersDir, cacheDir) {
  for (const dir of [installersDir, path.join(cacheDir, 'installers')].filter(Boolean)) {
    const f = path.join(dir, entry.installer);
    if (fs.existsSync(f)) {
      const buf = fs.readFileSync(f);
      if (sha256(buf) === entry.sha256) return buf;
      console.log('ignoring', f, '(checksum differs from the catalog)');
    }
  }
  const url = 'https://archive.org/download/' + CATALOG.item + '/' + CATALOG.tar + '/' + encodeURIComponent(entry.installer);
  console.log('downloading', entry.installer, 'from archive.org (' + (entry.size / 1048576).toFixed(0) + ' MB)');
  const res = await fetch(url);
  if (!res.ok) throw new Error('archive.org answered HTTP ' + res.status + ' for ' + entry.installer);
  const buf = Buffer.from(await res.arrayBuffer());
  if (sha256(buf) !== entry.sha256) throw new Error('checksum mismatch for ' + entry.installer);
  fs.mkdirSync(path.join(cacheDir, 'installers'), { recursive: true });
  fs.writeFileSync(path.join(cacheDir, 'installers', entry.installer), buf);
  return buf;
}

function extractor() {
  const bin = path.join(REPO, 'target/release/popcap');
  if (!fs.existsSync(bin)) execFileSync('cargo', ['build', '--release', '-p', 'popcap-cli'], { cwd: REPO, stdio: 'inherit' });
  return bin;
}

/** The extracted game folder and executable for an installer. */
export async function ensureGame(installer, { cacheDir, installersDir }) {
  const entry = catalogEntry(installer);
  const dir = path.join(cacheDir, 'games', installer.replace(/\.exe$/i, ''));
  if (!fs.existsSync(path.join(dir, '.extracted'))) {
    const buf = await installerBytes(entry, installersDir, cacheDir);
    const tmp = path.join(cacheDir, 'installers', '.extract-' + entry.installer);
    fs.mkdirSync(path.dirname(tmp), { recursive: true });
    if (!fs.existsSync(tmp)) fs.writeFileSync(tmp, buf);
    fs.mkdirSync(dir, { recursive: true });
    execFileSync(extractor(), ['extract', tmp, dir], { stdio: 'inherit' });
    if (path.basename(tmp).startsWith('.extract-')) fs.unlinkSync(tmp);
    fs.writeFileSync(path.join(dir, '.extracted'), entry.sha256 + '\n');
  }
  return { dir, exe: entry.game_exe, entry };
}
