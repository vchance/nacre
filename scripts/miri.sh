#!/usr/bin/env bash
# Runs Miri over ring and nacre-core: nightly on the placement runner (the
# nightly workflow), or on a build box by hand.
#
#   scripts/miri.sh --local [PART]   run in this checkout; PART is one of
#                                    ring, sb, tb or tb I/N (the I-th of N
#                                    shards of the Tree Borrows part: every
#                                    N-th test by name), as the nightly
#                                    workflow's jobs run them; no PART is all
#                                    of them in turn
#   scripts/miri.sh [user@host]      send the committed tree of HEAD to a build
#                                    box and run it there; default: $MIRI_HOST
#
# Needs a nightly toolchain with the miri component, and cargo-nextest. The
# script checks and says what is missing; it installs nothing. MIRI_REMOTE_ENV
# (for example "CARGO_HOME=\$HOME/x/cargo") is put before the commands run on
# a box. The whole run is timed, and each part. MIRI_JOBS is how many tests
# run at once (default: the cores of the host: Miri runs one thread, so a
# process per test is what uses them).
set -euo pipefail

if [[ ${1:-} != --local ]]; then
  host=${1:-${MIRI_HOST:-}}
  if [[ -z $host ]]; then
    echo "miri.sh: name a build box (user@host or MIRI_HOST), or use --local" >&2
    exit 2
  fi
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

part=${2:-all}
shard=${3:-}
case $part in
  all | ring | sb) ;;
  tb) [[ -z $shard || $shard =~ ^[1-9][0-9]*/[1-9][0-9]*$ ]] || { echo "miri.sh: the shard of tb is I/N, not $shard" >&2; exit 2; } ;;
  *) echo "miri.sh: no part $part (all, ring, sb, tb [I/N])" >&2; exit 2 ;;
esac
SECONDS=0
announce() { echo "== miri: $* (at ${SECONDS} s)"; }
jobs=${MIRI_JOBS:-$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN)}
core="cargo +nightly miri nextest run -p nacre-core -j $jobs --no-fail-fast"
# Under Stacked Borrows every reference to the scheduler costs time for each
# lock in it, which is hours over its tests. They run under Tree Borrows, and
# with no data race detector: each is one thread. The modules that drive the
# unsafe code in frames.rs directly, and have the tests with threads (sync,
# world, cores: real threads, which is what the race detector is for), run
# under Stacked Borrows with everything on. world and cores shrink their
# rounds under cfg(miri).
modules='test(/^tests::(elf|frames|mm|object|queue|space|sync|tree|world|cores)::/)'
if [[ $part == all || $part == ring ]]; then
  announce ring
  cargo +nightly miri test -p nacre-ring
fi
if [[ $part == all || $part == sb ]]; then
  announce "nacre-core, Stacked Borrows with the race detector"
  $core -E "$modules"
fi
if [[ $part == all || $part == tb ]]; then
  # The tests of this part take hours in all (a call costs seconds, a check
  # of the whole scheduler more), so a night spreads them over jobs: nextest
  # deals them out in the order of their names, which puts the slow tests that
  # are one walk or one property in parts, and are neighbours by name, on
  # different shards; a hash of the names lumps more.
  partition=()
  if [[ -n $shard ]]; then
    partition=(--partition "count:$shard")
    announce "nacre-core, the rest under Tree Borrows, shard $shard"
  else
    announce "nacre-core, the rest under Tree Borrows"
  fi
  MIRIFLAGS="$MIRIFLAGS -Zmiri-tree-borrows -Zmiri-tree-borrows-no-precise-interior-mut \
    -Zmiri-disable-data-race-detector -Zmiri-disable-weak-memory-emulation" \
    $core -E "not $modules" ${partition[@]+"${partition[@]}"}
fi
announce done
