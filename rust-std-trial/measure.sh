#!/usr/bin/env bash
# The compiler on Linux: peak memory for components of about 75 KB, 1 MB and 5 MB.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
t=$root/rust-std-trial
rustup toolchain install stable --profile minimal --no-self-update
rustup target add --toolchain stable wasm32-wasip2 wasm32-wasip3
(cd "$t/guests" && cargo +stable build -q --release --target wasm32-wasip3)
mkdir -p "$t/in"
cp "$t"/guests/target/wasm32-wasip3/release/w0_guest_{calc,wait}.wasm "$t/in/"
big() { # functions name
    mkdir -p "$t/big/src"; python3 "$t/generate.py" "$1" > "$t/big/src/main.rs"
    (cd "$t/big" && cargo +stable build -q --release --target wasm32-wasip2)
    cp "$t/big/target/wasm32-wasip2/release/big.wasm" "$t/in/$2.wasm"
    ls -l "$t/in/$2.wasm"
}
# Two sizes to find bytes a function, then the two asked for.
big 200 a
big 1200 b
a=$(stat -c %s "$t/in/a.wasm"); b=$(stat -c %s "$t/in/b.wasm")
each=$(( (b - a) / 1000 )); base=$(( a - 200 * each ))
echo "bytes a function: $each, base $base"
big $(( (1048576 - base) / each )) synthetic-1mb
big $(( (5242880 - base) / each )) synthetic-5mb
rm "$t/in/a.wasm" "$t/in/b.wasm"
(cd "$t" && cargo +stable build -q --release --features runtime)
ls -l "$t/target/release/w0-compile"
for f in "$t"/in/*.wasm; do
    echo "=== $(basename "$f"): $(stat -c %s "$f") bytes"
    /usr/bin/time -f "time %es, max RSS %M KiB" "$t/target/release/w0-compile" "$f" /tmp/out.cwasm
done
