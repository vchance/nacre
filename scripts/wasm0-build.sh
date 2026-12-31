#!/usr/bin/env bash
# W0 (docs/plan-wasi-w0.md): the test components, compiled for Pulley, and the Nacre program that holds them.
# For GitHub's runners; never on a person's machine. Prints the folder with `w0`, `calc.cwasm`, `wait.cwasm` last.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/target/wasm0}
mkdir -p "$out"
# The stable that has wasm32-wasip3 (Rust 1.100 and later).
(cd "$root" && rustup toolchain install stable --profile minimal --no-self-update)
rustup target add wasm32-wasip3 x86_64-unknown-none
(cd "$root/wasm0-guests" && cargo build --release --target wasm32-wasip3)
g=$root/wasm0-guests/target/wasm32-wasip3/release
T=""
if [ -x /usr/bin/time ]; then T="/usr/bin/time -f compile:%es,maxRSS:%MKiB"; fi
(cd "$root/wasm0-tools" && cargo build --release -p w0-compile \
  && ls -l target/release/w0-compile >&2 \
  && $T ./target/release/w0-compile "$g/w0_guest_calc.wasm" "$out/calc.cwasm" >&2 \
  && $T ./target/release/w0-compile "$g/w0_guest_wait.wasm" "$out/wait.cwasm" >&2)
(cd "$root/wasm0" && W0_CALC="$out/calc.cwasm" W0_WAIT="$out/wait.cwasm" cargo build --release -p w0-program --target x86_64-unknown-none)
cp "$root/wasm0/target/x86_64-unknown-none/release/w0" "$out/w0"
echo "$out"
