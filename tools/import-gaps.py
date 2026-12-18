"""Which imported Win32 functions do the surveyed games use that the runtime
does not implement?  Static view: imports of every .exe/.dll in the extracted
game folders vs. names registered in crates/emu/src (r.sync/asynch/cdecl).

    python tools/import-gaps.py /tmp/compat > reports/import-gaps.txt
"""
import collections, glob, os, re, sys
import pefile

root = os.path.join(os.path.dirname(__file__), '..', 'crates', 'emu', 'src')
implemented = set()
for f in glob.glob(root + '/**/*.rs', recursive=True):
    src = open(f, encoding='utf8').read()
    implemented |= set(re.findall(r'\(\s*(?:[A-Z]+|"[A-Z0-9.]+"|dll|ole|oa|sh|shf|s|inet|ws|acm|ver|C|K|U|M|A)\s*,\s*"([A-Za-z_0-9@?$]+)"', src))
    implemented |= set(re.findall(r'\("([A-Za-z_0-9]+)",\s*\d+\)', src))  # name tables
    implemented |= set(re.findall(r'alias\([^,]+,\s*"([A-Za-z0-9_]+)"', src))
    for n in re.findall(r'reg!\("([A-Za-z]+)"', src):  # A/W pairs
        implemented |= {n + 'A', n + 'W'}

missing = collections.defaultdict(set)
for path in glob.glob(sys.argv[1] + '/*/*.exe') + glob.glob(sys.argv[1] + '/*/*.dll'):
    game = path.split('/')[-2]
    if game.endswith('-frames') or game == 'games':
        continue
    # the game, not its (un)installer stubs
    # ...and not the ad/layout helpers the games never load
    if re.search(r'uninst|install|^popcap|DynamicContentLib|XLayout|steam_api', os.path.basename(path), re.I):
        continue
    try:
        pe = pefile.PE(path, fast_load=True)
        pe.parse_data_directories(directories=[pefile.DIRECTORY_ENTRY['IMAGE_DIRECTORY_ENTRY_IMPORT']])
    except Exception:
        continue
    for d in getattr(pe, 'DIRECTORY_ENTRY_IMPORT', []):
        dll = d.dll.decode(errors='replace').upper()
        if dll.startswith('D3D') or dll in ('DDRAW.DLL', 'DSOUND.DLL'):
            continue
        for imp in d.imports:
            if imp.name and imp.name.decode() not in implemented:
                missing[(dll, imp.name.decode())].add(game)

for (dll, name), games in sorted(missing.items(), key=lambda kv: (-len(kv[1]), kv[0])):
    print(f'{len(games):3d}  {dll:14s} {name:36s} {" ".join(sorted(games))[:120]}')
