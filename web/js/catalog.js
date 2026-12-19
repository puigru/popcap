// Catalog helpers shared by the library and tools: installers of one game
// are grouped by their name before "Setup" (or a "_date" suffix).

export const LANGS = { de: 'Deutsch', en: 'English', es: 'Español', fr: 'Français', it: 'Italiano' };

export const groupKey = (e) => e.installer.replace(/(Setup.*|_\d.*)\.exe$/i, '');

// "Standard", a language, a build date or a build number
export function variantLabel(installer) {
  const tail = installer.replace(/\.exe$/i, '').replace(/^.*?Setup/i, '').replace(/^[^_-]*?(?=_\d)/, '');
  let m;
  if (!tail) return 'Standard';
  if ((m = tail.match(/^-(\w\w)$/)) && LANGS[m[1]]) return LANGS[m[1]];
  if ((m = tail.match(/^_(\d{4})(\d\d)(\d\d)(?:_(.*))?$/))) return m[1] + '-' + m[2] + '-' + m[3] + (m[4] ? ' ' + m[4].replace(/_/g, ' ') : '');
  if ((m = tail.match(/^_(\d+)_(\d+)$/))) return 'Build ' + m[1] + '.' + m[2];
  return tail.replace(/^[_-]/, '').replace(/_/g, ' ');
}

// [{ key, title, variants }] by title; the plain installer first, then English
export function groupCatalog(entries) {
  const groups = new Map();
  for (const e of entries) {
    const k = groupKey(e);
    if (!groups.has(k)) groups.set(k, []);
    groups.get(k).push(e);
  }
  const out = [];
  for (const [key, variants] of groups) {
    const rank = (e) => (/Setup\.exe$/i.test(e.installer) ? 0 : /-en\.exe$/i.test(e.installer) ? 1 : 2);
    variants.sort((a, b) => rank(a) - rank(b) || variantLabel(a.installer).localeCompare(variantLabel(b.installer)));
    out.push({ key, title: variants[0].game_dir, variants });
  }
  return out.sort((a, b) => a.title.localeCompare(b.title));
}

