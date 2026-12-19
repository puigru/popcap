#!/bin/bash
# wine-timeline.sh DIR EXE SECONDS OUT: Wine fps-channel lines and a screenshot each second, with timestamps
dir="$1"; exe="$2"; secs="$3"; out="$4"
mkdir -p "$out"
export DISPLAY=:99
start=$(date +%s.%N)
(cd "$dir" && WINEDEBUG=-all,fps timeout "$secs" wine "$exe" 2>&1 | while IFS= read -r l; do printf '%.2f %s\n' "$(echo "$(date +%s.%N) - $start" | bc)" "$l"; done > "$out/fps.log") &
for i in $(seq 1 "$secs"); do sleep 1; import -window root "$out/shot-$(printf %02d $i).png" 2>/dev/null; done
wait
wineserver -k 2>/dev/null
