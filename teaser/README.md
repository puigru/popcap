# Teaser

A 45-second teaser for PopCap Arcade, produced entirely in code:

    cd teaser && npm install
    node make.mjs                 # -> teaser/teaser.mp4
    node make.mjs --recapture     # capture every clip again from scratch

Needs Node 24 (JSPI), ffmpeg (or FFMPEG=...) and a headless Chrome (CHROME=...,
else chrome-headless-shell is fetched into .cache/chrome). Installers come from
archive.org (or --installers=DIR), are checked against web/catalog.json and
extracted with our own extractor.

## How it works

- capture.mjs runs a game on the runtime's virtual clock (rt_virtual_clock /
  rt_vframe): guest time advances exactly 1/60 s per video frame however slow
  or busy the machine is, so footage is perfectly smooth and reproduces bit
  for bit (the clip sha256 is logged). The game's own audio is mixed in step.
- A scene (scenes/*.json) is an installer, the forced state and an input
  timeline (lib/timeline.mjs format: clicks, keys, drags, memory pokes,
  calls into the game, marks). Forced state goes through the game itself:
  profiles and registry restored before boot, memory pokes (pointer paths),
  and calls to the game's own routines (rt_call), found by reverse
  engineering each executable (re/pe.py helpers).
- Each scene has a bot (scenes/*/bot.mjs) that reads the game's state from
  memory and plays like a person. capture.mjs --record writes its input into
  scenes/*/moves.input; the clip is then replayed from that file alone.
- grid.mjs flies through the real web app's library in headless Chrome with
  the grid's animation stepped 1/60 s per frame.
- make.mjs analyses the music (lib/beat.mjs: tempo, beat and bar grid, the
  drop), starts the track three bars before its drop, cuts on downbeats and
  places each clip so its highlight lands on a beat with a punch-in.

## The scenes

| Scene | State |
| --- | --- |
| Plants vs. Zombies | Adventure 3-9 (day pool) with the full version: six seeds fit for the level, a lawn built from them, a reasonable sun bank, the final huge wave; the bot collects sun and burns the crowded lane with a Jalapeno |
| Bejeweled 3 | Lightning, started through the game's own start routine; tutorials marked seen in the profile; the bot plays, then a Hypercube meets three Flame Gems |
| Heavy Weapon | Mission 6 from a profile with five missions cleared, the upgrade points spent in the armory; the bot fights the wave |
| Zuma's Revenge | Jungle level 1 from a new profile; the bot clears it with an Ace Time |
