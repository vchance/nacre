#!/usr/bin/env bash
# The WebAssembly runner's test programs (docs/design-wasm-programs.md, part 2a), for GitHub's runners and never for a person's
# machine: the probe component compiled for Pulley, and the programs `w1` and `w1-smash` that hold it, for x86-64.
# Prints the folder with `w1`, `w1-smash`, `w2`, `wasm-run` (part 3) and the compiled components last. WASM_LOCK=update lets cargo write wasm/Cargo.lock (only for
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
# The core module of W2 (WASI 0.1), for the other target.
(cd "$root/wasm-guests" && cargo build --locked --release --target wasm32-wasip1 -p w2-guest-wasi1)
g1=$root/wasm-guests/target/wasm32-wasip1/release
(cd "$root/wasm-tools" && rustup toolchain install --no-self-update && cargo build --locked --release -p nacre-wasm-compile \
  && ./target/release/nacre-wasm-compile "$g/w1_guest_probe.wasm" "$out/probe.cwasm" >&2 \
  && ./target/release/nacre-wasm-compile "$g/w2-guest-cli.wasm" "$out/cli.cwasm" >&2 \
  && ./target/release/nacre-wasm-compile "$g/w3-guest-tool.wasm" "$out/tool.cwasm" >&2 \
  && ./target/release/nacre-wasm-compile "$g1/w2-guest-wasi1.wasm" "$out/wasi1.cwasm" >&2 \
  && ./target/release/nacre-wasm-compile "$g1/w2-guest-wasi1-bad.wasm" "$out/wasi1-bad.cwasm" >&2)
