#!/bin/sh
# Usage: run-x86_64.sh <kernel.efi>. Quit QEMU with Ctrl-A then X.
# Also leaves the USB stick layout in target/usb/. With DISK=<file> there is a
# virtio-blk disk, which is made if the file is not there, and kept. With NET=1
# there is a virtio-net card on QEMU's user network, where the host is 10.0.2.2.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/target/usb/EFI/BOOT"
cp "$1" "$root/target/usb/EFI/BOOT/BOOTX64.EFI"
share=${QEMU_SHARE:-$(brew --prefix qemu)/share/qemu}
set --
if [ -n "${DISK:-}" ]; then
    [ -e "$DISK" ] || python3 "$root/scripts/test-matrix.py" --make-disk "$DISK"
    set -- -device intel-iommu,intremap=on -drive "if=none,id=disk,format=raw,file=$DISK" \
        -device virtio-blk-pci,drive=disk,disable-legacy=on,iommu_platform=on
fi
if [ -n "${NET:-}" ]; then
    [ -n "${DISK:-}" ] || set -- -device intel-iommu,intremap=on
    # The network service wants a seeded generator, which the plain CPU has not.
    set -- "$@" -cpu max -netdev user,id=n0 \
        -device virtio-net-pci,netdev=n0,disable-legacy=on,iommu_platform=on,romfile=
else
    set -- "$@" -net none
fi
exec qemu-system-x86_64 -machine q35 -smp "${CORES:-4}" -m "${MEM:-256M}" -nographic \
    -drive if=pflash,format=raw,readonly=on,file="$share/edk2-x86_64-code.fd" \
    -drive format=raw,file=fat:rw:"$root/target/usb" "$@"
