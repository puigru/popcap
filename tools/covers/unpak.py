#!/usr/bin/env python3
# unpak.py PAK OUTDIR: PopCap .pak (every byte XOR 0xF7; magic C0 4A C0 BA, version,
# then entries: flags (0x80 = end), name length, name, size, FILETIME; then the data)
import sys, os, struct
data = bytes(b ^ 0xF7 for b in open(sys.argv[1], 'rb').read())
assert data[:4] == b'\xc0\x4a\xc0\xba', data[:4]
p = 8
entries = []
while True:
    flags = data[p]; p += 1
    if flags & 0x80: break
    n = data[p]; p += 1
    name = data[p:p+n].decode('latin1'); p += n
    size, = struct.unpack_from('<I', data, p); p += 4 + 8
    entries.append((name, size))
for name, size in entries:
    out = os.path.join(sys.argv[2], name.replace('\\', '/'))
    os.makedirs(os.path.dirname(out), exist_ok=True)
    open(out, 'wb').write(data[p:p+size]); p += size
print(len(entries), 'files')

