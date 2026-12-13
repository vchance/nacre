#!/usr/bin/env python3
"""Turns the kernel's ELF into a flat Arm64 Linux Image: what QEMU's -kernel takes
for `raspi4b` and `virt`, and what a Raspberry Pi loads as kernel8.img.

Usage: scripts/make-image.py <kernel-elf> <image-out>

The kernel is linked at address 0 as one loadable segment that starts with the
Image header, so the file is that segment's bytes. The zeroed part (.bss and the
stacks) is not in the file; the header tells the loader how much memory to leave.
"""

import struct
import sys


def main():
    source, target = sys.argv[1:3]
    with open(source, "rb") as f:
        elf = f.read()
    if elf[:4] != b"\x7fELF" or elf[4] != 2:
        sys.exit(f"{source}: not a 64-bit ELF file")
    phoff, = struct.unpack_from("<Q", elf, 32)
    phentsize, phnum = struct.unpack_from("<HH", elf, 54)
    segments = []
    for i in range(phnum):
        kind, _flags, offset, vaddr, _paddr, filesz, memsz, _align = struct.unpack_from(
            "<IIQQQQQQ", elf, phoff + i * phentsize)
        if kind == 1:
            segments.append((vaddr, offset, filesz, memsz))
    if len(segments) != 1 or segments[0][0] != 0:
        sys.exit(f"{source}: expected one loadable segment at address 0, got {segments}")
    _, offset, filesz, memsz = segments[0]
    image = elf[offset:offset + filesz]
    if image[56:60] != b"ARM\x64":
        sys.exit(f"{source}: no Arm64 Image header at the start")
    size, = struct.unpack_from("<Q", image, 16)
    if size < memsz:
        sys.exit(f"{source}: header says {size} bytes, the kernel needs {memsz}")
    with open(target, "wb") as f:
        f.write(image)


main()
