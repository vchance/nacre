#!/usr/bin/env bash
# Runs Miri over ring and nacre-core on a build box, not on CI runners (owner,
# 2026-12-14). Sends the committed tree of HEAD.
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
  cargo +nightly miri test -p nacre-core -- --test-threads=8
" || status=$?
ssh -o BatchMode=yes "$host" "rm -rf $dir"
exit $status
