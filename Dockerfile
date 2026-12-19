# popcap-web: the static app (wasm runtime, LLVM toolchain for tier 2) and
# the archive.org range proxy, in one image.
#   docker build -t popcap-web . && docker run -p 8080:8080 popcap-web

FROM rust:1-bookworm AS rust
RUN rustup target add wasm32-unknown-unknown \
 && cargo install wasm-bindgen-cli --version 0.2.100 --locked
WORKDIR /src
COPY . .
RUN cargo build -p popcap-server --release \
 && cargo build -p popcap-web --target wasm32-unknown-unknown --release \
 && wasm-bindgen --target web --out-dir web/pkg target/wasm32-unknown-unknown/release/popcap_web.wasm

# the in-browser LLVM toolchain (clang + wasm-ld as WebAssembly) and gzip copies
FROM node:22-bookworm-slim AS llvm
WORKDIR /src
COPY tools/fetch-llvm.sh tools/
RUN sh tools/fetch-llvm.sh

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=rust /src/target/release/popcap-server /usr/local/bin/popcap-server
COPY web web
COPY --from=rust /src/web/pkg web/pkg
COPY --from=llvm /src/web/vendor web/vendor
EXPOSE 8080
USER nobody
CMD ["popcap-server", "web", "8080"]
