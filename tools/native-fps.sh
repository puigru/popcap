#!/bin/bash
# tools/native-fps.sh GAME_DIR EXE [SECONDS]: frames per second of the game
# running natively under Wine on this machine (Xvfb display :99), from Wine's
# "fps" debug channel (presents to the screen), over the last half of the run.
# A baseline for "native speed": compare with run-node.mjs's fps.
dir="$1"; exe="$2"; secs="${3:-30}"
log=$(mktemp)
(cd "$dir" && DISPLAY=${DISPLAY:-:99} WINEDEBUG=-all,fps timeout "$secs" wine "$exe" > "$log" 2>&1)
wineserver -k 2>/dev/null
# "approx N fps" lines of the presenting call, second half of the run
python3 - "$log" <<'EOF'
import re, sys, statistics
lines = [l for l in open(sys.argv[1], errors='replace') if 'approx' in l]
# prefer what reaches the screen: frontbuffer updates (ddraw) or swaps
key = next((k for k in ('ddraw_surface_update_frontbuffer', 'wined3d_cs_exec_present', 'wglSwapBuffers') if any(k in l for l in lines)), None)
v = [float(re.search(r'approx ([0-9.]+)fps', l).group(1)) for l in lines if key and key in l]
v = v[len(v) // 2:]
print(' '.join('%.0f' % x for x in v)); print('native fps: %s (median of %d samples, %s)' % ('%.0f' % statistics.median(v) if v else 'none', len(v), key))
EOF
rm -f "$log" 2>/dev/null || mv "$log" /tmp/

