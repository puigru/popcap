#!/bin/sh
# tools/bisect-run.sh TRACE OUTDIR  ->  prints "planted" or "not planted"
# Plays PvZ to level 1-1, picks the seed packet and plants it; a planted
# peashooter costs 100 sun, which changes the pixels of the sun counter.
# Games are extracted next to the checkout (../games); RUN_ARGS adds runner
# options (RUN_ARGS=--notail=1 for Safari's bounded-stack code).
cd "$(dirname "$0")/.."
mkdir -p "$2"
timeout 200 node web/run-node.mjs '../games/Plants vs. Zombies' PlantsVsZombies.exe --seconds=70 --out="$2" --frames=100 \
  --trace="$1" --clicks='16,590,130;27,283,390;34,568,126;62,112,40,300;66,250,320' --keys='23,Codex' $RUN_ARGS > "$2.log" 2>&1
node -e '
const fs = require("fs"); const d = process.argv[1];
const f = fs.readdirSync(d).filter(x => x.endsWith(".bgra")).sort();
const meta = JSON.parse(fs.readFileSync(d + "/frame.meta"));
const crop = (n) => { const b = fs.readFileSync(d + "/" + n); let s = 0; for (let y = 62; y < 80; y++) for (let x = 25; x < 75; x++) s += b[y * meta.pitch + x * 4]; return s; };
// reference: the frame shown shortly before the planting click at 62 s of 70 s
const num = (x) => Number(x.match(/\d+/)[0]);
const last = num(f[f.length - 1]);
const first = f.find(x => num(x) >= last * 58 / 70);
console.log(f.length > 1 && crop(f[f.length - 1]) !== crop(first) ? "planted" : "not planted");
' "$2"
