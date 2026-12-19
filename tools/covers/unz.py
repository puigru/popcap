#!/usr/bin/env python3
# unz.py ARCHIVE.z OUTDIR [pattern]: the "gf" engine archive (Mystery P.I., Vacation Quest):
# u32 count; entries {u32 offset, u32 size, u32 stored, u32 ?, u64 filetime, u32 name chars,
# UTF-16 name padded to an even count}; data after the index, each file raw or LZMA-alone.
import struct, sys, os, lzma, re
d = open(sys.argv[1], 'rb').read()
pat = re.compile(sys.argv[3], re.I) if len(sys.argv) > 3 else None
n, = struct.unpack_from('<I', d, 0)
p = 4; ents = []
for i in range(n):
    off, size, stored, _ = struct.unpack_from('<IIII', d, p); ln, = struct.unpack_from('<I', d, p + 24)
    name = d[p+28:p+28+2*ln].decode('utf-16le')
    p += 28 + 2 * (ln + (ln & 1))
    ents.append((name, off, size, stored))
base = p; k = 0
os.makedirs(sys.argv[2], exist_ok=True)
for name, off, size, stored in ents:
    if pat and not pat.search(name): continue
    blob = d[base+off:base+off+stored]
    if blob[:1] == b'\x5d':
        blob = lzma.LZMADecompressor(format=lzma.FORMAT_ALONE).decompress(blob)
    open(os.path.join(sys.argv[2], name.replace('/', '_').replace('\\', '_')), 'wb').write(blob); k += 1
print(k, 'of', n)

