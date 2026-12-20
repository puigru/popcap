#!/bin/sh
# Assemble the static site for GitHub Pages (or any static host) in dist/:
# web/ with the runtime wasm (build-web.sh) and the LLVM toolchain
# (tools/fetch-llvm.sh) already in place, minus the headless runner, tests and
# the gzip copies only popcap-server negotiates.  Installers come straight from
# archive.org (js/download.js) and sw.js supplies cross-origin isolation.
set -e
cd "$(dirname "$0")/.."
out=${1:-dist}
test -f web/pkg/popcap_web_bg.wasm || { echo "web/pkg missing: run ./build-web.sh" >&2; exit 1; }
test -f web/vendor/yowasp-clang/bundle.js || { echo "web/vendor missing: run tools/fetch-llvm.sh" >&2; exit 1; }
mkdir -p "$out"
find "$out" -mindepth 1 -delete
cp -R web/. "$out"/
find "$out" -name '*.gz' -delete
find "$out/tests" "$out/run-node.mjs" -delete
touch "$out/.nojekyll"
du -sh "$out"
