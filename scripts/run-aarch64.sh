#!/bin/sh
# Usage: run-aarch64.sh <kernel-elf>. Quit QEMU with Ctrl-A then X.
exec qemu-system-aarch64 -machine virt -cpu cortex-a76 -m "${MEM:-128M}" -nographic -kernel "$1"
