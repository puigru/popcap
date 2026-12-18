import json, collections
def load(p): return {j['installer']: j for j in map(json.loads, open(p))}
rs, py = load('reports/rust/survey-rust.jsonl'), load('reports/rust/survey-python.jsonl')
ver = {v['installer']: v for v in json.load(open('reports/verify.json'))}
kinds = collections.Counter(); diffs = []; files = 0
for name in sorted(py):
    a, b = rs[name], py[name]
    kinds[(a['kind'], b['kind'])] += 1
    if a['kind'] != b['kind']: diffs.append((name, 'kind', a.get('error') or a['kind'], b.get('error') or b['kind'])); continue
    if a['kind'] in ('unsupported', 'error'): continue
    for k in ('game_dir', 'game_exe', 'exe_sha256'):
        if a[k] != b[k]: diffs.append((name, k, a[k], b[k]))
    if a['files'] != b['files']:
        only_a = set(a['files']) - set(b['files']); only_b = set(b['files']) - set(a['files'])
        changed = [f for f in set(a['files']) & set(b['files']) if a['files'][f] != b['files'][f]]
        diffs.append((name, 'files', sorted(only_a)[:3], sorted(only_b)[:3], changed[:3]))
    files += len(a['files'])
    v = ver.get(name)
    if v and v['status'] == 'match' and v['sha256'] != a['exe_sha256']: diffs.append((name, 'launcher-oracle', v['sha256'], a['exe_sha256']))
print(kinds); print('files compared:', files); print('differences:', len(diffs))
for d in diffs[:20]: print(d)
oracle = sum(1 for v in ver.values() if v['status']=='match' and rs[v['installer']]['exe_sha256']==v['sha256'])
print('rust exe == launcher-under-unicorn output for', oracle, 'installers')
idx = json.load(open('reports/rust/tar-index.json'))
tv = {l.split()[5]: int(l.split()[2]) for l in open('/tmp/tarlist.txt')}
print('tar entries', len(idx['entries']), 'sizes match tar tvf:', all(tv[e['name']]==e['size'] for e in idx['entries']) and len(tv)==len(idx['entries']))
pvz = next(e for e in idx['entries'] if e['name']=='PlantsVsZombiesSetup.exe'); print(pvz)
