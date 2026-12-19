# Library covers

One 600x900 (2:3) WebP per game in web/covers, the size with the most material:
SteamGridDB grids and Steam's library art are 600x900. tools/covers/spec.mjs lists
the source of every cover:

- a finished cover: Steam's official library art where Steam has it, else a
  SteamGridDB grid without store frames, rating badges or publisher banners;
- a composed cover where no clean one exists: a background from the game's own
  files (or a SteamGridDB hero) cropped to 2:3, with the logo on top. The game
  formats are read by the scripts next to build.mjs: unpak.py (PopCap .pak),
  bbk.py (Retro64 image banks of Cosmic Bugs and Water Bugs), unz.py (gf engine
  .z archives of the later Mystery P.I. games).

    node tools/covers/build.mjs [--only=Key,...]

rebuilds them (ImageMagick, cwebp, ffmpeg, python3) and writes a contact sheet to
/tmp/covers-cache/contact.png. Games are extracted from ../installers when
../games lacks them. SteamGridDB images are fetched from its CDN by path; finding
new ones needs its API (and a key).

