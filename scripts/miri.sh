#!/usr/bin/env bash
# Runs Miri over ring and nacre-core. Miri never runs on Ubicloud or
# GitHub-hosted runners (owner rule, 2026-12-14): only on the self-hosted
# `nacre-gmktec` runner (nightly workflow) or on a build box by hand.
#
#   scripts/miri.sh --local          run in this checkout (what the nightly does)
#   scripts/miri.sh [user@host]      send the committed tree of HEAD to a build
#                                    box and run it there; default: $MIRI_HOST,
#                                    or vchance@gmktec
#
# Needs a nightly toolchain with the miri component, and cargo-nextest. The
# script checks and says what is missing; it installs nothing. MIRI_REMOTE_ENV
# (for example "CARGO_HOME=\$HOME/x/cargo") is put before the commands run on
# a box. The whole run is timed, and each part.
set -euo pipefail

if [[ ${1:-} != --local ]]; then
  host=${1:-${MIRI_HOST:-vchance@gmktec}}
  cd "$(git rev-parse --show-toplevel)"
  dir="nacre-miri-$(git rev-parse --short HEAD)"
  ssh -o BatchMode=yes "$host" "mkdir $dir"
  git archive HEAD | ssh -o BatchMode=yes "$host" "tar -x -C $dir"
  status=0
  ssh -o BatchMode=yes -o ServerAliveInterval=60 "$host" \
    "cd $dir && export PATH=\$HOME/.cargo/bin:\$PATH ${MIRI_REMOTE_ENV:-} && scripts/miri.sh --local" || status=$?
  ssh -o BatchMode=yes "$host" "rm -rf $dir"
  exit $status
fi

cd "$(dirname "$0")/.."
export PROPTEST_CASES=${PROPTEST_CASES:-2}
export MIRIFLAGS='-Zmiri-disable-isolation -Zmiri-ignore-leaks'

if ! cargo +nightly miri --version >/dev/null 2>&1; then
  echo "miri.sh: no nightly toolchain with Miri (rustup toolchain install nightly --profile minimal -c miri,rust-src)" >&2
  exit 2
fi
if ! cargo nextest --version >/dev/null 2>&1; then
  echo "miri.sh: cargo-nextest is missing (cargo install cargo-nextest --locked)" >&2
  exit 2
fi

SECONDS=0
part() { echo "== miri: $* (at ${SECONDS} s)"; }
part ring
cargo +nightly miri test -p ring
# Miri runs on one thread, so only a process per test uses the other cores.
core='cargo +nightly miri nextest run -p nacre-core -j 8 --no-fail-fast'
# Under Stacked Borrows every reference to the scheduler costs time for each
# lock in it, which is hours over its tests. They run under Tree Borrows, and
# with no data race detector: each is one thread. The modules that drive the
# unsafe code in frames.rs directly, and have the tests with threads (sync,
# world, cores: real threads, which is what the race detector is for), run
# under Stacked Borrows with everything on. world and cores shrink their
# rounds under cfg(miri).
modules='test(/^tests::(elf|frames|mm|object|queue|space|sync|tree|world|cores)::/)'
part "nacre-core, Stacked Borrows with the race detector"
$core -E "$modules"
part "nacre-core, the rest under Tree Borrows"
MIRIFLAGS="$MIRIFLAGS -Zmiri-tree-borrows -Zmiri-tree-borrows-no-precise-interior-mut \
  -Zmiri-disable-data-race-detector -Zmiri-disable-weak-memory-emulation" \
  $core -E "not $modules"
part "done"
