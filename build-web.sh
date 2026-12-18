#!/bin/sh
# Build the runtime wasm and its wasm-bindgen glue into web/pkg.
set -e
cd "$(dirname "$0")"
cargo build -p popcap-web --target wasm32-unknown-unknown --release
~/.cargo/bin/wasm-bindgen --target web --out-dir web/pkg target/wasm32-unknown-unknown/release/popcap_web.wasm
