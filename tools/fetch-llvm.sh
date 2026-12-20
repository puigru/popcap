#!/bin/sh
# Vendor the in-browser LLVM toolchain used by the tier-2 recompiler:
# @yowasp/clang (clang + wasm-ld compiled to WebAssembly, ~100 MB) into
# web/vendor/yowasp-clang, plus gzip copies the server sends to browsers
# (skipped with NOGZIP=1, for static hosts).
set -e
cd "$(dirname "$0")/.."
VERSION=22.0.0-git20695-13
tmp=$(mktemp -d)
(cd "$tmp" && npm pack --silent "@yowasp/clang@$VERSION" >/dev/null && tar xzf yowasp-clang-*.tgz)
mkdir -p web/vendor/yowasp-clang
cp "$tmp"/package/gen/* web/vendor/yowasp-clang/
test -n "$NOGZIP" || for f in web/vendor/yowasp-clang/*.wasm web/vendor/yowasp-clang/*.tar web/vendor/yowasp-clang/*.js; do
  gzip -kf9 "$f"
done
du -sh web/vendor/yowasp-clang
