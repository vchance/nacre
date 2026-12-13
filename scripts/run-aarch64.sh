#!/bin/sh
# Usage: run-aarch64.sh <kernel-elf>. Quit QEMU with Ctrl-A then X.
exec qemu-system-aarch64 -machine virt,gic-version=2 -cpu cortex-a76 -smp "${CORES:-4}" -m "${MEM:-128M}" -nographic -kernel "$1"
