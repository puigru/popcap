#!/usr/bin/env python3
# bbk.py BBK OUTDIR [minpixels]: Retro64 image bank (Cosmic Bugs, Water Bugs): an XML
# index of images in the .dat next to it (32-bit BGRA, or 8-bit with a PALETTE), to PNGs.
import sys, os, re, subprocess
bbk, out = sys.argv[1], sys.argv[2]
minpx = int(sys.argv[3]) if len(sys.argv) > 3 else 0
x = open(bbk, encoding='latin1').read()
dat = open(os.path.join(os.path.dirname(bbk), re.search(r'datafile="([^"]+)"', x).group(1)), 'rb').read()
pals = {}
for m in re.finditer(r'<PALETTE( [^>]*)>(.*?)</PALETTE>', x, re.S):
    num = re.search(r'(?:number|index|id)="(\d+)"', m.group(1))
    vals = [int(v) for v in m.group(2).split()]
    pals[int(num.group(1)) if num else len(pals)] = vals
os.makedirs(out, exist_ok=True)
n = 0
for m in re.finditer(r'<IMAGE ([^>]*)/>', x):
    a = dict(re.findall(r'(\w+)="([^"]*)"', m.group(1)))
    w, h, p, bpp = int(a['width']), int(a['height']), int(a['pitch']), int(a['bpp'])
    if w * h < minpx: continue
    raw = dat[int(a['dataOffset']):int(a['dataOffset']) + int(a['dataSize'])]
    if bpp == 24:
        rgba = bytearray()
        for y in range(h):
            row = raw[y * p:y * p + w * 3]
            for i in range(0, len(row), 3):
                rgba += bytes((row[i + 2], row[i + 1], row[i]))
        mode = 'rgb'
    elif bpp == 32:
        rgba = bytearray()
        for y in range(h):
            row = raw[y * p:y * p + w * 4]
            for i in range(0, len(row), 4):
                rgba += bytes((row[i + 2], row[i + 1], row[i], row[i + 3]))
        mode = 'rgba'
    else:
        pal = pals[int(a['paletteNumber'])]
        rgba = bytearray()
        for y in range(h):
            for c in raw[y * p:y * p + w]:
                rgba += bytes(pal[3 * c:3 * c + 3])
        mode = 'rgb'
    subprocess.run(['convert', '-size', f'{w}x{h}', '-depth', '8', f'{mode}:-', os.path.join(out, a['name'] + '.png')], input=bytes(rgba), check=True)
    n += 1
print(n, 'images')

