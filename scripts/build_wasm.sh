#!/bin/sh
# Builds the browser engine (can_captur_core -> web/pkg) with the user-level rustup toolchain
# (~/.cargo/bin: the system Rust has no wasm32 standard library). The PATH change is local to this script.
set -e
cd "$(dirname "$0")/.."
PATH="$HOME/.cargo/bin:$PATH" wasm-pack build crates/can_captur_core --target web --release --out-dir ../../web/pkg --no-pack -- --features wasm
ls -la web/pkg
