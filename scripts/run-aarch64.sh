#!/bin/sh
# Usage: [MACHINE=virt|raspi4b] run-aarch64.sh <kernel-elf>. Quit QEMU with
# Ctrl-A then X. The kernel is run as a flat Arm64 Image, as a Raspberry Pi
# loads it. QEMU's raspi4b gives a kernel no device tree, so it is given one
# built from scripts/raspi4b.dts, which needs dtc.
dir=$(cd "$(dirname "$0")" && pwd)
image="$1.img"
python3 "$dir/make-image.py" "$1" "$image" || exit 1
case "${MACHINE:-virt}" in
virt)
    exec qemu-system-aarch64 -machine virt,gic-version=2 -cpu cortex-a76 -smp "${CORES:-4}" -m "${MEM:-128M}" -nographic -kernel "$image"
    ;;
raspi4b)
    dtb="$1.dtb"
    dtc -q -I dts -O dtb -o "$dtb" "$dir/raspi4b.dts" || exit 1
    exec qemu-system-aarch64 -machine raspi4b -smp "${CORES:-4}" -m "${MEM:-2G}" -nographic -kernel "$image" -dtb "$dtb"
    ;;
*)
    echo "MACHINE must be virt or raspi4b" >&2
    exit 1
    ;;
esac
