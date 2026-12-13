#!/bin/sh
# Usage: run-x86_64.sh <kernel.efi>. Quit QEMU with Ctrl-A then X.
# Also leaves the USB stick layout in target/usb/.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/target/usb/EFI/BOOT"
cp "$1" "$root/target/usb/EFI/BOOT/BOOTX64.EFI"
share=${QEMU_SHARE:-$(brew --prefix qemu)/share/qemu}
exec qemu-system-x86_64 -machine q35 -smp "${CORES:-4}" -m "${MEM:-256M}" -nographic -net none \
    -drive if=pflash,format=raw,readonly=on,file="$share/edk2-x86_64-code.fd" \
    -drive format=raw,file=fat:rw:"$root/target/usb"