# The official WASI test suite (scripts/wasi-testsuite.py: a pinned commit, every file checked by its SHA-256), when WASI_SUITE=1 (the part
# that runs x86-full-wasm-testsuite): each module compiled like the others, into $out/suite/{assemblyscript,c,rust}/NAME.cwasm beside its NAME.json and
# the folder the tests are given. A module the compiler does not take leaves NAME.refused with what it said, and the boot says so.
if [ "${WASI_SUITE:-}" = 1 ]; then
  fetched=$(mktemp -d)
  # A download that fails, or a file that is not the one in the table, must not take the other boots of this part with it: the suite is then
  # left out, and only its boot is red, with the reason (`testsuite_cases` finds no `suite/`).
  if ! python3 "$root/scripts/wasi-testsuite.py" fetch "$fetched" >&2; then
    echo "::error::the official WASI test suite could not be fetched and checked; its boot will say so" >&2
    fetched=
  fi
  for lang in $([ -n "$fetched" ] && echo assemblyscript c rust); do
    from=$fetched/$lang/testsuite/wasm32-wasip1
    mkdir -p "$out/suite/$lang"
    for module in "$from"/*.wasm; do
      name=$(basename "$module" .wasm)
      if ! (cd "$root/wasm-tools" && ./target/release/nacre-wasm-compile "$module" "$out/suite/$lang/$name.cwasm") > "$out/suite/$lang/$name.refused" 2>&1; then
        rm -f "$out/suite/$lang/$name.cwasm"
      else
        rm -f "$out/suite/$lang/$name.refused"
      fi
      if [ -f "$from/$name.json" ]; then cp "$from/$name.json" "$out/suite/$lang/$name.json"; fi
    done
  done
  if [ -n "$fetched" ]; then
    cp -r "$fetched/c/testsuite/wasm32-wasip1/fs-tests.dir" "$out/suite/fs-tests.dir"
    cp -r "$fetched/rust/testsuite/wasm32-wasip1/fs-tests.dir" "$out/suite/rust-fs-tests.dir"
    rm -rf "$fetched"
  fi
fi
# Known tools (scripts/known-tools.py: crates of other people, pinned by SHA-256 and built unchanged with their own lock), when WASM_TOOLS=1
# (the part that runs x86-full-wasm-tools): each built for wasm32-wasip1 and compiled like the others into $out/tools/NAME.cwasm. A tool that does not
# build or compile leaves NAME.refused with what was said, and the boot says so; a download that fails leaves `tools/` out.
# The licence texts of a known tool and of the crates it was built with, into $out/tools/NAME.notices: the licence files of the crate itself, and of each
# crate in its Cargo.lock that comes from a registry (as `cargo install` unpacked it), and the names of those that had none. Best effort here; the
# stick's script (scripts/stick-programs.py) ends the run if the tool's own text is not there.
tool_notices() {
  local name="$1" dir="$2" out="$3" home="${CARGO_HOME:-$HOME/.cargo}" n v d f found=0 seen=0 lacking="" unused=""
  {
    echo "Licence texts of $name and of the crates that its compiled program was built from (made by scripts/wasm-build.sh)."
    echo "The crate: $dir"
    for f in "$dir"/LICENSE* "$dir"/COPYING* "$dir"/NOTICE*; do
      [ -f "$f" ] || continue
      echo; echo "===== $name: $(basename "$f") ====="; cat "$f"
    done
    while read -r n v; do
      found=0; seen=0
      for d in "$home"/registry/src/*/"$n-$v"; do
        [ -d "$d" ] || continue
        seen=1
        for f in "$d"/LICENSE* "$d"/LICENCE* "$d"/COPYING* "$d"/NOTICE* "$d"/UNLICENSE*; do
          [ -f "$f" ] || continue
          found=1
          echo; echo "===== $n $v: $(basename "$f") ====="; cat "$f"
        done
      done
      if [ "$seen" = 0 ]; then unused="$unused $n-$v"; elif [ "$found" = 0 ]; then lacking="$lacking $n-$v"; fi
    done < <(awk '/^name = /{gsub(/"/,"",$3);n=$3} /^version = /{gsub(/"/,"",$3);v=$3} /^source = "registry/{print n, v}' "$dir/Cargo.lock")
    echo; echo "===== crates used here whose package holds no licence file: ${lacking:- none} ====="
    echo "===== crates of Cargo.lock not unpacked for this build (other targets, not in the program): ${unused:- none} ====="
  } > "$out"
}
if [ "${WASM_TOOLS:-}" = 1 ]; then
  made=$(mktemp -d)
  if python3 "$root/scripts/known-tools.py" fetch "$made/src" > "$made/list"; then
    mkdir -p "$out/tools"
    while read -r name dir flags; do
      # `$flags` is empty or words.
      if (cd "$root/wasm-guests" && CARGO_TARGET_DIR="$made/target" cargo install --locked --path "$dir" --root "$made/$name" --target wasm32-wasip1 $flags \
          && cd "$root/wasm-tools" && ./target/release/nacre-wasm-compile "$made/$name/bin/$name.wasm" "$out/tools/$name.cwasm") < /dev/null > "$out/tools/$name.refused" 2>&1; then
        rm -f "$out/tools/$name.refused"
        cp "$made/$name/bin/$name.wasm" "$out/tools/$name.wasm"
        tool_notices "$name" "$dir" "$out/tools/$name.notices"
        echo "known tool $name: $(wc -c < "$made/$name/bin/$name.wasm") bytes -> $(wc -c < "$out/tools/$name.cwasm") bytes" >&2
      else
        echo "known tool $name was not built: $(tail -n 5 "$out/tools/$name.refused")" >&2
        rm -f "$out/tools/$name.cwasm"
      fi
    done < "$made/list"
  else
    echo "::error::the known tools could not be fetched and checked; their boot will say so" >&2
  fi
  rm -rf "$made"
fi
(cd "$root/wasm" && rustup toolchain install --no-self-update)
# `$locked` is empty or one word.
for bin in w1 w1-smash w2 wasm-run; do
  (cd "$root/wasm" && W1_PROBE="$out/probe.cwasm" W2_CLI="$out/cli.cwasm" cargo rustc $locked --offline --release --target x86_64-unknown-none -p nacre-wasm-runner --bin "$bin" \
    -- "-Clink-arg=-T$root/user/user.ld")
  # The program the shell reads has no symbols (they are most of a megabyte, and nothing loads them). A copy with them stays beside it,
  # `$bin.sym`, so that an address of a crash can be looked up: `addr2line -f -C -e $bin.sym ADDRESS`.
  cp "$root/wasm/target/x86_64-unknown-none/release/$bin" "$out/$bin.sym"
  strip --strip-all -o "$out/$bin" "$out/$bin.sym"
done
echo "$out"
