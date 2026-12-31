#!/usr/bin/env bash
# The WebAssembly runner's test programs (docs/design-wasm-programs.md, part 2a), for GitHub's runners and never for a person's
# machine: the probe component compiled for Pulley, and the programs `w1` and `w1-smash` that hold it, for x86-64.
# Prints the folder with `w1`, `w1-smash`, `w2` and the compiled components last. WASM_LOCK=update lets cargo write wasm/Cargo.lock (only for
# the run that makes it; every other build is --locked).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
out=${1:-$root/target/wasm-build}
mkdir -p "$out"
locked=--locked
if [ "${WASM_LOCK:-}" = update ]; then locked=; fi
# The compilers are named in wasm-guests/rust-toolchain.toml and wasm-tools/rust-toolchain.toml (1.101.0, which has wasm32-wasip3),
# and the crates in their lock files: every build here is --locked. The runner uses the compiler of wasm/.
(cd "$root/wasm-guests" && rustup toolchain install --no-self-update && cargo build --locked --release --target wasm32-wasip3)
g=$root/wasm-guests/target/wasm32-wasip3/release
(cd "$root/wasm-tools" && rustup toolchain install --no-self-update && cargo build --locked --release -p nacre-wasm-compile \
  && ./target/release/nacre-wasm-compile "$g/w1_guest_probe.wasm" "$out/probe.cwasm" >&2 \
  && ./target/release/nacre-wasm-compile "$g/w2-guest-cli.wasm" "$out/cli.cwasm" >&2)
(cd "$root/wasm" && rustup toolchain install --no-self-update)
# `$locked` is empty or one word.
for bin in w1 w1-smash w2; do
  (cd "$root/wasm" && W1_PROBE="$out/probe.cwasm" W2_CLI="$out/cli.cwasm" cargo rustc $locked --offline --release --target x86_64-unknown-none -p nacre-wasm-runner --bin "$bin" \
    -- "-Clink-arg=-T$root/user/user.ld")
  cp "$root/wasm/target/x86_64-unknown-none/release/$bin" "$out/$bin"
done
# TEMPORARY, to compare the speed of two builds in one boot (part 2c): `w2-o3` is `w2` with the engine at opt-level 3 throughout.
(cd "$root/wasm" && W1_PROBE="$out/probe.cwasm" W2_CLI="$out/cli.cwasm" CARGO_TARGET_DIR="$root/wasm/target/o3" cargo rustc $locked --offline --release --target x86_64-unknown-none -p nacre-wasm-runner --bin w2 \
  --config 'profile.release.opt-level=3' -- "-Clink-arg=-T$root/user/user.ld")
cp "$root/wasm/target/o3/x86_64-unknown-none/release/w2" "$out/w2-o3"
echo "$out"
