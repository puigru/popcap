#!/usr/bin/env python3
"""users.dat for the Heavy Weapon scene: the profile of a player part-way
through mission mode (layout found in HeavyWeapon.exe, teaser/re):
  record (0x60 bytes) after one leading byte: name +0x00 (NUL-terminated),
  +0x1c word mission, +0x1e word missions completed, +0x24 dword score,
  +0x28.. words weapon levels (orbs, homing, laser, rockets, flak, thunder, ...),
  +0x42 flags (bit 2: "Disable all hints", which a player this far has ticked)."""
import struct, sys
MISSION, DONE, SCORE = map(int, sys.argv[1:4])
LEVELS = [int(x) for x in sys.argv[4].split(',')]
d = bytearray(open('users-new.dat', 'rb').read())
r = 1
struct.pack_into('<HH', d, r + 0x1c, MISSION, DONE)
struct.pack_into('<I', d, r + 0x24, SCORE)
for i, v in enumerate(LEVELS):
    struct.pack_into('<H', d, r + 0x28 + 2 * i, v)
d[r + 0x42] |= 2
open(sys.argv[5], 'wb').write(d)
