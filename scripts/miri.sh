#!/usr/bin/env bash
# Runs Miri over ring and nacre-core on a build box, not on CI runners (owner,
# 2026-12-14). Sends the committed tree of HEAD. The box needs cargo-nextest.
#
#   scripts/miri.sh [user@host]      default: $MIRI_HOST, or vchance@gmktec
set -euo pipefail
host=${1:-${MIRI_HOST:-vchance@gmktec}}
cd "$(git rev-parse --show-toplevel)"
dir="nacre-miri-$(git rev-parse --short HEAD)"
ssh -o BatchMode=yes "$host" "mkdir $dir"
git archive HEAD | ssh -o BatchMode=yes "$host" "tar -x -C $dir"
status=0
ssh -o BatchMode=yes -o ServerAliveInterval=60 "$host" "
  set -e
  export PATH=\$HOME/.cargo/bin:\$PATH PROPTEST_CASES=2
  export MIRIFLAGS='-Zmiri-disable-isolation -Zmiri-ignore-leaks'
  cd $dir
  cargo +nightly miri test -p ring
  # Miri runs on one thread, so only a process per test uses the other cores.
  core='cargo +nightly miri nextest run -p nacre-core -j 8 --no-fail-fast'
  # Under Stacked Borrows every reference to the scheduler costs time for each
  # lock in it, which is hours over its tests. They run under Tree Borrows, and
  # with no data race detector: each is one thread. The modules that drive the
  # unsafe code in frames.rs directly, and have the tests with threads, run
  # under Stacked Borrows with everything on.
  modules='test(/^tests::(elf|frames|mm|object|queue|space|sync|tree)::/)'
  \$core -E \"\$modules\"
  MIRIFLAGS=\"\$MIRIFLAGS -Zmiri-tree-borrows -Zmiri-tree-borrows-no-precise-interior-mut\
    -Zmiri-disable-data-race-detector -Zmiri-disable-weak-memory-emulation\" \
    \$core -E \"not \$modules\"
" || status=$?
ssh -o BatchMode=yes "$host" "rm -rf $dir"
exit $status
