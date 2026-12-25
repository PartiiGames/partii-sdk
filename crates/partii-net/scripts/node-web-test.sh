#!/usr/bin/env bash
# The web driver's socket handling under Node (tests-node/web-socket.mjs): builds partii-net for
# wasm32, runs wasm-bindgen --target nodejs (the CLI version matching Cargo.lock's wasm-bindgen; if
# yours is another, one of its own goes to target/tools, and yours stays as it is), then the test with a scripted WebSocket. Needs node >= 18.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
root=$(cd ../.. && pwd)
ver=$(awk '/^name = "wasm-bindgen"$/{getline; gsub(/version = |"/, ""); print; exit}' "$root/Cargo.lock")
if ! wasm-bindgen --version 2>/dev/null | grep -q " $ver\$"; then
  export PATH="$root/target/tools/bin:$PATH"
  wasm-bindgen --version 2>/dev/null | grep -q " $ver\$" || cargo install wasm-bindgen-cli --version "$ver" --locked --root "$root/target/tools"
fi
rustup target add wasm32-unknown-unknown >/dev/null 2>&1 || true
cargo build -p partii-net --no-default-features --target wasm32-unknown-unknown --lib
out="$root/target/node-web-test"
rm -rf "$out"
wasm-bindgen --target nodejs --out-dir "$out" "$root/target/wasm32-unknown-unknown/debug/partii_net.wasm"
echo "# without a window"
timeout 60 node tests-node/web-socket.mjs "$out"
echo "# with a page's window"
timeout 60 node tests-node/web-socket.mjs "$out" --page
