#!/usr/bin/env python3
"""Boots the kernel in a matrix of simulated machines and checks what it prints.

Usage: scripts/test-matrix.py [--repeat N] [--jobs N] [--only SUBSTRING] [--no-build]
       [--kills N] [--service-kills N] [--seed N]

`--only =NAME` is the one machine of that whole name, where others' names
contain it.

x86 boots the way a PC boots a USB stick: UEFI firmware, a USB controller, and
a GPT disk image whose EFI system partition holds EFI/BOOT/BOOTX64.EFI. Logs go
to target/matrix/<name>.log. Machines marked "not yet supported" are run to see
how they fail; their failure does not fail the matrix.

Each machine is also booted with the kernel built with the shell, and typed at
through its serial port (`SCRIPT`).

Some PCs are typed at through QEMU's PS/2 keyboard instead (the monitor's
`sendkey`), and one of them has no serial port: its screen is read back from a
`screendump` with the kernel's own font.

Runs on macOS and Linux; on a Mac it boots nothing unless NACRE_MAC_BOOTS=allowed
is set, because boots run on GitHub (daily.yml). The stick image is written in Python (GPT and FAT32),
so no disk tool is needed. Machines that use Apple's hypervisor (hvf) run only
on macOS; everything else runs under TCG. Needs qemu-system-x86_64,
qemu-system-aarch64, dtc, and the edk2 firmware (see `firmware`).

The guests running at once never have more cores between them than the host
has (os.cpu_count()): QEMU's cores are host threads, and an oversubscribed host
pauses them for milliseconds, so timing checks fail without the kernel being
wrong. A machine with more cores than the whole host is left out.

--ci, for a CI runner, runs those too, one alone, because they are the only test
of large core counts. It marks them, and machines of 6 GiB of RAM or more,
non-gating: they are reported but do not fail the run (owner decision,
2026-12-16). A machine that fails only a timing check is booted again alone,
once.
"""

import argparse
import binascii
import calendar
import concurrent.futures
import contextlib
import errno
import functools
import hashlib
import glob
import importlib.util
import itertools
import json
import os
import random
import re
import runpy
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid

# Fewest of 3003 calls that must take the same-core fast path on a one-core
# machine; --ci (TCG on Linux) lowers it, see its use.
FAST_PATH_FLOOR = 2700

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target", "matrix")
ARM_TARGET = "aarch64-unknown-none-softfloat"
X86_TARGET = "x86_64-unknown-uefi"
ARM_KERNEL = os.path.join(ROOT, "target", ARM_TARGET, "debug", "kernel")
ARM_KERNEL_RELEASE = os.path.join(ROOT, "target", ARM_TARGET, "release", "kernel")
# The flat Arm64 Image made from it, which is what the Arm machines load.
ARM_IMAGE = os.path.join(OUT, "kernel.img")
ARM_IMAGE_RELEASE = os.path.join(OUT, "kernel-release.img")
# QEMU's raspi4b passes only legacy ATAGS, so it is given a device tree.
RASPI_DTB = os.path.join(OUT, "raspi4b.dtb")
X86_KERNEL = os.path.join(ROOT, "target", X86_TARGET, "debug", "kernel.efi")
X86_KERNEL_RELEASE = os.path.join(ROOT, "target", X86_TARGET, "release", "kernel.efi")
STICK = os.path.join(OUT, "stick.img")
STICK_RELEASE = os.path.join(OUT, "stick-release.img")
# The same kernel beside a boot options file that names the test device as a
# trusted-DMA device (docs/iommu.md).
STICK_TRUSTED = os.path.join(OUT, "stick-trusted.img")
# Where the machines that have QEMU's `edu` device put it, and the options.
EDU = "edu,addr=0x10"
EDU_ADDRESS = "0000:00:10.0"
# The same device behind a PCI Express root port (docs/design-nvme.md K1, K2),
# on the bus the firmware numbers first. The port's slot is not hot-plug
# capable: the rule refuses what is behind one that is.
EDU_BEHIND_PORT = ("pcie-root-port,id=rp,chassis=1,addr=0x1c.0,hotplug=off", "edu,bus=rp")
EDU_BEHIND_PORT_ADDRESS = "0000:01:00.0"
TRUSTED_OPTIONS = f"# the test device, on a machine with no IOMMU\ntrusted-dma={EDU_ADDRESS}\n".encode()
# And one that hands out a virtio device with it, at 00:12.0.
STICK_VIRTIO_TRUSTED = os.path.join(OUT, "stick-virtio-trusted.img")
VIRTIO_TRUSTED_OPTIONS = f"trusted-dma={EDU_ADDRESS},0000:00:12.0\n".encode()
# The same kernel beside an options file that turns shared groups off, and one
# too long to be read whole, which turns them off too.
STICK_UNSHARED = os.path.join(OUT, "stick-unshared.img")
UNSHARED_OPTIONS = b"shared-groups=off\n"
STICK_CUT = os.path.join(OUT, "stick-cut.img")
STICK_PORTS_OFF = os.path.join(OUT, "stick-ports-off.img")
CUT_OPTIONS = b"# a file longer than the kernel reads\n" * 40
# The kernels built with the shell, in a target directory of their own, and
# what is made from them.
SHELL_TARGET = os.path.join(ROOT, "target", "shell")


def shell_file(path):
    """The file a machine boots, as made for the kernel with the shell."""
    name, extension = os.path.splitext(os.path.basename(path))
    return os.path.join(OUT, f"{name}-shell{extension}")

# The debug kernels that run the `scale` program alone (docs/locking.md).
SCALE_TARGET = os.path.join(ROOT, "target", "scale")


def scale_file(path):
    """The file a machine boots, as made for the kernel that runs `scale`."""
    name, extension = os.path.splitext(os.path.basename(path))
    return os.path.join(OUT, f"{name}-scale{extension}")


def in_scale_target(kernel):
    return os.path.join(SCALE_TARGET, os.path.relpath(kernel, os.path.join(ROOT, "target")))

# The kernel that embeds `block` alone (docs/virtio-blk.md). The test kernel
# stays at 17 images.
BLOCK_TARGET = os.path.join(ROOT, "target", "block")
DISK = os.path.join(OUT, "virtio-disk.img")
# The durable commits the client makes each boot (`CHURN` in `files`).
CHURN = 200
# The second client of the boot (user/src/bin/files.rs CHURN_SECOND).
CHURN_SECOND = 100
# In a restart or rewire line (options on the stick) it commits fewer times:
# those lines make four boots (files.rs CHURN_SECOND_SHORT).
CHURN_SECOND_SHORT = 20
# The host tool, which checks a pool a boot has written.
NACRE_FS = os.path.join(ROOT, "target", "debug", "nacre-fs")


def block_file(path):
    """The file a machine boots, as made for the kernel that embeds `block`."""
    name, extension = os.path.splitext(os.path.basename(path))
    return os.path.join(OUT, f"{name}-block{extension}")


def in_block_target(kernel):
    return os.path.join(BLOCK_TARGET, os.path.relpath(kernel, os.path.join(ROOT, "target")))


# The kernel that embeds `xhci` alone (docs/design-usb.md stage U4).
USB_TARGET = os.path.join(ROOT, "target", "usb")


def usb_file(path):
    """The file a machine boots, as made for the kernel that embeds `xhci`."""
    name, extension = os.path.splitext(os.path.basename(path))
    return os.path.join(OUT, f"{name}-usb{extension}")


def in_usb_target(kernel):
    return os.path.join(USB_TARGET, os.path.relpath(kernel, os.path.join(ROOT, "target")))


def build_usb():
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "usb", "--target-dir", USB_TARGET], cwd=ROOT, check=True)
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "usb-restart-test", "--target-dir", USB_RESTART_TARGET], cwd=ROOT, check=True)
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "usb-report", "--target-dir", USB_LOOK_TARGET], cwd=ROOT, check=True)
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "usb-report", "--target-dir", USB_SHORT_TARGET], cwd=ROOT, check=True,
                   env=dict(os.environ, NACRE_TEST_USB_REPORT_SHORT="1"))
    for what, mark in USB_STOPS.items():
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET, "--features",
                        "usb-report", "--target-dir", USB_STOP_TARGETS[what]], cwd=ROOT, check=True,
                       env=dict(os.environ, NACRE_TEST_USB_STOP=mark))


# The same with the restart test's hooks and the boot options as an image
# (docs/design-usb.md U6). Its stick is made for each run, with the options.
USB_RESTART_TARGET = os.path.join(ROOT, "target", "usb-restart")


# The `block` kernel with the boot options as an image (`restart-test`,
# docs/restart-r3.md): the root task reads the seed and the number of service
# kills there. Its stick is made for each run, with the options file in it.
RESTART_TARGET = os.path.join(ROOT, "target", "restart")


def in_restart_target(kernel):
    return os.path.join(RESTART_TARGET, os.path.relpath(kernel, os.path.join(ROOT, "target")))


# Where `virtio_gpt` puts the pool's partition, in sectors.
POOL_FIRST, POOL_SECTORS = 2048, 32 * 1024 * 1024 // 512

# The `block` kernel whose `nvme` driver can write (docs/design-nvme.md section
# 5.2), and the gate it is built with: the pool partition of the drive with
# this serial number, and nothing else. There are three such kernels: the
# first on the small test disks; the second with the window of a laptop-sized
# disk laid out like the owner's (a number of the owner's, here, because
# this line mimics it); and the zeroing stick's, a kernel of its own.
NVME_SERIAL = "NACRE-QEMU-0001"
NVME_GATE = dict(NACRE_NVME_SERIAL=NVME_SERIAL, NACRE_NVME_NSID="1", NACRE_NVME_BLOCK="512",
                 NACRE_NVME_FIRST=str(POOL_FIRST), NACRE_NVME_COUNT=str(POOL_SECTORS))
# A disk of the owner's laptop's size, with its partitions (docs/laptop-write-setup.md,
# the report of the day). Sparse: only what is written takes room.
LAPTOP_SECTORS = 2000409264
LAPTOP_PARTS = (
    ("esp", 2048, 534527), ("msr", 534528, 567295), ("c", 567296, 1955739647),
    ("nacre", 1955739648, 1997682687), ("recovery", 1997682688, 2000408575),
)
# The laptop's Nacre partition starts at the laptop's block and is cut to 1 GiB
# (the laptop's is 20 GiB): a pool's open and format cost the guest time in
# proportion to its size, and under TCG a 20 GiB pool took over seven minutes a
# boot, which does not fit a CI job. Where it starts, what lies around it (a
# gap where the rest of the partition would be, the recovery partition, the
# backup table), the disk's size and the gate's numbers are the laptop's.
LAPTOP_NACRE = (1955739648, 2 * 1024 * 1024)
# The zeroing stick's window: the laptop's Nacre partition cut to 32 MiB, so
# that the line writes and reads back 32 MiB and not 20 GiB.
ZERO_WINDOW = (LAPTOP_NACRE[0], 65536)
# The laptop's Nacre partition as it is, 20 GiB (first block, blocks of 512).
LAPTOP_WRITE_WINDOW = (LAPTOP_NACRE[0], 1997682688 - LAPTOP_NACRE[0])
# The revision the bench kernels name in the report file they write.
BENCH_REV = "matrix"
NVME_KERNELS = {
    # Not an NVMe kernel: the `block` kernel whose root task tests the block
    # session of a driver with no DMA space on a RAM disk (`x86-ramdisk`).
    "ramdisk": ("ramdisk-test", {}),
    "write": ("nvme-write", NVME_GATE),
    "laptop": ("nvme-write", dict(NVME_GATE, NACRE_NVME_FIRST=str(LAPTOP_NACRE[0]), NACRE_NVME_COUNT=str(LAPTOP_NACRE[1]))),
    "zero": ("nvme-zero", dict(NVME_GATE, NACRE_NVME_FIRST=str(ZERO_WINDOW[0]), NACRE_NVME_COUNT=str(ZERO_WINDOW[1]))),
    # The storage bench (docs/storage-bench.md): the write build's gate with the
    # bench as the client; and the virtio-blk kernel with it.
    "bench": ("nvme-write,storage-bench", dict(NVME_GATE, NACRE_STORAGE_BENCH_REV=BENCH_REV)),
    # The write build that also reads the boot options (`restart-test`,
    # docs/restart-r5.md): the root task ends the NVMe driver among commits.
    # Its build refuses a gate that is not the test drive's.
    "restart": ("nvme-restart-test", NVME_GATE),
    "vbench": ("storage-bench", {"NACRE_STORAGE_BENCH_REV": BENCH_REV}),
    # The one kernel (docs/design-one-kernel.md), and the same whose network
    # and USB programs fault when asked. Their NVMe driver only reads, and so
    # they have no gate.
    "full": ("full", {}),
    "fullcrash": ("full-crash", {}),
    # `full` that saves files to a marked stick, and the same whose programs end or hang in the middle of a save when
    # asked (docs/design-stick-write.md; `x86-full-save*`): beside the reports' kernels the only ones that write a stick.
    "fullsave": ("full-save", {}),
    "fullsavecrash": ("full-save-crash", {}),
    # `full` whose `tls` program trusts the test authority and nothing else, and faults when asked
    # (docs/design-tls.md 10; `x86-full-shell-tls*`, `x86-full-tls-crash`). `kernel/build.rs` and `make_stick` keep it from any other boot.
    "fulltls": ("full-tls-test", {}),
    # `full` whose NVMe driver writes inside the gate, and the same whose
    # programs end the driver when asked (`x86-full-nvme*`).
    "fullnvme": ("full-nvme-write", NVME_GATE),
    "fullnvmecrash": ("full-nvme-crash", NVME_GATE),
    # `full-nvme-write` whose driver leaves root's first `INFO` unanswered
    # (`x86-full-nvme-mute`).
    "fullnvmemute": ("full-nvme-mute-test", NVME_GATE),
    # `full-nvme-write` with the gate of the laptop's whole Nacre partition, its
    # real size (`x86-full-nvme-laptop-*`, docs/design-laptop-write.md stage 3).
    "fullnvmelaptop": ("full-nvme-write", dict(NVME_GATE, NACRE_NVME_FIRST=str(LAPTOP_WRITE_WINDOW[0]),
                                               NACRE_NVME_COUNT=str(LAPTOP_WRITE_WINDOW[1]))),
    # `full-nvme-write` with `nvme=off` compiled in (`x86-full-nvme-built-in`).
    "fullnvmeoff": ("full-nvme-write", dict(NVME_GATE, NACRE_BOOT_OPTIONS="nvme=off")),
    # The test programs and three of the above where QEMU's root ports have
    # their BARs cleared (docs/design-shared-ports.md 7.3; `x86-ports*`).
    "portstest": ("qemu-port-bars-test", {}),
    "portsnet": ("full,qemu-port-bars-test", {}),
    "portscrash": ("full-crash,qemu-port-bars-test", {}),
    "portsnvme": ("nvme-write,qemu-port-bars-test", NVME_GATE),
    # Cores 1 and 2 panic at once while core 0 runs (`x86-panic-ap`).
    "appanic": ("ap-panic-test", {}),
    # Core 1 overflows its stack before it has started (`x86-panic-ap-early`).
    "apstack": ("ap-stack-test", {}),
}


def nvme_target(kind):
    return os.path.join(ROOT, "target", "nvme-write" if kind == "write" else f"nvme-{kind}")


def nvme_file(path, kind="write"):
    """The file a machine boots, as made for the NVMe write build `kind`."""
    name, extension = os.path.splitext(os.path.basename(path))
    return os.path.join(OUT, f"{name}-nvme-{kind}{extension}")


def in_nvme_target(kernel, kind="write"):
    return os.path.join(nvme_target(kind), os.path.relpath(kernel, os.path.join(ROOT, "target")))


class Layout:
    """Where the Nacre window of a test disk is, and what is outside it."""

    def __init__(self, name, first, count, sectors, huge=False):
        self.name, self.first, self.count, self.sectors, self.huge = name, first, count, sectors, huge

    @property
    def kib(self):
        return self.count * 512 // 1024


SMALL = Layout("small", POOL_FIRST, POOL_SECTORS, POOL_FIRST + POOL_SECTORS + 2048)
LAPTOP = Layout("laptop", LAPTOP_NACRE[0], LAPTOP_NACRE[1], LAPTOP_SECTORS, huge=True)
ZERO = Layout("zero", ZERO_WINDOW[0], ZERO_WINDOW[1], LAPTOP_SECTORS, huge=True)


# The kernel that embeds `vnet` alone (docs/design-network.md stage N2), and
# what its machine is given: QEMU's user network (slirp) with its documented
# addresses (guest 10.0.2.15, gateway and host 10.0.2.2), a fixed MAC, and the
# host port `vnet` sends its UDP datagram to (`HOST_PORT` in vnet.rs).
NET_TARGET = os.path.join(ROOT, "target", "net")
# The kernel that embeds `vnet`, the `net` service and its test client
# (stage N3), built apart from the one above.
NET_SERVICE_TARGET = os.path.join(ROOT, "target", "net-service")
NET_SERVICE_PAYLOAD = b"nacre net N3"
# The same kernel with the service on DHCP and a resolver (stage N4). The
# `service` of a machine is False (the driver alone), True (the service on a
# static address), "dhcp" or "tcp" (the static address and the TCP checks:
# stage N5, an echo server on the host's loopback that the guest reaches
# through the gateway).
NET_DHCP_TARGET = os.path.join(ROOT, "target", "net-dhcp")
NET_TCP_TARGET = os.path.join(ROOT, "target", "net-tcp")
# And "restart": the DHCP kernel with the boot options as an image
# (`net-restart-test`, docs/restart-n6.md): the root task ends `net` or `vnet`
# while the client works. Its stick is made for each run, with the options.
NET_RESTART_TARGET = os.path.join(ROOT, "target", "net-restart")
NET_KERNELS = (False, True, "dhcp", "tcp", "restart")
# The same with `igb` in place of `vnet` (docs/design-laptop-network.md), and
# the card an 82576 behind a root port, as the laptop has its M.2 slot.
IGB_KERNELS = ("igb:dhcp", "igb:tcp", "igb:restart")
ALL_NET_KERNELS = NET_KERNELS + IGB_KERNELS
NET_TCP_PORT = 40817
NET_TCP_BYTES = 24 * 2048 + 8 * 2048
NET_SERVICE_PORT = 40816
NET_MAC = "52:54:00:12:34:56"
SLIRP_MAC = "52:55:0a:00:02:02"
NET_PORT = 40815
NET_GUEST_PORT = 40816
# Every machine with a NIC listens on the same ports of the host's loopback,
# which the guest's grants and programs name: they boot one at a time,
# whatever `--jobs` says.
NET_PORTS = threading.Lock()
NET_PAYLOAD = b"nacre vnet N2"
# Where the machine's packet capture goes; `run_net` puts the log's name in.
PCAP = "@PCAP@"


def net_key(service, driver="vnet"):
    """The name of the kernel with `driver` and `service`."""
    return f"igb:{service}" if driver == "igb" else service


def split_key(key):
    """The service and the driver a kernel's name says."""
    return (key[4:], "igb") if isinstance(key, str) and key.startswith("igb:") else (key, "vnet")


def net_file(path, key=False):
    """The file a machine boots, as made for the kernel that embeds `vnet`
    (or, with `service`, `vnet`, `net` and `netcheck`; with "dhcp", the one
    whose service asks DHCP for its address), or `igb` in its place."""
    service, driver = split_key(key)
    name, extension = os.path.splitext(os.path.basename(path))
    kind = "netdhcp" if service == "dhcp" else "nettcp" if service == "tcp" else "netrestart" if service == "restart" \
        else "netsvc" if service else "net"
    return os.path.join(OUT, f"{name}-{'igb' if driver == 'igb' else ''}{kind}{extension}")


def in_net_target_dir(key=False):
    service, driver = split_key(key)
    target = NET_DHCP_TARGET if service == "dhcp" else NET_TCP_TARGET if service == "tcp" \
        else NET_RESTART_TARGET if service == "restart" else NET_SERVICE_TARGET if service else NET_TARGET
    return target + "-igb" if driver == "igb" else target


def in_net_target(kernel, key=False):
    target = in_net_target_dir(key)
    return os.path.join(target, os.path.relpath(kernel, os.path.join(ROOT, "target")))


def make_virtio_disk():
    """A small GPT disk. QEMU keeps the test's writes in a snapshot."""
    os.makedirs(OUT, exist_ok=True)
    with open(DISK, "wb") as disk:
        disk.write(virtio_gpt())


def virtio_gpt(pool_type=None):
    """A GPT disk of 34 MiB. The EFI partition is a small FAT32 volume. The data
    partition is 32 MiB."""
    block = 512
    sectors = POOL_FIRST + POOL_SECTORS + 2048
    disk = bytearray(block * sectors)
    disk[34 * block:34 * block + 128 * block] = fat_esp(b"boot-a")
    write_gpt(disk, (
        (ESP_TYPE, bytes([0x22]) * 16, 34, 161, 0, "efi"),
        (pool_type or NACRE_TYPE, bytes([0x23]) * 16, POOL_FIRST, POOL_FIRST + POOL_SECTORS - 1, 0, "data"),
    ))
    return disk


def windows_gpt(nacre=None, recovery_at=None):
    """A GPT disk laid out like a Windows one: an EFI system partition, the
    reserved partition, a "basic data" partition of random bytes (as an
    encrypted volume reads), a recovery partition, and a blank Nacre pool
    (`nacre`: its first and last block, if not the gate's window; the recovery
    partition then starts at `recovery_at`)."""
    block = 512
    recovery = recovery_at or POOL_FIRST + POOL_SECTORS
    nacre = nacre or (POOL_FIRST, recovery - 1)
    sectors = recovery + 4096
    parts = (
        (ESP_TYPE, 34, 161, "EFI system partition", 1 << 63),
        (uuid.UUID("e3c9e316-0b5c-4db8-817d-f92df00215ae"), 162, 193, "Microsoft reserved", 1 << 63),
        (BASIC_DATA_TYPE, 194, POOL_FIRST - 1, "Basic data", 0),
        (NACRE_TYPE, nacre[0], nacre[1], "nacre", 0),
        (uuid.UUID("de94bba4-06d1-4d40-a16a-bfd50179d6ac"), recovery, recovery + 2047, "Recovery",
         1 << 63 | 1),
    )
    disk = bytearray(block * sectors)
    rng = random.Random(2)
    for _, start, end, _, _ in parts[1:]:
        if (start, end) != nacre:
            disk[start * block:(end + 1) * block] = rng.randbytes((end + 1 - start) * block)
    disk[34 * block:162 * block] = fat_esp(b"windows-boot")
    write_gpt(disk, [(kind, bytes([0x30 + i]) * 16, start, end, attributes, name)
                     for i, (kind, start, end, name, attributes) in enumerate(parts)])
    return disk


def write_gpt(disk, parts):
    """The protective MBR and both GPTs of `disk`, for `parts` of (type, id,
    first, last, attributes, name)."""
    for at, data in gpt_blocks(len(disk) // 512, parts):
        disk[at:at + len(data)] = data


def gpt_blocks(sectors, parts):
    """What `write_gpt` writes on a disk of `sectors` blocks, as (byte offset,
    bytes): so that a disk too large to hold in memory can be written in
    pieces."""
    block = 512
    entries = 128
    table = bytearray(entries * 128)
    for index, (kind, guid, start, end, attributes, name) in enumerate(parts):
        entry = index * 128
        struct.pack_into("<16s16sQQQ", table, entry, kind.bytes_le, guid, start, end, attributes)
        encoded = name.encode("utf-16-le")
        table[entry + 56:entry + 56 + len(encoded)] = encoded
    out = [(446 + 4, b"\xEE"), (510, b"\x55\xaa")]
    array_crc = binascii.crc32(table) & 0xFFFFFFFF
    span = len(table) // block
    backup = sectors - 1 - span
    for mine, other, at in ((1, sectors - 1, 2), (sectors - 1, 1, backup)):
        header = bytearray(92)
        struct.pack_into(
            "<8sIIIIQQQQ16sQIII",
            header,
            0,
            b"EFI PART",
            0x00010000,
            92,
            0,
            0,
            mine,
            other,
            34,
            sectors - 34,
            bytes([0x11]) * 16,
            at,
            entries,
            128,
            array_crc,
        )
        struct.pack_into("<I", header, 16, binascii.crc32(header) & 0xFFFFFFFF)
        out.append((mine * block, bytes(header)))
        out.append((at * block, bytes(table)))
    return out


def fat_esp(payload):
    """128 sectors of FAT32, the shape `nacre-fat`'s tests use, holding
    EFI/BOOT/BOOTX64.EFI."""
    sectors = 128
    bps = 512
    volume = bytearray(sectors * bps)
    volume[0:3] = bytes([0xEB, 0x58, 0x90])
    volume[3:11] = b"NACRE   "
    struct.pack_into("<H", volume, 11, 512)
    volume[13] = 1
    struct.pack_into("<H", volume, 14, 32)
    volume[16] = 2
    volume[21] = 0xF8
    struct.pack_into("<I", volume, 32, sectors)
    struct.pack_into("<I", volume, 36, 1)
    struct.pack_into("<I", volume, 44, 2)
    volume[82:90] = b"FAT32   "
    volume[510:512] = b"\x55\xaa"
    fat = [0] * (bps // 4)
    fat[0] = 0x0FFFFFF8
    fat[1] = 0x0FFFFFFF
    for cluster in (2, 3, 4, 5):
        fat[cluster] = 0x0FFFFFFF
    for copy in range(2):
        at = (32 + copy) * bps
        for i, value in enumerate(fat):
            struct.pack_into("<I", volume, at + i * 4, value)
    data = (32 + 2) * bps

    def put(cluster, blob):
        at = data + (cluster - 2) * bps
        volume[at:at + len(blob)] = blob

    put(2, fat_dir([(b"EFI        ", 0x10, 3, 0)]))
    put(3, fat_dir([
        (b".          ", 0x10, 3, 0),
        (b"..         ", 0x10, 0, 0),
        (b"BOOT       ", 0x10, 4, 0),
    ]))
    put(4, fat_dir([
        (b".          ", 0x10, 4, 0),
        (b"..         ", 0x10, 3, 0),
        (b"BOOTX64 EFI", 0x20, 5, len(payload)),
    ]))
    put(5, payload)
    return bytes(volume)


def fat_dir(entries):
    out = bytearray(512)
    for i, (name, attr, cluster, size) in enumerate(entries):
        at = i * 32
        out[at:at + 11] = name
        out[at + 11] = attr
        struct.pack_into("<H", out, at + 20, cluster >> 16)
        struct.pack_into("<H", out, at + 26, cluster & 0xFFFF)
        struct.pack_into("<I", out, at + 28, size)
    return out


ESP_TYPE = uuid.UUID("c12a7328-f81f-11d2-ba4b-00a0c93ec93b")
# A Nacre pool (`nacre_store::NACRE_POOL`).
NACRE_TYPE = uuid.UUID("48b6bc8e-8ee2-4916-8b74-dcfd944aabca")
# What another system's data partition is.
BASIC_DATA_TYPE = uuid.UUID("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7")


FIRMWARE = (
    # QEMU's own copy (Homebrew; Debian and Ubuntu qemu-system-data), then the
    # distributions' edk2 packages.
    "edk2-x86_64-code.fd",
    "/usr/share/qemu/edk2-x86_64-code.fd",
    "/usr/share/OVMF/OVMF_CODE_4M.fd",
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
    "/usr/share/edk2/ovmf/OVMF_CODE.fd",
    "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
)


# True when the run only prints names (`--list`, `--needs-c`, `--needs-wasm`): nothing is started, so no firmware is looked for, and
# which machines are chosen does not depend on it (a machine's command line only holds its path).
LISTING = False


def firmware():
    """The UEFI firmware for x86 machines, read-only. NACRE_X86_FIRMWARE names
    it; else QEMU_SHARE/edk2-x86_64-code.fd; else Homebrew's QEMU; else the
    usual Linux paths."""
    if LISTING:
        return "firmware-is-not-looked-for-when-only-listing"
    named = os.environ.get("NACRE_X86_FIRMWARE")
    if named:
        return named
    share = os.environ.get("QEMU_SHARE")
    if not share and sys.platform == "darwin":
        prefix = subprocess.run(["brew", "--prefix", "qemu"], capture_output=True, text=True, check=True)
        share = os.path.join(prefix.stdout.strip(), "share", "qemu")
    candidates = ([os.path.join(share, FIRMWARE[0])] if share else []) + list(FIRMWARE[1:])
    for path in candidates:
        if os.path.exists(path):
            return path
    sys.exit("no x86 UEFI firmware found (tried " + ", ".join(candidates) + "); "
             "install edk2/OVMF (Debian: ovmf) or set NACRE_X86_FIRMWARE")


def check_tools(needed):
    """Every program the run needs, or a message saying which are missing."""
    missing = [t for t in needed if shutil.which(t) is None]
    if missing:
        sys.exit("missing programs: " + ", ".join(missing) +
                 " (Debian/Ubuntu: apt-get install qemu-system-x86 qemu-system-arm qemu-system-data ovmf device-tree-compiler)")


def build_restart():
    """The `block` kernel that reads its options (`restart-test`)."""
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "restart-test", "--target-dir", RESTART_TARGET], cwd=ROOT, check=True)


def build(block_only=False, net_only=False, services=ALL_NET_KERNELS, kernels=None, restart=True):
    if block_only or net_only:
        if block_only:
            build_block(kernels)
            if restart:
                build_restart()
        if net_only:
            build_net(services)
        return
    # Release kernels differ in LTO, inlining and overflow checks, so a few
    # machines boot them too.
    for flags in ([], ["--release"]):
        for target in (ARM_TARGET, X86_TARGET):
            build_one = ["cargo", "build", "-q", "-p", "kernel", "--target", target, *flags]
            subprocess.run(build_one, cwd=ROOT, check=True)
            subprocess.run([*build_one, "--features", "shell", "--target-dir", SHELL_TARGET],
                           cwd=ROOT, check=True)


    for target in (ARM_TARGET, X86_TARGET):
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", target,
                        "--features", "scale", "--target-dir", SCALE_TARGET], cwd=ROOT, check=True)
    build_block()
    build_restart()
    build_net(ALL_NET_KERNELS)
    build_usb()


def build_net(services=ALL_NET_KERNELS):
    """The kernel that embeds `vnet` alone, the one with the network
    service and its test client, and the one whose service uses DHCP."""
    for key in services:
        service, driver = split_key(key)
        feature = "net-dhcp" if service == "dhcp" else "net-tcp" if service == "tcp" \
            else "net-restart-test" if service == "restart" else "net-service" if service else "net"
        if driver == "igb":
            feature += ",igb"
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                        "--features", feature,
                        "--target-dir", in_net_target_dir(key)],
                       cwd=ROOT, check=True)


def build_block(kernels=None):
    """The kernels that embed `block`, for the machines with a disk: `nvme`
    read-only, and `nvme` with the matrix's write gates (`kernels`: which of
    `NVME_KERNELS`; all if not said)."""
    for kind in (kernels if kernels is not None else NVME_KERNELS):
        feature, gate = NVME_KERNELS[kind]
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                        "--features", feature, "--target-dir", nvme_target(kind)], cwd=ROOT, check=True,
                       env=dict(os.environ, **gate))
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "block", "--target-dir", BLOCK_TARGET], cwd=ROOT, check=True)
    subprocess.run(["cargo", "build", "-q", "-p", "nacre-fs", "--bin", "nacre-fs"], cwd=ROOT, check=True)


def in_shell_target(kernel):
    return os.path.join(SHELL_TARGET, os.path.relpath(kernel, os.path.join(ROOT, "target")))


def make_arm_files():
    """The Arm kernel as an Image, and the device tree for raspi4b."""
    os.makedirs(OUT, exist_ok=True)
    for kernel, image in ((ARM_KERNEL, ARM_IMAGE), (ARM_KERNEL_RELEASE, ARM_IMAGE_RELEASE)):
        subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"), kernel, image],
                       check=True)
    for kernel, image in ((ARM_KERNEL, ARM_IMAGE), (ARM_KERNEL_RELEASE, ARM_IMAGE_RELEASE)):
        subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"),
                        in_shell_target(kernel), shell_file(image)], check=True)
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"),
                    in_scale_target(ARM_KERNEL), scale_file(ARM_IMAGE)], check=True)
    subprocess.run(["dtc", "-q", "-I", "dts", "-O", "dtb", "-o", RASPI_DTB,
                    os.path.join(ROOT, "scripts", "raspi4b.dts")], check=True)


# What every program of the POSIX layer holds (posix/libc).
C_PROGRAM_MARK = b"NACRE-C-PROGRAM"


def make_stick(kernel=None, stick=None, options=None, may_write=False, may_nvme=False, data=None):
    """A 64 MiB GPT disk with one FAT32 EFI system partition holding the kernel
    as EFI/BOOT/BOOTX64.EFI and, if there are `options`, those as
    EFI/BOOT/NACRE.CFG. Written here in Python, so that the same image
    comes out on macOS and Linux with no tool but Python. `may_write`: the
    caller has checked a kernel that can write a USB stick. `may_nvme`: the
    caller has checked one whose NVMe driver can write. `data`: the kernel's
    bytes as the caller checked them, in place of reading `kernel`."""
    kernel = kernel or X86_KERNEL
    stick = stick or STICK
    if data is None:
        with open(kernel, "rb") as f:
            data = f.read()
    # Every x86 kernel that is booted passes here, and the laptop stick's: only
    # the test build may hold its hooks.
    marks = [mark.decode() for mark in CRASH_MARKS if mark in data]
    if marks and kernel not in (in_nvme_target(X86_KERNEL, k) for k in ("portscrash", "fullcrash")):
        raise SystemExit(f"{kernel} carries the test build's {marks}")
    # Outside C is never in a kernel image (docs/design-posix.md 9).
    if C_PROGRAM_MARK in data:
        raise SystemExit(f"{kernel} holds a C program")
    # Only the test kernels built for it hold an NVMe driver that can write.
    writers = ("nvme-write", "nvme-zero", "nvme-restart-test", "full-nvme-write", "full-nvme-crash",
               "full-nvme-mute-test")
    nvme = [mark for mark in ("driver build: write", "driver build: zero (") if mark.encode() in data]
    if nvme and not may_nvme and kernel not in (in_nvme_target(X86_KERNEL, k)
                                                for k, (features, _) in NVME_KERNELS.items()
                                                if set(features.split(",")) & set(writers)):
        raise SystemExit(f"{kernel} carries an NVMe driver that can write: {nvme}")
    mute = in_nvme_target(X86_KERNEL, "fullnvmemute")
    if (INFO_MUTE_MARK in data) != (kernel == mute):
        raise SystemExit(f"{kernel}: the driver that leaves an INFO unanswered is there where it must not be, or not "
                         "where it must")
    # And the USB programs' hooks only the test kernels that have them.
    usb_hooks = (in_nvme_target(X86_KERNEL, "fullcrash"), in_nvme_target(X86_KERNEL, "fullnvmecrash"),
                 in_nvme_target(X86_KERNEL, "fullsavecrash"), in_nvme_target(X86_KERNEL, "portscrash"),
                 os.path.join(USB_RESTART_TARGET, os.path.relpath(X86_KERNEL, os.path.join(ROOT, "target"))))
    if USB_HOOKS_MARK in data and kernel not in usb_hooks:
        raise SystemExit(f"{kernel} carries the USB test build's hooks")
    if USB_HOOKS_MARK not in data and kernel in usb_hooks:
        raise SystemExit(f"{kernel} lacks the mark of the USB test hooks: its absence elsewhere proves nothing")
    # Nor any but the ports' test builds clear the BARs of QEMU's root ports.
    ports = ("portstest", "portsnet", "portscrash", "portsnvme")
    if PORTS_MARK.encode() in data and kernel not in (in_nvme_target(X86_KERNEL, k) for k in ports):
        raise SystemExit(f"{kernel} is a test build of the ports'")
    if AP_PANIC.encode() in data and kernel != in_nvme_target(X86_KERNEL, "appanic"):
        raise SystemExit(f"{kernel} panics on purpose")
    if AP_STACK.encode() in data and kernel != in_nvme_target(X86_KERNEL, "apstack"):
        raise SystemExit(f"{kernel} overflows a stack on purpose")
    # The `tls` program of every kernel but this one trusts the real authorities only (kernel/build.rs checks it too; this is the
    # check of what is booted, or written to a stick).
    tls_test = in_nvme_target(X86_KERNEL, "fulltls")
    if (b"NACRE-TLS-TEST-IMAGE" in data) != (kernel == tls_test):
        raise SystemExit(f"{kernel}: the test image of `tls` (which trusts a test authority) is there where it must not be, or not where it must")
    fixed = os.path.join(log_target(ASLR_FIXED), X86_TARGET, "debug", "kernel.efi")
    if FIXED_MARK in data and kernel != fixed:
        raise SystemExit(f"{kernel} places programs at fixed addresses")
    # And only the USB write build may hold the program that writes a stick.
    saves = tuple(in_nvme_target(X86_KERNEL, k) for k in ("fullsave", "fullsavecrash"))
    writes = [mark.decode() for mark in USB_WRITE_MARKS if mark in data]
    if writes and not may_write and kernel not in (*saves, USBFAT_KERNEL, USBWRITE_KERNEL, USBSAVE_KERNEL, NVMESAVE_KERNEL, RTREPORT_KERNEL,
                                                   *USB_JOIN_KERNELS.values()):
        raise SystemExit(f"{kernel} carries the USB write build's {writes}")
    # Nor any but the one with `usbdisk` able to write hold code that can send
    # a `WRITE` to a stick.
    if USB_STOR_WRITE_MARK in data and not may_write and kernel not in (*saves, USBWRITE_KERNEL, USBSAVE_KERNEL, NVMESAVE_KERNEL, RTREPORT_KERNEL,
                                                                        *USB_JOIN_KERNELS.values()):
        raise SystemExit(f"{kernel} can write a USB stick")
    if USB_STOR_WRITE_MARK not in data and kernel in (*saves, USBWRITE_KERNEL):
        raise SystemExit(f"{kernel} lacks the mark of the code that writes: its absence elsewhere proves nothing")
    if b"NACRE.RPT" not in data and kernel in saves:
        raise SystemExit(f"{kernel} lacks the name of the mark a stick needs: its absence elsewhere proves nothing")
    os.makedirs(OUT, exist_ok=True)
    disk = gpt_disk(fat32_volume(data, SECTORS - FIRST_LBA - 33 - 1, options))
    with open(stick, "wb") as f:
        f.write(disk)


SECTOR = 512
SECTORS = 64 * 1024 * 1024 // SECTOR
FIRST_LBA = 2048
# The primary GPT is the header and 32 sectors of entries; the backup is the same.
GPT_ENTRY_SECTORS = 32


def fat32_volume(kernel, sectors, options=None):
    """A FAT32 volume of `sectors` sectors, one sector to a cluster (so that
    firmware sees enough clusters to call it FAT32), holding \\EFI\\BOOT\\BOOTX64.EFI
    and, if there are `options`, \\EFI\\BOOT\\NACRE.CFG."""
    reserved = 32
    fat_sectors = 1
    while True:
        clusters = sectors - reserved - 2 * fat_sectors
        if fat_sectors * (SECTOR // 4) >= clusters + 2:
            break
        fat_sectors += 1
    assert clusters >= 65525, "too few clusters for FAT32"
    file_clusters = -(-len(kernel) // SECTOR)
    assert file_clusters + 5 <= clusters, "the kernel does not fit"
    assert options is None or options, "no empty options file"
    option_clusters = -(-len(options or b"") // SECTOR)
    options_cluster = 5 + file_clusters
    # Clusters 2, 3 and 4 are the root, EFI and BOOT directories; the file follows.
    fat = [0] * (fat_sectors * SECTOR // 4)
    fat[0], fat[1] = 0x0FFFFFF8, 0x0FFFFFFF
    for c in (2, 3, 4):
        fat[c] = 0x0FFFFFFF
    for i in range(file_clusters):
        fat[5 + i] = 5 + i + 1 if i + 1 < file_clusters else 0x0FFFFFFF
    for i in range(option_clusters):
        fat[options_cluster + i] = options_cluster + i + 1 if i + 1 < option_clusters else 0x0FFFFFFF
    fat = struct.pack(f"<{len(fat)}I", *fat)

    boot = bytearray(SECTOR)
    boot[0:3] = b"\xeb\x58\x90"
    boot[3:11] = b"NACRE   "
    struct.pack_into("<HBHBHHBHHHII", boot, 11, SECTOR, 1, reserved, 2, 0, 0, 0xF8, 0, 32, 64, FIRST_LBA, sectors)
    struct.pack_into("<IHHIHH", boot, 36, fat_sectors, 0, 0, 2, 1, 6)
    boot[64] = 0x80
    boot[66] = 0x29
    struct.pack_into("<I", boot, 67, 0x4E414352)
    boot[71:82] = b"NO NAME    "
    boot[82:90] = b"FAT32   "
    boot[510:512] = b"\x55\xaa"
    info = bytearray(SECTOR)
    struct.pack_into("<I", info, 0, 0x41615252)
    used = 3 + file_clusters + option_clusters
    struct.pack_into("<III", info, 484, 0x61417272, clusters - used, 2 + used)
    info[510:512] = b"\x55\xaa"

    def entry(name, attr, cluster, size):
        return struct.pack("<11sBBBHHHHHHHI", name, attr, 0, 0, 0, 0x5A21, 0x5A21, cluster >> 16,
                           0, 0x5A21, cluster & 0xFFFF, size)

    def directory(*entries):
        return b"".join(entries).ljust(SECTOR, b"\0")

    root = directory(entry(b"EFI        ", 0x10, 3, 0))
    efi = directory(entry(b".          ", 0x10, 3, 0), entry(b"..         ", 0x10, 0, 0),
                    entry(b"BOOT       ", 0x10, 4, 0))
    files = [entry(b"BOOTX64 EFI", 0x20, 5, len(kernel))]
    if options is not None:
        files.append(entry(b"NACRE   CFG", 0x20, options_cluster, len(options)))
    boot_dir = directory(entry(b".          ", 0x10, 4, 0), entry(b"..         ", 0x10, 3, 0), *files)
    volume = bytearray(sectors * SECTOR)
    for at, sector in ((0, boot), (1, info), (6, boot), (7, info)):
        volume[at * SECTOR:(at + 1) * SECTOR] = sector
    for n in range(2):
        start = (reserved + n * fat_sectors) * SECTOR
        volume[start:start + len(fat)] = fat
    data = (reserved + 2 * fat_sectors) * SECTOR
    for cluster, content in ((2, root), (3, efi), (4, boot_dir)):
        volume[data + (cluster - 2) * SECTOR:data + (cluster - 1) * SECTOR] = content
    volume[data + 3 * SECTOR:data + 3 * SECTOR + len(kernel)] = kernel
    if options is not None:
        at = data + (options_cluster - 2) * SECTOR
        volume[at:at + len(options)] = options
    return bytes(volume)


def gpt_disk(partition):
    """A disk of SECTORS sectors with a protective MBR, a GPT, and `partition`
    as its one EFI system partition at FIRST_LBA."""
    disk = bytearray(SECTORS * SECTOR)
    count = len(partition) // SECTOR
    last = FIRST_LBA + count - 1
    mbr = struct.pack("<B3sB3sII", 0, b"\x00\x02\x00", 0xEE, b"\xff\xff\xff", 1, 0xFFFFFFFF)
    disk[446:446 + 16] = mbr
    disk[510:512] = b"\x55\xaa"
    entries = bytearray(128 * 128)
    unique = uuid.uuid5(uuid.NAMESPACE_URL, "nacre-stick")
    entries[0:128] = struct.pack("<16s16sQQQ72s", ESP_TYPE.bytes_le, unique.bytes_le, FIRST_LBA, last, 0,
                                 "EFI system partition".encode("utf-16-le"))
    entries_crc = binascii.crc32(entries)
    backup_entries_lba = SECTORS - 1 - GPT_ENTRY_SECTORS
    for header_lba, other_lba, entries_lba in ((1, SECTORS - 1, 2), (SECTORS - 1, 1, backup_entries_lba)):
        header = bytearray(92)
        struct.pack_into("<8sIIIIQQQQ16sQIII", header, 0, b"EFI PART", 0x00010000, 92, 0, 0, header_lba,
                         other_lba, 34, SECTORS - 34, uuid.uuid5(uuid.NAMESPACE_URL, "nacre-disk").bytes_le,
                         entries_lba, 128, 128, entries_crc)
        struct.pack_into("<I", header, 16, binascii.crc32(header))
        disk[header_lba * SECTOR:header_lba * SECTOR + 92] = header
        disk[entries_lba * SECTOR:entries_lba * SECTOR + len(entries)] = entries
    disk[FIRST_LBA * SECTOR:FIRST_LBA * SECTOR + len(partition)] = partition
    return bytes(disk)


# What seeds the generator on a PC under QEMU with no CPU model named:
# nothing. qemu64 has neither RDRAND nor RDSEED, and the firmware then has no
# generator to offer, so these machines run unseeded and must say so. The
# machines that name a CPU or a device are the seeded ones (`machines`).
X86_ENTROPY = ()


def x86(name, cores, smp=None, machine="q35", memory="256M", cpu=None, note="", release=False,
        entropy=X86_ENTROPY, devices=(), dma=None):
    """`dma` says what becomes of the `edu` test device among `devices`
    (`check_dma`); the one where it is "trusted" boots the stick with the boot
    options. Of these machines one has a variant with the shell: its keyboard
    and serial interrupts then come through the interrupt remapping table."""
    stick = STICK_TRUSTED if dma == "trusted" else STICK_RELEASE if release else STICK
    command = [
        "qemu-system-x86_64", "-machine", machine, "-smp", smp or str(cores), "-m", memory,
        "-nographic", "-net", "none", "-no-reboot",
        "-drive", f"if=pflash,format=raw,readonly=on,file={firmware()}",
        "-device", "qemu-xhci",
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,drive=stick,removable=on",
    ]
    if cpu:
        command += ["-cpu", cpu]
    for device in devices:
        command += ["-device", device]
    return dict(name=name, command=command, cores=cores, ram=mib(memory),
                supported=True, note=note, entropy=entropy, clock=2, dma=dma,
                variants=dma is None or name == "x86-usb-q35-4-iommu")


def mib(memory):
    """QEMU's `-m` argument, "128M" or "16G", in MiB."""
    return int(memory[:-1]) * {"M": 1, "G": 1024}[memory[-1]]


def check_memory(text, ram):
    """All of the machine's `ram` MiB is used, up to the top: what the kernel
    says is free is the RAM less the firmware, the kernel and its pool, and the
    highest frame it can allocate, which it writes, is at the end of RAM."""
    free = re.search(r"^(\d+) MiB free", text, re.MULTILINE)
    # The pool is a sixteenth up to 256 MiB; the rest is the kernel, its
    # bitmaps and what the firmware keeps.
    least = ram - min(ram // 16, 256) - max(ram // 50, 80)
    problems = []
    if not free or int(free.group(1)) < least:
        problems.append(f"less than {least} of {ram} MiB free")
    top = re.search(r"highest sandbox frame (0x[0-9a-f]+) written and read back", text)
    # RAM never starts above 4 GiB here, so it reaches at least its size, but
    # for what the firmware keeps at the top.
    if not top or (int(top.group(1), 16) >> 20) + 64 < ram:
        problems.append(f"the top of the {ram} MiB of RAM was not used")
    return problems


def check_files_budget(text, ram):
    """The file service has the step of memory for this machine's (`FILES_PAGES`
    in the root task): 32 MiB up to 384 MiB of RAM, 48 at 512, 64 above."""
    said = re.findall(r"root: the file service (?:\(instance \d+\) )?has (\d+) MiB", text)
    wanted = "32" if ram <= 384 else "48" if ram <= 512 else "64"
    if "root: starting the file service" in text and not said:
        return ["root did not say what the file service has"]
    if any(had != wanted for had in said):
        return [f"the file service has {said} MiB on {ram} MiB of RAM, wanted {wanted}"]
    return []


def check_places(text, least, free=None):
    """What root says of its table's places beside the shell
    (docs/design-one-kernel.md 4.1): at its fullest so far at least `least` of
    them were free, and, where the boot's course is known, `free` are now. A
    count that left out what the kernel filled would say more."""
    found = [(int(now), int(low)) for now, low in re.findall(
        r"root: (\d+) slots are free beside the shell, (\d+) at the least", text)]
    if not found or any(low < least or free not in (None, now) for now, low in found):
        return [f"root's free places beside the shell, now and at the least: {found}, wanted {free or 'any'} and {least} or more"]
    return []


def arm(name, cores, smp=None, gic=2, cpu="cortex-a76", accel=None, machine="virt", memory="128M",
        supported=True, note="", el2=False, release=False, entropy=("tree",), clock=3):
    if machine == "virt":
        machine = f"virt,gic-version={gic}" + (",virtualization=on" if el2 else "")
    # QEMU's virt machine allows at most 8 cores with GICv2, 123 with GICv3.
    command = [
        "qemu-system-aarch64", "-machine", machine, "-cpu", cpu, "-smp", smp or str(cores),
        "-m", memory, "-nographic", "-no-reboot", "-kernel", ARM_IMAGE_RELEASE if release else ARM_IMAGE,
    ]
    if machine == "raspi4b":
        command += ["-dtb", RASPI_DTB]
    if accel:
        command += ["-accel", accel]
    return dict(name=name, command=command, cores=cores, ram=mib(memory),
                supported=supported, note=note, entropy=entropy, clock=clock)


def machines():
    return [
        x86("x86-usb-q35-1", 1, note="USB stick, one core"),
        x86("x86-usb-q35-4", 4, note="USB stick, four cores"),
        x86("x86-usb-q35-8-2sockets", 8, smp="8,sockets=2,cores=4", note="two sockets"),
        x86("x86-usb-q35-12", 12, note="more than eight cores"),
        x86("x86-usb-q35-16", 16, note="as many threads as the laptop the kernel is for"),
        x86("x86-usb-q35-64", 64, memory="512M", note="one word of a core set full"),
        x86("x86-usb-pc-4", 4, machine="pc", note="older i440FX chipset"),
        x86("x86-usb-q35-4-cpumax", 4, cpu="max,-xsaveerptr", entropy=("seed", "generator"),
            note="every CPU feature QEMU has, RDSEED and RDRAND among them"),
        # The firmware drives the device and offers its random number
        # protocol; the kernel only asks the firmware, before it leaves it.
        x86("x86-usb-q35-4-rng", 4, devices=("virtio-rng-pci",), entropy=("firmware",),
            note="no CPU source: seeded by the firmware's generator"),
        x86("x86-usb-q35-4-6G", 4, memory="6G", note="RAM above 4 GiB"),
        x86("x86-usb-q35-4-128M", 4, memory="128M", note="little RAM"),
        x86("x86-usb-q35-4-16G", 4, memory="16G", note="RAM to 18 GiB: more than the old 8 GiB limit"),
        # DMA (docs/iommu.md): QEMU's `edu` device is taken by the driver
        # test program. Under TCG the emulated VT-d unit is complete; what
        # QEMU does not model is said in docs/iommu.md section 12.
        x86("x86-usb-q35-4-iommu", 4, devices=("intel-iommu,intremap=on", EDU), dma="confined",
            note="VT-d with interrupt remapping: the test device is confined"),
        x86("x86-usb-q35-4-iommu-weaker", 4, devices=("intel-iommu,intremap=off", EDU), dma="weaker",
            note="VT-d without interrupt remapping: confined but marked WEAKER"),
        x86("x86-usb-q35-4-iommu-caching", 4, devices=("intel-iommu,intremap=on,caching-mode=on", EDU),
            dma="confined", note="VT-d that caches entries that are not present"),
        x86("x86-usb-q35-1-iommu", 1, devices=("intel-iommu,intremap=on", EDU), dma="confined",
            note="VT-d, one core"),
        dict(x86("x86-usb-q35-4-iommu-rootport", 4, devices=("intel-iommu,intremap=on",) + EDU_BEHIND_PORT,
                 dma="confined", note="VT-d: the test device behind a root port is confined"),
             edu=EDU_BEHIND_PORT_ADDRESS),
        x86("x86-usb-q35-4-edu", 4, devices=(EDU,), dma="refused",
            note="no IOMMU and no boot option: the test device is not handed out"),
        x86("x86-usb-q35-4-edu-trusted", 4, devices=(EDU,), dma="trusted",
            note="no IOMMU: the boot options name the test device as trusted"),
        arm("arm-virt-1", 1),
        arm("arm-virt-4", 4),
        arm("arm-virt-8", 8),
        arm("arm-virt-4-a53", 4, cpu="cortex-a53", note="oldest ARMv8.0 core"),
        arm("arm-virt-4-cpumax", 4, cpu="max", entropy=("tree", "seed", "generator"),
            note="every CPU feature QEMU has, RNDR among them"),
        arm("arm-virt-4-2G", 4, memory="2G", note="more RAM"),
        arm("arm-virt-4-16G", 4, memory="16G", note="RAM to 17 GiB: more than the old 8 GiB limit"),
        arm("arm-virt-4-gicv3", 4, gic=3, note="newer interrupt controller"),
        arm("arm-virt-4-gicv3-el2", 4, gic=3, el2=True, note="starts at EL2 on GICv3: EL1 needs ICC_SRE_EL2"),
        arm("arm-virt-8-gicv3-2sockets", 8, gic=3, smp="8,sockets=2,cores=4", note="cores numbered across affinity levels"),
        arm("arm-virt-12-gicv3", 12, gic=3, note="more than GICv2 can reach"),
        arm("arm-virt-72-gicv3", 72, gic=3, memory="512M", note="more than one word of a core set"),
        # Apple's hypervisor only offers GICv3.
        arm("arm-hvf-1", 1, gic=3, cpu="host", accel="hvf", note="real Apple core, one core: calls take the fast path"),
        arm("arm-hvf-4", 4, gic=3, cpu="host", accel="hvf", note="real Apple cores, real memory ordering"),
        arm("arm-hvf-8", 8, gic=3, cpu="host", accel="hvf", note="real Apple cores, real memory ordering"),
        # The release kernel, built with LTO and without debug assertions.
        x86("x86-usb-q35-4-release", 4, release=True, note="release kernel"),
        arm("arm-virt-4-release", 4, release=True, note="release kernel"),
        arm("arm-hvf-4-release", 4, gic=3, cpu="host", accel="hvf", release=True,
            note="release kernel on real Apple cores"),
        # Its tree has no seed and the board no clock: the generator is not
        # seeded and says so, and the wall clock waits to be set.
        arm("arm-raspi4b", 4, machine="raspi4b", cpu="cortex-a72", memory="2G", entropy=(), clock=0,
            note="Raspberry Pi 4: starts at EL2, spin-table cores, device tree from x0"),
    ]


def scale_machine(machine):
    """The same machine booting the kernel that runs `scale`."""
    command = machine["command"]
    for path in (ARM_IMAGE, STICK):
        command = [a.replace(path, scale_file(path)) for a in command]
    return dict(machine, name=machine["name"] + "-scale", command=command, scale=True,
                note="operations a second on 1 to 8 cores")


def block_machine():
    """`q35` with VT-d and one modern virtio-blk disk. The kernel embeds `block` alone."""
    machine = x86(
        "x86-virtio-blk-q35",
        1,
        devices=(
            "intel-iommu,intremap=on",
            "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on",
        ),
        note="one virtio-blk-pci disk, confined",
    )
    command = []
    args = machine["command"]
    for i, arg in enumerate(args):
        if arg == f"if=none,id=stick,format=raw,snapshot=on,file={STICK}":
            arg = f"if=none,id=stick,format=raw,snapshot=on,file={block_file(STICK)}"
        if arg == "-device" and args[i + 1].startswith("virtio-blk-pci"):
            command += ["-drive", f"if=none,id=disk,format=raw,snapshot=on,file={DISK}"]
        command.append(arg)
    return dict(machine, command=command, variants=False, block=True)


def flush_doubt_machine():
    """`block_machine` on a disk of its own, of which one write fails
    (`blkdebug`): `bound` sees that the failure of one client's write reaches
    the other's `FLUSH` (docs/filesystem.md section 4.3)."""
    return dict(block_machine(), name="x86-virtio-blk-flush-doubt", runner=run_flush_doubt,
                note="one client's write fails, the other's flush must")


def run_flush_doubt(machine, name, log, timeout):
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    # `blkdebug` sees the requests of a node above it, so there is one.
    at = next(i for i, a in enumerate(command) if a.startswith("if=none,id=disk,"))
    command[at - 1:at + 1] = [
        "-blockdev", f"driver=file,filename={disk},node-name=file",
        "-blockdev", "driver=blkdebug,node-name=faulty,image=file,inject-error.0.event=none,"
                     "inject-error.0.iotype=write,inject-error.0.sector=1000,inject-error.0.errno=5",
        "-blockdev", "driver=raw,node-name=disk,file=faulty",
    ]
    command = [a + ",serial=NACRE-QEMU-FAULT" if a.startswith("virtio-blk-pci,") else a for a in command]
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    text = boot_once(command, log, timeout)
    problems = check_block(text) + check_memory(text, machine["ram"]) + expect_lines(text, (
        "bound: a write of one client failed; the other's next FLUSH failed once, and no other did",))
    os.remove(disk)
    return text, problems


def ramdisk_machine():
    """`q35` with no disk: the `ramdisk-test` kernel, where the root task is the
    client of a RAM disk served by `blockserve::serve_copying`."""
    machine = x86("x86-ramdisk", 1, note="the copying block session on a RAM disk")
    command = [a.replace(STICK, nvme_file(STICK, "ramdisk")) for a in machine["command"]]
    assert command != machine["command"]
    return dict(machine, command=command, variants=False, block=True, kernel="ramdisk",
                expect=("root: the RAM disk's copying session behaved",))


def restart_machine(stale=False):
    """`block_machine` on a disk of its own, with the `restart-test` kernel: the
    root task ends the file service while a client commits, and starts it
    again (docs/restart-r3.md). `stale`: the client that calls through a
    session capability of the dead instance. The stick is made by the runner,
    with the seed and the kills in its options file."""
    name = "x86-files-restart-stale" if stale else "x86-files-restart"
    machine = block_machine()
    stick = os.path.join(OUT, name + "-stick.img")
    command = [a.replace(block_file(STICK), stick) for a in machine["command"]]
    assert command != machine["command"]
    return dict(machine, name=name, command=command, restart=True, stale=stale, driver=False, runner=run_restart,
                note="the file service ended and restarted among durable commits")


def driver_restart_machine(rewire=None, grouped=True):
    """`block_machine` on a disk of its own, with the `restart-test` kernel: the
    root task ends the virtio-blk driver while a client commits, and starts
    it again, with the file service after it (docs/restart-r5.md). The stick
    is made by the runner, with the seed and the kills in its options file.
    `rewire`: `"on"`, the file service is put on the new driver and keeps its
    sessions (`x86-files-rewire`, docs/restart-w2.md); `"refuse"`, a rewire is
    planned and refused, so the cascade runs (`x86-files-rewire-fallback`);
    `None`, the cascade, with `files-rewire=off` (`x86-virtio-blk-restart`)."""
    machine = restart_machine()
    name = {None: "x86-virtio-blk-restart", "on": "x86-files-rewire", "refuse": "x86-files-rewire-fallback"}[rewire]
    if not grouped:
        name += "-ungrouped"
    stick = os.path.join(OUT, name + "-stick.img")
    command = [a.replace(os.path.join(OUT, "x86-files-restart-stick.img"), stick) for a in machine["command"]]
    assert command != machine["command"]
    note = {None: "the block driver ended and restarted, the file service with it, among durable commits",
            "on": "the block driver ended and restarted, the file service kept with its sessions (rewire)",
            "refuse": "the block driver ended; the rewire of the file service is refused on purpose, so the cascade restarts it"}[rewire]
    if not grouped:
        note = "as x86-files-rewire, the file service not grouping commits: the end of the driver lands under a plain request"
    return dict(machine, name=name, command=command, driver=True, rewire=rewire, note=note, grouped=grouped)


def nvme_restart_machine(rewire=None, grouped=True):
    """The NVMe write build with the options image: the root task ends the
    NVMe driver while a client commits (docs/restart-r5.md). Every instance
    runs the partition-table guard again and the gate stays the same.
    `rewire` as for `driver_restart_machine`: `x86-nvme-rewire`,
    `x86-nvme-rewire-fallback` (docs/restart-w2.md, W3)."""
    name = {None: "x86-nvme-restart", "on": "x86-nvme-rewire", "refuse": "x86-nvme-rewire-fallback"}[rewire]
    if not grouped:
        name += "-ungrouped"
    stick = os.path.join(OUT, name + "-stick.img")
    note = {None: "the NVMe driver ended and restarted among durable commits",
            "on": "the NVMe driver ended and restarted, the file service kept with its sessions (rewire)",
            "refuse": "the NVMe driver ended; the rewire of the file service is refused on purpose, so the cascade restarts it"}[rewire]
    if not grouped:
        note = "as x86-nvme-rewire, the file service not grouping commits: the end of the driver lands under a plain request"
    machine = nvme_machine(name, note, kernel="restart", restart=True, stale=False, driver=True, rewire=rewire,
                           grouped=grouped, runner=run_restart)
    command = [a.replace(nvme_file(STICK, "restart"), stick) for a in machine["command"]]
    assert command != machine["command"]
    return dict(machine, command=command)


def stuck_machine(nvme):
    """`x86-files-rewire` (or `x86-nvme-rewire`) with no kill from the root
    task: the first storage driver ends itself, at its Nth write or flush after
    the root task has armed it (the churn's first ask for a kill), as it does
    when its device does not stop
    (docs/restart-r5.md, "A driver that ends itself"). The option is
    `driver-stuck=N`, read only from the test kernels' options image. The file
    service is rewired onto the second instance and the pool must be whole."""
    name = "x86-nvme-stuck" if nvme else "x86-virtio-blk-stuck"
    base = nvme_restart_machine("on") if nvme else driver_restart_machine("on")
    old = os.path.join(OUT, base["name"] + "-stick.img")
    stick = os.path.join(OUT, name + "-stick.img")
    command = [a.replace(old, stick) for a in base["command"]]
    assert command != base["command"]
    note = "the " + ("NVMe" if nvme else "virtio-blk") + " driver ends itself as if its device did not stop; the file service is rewired"
    # N counts from the root task's arming, when the client's churn asks for its
    # first kill (the driver does not count the boot's writes before it), so
    # a small N lands inside the churn whatever the boot's timing.
    return dict(base, name=name, command=command, note=note, stuck=40, kills=1)


def nvme_giveup_machine():
    """As `nvme_restart_machine`, with one kill more than the policy allows:
    the NVMe driver is given up on, and the last start is the one that only
    flushes the drive and shuts it down (docs/restart-r5.md)."""
    stick = os.path.join(OUT, "x86-nvme-restart-giveup-stick.img")
    machine = nvme_machine("x86-nvme-restart-giveup", "the NVMe driver given up on, then one start to shut the drive down",
                           kernel="restart", restart=True, stale=False, driver=True, runner=run_driver_giveup)
    command = [a.replace(nvme_file(STICK, "restart"), stick) for a in machine["command"]]
    assert command != machine["command"]
    return dict(machine, command=command)


def driver_of(machine):
    return machine.get("driver", "vnet")


def card_line(machine):
    """What the driver says of the card it brought up."""
    if driver_of(machine) == "igb":
        return f"igb: 82576 CONFINED, MAC {NET_MAC}"
    return f"vnet: virtio-net CONFINED, MAC {NET_MAC}"


def net_machine(service=False, vnet=False, rewire=False, driver="vnet", name=None, shared=False):
    """`q35` with VT-d and one modern virtio-net NIC on QEMU's user network,
    with a packet capture of everything it sends and receives
    (docs/design-network.md 8.3). `romfile=` keeps iPXE's option ROM off it.
    The kernel embeds `vnet` alone, or with `service` the driver, the `net`
    service and its test client (stage N3); with "dhcp" the service takes its
    address from QEMU's DHCP server and resolves names through its DNS
    (stage N4). With "restart" the root task ends `net` (or, with `vnet`, the
    driver) while the client works, and the service restarts (stage N6,
    docs/restart-n6.md).

    With `driver` "igb" the card is QEMU's 82576 behind a PCIe root port at
    00:1d.0, as the laptop's M.2 slot, and the kernel embeds `igb` in `vnet`'s
    place (docs/design-laptop-network.md 4.6); `shared` puts that port beside
    another in one device, which the rule refuses."""
    name = name or ((("x86-vnet-rewire-race" if rewire == "race" else "x86-vnet-rewire-fallback" if rewire == "refuse" else "x86-vnet-rewire" if rewire else "x86-vnet-restart") if vnet else "x86-net-restart") if service == "restart" else None)
    nic = (
        f"virtio-net-pci,netdev=n0,addr=0x12,disable-legacy=on,iommu_platform=on,romfile=,mac={NET_MAC}",
    )
    if driver == "igb":
        # Not hot-plug, which the rule refuses (QEMU's ports are by default):
        # sharing the port's device is then the only fault of `shared`.
        ports = ("pcie-root-port,id=rp,chassis=1,addr=0x1d.0,hotplug=off,multifunction=on",
                 "pcie-root-port,id=rp2,chassis=2,addr=0x1d.1,hotplug=off") if shared \
            else ("pcie-root-port,id=rp,chassis=1,addr=0x1d.0,hotplug=off",)
        nic = ports + (f"igb,netdev=n0,bus=rp,romfile=,mac={NET_MAC}",)
    machine = x86(
        name or ("x86-net-dhcp-q35" if service == "dhcp" else "x86-net-tcp-q35" if service == "tcp"
                 else "x86-net-service-q35" if service else "x86-virtio-net-q35"),
        1,
        # The service keys its stack from a seeded generator and refuses to
        # start without one: a CPU with RDSEED seeds it.
        cpu="max" if service else None,
        entropy=("seed", "generator") if service else X86_ENTROPY,
        devices=("intel-iommu,intremap=on",) + nic,
        note=("one igb NIC behind a root port on slirp" if driver == "igb" else "one virtio-net-pci NIC on slirp, confined")
             + (", the net service ended and restarted under a client" if service == "restart" and not vnet
                else ", the driver ended twice in a row, the second time before net was told: the cascade runs"
                if service == "restart" and rewire == "race"
                else ", the driver ended; the rewire of net is refused on purpose, so the cascade restarts it"
                if service == "restart" and rewire == "refuse"
                else ", the driver ended and restarted, the net service kept (lease, session and one TCP connection)"
                if service == "restart" and rewire
                else ", the driver ended and restarted under a client" if service == "restart"
                else ", the net service on DHCP and DNS" if service == "dhcp"
                else ", the net service with TCP to an echo server on the host" if service == "tcp"
                else ", the net service" if service else ""),
    )
    command = []
    args = machine["command"]
    skip = False
    for i, arg in enumerate(args):
        if skip:
            skip = False
            continue
        if arg == "-net" and args[i + 1] == "none":
            skip = True
            continue
        if arg == f"if=none,id=stick,format=raw,snapshot=on,file={STICK}":
            stick = os.path.join(OUT, name + "-stick.img") if service == "restart" else net_file(STICK, net_key(service, driver))
            arg = f"if=none,id=stick,format=raw,snapshot=on,file={stick}"
        if arg == "-device" and args[i + 1].startswith(("virtio-net-pci", "igb,")):
            command += ["-netdev", "user,id=n0",
                        "-object", f"filter-dump,id=d0,netdev=n0,file={PCAP}"]
        command.append(arg)
    return dict(machine, command=command, variants=False, net=True, service=service, vnet=vnet, rewire=rewire,
                driver=driver, kernels=(net_key(service, driver),))


def igb_machine(kind):
    """The lines of docs/design-laptop-network.md 4.6 for L2. A line of several
    boots checks each as the virtio line of the same kind does."""
    def boot(label, **wanted):
        return label, net_machine(driver="igb", name=f"x86-igb-{kind}-{label}", **wanted)

    if kind == "shared":
        machine = net_machine(service="tcp", driver="igb", name="x86-igb-shared", shared=True)
        return dict(machine, refused=True,
                    note="an igb behind a root port that shares its device: refused, nothing claimed")
    if kind == "rootport":
        boots = [boot("dhcp", service="dhcp"), boot("tcp", service="tcp")]
        note = "igb behind a root port at 00:1d.0: DHCP, ping, UDP and TCP, the card restarted once under the first frame"
    else:
        boots = [boot("cascade", service="restart", vnet=True),
                 boot("rewire", service="restart", vnet=True, rewire=True),
                 boot("race", service="restart", vnet=True, rewire="race")]
        note = ("igb ended and restarted under a client: the cascade, the rewire under traffic, and a second end "
                "just after a restart, before net is told (the driver stopping its card or waiting for ATTACH; "
                "not inside device::start)")
    first = boots[0][1]
    return dict(first, name=f"x86-igb-{kind}", boots=boots, note=note,
                kernels=tuple(dict.fromkeys(k for _, m in boots for k in m["kernels"])))


def igb_accounts(text, problems):
    """Every transmit buffer the stack asked `igb` to send is back with it or
    with the card, and nothing faulted."""
    rounds = re.findall(r"^igb: transmit: (\d+) asked, (\d+) completed, (\d+) with the card, (\d+) dropped",
                        text, re.MULTILINE)
    # No boot of these lines gives the driver a cause to reset its card.
    resets = re.findall(r"^igb: .* frames received, .* (\d+) resets, ", text, re.MULTILINE)
    if any(int(n) for n in resets):
        problems.append(f"igb counted resets: {resets}")
    if "igb: the card broke a ring rule" in text:
        problems.append("igb restarted its card for a fault")
    if not rounds:
        problems.append("no 'igb: transmit' count")
    for asked, completed, held, _ in rounds:
        if int(asked) != int(completed) + int(held):
            problems.append(f"igb: {asked} buffers asked to be sent, {completed} given back and {held} with the card")
    return [tuple(map(int, r)) for r in rounds]


def check_rootport(text, problems):
    """What the `igb` boots that kill nothing show beside the stack's lines."""
    problems += expect_lines(text, (
        "igb: at the hand-over receive was off, transmit off; stopped and reset",
        "igb: the RX interrupt is the device's message",
        "igb: link up after ",
        "igb: self-test: one restart on purpose",
        "igb: device reset at the end",
        "igb: stopped",
    ))
    rounds = igb_accounts(text, problems)
    # The frame that found the card just restarted, without a link, is dropped
    # and its buffer given back.
    if rounds and not rounds[0][3]:
        problems.append("no frame was dropped with the link down, under the restart on purpose")
    counts = re.search(r"^igb: (\d+) frames received, (\d+) sent, (\d+) runts, (\d+) resets, "
                       r"(\d+) message interrupts, (\d+) DMA faults", text, re.MULTILINE)
    if not counts:
        problems.append("no igb counts")
    else:
        received, sent, _, resets, interrupts, faults = map(int, counts.groups())
        if resets or faults or not received or not sent or not interrupts:
            problems.append(f"igb: {received} received, {sent} sent, {resets} resets, {interrupts} interrupts, "
                            f"{faults} DMA faults")
    for bad in ("net: link down", "igb: link down", "polling every millisecond", "no link after"):
        if bad in text:
            problems.append(f"saw '{bad}'")


def finish_refused(machine, text, got, pcap):
    """The card behind a port that shares its device: the root task refuses it
    before the claim, no driver runs and nothing is sent."""
    refused = "root: WRONG, the network card is not confined; refused before the claim"
    problems = [] if refused in text else [f"missing '{refused}'"]
    for started in (r"^igb: ", r"^net: ", r"^netcheck: "):
        found = re.search(started + r".*$", text, re.MULTILINE)
        if found:
            problems.append(f"saw '{found.group(0)}'")
    if "panic" in text:
        problems.append("saw 'panic'")
    frames = read_pcap(pcap) if os.path.exists(pcap) else None
    if frames is None:
        problems.append("no packet capture, or not Ethernet pcap")
    elif any(f[6:12] == mac_bytes(NET_MAC) for f in frames) or got:
        problems.append("something was sent from the card")
    return text, problems, []


def read_pcap(path):
    """The frames of a classic pcap file of Ethernet (link type 1), in order.
    QEMU's `filter-dump` writes these."""
    with open(path, "rb") as f:
        data = f.read()
    if len(data) < 24:
        return None
    magic = struct.unpack_from("<I", data)[0]
    order = "<" if magic in (0xa1b2c3d4, 0xa1b23c4d) else ">" if magic in (0xd4c3b2a1, 0x4d3cb2a1) else None
    if order is None or struct.unpack_from(order + "I", data, 20)[0] != 1:
        return None
    frames, at = [], 24
    while at + 16 <= len(data):
        length = struct.unpack_from(order + "I", data, at + 8)[0]
        frames.append(data[at + 16:at + 16 + length])
        at += 16 + length
    return frames


def internet_checksum(data):
    if len(data) % 2:
        data += b"\0"
    total = sum(struct.unpack(f"!{len(data) // 2}H", data))
    while total >> 16:
        total = (total & 0xffff) + (total >> 16)
    return total


def mac_bytes(text):
    return bytes(int(part, 16) for part in text.split(":"))


def parse_frame(frame):
    """What the checks need of one frame, or a reason it is malformed:
    (kind, details) with kind "arp", "icmp", "udp" or "other"."""
    if len(frame) < 14:
        return "bad", "shorter than an Ethernet header"
    ethertype = struct.unpack_from("!H", frame, 12)[0]
    payload = frame[14:]
    if ethertype == 0x0806:
        if len(payload) < 28 or payload[:8] not in (bytes.fromhex("0001080006040001"), bytes.fromhex("0001080006040002")):
            return "bad", "malformed ARP"
        return "arp", dict(op=payload[7], sha=payload[8:14], spa=payload[14:18], tpa=payload[24:28])
    if ethertype != 0x0800:
        return "other", dict(ethertype=ethertype)
    if len(payload) < 20 or payload[0] >> 4 != 4:
        return "bad", "malformed IPv4"
    ihl = (payload[0] & 15) * 4
    total = struct.unpack_from("!H", payload, 2)[0]
    if ihl < 20 or total < ihl or total > len(payload) or internet_checksum(payload[:ihl]) != 0xffff:
        return "bad", "IPv4 header length or checksum wrong"
    proto, src, dst, body = payload[9], payload[12:16], payload[16:20], payload[ihl:total]
    if proto == 1:
        if len(body) < 8 or internet_checksum(body) != 0xffff:
            return "bad", "ICMP checksum wrong"
        return "icmp", dict(src=src, dst=dst, type=body[0])
    if proto == 17:
        if len(body) < 8 or struct.unpack_from("!H", body, 4)[0] != len(body):
            return "bad", "UDP length wrong"
        if struct.unpack_from("!H", body, 6)[0]:
            pseudo = src + dst + struct.pack("!BBH", 0, 17, len(body))
            if internet_checksum(pseudo + body) != 0xffff:
                return "bad", "UDP checksum wrong"
        sport, dport = struct.unpack_from("!HH", body)
        return "udp", dict(src=src, dst=dst, sport=sport, dport=dport, data=body[8:])
    if proto == 6:
        if len(body) < 20 or (body[12] >> 4) * 4 < 20 or (body[12] >> 4) * 4 > len(body):
            return "bad", "TCP header length wrong"
        pseudo = src + dst + struct.pack("!BBH", 0, 6, len(body))
        if internet_checksum(pseudo + body) != 0xffff:
            return "bad", "TCP checksum wrong"
        sport, dport, seq = struct.unpack_from("!HHI", body)
        return "tcp", dict(src=src, dst=dst, sport=sport, dport=dport, seq=seq, flags=body[13],
                           data=body[(body[12] >> 4) * 4:])
    return "other", dict(proto=proto, src=src, dst=dst)


def check_pcap(frames, service=False, answered=0, resolved=()):
    """From outside the guest (docs/design-network.md 8.3): what left the
    machine is well-formed, from our MAC and address, and only what `vnet`
    sends; the exchanges the log claims are there. Returns problems and
    notes."""
    ours, slirp = mac_bytes(NET_MAC), mac_bytes(SLIRP_MAC)
    guest, gateway, resolver = bytes([10, 0, 2, 15]), bytes([10, 0, 2, 2]), bytes([10, 0, 2, 3])
    dhcp = service == "dhcp"
    tcp = service == "tcp"
    syn_seqs = []
    problems, notes, seen = [], [], set()
    dhcp_in, query_ids = 0, {}
    for n, frame in enumerate(frames):
        kind, info = parse_frame(frame)
        outgoing = frame[6:12] == ours
        if kind == "bad":
            problems.append(f"pcap frame {n} ({'out' if outgoing else 'in'}): {info}")
            continue
        if outgoing and dhcp and dhcp_in < 2:
            # Before the OFFER and the ACK are in, nothing but DHCP may leave
            # (no ARP, no ping, no query); OVMF's IPv6 is from before the hand-over.
            is_dhcp = kind == "udp" and (info["sport"], info["dport"]) == (68, 67)
            if not is_dhcp and not (kind == "other" and info.get("ethertype") == 0x86dd):
                problems.append(f"pcap frame {n}: {kind} left before the lease was acknowledged")
        if outgoing:
            if kind == "arp" and info["sha"] == ours and info["spa"] == guest:
                seen.add("arp request" if info["op"] == 1 and info["tpa"] == gateway else "arp reply out")
            elif kind == "icmp" and info["src"] == guest and (not service or info["dst"] == gateway) \
                    and info["type"] == 8:
                # An echo request (type 8): not any ICMP that happens to leave.
                seen.add("ping out")
            elif kind == "udp" and info["src"] == guest and info["dst"] == gateway \
                    and (info["sport"], info["dport"]) == (NET_SERVICE_PORT if service else NET_GUEST_PORT, NET_PORT) \
                    and info["data"] == (NET_SERVICE_PAYLOAD if service else NET_PAYLOAD):
                seen.add("udp out")
            elif dhcp and kind == "udp" and info["src"] == bytes(4) and info["dst"] == bytes([255] * 4) \
                    and (info["sport"], info["dport"]) == (68, 67) and frame[:6] == b"\xff" * 6:
                # DISCOVER or REQUEST: from no address, to everyone.
                seen.add("dhcp out")
            elif dhcp and kind == "udp" and info["src"] == guest and info["dst"] == resolver and info["dport"] == 53 \
                    and info["sport"] >= 49152:
                # A name's query: to the resolver the lease named, from an ephemeral port.
                seen.add("dns out")
                data = info["data"]
                labels, at = [], 12
                while at < len(data) and data[at] and at + 1 + data[at] <= len(data):
                    labels.append(data[at + 1:at + 1 + data[at]].lower())
                    at += 1 + data[at]
                query_ids.setdefault(b".".join(labels).decode("latin-1"), set()).add(data[:2])
            elif tcp and kind == "tcp" and info["src"] == guest and info["dst"] == gateway \
                    and info["dport"] == NET_TCP_PORT and info["sport"] >= 49152:
                # The only TCP the grants allow out: the host's echo server,
                # from an ephemeral port. (A loopback segment on the wire
                # would be to the guest's own address and fall to the last case.)
                if info["flags"] & 0x12 == 0x02:
                    seen.add("tcp syn")
                    syn_seqs.append(info["seq"])
                if info["data"]:
                    seen.add("tcp data out")
                if info["flags"] & 0x01:
                    seen.add("tcp fin out")
                seen.add("tcp out")
            elif service and kind in ("udp", "icmp", "tcp") and info.get("dst") not in (gateway,):
                # The grants allow one host: nothing else may leave, not
                # even a datagram the service was asked for and refused.
                problems.append(f"pcap frame {n}: the service sent {kind} to {info.get('dst')}, outside every grant")
            elif not seen and kind == "other" and info.get("ethertype") == 0x86dd:
                # OVMF's IPv6 neighbour discovery, before vnet owns the NIC.
                notes.append("the firmware sent IPv6 before the hand-over")
            else:
                problems.append(f"pcap frame {n}: our MAC sent something vnet does not send ({kind} {info}); "
                                "the firmware may have used the NIC")
        elif frame[6:12] == slirp:
            if kind == "arp" and info["op"] == 2 and info["spa"] == gateway and frame[:6] == ours:
                seen.add("arp reply in")
            elif kind == "icmp" and info["type"] == 0 and info["src"] == gateway:
                seen.add("ping answered")
            elif kind == "udp" and info["src"] == gateway and info["sport"] == NET_PORT:
                seen.add("udp in")
            elif kind == "udp" and (info["sport"], info["dport"]) == (67, 68):
                seen.add("dhcp in")
                dhcp_in += 1
            elif tcp and kind == "tcp" and info["src"] == gateway and info["sport"] == NET_TCP_PORT:
                if info["flags"] & 0x12 == 0x12:
                    seen.add("tcp synack")
                if info["data"]:
                    seen.add("tcp data in")
                seen.add("tcp in")
            elif kind == "udp" and info["src"] == resolver and info["sport"] == 53:
                seen.add("dns in")
    wanted = ("arp request", "arp reply in", "udp out", "udp in") + (("ping out",) if service else ()) \
        + (("dhcp out", "dhcp in", "dns out") + (("dns in",) if answered else ()) if dhcp else ()) \
        + (("tcp out", "tcp in", "tcp syn", "tcp synack", "tcp data out", "tcp data in", "tcp fin out") if tcp else ())
    for name in resolved:
        # A name answered from the session's cache is not asked again: one
        # id (retransmits keep it) however many times it was resolved.
        if len(query_ids.get(name, ())) != 1:
            problems.append(f"pcap: {len(query_ids.get(name, ()))} query ids for {name}, expected one")
    for want in wanted:
        if want not in seen:
            problems.append(f"pcap: no {want}")
    if tcp and len(set(syn_seqs)) < 1:
        problems.append("pcap: no TCP SYN")
    if tcp and syn_seqs and all(seq < 1 << 16 for seq in syn_seqs):
        # A smoke check only: the stack's ISNs are not shown to be good here
        # (service_tcp.rs tests the key and the four-tuple); this catches a
        # counter that starts at zero.
        problems.append(f"pcap: the initial sequence numbers {syn_seqs} look unrandomised")
    notes.append("slirp answered ICMP echo to 10.0.2.2" if "ping answered" in seen
                 else "slirp did not answer ICMP echo to 10.0.2.2")
    return problems, notes


def slirp_present():
    """Whether this QEMU has the user network (libslirp)."""
    out = subprocess.run(["qemu-system-x86_64", "-netdev", "help"], capture_output=True, text=True)
    return re.search(r"^user$", out.stdout, re.MULTILINE) is not None


def run_net(machine, name, log, timeout):
    """Boots the NIC machine with a UDP listener on the host's loopback,
    which answers each datagram, and checks the log, the listener and the
    packet capture."""
    if "boots" in machine:
        text, problems, notes = "", [], []
        for label, boot in machine["boots"]:
            one = dict(boot, **{k: machine[k] for k in ("kills", "seed") if k in machine})
            said, found, noted = run_net(one, f"{name}-{label}", f"{log}.{label}", timeout)
            text += f"\n===== {label} =====\n{said}"
            problems += [f"{label}: {p}" for p in found]
            notes += [f"{label}: {n}" for n in noted if n]
        with open(log, "w") as f:
            f.write(text)
        return text, problems, notes
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"], []
    pcap = os.path.join(OUT, name + ".pcap")
    if os.path.exists(pcap):
        os.remove(pcap)
    listener = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        listener.bind(("127.0.0.1", NET_PORT))
    except OSError as error:
        return "", [f"could not listen on 127.0.0.1:{NET_PORT}: {error}"], []
    listener.settimeout(0.2)
    got, stop = [], threading.Event()

    def serve():
        while not stop.is_set():
            try:
                data, peer = listener.recvfrom(2048)
            except socket.timeout:
                continue
            except OSError:
                return
            got.append((data, peer))
            listener.sendto(b"host saw: " + data, peer)

    server = threading.Thread(target=serve, daemon=True)
    server.start()
    # The TCP echo server (stage N5): reads until the guest closes its side,
    # sends everything back as it comes, and closes after the end of the stream.
    echoes, tcp_server, tcp_thread = [], None, None
    if machine.get("service") in ("tcp", "restart"):
        tcp_server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        tcp_server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            tcp_server.bind(("127.0.0.1", NET_TCP_PORT))
        except OSError as error:
            stop.set()
            server.join()
            listener.close()
            return "", [f"could not listen on 127.0.0.1:{NET_TCP_PORT}: {error}"], []
        tcp_server.listen(4)
        tcp_server.settimeout(0.2)

        def echo():
            while not stop.is_set():
                try:
                    conn, _ = tcp_server.accept()
                except socket.timeout:
                    continue
                except OSError:
                    return
                conn.settimeout(5)
                total = 0
                try:
                    while True:
                        data = conn.recv(65536)
                        if not data:
                            break
                        total += len(data)
                        conn.sendall(data)
                    echoes.append((total, True))
                    conn.shutdown(socket.SHUT_WR)
                except OSError:
                    echoes.append((total, False))
                finally:
                    conn.close()

        tcp_thread = threading.Thread(target=echo, daemon=True)
        tcp_thread.start()
    try:
        command = [arg.replace(PCAP, pcap) for arg in machine["command"]]
        if machine.get("service") == "restart":
            # The stick carries this run's seed, kills and target in its options file.
            options = f"kill-seed={machine['seed']} service-kills={machine['kills']} " \
                      f"net-kill={'vnet' if machine['vnet'] else 'net'} " \
                      f"net-rewire={'refuse' if machine.get('rewire') == 'refuse' else 'on' if machine.get('rewire') else 'off'}" \
                      f"{' net-race=on' if machine.get('rewire') == 'race' else ''}\n"
            make_stick(in_net_target(X86_KERNEL, net_key("restart", driver_of(machine))),
                       os.path.join(OUT, machine["name"] + "-stick.img"),
                       options=options.encode())
        text = boot_once(command, log, timeout)
    finally:
        stop.set()
        server.join()
        if tcp_thread:
            tcp_thread.join()
            tcp_server.close()
        listener.close()
    if machine.get("refused"):
        return finish_refused(machine, text, got, pcap)
    service = machine.get("service", False)
    if service:
        machine["echoes"] = echoes
        if service == "restart" and machine.get("rewire") == "race":
            return finish_race(machine, text, got, pcap)
        if service == "restart" and machine.get("rewire") is True:
            return finish_rewire(machine, text, got, pcap)
        if service == "restart":
            return finish_restart(machine, text, got, pcap)
        return finish_service(machine, text, got, pcap)
    problems = expect_lines(text, (
        f"vnet: virtio-net CONFINED, MAC {NET_MAC}",
        "vnet: the RX interrupt is the device's message",
        f"vnet: ARP: 10.0.2.2 is at {SLIRP_MAC}",
        "vnet: self-test: one reset on purpose",
        f"vnet: UDP datagram sent to 10.0.2.2:{NET_PORT}",
        f'vnet: the host answered the UDP datagram: "host saw: {NET_PAYLOAD.decode()}"',
        "vnet: device reset at the end",
        "vnet: stopped",
        "root: vnet ended",
    ))
    counts = re.search(r"vnet: (\d+) frames received, (\d+) sent, (\d+) runts, (\d+) resets, "
                       r"(\d+) message interrupts, (\d+) DMA faults", text)
    if not counts:
        problems.append("no vnet counts")
    else:
        received, sent, _, resets, interrupts, faults = map(int, counts.groups())
        if resets != 1 or faults:
            problems.append(f"{resets} resets and {faults} DMA faults, expected the one on purpose and none")
        if not received or not sent or not interrupts:
            problems.append("no frames, or no message interrupt, counted")
    for bad in ("WRONG", "panic"):
        if bad in text:
            problems.append(f"saw '{bad}'")
    if not any(data == NET_PAYLOAD and peer[0] == "127.0.0.1" for data, peer in got):
        problems.append(f"the host's listener got no '{NET_PAYLOAD.decode()}' ({len(got)} datagrams)")
    frames = read_pcap(pcap) if os.path.exists(pcap) else None
    notes = []
    if frames is None:
        problems.append("no packet capture, or not Ethernet pcap")
    else:
        found, notes = check_pcap(frames, service)
        problems += found
    status = re.search(r"vnet: device status at the hand-over was (0x[0-9a-f]+)", text)
    if status:
        notes.append("OVMF left the NIC alone (status 0 at the hand-over)" if status.group(1) == "0x0"
                     else f"the firmware left the NIC at status {status.group(1)}; vnet reset it")
    return text, problems, notes


def finish_service(machine, text, got, pcap):
    """The log, the listener and the capture of the machine that boots the
    `net` service and its test client (stage N3), and with "dhcp" the service
    that gets its address from DHCP and resolves names (stage N4)."""
    dhcp = machine.get("service") == "dhcp"
    tcp = machine.get("service") == "tcp"
    d = driver_of(machine)
    problems = expect_lines(text, (
        card_line(machine),
        f"{d}: the stack is attached",
        f"net: attached to vnet, MAC {NET_MAC}",
    ) + ((
        "net: DHCP, link up; serving",
        "net: lease 10.0.2.15/24, router 10.0.2.2, dns 10.0.2.3, ",
        "netcheck: lease 10.0.2.15/24 router 10.0.2.2 dns 10.0.2.3, ",
        "netcheck: the lease is the documented one",
        "netcheck: 5 requests outside the grant or not names were refused",
        "netcheck: the resolver was asked (",
    ) if dhcp else (
        "net: 10.0.2.15 link up, gateway 10.0.2.2; serving",
    )) + (
        "netcheck: derived a grant for 10.0.2.2 port 40815",
        "netcheck: 5 attempts to widen the grant were refused",
        f'netcheck: the host answered the UDP datagram: "host saw: {NET_SERVICE_PAYLOAD.decode()}"',
        "netcheck: 8 requests outside the grant were refused",
        "netcheck: a session of the largest pool was opened; memory larger than that was refused",
        "netcheck: two sessions exchanged datagrams over 10.0.2.15",
        "netcheck: two sockets of one session each got their own datagram",
        "netcheck: a grant with no sockets has one session and costs quota",
        "netcheck: after REVOKE the grant's sockets, sessions, endpoints and the grant are gone",
        "netcheck: the quota is back",
    ) + ((
        f"netcheck: TCP echo with the host over 10.0.2.2:{NET_TCP_PORT}: {NET_TCP_BYTES} bytes each way",
        "netcheck: the host saw the end of our stream and closed its side",
        "netcheck: TCP between two sessions over 10.0.2.15: 16384 bytes each way, then the end of the stream",
        "netcheck: 6 connections in a row from one session (TIME-WAIT made room)",
        "netcheck: 12 TCP requests outside the grants were refused",
        "netcheck: after REVOKE the TCP sockets are gone",
        "netcheck: the TCP quota is back",
    ) if tcp else ()) + (
        "netcheck: done",
        "root: netcheck ended",
        "net: 256 of 256 transmit buffers free at the end",
        "root: net ended",
        f"{d}: the stack's memory is gone; device reset",
        f"root: {d} ended",
    ))
    if d == "igb":
        check_rootport(text, problems)
    if dhcp:
        # slirp forwards to the host's resolver, so what it says is the host's:
        # only reported. That the service asked it is checked in the capture,
        # and that an answer came back whenever netcheck says one did.
        resolved = re.findall(r"netcheck: (\S+) is (\d+\.\d+\.\d+\.\d+) \(", text)
        counts = re.search(r"netcheck: the resolver was asked \((\d+) of (\d+) names answered", text)
        answered = int(counts.group(1)) if counts else 0
        dns_report = [f"{name} resolved to {ip}" for name, ip in resolved] or [
            "no name had an address" + ("" if answered else ": the host's resolver did not answer (offline?)")]
        machine["dns_report"] = "; ".join(dns_report)
        machine["dns_answered"] = answered
        machine["dns_names"] = [name for name, _ in resolved]
    if not any(data == NET_SERVICE_PAYLOAD and peer[0] == "127.0.0.1" for data, peer in got):
        problems.append(f"the host's listener got no '{NET_SERVICE_PAYLOAD.decode()}' ({len(got)} datagrams)")
    if tcp:
        echoes = machine.get("echoes", [])
        if (NET_TCP_BYTES, True) not in echoes:
            problems.append(f"the host's echo server saw {echoes}, wanted {NET_TCP_BYTES} bytes and an orderly end")
    for bad in ("WRONG", "panic"):
        if bad in text:
            problems.append(f"saw '{bad}'")
    # A crash in `net` or `vnet` is not to be absorbed by the supervisor here.
    if re.search(r"^root: (net|vnet) (restarted|given up)|^root: could not start the network", text, re.MULTILINE):
        problems.append("a network service was restarted or given up in a run that kills nothing")
    frames = read_pcap(pcap) if os.path.exists(pcap) else None
    notes = []
    if frames is None:
        problems.append("no packet capture, or not Ethernet pcap")
    else:
        found, notes = check_pcap(frames, "dhcp" if dhcp else "tcp" if tcp else True,
                                  answered=machine.get("dns_answered", 0), resolved=machine.get("dns_names", []))
        problems += found
        if dhcp:
            notes.append(machine.get("dns_report", ""))
    return text, problems, notes


def dhcp_type(data):
    """The DHCP message type (option 53) of a BOOTP payload, or None: the
    options start after the 236-byte header and the magic cookie."""
    if len(data) < 241 or data[236:240] != b"\x63\x82\x53\x63":
        return None
    at = 240
    while at < len(data):
        code = data[at]
        if code == 255:
            return None
        if code == 0:
            at += 1
            continue
        if at + 1 >= len(data) or at + 2 + data[at + 1] > len(data):
            return None
        if code == 53 and data[at + 1] == 1:
            return data[at + 2]
        at += 2 + data[at + 1]
    return None


def check_restart_pcap(frames, kills, rewire=False):
    """From outside the guest, over a run that ends `net` (or `vnet`) `kills`
    times (docs/restart-n6.md): what left the machine is well-formed and from
    our MAC and address, and only what the client and the service send:
    DHCP, ARP, one ICMP echo, one UDP datagram and one TCP echo to the host
    per round, nothing forged, nothing to any other host or port. Each
    new instance of the stack starts with a DHCP DISCOVER, and nothing but
    DHCP leaves between it and the lease. With `rewire` (docs/restart-w1.md)
    there is one stack for the whole run: one DISCOVER, REQUEST and ACK, one
    ICMP echo, a datagram after every end, exactly two TCP connections (the
    round's echo and the one kept across every end), and no RST from us.
    Returns problems and notes."""
    ours, slirp = mac_bytes(NET_MAC), mac_bytes(SLIRP_MAC)
    guest, gateway = bytes([10, 0, 2, 15]), bytes([10, 0, 2, 2])
    problems, notes = [], []
    discovers = requests = acks = 0
    in_exchange = False
    rsts = 0
    rounds = {"icmp": 0, "udp": 0, "syn": 0}
    for n, frame in enumerate(frames):
        kind, info = parse_frame(frame)
        if kind == "bad":
            problems.append(f"pcap frame {n}: {info}")
            continue
        if frame[6:12] == slirp:
            if kind == "udp" and (info["sport"], info["dport"]) == (67, 68) and dhcp_type(info["data"]) == 5:
                # The server's ACK: the lease exchange is over.
                acks += 1
                in_exchange = False
            continue
        if frame[6:12] != ours:
            continue
        what = None
        if kind == "udp" and info["src"] == bytes(4) and info["dst"] == bytes([255] * 4) \
                and (info["sport"], info["dport"]) == (68, 67) and frame[:6] == b"\xff" * 6:
            kind_of = dhcp_type(info["data"])
            if kind_of == 1:
                discovers += 1
                in_exchange = True
            elif kind_of == 3:
                requests += 1
            what = "dhcp"
        elif in_exchange:
            # After a DISCOVER and before the lease is in: nothing but DHCP leaves.
            if kind == "other" and info.get("ethertype") == 0x86dd:
                what = "ipv6"
            else:
                problems.append(f"pcap frame {n}: {kind} left between a DISCOVER and the end of the lease exchange")
                continue
        elif kind == "arp" and info["sha"] == ours and info["spa"] == guest and info["tpa"] == gateway \
                and info["op"] in (1, 2):
            # Who has the gateway; or an answer about ourselves, to it.
            what = "arp"
        elif kind == "icmp" and info["src"] == guest and info["dst"] == gateway and info["type"] == 8:
            what = "icmp"
            rounds["icmp"] += 1
        elif kind == "udp" and info["src"] == guest and info["dst"] == gateway \
                and (info["sport"], info["dport"]) == (NET_SERVICE_PORT, NET_PORT) \
                and info["data"] == NET_SERVICE_PAYLOAD:
            what = "udp"
            rounds["udp"] += 1
        elif kind == "tcp" and info["src"] == guest and info["dst"] == gateway \
                and info["dport"] == NET_TCP_PORT and info["sport"] >= 49152:
            what = "tcp"
            if info["flags"] & 0x12 == 0x02:
                rounds["syn"] += 1
            if info["flags"] & 0x04:
                rsts += 1
        elif kind == "other" and info.get("ethertype") == 0x86dd and not discovers:
            what = "ipv6"
        if what is None:
            problems.append(f"pcap frame {n}: our MAC sent something nothing here sends ({kind} {info})")
    stacks = 1 if rewire else kills + 1
    if discovers != stacks:
        problems.append(f"pcap: {discovers} DHCP DISCOVERs, wanted one for each of {stacks} instances")
    if requests != stacks:
        problems.append(f"pcap: {requests} DHCP REQUESTs, wanted {stacks}")
    if acks != stacks:
        problems.append(f"pcap: {acks} DHCP ACKs, wanted {stacks}")
    if rewire:
        if rounds["icmp"] < 1 or rounds["udp"] < kills + 1 or rounds["syn"] != 2:
            problems.append(f"pcap: {rounds}, wanted 2 TCP connections, a ping and {kills + 1} datagrams at least")
        if rsts:
            problems.append(f"pcap: {rsts} RSTs from the guest: a connection was reset")
    elif rounds["icmp"] < kills + 1 or rounds["udp"] < kills + 1 or rounds["syn"] < kills + 1:
        problems.append(f"pcap: {rounds}, wanted at least {kills + 1} of each")
    notes.append(f"{discovers} DISCOVERs, {requests} REQUESTs, {acks} ACKs, {rounds['icmp']} pings, {rounds['udp']} datagrams, "
                 f"{rounds['syn']} TCP connections, {rsts} RSTs from the guest")
    return problems, notes


def check_handovers(text, kills, problems):
    """Every `igb` stops the card as it finds it, and the first finds it off."""
    found = re.findall(r"^igb: at the hand-over receive was (on|off), transmit (on|off); stopped and reset$",
                       text, re.MULTILINE)
    if len(found) != kills + 1:
        problems.append(f"{len(found)} of 'igb: at the hand-over', wanted {kills + 1}")
    if found and found[0] != ("off", "off"):
        problems.append(f"the first driver found the card running: {found[0]}")


def finish_restart(machine, text, got, pcap):
    """The log, the host's listeners and the capture of a run that ended `net`
    (or `vnet`) `kills` times under a client (docs/restart-n6.md)."""
    kills, vnet, d = machine["kills"], machine["vnet"], driver_of(machine)
    target = "vnet" if vnet else "net"
    lines = [
        card_line(machine),
        f"netcheck: restart test: {kills} ends of {target}, seed {machine['seed']}",
        "netcheck: before the first end: ping, UDP and TCP echo work",
        f"netcheck: restart churn done: {kills} restarts, ",
        "netcheck: done",
        "root: netcheck ended",
        "net: 256 of 256 transmit buffers free at the end",
        "root: net ended",
        f"{d}: stopped",
        f"root: {d} ended",
        f"root: the network services were restarted {kills} times",
    ]
    for k in range(1, kills + 1):
        lines += [f"netcheck: restart {k}: the grant answers GONE",
                  f"netcheck: restart {k}: ping, UDP and TCP echo work again"]
    problems = expect_lines(text, lines)

    def count(pattern):
        return len(re.findall(pattern, text, re.MULTILINE))

    def want(pattern, n, what):
        if count(pattern) != n:
            problems.append(f"{count(pattern)} of '{what}', wanted {n}")

    ended = d if vnet else "net"
    want(f"^root: ended {ended}, as the test asked$", kills, f"root: ended {ended}, as the test asked")
    if machine.get("rewire") == "refuse":
        # A rewire was planned and failed each time; the cascade ran after it.
        want(r"^root: net did not attach to the new vnet; ending it, as the cascade does$", kills, "root: net did not attach")
    else:
        want(r"^root: net did not attach to the new vnet", 0, "root: net did not attach")
    want(rf"^netcheck: lease 10\.0\.2\.15/24 after ", kills + 1, "netcheck: lease")
    want(r"^net: lease 10\.0\.2\.15/24, router 10\.0\.2\.2, dns 10\.0\.2\.3, ", kills + 1, "net: lease")
    want(rf"^{d}: the stack is attached$", kills + 1, f"{d}: the stack is attached")
    want(r"^net: attached to vnet, ", kills + 1, "net: attached to vnet")
    # Every instance after the first has a number nobody else had.
    for k in range(1, kills + 1):
        if not re.search(rf"^root: net restarted \(instance {k}, ", text, re.MULTILINE):
            problems.append(f"missing 'root: net restarted (instance {k},'")
        if vnet and not re.search(rf"^root: {d} restarted \(instance {k}, ", text, re.MULTILINE):
            problems.append(f"missing 'root: {d} restarted (instance {k},'")
    if d == "igb":
        check_handovers(text, kills, problems)
    elif vnet:
        # A new driver finds the device as the old one left it, and resets it
        # before it attaches a DMA space of its own.
        want(r"^vnet: device status at the hand-over was ", kills + 1, "vnet: device status at the hand-over")
        left = re.findall(r"^vnet: device status at the hand-over was (0x[0-9a-f]+); reset$", text, re.MULTILINE)
        if len(left) == kills + 1 and left[0] != "0x0":
            problems.append(f"the first driver found the NIC at status {left[0]}")
    else:
        want(r"^vnet: device status at the hand-over was ", 1, "vnet: device status at the hand-over")
        if count(rf"^{d}: the stack's memory is gone; device reset$") < kills + 1:
            problems.append(f"{d} did not see every stack's memory go")
    for bad in ("WRONG", "panic", "device retired", "given up", "did not reset", "did not take", "refused a call"):
        if bad in text:
            problems.append(f"saw '{bad}'")
    # The message interrupt is made once and bound again each round: no round
    # falls back to polling, and each driver instance says it once per round.
    if "polling every millisecond" in text:
        problems.append("a round fell back to polling: the message interrupt was not kept")
    want(rf"^{d}: the RX interrupt is the device's message$", kills + 1, f"{d}: the RX interrupt is the device's message")
    if d == "igb":
        igb_accounts(text, problems)
    # Quiet NIC: a new driver finds the device with DRIVER_OK (0x4) cleared, as bus
    # mastering went off when the old space went; and nothing faulted.
    left = re.findall(r"^vnet: device status at the hand-over was (0x[0-9a-f]+); reset$", text, re.MULTILINE)
    for i, status in enumerate(left[1:], 1):
        if int(status, 16) & 0x4:
            problems.append(f"driver {i} found the NIC still running (status {status}) at the hand-over")
    faults = [int(f) for f in re.findall(r"(\d+) DMA faults", text)]
    notes = []
    if any(faults):
        problems.append(f"DMA faults counted by the drivers: {faults}")
    landed = len(re.findall(r"one of them unanswered", text))
    notes.append(f"{landed} of {kills} ends landed among a request")
    served = sum(1 for data, peer in got if data == NET_SERVICE_PAYLOAD and peer[0] == "127.0.0.1")
    if served < kills + 1:
        problems.append(f"the host's listener saw {served} datagrams, wanted at least {kills + 1}")
    echoes = machine.get("echoes", [])
    whole = sum(1 for e in echoes if e == (2048, True))
    if whole < kills + 1:
        problems.append(f"the host's echo server saw {echoes}, wanted {kills + 1} whole echoes of 2048 bytes")
    frames = read_pcap(pcap) if os.path.exists(pcap) else None
    if frames is None:
        problems.append("no packet capture, or not Ethernet pcap")
    else:
        found, more = check_restart_pcap(frames, kills)
        problems += found
        notes += more
    return text, problems, notes


def finish_rewire(machine, text, got, pcap):
    """The log, the host's listeners and the capture of a run that ended
    `vnet` `kills` times under a client while `net` kept its session, its
    lease and one TCP connection (docs/restart-w1.md)."""
    kills, d = machine["kills"], driver_of(machine)
    lines = [
        card_line(machine),
        f"netcheck: rewire test: {kills} ends of vnet, seed {machine['seed']}",
        "netcheck: before the first end: ping, UDP and TCP echo work",
        "netcheck: REATTACH through the root grant is refused",
        "netcheck: REATTACH and ATTACHED through a derived grant are refused",
        f"netcheck: rewire churn done: {kills} ends of vnet, ",
        "netcheck: done",
        "root: netcheck ended",
        "net: 256 of 256 transmit buffers free at the end",
        "root: net ended",
        f"{d}: stopped",
        f"root: {d} ended",
        f"root: the network services were restarted {kills} times",
    ]
    for k in range(1, kills + 1):
        lines += [f"root: {d} restarted (instance {k}, ",
                  f"root: net rewired ({d} instance {k})",
                  f"netcheck: rewire {k}: the session and the TCP connection survived; "]
    problems = expect_lines(text, lines)

    def count(pattern):
        return len(re.findall(pattern, text, re.MULTILINE))

    def want(pattern, n, what):
        if count(pattern) != n:
            problems.append(f"{count(pattern)} of '{what}', wanted {n}")

    want(rf"^root: ended {d}, as the test asked$", kills, f"root: ended {d}, as the test asked")
    # One stack, one lease, one first attach; every end is one more attach, by
    # the same `net`, and no `net` was restarted.
    want(r"^net: attached to vnet, ", 1, "net: attached to vnet")
    want(r"^net: attached to vnet again; \d+ sessions kept, \d+ frames dropped while detached$", kills, "net: attached to vnet again")
    want(r"^net: lease 10\.0\.2\.15/24, router 10\.0\.2\.2, dns 10\.0\.2\.3, ", 1, "net: lease")
    want(r"^netcheck: lease 10\.0\.2\.15/24 after ", 1, "netcheck: lease")
    want(rf"^{d}: the stack is attached$", kills + 1, f"{d}: the stack is attached")
    if d == "igb":
        check_handovers(text, kills, problems)
        igb_accounts(text, problems)
    else:
        want(r"^vnet: device status at the hand-over was ", kills + 1, "vnet: device status at the hand-over")
    for line in ("root: net restarted", "the grant answers GONE"):
        if line in text:
            problems.append(f"saw '{line}'")
    if re.search(r"^net: session \d+ ended", text, re.MULTILINE):
        problems.append("a session of net ended")
    for bad in ("WRONG", "panic", "device retired", "given up", "did not reset", "did not take", "refused a call",
                "did not attach", "another MAC", "polling every millisecond"):
        if bad in text:
            problems.append(f"saw '{bad}'")
    want(rf"^{d}: the RX interrupt is the device's message$", kills + 1, f"{d}: the RX interrupt is the device's message")
    left = re.findall(r"^vnet: device status at the hand-over was (0x[0-9a-f]+); reset$", text, re.MULTILINE)
    if left and left[0] != "0x0":
        problems.append(f"the first driver found the NIC at status {left[0]}")
    for i, status in enumerate(left[1:], 1):
        if int(status, 16) & 0x4:
            problems.append(f"driver {i} found the NIC still running (status {status}) at the hand-over")
    # The IOMMU: a lender (net) stayed alive while the driver's space went.
    faults = [int(f) for f in re.findall(r"(\d+) DMA faults", text)]
    if not faults:
        problems.append("no 'DMA faults' count from the last driver")
    if any(faults):
        problems.append(f"DMA faults counted by the drivers: {faults}")
    if re.search(r"(?i)iommu fault|dma fault(?!s)|unrecovered", text):
        problems.append("the kernel logged an IOMMU fault")
    notes = []
    ignored = count(r"^net: REATTACH while the driver's bell answers; refused$")
    if ignored:
        problems.append(f"{ignored} REATTACHes were refused as Busy: the driver's bell still answered")
    notes.append(f"{kills} ends of vnet, {count(r'^net: attached to vnet again; ')} re-attachments")
    slow = re.findall(r"the slowest took (\d+) ms", text)
    if slow:
        notes.append(f"slowest echo across an end {max(map(int, slow))} ms")
    served = sum(1 for data, peer in got if data == NET_SERVICE_PAYLOAD and peer[0] == "127.0.0.1")
    if served < kills + 1:
        problems.append(f"the host's listener saw {served} datagrams, wanted at least {kills + 1}")
    kept = re.search(r"^netcheck: rewire churn done: .*, (\d+) echoes of 2048 bytes on one connection", text, re.MULTILINE)
    echoes = machine.get("echoes", [])
    if not kept:
        problems.append("no count of echoes on the kept connection")
    else:
        total = int(kept.group(1)) * 2048
        if (total, True) not in echoes or (2048, True) not in echoes:
            problems.append(f"the host's echo server saw {echoes}, wanted one whole connection of {total} bytes and one of 2048")
        notes.append(f"{kept.group(1)} echoes on one TCP connection through {kills} ends")
    frames = read_pcap(pcap) if os.path.exists(pcap) else None
    if frames is None:
        problems.append("no packet capture, or not Ethernet pcap")
    else:
        found, more = check_restart_pcap(frames, kills, rewire=True)
        problems += found
        notes += more
    return text, problems, notes


def finish_race(machine, text, got, pcap):
    """The driver ends, restarts, and ends again right after its restart
    (`net-race=on`): `net`, which waits for it, gets a `Gone` from its own
    wait, the cascade runs, and the services come back with the client's
    session lost (as in the cascade). Checks that the root task never
    counts a service ready that did not attach and never starts `net`
    against a dead driver unnoticed: every service ends up running, the
    client finishes, no fault (docs/restart-w1.md)."""
    kills, d = machine["kills"], driver_of(machine)
    problems = expect_lines(text, [
        f"netcheck: restart test: {kills} ends of vnet, seed {machine['seed']}",
        f"root: ended {d} again right after its restart, as the test asked",
        "net: vnet did not take ATTACH",
        f"root: net did not attach to the new {d}; ending it, as the cascade does",
        f"netcheck: restart churn done: {kills} restarts, ",
        "netcheck: done",
        "root: netcheck ended",
        "net: 256 of 256 transmit buffers free at the end",
        "root: net ended",
        f"{d}: stopped",
        f"root: {d} ended",
    ])
    for bad in ("WRONG", "panic", "device retired", "did not reset", "given up", "net did not attach to vnet",
                "could not start the network services"):
        if bad in text:
            problems.append(f"saw '{bad}'")
    if d == "igb":
        igb_accounts(text, problems)
    faults = [int(f) for f in re.findall(r"(\d+) DMA faults", text)]
    if any(faults):
        problems.append(f"DMA faults counted by the drivers: {faults}")
    notes = [f"{len(re.findall(rf'^root: {d} restarted', text, re.MULTILINE))} vnet restarts, "
             f"{len(re.findall(r'^root: net restarted', text, re.MULTILINE))} net restarts"]
    frames = read_pcap(pcap) if os.path.exists(pcap) else None
    if frames is None:
        problems.append("no packet capture, or not Ethernet pcap")
    elif any(parse_frame(f)[0] == "bad" for f in frames):
        problems.append("a malformed frame in the capture")
    return text, problems, notes


def bench_machines():
    """The storage bench (docs/storage-bench.md) under QEMU, on a blank disk,
    once: report-only lines. They check that the report is whole and its
    figures are sane (non-zero, ordered), never how fast anything is: QEMU's
    figures are emulation's."""
    virtio = dict(block_machine(), name="x86-virtio-blk-bench", kernel="vbench", runner=run_bench,
                  note="the storage bench on virtio-blk (report only; QEMU figures are emulation)")
    virtio["command"] = [a.replace(block_file(STICK), nvme_file(STICK, "vbench")) for a in virtio["command"]]
    nvme = dict(nvme_machine("x86-nvme-bench", "the storage bench on NVMe, write build (report only; QEMU figures are emulation)",
                             kernel="bench"), runner=run_bench)
    return [virtio, nvme]


BENCH_SIZES = (4096, 16384, 65536)


def check_bench(text, used=False):
    """The bench's report is whole and its figures are sane: present,
    non-zero and ordered. Nothing about speed. Answers the problems and a
    one-line summary of the figures."""
    problems = expect_lines(text, (
        "store: serving 2 partitions",
        "store: its range capability is refused INFO and OPEN, so every call but RANGE",
        "bench: storage bench: ",
        "bench: the pool opened again holds what the bench wrote",
        "bench: done",
        "[kernel] root exited",
        "all programs done, kernel still running",
        # The report file's text, as the kernel printed it (docs/storage-bench.md),
        # and saved for the next boot in the firmware's variables.
        "==== bench report begins ====",
        f"nacre storage bench report, revision {BENCH_REV}",
        "run: complete (the client reached 'bench: done')",
        "pool opened again: holds what the bench wrote",
        "report: end",
        "==== bench report ends ====",
        "bench report: SAVED in firmware memory; BootNext is this stick",
        "bench report: boot: BootNext absent",
    ))
    problems += check_bench_report(text)
    for bad in ("WRONG", "panic"):
        if bad in text:
            problems.append(f"saw '{bad}'")
    figures = []
    opened = re.search(r"^files: timing: open: formatted a blank partition in (\d+) us \(probe and may_format (\d+) us, format (\d+) us\)$",
                       text, re.MULTILINE)
    if used:
        # The second run, on the pool the first formatted and filled.
        if opened:
            problems.append("the used pool was formatted again")
    elif not opened:
        problems.append("no 'files: timing: open: formatted' line (format time)")
    else:
        total, probe, fmt = map(int, opened.groups())
        if min(total, fmt) == 0 or total + 1 < max(probe, fmt):
            problems.append(f"format time: total {total} us, probe {probe} us, format {fmt} us")
        figures.append(f"format {fmt / 1000:.0f} ms")
    reopened = re.search(r"^files: timing: open: opened an existing pool in (\d+) us \(no format\)$", text, re.MULTILINE)
    if not reopened or int(reopened.group(1)) == 0:
        problems.append("no non-zero 'files: timing: open: opened an existing pool' line (open time)")
    else:
        figures.append(f"open {int(reopened.group(1)) / 1000:.0f} ms")
    for what in ("write", "read"):
        for size in BENCH_SIZES:
            line = re.search(rf"^bench: {what} {size} B per request: (\d+) KiB in (\d+) us, (\d+) requests, (\d+) KiB/s$",
                             text, re.MULTILINE)
            if not line:
                problems.append(f"no 'bench: {what} {size} B per request' line")
                continue
            kib, us, requests, rate = map(int, line.groups())
            if min(kib, us, requests, rate) == 0 or requests < kib * 1024 // size:
                problems.append(f"{what} {size} B: {kib} KiB in {us} us, {requests} requests, {rate} KiB/s")
            if size in (4096, 65536):
                figures.append(f"{what} {size // 1024}K {rate / 1024:.1f} MiB/s")
    commits = re.search(r"^bench: durable commit latency over (\d+) commits: median (\d+) us, p90 (\d+) us, max (\d+) us",
                        text, re.MULTILINE)
    if not commits:
        problems.append("no 'bench: durable commit latency' line")
    else:
        count, median, p90, high = map(int, commits.groups())
        if count == 0 or median == 0 or not median <= p90 <= high:
            problems.append(f"commit latency over {count}: median {median} us, p90 {p90} us, max {high} us")
        figures.append(f"commit median {median / 1000:.1f} ms")
    lone = re.search(r"^bench: lone durable commit after idle over (\d+) commits: median (\d+) us, p90 (\d+) us, max (\d+) us",
                     text, re.MULTILINE)
    if not lone:
        problems.append("no 'bench: lone durable commit after idle' line")
    else:
        count, median, p90, high = map(int, lone.groups())
        if count == 0 or not median <= p90 <= high:
            problems.append(f"lone commit latency over {count}: median {median} us, p90 {p90} us, max {high} us")
        figures.append(f"lone commit median {median / 1000:.1f} ms")
    # Vectored calls (docs/design-storage-perf.md S3): a checkpoint is two
    # batched writes and two flushes, four calls to the driver, not a call a
    # node. The window of the commits has no reads and holds the back to back
    # commits and the lone ones; grouping (S5) can only make fewer checkpoints.
    window = re.findall(r"^files: timing: window: reads 0 \(0 blocks, \d+ us\), writes (\d+) \(\d+ blocks, \d+ us\), flushes (\d+) ",
                        text, re.MULTILINE)
    if not window:
        problems.append("no 'files: timing: window: reads 0 ...' line for the durable commits")
    elif commits and lone:
        total = int(commits.group(1)) + int(lone.group(1))
        calls = int(window[-1][0]) + int(window[-1][1])
        if calls > 4 * total + 8:
            problems.append(f"{total} durable commits made {calls} calls to the driver: more than four a checkpoint")
        figures.append(f"{calls / total:.1f} calls a commit")
    windows = re.findall(r"^files: timing: window: reads (\d+) .*writes (\d+) .*flushes (\d+) ", text, re.MULTILINE)
    if len(windows) < len(BENCH_SIZES) + 1:
        problems.append(f"{len(windows)} 'files: timing: window' lines, wanted {len(BENCH_SIZES) + 1}")
    elif not all(int(w) > 0 for w in (windows[0][1], windows[0][2])):
        problems.append("the first window shows no writes or no flushes")
    durable = re.findall(r"^files: timing: durable requests (\d+): median (\d+) us, p90 (\d+) us, max (\d+) us", text, re.MULTILINE)
    if not durable or any(not int(m) <= int(p) <= int(x) for _, m, p, x in durable):
        problems.append("the service's durable-request times are missing or not ordered")
    return problems, figures


def check_bench_report(text):
    """The report the bench kernel printed holds every `bench:` and
    `files: timing:` line of the run, in order, and says nothing else of it."""
    begin, end = text.find("==== bench report begins ===="), text.find("==== bench report ends ====")
    if begin < 0 or end < begin:
        return []
    report = text[begin:end]
    run = text[:begin]
    problems = []
    for prefix in ("bench: ", "files: timing: "):
        lines = [l for l in run.splitlines() if l.startswith(prefix)]
        if not lines:
            problems.append(f"no '{prefix}' lines in the run")
        problems += [f"the report lacks {l!r}" for l in lines if l + "\n" not in report]
    if "nacre-gate: " in run and not [l for l in report.splitlines() if l.startswith("nvme: nacre-gate: ")]:
        problems.append("the report lacks the gate line")
    return problems


def run_bench(machine, name, log, timeout):
    """Two boots of the bench on one disk, blank, then used; report only. The kernel saves its
    report file's text in the firmware's variables and restarts, which `-no-reboot`
    makes the end of the boot (the second boot, which writes the file to the
    stick, is `scripts/test-laptop-stick.py --nvme-bench`)."""
    disk = os.path.join(OUT, name + "-disk.img")
    laptop_stick = importlib.util.spec_from_file_location("laptop_stick", os.path.join(ROOT, "scripts", "test-laptop-stick.py"))
    module = importlib.util.module_from_spec(laptop_stick)
    laptop_stick.loader.exec_module(module)
    base = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    texts, problems, figures = [], [], []
    # Twice on the one disk: the second run finds the pool, and the files, the
    # first left, as the owner's laptop does.
    for n in (1, 2):
        variables = os.path.join(OUT, f"{name}-vars{n}.fd")
        with open(variables, "wb") as f:
            f.write(module.empty_variables())
        command = []
        for argument in base:
            command.append(argument)
            if argument == f"if=pflash,format=raw,readonly=on,file={firmware()}":
                command += ["-drive", f"if=pflash,format=raw,file={variables}"]
        text = boot_once(command, log, timeout)
        texts.append(f"===== bench run {n} =====\n{text}")
        found, figures = check_bench(text, used=n == 2)
        found += check_memory(text, machine["ram"])
        problems += [f"run {n}: {p}" for p in found]
    machine["bench_note"] = "EMULATION (QEMU, TCG), second run: " + ", ".join(figures)
    return "\n".join(texts), problems


def persist_machine():
    """`block_machine` on a disk of its own that keeps what is written, booted
    again and again (docs/design-files-on-disk.md section 6)."""
    return dict(block_machine(), name="x86-virtio-blk-persist", persist=True,
                note="one disk over several boots")


def crash_machine():
    """`block_machine` on a disk of its own, killed among durable writes and
    booted again (docs/design-files-on-disk.md section 6.1)."""
    return dict(block_machine(), name="x86-virtio-blk-crash", crash=True,
                note="SIGKILL among durable commits")


# What the list holds at the start: port, speed, ids, interface and verdict.
USB_LISTED = [
    (1, "SuperSpeed", "46f4:0001", 0, "storage, bound"),
    (6, "high", "0627:0001", 0, "port not named, listed only"),
    (7, "full", "0525:a4a2", 0, "port not named, listed only"),
    (7, "full", "0525:a4a2", 1, "not served, listed only"),
]


# The disk of the stick lines (stage U5): 8 MiB and a few sectors, so that its
# end is not at a multiple of a request.
USB_SECTORS = 16389
# What the unnamed stick's traffic may not have, and the named one's may only:
# TEST UNIT READY, REQUEST SENSE, INQUIRY, MODE SENSE (6), START STOP UNIT,
# READ CAPACITY (10), READ (10), READ (16) and SERVICE ACTION IN (16). No write.
USB_COMMANDS = {0x00, 0x03, 0x12, 0x1a, 0x1b, 0x25, 0x28, 0x88, 0x9e}


def usb_sector(sector):
    """A sector of the stick's image, as `root/usbdisk.rs` expects it."""
    base = sector * 0x9e3779b1
    return struct.pack("<128I", *(((base ^ (k * 0x01000193 + (sector >> 7))) & 0xffffffff) for k in range(128)))


def usb_commands(capture):
    """The SCSI commands of a `pcap=` file of a QEMU USB device: the first byte
    of each command block wrapper sent to it."""
    with open(capture, "rb") as f:
        data = f.read()
    order = "<" if data[:4] in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1") else ">"
    found, at = [], 24
    while at + 16 <= len(data):
        length = struct.unpack(order + "I", data[at + 8:at + 12])[0]
        record = data[at + 16:at + 16 + length]
        at += 16 + length
        # The 64 bytes of the usbmon header, then what was sent.
        if len(record) == 64 + 31 and record[64:68] == b"USBC":
            found.append(record[64 + 15])
    return found


def usb_disk_machine(name, model, note, pull=False, shared=False):
    """docs/design-usb.md stage U5: `usbdisk` reads a stick. The controller of
    `model` at 00:03.0 has the stick on its second connector, which the root
    task names, and on its first one a stick that no one may drive; the boot
    stick is on the other controller. With `pull` the named stick is large and
    reads as zeros, and is pulled while it is read."""
    command = [
        "qemu-system-x86_64", "-machine", "q35", "-smp", "4", "-m", "256M",
        "-nographic", "-net", "none", "-no-reboot",
        "-drive", f"if=pflash,format=raw,readonly=on,file={firmware()}",
        "-fw_cfg", "name=opt/ovmf/X-PciMmio64Mb,string=0",
        "-device", "intel-iommu,intremap=on",
        "-device", f"{model},id=usb,addr=3" + (",multifunction=on" if shared else ""),
        *(("-device", "e1000e,addr=3.1,romfile=") if shared else ()),
        "-device", "qemu-xhci,id=boot,addr=4",
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={usb_file(STICK)}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-blockdev", "driver=null-co,node-name=other,size=1048576,read-zeroes=on",
    ]
    return dict(name=name, command=command, cores=4, ram=256, supported=True, note=note,
                usb=True, runner=run_usb_disk, variants=False, clock=2, pull=pull, shared=shared)


def run_usb_disk(machine, name, log, timeout):
    """Boots, follows what the root task prints and checks it, pulls the stick
    through the monitor, then looks at the image and the two captures."""
    problems = []
    pull = machine["pull"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    image = os.path.join(OUT, f"usb-disk-{name}.img")
    named, unnamed = (os.path.join(OUT, f"usb-{n}-{name}.pcap") for n in ("named", "unnamed"))
    command = list(machine["command"])
    checksum = None
    if pull:
        command += ["-blockdev", f"driver=null-co,node-name=disk,size={1 << 30},read-zeroes=on"]
    else:
        content = b"".join(usb_sector(n) for n in range(USB_SECTORS))
        with open(image, "wb") as f:
            f.write(content)
        checksum = binascii.crc32(content)
        command += ["-blockdev", f"driver=file,node-name=disk,filename={image}"]
    command += [
        "-device", f"usb-storage,id=o1,drive=other,bus=usb.0,port=1,pcap={unnamed}",
        "-device", f"usb-storage,id=s1,drive=disk,bus=usb.0,port=2,pcap={named}",
    ]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern, count=1):
                while True:
                    text = log_text(log)
                    # Whole lines only: `$` also matches in the middle of one
                    # that is still being printed.
                    found = lines_found(pattern, text[:text.rfind("\n") + 1])
                    if len(found) >= count:
                        return found
                    stop = PANIC.search(text) or re.search(
                        r"^((root|xhci|usbdisk): WRONG|root: usbdisk: CHECK FAILED).*$", text, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            monitor = Monitor(path, process)
            gone = r"^root: usb: port 2 device (\d+): gone$"
            listed = r"^root: usb: port 2 device (\d+): .*: storage, bound"
            if pull:
                until(r"^root: usbdisk: at block \d+$")
                monitor.command("device_del s1")
                until(r"^root: usbdisk: the stick left at block \d+: two clients were told GONE, \d+ ms apart$")
                until(r"^root: usbdisk: ended with the stick gone$")
                until(gone)
                # The controller's program goes on: the stick is listed anew.
                before = len(until(listed))
                monitor.command("device_add usb-storage,id=s2,drive=disk,bus=usb.0,port=2")
                until(listed, before + 1)
                # And served again, through a new driver and endpoint.
                until(r"^root: usb: port 2: the stick is served, \d+ blocks, \d+ ms after it was listed$")
                until(r"^root: usbdisk: a stick served again was read at 4 places$")
                until(r"xhci idle: .* 0 DMA faults", 1)
            else:
                until(r"^root: usbdisk: done$")
                monitor.command("device_del s1")
                until(r"^usbdisk: the stick is gone$")
                until(r"^root: usbdisk: ended with the stick gone$")
                until(gone)
            until(r"xhci idle: .*$")
            text = log_text(log)
            faults = re.findall(r"xhci idle: .* (\d+) DMA faults", text)
            if not pull:
                # The stick and its driver are gone: nothing is left to do.
                wakes = re.findall(r"xhci idle: woke (\d+) times", text)
                if not wakes or int(wakes[-1]) > 3:
                    problems.append(f"xhci not idle at the end: woke {wakes} times")
            if not faults or any(int(n) for n in faults):
                problems.append(f"DMA faults: {faults}")
            expected = ["root: usb: port 1: a stick on a port that is not named; never driven",
                        "root: usbdisk: a session that does wrong is refused"]
            if not pull:
                expected += [
                    f"root: usbdisk: read {USB_SECTORS} blocks, crc32 {checksum:08x};",
                    "root: usbdisk: reads of 2 MiB in one request are the file's",
                    "root: usbdisk: reads of odd sizes, at the end and vectored are the file's",
                    "root: usbdisk: reads past the end are refused",
                    "root: usbdisk: writes are refused",
                    "root: usbdisk: two clients each read their own",
                    "root: usbdisk: a second driver was told to ask again",
                ]
            problems += expect_lines(text, expected)
            speed = re.search(r"^root: usbdisk: speed, one client: (.*)$", text, re.MULTILINE)
            if speed:
                machine["bench_note"] = "EMULATION (QEMU, TCG): " + speed.group(1)
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    if not pull:
        with open(image, "rb") as f:
            if binascii.crc32(f.read()) != checksum:
                problems.append("the image was written")
    try:
        sent, others = usb_commands(named), usb_commands(unnamed)
        if 0x28 not in sent or set(sent) - USB_COMMANDS:
            problems.append(f"commands to the stick: {sorted(set(sent))}")
        if others:
            problems.append(f"the stick on the unnamed port was driven: {sorted(set(others))}")
    except OSError as error:
        problems.append(f"no capture: {error}")
    return log_text(log), problems


# docs/design-usb.md 7.6: `usbdisk` in the write build (the kernel features
# `usb` and `usb-write`). The root task's test (`root/usbwrite.rs`) holds the
# badge that may write; what it writes is `usb_written`, listed here again, and
# the image is compared with it from outside, byte for byte.
USBWRITE_TARGET = os.path.join(ROOT, "target", "usbwrite")
USBWRITE_KERNEL = os.path.join(USBWRITE_TARGET, "x86_64-unknown-uefi", "debug", "kernel.efi")
USBWRITE_STICK = os.path.join(OUT, "usbwrite-stick.img")
# In every image that can send a `WRITE` to a stick, and in no other.
USB_STOR_WRITE_MARK = b"nacre-usbstor: this image can send WRITE(10) to a stick"
# `WRITE (10)` and `SYNCHRONIZE CACHE (10)`.
USB_WRITE_COMMAND, USB_SYNC_COMMAND = 0x2a, 0x35
# (first block, blocks, tag) of every write of the line that writes and ends
# well, in order.
USB_WRITES = [(300, 8, 1), (0, 1, 2), (USB_SECTORS // 2, 1, 3), (USB_SECTORS - 1, 1, 4), (1001, 7, 5),
              (2000, 4096, 6), (7000, 3, 7), (9000, 200, 8), (USB_SECTORS - 5, 3, 9), (13000, 2, 10)]
# The disk of the line that pulls the stick, and what it writes over and over.
USB_PULL_SECTORS = 16393
USB_PULL_FIRST, USB_PULL_COUNT = 8192, 4096
# The sector without which the test writes nothing (`root/usbwrite.rs`).
USB_SIGNATURE_SECTOR, USB_SIGNATURE = 12600, b"NACRE usbwrite: this test stick may be overwritten"


def build_usbwrite():
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "usb-write-test", "--target-dir", USBWRITE_TARGET], cwd=ROOT, check=True)


# docs/design-tls.md 10: `fetch https://` on `full`, against a TLS server on the host (rustls, a test authority of its own). The guest
# reaches the host at 10.0.2.2 (QEMU's user network), and the certificates are for that address; the test image of `tls` trusts the
# test authority of tls/program/test-root.der and nothing else, so no boot needs the internet. The clock is set by `-rtc base=`.
TLS_HOST = os.path.join(ROOT, "tls-host")
TLS_HOST_TARGET = os.path.join(ROOT, "target", "tls-host")
TLS_SERVER = os.path.join(TLS_HOST_TARGET, "debug", "nacre-tls-test-server")
TLS_PKI = os.path.join(TLS_HOST_TARGET, "debug", "nacre-tls-test-pki")
TLS_ROOT_KEY = os.path.join(TLS_HOST, "pki", "test-root-key.der")
# The boots' date: after the list of authorities (third_party/ROOTS_DATE) and inside the test certificates' dates.
TLS_CLOCK = "2027-03-01T12:00:00"
TLS_TOO_EARLY = "2026-01-01T00:00:00"


def tls_pattern(n):
    """What the test server sends as a body of `n` bytes (tls-host/server `pattern`)."""
    return bytes(ord("a") + i % 26 for i in range(n))


def build_tls_host():
    subprocess.run(["cargo", "build", "-q", "-p", "nacre-tls-test-server", "-p", "nacre-tls-test-pki", "-p", "nacre-nts-test-server",
                    "--target-dir", TLS_HOST_TARGET], cwd=TLS_HOST, check=True)


class TlsServer:
    """A test server of the host (docs/design-tls.md 9) for one scenario: `kind` of certificate, `mode` of answer. `port` is its port."""

    def __init__(self, folder, kind, mode="normal", body=1000, accept=1, suite=None, location=None):
        os.makedirs(folder, exist_ok=True)
        subprocess.run([TLS_PKI, "issue", TLS_ROOT_KEY, folder, kind], check=True)
        self.process = subprocess.Popen(
            [TLS_SERVER, "--chain", os.path.join(folder, "chain.bin"), "--key", os.path.join(folder, "key.der"), "--mode", mode,
             "--body", str(body), "--accept", str(accept)] + (["--suite", suite] if suite else [])
            + (["--location", location] if location else []),
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        said = self.process.stdout.readline().split()
        if said[:1] != ["port"]:
            raise SystemExit(f"the test server of {kind}/{mode} said {said!r}")
        self.port = int(said[1])
        # What the server says of itself after its port: `accepted` (a client connected), `first-body` (the first byte of a body is sent).
        self.events = []
        threading.Thread(target=lambda: self.events.extend(line.strip() for line in self.process.stdout), daemon=True).start()

    def seen(self, event):
        """A function for a script's `("wait", ...)`: whether the server has said `event`."""
        return lambda: event in self.events

    def close(self):
        self.process.kill()
        self.process.wait()


# Of the helper's figure lines, the least a green boot had: `hostile` 9 (the fetches that ended by themselves), `crash` 2 (the one that crashed says none), `tls` 12, `redirect` 9, `speed` 2, `noclock` 1, `history` 25 (over its three boots).
TLS_FIGURES = {"hostile": 9, "crash": 2, "tls": 12, "redirect": 9, "speed": 2, "noclock": 1, "history": 25}


def tls_stack_problems(text, least=1, self_test=False):
    """The test image of `tls` says what it used of its stack, and of its heap, when it ends. A guard that
    reads no figure passes nothing: the figures must be there (a program of the shell has no right to the
    log; the test image is lent the console for this, `docs/design-tls.md`)."""
    problems = []
    # `noseed` has no helper to fetch: only `run tls` says it, in the words of the self-test.
    figures = re.findall(r"tls: self-test used (\d+) of (\d+) bytes of stack, heap mapped (\d+) bytes" if self_test
                         else r"tls: stack used (\d+) of (\d+) bytes, heap mapped (\d+) bytes", text)
    # `least` is the number of the helper's lines a green boot of the variant had (the self-test's own line has other words).
    if len(figures) < least:
        problems.append(f"`tls` said what it used of its stack and heap {len(figures)} times, not {least}: the guards have too few figures")
    for used, total, heap in figures:
        if int(used) * 4 > int(total) * 3:
            problems.append(f"tls used {used} of {total} bytes of its stack: more than three quarters")
    return problems


def tls_machine(variant):
    """`shell_net_machine` on the test image of `tls`, with the clock and the CPU the variant needs: `tls` (a seeded generator, a clock
    after the list of authorities), `noseed` (no CPU model: no seed, and so no network), `noclock` (a clock before the list), `crash`."""
    machine = shell_net_machine()
    command = [a.replace(nvme_file(STICK, "full"), nvme_file(STICK, "fulltls")) for a in machine["command"]]
    if variant == "noseed":
        at = command.index("-cpu")
        del command[at:at + 2]
    command += ["-rtc", f"base={TLS_TOO_EARLY if variant == 'noclock' else TLS_CLOCK}"]
    names = {"tls": "x86-full-shell-tls", "noseed": "x86-full-shell-tls-noseed", "noclock": "x86-full-shell-tls-noclock",
             "crash": "x86-full-tls-crash", "hostile": "x86-full-shell-tls-hostile", "speed": "x86-full-shell-tls-speed",
             "history": "x86-full-shell-tls-history", "redirect": "x86-full-shell-tls-redirect"}
    notes = {
        "tls": "`fetch https://` against a TLS server on the host: files of several sizes arrive whole; an expired, a not yet valid, "
               "a wrong-name and an unknown-authority certificate, a cut answer, no status line, an empty answer are refused, "
               "each leaving the file as it was; `run tls` checks the known answers",
        "noseed": "no CPU model: no seed, so the network service does not start (and with it no `https`); `run tls` still checks the known answers",
        "noclock": "a clock before the list of authorities: `https` is refused and says to set it",
        "hostile": "a server that is silent after the handshake, one that never answers the ClientHello, one that sends an endless body, and Ctrl-C in the middle of a handshake and of a body: "
                   "each is refused or stopped in the time the design says, leaves the file as it was, and the next fetch works",
        "speed": "how fast `https` is under QEMU's emulation (no KVM on the host that is not x86): 4 MiB over AES-128-GCM, over ChaCha20-Poly1305 and over `http://`, "
                 "with the stack and the heap `tls` used (docs/design-tls.md 3.4 and 4); it fails only if a byte is wrong",
        "history": "files with history; `date set` forty years ahead, a wait of more than two retention passes, the date put back: the history is "
                   "as it was (commits counted on the host with `nacre-fs`), and again after a restart. The disk's file service holds no clock today, so this checks the whole path "
                   "and not the mapping of a clock to confirmation (that is `a_clock_set_by_hand_years_ahead_drops_nothing`, docs/filesystem-service.md 5)",
        "redirect": "redirects of `https`: one, five and a sixth, a circle, to `http`, to a certificate for another name, to broken servers, addresses of 900 and "
                    "2 048 bytes and one over that, hostile bytes, Ctrl-C in the second hop (handshake and body); each failure leaves the file as it was",
        "crash": "`tls` faults in the middle of an answer fetched over a file: the shell says the helper ended and nothing was saved, the file stays as it was (checked on the host), `crashed` is not listed, the next fetch works",
    }
    return dict(machine, name=names[variant], command=command, runner=run_tls_history if variant == "history" else run_tls, kernel="fulltls",
                tls=variant, note=notes[variant], **({"timeout": 600} if variant == "history" else {}))


def history_commits(disk):
    """How many commits the pool on `disk` holds, as `nacre-fs info` lists them on the host; None if it cannot be read."""
    listed = history_listed(disk)
    return None if listed is None else len(re.findall(r"^commit ", listed, re.M))


def history_listed(disk):
    """What `nacre-fs info` says on the host of the pool on `disk`; None if it cannot be read."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    info = subprocess.run([NACRE_FS, "info", image], capture_output=True, text=True)
    os.remove(image)
    return info.stdout if info.returncode == 0 else None


def run_tls_history(machine, name, log, timeout):
    """Three boots of one disk (`history` of `tls_machine`): the history of files, then a clock set forty years ahead and put back, then a
    restart. The retention pass of the file service runs every minute of its own clock and judges by age only a clock that is confirmed; nothing
    in the system confirms one, and `date set` is what sets it, so the count of commits must not change (design-tls.md, T3 review M1)."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    folder = os.path.join(OUT, name + "-pki")
    problems, texts, servers = [], [], []
    names = [f"f{n}" for n in range(25)]
    first_files = names[:24]

    def files_ready(path):
        def ready():
            with open(path, "rb") as f:
                return re.search(rb"files: opened a pool [^\n]* sessions at most", f.read())
        return ready

    def sleep(seconds):
        return ([], ("wait", lambda: time.sleep(seconds) or True))

    def boot(label, script_for):
        path = f"{log}.{label}"
        with open(path, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, path, timeout, script=script_for(path))
            finally:
                process.kill()
                process.wait()
        text = log_text(path)
        texts.append(text)
        if problem:
            problems.append(f"{label}: {problem}")
        if PANIC.search(text):
            problems.append(f"{label}: saw '{PANIC.search(text).group(0)}'")
        return history_commits(disk)

    try:
        server = TlsServer(os.path.join(folder, "0"), "good", "normal", 1000, len(names))
        servers.append(server)
        at = f"https://10.0.2.2:{server.port}"

        def first(path):
            script = [(["nacre shell; type help", "> "], ("wait", files_ready(path))), ([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], None)]
            for n in first_files:
                script += [([], f"fetch {at}/{n} {n}\r"), (["fetched 1000 bytes", "> "], None)]
            return script + [([], "files\r"), (["  f23  1000 bytes", "> "], None), sleep(20)]

        def second(path):
            return [(["nacre shell; type help", "> "], ("wait", files_ready(path))), ([], "date set 2067-03-01 12:00:00\r"),
                    (["it is now 2067-03-01 12:00:00 UTC", "> "], None), sleep(150), ([], "files\r"), (["  f23  1000 bytes", "> "], None),
                    ([], "date set 2027-03-01 12:30:00\r"), (["it is now 2027-03-01 12:30:00 UTC", "> "], None), sleep(70),
                    ([], f"fetch {at}/f24 f24\r"), (["fetched 1000 bytes", "> "], None), ([], "files\r"),
                    (["  f0  1000 bytes", "  f24  1000 bytes", "> "], None), sleep(10)]

        def third(path):
            return [(["nacre shell; type help", "> "], ("wait", files_ready(path))), sleep(130), ([], "files\r"),
                    (["  f0  1000 bytes", "  f24  1000 bytes", "> "], None)]

        made = boot("1-history", first)
        shifted = boot("2-date-set", second)
        again = boot("3-restart", third)
    finally:
        for server in servers:
            server.close()
    print(f"  history: commits on the disk after the files {made}, after 40 years ahead and back {shifted}, after a restart {again}")
    if made is None or made < 25:
        problems.append(f"the history was not made: {made} commits")
    # A pass that drops commits is made durable by the next checkpoint, which the next write makes: the second boot ends with a fetch (one commit)
    # after the date is back, so that what a wrong date had dropped would be on the disk and counted.
    if shifted != made + 1:
        problems.append(f"a clock set forty years ahead changed the history: {made} commits, then {shifted} after one more was made")
    if again != shifted:
        problems.append(f"the restart changed the history: {shifted} commits, then {again}")
    for n in names:
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, n, tls_pattern(1000))]
    # The commits carry a time and what its clock rested on: without this the boot could not tell whether a wrong date was kept from
    # dropping anything, since a commit with no time is never dropped by age.
    listed = history_listed(disk) or ""
    for kind in ("hw", "hand"):
        if not re.search(rf"^commit +\d+  time +\d+  time={kind}", listed, re.M):
            problems.append(f"no commit says time={kind}")
    text = "\n".join(texts)
    if "NACRE-TLS-TEST-IMAGE" not in text:
        problems.append("the test image does not say that it is one")
    problems += tls_stack_problems(text, TLS_FIGURES["history"])
    problems += host_check(disk)
    if not problems:
        os.remove(disk)
    return text, problems


def run_tls(machine, name, log, timeout):
    """The boots of `tls_machine`."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    variant = machine["tls"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    known = "tls: known answers: "
    servers, webs, problems = [], [], []
    folder = os.path.join(OUT, name + "-pki")

    def serve(kind, mode="normal", body=1000, accept=1, suite=None, location=None):
        servers.append(TlsServer(os.path.join(folder, f"{len(servers)}-{kind}-{mode}"), kind, mode, body, accept, suite, location))
        return f"https://10.0.2.2:{servers[-1].port}"

    def files_ready():
        return re.search(r"files: opened a pool [^\n]* sessions at most", log_text(log))

    start = [(["nacre shell; type help", "> "], ("wait", files_ready))]
    wait_address = [([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], None)]
    big = 1_500_001
    expect_file = (("big", tls_pattern(big)),)
    try:
        if variant == "tls":
            good, small, small2 = serve("good", body=big), serve("good", "normal", 1000), serve("good", "normal", 1000)
            expired, early = serve("expired"), serve("notyet")
            wrong, stranger = serve("name"), serve("stranger")
            cut = serve("good", "truncate", 30000)
            nothing, nostatus = serve("good", "empty"), serve("good", "nostatus")
            says = "https://10.0.2.2:{}"
            script = start + wait_address + [
                ([], f"fetch {good}/big big\r"), (["fetched 1500001 bytes", "> "], f"fetch {small}/small small\r"),
                (["fetched 1000 bytes", "> "], None),
            ]
            for what, wanted in (
                (expired, "the certificate has expired (the clock says 2027-03-01"),
                (early, "the certificate is not valid yet (the clock says 2027-03-01"),
                (wrong, "the certificate is for another name"),
                (stranger, "no known authority signed the certificate"),
                (cut, "the connection ended with no close_notify: the answer may be cut"),
                (nothing, "the connection ended before all of it came"),
                (nostatus, "the server's answer makes no sense"),
            ):
                # Over a file that is there, which stays as it is.
                script += [([], f"fetch {what}/x big\r"), ([wanted, "> "], None)]
            # Ctrl-C in the middle of an answer that comes a byte at a time: the file stays as it was, and the next fetch works.
            slow = serve("good", "trickle")
            script += [
                ([], f"fetch {slow}/x big\r"), (["\n"], None), ([], ("wait", lambda: time.sleep(4) or True)), ([], "\x03"),
                (["interrupted", "> "], "files\r"), (["  big  1500001 bytes", "> "], f"fetch {small2}/small small\r"), (["fetched 1000 bytes", "> "], None),
            ]
            # `date` and `date set` (design 7): the floor is the system's (2024-01-01), a time before the list of authorities is taken and then
            # refused by `https`, and a list that is more than a year old is said once.
            early, late1, late2 = serve("good", "normal", 1000), serve("good", "normal", 1000), serve("good", "normal", 1000)
            script += [
                ([], "date\r"), (["2027-03-01 12:", " UTC", "set 0 time(s) since the system started", "> "], "date set 2023-12-31 23:59:59\r"),
                (["the system does not take a time before 2024-01-01 00:00:00 UTC", "> "], "date set 2027-02-30 12:00:00\r"),
                (["not a time; date set 2027-03-01 12:00:00", "> "], "date set 2027-03-01\r"),
                (["argument missing", "> "], "date set 2025-06-01 12:00:00\r"),
                (["it is now 2025-06-01 12:00:00 UTC", "> "], f"fetch {early}/x small\r"),
                (["the clock is earlier than this system's list of authorities", "> "], "date set 2027-12-15T12:00:00\r"),
                (["it is now 2027-12-15 12:00:00 UTC", "> "], "date\r"), (["2027-12-15 12:0", "from set by hand", "set 2 time(s)", "> "], f"fetch {late1}/x small\r"),
                (["the list of authorities in this image is from 2026-11-10 (more than a year before the clock)", "fetched 1000 bytes", "> "], f"fetch {late2}/x small\r"),
                (["fetched 1000 bytes", "> "], None),
            ]
            script += [([], "run tls\r"), ([known, "all as published", "> "], "files\r"), (["  big  1500001 bytes", "  small  1000 bytes", "> "], None)]
        elif variant == "hostile":
            # What a hostile server can do (design 9): say nothing after the handshake, say nothing to the ClientHello, send a body for ever
            # (the limit is 16 MiB), and Ctrl-C in the middle of a handshake and in the middle of a body. Each leaves `big` as it was.
            ok, stall, nohello, endless = serve("good", body=big), serve("good", "hang-after"), serve("good", "hang"), serve("good", "endless")
            midway, inbody, last = serve("good", "hang"), serve("good", "trickle"), serve("good", "normal", 1000)
            midway_server, inbody_server = servers[-3], servers[-2]
            # The most a handshake may cost (design 4): a chain of four P-384 certificates, and a certificate message of 60 000 bytes.
            deep, fat = serve("deep", body=2000), serve("fat", body=2000)
            # A hostile chain: the leaf and 10 500 entries of one byte in one message of 63 000 bytes. The provider's decrypter refuses it at the
            # eleventh certificate, before rustls allocates for the list (without it, over 1 MiB of heap, which is the budget's end).
            many = serve("many", body=2000)
            # And one in the clear, as the first handshake message: a `Certificate` of 13 000 empty entries instead of a ServerHello (S1 of the
            # second review of T3): the driver refuses it on the raw record, before rustls allocates for it.
            clear = serve("good", "clear-certificate")
            clear_after_retry = serve("good", "clear-hrr-ccs-certificate")
            pause = lambda seconds: ([], ("wait", lambda: time.sleep(seconds) or True))
            script = start + wait_address + [
                ([], f"fetch {ok}/big big\r"), (["fetched 1500001 bytes", "> "], f"fetch {stall}/x big\r"),
                (["the server was silent too long", "> "], f"fetch {nohello}/x big\r"),
                (["the handshake took too long", "> "], f"fetch {endless}/x big\r"),
                (["it is larger than 16 MiB", "> "], f"fetch {many}/x big\r"),
                (["the server sent more than 10 certificates", "> "], f"fetch {clear}/x big\r"),
                (["the server broke the protocol", "> "], f"fetch {clear_after_retry}/x big\r"),
                (["the server broke the protocol", "> "], f"fetch {midway}/x big\r"),
                # Ctrl-C when the server says that the client is there (in the handshake, which it never answers), and when it says that the first
                # byte of a body is out (in the body, which then trickles).
                ([], ("wait", midway_server.seen("accepted"))), ([], "\x03"), (["interrupted", "> "], f"fetch {inbody}/x big\r"),
                ([], ("wait", inbody_server.seen("first-body"))), ([], "\x03"), (["interrupted", "> "], "files\r"),
                (["  big  1500001 bytes", "> "], f"fetch {deep}/small small\r"), (["fetched 2000 bytes", "> "], f"fetch {fat}/small small\r"),
                (["fetched 2000 bytes", "> "], f"fetch {last}/small small\r"), (["fetched 1000 bytes", "> "], "files\r"),
                (["  big  1500001 bytes", "  small  1000 bytes", "> "], None),
            ]
        elif variant == "speed":
            # The speed of `https` under QEMU (design 3.4): the same 4 MiB over each suite and over `http://`, timed by the host, and by the
            # program (its own lines of the test image, which the boot prints).
            size = 4 << 20
            aes = serve("good", body=size, suite="TLS13_AES_128_GCM_SHA256")
            chacha = serve("good", body=size, suite="TLS13_CHACHA20_POLY1305_SHA256")
            web = Web({"/b": b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n" % size + tls_pattern(size)})
            webs.append(web)
            marks = {}

            def stamp(key):
                def at():
                    marks.setdefault(key, time.monotonic())
                    return True
                return ([], ("wait", at))
            script = start + wait_address + [
                stamp("http0"), ([], f"fetch http://10.0.2.2:{web.port}/b speed\r"), ([f"fetched {size} bytes", "> "], None), stamp("http1"),
                stamp("aes0"), ([], f"fetch {aes}/b speed\r"), ([f"fetched {size} bytes", "> "], None), stamp("aes1"),
                stamp("chacha0"), ([], f"fetch {chacha}/b speed\r"), ([f"fetched {size} bytes", "> "], None), stamp("chacha1"),
                ([], "run tls\r"), ([known, "all as published", "> "], None),
            ]
        elif variant == "redirect":
            def to(location, accept=1):
                return serve("good", "to", accept=accept, location=location)

            # An address of `n` bytes, at a server that gives its file only to exactly the path in it.
            def signed_address(n):
                # The port is in the address and the address's length in the path: made again until the two agree.
                length = n - len("https://10.0.2.2:65535")
                for _ in range(3):
                    path = ("/signed?k=" + "Sig" * 800)[:length]
                    server = serve("good", "expect", body=1000, location=path)
                    if len(server + path) == n:
                        return server + path
                    servers.pop().close()
                    length = n - len(server)
                raise SystemExit("no address of that length")

            good = serve("good", body=big)
            one = to(serve("good", "normal", 1000) + "/x")
            hops = serve("good", "hops", 3000, accept=13)
            long900, long2048 = to(signed_address(900)), to(signed_address(2048))
            refused = (
                (hops + "/h/6", "fetch: status 302: more than 5 redirects"),
                (hops + "/again", "fetch: status 302: the redirects go round in a circle"),
                (to("http://10.0.2.2/plain") + "/x", "fetch: status 302: it points to an address without https, which is not followed"),
                (to(serve("name") + "/x") + "/x", "refused: the certificate is for another name"),
                (to(serve("good", "truncate", 30000) + "/LongSecret") + "/x", "the connection ended with no close_notify: the answer may be cut"),
                (to(serve("good", "nostatus") + "/x") + "/x", "the server's answer makes no sense"),
                (to("https://10.0.2.2:1/LongSecret") + "/x", "fetch: https://10.0.2.2:1 refused: the server refused the connection"),
                (to(serve("good", "expect", location="/other") + "/x") + "/x", "the server answered with status 404"),
                (to("https://10.0.2.2/" + "a" * 2100) + "/x", "fetch: status 302: the address it points to is over 2048 bytes"),
                (to("https://10.0.2.2:1/\x1b[2J") + "/x", "fetch: status 302: the address it points to has bytes that an address cannot have"),
                (to("https://me:secret@10.0.2.2:1/") + "/x", "fetch: status 302: it points to an address with a user name in it, which is not followed"),
                (to("elsewhere") + "/x", "fetch: status 302: it points to an address relative to the one asked, which is not followed"),
            )
            hang, trickle = serve("good", "hang"), serve("good", "trickle")
            hang_server, trickle_server = servers[-2], servers[-1]
            to_hang, to_trickle = to(hang + "/x"), to(trickle + "/x")
            last = serve("good", "normal", 1000)
            script = start + wait_address + [
                ([], f"fetch {good}/big big\r"), (["fetched 1500001 bytes", "> "], f"fetch {one}/first small\r"),
                (["fetch: status 302, on to 10.0.2.2:", "fetched 1000 bytes", "> "], f"fetch {hops}/h/5 five\r"),
                (["status 301, on to", "status 308, on to", "status 307, on to", "status 303, on to", "status 302, on to", "fetched 3000 bytes", "> "], f"fetch {long900}/x nine\r"),
                (["fetched 1000 bytes", "> "], f"fetch {long2048}/x most\r"), (["fetched 1000 bytes", "> "], None),
            ]
            for url, wanted in refused:
                script += [([], f"fetch {url} big\r"), ([wanted, "> "], None)]
            script += [
                ([], f"fetch {to_hang}/x big\r"), (["on to 10.0.2.2:"], ("wait", hang_server.seen("accepted"))), ([], "\x03"),
                (["interrupted", "> "], f"fetch {to_trickle}/x big\r"), (["on to 10.0.2.2:"], ("wait", trickle_server.seen("first-body"))), ([], "\x03"),
                (["interrupted", "> "], f"fetch {last}/x after\r"), (["fetched 1000 bytes", "> "], "files\r"),
                (["  after  1000 bytes", "  big  1500001 bytes", "  five  3000 bytes", "  most  1000 bytes", "  nine  1000 bytes", "  small  1000 bytes", "> "], None),
            ]
        elif variant == "noseed":
            script = start + [([], "fetch https://10.0.2.2:1/ x\r"), (["the network is gone", "> "], "run tls\r"),
                              ([known, "all as published", "> "], None)]
        elif variant == "noclock":
            early = serve("good")
            script = start + wait_address + [([], f"fetch {early}/x x\r"),
                                             (["the clock is earlier than this system's list of authorities", "set it", "> "], "files\r"),
                                             (["> "], None)]
        else:
            crash, good = serve("good", body=2_000_000), serve("good", body=70_000)
            after = serve("good", body=4000)
            # The answer that is cut is fetched over a file that is there: it must stay as it was, and nothing of the fetch may be left.
            script = start + wait_address + [
                ([], f"fetch {good}/before before\r"), (["fetched 70000 bytes", "> "], f"fetch {crash}/crash.test before\r"),
                (["tls: crashing on purpose"], None), (["the TLS helper ended; nothing was saved", "> "], "files\r"),
                (["  before  70000 bytes", "> "], f"fetch {after}/after after\r"), (["fetched 4000 bytes", "> "], "files\r"),
                (["  after  4000 bytes", "  before  70000 bytes", "> "], None),
            ]
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
    finally:
        for server in servers:
            server.close()
        for web in webs:
            web.stop.set()
    problems += [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    # `WRONG` is the known-answer program's word for a case that is not as published.
    problems += [f"saw '{wrong}'" for wrong in ("WRONG",) if wrong in text]
    if variant != "noseed" and "NACRE-TLS-TEST-IMAGE" not in text:
        problems.append("the test image does not say that it is one")
    # The stack `tls` is given must hold what it used with room to spare (a quarter of it at least): the figures are the program's own, from its
    # last words before it ends (test image only).
    problems += tls_stack_problems(text, TLS_FIGURES.get(variant, 1), variant == "noseed")
    if variant == "tls" and text.count("the list of authorities in this image is from") != 1:
        problems.append("the line about an old list of authorities was not printed exactly once")
    if variant in ("tls", "crash", "hostile", "redirect") and ".incoming-" in text:
        problems.append("a file of an answer on its way (.incoming-) is listed after the fetches were over")
    if variant == "tls":
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "big", tls_pattern(big))]
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "small", tls_pattern(1000))]
    elif variant == "hostile":
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "big", tls_pattern(big))]
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "small", tls_pattern(1000))]
        if "  x  " in text:
            problems.append("a file was made by a fetch that was refused")
        # The endless body ends at the shell's limit of 16 MiB ("it is larger than 16 MiB") and not at `tls`'s own (16 MiB of content, "the answer is
        # larger than the limit"): the two are the same number, and the shell counts the bytes it is given, so it is the one that speaks first.
        # The boot therefore cannot show that the limit in `tls` works; the host test `an_answer_that_never_ends_ends_at_the_content_limit` does.
        if "the answer is larger than the limit" in text:
            problems.append("the limit of the content in `tls` spoke before the shell's: the boot's check of which limit it was needs a look")
        # The hostile chain does not take the heap of its size: the line `tls` prints after it says what it mapped.
        heaps = [int(h) for h in re.findall(r"heap mapped (\d+) bytes", text)]
        # The fetch with the long chain (10 500 certificates) is the one whose line says more than 196608: a boot without it checks nothing.
        if max(heaps, default=0) <= 196608:
            problems.append("no figure of the fetch with the long chain: its line says more heap than the others'")
        if max(heaps, default=0) > 512 * 1024:
            problems.append(f"`tls` mapped {max(heaps)} bytes of heap in a boot of hostile servers")
    elif variant == "redirect":
        for path, wanted in (("big", tls_pattern(big)), ("small", tls_pattern(1000)), ("five", tls_pattern(3000)), ("nine", tls_pattern(1000)),
                             ("most", tls_pattern(1000)), ("after", tls_pattern(1000))):
            problems += [f"on the host: {p[:200]}" for p in host_reads(disk, path, wanted)]
        # Where a redirect points is the server's: its host is said, and nothing else of it.
        problems += [f"'{secret}' of a redirect's address is on the terminal" for secret in ("Sig", "LongSecret", "secret", "\x1b[2J", "elsewhere")
                     if secret in text.partition("nacre shell; type help")[2]]
    elif variant == "speed":
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "speed", tls_pattern(size))]
        for key, what in (("http", "http://"), ("aes", "https, AES-128-GCM"), ("chacha", "https, ChaCha20-Poly1305")):
            if key + "1" in marks:
                seconds = marks[key + "1"] - marks[key + "0"]
                print(f"  speed: {what}: {size >> 20} MiB in {seconds:.1f} s by the host's watch, {size / seconds / 1024:.0f} KiB/s")
        for line in re.findall(r"tls: (?:fetched|cipher speed|stack used)[^\n]*", text):
            print("  speed:", line.strip())
    elif variant == "noclock":
        if "  x  " in text:
            problems.append("a file was made by the fetch that was refused")
    elif variant == "crash":
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "after", tls_pattern(4000))]
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "before", tls_pattern(70000))]
    problems += check_places(text, *machine["places"][0]) + check_memory(text, machine["ram"]) + host_check(disk)
    if not problems:
        os.remove(disk)
    return text, problems


# docs/design-time.md 10: network time against two time servers of ours on the host (NTS key establishment on 4460 and NTP on 123, one process,
# the test authority's certificate, a time of its own that runs with the guest's clock). The guest names them `time-a.nacre.test` and
# `time-b.nacre.test`: the host's resolver (which QEMU's DNS asks) has both as 10.0.2.2, the host as the guest sees it, so the guest
# reaches them and no public server is asked. Needs a runner that may `sudo` without a password (a hosted one does) for its /etc/hosts
# and for the two ports below 1024.
TIME_SERVER = os.path.join(TLS_HOST_TARGET, "debug", "nacre-nts-test-server")
TIME_NAMES = ("time-a.nacre.test", "time-b.nacre.test")


def build_time_server():
    subprocess.run(["cargo", "build", "-q", "-p", "nacre-nts-test-server", "-p", "nacre-tls-test-pki", "--target-dir", TLS_HOST_TARGET],
                   cwd=TLS_HOST, check=True)


def prepare_time_host():
    """The names and the low ports, for a GitHub runner (which may `sudo` and is thrown away); the problem, or None. Not on a machine of
    anybody's: there the boot says so and does not run."""
    if not os.environ.get("GITHUB_ACTIONS"):
        return "this boot changes /etc/hosts and takes UDP port 123 of the host with sudo, which it does only on a GitHub runner (GITHUB_ACTIONS is not set)"
    lines = "".join(f"10.0.2.2 {name}\n" for name in TIME_NAMES)
    for command in (["sudo", "-n", "sysctl", "-q", "-w", "net.ipv4.ip_unprivileged_port_start=0"],
                    ["sudo", "-n", "sh", "-c", f"grep -q {TIME_NAMES[0]} /etc/hosts || printf '{lines}' >> /etc/hosts"]):
        done = subprocess.run(command, capture_output=True, text=True)
        if done.returncode != 0:
            return f"the host is not ready for the time servers ({' '.join(command[:4])}: {done.stderr.strip()[:120]})"
    return None


def restore_time_host():
    """Puts back what `prepare_time_host` changed."""
    for command in (["sudo", "-n", "sed", "-i", "/nacre.test/d", "/etc/hosts"],
                    ["sudo", "-n", "sysctl", "-q", "-w", "net.ipv4.ip_unprivileged_port_start=1024"]):
        subprocess.run(command, capture_output=True)


class TimeServer:
    """The test time server (tls-host/nts): `operators` is `{name: "mode[:millis]"}`; its time is `base` plus the time since it started."""

    def __init__(self, folder, base, operators):
        os.makedirs(folder, exist_ok=True)
        subprocess.run([TLS_PKI, "issue", TLS_ROOT_KEY, folder, "good", "10.0.2.2", *TIME_NAMES], check=True)
        command = [TIME_SERVER, "--chain", os.path.join(folder, "chain.bin"), "--key", os.path.join(folder, "key.der"), "--base", str(base)]
        for name, what in operators.items():
            command += ["--operator", f"{name}={what}"]
        self.process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.events = []
        if self.process.stdout.readline().strip() != "ready":
            raise SystemExit(f"the test time server did not start ({operators})")
        threading.Thread(target=lambda: self.events.extend(line.strip() for line in self.process.stdout), daemon=True).start()

    def seen(self, event):
        return lambda: event in self.events

    def close(self):
        self.process.kill()
        self.process.wait()


def time_machine():
    """`tls_machine`'s image (the test authority for `time` too), with the name of the boot that tries network time."""
    machine = tls_machine("tls")
    note = ("network time (docs/design-time.md): two time servers of ours on the host, with NTS; both agree and the clock is set from the network, "
            "then one that says nothing, two that disagree, one that says DENY, one that names another server; `date` says each in words")
    return dict(machine, name="x86-full-shell-time", runner=run_time, tls="time", note=note)


def run_time(machine, name, log, timeout):
    """The boot of `time_machine`. The server is started again, with another answer, for each case; its time is the guest's (`base` plus
    the time since QEMU started), so an answer agrees with the clock but for the cases that are meant not to."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    unready = prepare_time_host()
    if unready:
        return "", [unready]
    try:
        return run_time_prepared(machine, name, log, timeout)
    finally:
        restore_time_host()


def run_time_prepared(machine, name, log, timeout):
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    folder = os.path.join(OUT, name + "-pki")
    base = calendar.timegm(time.strptime(TLS_CLOCK, "%Y-%m-%dT%H:%M:%S"))
    a, b = TIME_NAMES
    booted, started, servers, quiet = [None], [0], [], []

    def serve(operators):
        """The wait step that stops the server there is and starts one with `operators` (mode and millis for each of the two names)."""
        def start():
            for old in servers:
                old.close()
            servers.clear()
            now = base + int(time.monotonic() - booted[0])
            started[0] += 1
            servers.append(TimeServer(os.path.join(folder, f"server-{started[0]}"), now, {a: operators[0], b: operators[1]}))
            return True
        return ([], ("wait", start))

    def seen(event, pause=0):
        def check():
            if servers and servers[-1].seen(event)():
                time.sleep(pause)
                return True
            return False
        return ([], ("wait", check))

    def files_ready():
        return re.search(r"files: opened a pool [^\n]* sessions at most", log_text(log))

    start = [(["nacre shell; type help", "> "], ("wait", files_ready))]
    script = start + [
        ([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], "date\r"),
        # No name is built in for a test: the shell asks nobody until two are named.
        (["network time: no time servers are named (date server A B)", "> "], None),
        serve(("normal", "normal")),
        ([], f"date server {a} {b}\r"), ([f"time servers: {a}, {b}", "> "], None),
        ([f"time: set from the network, within"], "date\r"),
        (["from the network, authenticated", f"network time: {a} and {b} agree:", "ms", "> "], None),
        # A typed time that differs from the network's by half an hour stays, and is said with both; `date auto` takes the network's.
        serve(("normal", "normal")),
        ([], "date set 2027-03-01 12:30:00\r"), (["it is now 2027-03-01 12:30:00 UTC", "> "], "date network on\r"),
        (["network time is on", "> "], None), seen(f"ntp {b} normal", 8),
        ([], "date\r"), (["the time you typed stays", "date auto takes the network's", "> "], None),
        serve(("normal", "normal")),
        ([], "date auto\r"), (["asked for now", "> "], None), seen(f"ntp {b} normal", 8),
        ([], "date\r"), (["from the network, authenticated", "> "], None),
        # One that says nothing: the other one's answer alone does not make the first time, and is said.
        serve(("normal", "mute")),
        ([], "date auto\r"), (["asked for now", "> "], None), seen(f"ntp {b} mute", 10),
        ([], "date\r"), ([f"network time: only {a} answered", "> "], None),
        # Two that do not agree: nothing moves.
        serve(("normal", "normal:3600000")),
        ([], "date auto\r"), (["asked for now", "> "], None), seen(f"ntp {b} normal", 6),
        ([], "date\r"), (["the two disagree, so nothing moves", "> "], None),
        # DENY: that one is not asked again.
        serve(("deny", "normal")),
        ([], "date auto\r"), (["asked for now", "> "], None), seen(f"ntp {a} deny", 6),
        ([], "date\r"), ([f"{a} asked us to stop", "> "], None),
        # Another server named for the time is not followed.
        serve(("normal", "other-server")),
        ([], "date auto\r"), (["asked for now", "> "], None), seen(f"ke {b} other-server", 6),
        ([], "date\r"), ([f"{b} refused: it named another server", "> "], None),
        ([], "date network off\r"), (["network time is off", "> "], None),
        ([], ("wait", lambda: quiet.append(len(servers[-1].events)) or True)), ([], ("wait", lambda: time.sleep(10) or True)),
        ([], ("wait", lambda: quiet.append(len(servers[-1].events)) or True)),
        ([], "date\r"), (["network time: off", "> "], None),
    ]
    text, problem = "", None
    try:
        with open(log, "wb") as out:
            booted[0] = time.monotonic()
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
    finally:
        for server in servers:
            server.close()
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if len(quiet) != 2 or quiet[0] != quiet[1]:
        problems.append(f"the servers heard from the guest after `date network off` (events {quiet})")
    for once in (f"time: asking {a}, {b}", "time: set from the network, within"):
        if text.count(once) != 1:
            problems.append(f"the boot log says '{once}' {text.count(once)} times, not once")
    problems += check_places(text, *machine["places"][0]) + check_memory(text, machine["ram"]) + host_check(disk)
    if not problems:
        os.remove(disk)
    return text, problems


# docs/design-usb.md stage U8: `usbfat` beside `usbdisk` on a stick that is an
# image file. `product` is the kernel as it is (`usb` and `usb-write`), `test`
# the one with a program that sends two reports, again until each is saved
# (`user/src/bin/root/usbsender.rs`). Every line begins with a stick without
# NACRE.RPT, which must stay byte for byte what it was.
USB_JOIN_FEATURES = {"product": "usb,usb-write", "test": "usb-report-test"}
USB_JOIN_KERNELS = {kind: os.path.join(ROOT, "target", f"usbjoin-{kind}", "x86_64-unknown-uefi", "debug", "kernel.efi")
                    for kind in USB_JOIN_FEATURES}


def usb_join_report(letter):
    """What the sender sends as NR`letter`.TXT."""
    return b"".join(b"line %05d of report NR%c of the test..\r\n" % (n, ord(letter)) for n in range(3000))


USB_JOIN_READY = r"^usbfat: ready$"
USB_JOIN_REPORTS = {"NRA.TXT": usb_join_report("A"), "NRB.TXT": usb_join_report("B")}


def build_usbjoin(kind):
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET, "--features",
                    USB_JOIN_FEATURES[kind], "--target-dir", os.path.join(ROOT, "target", f"usbjoin-{kind}")],
                   cwd=ROOT, check=True)


def usb_join_stick(what):
    """`plain`: no NACRE.RPT anywhere. `full`: too few clusters free for a report. Otherwise the
    stick of `usbfat`'s own lines. All are of one size."""
    files = usb_files()
    if what == "plain":
        del files["NACRE.RPT"]
        decoy = usb_volume({"BOOT.TXT": b"a computer boots from this\n"})
        disk = bytearray(usb_disk(usb_volume(files)))
        at = USB_FIRST * SECTOR
        disk[at:at + len(decoy)] = decoy
        return bytes(disk)
    return usb_disk(usb_volume(files, leave=100 if what == "full" else None))


def usb_join_held(before, after, saved, label, pulled=False):
    """The stick holds each report `saved` names, as sent, and every file it
    had, as it was. Any other new file is a whole report. A stick that was not
    `pulled` changed nowhere else and is clean."""
    old, *_ = usb_read(usb_parts(before)[1])
    new, dirty, wrong = usb_read(usb_parts(after)[1])
    problems = []
    if usb_parts(after)[0] != usb_parts(before)[0]:
        problems.append(f"{label}: the disk changed outside the data partition")
    changed = sorted(path for path in old if new.get(path) != old[path])
    if changed:
        problems.append(f"{label}: files it had are changed or gone: {changed}")
    for path in set(new) - set(old):
        if new[path][1] not in USB_JOIN_REPORTS.values():
            problems.append(f"{label}: {path} is there and is not a whole report ({len(new[path][1])} bytes)")
    for path, sent in saved.items():
        if path not in new or new[path][1] != USB_JOIN_REPORTS[sent]:
            problems.append(f"{label}: {sent} was said to be saved as {path}, which does not hold it")
    bad = [w for w in wrong if "two chains" in w or "two entries" in w]
    if not pulled:
        bad = wrong + (["the volume is left dirty"] if dirty else [])
        taken = set().union(*[usb_chain(usb_parts(after)[1], path) for path in set(new) - set(old)])
        if set(new) != set(old):
            problems += usb_kept(before, after, taken, label)
        elif after != before:
            problems.append(f"{label}: nothing was saved and the stick changed")
        bad += fsck_volume(usb_parts(after)[1], label)
    return problems + [f"{label}: {w}" for w in bad]


def usb_join_machine(name, what, note):
    machine = usb_disk_machine(name, "qemu-xhci", note)
    machine.update(runner=run_usb_join, what=what, usbjoin="product" if what == "product" else "test")
    return machine


def run_usb_join(machine, name, log, timeout):
    what, kind = machine["what"], machine["usbjoin"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    kernel = USB_JOIN_KERNELS[kind]
    stick = os.path.join(OUT, f"usbjoin-{name}-boot.img")
    options = f"report-kill={what.removeprefix('kill-')}\n".encode() if what.startswith("kill-") else None
    if what == "hang":
        options = b"report-deadline=short\n"
    make_stick(kernel, stick, options=options)
    with open(kernel, "rb") as f:
        image = f.read()
    problems = [f"the kernel lacks the mark {m}" for m in (*USB_WRITE_MARKS, USB_STOR_WRITE_MARK) if m not in image]
    # The test's hooks, which the kernel as it is must not hold.
    for mark in (b"report-kill=", b"report-deadline="):
        if (mark in image) != (kind == "test"):
            problems.append(f"the {kind} kernel {'holds' if mark in image else 'lacks'} {mark}")

    # The sticks of this line, in the order they are first put in; `slow` ones
    # take about two seconds for a report.
    sticks = {"report": ["plain", "marked"], "refused": ["plain", "protected", "full", "marked"],
              "pull": ["plain", "slow1", "slow2", "slow3", "marked"], "kill-usbfat": ["plain", "slow1", "marked"],
              "kill-usbdisk": ["plain", "slow1", "marked"], "kill-xhci": ["plain", "slow1", "marked"],
              "hang": ["plain", "stuck", "marked"], "product": ["plain", "marked"]}[what]
    paths = {k: os.path.join(OUT, f"usbjoin-{name}-{k}.img") for k in sticks}
    contents = {k: usb_join_stick(k if k in ("plain", "full") else "marked") for k in sticks}
    command = [a.replace(usb_file(STICK), stick) for a in machine["command"]]
    # The stick on the port that is not named is one a report could go to.
    paths["other"] = os.path.join(OUT, f"usbjoin-{name}-other.img")
    contents["other"] = usb_join_stick("marked")
    with open(paths["other"], "wb") as f:
        f.write(contents["other"])
    command[command.index("driver=null-co,node-name=other,size=1048576,read-zeroes=on")] = (
        f"driver=file,filename={paths['other']},node-name=other")
    for k in sticks:
        with open(paths[k], "wb") as f:
            f.write(contents[k])
        read_only = ",read-only=on" if k == "protected" else ""
        if k.startswith("slow") or k == "stuck":
            # `stuck` takes longer for a report than its line gives `usbfat`,
            # and less for one command than `usbdisk` gives the stick (10 s).
            rate = 12288 if k == "stuck" else 65536
            command += ["-object", f"throttle-group,id=group-{k},x-bps-write={rate}",
                        "-blockdev", f"driver=file,filename={paths[k]},node-name=file-{k}",
                        "-blockdev", f"driver=throttle,node-name={k},throttle-group=group-{k},file=file-{k}"]
        else:
            command += ["-blockdev", f"driver=file,filename={paths[k]},node-name={k}{read_only}"]
    command += ["-device", "usb-storage,id=o1,drive=other,bus=usb.0,port=1",
                "-device", "usb-storage,id=s1,drive=plain,bus=usb.0,port=2"]

    # For each stick: the reports said to be saved while it was in, as
    # {name on the stick: name sent}.
    saved = {k: {} for k in sticks}
    pulled = set()
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def said():
                # Whole lines only.
                text = log_text(log)
                return text[:text.rfind("\n") + 1]

            def wait(ready, what_for):
                while True:
                    got = ready()
                    if got:
                        return got
                    text = said()
                    stop = PANIC.search(text) or re.search(r"^(root|xhci|usbdisk|usbfat|sender): WRONG.*$", text, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what_for} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.01)

            def until(pattern, after=0):
                return wait(lambda: re.compile(pattern, re.MULTILINE).search(said(), after), f"'{pattern}'")

            def outcome(after):
                """The sender's next outcome from `after` on: (why not, or None; where it ends)."""
                found = until(r"^sender: (NR.\.TXT) (?:not saved: (.*)|saved as (\S+), \d+ bytes)$|"
                              r"^sender: saved (NR.\.TXT) as (\S+), \d+ bytes$", after)
                if found.group(4):
                    saved[into][found.group(5)] = found.group(4)
                return found.group(2), found.end()

            monitor = Monitor(path, process)
            count, into = 1, "plain"

            def unplug():
                nonlocal count
                monitor.command(f"device_del s{count}")
                wait(lambda: len(re.findall(r"^root: usb: port 2 device \d+: gone$", said(), re.MULTILINE)) >= count,
                     "the stick gone")

            def plug(k):
                nonlocal count, into
                count, into = count + 1, k
                mark = len(said())
                monitor.command(f"device_add usb-storage,id=s{count},drive={k},bus=usb.0,port=2")
                return mark

            def nothing_new(k):
                """Whether the stick of `k` holds only the files it was made with."""
                with open(paths[k], "rb") as f:
                    held = f.read()
                return set(usb_read(usb_parts(held)[1])[0]) == set(usb_read(usb_parts(contents[k])[1])[0])

            def exchange(k):
                """Another stick in the port, once its `usbfat` runs."""
                unplug()
                # With no stick in, a report is answered all the same.
                if kind == "test" and "sender: done" not in said():
                    until(r"^sender: NR.\.TXT not saved: no stick for reports", len(said()))
                mark = plug(k)
                until(USB_JOIN_READY, mark)
                return mark

            def differing(k):
                with open(paths[k], "rb") as f:
                    held = f.read()
                return sum(held[n:n + SECTOR] != contents[k][n:n + SECTOR] for n in range(0, len(held), SECTOR))

            first = until(USB_JOIN_READY)
            if kind == "product":
                exchange("marked")
                time.sleep(2)
            else:
                # Asked of the `usbfat` that has this stick.
                until(r"^sender: sending NRA\.TXT\n(?:.*\n)*?sender: NRA\.TXT not saved: no stick for reports",
                      first.end())
            if what == "report":
                exchange("marked")
                until(r"^sender: done$")
            elif what == "refused":
                until(r"^sender: NRA\.TXT not saved: the stick takes no writes", exchange("protected"))
                until(r"^sender: NRA\.TXT not saved: the stick is full", exchange("full"))
                exchange("marked")
                until(r"^sender: done$")
            elif what == "pull":
                # Before anything is written, at the first sector that
                # changes, and in the middle of the report's data.
                for k, ready in (("slow1", None), ("slow2", 1), ("slow3", 120)):
                    mark = exchange(k)
                    if ready is None:
                        until(r"^sender: sending NR.\.TXT$", mark)
                    else:
                        wait(lambda: differing(k) >= ready, f"{ready} sectors written to {k}")
                    pulled.add(k)
                    at = len(said())
                    unplug()
                    why, at = outcome(at)
                    # Pulled in the middle of the writes, it is said to need a
                    # check; "not on it" only of a stick that does not hold it.
                    if ready is not None and not (why or "").startswith("the stick failed while being written"):
                        problems.append(f"{k}: pulled while written, the sender was told: {why}")
                    if ready is None and (why is None or "while being written" in why):
                        problems.append(f"{k}: pulled before anything was written, the sender was told: {why}")
                    if why is not None and ("not on it" in why or ready is None) and not nothing_new(k):
                        problems.append(f"{k}: the sender was told '{why}', and there is a new file")
                    # Put back: the report is sent again, and saved or refused.
                    mark = plug(k)
                    until(USB_JOIN_READY, mark)
                    found = until(r"^sender: (saved NR.*|NR.\.TXT not saved: (this stick needs a check.*))$", mark)
                    outcome(found.start())
                    if found.group(2) is not None and ready is None:
                        problems.append(f"{k}: pulled before anything was written, and then: {found.group(0)}")
                exchange("marked")
                until(r"^sender: done$")
            elif what.startswith("kill-") or what == "hang":
                first = "stuck" if what == "hang" else "slow1"
                mark = exchange(first)
                pulled.add(first)
                if what == "hang":
                    until(r"^root: usb: usbfat did not finish in time$", mark)
                else:
                    until(f"^root: usb: test: ending {what.removeprefix('kill-')}$", mark)
                if what != "kill-xhci":
                    which = "the stick's driver" if what == "kill-usbdisk" else "usbfat"
                    until(f"^root: usb: port 2: {which} ended$", mark)
                why, at = outcome(mark)
                # Its driver gone, `usbfat` still answers; itself gone, the
                # sender's library has to.
                expected = "no answer" if what in ("kill-usbfat", "hang") else "the stick failed while being written"
                if why is None or not why.startswith(expected):
                    problems.append(f"the sender of the report that was cut was told: {why}")
                # What is asked while neither runs, the root task answers.
                why, at = outcome(until(USB_JOIN_READY, at).end())
                if why is not None and not why.startswith("this stick needs a check"):
                    problems.append(f"the report sent again was refused: {why}")
                exchange("marked")
                until(r"^sender: done$")
            unplug()
            # Every saved line, with the stick that was in when it was said.
            text = said()
            if re.search(r"(\d+) DMA faults", text) and any(int(n) for n in re.findall(r"(\d+) DMA faults", text)):
                problems.append("DMA faults")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()

    # The last reports were saved while the last stick was in.
    text = log_text(log)
    for sent, as_name in re.findall(r"^sender: saved (NR.\.TXT) as (\S+), \d+ bytes$", text, re.MULTILINE):
        if not any(held.get(as_name) == sent for held in saved.values()):
            saved[sticks[-1]][as_name] = sent
    for k in sticks:
        with open(paths[k], "rb") as f:
            after = f.read()
        if k in ("plain", "protected", "full") or kind == "product":
            if after != contents[k]:
                problems.append(f"{k}: the stick changed")
        else:
            problems += usb_join_held(contents[k], after, saved[k], k, pulled=k in pulled)
    if kind == "test":
        names = set(re.findall(r"^sender: saved (NR.\.TXT) as", text, re.MULTILINE))
        if names != set(USB_JOIN_REPORTS):
            problems.append(f"reports saved: {sorted(names)}")
    machine["bench_note"] = "; ".join(f"{k}: {sorted(v)}" for k, v in saved.items() if v)
    return text, problems


def usb_written(sector, tag):
    """Sector `sector` as write `tag` leaves it (`root/usbwrite.rs`)."""
    mask = (0x5a000000 | tag * 0x00010101) & 0xffffffff
    return struct.pack("<128I", *(w ^ mask for w in struct.unpack("<128I", usb_sector(sector))))


def usb_write_machine(name, what, note):
    """`usb_disk_machine` with the write build, on a stick that is an image
    file: `write` as it is, `protect` write protected, `flush` a stick whose
    flushes fail, `pull` pulled while it is written."""
    machine = usb_disk_machine(name, "qemu-xhci", note)
    command = [a.replace(usb_file(STICK), USBWRITE_STICK) for a in machine["command"]]
    machine.update(command=command, runner=run_usb_write, what=what, usbwrite=True)
    return machine


def run_usb_write(machine, name, log, timeout):
    problems = []
    what = machine["what"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    make_stick(USBWRITE_KERNEL, USBWRITE_STICK)
    with open(USBWRITE_KERNEL, "rb") as f:
        kernel = f.read()
    problems += [f"the write build lacks the mark {m}" for m in (*USB_WRITE_MARKS, USB_STOR_WRITE_MARK)
                 if m not in kernel]
    image = os.path.join(OUT, f"usb-disk-{name}.img")
    named, unnamed = (os.path.join(OUT, f"usb-{n}-{name}.pcap") for n in ("named", "unnamed"))
    for capture in (named, unnamed):
        with contextlib.suppress(FileNotFoundError):
            os.remove(capture)
    sectors = USB_PULL_SECTORS if what == "pull" else USB_SECTORS
    content = bytearray(b"".join(usb_sector(n) for n in range(sectors)))
    if what != "unsigned":
        at = USB_SIGNATURE_SECTOR * SECTOR
        content[at:at + SECTOR] = USB_SIGNATURE.ljust(SECTOR, b"\0")
    content = bytes(content)
    with open(image, "wb") as f:
        f.write(content)
    disk = f"driver=file,filename={image}"
    command = list(machine["command"])
    if what == "protect":
        command += ["-blockdev", f"{disk},node-name=disk,read-only=on"]
    elif what == "flush":
        # `blkdebug` sees the flush of a node above it, so there is one.
        command += ["-blockdev", f"{disk},node-name=file",
                    "-blockdev", "driver=blkdebug,node-name=faulty,image=file,inject-error.0.event=flush_to_disk,"
                                 "inject-error.0.iotype=flush,inject-error.0.errno=5",
                    "-blockdev", "driver=raw,node-name=disk,file=faulty"]
    elif what == "pull":
        # Slow enough that 2 MiB takes about a second.
        command += ["-object", "throttle-group,id=slow,x-bps-write=2097152",
                    "-blockdev", f"{disk},node-name=file",
                    "-blockdev", "driver=throttle,node-name=disk,throttle-group=slow,file=file"]
    else:
        command += ["-blockdev", f"{disk},node-name=disk"]
    command += ["-device", f"usb-storage,id=o1,drive=other,bus=usb.0,port=1,pcap={unnamed}",
                "-device", f"usb-storage,id=s1,drive=disk,bus=usb.0,port=2,pcap={named}"]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern):
                while True:
                    text = log_text(log)
                    # Whole lines only.
                    found = re.search(pattern, text[:text.rfind("\n") + 1], re.MULTILINE)
                    if found:
                        return found
                    stop = PANIC.search(text) or re.search(
                        r"^((root|xhci|usbdisk): WRONG|root: usbdisk: CHECK FAILED).*$", text, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            monitor = Monitor(path, process)
            if what == "pull":
                until(r"^root: usbwrite: round 3 flushed$")
                # The next round's first sector is in the image: the write
                # that carries it is under way.
                at, begun = USB_PULL_FIRST * SECTOR, usb_written(USB_PULL_FIRST, 104)
                with open(image, "rb", buffering=0) as f:
                    while os.pread(f.fileno(), SECTOR, at) != begun:
                        if process.poll() is not None or time.monotonic() > deadline:
                            raise OSError("round 4 did not reach the image")
                        time.sleep(0.01)
                monitor.command("device_del s1")
            until(r"^root: usbdisk: done$")
            if what == "flush":
                # A driver that lost writes ends; the next one resets the stick.
                until(r"^root: usbdisk: a stick served again was read at 4 places$")
            if what != "pull":
                monitor.command("device_del s1")
            until(r"^root: usbdisk: ended with the stick gone$")
            until(r"^root: usb: port 2 device (\d+): gone$")
            until(r"xhci idle: .*$")
            text = log_text(log)
            faults = [int(n) for n in re.findall(r"(\d+) DMA faults", text)]
            if not faults or any(faults):
                problems.append(f"DMA faults: {faults}")
            problems += expect_lines(text, {
                "write": [
                    "usbdisk: 16389 blocks of 512 bytes, one client may write",
                    "root: usbwrite: single blocks, the last block and 2 MiB in one request are written",
                    "root: usbwrite: a vectored write and a flush are done",
                    "root: usbwrite: what was written is read back, its neighbours are what they were",
                    "root: usbwrite: writes past the end are refused whole",
                    "root: usbwrite: a second client is refused for WRITE, WRITEV, FLUSH and DERIVE, and INFO says so",
                    "root: usbwrite: a narrowed session writes only inside its range",
                    "root: usbwrite: a write whose buffer is gone is answered GONE",
                    "root: usbwrite: done",
                ],
                "protect": ["usbdisk: 16389 blocks of 512 bytes, write protected",
                            "root: usbdisk: writes are refused",
                            "root: usbwrite: the stick is write protected: every write and flush is refused"],
                "unsigned": ["root: usbwrite: the stick has no test signature: nothing is written"],
                "flush": ["root: usbwrite: a flush the stick failed was answered",
                          "usbdisk: writes may be lost; the disk is given up"],
                "pull": ["root: usbwrite: the stick left in round "],
            }[what])
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    with open(image, "rb") as f:
        after = f.read()
    expected = bytearray(content)

    def put(first, count, tag):
        for n in range(first, first + count):
            expected[n * SECTOR:(n + 1) * SECTOR] = usb_written(n, tag)

    for first, count, tag in {"write": USB_WRITES, "protect": [], "unsigned": [], "flush": USB_WRITES[:1],
                              "pull": USB_WRITES[:1]}[what]:
        put(first, count, tag)
    # Rounds whose flush was answered: their data is on the stick. In the round
    # the stick left in, each sector is that round's or the one's before.
    flushed = len(re.findall(r"^root: usbwrite: round \d+ flushed$", log_text(log), re.MULTILINE))
    if what == "pull":
        region = range(USB_PULL_FIRST, USB_PULL_FIRST + USB_PULL_COUNT)
        states = [usb_written(n, 100 + flushed) for n in region], [usb_written(n, 101 + flushed) for n in region]
        new = old = 0
        for i, n in enumerate(region):
            held = after[n * SECTOR:(n + 1) * SECTOR]
            if held in (states[0][i], states[1][i]):
                new += held == states[1][i]
                old += held == states[0][i]
                expected[n * SECTOR:(n + 1) * SECTOR] = held
        machine["bench_note"] = f"pulled in round {flushed + 1}: {new} sectors of it on the stick, {old} of the one before"
        if not new or not old:
            problems.append(f"the stick was not pulled in the middle of a write: {new} new sectors, {old} old")
    if len(after) != len(expected):
        problems.append("the image changed its size")
    else:
        wrong = [n for n in range(sectors) if after[n * SECTOR:(n + 1) * SECTOR] != expected[n * SECTOR:(n + 1) * SECTOR]]
        if wrong:
            problems.append(f"the image differs in {len(wrong)} sectors, first {wrong[:5]}")
    try:
        sent, others = usb_commands(named), usb_commands(unnamed)
        allowed = USB_COMMANDS if what in ("protect", "unsigned") else USB_COMMANDS | {USB_WRITE_COMMAND, USB_SYNC_COMMAND}
        if 0x28 not in sent or set(sent) - allowed:
            problems.append(f"commands to the stick: {sorted(set(sent))}")
        if others:
            problems.append(f"the stick on the unnamed port was driven: {sorted(set(others))}")
        # Every write once: a command repeated after an unclear end would show.
        writes, syncs = sent.count(USB_WRITE_COMMAND), sent.count(USB_SYNC_COMMAND)
        pieces = sum(-(-count // 128) for _, count, _ in USB_WRITES)
        # The one `SYNCHRONIZE CACHE` before the first write, and each `FLUSH`.
        wanted = {"write": (pieces, 4), "protect": (0, 0), "unsigned": (0, 0), "flush": (1, 2)}
        if what in wanted and (writes, syncs) != wanted[what]:
            problems.append(f"{writes} writes and {syncs} flushes sent, not {wanted[what]}")
        if what == "pull" and not 1 + 32 * flushed < writes <= 1 + 32 * (flushed + 1):
            problems.append(f"{writes} writes sent for {flushed} rounds of 32 and one more begun")
    except OSError as error:
        problems.append(f"no capture: {error}")
    return log_text(log), problems


# The lines of stage U6 (docs/design-usb.md): a stick put back, `xhci` and
# `usbdisk` ended, hung or given up.
USB_GONE = r"^root: usb: port 2 device (\d+): gone$"
USB_LISTED_STICK = r"^root: usb: port 2 device (\d+): .*: storage, bound"
USB_SERVED = r"^root: usb: port 2: the stick is served, \d+ blocks, (\d+) ms after it was listed$"

# The sticks behind `x86-usb-hub-kill`'s hubs, which no one drives.
USB_KILL_STICKS = ("7.1", "7.2.4")


def usb_behind(path):
    return rf"^root: usb: port {re.escape(path)} device \d+: full speed, .*storage, bound"


class UsbLives:
    """When each `xhci` started and ended, and what it had listed behind the
    hubs, as seen while the log is read: for the sticks there, which an `xhci`
    that is ended early need not have come to."""

    def __init__(self):
        self.read = 0
        self.lives = []

    def see(self, text, now):
        whole = text.rfind("\n") + 1
        for line in text[self.read:whole].splitlines():
            if line.startswith("xhci: version "):
                self.lives.append({"from": now, "to": None, "listed": {}})
            elif line == "[kernel] xhci ended by another" and self.lives:
                self.lives[-1]["to"] = now
            elif self.lives:
                for path in USB_KILL_STICKS:
                    if re.match(usb_behind(path), line):
                        self.lives[-1]["listed"].setdefault(path, now)
        self.read = max(self.read, whole)

    def missing(self):
        """What is wrong: the last `xhci` must have listed both sticks, and so
        must any that ran more than twice as long as the slowest listing seen,
        and two seconds. Fewer than two seen is a problem of its own: the
        test ends `xhci` at least once, and a line that changed its words
        would otherwise leave nothing to check."""
        problems = []
        if len(self.lives) < 2:
            problems.append(f"{len(self.lives)} starts of xhci seen, not the two or more the test makes")
        for path in USB_KILL_STICKS:
            took = [life["listed"][path] - life["from"] for life in self.lives if path in life["listed"]]
            enough = 2 * max(took, default=0) + 2
            for n, life in enumerate(self.lives, 1):
                last = n == len(self.lives)
                ran = (life["to"] or time.monotonic()) - life["from"]
                if path not in life["listed"] and (last or ran > enough):
                    problems.append(f"the stick at {path} was not listed by xhci {n} of {len(self.lives)}, "
                                    f"which ran {ran:.1f} s" + (" and is the last" if last else ""))
        return problems


@functools.lru_cache(maxsize=None)
def cut_once(pattern):
    """`pattern` as it stands, or cut in two at one place by the end of a line
    or the shell's prompt; `None` where that cannot be said of it."""
    if "|" in pattern.replace(r"(?=\[|$)", "") or re.compile(pattern).groups:
        return None
    ways = [f"(?:{pattern})"]
    for at in range(2 if pattern.startswith("^") else 1, len(pattern)):
        head, tail = pattern[:at], pattern[at:]
        # What is left has to say something of its own.
        if head.count("{") != head.count("}") or not re.search(r"\w", tail.replace(r"\d", "").replace(r"\w", "")):
            continue
        try:
            re.compile(head), re.compile(tail)
        except re.error:
            continue
        ways.append(rf"(?:{head})(?:[^\n]{{0,30}}\n(?:> )?|> )(?:{tail})")
    return re.compile("|".join(ways), re.MULTILINE)


@functools.lru_cache(maxsize=16)
def lines_found(pattern, text):
    """What `pattern` matches in `text`. The kernel's log and the console share
    a serial line, and what the shell prints may land inside a line of the log:
    one cut once is found too."""
    found = re.findall(pattern, text, re.MULTILINE)
    cut = cut_once(pattern)
    if cut is None:
        return found
    # The end of a line and the prompt after it may land in two places of one.
    without = re.sub(r"(?<=[^\n])> ", "", text)
    return max(([m.group(0) for m in cut.finditer(t)] for t in (text, without)), key=len)


def said_in(text, said):
    """Whether the shell's `text` is in `said`, whole or cut in at most two
    places by the kernel's log, which shares the serial port byte by byte: by a
    few characters, or by the rest of a line of it. No piece of a cut text is
    one character, and none is cut at a digit, so that letters that happen to
    follow each other, or another number, are not taken for it."""
    if text in said:
        return True
    # Every way of cutting keeps both ends.
    if text[:2] not in said or text[-2:] not in said:
        return False
    cut = r"(?:[^\n]{1,8}?|[^\n]{0,200}\n)"
    ends = [i for i in range(2, len(text) - 1) if not (text[i - 1].isdigit() or text[i].isdigit())]
    ways = [(text[:i], text[i:]) for i in ends]
    ways += [(text[:i], text[i:j], text[j:]) for i in ends for j in ends if j >= i + 2]
    return any(re.search(cut.join(map(re.escape, way)), said) for way in ways)


def refuse_mac_boots(platform=sys.platform, environ=os.environ):
    """Ends the script on a Mac, before anything is built, unless its user allowed boots there."""
    if platform == "darwin" and environ.get("NACRE_MAC_BOOTS") != "allowed":
        sys.exit("no boots on a Mac: test boots run on GitHub, on a branch that is pushed:\n"
                 "    gh workflow run daily.yml --ref <branch> -f only=<part of a machine's name>\n"
                 "Boots that need more than 4 cores: the same with -f large=true (a paid machine, so only for those).\n"
                 "Only if the user of this Mac has asked for boots here, set NACRE_MAC_BOOTS=allowed for that one command.")


# The names of the time servers a build asks, for the builds of every test (docs/design-time.md 5): `none`, so that no build made here asks a
# public server for the time; the shell asks nobody until `date server A B` names two of ours. `full`, built with nothing set, has the
# two public names (scripts/test-build-env.py); only a test's build sets this, and only here.
TIME_SERVERS = "none"


def no_public_time_servers():
    """Every build made from here gets `NACRE_TIME_SERVERS=none`: set once in the environment, which every child process copies."""
    os.environ["NACRE_TIME_SERVERS"] = TIME_SERVERS


def time_servers_self_test():
    """No build of this script goes without that setting: each `env=` handed to a build is made from `os.environ` (which has it), and nothing
    here removes or changes the variable but the one function above."""
    source = open(os.path.abspath(__file__), encoding="utf-8").read()
    # What could hand a build another environment: `env=` of a name that is not made from os.environ, or an `os.environ` without the setting.
    for number, line in enumerate(source.splitlines(), 1):
        code = line.split("#")[0]
        if re.search(r"env=(dict\(\)|\{|None)", code) and "os.environ" not in code:
            raise AssertionError(f"test-matrix.py:{number}: a build environment that does not start from os.environ: {line.strip()}")
    # Set as main() sets it, the environment of a child has it.
    saved = os.environ.get("NACRE_TIME_SERVERS")
    try:
        os.environ.pop("NACRE_TIME_SERVERS", None)
        no_public_time_servers()
        assert dict(os.environ)["NACRE_TIME_SERVERS"] == "none"
        assert dict(os.environ, X="1")["NACRE_TIME_SERVERS"] == "none"
    finally:
        if saved is None:
            os.environ.pop("NACRE_TIME_SERVERS", None)
        else:
            os.environ["NACRE_TIME_SERVERS"] = saved


def self_test():
    nvme_trace_self_test()
    time_servers_self_test()
    """Checks of this script's own checks, with no machine. Raises."""
    # The parts of the daily run are together every machine, once.
    for size in (0, 1, 5, 6, 7, 240):
        for count in (1, 6):
            parts = [part(list(range(size)), i, count) for i in range(1, count + 1)]
            assert sorted(m for p in parts for m in p) == list(range(size)), (size, count)
    assert shard_of("2/6") == (2, 6)
    refuse_mac_boots("linux", {})
    refuse_mac_boots("darwin", {"NACRE_MAC_BOOTS": "allowed"})
    for environ in ({}, {"NACRE_MAC_BOOTS": ""}, {"NACRE_MAC_BOOTS": "1"}):
        try:
            refuse_mac_boots("darwin", environ)
        except SystemExit as refusal:
            assert "daily.yml" in str(refusal), refusal
        else:
            raise AssertionError(f"boots on a Mac were not refused: {environ}")
    for bad in ("0/6", "7/6", "6", "a/6", "1/0", "-1/6"):
        try:
            shard_of(bad)
        except argparse.ArgumentTypeError:
            continue
        raise AssertionError(bad)
    for text, said in (("the stick is gone", "root: starthe stick is gotneing it again"),
                       ("the stick is gone", "root: usb: xhthe stick is gocnei ended; start\ning > it again"),
                       ("there is no stick", "there is [kernel] usbread ended\nno stick")):
        assert said_in(text, said), (text, said)
    # Letters that only follow each other are not a shell's line.
    for text, said in (
            ("keep me", "root: usb: port 1: usbread ended; kept as it was, 0 DMA faults on the frame"),
            ("copied 28 bytes", "root: usb: ending usbdisk, as the test asks\nfiles: 2 bytes, writes 8"),
            ("the stick is gone", "root: usb: the stick is served, 69112 blocks, gone"),
            ("there is no stick", "usbread: the stick's driver ended: there is no USB"),
            ("copied 28 bytes", "copied 5242880 bytes\n")):
        assert not said_in(text, said), (text, said)
    def missing(*steps):
        lives, text, start = UsbLives(), "", time.monotonic() - 1000
        for at, add in steps:
            text += add
            lives.see(text, start + at)
        if lives.lives and lives.lives[-1]["to"] is None:
            lives.lives[-1]["to"] = lives.lives[-1]["from"] + 40
        return lives.missing()

    version, ended = "xhci: version 1.00, 8 ports\n", "[kernel] xhci ended by another\n"
    line = "root: usb: port {} device 3: full speed, 46f4:0001 class 00/00/00 configuration 1 interface 0: storage, bound\n"
    both = line.format("7.1") + line.format("7.2.4")
    assert missing((0, version), (10, both), (20, ended), (21, version), (31, both)) == []
    # One that was ended early need not have come to them.
    assert missing((0, version), (10, both), (20, ended), (21, version), (25, ended), (26, version), (36, both)) == []
    # One that ran long enough must, and so must the last.
    assert len(missing((0, version), (10, both), (20, ended), (21, version), (60, ended), (61, version), (71, both))) == 2
    assert len(missing((0, version), (10, both), (20, ended), (21, version), (22, line.format("7.1")))) == 1
    # No start or one, as when the version's line is reworded: not a pass.
    assert missing() != []
    assert missing((0, version), (10, both)) != []
    # A part's line and the shell's answer in one, its prompt cut off the line's
    # end: no prompt of the command's own is there to wait for, and `idle` gets
    # one of its own.
    cut = ["usbnet: TEST BUILD: crasthhere is no such name-vnet-3\n.t> est was asked for\n"
           "usbnet: TEST BUILD: faulting now\n"]
    assert "\n> " not in cut[0] and said_in("there is no such name", cut[0])

    def at_once(ready, what):
        deadline = time.monotonic() + 5
        while not ready():
            assert time.monotonic() < deadline, what

    entered = []
    idle(lambda: cut[0], at_once, lambda line: (entered.append(line), cut.__setitem__(0, cut[0] + "\n> ")), 0.01)
    assert entered == ["\r"] and cut[0].endswith("\n> ")
    # One whose prompt did come is left alone.
    prompt_after(lambda: "> lookup\nthere is no such name\n> ", at_once, entered.append, 0, "lookup")
    assert entered == ["\r"]
    # The command's prompt, from the ends of the logs of two boots that took
    # the one written again at the first key for it. Each is what was printed
    # since the command was entered, then, at the end, with no answer yet.
    empty = "\x1b[1;32m> \x1b[0m\x1b[0m\n"
    log_line = "root: usb: 1 devices; xhci idle: woke 36 times, 121721 us awake in 1018 ms; 0 DMA faults, 0 lines left out\n"
    for said, line in (("\x1b[1;32m> \x1b[0mping 10.0.2.2\n", "ping 10.0.2.2"),
                       ("\x1b[1;32m> \x1b[0mstick\n", "stick")):
        for before in ("", empty + log_line, log_line + empty + log_line):
            for prompt in ("\n> ", "> "):
                # No answer yet.
                assert prompt_behind(before + said, line, prompt) is None, (before, said, prompt)
                answered = before + said + "4 of 4 answered\n> "
                assert prompt_behind(answered, line, prompt) is False, (answered, prompt)
                # A prompt after the end, cut and written again, counts.
                assert prompt_behind(answered + "\x1b[0m\n" + log_line, line, prompt) is True
                assert prompt_behind(answered + "\x1b[0m\n" + log_line + "> ", line, prompt) is True
    # A line cut while it was typed, and once more when it was whole and its
    # Enter not yet taken.
    typed = "> ping 1\x18\x1b[0m\n" + log_line + "> ping 10.0.2.2\x1b[0m\n" + log_line + "> ping 10.0.2.2"
    for prompt in ("\n> ", "> "):
        for n in range(len(typed) + 1):
            # A bare prompt at the end may be one still being written: it is
            # waited under. Nothing else here is one.
            said = prompt_behind(typed[:n], "ping 10.0.2.2", prompt)
            assert said is None or said is False and unmarked(typed[:n]).endswith("> "), (typed[:n], prompt)
        assert prompt_behind(typed + "\nno answer yet", "ping 10.0.2.2", prompt) is None
        assert prompt_behind(typed + "\n4 of 4 answered\n> ", "ping 10.0.2.2", prompt) is False
    # A script's prompt passes over the line written again.
    text = "> \x1b[0m\n" + log_line + "> write note still\x1b[0m\n" + log_line + "> write note still here\n"
    assert next_prompt(text, "write note still here") == 2  # The one before it was typed.
    assert next_prompt(text, "write note still here", 2) == -1
    assert next_prompt(text + "> ", "write note still here", 2) == len(text) + 2
    # The version looked for is read from `abi`, whose newest change it is.
    with open(os.path.join(ROOT, "abi", "CHANGELOG.md")) as f:
        newest_change = re.search(r"^## (\d+\.\d+)\b", f.read(), re.MULTILINE).group(1)
    assert newest_change == abi_version(), f"abi is {abi_version()}, its CHANGELOG's newest is {newest_change}"
    # A round with no line of its own takes none of an earlier one.
    assert newest(["13", "13"], 1) == ("13", 2) and newest(["13", "13"], 2) == (None, 2)
    # An end of a part that was to end, twice, is one too many, but for
    # `usbnet`'s.
    none, once, twice = ({"files": n, "vnet": n} for n in (0, 1, 2))
    assert ended_wrongly(none, once, ("files", "vnet"), False) == []
    assert ended_wrongly(none, twice, ("files", "vnet"), False) == ["files", "vnet"]
    assert ended_wrongly(none, twice, ("files", "vnet"), True) == ["files"]
    assert ended_wrongly(none, once, ("files",), True) == ["vnet"]
    # Lines cut by what the shell printed, as they came from real boots.
    gone, asleep, demo = r"root: usb: port 6 device \d+: gone$", r"xhci idle: .*$", r"\[kernel\] demo exited, .*$"
    assert len(lines_found(gone, "r> oot: usb: port 6 device 1: gone\nroot: usb: port 6 device 7: gone\n")) == 2
    assert len(lines_found(asleep, "root: usb: 2 devices; xhci idnacre shell; type help\nle: wo> ke 30 times\n")) == 1
    assert len(lines_found(demo, "demo: you typed: x[k\nernel] demo exited, preempted 0 times\n")) == 1
    fault = r"usbnet: TEST BUILD: faulting now"
    assert len(lines_found(fault, "there is no such nameus\nbne> t: TEST BUILD: faulting now\n" + fault + "\n")) == 2
    assert len(lines_found(fault, "there is no such name\nu> sbnet: TEST BUILD: faulting now\n")) == 1
    # Lines that say something else, whole and beside each other.
    assert lines_found(gone, "root: usb: port 6.1 device 5: gone\nroot: usb: port 6\nroot: usb: port 7 device 1: gone\n") == []
    assert lines_found(r"^vnet: ", "block: serving\nvnet: ready\n") == ["vnet: "]
    types = r"root: usb: port 6: the keyboard types$"
    assert lines_found(types, "root: usb: port 6: the keyboard types nothing\nroot: usb: port 6: the keyboard left\n") == []


def usb_restart_machine(what, note, shared=False, hubs=False):
    """`usb_disk_machine` with `what` done to it: `cycle`, `empty`, `card` and
    `error` with the ordinary kernel, `kill`, `hang`, `halt`, `off`, `slot` and
    `fault` with the restart test's."""
    name = f"x86-usb-shared-{what}" if shared else f"x86-usb-hub-{what}" if hubs else f"x86-usb-{what}"
    machine = usb_disk_machine(name, "qemu-xhci", note, pull=what == "cycle", shared=shared)
    machine.update(runner=run_usb_restart, what=what, hubs=hubs)
    return machine


def run_usb_restart(machine, name, log, timeout):
    problems = []
    what = machine["what"]
    tested = what in ("kill", "hang", "halt", "off", "slot", "fault")
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    image = os.path.join(OUT, f"usb-disk-{name}.img")
    named, unnamed = (os.path.join(OUT, f"usb-{n}-{name}.pcap") for n in ("named", "unnamed"))
    for capture in (named, unnamed):
        with contextlib.suppress(FileNotFoundError):
            os.remove(capture)
    command = list(machine["command"])
    if tested:
        stick = os.path.join(OUT, f"usb-stick-{name}.img")
        options = f"kill-seed={machine.get('seed', 1)} service-kills=4 usb-test={what}\n"
        kernel = os.path.join(USB_RESTART_TARGET, os.path.relpath(X86_KERNEL, os.path.join(ROOT, "target")))
        make_stick(kernel, stick, options.encode())
        command = [a.replace(usb_file(STICK), stick) for a in command]
    content = b"".join(usb_sector(n) for n in range(USB_SECTORS))
    with open(image, "wb") as f:
        f.write(content)
    command += ["-blockdev", f"driver=file,node-name=disk,filename={image}"]
    if what == "error":
        # A copy of the disk, one sector of which cannot be read.
        shutil.copyfile(image, image + ".bad")
        command += ["-blockdev", f"driver=blkdebug,node-name=bad,image.driver=file,image.filename={image}.bad,"
                                 "inject-error.0.event=none,inject-error.0.iotype=read,inject-error.0.sector=1234,"
                                 "inject-error.0.errno=5"]
    if what == "cycle":
        command += ["-blockdev", f"driver=null-co,node-name=large,size={1 << 30},read-zeroes=on"]
    command += ["-device", f"usb-storage,id=o1,drive=other,bus=usb.0,port=1,pcap={unnamed}"]
    if what == "card":
        # A card reader with no card: a removable drive with no medium.
        command += ["-drive", "if=none,id=card", "-device", f"usb-bot,id=s1,bus=usb.0,port=2,pcap={named}",
                    "-device", "scsi-hd,bus=s1.0,drive=card,removable=on"]
    elif what == "empty":
        # A CD drive with no disc.
        command += ["-device", "usb-bot,id=s1,bus=usb.0,port=2", "-device", "scsi-cd,bus=s1.0"]
    else:
        drive = "large" if what == "cycle" else "disk"
        command += ["-device", f"usb-storage,id=s1,drive={drive},bus=usb.0,port=2,pcap={named}"]
    if machine.get("hubs"):
        # A hub with a stick behind it and a hub below with another: listed
        # again by each new `xhci`, and never driven.
        command += ["-blockdev", "driver=null-co,node-name=b1,size=1048576,read-zeroes=on",
                    "-blockdev", "driver=null-co,node-name=b2,size=1048576,read-zeroes=on",
                    "-device", "usb-hub,id=h1,bus=usb.0,port=3",
                    "-device", f"usb-storage,id=bs1,drive=b1,bus=usb.0,port=3.1,pcap={unnamed}1",
                    "-device", "usb-hub,id=h2,bus=usb.0,port=3.2",
                    "-device", f"usb-storage,id=bs2,drive=b2,bus=usb.0,port=3.2.4,pcap={unnamed}2"]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            lives = UsbLives()

            def until(pattern, count=1):
                while True:
                    text = log_text(log)
                    lives.see(text, time.monotonic())
                    found = lines_found(pattern, text[:text.rfind("\n") + 1])
                    if len(found) >= count:
                        return found
                    wrong = r"^(root|xhci|usbdisk): (usb: test: )?WRONG"
                    # The line with a bad sector wants the check to fail.
                    if what != "error":
                        wrong += r"|^root: usbdisk: CHECK FAILED"
                    stop = PANIC.search(text) or re.search(f"({wrong}).*$", text, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            monitor = Monitor(path, process)

            def plug(n, drive):
                monitor.command(f"device_add usb-storage,id=s{n},drive={drive},bus=usb.0,port=2,pcap={named}{n}")

            if what == "cycle":
                until(r"^root: usbdisk: at block \d+$")
                monitor.command("device_del s1")
                until(r"^root: usbdisk: ended with the stick gone$")
                until(USB_GONE)
                served = 0
                for n in range(2, 22):
                    before = len(until(USB_LISTED_STICK))
                    plug(n, "large")
                    until(USB_LISTED_STICK, before + 1)
                    # One is pulled as its driver starts.
                    if n != 6:
                        served += 1
                        until(USB_SERVED, served)
                        # A device that was there for two seconds is no failure.
                        time.sleep(2.2)
                    monitor.command(f"device_del s{n}")
                    until(USB_GONE, n)
                    time.sleep(0.3)
                plug(22, "large")
                until(USB_SERVED, served + 1)
                until(r"^root: usbdisk: a stick served again was read at 4 places$", served + 1)
                until(r"xhci idle: .*$")
            elif what == "card":
                waits = r"^root: usb: port 2: an empty drive; its driver waits for a medium$"
                served = r"^root: usbdisk: a stick served again was read at 4 places$"
                until(waits)
                starts = log_text(log).count("usbdisk: no medium")
                # Longer than several drivers would have taken to fail.
                time.sleep(12)
                text = log_text(log)
                # One driver for the test of the first stick, and the one that
                # waits.
                if starts > 2 or text.count("usbdisk: no medium") != starts or "turned off" in text \
                        or "cannot be served" in text:
                    problems.append(f"an empty drive was not left alone: {starts} drivers, then "
                                    f"{text.count('usbdisk: no medium')}")
                monitor.command(f"change card {image} raw")
                until(served)
                # The reader taken out with its card, put back empty, and
                # taken out again while its driver waits.
                monitor.command("device_del s1")
                until(USB_GONE)
                # The reader took its drive with it.
                monitor.command("drive_add 0 if=none,id=none")
                monitor.command("device_add usb-storage,id=s2,drive=none,removable=on,bus=usb.0,port=2")
                until(waits, 2)
                monitor.command("device_del s2")
                until(r"^root: usb: port 2: the empty drive was taken out$")
                plug(3, "disk")
                until(served, 2)
                if "turned off" in log_text(log):
                    problems.append("the port went off")
            elif what == "slot":
                lost = r"^root: usb: port 2: xhci could not disable its device's slot$"
                for n in range(1, 4):
                    until(USB_SERVED, n)
                    monitor.command(f"device_del s{n}")
                    until(lost, n)
                    if n < 3:
                        plug(n + 1, "disk")
                until(r"^root: usb: port 2: turned off: its device's slot could not be disabled too often.*$")
                # The next `xhci` is told of it; the port is taken up after it
                # was empty.
                until(r"^xhci: port 2: turned off by the system.*$")
                time.sleep(4)
                plug(4, "disk")
                until(r"^xhci: port 2: connected again; the port is on$")
                until(USB_SERVED, 4)
            elif what == "empty":
                until(r"^root: usb: port 2: this stick cannot be served .*$")
                monitor.command("device_del s1")
                until(USB_GONE)
                time.sleep(0.5)
                plug(2, "disk")
                until(r"^root: usbdisk: a stick served again was read at 4 places$")
            elif what == "error":
                until(r"^root: usbdisk: done$")
                monitor.command("device_del s1")
                until(r"^root: usbdisk: ended with the stick gone$")
                until(USB_GONE)
                plug(2, "bad")
                until(r"^root: usbdisk: CHECK FAILED: a read of a stick served again$")
                monitor.command("device_del s2")
                until(USB_GONE, 2)
                # USB goes on: the next stick is served and read.
                plug(3, "disk")
                until(r"^root: usbdisk: a stick served again was read at 4 places$")
            elif what == "off":
                until(r"^root: usb: port 2: turned off: .*$")
                # A new `xhci` is told of it, with the stick still in.
                until(r"^root: usb: test: a new xhci has the port off$")
                monitor.command("device_del s1")
                # An off port is taken up again after it was empty three seconds.
                time.sleep(4)
                plug(2, "disk")
                until(r"^xhci: port 2: connected again; the port is on$")
                until(r"^root: usb: test: done, \d+ reads answered$")
            else:
                until(r"^root: usb: test: done, \d+ reads answered$")
            if machine.get("hubs"):
                # The test is done when the stick in front is read; the last
                # `xhci` may still be walking the hubs.
                walked = time.monotonic() + 30
                while True:
                    lives.see(log_text(log), time.monotonic())
                    if lives.lives and all(path in lives.lives[-1]["listed"] for path in USB_KILL_STICKS):
                        break
                    if process.poll() is not None or time.monotonic() > min(walked, deadline):
                        break
                    time.sleep(0.05)
                problems += lives.missing()
            if machine["shared"]:
                # The siblings of a controller whose driver was ended and
                # started again are still off.
                problems += check_switches(monitor, [(0, 3, 1)], [(0, 3, 0)])
            text = log_text(log)
            faults = [int(n) for n in re.findall(r"(\d+) DMA faults", text)]
            if what == "fault":
                if not any(faults):
                    problems.append("no DMA fault was made")
            elif any(faults):
                problems.append(f"DMA faults: {faults}")
            expected = {
                "kill": ["ends Xhci", "ends Disk",
                         "root: usbdisk: a second session ran beside the driver, and was ended in the middle"],
                "hang": ["root: usb: xhci stopped answering; starting it again", "usbdisk: hanging, as the test asks",
                         "root: usb: port 2: the stick's driver stopped answering"],
                "halt": ["root: usb: xhci ended; starting it again",
                         "xhci: port 8: turned off by the system",
                         "xhci: the controller did not halt within 100 ms; it is not to be used again",
                         "root: usb: the controller did not stop; USB is off until the next boot"],
                "off": ["root: usb: test: usbdisk is ended, time 6"],
                "slot": ["xhci: a slot could not be disabled; ending, to have the controller reset"],
                "fault": ["root: usb: test: xhci is told to fault, time 3",
                          "root: usb: port 2: turned off: DMA faults of the controller's driver"],
            }.get(what, [])
            missing = [line for line in expected if line not in text]
            problems += [f"no line '{line}'" for line in missing]
            times = [int(ms) for ms in re.findall(r"working again (\d+) ms after", text)]
            listed = [int(ms) for ms in re.findall(USB_SERVED, text, re.MULTILINE)]
            figures = []
            if times:
                figures.append(f"working again after {min(times)}..{max(times)} ms")
            if listed:
                figures.append(f"served {min(listed)}..{max(listed)} ms after listed")
            if figures:
                machine["bench_note"] = "EMULATION (QEMU, TCG): " + ", ".join(figures)
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    try:
        behind = [f"{unnamed}1", f"{unnamed}2"] if machine.get("hubs") else []
        if any(usb_commands(capture) for capture in [unnamed, *behind]):
            problems.append("the stick on the unnamed port was driven")
        for capture in glob.glob(named + "*"):
            if set(usb_commands(capture)) - USB_COMMANDS:
                problems.append(f"commands to the stick: {sorted(set(usb_commands(capture)))}")
    except OSError as error:
        problems.append(f"no capture: {error}")
    return log_text(log), problems


# docs/design-usb.md 10.5: the `usb-report` kernel, which looks at an ordinary
# stick. It is built from the same sources and must hold no write.
USB_LOOK_TARGET = os.path.join(ROOT, "target", "usb-report")
USB_LOOK_KERNEL = os.path.join(USB_LOOK_TARGET, "x86_64-unknown-uefi", "debug", "kernel.efi")
# Bytes of the stick of the lines that are read, and the sector that is bad:
# past the 1 MiB that is read twice.
USB_LOOK_BYTES, USB_BAD_SECTOR = 64 * 1024 * 1024, 5000


def laptop_stick():
    """`scripts/laptop-stick.py`, for what it takes a report to say and an
    image to hold."""
    spec = importlib.util.spec_from_file_location("laptop", os.path.join(ROOT, "scripts", "laptop-stick.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def laptop_stick_test():
    """`scripts/test-laptop-stick.py`, for the firmware's variables and the
    files of a boot stick."""
    spec = importlib.util.spec_from_file_location("laptop_test", os.path.join(ROOT, "scripts", "test-laptop-stick.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# The report kernel whose whole report is taken not to fit the firmware's
# variables.
USB_SHORT_TARGET = os.path.join(ROOT, "target", "usb-report-short")
USB_SHORT_KERNEL = os.path.join(USB_SHORT_TARGET, "x86_64-unknown-uefi", "debug", "kernel.efi")
# The report kernels that stop, as if frozen, at the first line that holds the
# mark: in a claim, while the first controller's driver starts, and while a stick
# is read.
USB_STOPS = {"claim": "pci 0000:00:03.0: switching off", "driver": "usbr: capability: xHCI",
             "reset": "usbr: the controller is halted and reset", "start": "usbr: interrupt: ",
             # A panic of the kernel's in place of a freeze.
             "panic": "panic:usbr: port 2: a disk of",
             # On another core, which stores it as core 0 does; and in a fault's
             # handler, where the trace takes none.
             "panic-ap": "panic-ap:usbr: port 2: a disk of", "panic-fault": "panic-fault:usbr: port 2: a disk of", "stick": "usbr: port 2: a disk of"}
USB_STOP_TARGETS = {what: os.path.join(ROOT, "target", f"usb-report-stop-{what}") for what in USB_STOPS}
USB_STOP_KERNELS = {what: os.path.join(target, "x86_64-unknown-uefi", "debug", "kernel.efi")
                    for what, target in USB_STOP_TARGETS.items()}
USB_STOPPED = "NACRE TEST: the machine is stopped here"
# The lines whose report is written to the boot stick, at a second boot.
USB_LOOK_WRITTEN = ("file", "short", "off")
# The lines whose sticks are behind hubs.
USB_BEHIND = ("hub", "hubs", "hubpull")


def usb_look_machine(what, note, model="qemu-xhci"):
    """A boot of the `usb-report` kernel with an ordinary image, a file, on the
    second connector of the controller of `model` at 00:03.0; the boot stick is
    on the other controller."""
    machine = usb_disk_machine(f"x86-usb-report-{what}", model, note)
    machine["command"] = [a.replace("snapshot=on,file=" + usb_file(STICK), "file=" + usb_file(STICK))
                          if what in USB_LOOK_WRITTEN else a for a in machine["command"]]
    if what in ("refused", "shared"):
        # The controller at 00:03.0 is one function of two, as the one of a
        # laptop's chipset is. The other is a network card, which is held off,
        # or a device of no known kind: then the kernel refuses both.
        machine["command"] = [a.replace(f"{model},id=usb,addr=3", f"{model},id=usb,addr=3.0,multifunction=on")
                              for a in machine["command"]] + ["-device", "e1000,addr=3.1" if what == "shared" else "edu,addr=3.1"]
    machine.update(runner=run_usb_look, what=what)
    return machine


def usb_look_image(what, path):
    """The stick of a line, written to `path`."""
    if what in ("gpt", "shared", "nec", "bad", "file", "hub", "hubs", "refused", "short", "odd", "off"):
        disk = gpt_disk(fat32_volume(b"nacre" * 100, SECTORS - FIRST_LBA - GPT_ENTRY_SECTORS - 2))
    elif what == "floppy":
        disk = usb_volume({"SECRET.TXT": b"a name that no report has\n"})
    else:
        disk = b""
    with open(path, "wb") as f:
        f.write(disk)
        f.truncate(max(len(disk), USB_LOOK_BYTES))


def run_usb_look(machine, name, log, timeout):
    """Boots, waits for the report, and looks at what was sent to the stick."""
    problems = []
    what = machine["what"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    image = os.path.join(OUT, f"usb-disk-{name}.img")
    capture = os.path.join(OUT, f"usb-named-{name}.pcap")
    boot = os.path.join(OUT, f"usb-stick-{name}.img")
    for old in (capture, image, image + ".bad"):
        with contextlib.suppress(FileNotFoundError):
            os.remove(old)
    built = USB_SHORT_KERNEL if what == "short" else USB_LOOK_KERNEL
    make_stick(built, boot, options=b"usb=off\n" if what == "off" else None)
    with open(built, "rb") as f:
        kernel = f.read()
    problems += [f"the report kernel holds {mark!r}" for mark in (*USB_WRITE_MARKS, USB_STOR_WRITE_MARK)
                 if mark in kernel]
    command = [a.replace(usb_file(STICK), boot) for a in machine["command"]]
    if what in USB_LOOK_WRITTEN:
        # The report is written at the second boot: the machine may restart,
        # and keeps the firmware's variables.
        command.remove("-no-reboot")
        variables = os.path.join(OUT, f"usb-vars-{name}.fd")
        with open(variables, "wb") as f:
            f.write(laptop_stick_test().empty_variables())
        at = next(i for i, a in enumerate(command) if a.startswith("if=pflash"))
        command[at + 1:at + 1] = ["-drive", f"if=pflash,format=raw,file={variables}"]
    usb_look_image(what, image)
    if what in ("pull", "hubpull"):
        # Slow enough to be pulled while it is read.
        command += ["-blockdev", "driver=null-co,node-name=disk,size=1073741824,read-zeroes=on,latency-ns=20000000"]
    elif what == "bad":
        command += ["-blockdev", f"driver=blkdebug,node-name=disk,image.driver=file,image.filename={image},"
                                 "inject-error.0.event=none,inject-error.0.iotype=read,"
                                 f"inject-error.0.sector={USB_BAD_SECTOR},inject-error.0.errno=5"]
    else:
        command += ["-blockdev", f"driver=file,node-name=disk,filename={image}"]
    device = f"usb-storage,id=s1,drive=disk,bus=usb.0,pcap={capture}"
    if what == "empty":
        device += ",logical_block_size=4096,physical_block_size=4096"
    if what == "odd":
        device += ",logical_block_size=2048,physical_block_size=2048"
    if what == "floppy":
        # A second stick, on the first connector.
        command += ["-blockdev", "driver=null-co,node-name=second,size=1048576,read-zeroes=on",
                    "-device", "usb-storage,id=s2,drive=second,bus=usb.0,port=1"]
    if what in USB_BEHIND:
        # QEMU's `usb-hub` is full speed with 8 ports, so it and what is behind
        # it come up on the USB 2 side of the second connector, port 6.
        command += ["-device", "usb-hub,id=h1,bus=usb.0,port=2"]
        if what == "hubs":
            command += ["-device", "usb-kbd,id=k1,bus=usb.0,port=2.1", "-device", "usb-hub,id=h2,bus=usb.0,port=2.3",
                        "-device", device + ",port=2.3.2"]
        else:
            command += ["-device", device + ",port=2.1"]
    elif what != "none":
        command += ["-device", device + ",port=2"]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern):
                while True:
                    text = log_text(log)
                    if re.search(pattern, text[:text.rfind("\n") + 1], re.MULTILINE):
                        return
                    stop = PANIC.search(text) or re.search(r"^(root|xhci|usbdisk): WRONG.*$", text, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            monitor = Monitor(path, process)
            if what == "pull":
                until(r"^usbr: port 2: a disk of ")
                time.sleep(1)
                monitor.command("device_del s1")
            elif what == "hubpull":
                until(r"^usbr: port 6\.1: a disk of ")
                time.sleep(1)
                monitor.command("device_del h1")
            until(r"^==== usb report ends ====$")
            if what in USB_LOOK_WRITTEN:
                until(r"written: USBREPORT-")
            text = log_text(log)
            report = text[text.find("==== usb report begins ===="):text.find("==== usb report ends ====")]
            # Both controllers are looked at, the boot stick's too.
            wanted = ["nacre USB report", "xHCI 1.00", "no Legacy Support", "report: end", "\ndone",
                      "controller 00:04.0: claimed", "0 DMA faults counted"]
            if what != "nec":
                wanted.append("id 1b36:000d")
            blocks = f"a disk of {USB_LOOK_BYTES // 512} blocks of 512 bytes (64 MiB)"
            wanted += {
                "gpt": [blocks, "port 2: partition table: GPT, 1 partitions",
                        "port 2: FAT32 volume: a GPT partition", "port 2: read ", "KiB of the first 65536 KiB",
                        "0 errors", "read twice are the same", "firmware variable storage: ", " bytes free"],
                "shared": [blocks, "USB controller 00:03.0 id 1b36:000d: handed out, confined; what shares its device "
                                   "is switched off when it is claimed", "read twice are the same",
                           "00:03.1, which shares its device, is switched off for this boot"],
                "nec": [blocks, "id 1033:0194", "partition table: GPT, 1 partitions", "read twice are the same"],
                "floppy": ["a disk of", "FAT32 volume: the whole disk, without a partition table",
                           "read twice are the same", "port 1: a disk of 2048 blocks of 512 bytes"],
                "empty": [f"a disk of {USB_LOOK_BYTES // 4096} blocks of 4096 bytes (64 MiB)",
                          "partition table: none", "FAT32 volume: none found", "read twice are the same"],
                "none": ["no stick and no other device is connected to this controller"],
                "hub": ["port 6: a hub: what is plugged into it is listed", "port 6: a hub; 8 of its 8 ports are used",
                        "port 6.1: a disk of", "port 6.1: partition table: GPT, 1 partitions",
                        "read twice are the same"],
                "hubs": ["port 6: a hub", "port 6.3: a hub", "port 6.1: interface 0: not served",
                         "port 6.3.2: a disk of", "port 6.3.2: partition table: GPT, 1 partitions",
                         "read twice are the same"],
                "hubpull": ["port 6.1: a disk of 2097152 blocks", "the timed read stopped: the disk is gone",
                            "the second reading was not compared: the disk is gone"],
                "refused": ["USB controller 00:03.0 id 1b36:000d: REFUSED by the kernel: it shares its "
                            "device with something that may not be switched off, or its path to the memory is "
                            "not known to be safe (reason 13)",
                            "USB controller 00:04.0 id 1b36:000d: handed out, confined"],
                "odd": ["the stick did not start", "no stick with a disk that can be read on this controller"],
                "bad": [blocks, "reading failed: the stick reported an error in blocks", "1 errors",
                        "read twice are the same"],
                "pull": ["a disk of 2097152 blocks", "the timed read stopped: the disk is gone",
                         "the second reading was not compared: the disk is gone"],
                "file": [blocks, "read twice are the same"],
                "short": ["controller 00:03.0: claimed", "port 2: a disk of",
                          "port 2: FAT32 volume: a GPT partition",
                          "firmware variable storage: "],
                "off": ["usb=off: no controller is taken"],
            }[what]
            if what == "short":
                wanted = [w for w in wanted if w not in ("xHCI 1.00", "no Legacy Support", "0 DMA faults counted",
                                                         "id 1b36:000d")]
            if what == "off":
                wanted = [w for w in wanted if w in ("nacre USB report", "report: end", "\ndone",
                                                     "usb=off: no controller is taken")]
                if re.search(r"claimed|a disk of", report):
                    problems.append("a controller was taken with usb=off")
            problems += [f"no '{w}' in the report" for w in wanted if w not in report]
            # The switch lines have a part of their own, ahead of the other
            # `pci` lines, whose room they would otherwise be last for.
            if what in ("gpt", "short", "shared"):
                others = report.find("== the kernel's lines about PCI")
                if not 0 <= report.rfind("pci usb-switches") < others:
                    problems.append("the switch lines do not stand first, by themselves")
            if re.search(r"SECRET|serial number [0-9]", report):
                problems.append("the report names a file or a serial number")
            if what == "short" and "usb report: SHORTENED to" not in text:
                problems.append("the report was not shortened")
            if "NOT SAVED" in text:
                problems.append("the report was not saved")
            # The read goes on past the bad sector, at 2.5 MiB of the stick.
            read = re.search(r"^port [\d.]+: read (\d+) KiB of", report, re.MULTILINE)
            if what == "bad" and (not read or int(read.group(1)) < 4096):
                problems.append("the timed read did not go on past the bad sector")
            if what in ("pull", "hubpull") and "reading failed" in report:
                problems.append("a stick taken out was reported as one with errors")
            speed = re.search(r"^usbr: port [\d.]+: read (.*)$", text, re.MULTILINE)
            if speed:
                machine["bench_note"] = "EMULATION (QEMU, TCG): read " + speed.group(1)
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    if what in USB_LOOK_WRITTEN:
        files = {n: c for n, c in laptop_stick_test().files_in_root(boot).items() if n.startswith("USBREPORT-")}
        if len(files) != 1 or b"report: end" not in next(iter(files.values()), b""):
            problems.append(f"no one report on the boot stick: {list(files)}")
        elif what == "short":
            content = next(iter(files.values()))
            if len(content) > 2048 or b"SHORTENED" not in content or b"\ndone" not in content:
                problems.append(f"the report on the stick is not the short one: {len(content)} bytes")
            for w in (b"port 2: FAT32 volume: a GPT partition", b"firmware variable storage: ",
                      b"pci usb-switches 0000:00:03.0: no legacy support capability",
                      b"pci usb-switches 0000:00:04.0: reading, for the claim of"):
                if w not in content:
                    problems.append(f"the short report lacks {w}")
            if not re.search(rb"\n\d+ lines left out\r\nreport: end", content):
                problems.append("the short report does not say how many lines it left out")
    if what not in ("none", "refused", "off"):
        try:
            sent = set(usb_commands(capture))
            if sent - USB_COMMANDS:
                problems.append(f"commands to the stick: {sorted(sent)}")
            if what != "odd" and 0x28 not in sent:
                problems.append("nothing was read")
        except OSError as error:
            problems.append(f"no capture: {error}")
    return log_text(log), problems


# docs/design-usb.md 10.7: the look of `usb-report`, saved through `usbfat` to
# the one stick that has NACRE.RPT in its root (the kernel `usb-save`).
USBSAVE_TARGET = os.path.join(ROOT, "target", "usbsave")
USBSAVE_KERNEL = os.path.join(USBSAVE_TARGET, "x86_64-unknown-uefi", "debug", "kernel.efi")
# The marks of the tests' writers and senders, and of a test's stop: in no
# kernel that goes on a stick of the owner's.
USB_TEST_MARKS = (b"report-kill=", b"report-deadline=", b"NACRE usbwrite:", b"NACRE TEST: the machine is stopped here")
USBSAVE_LAST = r"^usbr: (SAVED|NOT SAVED|NOT CONFIRMED SAVED)\b.*$"


def build_usbsave():
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET, "--features", "usb-save",
                    "--target-dir", USBSAVE_TARGET], cwd=ROOT, check=True)


# docs/design-usb.md 10.8: the same, with the read-only NVMe report before the
# look, which is what is saved (the kernel `nvme-save`).
NVMESAVE_TARGET = os.path.join(ROOT, "target", "nvmesave")
NVMESAVE_KERNEL = os.path.join(NVMESAVE_TARGET, "x86_64-unknown-uefi", "debug", "kernel.efi")
NVMESAVE_LAST = r"^nvmesave: (SAVED|NOT SAVED|NOT CONFIRMED SAVED)\b.*$"


def build_nvmesave():
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET, "--features", "nvme-save",
                    "--target-dir", NVMESAVE_TARGET], cwd=ROOT, check=True,
                   env=dict(os.environ, NACRE_NVME_SAVE_REV="matrix"))


# docs/realtime-measurement.md: the same look and save, with the real-time
# measurement before them, which is what is saved (the kernel `rt-report`). A
# release kernel, as the stick's is.
RTREPORT_TARGET = os.path.join(ROOT, "target", "rtreport")

# The kernel that embeds `msitest` alone (ABI 5.2, `MESSAGE` by MSI or MSI-X).
MESSAGE_TARGET = os.path.join(ROOT, "target", "message")
MESSAGE_STICK = os.path.join(OUT, "x86-message-stick.img")


def build_message():
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET, "--features", "message-test",
                    "--target-dir", MESSAGE_TARGET], cwd=ROOT, check=True)
    os.makedirs(OUT, exist_ok=True)
    make_stick(os.path.join(MESSAGE_TARGET, os.path.relpath(X86_KERNEL, os.path.join(ROOT, "target"))), MESSAGE_STICK)


def message_machine():
    """An Intel 82574 (`e1000e`: both MSI and MSI-X) behind a root port with
    interrupt remapping. `msitest` takes one interrupt by the default `MESSAGE`
    (MSI-X; the card says by bit 24 of its cause that it came that way) and one
    by `MESSAGE` for MSI (no such bit)."""
    machine = x86("x86-message-msi", 1, cpu="max", note="MESSAGE by MSI-X (the default) and by MSI, from a card that has both",
                  devices=("intel-iommu,intremap=on", "pcie-root-port,id=rp,chassis=1,addr=0x1d.0,hotplug=off",
                           f"e1000e,bus=rp,romfile=,mac={NET_MAC}"))
    command = [MESSAGE_STICK if a == STICK else a.replace(STICK, MESSAGE_STICK) for a in machine["command"]]
    return dict(machine, command=command, runner=run_message, variants=False, message_test=True)


def run_message(machine, name, log, timeout):
    text = boot_once(machine["command"], log, timeout)
    problems = expect_lines(text, (
        "msitest: msix (default): interrupt taken (cause 0x81",
        "msitest: msi: interrupt taken (cause 0x80",
        "msitest: both taken",
        "root: msitest ended",
    ))
    return text, problems

RTREPORT_KERNEL = os.path.join(RTREPORT_TARGET, "x86_64-unknown-uefi", "release", "kernel.efi")
RTREPORT_LAST = r"^rtsave: (SAVED|NOT SAVED|NOT CONFIRMED SAVED)\b.*$"
# Drivers of drives, by what each says of its build: in no report kernel.
DRIVE_DRIVER_MARKS = (b"nacre-nvme: this image", b"nacre-gate:", b"nvr: driver build:", b"nvmesave: ")


def build_rtreport():
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--target", X86_TARGET, "--features",
                    "rt-report", "--target-dir", RTREPORT_TARGET], cwd=ROOT, check=True,
                   env=dict(os.environ, NACRE_RT_REPORT_REV="matrix"))


def rt_report_machine(note):
    """A boot of the `rt-report` kernel: the sticks as `usb_save_machine`'s
    `marked`."""
    machine = usb_save_machine("marked", note)
    machine.update(name="x86-rt-report", usbsave=False, rtreport=True, timeout=600)
    return machine


def rt_report_problems(text, cores):
    """What is wrong with the saved report of a machine of `cores` cores. That
    it is whole and its figures hang together: how large they are says nothing
    here, where the cores are emulated."""
    problems = []
    lines = text.splitlines()
    if not lines or lines[-1] != "report: end" or "INCOMPLETE" in text:
        problems.append("the report does not end whole")
    spread = re.compile(r"^(timer|wake|hold) (idle|load) (all|core \d+): n=(\d+) min=([\d.]+) med=([\d.]+) "
                        r"p99=([\d.]+) p99\.9=([\d.]+) max=([\d.]+)$")
    seen = {}
    for line in lines:
        if found := spread.match(line):
            kind, state, which, count, *figures = found.groups()
            seen[kind, state, which] = int(count)
            figures = [float(f) for f in figures]
            if figures != sorted(figures):
                problems.append(f"figures out of order: {line}")
    for state in ("idle", "load"):
        for kind in ("timer", "wake"):
            for which in ["all"] + [f"core {n}" for n in range(cores)]:
                least = 100 * (cores if which == "all" else 1)
                if seen.get((kind, state, which), 0) < least:
                    problems.append(f"under {least} samples of {kind} {state} {which}")
        if seen.get(("hold", state, "all"), 0) == 0:
            problems.append(f"no holds recorded, {state}")
        if not any(line.startswith(f"hold {state} path ") for line in lines):
            problems.append(f"no paths named, {state}")
    # The load did the long operations, and they were seen.
    load = re.search(r"^load: (\d+) rounds, (\d+) calls failed$", text, re.MULTILINE)
    if not load or int(load.group(1)) == 0 or int(load.group(2)) != 0:
        problems.append(f"the load: {load.group(0) if load else 'no line'}")
    if f"cores measured: {cores} of {cores}" not in lines:
        problems.append("the cores measured are not the machine's")
    if re.search(r"serial number|SECRET|KEEP\.TXT|PHOTO|OLDREP", text):
        problems.append("the report names a file or a serial number")
    return problems


def nvme_save_machine(case, what, note):
    """A boot of the `nvme-save` kernel: the sticks as `usb_save_machine`'s of
    `what`, and behind a root port, as on a PC, an NVMe drive laid out as the
    laptop's, at its size, with a pool."""
    machine = usb_save_machine("marked" if what == "no-iommu" else what, note)
    command = list(machine["command"])
    if what == "no-iommu":
        at = command.index("intel-iommu,intremap=on")
        del command[at - 1:at + 1]
    command += ["-device", "pcie-root-port,id=nvme-port,addr=5,chassis=5,hotplug=off",
                "-device", f"nvme,serial={NVME_SERIAL},drive=nvme,bus=nvme-port"]
    machine.update(name=f"x86-usb-save-nvme-{case}", command=command, what=what, usbsave=False, nvmesave=True,
                   timeout=600)
    return machine


def sparse_digest(path):
    """What a sparse drive image holds, and where it holds anything."""
    blocks = os.path.getsize(path) // 512
    digest = hashlib.sha256()
    for number, block in sorted(nonzero_blocks(path, ((0, blocks),)).items()):
        digest.update(struct.pack("<Q", number) + block)
    return digest.hexdigest(), list(data_extents(path, 0, blocks))


def nvme_save_report(text, drive):
    """The problems with the saved report `text` of the drive image `drive`: it
    is one a writing stick is made from, and each hash in it is the drive's."""
    stick = laptop_stick()
    problems = []
    try:
        window = stick.full_window(text)
        if (window["first"], window["count"]) != LAPTOP_WRITE_WINDOW:
            problems.append(f"the report names the window {window['first']}, {window['count']}")
        if missing := stick.unhashed(text):
            problems.append(f"no hash of {missing}")
        # And as the other of a before and after pair: the same file, but for
        # the run number.
        status, said = stick.compare(text, re.sub(r"run: [0-9a-f]{16}", "run: " + "0" * 16, text))
        if status:
            problems.append(f"laptop-stick.py --compare: {said}")
    except stick.Refused as why:
        problems.append(f"laptop-stick.py refuses the report: {why}")
    ranges = re.findall(r"^sha256 of (?:(.*?), )?LBA (\d+) to (\d+) \((\d+) blocks, \d+ bytes\): ([0-9a-f]{64})\r?$",
                        text, re.MULTILINE)
    if len(ranges) != 7:
        problems.append(f"{len(ranges)} hash lines, not 7")
    with open(drive, "rb") as f:
        for what, first, last, count, digest in ranges:
            f.seek(int(first) * 512)
            if hashlib.sha256(f.read(int(count) * 512)).hexdigest() != digest:
                problems.append(f"the hash of {what or 'the first blocks'} (LBA {first} to {last}) is not the drive's")
    for wanted in ("== the kernel's lines about PCI functions and the IOMMU ==", "handed out, confined",
                   "driver build: read-only (no Write command exists in this build)", "controller reset: done",
                   "status: complete", "pearl: formatted pool"):
        if wanted not in text:
            problems.append(f"no '{wanted}' in the report")
    return problems


def usb_boot_stick(kernel, marked, kind=0x0C):
    """A boot stick as one with the EFI folder copied onto it is: an MBR with
    one FAT32 partition of type `kind`, which holds the kernel and an older
    report, and NACRE.RPT if it is `marked`."""
    with open(kernel, "rb") as f:
        files = {"EFI": {"BOOT": {"BOOTX64.EFI": f.read()}}, "OLDREP.TXT": b"an older report\n" * 50}
    if marked:
        files["NACRE.RPT"] = b""
    volume = usb_volume(files)
    disk = bytearray(USB_FIRST * SECTOR)
    struct.pack_into("<B3sB3sII", disk, 446, 0x80, b"\0\0\0", kind, b"\0\0\0", USB_FIRST, len(volume) // SECTOR)
    disk[510:512] = b"\x55\xaa"
    return bytes(disk) + volume


def usb_save_machine(what, note):
    """A boot of the `usb-save` kernel: the sticks are on the controller at
    00:03.0, the boot stick on the other."""
    machine = usb_disk_machine(f"x86-usb-save-{what}", "qemu-xhci", note)
    if what in ("shared", "refused"):
        machine["command"] = [a.replace("qemu-xhci,id=usb,addr=3", "qemu-xhci,id=usb,addr=3.0,multifunction=on")
                              for a in machine["command"]] + (
            # Four functions: the kernel's line about them is longer than 240 bytes, as a laptop's was.
            [x for n in (1, 2, 3) for x in ("-device", f"e1000,addr=3.{n}")] if what == "shared" else ["-device", "edu,addr=3.1"])
    # The kernel's own limits are 110 s for the look and 200 s for the save, and
    # the firmware comes before them.
    machine.update(runner=run_usb_save, what=what, usbsave=True, timeout=330)
    return machine


def usb_save_stick(what):
    """The data stick of a line."""
    if what == "unmarked":
        return usb_join_stick("plain")
    if what == "boot-esp":
        # Marked on its EFI system partition alone.
        files = usb_files()
        del files["NACRE.RPT"]
        return usb_disk(usb_volume(files))
    if what == "again":
        # The stick of a second run: it holds a saved report and an older one.
        return usb_disk(usb_volume(dict(usb_files(), **{"USBSAVE.TXT": b"an earlier save\n" * 40,
                                                        "NVMEREP.TXT": b"an earlier report\n" * 40,
                                                        "USBREPORT-1a2b3c4.TXT": b"an older report\n" * 60})))
    return usb_disk(usb_volume(usb_files(), leave=15 if what == "full" else None))


def usb_save_new(before, after, label, name="USBSAVE.TXT"):
    """The problems with the stick `after`, which was `before` and got one
    report, and the report."""
    old, *_ = usb_read(usb_parts(before)[1])
    new, dirty, wrong = usb_read(usb_parts(after)[1])
    added = sorted(set(new) - set(old))
    problems = [f"{label}: files it had are changed or gone" for path in old if new.get(path) != old[path]][:1]
    if added != [name]:
        return problems + [f"{label}: new files: {added}"], b""
    # The root directory's old entries, long names too, are where they were.
    def root_entries(volume):
        reserved, fat_sectors = struct.unpack_from("<H", volume, 14)[0], struct.unpack_from("<I", volume, 36)[0]
        held = volume[(reserved + 2 * fat_sectors) * SECTOR:(reserved + 2 * fat_sectors + 1) * SECTOR]
        return held[:next(at for at in range(0, SECTOR, 32) if not held[at])]

    if not root_entries(usb_parts(after)[1]).startswith(root_entries(usb_parts(before)[1])):
        problems.append(f"{label}: entries of the root directory changed")
    problems += usb_kept(before, after, usb_chain(usb_parts(after)[1], added[0]), label)
    problems += [f"{label}: {w}" for w in wrong + (["the volume is left dirty"] if dirty else [])]
    return problems + fsck_volume(usb_parts(after)[1], label), new[added[0]][1]


def run_usb_save(machine, name, log, timeout):
    """One boot: the last line, nothing after it, and every disk and the
    firmware's variables as they should be."""
    problems = []
    what = machine["what"]
    nvme = machine.get("nvmesave", False)
    rt = machine.get("rtreport", False)
    # A report made before the look, shown in pages under its last line.
    collected = nvme or rt
    prefix = "nvmesave: " if nvme else "rtsave: " if rt else "usbr: "
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    built = NVMESAVE_KERNEL if nvme else RTREPORT_KERNEL if rt else USBSAVE_KERNEL
    with open(built, "rb") as f:
        kernel = f.read()
    problems += [f"the kernel lacks the mark {m}" for m in (*USB_WRITE_MARKS, USB_STOR_WRITE_MARK)
                 if m not in kernel]
    problems += [f"the kernel holds {m!r}" for m in USB_TEST_MARKS if m in kernel]
    if rt:
        try:
            laptop_stick().check_rt_report(built, sys.modules[__name__], kernel)
        except SystemExit as why:
            problems.append(f"the image check refuses the kernel: {why}")
    drive = os.path.join(OUT, f"nvmesave-{name}-drive.img")
    trace = os.path.join(OUT, f"nvmesave-{name}-trace.txt")
    if nvme:
        stick = laptop_stick()
        try:
            stick.check_nvme_save(built, sys.modules[__name__], kernel)
        except SystemExit as why:
            problems.append(f"the image check refuses the kernel: {why}")
        # The report hashes the recovery partition whole: 128 MiB of it, not the
        # laptop's 1.3 GiB, which brought a slow runner to the driver's limit.
        laptop_disk(drive, recovery=128 * 2048)
        make_old_pool(drive, {"old.txt": b"written before\n"})
        drive_was = sparse_digest(drive)

    paths = {k: os.path.join(OUT, f"usbsave-{name}-{k}.img") for k in ("boot", "data", "other")}
    if what in ("boot", "boot-esp"):
        with open(paths["boot"], "wb") as f:
            f.write(usb_boot_stick(built, True, 0xEF if what == "boot-esp" else 0x0C))
    else:
        make_stick(built, paths["boot"])
    with open(paths["data"], "wb") as f:
        f.write(usb_save_stick("unmarked" if what.startswith("boot") else what))
    with open(paths["other"], "wb") as f:
        # Another stick: the same files, another volume serial number.
        f.write(usb_disk(usb_volume(usb_files(), serial=0x1234ABCD)) if what == "exchanged"
                else usb_save_stick("marked"))
    command = [a.replace("snapshot=on,file=" + usb_file(STICK), "file=" + paths["boot"]) for a in machine["command"]]
    variables = os.path.join(OUT, f"usbsave-{name}-vars.fd")
    with open(variables, "wb") as f:
        f.write(laptop_stick_test().empty_variables())
    at = next(i for i, a in enumerate(command) if a.startswith("if=pflash"))
    command[at + 1:at + 1] = ["-drive", f"if=pflash,format=raw,file={variables}"]
    if what == "pull":
        # A report takes some seconds to write: the stick is pulled then.
        command += ["-object", "throttle-group,id=slow,x-bps-write=1024",
                    "-blockdev", f"driver=file,filename={paths['data']},node-name=file-disk",
                    "-blockdev", "driver=throttle,node-name=disk,throttle-group=slow,file=file-disk"]
    else:
        read_only = ",read-only=on" if what == "protected" else ""
        command += ["-blockdev", f"driver=file,node-name=disk,filename={paths['data']}{read_only}"]
    command += ["-device", "usb-storage,id=s1,drive=disk,bus=usb.0,port=2"]
    if nvme:
        command += ["-blockdev", f"driver=file,node-name=nvme,filename={drive}"]
        for event in NVME_TRACE_EVENTS:
            command += ["-trace", f"enable={event}"]
    second = ["-blockdev", f"driver=file,node-name=second,filename={paths['other']}"]
    plugged = "usb-storage,id=s2,drive=second"
    if what == "two":
        command += second + ["-device", plugged + ",bus=usb.0,port=1"]
    elif what == "two-controllers":
        # Beside the boot stick, on the other controller.
        command += second + ["-device", plugged + ",bus=boot.0,port=2"]
    elif what == "unread":
        # The first sector of its data volume cannot be read.
        with open(paths["other"], "rb") as f:
            at = struct.unpack_from("<I", f.read(SECTOR), 446 + 16 + 8)[0]
        command += ["-blockdev", f"driver=blkdebug,node-name=second,image.driver=file,image.filename={paths['other']},"
                                 "inject-error.0.event=none,inject-error.0.iotype=read,"
                                 f"inject-error.0.sector={at},inject-error.0.errno=5",
                    "-device", plugged + ",bus=usb.0,port=1"]
    elif what == "exchanged":
        command += second

    def disks():
        return {k: usb_read_file(p) for k, p in [*paths.items(), ("vars", variables)]}

    before, last = None, None
    # The `-blockdev` of the drive must stand before the device that takes it.
    if nvme:
        at = command.index("pcie-root-port,id=nvme-port,addr=5,chassis=5,hotplug=off")
        mine = command.index(f"driver=file,node-name=nvme,filename={drive}")
        block = command[mine - 1:mine + 1]
        del command[mine - 1:mine + 1]
        command[at - 1:at - 1] = block
    last_line = NVMESAVE_LAST if nvme else RTREPORT_LAST if rt else USBSAVE_LAST
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets, open(trace, "wb") as errors:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out,
                                   stderr=errors if nvme else subprocess.STDOUT)
        try:
            def said():
                text = log_text(log)
                return text[:text.rfind("\n") + 1]

            def wait(ready, what_for):
                while True:
                    got = ready()
                    if got:
                        return got
                    stop = PANIC.search(said()) or re.search(r"^(root|xhci|usbdisk|usbfat): WRONG.*$", said(), re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what_for} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.01 if not nvme else 0.05)

            monitor = Monitor(path, process)
            # The firmware is done with the disks and its variables once the
            # kernel speaks: from here nothing may change but the new file.
            wait(lambda: "cores running" in said(), "kernel")
            before = disks()
            if what == "pull":
                wait(lambda: "usbr: saving the report" in said(), "saving")
                wait(lambda: usb_read_file(paths["data"]) != before["data"], "write to the stick")
                monitor.command("device_del s1")
            elif what == "exchanged":
                # Looked at, and another marked stick in its port before the
                # controller is started again for the save.
                wait(lambda: "usbr: stage: controller 00:03.0: ending" in said(), "end of the look")
                monitor.command("device_del s1")
                time.sleep(0.3)
                monitor.command(f"device_add {plugged},bus=usb.0,port=2")
            last = wait(lambda: re.search(last_line, said(), re.MULTILINE), "last line")
            if collected and (what != "no-iommu"):
                # It stands under the report's pages, which repeat.
                wait(lambda: said().count(last.group(0)) >= 2, "page with the last line under it")
            # It stays on the screen.
            time.sleep(4)
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    if last is None:
        return text, problems
    line = last.group(0)
    if not collected and text[last.end():].strip():
        problems.append(f"printed after the last line: {text[last.end():].strip()[:200]!r}")
    if "usbr: done\n" not in text:
        problems.append("the look did not end")
    if nvme:
        with open(trace, "rb") as f:
            commands = f.read().decode("latin1")
        # No block of the drive may be written: the window is empty.
        wrong, seen = nvme_trace(commands, (0, 0))
        problems += wrong[:4]
        if seen["write"] or seen["flush"] or bool(seen["read"]) == (what == "no-iommu"):
            problems.append(f"the drive's commands: {seen}")
        if sparse_digest(drive) != drive_was:
            problems.append("THE NVMe DRIVE CHANGED")
        started, claimed = text.find("nvr: end"), text.find("usbr: controller ")
        if what != "no-iommu" and started < 0:
            problems.append("the drive's part has no 'nvr: end': its driver did not get to its last line "
                            "(ended at its time limit, or it failed)")
        elif what != "no-iommu" and not started < text.find(": claimed, its registers"):
            problems.append("a USB controller was claimed before the drive's driver had ended")
    after = disks()
    if after["vars"] != before["vars"]:
        problems.append("a firmware variable changed")

    written = {"marked": "data", "again": "data", "shared": "data", "boot": "boot"}.get(what)
    if what == "no-iommu":
        written = None
    base = "NVMEREP" if nvme else "RTREPORT" if rt else "USBSAVE"
    new_name = f"{base}1.TXT" if what == "again" else f"{base}.TXT"
    expected = {
        "marked": "SAVED as USBSAVE.TXT on the marked stick on port 2",
        "shared": "SAVED as USBSAVE.TXT on the marked stick on port 2",
        "again": "SAVED as USBSAVE1.TXT on the marked stick on port 2",
        "exchanged": "NOT SAVED: the stick on port 2 is not the one that was looked at",
        "unread": "NOT SAVED: a stick could not be read for the mark",
        "boot": "SAVED as USBSAVE.TXT on the marked stick on port ",
        "boot-esp": "NOT SAVED: NACRE.RPT is only on an EFI system partition",
        "unmarked": "NOT SAVED: no marked stick was found",
        "refused": "NOT SAVED: no marked stick was found",
        "protected": "NOT SAVED: the stick takes no writes",
        "full": "NOT SAVED: the stick is full",
        "two": "NOT SAVED: more than one stick has NACRE.RPT",
        "two-controllers": "NOT SAVED: more than one stick has NACRE.RPT",
        # The stick was pulled after its image had changed.
        "pull": "NOT CONFIRMED SAVED",
    }["unmarked" if what == "no-iommu" else what]
    expected = expected.replace("USBSAVE", base)
    if not line.startswith(prefix + expected):
        problems.append(f"the last line is: {line}")
    if what == "unread" and "usbr: port 1: could not be read for the mark (NACRE.RPT)\n" not in text:
        problems.append("the unread stick was not named")
    for k in ("boot", "data", "other"):
        if k == written:
            found, report = usb_save_new(before[k], after[k], k, new_name)
            problems += found
            if nvme:
                problems += nvme_save_report(report.decode("latin1"), drive)
                if f"({len(report)} bytes)" not in line:
                    problems.append(f"the file has {len(report)} bytes: {line}")
                if " BUT " in line:
                    problems.append(f"a good report is not said to be one: {line}")
                machine["bench_note"] = f"EMULATION (QEMU, TCG): a report of {len(report)} bytes"
                continue
            if rt:
                said = report.decode("latin1")
                problems += rt_report_problems(said, machine["cores"])
                if f"({len(report)} bytes)" not in line:
                    problems.append(f"the file has {len(report)} bytes: {line}")
                if " BUT " in line:
                    problems.append(f"a good report is not said to be one: {line}")
                worst = re.search(r"^hold load all: .*$", said, re.MULTILINE)
                timer = re.search(r"^timer load all: .*$", said, re.MULTILINE)
                machine["bench_note"] = (f"EMULATION (QEMU, TCG), no meaning for hardware: {timer and timer.group(0)}; "
                                         f"{worst and worst.group(0)}")
                continue
            kept = report.decode("latin1").splitlines()
            shown = {l[6:] for l in text.splitlines() if l.startswith("usbr: ")}
            wanted = ["nacre USB report, revision ", "handed out, confined", "a disk of", "read twice are the same",
                      "marked for reports", "0 DMA faults counted", "report: end",
                      # The driver's details, which the root task asks it for.
                      "capability: xHCI 1.", "capability: USB 2 ports: ", "capability: USB 3 ports: ",
                      "capability: no Legacy Support", "firmware: there is nothing to hand over",
                      "interrupt: a message"]
            if what == "shared":
                wanted += ["what shares its device is switched off",
                           "00:03.1, which shares its device, is switched off for this boot"]
            problems += [f"no '{w}' in the report" for w in wanted if not any(w in l for l in kept)]
            if not kept or kept[-1] != "report: end":
                problems.append("the report does not end")
            problems += [f"a line of the file was not shown: {l}" for l in kept if l not in shown][:3]
            if re.search(r"SECRET|KEEP\.TXT|PHOTO|OLDREP|USBREP|stage: |serial number [0-9]", report.decode("latin1")):
                problems.append("the report names a file, a serial number or a stage")
            if f"({len(report)} bytes)" not in line:
                problems.append(f"the file has {len(report)} bytes: {line}")
            machine["bench_note"] = f"EMULATION (QEMU, TCG): a report of {len(report)} bytes"
        elif what == "pull" and k == "data":
            old, *_ = usb_read(usb_parts(before[k])[1])
            new, *_ = usb_read(usb_parts(after[k])[1])
            if usb_parts(after[k])[0] != usb_parts(before[k])[0] or any(new.get(p) != old[p] for p in old):
                problems.append("pulled: what the stick held changed")
            if set(new) - set(old) - {new_name}:
                problems.append(f"pulled: new files {sorted(set(new) - set(old))}")
        elif after[k] != before[k]:
            problems.append(f"the {k} stick changed")
    if not problems:
        for path in (drive, trace):
            if os.path.exists(path):
                os.remove(path)
    return text, problems


def usb_trace_machine(what, note):
    """Boots of the `usb-report` kernel, one after the other with the same boot
    stick and variable store (docs/design-usb.md 10.5)."""
    machine = usb_disk_machine(f"x86-usb-trace-{what}", "qemu-xhci", note, shared=what == "claim")
    machine.update(runner=run_usb_trace, what=what)
    return machine


def filled_variables(free):
    """An OVMF variable store with about `free` bytes left for the report
    kernel: variables of a vendor of the test's, which the firmware keeps.
    Of the 256 KiB store the firmware has 255624 free after its own."""
    store = bytearray(laptop_stick_test().empty_variables())
    at, to_fill = 0x64, 255624 - free
    vendor = bytes(range(16))
    n = 0
    while to_fill > 200:
        name = f"Filler{n}\0".encode("utf-16-le")
        length = min(4096, to_fill - 60 - len(name))
        variable = struct.pack("<HBBIQ16sIII16s", 0x55AA, 0x3F, 0, 7, 0, bytes(16), 0, len(name), length, vendor)
        variable += name + bytes(length)
        variable += b"\xff" * (-len(variable) % 4)
        store[at:at + len(variable)] = variable
        at += len(variable)
        to_fill -= len(variable)
        n += 1
    return bytes(store)


def run_usb_trace(machine, name, log, timeout):
    """Stops a run on the way, or lets it end, and boots the stick again."""
    problems = []
    what = machine["what"]
    stops = what in USB_STOPS
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    image = os.path.join(OUT, f"usb-disk-{name}.img")
    boot = os.path.join(OUT, f"usb-stick-{name}.img")
    variables = os.path.join(OUT, f"usb-vars-{name}.fd")
    built = USB_STOP_KERNELS[what] if stops else USB_LOOK_KERNEL
    make_stick(built, boot)
    usb_look_image("gpt", image)
    with open(variables, "wb") as f:
        # Room for the short report and not for a record of progress.
        f.write(filled_variables(70000) if what == "full" else laptop_stick_test().empty_variables())
    command = [a.replace("snapshot=on,file=" + usb_file(STICK), "file=" + boot) for a in machine["command"]]
    command.remove("-no-reboot")
    at = next(i for i, a in enumerate(command) if a.startswith("if=pflash"))
    command[at + 1:at + 1] = ["-drive", f"if=pflash,format=raw,file={variables}"]
    command += ["-blockdev", f"driver=file,node-name=disk,filename={image}",
                "-device", "usb-storage,drive=disk,bus=usb.0,port=2"]
    logs = []

    def one_boot(until, read_only=False, panics=False, watch=0):
        """One boot, until `until` is said: what it said."""
        path = os.path.join(OUT, f"usb-trace-{name}-{len(logs)}.log")
        logs.append(path)
        this = [a + ",readonly=on" if read_only and a.endswith("file=" + boot) else a for a in command]
        with open(path, "wb") as out:
            process = subprocess.Popen(this, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
            try:
                while True:
                    text = log_text(path)
                    if until in text[:text.rfind("\n") + 1]:
                        time.sleep(watch)
                        return log_text(path) if watch else text
                    stop = None if panics else PANIC.search(text)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"boot {len(logs)}: no '{until}' "
                                      f"({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)
            finally:
                process.kill()
                process.wait()

    def reports():
        return {n: c for n, c in laptop_stick_test().files_in_root(boot).items() if n.startswith("USB")}

    def expect(ok, said):
        if not ok:
            problems.append(said)

    try:
        if stops:
            panics = what.startswith("panic")
            stored = what in ("panic", "panic-ap")
            last = {"panic": "progress: the panic is stored", "panic-ap": "progress: the panic is stored",
                    "panic-fault": "unrecoverable fault"}.get(what, USB_STOPPED)
            # After a panic the kernel is silent, and the machine stays: after
            # one on another core too, which has to stop core 0 without letting
            # the firmware start again.
            another = what == "panic-ap"
            text = one_boot(last, panics=panics, watch=PANIC_WATCH_S if another else 3 if panics else 0)
            expect(not panics or "kernel panic: " in text, "the panic was not shown")
            if stored:
                said = text.split(last, 1)[1]
                expect(not said.strip(), f"something was printed after the panic: {said.strip()[:200]!r}")
            if panics and not stored:
                expect("progress: storing the panic" not in text, "the firmware was called for this panic")
            expect("progress: record 2 stored" in text, "no progress was stored")
            expect(not reports(), f"a stopped run wrote {list(reports())}")
            if what == "stick":
                # A stick that takes no file: the trace has to stay.
                one_boot("NOT written:", read_only=True)
                expect(not reports(), "a file on a read-only stick")
            # The file of a panic's trace says "panicked" as it is shown.
            text = one_boot("written: USBSTOPPED-", panics=stored)
            expect("usbr: " not in text, "the boot after a stopped run ran USB again")
            files = reports()
            content = next(iter(files.values()), b"").decode("latin1")
            stage = {"claim": "the claim: the other functions of its group are about to be switched off",
                     "driver": "controller 00:03.0: starting its driver",
                     "reset": "halting and resetting the controller",
                     "start": "starting the controller (it runs and reaches memory from here)",
                     "panic": "port 2: looking at the stick",
                     "panic-ap": "port 2: looking at the stick",
                     "panic-fault": "port 2: looking at the stick",
                     "stick": "port 2: looking at the stick"}[what]
            wanted = ["THE LAST RUN DID NOT FINISH", f"the last stage that was STORED: {stage}", "revision ",
                      "cannot tell which",
                      "pci usb-switches 0000:00:03.0: no legacy support capability",
                      "stage: controller 00:03.0: claiming it", "report: end"]
            if what == "stick":
                wanted.append("capability: no Legacy Support")
            if stored:
                wanted.append("the kernel panicked: panicked at ")
            elif panics:
                expect("the kernel panicked" not in content, "a panic was stored that may not be")
            expect(len(files) == 1, f"not one file on the stick: {list(files)}")
            problems.extend(f"no '{w}' in the file" for w in wanted if w not in content)
            # The third start runs again, from the beginning.
            text = one_boot(last, panics=panics)
            expect("usbr: a look at" in text and "progress: record 1 stored" in text,
                   "the third start did not run again")
        else:
            text = one_boot("written: USBREPORT-")
            if what == "full":
                expect("progress is no longer stored: too little variable storage" in text,
                       "progress was not refused in a full store")
                expect("progress: record" not in text, "progress was stored in a full store")
                expect("usb report: SHORTENED to" in text, "the report was not the short one")
            else:
                # Two controllers with a stick each, and the look's end: all
                # there is room for.
                expect("progress: record 17 stored" in text, "not every stage was stored")
                expect("progress is no longer stored" not in text, "a stage was left out")
                expect("usbr: stage: " in text, "no stage was named")
                report = next(iter(reports().values()), b"")
                expect(b"stage: " not in report and b"report: end" in report, "the report holds the stages")
                # The trace is gone: the next start runs, and writes none.
                text = one_boot("progress: record 2 stored")
                expect("USBSTOPPED" not in text, "a run that ended left a trace")
                expect([n[:9] for n in reports()] == ["USBREPORT"], f"files: {list(reports())}")
        stored = re.findall(r"^progress: record (\d+) stored, \d+ bytes, (\d+) in all, (\d+) ms", text, re.MULTILINE)
        if stored:
            machine["bench_note"] = (f"EMULATION (QEMU, TCG): {stored[-1][0]} records, {stored[-1][1]} bytes, "
                                     f"the slowest stored in {max(int(s[2]) for s in stored)} ms")
    except OSError as error:
        problems.append(str(error))
    with open(log, "w") as out:
        for n, path in enumerate(logs):
            out.write(f"===== boot {n + 1} =====\n{log_text(path)}\n")
    return log_text(log), problems


# The lines of stage U9 (docs/design-usb.md), on the kernel `full`
# (docs/design-one-kernel.md): a USB keyboard types into the shell, with a disk
# and a network beside it. The keys are QEMU's monitor's `sendkey`, which the
# USB keyboard added last takes; the machine has no PS/2 keyboard, and the
# capture of the USB keyboard's traffic shows the reports. Only the US layout
# exists.
TYPED_KEYS = {" ": "spc", "\n": "ret", ",": "comma", ".": "dot", "!": "shift-1", "-": "minus", ":": "shift-semicolon"}
KBD_TYPES = r"root: usb: port 6: the keyboard types$"
KBD_LEFT = r"root: usb: port 6: the keyboard left$"
# Not to the end of its line, which the shell's greeting cuts.
KBD_NOT_NAMED = r"root: usb: port {}: a keyboard or adapter on a port that is not named"
KBD_OPTIONS = b"usb-keyboard=6\n"
# A device's line when it leaves, on a controller's port or a hub's.
USB_GONE = r"root: usb: port [\d.]+ device \d+: gone$"
# The last line of a failure that was made good: `full`'s waits go by these.
WORKING_AGAIN = r"root: usb: working again \d+ ms after the failure was noticed"
TYPING_AGAIN = r"root: usb: typing again \d+ ms after the failure was noticed"
# What the test kernels of the storage, the file service and USB obey. `full`
# reads `usb=` and `usb-keyboard=` alone, so none of these may show.
TEST_WORDS = (b"kill-seed=7 service-kills=3 restart-test=stale driver-stuck=1 files-rewire=refuse "
              b"files-group=off net-kill=net usb-test=slot\n")
# Root's and the USB supervisor's places, at the least.
# 31 before ABI 6.0: the print capability has a place of its own, and each start takes one more.
FULL_USB_PLACES = 27  # as `FULL_PLACES`: at the shell's start, with the two copies it lends `tls`
USBROOT_PLACES = 38
# The same once a stick's driver and `usbread` run beside the keyboard's: at
# the fewest while the keyboard is started with an empty reader's driver waiting.
USBREAD_PLACES = 33


def usb_keyboard_machine(name, kind, note, ends=False):
    """`shell_net_machine` on the kernel of the NVMe kind `kind`, with two USB
    controllers: the first holds the keyboard on the port the options name
    (port 6 is the second connector at high speed) and, without the restart
    test, another on a port that is not named; the second holds the boot stick.
    `ends`: the USB supervisor ends once the keyboard types."""
    machine = shell_net_machine()
    command = list(machine["command"])
    # No PS/2 keyboard: `sendkey` falls back to it when no USB one is left,
    # and whatever reaches the shell is to have come over USB.
    command[command.index("q35")] = "q35,i8042=off"
    command[command.index("-smp") + 1] = "4"
    command[command.index("-nographic"):command.index("-nographic") + 1] = ["-display", "none", "-serial", "stdio"]
    # In place of the one controller and the stick on it; the stick is made for
    # each run, with the options.
    at = command.index("qemu-xhci") - 1
    del command[at:at + 6]
    command[at:at] = ["-device", "qemu-xhci,id=usb,addr=3", "-device", "qemu-xhci,id=boot,addr=4"]
    command[command.index("intel-iommu,intremap=on") - 1:command.index("intel-iommu,intremap=on") + 1] = []
    command[at:at] = ["-device", "intel-iommu,intremap=on"]
    return dict(machine, name=name, command=command, cores=4, kernel=kind, runner=run_usb_keyboard, ends=ends,
                note=note)


def longest_run(text, letter):
    """The longest run of `letter` in `text`: what was typed of them on one
    line. A line the log cut is written again, so counting them all counts some
    twice."""
    return max((len(run) for run in re.findall(f"{letter}+", text)), default=0)


def usb_reports(capture):
    """Of a `pcap=` file of a QEMU USB keyboard: the reports its interrupt
    endpoint sent, and the bytes of each `SET_REPORT` of its lamps."""
    with open(capture, "rb") as f:
        data = f.read()
    order = "<" if data[:4] in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1") else ">"
    reports, lamps, at = [], [], 24
    while at + 16 <= len(data):
        length = struct.unpack(order + "I", data[at + 8:at + 12])[0]
        record = data[at + 16:at + 16 + length]
        at += 16 + length
        if len(record) == 64 + 8 and record[8:10] == b"C\x01":
            reports.append(record[64:])
        if len(record) == 64 + 1 and record[9] == 2 and record[40:44] == b"\x21\x09\x00\x02":
            lamps.append(record[64])
    return reports, lamps


def run_usb_keyboard(machine, name, log, timeout):
    problems = []
    kind, ends = machine["kernel"], machine["ends"]
    crash = kind == "fullcrash" and not ends
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    options = KBD_OPTIONS + (TEST_WORDS if kind == "full" else b"usbroot-ends\n" if ends else b"")
    make_stick(in_nvme_target(X86_KERNEL, kind), stick, options)
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    capture = os.path.join(OUT, f"usb-kbd-{name}.pcap")
    with contextlib.suppress(FileNotFoundError):
        os.remove(capture)
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
    ]
    # `sendkey` goes to the keyboard added last: the unnamed one first.
    if not crash:
        command += ["-device", "usb-kbd,id=k2,bus=usb.0,port=3"]
    command += ["-device", f"usb-kbd,id=k1,bus=usb.0,port=2,pcap={capture}"]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(log))

            def serial(text):
                """Types on the serial port, which needs no USB."""
                process.stdin.write(text.encode())
                process.stdin.flush()

            def whole():
                text = output()
                return text[:text.rfind("\n") + 1]

            def wait(ready, what):
                while True:
                    found = ready()
                    if found:
                        return found
                    stop = PANIC.search(output()) or re.search(r"(root|xhci|usbkbd|console): WRONG.*$", whole(),
                                                               re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            def until(pattern, count=1):
                """`count` whole lines that match."""
                def ready():
                    found = lines_found(pattern, whole())
                    return found if len(found) >= count else None
                return wait(ready, f"'{pattern}' times {count}")

            def seen(text, count=1):
                """A prompt or an echo, which ends no line."""
                wait(lambda: output().count(text) >= count, f"'{text}' times {count}")

            monitor = Monitor(path, process)

            def type_text(text):
                for c in text:
                    key = TYPED_KEYS.get(c) or (f"shift-{c.lower()}" if c.isupper() else c)
                    monitor.command(f"sendkey {key} 20")
                    # Its release is another report: the keyboard of QEMU keeps
                    # few, and a slow machine takes them one at a time.
                    time.sleep(0.12)

            demos = 0

            def demo():
                """Starts the program that reads one line and repeats it."""
                nonlocal demos
                demos += 1
                mark = len(output())
                type_text("run demo\n")
                wait(lambda: "demo: type a line: " in output()[mark:], "the demo's prompt")

            def typed(line):
                # The kernel's line that the program exited may begin before
                # the program's own line has ended.
                return until(rf"demo: you typed: {line}(?=\[|$)")

            def disk_and_network(enter, content):
                """A file written and shown, and the network pinged, with the
                lines typed by `enter`."""
                written = output().count("wrote ")
                enter(f"write k {content}\n")
                seen("wrote ", written + 1)
                enter("show k\n")
                wait(lambda: re.search(rf"^(> )?{content}$", whole(), re.MULTILINE), f"the file's '{content}'")
                answered = output().count("4 of 4")
                enter("ping 10.0.2.2\n")
                seen("4 of 4", answered + 1)

            until(KBD_TYPES)
            until(r"files: opened a pool .* sessions at most.*$")
            if ends:
                until(r"root: usb: the supervisor ends, as the boot options ask$")
                # What it started runs on: the keyboard types, though nothing
                # would start its driver again.
                time.sleep(3)
                demo()
                type_text("Hello, World!\n")
                typed("Hello, World!")
                disk_and_network(type_text, "typed")
                disk_and_network(lambda line: serial(line.replace("\n", "\r")), "serial")
            else:
                if not crash:
                    until(KBD_NOT_NAMED.format(7))
                # What is said of the idle controller comes after this: nothing
                # of the kernel's is printed while the shell is typed at.
                until(r"xhci idle: .*$")
                # The address comes from DHCP, a moment after the prompt.
                time.sleep(2)
                disk_and_network(type_text, "typed")
                demo()
                type_text("Hello, World!\n")
                typed("Hello, World!")
            if crash:
                usb_keyboard_crash(monitor, type_text, demo, typed, until, output, problems)
                # One hang so far; the sixth failure in ten minutes and USB is
                # given up.
                for n in range(2, 7):
                    types = len(re.findall(KBD_TYPES, whole(), re.MULTILINE))
                    monitor.command("sendkey f7-j 100")
                    until(r"xhci: hanging, as the test asks$", n)
                    if n < 6:
                        until(KBD_TYPES, types + 1)
                until(r"root: usb: the controller's driver stopped answering too often; USB is off until the next boot$")
                until(r"root: no USB from here on$")
                # Whatever the key left on the line is entered first.
                serial("\r")
                time.sleep(1)
                disk_and_network(lambda line: serial(line.replace("\n", "\r")), "after")
            elif not ends:
                # A held key repeats, and stops when it is up.
                demo()
                monitor.command("sendkey x 1500")
                time.sleep(2.5)
                type_text(".\n")
                repeated = typed(r"(x+)\.")[0]
                if not 4 <= len(repeated) <= 60:
                    problems.append(f"a key held 1.5 s typed {len(repeated)} characters")
                # Caps Lock shifts the letters, and lights the lamp.
                demo()
                monitor.command("sendkey caps_lock 20")
                time.sleep(0.2)
                type_text("abc")
                monitor.command("sendkey caps_lock 20")
                time.sleep(0.2)
                type_text("d\n")
                typed("ABCd")
                # A scroll and Ctrl-] are the console's, as from any keyboard.
                demo()
                monitor.command("sendkey ctrl-bracket_right 20")
                seen("console taken back: ")
                # Longer than a transfer may wait: it times out and is asked
                # again.
                time.sleep(32)
                demo()
                type_text("still\n")
                typed("still")
                # A keyboard on a port that is not named, added now, takes
                # what is typed: the shell hears nothing, though the named one
                # is there.
                monitor.command("device_add usb-kbd,id=k3,bus=usb.0,port=4")
                until(KBD_NOT_NAMED.format(8))
                mark = len(output())
                type_text("run demo\nqqq\n")
                time.sleep(2)
                if "q" in output()[mark:] or "demo" in output()[mark:]:
                    problems.append("a keyboard plugged into a port that is not named typed")
                monitor.command("device_del k3")
                until(r"root: usb: port 8 device \d+: gone$")
                # Pulled with a key and shift down.
                demo()
                # QEMU waits the hold time after each press and each release:
                # y goes down after 5 s, and what is sent next waits 20 s.
                released_at = time.monotonic() + 21
                monitor.command("sendkey shift-y 5000")
                seen("YYY")
                monitor.command("device_del k1")
                until(KBD_LEFT)
                time.sleep(1)
                stopped = longest_run(output(), "Y")
                time.sleep(1.5)
                if longest_run(output(), "Y") != stopped:
                    problems.append("a key repeated after its keyboard left")
                # The only keyboard now is the one that was there from the start
                # on a port that was not named.
                time.sleep(max(0, released_at - time.monotonic()))
                mark = len(output())
                type_text("zzz\n")
                time.sleep(2)
                if "z" in output()[mark:] or "demo: you typed: Y" in output():
                    problems.append("a keyboard on a port that is not named typed")
                monitor.command("device_del k2")
                until(r"root: usb: port 7 device \d+: gone$")
                # Put back on the named port: shift and the key are up.
                monitor.command(f"device_add usb-kbd,id=k4,bus=usb.0,port=2,pcap={capture}4")
                until(KBD_TYPES, 2)
                type_text(".abc\n")
                typed(r"Y+\.abc")
                reports, lamps = usb_reports(capture)
                if len(reports) < 40 or b"\x00\x00\x04\x00\x00\x00\x00\x00" not in reports:
                    problems.append(f"the keys did not go through the USB keyboard: {len(reports)} reports")
                # (The firmware's own settings come before.)
                if lamps[-2:] != [3, 1]:
                    problems.append(f"the lamps were set to {lamps}")
                # A keyboard put in while caps lock is on is lit as it starts.
                monitor.command("sendkey caps_lock 20")
                time.sleep(0.5)
                monitor.command("device_del k4")
                until(KBD_LEFT, 2)
                monitor.command(f"device_add usb-kbd,id=k6,bus=usb.0,port=2,pcap={capture}6")
                until(KBD_TYPES, 3)
                time.sleep(1)
                # Its capture is written out as it goes.
                monitor.command("device_del k6")
                until(KBD_LEFT, 3)
                lamps = usb_reports(f"{capture}6")[1]
                if lamps != [3]:
                    problems.append(f"a keyboard put in under caps lock had its lamps set to {lamps}")
                time.sleep(1.5)
            text = whole()
            faults = [int(n) for n in re.findall(r"(\d+) DMA faults", text)]
            if not ends and (not faults or any(faults)):
                problems.append(f"DMA faults: {faults}")
            # Exact where it is known: what the storage test options would add
            # takes places of root's.
            problems += check_places(text, FULL_USB_PLACES, SHELL_FREE)
            places = re.findall(r"root: usb: (\d+) slots are free, (\d+) at the least", text)
            if not places or any(int(low) < USBROOT_PLACES for _, low in places):
                problems.append(f"the USB supervisor's free places: {places}, wanted {USBROOT_PLACES} or more")
            if kind == "full":
                problems += [f"a test option had an effect: {m.group(0)}" for m in
                             re.finditer(r"^(root: (WRONG|ended the |usb: test:|files rewired|driver)|.*as the test asks).*$",
                                         text, re.MULTILINE)]
            if not crash and not ends:
                problems += expect_lines(text, ["root: usb: port 6: the keyboard left"])
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    if not problems:
        os.remove(disk)
    return log_text(log), problems


def usb_keyboard_crash(monitor, type_text, demo, typed, until, output, problems):
    """`usbkbd` ended, hung and ended until its port is turned off, then a
    release lost and `xhci` hung with a key down, in the kernel where keys ask
    for each (`usbkbd`'s test hooks)."""
    again = r"root: usb: typing again \d+ ms after the failure was noticed$"
    # Ended with shift down: what follows is not shifted.
    demo()
    monitor.command("sendkey shift-f12 500")
    until(r"usbkbd: ending, as the test asks$")
    until(r"root: usb: port 6: the keyboard's driver ended$")
    until(KBD_TYPES, 2)
    until(again)
    type_text("bc\n")
    typed("bc")
    demo()
    monitor.command("sendkey f11 100")
    until(r"usbkbd: hanging, as the test asks$")
    until(r"root: usb: port 6: the keyboard's driver stopped answering$")
    until(KBD_TYPES, 3)
    type_text("de\n")
    typed("de")
    # Two failures so far; the sixth in ten minutes turns the port off.
    types = 3
    for n in range(2, 6):
        monitor.command("sendkey f12 100")
        until(r"usbkbd: ending, as the test asks$", n)
        if n < 5:
            types += 1
            until(KBD_TYPES, types)
    until(r"root: usb: port 6: turned off: the keyboard's driver failed too often.*$")
    # `xhci`'s line, not a "gone": one of those has been said for every
    # keyboard that ended, and a pull before the port is off is not counted.
    until(r"xhci: port 6: turned off by the system; it is on again after a new connection$")
    time.sleep(1)
    monitor.command("device_del k1")
    # An off port is taken up again after it was empty three seconds.
    time.sleep(5)
    monitor.command("device_add usb-kbd,id=k5,bus=usb.0,port=2")
    until(KBD_TYPES, types + 1)
    demo()
    type_text("ok\n")
    typed("ok")
    # The report that releases j is lost: j types no more, and the next report
    # says that it is up.
    demo()
    monitor.command("sendkey f8 20")
    monitor.command("sendkey j 1500")
    until(r"usbkbd: a report is lost, as the test asks$")
    time.sleep(0.5)
    before = longest_run(output(), "j")
    time.sleep(1.5)
    if not before or longest_run(output(), "j") != before:
        problems.append("a key whose release was lost went on repeating")
    type_text(".\n")
    typed(r"j+\.")
    # `xhci` hangs with j down and repeating. No report can say that it is up,
    # so it repeats no more, long before the root task notices.
    demo()
    released_at = time.monotonic() + 13
    monitor.command("sendkey f7-j 3000")
    until(r"xhci: hanging, as the test asks$")
    until(r"root: usb: xhci stopped answering; starting it again$")
    held, since = output().split("xhci: hanging, as the test asks")[:2]
    # Of the demo's line only: the test before held `j` for much longer.
    held = held[held.rfind("demo: type a line: "):]
    repeated = longest_run(since.split("xhci stopped answering")[0], "j") - longest_run(held, "j")
    if repeated > 3:
        problems.append(f"a key repeated {repeated} times while xhci hung")
    until(KBD_TYPES, types + 2)
    time.sleep(max(0, released_at - time.monotonic()))
    type_text(".\n")
    typed(r"j+\.")


def usb_keyboard_hub_machine(note):
    """`usb_keyboard_machine` with the keyboards behind a hub on port 6, and the
    one that types named by its whole path."""
    machine = usb_keyboard_machine("x86-usb-kbd-hub", "full", note)
    machine.update(runner=run_usb_keyboard_hub)
    return machine


def run_usb_keyboard_hub(machine, name, log, timeout):
    problems = []
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    make_stick(in_nvme_target(X86_KERNEL, machine["kernel"]), stick, b"usb-keyboard=6.1\n")
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    # The hub first, then the unnamed keyboard: `sendkey` goes to the one added
    # last.
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-device", "usb-hub,id=h1,bus=usb.0,port=2",
        "-device", "usb-kbd,id=k2,bus=usb.0,port=2.2",
        "-device", "usb-kbd,id=k1,bus=usb.0,port=2.1",
    ]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(log))

            def whole():
                text = output()
                return text[:text.rfind("\n") + 1]

            def wait(ready, what):
                while True:
                    found = ready()
                    if found:
                        return found
                    stop = PANIC.search(output()) or re.search(r"(root|xhci|usbkbd|console): WRONG.*$", whole(),
                                                               re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            def until(pattern, count=1):
                def ready():
                    found = lines_found(pattern, whole())
                    return found if len(found) >= count else None
                return wait(ready, f"'{pattern}' times {count}")

            monitor = Monitor(path, process)

            def type_text(text):
                for c in text:
                    key = TYPED_KEYS.get(c) or (f"shift-{c.lower()}" if c.isupper() else c)
                    monitor.command(f"sendkey {key} 20")
                    time.sleep(0.12)

            demos = 0

            def typed(line):
                nonlocal demos
                demos += 1
                mark = len(output())
                type_text("run demo\n")
                wait(lambda: "demo: type a line: " in output()[mark:], "the demo's prompt")
                type_text(line + "\n")
                until(rf"demo: you typed: {re.escape(line)}(?=\[|$)")
                # The shell's prompt comes next, and is not to land in a line
                # that is waited for after this.
                until(r"\[kernel\] demo exited, .*$", demos)
                time.sleep(1)

            types, left = r"root: usb: port 6\.1: the keyboard types$", r"root: usb: port 6\.1: the keyboard left$"
            until(types)
            # Its line in the list, and not what is said of it after: that comes
            # with the shell's greeting, which cuts it past finding.
            until(r"root: usb: port 6\.2 device \d+: .* port not named, listed only")
            until(r"files: opened a pool .* sessions at most.*$")
            until(r"xhci idle: .*$")
            # The address comes from DHCP, a moment after the prompt.
            time.sleep(2)
            typed("behind a hub")
            # Out of the hub's port and into it again.
            monitor.command("device_del k1")
            until(left)
            monitor.command("device_add usb-kbd,id=k3,bus=usb.0,port=2.1")
            until(types, 2)
            typed("again")
            # The hub out with everything behind it, and back.
            monitor.command("device_del h1")
            until(left, 2)
            until(r"root: usb: port 6 device \d+: gone$")
            time.sleep(1)
            monitor.command("device_add usb-hub,id=h9,bus=usb.0,port=2")
            monitor.command("device_add usb-kbd,id=k4,bus=usb.0,port=2.1")
            until(types, 3)
            typed("the branch is back")
            faults = [int(n) for n in re.findall(r"(\d+) DMA faults", whole())]
            if not faults or any(faults):
                problems.append(f"DMA faults: {faults}")
            problems += check_places(whole(), FULL_USB_PLACES, SHELL_FREE)
            places = re.findall(r"root: usb: (\d+) slots are free, (\d+) at the least", whole())
            if not places or any(int(low) < USBROOT_PLACES for _, low in places):
                problems.append(f"the USB supervisor's free places: {places}, wanted {USBROOT_PLACES} or more")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    return log_text(log), problems


def usb_machine(name, model, note, remap=True, shared=False):
    """docs/design-usb.md stage U4: the kernel that embeds `xhci` alone, on a
    PC with two controllers. The one of `model` at 00:03.0, the lower address,
    is the one the root task takes, with a stick, a keyboard and a network
    adapter; the other holds the boot stick. The stick listed has no file
    behind it, and can be plugged in again. Without `remap` there is no
    message interrupt, and `xhci` looks on a timer."""
    command = [
        "qemu-system-x86_64", "-machine", "q35", "-smp", "4", "-m", "256M",
        "-nographic", "-net", "none", "-no-reboot",
        "-drive", f"if=pflash,format=raw,readonly=on,file={firmware()}",
        # The kernel arms no message in a table above 4 GiB.
        "-fw_cfg", "name=opt/ovmf/X-PciMmio64Mb,string=0",
        "-device", f"intel-iommu,intremap={'on' if remap else 'off'}",
        "-device", f"{model},id=usb,addr=3" + (",multifunction=on" if shared else ""),
        *(("-device", "e1000e,addr=3.1,romfile=") if shared else ()),
        "-device", "qemu-xhci,id=boot,addr=4",
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={usb_file(STICK)}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-blockdev", "driver=null-co,node-name=spare,size=1048576,read-zeroes=on",
        "-netdev", "hubport,hubid=0,id=u0",
        "-device", "usb-storage,id=s1,drive=spare,bus=usb.0,port=1",
        "-device", "usb-kbd,id=k1,bus=usb.0,port=2",
        "-device", "usb-net,id=n1,netdev=u0,bus=usb.0,port=3",
    ]
    return dict(name=name, command=command, cores=4, ram=256, supported=True, note=note,
                usb=True, runner=run_usb, variants=False, clock=2, message=remap, shared=shared)


def run_usb(machine, name, log, timeout):
    """Boots, waits for the list, pulls and plugs through the monitor and
    checks each line as it comes. Nothing waits a fixed time."""
    problems = []
    deadline = time.monotonic() + timeout
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(machine["command"] + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern, count=1):
                """The matches of `pattern`, once there are `count` of them."""
                while True:
                    text = log_text(log)
                    # Whole lines only: `$` also matches in the middle of one
                    # that is still being printed.
                    found = lines_found(pattern, text[:text.rfind("\n") + 1])
                    if len(found) >= count:
                        return found
                    stop = PANIC.search(text) or re.search(r"^root: WRONG.*$|^xhci: WRONG.*$", text, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.1)

            monitor = Monitor(path, process)
            listed = r"^root: usb: port (\d+) device (\d+): (\w+) speed, (\w{4}:\w{4}) .*interface (\d+): (.*) \((\d+) "
            idle = r"^root: usb: (\d+) devices; xhci idle: woke (\d+) times, (\d+) us awake in (\d+) ms; " \
                   r"(\d+) DMA faults, (\d+) lines left out$"
            until(idle)
            first = until(listed, 4)
            # Port, speed, ids, interface and verdict of the three that are
            # there from the start. The SuperSpeed stick is on the port of its
            # own that its connector has for that.
            seen = sorted((int(p), s, i, int(n), v) for p, _, s, i, n, v, _ in first)
            if seen != USB_LISTED:
                problems.append(f"listed {seen}, not {USB_LISTED}")
            gone = r"^root: usb: port (\d+) device (\d+): gone$"
            monitor.command("device_del n1")
            left = until(gone)[0]
            monitor.command("device_add usb-mouse,id=m1,bus=usb.0,port=4")
            until(idle, 2)
            monitor.command("device_del s1")
            until(gone, 2)
            monitor.command("device_add usb-storage,id=s2,drive=spare,bus=usb.0,port=1")
            every = until(listed, 6)
            stick = [d for d in first if d[5] == "storage, bound"]
            again = [d for d in every[4:] if d[5] == "storage, bound"]
            if not stick or not again or again[0][0] != stick[0][0] or int(again[0][1]) <= int(stick[0][1]):
                problems.append(f"the stick plugged in again is not a new device on its port: {stick} then {again}")
            net = [d for d in first if d[3] == "0525:a4a2"]
            if not net or left != (net[0][0], net[0][1]):
                problems.append(f"the adapter pulled was {net}, the list lost {left}")
            if not any(d[5] == "not served, listed only" and d[3] == "0627:0001" and d[0] != stick[0][0]
                       for d in every[4:]):
                problems.append("the mouse plugged in is not listed")
            settled = until(idle, 3)
            for devices, wakes, busy, window, faults, left_out in settled:
                # The two calls that ask wake it; a driver that looked on a
                # timer would wake far more often. On a timer of 20 ms it
                # wakes that often and no more, and is under half busy.
                most, share = (3, 50) if machine["message"] else (int(window) // 20 + 3, 500)
                if int(wakes) > most or int(busy) > int(window) * share or int(faults) or int(left_out):
                    problems.append(f"xhci not idle, or faults: woke {wakes} times, {busy} us of {window} ms, "
                                    f"{faults} DMA faults, {left_out} lines left out")
            if [int(s[0]) for s in settled][0] != 3 or int(settled[-1][0]) != 3:
                problems.append(f"device counts: {[s[0] for s in settled]}")
            if machine["shared"]:
                problems += check_switches(monitor, [(0, 3, 1)], [(0, 3, 0)])
                problems += expect_lines(log_text(log), (
                    "pci 0000:00:03.0: SHARED GROUP: confined by unit 0",
                    "[kernel] pci 0000:00:03.0: handed out, confined, SHARED: held off for this boot: 0000:00:03.1",
                ))
            problems += expect_lines(log_text(log), (
                "root: usb: controller 00:03.0 ",
                "xhci: the interrupt is the controller's message" if machine["message"]
                else "xhci: no message interrupt; looking every 20 ms",
                "[kernel] pci 0000:00:03.0: handed out, confined" if machine["message"]
                else "[kernel] pci 0000:00:03.0: handed out, confined, WEAKER (no interrupt remapping)",
            ))
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    return log_text(log), problems


def nvme_machine(name, note, write=True, serial=NVME_SERIAL, low=True, behind=(), kernel="write", **kind):
    """`q35` with VT-d and one NVMe drive on the root bus, or as `behind` puts
    it. The kernel is the read-only build, or the one with the matrix's write
    gate."""
    drive = f"nvme,serial={serial},drive=disk,addr=0x11"
    machine = x86(
        name,
        1,
        devices=("intel-iommu,intremap=on",) + (behind or (drive,)),
        note=note,
    )
    kernel = kernel if write else "readonly"
    stick = nvme_file(STICK, kernel) if write else block_file(STICK)
    command = []
    args = machine["command"]
    for i, arg in enumerate(args):
        if arg == f"if=none,id=stick,format=raw,snapshot=on,file={STICK}":
            arg = f"if=none,id=stick,format=raw,snapshot=on,file={stick}"
        if arg == "-device" and args[i + 1].startswith("nvme,"):
            command += ["-drive", f"if=none,id=disk,format=raw,snapshot=on,file={DISK}"]
        command.append(arg)
    # Without this OVMF puts the drive's 64-bit BAR above 4 GiB, where the
    # kernel programs no message and the driver polls. Behind a PC's root port
    # it is below (docs/design-nvme.md section 2.2).
    if low:
        command += ["-fw_cfg", "name=opt/ovmf/X-PciMmio64Mb,string=0"]
    return dict(machine, command=command, variants=False, block=True, nvme=True, kernel=kernel, **kind)


def nvme_machines():
    return [
        nvme_machine("x86-nvme-q35", "NVMe, write build, gate = the pool partition"),
        nvme_machine("x86-nvme-readonly", "NVMe, read-only build, a Windows-like disk, not a byte changed",
                     write=False, untouched="READ-ONLY: this build has no write gate"),
        nvme_machine("x86-nvme-other-drive", "NVMe, write build, a drive the gate does not name",
                     serial="NACRE-QEMU-0002",
                     untouched="nvme: its serial number is not the one this build names", refused=True),
        nvme_machine("x86-nvme-persist", "one NVMe disk over several boots", persist=True),
        nvme_machine("x86-nvme-crash", "SIGKILL among durable commits, NVMe, polled", low=False,
                     crash=True),
        # docs/design-nvme.md K1, K2: the drive behind a root port, as on a
        # PC, which OVMF gives a BAR below 4 GiB; beside it, endpoints whose
        # group the rule cannot prove theirs alone.
        nvme_machine("x86-nvme-rootport", "NVMe behind a root port, confined; shared groups refused",
                     low=False, behind=NVME_ROOTPORT, expect=NVME_ROOTPORT_LINES),
        # The owner's laptop's disk, in size and layout, sparse, with the
        # gate of its window: the files test, then kills among durable
        # commits, with every byte outside the window checked after each boot.
        nvme_machine("x86-nvme-laptop", "a disk laid out like the laptop's, its window the gate, kills",
                     kernel="laptop", layout=LAPTOP, crash=True),
        # The same disk, with a Nacre partition of 32 MiB full of old data and
        # the zeroing stick: it zeroes the window and nothing else.
        nvme_machine("x86-nvme-zero", "the zeroing stick on a laptop-like disk",
                     kernel="zero", layout=ZERO, runner=run_zero),
        # The gate and the partition table disagree by one block.
        nvme_machine("x86-nvme-offbyone", "write build, a partition table one block off the gate: read-only",
                     runner=run_offbyone),
    ]


# Bus 1: two functions of one device behind a root port alone in its device.
# Buses 2 and 3: a root port that is one of two functions of its device; QEMU's
# ports have a BAR, which refuses them all the same
# (docs/design-shared-ports.md 7.3). Bus 4:
# the drive, behind a root port alone in its device whose slot is not
# hot-plug capable. Bus 5: an endpoint behind a port of the drive's shape
# whose slot is (QEMU's default). Firmware numbers the buses in the order of
# the ports' addresses.
NVME_ROOTPORT = (
    "pcie-root-port,id=rp1,chassis=1,addr=0x1b.0",
    "edu,bus=rp1,addr=0x0.0,multifunction=on",
    "edu,bus=rp1,addr=0x0.1",
    "pcie-root-port,id=rp2,chassis=2,addr=0x1c.0,multifunction=on,hotplug=off",
    "pcie-root-port,id=rp3,chassis=3,addr=0x1c.1,hotplug=off",
    "edu,bus=rp3",
    "pcie-root-port,id=rp4,chassis=4,addr=0x1d.0,hotplug=off",
    f"nvme,serial={NVME_SERIAL},drive=disk,bus=rp4",
    "pcie-root-port,id=rp5,chassis=5,addr=0x1e.0",
    "edu,bus=rp5",
)
NVME_ROOTPORT_LINES = (
    "pci 0000:01:00.0: behind a bridge: not handed out (reason 13)",
    "pci 0000:01:00.1: behind a bridge: not handed out (reason 13)",
    "pci 0000:03:00.0: behind a bridge: not handed out (reason 9)",
    "pci 0000:04:00.0: behind a bridge: may be handed out",
    "pci 0000:05:00.0: behind a bridge: not handed out (reason 12)",
    "[kernel] pci 0000:04:00.0: handed out, confined",
)


def outside_gate(disk, layout=SMALL):
    """Every byte of the disk image outside the gate's window: the bytes
    themselves on the small disk, a digest of its nonzero blocks on a sparse
    one."""
    if layout.huge:
        return content_digest(disk, (layout.first, layout.count))
    with open(disk, "rb") as f:
        data = f.read()
    return data[:layout.first * 512], data[(layout.first + layout.count) * 512:]


def content_digest(path, skip=None):
    """A digest of the nonzero 512-byte blocks of a sparse file, each with its
    block number, leaving out the `skip` (first, count) blocks: what the file
    holds, and not how the file system keeps it. The holes are not read."""
    digest = hashlib.sha256()
    window = (skip[0] * 512, (skip[0] + skip[1]) * 512) if skip else (0, 0)
    fd = os.open(path, os.O_RDONLY)
    try:
        if os.fstat(fd).st_blocks * 512 > 512 << 20:
            raise RuntimeError(f"{path} is not a sparse file here: it takes {os.fstat(fd).st_blocks * 512} bytes")
        at = 0
        while True:
            try:
                start = os.lseek(fd, at, os.SEEK_DATA)
            except OSError:
                break
            end = os.lseek(fd, start, os.SEEK_HOLE)
            for a, b in ((start, min(end, window[0])), (max(start, window[1]), end)):
                for piece in range(a - a % 512, b, 1 << 20):
                    chunk = os.pread(fd, min(1 << 20, b - piece), piece)
                    for i in range(0, len(chunk), 512):
                        block = chunk[i:i + 512]
                        if block.count(0) != len(block):
                            digest.update(struct.pack("<Q", (piece + i) // 512) + block)
            at = end
    finally:
        os.close(fd)
    return digest.digest()


def make_disk(path, layout=SMALL, window=None, fill=None, partition=None):
    """The test disk of `layout` at `path`. The sparse ones are laid out like
    the owner's laptop's: an EFI system partition, the reserved partition, C:,
    the Nacre partition (`partition`: first and last block, or the layout's
    window), the recovery partition, the backup table, with bytes in the gaps
    and at the ends of each so that a stray write shows. `fill`: bytes the
    window starts with (random old data, as Windows left it, when it is
    `"old"`)."""
    if not layout.huge:
        with open(path, "wb") as f:
            f.write(virtio_gpt())
        return
    rng = random.Random(7)
    first, count = layout.first, layout.count
    last = first + count - 1 if partition is None else partition[1]
    first = first if partition is None else partition[0]
    parts = [
        (ESP_TYPE, 2048, 534527, "EFI system partition", 1 << 63),
        (uuid.UUID("e3c9e316-0b5c-4db8-817d-f92df00215ae"), 534528, 567295, "Microsoft reserved", 1 << 63),
        (BASIC_DATA_TYPE, 567296, 1955739647, "Basic data", 0),
        (NACRE_TYPE, first, last, "nacre", 0),
        (uuid.UUID("de94bba4-06d1-4d40-a16a-bfd50179d6ac"), 1997682688, 2000408575, "Windows RE", 1 << 63 | 1),
    ]
    with open(path, "wb") as f:
        f.truncate(layout.sectors * 512)

        def put(lba, data):
            f.seek(lba * 512)
            f.write(data)

        for at, data in gpt_blocks(layout.sectors, [(k, bytes([0x30 + i]) * 16, a, b, attr, name)
                                                     for i, (k, a, b, name, attr) in enumerate(parts)]):
            f.seek(at)
            f.write(data)
        put(2048, fat_esp(b"windows-boot"))
        # Bytes in the gaps and at both ends of what Windows owns.
        for lba, blocks in ((100, 16), (2048 + 300, 8), (534528, 8), (567296, 2048), (567296 + 99_999, 4),
                            (1955739647 - 2047, 2048), (1997682688, 2048), (1997682688 + 9_999, 4),
                            (2000408576 - 2048, 2048), (2000408600, 8)):
            put(lba, rng.randbytes(blocks * 512))
        if fill == "old":
            for lba in range(first, first + count, 2048):
                put(lba, rng.randbytes(min(2048, first + count - lba) * 512))
        elif fill:
            put(first, fill)


def window_bytes(path, layout):
    with open(path, "rb") as f:
        f.seek(layout.first * 512)
        return f.read(layout.count * 512)


def nvme_lines(window, layout=SMALL, restarted=False):
    """What the driver says of the matrix's drive. `restarted`: the driver that
    is shut down is not the first, and cannot vouch for the one before it."""
    return (
        "nvme: the completion interrupt is the device's message",
        "nvme: serving",
        "store: the EFI partition is handed out read-only",
        "bound: a client could not derive the shutdown badge, its shutdown was refused, and so was its range request",
        "bound: seven writes outside what may be written were refused",
        "[kernel] root exited",
        "all programs done, kernel still running",
    ) + ((f"nvme: write gate: serial {NVME_SERIAL}, namespace 1, {layout.count} blocks of 512 bytes "
          f"from LBA {layout.first}",
          f"nvme: nacre-gate: serial={NVME_SERIAL} nsid=1 block=512 first={layout.first} count={layout.count};",
          "nvme: partition table: both GPTs agree, and the one Nacre partition is the window",
          "nvme: driver build: write (a Write command exists in this build)",
          "nvme: DMA mark: confined, interrupts remapped",
          # The last thing: flushed and shut down, so that power may go.
          "nvme: shut down: flushed, and the drive reports shutdown complete" + (
              "; of writes before this start it knows nothing" if restarted else ": safe to power off"),
          ) if window else ())


def run_untouched(machine, name, log, timeout):
    """Boots a driver that may write nothing on a Windows-like disk that would
    keep any write, and compares every byte."""
    disk = os.path.join(OUT, name + "-disk.img")
    before = bytes(windows_gpt())
    with open(disk, "wb") as f:
        f.write(before)
    text = boot_once(on_disk(machine, disk), log, timeout)
    serial = "NACRE-QEMU-0002" if "other-drive" in machine["name"] else NVME_SERIAL
    if machine.get("refused"):
        # A write build on a drive it does not name: the driver stops after
        # Identify, serves nothing, makes no queue, and not a byte changes.
        problems = expect_lines(text.replace("store: WRONG, virtio-blk info failed", "")
                                .replace("root: WRONG, the storage manager found nothing to serve", ""), (
            "nvme: the completion interrupt is the device's message",
            machine["untouched"],
            "[kernel] nvme exited",
            "all programs done, kernel still running",
        ))
        # With no disk the programs behind it say so, and nothing else is wrong.
        problems += [f"missing '{line}'" for line in (
            "store: WRONG, virtio-blk info failed",
            "root: WRONG, the storage manager found nothing to serve",
        ) if line not in text]
        for line in ("nvme: serving", "nvme: serial ", "nvme: write gate"):
            if line in text:
                problems.append(f"saw '{line}'")
        problems += check_memory(text, machine["ram"])
        with open(disk, "rb") as f:
            changed = f.read() != before
        if changed:
            problems.append("THE DISK CHANGED")
        else:
            os.remove(disk)
        return text, problems
    problems = expect_lines(text, nvme_lines(False) + (
        machine["untouched"],
        f"nvme: serial {serial}, model QEMU NVMe Ctrl, namespace 1: {len(before) // 512} blocks of 512 bytes",
        "store: partition 1: LBA 34 to 161, EFI system partition",
        "store: partition 2: LBA 162 to 193, Microsoft reserved",
        f"store: partition 3: LBA 194 to {POOL_FIRST - 1}, Basic data",
        f"store: partition 4: LBA {POOL_FIRST} to {POOL_FIRST + POOL_SECTORS - 1}, nacre",
        "store: serving 2 partitions",
        "files: refusing the data partition: it takes no writes, and holds no pool",
        "files: the service serves nothing from this disk",
        # The second start, on the driver's own range.
        "files: a block past the data partition was refused",
    ))
    if "esp: " in text:
        problems.append("the EFI updater ran")
    problems += check_memory(text, machine["ram"])
    with open(disk, "rb") as f:
        after = f.read()
    if after != before:
        first = next((i for i, (a, b) in enumerate(zip(before, after)) if a != b), min(len(before), len(after)))
        problems.append(f"THE DISK CHANGED, first at byte {first}")
    else:
        os.remove(disk)
    return text, problems


def run_offbyone(machine, name, log, timeout):
    """The write build on a disk whose Nacre partition is off the window the
    gate names at its end: the driver withdraws its gate and serves read-only,
    and not a byte of the disk changes. One block short or long is also a
    partition the pool cannot use (not a whole number of its 4 KiB blocks), so
    what the programs behind the driver make of that is not judged, only what
    the driver does; one pool block (8) short is judged whole."""
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    recovery = POOL_FIRST + POOL_SECTORS
    texts, problems = [], []
    driver = (
        "nvme: WRITE GATE WITHDRAWN: the Nacre partition is not the window this build names",
        "nvme: READ-ONLY: the write gate was withdrawn",
        "nvme: serving",
    )
    for step, nacre, after, whole in (
            ("a partition one block short", (POOL_FIRST, recovery - 2), recovery, False),
            ("a partition one block long", (POOL_FIRST, recovery), recovery + 1, False),
            ("a partition one pool block short", (POOL_FIRST, recovery - 9), recovery, True)):
        before = bytes(windows_gpt(nacre, after))
        with open(disk, "wb") as f:
            f.write(before)
        text = boot_once(command, log, timeout)
        texts.append(f"===== {step} =====\n{text}")
        if whole:
            found = expect_lines(text, driver + (
                "store: serving 2 partitions",
                "store: the EFI partition is handed out read-only",
                "files: refusing the data partition: it takes no writes, and holds no pool",
                "files: the service serves nothing from this disk",
                "files: a block past the data partition was refused",
                "bound: seven writes outside what may be written were refused",
                "[kernel] root exited",
                "all programs done, kernel still running",
            ))
        else:
            found = [f"missing '{line}'" for line in driver if line not in text]
            if re.search(r"kernel panic|unrecoverable fault", text):
                found.append("saw a panic")
        for line in ("nvme: write gate:", "files: formatted", "files: boot ", "esp: ", "nvme: partition table"):
            if line in text:
                found.append(f"saw '{line}'")
        with open(disk, "rb") as f:
            if f.read() != before:
                found.append("THE DISK CHANGED")
        problems.extend(f"{step}: {p}" for p in found)
    os.remove(disk)
    return "".join(texts), problems


def run_zero(machine, name, log, timeout):
    """The zeroing stick on the laptop-sized disk with a window of 32 MiB of
    old data: it zeroes the window and nothing else, again if run again, and
    does nothing when the window holds a Pearl label at either end or the
    partition table is one block off the window."""
    layout = machine["layout"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    texts, problems = [], []
    window = (layout.first, layout.first + layout.count - 1)
    magic = b"NacreFS\0"

    def boot(step, expect, fill="old", partition=None, label_at=None, zeroed=False):
        make_disk(disk, layout, fill=fill, partition=partition)
        if label_at is not None:
            with open(disk, "r+b") as f:
                f.seek((layout.first + label_at) * 512)
                f.write(magic)
        before = content_digest(disk)
        outside = content_digest(disk, (layout.first, layout.count))
        text = boot_once(command, log, timeout)
        texts.append(f"===== {step} =====\n{text}")
        found = expect_lines(text, expect)
        # It serves nobody and starts no other program; and it is complete
        # only where it zeroed.
        for line in ("nvme: serving", "store: ", "files: ", "bound: ", "esp: ") + (
                () if zeroed else ("nvz: complete", "nvz: zeroed")):
            if line in text:
                found.append(f"saw '{line}'")
        if zeroed:
            if window_bytes(disk, layout).count(0) != layout.count * 512:
                found.append("THE WINDOW IS NOT ZERO")
            if content_digest(disk, (layout.first, layout.count)) != outside:
                found.append("THE DISK CHANGED outside the window")
        elif content_digest(disk) != before:
            found.append("THE DISK CHANGED")
        problems.extend(f"{step}: {p}" for p in found + check_memory(text, machine["ram"]))
        return text

    zeroing = (
        "nvz: driver build: zero (a Write command exists in this build; it zeroes the window once and serves nothing)",
        f"nvz: nacre-gate: serial={NVME_SERIAL} nsid=1 block=512 first={layout.first} count={layout.count};",
        f"nvz: window: {layout.count} blocks of 512 bytes from LBA {layout.first} (32 MiB)",
        "nvz: partition table: both GPTs agree, and the one Nacre partition is the window",
        "nvz: no Pearl label at either end of the window",
        f"nvz: zeroed {layout.count} of {layout.count} blocks",
        f"nvz: verified {layout.count} of {layout.count} blocks",
        "nvz: flushed, and every block of the window read back as zero",
        "nvz: complete",
        "nvz: the drive reports shutdown complete: safe to power off",
        "nvz: end",
        "[kernel] root exited",
        "all programs done, kernel still running",
    )
    boot("old data", zeroing, zeroed=True)
    # Run again over what is now zero: the same, since nothing is kept.
    again = content_digest(disk)
    text = boot_once(command, log, timeout)
    texts.append(f"===== the same stick again =====\n{text}")
    found = expect_lines(text, zeroing)
    if content_digest(disk) != again:
        found.append("THE DISK CHANGED the second time")
    problems.extend(f"again: {p}" for p in found)
    refused = lambda why: (  # noqa: E731
        why, "nvz: end", "[kernel] root exited", "all programs done, kernel still running",
        "nvz: the drive reports shutdown complete: safe to power off")
    boot("a label at the start of the window", refused("nvz: STOPPED: the window holds a formatted pool; nothing was written"),
         label_at=0)
    boot("a label at the end of the window", refused("nvz: STOPPED: the window holds a formatted pool; nothing was written"),
         label_at=layout.count - 8)
    boot("a partition table one block short",
         refused("nvz: the partition table does not say this is the window: the Nacre partition is not the window this build names"),
         partition=(window[0], window[1] - 1))
    boot("a partition table one block late",
         refused("nvz: the partition table does not say this is the window: the Nacre partition is not the window this build names"),
         partition=(window[0] + 1, window[1]))
    os.remove(disk)
    return "".join(texts), problems


def read_only_boot_of_pool(disk, log, timeout):
    """The read-only build on a disk that holds a pool: it is opened and not a
    byte of the disk changes. The test client's writes fail, as they must."""
    machine = nvme_machine("x86-nvme-readonly", "", write=False)
    with open(disk, "rb") as f:
        before = f.read()
    text = boot_once(on_disk(machine, disk), log, timeout)
    problems = [f"missing '{line}'" for line in (
        "nvme: READ-ONLY: this build has no write gate",
        "files: opened a pool of",
        "bound: a client could not derive the shutdown badge, its shutdown was refused, and so was its range request",
        "bound: seven writes outside what may be written were refused",
        "all programs done, kernel still running",
    ) if line not in text]
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    with open(disk, "rb") as f:
        if f.read() != before:
            problems.append("THE DISK CHANGED")
    return text, problems


def check_block(text, boot=1, nvme=False, layout=SMALL, reread=True, second=CHURN_SECOND):
    """One boot of the machine with a disk, the `boot`th of its pool."""
    opened = "serving" if boot == 1 else "opened"
    size = layout.kib
    # The root task names the driver that ended.
    restarted = "root: the storage driver (instance 0) ended" in text
    driver = nvme_lines(True, layout, restarted) if nvme else (
        "block: serving",
        "block: the queue interrupt is the device's message",
        "esp: the boot file is unchanged and the other copy is installed",
    )
    problems = expect_lines(text, driver + (
        "store: serving 2 partitions",
        f"files: {opened} a pool of {size} KiB on the data partition,",
        f"files: boot {boot} of this pool",
        "files: churn found " + ("none" if boot == 1 else f"{(boot - 1) * CHURN}"),
        f"files: durable {boot * CHURN}",
        # The second client, committing at the same time (group commit).
        "files: churn2 found " + ("none" if boot == 1 else f"{(boot - 1) * second}"),
        f"files: durable2 {boot * second}",
        "files: a block past the data partition was refused",
        f"files: opened a pool of {size} KiB on the data partition through the driver",
        *([f"files: read boot {boot} back from the data partition"] if reread else []),
        "bound: read the EFI boot sector after store was gone; a block past the partition was refused, and so was a range from elsewhere; store had refused a buffer larger than a session's",
        "bound: two sessions at once, neither saw the other's buffer",
        "bound: the ranges it holds are read-only: a write through the data partition's was refused",
        "bound: two sessions at once, neither saw the other's narrowed range",
        "bound: an open of a buffer smaller than it claimed was refused, and the driver served on",
        "bound: vectored: a list of two reads was served; eight hostile lists, three bad counts and a vectored write through a read-only range were refused, nothing moved",
        "[kernel] root exited",
        "all programs done, kernel still running",
    ))
    # Both starts of the file service serve the partition's kernel range
    # (docs/design-storage-perf.md S2): the first through the handoff.
    if text.count("files: a block past the data partition was refused") < 2:
        problems.append("the file service's first start did not serve the kernel range")
    if nvme and "esp: " in text:
        problems.append("the EFI updater ran")
    if ("files: formatted a blank partition" in text) != (boot == 1):
        problems.append("formatted a pool that was there" if boot > 1 else "did not format the blank partition")
    return problems


def durable(text, tag=""):
    """The highest commit the client (the second one, with `tag` "2") was
    answered for, as far as the log has whole lines; 0 for none."""
    return max((int(k) for k in re.findall(rf"^files: durable{tag} (\d+)\n", text, re.MULTILINE)), default=0)


ESP_DIFFER = "esp: the two FAT copies differ, as a power cut can leave them; nothing is updated"
ESP_DONE = "esp: the boot file is unchanged and the other copy is installed"


def fat_copies_differ(volume):
    """Whether the two copies of the FAT of the volume that begins with these
    bytes hold different entries (the first two are flags)."""
    sector, = struct.unpack_from("<H", volume, 11)
    reserved, copies = struct.unpack_from("<HB", volume, 14)
    sectors, = struct.unpack_from("<I", volume, 36)
    at, size = reserved * sector, sectors * sector
    if copies != 2 or not size:
        raise ValueError("not the test's FAT32 volume")
    return volume[at + 8:at + size] != volume[at + size + 8:at + 2 * size]


def run_crash(machine, name, log, timeout):
    """Boots `crash_machine`'s disk, kills QEMU once the client has been
    answered for a commit drawn from the seed, and boots it again: everything
    answered for must be there, and the pool must check clean on the host, both
    as the kill left it and after. `machine["kills"]` times."""
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    rng = random.Random(machine["seed"])
    texts, problems = [], []
    layout = machine.get("layout", SMALL)
    make_disk(disk, layout)
    outside = outside_gate(disk, layout)
    answered = 0
    answered_second = 0
    text = ""
    for n in range(1, machine["kills"] + 2):
        last = n > machine["kills"]
        step = f"boot {n}"
        found = None
        # What the kill left of the EFI partition: `esp` may refuse to update it
        # only if its FAT copies differ, and they may only if it was cut short.
        differ = False
        if not layout.huge:
            with open(disk, "rb") as f:
                f.seek(34 * 512)
                differ = fat_copies_differ(f.read(128 * 512))
        cut_short = n > 1 and ESP_DONE not in text
        if last:
            text = boot_once(command, log, timeout)
        else:
            text, found = boot_and_kill(command, log, timeout, rng)
        texts.append(f"===== {step}, seed {machine['seed']} =====\n{text}")
        wrong = expect_lines(text, [f"files: boot {n} of this pool"])
        if differ and not cut_short:
            wrong.append("the EFI partition's FAT copies differ, and no update was cut short")
        if ESP_DIFFER in text and not differ:
            wrong.append("`esp` says that the FAT copies differ, and they do not")
        if machine.get("nvme") and outside_gate(disk, layout) != outside:
            wrong.append("THE DISK CHANGED outside the gate")
        line = re.search(r"^files: churn found (\d+|none)$", text, re.MULTILINE)
        if not line:
            wrong.append("missing 'files: churn found'")
        else:
            held = 0 if line.group(1) == "none" else int(line.group(1))
            if held < answered:
                wrong.append(f"LOST: the pool holds commit {held} and the client was answered for {answered}")
            answered = max(durable(text), held)
            if not last and answered >= held + CHURN:
                wrong.append("the churn had ended: the kill was not among the writes")
        # The second client's commits are grouped with the first's: answered
        # for means durable for it as well.
        line = re.search(r"^files: churn2 found (\d+|none)$", text, re.MULTILINE)
        if not line:
            # A kill can land before the second client's thread has looked at
            # its file: nothing of it was answered then, which is all that is
            # asked. The boot that is let run to the end must show it.
            if last or durable(text, "2"):
                wrong.append("missing 'files: churn2 found'")
        else:
            held = 0 if line.group(1) == "none" else int(line.group(1))
            if held < answered_second:
                wrong.append(f"LOST: the pool holds commit {held} of the second client and it was answered for {answered_second}")
            answered_second = max(durable(text, "2"), held)
            # The last boot ends when the second client has made all of its
            # commits, answered: its churn finished, not cut off.
            if last and durable(text, "2") < held + CHURN_SECOND:
                wrong.append(f"the second client's churn did not finish: durable2 {durable(text, '2')}, found {held}")
        if found:
            wrong.append(found)
        if last:
            wrong += check_memory(text, machine["ram"]) + expect_lines(text, ["all programs done"])
        # A 20 GiB pool is not copied out to be checked on the host.
        wrong += [] if layout.huge else host_check(disk, n)
        problems.extend(f"{step}: {p}" for p in wrong)
        if wrong:
            break
    else:
        os.remove(disk)
    return "".join(texts), problems


# A kill that landed among a request: the client's step when it lost the
# session, or a commit that landed and was not answered.
MID_REQUEST = re.compile(r"^files: restart \d+: the session was lost in (?:atomic-)?(?:write|commit) |"
                         r"^files: restart \d+: in flight: landed, unanswered", re.MULTILINE)
RESTART_SWEEP = 3
# So many seeds more, one at a time, if no end of the driver has landed in a
# write yet: where an end lands is chance, and most land in a flush.
RESTART_SWEEP_MORE = 4
WRITES = {"a write", "half a batch"}


def run_restart(machine, name, log, timeout):
    """`restart_machine`'s disk booted with `RESTART_SWEEP` seeds in a row
    (the stale-session line: one): the root task ends the file service
    `machine["kills"]` times while the client commits, and starts it again each
    time. Across the sweep at least one kill must have landed among a request."""
    texts, problems, mid = [], [], 0
    driver_mid, driver_in = 0, []
    stale = machine["stale"]
    # A line that has to reach a write, by its check below.
    seeks_write = machine.get("driver") and not stale and not machine.get("stuck")
    for i in range(1 if stale or machine.get("stuck") else RESTART_SWEEP + (RESTART_SWEEP_MORE if seeks_write else 0)):
        if i >= RESTART_SWEEP and WRITES & set(driver_in):
            break
        seed = (machine["seed"] + i) & 0xffff_ffff
        text, found = run_restart_once(machine, name, log, timeout, seed)
        texts.append(text)
        problems += [f"seed {seed}: {p}" for p in found]
        mid += len(MID_REQUEST.findall(text))
        driver_mid += driver_kills_mid_request(text)
        driver_in += driver_kills_in(text)
        if found:
            break
    if machine.get("driver") and not machine.get("rewire") and not problems:
        # A client that keeps its session capability of the file service
        # across a restart of the driver, and calls through it. (With a rewire
        # the session is kept on purpose: the whole run is that test.)
        seed = (machine["seed"] + RESTART_SWEEP + RESTART_SWEEP_MORE) & 0xffff_ffff
        text, found = run_restart_once(dict(machine, stale=True), name, log, timeout, seed)
        texts.append(text)
        problems += [f"stale, seed {seed}: {p}" for p in found]
    if machine.get("rewire") == "on" and not problems:
        # Grouped, the end lands under the group's checkpoint (the whole group
        # is resolved by the pool); ungrouped, under a plain request (W2's
        # in-flight resolve). Each line must reach its own kind.
        under = {kind: sum(len(re.findall(rf"^files: the storage driver is gone under a {kind};", t, re.MULTILINE)) for t in texts)
                 for kind in ("request", "checkpoint")}
        need = "checkpoint" if machine.get("grouped", True) else "request"
        if under[need] == 0:
            problems.append(f"no end of the driver of the sweep landed under a {need} of the file service: the harness does not reach it")
        texts.append(f"===== ends of the driver under a request: {under['request']}, under a checkpoint: {under['checkpoint']} =====\n")
    elif not stale and not problems and mid == 0:
        problems.append("no kill of the sweep landed among a request: the harness does not reach them")
    if seeks_write and not problems and not WRITES & set(driver_in):
        problems.append(f"no end of the driver of the sweep landed in a write, only in: {', '.join(driver_in)}")
    return "".join(texts) + (f"===== {mid} kills among a request, {driver_mid} of the driver mid write or flush"
                             f" (in: {', '.join(driver_in) or 'none'}) =====\n"), problems


def run_restart_once(machine, name, log, timeout, seed):
    """One boot of `restart_machine`'s disk with `seed`. Everything the client
    was answered for must be on the pool afterwards, which the host checks
    too."""
    disk = os.path.join(OUT, name + "-disk.img")
    stick = os.path.join(OUT, machine["name"] + "-stick.img")
    stale = machine["stale"]
    stuck = machine.get("stuck", 0)
    kills = 1 if stale or stuck else machine["kills"]
    driver = machine.get("driver", False)
    nvme = machine.get("nvme", False)
    rewire = machine.get("rewire")
    options = (f"kill-seed={seed} service-kills={kills}" + (" restart-test=stale" if stale else "")
               + (" kill-target=driver" if driver else "")
               + (f" files-rewire={rewire or 'off'}" if driver else "")
               + ("" if machine.get("grouped", True) else " files-group=off")
               + (f" driver-stuck={stuck}" if stuck else ""))
    kernel = in_nvme_target(X86_KERNEL, "restart") if nvme else in_restart_target(X86_KERNEL)
    make_stick(kernel, stick, options=(options + "\n").encode())
    command = on_disk(machine, disk)
    make_disk(disk, SMALL)
    outside = outside_gate(disk, SMALL) if nvme else None
    text = boot_once(command, log, timeout)
    os.remove(stick)
    problems = check_block(text, 1, nvme=nvme, reread=False, second=CHURN_SECOND_SHORT)
    if nvme and outside_gate(disk, SMALL) != outside:
        problems.append("THE DISK CHANGED outside the gate")
    # The pool is opened by the second start and by each instance after it.
    opened = len(re.findall(r"^files: opened a pool of \d+ KiB on the data partition through the driver, ", text, re.MULTILINE))
    # A rewired service opens the pool again in place and starts only once.
    starts = 1 if rewire == "on" and not stale else kills + 1
    if opened != starts:
        problems.append(f"the service opened the pool {opened} times, wanted {starts}")
    what = "the storage driver" if driver else "the file service"
    ended = text.count(f"root: ended {what}, as the test asked")
    if stuck:
        # The driver ended itself, once; the root task ended nothing.
        line = ("nvme: the controller did not stop when told to; ending so that bus mastering is turned off" if nvme
                else "block: the device did not stop when told to; ending so that bus mastering is turned off")
        if text.count(line) != 1:
            problems.append(f"the stuck line was printed {text.count(line)} times, wanted 1")
        if text.count("root: the driver's end is armed") != 1:
            problems.append("the root task did not arm the driver's end exactly once")
        if ended != 0:
            problems.append(f"the root task ended {what} {ended} times, wanted none: the driver ended itself")
        if "root: the storage driver (instance 0) ended" not in text:
            problems.append("the root task did not see the driver's end")
        # The end comes after the churn began (the request asked for was inside it).
        if text.find(line) < text.find("files: restart churn found") or "files: restart churn found" not in text:
            problems.append("the driver ended itself before the churn began: the request number is too small")
    elif ended != kills:
        problems.append(f"the root task ended {what} {ended} times, wanted {kills}")
    if driver:
        problems += check_driver_restarts(text, kills, nvme, stale, rewire)
        # The root task ends the driver when it says a request is in flight
        # (a held one), so these land in the middle of a write or flush by
        # construction; at least one must have, whatever the host's speed.
        if not stale and not stuck and driver_kills_mid_request(text) < 1:
            problems.append("no end of the driver landed in the middle of a write or flush")
        # A batch goes to the device at once. That the driver asks to be ended with half
        # of one written does not depend on luck; where the ends land does.
        if not stale and not stuck and "drv: half" not in text:
            problems.append("the driver never held a batch with half of it written")
    if rewire == "on" and not stale:
        problems += check_rewires(text, kills)
    else:
        problems += [f"missing 'root: files restarted (instance {k}'" for k in range(2, kills + 2)
                     if f"root: files restarted (instance {k}," not in text]
        if "root: the file service was restarted" not in text or f"restarted {kills} times" not in text:
            problems.append(f"missing 'the file service was restarted {kills} times'")
    if rewire == "on" and not stale:
        problems += expect_lines(text, [f"files: rewire churn done: {kills} rewires, durable up to"] + [
            f"files: rewire {i}: SYNC of the old generation answered LOST" for i in range(1, kills + 1)])
    elif stale:
        problems += expect_lines(text, (
            "files: stale: a call through the old session capability answered",
            "files: stale: and again, with a new session open, it ",
            "files: stale: the new session committed",
            "files: stale: done",
        ))
    else:
        problems += expect_lines(text, [f"files: restart churn done: {kills} restarts, durable up to"] + [
            f"files: restart {i}: SYNC of the old generation answered LOST" for i in range(1, kills + 1)])
    # What the client was answered for is on the pool, checked on the host.
    top = durable(text)
    problems += check_memory(text, machine["ram"]) + expect_lines(text, ["all programs done"])
    problems += host_check(disk, 1)
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    cat = subprocess.run([NACRE_FS, "cat", image, "churn"], capture_output=True)
    os.remove(image)
    held = struct.unpack("<Q", cat.stdout[:8])[0] if cat.returncode == 0 and len(cat.stdout) >= 8 else None
    if held is None or held < top:
        problems.append(f"LOST: the pool's churn is {held} and the client was answered for {top}")
    if not problems:
        os.remove(disk)
    return f"===== {kills} service kills, seed {seed} =====\n" + text, problems


def run_driver_giveup(machine, name, log, timeout):
    """The NVMe driver ended once more than the policy restarts: it is given
    up on, the file service's clients get `GONE`, and the driver is started
    once more with no clients, to flush the drive and shut it down. Nothing
    answered durable may be lost, and nothing outside the gate may change."""
    disk = os.path.join(OUT, name + "-disk.img")
    stick = os.path.join(OUT, machine["name"] + "-stick.img")
    options = f"kill-seed={machine['seed']} kill-target=giveup files-rewire=off\n"
    make_stick(in_nvme_target(X86_KERNEL, "restart"), stick, options=options.encode())
    command = on_disk(machine, disk)
    make_disk(disk, SMALL)
    outside = outside_gate(disk, SMALL)
    text = boot_once(command, log, timeout)
    os.remove(stick)
    problems = []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    problems += [f"missing '{line}'" for line in (
        "root: the storage driver given up after 5 restarts (Limit)",
        # The client's calls were answered `GONE`, not left to wait.
        "files: WRONG, the restart client failed: could not open a session after the restart",
        "root: starting the NVMe driver once more, to flush and shut the drive down",
        "nvme: shutdown-only start: flushed, and the drive reports shutdown complete; of writes before this start it knows nothing",
        "all programs done, kernel still running",
    ) if line not in text]
    served = len(re.findall(r"^nvme: serving$", text, re.MULTILINE))
    if served != 6:
        problems.append(f"the driver served {served} times, wanted 6")
    # The guard runs in every serving instance; the start that only shuts down
    # serves nobody and writes nothing, so it does not read the tables.
    if text.count("nvme: partition table: both GPTs agree") != 6:
        problems.append("the guard did not run once in each serving instance")
    if "nvme: shut down: flushed" in text:
        problems.append("a serving instance was shut down after the give-up")
    if outside_gate(disk, SMALL) != outside:
        problems.append("THE DISK CHANGED outside the gate")
    problems += host_check(disk, 1)
    top = durable(text)
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    cat = subprocess.run([NACRE_FS, "cat", image, "churn"], capture_output=True)
    os.remove(image)
    held = struct.unpack("<Q", cat.stdout[:8])[0] if cat.returncode == 0 and len(cat.stdout) >= 8 else None
    if held is None or held < top:
        problems.append(f"LOST: the pool's churn is {held} and the client was answered for {top}")
    if not problems:
        os.remove(disk)
    return text, problems


def driver_kills_in(text):
    """What the storage driver was doing at each of its ends, for the report."""
    kinds = []
    for end in re.finditer(r"^root: the storage driver \(instance \d+\) ended", text, re.MULTILINE):
        last = re.findall(r"drv: (begin write|begin flush|half|done)", text[:end.start()])[-1:]
        kinds += [{"begin write": "a write", "begin flush": "a flush", "half": "half a batch"}.get(k, "nothing") for k in last]
    return kinds


def driver_kills_mid_request(text):
    """How many ends of the storage driver landed in the middle of a write or
    flush: the last traced line before the end is a `drv: begin` with no
    `drv: done` after it."""
    mid = 0
    for end in re.finditer(r"^root: the storage driver \(instance \d+\) ended", text, re.MULTILINE):
        before = text[:end.start()]
        if before.rfind("drv: begin") > before.rfind("drv: done"):
            mid += 1
    return mid


def check_rewires(text, kills):
    """What a run in which the file service is put on each new driver and keeps
    its sessions must show (docs/restart-w2.md): the root task rewired it once
    per driver, never restarted it; it re-opened the driver and flushed before
    the pool was opened again, once per end; the client never lost its session;
    and no request of a stale capability is answered."""
    problems = []
    problems += [f"missing 'root: files rewired (driver instance {k})'" for k in range(1, kills + 1)
                 if f"root: files rewired (driver instance {k})" not in text]
    for line in ("root: files restarted", "root: the file service did not take the new driver",
                 "root: the file service was restarted", "files: instance 2 "):
        if line in text:
            problems.append(f"saw '{line}': the service was restarted, not kept")
    problems += [f"missing 'files: reattached (driver instance {k}, generation'" for k in range(1, kills + 1)
                 if f"files: reattached (driver instance {k}, generation" not in text]
    flushed = text.count("files: flushed the device before the pool was opened again")
    if flushed != kills:
        problems.append(f"the service flushed before reopening {flushed} times, wanted {kills}")
    reattached = len(re.findall(r"^files: reattached \(driver instance \d+, generation", text, re.MULTILINE))
    if reattached != kills:
        problems.append(f"the service reattached {reattached} times, wanted {kills}")
    # The flush comes before the pool is opened again, in every rewire: the
    # line that says so precedes the line that says it reattached.
    order = [m.group(0) for m in re.finditer(r"^files: (?:flushed the device before the pool was opened again|reattached)", text, re.MULTILINE)]
    if order != ["files: flushed the device before the pool was opened again", "files: reattached"] * kills:
        problems.append("the flush and the reattach are not alternating, flush first")
    for line in ("the new driver takes no flush", "the old driver still answers", "the pool after the rewire is older",
                 "the new driver's range is refused", "the pool did not open on the new driver"):
        if line in text:
            problems.append(f"saw '{line}'")
    # The session of the client was kept: it reports each kept rewire and none lost.
    problems += [f"missing 'files: rewire {i}: kept, generation'" for i in range(1, kills + 1)
                 if f"files: rewire {i}: kept, generation" not in text]
    if "the session was lost" in text or "files: restart 1:" in text:
        problems.append("the client lost its session across a rewire")
    # Nothing is written to a driver that is gone, or before its answer: the
    # service says nothing of a request it could not answer.
    if "the storage driver did not come back in time" in text:
        problems.append("the service gave up waiting for the new driver")
    # A second client, on a session of its own, read all the while: its session
    # and handle were kept too, and it saw the pool opened again.
    seen = len(re.findall(r"^files: reader: the pool was opened again under the session \(\d+\)", text, re.MULTILINE))
    if seen < max(1, kills - 1):
        problems.append(f"the reader saw the pool opened again {seen} times, wanted at least {max(1, kills - 1)}")
    # Its reads went on: the count of reads at its last line is larger than at its first.
    reads = [int(m.group(1)) for m in re.finditer(r"^files: reader: .*, (\d+) reads$", text, re.MULTILINE)]
    if len(reads) >= 2 and reads != sorted(reads):
        problems.append("the reader's read count went back: its session was not kept")
    return problems


def check_driver_restarts(text, kills, nvme, stale, rewire=None):
    """What a run that ends the storage driver `kills` times must show
    (docs/restart-r5.md): each instance reaped with its function detached and
    no IOMMU fault, the file service flushing first and restarting with the
    driver, an old capability refused, and, for NVMe, the guard and the gate
    again in every instance and the shutdown at the last. With `rewire` "on"
    (docs/restart-w2.md) the file service is not restarted: `check_rewires`
    says what it shows instead; with "refuse" it is, after a refused rewire,
    and no old capability is probed."""
    problems = []
    driver = "nvme" if nvme else "block"
    problems += [f"missing 'root: driver restarted (instance {k})'" for k in range(1, kills + 1)
                 if f"root: driver restarted (instance {k})" not in text]
    problems += [f"missing 'root: the storage driver (instance {k}) ended'" for k in range(kills)
                 if f"root: the storage driver (instance {k}) ended" not in text]
    if f"root: the storage driver was restarted {kills} times" not in text:
        problems.append(f"missing 'the storage driver was restarted {kills} times'")
    reaped = re.findall(r"^root: driver instance \d+ reaped: the function is (\w+), (\d+) windows, (\d+) IOMMU faults on it$",
                        text, re.MULTILINE)
    if len(reaped) != kills:
        problems.append(f"{len(reaped)} driver instances reaped, wanted {kills}")
    problems += [f"a reaped driver left its function {state} with {windows} windows" for state, windows, _ in reaped
                 if state != "detached" or windows != "0"]
    problems += [f"IOMMU faults on the function: {faults}" for _, _, faults in reaped if faults != "0"]
    serving = len(re.findall(rf"^{driver}: serving$", text, re.MULTILINE))
    if serving != kills + 1:
        problems.append(f"the driver served {serving} times, wanted {kills + 1}")
    if rewire != "on":
        problems += [f"missing 'files: instance {k} flushed the device before it opened the pool'"
                     for k in range(2, kills + 2)
                     if f"files: instance {k} flushed the device before it opened the pool" not in text]
        problems += [f"missing 'root: files restarted (instance {k}, after the storage driver's end)'"
                     for k in range(2, kills + 2)
                     if f"root: files restarted (instance {k}, after the storage driver's end)" not in text]
    if rewire == "refuse":
        refused = text.count("root: the file service did not take the new driver; ending it, as the cascade does")
        if refused != kills:
            problems.append(f"the rewire was refused {refused} times, wanted {kills}")
    elif rewire != "on":
        refused = text.count("root: stale driver capability of the dead file service: refused")
        if refused != kills:
            problems.append(f"{refused} stale driver capabilities refused, wanted {kills}")
    if nvme:
        for line in ("nvme: partition table: both GPTs agree, and the one Nacre partition is the window",
                     f"nvme: write gate: serial {NVME_SERIAL}"):
            if text.count(line) != kills + 1:
                problems.append(f"'{line}' {text.count(line)} times, wanted {kills + 1}")
        shut = [m.start() for m in re.finditer(r"^nvme: shut down: flushed", text, re.MULTILINE)]
        last = text.rfind("nvme: serving")
        if len(shut) != 1 or shut[0] < last:
            problems.append("the shutdown did not reach the last instance, once, after it served")
        if "WRITE GATE WITHDRAWN" in text:
            problems.append("a write gate was withdrawn")
    return problems


def boot_and_kill(command, log, timeout, rng):
    """Boots `command`, waits for a number of durable commits drawn from `rng`,
    waits a few milliseconds more and sends SIGKILL."""
    wait = rng.randrange(1, CHURN * 3 // 4)
    pause = rng.random() / 50
    start = time.monotonic()
    problem = None
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            first = None
            while True:
                time.sleep(0.005)
                text = log_text(log)
                if first is None:
                    line = re.search(r"^files: churn found (\d+|none)\n", text, re.MULTILINE)
                    if line:
                        first = 0 if line.group(1) == "none" else int(line.group(1))
                if first is not None and durable(text) >= first + wait:
                    time.sleep(pause)
                    break
                if time.monotonic() - start >= timeout or process.poll() is not None \
                        or "all programs done" in text or PANIC.search(text):
                    problem = "never reached the commit to be killed at"
                    break
        finally:
            process.kill()
            process.wait()
    return log_text(log), problem


def check_refused(text, why, nvme=False):
    """A boot of a disk whose data partition must be left as it is."""
    updated = "nvme: serving" if nvme else "esp: the boot file is unchanged and the other copy is installed"
    problems = expect_lines(text, (
        why,
        "files: refusing the data partition",
        "files: the service serves nothing from this disk",
        updated,
        "[kernel] root exited",
        "all programs done, kernel still running",
    ))
    if "files: formatted" in text or "files: boot " in text:
        problems.append("the refused partition was used")
    return problems


def expect_lines(text, lines):
    problems = []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    problems += [f"missing '{line}'" for line in lines if line not in text]
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    return problems


def pool_partition(disk):
    with open(disk, "rb") as f:
        f.seek(POOL_FIRST * 512)
        return f.read(POOL_SECTORS * 512)


def write_pool_partition(disk, data):
    assert len(data) <= POOL_SECTORS * 512
    with open(disk, "r+b") as f:
        f.seek(POOL_FIRST * 512)
        f.write(data.ljust(POOL_SECTORS * 512, b"\0"))


def format_pool(disk):
    """An empty pool in the data partition of `disk`, made on the host: the
    kernel that writes an NVMe drive formats nothing."""
    image = disk + ".pool"
    if os.path.exists(image):
        os.remove(image)
    subprocess.run([NACRE_FS, "mkfs", image, str(POOL_SECTORS * 512 >> 20)], check=True, capture_output=True)
    with open(image, "rb") as f:
        write_pool_partition(disk, f.read())
    os.remove(image)


def host_check(disk, boot=None):
    """`nacre-fs check` on the pool partition of `disk`, on the host: an oracle
    that does not share the boot's way to the disk. With `boot`, the pool's
    boot counter must be that."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    problems = []
    checked = subprocess.run([NACRE_FS, "check", image], capture_output=True, text=True)
    if checked.returncode != 0:
        problems.append("nacre-fs check: " + (checked.stdout + checked.stderr).strip().replace("\n", "; "))
    if boot is not None:
        cat = subprocess.run([NACRE_FS, "cat", image, "boots"], capture_output=True)
        if cat.returncode != 0 or cat.stdout != struct.pack("<Q", boot):
            problems.append(f"nacre-fs reads a boot counter of {cat.stdout!r}, not {boot}")
    os.remove(image)
    return problems


def on_disk(machine, disk):
    """`machine`'s command with its test disk at `disk`, which keeps writes."""
    command = [a.replace(f"snapshot=on,file={DISK}", f"file={disk}") for a in machine["command"]]
    assert command != machine["command"]
    return command


def run_persist(machine, name, log, timeout):
    """The boots of `persist_machine`, on one scratch disk. Answers the text of
    every boot and what was wrong."""
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    texts, problems = [], []

    nvme = machine.get("nvme", False)

    def boot(step):
        outside = outside_gate(disk) if nvme else None
        text = boot_once(command, log, timeout)
        texts.append(f"===== {step} =====\n{text}")
        if nvme and outside_gate(disk) != outside:
            note(step, ["THE DISK CHANGED outside the gate"])
        return text

    def note(step, found):
        problems.extend(f"{step}: {p}" for p in found)

    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    for n in (1, 2):
        step = f"boot {n}"
        text = boot(step)
        note(step, check_block(text, n, nvme) + check_memory(text, machine["ram"]))
        note(step, host_check(disk, n))
    if nvme:
        step = "a read-only boot of the pool"
        text, found = read_only_boot_of_pool(disk, log, timeout)
        texts.append(f"===== {step} =====\n{text}")
        note(step, found)
    # What is not ours stays as it is, byte for byte.
    foreign = (
        ("a FAT volume", fat_esp(b"not ours")),
        ("random bytes", random.Random(1).randbytes(POOL_SECTORS * 512)),
    )
    for step, data in foreign:
        write_pool_partition(disk, data)
        before = pool_partition(disk)
        note(step, check_refused(boot(step), "a label block holds something that is not a Nacre label", nvme))
        if pool_partition(disk) != before:
            note(step, ["the partition was written"])
    # A blank partition of another type is not offered to anyone.
    with open(disk, "wb") as f:
        f.write(virtio_gpt(pool_type=BASIC_DATA_TYPE))
    step = "a blank partition of another type"
    note(step, check_refused(boot(step), "store: the disk has no partition of the Nacre pool type", nvme))
    if pool_partition(disk).count(0) != POOL_SECTORS * 512:
        note(step, ["the partition was written"])
    os.remove(disk)
    return "".join(texts), problems


# What is typed at the shell with a disk, boot by boot, on one disk that keeps
# what is written; QEMU is killed after each. As `SCRIPT`.
FILE_SCRIPTS = [
    [
        (["nacre shell; type help", "> "], "help\r"),
        (["write <file> <text>", "> "], "files\r"),
        (["nothing there", "> "], "show letter\r"),
        (["no such file or folder", "> "], "write letter dear  reader, 1\r"),
        (["wrote 16 bytes", "> "], "show letter\r"),
        (["dear  reader, 1\n", "> "], "write letter a second one\r"),
        (["wrote 13 bytes", "> "], "write other to be removed\r"),
        (["wrote 14 bytes", "> "], "write no/such/folder text\r"),
        (["no such file or folder", "> "], "files\r"),
        (["  letter  13 bytes", "  other  14 bytes", "> "], "remove other\r"),
        (["removed", "> "], "remove other\r"),
        (["no such file or folder", "> "], "show /\r"),
        (["argument missing", "> "], "run demo\r"),
        (["demo: type a line: "], "hello there\r"),
        (["demo: you typed: hello there", "> "], "write last before the power went\r"),
        # Killed as soon as this is answered: the writes have left the guest.
        (["wrote 22 bytes"], None),
    ],
    [
        (["nacre shell; type help", "> "], "files\r"),
        (["  last  22 bytes", "  letter  13 bytes", "> "], "show letter\r"),
        (["a second one\n", "> "], "show last\r"),
        (["before the power went\n", "> "], "show other\r"),
        (["no such file or folder", "> "], "remove letter\r"),
        (["removed"], None),
    ],
    [
        (["nacre shell; type help", "> "], "files\r"),
        (["  last  22 bytes", "> "], "show letter\r"),
        # `date` where there is no network (docs/design-tls.md 7): the clock is the shell's in every kernel.
        (["no such file or folder", "> "], "date\r"),
        (["set 0 time(s) since the system started", "not confirmed: ", "> "], "date set 2027-03-01 12:00:00\r"),
        (["it is now 2027-03-01 12:00:00 UTC", "> "], "date\r"),
        (["2027-03-01 12:0", "from set by hand; set 1 time(s)", "not confirmed: ", "> "], "help\r"),
        (["date set <day> <time>", "> "], None),
    ],
]
# On a disk whose partition is somebody else's.
NO_FILES_SCRIPT = [
    (["root: no file system; the shell starts without one", "nacre shell; type help", "> "], "files\r"),
    (["there is no file system", "> "], "run demo\r"),
    (["demo: type a line: "], "still here\r"),
    (["demo: you typed: still here", "> "], None),
]


# Root's places beside the shell with a disk, of its 64 (`check_places`): free
# once the shell has files.
# Two of them since 2026-12-31: the copy of the clock and the boot identifier's page that root keeps for the disk's file service.
SHELL_FREE = 39
# The fewest free up to then, and those, with a network card and without:
# `full` carries 17 images, and its fewest are at its console's start
# (docs/design-one-kernel.md 4.1), with a USB controller or none.
FULL_PLACES = ((27, SHELL_FREE), (29, SHELL_FREE))


def shell_files_machine():
    machine = dict(block_machine(), name="x86-full-shell-files", kernel="full", runner=run_shell_files,
                   places=FULL_PLACES,
                   note="types at the shell: files are written, and read after QEMU is killed; no card")
    machine["command"] = [a.replace(block_file(STICK), nvme_file(STICK, "full")) for a in machine["command"]]
    return machine


# The owner's laptop (docs/design-time.md 6): no network, the machine's clock in
# local time, a pool that can be written. QEMU's `-rtc base=` is what that clock
# shows; each boot starts from it again.
DATE_RTC = ("-rtc", "base=2027-03-01T14:00:00")
DATE_SCRIPTS = [
    (DATE_RTC, [
        # Nothing said yet: taken to be UTC, and doubted at the start.
        (["time: 2027-03-01 14:0", " UTC, not confirmed: zone not known: may be hours off (date)", "> "], "date\r"),
        (["from the battery clock (CMOS)", "keeps local time there", "> "], "date zone +02:00\r"),
        # The zone alone changes what is shown, not the time.
        (["date hardware local|utc", "it is 2027-03-01 16:0", " +02:00", "saved on the pool", "> "], "date hardware local\r"),
        (["it is 2027-03-01 14:0", " +02:00", "saved on the pool"], None),
    ]),
    # Started again: the right local time with nothing typed. A zone changed
    # while running, here to one west of Greenwich, moves what is shown only.
    (DATE_RTC, [
        (["nacre shell; type help", "> "], "date\r"),
        (["2027-03-01 14:0", " +02:00", "from the machine's clock, read by your settings; set 1 time(s)", "the zone and the setting you gave are not checked", "> "],
         "date zone -03:00\r"),
        (["the time itself was not changed", "it is 2027-03-01 09:0", " -03:00", "saved on the pool"], None),
    ]),
    # And the next start reads the machine's clock by it.
    (DATE_RTC, [
        (["nacre shell; type help", "> "], "date\r"),
        (["2027-03-01 14:0", " -03:00", "set 1 time(s)", "> "], "date set 2027-03-01 16:00:00\r"),
        (["it is now 2027-03-01 16:00:00 -03:00", "which reads the machine's clock by your zone and setting"], None),
    ]),
    # A clock that reads a year before the system's floor is none.
    (("-rtc", "base=2001-01-01"), [
        (["time: no clock; date set", "> "], "date\r"),
        (["no clock: this machine has none", "> "], None),
    ]),
]


def shell_date_machine():
    return dict(shell_files_machine(), name="x86-full-shell-date", runner=run_shell_date,
                note="types at the shell: the zone and a hardware clock in local time, kept across starts; no card")


def run_shell_date(machine, name, log, timeout):
    """The boots of `shell_date_machine`, on one disk; QEMU is killed after each."""
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    texts, problems = [], []
    for number, (clock, script) in enumerate(DATE_SCRIPTS, 1):
        with open(log, "wb") as out:
            process = subprocess.Popen(command + list(clock), stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
        texts.append(f"===== boot {number} =====\n{text}")
        found = [problem] if problem else []
        if PANIC.search(text):
            found.append(f"saw '{PANIC.search(text).group(0)}'")
        if "WRONG" in text:
            found.append("saw 'WRONG'")
        # Nothing is said of certificates where nothing fetches.
        if "certificates' dates" in text:
            found.append("a kernel with no network spoke of certificates")
        if number in (2, 3) and "time: 2027" in text:
            found.append("the start doubted a time the settings had set")
        found += check_memory(text, machine["ram"])
        problems.extend(f"boot {number}: {p}" for p in found)
    os.remove(disk)
    return "\n".join(texts), problems


def run_shell_files(machine, name, log, timeout):
    """The boots of `shell_files_machine`: the shell's commands on files, each
    boot ended by killing QEMU, and the host's own look at the disk after each."""
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    texts, problems = [], []

    def boot(step, script, wrong=0, free=SHELL_FREE):
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
        texts.append(f"===== {step} =====\n{text}")
        found = [problem] if problem else []
        if PANIC.search(text):
            found.append(f"saw '{PANIC.search(text).group(0)}'")
        if text.count("WRONG") != wrong:
            found.append(f"saw 'WRONG' {text.count('WRONG')} times, expected {wrong}")
        found += check_places(text, machine["places"][1][0], free)
        problems.extend(f"{step}: {p}" for p in found + check_memory(text, machine["ram"]))
        return text

    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    for n, script in enumerate(FILE_SCRIPTS, 1):
        boot(f"boot {n}", script)
        problems.extend(f"boot {n}: {p}" for p in host_check(disk))
    problems += [f"on the host: {p}" for p in host_reads(disk, "last", b"before the power went\n")]
    write_pool_partition(disk, fat_esp(b"not ours"))
    before = pool_partition(disk)
    boot("a partition that is not ours", NO_FILES_SCRIPT, free=None)
    if pool_partition(disk) != before:
        problems.append("a partition that is not ours was written")
    # No table at all: the storage manager ends, and the shell does not wait
    # for the deadline of one that hangs (90 s).
    blank = bytes(os.path.getsize(disk))
    with open(disk, "wb") as f:
        f.write(blank)
    began = time.monotonic()
    # The storage manager says that there is none.
    boot("a disk with no table", NO_FILES_SCRIPT, wrong=1, free=None)
    if time.monotonic() - began > 60:
        problems.append("a disk with no table held up the shell")
    with open(disk, "rb") as f:
        if f.read() != blank:
            problems.append("a disk with no table was written")
    os.remove(disk)
    return "\n".join(texts), problems


# The `posix` lines (docs/design-posix.md, stage 1): a program from a file.
# `startcheck` (user/src/bin/startcheck.rs) says what it was started with.
# How the kernel's build links a program (kernel/build.rs `PIE`).
POSIX_PIE = "\x1f".join(("-Crelocation-model=pic", "-Clink-arg=-pie", "-Clink-arg=--no-dynamic-linker",
                         "-Clink-arg=--apply-dynamic-relocs"))


def startcheck_elf(old_abi=False):
    """`startcheck` built on the host as a file of its own, for a disk.
    `old_abi`: one that asks the kernel for ABI 4.5 (`rt/src/lib.rs`)."""
    target_dir = os.path.join(ROOT, "target", "posix-old" if old_abi else "posix")
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS=POSIX_PIE)
    env.pop("RUSTFLAGS", None)
    env.pop("NACRE_TEST_OLD_ABI", None)
    if old_abi:
        env["NACRE_TEST_OLD_ABI"] = "1"
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "user", "--bin", "startcheck", "--target",
                    "x86_64-unknown-none", "--target-dir", target_dir], cwd=ROOT, check=True, env=env)
    with open(os.path.join(target_dir, "x86_64-unknown-none", "release", "startcheck"), "rb") as f:
        return f.read()


def std_hello_elf():
    """`std_hello_built`, built once however many boots ask at once."""
    with STD_HELLO:
        return std_hello_built()


STD_HELLO = threading.Lock()


@functools.cache
def std_hello_built():
    """rust-std/hello, built with `std` for Nacre by the release it pins
    (scripts/rust-std.py, docs/plan-rust-std.md)."""
    made = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "rust-std.py"), "build"], cwd=ROOT,
                          check=True, stdout=subprocess.PIPE, text=True).stdout.split()[-1]
    with open(made, "rb") as f:
        return f.read()


@functools.cache
def translate_elf():
    """rust-std/translate, built with `std` for Nacre (scripts/rust-std.py)."""
    with STD_HELLO:
        made = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "rust-std.py"), "build",
                               os.path.join(ROOT, "rust-std", "translate")],
                              cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True).stdout.split()[-1]
        with open(made, "rb") as f:
            return f.read()


_translate_spec = importlib.util.spec_from_file_location("translate_inputs", os.path.join(ROOT, "scripts", "translate_inputs.py"))
translate_components = importlib.util.module_from_spec(_translate_spec)
_translate_spec.loader.exec_module(translate_components)

# The components `x86-full-translate` compiles: the name on the stick, the file scripts/wasm-build.sh leaves, and what the
# compiler tool on Linux made of it, in W1_DIR.
TRANSLATED = (("CLI.WSM", "w2-guest-cli.wasm", "cli.cwasm"), ("PROBE.WSM", "w1_guest_probe.wasm", "probe.cwasm"))


@functools.cache
def translate_inputs():
    """{name on the stick: (the component, what Linux made of it)}: two that scripts/wasm-build.sh builds, and those
    scripts/translate_inputs.py makes, compiled here by the compiler tool wasm-build.sh built."""
    folder = os.environ.get("W1_DIR")
    if not folder:
        raise OSError("W1_DIR is not set: the part that runs this machine builds its programs with scripts/wasm-build.sh")
    guests = os.path.join(ROOT, "wasm-guests", "target", "wasm32-wasip3", "release")
    tool = os.path.join(ROOT, "wasm-tools", "target", "release", "nacre-wasm-compile")
    found = {}
    for name, source, compiled in TRANSLATED:
        with open(os.path.join(guests, source), "rb") as f, open(os.path.join(folder, compiled), "rb") as g:
            found[name] = (f.read(), g.read())
    with tempfile.TemporaryDirectory() as made:
        for name, make in translate_components.MADE.items():
            wasm = make()
            source, out = os.path.join(made, name), os.path.join(made, name + ".cwasm")
            with open(source, "wb") as f:
                f.write(wasm)
            subprocess.run([tool, source, out], check=True, stdout=subprocess.DEVNULL)
            with open(out, "rb") as f:
                found[name] = (wasm, f.read())
    return found


# The inputs of `x86-full-translate` that are not to be compiled.
TRANSLATE_REFUSED = ("MEBI.WSM", "DEEPB.WSM", "DEEPV.WSM")


def translate_case(elf):
    """`translate` of files of the pool, into files of the pool: they are byte for byte what the compiler tool on Linux
    makes (run_posix reads them on the host), one of them is then run, and what is said of bad input, of a missing handle
    and of too little memory."""
    with open(os.path.join(os.environ["W1_DIR"], "wasm-run"), "rb") as f:
        runner = f.read()
    inputs = translate_inputs()
    files = {"bin/translate": elf, "bin/wasm-run": runner, "in/BROKEN.WSM": translate_components.broken(), "out/keep": b"kept\n"}
    files.update({f"in/{name}": wasm for name, (wasm, _) in inputs.items()})
    steps = []

    def run(typed, said):
        steps.append((typed + "\r", said + ["> "]))

    def translate(name, memory, code, said, then=(), out=None):
        # The program's lines, then the shell's: how it ended, and what became of the output.
        run(f"run --mem {memory} --input /in/{name} --output /out/{out or name} /bin/translate",
            said + [f"translate exited with code {code}", *then])

    def same(name):
        wasm, compiled = inputs[name]
        translate(name, "48M", 0, [f"translate: {len(wasm)} bytes -> {len(compiled)} bytes"],
                  [f"translate: wrote {len(compiled)} bytes to /out/{name} (made)"])

    # The largest comes only to be refused, and the two deep ones need more than the shell has.
    for name in inputs:
        if name not in TRANSLATE_REFUSED:
            same(name)
    run("run /out/CLI.WSM exit 7", ["cli: argument 2: [7]", "CLI.WSM exited with code 7"])
    translate("BROKEN.WSM", "48M", 2, ["translate: the input cannot be compiled:"],
              ["translate: nothing was written to /out/BROKEN.WSM"])
    run("run --mem 48M /bin/translate", ["translate: no input was handed over", "translate exited with code 2"])
    run("run --mem 48M --input /in/CLI.WSM /bin/translate", ["translate: no output was handed over", "translate exited with code 2"])
    translate("MEBI.WSM", "16M", 2, ["translate: too little memory for an input of"])
    # Memory that runs out in the middle is said, and nothing is written.
    for name in ("DEEPB.WSM", "DEEPV.WSM"):
        translate(name, "48M", 2, ["translate: the memory ran out before the work was done"],
                  [f"translate: nothing was written to /out/{name}"])
    # Last: onto a file that is there and good, which stays as it was (run_posix reads it).
    translate("BROKEN.WSM", "48M", 2, ["translate: the input cannot be compiled:"],
              ["translate: nothing was written to /out/CLI.WSM"], out="CLI.WSM")
    script, expected = [], ["nacre shell; type help", "> "]
    for typed, said in steps:
        script.append((expected, typed))
        expected = said
    script.append((expected, None))
    return files, script


def lua_elf():
    """Lua built from posix/: C by the pinned clang (scripts/posix-toolchain.py),
    linked with the floating-point check done on what was made."""
    if not os.environ.get("NACRE_CLANG"):
        raise SystemExit("NACRE_CLANG names the clang for posix/: see scripts/posix-toolchain.py")
    target_dir = os.path.join(ROOT, "target", "posix-c")
    env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS=POSIX_PIE)
    env.pop("RUSTFLAGS", None)
    # Cargo says where the build script left its objects.
    said = subprocess.run(["cargo", "build", "--locked", "-q", "--release", "-p", "nacre-lua", "--target", "x86_64-unknown-none",
                           "--target-dir", target_dir, "--message-format=json-render-diagnostics"],
                          cwd=os.path.join(ROOT, "posix"), check=True, env=env, stdout=subprocess.PIPE, text=True).stdout
    out_dirs = [message["out_dir"] for message in map(json.loads, said.splitlines())
                if message["reason"] == "build-script-executed" and "nacre-lua" in message["package_id"]]
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "posix-float.py"), out_dirs[0]], check=True)
    with open(os.path.join(target_dir, "x86_64-unknown-none", "release", "lua"), "rb") as f:
        elf = f.read()
    # What refuses a C program in a kernel image goes by this.
    if C_PROGRAM_MARK not in elf:
        raise SystemExit("lua is linked without the mark of a C program (posix/c/user-c.ld)")
    return elf


def plugin_so(name):
    """posix/plugin/NAME.c built as a shared library (docs/design-shared-libraries.md, stage 1): by the pinned
    clang, linked by the toolchain's own lld."""
    clang = os.environ.get("NACRE_CLANG")
    if not clang:
        raise SystemExit("NACRE_CLANG names the clang for posix/: see scripts/posix-toolchain.py")
    posix = os.path.join(ROOT, "posix")
    built = os.path.join(ROOT, "target", "posix-plugin")
    os.makedirs(built, exist_ok=True)
    object_file, library = os.path.join(built, name + ".o"), os.path.join(built, name + ".so")
    subprocess.run([clang, "--target=x86_64-unknown-none-elf", "-ffreestanding", "-nostdlibinc", "-fPIC", "-O2",
                    "-fno-stack-protector", "-fno-asynchronous-unwind-tables", "-fno-direct-access-external-data",
                    "-I", os.path.join(posix, "c"), "-isystem", os.path.join(posix, "third_party/picolibc/libc/include"),
                    "-I", os.path.join(posix, "third_party/lua/src"), "-c", os.path.join(posix, "plugin", name + ".c"),
                    "-o", object_file], check=True)
    said = lambda *args: subprocess.run(["rustc", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout
    host = next(line.split()[1] for line in said("-vV").splitlines() if line.startswith("host:"))
    lld = os.path.join(said("--print", "sysroot").strip(), "lib", "rustlib", host, "bin", "gcc-ld", "ld.lld")
    subprocess.run([lld, "-shared", "-z", "now", "-z", "relro", "-z", "noexecstack", "-z", "text", "--hash-style=sysv",
                    object_file, "-o", library], check=True)
    with open(library, "rb") as f:
        return f.read()


def write_and_execute(elf):
    """`elf` with its code segment writable too, which the loader refuses."""
    out = bytearray(elf)
    at, count = struct.unpack_from("<Q", out, 32)[0], struct.unpack_from("<H", out, 56)[0]
    changed = 0
    for i in range(count):
        kind, flags = struct.unpack_from("<II", out, at + 56 * i)
        if kind == 1 and flags & 1:  # PT_LOAD, PF_X
            struct.pack_into("<I", out, at + 56 * i + 4, flags | 2)
            changed += 1
    assert changed, "no code segment"
    return bytes(out)


def far_apart():
    """A position independent x86-64 file of two small segments 70 GiB apart:
    one that could not be moved, and so is refused."""
    base = 0x4000_0000_0000
    header = b"\x7fELF\x02\x01\x01" + bytes(9)
    header += struct.pack("<HHIQQQIHHHHHH", 3, 62, 1, base, 64, 0, 0, 64, 56, 2, 0, 0, 0)
    for flags, offset, address in ((5, 0x1000, base), (6, 0x2000, base + (70 << 30))):
        header += struct.pack("<IIQQQQQQ", 1, flags, offset, address, address, 16, 4096, 4096)
    return header.ljust(0x2010, b"\0")


def not_movable(elf):
    """`elf` said to be linked for its addresses alone (`ET_EXEC`)."""
    return elf[:16] + struct.pack("<H", 2) + elf[18:]


def posix_pool(disk, files):
    """A pool holding `files` (path: bytes) in the data partition of `disk`,
    made on the host by `nacre-fs`."""
    image = disk + ".pool"
    source = disk + ".source"
    if os.path.exists(image):
        os.remove(image)
    subprocess.run([NACRE_FS, "mkfs", image, str(POOL_SECTORS * 512 >> 20)], check=True, capture_output=True)
    for path, data in files.items():
        with open(source, "wb") as f:
            f.write(data)
        subprocess.run([NACRE_FS, "put", image, path, source], check=True, capture_output=True)
    with open(image, "rb") as f:
        write_pool_partition(disk, f.read())
    os.remove(image)
    if files:
        os.remove(source)


def posix_said(number, name, code):
    # Whole: `code 1` is not `code 126`, nor `7 check` `17 check`.
    return Whole(f"{number} {name} exited with code {code}")


def posix_run_case(elf):
    """Arguments, the exit code and `--mem`."""
    script = [
        (["nacre shell; type help", "> "], "help\r"),
        (["start a program from a file", "> "], 'run /bin/check exit 7 "two words"\r'),
        (["argument 0: [/bin/check]", "argument 1: [exit]", "argument 2: [7]", "argument 3: [two words]",
          "0 variables", "handle console at 0", "handle budget at 31", posix_said(1, "check", 7), "> "],
         "run /bin/check\r"),
        ([posix_said(2, "check", 0), "> "], "run /bin/check heap 4096\r"),
        (["4096 KiB: no memory", posix_said(3, "check", 1), "> "], "run --mem 8M /bin/check heap 4096\r"),
        (["4096 KiB: got", posix_said(4, "check", 0), "> "], "run --mem 16M /bin/check\r"),
        (["no room to start it", "> "], "run --mem 64K /bin/check\r"),
        (["too little memory", "> "], "run /bin/check panic\r"),
        (["asked to panic", "5 check ended without an exit code", "> "], "run /bin/check code-then-fault 9\r"),
        # One that faulted is spoken of by the fault: no code of its is said.
        (["check crashed: write of", "> "], "run --mem 8M /bin/check wait\r"),
        # Ctrl-] takes the console back; a second program runs beside it.
        (["startcheck: waiting"], "\x1d"),
        (["console taken back: 7 is still running", "> "], "run /bin/check exit 3\r"),
        ([posix_said(8, "check", 3), "> "], "end 7\r"),
        (["ended 7", "> "], "run /bin/check print\r"),
        (["startcheck: print Some(NoCapability), write Some(Invalid)", posix_said(9, "check", 0), "> "], "run /bin/old\r"),
        # One left from before ABI 5.0 says why it does not start.
        (["abi mismatch: kernel 6.1, program needs 4.5+", "10 old ended at its start; it may be built for another kernel version", "> "], "off\r"),
        ([OFF_SAFE, "> "], "run /bin/check\r"),
        ([OFF_FILES, "> "], None),
    ]
    return {"bin/check": elf, "bin/old": startcheck_elf(old_abi=True)}, script


def posix_denied_case(elf):
    """What the program was not given is not there."""
    script = [
        (["nacre shell; type help", "> "], "run /check reach\r"),
        (["holds places 0 31\n", "files: not there", "network: not there", posix_said(1, "check", 0), "> "],
         "run /check write-block\r"),
        (["writing the start block", "check crashed: write of", "> "], "run /check exit 4\r"),
        ([posix_said(3, "check", 4), "> "], None),
    ]
    return {"check": elf}, script


def posix_damaged_case(elf):
    """Files that are no program, or a damaged one: each is refused, in words,
    and the shell goes on."""
    files = {"check": elf, "text": b"not a program at all\n" * 8, "half": elf[:len(elf) // 2],
             "wx": write_and_execute(elf), "head": elf[:40], "empty": b"", "dir/x": b"x", "exec": not_movable(elf),
             "far": far_apart()}
    # Each command waits for the answer to the one before it.
    names = ["text", "half", "wx", "head", "exec", "far", "empty", "dir", "nothing", "check exit 5"]
    answers = ["not a program: ", "not a program: ", "not a program: ", "not a program: ",
               "not a program: ", "its segments are too far apart", "not a program: the file is empty", "that is not a file", "no such file or folder",
               posix_said(1, "check", 5)]
    script = [(["nacre shell; type help", "> "], f"run /{names[0]}\r")]
    script += [([answer, "> "], f"run /{name}\r") for answer, name in zip(answers, names[1:])]
    script.append(([answers[-1], "> "], None))
    return files, script


def std_hello_case(elf):
    """A program built with `std`: its arguments, the heap, what it prints,
    its exit code, a panic, and what says it is not there."""
    script = [
        (["nacre shell; type help", "> "], 'run /bin/hello 7 "two words"\r'),
        (["hello from std: 3 arguments", "argument 0: [/bin/hello]", "argument 1: [7]", "argument 2: [two words]",
          "exiting with 7", posix_said(1, "hello", 7), "> "], "run /bin/hello\r"),
        (["hello from std: 1 arguments", 'counted: [("one", 1), ("three", 3), ("two", 2)]',
          "on the error stream: nacre", "10 ms passed, never backwards: true", "a file: Err(Unsupported)", "a thread: Err(Unsupported)",
          "a connection: Err(Unsupported)", "input: Err(Unsupported)", "the last line has no end of its own",
          posix_said(2, "hello", 0), "> "], "run /bin/hello grow\r"),
        # What a program gets when nothing is said does not hold it: `std` says so and ends.
        (["memory allocation of", "hello crashed", "> "], "run --mem 12M /bin/hello grow\r"),
        (["grown: 29360128", posix_said(4, "hello", 0), "> "], "run --mem 12M /bin/hello fill\r"),
        (["filled: 1273080", posix_said(5, "hello", 0), "> "], "run /bin/hello panic\r"),
        (["asked to panic", "hello crashed", "> "], None),
    ]
    return {"bin/hello": elf}, script


# What x86-full-posix-lua runs: arithmetic that goes through the C's maths, a
# file it was handed, one it was not, and its own exit code.
LUA_SCRIPT = b"""local n = tonumber(arg[1])
print(string.format("sums: %.1f %d %.3f %.3f", 2 ^ n, math.floor(3.7), math.sqrt(2), math.sin(1)))
print("float: " .. tostring(7 / 2) .. " " .. tostring(10 // 3) .. " " .. tostring(1e300 * 1e10))
for line in io.lines("/words") do print("word: " .. line) end
local f, why = io.open("/secret")
print("secret: " .. tostring(f) .. " " .. tostring(why))
print("write: " .. tostring((io.open("/words", "w"))))
-- Lua's own limit on recursion through C is what stops this, not the stack.
local function deep() return (("x"):gsub("x", function() return deep() end)) end
local ok, why = pcall(deep)
print("deep: " .. tostring(ok) .. " " .. tostring(why):match("C stack overflow"))
-- `clock` is elapsed time, so a wait on it ends.
local from = os.clock()
while os.clock() - from < 0.05 do end
print("waited: " .. tostring(os.clock() - from < 60 and from < 60))
-- There is no time of day, and no date is made up.
print("now: " .. tostring((pcall(os.date))) .. " " .. tostring((pcall(os.time))))
print("epoch: " .. os.date("!%Y", 0))
os.exit(n)
"""


def posix_lua_case(elf):
    """Lua, read from the pool, runs a script handed to it."""
    script = [
        # In the 2 MiB a program gets when nothing is said.
        (["nacre shell; type help", "> "], "run --read /hello.lua --read /words /bin/lua /hello.lua 7\r"),
        (["sums: 128.0 3 1.414 0.841", "float: 3.5 3 inf", "word: alpha", "word: beta", "secret: nil /secret:",
          "write: nil", "deep: false C stack overflow", "waited: true", "now: false false", "epoch: 1970",
          posix_said(1, "lua", 7), "> "], "run /bin/lua /hello.lua\r"),
        # An argument is text and grants nothing: not handed, the script is not there.
        (["cannot open /hello.lua", posix_said(2, "lua", 1), "> "], None),
    ]
    return {"bin/lua": elf, "hello.lua": LUA_SCRIPT, "words": b"alpha\nbeta\n", "secret": b"no\n",
            "bench.lua": BENCH_SCRIPT, **{f"many/a-file-with-a-name-of-some-length-{n:03}": b"" for n in range(BENCH_FILES)}}, script


# The long output by which the console's two ways of taking text are compared
# (docs/design-console-stream.md): short prints from Lua, and a list of the
# shell's own.
BENCH_LINES = 3000
BENCH_FILES = 300
BENCH_SCRIPT = b"for i = 1, %d do print(\"line \" .. i) end\nprint(\"bench done\")\n" % BENCH_LINES


def console_bench(process, log, timeout):
    """Times the long outputs and takes the console's counts before and after
    each; returns (the lines to report, the problem or None)."""
    def text():
        return log_text(log).replace("\0", "")

    def run(typed, end):
        """Types `typed` and waits for `end` and a prompt; the seconds it took
        and what was said."""
        mark, start = len(text()), time.monotonic()
        process.stdin.write(typed.encode())
        process.stdin.flush()
        while True:
            said = text()[mark:]
            at = said.find(end)
            if at >= 0 and "> " in said[at:]:
                return time.monotonic() - start, said
            if process.poll() is not None or time.monotonic() - start > timeout:
                raise OSError(f"no '{end}' after {typed!r}")
            time.sleep(0.01)

    def counts():
        _, said = run("stats\r", "console: interrupts:")
        found = re.findall(r"console: (.*(?:messages|batches).*)", said)
        return [int(n) for line in found for n in re.findall(r"\d+", line)]

    report = []
    try:
        for name, typed, end, last in [
            ("lua", "run --read /bench.lua /bin/lua /bench.lua\r", "exited with code 0", f"line {BENCH_LINES}\n"),
            ("list", "files /many\r", f"length-{BENCH_FILES - 1:03}", f"length-{BENCH_FILES - 1:03}"),
        ]:
            before = counts()
            seconds, said = run(typed, end)
            after = counts()
            if last not in said:
                return report, f"the {name} run lost output"
            if name == "lua" and [f"line {n}\n" in said for n in range(1, BENCH_LINES + 1)].count(False):
                return report, "lines of the lua run are missing"
            report.append(f"bench: {name}: {seconds:.2f} s, counts {[b - a for a, b in zip(before, after)]}")
    except OSError as error:
        return report, str(error)
    return report, None


# The `lib` lines (docs/design-shared-libraries.md, stage 1): Lua and a module in C, a shared library that
# `run --lib` hands it.
PLUGIN_SCRIPT = b"""local open, why = package.loadlib("/lib/vector.so", "luaopen_vector")
if not open then print("not loaded: " .. why) os.exit(2) end
local vector = open()
local length, word = vector.norm(3, 4)
print(string.format("norm: %.1f %s", length, word))
local started, range = vector.state()
print("started: " .. started .. " errno: " .. tostring(range))
print("absent: " .. select(2, package.loadlib("/lib/vector.so", "luaopen_absent")))
"""


def lib_plugin_case(elf):
    """Lua loads a C module it was handed, at a random address each time: from the pool, and then from a USB
    stick, by the stick's name."""
    run = "run --lib /lib/vector.so --read /plugin.lua /bin/lua /plugin.lua\r"
    said = ["norm: 5.0 longer", "started: 1 errno: true", "absent: luaopen_absent is not in that library"]
    script = [
        (["nacre shell; type help", "> "], run),
        (said + [posix_said(1, "lua", 0), "> "], run),
        (said + [posix_said(2, "lua", 0), "> "], "run --lib VOLUME-0000:vector.so --read /plugin.lua /bin/lua /plugin.lua\r"),
        (said + [posix_said(3, "lua", 0), "> "], None),
    ]
    return {"bin/lua": elf, "lib/vector.so": plugin_so("vector"), "plugin.lua": PLUGIN_SCRIPT}, script


def lib_refused_case(elf):
    """What was not handed is not found, and what cannot be joined is not started. A `run` that fails keeps
    nothing of the library it had read: the next finds its place."""
    good = "run --lib /lib/vector.so --read /plugin.lua /bin/lua /plugin.lua\r"
    typo = "run --lib /lib/vector.so /typo\r"
    ran = lambda number: ["norm: 5.0 longer", posix_said(number, "lua", 0), "> "]
    script = [
        (["nacre shell; type help", "> "], "run --read /plugin.lua /bin/lua /plugin.lua\r"),
        (["not loaded: vector.so was not handed to this program; run --lib FILE", posix_said(1, "lua", 2), "> "],
         "run --lib /lib/missing.so /bin/lua /plugin.lua\r"),
        (["missing.so needs the function deflateInit2_, which lua does not have", "> "],
         "run --lib /plugin.lua /bin/lua /plugin.lua\r"),
        (["plugin.lua is not a library that can be loaded", "> "], "run --lib /lib/vector.so /bin/check\r"),
        (["check takes no libraries", "> "], "run --lib /lib/vector.so --lib /lib/vector.so /bin/lua\r"),
        (["two of the libraries have one name", "> "], typo),
        (["no such file or folder", "> "], good),
        (ran(2), typo),
        (["no such file or folder", "> "], good),
        # The second library is the one that is not there.
        (ran(3), "run --lib /lib/vector.so --lib /lib/absent.so /bin/lua\r"),
        (["no such file or folder", "> "], good),
        (ran(4), "run /bin/check exit 3\r"),
        # Nothing was made for those that were refused.
        ([posix_said(5, "check", 3), "> "], None),
    ]
    return {"bin/lua": elf, "bin/check": startcheck_elf(), "lib/vector.so": plugin_so("vector"),
            "lib/missing.so": plugin_so("missing"), "plugin.lua": PLUGIN_SCRIPT}, script


# What a program with a policy finds (docs/design-policy-file.md): what the policy gives, and nothing beside it.
POLICY_SCRIPT = b"""local function open(path, mode)
  local file = io.open(path, mode)
  if not file then return "not there" end
  if mode == "w" then file:write("made") file:close() return "written" end
  local line = file:read("l")
  file:close()
  return line
end
print("src: " .. open("/src/a", "r"))
print("src to change: " .. open("/src/a", "w"))
print("out: " .. open("/out/made", "w"))
print("policy: " .. open("/etc/tool.toml", "r") .. ", to change: " .. open("/etc/tool.toml", "w"))
print("library: " .. tostring(package.loadlib("/lib/vector.so", "luaopen_vector") ~= nil))
os.exit(7)
"""
POLICY_REST = "[determinism]\nenabled = false\n[signature]\nrequired = false\n"


def lib_policy_case(elf):
    """`run --policy` and `inspect --policy`. The answers that start nothing come first: the one program that does start is
    number 1. A `y` typed before the question is none, and is no command either."""
    policy = ("[permissions]\nfs.read = [\"/etc/../src\", \"${script}\"]\nfs.write = [\"${plugin_dir}/../out\"]\n"
              "[limits]\nmemory = \"8MiB\"\n[nacre]\nspace = \"1MiB\"\nlibs = [\"/lib/vector.so\"]\n" + POLICY_REST)
    files = {"bin/lua": elf, "lib/vector.so": plugin_so("vector"), "policy.lua": POLICY_SCRIPT, "src/a": b"from src\n",
             "out/first": b"", "etc/tool.toml": policy.encode(),
             "etc/self.toml": ("[permissions]\nfs.write = [\"${where}\"]\n" + POLICY_REST).encode(),
             "etc/bad.toml": ("[permissions]\nfs.raed = [\"/src\"]\n" + POLICY_REST).encode(),
             "etc/large.toml": b"#" * 65537,
             "etc/library.toml": ("[permissions]\nfs.write = [\"/lib\"]\n[nacre]\nlibs = [\"/lib/vector.so\"]\n" + POLICY_REST).encode(),
             # One name in the pool and on the stick: which it is has to be shown.
             "vector.so": plugin_so("vector"),
             "etc/stick.toml": ("[nacre]\nlibs = [\"/vector.so\"]\n" + POLICY_REST).encode()}
    # A list of two screens, whatever the size of the terminal.
    deep = ["/".join([letter * 250] * 3) for letter in "abc"]
    files.update({path + "/file": b"" for path in deep})
    files["etc/long.toml"] = (f"[permissions]\nfs.read = {json.dumps(['/' + path for path in deep])}\n" + POLICY_REST).encode()
    words = "--policy /etc/tool.toml --var script=/policy.lua /bin/../bin/lua /policy.lua\r"
    shown = ["/bin/lua may", "read             /src\n", "read             /policy.lua\n", "read and change  /out\n", "library          /lib/vector.so\n",
             "store            1 MiB at most", "memory           8 MiB\n", "console          this one", "clock            time since the start (every program can read it)",
             "not              date and time, random numbers, network"]
    question = shown + ["start it? y/n "]
    own = lambda where, policy="/etc/self.toml": f"run --policy {policy} --var where={where} /bin/lua\r"
    pool = lambda log: re.findall(r"([A-Z]+-[0-9A-F]{4}) +Nacre pool", log)[-1]
    named = lambda path: lambda log: own(pool(log) + ":" + path)
    long = "run --policy /etc/long.toml /bin/lua\r"
    more = "-- Enter for more, q and Enter to stop -- "
    itself, program = "the program could change the policy file itself", "the program could change the program itself"
    script = [
        (["nacre shell; type help", "> "], "inspect " + words),
        (shown + ["> "], "run " + words + "y\ry"),
        (question, "\r"),
        (["not started", "> "], "run " + words),
        (question, "\x03"),
        (["not started", "> "], "run " + words),
        (question, "\x04"),
        (["not started", "> "], "run " + words),
        # Its last part, as the console gives it, is a `y` alone.
        (question, "n" * 24 + "y\r"),
        (["not started", "> "], own("/etc")),
        ([itself, "> "], own("/bin/../etc/./self.toml")),
        ([itself, "> "], own("/bin")),
        ([program, "> "], own("/bin/lua")),
        ([program, "> "], "volumes\r"),
        (["Nacre pool", "> "], named("etc")),
        ([itself, "> "], named("x/../bin")),
        ([program, "> "], lambda log: f"alias mine {pool(log)}\r"),
        (["> "], own("mine:etc")),
        ([itself, "> "], "run --policy /etc/library.toml /bin/lua\r"),
        (["the program could change one of its libraries", "> "], "inspect --policy /etc/stick.toml /bin/lua\r"),
        (["library          /vector.so\n", "> "], "default VOLUME-0000\r"),
        # A library with no volume's name is now the stick's.
        (["paths with no name are on VOLUME-0000", "> "], "inspect --policy mine:etc/stick.toml mine:bin/lua\r"),
        (["/bin/lua may", "library          VOLUME-0000:vector.so\n", "> "], "default\r"),
        (["paths with no name are on the pool", "> "], long),
        (["/bin/lua may", more], "q\r"),
        (["not started", "> "], long),
        # What is typed at one question is no answer to the next.
        ([more], "\ry\r"),
        (["not              date and time", "start it? y/n "], "\x03"),
        (["not started", "> "], "run --policy /etc/tool.toml --var script=/a --var other=/b /bin/lua\r"),
        (["--var gives a variable that the policy does not use: other", "> "], own("/.nacre")),
        (["what is in .nacre is the shell's", "> "], own("/none")),
        (["no such file or folder", "> "], own("/out", "/etc/none.toml")),
        (["the policy: no such file or folder", "> "], own("/out", "/etc/large.toml")),
        (["too large a policy: 64 KiB at most", "> "], own("/out", "/etc/bad.toml")),
        (["/etc/bad.toml: line 2: [permissions] fs.raed: unknown key", "> "], "run --read /src " + words),
        (["--policy says all a program gets", "> "], "run " + words),
        (question, "y\r"),
        (["src: from src", "src to change: not there", "out: written", "policy: not there, to change: not there",
          "library: true", posix_said(1, "lua", 7), "> "], "show /out/made\r"),
        (["made", "> "], None),
    ]
    return files, script


# Where `scripts/lib-needed.py` leaves the shipped libraries, and zlib and its programs.
LIB_NEEDED = os.path.join(ROOT, "target", "lib-needed")


def lib_needed_build():
    """Stage 2: what the `needed` line boots, built before the kernel, whose shell holds the hashes of the
    shipped libraries."""
    said = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "lib-needed.py"), LIB_NEEDED], check=True,
                          stdout=subprocess.PIPE, text=True).stdout
    os.environ.update(line.split("=", 1) for line in said.split())


def lib_needed_case(_):
    """zlib's own `example` and `minigzip`, linked by zlib's unchanged `configure` and `make` against `libz.so`
    and the system's `libc.so.1`: `example` compresses and expands in memory and in the file it is told to, and
    `minigzip` compresses a file in place and expands it again, both below a folder that `--write` hands them.
    A library that was not handed is missed, another `libc.so.1` is refused, and so is the system's own place
    holding another's content, or nothing."""
    built = runpy.run_path(os.path.join(ROOT, "scripts", "lib-needed.py"))["FILES"]
    files = {}
    for path in ("bin/example", "bin/minigzip", "lib/libz.so.1.4", "lib/libc.so.1", "lib/libm.so.1"):
        with open(os.path.join(LIB_NEEDED, built[path]), "rb") as f:
            files[path] = f.read()
    files["lib/fake/libc.so.1"] = plugin_so("vector")
    files["lib/spare/libc.so.1"] = files["lib/libc.so.1"]
    files["out/first"] = b""
    with_zlib = "run --write /out --space 1M --lib /lib/libz.so.1.4"
    good = f"{with_zlib} /bin/example /out/foo.gz\r"
    ran = lambda number: ["uncompress(): hello, hello!", "gzread(): hello, hello!", "gzgets() after gzseek:  hello!",
                          "inflate(): hello, hello!", "large_inflate(): OK", "after inflateSync(): hello, hello!",
                          "inflate with dictionary: hello, hello!", posix_said(number, "example", 0), "> "]
    script = [
        (["nacre shell; type help", "> "], good),
        (ran(1), "run /bin/example\r"),
        (["example needs libz.so.1.4, and no library of that name is here", "> "],
         "run --lib /lib/libz.so.1.4 --lib /lib/fake/libc.so.1 /bin/example\r"),
        (["a library has the name of one the system ships, and is not it", "> "], good),
        # What a kernel newer than the libraries on the drive finds there.
        (ran(2), "write /lib/libc.so.1 old\r"),
        (["wrote 4 bytes", "> "], good),
        (["/lib/libc.so.1 is not from the version of Nacre that is running: copy this version's libc.so.1 there", "> "],
         "remove /lib/libc.so.1\r"),
        (["removed", "> "], good),
        (["libc.so.1 is needed: it belongs at /lib/libc.so.1", "> "], "copy /lib/spare/libc.so.1 /lib/libc.so.1\r"),
        (["copied", "> "], "write /out/words alpha beta gamma\r"),
        (["wrote 17 bytes", "> "], f"{with_zlib} /bin/minigzip /out/words\r"),
        ([posix_said(3, "minigzip", 0), "> "], "show /out/words\r"),
        (["no such file", "> "], f"{with_zlib} /bin/minigzip -d /out/words.gz\r"),
        ([posix_said(4, "minigzip", 0), "> "], "show /out/words\r"),
        (["alpha beta gamma", "> "], None),
    ]
    return files, script


# A copy of a library that no list names.
LIB_ORPHAN = ".nacre/lib-" + "0" * 64


def lib_list_said(number, name="example", code=1):
    """zlib's `example` ran, as the job `number`."""
    return ["uncompress(): hello, hello!", posix_said(number, name, code), "> "]


# A program with a folder handed to it for writing goes for the list: by every
# spelling, to read it, to put a file beside it and to move one there. The first
# line shows that it can write at all.
REACH = ".nacre/lib-" + "0" * 64
REACH_SCRIPT = f"""local first = assert(io.open("/out/mine", "w"))
assert(first:write("mine"))
assert(first:close())
print("control: written")
local reached = 0
local function try(what, ok, why)
  if ok then
    reached = reached + 1
    print("WRONG reached: " .. what)
  else
    print("kept: " .. what .. ": " .. tostring(why))
  end
end
for _, path in ipairs {{ "/.nacre/libraries", ".nacre/libraries", "/{REACH}", "{REACH}",
                        "/out/../.nacre/libraries", "/out/../{REACH}", "../{REACH}",
                        "/out/./../.nacre/libraries", "//.nacre//libraries",
                        "/vol/pool/.nacre/libraries", "/vol/pool/{REACH}", "pool:{REACH}" }} do
  for _, mode in ipairs {{ "r", "w", "a", "r+" }} do
    local file, why = io.open(path, mode)
    try(mode .. " " .. path, file, why)
    if file then file:close() end
  end
  try("move to " .. path, os.rename("/out/mine", path))
  try("remove " .. path, os.remove(path))
end
print("reached: " .. reached)
""".encode()
# What no command line may hand over for writing: the list's folder, however it
# is spelled, and the top folder, which holds it. A spelling that says "a
# folder" by its end (`/`, `..`, a volume alone) is no name `--write` takes, and
# every spelling of the top folder is one of those.
# In another letter case it is another name, of which there is nothing.
REACH_REFUSED = [(f"run --write {path} /bin/lua\r", answer) for answer, paths in (
    ("what is in .nacre is the shell's", ("/.nacre", ".nacre", "//.nacre", "/./.nacre", "/out/../.nacre",
                                          "/.nacre/.", "/.nacre/libraries", "/.nacre/libraries/..")),
    ("no / at its end", ("/.nacre/", ".nacre/", "/", ".", "..", "/.", "/..", "/out/..", "/.nacre/..")),
    ("no such file", ("/.NACRE", "/.Nacre/libraries")),
) for path in paths]


# A program changes the file a library was added from.
CHANGE_SCRIPT = b"""local file = assert(io.open("/lib/libz.so.1.4", "w"))
assert(file:write("changed by a program"))
assert(file:close())
print("library changed")
"""


def reach_by_name(path):
    """The command for `path` of the pool by its volume name, which `volumes` said."""
    def typed(log):
        pool = re.findall(r"([A-Z]+-[0-9A-F]{4}) +Nacre pool", log)[-1]
        return f"run --write {pool}:{path} /bin/lua\r"
    return typed


# The same with the pool named.
REACH_NAMED = [(reach_by_name(path), answer) for path, answer in (
    (".nacre", "what is in .nacre is the shell's"), ("x/../.nacre", "what is in .nacre is the shell's"),
    ("/.nacre/", "no / at its end"), ("", "no / at its end"))]


def lib_list_boots(built):
    """Stage 3: the owner's list. The first boot adds and allows, and a program starts with no `--lib`; a
    program changes the library's file, which changes nothing, and a program replaced there is refused; the second finds the
    list after a restart, hands Lua a plugin and takes both away; the third has a copy on the list that is
    damaged; the fourth a list that is."""
    files = {path: built[path] for path in ("bin/example", "lib/libz.so.1.4", "lib/libc.so.1", "lib/libm.so.1")}
    files["bin/spare"] = built["bin/example"]
    files["bin/other"] = built["bin/minigzip"]
    files["lib/spare/libz.so.1.4"] = built["lib/libz.so.1.4"]
    files["lib/vector.so"] = plugin_so("vector")
    files["bin/lua"] = lua_elf()
    files["plugin.lua"] = PLUGIN_SCRIPT
    files["reach.lua"] = REACH_SCRIPT
    files["change.lua"] = CHANGE_SCRIPT
    files["out/kept"] = b"kept"
    start = ["nacre shell; type help", "> "]
    run, allow = "run /bin/example\r", "library allow libz.so.1.4 /bin/example\r"
    lua = "run --read /plugin.lua /bin/lua /plugin.lua\r"
    refused = ["example needs libz.so.1.4, which it may not use", "library allow libz.so.1.4 /bin/example", "> "]
    first = [
        (start, run),
        (["example needs libz.so.1.4, and no library of that name is here",
          "library add FILE, or run --lib FILE /bin/example", "> "], "library add /lib/libz.so.1.4\r"),
        (["libz.so.1.4 is added (sha256 ", "no program may use it yet", "> "], run),
        (refused, allow),
        (["may use libz.so.1.4", "> "], run),
        (lib_list_said(1), "library needs /bin/example\r"),
        (["it may use it", "shipped", "> "], "run --write /lib --space 1M --read /change.lua /bin/lua /change.lua\r"),
        (["library changed", posix_said(2, "lua", 0), "> "], "show /lib/libz.so.1.4\r"),
        # The list holds a copy of its own.
        (["changed by a program", "> "], run),
        (lib_list_said(3), "copy /bin/other /bin/example\r"),
        (["copied", "> "], run),
        (["/bin/example is not the file that was allowed libz.so.1.4: it has changed since", "> "],
         "copy /bin/spare /bin/example\r"),
        (["copied", "> "], run),
        (lib_list_said(4), "write .nacre/libraries x\r"),
        (["what is in .nacre is the shell's", "> "], "library remove libz.so.1.4\r"),
        (["will no longer start", "nothing is removed yet; type it again if you mean it", "> "], run),
        (lib_list_said(5), "off\r"),
        ([OFF_SAFE, "> "], None),
    ]
    second = [
        (start, run),
        (lib_list_said(1), "library add /lib/vector.so\r"),
        (["vector.so is added (sha256 ", "> "], "library allow vector.so /bin/lua\r"),
        (["may use vector.so", "> "], lua),
        (["norm: 5.0 longer", posix_said(2, "lua", 0), "> "], "library deny vector.so /bin/lua\r"),
        (["will start without vector.so", "> "], lua),
        (["vector.so was not handed to this program", posix_said(3, "lua", 2), "> "],
         "library deny libz.so.1.4 /bin/example\r"),
        (["will no longer start", "> "], run),
        (refused, "library allow libz.so.1.4 any\r"),
        (["any program that needs libz.so.1.4 may use it", "> "], run),
        (lib_list_said(4), REACH_REFUSED[0][0]),
    ]
    for (_, answer), (command, _) in zip(REACH_REFUSED, REACH_REFUSED[1:]):
        second.append(([answer, "> "], command))
    second.append(([REACH_REFUSED[-1][1], "> "], "volumes\r"))
    answered = ["Nacre pool", "> "]
    for command, answer in REACH_NAMED:
        second.append((answered, command))
        answered = [answer, "> "]
    second += [
        (answered, "run --write /out --read /reach.lua /bin/lua /reach.lua\r"),
        # The list is as it was: what it allows still starts.
        (["control: written", "reached: 0", posix_said(5, "lua", 0), "> "], run),
        (lib_list_said(6), "off\r"),
        ([OFF_SAFE, "> "], None),
    ]
    # A list as the shell writes it, made here, with a copy that is not what it names.
    z, example = (hashlib.sha256(built[path]).hexdigest() for path in ("lib/libz.so.1.4", "bin/example"))
    body = f"nacre libraries 1\nlib {z} libz.so.1.4 libc.so.1\nuse {z} {example} needs /bin/example\n".encode()
    listed = body + f"end {hashlib.sha256(body).hexdigest()[:16]}\n".encode()
    damaged_copy = dict(files, **{".nacre/libraries": listed, f".nacre/lib-{z}": b"not what was added"})
    third = [
        (start, run),
        (["libz.so.1.4 in .nacre is damaged: its content is not what was added", "library add FILE", "> "],
         "library add /lib/spare/libz.so.1.4\r"),
        (["is here already; its copy was written again", "> "], run),
        (lib_list_said(1), "off\r"),
        ([OFF_SAFE, "> "], None),
    ]
    # Cut short, as no write of the shell's leaves it.
    # And a copy that no list names, as a power cut can leave.
    damaged_list = dict(files, **{".nacre/libraries": listed[:-9], f".nacre/lib-{z}": built["lib/libz.so.1.4"],
                                  LIB_ORPHAN: b"nobody names this"})
    fourth = [
        (start, run),
        (["the library list cannot be read, so nothing on it is allowed", "library remove all", "> "],
         "library remove all\r"),
        (["the one that could not be read is .nacre/libraries.damaged", "> "], "library add /lib/libz.so.1.4\r"),
        (["libz.so.1.4 is added", "> "], allow),
        (["may use libz.so.1.4", "> "], run),
        (lib_list_said(1), "off\r"),
        ([OFF_SAFE, "> "], None),
    ]
    # What each boot's disk holds; `None`: what the boot before left.
    return [(files, first), (None, second), (damaged_copy, third), (damaged_list, fourth)]


def run_lib_list(machine, name, log, timeout):
    """The boots of `x86-full-lib-list`, on a scratch disk."""
    names = runpy.run_path(os.path.join(ROOT, "scripts", "lib-needed.py"))["FILES"]
    built = {}
    for path, made in names.items():
        with open(os.path.join(LIB_NEEDED, made), "rb") as f:
            built[path] = f.read()
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    texts, problems = [], []
    for number, (files, script) in enumerate(lib_list_boots(built), 1):
        if files is not None:
            with open(disk, "wb") as f:
                f.write(virtio_gpt())
            posix_pool(disk, files)
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
        texts.append(f"===== boot {number} =====\n{text}")
        found = [problem] if problem else []
        if PANIC.search(text):
            found.append(f"saw '{PANIC.search(text).group(0)}'")
        if "WRONG" in text:
            found.append("saw 'WRONG'")
        found += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
        found += host_check(disk)
        if number == 2 and not problem and not host_reads_nothing(disk, REACH):
            found.append(f"a program put {REACH} there")
        # `library remove all` took every copy, the one nothing named too.
        if number == 4 and not problem and not host_reads_nothing(disk, LIB_ORPHAN):
            found.append(f"{LIB_ORPHAN} is still there")
        problems.extend(f"boot {number}: {p}" for p in found)
        if problem:
            break
    os.remove(disk)
    return "".join(texts), problems


LIB_CASES = {"plugin": lib_plugin_case, "refused": lib_refused_case, "policy": lib_policy_case, "needed": lib_needed_case}


def lib_little_left(process, log, timeout):
    """`run` with libraries while the shell has little left: `--mem` comes out of what the shell pays its own
    heap with, so the most that is taken is where joining has the least. Every try ends with the program run or
    with a refusal, and the shell lives."""
    def tried(kib):
        with open(log, "rb") as f:
            before = len(f.read())
        process.stdin.write(f"run --mem {kib}K --lib /lib/libz.so.1.4 /bin/example\r".encode())
        process.stdin.flush()
        end = time.monotonic() + timeout / 4
        while time.monotonic() < end:
            with open(log, "rb") as f:
                said = f.read()[before:].decode("utf-8", "replace")
            found = re.search(r"example exited with code \d+|no room to start it", said)
            if found:
                time.sleep(0.5)
                return found.group(0).startswith("example")
            if PANIC.search(said):
                break
            time.sleep(0.1)
        raise RuntimeError(f"run --mem {kib}K: neither run nor refused")

    try:
        low, high = 2048, 16384
        if not tried(low) or tried(high):
            return "the sizes tried are on one side of what the shell has"
        while high - low > 16:
            middle = (low + high) // 32 * 16
            low, high = (middle, high) if tried(middle) else (low, middle)
        # A page at a time across the edge, and once well inside after it.
        for kib in [*range(high + 32, low - 64, -4), 2048]:
            ran = tried(kib)
        return None if ran else "a run with the default memory no longer starts"
    except RuntimeError as problem:
        return str(problem)


def lib_machine(what, note):
    name = f"x86-full-lib-{what}"
    # These have a stick too, and so the USB controllers of the `copy` lines.
    base = usb_keyboard_machine(name, "full", note) if what in ("plugin", "policy") else shell_files_machine()
    runner = run_lib_list if what == "list" else run_posix
    return dict(base, name=name, runner=runner, what=what, note=note, c=True, libs=what in ("needed", "list"))


# What x86-full-posix-files runs: Lua below the folders it was handed, and a
# module in C that lists them and asks what is at a path.
FILES_SCRIPT = b"""local dir = assert(package.loadlib("/lib/dir.so", "luaopen_dir"))()
local function first(path)
  local f, why = io.open(path)
  if not f then return why end
  local line = f:read("l")
  f:close()
  return line
end
for _, path in ipairs { "/in/a", "in/sub/b", "/in/sub/../a", "/words", "/in/../secret/s", "/secret/s", "/in/../../in/a",
                        "/in/a/", "/in/none", "/in/a/b" } do
  print(path .. " = " .. first(path))
end
local f = io.open("/in/a")
print("seek: " .. f:seek("end") .. " " .. f:seek("set", 2) .. " " .. f:read(3))
f:close()
print("write: " .. tostring(select(2, io.open("/in/a", "w"))))
print("make: " .. tostring(select(2, io.open("/in/new", "w"))))
print("elsewhere: " .. tostring(select(2, io.open("/new", "w"))))
print("remove: " .. tostring(select(2, os.remove("/in/a"))))
local whole = io.open("/in/big")
local big = whole:read("a")
whole:close()
print("big: " .. #big .. " " .. tostring(big == string.rep("0123456789abcdef", 16384)))
local function list(path)
  local names, why = dir.list(path)
  return names and table.concat(names, " ") or why
end
for _, path in ipairs { "/", "/in", "/in/sub", "/in/a", "/secret" } do
  print("list " .. path .. ": " .. list(path))
end
local many = dir.list("/in/many")
print("many: " .. #many .. " " .. many[1] .. " " .. many[#many])
for _, path in ipairs { "/", "/in", "/in/a", "/in/a/", "/words", "/secret" } do
  local what, size = dir.stat(path)
  print("stat " .. path .. ": " .. tostring(what) .. " " .. tostring(size))
end
-- Handles go back: more opens than a session has of them.
for _ = 1, 100 do assert(first("/in/sub/b") == "deeper") end
-- And the descriptors run out as C says. The C library's buffers come from the
-- same heap as Lua's strings, which only Lua gives back.
big = nil
collectgarbage()
local held = {}
repeat local g, why = io.open("/in/a") held[#held + 1] = g until not g or #held > 40
print("held: " .. #held .. " " .. select(2, io.open("/in/a")))
"""
FILES_MANY = 300

# And what it then runs to change what it may: two folders to write, one to
# read. Every answer is a line, so that a wrong one is seen beside its name.
WRITE_SCRIPT = b"""local dir = assert(package.loadlib("/lib/dir.so", "luaopen_dir"))()
local function why(ok, said) if ok then return "done" end return said end
local function all(path)
  local f, w = io.open(path)
  if not f then return w end
  local text = f:read("a")
  f:close()
  return text
end
local function put(path, text, mode)
  local f, w = io.open(path, mode or "w")
  if not f then return w end
  local wrote, w2 = f:write(text)
  local closed, w3 = f:close()
  if wrote and closed then return "done" end
  return w2 or w3
end
local function list(path)
  local names, w = dir.list(path)
  if not names then return w end
  table.sort(names)
  return table.concat(names, " ")
end
print("new: " .. put("/out/a", "one") .. " " .. all("/out/a"))
print("append: " .. put("/out/a", " two", "a") .. " " .. all("/out/a"))
print("over: " .. put("/out/a", "3") .. " " .. all("/out/a"))
local f = assert(io.open("/out/a", "r+"))
f:seek("set", 5)
f:write("end")
f:seek("set", 0)
print("gap: " .. #f:read("a"))
f:flush()
print("synced: " .. why(dir.sync("/out/a")))
f:close()
local big = string.rep("0123456789abcdef", 16384)
print("big: " .. put("/out/big", big) .. " " .. tostring(all("/out/big") == big))
big = nil
collectgarbage()
print("mkdir: " .. why(dir.mkdir("/out/d")) .. " " .. why(dir.mkdir("/out/d")))
print("moved: " .. why(os.rename("/out/a", "/out/d/a")) .. " " .. list("/out/d"))
print("across: " .. why(os.rename("/out/d", "/also/d")) .. " " .. list("/also"))
put("/also/b", "bee")
print("over a file: " .. why(os.rename("/also/b", "/also/d/a")) .. " " .. all("/also/d/a"))
print("not empty: " .. why(dir.rmdir("/also/d")))
f = assert(io.open("/also/d/a"))
print("removed open: " .. why(os.remove("/also/d/a")) .. " " .. f:read("a") .. " " .. all("/also/d/a"))
f:close()
print("after: [" .. list("/also/d") .. "]")
put("/also/d/x", "old")
put("/also/d/y", "new")
f = assert(io.open("/also/d/x"))
print("replaced open: " .. why(os.rename("/also/d/y", "/also/d/x")) .. " " .. f:read("a") .. " " .. all("/also/d/x"))
f:close()
print("tidy: " .. list("/also/d"))
print("truncate: " .. why(dir.truncate("/out/big", 4)) .. " " .. all("/out/big"))
print("emptied: " .. why(os.remove("/also/d/x")) .. " " .. why(os.remove("/also/d")))
print("kept: " .. put("/in/a", "x"))
print("out: " .. why(os.rename("/out/big", "/in/big")))
print("in: " .. why(os.rename("/in/a", "/out/a")))
print("itself: " .. why(dir.rmdir("/out")))
print("beyond: " .. put("/out/../secret/s", "x"))
dir.mkdir("/out/e")
print("under itself: " .. why(os.rename("/out/e", "/out/e/f")))
-- Not closed: the end of the program writes it.
io.open("/out/left", "w"):write("left")
"""


# And then: more written, without a sync, than the pool holds of committed
# content that is not yet on the drive (4 MiB).
BULK_SCRIPT = b"""local f = assert(io.open("/out/bulk", "w"))
f:setvbuf("no")
local piece = string.rep("0123456789abcdef", 4096)
for _ = 1, 96 do assert(f:write(piece)) end
f:close()
f = assert(io.open("/out/bulk"))
local bytes, same = 0, true
for got in f:lines(#piece) do bytes, same = bytes + #got, same and got == piece end
f:close()
print("bulk: " .. bytes .. " " .. tostring(same))
assert(os.remove("/out/bulk"))
"""


# A program that removes a file it holds open and is then ended: the shell
# removes what it left, and not the user's file of such a name.
GONE_SCRIPT = b"""local f = assert(io.open("/out/held", "w"))
f:write("held by a program\\n")
f:flush()
assert(os.remove("/out/held"))
print("held: gone")
while true do end
"""


def write_steps():
    """The steps of `x86-full-posix-files` after the reading ones: what `--write` gives, and what it does not."""
    grants = "--write /out --write /also --read /in"
    said = ["new: done one", "append: done one two", "over: done 3", "gap: 8", "synced: done",
            "big: done true", "mkdir: done File exists", "moved: done a",
            "across: done d/ first", "over a file: done bee", "not empty: Directory not empty",
            "removed open: done bee /also/d/a: No such file or directory", "after: []",
            "replaced open: done old new", "tidy: x", "truncate: done 0123", "emptied: done done",
            "kept: /in/a: Read-only file system", "out: Read-only file system", "in: Read-only file system",
            "itself: Read-only file system", "beyond: /out/../secret/s: No such file or directory",
            "under itself: Invalid argument"]
    checks = ["a file is made: ok", "no move out: ok", "no move in: ok", "none made never-purge: ok",
              "../x: ok", "no grant of its own: ok", "the space ends: ok", "what was stored stays: ok",
              "and can be removed: ok"]
    refused = [("run --read /out/d --write /out /bin/check\r", "is inside what --write names"),
               ("run --write /.nacre /bin/check\r", "what is in .nacre is the shell's"),
               ("run --write /none /bin/check\r", "no such file or folder"),
               ("run --write /out --space 9G /bin/check\r", "--space goes with --write"),
               ("run --write --space 1M /bin/check\r", "what begins with -- is an option"),
               ("run --write /out --space 4G /bin/check\r", "and twice what a program may store must be"),
               ("run --write /out --write /out/../out /bin/check\r", "is named twice")]
    steps = [(said, "run --write /out --read /in --space 1M /bin/check written\r"),
             (checks, "run --read /out/left /bin/check handed\r"),
             (["handed /out/left: 4 bytes [left]", "> "], "run --mem 8M --write /out --space 8M --read /bulk.lua /bin/lua /bulk.lua\r"),
             (["bulk: 6291456 true", "> "], refused[0][0])]
    for (_, answer), (command, _) in zip(refused, refused[1:]):
        steps.append(([answer, "> "], command))
    # What is noted in the page of hidden files is not believed.
    steps.append(([refused[-1][1], "> "], "run --write /out --read /ro /bin/check notes\r"))
    steps.append((["startcheck: noted", posix_said(26, "check", 0), "> "], "show /out/.unlinked-5\r"))
    steps.append((["no such file", "> "], "show /out/keep\r"))
    steps.append((["kept by the shell", "> "], "show /ro/.unlinked-8\r"))
    steps.append((["handed to be read", "> "], "show /secret/.unlinked-9\r"))
    steps.append((["not handed over", "> "], "run --write /out --mem 4M --read /gone.lua /bin/lua /gone.lua\r"))
    steps.append((["held: gone"], "\x1d"))
    steps.append((["console taken back: 27 is still running", "> "], "show /out/.unlinked-0\r"))
    steps.append((["held by a program", "> "], "end 27\r"))
    steps.append((["> "], "show /out/.unlinked-0\r"))
    steps.append((["no such file", "> "], "show /out/.unlinked-7\r"))
    steps.append((["the user's own", "> "], None))
    return f"run --mem 8M {grants} --lib /lib/dir.so --read /write.lua /bin/lua /write.lua\r", steps


def posix_files_case(elf):
    """Folders handed to a program: Lua and a module in C read below them, and a program that skips the C library
    tries what it was not given. More runs than the service keeps grants for: each is taken away again."""
    # A quarter of a MiB is read into a string: more than the 2 MiB a program gets when nothing is said.
    run = "run --mem 8M --read /in --read /words --lib /lib/dir.so --read /files.lua /bin/lua /files.lua\r"
    said = ["/in/a = first line", "in/sub/b = deeper", "/in/sub/../a = first line", "/words = alpha",
            "/in/../secret/s = /in/../secret/s: No such file or directory", "/secret/s = /secret/s: No such file or directory",
            "/in/../../in/a = /in/../../in/a: No such file or directory", "/in/a/ = /in/a/: Not a directory",
            "/in/none = /in/none: No such file or directory", "/in/a/b = /in/a/b: Not a directory",
            "seek: 11 2 rst", "write: /in/a: Read-only file system", "make: /in/new: Read-only file system",
            "elsewhere: /new: No such file or directory", "remove: /in/a: Read-only file system",
            "big: 262144 true",
            "list /: in/ words files.lua", "list /in: a big many/ sub/", "list /in/sub: b",
            "list /in/a: Not a directory", "list /secret: No such file or directory",
            f"many: {FILES_MANY} a-file-with-a-name-of-some-length-000 a-file-with-a-name-of-some-length-{FILES_MANY - 1:03}",
            "stat /: dir 0", "stat /in: dir 0", "stat /in/a: file 11", "stat /in/a/: nil Not a directory",
            "stat /words: file 11", "stat /secret: nil No such file or directory",
            "held: 16 /in/a: File descriptor value too large", posix_said(1, "lua", 0), "> "]
    script = [(["nacre shell; type help", "> "], run), (said, "run --read /in /bin/check folders\r")]
    checks = ["a file in the folder is found: ok", "no other handle names anything: ok", "no grant of its own: ok",
              "opened again sixteen times: ok", "the last one answers: ok", posix_said(2, "check", 0), "> "]
    again = "run --read /words /bin/check exit 0\r"
    script.append((checks, again))
    first, writing = write_steps()
    for number in range(3, 22):
        script.append(([posix_said(number, "check", 0), "> "], again if number < 21 else first))
    script += writing
    files = {"bin/lua": elf, "bin/check": startcheck_elf(), "lib/dir.so": plugin_so("dir"), "files.lua": FILES_SCRIPT,
             "write.lua": WRITE_SCRIPT, "bulk.lua": BULK_SCRIPT, "gone.lua": GONE_SCRIPT,
             "out/.unlinked-7": b"the user's own\n", "out/.unlinked-5": b"noted\n", "out/keep": b"kept by the shell\n",
             "ro/.unlinked-8": b"handed to be read\n", "secret/.unlinked-9": b"not handed over\n", "out/first": b"", "also/first": b"", "words": b"alpha\nbeta\n", "in/a": b"first line\n", "in/sub/b": b"deeper\n",
             "in/big": b"0123456789abcdef" * 16384, "secret/s": b"no\n",
             **{f"in/many/a-file-with-a-name-of-some-length-{n:03}": b"" for n in range(FILES_MANY)}}
    return files, script


# What x86-full-posix-stick then runs: Lua below a folder of the stick it is
# handed, to be read where it is.
STICK_SCRIPT = b"""local dir = assert(package.loadlib("/lib/dir.so", "luaopen_dir"))()
local top = "/vol/VOLUME-0000/IN"
local function read(path)
  local f, w = io.open(path)
  if not f then return w end
  local text = f:read("a")
  f:close()
  return text
end
local function list(path)
  local names, w = dir.list(path)
  if not names then return w end
  table.sort(names)
  return table.concat(names, " ")
end
print("small: " .. read(top .. "/A.TXT") .. " " .. read(top .. "/a.txt"))
print("below: " .. read(top .. "/SUB/B.TXT"))
local f = assert(io.open(top .. "/BIG.BIN"))
print("seek: " .. f:seek("end") .. " " .. f:seek("set", 65530) .. " " .. f:read(12))
f:close()
print("big: " .. tostring(read(top .. "/BIG.BIN") == string.rep("0123456789abcdef", 8192)))
print("listed: " .. list(top))
print("above: " .. list("/vol/VOLUME-0000"))
print("outside: " .. read("/vol/VOLUME-0000/OUT.TXT"))
print("back: " .. read(top .. "/../OUT.TXT"))
local w, why = io.open(top .. "/A.TXT", "w")
print("written: " .. tostring(why))
local ok, why = os.remove(top .. "/A.TXT")
print("removed: " .. tostring(why))
"""


def posix_stick_case(elf):
    """A folder of the stick handed to a program, more times than the reader keeps grants for, and what is refused.
    After the steps that copy a program from the stick."""
    run = "run --mem 8M --read VOLUME-0000:IN --lib /lib/dir.so --read /stick.lua /bin/lua /stick.lua\r"
    said = ["--read: it opens that as /vol/VOLUME-0000/IN", "small: inside inside", "below: deeper",
            "seek: 131072 65530 abcdef012345", "big: true", "listed: A.TXT BIG.BIN SUB/", "above: IN/",
            "outside: /vol/VOLUME-0000/OUT.TXT: No such file or directory",
            "back: /vol/VOLUME-0000/IN/../OUT.TXT: No such file or directory",
            "written: /vol/VOLUME-0000/IN/A.TXT: Read-only file system",
            "removed: /vol/VOLUME-0000/IN/A.TXT: Read-only file system", "> "]
    again = "run --read VOLUME-0000:IN /bin/check exit 0\r"
    # A grant that is not taken back would be the reader's last by the fifth.
    script = [(said, again)]
    for number in range(3, 8):
        script.append(([posix_said(number, "check", 0), "> "], again if number < 7 else "run --read VOLUME-0000:IN /bin/check nap\r"))
    # What `access` says of a stick's folder, of a program that still runs.
    script += [(["startcheck: napping"], "\x1d"),
               (["console taken back: 8 is still running", "> "], "access\r"),
               (["  read  /vol/VOLUME-0000/IN", "> "], "end 8\r"),
               (["> "], "run --read VOLUME-0000: /bin/check exit 0\r")]
    script += [# The shell's parser takes no `NAME:` for --read.
               (["--read and --write take the path of a file or folder", "> "], "run --write VOLUME-0000:IN /bin/check exit 0\r"),
               (["is read-only: Nacre does not write FAT", "> "], None)]
    files = {"bin/lua": lua_elf(), "bin/check": elf, "lib/dir.so": plugin_so("dir"), "stick.lua": STICK_SCRIPT}
    folder = {"A.TXT": b"inside", "BIG.BIN": b"0123456789abcdef" * 8192, "SUB": {"B.TXT": b"deeper"}}
    return files, {"STARTCHK": elf, "IN": folder, "OUT.TXT": b"not handed over"}, run, script


def limits_case(elf, large):
    """The limits on a program file and on `--mem`, on a machine where the
    shell has 16 MiB and, `large`, on one where it has 64
    (docs/filesystem-service.md, "The shell's memory"). `full8` is `check`
    with zeros after it, 8 MiB in all: what the loader does not read."""
    most = elf + bytes((8 << 20) - len(elf))
    # A program that takes plugins, past the 4 MiB of a library, under two paths.
    lua = lua_elf()
    lua += bytes((9 << 19) - len(lua))
    # A policy's memory is not asked for: on the large machine it is not paid from what is kept.
    policy = ("[limits]\nmemory = \"16MiB\"\n" + POLICY_REST).encode()

    def script_of(said):
        script = [
            (["nacre shell; type help", "> "], "run /bin/full8 exit 7\r"),
            (["argument 0: [/bin/full8]", posix_said(1, "full8", 7), "> "], "run /bin/over\r"),
            (["too large a program: 8 MiB at most", "> "], "library add /lib/vector.so\r"),
            # `library` reads a program of 8 MiB, and finds one by its content.
            (["vector.so is added (sha256 ", "> "], "library needs /bin/full8\r"),
            (["it needs no shared library", "> "], "library allow vector.so /bin/full8\r"),
            (["/bin/full8 uses no shared libraries", "> "], "library deny vector.so /bin/full8\r"),
            (["it may not use vector.so anyway", "> "], "library allow vector.so /bin/lua\r"),
            (["may use vector.so", "> "], "library deny vector.so /bin/other\r"),
            (["vector.so is denied to /bin/other", "will start without vector.so", "> "], "run --mem 6M /bin/check wait\r"),
            # The whole line: `type_script` also takes it with other text between its letters.
            ([], ("wait", lambda: "startcheck: waiting" in said())),
            ([], "\x1d"),
            # 6 MiB of the one that waits, 8 of a program's file and 2 for
            # that program are 16: beside the shell they do not fit 16 MiB.
            (["console taken back: 2 is still running", "> "], "run /bin/full8 exit 5\r"),
        ]
        if large:
            script += [
                # What was asked for is not paid from the 16 MiB of the others.
                ([posix_said(3, "full8", 5), "> "], "run --policy /etc/large.toml /bin/check\r"),
                (["start it? y/n "], "y\r"),
                (["with --mem it may have more", "> "], "run --mem 65M /bin/check\r"),
                (["not a size; --mem 8M, from 64K to 64M", "> "], "run --mem 17M /bin/check\r"),
                ([posix_said(4, "check", 0), "> "], "run --mem 48M /bin/check heap 40000\r"),
                (["40000 KiB: got", posix_said(5, "check", 0), "> "], "run --mem 64M /bin/check\r"),
                # The shell's own use comes out of its 64 MiB.
                (["no room to start it", "> "], "run /bin/check heap 4096\r"),
                (["4096 KiB: no memory", posix_said(6, "check", 1), "> "], None),
            ]
        else:
            script += [
                (["no room to start it", "> "], "run --mem 65M /bin/check\r"),
                (["not a size; --mem 8M, from 64K to 64M", "> "], "run --mem 17M /bin/check\r"),
                (["no room to start it", "> "], "run --mem 4M /bin/check heap 2048\r"),
                (["2048 KiB: got", posix_said(3, "check", 0), "> "], None),
            ]
        return script

    files = {"bin/check": elf, "bin/full8": most, "bin/over": most + b"\0", "bin/lua": lua, "bin/other": lua,
             "lib/vector.so": plugin_so("vector"), "etc/large.toml": policy}
    return files, script_of


def posix_output_case(elf):
    """`run --input` and `run --output` (docs/design-posix.md, the start block's version 3): the file is made whole, or not at all."""
    cap = 4 << 20
    files = {"bin/check": elf, "bin/wasm-run": b"not a runner, only a name", "in/words": b"hello input\n", "in/huge": bytes(cap + 1),
             "out/keep": b"kept\n", "out/old": b"old contents\n"}
    script = [
        (["nacre shell; type help", "> "], "run --output /out/made /bin/check output ok\r"),
        ([f"output object {cap + 8} bytes, room {cap}", "check exited with code 0", "check: wrote 13 bytes to /out/made (made)", "> "], "show /out/made\r"),
        (["hello output", "> "], "run --output /out/made /bin/check output ok\r"),
        (["check: wrote 13 bytes to /out/made (replaced)", "> "], "run --output /out/x /bin/check output exit\r"),
        # Any other end writes nothing, and says so.
        (["check exited with code 1", "check: nothing was written to /out/x: it did not end with exit code 0", "> "], "show /out/x\r"),
        (["no such file", "> "], "run --output /out/crash /bin/check output crash\r"),
        (["check crashed", "check: nothing was written to /out/crash", "> "], "run --output /out/over /bin/check output over\r"),
        (["check exited with code 0", f"it gave a length of {cap + 1} bytes, and the most is {cap}", "> "], "show /out/over\r"),
        (["no such file", "> "], "run --output /out/none /bin/check output none\r"),
        # No length put: not a file of zeros.
        (["check exited with code 0", "check: the program put nothing into its output; nothing was written to /out/none", "> "], "show /out/none\r"),
        (["no such file", "> "], "run --output /nofolder/x /bin/check output ok\r"),
        # The target is looked at before the start: nothing started, nothing said of an exit.
        (["--output /nofolder/x: ", "> "], "run --output /bin/check /bin/check output ok\r"),
        (["--output /bin/check would replace the program itself: refused", "> "], "run --output /bin/../bin/wasm-run /bin/check output ok\r"),
        (["would replace the WebAssembly runner: refused", "> "], "run --output /out/keep/ /bin/check output ok\r"),
        (["a file is wanted", "> "], "run --output /out /bin/check output ok\r"),
        (["--output /out: ", "> "], "run --input /in/words --output /out/up /bin/check output copy\r"),
        (["input 12 bytes", "check: wrote 12 bytes to /out/up (made)", "> "], "show /out/up\r"),
        (["HELLO INPUT", "> "], "run --input /in/words --output /in/words /bin/check output copy\r"),
        # The same file in and out: read whole before, written at the end, and the file written then is what stays.
        (["check: wrote 12 bytes to /in/words (replaced)", "> "], "show /in/words\r"),
        (["HELLO INPUT", "> "], "run --input /in/huge /bin/check output copy\r"),
        (["--input /in/huge: too large an input: 4 MiB at most", "> "], "run --input /in/words /bin/check output copy\r"),
        # An input with no output is a start with one more file and the block of version 1.
        (["no handle named output", "check exited with code 3", "> "], "run --policy /etc/none.toml --output /out/p /bin/check\r"),
        (["--policy says all a program gets", "> "], None),
    ]
    return files, script


def posix_output_more_case(elf):
    """More of `--output` and `--input`: what the shell refuses before a start, and the programs that stay while others go on."""
    cap = 4 << 20
    files = {"bin/check": elf, "bin/wasm-run": b"not a runner, only a name", "in/words": b"hello input\n", "in/empty": b"",
             "in/five": bytes(5 << 20), "out/kept": b"kept\n", "output": b"a file named output", "input": b"a file named input"}
    held = "console taken back"
    # The host waits for the whole line, not `type_script`, which finds a line also with other text between its letters: Ctrl-] typed
    # too early takes the console from the program in the middle of a write, and the write then fails.
    def stays(text, n):
        return ([], ("wait", lambda: text().count("startcheck: holding") >= n))

    def later(seconds):
        """The host waits this long (the program that stays ends by itself, with the console taken back: it can say nothing)."""
        mark = []
        def ready():
            mark.append(time.monotonic()) if not mark else None
            return time.monotonic() - mark[0] >= seconds
        return ("wait", ready)

    steps = lambda text: [
        (["nacre shell; type help", "> "], "keep /out/kept\r"),
        ([], "run --output /out/kept /bin/check output ok\r"),
        (["--output /out/kept: that file is kept", "> "], "run --output /.nacre/x /bin/check output ok\r"),
        (["--output /.nacre/x: what is in .nacre is the shell's", "> "], "run --output /x/../.nacre/x /bin/check output ok\r"),
        (["--output /x/../.nacre/x: what is in .nacre is the shell's", "> "], "run --input /in/five --output /out/a /bin/check output copy\r"),
        # A size between 4 MiB and 8 MiB is refused before anything is mapped, as one of 4 MiB + 1 is.
        (["--input /in/five: too large an input: 4 MiB at most", "> "], "run --input /in/empty --output /out/e /bin/check output copy\r"),
        (["input 0 bytes", "check: wrote 0 bytes to /out/e (made)", "> "], "run --read output --output /out/n /bin/check output ok\r"),
        (["--output hands over a handle named output", "> "], "run --read input --input /in/words /bin/check output copy\r"),
        # A start that is refused leaves nothing for the next program: /in/words is no program, and `access` of the next shows none of it.
        (["--input hands over a handle named input", "> "], "run --output /out/stale /in/words\r"),
        (["not a program", "> "], "run --mem 8M --read /in/words /bin/check wait\r"),
        ([], ("wait", lambda: text().count("startcheck: waiting") >= 1)),
        ([], "\x1d"),
        ([held, "> "], "access\r"),
        (["2 check", "read  /in/words", "> "], "end 2\r"),
        (["ended 2", "> "], "run --mem 8M --output /out/h /bin/check output hold\r"),
        # A program that stays: the console is taken back, `access` shows where its output goes, and `end` writes nothing.
        stays(text, 1),
        ([], "\x1d"),
        ([held, "> "], "access\r"),
        (["3 check", "output (written when it ends with code 0)  /out/h", "> "], "end 3\r"),
        (["check: nothing was written to /out/h: it did not end with exit code 0", "> "], "run --mem 8M --input /in/words --output /out/w /bin/check output brief\r"),
        stays(text, 2),
        ([], "\x1d"),
        ([held, "> "], "access\r"),
        (["4 check", "input (read)  /in/words", "output (written when it ends with code 0)  /out/w", "> ",
          # It ends by itself with the console elsewhere: the file is made by the next command that looks at the files.
          ], later(9)),
        ([], "show /out/w\r"),
        (["check: wrote 13 bytes to /out/w (made)", "hello output", "> "], "run --mem 8M --output /out/p /bin/check output brief\r"),
        stays(text, 3),
        ([], "\x1d"),
        # `off` names what would be lost; a program that ends after it has its output lost, with the reason.
        ([held, "> "], "off\r"),
        (["5 check is still running, with an output waiting for a file", "`end 5` loses it too", OFF_SAFE, "> "], later(9)),
        ([], "access\r"),
        (["check: its output is lost: files are off until the next start", "> "], None),
    ]
    return files, steps


POSIX_CASES = {"output": posix_output_case, "output2": posix_output_more_case, "limits": lambda elf: limits_case(elf, False), "limits-large": lambda elf: limits_case(elf, True),
               "files": posix_files_case, "lua": posix_lua_case, "run": posix_run_case, "denied": posix_denied_case, "damaged": posix_damaged_case, "std-hello": std_hello_case, "translate": translate_case}


def posix_machine(what, note):
    name = f"x86-full-posix-{what}"
    # The stick's line has the USB controllers of the `copy` lines.
    base = usb_keyboard_machine(name, "full", note) if what == "stick" else shell_files_machine()
    return dict(base, name=name, runner=run_posix, what=what, note=note)


def with_memory(machine, memory):
    """`machine` with `memory` of RAM."""
    command = list(machine["command"])
    command[command.index("-m") + 1] = memory
    return dict(machine, command=command, ram=mib(memory))


def limits_large_machine():
    return with_memory(posix_machine("limits-large", "as x86-full-posix-limits, where the shell has 64 MiB"), "1G")


def limits_restart_machine():
    """The most that is reserved at once: the file service's 64 MiB, the
    shell's 64 with a program of 48 in it, and then a driver (`vnet`) ended and
    started again."""
    machine = with_memory(shell_restart_machine("vnet"), "1G")
    return dict(machine, name="x86-full-limits-restart", runner=run_limits_restart,
                note="a program of 48 MiB stays while `vnet` faults and is restarted, on 1 GiB")


def run_limits_restart(machine, name, log, timeout):
    """One boot of `limits_restart_machine`."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    posix_pool(disk, {"bin/check": startcheck_elf()})
    body = random.Random(11).randbytes(5_000)
    web = Web({"/one": b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n" % len(body) + body})
    at = f"http://10.0.2.2:{web.port}"
    problems = []
    script = [
        (["nacre shell; type help", "> "], "run --mem 48M /bin/check wait\r"),
        # The whole line: `type_script` also takes it with other text between its letters.
        ([], ("wait", lambda: "startcheck: waiting" in log_text(log))),
        ([], "\x1d"),
        (["console taken back: 1 is still running", "> "], "lookup crash-vnet-1.test\r"),
        (["there is no such name", "> "], None),
        ([], ("wait", lambda: "root: vnet restarted (instance 1," in log_text(log))),
        ([], ("wait", lambda: "root: net rewired" in log_text(log))),
        ([], "ping 10.0.2.2\r"),
        (["4 of 4 answered", "> "], f"fetch {at}/one one\r"),
        (["fetched 5000 bytes", "> "], "run /bin/check\r"),
        ([posix_said(2, "check", 0), "> "], "stats\r"),
        (["programs: 2 started, 1 ended", "> "], None),
    ]
    text = ""
    try:
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
    finally:
        web.close()
    problems += [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    for wanted in ("root: the file service has 64 MiB", "root: the shell has 64 MiB"):
        if wanted not in text:
            problems.append(f"no '{wanted}'")
    if "programs: 2 started, 1 ended, 0 refused" not in text:
        problems.append("the program of 48 MiB did not stay")
    free = re.search(r"^(\d+) MiB free", text, re.MULTILINE)
    machine["bench_note"] = f"{free and free.group(1)} MiB free of {machine['ram']} at boot"
    problems += check_memory(text, machine["ram"]) + host_check(disk)
    problems += [f"on the host: {p[:200]}" for p in host_reads(disk, "one", body)]
    return text, problems


def std_machine():
    """A program built with `std`, on the machine of the other programs that
    are files."""
    return dict(shell_files_machine(), name="x86-full-std-hello", runner=run_posix, what="std-hello",
                note="a program built with Rust's `std` for Nacre: arguments, heap, output, exit code, panic")


def translate_machine():
    """`translate` (rust-std/translate) on a machine where the shell has 64 MiB."""
    return dict(with_memory(shell_files_machine(), "1G"), name="x86-full-translate", runner=run_posix, what="translate", wasm=True,
                timeout=600, note="Wasmtime's compiler on Nacre makes of a component what it makes of it on Linux")


def run_posix(machine, name, log, timeout):
    """One boot of `full` with programs on its disk. `stick`: the program is on
    a USB stick instead, and is copied from it first, as a person would.
    `plugin`: a stick holds the library too."""
    what = machine["what"]
    if what == "std-hello":
        elf = std_hello_elf()
    elif what == "translate":
        elf = translate_elf()
    else:
        elf = lua_elf() if what in ("lua", "files") or what in LIB_CASES else startcheck_elf()
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk)
    stick = None
    if what == "stick":
        files, on_stick, stick_run, stick_script = posix_stick_case(elf)
    else:
        files, script = (LIB_CASES.get(what) or POSIX_CASES[what])(elf)
        if callable(script):
            script = script(lambda: log_text(log))
        on_stick = {"VECTOR.SO": files["lib/vector.so"]} if what in ("plugin", "policy") else None
    if on_stick:
        boot = os.path.join(OUT, f"usb-stick-{name}.img")
        make_stick(in_nvme_target(X86_KERNEL, machine["kernel"]), boot, KBD_OPTIONS)
        stick = os.path.join(OUT, name + "-stick.img")
        with open(stick, "wb") as f:
            f.write(stick_disk(usb_volume(on_stick)))
        command += ["-drive", f"if=none,id=stick,format=raw,snapshot=on,file={boot}",
                    "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
                    "-blockdev", f"driver=file,node-name=programs,filename={stick}",
                    "-device", "usb-storage,id=programs,drive=programs,bus=usb.0,port=1,removable=on"]
        served = lambda: "the stick is served" in log_text(log)
    if what == "stick":
        script = [
            (["nacre shell; type help", "> "], ("the stick is served", served)),
            ([], "copy VOLUME-0000:STARTCHK check\r"),
            ([f"copied {len(elf)} bytes", "> "], "run /check exit 6\r"),
            (["argument 0: [/check]", posix_said(1, "check", 6), "> "], stick_run),
        ] + stick_script
    elif what in ("plugin", "policy"):
        # The stick is there before anything is typed that names it.
        (first, typed), rest = script[0], script[1:]
        script = [(first, ("the stick is served", served)), ([], typed)] + rest
    posix_pool(disk, files)
    measured = []
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script, ends=what == "translate")
            if what == "needed" and not problem:
                problem = lib_little_left(process, log, timeout)
            if what == "lua" and not problem:
                measured, problem = console_bench(process, log, timeout)
                print("\n".join(measured), flush=True)
        finally:
            process.kill()
            process.wait()
    text = log_text(log) + "".join(f"{line}\n" for line in measured)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    if "exited with code 9" in text:
        problems.append("the code of a program that then faulted was believed")
    if what == "translate":
        for name, (_, compiled) in translate_inputs().items():
            if name not in TRANSLATE_REFUSED:
                problems += host_file_is(disk, f"out/{name}", compiled)
        problems += [f"out/{name} was written" for name in ("BROKEN.WSM", *TRANSLATE_REFUSED) if not host_reads_nothing(disk, f"out/{name}")]
        print("\n".join(re.findall(r"translate: \d+ (?:bytes|ms)[^\r\n]*", text)), flush=True)
    if what == "output2" and "/out/stale" in text.replace("run --output /out/stale /in/words", ""):
        problems.append("`access` showed the output of a start that was refused")
    if what.startswith("limits") or what == "translate":
        # Each line as it stands: `type_script` also takes one with other text between its letters.
        problems += [f"no line '{want}'" for expected, _ in script for want in expected if want != "> " and want not in text]
        if "cannot be read now" in text:
            problems.append("`library deny` did not read a program of 8 MiB")
    problems += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
    problems += host_check(disk)
    os.remove(disk)
    if stick:
        os.remove(stick)
    return text, problems


def wasm_large_machine():
    """Two components held at once, each with no `--mem`, on the machine whose shell has 64 MiB (1 GiB of RAM): each is given 8 MiB,
    counted as asked (paid from the extra 48 MiB first). Red if the automatic 8 MiB were not counted as asked."""
    return dict(with_memory(shell_files_machine(), "1G"), name="x86-full-wasm-large", runner=run_wasm_large, timeout=900, what="cli", wasm=True,
                note="two components held at once with no --mem, on the shell of 64 MiB: each has 8 MiB, counted as --mem is")


def run_wasm_large(machine, name, log, timeout):
    """One boot of `wasm_large_machine`: the runner and the component on the pool, and two that pause."""
    folder = os.environ.get("W1_DIR")
    try:
        if not folder:
            raise OSError("W1_DIR is not set: the part that runs this machine builds its programs with scripts/wasm-build.sh")
        with open(os.path.join(folder, "wasm-run"), "rb") as f:
            runner = f.read()
        with open(os.path.join(folder, "cli.cwasm"), "rb") as f:
            component = f.read()
    except OSError as why:
        return "", [f"the test programs are not there: {why}"]
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk)
    posix_pool(disk, {"bin/wasm-run": runner, "bin/cli.cwasm": component})

    def pausing(n):
        # The host waits for the whole line: Ctrl-] typed while the program is writing takes the console from it, and its write fails.
        return ([], ("wait", lambda: log_text(log).count("cli: pausing") >= n))

    script = [
        (["nacre shell; type help", "> "], "run /bin/cli.cwasm pause\r"),
        pausing(1),
        ([], "\x1d"),
        (["console taken back", "is still running", "> "], "run /bin/cli.cwasm pause\r"),
        pausing(2),
        ([], "\x1d"),
        (["console taken back", "2 is still running", "> "], "list\r"),
        (["running:", "> "], "end 1\r"),
        (["ended 1", "> "], "end 2\r"),
        (["ended 2", "> "], "stats\r"),
        (["programs: 2 started, 2 ended, 0 refused", "> "], None),
    ]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    if "the memory this shell has for programs not asked for" in text or "no room to start it" in text:
        problems.append("a component with no --mem was refused for room: its 8 MiB was not counted as asked")
    problems += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
    problems += host_check(disk)
    os.remove(disk)
    return text, problems


def wasm1_machine(smash=False):
    """The WebAssembly runner, part 2a (docs/design-wasm-programs.md): `w1` is read from the pool and run once, and says what the
    clocks and random numbers gave a component and how deep the host's frames went on a fiber stack; `w1-smash` overflows a
    host frame on purpose and the domain must end with the shell at its prompt again. Built by scripts/wasm-build.sh (W1_DIR)."""
    return dict(shell_files_machine(), name="x86-full-wasm1-smash" if smash else "x86-full-wasm1", runner=run_wasm1, timeout=900,
                what="smash" if smash else "w1", wasm=True,
                note="the runner: a host frame that overflows its fiber stack ends the domain, not the heap beside it" if smash
                else "the runner: a component is given the monotonic clock and insecure random numbers, and refused the date; the depth of host frames")


def run_wasm1(machine, name, log, timeout):
    """One boot of `full` with `w1` and `w1-smash` (the folder W1_DIR, from scripts/wasm-build.sh) on its disk: `run --mem 12M /bin/w1`."""
    folder = os.environ.get("W1_DIR")
    files = {}
    try:
        if not folder:
            raise OSError("W1_DIR is not set: the part that runs this machine builds its programs with scripts/wasm-build.sh")
        for program in ("w1", "w1-smash"):
            with open(os.path.join(folder, program), "rb") as f:
                files["bin/" + program] = f.read()
    except OSError as why:
        # A problem of this one machine, and no SystemExit: that would lose the results of every machine of its part.
        return "", [f"the test programs are not there: {why}"]
    smash = machine["what"] == "smash"
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk)
    posix_pool(disk, files)
    if smash:
        script = [(["nacre shell; type help", "> "], "run --mem 12M /bin/w1-smash\r"),
                  (["w1-smash: about to overflow a host frame", "> "], None)]
    else:
        script = [(["nacre shell; type help", "> "], "run --mem 12M /bin/w1\r"),
                  (["w1 start", "w1 clocks ok", "w1 random ok", "w1 depth ok", "w1 refusal ok", "w1 overflow ok", "w1 all done in", "> "], None)]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    print(f"w1 programs: {', '.join(f'{k} {len(v)} bytes' for k, v in files.items())}", flush=True)
    print("\n".join(line for line in text.splitlines() if "w1" in line or "fault" in line.lower()), flush=True)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    if smash:
        if "survived" in text or "the call came back" in text or "exited with code" in text:
            problems.append("the program lived through the overflow of a host frame")
        if "w1-smash: the host function is on a fiber stack of the pool: true" not in text:
            problems.append("the host function was not on a fiber stack of the pool")
        crash = re.search(r"w1-smash crashed: write of 0x([0-9a-f]+) at", text)
        if not crash:
            problems.append("the shell did not say that w1-smash crashed on a write")
        else:
            # The address the program printed for the guard page: the fault must be inside it.
            guard = re.search(r"w1-smash: guard page 0x([0-9a-f]+)\.\.0x([0-9a-f]+)", text)
            if not guard:
                problems.append("w1-smash did not print where its guard page is")
            elif not int(guard.group(1), 16) <= int(crash.group(1), 16) < int(guard.group(2), 16):
                problems.append(f"the fault at 0x{crash.group(1)} is not in the guard page 0x{guard.group(1)}..0x{guard.group(2)}")
    elif "w1 refusal ok: " in text:
        if "system-clock" not in text.split("w1 refusal ok: ", 1)[1].split("\n", 1)[0]:
            problems.append("the refusal does not name system-clock")
        if "call stack exhausted" not in text.split("w1 overflow ok: ", 1)[-1].split("\n", 1)[0]:
            problems.append("the overflow of the guest's stack was not `call stack exhausted`")
    problems += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
    problems += host_check(disk)
    os.remove(disk)
    return text, problems


# The exit code of a program the runner refused (wasm/runner/src/command.rs): 0x7fff_fe01, beside the shell's VERSION_MISMATCH.
REFUSED = 0x7fff_fe01


def wasm2_machine():
    """The WebAssembly runner, part 2b (docs/design-wasm-programs.md): a component that is a command, run by `w2` with the
    arguments it was started with and the shell's console: standard output and error, a line of standard input, its exit status, and
    a plain one-line refusal for what it asks and is not given. Built by scripts/wasm-build.sh (W1_DIR)."""
    return dict(shell_files_machine(), name="x86-full-wasm2", runner=run_wasm2, timeout=900, what="cli", wasm=True,
                note="the runner: a command component gets its arguments, stdout, stderr, stdin and exit status; a refusal is one plain line")


def run_wasm2(machine, name, log, timeout):
    """One boot of `full` with `w2` (the folder W1_DIR) on its disk, run five times at the shell."""
    folder = os.environ.get("W1_DIR")
    try:
        if not folder:
            raise OSError("W1_DIR is not set: the part that runs this machine builds its programs with scripts/wasm-build.sh")
        with open(os.path.join(folder, "w2"), "rb") as f:
            files = {"bin/w2": f.read()}
    except OSError as why:
        return "", [f"the test programs are not there: {why}"]
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk)
    posix_pool(disk, files)
    run = "run --mem 12M /bin/w2"
    script = [
        (["nacre shell; type help", "> "], f"{run} hello world\r"),
        (["cli: 3 arguments", "cli: argument 1: [hello]", "cli: argument 2: [world]", "cli: this line is on standard error", "cli: done",
          "exited with code 0", "> "], f"{run} exit 7\r"),
        (["cli: argument 1: [exit]", "exited with code 7", "> "], f"{run} stdin\r"),
        (["cli: waiting for a line"], "typed line\r"),
        (["cli: read 11 bytes [typed line]", "cli: done", "exited with code 0", "> "], f"{run} wall\r"),
        # Refused: the code is above 255, so that no component's own code can be taken for it (REFUSED in wasm/runner/src/command.rs).
        (["w2: refused: the component asked for `", f"exited with code {REFUSED}", "> "], f"{run} trap\r"),
        (["w2: refused: ", "unreachable", f"exited with code {REFUSED}", "> "], f"{run} stuck\r"),
        # Nothing can wake it and no timer is set: a refusal, not a spin.
        (["cli: waiting for what cannot come", "w2: refused: it waits for something that cannot happen", f"exited with code {REFUSED}", "> "],
         f"{run} stdin\r"),
        # The person's Ctrl-C ends a read, a wait and endless output, each with 130.
        (["cli: waiting for a line"], "\x03"),
        (["exited with code 130", "> "], f"{run} pause\r"),
        (["cli: pausing"], "\x03"),
        (["exited with code 130", "> "], f"{run} flood\r"),
        (["cli: flood flood flood"], "\x03"),
        (["exited with code 130", "> "], f"{run} exit 3\r"),
        (["cli: argument 1: [exit]", "exited with code 3", "> "], None),
    ]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    print(f"w2 program: {len(files['bin/w2'])} bytes", flush=True)
    print("\n".join(line for line in text.splitlines() if "cli:" in line or "w2" in line), flush=True)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    # What the runner says before its line (CAN, the colours back) is its own; what follows `refused: ` is the component's to
    # influence, and holds no control character.
    refused = [line.split("w2: refused: ", 1)[1] for line in text.splitlines() if "w2: refused: " in line]
    if len(refused) < 3 or "system-clock" not in refused[0]:
        problems.append(f"the refusal of `wall` does not name system-clock: {refused[:1]}")
    if any("\x1b" in line or "\t" in line or "\x18" in line for line in refused):
        problems.append("a refusal line holds a control character")
    problems += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
    problems += host_check(disk)
    os.remove(disk)
    return text, problems


def wasm3_machine():
    """The WebAssembly runner, part 2c (docs/design-wasm-programs.md): `wasi:filesystem` over exactly the folders the run was given. The
    same program as `x86-full-wasm2`, `w2`, with `fs` as its argument: what a path may be, what a folder given for reading refuses,
    that `.nacre` is not there, the bounds, and what the file service cannot do."""
    return dict(shell_files_machine(), name="x86-full-wasm3", runner=run_wasm3, timeout=900, what="cli", wasm=True,
                note="the runner: a component finds the folders it was given and nothing else, and no path leaves them")


# What the component `fs` says, in order (wasm-guests/cli/src/files.rs).
WASM3_RAW = [
    "fs: preopens: 2 [", "fs: in: dotdot: not-permitted", "fs: in: absolute: not-permitted", "fs: in: down and out: not-permitted",
    "fs: in: dot dot at the end: not-permitted", "fs: in: empty path: no-entry", "fs: in: .nacre: no-entry", "fs: in: below .nacre: no-entry",
    "fs: in: nul in a name: invalid", "fs: in: a name of 300 bytes: name-too-long", "fs: in: no such name: no-entry",
    "fs: in: below a file: not-directory", "fs: in: file as folder: not-directory", "fs: in: the folder itself: ok",
    "fs: in: open a to read: ok", "fs: in: open a to write: read-only", "fs: in: create new: read-only", "fs: in: truncate a: read-only",
    "fs: in: set the size of the open a: read-only", "fs: in: make a folder: read-only", "fs: in: unlink a: read-only",
    "fs: in: remove sub: read-only", "fs: in: rename a: read-only", "fs: in: rename into the writable folder: read-only",
    "fs: in: set times: unsupported", "fs: in: symlink: unsupported", "fs: in: readlink: unsupported", "fs: in: metadata hash: ok", "fs: in: metadata hash of a: ok",
    "fs: in: metadata hash of zzz: no-entry", "fs: in: metadata hash outside: not-permitted",
    "fs: in: sync: ok", "fs: in: open sub: ok", "fs: in: sub: b: ok", "fs: in: sub: dotdot: not-permitted", "fs: in: sub: create: read-only",
    "fs: in: sub: unlink b: read-only",
    "fs: open files: 16 then insufficient-memory", "fs: in: open big: ok", "fs: open files after dropped streams: 16", "bytes: bounded",
    "fs: out: dotdot into in: not-permitted", "fs: out: .nacre: no-entry", "fs: out: create n: ok", "fs: out: create n again: exist",
    "fs: out: open the folder to write: is-directory", "fs: out: set the size of n: ok", "fs: out: make d: ok", "fs: out: make d again: exist",
    "fs: out: create d/x: ok", "fs: out: remove d, not empty: not-empty", "fs: out: unlink d as a file: is-directory",
    "fs: out: remove n as a folder: not-directory", "fs: out: unlink d/x: ok", "fs: out: remove d: ok", "fs: out: unlink none: no-entry",
    "fs: out: rename n over old: ok", "fs: out: open old, now n: ok", "fs: out: old is now n: size 5",
    "fs: out: rename a folder over a file: not-directory", "fs: out: rename a file over a folder: is-directory", "fs: out: make e: ok",
    "fs: out: rename e over sub: exist", "fs: out: remove e: ok", "fs: out: make dot: exist", "fs: out: sync a written file: ok",
    "fs: out: sync data: ok", "fs: out: rename old to moved: ok", "fs: out: the descriptor after the rename: set the size: ok",
    "fs: out: unlink moved: ok", "fs: out: the descriptor after the remove: stat: no-entry", "fs: out: open sub: ok",
    "fs: out: sub: dotdot: not-permitted", "fs: out: sub: keep: ok", "fs: out: sub: create inside: ok", "fs: out: sub: unlink fresh: ok",
    "fs: out: make many: ok", "fs: out: open many: ok", "fs: out: many: made 520, listed 520: all", "fs: out: many: removed 520",
    "fs: out: remove many: ok",
]
WASM3_STD = [
    "fs: std read /in/a: ok first line", "fs: std read /in/big: ok 262144 bytes, sum 18382848", "fs: std list /in: ok a big sub",
    "fs: std read /in/.nacre/x: error NotFound", "fs: std write /in/a: error", "fs: std create /in/new: error",
    "fs: std write to a file open for reading: error", "fs: std write /out/w: ok", "fs: std read /out/w: ok hello",
    "fs: std append /out/w: ok", "fs: std read /out/w again: ok hello world", "fs: std overwrite /out/w: ok",
    "fs: std read /out/w once more: ok new", "fs: std read in two parts: ok ne+w", "fs: std metadata /out/w: ok 3 bytes, file true",
    "fs: std rename /out/w: ok", "fs: std make /out/target: ok", "fs: std rename over /out/target: ok", "fs: std read /out/target: ok new",
    "fs: std make /out/dir: ok", "fs: std remove /out/dir: ok", "fs: std remove /out/target: ok", "fs: std read /out/target again: error NotFound",
    "fs: std list /out: ok sub",
]


HEAP_GROWTH_MOST = 64  # KiB between 1,000 and 10,000 calls of one kind: nothing a call leaves, but the allocator's rounding


def heap_flat(text):
    """The leak test (`cli leak`): after 1,000 and 10,000 calls of each kind the runner says its mapped heap; ten times the calls must
    not map more than `HEAP_GROWTH_MOST` KiB more (a call that leaves a few KB behind would map megabytes)."""
    found = re.findall(r"cli: heap (\w+) (\d+)\s+(?:[^\n]*\n)*?[^\n]*runner: heap mapped (\d+) KiB", text)
    seen = {}
    for kind, count, kib in found:
        seen.setdefault(kind, {})[int(count)] = int(kib)
    problems = []
    for kind in ("stat", "open", "read", "stdout", "sleep"):
        counts = seen.get(kind, {})
        if 1000 not in counts or 10000 not in counts:
            problems.append(f"leak test: no heap figure after 1000 and 10000 calls of '{kind}'")
            continue
        growth = counts[10000] - counts[1000]
        print(f"leak test: {kind}: heap {counts[1000]} KiB after 1000 calls, {counts[10000]} KiB after 10000", flush=True)
        if growth > HEAP_GROWTH_MOST:
            problems.append(f"leak test: '{kind}' mapped {growth} KiB more heap in 9000 more calls (limit {HEAP_GROWTH_MOST})")
    return problems


def run_wasm3(machine, name, log, timeout):
    """One boot of `full` with `w2` (the folder W1_DIR) on its disk and folders `/in` and `/out` on the pool: once with no folder given,
    once with `/in` for reading and `/out` for writing."""
    folder = os.environ.get("W1_DIR")
    try:
        if not folder:
            raise OSError("W1_DIR is not set: the part that runs this machine builds its programs with scripts/wasm-build.sh")
        with open(os.path.join(folder, "w2"), "rb") as f:
            files = {"bin/w2": f.read()}
    except OSError as why:
        return "", [f"the test programs are not there: {why}"]
    files.update({"in/a": b"first line\n", "in/big": b"0123456789abcdef" * 16384, "in/sub/b": b"deeper\n",
                  "in/.nacre/x": b"what the shell goes by\n", "secret/s": b"no\n", "out/old": b"old\n", "out/sub/keep": b"kept\n"})
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk)
    posix_pool(disk, files)
    # The program file (2 MiB of the 4 MiB the shell reads) and `--mem` both come out of the shell's 16 MiB.
    run = "run --mem 11M"
    script = [
        (["nacre shell; type help", "> "], f"{run} /bin/w2 fs\r"),
        # Nothing given: no preopens at all.
        (["fs: preopens: 0 []", "exited with code 0", "> "], f"{run} --read /in --write /out /bin/w2 fs\r"),
        # The heap stays flat: the same call 1,000 and 10,000 times (wasm-guests/cli/src/files.rs `leak`), the runner's mapped heap said after each.
        (WASM3_RAW + WASM3_STD + ["exited with code 0", "> "], f"{run} --read /in /bin/w2 leak\r"),
        # A single file is not a folder: said, and refused with the runner's code.
        (["cli: heap sleep 10000", "cli: leak test done", "exited with code 0", "> "], f"{run} --read /in/a /bin/w2 fs\r"),
        (["w2: refused: /in/a is a file, not a folder", f"exited with code {REFUSED}", "> "], f"{run} /bin/w2 bench\r"),
        # Computing only, to see the speed of Pulley's interpreter in this build (reported, not judged: TCG varies).
        (["cli: bench: fib ", "exited with code 0", "> "], None),
    ]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    print(f"w2 program: {len(files['bin/w2'])} bytes, of which the component {os.path.getsize(os.path.join(folder, 'cli.cwasm'))}", flush=True)
    print("\n".join(line for line in text.splitlines() if "fs:" in line or "w2" in line or "bench" in line), flush=True)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    if text.count("w2: refused") != 1:
        problems.append("the runner refused a component other than the one that names a file (or did not refuse that one)")
    # The second run, the first number of each program that ended: no folder was reached outside the two.
    if re.search(r"fs: [^\n]*secret", text):
        problems.append("a line of the component names the secret folder")
    problems += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
    problems += host_check(disk)
    problems += heap_flat(text)
    # What was given for reading and what was not given at all is as it was, read from the disk by the host.
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    for path in ("in/a", "in/big", "in/sub/b", "in/.nacre/x", "secret/s", "out/sub/keep"):
        cat = subprocess.run([NACRE_FS, "cat", image, path], capture_output=True)
        if cat.returncode != 0 or cat.stdout != files[path]:
            problems.append(f"{path} is not as it was on the disk after the run")
    for path in ("in/new", "in/sub/c", "secret/x", "out/old", "out/many/f0000"):
        if subprocess.run([NACRE_FS, "cat", image, path], capture_output=True).returncode == 0:
            problems.append(f"{path} is on the disk after the run, and should not be")
    os.remove(image)
    os.remove(disk)
    return text, problems


def wasm4_machine():
    """The WebAssembly runner, part 3 (docs/design-wasm-programs.md): `run /bin/cli.cwasm` starts `/bin/wasm-run` with the component as a
    file handed over: told by content, the same words as for a native program (`--mem`, `--read`, `--write`), the component's name in
    the lists and the lines, and plain sentences for what is not a compiled component for this runner."""
    return dict(shell_files_machine(), name="x86-full-wasm4", runner=run_wasm4, timeout=900, what="cli", wasm=True,
                note="`run FILE` of a compiled WebAssembly component: told by content, the runner started with the file handed over")


def run_wasm4(machine, name, log, timeout):
    """One boot of `full` with `/bin/wasm-run`, a component and files that are not one, on the pool."""
    folder = os.environ.get("W1_DIR")
    try:
        if not folder:
            raise OSError("W1_DIR is not set: the part that runs this machine builds its programs with scripts/wasm-build.sh")
        with open(os.path.join(folder, "wasm-run"), "rb") as f:
            runner = f.read()
        with open(os.path.join(folder, "cli.cwasm"), "rb") as f:
            component = f.read()
        with open(os.path.join(folder, "w2"), "rb") as f:
            other = f.read()
    except OSError as why:
        return "", [f"the test programs are not there: {why}"]
    # A component made by another Wasmtime: the engine section holds a zero, the length of the version (2) and the version, `48` (the major
    # version only), and then the engine's flags; the same length, with another number.
    if component.count(b"\x00\x0248") < 1:
        return "", ["the engine section of the component is not where it was: the test cannot make an old one"]
    old = component.replace(b"\x00\x0248", b"\x00\x0247", 1)
    files = {"bin/wasm-run": runner, "bin/cli.cwasm": component, "bin/tool": component, "bin/old.cwasm": old, "bin/other": other,
             "bin/plain.wasm": b"\0asm\x0d\0\x01\0" + bytes(64), "bin/module.wasm": b"\0asm\x01\0\0\0" + bytes(64),
             "bin/fake.cwasm": b"this is text, whatever its name says\n",
             "comp/cli.cwasm": component,
             # A policy that names no memory: a component has 8 MiB, and the policy's question says so.
             "etc/nomem.toml": ("[permissions]\nfs.read = [\"/in\"]\n" + POLICY_REST).encode(),
             # A policy that lets the component write over /bin, where the runner is: refused, as for its own file and libraries.
             "etc/own.toml": ("[permissions]\nfs.write = [\"/bin/../bin\"]\n[limits]\nmemory = \"12MiB\"\n" + POLICY_REST).encode(),
             # A compiled component of 4 MiB and a little: more than the runner maps, less than a program may be (8 MiB).
             "bin/huge.cwasm": component + bytes((4 << 20) + 100_000 - len(component))}
    files.update({"in/a": b"first line\n", "in/big": b"0123456789abcdef" * 16384, "in/sub/b": b"deeper\n",
                  "in/.nacre/x": b"what the shell goes by\n", "secret/s": b"no\n", "out/old": b"old\n", "out/sub/keep": b"kept\n"})
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk)
    posix_pool(disk, files)
    run = "run --mem 11M"
    script = [
        (["nacre shell; type help", "> "], f"{run} /bin/cli.cwasm hello world\r"),
        # The component's name is the one in the lines; the first argument is the path as typed.
        (["cli: 3 arguments", "cli: argument 0: [/bin/cli.cwasm]", "cli: argument 1: [hello]", "cli: done", "cli.cwasm exited with code 0", "> "],
         f"{run} /bin/tool exit 3\r"),
        # Told by its content, not its name.
        (["cli: argument 1: [exit]", "tool exited with code 3", "> "], f"{run} /bin/cli.cwasm wall\r"),
        (["cli.cwasm: refused: the component asked for `", "cli.cwasm was refused or stopped by the WebAssembly runner", "> "], f"{run} /bin/plain.wasm\r"),
        (["not compiled", "nacre-wasm-compile", "not the wasm-tools", "> "], f"{run} /bin/module.wasm\r"),
        (["core module that is not compiled", "> "], f"{run} /bin/old.cwasm\r"),
        (["compiled by Wasmtime 47", "this machine runs Wasmtime 48", "compile it again with nacre-wasm-compile", "> "], f"{run} /bin/fake.cwasm\r"),
        # 12M: with 520 names listed the engine's heap is 8.3 MiB (measured), and 11M left less than a fiber stack of 512 KiB.
        (["not a program", "> "], f"{run} /bin/huge.cwasm\r"),
        (["bytes; the runner takes at most", "(4 MiB)", "though a program may be", "> "], "run --policy /etc/own.toml /comp/cli.cwasm\r"),
        (["refused: with this policy the program could change the WebAssembly runner", "> "], "run /bin/cli.cwasm hello\r"),
        # No --mem: the component has 8 MiB, the least that ran in the sweep of 2026-12-31 (a program has 2 MiB), and a run.
        (["cli: argument 1: [hello]", "cli.cwasm exited with code 0", "> "], "run --mem 4M /bin/cli.cwasm hello\r"),
        # Said, and less than that: refused.
        (["needs more memory than this run has (4096 KiB)", "--mem 8M or more", "> "], f"run --mem 12M --read /in --write /out /bin/cli.cwasm fs\r"),
        (WASM3_RAW + WASM3_STD + ["cli.cwasm exited with code 0", "> "], f"{run} /bin/cli.cwasm pause\r"),
        # The component is what the lists and `end` show, and Ctrl-] takes the console back as for any program.
        (["cli: pausing"], "\x1d"),
        (["console taken back", "is still running", "> "], "list\r"),
        (["cli.cwasm", "> "], "stats\r"),
        (["wasm runner: /bin/wasm-run, ", " bytes, SHA-256 ", "> "], "end 6\r"),
        (["ended 6", "> "], f"{run} /bin/cli.cwasm pause\r"),
        (["cli: pausing"], "\x03"),
        # A policy that names no memory: the 8 MiB is shown.
        (["cli.cwasm exited with code 130", "> "], "inspect --policy /etc/nomem.toml /comp/cli.cwasm\r"),
        (["8 MiB, as the policy names none", "> "], "run /bin/cli.cwasm pause\r"),
        # Two at once with no --mem: the shell of 16 MiB has room for one 8 MiB, and the sentence names what the person did not type.
        (["cli: pausing"], "\x1d"),
        (["console taken back", "is still running", "> "], "run /bin/cli.cwasm pause\r"),
        (["a WebAssembly component is given 8 MiB when nothing says its memory", "domains and threads", "> "], "end 8\r"),
        (["ended 8", "> "], "remove /bin/wasm-run\r"),
        (["> "], "rename /bin/other /bin/wasm-run\r"),
        # Another runner than the one started before in this boot is said, once, and then it starts.
        (["> "], f"{run} /bin/cli.cwasm exit 4\r"),
        (["is not the runner that was started before in this boot", "cli: argument 1: [exit]", "cli.cwasm exited with code 4", "> "], "remove /bin/wasm-run\r"),
        (["> "], f"{run} /bin/cli.cwasm\r"),
        (["which is not on this machine", "> "], None),
    ]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    print(f"wasm-run: {len(runner)} bytes, the component {len(component)}", flush=True)
    print("\n".join(line for line in text.splitlines() if "cli" in line or "wasm" in line or "runner" in line), flush=True)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    # A compiled file is a native program as far as rights go: it is never called sandboxed by WebAssembly.
    if re.search(r"(?i)sandbox", "\n".join(line for line in text.splitlines() if "cli" in line or "wasm" in line or "component" in line)):
        problems.append("the shell calls a component sandboxed")
    problems += check_places(text, machine["places"][1][0], SHELL_FREE) + check_memory(text, machine["ram"])
    # Said once, for the one run that came after the runner was replaced (and not again at the next, the runner being the same).
    if text.count("is not the runner that was started before in this boot") != 1:
        problems.append("the notice of another runner was not said exactly once")
    problems += host_check(disk)
    os.remove(disk)
    return text, problems


def posix_arm_machine():
    machine = log_machine("arm-posix-start", "shell",
                          "arguments, exit codes, `--mem` and what a started program holds, on AArch64")
    return dict(machine, runner=run_posix_arm)


def run_posix_arm(machine, name, log, timeout):
    """One boot of the shell on Arm, which has no disk: the same start block,
    with the program of the image."""
    triple, features = machine["log"]
    kernel = os.path.join(log_target(features), triple, "debug", "kernel")
    os.makedirs(OUT, exist_ok=True)
    made = os.path.join(OUT, name + "-posix.img")
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"), kernel, made], check=True)
    command = [a.replace(ARM_IMAGE, made) for a in machine["command"]]
    assert command != machine["command"]
    script = [
        (["nacre shell; type help", "> "], 'run startcheck exit 5 "two words"\r'),
        (["argument 0: [startcheck]", "argument 1: [exit]", "argument 2: [5]", "argument 3: [two words]",
          "handle console at 0", "handle budget at 31", posix_said(1, "startcheck", 5), "> "],
         "run startcheck reach\r"),
        (["holds places 0 31\n", "files: not there", "network: not there", posix_said(2, "startcheck", 0), "> "],
         "run startcheck write-block\r"),
        (["writing the start block", "startcheck crashed: write of", "> "], "run startcheck heap 4096\r"),
        (["4096 KiB: no memory", posix_said(4, "startcheck", 1), "> "], "run --mem 8M startcheck heap 4096\r"),
        (["4096 KiB: got", posix_said(5, "startcheck", 0), "> "], "run startcheck\r"),
        (["started with nothing", "> "], "run /bin/check\r"),
        # A program that takes all it may of the machine's domains, threads and DMA
        # spaces gets its own share and no more (docs/design-program-limits.md), and
        # another program starts beside it.
        (["there is no file system", "> "], "run startcheck greedy\r"),
        (["startcheck: took 0 domains, then OutOfMemory", "startcheck: took 3 threads, then OutOfMemory",
          "startcheck: took 0 DMA spaces, then OutOfMemory", "startcheck: holding"], "\x1d"),
        # Without USB the shell has always run eight programs at once: three of them
        # holding all they may, and a fourth beside them.
        (["is still running", "> "], "run startcheck greedy\r"),
        (["startcheck: holding"], "\x1d"),
        (["is still running", "> "], "run startcheck greedy\r"),
        (["startcheck: holding"], "\x1d"),
        (["is still running", "> "], "run startcheck exit 2\r"),
        (["exited with code 2", "> "], None),
    ]
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=script)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    problems = [problem] if problem else []
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    return text, problems


def host_reads(disk, path, wanted):
    """What is wrong with the file `path` as `nacre-fs` reads it on the host."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    cat = subprocess.run([NACRE_FS, "cat", image, path], capture_output=True)
    os.remove(image)
    return [] if cat.returncode == 0 and cat.stdout == wanted else [f"{path} is {cat.stdout!r}, not {wanted!r}"]


def host_file_is(disk, path, wanted):
    """As `host_reads`, for a file too large to be shown: lengths and SHA-256."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    cat = subprocess.run([NACRE_FS, "cat", image, path], capture_output=True)
    os.remove(image)
    of = lambda data: f"{len(data)} bytes, sha256 {hashlib.sha256(data).hexdigest()}"
    return [] if cat.returncode == 0 and cat.stdout == wanted else [f"{path} is {of(cat.stdout)}, not {of(wanted)}"]


def shell_net_machine():
    """`shell_files_machine` with a NIC on QEMU's user network as well."""
    machine = shell_files_machine()
    command = []
    skip = False
    for i, arg in enumerate(machine["command"]):
        if skip:
            skip = False
            continue
        if arg == "-net" and machine["command"][i + 1] == "none":
            # The network service refuses to start without a seeded generator.
            command += ["-cpu", "max", "-netdev", "user,id=n0", "-device",
                        f"virtio-net-pci,netdev=n0,addr=0x12,disable-legacy=on,iommu_platform=on,romfile=,mac={NET_MAC}"]
            skip = True
            continue
        command.append(arg)
    return dict(machine, name="x86-full-shell-net", command=command, runner=run_shell_net,
                note="types at the shell: files are fetched from a server on the host, some of them hostile")


def full_net_machine(card):
    """`shell_net_machine` with its own card or an 82576 behind a root port:
    `full` carries both drivers. The controller the boot stick is on is the one
    root claims."""
    machine = shell_net_machine()
    command = list(machine["command"])
    name = "x86-full-shell-net"
    if card == "igb":
        at = command.index("-netdev")
        command[at + 3] = f"igb,netdev=n0,bus=rp,romfile=,mac={NET_MAC}"
        command[at:at] = ["-device", "pcie-root-port,id=rp,chassis=1,addr=0x1d.0,hotplug=off"]
        name += "-igb"
    return dict(machine, name=name, command=command,
                note=f"the shell-net script on `full`, the card {card}")


def full_cards_machine():
    """`full` with more than one card: which driver root keeps
    (`choose_network_driver`). Each card alone is `full_net_machine`'s."""
    machine = full_net_machine("virtio-net")
    return dict(machine, name="x86-full-cards", runner=run_full_cards,
                note="more than one card, refused and shared ones among them; a card that shares its group with "
                     "the USB controller; usb=off")


def run_full_cards(machine, name, log, timeout):
    """A boot for each set of cards: the driver that serves answers a ping."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    at = command.index("-netdev")
    command[at:at + 4] = []
    virtio = f"virtio-net-pci,netdev=n0,disable-legacy=on,iommu_platform=on,romfile=,mac={NET_MAC}"
    old = "virtio-net-pci,netdev=n1,disable-legacy=off,disable-modern=off,romfile="
    port = ["-device", "pcie-root-port,id=rp,chassis=1,addr=0x1d.0,hotplug=off"]
    igb = port + ["-device", "igb,netdev=n1,bus=rp,romfile="]
    nets = ["-netdev", "user,id=n0", "-netdev", "user,id=n1"]
    # `edu` beside a card leaves it not handed out at all; `e1000e`, one that
    # shares its group.
    refused = virtio + ",addr=0x12.0,multifunction=on"
    edu = ["-device", "edu,addr=0x12.1"]
    off_stick = os.path.join(OUT, name + "-off-stick.img")
    make_stick(in_nvme_target(X86_KERNEL, "full"), off_stick, b"usb=off\n")
    # The controller of the other boots, with the boot stick on it, and one
    # beside the card, in its group, in its place.
    shared = list(command)
    controller = shared.index("qemu-xhci")
    shared[controller] = "qemu-xhci,id=x,addr=0x0a.1"
    stick_at = next(i for i, a in enumerate(shared) if a.startswith("usb-storage"))
    shared[stick_at] += ",bus=x.0"
    # What is served, what must be in the log and what must not.
    cases = (
        ("both cards", command, "vnet", nets + ["-device", virtio + ",addr=0x12"] + igb, (), ()),
        ("a virtio-net that may not be handed out and a good igb", command, "igb",
         nets + ["-device", refused] + edu + igb, (), ()),
        ("a virtio-net in a shared group and a good igb", command, "igb",
         nets + ["-device", refused, "-device", "e1000e,addr=0x12.1,romfile="] + igb, (), ()),
        ("a virtio-net that may not be handed out before a good one", command, "vnet",
         nets + ["-device", refused.replace("n0", "n1")] + edu + ["-device", virtio + ",addr=0x13"], (), ()),
        ("an 82576 that may not be handed out before a good one", command, "igb",
         # The first behind a port that shares its device, which the rule
         # refuses; the card's own function cannot be beside another on the
         # root bus.
         nets + ["-device", "pcie-root-port,id=shared,chassis=2,addr=0x1c.0,hotplug=off,multifunction=on",
                 "-device", "pcie-root-port,id=beside,chassis=3,addr=0x1c.1,hotplug=off",
                 "-device", "igb,netdev=n0,bus=shared,romfile="] + igb, (), ()),
        ("a transitional virtio-net first", command, "vnet",
         nets + ["-device", old + ",addr=0x12", "-device", virtio + ",addr=0x13"], (), ()),
        ("the card and the USB controller in one group", shared, "igb",
         # (Not at 0x12: an 82576's virtual functions would not fit above it.)
         ["-netdev", "user,id=n1", "-device", "igb,netdev=n1,addr=0x0a.0,multifunction=on,romfile="],
         ("is switched off: it shares its group",), (" claimed, BAR",)),
        ("usb=off", [a.replace(nvme_file(STICK, "full"), off_stick) for a in command], "vnet",
         ["-netdev", "user,id=n0", "-device", virtio + ",addr=0x12"],
         ("root: usb: off, as the boot options say",), ("root: usb: controller",)),
    )
    texts, problems = [], []
    for what, base, driver, cards, wanted, unwanted in cases:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        with open(log, "wb") as out:
            process = subprocess.Popen(base + cards, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=[
                    (["nacre shell; type help", "> "], None),
                    ([], "ping 10.0.2.2\r"),
                    (["4 of 4 answered", "> "], None),
                ])
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
        texts.append(f"===== {what} =====\n{text}")
        other = "igb" if driver == "vnet" else "vnet"
        found = [problem] if problem else []
        if not re.search(rf"^{driver}: ", text, re.MULTILINE) or re.search(rf"^{other}: ", text, re.MULTILINE):
            found.append(f"the card was not served by {driver} alone")
        found += [f"saw '{wrong}'" for wrong in ("WRONG", "no network", *unwanted) if wrong in text]
        found += [f"no '{line}'" for line in wanted if line not in text]
        problems += [f"{what}: {p}" for p in found + check_memory(text, machine["ram"])]
    if not problems:
        os.remove(disk)
    return "\n".join(texts), problems


class Web:
    """An HTTP server on the host's loopback that says what `answers` has for a
    path, byte for byte, and closes; `asked` is every request."""

    def __init__(self, answers):
        self.answers, self.asked, self.stop = answers, [], threading.Event()
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.listener.settimeout(0.2)
        self.port = self.listener.getsockname()[1]
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def serve(self):
        while not self.stop.is_set():
            try:
                peer, _ = self.listener.accept()
            except OSError:
                continue
            threading.Thread(target=self.answer, args=(peer,), daemon=True).start()

    def answer(self, peer):
        with peer:
            peer.settimeout(60)
            request = b""
            try:
                while not request.endswith(b"\r\n\r\n"):
                    more = peer.recv(4096)
                    if not more:
                        return
                    request += more
                self.asked.append(request)
                path = request.split()[1].decode()
                pieces = self.answers.get(path, b"HTTP/1.0 404 Not Found\r\n\r\nno")
                for piece in [pieces] if isinstance(pieces, bytes) else pieces():
                    peer.sendall(piece)
                peer.shutdown(socket.SHUT_WR)
                while peer.recv(4096):
                    pass
            except OSError:
                pass

    def close(self):
        self.stop.set()
        self.thread.join()
        self.listener.close()


# How long after a fault of `net` the shell may take to say so: under the
# shortest deadline a request has (`lease`, 5 s; `ping` 10 s; rt/src/net.rs).
# Only the fetch step proves that the doorbell is looked at while a request
# waits: a `ping` sleeps between its requests, and a fault that comes then is
# found by the next one's signal to the doorbell.
LOST_S = 4
# How long a command that has nothing to wait for may take: under the shell's
# wait for an address, 10 s.
NO_WAIT_S = 5

# What only the test build `full-crash` may hold.
CRASH_MARKS = (b"crash-net-", b"crash-vnet-", b"TEST BUILD")
# Only `full-nvme-mute-test`'s disk driver says it (user/src/blockserve.rs).
INFO_MUTE_MARK = b"INFO-MUTE TEST"
# What the USB programs say of their test hooks: only in the kernels
# `usb-restart-test` and `full-crash`.
USB_HOOKS_MARK = b"as the test asks"
# What only a kernel built with `fixed-layout` says (rt/src/aslr.rs): its
# programs are at the same addresses every boot. No stick has it.
FIXED_MARK = b"fixed layout build"
# What the `qemu-port-bars-test` build says, and no other.
PORTS_MARK = "pci: PORTS TEST: the BARs of QEMU's root ports are cleared"
# What the `ap-panic-test` build panics with, and no other.
AP_PANIC = "ap-panic-test: cores 1 and 2 panic at once, on purpose"
# What the `ap-stack-test` build says before core 1 overflows, and no other.
AP_STACK = "ap-stack-test: core 1 overflows its stack, on purpose"


def crash_marks(kind):
    """Which of `CRASH_MARKS` the kernel of the NVMe kind `kind` carries, its
    programs included."""
    with open(in_nvme_target(X86_KERNEL, kind), "rb") as f:
        image = f.read()
    return [mark.decode() for mark in CRASH_MARKS if mark in image]


# docs/design-one-kernel.md stage 4: `stick [folder]`. The names are what a
# stick may say: a space, and bytes that would drive a terminal.
STICK_NAMES = {"HELLO.TXT": b"hello, world\n", "EMPTY": {}, "MY NOTES.TXT": b"x" * 7, "HOSTILE.TXT": b"h",
               "DOCS": {"NOTE.TXT": b"a note\n", "DEEP": {"B.BIN": bytes(4096)}},
               "BIG": {f"F{n:03}.DAT": b"" for n in range(600)},
               "CRASH.ME": {"A.TXT": b"a"}, "KILL.DSK": {"A.TXT": b"a"}}
# What `HOSTILE.TXT` is renamed to in the image: clear the screen, and the
# one-byte CSI.
STICK_HOSTILE = b"\x1b[2J\x9b\x07 \x7fEXT"


# A folder of long names, one that the screen cannot show, two that look alike,
# one whose entries are damaged and one that would drive the terminal.
STICK_LONG = {("Meeting notes.txt", "MEETIN~1TXT"): b"notes of a meeting\n",
              ("caf\u00e9 menu.txt", "CAFE~1  TXT"): b"menu\n",
              ("twin name.txt", "TWINNA~1TXT"): b"first",
              ("Twin Name.txt", "TWINNA~2TXT"): b"second!",
              ("a damaged name.txt", "DAMAGE~1TXT"): b"d",
              ("a\x1b[2J b.txt", "HOSTIL~1TXT"): b"h"}
STICK_LONG_FOLDER = ("Long names", "LONGNA~1   ")


def stick_damaged(volume):
    """`volume` with a wrong checksum before `a damaged name.txt`."""
    out = bytearray(volume)
    assert volume.count(b"DAMAGE~1TXT") == 1
    out[volume.index(b"DAMAGE~1TXT") - 32 + 13] ^= 1
    return bytes(out)


def stick_disk(volume, kind=0x0C):
    """An MBR disk with `volume` as its one partition, of type `kind`."""
    disk = bytearray(USB_FIRST * SECTOR)
    struct.pack_into("<B3sB3sII", disk, 446, 0, b"\0\0\0", kind, b"\0\0\0", USB_FIRST, len(volume) // SECTOR)
    disk[510:512] = b"\x55\xaa"
    return bytes(disk) + volume


def stick_scattered(volume, folder):
    """`volume` with the clusters of the root's folder `folder` out of order,
    so that each is read by a request of its own."""
    reserved = struct.unpack_from("<H", volume, 14)[0]
    fat_sectors = struct.unpack_from("<I", volume, 36)[0]
    start = (reserved + 2 * fat_sectors) * SECTOR
    out = bytearray(volume)
    root = volume[start:start + SECTOR]
    at = root.index(folder.ljust(11).encode())
    first = struct.unpack_from("<H", root, at + 20)[0] << 16 | struct.unpack_from("<H", root, at + 26)[0]
    chain = [first]
    while (after := struct.unpack_from("<I", volume, reserved * SECTOR + 4 * chain[-1])[0]) < 0x0FFFFFF8:
        chain.append(after)
    # The first stays, as the folder's entry names it; the rest run backwards.
    places = chain[:1] + chain[:0:-1]
    for logical, place in zip(chain, places):
        out[start + (place - 2) * SECTOR:start + (place - 1) * SECTOR] = \
            volume[start + (logical - 2) * SECTOR:start + (logical - 1) * SECTOR]
    for table in (reserved, reserved + fat_sectors):
        for place, after in zip(places, places[1:] + [0x0FFFFFFF]):
            struct.pack_into("<I", out, table * SECTOR + 4 * place, after)
    return bytes(out)


def stick_contents(kind):
    if kind == "ntfs":
        volume = bytearray(2048 * SECTOR)
        volume[3:11], volume[510:512] = b"NTFS    ", b"\x55\xaa"
        return stick_disk(bytes(volume), 0x07)
    volume = usb_volume({**STICK_NAMES, STICK_LONG_FOLDER: STICK_LONG})
    assert volume.count(b"HOSTILE TXT") == 1 and len(STICK_HOSTILE) == 11
    volume = stick_damaged(volume.replace(b"HOSTILE TXT", STICK_HOSTILE))
    if kind == "slow":
        volume = stick_scattered(volume, "BIG")
    return stick_disk(volume, 0xEF if kind == "efi" else 0x0C)


def plain_serial(log):
    """A serial log without colours and what ends an open line."""
    return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0\x18]", "", log_text(log))


# What starts a line of the kernel's log or of a part's, on a serial line.
LOG_STARTS = r"\[kernel\] |root: |xhci: |usbread: |usbdisk: |files: |vnet: |(?<![a-z])net: |block: |kernel panic: |fault: "
# What else writes to the log in the boots that type: their lines are pieces too, for the matcher (not for what `LOG_STARTS` is used for).
LOG_PIECE_STARTS = LOG_STARTS + r"|nvme: |igb: |usbnet: |console: "
# Where a piece of the log begins, in the middle of a line of the shell's or at a line's start. The kernel ends the open line before its own
# (docs/terminal.md): CAN, the plain colours and a line's end, each if it was needed, and then its line.
LOG_PIECE = re.compile(r"\x18?(?:\x1b\[0m)?\n?(?:" + LOG_PIECE_STARTS + ")")


def whole_lines(text):
    """The log lines of `text` that do not start their line."""
    return [f"a log line starts inside a line: {line[:160]!r}"
            for line in text.split("\n") if re.search(rf"(?<=.)({LOG_STARTS})", line)][:3]


def prompt_is_back(output, wait):
    """Whether the shell's prompt ends what was said, with no key pressed
    since the log cut it. It has 10 seconds."""
    until = time.monotonic() + 10
    wait(lambda: output().endswith("> ") or time.monotonic() > until, "prompt")
    return output().endswith("> ")


def full_console_machine():
    machine = usb_keyboard_machine("x86-full-console", "full",
                                   "long listings while USB devices come and go: every line of the shell and of the "
                                   "log is whole; then a panic in the middle of a listing")
    return dict(machine, runner=run_full_console)


def run_full_console(machine, name, log, timeout):
    """The shell lists a folder of 500 names, again and again, while mice are
    plugged and pulled behind a hub, which the log tells of. One mouse a port:
    a port that keeps coming back is turned off. Then a panic (an NMI) comes in
    the middle of a listing."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    problems = []
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    make_stick(in_nvme_target(X86_KERNEL, machine["kernel"]), stick, KBD_OPTIONS)
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    # What `rings_under_attack` runs: the image of `full` does not have it.
    posix_pool(disk, {"bin/check": startcheck_elf()})
    image = os.path.join(OUT, f"stick-{name}.img")
    with open(image, "wb") as f:
        f.write(stick_contents("fat"))
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-device", "usb-kbd,id=k1,bus=usb.0,port=2",
        "-drive", f"if=none,id=listed,format=raw,file={image}",
        "-device", "usb-storage,id=listed,drive=listed,bus=usb.0,port=1,removable=on",
        "-device", "usb-hub,bus=usb.0,port=3",
    ]
    rounds, listed = 12, ""
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return plain_serial(log)

            def wait(ready, what):
                while True:
                    found = ready()
                    if found:
                        return found
                    if process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} (ended or out of time)")
                    time.sleep(0.05)

            def serial(text):
                process.stdin.write(text.encode())
                process.stdin.flush()

            monitor = Monitor(path, process)
            wait(lambda: "the stick is served" in output() and "xhci idle: " in output(), "stick")
            time.sleep(3.5)
            start, turns, turned = len(output()), 0, 0.0
            for n in range(1, rounds + 1):
                mark = len(output())
                serial("files VOLUME-0000:big\r")

                # The last name, the end of the list and the prompt. Not by a
                # count: a line that was cut is written again.
                def listed_all():
                    after = output()[mark:]
                    end = after.find("  F499.DAT  0 bytes\n")
                    cut = after.find("the list is cut here", end)
                    return end >= 0 and cut >= 0 and "> " in after[cut:]

                # The log goes on until then.
                while not listed_all():
                    # 32 plugs at most, four a port.
                    if time.monotonic() - turned >= 0.4 and turns < 64:
                        said = monitor.command(f"device_add usb-mouse,id=m{turns // 2},bus=usb.0,port=3.{turns // 2 % 8 + 1}"
                                               if turns % 2 == 0 else f"device_del m{turns // 2}")
                        if "Error" in said:
                            raise OSError(f"the mouse: {said!r}")
                        turns, turned = turns + 1, time.monotonic()
                    # Ends a listing that a mixed line leaves without its end.
                    if process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no end of listing {n} (ended or out of time)")
                    time.sleep(0.05)
            time.sleep(2)
            listed = output()[start:]
            # A prompt that waits, and a mouse of its own on the last port.
            settled(output, wait)
            mark = len(output())
            said = monitor.command("device_add usb-mouse,id=idle,bus=usb.0,port=4")
            if "Error" in said:
                raise OSError(f"the mouse: {said!r}")
            wait(lambda: "root: usb: " in output()[mark:], "the log of the mouse")
            settled(output, wait)
            if not prompt_is_back(output, wait):
                problems.append(f"a prompt the log cut did not come back: {output()[mark:][-300:]!r}")
            problems += rings_under_attack(output, wait, serial)
            # How long the pictures of the kernel's strip took is in its log.
            # Nothing of the answer before is still being written: its prompt would end the wait for this one.
            settled(output, wait)
            start_of_log = len(output())
            serial("log\r")
            for _ in range(80):
                seen = len(output())
                wait(lambda: LOG_MORE in output()[seen:] or "\n> " in output()[seen:], "a screenful of the log")
                if LOG_MORE not in output()[seen:]:
                    break
                serial("\r")
            said = re.findall(r"screen: the kernel's strip drawn [^\n]*", output()[start_of_log:])
            if not said:
                problems.append("the log does not say how long the kernel's strip took to draw")
            print("\n".join(said[-3:]), flush=True)
            mark = len(output())
            serial("files VOLUME-0000:big\r")
            wait(lambda: "F100.DAT" in output()[mark:], "the listing that is to be cut by a panic")
            monitor.command("nmi")
            wait(lambda: re.search(r"kernel panic: [^\n]*\n", output()), "the panic")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    if not problems:
        lines = listed.split("\n")
        short = [n for n in range(500) if lines.count(f"  F{n:03}.DAT  0 bytes") < rounds]
        if short:
            problems.append(f"not {rounds} times whole: {len(short)} names of the listings, F{short[0]:03}.DAT first")
        # Else the test has tested nothing.
        within = len(re.findall(r"DAT  0 bytes[^\n]*\n(?:[^\n]*\n){0,3}?root: usb: ", listed))
        if within < 3:
            problems.append(f"the log came into a listing {within} times only")
        problems += whole_lines(output())
        os.remove(disk)
        os.remove(image)
    return log_text(log), problems


def rings_under_attack(output, wait, serial):
    """Programs that hand the console their text in rings
    (docs/design-console-stream.md), and behave badly: one that floods, ended
    by Ctrl-C, and one that is deaf to it, taken from with Ctrl-]; one that
    faults with text the console has not taken; and one that sends what is no
    ring. After each the shell answers. The problems."""
    problems = []

    def after(mark, *wanted):
        """Waits for `wanted`, in order, and a prompt behind them; what was said."""
        def there():
            said, at = output()[mark:], 0
            for want in wanted:
                at = said.find(want, at)
                if at < 0:
                    return False
                at += len(want)
            # The prompt that ends the answer stands at the start of a line: a line of the answer itself (`help` has
            # `run </path> [args]`) has a "> " inside it, and was taken for it.
            # (From the last character of what was waited for, which may be the newline the prompt begins after.)
            return "\n> " in said[max(at - 1, 0):] and said

        return wait(there, f"{wanted!r} and a prompt")

    def answers():
        mark = len(output())
        serial("help\r")
        after(mark, "take the terminal back\n")

    # Ctrl-C: the program's own to hear, at once although it floods.
    mark = len(output())
    serial("run /bin/check flood\r")
    wait(lambda: "\nflood 500\n" in output()[mark:], "the flood")
    pressed = time.monotonic()
    serial("\x03")
    after(mark, "startcheck: interrupted\n", "exited with code 3\n")
    if time.monotonic() - pressed > 10:
        problems.append(f"Ctrl-C took {time.monotonic() - pressed:.0f} s to end a flood")
    answers()

    mark = len(output())
    serial("run /bin/check flood 1\r")
    wait(lambda: "\nflood 500\n" in output()[mark:], "the second flood")
    serial("\x1d")
    said = after(mark, "console taken back: ")
    number = re.search(r"taken back: (\d+) is still running", said)
    if not number:
        return problems + [f"the deaf flood was not taken from: {said[-300:]!r}"]
    taken = len(output())
    answers()
    if "\nflood " in output()[taken:]:
        problems.append("the flood went on after it was taken from")
    mark = len(output())
    serial(f"end {number.group(1)}\r")
    after(mark, f"ended {number.group(1)}\n")

    mark = len(output())
    serial("run /bin/check unread\r")
    said = after(mark, "unread 199\n", "check crashed: write of")
    missing = [n for n in range(200) if f"unread {n}\n" not in said]
    if missing:
        problems.append(f"{len(missing)} lines written before a crash are missing, unread {missing[0]} first")
    answers()

    mark = len(output())
    serial("run --mem 8M /bin/check hostile\r")
    after(mark, "their places come back: ok\n", "and a ring is taken on: ok\n", "exited with code 0\n")
    answers()
    return problems


def console_lines_machine(machine):
    """A shell of `machine` that takes the console back from programs it
    started, and prints while they write to the log and end."""
    shell = shell_machine(machine)
    return dict(shell, name=machine["name"] + "-console", runner=run_console_lines, shell=False,
                note="programs are taken back from and end while the shell prints: the kernel's lines and the shell's are whole, and what a program says after it lost its console is said nowhere")


def run_console_lines(machine, name, log, timeout):
    problems = []
    deadline = time.monotonic() + timeout
    spinners = 6
    with open(log, "wb") as out:
        process = subprocess.Popen(machine["command"], stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return plain_serial(log)

            def wait(ready, what):
                while not ready():
                    if process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} (ended or out of time)")
                    time.sleep(0.02)

            def serial(text):
                process.stdin.write(text.encode())
                process.stdin.flush()

            wait(lambda: "nacre shell; type help" in output() and "> " in output(), "the shell")
            time.sleep(1)
            # They never give up the CPU, and are taken back from at once: each
            # writes and ends later, on a core of its own.
            for n in range(1, spinners + 1):
                serial("run spinner\r")
                wait(lambda: f"started {n}" in output()
                     and output().count("spinner: started") >= n, f"spinner {n}")
                serial("\x1d")
                wait(lambda: f"taken back: {n} " in output(), f"the console back from spinner {n}")
            # `help` goes out until the last of them has ended.
            # One at a time, so that no echo of typing ahead tears a line.
            sent = 0
            while len(re.findall(r"spinner exited", output())) < spinners:
                sent += 1
                mark = len(output())
                serial("help\r")
                wait(lambda: "take the terminal back\n" in output()[mark:], f"help {sent}")
            time.sleep(1)
            # One more, whose end cuts a prompt that waits.
            serial("run spinner\r")
            wait(lambda: output().count("spinner: started") > spinners, "the last spinner")
            serial("\x1d")
            wait(lambda: re.search(rf"taken back: {spinners + 1} [^\n]*\n[^\n]*> $", output()), "a prompt")
            wait(lambda: len(re.findall(r"spinner exited", output())) > spinners, "its end")
            time.sleep(1)
            if not prompt_is_back(output, wait):
                problems.append(f"a prompt the log cut did not come back: {output()[-300:]!r}")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    text = plain_serial(log)
    if not problems:
        lines = text.split("\n")
        for line in ("stats       counters", "run <name>  start a program"):
            # It may stand behind the prompt, but every one is whole: a line the
            # log cut is written again from its start.
            whole = sum(1 for said in lines if said.endswith(line))
            if whole < sent:
                problems.append(f"'{line}' is a whole line {whole} times of {sent}")
        ends = len(re.findall(r"^\[kernel\] spinner exited, preempted \d+ times, used [\d.]+ ms CPU, ran on cores [\d, ]+?(?:, \d+ direct switches)?$",
                              text, re.MULTILINE))
        said = sum(1 for line in lines if line == "spinner: finished")
        if ends != spinners + 1:
            problems.append(f"{ends} whole lines of the kernel's, for {spinners + 1}")
        # A program of the shell has no right to the log, and the console it was lent is taken back
        # before it ends: its last line is said nowhere. It ended (`ends`), so it did try.
        if said:
            problems.append(f"{said} lines of a program of the shell reached the log or the console it had lost")
        problems += whole_lines(text)
    return log_text(log), problems


def full_stick_machine(name, kind, note):
    machine = usb_keyboard_machine(name, kind, note)
    return dict(machine, runner=run_full_stick)


def run_full_stick(machine, name, log, timeout):
    """One boot with sticks plugged and pulled, and, without the faults, a
    second with a stick on the keyboard's port."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    crash = machine["kernel"] == "fullcrash"
    text, problems = full_stick_boot(machine, name, log, timeout, crash, False)
    if not crash and not problems:
        first = text
        text, problems = full_stick_boot(machine, name, log, timeout, crash, True)
        text = first + "===== a stick on the keyboard's port =====\n" + text
        with open(log, "w") as f:
            f.write(text)
    return text, problems


def settled(output, wait, quiet_s=3.5):
    """Waits until nothing has been said for 3.5 s: a restart is then through
    with its lines, and what is typed or looked for next is not mixed into
    them. The kernel and the shell write to the one port byte by byte, so that
    a line of either can be cut in two by the other's."""
    said, since = -1, 0.0

    def quiet():
        nonlocal said, since
        now = len(output())
        if now != said:
            said, since = now, time.monotonic()
        return time.monotonic() - since >= quiet_s

    wait(quiet, f"{quiet_s} s of quiet")


def idle(output, wait, serial, quiet_s=3.5):
    """The one way to wait for the end of a command that made a part say
    something while the shell answered: its prompt may be cut anywhere, so it
    is not waited for. Waits for the lines to be over, presses Enter, and waits
    for the prompt that is then the last of all; again, if a late line has come
    after it. A caller waits for the part's lines, or the restart, first."""
    settled(output, wait, quiet_s)
    serial("\r")
    said, since = -1, 0.0

    def ready():
        nonlocal said, since
        now = output()
        if len(now) != said:
            said, since = len(now), time.monotonic()
        if time.monotonic() - since < quiet_s:
            return False
        if now.endswith("> "):
            return True
        # A lease, say, that was asked for again a while after the restart.
        serial("\r")
        since = time.monotonic()
        return False

    wait(ready, "a prompt after all was said")


def unmarked(text):
    """Serial text without colours and what ends an open line, nor the start of
    a colour that is all that has come of it."""
    return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b(\[[0-9;?]*)?$|[\r\0\x18]", "", text)


def of_the_line(behind, line):
    """Whether what stands behind a prompt is `line`, whole or in part: that
    prompt is one the console wrote again under a line of the log, with what
    was typed so far, and not the one that follows the command."""
    typed = unmarked(behind).split("\n", 1)[0]
    return typed != "" and line.startswith(typed)


def prompt_behind(said, line, prompt="\n> "):
    """Of `said`, what was printed since `line` was entered: `None` while the
    prompt that follows the command has not come, and then whether something
    was said after it. It comes after the line's last echo that is whole, with
    its end, and has nothing of the line behind it."""
    said = unmarked(said)
    done = said.rfind(line + "\n")
    if done < 0:
        return None
    at = said.find(prompt, done + len(line))
    while at >= 0:
        behind = said[at + len(prompt):]
        if not of_the_line(behind, line):
            return behind != ""
        at = said.find(prompt, at + 1)
    return None


def prompt_after(output, wait, serial, mark, line, prompt="\n> "):
    """Waits for the prompt after `line`, entered at `mark` (`prompt_behind`).
    One that is the last thing said is taken once it has stayed so for 0.3 s:
    a line written again comes in pieces. If none comes and all is quiet for
    5 s, `idle` gets another."""
    said, since = -1, 0.0

    def ready():
        nonlocal said, since
        now = output()
        more = prompt_behind(now[mark:], line, prompt)
        if more:
            return True
        if len(now) != said:
            said, since = len(now), time.monotonic()
        return time.monotonic() - since >= (5 if more is None else 0.3)

    wait(ready, f"the end of '{line}'")
    if prompt_behind(output()[mark:], line, prompt) is None:
        idle(output, wait, serial)


def full_stick_boot(machine, name, log, timeout, crash, on_keyboard):
    problems = []
    kind = machine["kernel"]
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    make_stick(in_nvme_target(X86_KERNEL, kind), stick, b"usb-keyboard=2\n" if on_keyboard else KBD_OPTIONS)
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
    ]
    # Each stick has an image of its own, writable, so that one that was
    # written would show; `slow` is read at 5 requests a second.
    kinds = {"first": "fat", "second": "fat", "slow": "slow", "ntfs": "ntfs", "efi": "efi", "behind": "fat",
             "beside": "fat", "card": "fat"}
    images, sums, captures = {}, {}, {}
    for one, content in kinds.items():
        images[one] = os.path.join(OUT, f"stick-{one}-{name}.img")
        captures[one] = os.path.join(OUT, f"stick-{one}-{name}.pcap")
        data = stick_contents(content)
        with open(images[one], "wb") as f:
            f.write(data)
        sums[one] = binascii.crc32(data)
        with contextlib.suppress(FileNotFoundError):
            os.remove(captures[one])
        throttle = ",throttling.iops-total=5" if one == "slow" else ""
        # The card is put into its reader later.
        if one != "card":
            command += ["-drive", f"if=none,id={one},format=raw,file={images[one]}{throttle}"]
    if on_keyboard:
        command += ["-device", f"usb-storage,id=first,drive=first,bus=usb.0,port=2,pcap={captures['first']}"]
    else:
        command += ["-device", "usb-kbd,id=k1,bus=usb.0,port=2"]
    if crash:
        # There from the boot, with the keyboard: which is looked after first.
        command += ["-device", f"usb-storage,id=first,drive=first,bus=usb.0,port=1,pcap={captures['first']}"]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(log))

            def whole():
                text = output()
                return text[:text.rfind("\n") + 1]

            def wait(ready, what):
                while True:
                    found = ready()
                    if found:
                        return found
                    stop = PANIC.search(output()) or re.search(r"(root|xhci|usbkbd|usbread|shell|console): WRONG.*$",
                                                               whole(), re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            def until(pattern, count=1):
                def ready():
                    found = lines_found(pattern, whole())
                    return found if len(found) >= count else None
                return wait(ready, f"'{pattern}' times {count}")

            def seen(text, count=1):
                wait(lambda: output().count(text) >= count, f"'{text}' times {count}")

            def serial(text):
                process.stdin.write(text.encode())
                process.stdin.flush()

            monitor = Monitor(path, process)

            def type_text(text):
                for c in text:
                    key = TYPED_KEYS.get(c) or (f"shift-{c.lower()}" if c.isupper() else c)
                    monitor.command(f"sendkey {key} 20")
                    time.sleep(0.12)

            def answered(line, expected, typed=False):
                """Enters `line` and waits for the prompt after it: what it
                printed holds each of `expected`."""
                mark = len(output())
                (type_text if typed else serial)(line + ("\n" if typed else "\r"))
                # The next prompt; a line of the kernel's may follow it.
                prompt_after(output, wait, serial, mark, line)
                said = output()[mark:]
                missing = [e for e in expected if e not in said]
                if missing:
                    raise OSError(f"'{line}' did not say {missing}: {said[-600:]!r}")
                return said

            served = r"root: usb: port {}: the stick is served, \d+ blocks, \d+ ms after it was listed$"
            counts = {}

            def plug(one, port=1):
                counts[port] = counts.get(port, 0) + 1
                said = monitor.command(f"device_add usb-storage,id={one},drive={one},bus=usb.0,port={port},"
                                       f"removable=on,pcap={captures[one]}")
                if "Error" in said:
                    raise OSError(f"the stick {one} was not plugged: {said!r}")

            def plugged(one, port=1):
                plug(one, port)
                until(served.format(port), counts[port])
                # What is said of the idle controller comes after this, and
                # would be printed into a listing's lines.
                time.sleep(3.5)

            def unplug(one):
                gone = len(lines_found(USB_GONE, whole()))
                monitor.command(f"device_del {one}")
                until(USB_GONE, gone + 1)
                time.sleep(1)

            demos = 0

            def keyboard_types():
                nonlocal demos
                demos += 1
                mark = len(output())
                type_text("run demo\n")
                wait(lambda: "demo: type a line: " in output()[mark:], "the demo's prompt")
                type_text(f"still {demos}\n")
                until(rf"demo: you typed: still {demos}(?=\[|$)")
                time.sleep(1)

            until(r"files: opened a pool .* sessions at most.*$")
            if on_keyboard:
                until(r"root: usb: port 2: a stick on the keyboard's port; never driven$")
                time.sleep(3)
                answered("files VOLUME-0000:", ["there is no volume VOLUME-0000"])
                if re.search(r"the stick is served", whole()):
                    problems.append("a stick on the keyboard's port was served")
            else:
                until(KBD_TYPES)
                until(r"xhci idle: .*$")
                time.sleep(2)
                if not crash:
                    answered("help", ["files NAME:[folder]  a path that begins"])
                    answered("files VOLUME-0000:", ["there is no volume VOLUME-0000"])
                listing = ["  HELLO.TXT  13 bytes", "  EMPTY/", "  MY NOTES.TXT  7 bytes", "  DOCS/", "  BIG/",
                           "  \\x1b[2J\\x9b\\x07 \\x7f.EXT  1 bytes", "  Long names/"]
            if crash:
                counts[1] = 1
                until(served.format(1))
                time.sleep(3.5)
                answered("files VOLUME-0000:", ["  CRASH.ME/", "  KILL.DSK/"])
                for folder, said in (("CRASH.ME", r"usbread: ending, as the test asks$"),
                                     ("KILL.DSK", r"root: usb: ending usbdisk, as the test asks$")):
                    before = counts[1]
                    mark = len(output())
                    serial(f"files VOLUME-0000:{folder}\r")
                    until(said)
                    counts[1] = before + 1
                    until(served.format(1), counts[1])
                    until(WORKING_AGAIN, counts[1] - 1)
                    idle(output, wait, serial)
                    if not said_in("the stick is gone", output()[mark:]):
                        raise OSError(f"'stick {folder}' did not say that the stick is gone")
                    answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes", "  DEEP/"])
                    keyboard_types()
                until(r"root: usb: port 1: usbread ended$")
                # The keyboard's driver started again beside the stick's two
                # programs, which go on: the most places the USB supervisor
                # holds.
                stick_ends = r"root: usb: port 1( device \d+: gone|: (usbread|the stick's driver) ended)$"
                before = re.findall(stick_ends, whole(), re.MULTILINE)
                monitor.command("sendkey shift-f12 500")
                until(r"root: usb: port 6: the keyboard's driver ended$")
                until(KBD_TYPES, 2)
                until(TYPING_AGAIN)
                # What is said of the idle controller is not to land in a line
                # that is waited for.
                time.sleep(3.5)
                keyboard_types()
                if re.findall(stick_ends, whole(), re.MULTILINE) != before:
                    problems.append("the keyboard's driver took the stick's programs with it")
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes"])
            elif not on_keyboard:
                plugged("first")
                answered("files VOLUME-0000:", listing, typed=True)
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes", "  DEEP/"], typed=True)
                answered("files VOLUME-0000:/DOCS/DEEP/", ["  B.BIN  4096 bytes"])
                long_listing = ["  Meeting notes.txt  19 bytes", "  caf\\u{e9} menu.txt [CAFE~1.TXT]  5 bytes",
                                "  twin name.txt  5 bytes", "  Twin Name.txt [TWINNA~2.TXT]  7 bytes",
                                "  DAMAGE~1.TXT  1 bytes", "  HOSTIL~1.TXT  1 bytes"]
                answered('files "VOLUME-0000:long names"', long_listing, typed=False)
                answered("files VOLUME-0000:LONGNA~1", long_listing)
                answered("files VOLUME-0000:empty", ["nothing there"])
                answered("files VOLUME-0000:hello.txt", ["not found on the stick"])
                # Refused commands leave their session without a CLOSE, the
                # buffer taken back under `usbread`.
                for _ in range(4):
                    answered("files VOLUME-0000:nope", ["not found on the stick"])
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes"])
                said = answered("files VOLUME-0000:big", ["  F000.DAT  0 bytes", "  F499.DAT  0 bytes",
                                              "the list is cut here, after 500 names"])
                if "F500" in said:
                    problems.append("the list was not cut")
                answered("files VOLUME-0000:a b", ["too many arguments"])
                keyboard_types()
                unplug("first")
                answered("files VOLUME-0000:", ["there is no volume VOLUME-0000"])
                # One that cannot be read is kept while it is alone, and makes
                # way for one that waits.
                plugged("ntfs")
                answered("volumes", ["NTFS, which is not read"])
                plug("second", 4)
                until(r"root: usb: port 4: a second stick; it waits until the first is taken out$")
                until(r"root: usb: port 1: this stick cannot be read; it makes way for another$")
                until(served.format(4))
                time.sleep(3.5)
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes"])
                unplug("second")
                counts[1] += 1
                until(served.format(1), counts[1])
                time.sleep(3.5)
                answered("volumes", ["NTFS, which is not read"])
                unplug("ntfs")
                plugged("efi")
                time.sleep(1)
                answered("volumes", ["a boot stick, which is not read"])
                unplug("efi")
                # Ctrl-C and a pull, on a stick that is slow enough for both.
                plugged("slow")
                time.sleep(2)
                mark = len(output())
                serial("files VOLUME-0000:big\r")
                time.sleep(2)
                serial("\x03")
                wait(lambda: re.search(r"interrupted[^\n]*\n> ", output()[mark:]), "Ctrl-C's end")
                if "the list is cut" in output()[mark:]:
                    problems.append("Ctrl-C did not stop the listing")
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes"])
                mark = len(output())
                serial("files VOLUME-0000:big\r")
                time.sleep(2)
                monitor.command("device_del slow")
                ends = ("the stick is gone", "the stick failed", "there is no stick", "there is no volume",
                        "the stick was changed or its reader restarted")
                until(r"root: usbdisk: ended with the stick gone$", 5)
                idle(output, wait, serial)
                if not any(said_in(e, output()[mark:]) for e in ends):
                    raise OSError(f"a listing whose stick was pulled did not end with one of {ends}")
                if "the list is cut" in output()[mark:]:
                    problems.append("the stick was not pulled in the middle")
                answered("files VOLUME-0000:", ["there is no volume VOLUME-0000"])
                keyboard_types()
                # Behind a hub: served like any other, one at a time, and
                # pulled with the whole hub. The hub is on the controller's
                # port 7.
                said = monitor.command("device_add usb-hub,id=hub,bus=usb.0,port=3")
                if "Error" in said:
                    raise OSError(f"the hub was not plugged: {said!r}")
                until(r"root: usb: port 7 device \d+: full speed, .*$")
                plug("behind", "3.1")
                until(served.format(r"7\.1"))
                time.sleep(3.5)
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes", "  DEEP/"])
                plug("beside", "3.2")
                until(r"root: usb: port 7\.2: a second stick; it waits until the first is taken out$")
                time.sleep(3.5)
                answered("files VOLUME-0000:", listing)
                ended = len(lines_found(r"root: usbdisk: ended with the stick gone$", whole()))
                monitor.command("device_del hub")
                until(r"root: usbdisk: ended with the stick gone$", ended + 1)
                until(r"root: usb: port 7 device \d+: gone$")
                time.sleep(2)
                answered("files VOLUME-0000:", ["there is no volume VOLUME-0000"])
                if re.search(served.format(r"7\.2"), whole(), re.MULTILINE):
                    problems.append("the stick that waited behind the hub was served")
                keyboard_types()
                # An empty reader, whose driver waits; a card is put in while
                # the keyboard, plugged again, is being started.
                monitor.command("drive_add 0 if=none,id=reader")
                said = monitor.command("device_add usb-storage,id=c1,drive=reader,removable=on,bus=usb.0,port=1")
                if "Error" in said:
                    raise OSError(f"the reader was not plugged: {said!r}")
                until(r"root: usb: port 1: an empty drive; its driver waits for a medium$")
                time.sleep(3.5)
                types = len(lines_found(KBD_TYPES, whole()))
                monitor.command("device_del k1")
                until(KBD_LEFT)
                time.sleep(1)
                monitor.command("device_add usb-kbd,id=k9,bus=usb.0,port=2")
                said = monitor.command(f"change reader {images['card']} raw")
                if "Error" in said:
                    raise OSError(f"the card was not put in: {said!r}")
                counts[1] += 1
                until(served.format(1), counts[1])
                until(KBD_TYPES, types + 1)
                time.sleep(3.5)
                answered("files VOLUME-0000:docs", ["  NOTE.TXT  7 bytes", "  DEEP/"])
                keyboard_types()
            raw = log_text(log)
            if "\x1b[2J\x9b" in raw or "\x07" in raw.split("nacre shell; type help", 1)[-1]:
                problems.append("a name of the stick reached the terminal as it was")
            text = whole()
            if not on_keyboard:
                faults = [int(n) for n in re.findall(r"(\d+) DMA faults", text)]
                if not faults or any(faults):
                    problems.append(f"DMA faults: {faults}")
                problems += check_places(text, FULL_USB_PLACES, SHELL_FREE)
                places = re.findall(r"root: usb: (\d+) slots are free, (\d+) at the least", text)
                if not places or any(int(low) < USBREAD_PLACES for _, low in places):
                    problems.append(f"the USB supervisor's free places: {places}, wanted {USBREAD_PLACES} or more")
                # The keyboard first: with both there at the boot, it types
                # before the stick is served.
                if crash and text.find("the keyboard types") > text.find("the stick is served"):
                    problems.append("a stick was served before the keyboard typed")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    for one, image in images.items():
        with open(image, "rb") as f:
            if binascii.crc32(f.read()) != sums[one]:
                problems.append(f"the image of the stick {one} was written")
        # A second boot's captures hold the firmware's commands alone.
        if not os.path.exists(captures[one]):
            continue
        sent = usb_commands(captures[one])
        if set(sent) - USB_COMMANDS:
            problems.append(f"commands to the stick {one}: {sorted(set(sent))}")
        # The one that waited behind the hub is never served.
        served_one = one != "beside" or crash
        if not on_keyboard and (0x28 in sent) != served_one:
            problems.append(f"the stick {one} was {'not ' if served_one else ''}read")
        os.remove(captures[one])
    if not problems:
        for path in [disk, *images.values()]:
            os.remove(path)
    return log_text(log), problems


def full_stick_hub_machine(name, note):
    machine = usb_keyboard_machine(name, "fullcrash", note)
    return dict(machine, runner=run_full_stick_hub)


def run_full_stick_hub(machine, name, log, timeout):
    """A keyboard and a stick on one hub, on port 6 of the controller. The
    stick's driver is ended until its hub port is off; that port stays off
    across a restart of `xhci` while the keyboard beside it types, and is on
    again for whatever is put there."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    problems = []
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    make_stick(in_nvme_target(X86_KERNEL, "fullcrash"), stick, b"usb-keyboard=6.1\n")
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    image = os.path.join(OUT, f"stick-{name}.img")
    data = stick_contents("fat")
    with open(image, "wb") as f:
        f.write(data)
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-drive", f"if=none,id=first,format=raw,file={image}",
        "-device", "usb-hub,id=h1,bus=usb.0,port=2", "-device", "usb-kbd,id=k1,bus=usb.0,port=2.1",
        "-device", "usb-storage,id=first,drive=first,bus=usb.0,port=2.2,removable=on",
    ]
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(log))

            def whole():
                text = output()
                return text[:text.rfind("\n") + 1]

            def count(pattern):
                return len(lines_found(pattern, whole()))

            def wait(ready, what):
                while not ready():
                    stop = PANIC.search(output()) or re.search(
                        r"(root|xhci|usbkbd|usbread|shell|console): WRONG.*$", whole(), re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            def until(pattern, times=1):
                wait(lambda: count(pattern) >= times, f"'{pattern}' times {times}")

            def serial(line):
                process.stdin.write((line + "\r").encode())
                process.stdin.flush()

            monitor = Monitor(path, process)
            types = r"root: usb: port 6\.1: the keyboard types$"
            served = r"root: usb: port 6\.2: the stick is served"
            off = r"xhci: port 6\.2: turned off by the system"
            listed = r"root: usb: port 6\.2 device \d+: \w+ speed"
            demos = 0

            def keyboard_types():
                nonlocal demos
                demos += 1
                mark = len(output())
                for text, ready in (("run demo\n", lambda: "demo: type a line: " in output()[mark:]),
                                    (f"still {demos}\n",
                                     lambda: re.search(rf"demo: you typed: still {demos}(?=\[|$)", output(),
                                                       re.MULTILINE))):
                    for c in text:
                        monitor.command(f"sendkey {TYPED_KEYS.get(c, c)} 20")
                        time.sleep(0.12)
                    wait(ready, f"the answer to typing {text!r}")
                time.sleep(1)

            def turn_off():
                """Ends the stick's driver until its port is off."""
                before, now = count(off), count(served)
                for _ in range(8):
                    time.sleep(3.5)
                    serial("files VOLUME-0000:KILL.DSK")
                    wait(lambda: count(off) > before or count(served) > now, "the stick served again, or off")
                    if count(off) > before:
                        return
                    now = count(served)
                raise OSError("the port was never turned off")

            def restart_xhci():
                typed = count(types)
                monitor.command("sendkey f7-a 1500")
                until(types, typed + 1)
                time.sleep(3)
                settled(output, wait)
                # The key that asked was typed into the shell's line too.
                serial("")
                settled(output, wait)

            until(types)
            until(served)
            time.sleep(3.5)
            keyboard_types()
            turn_off()
            keyboard_types()
            served_before = count(served)
            restart_xhci()
            keyboard_types()
            if count(served) != served_before:
                problems.append("the port that was off served a stick after xhci's restart")
            monitor.command("device_del first")
            time.sleep(5)
            # The stick's drive went with it.
            monitor.command(f"drive_add 0 if=none,id=again,format=raw,file={image}")
            said = monitor.command("device_add usb-storage,id=f2,drive=again,bus=usb.0,port=2.2,removable=on")
            if "Error" in said:
                raise OSError(f"the stick was not put back: {said!r}")
            until(served, served_before + 1)
            time.sleep(3.5)
            restart_xhci()
            until(served, served_before + 2)
            turn_off()
            monitor.command("device_del f2")
            time.sleep(5)
            before = count(listed)
            monitor.command("device_add usb-mouse,id=mouse,bus=usb.0,port=2.2")
            until(listed, before + 1)
            time.sleep(3)
            before = count(listed)
            restart_xhci()
            wait(lambda: count(listed) > before, "the mouse listed after another restart of xhci")
            keyboard_types()
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    with open(image, "rb") as f:
        if f.read() != data:
            problems.append("the image of the stick was written")
    if not problems:
        os.remove(disk)
        os.remove(image)
    return log_text(log), problems


def pattern_bytes(length, seed):
    return random.Random(seed).randbytes(length)


def usb_file_at(volume, name, offset):
    """The sector of the disk `stick_disk(volume)` that holds byte `offset` of
    the root's file `name`, and the place of its directory entry's size."""
    reserved = struct.unpack_from("<H", volume, 14)[0]
    fat_sectors = struct.unpack_from("<I", volume, 36)[0]
    start = (reserved + 2 * fat_sectors) * SECTOR
    base, _, ext = name.partition(".")
    at = volume.index(base.ljust(8).encode() + ext.ljust(3).encode(), start)
    cluster = struct.unpack_from("<H", volume, at + 20)[0] << 16 | struct.unpack_from("<H", volume, at + 26)[0]
    for _ in range(offset // SECTOR):
        cluster = struct.unpack_from("<I", volume, reserved * SECTOR + 4 * cluster)[0]
    return USB_FIRST + start // SECTOR + cluster - 2, at + 28


# The files of the sticks of the `copy` boots: what each holds is what the
# host compares with what Nacre's disk holds afterwards.
COPY_SMALL = b"a small file of one cluster\n"
COPY_NOTES = b"notes, in a file with a blank in its name\n"
COPY_BIG = 5 << 20


def copy_files():
    return {"SMALL.TXT": COPY_SMALL, "EMPTY.BIN": b"", "BIG.BIN": pattern_bytes(COPY_BIG, 1),
            "MY NOTES.TXT": COPY_NOTES, "TOOBIG.BIN": b"not as large as its entry says",
            STICK_LONG_FOLDER: STICK_LONG}


def copy_kill_files():
    marked = bytearray(pattern_bytes(3 << 19, 2))
    marked[1 << 20:(1 << 20) + 8] = b"END.FS!\n"
    files = {"SMALL.TXT": COPY_SMALL, "END.RD": pattern_bytes(3 << 20, 3), "END.DSK": pattern_bytes(3 << 20, 4),
             "END.HC": pattern_bytes(3 << 20, 5), "END.FS": bytes(marked)}
    for name, size, at, seed in COPY_DISK_ENDS:
        files[name] = disk_marked(size, at, seed)
    return files


# Files at which the disk's driver ends, each at a block of its own: in the
# second transaction of a copy, the third, the first (nothing of it is durable),
# and the last, whose commit gives the file its name (a transaction is 512 KiB).
COPY_DISK_ENDS = (("BLK2.BIN", 3 << 19, 960 << 10, 9), ("BLK3.BIN", 1 << 21, 1472 << 10, 10),
                  ("BLK1.BIN", 3 << 19, 448 << 10, 8), ("BLKE.BIN", 3 << 19, 1280 << 10, 11))


def disk_marked(size, at, seed):
    """`pattern_bytes` with a block that the disk's driver of `full-crash` ends
    at when it is to write it, and the word that has its shell let the first
    transaction become durable."""
    data = bytearray(pattern_bytes(size, seed))
    data[:8] = b"SLOW.ONE"
    data[at:at + 4096] = (b"END.BLK!" * 512)
    return bytes(data)


def full_copy_machine(name, kind, note, slow=False):
    """`slow`: a flush of the disk takes longer than any other request may."""
    machine = usb_keyboard_machine(name, kind, note)
    return dict(machine, runner=run_full_copy, slow=slow)


class SlowDisk:
    """A disk image served to QEMU over NBD, so that a flush can be made to take
    `SECONDS`: what QEMU's own block drivers cannot do. A flush of a virtio disk
    is an `fsync` on the host, which takes seconds there when others write. The
    one flush after `armed` is set takes `seconds` and ends with `error`."""

    SECONDS = 4
    OPTION, REPLY = 0x49484156454F5054, 0x3E889045565A9
    REQUEST, ANSWER = 0x25609513, 0x67446698

    def __init__(self, image, path):
        self.image, self.armed, self.held = image, threading.Event(), threading.Event()
        self.seconds, self.error = self.SECONDS, 0
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(path)
        self.listener.listen(1)
        threading.Thread(target=self.serve, daemon=True).start()

    def close(self):
        self.listener.close()

    def serve(self):
        with contextlib.suppress(OSError), self.listener.accept()[0] as peer, open(self.image, "r+b") as disk:
            if self.agree(peer):
                self.answer(peer, disk)

    @staticmethod
    def take(peer, count):
        data = b""
        while len(data) < count:
            more = peer.recv(count - len(data))
            if not more:
                raise OSError("QEMU closed the disk")
            data += more
        return data

    def agree(self, peer):
        """The handshake, in the fixed newstyle."""
        peer.sendall(struct.pack(">8sQH", b"NBDMAGIC", self.OPTION, 1))
        self.take(peer, 4)
        while True:
            _, option, length = struct.unpack(">QII", self.take(peer, 16))
            self.take(peer, length)

            def said(kind, data=b""):
                peer.sendall(struct.pack(">QIII", self.REPLY, option, kind, len(data)) + data)

            if option == 7:  # NBD_OPT_GO: the size, and that it takes flushes.
                said(3, struct.pack(">HQH", 0, os.path.getsize(self.image), 1 | 4))
                said(1)
                return True
            if option == 2:  # NBD_OPT_ABORT
                said(1)
                return False
            said(1 << 31 | 1)

    def answer(self, peer, disk):
        while True:
            _, _, kind, cookie, at, length = struct.unpack(">IHHQQI", self.take(peer, 28))
            data, error = b"", 0
            if kind == 0:
                disk.seek(at)
                data = disk.read(length)
            elif kind == 1:
                written = self.take(peer, length)
                disk.seek(at)
                disk.write(written)
            elif kind == 2:
                return
            elif kind == 3:
                disk.flush()
                if self.armed.is_set():
                    self.armed.clear()
                    time.sleep(self.seconds)
                    error = self.error
                    self.held.set()
            else:
                error = 22
            peer.sendall(struct.pack(">IIQ", self.ANSWER, error, cookie) + data)


def run_full_copy(machine, name, log, timeout):
    """`copy` from sticks to Nacre's files. What is on the disk afterwards is
    read by the host and compared with what the sticks hold."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    problems = []
    crash = machine["kernel"] == "fullcrash"
    deadline = time.monotonic() + timeout
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    make_stick(in_nvme_target(X86_KERNEL, machine["kernel"]), stick, KBD_OPTIONS)
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    slow = None
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-device", "usb-kbd,id=k1,bus=usb.0,port=2",
    ]
    plain = usb_volume(copy_kill_files() if crash else copy_files())
    images, sums = {}, {}

    def image(one, data):
        images[one] = os.path.join(OUT, f"stick-{one}-{name}.img")
        with open(images[one], "wb") as f:
            f.write(data)
        sums[one] = binascii.crc32(data)

    if crash:
        image("kill", stick_disk(plain))
        command += ["-blockdev", f"driver=file,node-name=kill,filename={images['kill']}",
                    "-device", "usb-storage,id=kill,drive=kill,bus=usb.0,port=1,removable=on"]
    else:
        # The entry of one says 65 MiB, over what is read.
        patched = bytearray(stick_damaged(plain))
        struct.pack_into("<I", patched, usb_file_at(plain, "TOOBIG.BIN", 0)[1], 65 << 20)
        image("main", stick_disk(bytes(patched)))
        image("slow", stick_disk(plain))
        bad = usb_volume({"BADSEC.BIN": pattern_bytes(3 << 20, 6)})
        image("bad", stick_disk(bad))
        image("huge", stick_disk(usb_volume({"HUGE.BIN": bytes(30 << 20)})))
        command += [
            "-blockdev", f"driver=file,node-name=main,filename={images['main']}",
            # 1 MiB a second: slow enough to be stopped and pulled.
            "-object", "throttle-group,id=oneMiB,x-bps-total=1048576",
            "-blockdev", f"driver=file,node-name=slowfile,filename={images['slow']}",
            "-blockdev", "driver=throttle,node-name=slow,throttle-group=oneMiB,file=slowfile",
            "-blockdev", f"driver=blkdebug,node-name=bad,image.driver=file,image.filename={images['bad']},"
                         "inject-error.0.event=none,inject-error.0.iotype=read,"
                         f"inject-error.0.sector={usb_file_at(bad, 'BADSEC.BIN', 1 << 20)[0]},inject-error.0.errno=5",
            "-blockdev", f"driver=file,node-name=huge,filename={images['huge']}",
        ]
    fetched = pattern_bytes(1 << 20, 7)
    ends_disk = disk_marked(3 << 19, 960 << 10, 12)
    web = Web({path: b"HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n" % len(data) + data
               for path, data in (("/one", fetched), ("/ends-disk", ends_disk))})
    # What each file of Nacre is to hold at the end.
    wanted = {}
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        if machine["slow"]:
            slow = SlowDisk(disk, os.path.join(sockets, "disk"))
            here = f"if=none,id=disk,format=raw,file={disk}"
            assert here in command
            command[command.index(here)] = f"if=none,id=disk,format=raw,file=nbd+unix:///?socket={sockets}/disk"
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def output():
                return bare(re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(log)))

            def whole():
                text = output()
                return text[:text.rfind("\n") + 1]

            def wait(ready, what):
                while True:
                    found = ready()
                    if found:
                        return found
                    stop = PANIC.search(output()) or re.search(
                        r"(root|xhci|usbkbd|usbread|shell|console|files): WRONG.*$", whole(), re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            def until(pattern, count=1):
                def ready():
                    found = lines_found(pattern, whole())
                    return found if len(found) >= count else None
                return wait(ready, f"'{pattern}' times {count}")

            def seen(text, count=1):
                wait(lambda: output().count(text) >= count, f"'{text}' times {count}")

            def serial(text):
                process.stdin.write(text.encode())
                process.stdin.flush()

            monitor = Monitor(path, process)

            def type_text(text):
                for c in text:
                    key = TYPED_KEYS.get(c) or {'"': "shift-apostrophe"}.get(c) or (
                        f"shift-{c.lower()}" if c.isupper() else c)
                    monitor.command(f"sendkey {key} 20")
                    time.sleep(0.12)

            def answered(line, expected=(), typed=False):
                """Enters `line` and waits for the prompt after it: what it
                printed holds each of `expected`."""
                mark = len(output())
                (type_text if typed else serial)(line + ("\n" if typed else "\r"))
                prompt_after(output, wait, serial, mark, line)
                said = output()[mark:]
                missing = [e for e in expected if not said_in(e, said)]
                if missing:
                    raise OSError(f"'{line}' did not say {missing}: {said[-600:]!r}")
                return said

            served = r"root: usb: port 1: the stick is served, \d+ blocks, \d+ ms after it was listed$"
            served_count = [0]

            def now_served(again=0):
                served_count[0] += 1
                until(served, served_count[0])
                # After a failure, this is the last of its lines.
                if again:
                    until(WORKING_AGAIN, again)
                # What is said of the idle controller comes after this.
                time.sleep(3.5)

            def plug(one):
                said = monitor.command(f"device_add usb-storage,id={one},drive={one},bus=usb.0,port=1,removable=on")
                if "Error" in said:
                    raise OSError(f"the stick {one} was not plugged: {said!r}")
                now_served()

            def unplug(one):
                gone = len(lines_found(USB_GONE, whole()))
                monitor.command(f"device_del {one}")
                until(USB_GONE, gone + 1)
                settled(output, wait)

            demos = 0

            def keyboard_types():
                nonlocal demos
                demos += 1
                mark = len(output())
                type_text("run demo\n")
                wait(lambda: "demo: type a line: " in output()[mark:], "the demo's prompt")
                type_text(f"still {demos}\n")
                until(rf"demo: you typed: still {demos}(?=\[|$)")
                time.sleep(1)

            def keep():
                """A file that a copy which fails is to leave as it is, and no
                part beside it."""
                # Read again where the file service's timing lines cut it.
                for _ in range(2):
                    with contextlib.suppress(OSError):
                        answered("show keep.bin", ["keep me"])
                        break
                else:
                    answered("show keep.bin", ["keep me"])
                said = answered("files", ["keep.bin"])
                if ".incoming" in said:
                    raise OSError(f"a part was left: {said[-600:]!r}")

            def copied_long(source, target, data):
                """A copy from `long names`, by the name as it is typed."""
                answered(f'copy "VOLUME-0000:long names/{source}" {target}', [f"copied {len(data)} bytes"])
                wanted[target] = data

            def copied(source, target, data, typed=False):
                quoted = [f'"{p}"' if " " in p else p for p in (f"VOLUME-0000:{source}", target)]
                said = answered(f"copy {quoted[0]} {quoted[1]}", [f"copied {len(data)} bytes"], typed=typed)
                wanted[target] = data
                return said

            def stopped(line, ends=(), meanwhile=None, restart=None):
                """Enters a `copy` that is to fail, with one of `ends`: by
                itself, or by the restart that `restart` waits for. `meanwhile`
                is done once it has said how far it is."""
                mark = len(output())
                began = time.monotonic()
                serial(line + "\r")
                if meanwhile:
                    wait(lambda: re.search(r" of \d+ KiB\n", output()[mark:]), f"progress of '{line}'")
                    meanwhile()
                if restart:
                    restart()
                else:
                    wait(lambda: any(said_in(e, output()[mark:]) for e in ends), f"'{line}' to end with one of {ends}")
                idle(output, wait, serial)
                said = output()[mark:]
                if said_in("copied ", said):
                    raise OSError(f"'{line}' finished: {said[-600:]!r}")
                if not any(said_in(e, said) for e in ends):
                    raise OSError(f"'{line}' did not end with one of {ends}: {said[-600:]!r}")
                # The shell says how far it is once in two seconds at most.
                reached = [int(n) for n in re.findall(r"^  (\d+) of \d+ KiB$", said, re.MULTILINE)]
                most = int((time.monotonic() - began) / 2) + 1
                if len(reached) > most or reached != sorted(set(reached)):
                    raise OSError(f"'{line}' said how far it is wrongly ({most} times at most): {reached}")

            until(r"files: opened a pool .* sessions at most.*$")
            until(KBD_TYPES)
            until(r"xhci idle: .*$")
            time.sleep(2)
            answered("write keep.bin keep me", ["wrote 8 bytes to keep.bin"])
            wanted["keep.bin"] = b"keep me\n"
            gone = ("the stick is gone", "the stick failed", "there is no stick", "there is no volume",
                    "the stick was changed or its reader restarted")
            # Nothing of the copy took the old file's place, and the shell knows.
            renewed = ("the file system was restarted; try again",)
            # The disk's driver ends and the file service lives on.
            reopened = ("the file system failed and was opened again; nothing was changed",)
            if crash:
                now_served()
                keyboard = 1
                failures = 0
                # One of the copies goes into a folder, over a file there.
                answered("folder into", ["made the folder into"])
                answered("write into/END.RD keep me", ["wrote 8 bytes to into/END.RD"])
                wanted["into/END.RD"] = b"keep me\n"
                for file, said, served_again in (
                        ("END.RD", r"usbread: ending, as the test asks", True),
                        ("END.DSK", r"root: usb: ending usbdisk, as the test asks", True),
                        ("END.HC", r"root: usb: ending xhci, as the test asks", True),
                        ("END.FS", r"files: ending, as the test asks", False)):

                    def restarted_after():
                        nonlocal keyboard, failures
                        until(said)
                        if file == "END.HC":
                            keyboard += 1
                            until(KBD_TYPES, keyboard)
                        if served_again:
                            failures += 1
                            now_served(failures)

                    target = "into/" if file == "END.RD" else "keep.bin"
                    stopped(f"copy VOLUME-0000:{file} {target}", gone if served_again else renewed, restart=restarted_after)
                    keep()
                    if target == "into/":
                        answered("show into/END.RD", ["keep me"])
                        if ".incoming" in answered("files into", ["END.RD"]):
                            raise OSError("a part was left in the folder")
                    copied("SMALL.TXT", f"after-{file[4:].lower()}", COPY_SMALL)
                    keyboard_types()
                # The disk's driver, in the middle of a copy and of a fetch:
                # the old file, or all of the new one, and never a hole.
                lines = [f"copy VOLUME-0000:{file} keep.bin" for file, *_ in COPY_DISK_ENDS]
                # The last is at the commit that gives the name.
                lines.insert(-1, f"fetch http://10.0.2.2:{web.port}/ends-disk keep.bin")
                for instance, line in enumerate(lines, 1):
                    stopped(line, reopened,
                            restart=lambda: until(rf"root: driver restarted \(instance {instance}\)"))
                    keep()
                    copied("SMALL.TXT", f"after-disk-{instance}", COPY_SMALL)
                keyboard_types()
            elif slow:
                plug("slow")

                def interrupt():
                    slow.armed.set()
                    serial("\x03")

                # The first flush after it: the checkpoint that takes away what
                # the copy had written.
                stopped("copy VOLUME-0000:BIG.BIN keep.bin", ("interrupted",), interrupt)
                wait(slow.held.is_set, "a slow flush")
                keep()
                slow.held.clear()
                # A change that waits for one itself is on the disk.
                slow.armed.set()
                answered("write slow.txt it took a while", ["wrote 16 bytes to slow.txt"])
                if not slow.held.is_set():
                    raise OSError("no flush was slow")
                wanted["slow.txt"] = b"it took a while\n"
                copied("SMALL.TXT", "last", COPY_SMALL)
            else:
                answered("help", ["copy <file> <file>"])
                answered("copy VOLUME-0000:a b", ["there is no volume VOLUME-0000"])
                plug("main")
                # Typed while a fetch runs: the copy waits for its turn.
                serial(f"fetch http://10.0.2.2:{web.port}/one fetched.bin\rcopy VOLUME-0000:SMALL.TXT after-fetch\r")
                until(r"net: session \d+ closed$")
                idle(output, wait, serial)
                wanted.update({"fetched.bin": fetched, "after-fetch": COPY_SMALL})
                time.sleep(2)
                copied("SMALL.TXT", "small", COPY_SMALL)
                copied("empty.bin", "empty", b"")
                copied("BIG.BIN", "big", copy_files()["BIG.BIN"])
                # Over a file that is there, a longer and a shorter one.
                answered("write over.bin a line that is longer than the file that replaces it", ["wrote"])
                copied("SMALL.TXT", "over.bin", COPY_SMALL)
                copied("BIG.BIN", "small", copy_files()["BIG.BIN"])
                copied("MY NOTES.TXT", "my notes", COPY_NOTES, typed=True)
                long = {name[0]: data for name, data in STICK_LONG.items()}
                copied_long("meeting NOTES.txt", "meeting", long["Meeting notes.txt"])
                copied_long("caf\\u{e9} menu.txt", "menu", long["caf\u00e9 menu.txt"])
                copied_long("twin name.txt", "twin-1", long["twin name.txt"])
                copied_long("TWINNA~2.TXT", "twin-2", long["Twin Name.txt"])
                copied_long("DAMAGE~1.TXT", "damaged", long["a damaged name.txt"])
                for name in ("a damaged name.txt", "caf\\u{c9} menu.txt"):
                    answered(f'copy "VOLUME-0000:long names/{name}" keep.bin', ["not found on the stick"])
                answered('copy "VOLUME-0000:long names/a\\b" keep.bin', ["not a name a stick can have"])
                answered('show "my notes"', ["notes, in a file"])
                answered('files "VOLUME-0000:no dir"', ["not found on the stick"])
                answered("copy VOLUME-0000:toobig.bin keep.bin", ["larger than 64 MiB"])
                answered("copy VOLUME-0000:nope keep.bin", ["not found on the stick"])
                answered("copy VOLUME-0000:SMALL.TXT nofolder/x", ["no such file or folder"])
                answered("copy VOLUME-0000:SMALL.TXT ..", ["not a name for a file"])
                answered("copy VOLUME-0000:SMALL.TXT .incoming-x", ["are for files on their way"])
                # More refused starts than the service has sessions: none stays.
                for _ in range(10):
                    answered("copy VOLUME-0000:SMALL.TXT nofolder/x", ["no such file or folder"])
                answered("files", ["keep.bin"])
                copied("SMALL.TXT", "after-refused", COPY_SMALL)
                keep()
                keyboard_types()
                unplug("main")
                plug("slow")
                stopped("copy VOLUME-0000:BIG.BIN keep.bin", ("interrupted",), lambda: serial("\x03"))
                keep()
                stopped("copy VOLUME-0000:BIG.BIN keep.bin", gone, lambda: monitor.command("device_del slow"))
                keep()
                keyboard_types()
                plug("bad")
                stopped("copy VOLUME-0000:BADSEC.BIN keep.bin", gone)
                keep()
                unplug("bad")
                plug("huge")
                stopped("copy VOLUME-0000:HUGE.BIN keep.bin", ("the disk is full",))
                keep()
                unplug("huge")
                plug("main")
                copied("SMALL.TXT", "last", COPY_SMALL)
                keyboard_types()
            text = whole()
            if not crash:
                faults = [int(n) for n in re.findall(r"(\d+) DMA faults", text)]
                if not faults or any(faults):
                    problems.append(f"DMA faults: {faults}")
                problems += check_places(text, FULL_USB_PLACES, SHELL_FREE)
            places = re.findall(r"root: usb: (\d+) slots are free, (\d+) at the least", text)
            if not places or any(int(low) < USBREAD_PLACES for _, low in places):
                problems.append(f"the USB supervisor's free places: {places}, wanted {USBREAD_PLACES} or more")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
            web.close()
            if slow:
                slow.close()
    if not problems:
        for file, data in wanted.items():
            problems += host_copy(disk, file, data)
        problems += host_parts(disk) + host_check(disk)
    for one, written in images.items():
        with open(written, "rb") as f:
            if binascii.crc32(f.read()) != sums[one]:
                problems.append(f"the image of the stick {one} was written")
    if not problems:
        for held in [disk, *images.values()]:
            os.remove(held)
    return log_text(log), problems


def host_copy(disk, path, wanted):
    """As `host_reads`, for a file that may be large."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    cat = subprocess.run([NACRE_FS, "cat", image, path], capture_output=True)
    os.remove(image)
    if cat.returncode == 0 and cat.stdout == wanted:
        return []
    differ = next((i for i, (a, b) in enumerate(zip(cat.stdout, wanted)) if a != b), None)
    return [f"{path} has {len(cat.stdout)} bytes, wanted {len(wanted)}; first difference at {differ}"]


def host_parts(disk):
    """Whether a file on its way is left in the top folder."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    listed = subprocess.run([NACRE_FS, "ls", image], capture_output=True, text=True)
    os.remove(image)
    if listed.returncode != 0:
        return [f"nacre-fs ls: {listed.stderr.strip()}"]
    return [f"left on the disk: {line}" for line in listed.stdout.splitlines() if ".incoming" in line]


def host_boot_notes(disk):
    """What is wrong with the boot identifiers and notes of the commits of a pool one boot wrote, ends of the file service
    among it: every commit carries the same identifier, not zero, and every one but the first of the pool says time=hw
    (docs/filesystem-format.md 5.3)."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    listed = subprocess.run([NACRE_FS, "boots", image], capture_output=True, text=True)
    os.remove(image)
    if listed.returncode != 0:
        return [f"nacre-fs boots: {listed.stderr.strip()}"]
    commits = re.findall(r"^commit (\d+) boot ([0-9a-f]{32}) note (.*)$", listed.stdout, re.M)
    problems = []
    if len({boot for _, boot, _ in commits}) != 1 or commits[0][1] == "0" * 32:
        problems.append(f"the boot identifiers of one boot's commits: {sorted({boot for _, boot, _ in commits})}")
    bare = [number for number, _, note in commits if number != "1" and not re.fullmatch(r"time=hw(-zone)?", note)]
    if bare:
        problems.append(f"commits that do not say time=hw: {bare[:10]}")
    return problems


# The adapter of `full_usbnet_machine`: full speed, on the controller's third
# connector, which the root task numbers 7.
USBNET_PORT, USBNET_PATH = 3, 7
USBNET_MAC = "52:54:00:aa:bb:01"
USBNET_OPTIONS = KBD_OPTIONS + b"usb-net=%d\n" % USBNET_PATH


def usbnet_device(device="n1", netdev="n0", mac=USBNET_MAC, port=USBNET_PORT):
    return f"usb-net,id={device},netdev={netdev},bus=usb.0,port={port},mac={mac}"


def full_usbnet_machine(case, note, kind="full"):
    """docs/design-one-kernel.md 10.5: `full` with no network card, and a USB
    network adapter on the port `usb-net=` names, beside the keyboard."""
    machine = usb_keyboard_machine(f"x86-full-usbnet{'-' + case if case else ''}", kind, note)
    command = list(machine["command"])
    at = next(i for i, a in enumerate(command) if a.startswith("virtio-net-pci"))
    del command[at - 1:at + 1]
    if case == "seed":
        at = command.index("-cpu")
        del command[at:at + 2]
    return dict(machine, command=command, runner=run_full_usbnet, case=case)


class UsbnetBoot:
    """One boot of a `full_usbnet_machine`: what is typed at its serial line,
    plugged at QEMU's monitor, and waited for."""

    def __init__(self, machine, name, log, web, options, devices, deadline):
        self.log, self.deadline, self.web = log, deadline, web
        os.makedirs(OUT, exist_ok=True)
        stick = os.path.join(OUT, f"usb-stick-{name}.img")
        make_stick(in_nvme_target(X86_KERNEL, machine["kernel"]), stick, options)
        self.disk = os.path.join(OUT, name + "-disk.img")
        with open(self.disk, "wb") as f:
            f.write(virtio_gpt())
        self.command = on_disk(machine, self.disk) + [
            "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
            "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        ] + devices
        self.at = f"http://10.0.2.2:{web.port}"
        self.types = 0
        # Where what the command started last printed begins.
        self.mark = 0

    def __enter__(self):
        self.out, self.sockets = open(self.log, "wb"), tempfile.TemporaryDirectory()
        path = os.path.join(self.sockets.name, "monitor")
        self.process = subprocess.Popen(self.command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                        stdin=subprocess.PIPE, stdout=self.out, stderr=subprocess.STDOUT)
        self.monitor = Monitor(path, self.process)
        return self

    def __exit__(self, *_):
        self.process.kill()
        self.process.wait()
        self.out.close()
        self.sockets.cleanup()

    def output(self):
        return bare(re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(self.log)))

    def whole(self):
        text = self.output()
        return text[:text.rfind("\n") + 1]

    def wait(self, ready, what):
        while True:
            found = ready()
            if found:
                return found
            stop = PANIC.search(self.output()) or re.search(
                r"(root|xhci|usbkbd|usbread|usbnet|net|shell|console): WRONG.*$", self.whole(), re.MULTILINE)
            if stop or self.process.poll() is not None or time.monotonic() > self.deadline:
                raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
            time.sleep(0.05)

    def count(self, pattern):
        return len(lines_found(pattern, self.whole()))

    def until(self, pattern, count=1):
        self.wait(lambda: self.count(pattern) >= count, f"'{pattern}' times {count}")

    def next(self, pattern, act):
        """Does `act` and waits for one more line of `pattern` than there was."""
        count = self.count(pattern)
        act()
        self.until(pattern, count + 1)

    def serial(self, text):
        self.process.stdin.write(text.encode())
        self.process.stdin.flush()

    def start(self, line):
        """Enters `line`; what it prints is looked for by `ends`."""
        self.mark = len(self.output())
        self.serial(line + "\r")

    def ends(self, line, expected=()):
        # The prompt may follow a part of another program's line.
        prompt_after(self.output, self.wait, self.serial, self.mark, line, "> ")
        said = self.output()[self.mark:]
        if missing := [e for e in expected if e not in said]:
            raise OSError(f"'{line}' did not say {missing}: {said[-600:]!r}")
        return said

    def answered(self, line, expected=()):
        self.start(line)
        return self.ends(line, expected)

    def idle(self, expected=()):
        """The end of the command started last, under which a part spoke
        (`idle`): what was printed since it was entered holds each of
        `expected`."""
        idle(self.output, self.wait, self.serial)
        said = self.output()[self.mark:]
        if missing := [e for e in expected if not said_in(e, said)]:
            raise OSError(f"the command did not say {missing}: {said[-600:]!r}")
        return said

    def again(self, pattern, count=1):
        """Waits for a restart's last line, and until what the idle controller
        is said to do cannot land in a line that is waited for."""
        self.until(pattern, count)
        time.sleep(3.5)

    def ends_of(self):
        """What has happened so far to the keyboard, the stick and the adapter:
        their drivers' ends and new starts."""
        return {who: self.count(pattern) for who, pattern in FAILURES.items()}

    def alone(self, who, before):
        """Only `who` has failed since `before`."""
        now = self.ends_of()
        if others := [one for one in now if one != who and now[one] != before[one]]:
            raise OSError(f"the failure of the {who} touched {others}: {before} then {now}")

    def fetch(self, what, name=None):
        name = name or what
        self.answered(f"fetch {self.at}/{what} {name}", ["fetched"])
        # Lines of other programs can fall inside the shell's, so the length is
        # looked at on the host alone.

    def under_way(self, name):
        """Starts a fetch of the slow file and waits for some of it."""
        sent = self.web.sent[0]
        self.start(f"fetch {self.at}/slow {name}")
        self.wait(lambda: self.web.sent[0] >= sent + 3, "the slow file under way")

    def fault(self, who, seconds=0):
        """Has `net`, or with `vnet` the adapter's driver, fault. The shell's
        answer is not waited for: it comes among the part's lines, and what is
        entered next waits for its turn."""
        self.start(f"lookup crash-{who}-{seconds}.test")

    def command_of(self, line):
        said = self.monitor.command(line)
        if "Error" in said:
            raise OSError(f"'{line}': {said!r}")

    def plug(self, device):
        self.command_of("device_add " + device)

    def pull(self, device):
        self.next(USB_GONE, lambda: self.command_of("device_del " + device))
        time.sleep(1)

    def keyboard_types(self):
        self.types += 1
        mark = len(self.output())
        for c in f"run demo\n":
            self.monitor.command(f"sendkey {TYPED_KEYS.get(c) or c} 20")
            time.sleep(0.12)
        # No newline ends it.
        self.wait(lambda: "demo: type a line: " in self.output()[mark:], "demo's question")
        for c in f"still {self.types}\n":
            self.monitor.command(f"sendkey {TYPED_KEYS.get(c) or c} 20")
            time.sleep(0.12)
        self.until(rf"demo: you typed: still {self.types}(?=\[|$)")
        time.sleep(1)

    def up(self, keyboard=True, network=True):
        """Up to a shell, with a keyboard that types and a network."""
        self.until(r"files: opened a pool .* sessions at most.*$")
        if keyboard:
            self.until(KBD_TYPES)
        if network:
            self.until(r"root: the network is up$")


FAILURES = {
    "keyboard": r"root: usb: port 6: the keyboard's driver (ended|stopped answering)",
    "stick": r"root: usb: port 1( device \d+: gone|: (usbread|the stick's driver) ended)",
    "adapter": r"root: (usbnet ended|usbnet stopped answering|the USB network adapter is gone)"
               r"|the network adapter is offered",
}
KBD = ["-device", "usb-kbd,id=k1,bus=usb.0,port=2"]
USBNET = ["-device", usbnet_device()]
NETDEV = "n0"
USBNET_UP = r"root: net rewired \(usbnet\)$"
USBNET_GONE = r"root: the USB network adapter is gone$"
USBNET_OFF = r"root: usb: port 7: turned off: the network adapter failed too often"


def usb_stick(name, port, extra=""):
    """A drive with a FAT stick of its own on the controller's `port`."""
    image = os.path.join(OUT, f"stick-{name}.img")
    os.makedirs(OUT, exist_ok=True)
    with open(image, "wb") as f:
        f.write(stick_contents("fat"))
    return ["-drive", f"if=none,id=one,format=raw,snapshot=on,file={image}",
            "-device", f"usb-storage,id=one,drive=one,bus=usb.0,port={port},removable=on{extra}"]


STICK_LISTING = ["  HELLO.TXT  13 bytes", "  DOCS/"]


def usbnet_basic(boot, run):
    with run("", USBNET_OPTIONS, KBD + USBNET) as b:
        b.up()
        b.answered("ping 10.0.2.2", ["4 of 4 answered"])
        b.fetch("one")
        b.fetch("big")
    return {"one": "one", "big": "big"}


def usbnet_card(boot, run):
    capture = os.path.join(OUT, f"usbnet-card-{boot}.pcap")
    card = ["-netdev", "user,id=c0", "-device",
            f"virtio-net-pci,netdev=c0,addr=0x12,disable-legacy=on,iommu_platform=on,romfile=,mac={NET_MAC}",
            "-object", f"filter-dump,id=d0,netdev=c0,file={capture}"]
    with run("named", USBNET_OPTIONS, KBD + USBNET + card) as b:
        b.until(r"files: opened a pool .* sessions at most.*$")
        b.until(r"root: usb-net= names a port: the network card is not used$")
        b.until(r"root: the network is up$")
        b.fetch("one")
        if b.count(r"^vnet: "):
            raise OSError("the card's driver ran")
    with open(capture, "rb") as f:
        if len(f.read()) > 24:
            raise OSError("the unused card sent frames")
    with run("unnamed", KBD_OPTIONS, KBD + USBNET + card) as b:
        b.up(network=False)
        b.until(r"^vnet: ")
        b.until(KBD_NOT_NAMED.format(7))
        b.fetch("one")
        if b.count(r"the network adapter is offered"):
            raise OSError("an adapter on a port that is not named was bound")
    os.remove(capture)
    return {"one": "one"}


def usbnet_pull(boot, run):
    with run("", USBNET_OPTIONS, KBD) as b:
        b.up(network=False)
        # The start's last line, a second after the keyboard's: it is not to
        # land in the answer.
        b.until(r"xhci idle: .*$")
        b.answered("ping 10.0.2.2", ["there is no network adapter on port 7"])
        b.plug(usbnet_device("a0"))
        b.until(r"root: the network is up$")
        b.fetch("one")
        last = "a0"
        for n in range(1, 7):
            if n == 1:
                b.under_way("cut")
            b.next(USBNET_GONE, lambda: b.command_of("device_del " + last))
            if n == 1:
                said = b.idle()
                if said_in("fetched ", said):
                    raise OSError("a fetch ended well with its adapter pulled")
            time.sleep(2)
            last = f"a{n}"
            b.next(USBNET_UP, lambda: b.plug(usbnet_device(last)))
            time.sleep(3.5)
            b.fetch("one", f"again{n}")
        if b.count(r"root: net did not attach|turned off|root: net given up|root: net restarted"):
            raise OSError("six pulls cost more than the rewiring")
        b.next(USBNET_GONE, lambda: b.command_of("device_del " + last))
        time.sleep(2)
        b.next(r"root: net did not attach to the new usbnet; starting it again$",
               lambda: b.plug(usbnet_device("other", mac="52:54:00:aa:bb:02")))
        time.sleep(3)
        b.fetch("one", "other")
        b.keyboard_types()
    return {"one": "one", "again6": "one", "other": "one"}


# What a part fails before its supervisor gives up on it: five restarts
# (`nacre_supervise::MAX_RESTARTS`) and the failure after them.
GIVES_UP_AT = 6


def kill_until_off(b):
    """Has the adapter's driver fault, each time once it serves again, until the
    port is turned off: at its `GIVES_UP_AT`th failure of the boot, and no
    earlier."""
    for _ in range(8):
        if b.count(USBNET_OFF):
            break
        faults, ups = b.count(r"usbnet: TEST BUILD: faulting now"), b.count(USBNET_UP)
        # Two seconds on, so that the shell's answer is over when `usbnet`
        # speaks and does not cut the line that is counted.
        b.serial("lookup crash-vnet-2.test\r")
        b.wait(lambda: b.count(r"usbnet: TEST BUILD: faulting now") > faults, "usbnet's end")
        b.wait(lambda: b.count(USBNET_UP) > ups or b.count(USBNET_OFF), "the network again, or the port off")
        time.sleep(3.5)
    b.until(USBNET_OFF)
    b.idle()
    if (faults := b.count(r"usbnet: TEST BUILD: faulting now")) != GIVES_UP_AT:
        raise OSError(f"the adapter's port was turned off after {faults} failures, not {GIVES_UP_AT}")


def usbnet_kill(boot, run):
    served = r"root: usb: port 1: the stick is served"
    typing = r"root: usb: (typing|working) again \d+ ms"
    with run("", USBNET_OPTIONS, KBD + USBNET + usb_stick(boot, 1)) as b:
        b.up()
        b.again(served)
        b.fetch("one")
        # One of the three at a time: the other two go on.
        before = b.ends_of()
        ups = b.count(USBNET_UP)
        b.fault("vnet", 2)
        b.again(USBNET_UP, ups + 1)
        b.idle()
        b.alone("adapter", before)
        before = b.ends_of()
        b.monitor.command("sendkey shift-f12 500")
        b.again(typing)
        b.alone("keyboard", before)
        before = b.ends_of()
        b.start("files VOLUME-0000:CRASH.ME")
        b.until(r"usbread: ending, as the test asks")
        b.again(served, 2)
        b.idle(["the stick is gone"])
        b.alone("stick", before)
        b.fetch("one", "after-the-three")
        b.keyboard_types()
        b.answered("files VOLUME-0000:", STICK_LISTING)
        # The adapter's driver, under a fetch.
        ups = b.count(USBNET_UP)
        faults = b.count(r"usbnet: TEST BUILD: faulting now")
        b.fault("vnet", 3)
        b.under_way("a")
        b.until(r"usbnet: TEST BUILD: faulting now", faults + 1)
        b.again(USBNET_UP, ups + 1)
        b.idle()
        b.fetch("one", "after-usbnet")
        # `net`.
        # The new `net`'s lease, not the root task's count of places: what the
        # shell says of the fetch cuts that line in more than one place.
        leases = b.count(r"net: lease ")
        faults = b.count(r"(?<![a-z])net: TEST BUILD: faulting now")
        b.fault("net", 3)
        b.under_way("b")
        b.until(r"(?<![a-z])net: TEST BUILD: faulting now", faults + 1)
        b.again(r"net: lease ", leases + 1)
        b.idle()
        b.fetch("one", "after-net")
        # `xhci`, hung by a key of the keyboard's.
        typed, ups, serves = b.count(typing), b.count(USBNET_UP), b.count(served)
        b.under_way("c")
        b.monitor.command("sendkey f7-j 3000")
        # The keys of the held `j` fall into lines, `xhci`'s own among them:
        # what the root task says of it is waited for instead.
        b.until(r"root: usb: xhci stopped answering; starting it again")
        b.until(typing, typed + 1)
        b.until(served, serves + 1)
        b.again(USBNET_UP, ups + 1)
        # The keys typed with `j` held are still in the line: `idle`'s Enter
        # takes them.
        b.idle()
        b.fetch("one", "after-xhci")
        # The adapter's driver until its port is off: the others stay.
        before = b.ends_of()
        kill_until_off(b)
        time.sleep(3.5)
        b.alone("adapter", before)
        b.answered("ping 10.0.2.2", ["the network cable is out"])
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.keyboard_types()
    return {"one": "one", "after-the-three": "one", "after-usbnet": "one", "after-net": "one", "after-xhci": "one"}


def usbnet_seed(boot, run):
    # A processor with no random instruction: `net` ends at each start, before
    # it asks `usbnet` anything.
    with run("", USBNET_OPTIONS, KBD + USBNET) as b:
        b.up(network=False)
        b.until(r"net: the kernel's random generator is not seeded")
        b.again(r"root: net given up")
        if b.count(USBNET_OFF) or b.count(r"usbnet stopped answering"):
            raise OSError("the adapter was blamed for a `net` that could not start")
        b.answered("ping 10.0.2.2", ["the network is gone"])
        b.keyboard_types()
    return {}


def usbnet_hub(boot, run):
    devices = ["-device", "usb-hub,id=hub,bus=usb.0,port=3", *KBD,
               "-device", usbnet_device("a0", port="3.1")] + usb_stick(boot, 1)
    with run("", KBD_OPTIONS + b"usb-net=7.1\n", devices) as b:
        b.up()
        b.fetch("one")
        b.until(r"root: usb: port 1: the stick is served")
        time.sleep(3.5)
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.keyboard_types()
        b.next(USBNET_GONE, lambda: b.command_of("device_del hub"))
        time.sleep(2)
        b.plug("usb-hub,id=hub2,bus=usb.0,port=3")
        time.sleep(2)
        b.next(USBNET_UP, lambda: b.plug(usbnet_device("a1", port="3.1")))
        time.sleep(3.5)
        b.fetch("one", "again")
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.keyboard_types()
    return {"one": "one", "again": "one"}


def usbnet_ends(boot, run):
    # `usbroot` ends: the keyboard comes when the network is up, and typing ends
    # its supervisor. Then `xhci` ends.
    with run("usbroot", USBNET_OPTIONS + b"usbroot-ends\n", USBNET) as b:
        b.up(keyboard=False)
        b.next(r"root: usb: the supervisor ends, as the boot options ask$",
               lambda: b.plug("usb-kbd,id=k1,bus=usb.0,port=2"))
        time.sleep(3)
        b.fetch("one")
        b.next(USBNET_GONE, lambda: b.monitor.command("sendkey f6 100"))
        time.sleep(3.5)
        b.answered("ping 10.0.2.2", ["the network cable is out"])
    with run("netroot", USBNET_OPTIONS + b"netroot-ends\n", KBD + USBNET + usb_stick(boot, 1)) as b:
        b.up()
        b.until(r"root: the network's supervisor ends, as the boot options ask$")
        b.until(r"root: usb: port 1: the stick is served")
        time.sleep(3.5)
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.keyboard_types()
    with run("givenup", USBNET_OPTIONS, KBD + USBNET) as b:
        b.up()
        types, ups = 1, 0
        for n in range(8):
            if b.count(r"root: no USB from here on$"):
                break
            if n == 3:
                b.under_way("cut")
            ends = b.count(r"xhci: ending, as the test asks$")
            b.monitor.command("sendkey f6 100")
            b.until(r"xhci: ending, as the test asks$", ends + 1)
            types += 1
            given_up = lambda: b.count(r"root: no USB from here on$")
            b.wait(lambda: b.count(KBD_TYPES) >= types or given_up(), "the keyboard")
            # And the network on the new `xhci`, before anything is fetched.
            ups += 1
            b.wait(lambda: b.count(USBNET_UP) >= ups or given_up(), "the network again")
            if given_up():
                break
            time.sleep(3.5)
            if n == 3:
                b.idle()
                time.sleep(5)
                b.fetch("one", "between")
        b.until(r"root: no USB from here on$")
        b.again(USBNET_GONE)
        b.answered("ping 10.0.2.2", ["the network cable is out"])
    return {}


def usbnet_reader(boot, run):
    reader = ["-drive", "if=none,id=reader", "-device", "usb-storage,id=c1,drive=reader,removable=on,bus=usb.0,port=1"]
    with run("alone", USBNET_OPTIONS, reader + USBNET) as b:
        b.up(keyboard=False)
        b.until(r"root: usb: port 1: an empty drive; its driver waits for a medium$")
        b.fetch("one")
    image = os.path.join(OUT, f"stick-card-{boot}.img")
    with open(image, "wb") as f:
        f.write(stick_contents("fat"))
    with run("full", USBNET_OPTIONS, reader + KBD + USBNET) as b:
        b.up()
        b.until(r"root: usb: port 1: an empty drive; its driver waits for a medium$")
        b.fetch("one")
        b.pull("k1")
        time.sleep(1)
        # The card while the keyboard is started again, with the adapter up.
        b.plug("usb-kbd,id=k9,bus=usb.0,port=2")
        b.command_of(f"change reader {image} raw")
        b.until(r"root: usb: port 1: the stick is served")
        b.until(KBD_TYPES, 2)
        time.sleep(3.5)
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.fetch("one", "with")
        # And the adapter offered again with all of them there.
        b.next(USBNET_GONE, lambda: b.command_of("device_del n1"))
        time.sleep(2)
        b.next(USBNET_UP, lambda: b.plug(usbnet_device("a1")))
        time.sleep(3.5)
        b.fetch("one", "again")
        b.keyboard_types()
    return {"one": "one", "with": "one", "again": "one"}


def usbnet_lost(boot, run):
    with run("", USBNET_OPTIONS + b"usbroot-slow-bind\n", KBD + USBNET) as b:
        b.up()
        b.until(r"root: usb: holding the bind, as the boot options ask$")
        b.until(r"root: usb: port 7: the offer of the network adapter was not received$")
        b.fetch("one")
        b.keyboard_types()
        if b.count(USBNET_OFF):
            raise OSError("a lost offer was counted")
    return {"one": "one"}


def usbnet_macs(boot, run):
    wanted = {}
    with run("", USBNET_OPTIONS, KBD + USBNET) as b:
        b.up()
        last = "n1"
        for n in range(1, 8):
            b.next(USBNET_GONE, lambda: b.command_of("device_del " + last))
            time.sleep(2)
            last = f"m{n}"
            b.next(r"root: net did not attach to the new usbnet; starting it again$",
                   lambda: b.plug(usbnet_device(last, mac=f"52:54:00:aa:cc:{n:02x}")))
            time.sleep(3)
            b.fetch("one", f"mac{n}")
            wanted[f"mac{n}"] = "one"
        if b.count(r"turned off|root: net given up"):
            raise OSError("a change of MAC was counted")
    return wanted


def usbnet_off(boot, run):
    with run("givenup", USBNET_OPTIONS, KBD + USBNET + usb_stick(boot, 1)) as b:
        b.up()
        b.until(r"root: usb: port 1: the stick is served")
        usbnet_give_up(b)
        time.sleep(3)
        b.answered("ping 10.0.2.2", ["the network is gone"])
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.keyboard_types()
        usbnet_back(b, "a1")
    # A `usbnet` that answers every `ATTACH` wrongly: `net`'s restarts run
    # out, no port is turned off, and another adapter is served.
    with run("refused", USBNET_OPTIONS + b"usbnet-refuses\n", KBD + USBNET) as b:
        b.up(network=False)
        b.until(r"usbnet: refused an ATTACH: the boot options ask it to refuse$")
        b.again(r"root: net given up")
        b.idle()
        if (refused := b.count(r"usbnet: refused an ATTACH: the boot options ask it to refuse")) != GIVES_UP_AT:
            raise OSError(f"net was given up on after {refused} failures, not {GIVES_UP_AT}")
        if b.count(USBNET_OFF) or b.count(r"turned off"):
            raise OSError("a port was turned off for `net`'s end")
        b.answered("ping 10.0.2.2", ["the network is gone"])
        b.keyboard_types()
        usbnet_back(b, "a2")
    with run("port", USBNET_OPTIONS, KBD + USBNET) as b:
        b.up()
        kill_until_off(b)
        time.sleep(1)
        b.command_of("device_del n1")
        # An off port is taken up again after it was empty three seconds.
        time.sleep(5)
        b.plug(usbnet_device("a1"))
        time.sleep(5)
        b.fetch("one")
        b.keyboard_types()
    return {"one": "one"}


def usbnet_give_up(b):
    """Has `net` fault until its restarts have run out, once more than the
    times they already have."""
    given = b.count(r"root: net given up")
    before = b.count(r"net: TEST BUILD: faulting now$")
    for n in range(8):
        if b.count(r"root: net given up") > given:
            break
        faults = b.count(r"net: TEST BUILD: faulting now$")
        b.serial("lookup crash-net-2.test\r")
        b.wait(lambda: b.count(r"net: TEST BUILD: faulting now$") > faults, "net's end")
        time.sleep(4)
    b.until(r"root: net given up", given + 1)
    b.idle()
    if (faults := b.count(r"net: TEST BUILD: faulting now$") - before) != GIVES_UP_AT:
        raise OSError(f"net was given up on after {faults} failures, not {GIVES_UP_AT}")


def usbnet_thrice(boot, run):
    """`net`'s restarts run out three times: twice the adapter pulled and put
    back has a network again, the third time it is given up for the boot."""
    free = r"root: netroot has (\d+) slots free, (\d+) at the least so far"
    with run("", USBNET_OPTIONS, KBD + USBNET + usb_stick(boot, 1)) as b:
        b.up()
        b.until(r"root: usb: port 1: the stick is served")
        time.sleep(3.5)
        places = [re.findall(free, b.whole())[-1]]
        adapter = "n1"
        for n in (1, 2):
            usbnet_give_up(b)
            if b.count(r"root: net given up \(Limit\) for this boot"):
                raise OSError(f"net was given up for the boot the {n}. time")
            b.answered("ping 10.0.2.2", ["the network is gone"])
            usbnet_back(b, f"a{n}", adapter)
            adapter = f"a{n}"
            places.append(re.findall(free, b.whole())[-1])
        if len({now for now, _ in places}) != 1:
            raise OSError(f"netroot's free places at the start and after each round: {places}")
        usbnet_give_up(b)
        b.until(r"root: net given up \(Limit\) for this boot: it has been 3 times$")
        time.sleep(3)
        b.answered("ping 10.0.2.2", ["the network is gone"])
        # One more adapter starts nothing.
        started = (r"root: the network is up$", r"root: the adapter's connection ended", r"^usbnet: ", r"^net: ")
        counts = [b.count(pattern) for pattern in started]
        b.command_of("device_del " + adapter)
        time.sleep(5)
        b.plug(usbnet_device("a3"))
        time.sleep(10)
        if (now := [b.count(pattern) for pattern in started]) != counts:
            raise OSError(f"after the third time something was started: {counts} then {now}")
        b.answered("ping 10.0.2.2", ["the network is gone"])
        b.answered("files VOLUME-0000:", STICK_LISTING)
        b.keyboard_types()
    return {"back-a1": "one", "back-a2": "one"}


def usbnet_back(b, name, gone="n1"):
    """After `net` was given up on: the adapter pulled and another plugged in
    has a network again."""
    ups = b.count(r"root: the network is up$")
    b.next(r"root: the adapter's connection ended: net is tried on the next$", lambda: b.command_of("device_del " + gone))
    time.sleep(2)
    b.plug(usbnet_device(name))
    b.until(r"root: the network is up$", ups + 1)
    time.sleep(3.5)
    # A name of this adapter's: a file that is there is not written again.
    b.fetch("one", f"back-{name}")
    b.keyboard_types()


def usbnet_said(boot, run):
    card = ["-netdev", "user,id=c0", "-device",
            f"virtio-net-pci,netdev=c0,addr=0x12,disable-legacy=on,iommu_platform=on,romfile=,mac={NET_MAC}"]
    for what, options, said in (
            ("path", b"usb-net=abc\n", r"root: usb: .*usb-net=.*; the network card is used$"),
            ("twice", b"usb-net=7\nusb-net=3\n", r"root: usb: .*usb-net=.*; the network card is used$"),
            ("off", b"usb=off\nusb-net=7\n",
             r"root: usb-net= names a port, but usb=off is given: the network card is used$")):
        with run(what, options, USBNET + card) as b:
            b.until(r"files: opened a pool .* sessions at most.*$")
            b.until(said)
            b.until(r"^vnet: ")
            b.fetch("one")
    return {"one": "one"}


def usbnet_dma(boot, run):
    """DMA faults made five times with stick, adapter and keyboard bound: from
    the third on each turns one port off, and the others go on."""
    served = r"root: usb: port 1: the stick is served"
    offs = tuple(rf"root: usb: port {port}: turned off: DMA faults of the controller's driver" for port in (1, 7, 6))
    with run("", USBNET_OPTIONS, KBD + USBNET + usb_stick(boot, 1)) as b:
        b.up()
        b.again(served)
        for n in range(1, 6):
            gone = max(0, n - 2)
            waited = [KBD_TYPES, USBNET_UP, served]
            # The stick's, then the adapter's, then the keyboard's.
            stay = waited if n < 3 else [KBD_TYPES, USBNET_UP] if n == 3 else [KBD_TYPES] if n == 4 else []
            counts = {pattern: b.count(pattern) for pattern in stay}
            b.monitor.command("sendkey f5 100")
            b.until(r"root: usb: xhci ended; starting it again", n)
            for pattern, count in counts.items():
                b.until(pattern, count + 1)
            time.sleep(3.5)
            off = [b.count(pattern) > 0 for pattern in offs]
            if off != [at < gone for at in range(3)]:
                raise OSError(f"after {n} ends with faults the ports off (stick, adapter, keyboard) are {off}")
            if n < 3:
                b.answered("files VOLUME-0000:", STICK_LISTING)
            else:
                b.answered("files VOLUME-0000:", ["there is no volume VOLUME-0000"])
            if n < 4:
                b.fetch("one", f"after{n}")
            else:
                b.answered("ping 10.0.2.2", ["the network cable is out"])
            if n < 5:
                b.keyboard_types()
        # The keyboard is off: nothing typed on it arrives.
        mark = len(b.output())
        for c in "zqzq":
            b.monitor.command(f"sendkey {c} 20")
            time.sleep(0.12)
        time.sleep(2)
        b.answered("files", ["after3"])
        if "zq" in b.output()[mark:]:
            raise OSError(f"the keyboard whose port is off typed: {b.output()[mark:][-600:]!r}")
    return {f"after{n}": "one" for n in (1, 2, 3)}


USBNET_CASES = {
    "": usbnet_basic, "card": usbnet_card, "pull": usbnet_pull, "kill": usbnet_kill, "hub": usbnet_hub,
    "ends": usbnet_ends, "reader": usbnet_reader, "lost": usbnet_lost, "macs": usbnet_macs, "off": usbnet_off,
    "said": usbnet_said, "seed": usbnet_seed, "dma": usbnet_dma, "thrice": usbnet_thrice,
}


def run_full_usbnet(machine, name, log, timeout):
    """The boots of one line of `full_usbnet_machine`. Each gives what the last
    of them wrote to the disk, which the host compares."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    random_bytes = random.Random(12).randbytes
    bodies = {"one": random_bytes(5_000), "big": random_bytes(200_000), "slow": random_bytes(30_000)}
    ok = b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n"
    sent = [0]

    def trickle():
        yield ok % len(bodies["slow"])
        for at in range(0, len(bodies["slow"]), 1000):
            time.sleep(0.5)
            sent[0] += 1
            yield bodies["slow"][at:at + 1000]

    web = Web({"/one": ok % 5_000 + bodies["one"], "/big": ok % 200_000 + bodies["big"], "/slow": trickle})
    web.sent = sent
    deadline = time.monotonic() + timeout
    boots, problems, texts = [], [], []

    @contextlib.contextmanager
    def run(what, options, devices):
        part = f"{log}.{what}" if what else f"{log}.boot"
        boot = UsbnetBoot(machine, name, part, web, options, devices, deadline)
        boots.append(boot)
        try:
            with boot:
                yield boot
        finally:
            text = log_text(part)
            os.remove(part)
            texts.append(f"===== {what or 'the boot'} =====\n{text}")
            if problem := PANIC.search(text):
                problems.append(f"{what}: saw '{problem.group(0)}'")
            problems.extend(f"{what}: saw '{wrong}'" for wrong in ("WRONG", "storage driver") if wrong in text)
            problems.extend(f"{what}: {p}" for p in check_memory(text, machine["ram"]))

    try:
        wanted = USBNET_CASES[machine["case"]](name, run)
        if not problems:
            problems += host_check(boots[-1].disk)
            for on_disk_name, what in wanted.items():
                problems += [f"on the host: {p[:200]}" for p in host_reads(boots[-1].disk, on_disk_name, bodies[what])]
        if not problems:
            os.remove(boots[-1].disk)
    except OSError as error:
        problems.append(str(error))
    finally:
        web.close()
    text = "\n".join(texts)
    with open(log, "w") as f:
        f.write(text)
    return text, problems


# The fault test of the joined `full` (docs/design-one-kernel.md): rounds in one
# boot of `full-crash`, each ending the file service, the storage driver, a
# network program and the USB programs while files come in. A file whose
# content begins so ends what it names, as it is written (`files.rs`).
END_FS, END_DRIVER = b"END.FS!\n", b"END.DRV!\n"
# What the fault test copies whole: one small, one that takes about three
# seconds at the stick's pace, one that takes ten.
FAULT_COPIES = {"SMALL.TXT": b"a small file of one cluster\n", "MID.BIN": random.Random(15).randbytes(3 << 20),
                "BIG.BIN": random.Random(16).randbytes(10 << 20)}
# Fewer than any of the programs' supervisors gives up at.
FAULT_ROUNDS = 3
# The line each part's end leaves, by part. After a fault these may grow for
# what it was meant to hit and for nothing else: a part that is ended or
# restarted beside it answers again, and only its line shows it.
FAULT_PARTS = {
    "files": r"root: files restarted \(",
    "driver": r"root: the storage driver \(instance \d+\) ended",
    "net": r"root: net restarted",
    "vnet": r"root: vnet restarted",
    "usbkbd": r"root: usb: port 6: the keyboard's driver (?:ended|stopped answering)",
    "usbread": r"root: usb: port 1: usbread (?:ended|did not)",
    "usbdisk": r"root: usb: port 1: the stick's driver (?:ended|stopped answering)",
    "xhci": r"root: usb: xhci .*; starting it again",
    "off": r"turned off|given up|is off until",
}
# With the USB adapter in the card's place, `usbnet` is what `vnet` is, and no
# line of the root task's says that `net` ended: the kernel's does.
FAULT_PARTS_USBNET = dict(FAULT_PARTS, **{
    "net": r"\[kernel\] net (?:killed|exited|ended)|net did not attach to the new usbnet",
    "vnet": r"root: usbnet (?:ended|stopped answering|did not)",
})


def ended_wrongly(before, now, parts, usbnet):
    """The parts, of counts of end lines, that ended though not of `parts`, or
    more than once for it. `usbnet`'s one fault can end two of it: its port is
    then listed anew, and takes with it the one that was just offered."""
    most = {"vnet": 2} if usbnet else {}
    return sorted(part for part in now if now[part] - before[part] > (most.get(part, 1) if part in parts else 0))


def newest(lines, counted):
    """The last of `lines` if there are more than `counted` of them, so that an
    earlier round's is not taken for this one's, and the count to go on from."""
    return (lines[-1] if len(lines) > counted else None), len(lines)


def bare(said):
    """What the shell said, without the volume's name before a path in its
    messages (`docs/design-volumes.md` 7), which the pool's identifier is
    part of. A typed line keeps it. `x86-full-volumes-paths` checks the names."""
    named = r"(?:(?<= to )|(?<= from )|(?<=removed )|(?<=made the folder )|(?<=renamed ))(?:[A-Z0-9]+-)+[0-9A-F]{4}:"
    return re.sub(named, "", said)


class Boot:
    """A QEMU with its serial port and monitor, typed at."""

    def __init__(self, process, monitor, log, deadline, parts):
        self.process, self.monitor, self.log, self.deadline = process, monitor, log, deadline
        self.parts = parts
        # Whether volumes' names are taken out of what is said (`bare`).
        self.unnamed = True

    def output(self):
        text = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|[\r\0]", "", log_text(self.log))
        return bare(text) if self.unnamed else text

    def whole(self):
        text = self.output()
        return text[:text.rfind("\n") + 1]

    def wait(self, ready, what):
        while True:
            found = ready()
            if found:
                return found
            stop = PANIC.search(self.output()) or re.search(r"(root|xhci|usbkbd|usbread|usbput|shell|console|files): WRONG.*$",
                                                            self.whole(), re.MULTILINE)
            if stop or self.process.poll() is not None or time.monotonic() > self.deadline:
                raise OSError(f"no {what} ({stop.group(0) if stop else 'ended or out of time'})")
            time.sleep(0.05)

    def lines(self, pattern):
        return lines_found(pattern, self.whole())

    def until(self, pattern, count=1):
        return self.wait(lambda: len(self.lines(pattern)) >= count and self.lines(pattern), f"'{pattern}' times {count}")

    def serial(self, text):
        self.process.stdin.write(text.encode())
        self.process.stdin.flush()

    def start(self, line):
        """Enters `line`; `ended` waits for its prompt."""
        mark = len(self.output())
        self.serial(line + "\r")
        return line, mark

    def counts(self):
        return {part: len(self.lines(pattern)) for part, pattern in self.parts.items()}

    def hit(self, before, *parts):
        """The restarts are done, no part but `parts` was ended since
        `before`, and none of those more often than one fault does. That each
        was ended is what the caller waited for: a line of an end comes as the
        shell answers, which may cut it where no count finds it."""
        time.sleep(3.5)
        now = self.counts()
        if wrong := ended_wrongly(before, now, parts, self.parts is FAULT_PARTS_USBNET):
            raise OSError(f"a fault of {sorted(parts)} ended {wrong}: {before} then {now}")

    def ended(self, started):
        """What was printed up to the command's prompt. Another program's line
        may be mixed into it, byte by byte: nothing is read off it."""
        line, mark = started
        prompt_after(self.output, self.wait, self.serial, mark, line)
        return self.output()[mark:]

    def answered(self, line, *expected):
        """Enters `line`, which changes nothing, until what it says holds each
        of `expected`: three times, for what another line was mixed into. A
        `ping` or a stick's listing is entered again only if its text was cut, and not
        if it said something else."""
        for _ in range(3):
            said = self.ended(self.start(line))
            if all(e in said for e in expected):
                return said
            if line.startswith(("ping ", "files VOLUME-")) and not all(said_in(e, said) for e in expected):
                break
            print(f"'{line}' is entered again: not found whole, {said[-300:]!r}", flush=True)
            time.sleep(1)
        raise OSError(f"'{line}' did not say {expected}: {said[-600:]!r}")

    def type_text(self, text):
        for c in text:
            self.monitor.command(f"sendkey {TYPED_KEYS.get(c) or c} 20")
            time.sleep(0.12)

    def idle(self):
        idle(self.output, self.wait, self.serial)


def fault_stick():
    """The stick of the fault test: `STICK_NAMES`, and files to copy. A copy of
    `END.FS` or `END.DRV` ends the file service or the storage driver a
    megabyte in, one of `END.RD`, `END.DSK` or `END.HC` ends a USB program."""
    ends_driver = bytearray(pattern_bytes(3 << 20, 13))
    ends_driver[1 << 20:(1 << 20) + len(END_DRIVER)] = END_DRIVER
    ends_files = bytearray(pattern_bytes(3 << 20, 14))
    ends_files[1 << 20:(1 << 20) + len(END_FS)] = END_FS
    files = dict(FAULT_COPIES, **{"END.FS": bytes(ends_files), "END.DRV": bytes(ends_driver),
                                  "END.RD": pattern_bytes(3 << 20, 3), "END.DSK": pattern_bytes(3 << 20, 4),
                                  "END.HC": pattern_bytes(3 << 20, 5)})
    volume = usb_volume(dict(STICK_NAMES, **files))
    assert volume.count(b"HOSTILE TXT") == 1
    return stick_disk(volume.replace(b"HOSTILE TXT", STICK_HOSTILE))


def full_faults_machine(usbnet=False):
    if usbnet:
        machine = full_usbnet_machine("faults", "the rounds of `x86-full-faults` over the USB network adapter, with "
                                      "`usbnet` in `vnet`'s place", "fullcrash")
        return dict(machine, runner=run_full_faults, usbnet=True, timeout=900)
    machine = usb_keyboard_machine("x86-full-faults", "fullcrash",
                                   "rounds of ends of the file service, the storage driver, `net`, `vnet` and the USB "
                                   "programs while files come in; every file is read back on the host")
    # Three rounds of copies at the stick's pace: longer than the job gives.
    # With 1 GiB, so that the service's budget is the largest step's: the
    # start and the restarts of a real machine. `x86-full-faults-usbnet` runs
    # the same rounds on the small one.
    command = list(machine["command"])
    command[command.index("-m") + 1] = "1G"
    return dict(machine, command=command, ram=mib("1G"), runner=run_full_faults, usbnet=False, timeout=900)


def check_files_starts(text, ram):
    """Every start of the supervised file service, the first and each after an
    end of it, had the budget for this machine's memory."""
    starts = len(re.findall(r"root: the file service \(instance \d+\) has \d+ MiB", text))
    if starts < 2:
        return [f"root said what the file service has for {starts} starts, wanted the first and a restart"]
    return check_files_budget(text, ram)


def run_full_faults(machine, name, log, timeout):
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    stick = os.path.join(OUT, f"usb-stick-{name}.img")
    make_stick(in_nvme_target(X86_KERNEL, machine["kernel"]), stick,
               USBNET_OPTIONS if machine["usbnet"] else KBD_OPTIONS)
    plugged = os.path.join(OUT, f"stick-{name}.img")
    with open(plugged, "wb") as f:
        f.write(fault_stick())
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    command = on_disk(machine, disk) + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={stick}",
        "-device", "usb-storage,bus=boot.0,drive=stick,removable=on,bootindex=0",
        "-device", "usb-kbd,id=k1,bus=usb.0,port=2",
        # A `-blockdev` stays when its device is pulled; a `-drive` does not.
        # 1 MiB a second: a copy is still under way when a part ends.
        "-object", "throttle-group,id=oneMiB,x-bps-total=1048576",
        "-blockdev", f"driver=file,node-name=plugfile,filename={plugged}",
        "-blockdev", "driver=throttle,node-name=plugged,throttle-group=oneMiB,file=plugfile",
        "-device", "usb-storage,id=plugged,drive=plugged,bus=usb.0,port=1,removable=on",
    ] + (["-device", usbnet_device()] if machine["usbnet"] else [])
    ok = b"HTTP/1.1 200 OK\r\n"
    random_bytes = random.Random(23).randbytes

    def sized(body):
        return ok + b"Content-Length: %d\r\n\r\n" % len(body) + body

    def trickle(body):
        def pieces():
            yield ok + b"Content-Length: %d\r\n\r\n" % len(body)
            for at in range(0, len(body), 1000):
                time.sleep(0.2)
                yield body[at:at + 1000]
        return pieces

    # What each path serves, and what each file is to hold at the end.
    answers, bodies, wanted = {}, {}, {}

    def serve(path, body, slow=False):
        bodies[path] = body
        answers["/" + path] = trickle(body) if slow else sized(body)

    serve("kept", random_bytes(150_001))
    for r in range(1, FAULT_ROUNDS + 1):
        serve(f"plain{r}", random_bytes(120_000 + r))
        serve(f"fs{r}", END_FS + random_bytes(90_000))
        serve(f"drv{r}", END_DRIVER + random_bytes(130_000 + r))
        serve(f"after{r}", random_bytes(40_000 + r))
        serve(f"slow{r}", random_bytes(60_000 + r), slow=True)
        serve(f"beside{r}", random_bytes(60_000 + r), slow=True)
    web = Web(answers)
    at = f"http://10.0.2.2:{web.port}"
    problems = []
    # Files a command that lost its network must leave nothing of, and those
    # that are there whole or not at all.
    absent, either = [], {}
    places = {"root": [], "netroot": [], "files": [], "usb": []}
    text = ""
    try:
        with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
            path = os.path.join(sockets, "monitor")
            process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                       stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                parts = FAULT_PARTS_USBNET if machine["usbnet"] else FAULT_PARTS
                full_faults_rounds(Boot(process, Monitor(path, process), log, time.monotonic() + timeout, parts),
                                   at, bodies, wanted, absent, either, places, machine["usbnet"])
            except OSError as error:
                problems.append(str(error))
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
    finally:
        web.close()
    with open(plugged, "rb") as f:
        if f.read() != fault_stick():
            problems.append("the stick was written")
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    problems += [f"saw '{wrong}'" for wrong in ("WRONG", "given up", "  .incoming-", "the network is gone",
                                                "the file system is gone", "no USB from here on") if wrong in text]
    # One access of the card's may be refused: `net` ends while frames come in,
    # its buffers are taken back at once, and `vnet` resets the card only after.
    # The count is the card's driver's, said again as it goes. None elsewhere.
    plain = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|\r", "", text)
    for who, count, allowed in [(line.split(":")[0], int(n), int(line.startswith("vnet:")))
                                for line, n in re.findall(r"^(.*?(\d+) (?:DMA|IOMMU) faults.*)$", plain, re.MULTILINE)]:
        if count > allowed:
            problems.append(f"{who}: {count} DMA faults")
    # The same after each round: nothing is left behind by a restart. (Looked
    # at only where the rounds were gone through.)
    if all(places.values()):
        for who, seen in places.items():
            # `netroot`'s line comes as the shell answers, which may cut it
            # past finding: one round's may be missing. The others have none
            # of this: each is said when the shell is quiet, or more than once
            # in a round.
            found = [slots for slots in seen if slots is not None]
            if len(seen) != FAULT_ROUNDS or len(found) < FAULT_ROUNDS - (who == "netroot") or len(set(found)) != 1:
                problems.append(f"{who}'s free slots after the rounds: {seen}")
        problems += check_places(text, FULL_USB_PLACES)
    problems += check_files_starts(text, machine["ram"])
    problems += check_memory(text, machine["ram"]) + host_parts(disk) + host_check(disk)
    # Commits from before and after each end of the file service: the one started again says of its times what the first did.
    problems += host_boot_notes(disk)
    for file, body in wanted.items():
        problems += [f"on the host, {file}: {p[:200]}" for p in host_reads(disk, file, body)]
    for file in absent + list(either):
        there = not host_reads_nothing(disk, file)
        if there and (file in absent or host_reads(disk, file, either[file])):
            problems.append(f"on the host, {file} is there, in part or after a command that changed nothing")
    if not problems:
        os.remove(disk)
        os.remove(plugged)
    return text, problems


def host_reads_nothing(disk, path):
    """Whether `nacre-fs` finds no file `path` on the host."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    cat = subprocess.run([NACRE_FS, "cat", image, path], capture_output=True)
    os.remove(image)
    return cat.returncode != 0


def full_faults_rounds(boot, at, bodies, wanted, absent, either, places, usbnet):
    """The rounds. `bring` is the one way a file comes in, so that another (a
    copy from the stick) is one more like it. What a command did is read off
    the files, not off what it printed."""
    served = r"root: usb: port 1: the stick is served, \d+ blocks, \d+ ms after it was listed$"
    def bring(path, file):
        return boot.start(f"fetch {at}/{path} {file}")

    def brought(started, path, file):
        """It arrived: the host compares it at the end."""
        boot.ended(started)
        wanted[file] = bodies[path]

    def keyboard_types(said):
        mark = len(boot.output())
        boot.type_text("run demo\n")
        boot.wait(lambda: "demo: type a line: " in boot.output()[mark:], "the program's prompt")
        boot.type_text(f"still {said}\n")
        boot.until(rf"demo: you typed: still {said}(?=\[|$)")
        time.sleep(1)

    def again(line, before):
        """A USB program is back: said, and then the rest of what is said."""
        boot.until(line, before + 1)

    working = r"root: usb: working again \d+ ms after the failure was noticed"
    typing = r"root: usb: typing again \d+ ms after the failure was noticed"

    def network_back(who):
        """The line that says `net`, or the card's driver, is there again."""
        if not usbnet:
            return rf"root: {who} restarted \(instance"
        # `net`'s own lease: the root task's line after it is often cut.
        return r"net: lease " if who == "net" else USBNET_UP.rstrip("$")

    gone = ("the stick is gone", "the stick failed", "there is no stick", "there is no volume",
            "the stick was changed or its reader restarted")
    renewed = ("the file system was restarted; try again",)
    reopened = ("the file system failed and was opened again; nothing was changed",)

    def copy(source, target="keep.bin"):
        return boot.start(f"copy VOLUME-0000:{source} {target}")

    def stopped(started, ends):
        """The copy failed, and said why: the old file is still there."""
        line, mark = started
        boot.idle()
        said = boot.output()[mark:]
        if said_in("copied ", said) or not any(said_in(e, said) for e in ends):
            raise OSError(f"'{line}' was to end with one of {ends}: {said[-600:]!r}")
        boot.answered("files", "  keep.bin  8 bytes")

    def copied(source, target):
        """It arrived: the host compares it at the end."""
        boot.start(f"copy VOLUME-0000:{source} {target}")
        boot.idle()
        wanted[target] = FAULT_COPIES[source]

    boot.until(KBD_TYPES)
    boot.until(r"net: lease ")
    boot.until(r"files: opened a pool .* sessions at most.*$")
    boot.until(served)
    boot.until(r"xhci idle: .*$")
    time.sleep(3.5)
    brought(bring("kept", "kept"), "kept", "kept")
    boot.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
    wanted["keep.bin"] = b"keep me\n"
    # The first round's commands under an end are fetches and listings, the
    # others' copies from the stick: each part ends as often in all.
    places_said = {"root": r"root: (\d+) slots are free after the restart",
                   "netroot": r"root: netroot has (\d+) slots free",
                   "files": r"files: (\d+) slots are free for sessions",
                   "usb": r"root: usb: (\d+) slots are free, \d+ at the least so far"}
    # What was said before the first round is none of a round's.
    counted = {part: len(boot.lines(pattern)) for part, pattern in places_said.items()}
    for r in range(1, FAULT_ROUNDS + 1):
        brought(bring(f"plain{r}", f"plain{r}"), f"plain{r}", f"plain{r}")
        # The file service ends at the first write of a file that was to take
        # the place of one, or a megabyte into a copy: the old one stays. In
        # the second round the keyboard's driver ends with it.
        before = boot.counts()
        opened = len(boot.lines(r"files: opened a pool "))
        ended = len(boot.lines(r"root: files restarted \(instance \d+, after an end of kind \d+\)"))
        typed_again = len(boot.lines(typing))
        if r == 1:
            bring(f"fs{r}", "kept")
        else:
            started = copy("END.FS")
            if r == 2:
                time.sleep(0.5)
                boot.monitor.command("sendkey shift-f12 500")
        boot.until(r"root: files restarted \(instance \d+, after an end of kind \d+\)", ended + 1)
        boot.until(r"files: opened a pool ", opened + 1)
        if r == 2:
            again(typing, typed_again)
        if r > 1:
            stopped(started, renewed)
        else:
            boot.idle()
        boot.hit(before, "files", *(["usbkbd"] if r == 2 else []))
        # The storage driver ends under a file that comes in, or under a copy;
        # in the third round `vnet` ends during that copy too.
        before = boot.counts()
        ended = len(boot.lines(r"root: ended the storage driver, as the test asks"))
        rewired = len(boot.lines(r"root: files rewired \(driver instance \d+\)"))
        restarted = len(boot.lines(network_back("vnet")))
        if r == 1:
            bring(f"drv{r}", f"drv{r}")
        else:
            if r == 3:
                # Its answer is not waited for: `vnet` speaks into it.
                boot.start("lookup crash-vnet-3.test")
            started = copy("END.DRV")
        boot.until(r"root: ended the storage driver, as the test asks", ended + 1)
        boot.until(r"root: files rewired \(driver instance \d+\)", rewired + 1)
        if r == 3:
            boot.until(network_back("vnet"), restarted + 1)
        if r == 1:
            boot.idle()
            boot.hit(before, "driver")
            # There whole, or not there: the write that met the driver's end is
            # not run again (docs/restart-w2.md).
            listing = boot.answered("files", "  kept  150001 bytes")
            if f"  drv{r}  {len(bodies[f'drv{r}'])} bytes" in listing:
                wanted[f"drv{r}"] = bodies[f"drv{r}"]
            else:
                either[f"drv{r}"] = bodies[f"drv{r}"]
        else:
            stopped(started, reopened)
            boot.hit(before, "driver", *(["vnet"] if r == 3 else []))
        brought(bring(f"after{r}", f"after{r}"), f"after{r}", f"after{r}")
        copied("SMALL.TXT", f"small{r}")
        # A network program and the keyboard's driver end under one file, and
        # the stick is pulled. `vnet`'s end loses nothing; `net`'s loses a
        # fetch and no copy. The pull loses a copy that is still under way:
        # the second round's is large enough to be.
        who = "vnet" if r == 3 else "net"
        boot.start(f"lookup crash-{who}-3.test")
        before = boot.counts()
        typed_again = len(boot.lines(typing))
        restarted = len(boot.lines(network_back(who)))
        if r == 1:
            slow = bring(f"slow{r}", f"slow{r}")
        elif r == 2:
            slow = copy("BIG.BIN")
        else:
            slow = copy("MID.BIN", f"copy{r}")
        time.sleep(1)
        boot.monitor.command("sendkey shift-f12 500")
        # The stick's programs go on, seen while the stick is still in.
        stick = len(boot.lines(served))
        again(typing, typed_again)
        time.sleep(3.5)
        now = boot.counts()
        if len(boot.lines(served)) != stick or any(now[p] != before[p] for p in ("usbread", "usbdisk", "xhci")):
            raise OSError(f"the keyboard's driver took the stick's programs with it: {before} then {now}")
        if r == 3:
            boot.idle()
            wanted[f"copy{r}"] = FAULT_COPIES["MID.BIN"]
        pulls = len(boot.lines(USB_GONE))
        boot.monitor.command("device_del plugged")
        boot.until(USB_GONE, pulls + 1)
        if r == 2:
            stopped(slow, gone)
        elif r == 1:
            # (Its message comes among the restart's lines, and is not looked
            # for: that nothing was left is.)
            boot.idle()
            absent.append(f"slow{r}")
        boot.until(network_back(who), restarted + 1)
        boot.hit(before, who, "usbkbd")
        stick = len(boot.lines(served))
        said = boot.monitor.command("device_add usb-storage,id=plugged,drive=plugged,bus=usb.0,port=1,removable=on")
        if "Error" in said:
            raise OSError(f"the stick was not plugged: {said!r}")
        boot.until(served, stick + 1)
        boot.hit(before, who, "usbkbd")
        # `usbread`, then `usbdisk`, end under a listing or a copy. The one
        # goes with the other: `usbread` holds a session on `usbdisk`.
        for folder, file, said, part in (("CRASH.ME", "END.RD", r"usbread: ending, as the test asks", "usbread"),
                                         ("KILL.DSK", "END.DSK", r"root: usb: ending usbdisk, as the test asks",
                                          "usbdisk")):
            before = boot.counts()
            stick, worked = len(boot.lines(served)), len(boot.lines(working))
            asked = len(boot.lines(said))
            if r == 1:
                boot.start(f"files VOLUME-0000:{folder}")
            else:
                started = copy(file)
            boot.until(said, asked + 1)
            boot.until(served, stick + 1)
            again(working, worked)
            if r > 1:
                stopped(started, gone)
            else:
                boot.idle()
            boot.hit(before, part)
            boot.answered("files VOLUME-0000:docs", "  NOTE.TXT  7 bytes")
        # The controller's driver hangs while a file comes in or is copied, and
        # takes the keyboard's and the stick's with it. In the third round the
        # root task ends it during a copy.
        before = boot.counts()
        stick, worked = len(boot.lines(served)), len(boot.lines(working))
        types = len(boot.lines(KBD_TYPES))
        # A USB adapter goes with its controller, and `net` loses its lease.
        joined, leases = len(boot.lines(network_back("vnet"))), len(boot.lines(r"net: lease "))
        ends = r"root: usb: ending xhci, as the test asks" if r == 3 else r"xhci: hanging, as the test asks"
        asked = len(boot.lines(ends))
        if r == 3:
            beside = copy("END.HC")
        else:
            beside = bring(f"beside{r}", f"beside{r}") if r == 1 else copy("BIG.BIN")
            time.sleep(0.5)
            boot.monitor.command("sendkey f7-j 100")
        boot.until(ends, asked + 1)
        if r == 1 and not usbnet:
            brought(beside, f"beside{r}", f"beside{r}")
        elif r == 1:
            boot.idle()
            absent.append(f"beside{r}")
        again(working, worked)
        # The keyboard is bound again and is not charged with a failure, so it
        # does not say that it types "again".
        boot.until(KBD_TYPES, types + 1)
        boot.until(served, stick + 1)
        if usbnet:
            boot.until(network_back("vnet"), joined + 1)
            boot.until(r"net: lease ", leases + 1)
        if r > 1:
            stopped(beside, gone)
        # `usbnet` goes with its controller: by itself, which is said, or ended
        # by `netroot`, which is not.
        boot.hit(before, "xhci", *(["vnet"] if usbnet else []))
        # Everything answers again. (A line the keys may have left goes first.)
        boot.answered("")
        boot.answered("ping 10.0.2.2", "4 of 4")
        boot.answered("files VOLUME-0000:docs", "  NOTE.TXT  7 bytes")
        boot.answered("files", "  kept  150001 bytes")
        keyboard_types(r)
        # And a copy after all of the round's ends, whole on the host.
        copied("MID.BIN", f"end{r}")
        for part, pattern in places_said.items():
            slots, counted[part] = newest(boot.lines(pattern), counted[part])
            places[part].append(slots)
    boot.answered("files", *(f"  {file}  {len(body)} bytes" for file, body in wanted.items()))


# `full` with an NVMe drive (docs/design-one-kernel.md 11). The drive keeps what
# is written to it, so that a write that was not to happen would show.
FULL_NVME_SERVED = r"root: usb: port 1: the stick is served, \d+ blocks, \d+ ms after it was listed$"
FULL_NVME_SAYS_READ_ONLY = "nvme: READ-ONLY: this build has no write gate"


def nonzero_pool_disk():
    """The test disk with one byte that is not zero far into its pool
    partition: neither a pool nor blank."""
    disk = virtio_gpt()
    disk[(POOL_FIRST + POOL_SECTORS // 2) * 512 + 7] = 1
    return disk


def foreign_disk():
    """A Windows-like disk with no partition of the Nacre pool type."""
    disk = windows_gpt()
    block = 512
    parts = [(ESP_TYPE, bytes([0x30]) * 16, 34, 161, 1 << 63, "EFI system partition"),
             (BASIC_DATA_TYPE, bytes([0x31]) * 16, 194, POOL_FIRST + POOL_SECTORS - 1, 0, "Basic data")]
    for at, data in gpt_blocks(len(disk) // block, parts):
        disk[at:at + len(data)] = data
    return disk


def outside_window_disk():
    """A blank partition of the pool type that is not where the gate's window
    is: one block further on."""
    return windows_gpt(nacre=(POOL_FIRST + 1, POOL_FIRST + POOL_SECTORS - 1))


# Cases that may change nothing on the drive: the kernel, the drive (none:
# no drive), its serial, what is said of it, and what `files` and a `write`
# answer. In each, the network and the USB stick work.
NO_FILES = ("there is no file system", "there is no file system")
FULL_NVME_UNTOUCHED = {
    "foreign": ("fullnvme", foreign_disk, NVME_SERIAL,
                ("store: the disk has no partition of the Nacre pool type", "nvme: WRITE GATE WITHDRAWN:"), NO_FILES),
    "foreign-ro": ("full", foreign_disk, NVME_SERIAL,
                   (FULL_NVME_SAYS_READ_ONLY, "store: the disk has no partition of the Nacre pool type"), NO_FILES),
    "no-table": ("fullnvme", lambda: bytearray(34 << 20), NVME_SERIAL, ("nvme: WRITE GATE WITHDRAWN:",), NO_FILES),
    "nonzero": ("fullnvme", nonzero_pool_disk, NVME_SERIAL,
                ("files: refusing the data partition: it holds no pool, and it is not to be formatted this way",),
                NO_FILES),
    # The writing kernel formats nothing, a partition that is all zero neither.
    "blank": ("fullnvme", virtio_gpt, NVME_SERIAL,
              ("files: this kernel formats no disk",
               "files: refusing the data partition: it holds no pool, and it is not to be formatted this way"),
              NO_FILES),
    "outside": ("fullnvme", outside_window_disk, NVME_SERIAL, ("nvme: WRITE GATE WITHDRAWN:",), NO_FILES),
    "blank-ro": ("full", virtio_gpt, NVME_SERIAL,
                 (FULL_NVME_SAYS_READ_ONLY, "files: refusing the data partition: it takes no writes, and holds no pool"),
                 NO_FILES),
    "serial": ("fullnvme", virtio_gpt, "NACRE-QEMU-0002",
               ("nvme: its serial number is not the one this build names",
                "root: the disk's file system stopped: the disk driver ended"), NO_FILES),
    "none": ("fullnvme", None, NVME_SERIAL,
             ("block: no virtio-blk function", "root: the disk's file system stopped: the disk driver ended"), NO_FILES),
}


def full_nvme_machine(name, kind, case, note):
    machine = usb_keyboard_machine(name, kind, note)
    command = list(machine["command"])
    at = next(i for i, a in enumerate(command) if a.startswith("virtio-blk-pci"))
    # The virtio disk and its drive: the test adds what it wants.
    del command[at - 3:at + 1]
    # Without this OVMF puts the drive's 64-bit BAR above 4 GiB (`nvme_machine`).
    command += ["-fw_cfg", "name=opt/ovmf/X-PciMmio64Mb,string=0"]
    # The serving line reads the pool back with the kernel that cannot write,
    # and `both` boots that one too.
    also = ("full",) if case in ("serve", "both") else ()
    return dict(machine, command=command, runner=run_full_nvme, case=case, also=also)


def full_nvme_boot(machine, name, log, timeout, kind, drives, script, options=b"", slow=False, trace=None,
                   more_files=None, commands=None, sticks=None):
    """One boot: `drives` are (id, path, device), `options` more of the boot
    options and `script` is given the `Boot`. `more_files`: what else is on the stick. `slow`: the stick gives 1 MiB a
    second. `trace`: a file for what QEMU's NVMe drive says of a shutdown. `commands`: a file for QEMU's trace of
    the NVMe commands, a shutdown among them; not with `trace`.

    `sticks`: `None`, and the computer is started from a stick on the controller Nacre does not drive, with a data
    stick on port 1. Else the stick it is started from is on the controller Nacre drives, as on the laptop, and
    `more_files` is all that the stick to be read holds: `copied` is one ordinary FAT32 stick with those files and
    EFI/ on port 1; `img-lower` and `img-higher` are the image with its EFI system partition on one port and an
    ordinary stick on the lower or the higher other one."""
    make = os.path.join(OUT, f"usb-stick-{name}.img")
    boot_port, port = {None: (None, 1), "copied": (1, None), "img-lower": (3, 1), "img-higher": (1, 3)}[sticks]
    if sticks == "copied":
        with open(in_nvme_target(X86_KERNEL, kind), "rb") as f:
            efi = {"BOOT": {"BOOTX64.EFI": f.read(), "NACRE.CFG": options + KBD_OPTIONS}}
        with open(make, "wb") as f:
            f.write(stick_disk(usb_volume({**more_files, "EFI": efi})))
    else:
        make_stick(in_nvme_target(X86_KERNEL, kind), make, options + KBD_OPTIONS)
    main = os.path.join(OUT, f"stick-main-{name}.img")
    files = copy_kill_files() if kind == "fullnvmecrash" else copy_files()
    files = {**files, **(more_files or {})} if sticks is None else more_files
    with open(main, "wb") as f:
        f.write(stick_disk(usb_volume(files)))
    where = f"bus=usb.0,port={boot_port}" if boot_port else "bus=boot.0"
    data = f"usb-storage,id=main,drive=main,bus=usb.0,port={port},removable=on"
    command = machine["command"] + [
        "-drive", f"if=none,id=stick,format=raw,snapshot=on,file={make}",
        "-device", f"usb-storage,{where},drive=stick,removable=on,bootindex=0",
        "-device", "usb-kbd,id=k1,bus=usb.0,port=2",
    ] + (["-device", data] if port else [])
    at = command.index(data) - 1 if port else len(command)
    command[at:at] = [] if not port else [
        "-object", "throttle-group,id=oneMiB,x-bps-total=1048576",
        "-blockdev", f"driver=file,node-name=mainfile,filename={main}",
        "-blockdev", "driver=throttle,node-name=main,throttle-group=oneMiB,file=mainfile",
    ] if slow else ["-blockdev", f"driver=file,node-name=main,filename={main}"]
    if trace:
        command += ["-D", trace, "-trace", "enable=pci_nvme_mmio_shutdown_*"]
    for ident, path, device, *more in drives:
        command += ["-drive", f"if=none,id={ident},format=raw,file={path}" + "".join(more), "-device", device]
    if commands:
        for event in NVME_TRACE_EVENTS:
            command += ["-trace", f"enable={event}"]
    deadline = time.monotonic() + timeout
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        # The commands' trace goes to the standard error, which QEMU does not buffer: a
        # machine that is killed has said every command it took.
        errors = open(commands, "wb") if commands else subprocess.STDOUT
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=errors)
        try:
            boot = Boot(process, Monitor(path, process), log, deadline, {})
            # The shell's first line is cut by another program's now and then:
            # either of the two that say it has started will do, and `idle`
            # then waits for its prompt.
            boot.wait(lambda: any(said_in(line, boot.output()) for line in
                                  ("nacre shell; type help", "slots are free beside the shell")), "a shell")
            served = port or boot_port
            boot.until(FULL_NVME_SERVED.replace("port 1:", f"port {served}:"))
            time.sleep(3.5)
            boot.idle()
            script(boot)
        finally:
            process.kill()
            process.wait()
            os.remove(make)
            os.remove(main)
            if commands:
                errors.close()
                # What QEMU had to say besides the trace.
                with open(commands, "rb") as said, open(log, "ab") as out:
                    out.writelines(line for line in said if b"pci_nvme_" not in line)
    return log_text(log)


def nvme_register(monitor, offset):
    """A register of the drive at 00:11.0, read from outside the guest."""
    bar = monitor.config((0, 0x11, 0), 0x10)
    at = bar & ~0xf
    if bar & 4:
        at |= monitor.config((0, 0x11, 0), 0x14) << 32
    answer = monitor.command(f"xp /1wx {at + offset:#x}")
    found = re.search(r": (0x[0-9a-f]+)", answer)
    if not found:
        raise OSError(f"the monitor gave no register: {answer!r}")
    return int(found.group(1), 16)


def nacres_queue(monitor):
    """Whether the admin queue of the drive at 00:11.0 is where Nacre's driver
    puts it (`QUEUE_IOVA` in nvme.rs, which is above all of this machine's RAM,
    where the firmware's own queue is): its `ASQ`, read from outside the guest.
    The firmware leaves the controller enabled and bus mastering on, so neither
    of those says who drives it."""
    queue = nvme_register(monitor, 0x28)
    return 0x1000_0000 <= queue < 0x1010_0000


def shell_said(boot, text):
    """What the shell says of its files, at its start and again after `help`:
    asked for, as the services' lines cut the one said at the start to pieces."""
    for _ in range(3):
        said = boot.ended(boot.start("help"))
        if said_in(text, said):
            return
        time.sleep(1)
    raise OSError(f"'help' did not say {text!r}: {said[-600:]!r}")


def start_greedy(b):
    """Starts the program that takes all it may of the machine's domains, threads
    and DMA spaces, and takes the console back: returns its number."""
    b.start("run --mem 8M /check greedy")
    b.until(r"startcheck: holding$", len(b.lines(r"startcheck: holding$")) + 1)
    taken = len(b.lines(r"console taken back: \d+ is still running$"))
    b.serial("\x1d")
    number = b.until(r"console taken back: (\d+) is still running$", taken + 1)[-1]
    time.sleep(0.5)
    return number if isinstance(number, str) else number[0]


def programs_from_files(b, program_bytes):
    """In the writing build (docs/design-posix.md 9.1): `startcheck` copied from
    the stick into the pool and started with arguments; one that reaches for
    what it was not given; and one that takes all it may of the machine's threads, domains
    and DMA spaces (a share of its own), beside which the shell, the files and `off` are to work: `off` is the last
    thing typed, with that one still running."""
    def said(line, *expected):
        """Enters `line` once: running a program again would not be the same."""
        text = b.ended(b.start(line))
        if missing := [e for e in expected if e not in text]:
            raise OSError(f"'{line}' did not say {missing}: {text[-700:]!r}")
        return text

    def greedy():
        return start_greedy(b)

    b.answered("copy VOLUME-0000:STARTCHK check", f"copied {program_bytes} bytes")
    said("run /check exit 6 \"two words\"", "argument 3: [two words]", "exited with code 6")
    said("run /check reach", "holds places 0 31", "files: not there", "network: not there", "exited with code 0")
    said("run --read /keep.bin /check handed", "handed /keep.bin: 8 bytes [keep me]", "exited with code 0")
    # A program writes below what it was handed, and nowhere else: the owner
    # allowed it on 2026-12-30 (docs/design-posix.md 9.1).
    b.answered("folder out", "made the folder out")
    b.answered("folder in", "made the folder in")
    b.answered("write in/a x", "wrote 2 bytes to in/a")
    said("run --write /out --read /in --space 1M /check written", "a file is made: ok", "no move out: ok", "no move in: ok",
         "no history: ok", "../x: ok", "no grant of its own: ok", "the space ends: ok", "what was stored stays: ok",
         "and can be removed: ok", "exited with code 0")
    # The top folder has no name that the parser takes.
    said("run --write / /check", "--read and --write take the path of a file or folder")
    said("run --write /.nacre /check", "what is in .nacre is the shell's")
    b.answered("show in/a", "x")
    number = greedy()
    # It got its own share and no more (docs/design-program-limits.md): no domain
    # past its own, three threads beside the first, no DMA space.
    for taken in (r"startcheck: took 0 domains, then OutOfMemory", r"startcheck: took 3 threads, then OutOfMemory",
                  r"startcheck: took 0 DMA spaces, then OutOfMemory"):
        if not b.lines(taken):
            raise OSError(f"the greedy program did not say '{taken}'")
    b.answered("write during kept", "wrote 5 bytes to during")
    b.answered("show during", "kept")
    b.answered("files", "during", "check")
    b.answered("copy VOLUME-0000:STARTCHK check2", f"copied {program_bytes} bytes")
    # It took what is its own and no more: the machine's domains and threads
    # are not used up, and another program starts beside it.
    said("run /check exit 2", "exited with code 2")
    b.answered(f"end {number}", f"ended {number}")
    said("run /check exit 2", "exited with code 2")
    greedy()
    said("off", "the files are finished", "the drive is flushed and shut down", OFF_SAFE)
    said("run /check exit 1", OFF_FILES)


def full_nvme_works(boot):
    """The network and the USB stick, whatever became of the disk."""
    # The service's line at a session's end cuts the shell's now and then,
    # after the number too, so each is entered again for that.
    for line, expected in (("ping 10.0.2.2", "4 of 4 answered"), ("files VOLUME-0000:", "SMALL.TXT")):
        for _ in range(3):
            said = boot.ended(boot.start(line))
            if said_in(expected, said):
                break
            time.sleep(1)
        else:
            raise OSError(f"'{line}' did not say {expected!r}: {said[-600:]!r}")


def one_own_root(before, after):
    """What is wrong unless the drive `after` differs from `before` by one
    checkpoint of an unchanged pool in the Nacre partition: the two slots of
    the next root (docs/filesystem-format.md 2 and 4) and the node of its pool
    tree."""
    block, node = 4096, 4
    first, end = POOL_FIRST * 512, (POOL_FIRST + POOL_SECTORS) * 512
    if before[:first] != after[:first] or before[end:] != after[end:]:
        return ["THE DRIVE CHANGED outside the Nacre partition"]
    blocks = (end - first) // block

    def at(data, n):
        return data[first + n * block:first + (n + 1) * block]

    def sequence(record):
        return struct.unpack_from("<Q", record, 56)[0] if record.startswith(b"NacreRT\0") else None

    newest = max(filter(None, (sequence(at(before, n)) for n in range(1, 65))), default=None)
    if newest is None:
        return ["no root on the drive before the boot"]
    slots = {1 + (newest + 1) % 64, blocks - 65 + (newest + 1) % 64}
    changed = {n for n in range(blocks) if at(before, n) != at(after, n)}
    records = {at(after, n) for n in slots}
    record = records.pop()
    if records or sequence(record) != newest + 1 or not slots <= changed:
        return [f"THE DRIVE CHANGED, and not by root {newest + 1} in both rings: blocks {sorted(changed)[:12]}"]
    address, length = struct.unpack_from("<QI", record, 72)
    tree = set(range(65 + address, 65 + address + (length + block - 1) // block))
    if length > node * block or 65 + address not in changed or not changed - slots <= tree:
        return [f"THE DRIVE CHANGED beside root {newest + 1} and its tree: blocks {sorted(changed - slots)[:12]}"]
    return []


def run_full_nvme(machine, name, log, timeout):
    """One case of `full` on an NVMe drive."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    case, kind = machine["case"], machine["kernel"]
    disk = os.path.join(OUT, name + "-disk.img")
    nvme = ("disk", disk, f"nvme,serial={NVME_SERIAL},drive=disk,addr=0x11")
    texts, problems = [], []

    def boot(step, kind, drives, script, options=b"", more_files=None):
        # A boot that fails is recorded and the drive is compared all the same:
        # what changed it is then said beside what did not come.
        try:
            said = full_nvme_boot(machine, name, log, timeout, kind, drives, script, options, more_files=more_files)
        except OSError as error:
            problems.append(f"{step}: {error}")
            said = log_text(log)
        texts.append(f"===== {step} =====\n{said}")

    def image(path):
        with open(path, "rb") as f:
            return f.read()

    def outside(path):
        data = image(path)
        return data[:POOL_FIRST * 512] + data[(POOL_FIRST + POOL_SECTORS) * 512:]

    try:
        if case in FULL_NVME_UNTOUCHED:
            kind, make, serial, lines, (listing, writing) = FULL_NVME_UNTOUCHED[case]
            drives = []
            before = None
            if make:
                before = bytes(make())
                with open(disk, "wb") as f:
                    f.write(before)
                drives = [("disk", disk, f"nvme,serial={serial},drive=disk,addr=0x11")]

            def script(b):
                for line in lines:
                    b.until(re.escape(line))
                shell_said(b, "files: none")
                b.answered("files", listing)
                b.answered("write note hello", writing)
                full_nvme_works(b)

            boot(case, kind, drives, script)
            if before is not None and image(disk) != before:
                problems.append("THE DRIVE CHANGED")
        elif case == "both":
            # The virtio disk is the one used; the NVMe drive is not touched.
            # Under the kernel that can write it, and under `full`.
            virtio = os.path.join(OUT, name + "-virtio.img")

            def script(b):
                b.answered("write note on the virtio disk", "wrote")
                b.answered("show note", "on the virtio disk")
                shell_said(b, "files: on the virtio disk\n")
                full_nvme_works(b)

            for one in (kind, "full"):
                with open(virtio, "wb") as f:
                    f.write(virtio_gpt())
                # `full-nvme-write` formats no disk, the virtio disk neither.
                if one == kind:
                    format_pool(virtio)
                before = bytes(virtio_gpt())
                with open(disk, "wb") as f:
                    f.write(before)
                boot(one, one, [("vd", virtio, "virtio-blk-pci,drive=vd,addr=0x13,disable-legacy=on,iommu_platform=on"),
                                nvme], script)
                problems += host_copy(virtio, "note", b"on the virtio disk\n")
                if image(disk) != before:
                    problems.append(f"THE NVME DRIVE CHANGED under {one}")
                if "nvme: " in texts[-1]:
                    problems.append(f"the NVMe driver ran under {one}")
            os.remove(virtio)
        elif case in ("off", "built-in"):
            # A blank partition of the pool type in the window: not to be touched.
            before = bytes(virtio_gpt())
            with open(disk, "wb") as f:
                f.write(before)

            def script(b):
                b.until(r"root: nvme: off, as the boot options say$")
                shell_said(b, "files: none; nvme=off is set, so no NVMe drive is used")
                b.answered("files", "there is no file system")
                # Never driven: the queue is still the firmware's.
                if nacres_queue(b.monitor):
                    raise OSError("the drive's queue is Nacre's: it was claimed and driven")
                full_nvme_works(b)

            # As a Windows editor may save it; or nothing in the file, which
            # stands in the image's place and takes nothing back.
            boot(case, kind, [nvme], script, b"\xef\xbb\xbfNvMe=Off\n" if case == "off" else b"")
            if image(disk) != before:
                problems.append("THE DRIVE CHANGED")
            problems += [f"saw '{word}'" for word in ("nvme: serial", "root: the disk is the NVMe drive", "root: the NVMe drive is claimed")
                         if word in texts[-1]]
        elif case == "mute":
            # Root's first INFO is turned down, which root takes for no
            # answer, and the file service's is answered: it has only the range
            # to tell it that it may not write, and the driver holds a write
            # that presents the range to it. A file service that presented no
            # range would still be held to the gate's window alone, as
            # blockserve lets a session write without one. A time-out is not
            # tested.
            with open(disk, "wb") as f:
                f.write(virtio_gpt())
            format_pool(disk)
            before = image(disk)
            muted = []

            def script(b):
                b.until(r"driver: INFO-MUTE TEST: the root task's INFO is turned down$")
                b.until(r"root: the driver takes no writes, or did not say: read-only for the rest of the boot$")
                muted.append(image(disk))
                b.until(r"files: opened a pool .* sessions at most.*$")
                shell_said(b, "files: on the NVMe drive, read-only")
                b.answered("write note hello", "takes no writes")
                b.answered("copy VOLUME-0000:SMALL.TXT small", "takes no writes")
                full_nvme_works(b)
                # The pool never took a write, and the driver confirms its drive.
                b.answered("off", "the files are finished", "the drive is flushed and shut down", OFF_SAFE)

            boot(case, kind, [nvme], script)
            # Before the mute, the first instance of the file service was
            # asked to make its opening durable, which is one root of its own
            # (docs/filesystem-format.md 7). After it, nothing.
            if not muted:
                problems.append("the mute was not seen")
            else:
                problems += one_own_root(before, muted[0])
                if image(disk) != muted[0]:
                    problems.append("THE DRIVE CHANGED after the mute")
        elif case == "typo":
            with open(disk, "wb") as f:
                f.write(virtio_gpt())
            format_pool(disk)

            def script(b):
                shell_said(b, "note: NACRE.CFG has words not understood; the NVMe drive is NOT off")
                b.answered("write note hello", "wrote")

            boot(case, kind, [nvme], script, b"nmve=off\n")
        elif case == "serve":
            with open(disk, "wb") as f:
                f.write(virtio_gpt())
            format_pool(disk)
            before = outside(disk)
            web_data = pattern_bytes(1 << 20, 7)
            web = Web({"/one": b"HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n" % len(web_data) + web_data})
            big = copy_files()["BIG.BIN"]
            program = startcheck_elf() if case == "serve" else b""
            try:
                def first(b):
                    b.until(r"files: opened a pool .* sessions at most.*$")
                    shell_said(b, "files: on the NVMe drive; files on it can be written")
                    # What `x86-full-nvme-off` must not see is seen here.
                    b.until(r"root: the NVMe drive is claimed$")
                    if not nacres_queue(b.monitor):
                        raise OSError("the driven drive's queue is not where `off` looks: that check would see nothing")
                    b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                    # The build that writes a PC's drive (docs/design-laptop-write.md, question 2).
                    b.answered("folder trip", "made the folder trip")
                    b.answered("write name moves with it", "wrote 14 bytes to name")
                    b.answered("rename name trip/other", "renamed name")
                    b.answered("copy VOLUME-0000:SMALL.TXT small", f"copied {len(COPY_SMALL)} bytes")
                    b.answered("copy VOLUME-0000:BIG.BIN big", f"copied {len(big)} bytes")
                    b.answered(f"fetch http://10.0.2.2:{web.port}/one fetched.bin", f"fetched {len(web_data)} bytes")
                    full_nvme_works(b)
                    if case == "serve":
                        programs_from_files(b, len(program))

                boot("write", kind, [nvme], first, more_files={"STARTCHK": program} if case == "serve" else None)

                def second(b):
                    b.until(r"files: opened a pool .* sessions at most.*$")
                    b.answered("files", "keep.bin", "small", "big", "fetched.bin")
                    b.answered("show keep.bin", "keep me")
                    b.answered("show trip/other", "moves with it")
                    b.answered("copy VOLUME-0000:SMALL.TXT after", f"copied {len(COPY_SMALL)} bytes")

                boot("again", kind, [nvme], second)
            finally:
                web.close()
            for file, data in (("keep.bin", b"keep me\n"), ("small", COPY_SMALL), ("big", big),
                               ("fetched.bin", web_data), ("after", COPY_SMALL)):
                problems += host_copy(disk, file, data)
            problems += host_parts(disk) + host_check(disk)
            if outside(disk) != before:
                problems.append("THE DRIVE CHANGED outside the gate")
            # The kernel that cannot write, on the pool that is there now.
            before = image(disk)

            def read(b):
                b.until(re.escape(FULL_NVME_SAYS_READ_ONLY))
                shell_said(b, "files: on the NVMe drive, read-only")
                b.answered("files", "keep.bin", "small", "big")
                b.answered("show keep.bin", "keep me")
                b.answered("write keep.bin changed", "takes no writes")
                b.answered("folder late", "takes no writes")
                b.answered("rename keep.bin late", "takes no writes")
                b.answered("copy VOLUME-0000:SMALL.TXT other", "takes no writes")
                b.answered("copy VOLUME-0000:SMALL.TXT /", "takes no writes")
                b.answered("show keep.bin", "keep me")
                full_nvme_works(b)

            boot("read-only", "full", [nvme], read)
            if image(disk) != before:
                problems.append("THE DRIVE CHANGED under the kernel that cannot write")
            # The kernel that can write, once the Nacre partition is one pool
            # block longer than its window, in both tables: the driver
            # withdraws the gate, the pool is still there to be read, and the
            # shell says what is so, not what the build is.
            with open(disk, "rb") as f:
                longer = bytearray(f.read())
            write_gpt(longer, (
                (ESP_TYPE, bytes([0x22]) * 16, 34, 161, 0, "efi"),
                (NACRE_TYPE, bytes([0x23]) * 16, POOL_FIRST, POOL_FIRST + POOL_SECTORS + 7, 0, "data"),
            ))
            with open(disk, "wb") as f:
                f.write(longer)
            before = image(disk)

            def withdrawn(b):
                b.until(r"nvme: WRITE GATE WITHDRAWN: the Nacre partition is not the window.*$")
                shell_said(b, "files: on the NVMe drive, read-only")
                b.answered("show keep.bin", "keep me")
                b.answered("write keep.bin changed", "takes no writes")
                full_nvme_works(b)
                b.answered("off", "the files are finished", "the drive is flushed and shut down", OFF_SAFE)

            boot("withdrawn", kind, [nvme], withdrawn)
            if image(disk) != before:
                problems.append("THE DRIVE CHANGED with the gate withdrawn")
        else:
            assert case == "kill"
            with open(disk, "wb") as f:
                f.write(virtio_gpt())
            format_pool(disk)
            before = outside(disk)
            wanted = {"keep.bin": b"keep me\n"}

            program = startcheck_elf()

            def script(b):
                b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                # A program that takes all it may of the machine's tables, running
                # while the driver is ended again and again: the driver must still
                # find its domain and threads (docs/design-program-limits.md).
                b.answered("copy VOLUME-0000:STARTCHK check", f"copied {len(program)} bytes")
                start_greedy(b)
                for taken in (r"startcheck: took 0 domains, then OutOfMemory", r"startcheck: took 3 threads, then OutOfMemory",
                              r"startcheck: took 0 DMA spaces, then OutOfMemory"):
                    if not b.lines(taken):
                        raise OSError(f"the greedy program did not say '{taken}'")
                for instance, (file, *_) in enumerate(COPY_DISK_ENDS, 1):
                    started = b.start(f"copy VOLUME-0000:{file} keep.bin")
                    b.until(rf"root: driver restarted \(instance {instance}\)")
                    b.idle()
                    if "copied " in b.output()[started[1]:]:
                        raise OSError(f"the copy of {file} finished")
                    b.answered("show keep.bin", "keep me")
                    b.answered(f"copy VOLUME-0000:SMALL.TXT after-{instance}", f"copied {len(COPY_SMALL)} bytes")
                    wanted[f"after-{instance}"] = COPY_SMALL
                full_nvme_works(b)

            boot(case, kind, [nvme], script, more_files={"STARTCHK": program})
            for file, data in wanted.items():
                problems += host_copy(disk, file, data)
            problems += host_parts(disk) + host_check(disk)
            if outside(disk) != before:
                problems.append("THE DRIVE CHANGED outside the gate")
    except OSError as error:
        problems.append(str(error))
        texts.append(log_text(log))
    text = "\n".join(texts)
    with open(log, "w") as f:
        f.write(text)
    problems += check_full_nvme(text)
    if not problems and os.path.exists(disk):
        os.remove(disk)
    return text, problems


# What `off` ends with, by the disk (`nacre_supervise::off`).
OFF_SAFE = "safe to power off"
OFF_FILES = "files are off until the next start"
# Seconds from `off` to its answer at the most (docs/terminal.md): what root's
# own waits come to.
OFF_WITHIN = 260
# A file on the stick: a disk's driver of the test build that wrote it ends in the shutdown.
OFF_ENDS = b"END.OFF!" + bytes(range(256)) * 256


def full_off_machines():
    return [dict(full_nvme_machine(name, kind, case, note), runner=run_full_off, also=also) for name, kind, case, also, note in (
        ("x86-full-off", "full", "virtio", (),
         "`off` on a virtio disk: typed behind a copy, and after one that Ctrl-C gave up; files are there after a "
         "restart; no disk, and one with no files"),
        ("x86-full-off-nvme", "fullnvme", "nvme", ("full",),
         "`off` on an NVMe drive, which says that it was told; then `full`, which does not tell it; `nvme=off`"),
        ("x86-full-off-kill", "fullcrash", "kill", ("fullnvmecrash",),
         "the disk's driver ends as `off` is typed, as the files finish before the shutdown and in it; root has no answer to give"),
        ("x86-full-off-flush", "full", "flush", ("fullcrash", "fullnvme"),
         "a flush in an `off` that is slow, fails or does not end, on virtio and NVMe, and the file service ended "
         "under one: never said to be safe; Ctrl-C, then `off` again"),
    )]


def run_full_off(machine, name, log, timeout):
    """`off` in the shell of `full`."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    case, kind = machine["case"], machine["kernel"]
    disk, trace = os.path.join(OUT, name + "-disk.img"), os.path.join(OUT, name + ".trace")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    nvme = ("disk", disk, f"nvme,serial={NVME_SERIAL},drive=disk,addr=0x11")
    texts, problems, small = [], [], COPY_SMALL

    def blank(data=None, kind=kind):
        """The disk anew: `data`, or an empty partition for the pool, with a
        pool in it where `kind` is a kernel that formats none."""
        with open(disk, "wb") as f:
            f.write(virtio_gpt() if data is None else data)
        if data is None and kind.startswith("fullnvme"):
            format_pool(disk)

    def boot(step, script, drives, kind=kind, **more):
        try:
            said = full_nvme_boot(machine, name, log, timeout, kind, drives, script, **more)
        except OSError as error:
            problems.append(f"{step}: {error}")
            said = log_text(log)
        texts.append(f"===== {step} =====\n{said}")
        return said

    def told():
        """How often QEMU's drive saw a shutdown asked for (`CC.SHN` set)."""
        with open(trace) as f:
            return sum("shutdown_set" in line for line in f)

    def shut_down(b):
        """Whether the drive says that its shutdown is complete (`CSTS.SHST`, bits 3:2, is 10b)."""
        return nvme_register(b.monitor, 0x1c) >> 2 & 3 == 2

    def is_off(b, *lines):
        """After an `off` that ended: files are refused, the rest works, and
        another `off` says the same."""
        b.answered("files", OFF_FILES)
        b.answered("show keep.bin", OFF_FILES)
        b.answered("write late.txt too late", OFF_FILES)
        b.answered("remove keep.bin", OFF_FILES)
        b.answered("folder late", OFF_FILES)
        b.answered("rename keep.bin late.txt", OFF_FILES)
        b.answered("copy VOLUME-0000:SMALL.TXT late.txt", OFF_FILES)
        b.answered("copy VOLUME-0000:SMALL.TXT /", OFF_FILES)
        b.answered("fetch http://10.0.2.2:9/x late.txt", OFF_FILES)
        shell_said(b, OFF_FILES)
        full_nvme_works(b)
        b.answered("off", OFF_FILES, *lines)
        # Longer than the first restart's wait: nothing was started again.
        time.sleep(3)

    def alone(said, most=0):
        """Nothing of the disk was started after `off` had been answered."""
        after = said.split("root: off: ", 1)[-1]
        started = re.findall(r"^.*(?:root: (?:driver|files) re(?:started|wired)|(?:block|nvme): serving).*$", after, re.MULTILINE)
        if len(started) > most:
            problems.append(f"started again after `off`: {started}")

    flushed = ("the files are finished", "the disk is flushed", OFF_SAFE)
    unsure = ("the disk did NOT confirm that it is ready", "was flushed to the disk by then", "the end was NOT confirmed")
    unfinished = "the file system did NOT confirm that it finished"
    lost = "a change may be LOST: the files or the disk failed or restarted since the start"
    try:
        if case == "virtio":
            blank()
            big = copy_files()["BIG.BIN"]

            def behind(b):
                b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                # Typed while the copy runs: it is finished first.
                b.serial("copy VOLUME-0000:BIG.BIN big\roff\r")
                b.wait(lambda: said_in(OFF_SAFE, b.output()), "the answer to `off`")
                b.idle()
                for line in (f"copied {len(big)} bytes", *flushed):
                    if not said_in(line, b.output()):
                        raise OSError(f"no {line!r}")
                is_off(b, *flushed)

            alone(boot("behind a copy", behind, [virtio]))
            problems += host_copy(disk, "keep.bin", b"keep me\n") + host_copy(disk, "big", big)
            problems += host_parts(disk) + host_check(disk)

            def given_up(b):
                b.answered("files", "keep.bin", "big")
                b.start("copy VOLUME-0000:BIG.BIN keep.bin")
                # A part of it is on the disk, durable. That it is taken away
                # again is not: only the `SYNC` of an `off` that follows at once
                # makes it so (the service would in 5 s).
                b.wait(lambda: any(line.startswith("left on the disk") for line in host_parts(disk)), "a part on the disk")
                b.serial("\x03")
                b.wait(lambda: said_in("interrupted", b.output()), "the end of the copy")
                b.answered("off", *flushed)
                is_off(b, *flushed)

            alone(boot("after a restart, a copy given up", given_up, [virtio], slow=True))
            # The old file, and on the disk nothing of the new one: `off` made
            # its removal durable too.
            problems += host_copy(disk, "keep.bin", b"keep me\n") + host_copy(disk, "big", big)
            problems += host_parts(disk) + host_check(disk)

            def no_flush(b):
                lines = ("the files are finished", "the disk has no flush, and reports no cache", OFF_SAFE)
                b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                b.answered("off", *lines)
                is_off(b, *lines)

            blank()
            ident, path, device = virtio
            boot("a disk with no flush", no_flush, [(ident, path + ",cache=writethrough", device + ",config-wce=off")])
            problems += host_copy(disk, "keep.bin", b"keep me\n") + host_check(disk)

            def none(b):
                b.answered("off", "there are no files to finish", OFF_SAFE)
                b.answered("off", "there are no files to finish", OFF_SAFE)
                b.answered("files", "there is no file system")
                full_nvme_works(b)

            boot("no disk", none, [])

            def refused(b):
                b.answered("files", "there is no file system")
                said = b.answered("off", "there are no files to finish", "the disk did NOT confirm")
                if said_in(OFF_SAFE, said):
                    raise OSError("a disk that confirmed nothing is said to be safe")

            blank(bytes(4 << 20))
            boot("a disk with no table", refused, [virtio])
        elif case == "nvme":
            blank()
            done = ("the files are finished", "the drive is flushed and shut down", OFF_SAFE)

            def script(b):
                b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                b.answered("copy VOLUME-0000:SMALL.TXT small", f"copied {len(small)} bytes")
                before = told()
                if shut_down(b):
                    raise OSError("the drive says it is shut down before `off`")
                b.answered("off", *done)
                if told() != before + 1 or not shut_down(b):
                    raise OSError(f"the drive was told {told() - before} times, and says it is shut down: {shut_down(b)}")
                is_off(b, *done)
                if told() != before + 1:
                    raise OSError("the drive was told again")

            alone(boot("write", script, [nvme], trace=trace))
            for file, data in (("keep.bin", b"keep me\n"), ("small", small)):
                problems += host_copy(disk, file, data)
            problems += host_parts(disk) + host_check(disk)

            def again(b):
                b.answered("show keep.bin", "keep me")
                b.answered("remove small", "removed")
                b.answered("off", *done)

            boot("again", again, [nvme])
            problems += host_check(disk)
            with open(disk, "rb") as f:
                image = f.read()

            def reads(b):
                b.answered("show keep.bin", "keep me")
                before = told()
                b.answered("off", "the files are finished", "nothing was written to the drive; it is not told", OFF_SAFE)
                b.answered("files", OFF_FILES)
                if told() != before:
                    raise OSError(f"the kernel that cannot write told the drive")

            alone(boot("read-only", reads, [nvme], kind="full", trace=trace))

            def unused(b):
                before = told()
                b.answered("off", "there are no files to finish", OFF_SAFE)
                if told() != before:
                    raise OSError(f"a drive that is not used was told")

            boot("nvme=off", unused, [nvme], options=b"nvme=off\n", trace=trace)
            with open(disk, "rb") as f:
                if f.read() != image:
                    problems.append("THE DRIVE CHANGED where it was not to be written")
            def refused(b):
                shell_said(b, "files: none")
                b.answered("files", "there is no file system")
                b.answered("off", "there are no files to finish", OFF_SAFE)
                b.until(r"nvme: shut down: flushed, and the drive reports shutdown complete.*$")

            # A drive whose partition is no pool: not blank, and blank, which
            # this kernel does not format.
            for step, data in (("files refused", FULL_NVME_UNTOUCHED["nonzero"][1]()), ("no pool", virtio_gpt())):
                blank(data)
                boot(step, refused, [nvme])
                with open(disk, "rb") as f:
                    if f.read() != data:
                        problems.append(f"{step}: THE DRIVE CHANGED")
        elif case == "flush":
            no_files = (unfinished, "the disk is flushed", "the end was NOT confirmed")
            no_disk = ("the files are finished", "the disk did NOT confirm that it is ready", "the end was NOT confirmed")
            nvme_done = ("the files are finished", "the drive is flushed and shut down", OFF_SAFE)
            # (step, kernel, NVMe, whether the checkpoint that takes away an
            # interrupted copy is what meets the flush and not the shutdown,
            # how long it takes, its error, what `off` says, more to check)
            for step, kind_, on_nvme, behind_copy, seconds, error, lines, more in (
                    ("slow, Ctrl-C", "full", False, False, 8, 0, flushed, "interrupt"),
                    # Longer than one of root's questions waits (5 s), so that it asks again,
                    # also where the guest's clock is slow; and less than the driver waits (30 s).
                    ("a checkpoint fails late", "full", False, True, 20, 5, (lost, *unsure), ""),
                    # Nobody waits for it: `off` is typed when it is over.
                    ("a checkpoint had failed", "full", False, True, 0, 5, (lost, *unsure), "after"),
                    ("NVMe, a checkpoint had failed", "fullnvme", True, True, 0, 5, (lost, *unsure), "after"),
                    ("a shutdown fails", "full", False, False, 0, 5, no_disk, ""),
                    # Longer than the driver waits. QEMU's reset waits for it.
                    ("a shutdown does not end", "full", False, False, 40, 0, no_disk, ""),
                    ("files ends under its checkpoint", "fullcrash", False, True, 20, 0, no_files, "service"),
                    ("the driver ends under a checkpoint", "fullcrash", False, True, 20, 0, (unfinished, *unsure), "sync"),
                    ("NVMe, slow", "fullnvme", True, False, 8, 0, nvme_done, ""),
                    ("NVMe, a shutdown fails", "fullnvme", True, False, 0, 5, no_disk, ""),
                    ("NVMe, a shutdown does not end", "fullnvme", True, False, 40, 0, no_disk, "")):
                blank(kind=kind_)
                with tempfile.TemporaryDirectory() as sockets:
                    slow = SlowDisk(disk, os.path.join(sockets, "disk"))
                    slow.seconds, slow.error = seconds, error

                    def script(b):
                        b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                        # Its checkpoint is done with: what follows is `off`'s.
                        time.sleep(3)
                        if behind_copy:
                            b.start("copy VOLUME-0000:BIG.BIN keep.bin")
                            # There is a durable part to take away, so that the pool has something to write.
                            b.wait(lambda: any(line.startswith("left on the disk") for line in host_parts(disk)),
                                   "a part on the disk")
                            slow.armed.set()
                            b.serial("\x03")
                            b.wait(lambda: said_in("interrupted", b.output()), "the end of the copy")
                        else:
                            slow.armed.set()
                        if more == "after":
                            b.wait(slow.held.is_set, "the flush that fails")
                            time.sleep(3)
                        began, mark = time.monotonic(), len(b.output())
                        b.serial("off\r")
                        if more == "interrupt":
                            b.wait(lambda: said_in("finishing the files", b.output()[mark:]), "the start of `off`")
                            time.sleep(2)
                            b.serial("\x03")
                            b.wait(lambda: said_in("still finishing, NOT safe to power off yet", b.output()[mark:]),
                                   "the end of the wait")
                            if slow.held.is_set():
                                raise OSError("the flush had ended before Ctrl-C")
                            b.serial("off\r")
                        b.wait(lambda: said_in(lines[-1], b.output()[mark:].replace("NOT " + OFF_SAFE, "")), "the answer to `off`")
                        took = time.monotonic() - began
                        print(f"{name}: {step}: `off` answered after {took:.0f} s", flush=True)
                        if took > OFF_WITHIN:
                            raise OSError(f"`off` took {took:.0f} s")
                        if not slow.held.is_set():
                            raise OSError("no flush was held")
                        is_off(b, *lines)
                        if more in ("service", "sync"):
                            what = "file service" if more == "service" else "storage driver"
                            b.until(rf"root: ended the {what} in an off, as the test asks$")
                        if lines[-1] != OFF_SAFE and said_in(OFF_SAFE, b.output().replace("NOT " + OFF_SAFE, "")):
                            raise OSError("an end that was not confirmed is said to be safe")

                    ident, _, device = nvme if on_nvme else virtio
                    drive = (ident, f"nbd+unix:///?socket={sockets}/disk", device)
                    try:
                        alone(boot(step, script, [drive], kind=kind_, slow=behind_copy,
                                   options=f"off-ends={more}\n".encode() if more in ("service", "sync") else b""))
                    finally:
                        slow.close()
                problems += [f"{step}: {p}" for p in
                             host_copy(disk, "keep.bin", b"keep me\n") + host_check(disk)]
                # That the part was taken away is the change that may be lost.
                if lines[0] == "the files are finished":
                    problems += [f"{step}: {p}" for p in host_parts(disk)]
        else:
            assert case == "kill"
            ended = r"root: ended the storage driver in an off, as the test asks$"
            for fault, kind_, drive, lines, restarts in (
                    ("restart", "fullcrash", virtio, (lost, *unsure), 1),
                    ("files", "fullcrash", virtio, (unfinished, *unsure), 0),
                    ("shutdown", "fullcrash", virtio, ("the files are finished", *unsure), 0),
                    ("shutdown", "fullnvmecrash", nvme, ("the files are finished", *unsure), 0),
                    # The driver ends itself with the call in hand.
                    ("in the shutdown", "fullcrash", virtio, ("the files are finished", *unsure), 0),
                    ("in the shutdown", "fullnvmecrash", nvme, ("the files are finished", *unsure), 0)):
                blank(kind=kind_)
                itself = fault == "in the shutdown"

                def script(b):
                    b.answered("write keep.bin keep me", "wrote 8 bytes to keep.bin")
                    if itself:
                        b.answered("copy VOLUME-0000:END.OFF end", f"copied {len(OFF_ENDS)} bytes")
                    said = b.answered("off", *lines)
                    b.until(r"(?:block|nvme): ending in the shutdown, as the test asks$" if itself else ended)
                    if OFF_SAFE not in lines and said_in(OFF_SAFE, said):
                        raise OSError("an end that was not confirmed is said to be safe")
                    is_off(b, *lines)

                said = boot(f"{fault}, {kind_}", script, [drive], kind=kind_, more_files={"END.OFF": OFF_ENDS},
                            options=b"" if itself else f"off-ends={fault}\n".encode())
                alone(said)
                if (count := len(re.findall(r"root: driver restarted", said))) != restarts:
                    problems.append(f"{fault}: the driver was started again {count} times, wanted {restarts}")
                problems += host_copy(disk, "keep.bin", b"keep me\n") + host_parts(disk) + host_check(disk)

            def unanswered(b):
                for _ in range(2):
                    said = b.answered("off", "nobody can say whether it is safe to power off")
                    if re.search(rf"^{OFF_SAFE}", said, re.MULTILINE):
                        raise OSError("an `off` with no answer is said to be safe")
                b.answered("files", OFF_FILES)

            blank()
            boot("no answer", unanswered, [virtio], kind="fullcrash", options=b"off-ends=answer\n")
    except OSError as error:
        problems.append(str(error))
        texts.append(log_text(log))
    text = "\n".join(texts)
    with open(log, "w") as f:
        f.write(text)
    problems += check_full_nvme(text)
    if not problems:
        for path in (disk, trace):
            with contextlib.suppress(FileNotFoundError):
                os.remove(path)
    return text, problems


# docs/design-laptop-write.md stage 3: `full-nvme-write` on a drive laid out as
# the laptop's is, at its real size, a sparse file. The names, identifiers and
# serial are made up. The pool is one that build be7c76c would have made, the
# build whose test sticks wrote to the laptop's partition first.
OLD_POOL_COMMIT = "be7c76ccfb7f63ffd5be04b1d5cb4bf2fc6dfae9"
OLD_POOL_DIR = os.path.join(ROOT, "target", "old-pool")
# What is written outside the Nacre partition before the first boot (first
# block, blocks): the ends of every partition, the reserved one whole, places
# across C:, and what lies before the first and after the last. Not all of the
# drive's 930 GiB: the rest are holes, which read as zeros.
LAPTOP_PATTERN = (
    (34, 2048 - 34), (2048 + 128, 16384), (534528 - 16384, 16384), (534528, 32768), (567296, 16384),
    *((567296 + i * 200_000_000, 128) for i in range(1, 10)), (LAPTOP_WRITE_WINDOW[0] - 16384, 16384),
    (1997682688, 16384), (2000408576 - 16384, 16384), (2000408576, LAPTOP_SECTORS - 33 - 2000408576),
)


def pattern_blocks(first, count):
    """Blocks that each say which block they are, so that one written elsewhere shows too."""
    return b"".join((b"outside Nacre %012x\n" % lba * 19)[:512] for lba in range(first, first + count))


def laptop_disk(path, recovery=2000408576 - 1997682688):
    """The drive, with no pool yet. `recovery`: the blocks of its recovery partition."""
    nacre = LAPTOP_WRITE_WINDOW[0]
    parts = (
        (ESP_TYPE, 2048, 534527, "EFI system partition", 1 << 63),
        (uuid.UUID("e3c9e316-0b5c-4db8-817d-f92df00215ae"), 534528, 567295, "Microsoft reserved", 1 << 63),
        (BASIC_DATA_TYPE, 567296, nacre - 1, "Basic data", 0),
        (NACRE_TYPE, nacre, nacre + LAPTOP_WRITE_WINDOW[1] - 1, "nacre", 0),
        (uuid.UUID("de94bba4-06d1-4d40-a16a-bfd50179d6ac"), 1997682688, 1997682688 + recovery - 1, "Windows RE",
         1 << 63 | 1),
    )
    with open(path, "wb") as f:
        f.truncate(LAPTOP_SECTORS * 512)
        for first, count in LAPTOP_PATTERN:
            f.seek(first * 512)
            f.write(pattern_blocks(first, count))
        for at, data in gpt_blocks(LAPTOP_SECTORS, [(kind, bytes([0x40 + i]) * 16, a, b, attributes, name)
                                                    for i, (kind, a, b, name, attributes) in enumerate(parts)]):
            f.seek(at)
            f.write(data)
        f.seek(2048 * 512)
        f.write(fat_esp(b"windows-boot"))


def data_extents(path, first, end):
    """The parts of the blocks `first..end` of a sparse file that may not be zeros, as byte ranges."""
    fd = os.open(path, os.O_RDONLY)
    try:
        at = first * 512
        while at < end * 512:
            try:
                start = os.lseek(fd, at, os.SEEK_DATA)
            except OSError as error:
                # Only this says that no data follows: anything else would be taken for zeros.
                if error.errno != errno.ENXIO:
                    raise
                break
            stop = os.lseek(fd, start, os.SEEK_HOLE)
            start -= start % 512
            if start >= end * 512:
                break
            yield start, min(stop, end * 512)
            at = stop
    finally:
        os.close(fd)


def nonzero_blocks(path, ranges):
    """Every block of `ranges` (first, end) that is not zeros, by number."""
    found = {}
    with open(path, "rb") as f:
        for first, end in ranges:
            for start, stop in data_extents(path, first, end):
                for piece in range(start, stop, 1 << 20):
                    f.seek(piece)
                    chunk = f.read(min(1 << 20, stop - piece))
                    for i in range(0, len(chunk), 512):
                        block = chunk[i:i + 512]
                        if block.count(0) != len(block):
                            found[(piece + i) // 512] = block
    return found


def laptop_outside(disk):
    """Every block of the drive outside the Nacre partition, tables included
    (the ones that are not here are zeros)."""
    if os.path.getsize(disk) != LAPTOP_SECTORS * 512:
        raise OSError(f"the drive is {os.path.getsize(disk)} bytes, not the laptop's")
    first, count = LAPTOP_WRITE_WINDOW
    return nonzero_blocks(disk, ((0, first), (first + count, LAPTOP_SECTORS)))


def changed_blocks(before, after):
    return sorted(lba for lba in before.keys() | after.keys() if before.get(lba) != after.get(lba))


OLD_POOL_LOCK = threading.Lock()


@functools.cache
def old_pool_maker():
    """`scripts/old-pool/main.rs` built against build be7c76c's `fs/`. Called
    under `OLD_POOL_LOCK`: machines run at once, and they share the build."""
    built = os.path.join(OLD_POOL_DIR, "fs", "target", "release", "old-pool")
    shutil.rmtree(os.path.join(OLD_POOL_DIR, "fs", "src"), ignore_errors=True)
    os.makedirs(OLD_POOL_DIR, exist_ok=True)
    have = subprocess.run(["git", "cat-file", "-e", OLD_POOL_COMMIT + "^{commit}"], cwd=ROOT, capture_output=True)
    if have.returncode != 0:  # a shallow checkout
        subprocess.run(["git", "fetch", "-q", "--depth=1", "origin", OLD_POOL_COMMIT], cwd=ROOT, check=True)
    archive = subprocess.run(["git", "archive", OLD_POOL_COMMIT, "fs"], cwd=ROOT, check=True, capture_output=True)
    subprocess.run(["tar", "-x", "-C", OLD_POOL_DIR], input=archive.stdout, check=True)
    manifest = os.path.join(OLD_POOL_DIR, "fs", "Cargo.toml")
    with open(manifest) as f:
        text = f.read()
    # Alone: no tests' dependencies to fetch, and not a part of this tree's workspace.
    text = text[:text.index("[dev-dependencies]")] + text[text.index("[lints.rust]"):]
    with open(manifest, "w") as f:
        f.write(text + '\n[[bin]]\nname = "old-pool"\npath = "src/bin/old-pool.rs"\n'
                'required-features = ["std"]\n\n[workspace]\n')
    shutil.copy(os.path.join(ROOT, "scripts", "old-pool", "main.rs"),
                os.path.join(OLD_POOL_DIR, "fs", "src", "bin", "old-pool.rs"))
    environment = {k: v for k, v in os.environ.items() if k != "CARGO_TARGET_DIR"}
    subprocess.run(["cargo", "build", "--release", "--quiet", "--bin", "old-pool"],
                   cwd=os.path.join(OLD_POOL_DIR, "fs"), env=environment, check=True)
    return built


def make_old_pool(disk, files):
    """The pool, with `files` in it, in the Nacre partition of `disk`."""
    with OLD_POOL_LOCK:
        maker = old_pool_maker()
    image = disk + ".pool"
    with tempfile.TemporaryDirectory() as held:
        arguments = []
        for i, (path, data) in enumerate(files.items()):
            source = os.path.join(held, str(i))
            with open(source, "wb") as f:
                f.write(data)
            arguments.append(f"{path}={source}")
        subprocess.run([maker, image, str(LAPTOP_WRITE_WINDOW[1] // 8), *arguments], check=True)
    with open(image, "rb") as source, open(disk, "r+b") as to:
        for start, stop in data_extents(image, 0, LAPTOP_WRITE_WINDOW[1]):
            source.seek(start)
            to.seek(LAPTOP_WRITE_WINDOW[0] * 512 + start)
            to.write(source.read(stop - start))
    os.remove(image)


def laptop_pool(disk):
    """The files of the pool on `disk` as `nacre-fs` reads them on the host,
    by path, and what is wrong with the pool."""
    image, problems, files = disk + ".pool", [], {}
    first, count = LAPTOP_WRITE_WINDOW
    with open(disk, "rb") as source, open(image, "wb") as to:
        to.truncate(count * 512)
        for start, stop in data_extents(disk, first, first + count):
            source.seek(start)
            to.seek(start - first * 512)
            to.write(source.read(stop - start))
    checked = subprocess.run([NACRE_FS, "check", image], capture_output=True, text=True)
    if checked.returncode != 0:
        problems.append("nacre-fs check: " + (checked.stdout + checked.stderr).strip().replace("\n", "; "))
    with tempfile.TemporaryDirectory() as held:
        out = os.path.join(held, "tree")
        exported = subprocess.run([NACRE_FS, "export", image, out], capture_output=True, text=True)
        if exported.returncode != 0:
            problems.append(f"nacre-fs export: {exported.stderr.strip()}")
        for folder, _, names in os.walk(out):
            for name in names:
                with open(os.path.join(folder, name), "rb") as f:
                    files[os.path.relpath(os.path.join(folder, name), out)] = f.read()
    os.remove(image)
    return files, problems


def pool_differs(found, wanted):
    return [f"{path}: " + ("not there" if path not in found else "should not be there" if path not in wanted
                           else f"{len(found[path])} bytes that are not the {len(wanted[path])} wanted")
            for path in sorted(found.keys() | wanted.keys()) if found.get(path) != wanted.get(path)]


# The second evidence, which does not depend on what a block holds: every
# command the emulated drive took, from QEMU's trace.
NVME_TRACE_EVENTS = ("pci_nvme_admin_cmd", "pci_nvme_io_cmd", "pci_nvme_write", "pci_nvme_dsm_deallocate",
                     "pci_nvme_mmio_shutdown_set", "pci_nvme_mmio_shutdown_cleared")
# The only commands that may come: what Nacre's driver sends (nvme/src/cmd.rs)
# and what firmware does to find a drive and make and delete its queues. Format
# NVM, Sanitize, the namespace and firmware commands are none of these, and
# neither are Write Zeroes, Dataset Management (discard), Write Uncorrectable
# and Copy.
NVME_ADMIN_ALLOWED = {0x00, 0x01, 0x02, 0x04, 0x05, 0x06, 0x09, 0x0A}
NVME_IO_ALLOWED = {0x00: "flush", 0x01: "write", 0x02: "read"}


def nvme_trace(text, window, killed=False):
    """What is wrong with the commands of a trace, for a drive on which only the
    blocks of `window` (first, count) may be written, and how many came. Nothing
    is written after the drive is told of a shutdown. `killed`: the machine was
    stopped in the middle of a command, so that the last write may be without
    the line that says its blocks."""
    first, count = window
    problems, seen = [], {"admin": 0, "read": 0, "write": 0, "flush": 0, "shutdown": 0}
    unranged = False
    # A last line that the kill cut off is not one.
    for line in text[:text.rfind("\n") + 1].splitlines():
        if "pci_nvme_" not in line:
            continue
        if "pci_nvme_mmio_shutdown_" in line:
            seen["shutdown"] += "shutdown_set" in line
        elif found := re.search(r"pci_nvme_(admin|io)_cmd .*\bopc 0x([0-9a-f]+) opname '([^']*)'$", line):
            queue, opcode, what = found.group(1), int(found.group(2), 16), found.group(3)
            if unranged:
                problems.append("a write came without its blocks in the trace")
            unranged = queue == "io" and opcode == 0x01
            # The window is of the one namespace.
            if queue == "io" and not re.search(r"\bnsid (?:0x)?1 ", line):
                problems.append(f"an I/O command for another namespace: {line!r}")
            if queue == "admin":
                seen["admin"] += 1
                if opcode not in NVME_ADMIN_ALLOWED:
                    problems.append(f"the drive was sent the admin command {opcode:#04x}, {what}")
            elif opcode in NVME_IO_ALLOWED:
                seen[NVME_IO_ALLOWED[opcode]] += 1
                if opcode == 0x01 and seen["shutdown"]:
                    problems.append("a write came after the drive was told of a shutdown")
            else:
                problems.append(f"the drive was sent the I/O command {opcode:#04x}, {what}")
        elif found := re.search(r"pci_nvme_write cid \d+ opname '([^']*)' nsid 1 nlb (\d+) count (\d+) "
                                r"lba 0x([0-9a-f]+)$", line):
            what, blocks, size, lba = found.group(1), int(found.group(2)), int(found.group(3)), int(found.group(4), 16)
            unranged = False
            if what != "NVME_NVM_CMD_WRITE" or size != blocks * 512:
                problems.append(f"the drive was sent {what} of {blocks} blocks, {size} bytes, at {lba}")
            if not first <= lba <= lba + blocks <= first + count:
                problems.append(f"{what} OUTSIDE THE NACRE PARTITION: {blocks} blocks at {lba}")
        elif found := re.search(r"pci_nvme_dsm_deallocate slba (\d+) nlb (\d+)$", line):
            lba, blocks = int(found.group(1)), int(found.group(2))
            where = "inside" if first <= lba <= lba + blocks <= first + count else "OUTSIDE"
            problems.append(f"blocks were discarded {where} the Nacre partition: {blocks} at {lba}")
        else:
            problems.append(f"a line of the trace is not understood: {line!r}")
    if unranged and not killed:
        problems.append("a write came without its blocks in the trace")
    return problems, seen


def nvme_ended_by_off(text):
    """What is wrong with how a session that ended with `off` left the drive:
    told of a shutdown once, with a flush after the last write and before it."""
    events = []
    for line in text[:text.rfind("\n") + 1].splitlines():
        if "pci_nvme_mmio_shutdown_set" in line:
            events.append("shutdown")
        elif found := re.search(r"pci_nvme_io_cmd .*\bopc 0x([01]) ", line):
            events.append(("flush", "write")[int(found.group(1))])
    if (told := events.count("shutdown")) != 1:
        return [f"the drive was told of a shutdown {told} times"]
    before = events[:events.index("shutdown")]
    if not before or before[-1] != "flush":
        return [f"no flush between the last write and the shutdown: {before[-4:]}"]
    return []


def nvme_trace_self_test():
    """The check of the NVMe trace on made-up lines: no build of the driver
    sends what most of them say."""
    window = (1000, 100)

    def io(opcode, name):
        return f"pci_nvme_io_cmd cid 1 nsid 0x1 sqid 1 opc {opcode:#x} opname '{name}'\n"

    def admin(opcode, name):
        return f"pci_nvme_admin_cmd cid 1 sqid 0 opc {opcode:#x} opname '{name}'\n"

    def write(lba, blocks, name="NVME_NVM_CMD_WRITE", size=None, nsid=1):
        size = blocks * 512 if size is None else size
        return f"pci_nvme_write cid 1 opname '{name}' nsid {nsid} nlb {blocks} count {size} lba {lba:#x}\n"

    good = (admin(6, "Identify") + io(2, "Read") + io(1, "Write") + write(1000, 8) + io(1, "Write") + write(1092, 8)
            + io(0, "Flush"))
    assert nvme_trace(good, window) == ([], {"admin": 1, "read": 1, "write": 2, "flush": 1, "shutdown": 0})
    told = "pci_nvme_mmio_shutdown_set shutdown bit set\n"
    assert not nvme_trace(good + told, window)[0] and not nvme_ended_by_off(good + told)
    assert any("after the drive was told" in one
               for one in nvme_trace(good + told + io(1, "Write") + write(1000, 8), window)[0])
    assert nvme_ended_by_off(good) and nvme_ended_by_off(good + told + told)
    assert nvme_ended_by_off(good + io(1, "Write") + write(1000, 8) + told)
    for bad, said in (
        # Zeros, written outside: what a comparison of contents does not see.
        (io(8, "Write Zeroes") + write(5000, 8, "NVME_NVM_CMD_WRITE_ZEROES", 0), "WRITE_ZEROES OUTSIDE"),
        (io(1, "Write") + write(999, 1), "CMD_WRITE OUTSIDE"),
        (io(1, "Write") + write(1096, 8), "CMD_WRITE OUTSIDE"),
        (io(8, "Write Zeroes") + write(1000, 8, "NVME_NVM_CMD_WRITE_ZEROES", 0), "I/O command 0x08"),
        (io(9, "Dataset Management") + "pci_nvme_dsm_deallocate slba 5000 nlb 8\n", "discarded OUTSIDE"),
        (io(9, "Dataset Management") + "pci_nvme_dsm_deallocate slba 1000 nlb 8\n", "discarded inside"),
        (io(4, "Write Uncorrectable"), "I/O command 0x04"),
        (admin(0x80, "Format NVM"), "admin command 0x80"),
        (admin(0x84, "Sanitize"), "admin command 0x84"),
        (io(1, "Write") + io(0, "Flush"), "without its blocks"),
        ("pci_nvme_write something else\n", "not understood"),
        (io(1, "Write"), "without its blocks"),
        (io(1, "Write") + write(1000, 8, nsid=2), "not understood"),
        (io(2, "Read").replace("nsid 0x1", "nsid 0x2"), "another namespace"),
        (io(2, "Read").rstrip() + " and more\n", "not understood"),
    ):
        problems = nvme_trace(good + bad, window)[0]
        assert any(said in one for one in problems), (bad, problems)
    assert not nvme_trace(good + io(1, "Write"), window, killed=True)[0]
    assert new_extents([(0, 10), (20, 30)], [(0, 10), (12, 14), (18, 32)]) == [(12, 14), (18, 20), (30, 32)]


def outside_extents(disk):
    """Where outside the Nacre partition the sparse file holds anything, zeros
    that were written among it."""
    first, count = LAPTOP_WRITE_WINDOW
    return [extent for a, b in ((0, first), (first + count, LAPTOP_SECTORS)) for extent in data_extents(disk, a, b)]


def new_extents(before, after):
    """What of the byte ranges `after` is in none of `before` (both in order)."""
    new = []
    for start, stop in after:
        at = start
        for a, b in before:
            if b <= at or a >= stop:
                continue
            if a > at:
                new.append((at, a))
            at = b
        if at < stop:
            new.append((at, stop))
    return new


def drive_writes(monitor):
    """Writes and flushes the NVMe drive has completed. QEMU has printed them
    on the drive's own line, or as a table under it."""
    said = monitor.command("info blockstats").replace("\r", "")
    section = re.search(r"(?m)^disk\b.*(?:\n(?![^ \n]+(?: \(#\w+\))?:(?: |$)).*|\n(?:Read|Write|Flush):.*)*", said)
    text = section.group(0) if section else ""
    found = (re.search(r"\bwr_operations=(\d+)", text), re.search(r"\bflush_operations=(\d+)", text))
    if not all(found):
        found = (re.search(r"(?m)^Write:\s+\d+\s+(\d+)", text), re.search(r"(?m)^Flush:\s+(\d+)", text))
    if not all(found):
        raise OSError(f"the monitor shows no writes of the drive `disk`: {said[:600]!r}")
    return sum(int(one.group(1)) for one in found)


# The files of the pool that build made, and how many moments each cut is tried at.
MOMENTS = 6
LAPTOP_OLD_FILES = {
    "old.txt": b"written before this build\n",
    "keep/notes.txt": b"in a folder, from before\n",
    "big.bin": bytes(random.Random(11).randbytes(3 << 20)),
    **{f"{kind}{i}": b"the old file %s%d\n" % (kind.encode(), i) for kind in ("w", "c", "gone") for i in range(MOMENTS)},
}


def run_laptop_write(machine, name, log, timeout):
    """One case of stage 3. After every boot, every block outside the Nacre
    partition is compared with what it was before the first."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    case, kind = machine["case"].removeprefix("laptop-"), machine["kernel"]
    disk = os.path.join(OUT, name + "-disk.img")
    texts, problems, notes = [], [], []
    laptop_disk(disk)
    wanted = dict(LAPTOP_OLD_FILES)
    make_old_pool(disk, wanted)
    before, extents = laptop_outside(disk), outside_extents(disk)
    trace = os.path.join(OUT, name + "-trace.txt")
    traced = {"admin": 0, "read": 0, "write": 0, "flush": 0, "shutdown": 0}
    last_boot = {}

    def compare(step):
        changed = changed_blocks(before, laptop_outside(disk))
        if changed:
            raise OSError(f"{step}: THE DRIVE CHANGED OUTSIDE THE NACRE PARTITION: {len(changed)} blocks, "
                          f"from {changed[:8]}")
        if new := new_extents(extents, outside_extents(disk)):
            raise OSError(f"{step}: THE DRIVE WAS WRITTEN OUTSIDE THE NACRE PARTITION, blocks (first, end): "
                          f"{[(a // 512, b // 512) for a, b in new[:8]]}")

    def boot(step, script, throttle="", off=False, killed=False, sticks=None, note=None):
        """With `off`, the script ends with it, and the trace must show it.
        `killed`: the script stops the machine in the middle of a command.
        `sticks` as `full_nvme_boot`'s, with `note` as the file NOTE.TXT."""
        completed = []

        def started(b):
            b.until(r"files: opened a pool .* sessions at most.*$")
            b.until(r"nvme: partition table: both GPTs agree, and the one Nacre partition is the window$")
            shell_said(b, "files: on the NVMe drive; files on it can be written")
            script(b)
            if off:
                completed.append(drive_writes(b.monitor))

        nvme = ("disk", disk, f"nvme,serial={NVME_SERIAL},drive=disk,addr=0x11", throttle)
        if os.path.exists(trace):
            os.remove(trace)
        try:
            said = full_nvme_boot(machine, name, log, timeout, kind, [nvme], started, commands=trace, sticks=sticks,
                                  more_files={"NOTE.TXT": note} if note else None)
        except OSError as error:
            problems.append(f"{step}: {error}")
            said = log_text(log)
        texts.append(f"===== {step} =====\n{said}")
        # Whatever became of the boot.
        last_boot["trace"] = log_text(trace) if os.path.exists(trace) else ""
        wrong, seen = nvme_trace(last_boot["trace"], LAPTOP_WRITE_WINDOW, killed)
        problems.extend(f"{step}: {one}" for one in wrong[:8])
        # Every boot reads the pool: a trace with nothing in it shows nothing.
        if not (seen["admin"] and seen["read"]):
            problems.append(f"{step}: QEMU's trace holds no commands: {seen}")
        if off:
            problems.extend(f"{step}: {one}" for one in nvme_ended_by_off(last_boot["trace"]))
            # Nothing reached the drive's file that the trace does not have.
            if completed and seen["write"] + seen["flush"] < completed[0]:
                problems.append(f"{step}: the drive completed {completed[0]} writes and flushes, the trace has {seen}")
        for command, times in seen.items():
            traced[command] += times
        last_boot["seen"] = seen
        compare(step)

    def read_back(step):
        found, wrong = laptop_pool(disk)
        problems.extend(f"{step}: {one}" for one in wrong)
        return found

    def ended(b):
        said = b.answered("off", "the files are finished", "the drive is flushed and shut down", OFF_SAFE)
        if "NOT " in said or "LOST" in said:
            raise OSError(f"`off` did not confirm: {said[-600:]!r}")
        # `CSTS.SHST`, bits 3:2, is 10b: the drive is done with it.
        if nvme_register(b.monitor, 0x1c) >> 2 & 3 != 2:
            raise OSError("the drive does not say that its shutdown is complete")
        b.answered("files", OFF_FILES)

    try:
        # What the comparison is made with must hold the pattern, or it shows nothing.
        for first, count in LAPTOP_PATTERN:
            data = pattern_blocks(first, count)
            if any(before.get(first + i) != data[i * 512:(i + 1) * 512] for i in range(count)):
                raise OSError(f"the drive as made does not hold the pattern at blocks {first} to {first + count - 1}")
        compare("made")
        problems += pool_differs(read_back("made"), wanted)
        if case.startswith("boot-"):
            sticks, data = case.removeprefix("boot-"), b"a note from the stick\n"

            def copy_note(b):
                listed = b.answered("files VOLUME-0000:", "NOTE.TXT")
                # The stick the computer was started from, or the other one.
                if ("EFI/" in listed) != (sticks == "copied"):
                    raise OSError(f"`stick` lists another stick than the one meant: {listed[-600:]!r}")
                b.answered("copy VOLUME-0000:NOTE.TXT note.txt", f"copied {len(data)} bytes")
                b.answered("show note.txt", "a note from the stick")
                ended(b)

            boot("copy and off", copy_note, off=True, sticks=sticks, note=data)
            wanted["note.txt"] = data
            problems += pool_differs(read_back("copy and off"), wanted)
        elif case == "use":
            big = copy_files()["BIG.BIN"]

            def first(b):
                b.answered("files", "old.txt", "keep", "big.bin")
                b.answered("show old.txt", "written before this build")
                b.answered("show keep/notes.txt", "in a folder, from before")
                b.answered("write note hello", "wrote 6 bytes to note")
                b.answered("write old.txt changed", "wrote 8 bytes to old.txt")
                b.answered("copy VOLUME-0000:SMALL.TXT keep/small", f"copied {len(COPY_SMALL)} bytes")
                b.answered("copy VOLUME-0000:BIG.BIN big.bin", f"copied {len(big)} bytes")
                b.ended(b.start("remove gone0"))
                b.answered("show gone0", "no such file or folder")
                ended(b)

            boot("write", first, off=True)
            # The check of the trace on what this boot's QEMU said, with the
            # window moved past the partition: every write is then outside.
            moved = (sum(LAPTOP_WRITE_WINDOW), LAPTOP_WRITE_WINDOW[1])
            caught = [one for one in nvme_trace(last_boot["trace"], moved)[0] if "OUTSIDE" in one]
            writes = last_boot["seen"]["write"]
            if not writes or len(caught) != writes:
                problems.append(f"the check of the trace is blind: {len(caught)} of {writes} writes were seen to be "
                                "outside a window they are outside")
            else:
                notes.append(f"with the window moved, the check of the trace named all {writes} writes of the boot")
            wanted.update({"note": b"hello\n", "old.txt": b"changed\n", "keep/small": COPY_SMALL, "big.bin": big})
            del wanted["gone0"]
            problems += pool_differs(read_back("write"), wanted)

            def second(b):
                b.answered("files", "note", "old.txt", "keep", "big.bin", "w0")
                b.answered("show note", "hello")
                b.answered("show old.txt", "changed")
                b.answered("show keep/notes.txt", "in a folder, from before")
                b.answered("show gone0", "no such file or folder")
                b.answered("write after restarted", "wrote 10 bytes to after")
                ended(b)

            boot("again", second, off=True)
            wanted["after"] = b"restarted\n"
            problems += pool_differs(read_back("again"), wanted)
            # That the comparison sees a change: a block at each side of the
            # partition, one of the backup table and one that was zeros.
            compare("the end")
            # Zeros written where there was nothing: the contents do not
            # show it, the file's extents do.
            with open(disk, "r+b") as f:
                f.seek(400_000_000 * 512)
                f.write(bytes(512))
            new = new_extents(extents, outside_extents(disk))
            if changed_blocks(before, laptop_outside(disk)):
                problems.append("zeros in a hole changed what the drive holds")
            if not any(a <= 400_000_000 * 512 < b for a, b in new):
                problems.append(f"a write of zeros outside the partition was not seen: {new}")
            else:
                notes.append("the comparison of extents caught zeros written on purpose at block 400000000")
            first_block, count = LAPTOP_WRITE_WINDOW
            spoiled = [first_block - 1, first_block + count, LAPTOP_SECTORS - 1, 300_000_000]
            with open(disk, "r+b") as f:
                for lba in spoiled:
                    f.seek(lba * 512 + 7)
                    f.write(b"!")
            seen = changed_blocks(before, laptop_outside(disk))
            if seen != sorted(spoiled):
                problems.append(f"the comparison is blind: blocks {sorted(spoiled)} were changed, it saw {seen}")
            else:
                notes.append(f"the comparison caught the blocks changed on purpose: {seen}")
        else:
            prefix = {"write-cut": "w", "copy-cut": "c", "remove-cut": "gone"}[case]
            big = copy_files()["BIG.BIN"]
            total, ends, moments = None, [], [None]
            for i in itertools.count():
                if i >= len(moments):
                    break
                after, target = moments[i], f"{prefix}{i}"
                line, done, new = {
                    "write-cut": (f"write {target} new {i}", f"wrote {len(f'new {i}') + 1} bytes to {target}",
                                  f"new {i}\n".encode()),
                    "copy-cut": (f"copy VOLUME-0000:BIG.BIN {target}", f"copied {len(big)} bytes", big),
                    "remove-cut": (f"remove {target}", "removed", None),
                }[case]
                seen = {}

                def cut(b):
                    base = drive_writes(b.monitor)
                    started = b.start(line)
                    finished = lambda: said_in(done, b.output()[started[1]:])
                    if after is None:
                        b.wait(finished, f"'{done}'")
                        b.ended(started)
                    else:
                        b.wait(lambda: drive_writes(b.monitor) - base >= after or finished(), f"write {after} of the drive")
                    seen["writes"] = drive_writes(b.monitor) - base
                    b.process.kill()
                    b.process.wait()
                    seen["done"] = finished()

                # Each write of the drive takes a tenth of a second, so that the
                # machine can be killed between two.
                boot(f"{line}, killed " + ("after it said so" if after is None else f"after write {after}"), cut,
                     ",throttling.iops-write=10", killed=True)
                if "done" not in seen:
                    break
                # Nothing reached the drive's file that the trace does not have.
                if last_boot["seen"]["write"] + last_boot["seen"]["flush"] < seen["writes"]:
                    problems.append(f"{line}: the drive completed {seen['writes']} writes and flushes, the trace "
                                    f"has {last_boot['seen']}")
                found = read_back(line)
                left = {path: data for path, data in found.items() if os.path.basename(path).startswith(".incoming-")}
                if left and case != "copy-cut":
                    problems.append(f"{line}: left on the disk: {sorted(left)}")
                now = found.get(target)
                if now == new and now != wanted[target]:
                    end = "new"
                elif now == wanted[target]:
                    end = "old"
                else:
                    end = "neither"
                    problems.append(f"{line}: {target} is neither the old file nor the new one")
                if seen["done"] and end != "new":
                    problems.append(f"{line}: it said it was done, and the drive holds the {end} file")
                ends.append((after, seen["writes"], seen["done"], end))
                if now is None:
                    wanted.pop(target, None)
                else:
                    wanted[target] = now
                wanted = {path: data for path, data in wanted.items() if not os.path.basename(path).startswith(".incoming-")}
                problems += [f"{line}: {one}" for one in pool_differs(
                    {path: data for path, data in found.items() if path not in left}, wanted)]
                wanted.update(left)
                if total is None:
                    total = seen["writes"]
                    # At once, after the first, a third and two thirds in, and at the last but one.
                    moments += sorted({0, 1, total // 3, 2 * total // 3, total - 1})[:MOMENTS - 1]
            notes.append(f"{total} writes and flushes to the whole command; (killed after, writes seen, said done, "
                         f"file): {ends}")
            if {end for *_, end in ends} < {"old", "new"}:
                problems.append(f"the kills never found both the old file and the new: {ends}")
            if not any(writes > 0 and not done for _, writes, done, _ in ends):
                problems.append(f"no kill fell between the first write and the answer: {ends}")
            # A copy cut short may leave its file on the way: the next copy to
            # that name takes it away.
            left = sorted(path for path in wanted if os.path.basename(path).startswith(".incoming-"))
            if left:
                notes.append(f"left by a cut copy, until the next copy to that name: {left}")

            def last(b):
                b.answered("show old.txt", "written before this build")
                for path in left:
                    b.answered(f"copy VOLUME-0000:SMALL.TXT {path.removeprefix('.incoming-')}", f"copied {len(COPY_SMALL)} bytes")
                b.answered("write after restarted", "wrote 10 bytes to after")

            boot("the last start", last)
            for path in left:
                del wanted[path]
                wanted[path.removeprefix(".incoming-")] = COPY_SMALL
            wanted["after"] = b"restarted\n"
            problems += pool_differs(read_back("the last start"), wanted)
    except OSError as error:
        problems.append(str(error))
        texts.append(log_text(log))
    notes.append(f"commands in QEMU's traces: {traced['write']} writes, {traced['flush']} flushes, "
                 f"{traced['read']} reads, {traced['admin']} admin, {traced['shutdown']} shutdowns")
    text = "\n".join(texts + [f"laptop: {note}" for note in notes]) + "\n"
    with open(log, "w") as f:
        f.write(text)
    for note in notes:
        print(f"{name}: {note}", flush=True)
    machine["bench_note"] = "; ".join(notes)
    problems += check_full_nvme(text)
    if not problems:
        for path in (disk, trace):
            if os.path.exists(path):
                os.remove(path)
    return text, problems


def check_full_nvme(text):
    problems = [f"saw '{found.group(0)}'" for found in [PANIC.search(text)] if found]
    problems += [f"saw '{line}'" for line in re.findall(r"(?:root|shell|console|files): WRONG[^\n]*", text)]
    faults = [int(n) for n in re.findall(r"(\d+) IOMMU faults on it", text)]
    if any(faults):
        problems.append(f"DMA faults: {faults}")
    return problems


def full_stick_boot_machines():
    """The computer started from a stick on the controller Nacre drives, on the
    laptop's drive: `copy` from the stick to be read, then `off`."""
    cases = {
        "copied": "one ordinary FAT32 stick with EFI/ and NOTE.TXT, started from and read",
        "img-lower": "started from the image, with an ordinary stick on a lower port, which is read",
        "img-higher": "started from the image, listed first, which makes way for an ordinary stick on a higher port",
    }
    return [dict(full_nvme_machine(f"x86-full-stick-boot-{case}", "fullnvmelaptop", f"laptop-boot-{case}", note),
                 runner=run_laptop_write)
            for case, note in cases.items()]


def full_nvme_machines():
    notes = {
        "serve": "an NVMe drive: a pool made, files written, copied and fetched, there after a reboot; then read by "
                 "`full`, which cannot write it, and by the writing kernel with its gate withdrawn",
        "kill": "the NVMe driver ended in the middle of copies, and restarted",
        "both": "a virtio disk and an NVMe drive: the virtio disk is used",
        "foreign": "a Windows-like drive with no pool: not a byte changed",
        "foreign-ro": "the same under the kernel that cannot write",
        "no-table": "a drive with no partition table",
        "nonzero": "a partition of the pool type that is not blank",
        "blank": "a blank partition of the pool type under the writing kernel, which formats nothing",
        "outside": "a blank partition of the pool type outside the gate's window",
        "blank-ro": "a blank partition of the pool type under the kernel that cannot write",
        "serial": "a drive the gate does not name",
        "none": "no drive",
        "off": "`nvme=off`, after a byte order mark and in capitals: a drive that is never claimed",
        "built-in": "`nvme=off` compiled in holds although the stick has an options file without it",
        "typo": "a mistyped option: the drive is used, and the shell says so",
        "mute": "the root task's first INFO of the driver is turned down: the file service gets a range that takes no "
                "writes",
    }
    kinds = {"serve": "fullnvme", "both": "fullnvme", "kill": "fullnvmecrash", "off": "fullnvme", "built-in": "fullnvmeoff", "typo": "fullnvme",
             "mute": "fullnvmemute",
             **{case: row[0] for case, row in FULL_NVME_UNTOUCHED.items()}}
    laptop = {
        "use": "old files listed and shown, write, copy from a stick, remove, and all of it there after a start",
        "write-cut": "power cut at several moments of a `write`",
        "copy-cut": "power cut at several moments of a `copy` from a stick",
        "remove-cut": "power cut at several moments of a `remove`",
    }
    return [full_nvme_machine(f"x86-full-nvme-{case}", kinds[case], case, note) for case, note in notes.items()] + [
        dict(full_nvme_machine(f"x86-full-nvme-laptop-{case}", "fullnvmelaptop", f"laptop-{case}",
                               f"a drive laid out as the laptop's, at its size: {note}"), runner=run_laptop_write)
        for case, note in laptop.items()]


def host_tree(disk):
    """The pool's files and folders as `nacre-fs` reads them on the host: each
    path, with a file's bytes, and None for a folder."""
    image = disk + ".pool"
    with open(image, "wb") as f:
        f.write(pool_partition(disk))
    found, folders = {}, [""]
    while folders:
        folder = folders.pop()
        listed = subprocess.run([NACRE_FS, "ls", image, folder], capture_output=True, text=True, check=True)
        for line in listed.stdout.splitlines():
            kind, _, name = line.split(maxsplit=2)
            path = f"{folder}/{name}" if folder else name
            if kind == "d":
                found[path] = None
                folders.append(path)
            else:
                found[path] = subprocess.run([NACRE_FS, "cat", image, path], capture_output=True, check=True).stdout
    os.remove(image)
    return found


def full_folders_machine():
    return dict(full_nvme_machine("x86-full-shell-folders", "full", "folders",
                                  "folders and renaming at the shell, on a virtio disk: made, copied and fetched into, "
                                  "each refusal, and the same tree after a restart"), runner=run_full_folders)


def run_full_folders(machine, name, log, timeout):
    """Two boots of `full` on one virtio disk: `folder`, `rename`, and `write`,
    `copy`, `fetch` and `show` with paths into folders."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    texts, problems = [], []
    small, notes = COPY_SMALL, COPY_NOTES
    fetched = pattern_bytes(3000, 5)
    web = Web({"/one": b"HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n" % len(fetched) + fetched})
    wanted = {
        "docs": None, "docs/a": b"one\n", "docs/SMALL.TXT": small, "docs/got": fetched,
        "my things": None, "my things/MY NOTES.TXT": notes, "my things/b c": b"two  words\n",
        "my things/renamed file": b"moves\n", "archive": None, "SMALL.TXT": small, "docs/menu": b"menu\n",
    }

    def refusals(b):
        for line, answer in (
                ("folder docs", "there is one of that name"),
                ("folder plain", "there is one of that name"),
                ("folder nope/x", "no such file or folder"),
                ("folder plain/x", "a part of the path is not a folder"),
                ("folder docs//b", "not a name for a folder"),
                ("folder docs/..", "not a name for a folder"),
                ("folder .", "not a name for a folder"),
                ("folder .incoming-x", "names that begin with .incoming- are for files on their way"),
                ("folder /", "argument missing"),
                ("write late/ text", "that ends in /, which says a folder; a file is wanted"),
                ("write docs/ text", "that ends in /, which says a folder; a file is wanted"),
                (f"fetch http://10.0.2.2:{web.port}/one late/", "that ends in /, which says a folder; a file is wanted"),
                ("write docs/.incoming-a text", "names that begin with .incoming- are for files on their way"),
                (f"fetch http://10.0.2.2:{web.port}/one .incoming-a", "names that begin with .incoming- are for files on their way"),
                ("files plain", "that is not a folder"),
                ("write docs x", "that is a folder"),
                ("show docs", "that is a folder"),
                ("show plain/", "that ends in /, which says a folder; a file is wanted"),
                ("copy VOLUME-0000:SMALL.TXT/ y", "that ends in /, which says a folder; a file is wanted"),
                ("remove plain/", "that is not a folder"),
                ("remove nothing/", "no such file or folder"),
                ("rename plain/ y", "that is not a folder"),
                ("rename plain/ docs/", "that is not a folder"),
                ('write "a b"c d', "a quote is not closed, or has no blank after it"),
                (r'copy "VOLUME-0000:long names/caf\u{e9} menu.txt" docs/', "that name cannot be typed here; give one"),
                ("copy VOLUME-0000:SMALL.TXT docs", "that is a folder"),
                ("copy VOLUME-0000:SMALL.TXT nofolder/", "no such file or folder"),
                ("copy VOLUME-0000:SMALL.TXT plain/", "a part of the path is not a folder"),
                ("rename plain docs/a", "there is one of that name"),
                ("rename plain docs", "there is a folder of that name; to move into it, end it with /"),
                ("rename docs plain", "there is one of that name"),
                ("rename docs/a docs/a", "there is one of that name"),
                ("rename plain plain", "there is one of that name"),
                ("rename docs/a /docs/", "there is one of that name"),
                ("rename docs docs/inside", "a folder cannot be moved into itself"),
                ("rename docs docs/", "a folder cannot be moved into itself"),
                ("rename docs docs/old/", "a folder cannot be moved into itself"),
                ("rename nothing x", "no such file or folder"),
                ("rename plain nope/", "no such file or folder"),
                ("rename plain plain/x", "a part of the path is not a folder"),
                ("rename plain ..", "not a name for a file or folder"),
                ("rename docs ..", "not a name for a file or folder"),
                ("rename plain docs//b", "not a name for a file or folder"),
                ("rename plain .incoming-x", "names that begin with .incoming- are for files on their way"),
                ("rename plain docs/.incoming-a", "names that begin with .incoming- are for files on their way")):
            b.answered(line, answer)

    def first(b):
        b.until(r"files: opened a pool .* sessions at most.*$")
        b.answered("help", "folder <path>", "rename <old> <new>", "copy <file> <dir>/")
        b.answered("folder docs", "made the folder docs")
        b.answered("folder docs/old/", "made the folder docs/old")
        b.answered('folder "my things"', "made the folder my things")
        b.answered("write docs/a one", "wrote 4 bytes to docs/a")
        b.answered('write "my things/b c" two  words', "wrote 11 bytes to my things/b c")
        b.answered("write plain moves", "wrote 6 bytes to plain")
        b.answered("copy VOLUME-0000:SMALL.TXT /", f"copied {len(small)} bytes from SMALL.TXT to SMALL.TXT")
        b.answered('copy "VOLUME-0000:MY NOTES.TXT" "my things/"', f"copied {len(notes)} bytes from MY NOTES.TXT to my things/MY NOTES.TXT")
        # A file of that name in the folder is replaced, whole.
        b.answered("write docs/SMALL.TXT before", "wrote 7 bytes")
        b.answered("copy VOLUME-0000:SMALL.TXT docs/", f"copied {len(small)} bytes from SMALL.TXT to docs/SMALL.TXT")
        b.answered(f"fetch http://10.0.2.2:{web.port}/one docs/old/got", f"fetched {len(fetched)} bytes")
        asked = len(web.asked)
        refusals(b)
        # What was refused changed nothing, and no `fetch` of those asked anything.
        if len(web.asked) != asked:
            raise OSError(f"a refused `fetch` asked the server: {web.asked[asked:]}")
        b.answered("show plain", "moves")
        b.answered("show docs/a", "one")
        b.ended(b.start("rename plain moved"))
        b.answered("show moved", "moves")
        b.ended(b.start("rename moved docs/"))
        b.answered("show docs/moved", "moves")
        b.ended(b.start('rename docs/moved "my things/renamed file"'))
        b.answered('show "my things/renamed file"', "moves")
        # A folder, with what is in it: into another, and out under a new name.
        b.ended(b.start('rename docs/old "my things/"'))
        b.answered('files "my things/old"', "got")
        b.ended(b.start('rename "my things/old/got" /docs/got'))
        b.ended(b.start('rename "my things/old" archive'))
        b.answered(r'copy "VOLUME-0000:long names/caf\u{e9} menu.txt" docs/menu', "copied 5 bytes")
        b.answered("folder spare", "made the folder spare")
        b.ended(b.start("remove spare/"))
        b.answered("files", "docs/", "my things/", "archive/", "SMALL.TXT")

    def second(b):
        b.until(r"files: opened a pool .* sessions at most.*$")
        b.answered("files", "docs/", "my things/", "archive/", "SMALL.TXT")
        b.answered("files docs", "  a  4 bytes", f"  SMALL.TXT  {len(small)} bytes", f"  got  {len(fetched)} bytes")
        b.answered('files "my things"', "MY NOTES.TXT", "b c", "renamed file")
        b.answered("files archive", "nothing there")
        b.answered("show docs/a", "one")
        b.answered('show "my things/b c"', "two  words")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        for step, script in (("made", first), ("after a restart", second)):
            try:
                said = full_nvme_boot(machine, name, log, timeout, "full", [virtio], script)
            except OSError as error:
                problems.append(f"{step}: {error}")
                said = log_text(log)
            texts.append(f"===== {step} =====\n{said}")
            if PANIC.search(said):
                problems.append(f"{step}: saw '{PANIC.search(said).group(0)}'")
            problems += [f"{step}: {p}" for p in pool_differs_tree(host_tree(disk), wanted) + host_check(disk)]
            if problems:
                break
    finally:
        web.close()
    os.remove(disk)
    return "\n".join(texts), problems


def full_versions_machine():
    return dict(full_nvme_machine("x86-full-shell-versions", "full", "versions",
                                  "earlier versions at the shell, on a virtio disk: `versions`, `show` and `restore` of "
                                  "a changed, a replaced and a removed file, `info`, `access`, the mark in `files`, "
                                  "the refusals, and the same numbers after a restart"), runner=run_full_versions)


def run_full_versions(machine, name, log, timeout):
    """Two boots of `full` on one virtio disk, on what files held before."""
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    texts, problems = [], []
    small = COPY_SMALL
    kept = {}
    program = startcheck_elf()

    def numbers(said):
        """The number of the newest version of each size that `versions` said."""
        found = {}
        for number, size in re.findall(r"^  (\d+) +(\d+) bytes", said, re.MULTILINE):
            found.setdefault(int(size), int(number))
        return found

    def first(b):
        b.until(r"files: opened a pool .* sessions at most.*$")
        b.answered("help", "show <file> [n]", "versions <file>", "restore <file> [n]", "info <file>", "access")
        for line, answer in (("write note one", "wrote 4 bytes"), ("write note second", "wrote 7 bytes"),
                             ("write note the-third", "wrote 10 bytes"), ("folder docs", "made the folder docs"),
                             ("write docs/a letter", "wrote 7 bytes")):
            b.answered(line, answer)
        # Changed since it was made, and not.
        b.answered("files", "note  10 bytes *")
        said = b.answered("files docs", "a  7 bytes")
        if "a  7 bytes *" in said:
            raise OSError(f"a file that was not changed is marked: {said!r}")
        said = b.answered("versions note", "now     10 bytes", "7 bytes", "4 bytes", "(?) by a clock that was not confirmed")
        kept.update(numbers(said))
        if not {4, 7} <= set(kept):
            raise OSError(f"no numbers of the versions: {said!r}")
        b.answered(f"show note {kept[4]}", "\none")
        b.answered("show note", "the-third")
        b.answered(f"restore note {kept[4]}", f"restored", f"note as it was in {kept[4]}, 4 bytes")
        b.answered("show note", "\none")
        # What it replaced is among the versions.
        b.answered("versions note", "now     4 bytes", "10 bytes", "7 bytes")
        b.answered(f"copy VOLUME-0000:SMALL.TXT docs/a", f"copied {len(small)} bytes")
        b.answered("versions docs/a", f"now     {len(small)} bytes", "7 bytes")
        b.answered("info note", "  4 bytes", "this version: ", "the oldest kept: ", "earlier versions kept: ")
        b.answered("info docs", "a folder")
        # Removed, found and brought back.
        b.answered("remove note", "removed")
        b.answered("versions note", "it is not there now", "4 bytes", "10 bytes")
        b.answered("versions", "no longer there", "note  4 bytes, last in ")
        b.answered("restore note", "note as it was in ", "4 bytes")
        b.answered("show note", "\none")
        b.answered("restore note", "it is there: say which version")
        b.answered("remove docs/a", "removed")
        b.answered("versions docs", "a  ", "last in ")
        b.answered("remove docs", "removed")
        b.answered("restore docs/a", "no such file or folder")
        b.answered("versions", "docs/  a folder, last in ", "kept but not listed")
        b.answered("versions docs", "it is not there now", "a folder", "kept but not listed")
        b.answered("folder docs", "made the folder docs")
        b.answered("restore docs/a", f"docs/a as it was in ", f"{len(small)} bytes")
        for line, answer in (
                ("versions .nacre", "what is in .nacre is the shell's"),
                ("versions .nacre/volumes", "what is in .nacre is the shell's"),
                ("show .nacre/volumes 1", "what is in .nacre is the shell's"),
                ("restore .nacre/volumes 1", "what is in .nacre is the shell's"),
                ("info .nacre/volumes", "what is in .nacre is the shell's"),
                ("versions docs/../.nacre", "not a name"),
                ("versions never", "no such file, now or in any kept version"),
                ("restore never", "no kept version of it"),
                ("show note 999999", "that version is not kept any more"),
                ("show docs/a 1", "there was no such file in that version"),
                ("show note x", "not a version number"),
                ("versions VOLUME-0000:SMALL.TXT", "a stick keeps no versions")):
            b.answered(line, answer)
        # A kept file is changed in place, and not removed or replaced.
        b.answered("keep note", "note is kept")
        b.answered("remove note", "note is kept: `keep off ", "note` first")
        b.answered("write note in-place", "wrote 9 bytes")
        b.answered("info note", "kept: not removed or replaced")
        b.answered(f"copy VOLUME-0000:SMALL.TXT note", "note is kept: `keep off ")
        b.answered(f"restore note {kept[4]}", "note is kept: `keep off ")
        b.answered("show note", "in-place")
        b.answered("keep docs", "only a file can be kept")
        b.answered("keep .nacre/volumes", "what is in .nacre is the shell's")
        b.answered("keep off note", "note is no longer kept")
        b.answered(f"restore note {kept[4]}", f"note as it was in {kept[4]}, 4 bytes")
        b.answered("keep docs/a", "docs/a is kept")
        # What a running program was given.
        b.answered("access", "no running program was given any file")
        b.answered("copy VOLUME-0000:STARTCHK check", f"copied {len(program)} bytes")
        b.answered("folder out", "made the folder out")
        mark = len(b.output())
        # One that stays when the console is taken from it.
        b.serial("run --read docs --read note --write out /check nap\r")
        b.until(r"startcheck: napping.*$")
        time.sleep(1)
        b.serial("\x1d")
        # What is typed before the shell has the console again is its.
        b.until(r"console taken back: \d+ is still running$")
        number = re.search(r"started (\d+)", b.output()[mark:]).group(1)
        said = b.answered("access", f"{number} check")
        # Each line whole: what may be written must not be said to be read only.
        for held in ("read  docs", "read  note", "read and write  out"):
            if not re.search(rf"^  {held}\r*$", said, re.MULTILINE):
                raise OSError(f"'access' has no line '  {held}': {said[-600:]!r}")
        # It ends by itself, and nothing but `access` is typed after that.
        time.sleep(40)
        b.answered("access", "no running program was given any file")

    def second(b):
        b.until(r"files: opened a pool .* sessions at most.*$")
        b.answered(f"show note {kept[4]}", "\none")
        b.answered(f"show note {kept[7]}", "second")
        b.answered("versions note", "now     4 bytes")
        # Still kept after the restart.
        b.answered("remove docs/a", "docs/a is kept: `keep off ")
        b.answered("keep off docs/a", "docs/a is no longer kept")
        b.answered("remove docs/a", "removed")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        for step, script in (("made", first), ("after a restart", second)):
            try:
                said = full_nvme_boot(machine, name, log, timeout, "full", [virtio], script,
                                      more_files={"STARTCHK": program})
            except OSError as error:
                problems.append(f"{step}: {error}")
                said = log_text(log)
            texts.append(f"===== {step} =====\n{said}")
            if PANIC.search(said):
                problems.append(f"{step}: saw '{PANIC.search(said).group(0)}'")
            problems += [f"{step}: {p}" for p in host_check(disk)]
            if problems:
                break
    finally:
        if not problems:
            os.remove(disk)
    return "\n".join(texts), problems


def volume_name(label, volume, guid=None):
    """What Nacre calls the FAT32 `volume` whose cleaned label is `label`
    (`docs/design-volumes.md` 4), worked out here apart from its code."""
    sector = struct.unpack_from("<H", volume, 11)[0]
    sectors = struct.unpack_from("<I", volume, 32)[0]
    serial = struct.unpack_from("<I", volume, 67)[0]
    identity = struct.pack("<IIQB16s", serial, sector, sectors, guid is not None, guid or bytes(16))
    digits = hashlib.sha256(b"nacre volume\0fat32\0" + identity).hexdigest()[:4].upper()
    return f"{label}-{digits if serial or guid else '0000'}"


def full_volumes_machine():
    return dict(full_nvme_machine("x86-full-volumes", "full", "volumes",
                                  "`volumes`: sticks in turn with one label have different names, and one that is back "
                                  "its old one, also after a restart; a GPT partition's name; NTFS; nothing is written"),
                runner=run_full_volumes)


def run_full_volumes(machine, name, log, timeout):
    """Two boots of `full` on one virtio disk, with sticks plugged in turn on
    one port."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    one = usb_volume({"A.TXT": b"a\n"}, label=b"My Stick", serial=0x1234ABCD)
    two = usb_volume({"B.TXT": b"b\n"}, label=b"My Stick", serial=0x5678EF01)
    # No label of its own: the partition's name, and its GUID in the identity.
    bare = usb_volume({"C.TXT": b"c\n"}, serial=0x0BADF00D)
    guid, first = bytes([0x42]) * 16, 2048
    last = first + len(bare) // SECTOR - 1
    holiday = bytearray((last + 1 + 34) * SECTOR)
    holiday[first * SECTOR:(last + 1) * SECTOR] = bare
    write_gpt(holiday, ((BASIC_DATA_TYPE, guid, first, last, 0, "Holiday"),))
    sticks = {"one": stick_disk(one), "two": stick_disk(two), "holiday": bytes(holiday),
              "ntfs": stick_contents("ntfs")}
    images = {what: os.path.join(OUT, f"stick-{what}-{name}.img") for what in sticks}
    names = {"one": volume_name("MY-STICK", one), "two": volume_name("MY-STICK", two),
             "holiday": volume_name("HOLIDAY", bare, guid)}
    assert len(set(names.values())) == 3
    for what, data in sticks.items():
        with open(images[what], "wb") as f:
            f.write(data)
        # A node, unlike a `-drive`, stays when its stick is pulled.
        machine = dict(machine, command=machine["command"]
                       + ["-blockdev", f"driver=file,node-name={what},filename={images[what]}"])
    pools, texts, problems = [], [], []

    def stick_line(called):
        return f"{called:<19} {'FAT32, USB port 1':<24} read-only: Nacre does not write FAT"

    def look(b, *expected):
        """`volumes`, which says the pool and each of `expected`."""
        said = b.answered("volumes", "Nacre pool, virtio disk", *expected)
        found = re.search(r"(VOLUME-[0-9A-F]{4}) +Nacre pool, virtio disk +read and write +default$", said, re.MULTILINE)
        if not found:
            raise OSError(f"no line of the pool: {said!r}")
        pools.append(found.group(1))
        return said

    served = [1]

    def unplug(b, ident):
        gone = len(b.lines(USB_GONE))
        b.monitor.command(f"device_del {ident}")
        b.until(USB_GONE, gone + 1)
        time.sleep(1)
        b.idle()

    def plug(b, ident, what):
        said = b.monitor.command(f"device_add usb-storage,id={ident},drive={what},bus=usb.0,port=1,removable=on")
        if "Error" in said:
            raise OSError(f"the stick {what} was not plugged: {said!r}")
        served[0] += 1
        b.until(FULL_NVME_SERVED, served[0])
        time.sleep(3.5)
        b.idle()

    def first_boot(b):
        b.answered("help", "volumes              what volumes there are")
        # The boot's own data stick: no label, and a serial of 0.
        look(b, stick_line("VOLUME-0000"), "    it has no identity: another stick can have the same name")
        unplug(b, "main")
        said = look(b)
        if "FAT32" in said or "USB" in said:
            raise OSError(f"a stick that was taken out is listed: {said!r}")
        for ident, what in (("s1", "one"), ("s2", "two"), ("s3", "one")):
            plug(b, ident, what)
            look(b, stick_line(names[what]), '    its label is "My Stick"')
            unplug(b, ident)
        plug(b, "s4", "holiday")
        look(b, stick_line(names["holiday"]), '    its label is "Holiday"')
        unplug(b, "s4")
        plug(b, "s5", "ntfs")
        look(b, "USB port 1: NTFS, which is not read")

    def second_boot(b):
        served[0] = 1
        unplug(b, "main")
        plug(b, "s1", "one")
        look(b, stick_line(names["one"]))

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        for step, script in (("first", first_boot), ("after a restart", second_boot)):
            try:
                said = full_nvme_boot(machine, name, log, timeout, "full", [virtio], script)
            except OSError as error:
                problems.append(f"{step}: {error}")
                said = log_text(log)
            texts.append(f"===== {step} =====\n{said}")
            if PANIC.search(said):
                problems.append(f"{step}: saw '{PANIC.search(said).group(0)}'")
            problems += [f"{step}: {p}" for p in host_check(disk)]
            if problems:
                break
        if not problems and len(set(pools)) != 1:
            problems.append(f"the pool was not one name: {sorted(set(pools))}")
        for what, data in sticks.items():
            with open(images[what], "rb") as f:
                if f.read() != data:
                    problems.append(f"the stick {what} was written")
    finally:
        for image in images.values():
            os.remove(image)
    os.remove(disk)
    return "\n".join(texts), problems


def full_volumes_paths_machine():
    return dict(full_nvme_machine("x86-full-volumes-paths", "full", "volumes",
                                  "`name:path`: a stick is listed, shown and copied from by its name; a name that is "
                                  "not there is refused and never taken for a file; nothing is written to the stick"),
                runner=run_full_volumes_paths)


def run_full_volumes_paths(machine, name, log, timeout):
    """One boot of `full` on a virtio disk, with a named stick."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    volume = usb_volume({"B.TXT": b"from the stick\n", "MY NOTES.TXT": b"notes\n", "STARTCHK": startcheck_elf()},
                        label=b"My Stick",
                        serial=0x1234ABCD)
    called = volume_name("MY-STICK", volume)
    data = stick_disk(volume)
    image = os.path.join(OUT, f"stick-{name}.img")
    with open(image, "wb") as f:
        f.write(data)
    # Behind a throttle group with no limit, until a slow stick is wanted.
    machine = dict(machine, command=machine["command"] + [
        "-object", "throttle-group,id=stickslow", "-blockdev", f"driver=file,node-name=file-one,filename={image}",
        "-blockdev", "driver=throttle,node-name=one,throttle-group=stickslow,file=file-one"])
    problems, said = [], ""
    read_only = f"{called} is read-only: Nacre does not write FAT"

    def script(b):
        # The names are what this line is about.
        b.unnamed = False
        shown = b.answered("volumes", "Nacre pool, virtio disk")
        pool = re.search(r"(VOLUME-[0-9A-F]{4}) +Nacre pool", shown).group(1)

        def unplug(ident):
            gone = len(b.lines(USB_GONE))
            b.monitor.command(f"device_del {ident}")
            b.until(USB_GONE, gone + 1)
            time.sleep(1)
            b.idle()

        unplug("main")
        b.monitor.command("device_add usb-storage,id=s1,drive=one,bus=usb.0,port=1,removable=on")
        b.until(FULL_NVME_SERVED, 2)
        time.sleep(3.5)
        b.idle()
        b.answered(f"files {called}:", "  B.TXT  15 bytes", "  MY NOTES.TXT  6 bytes")
        b.answered(f"show {called.lower()}:B.TXT", "from the stick")
        b.answered(f'show "{called}:MY NOTES.TXT"', "notes")
        b.answered(f"copy {called}:B.TXT b", f"copied 15 bytes from {called}:B.TXT to {pool}:b")
        b.answered(f"copy {called}:B.TXT {pool}:", f"copied 15 bytes from {called}:B.TXT to {pool}:B.TXT")
        b.answered(f"show {pool}:b", "from the stick")
        b.answered("write a.txt hello", f"wrote 6 bytes to {pool}:a.txt")
        b.answered(f"rename a.txt {pool}:c", f"renamed {pool}:a.txt to {pool}:c")
        b.answered("remove nothing", f"{pool}: no such file or folder")
        # What `--read` hands over from a volume is opened under /vol; a name
        # that is not there hands over nothing.
        b.answered(f"copy {called}:STARTCHK check", f"to {pool}:check")

        def once(line, *expected):
            text = b.ended(b.start(line))
            if missing := [e for e in expected if e not in text]:
                raise OSError(f"'{line}' did not say {missing}: {text[-700:]!r}")

        once(f"run --read {called.lower()}:B.TXT /check handed",
             f"startcheck: handed /vol/{called}/B.TXT: 15 bytes [from the stick]", "exited with code 0")
        once(f"run --read {pool}:b /check handed", f"startcheck: handed /vol/{pool}/b: 15 bytes", "exited with code 0")
        once("run --read NOPE-1234:b /check handed", "there is no volume NOPE-1234")
        # A file whose name looks like a volume's is that file, and no name
        # that is not there reaches it.
        b.answered("write /NOPE-1234:a kept", f"wrote 5 bytes to {pool}:NOPE-1234:a")
        for line in ("remove NOPE-1234:a", "show NOPE-1234:a", "write NOPE-1234:a gone"):
            b.answered(line, "there is no volume NOPE-1234 (a file of that name is /NOPE-1234:a)")
        b.answered("show /NOPE-1234:a", "kept")
        b.answered("files MY-STICK:", f"MY-STICK: did you mean {called}:?")
        for line in (f"write {called}:x y", f"remove {called}:B.TXT", f"folder {called}:d",
                     f"copy {called}:B.TXT {called}:z", f"fetch http://10.0.2.2/x {called}:x",
                     f"rename {called}:B.TXT {called}:z"):
            b.answered(line, read_only)
        b.answered(f"rename b {called}:b", "rename is within one volume")
        b.answered("stick", "type volumes, then files NAME:")
        b.answered("copy no.such x", f"{pool}: no such file or folder")
        # Ctrl-C while a stick is waited for: it is said, and what was to be
        # changed is not, though the stick is then heard from.
        b.answered("write held kept", f"wrote 5 bytes to {pool}:held")

        def iops(limit):
            b.monitor.command(f'qom-set -j /objects/stickslow limits {{"iops-total":{limit}}}')

        iops(1)
        mark = len(b.output())
        b.serial(f"remove {pool}:held\r")
        b.wait(lambda: "waiting for the stick" in b.output()[mark:], "word of the wait for the stick")
        b.serial("\x03")
        b.wait(lambda: "interrupted" in b.output()[mark:], "the end of the command")
        iops(0)
        b.idle()
        b.answered("show held", "kept")
        unplug("s1")
        for line in (f"files {called}:", f"copy {called}:B.TXT gone", f"remove {called}:b"):
            b.answered(line, f"there is no volume {called}")
        b.answered("show b", "from the stick")
        # After `off` the pool's name still means the pool.
        b.answered("off", OFF_SAFE)
        b.answered(f"files {pool}:", f"{pool}: files are off until the next start")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        try:
            said = full_nvme_boot(machine, name, log, timeout, "full", [virtio], script)
        except OSError as error:
            problems.append(str(error))
            said = log_text(log)
        if PANIC.search(said):
            problems.append(f"saw '{PANIC.search(said).group(0)}'")
        problems += host_check(disk)
        with open(image, "rb") as f:
            if f.read() != data:
                problems.append("the stick was written")
    finally:
        os.remove(image)
    os.remove(disk)
    return said, problems


def full_volumes_alias_machine():
    return dict(full_nvme_machine("x86-full-volumes-alias", "full", "volumes",
                                  "aliases: kept over a restart; a stick made with another's identity gets its alias, "
                                  "and the shell says what changed; no command writes .nacre"),
                runner=run_full_volumes_alias)


def run_full_volumes_alias(machine, name, log, timeout):
    """Two boots of `full` on one virtio disk, with a stick and its clone."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    one = usb_volume({"B.TXT": b"from the stick\n"}, label=b"My Stick", serial=0x1234ABCD)
    # The same serial and size under another label: the same identity.
    clone = usb_volume({"B.TXT": b"from the clone\n"}, label=b"Holiday", serial=0x1234ABCD)
    called = volume_name("MY-STICK", one)
    sticks = {"one": stick_disk(one), "clone": stick_disk(clone)}
    images = {what: os.path.join(OUT, f"stick-{what}-{name}.img") for what in sticks}
    for what, data in sticks.items():
        with open(images[what], "wb") as f:
            f.write(data)
        machine = dict(machine, command=machine["command"]
                       + ["-blockdev", f"driver=file,node-name={what},filename={images[what]}"])
    texts, problems, pools = [], [], []
    shells = "what is in .nacre is the shell's"

    def plugging(b):
        served = [1]

        def unplug(ident):
            gone = len(b.lines(USB_GONE))
            b.monitor.command(f"device_del {ident}")
            b.until(USB_GONE, gone + 1)
            time.sleep(1)
            b.idle()

        def plug(ident, what):
            b.monitor.command(f"device_add usb-storage,id={ident},drive={what},bus=usb.0,port=1,removable=on")
            served[0] += 1
            b.until(FULL_NVME_SERVED, served[0])
            time.sleep(3.5)
            b.idle()

        b.unnamed = False
        shown = b.answered("volumes", "Nacre pool, virtio disk")
        pools.append(re.search(r"(VOLUME-[0-9A-F]{4}) +Nacre pool", shown).group(1))
        unplug("main")
        return plug, unplug

    def first_boot(b):
        plug, unplug = plugging(b)
        pool = pools[-1]
        b.answered("alias", "there are no aliases")
        plug("s1", "one")
        b.answered(f"alias photos {called}", f"photos is {called}")
        b.answered(f"alias disk {pool}", f"disk is {pool}")
        b.answered(f"alias photos {pool}", f"photos is {called} already")
        b.answered(f"alias work {called}:", f"{called} is photos already")
        b.answered(f"alias Work {called}", "an alias is 1 to 16 small letters")
        b.answered("volumes", "    alias: photos", "    alias: disk")
        b.answered("alias", f"photos              {called}", f"disk                {pool}")
        b.answered("show photos:B.TXT", "from the stick")
        b.answered(f"show {called}:B.TXT", "from the stick")
        b.answered("copy PHOTOS:B.TXT b", "copied 15 bytes from photos:B.TXT to disk:b")
        b.answered("write note hello", "wrote 6 bytes to disk:note")
        b.answered("remove photos:B.TXT", "photos is read-only: Nacre does not write FAT")
        for line in ("write .nacre/aliases x", "remove .nacre/aliases", "rename .nacre x", "folder .nacre/d",
                     "copy photos:B.TXT .nacre/aliases", "write disk:.nacre/aliases x"):
            b.answered(line, shells)
        b.answered("show .nacre/aliases", "nacre aliases 1", "photos fat 1234abcd 512 ", " MY-STICK")
        unplug("s1")
        b.answered("files photos:", f"photos is not here; it is {called}")
        b.answered("alias", f"photos              {called}")
        plug("s2", "clone")
        b.answered("show photos:B.TXT", "photos: its label is now HOLIDAY", "photos was taken out and put in again",
                   "from the clone")
        b.answered("unalias nothing", "there is no such alias")

    def second_boot(b):
        plug, unplug = plugging(b)
        if pools[-1] != pools[0]:
            raise OSError(f"the pool was not one name: {pools}")
        b.answered("write again here", "wrote 5 bytes to disk:again")
        plug("s1", "one")
        said = b.answered("show photos:B.TXT", "from the stick")
        if "put in again" in said or "label is now" in said:
            raise OSError(f"after a restart nothing was seen before: {said!r}")
        b.answered("unalias photos", "photos dropped")
        b.answered("files photos:", "there is no volume photos")
        b.answered("unalias all", "there are no aliases")
        b.answered("write last here", f"wrote 5 bytes to {pools[0]}:last")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        for step, script in (("first", first_boot), ("after a restart", second_boot)):
            try:
                said = full_nvme_boot(machine, name, log, timeout, "full", [virtio], script)
            except OSError as error:
                problems.append(f"{step}: {error}")
                said = log_text(log)
            texts.append(f"===== {step} =====\n{said}")
            if PANIC.search(said):
                problems.append(f"{step}: saw '{PANIC.search(said).group(0)}'")
            problems += [f"{step}: {p}" for p in host_check(disk)]
            if problems:
                break
        for what, data in sticks.items():
            with open(images[what], "rb") as f:
                if f.read() != data:
                    problems.append(f"the stick {what} was written")
    finally:
        for image in images.values():
            os.remove(image)
    os.remove(disk)
    return "\n".join(texts), problems


def full_volumes_copy_machine():
    return dict(full_nvme_machine("x86-full-volumes-copy", "full", "volumes",
                                  "`copy` within the pool, never onto itself; `default` and what it refuses; a copy "
                                  "cut by the power leaves the old file whole"),
                runner=run_full_volumes_copy)


def run_full_volumes_copy(machine, name, log, timeout):
    """Three boots of `full` on one virtio disk. The second is killed in the
    middle of a copy, the disk taking 1 MiB a second."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    big = len(copy_files()["BIG.BIN"])
    texts, problems = [], []
    stick = "VOLUME-0000"

    def pool_of(b):
        b.unnamed = False
        return re.search(r"(VOLUME-[0-9A-F]{4}) +Nacre pool", b.answered("volumes", "Nacre pool, virtio disk")).group(1)

    def first_boot(b):
        pool = pool_of(b)
        b.answered("help", "copy <file> <file>", "default [name]")
        b.answered("write a one", f"wrote 4 bytes to {pool}:a")
        b.answered("folder d", f"made the folder {pool}:d")
        b.answered("copy a b", f"copied 4 bytes from {pool}:a to {pool}:b")
        b.answered("copy a d/", f"copied 4 bytes from {pool}:a to {pool}:d/a")
        b.answered(f"copy {pool.lower()}:d/a {pool}:c", f"copied 4 bytes from {pool}:d/a to {pool}:c")
        b.answered("show c", "one")
        for line in ("copy a a", "copy a /", f"copy a {pool.lower()}:a", f"copy {pool}:d/a d/", "copy d/a d/a"):
            b.answered(line, f"{pool}: that is the file itself")
        b.answered("copy d e", f"{pool}: that is not a file")
        b.answered("copy nothing e", f"{pool}: no such file or folder")
        b.answered(f"copy {stick}:BIG.BIN big", f"copied {big} bytes from {stick}:BIG.BIN to {pool}:big")
        b.answered("write keep old", f"wrote 4 bytes to {pool}:keep")

        def on_stick(line, *expected):
            """`line`, after which the prompt names the stick."""
            mark = len(b.output())
            b.serial(line + "\r")
            prompt_after(b.output, b.wait, b.serial, mark, line, prompt=f"\n{stick}> ")
            said = b.output()[mark:]
            if missing := [e for e in expected if e not in said]:
                raise OSError(f"'{line}' did not say {missing}: {said[-600:]!r}")

        on_stick(f"default {stick}", f"paths with no name are on {stick} until the next start")
        on_stick("files", "SMALL.TXT")
        on_stick("volumes", f"{'FAT32, USB port 1':<24} read-only: Nacre does not write FAT   default")
        for line in ("write a two", "remove a", "folder e", "rename a z", "fetch http://10.0.2.2/x f",
                     "copy SMALL.TXT small", f"copy {pool}:a z"):
            on_stick(line, f"{stick} is the default: to change files, name the volume")
        on_stick(f"copy SMALL.TXT {pool}:small", f"copied {len(COPY_SMALL)} bytes from {stick}:SMALL.TXT to {pool}:small")
        on_stick(f"show {pool}:a", "one")
        gone = len(b.lines(USB_GONE))
        b.monitor.command("device_del main")
        b.until(USB_GONE, gone + 1)
        time.sleep(1)
        on_stick("files", f"the default volume {stick} has gone; type default")
        on_stick("remove a", "is the default")
        b.answered("default", "paths with no name are on the pool")
        b.answered("show a", "one")

    def cut(b):
        b.unnamed = False
        line = "copy big keep"
        mark = len(b.output())
        b.serial(line + "\r")
        time.sleep(2.5)
        b.process.kill()
        b.process.wait()
        if "copied" in b.output()[mark:]:
            raise OSError("the copy had ended before the power was cut")

    def third_boot(b):
        pool = pool_of(b)
        b.answered("show keep", "old")
        b.answered("files", "  keep  4 bytes", f"  big  {big} bytes")
        b.answered("copy big keep", f"copied {big} bytes from {pool}:big to {pool}:keep")
        said = b.answered("files", f"  keep  {big} bytes")
        if ".incoming" in said:
            raise OSError(f"a part was left: {said[-600:]!r}")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        for step, script, drive in (("first", first_boot, virtio),
                                    ("cut", cut, virtio + (",throttling.bps-write=1048576",)),
                                    ("after the cut", third_boot, virtio)):
            try:
                said = full_nvme_boot(machine, name, log, timeout, "full", [drive], script)
            except OSError as error:
                problems.append(f"{step}: {error}")
                said = log_text(log)
            texts.append(f"===== {step} =====\n{said}")
            if PANIC.search(said):
                problems.append(f"{step}: saw '{PANIC.search(said).group(0)}'")
            problems += [f"{step}: {p}" for p in host_check(disk)]
            if problems:
                break
    finally:
        os.remove(disk)
    return "\n".join(texts), problems


def full_volumes_run_machine():
    return dict(full_nvme_machine("x86-full-volumes-run", "full", "volumes",
                                  "programs started from a stick by its name, by an alias and by the default, and "
                                  "from the pool by its name"),
                runner=run_full_volumes_run)


def run_full_volumes_run(machine, name, log, timeout):
    """One boot of `full` on a virtio disk, with a stick that holds a program."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    volume = usb_volume({"STARTCHK": startcheck_elf(), "B.TXT": b"one\n"}, label=b"Tools", serial=0x0C0FFEE5)
    called = volume_name("TOOLS", volume)
    image = os.path.join(OUT, f"stick-{name}.img")
    with open(image, "wb") as f:
        f.write(stick_disk(volume))
    machine = dict(machine, command=machine["command"] + ["-blockdev", f"driver=file,node-name=one,filename={image}"])
    problems, said = [], ""

    def script(b):
        b.unnamed = False
        pool = re.search(r"(VOLUME-[0-9A-F]{4}) +Nacre pool", b.answered("volumes", "Nacre pool, virtio disk")).group(1)

        def once(line, *expected, prompt="\n> "):
            """Enters `line` once: running a program again would not be the same."""
            mark = len(b.output())
            b.serial(line + "\r")
            prompt_after(b.output, b.wait, b.serial, mark, line, prompt=prompt)
            text = b.output()[mark:]
            if missing := [e for e in expected if e not in text]:
                raise OSError(f"'{line}' did not say {missing}: {text[-700:]!r}")

        def unplug(ident):
            gone = len(b.lines(USB_GONE))
            b.monitor.command(f"device_del {ident}")
            b.until(USB_GONE, gone + 1)
            time.sleep(1)
            b.idle()

        unplug("main")
        b.monitor.command("device_add usb-storage,id=s1,drive=one,bus=usb.0,port=1,removable=on")
        b.until(FULL_NVME_SERVED, 2)
        time.sleep(3.5)
        b.idle()
        once(f"run {called}:STARTCHK exit 6", f"started STARTCHK from {called}", f"argument 0: [{called}:STARTCHK]",
             "exited with code 6")
        once(f"alias tools {called}", f"tools is {called}")
        once("run tools:STARTCHK exit 2", "started STARTCHK from tools", "exited with code 2")
        once("copy tools:STARTCHK check", f"to {pool}:check")
        once("run /check exit 3", "exited with code 3")
        once(f"run {pool}:check exit 4", f"argument 0: [{pool}:check]", "exited with code 4")
        once("run tools:nothing", "tools: ")
        tools = "\ntools> "
        once("default tools", "paths with no name are on tools", prompt=tools)
        once("run /STARTCHK exit 5", "started STARTCHK from tools", "exited with code 5", prompt=tools)
        # What `--read` hands over with no volume's name is on the default too.
        once("run --read B.TXT /STARTCHK handed", "startcheck: handed B.TXT: 4 bytes [one]", prompt=tools)
        gone = len(b.lines(USB_GONE))
        b.monitor.command("device_del s1")
        b.until(USB_GONE, gone + 1)
        time.sleep(1)
        once("run /STARTCHK exit 1", "the default volume tools has gone", prompt=tools)
        once("run tools:STARTCHK exit 1", f"tools is not here; it is {called}", prompt=tools)
        once(f"run {pool}:check exit 7", "exited with code 7", prompt=tools)
        once("default", "paths with no name are on the pool")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        try:
            said = full_nvme_boot(machine, name, log, timeout, "full", [virtio], script)
        except OSError as error:
            problems.append(str(error))
            said = log_text(log)
        if PANIC.search(said):
            problems.append(f"saw '{PANIC.search(said).group(0)}'")
        problems += host_check(disk)
    finally:
        os.remove(image)
    os.remove(disk)
    return said, problems


# What is saved to the sticks, by its name in the pool: the most there may be, and a size that fills no cluster.
SAVE_FILES = {"four": pattern_bytes(4 << 20, 21), "odd": pattern_bytes(70001, 22), "none": b"", "five": pattern_bytes(5 << 20, 1)}
# The fewest free places of root's, one under `full`'s on this machine (27), and of the USB supervisor's: the save endpoint.
SAVE_PLACES = 26
SAVE_USBROOT_PLACES = 32
# How long a hung `usbput` may take to be ended, with room for a slow host.
SAVE_HUNG_S = 400
SAVE_AWAY = r"root: usb: port 1: usbread makes way for a save$"
SAVE_BACK = r"root: usb: port 1: usbput is done; the stick is read again$"


def full_save_machines():
    notes = {
        "x86-full-save": ("fullsave", "files saved to a marked stick, listed, shown and copied back; a name taken, too large, "
                          "a program that holds a folder; Ctrl-C; keys typed meanwhile; nothing else on the stick changes"),
        "x86-full-save-refused": ("fullsave", "no mark, only an EFI system partition, one beside the data, write protected, not put away cleanly, "
                                  "full: refused, and no byte changes"),
        "x86-full-save-pull": ("fullsave", "the stick pulled before and while it is written; another of the same identity "
                               "put in its place as the reader makes way, which is never written"),
        "x86-full-save-two": ("fullsave", "two marked sticks: the one that is saved to is read again after each save, while the other "
                              "waits and is not written"),
        "x86-full-save-many": ("fullsave", "several files in one change of readers: each by itself; two of one name, one taken, no room: nothing "
                               "is written; Ctrl-C, a pull, the end of the time, a file changed or removed: those before it stay"),
        "x86-full-save-crash": ("fullsavecrash", "usbput ended while it takes the file and while it writes, and hung; "
                                "usbdisk and xhci ended while it writes: never `copied`, and the stick is read again"),
    }
    return [dict(full_nvme_machine(name, kind, "save", note), runner=run_full_save, timeout=1500 if name.endswith(("crash", "save", "many")) else 900)
            for name, (kind, note) in notes.items()]


def save_stick(label, serial, taken=None, **more):
    """A disk of one data partition with `usb_files`, and what Nacre calls that. `taken`: files in place of the usual
    ones."""
    volume = usb_volume(usb_files() if taken is None else taken, label=label.encode(), serial=serial, **more)
    return stick_disk(volume), volume_name(label.upper(), volume)


def save_held(before, after, saved, label, broken=None):
    """What is wrong with the stick `after`: nothing but the files `saved` is new, and nothing it had is changed.
    `broken`: a file whose save did not end; it may be there only as it was sent, and the stick may be left dirty."""
    if after == before:
        return [f"{label}: the stick has nothing of {sorted(saved)}"] if saved else []
    if not saved and not broken:
        return [f"{label}: the stick was written"]
    (outside, old_volume), (now, volume) = usb_parts(before), usb_parts(after)
    old, *_ = usb_read(old_volume)
    new, dirty, wrong = usb_read(volume)
    problems = [] if outside == now else [f"{label}: the disk changed outside the data partition"]
    changed = sorted(path for path in old if new.get(path) != old[path])
    if changed:
        problems.append(f"{label}: files it had are changed or gone: {changed}")
    wanted = {**saved, **({broken[0]: broken[1]} if broken and broken[0] in new else {})}
    for path in sorted((set(new) - set(old)) | set(wanted)):
        if path not in wanted or path not in new:
            problems.append(f"{label}: {path} is " + ("not there" if path in wanted else "there and was not saved"))
        elif new[path][1] != wanted[path]:
            problems.append(f"{label}: {path} is not what was sent")
    if broken:
        # Clusters taken for a file that got no name, and FAT copies that differ, are what a check puts right.
        return problems
    problems += usb_kept(before, after, set().union(*(usb_chain(volume, path) for path in saved)), label)
    if dirty:
        problems.append(f"{label}: the stick was left dirty")
    return problems + [f"{label}: {w}" for w in wrong] + fsck_volume(volume, label)


class SaveBoot:
    """What the boots of `x86-full-save*` do at the shell of the `Boot` `b`, with the disks `sticks` (`one`: bytes),
    each a blockdev of its name."""

    def __init__(self, b, sticks):
        self.b, self.sticks, self.held = b, sticks, None

    def once(self, line, *expected, wait=60):
        """Enters `line` once, waits for one of what ends it, and then for the prompt: all of `expected` is said."""
        b = self.b
        mark = len(b.output())
        b.serial(line + "\r")
        return self.finish(line, mark, expected, wait)

    def finish(self, line, mark, expected, wait=60):
        b, end = self.b, time.monotonic() + wait
        b.wait(lambda: all(said_in(e, b.output()[mark:]) for e in expected) or time.monotonic() > end, f"the end of '{line}'")
        prompt_after(b.output, b.wait, b.serial, mark, line)
        said = b.output()[mark:]
        if missing := [e for e in expected if not said_in(e, said)]:
            raise OSError(f"'{line}' did not say {missing}: {said[-900:]!r}")
        return said

    def refused(self, line, *expected, wait=60):
        said = self.once(line, *expected, wait=wait)
        if re.search(r"copied \d", said):
            raise OSError(f"'{line}' says that it copied: {said[-900:]!r}")

    def plug(self, one, named=None):
        """Puts in the stick `one`, waits until it is served and, by its name `named`, listed."""
        b = self.b
        served = len(b.lines(FULL_NVME_SERVED))
        b.monitor.command(f"device_add usb-storage,id={one},drive={one},bus=usb.0,port=1,removable=on")
        self.held = one
        b.until(FULL_NVME_SERVED, served + 1)
        time.sleep(3.5)
        b.idle()
        if named:
            self.listed(named)

    def unplug(self):
        b = self.b
        gone = len(b.lines(USB_GONE))
        b.monitor.command(f"device_del {self.held}")
        b.until(USB_GONE, gone + 1)
        time.sleep(1)
        b.idle()

    def listed(self, named, *files, wait=90):
        """The stick is read again: by itself, some time after a failure."""
        end = time.monotonic() + wait
        while True:
            said = self.b.ended(self.b.start(f"files {named}:"))
            if all(said_in(f, said) for f in ("KEEP.TXT", *files)):
                return said
            if time.monotonic() > end:
                raise OSError(f"{named} is not read again: {said[-600:]!r}")
            time.sleep(2)

    def keyboard(self, word):
        """The USB keyboard types a command, which is carried out."""
        b = self.b
        mark = len(b.output())
        b.type_text(f"write typed.txt {word}\n")
        b.wait(lambda: said_in(f"wrote {len(word) + 1} bytes", b.output()[mark:]), "what the keyboard typed")
        b.idle()


def run_full_save(machine, name, log, timeout):
    """One boot of `full-save` (docs/design-stick-write.md 5) on a virtio disk. Every stick's whole image is compared
    with what it was before it was put in."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    os.makedirs(OUT, exist_ok=True)
    disk = os.path.join(OUT, name + "-disk.img")
    virtio = ("disk", disk, "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on")
    what = name.removeprefix("x86-full-save").lstrip("-") or "works"
    script = {"works": save_works, "refused": save_refused, "pull": save_pulled, "two": save_beside, "many": save_many,
              "crash": save_crashes}[what]
    # Of each stick: its disk, its name, what QEMU is told of it, or how many KiB of writes it takes in a second.
    sticks = {}
    unmarked_files = {path: data for path, data in usb_files().items() if path != "NACRE.RPT"}
    if what == "works":
        sticks["good"] = (*save_stick("Good", 0x600D0001), "")
    elif what == "refused":
        sticks["plain"] = (*save_stick("Plain", 0x600D0002, taken=unmarked_files), "")
        esp = usb_volume(usb_files(), label=b"Boot", serial=0x600D0003)
        sticks["efi"] = (stick_disk(esp, kind=0xEF), volume_name("BOOT", esp), "")
        # The same beside a data partition, both marked: two FAT32 volumes, and neither is served.
        beside = usb_volume(usb_files(), label=b"Beside", serial=0x600D000A)
        sticks["two"] = (usb_disk(beside), volume_name("BESIDE", beside), "")
        sticks["locked"] = (*save_stick("Locked", 0x600D0004), ",read-only=on")
        sticks["dirty"] = (*save_stick("Dirty", 0x600D0005, dirty=True), "")
        sticks["full"] = (*save_stick("Full", 0x600D0006, leave=100), "")
    elif what == "two":
        sticks["mine"] = (*save_stick("Mine", 0x600D000B), "")
        sticks["other"] = (*save_stick("Other", 0x600D000C, taken=dict(usb_files(), **{"OTHER.TXT": b"another stick\n"})), "")
    elif what == "many":
        sticks["good"] = (*save_stick("Good", 0x600D0020), "")
        # Room for one file of 4 MiB, not for two.
        sticks["full"] = (*save_stick("Full", 0x600D0021, leave=12000), "")
        sticks["late"] = (*save_stick("Late", 0x600D0022), 512)
        # Some 55 s for 4 MiB: two leave time to begin a third, and three none for a fourth.
        sticks["slow"] = (*save_stick("Slow", 0x600D0023), 80)
    elif what == "pull":
        sticks["early"] = (*save_stick("Early", 0x600D0007), "")
        sticks["late"] = (*save_stick("Late", 0x600D0008), 512)
        # Two of one identity, as a clone is; both marked.
        sticks["mine"] = (*save_stick("Twin", 0x600D0009), "")
        sticks["other"] = (*save_stick("Twin", 0x600D0009, taken=dict(usb_files(), **{"OTHER.TXT": b"another stick\n"})), "")
    else:
        for n, one in enumerate(SAVE_CRASHES):
            sticks[one] = (*save_stick(one[:8], 0x600D0010 + n), "")
    paths = {one: os.path.join(OUT, f"stick-{name}-{one}.img") for one in sticks}
    command = list(machine["command"])
    for one, (data, _, more) in sticks.items():
        with open(paths[one], "wb") as f:
            f.write(data)
        if isinstance(more, int):
            command += ["-object", f"throttle-group,id=slow{one},x-bps-write={more << 10}",
                        "-blockdev", f"driver=file,node-name={one}file,filename={paths[one]}",
                        "-blockdev", f"driver=throttle,node-name={one},throttle-group=slow{one},file={one}file"]
        else:
            command += ["-blockdev", f"driver=file,node-name={one},filename={paths[one]}{more}"]
    problems, said, wanted = [], "", {one: ({}, None) for one in sticks}

    def boot(b):
        # The stick's name is in what is waited for.
        b.unnamed = False
        s = SaveBoot(b, sticks)
        for file, data in SAVE_FILES.items():
            b.answered(f"copy VOLUME-0000:{file.upper()}.BIN {file}", f"copied {len(data)} bytes")
        if what in ("works", "many"):
            b.answered("copy VOLUME-0000:STARTCHK check", "copied ")
        s.held = "main"
        s.unplug()
        script(s, wanted)
        s.keyboard("the end")
        text = b.whole()
        faults = [int(n) for n in re.findall(r"(\d+) DMA faults", text)]
        if machine["kernel"] == "fullsave" and any(faults):
            problems.append(f"DMA faults: {faults}")
        problems.extend(check_places(text, SAVE_PLACES, SHELL_FREE))
        low = [int(n) for n in re.findall(r"root: usb: \d+ slots are free, (\d+) at the least", text)]
        if not low or min(low) < SAVE_USBROOT_PLACES:
            problems.append(f"the USB supervisor's fewest free places: {low}, wanted {SAVE_USBROOT_PLACES} or more")

    try:
        with open(disk, "wb") as f:
            f.write(virtio_gpt())
        more_files = {f"{file.upper()}.BIN": data for file, data in SAVE_FILES.items()}
        if what in ("works", "many"):
            more_files["STARTCHK"] = startcheck_elf()
        try:
            said = full_nvme_boot(dict(machine, command=command), name, log, timeout, machine["kernel"], [virtio], boot,
                                  more_files=more_files)
        except OSError as error:
            problems.append(str(error))
            said = log_text(log)
        if PANIC.search(said):
            problems.append(f"saw '{PANIC.search(said).group(0)}'")
        problems += host_check(disk)
        for one, (saved, broken) in wanted.items():
            problems += save_held(sticks[one][0], usb_read_file(paths[one]), saved, f"{name}-{one}", broken)
    finally:
        for path in paths.values():
            with contextlib.suppress(FileNotFoundError):
                os.remove(path)
    os.remove(disk)
    return said, problems


def save_works(s, wanted):
    b, called = s.b, s.sticks["good"][1]
    saved = wanted["good"][0]
    s.plug("good", called)
    s.keyboard("before")
    # Refused before the reader makes way.
    s.refused(f"copy odd {called}:DOCS/ODD.BIN", "to the top folder of a stick alone")
    s.refused(f'copy odd "{called}:a long name.bin"', "at most 8 letters and digits")
    s.refused(f"copy five {called}:FIVE.BIN", "larger than 4 MiB")
    s.refused(f"copy nothing {called}:NOTHING.BIN", "no such file")
    s.refused(f"copy {called}:KEEP.TXT {called}:KEPT.TXT", "a file of a stick is not copied to a stick")
    s.refused(f"write {called}:NEW.TXT words", "takes new files alone")
    s.refused(f"remove {called}:KEEP.TXT", "takes new files alone")
    s.refused(f"run --write {called}:DOCS /check exit 0", "is read-only for programs")
    if b.lines(SAVE_AWAY):
        raise OSError("the reader made way for a save that was refused")
    # A folder a program holds is not taken from it.
    b.start(f"run --read {called}:DOCS /check wait")
    b.until(r"startcheck: waiting$")
    taken = len(b.lines(r"console taken back: \d+ is still running$"))
    b.serial("\x1d")
    number = b.until(r"console taken back: (\d+) is still running$", taken + 1)[-1]
    b.idle()
    s.refused(f"copy odd {called}:HELD.BIN", "a program holds folders of this stick")
    s.once("access", f"/vol/{called}/DOCS")
    s.once(f"end {number}")
    b.idle()

    def save(file, name):
        said = s.once(f"copy {file} {called}:{name}", f"copied {len(SAVE_FILES[file])} bytes", f"to {called}:{name}", wait=180)
        saved[name] = SAVE_FILES[file]
        if not said_in(f"writing to {called}: leave the stick in", said):
            raise OSError(f"it was not said that the stick is written: {said[-600:]!r}")

    save("odd", "ODD.BIN")
    s.listed(called, "ODD.BIN", wait=0)
    s.once(f"copy {called}:ODD.BIN odd-back", f"copied {len(SAVE_FILES['odd'])} bytes")
    # The most there may be, with keys typed while it is on its way: they are carried out after it.
    mark = len(b.output())
    away = len(b.lines(SAVE_AWAY))
    b.serial(f"copy four {called}:FOUR.BIN\r")
    b.until(SAVE_AWAY, away + 1)
    b.type_text("write typed.txt meanwhile\n")
    b.wait(lambda: said_in("wrote 10 bytes", b.output()[mark:]), "what was typed during the save")
    b.idle()
    if not said_in(f"copied {4 << 20} bytes", b.output()[mark:]):
        raise OSError(f"FOUR.BIN was not saved: {b.output()[mark:][-900:]!r}")
    saved["FOUR.BIN"] = SAVE_FILES["four"]
    save("none", "NONE.BIN")
    # Taken: by a file, by a folder, and by what was just saved.
    for name in ("KEEP.TXT", "DOCS", "ODD.BIN"):
        s.refused(f"copy odd {called}:{name}", "that name is taken on the stick", wait=120)
    # Ctrl-C before anything is sent.
    away = len(b.lines(SAVE_AWAY))
    mark = len(b.output())
    line = f"copy four {called}:STOPPED.BIN"
    b.serial(line + "\r")
    b.until(SAVE_AWAY, away + 1)
    b.serial("\x03")
    s.finish(line, mark, ["interrupted; nothing was written to the stick"], 120)
    s.listed(called, "ODD.BIN", "FOUR.BIN", "NONE.BIN")
    save("odd", "LAST.BIN")
    # Ctrl-C while a save waits for the driver's limit of resets, which is so after two at the most.
    for n in range(3):
        away, line = len(b.lines(SAVE_AWAY)), f"copy none {called}:W{n}.BIN"
        mark = len(b.output())
        b.serial(line + "\r")
        b.wait(lambda: said_in("was just saved to: waiting up to a minute", b.output()[mark:]) or said_in("copied 0 bytes", b.output()[mark:]),
               f"'{line}' to wait or to end")
        if said_in("was just saved to", b.output()[mark:]):
            time.sleep(1)
            b.serial("\x03")
            said = s.finish(line, mark, ["interrupted; nothing was written to the stick"], 10)
            break
        prompt_after(b.output, b.wait, b.serial, mark, line)
        saved[f"W{n}.BIN"] = b""
    else:
        raise OSError("three saves in a row, and none waited")
    if said_in("too many saves", said) or len(b.lines(SAVE_AWAY)) != away:
        raise OSError(f"Ctrl-C while a save waited: {said[-600:]!r}")
    s.once(f"copy {called}:FOUR.BIN four-back", f"copied {4 << 20} bytes", wait=120)
    s.once(f"show {called}:KEEP.TXT", "somebody's file")
    # More of them than the port may list the stick for: refused in time, and the stick is still there and read.
    for n in range(9):
        away, line = len(b.lines(SAVE_AWAY)), f"copy none {called}:N{n}.BIN"
        mark = len(b.output())
        b.serial(line + "\r")
        b.wait(lambda: said_in("copied 0 bytes", b.output()[mark:]) or said_in("too many saves in a short time: try again in ", b.output()[mark:]),
               f"the end of '{line}'")
        prompt_after(b.output, b.wait, b.serial, mark, line)
        if not said_in("copied 0 bytes", b.output()[mark:]):
            break
        saved[f"N{n}.BIN"] = b""
    else:
        raise OSError("no save was refused as one too many")
    if len(b.lines(SAVE_AWAY)) != away or not re.search(r"try again in \d+ minutes?", b.output()[mark:]):
        raise OSError(f"a save too many: {b.output()[mark:][-600:]!r}")
    s.listed(called, "LAST.BIN")
    s.unplug()
    s.plug("good", called)
    if not b.lines(SAVE_BACK):
        raise OSError("the root task does not say that the stick is read again")


def save_beside(s, wanted):
    """The stick that is saved to is reset, and out of the list for a moment: the other one, which waits, does not take
    its place."""
    b, (mine, other) = s.b, (s.sticks[one][1] for one in ("mine", "other"))
    s.plug("mine", mine)
    b.monitor.command("device_add usb-storage,id=other,drive=other,bus=usb.0,port=3,removable=on")
    time.sleep(5)
    b.idle()
    third = FULL_NVME_SERVED.replace("port 1", "port 3")
    for n in range(3):
        s.once(f"copy odd {mine}:ODD{n}.BIN", f"copied {len(SAVE_FILES['odd'])} bytes", f"to {mine}:ODD{n}.BIN", wait=180)
        wanted["mine"][0][f"ODD{n}.BIN"] = SAVE_FILES["odd"]
        s.listed(mine, f"ODD{n}.BIN", wait=0)
    if b.lines(third):
        raise OSError("the other stick was served while the first was there")
    # It waited all the time, and has its turn now.
    s.unplug()
    b.until(third)
    s.held = "other"
    s.listed(other, "OTHER.TXT")


def save_many(s, wanted):
    """Several files with one `copy`, in one change of readers."""
    b, called = s.b, {one: s.sticks[one][1] for one in s.sticks}
    four, odd = SAVE_FILES["four"], SAVE_FILES["odd"]
    b.answered("folder out", "")
    for source, copy in (("odd", "out/odd"), ("odd", "new"), ("four", "again"), ("four", "third"), ("four", "last"), ("odd", "out/gone"),
                         ("odd", "out/later")):
        b.answered(f"copy {source} {copy}", "copied ")

    def many(one, files, *expected, wait=200, copied=(), left=()):
        """`copy` of `files` to the stick `one`: says which are on it and which not, or that all are."""
        name = called[one]
        away = len(b.lines(SAVE_AWAY))
        line = f"copy {' '.join(files)} {name}:"
        said = s.once(line, *expected, wait=wait)
        ended(name, line, said, copied, left)
        return len(b.lines(SAVE_AWAY)) - away

    def ended(name, line, said, copied, left):
        # The files named, not the lines: one that the log cut is written again whole.
        named = set(re.findall(rf"copied \d+ bytes from \S+ to {name}:(\w+)", said))
        if named != {file.upper() for file in copied}:
            raise OSError(f"'{line}' says that {sorted(named)} are copied, not {copied}: {said[-900:]!r}")
        for what, files in (("copied to", copied if left else ()), ("not copied to", left)):
            if files and not said_in(f"{what} {name}: {' '.join(file.upper() for file in files)}", said):
                raise OSError(f"'{line}' does not end with what was {what} the stick: {said[-900:]!r}")

    good = called["good"]
    s.plug("good", good)
    # Said before the reader makes way.
    switched = [
        many("good", ["odd", "out/odd"], "odd and out/odd would both be ODD on the stick"),
        many("good", ["odd", "nothing"], "nothing: no such file", left=["odd", "nothing"]),
        many("good", ["odd", "five"], "five: the file is larger than 4 MiB", left=["odd", "five"]),
        many("good", ["odd", f"{good}:KEEP.TXT"], "a file of a stick is not copied to a stick"),
        many("good", ["odd"] * 17, "at most 16 files are copied to a stick at once"),
    ]
    s.refused(f"copy odd none {good}:NEW.BIN", "several files keep their names")
    s.refused("copy odd none out/", "several files at once go to a USB stick alone")
    if any(switched) or b.lines(SAVE_AWAY):
        raise OSError(f"the reader made way for a save that was refused: {switched}")
    if (n := many("good", ["odd", "none", "four"], f"copied {len(four)} bytes", copied=["odd", "none", "four"])) != 1:
        raise OSError(f"the reader made way {n} times for one copy of three files")
    wanted["good"][0].update({"ODD": odd, "NONE": b"", "FOUR": four})
    if not all(said_in(f"{good}: {n} more to write: leave the stick in", b.output()) for n in (2, 1)):
        raise OSError("it was not said after each file that the stick is to stay in")
    s.listed(good, "ODD", "NONE", "FOUR", wait=0)
    s.once(f"copy {good}:FOUR third", f"copied {len(four)} bytes", wait=120)
    many("good", ["new", "odd"], f"{good}:ODD: that name is taken on the stick", left=["new", "odd"])
    s.listed(good)
    s.keyboard("good")
    s.unplug()

    s.plug("full", called["full"])
    many("full", ["four", "again"], "the stick is full", left=["four", "again"])
    s.listed(called["full"])
    s.unplug()

    # Ctrl-C while the first is written: it gets there, and the second is not begun.
    late = called["late"]
    s.plug("late", late)
    writing = rf"writing to {late}: leave the stick in$"
    mark, line = len(b.output()), f"copy four new {late}:"
    b.serial(line + "\r")
    b.until(writing)
    b.serial("\x03")
    ended(late, line, s.finish(line, mark, ["interrupted", "not copied to"], 120), ["four"], ["new"])
    s.listed(late, "FOUR")
    # Pulled while the second is written.
    mark, line = len(b.output()), f"copy again third new {late}:"
    gone = len(b.lines(USB_GONE))
    b.serial(line + "\r")
    b.wait(lambda: said_in(f"to {late}:AGAIN", b.output()[mark:]), "the first of three to be copied")
    time.sleep(4)
    b.monitor.command("device_del late")
    b.until(USB_GONE, gone + 1)
    prompt_after(b.output, b.wait, b.serial, mark, line)
    said = b.output()[mark:]
    unsure = said_in("NOT CONFIRMED: THIRD may be there or not", said)
    print(f"the second file was {'being written' if unsure else 'not begun'} when the stick was pulled")
    ended(late, line, said, ["again"], ["new"] if unsure else ["third", "new"])
    wanted["late"] = ({"FOUR": four, "AGAIN": four}, ("THIRD", four))
    b.idle()
    s.keyboard("late")

    # The time for all of them is over before the fourth.
    slow = called["slow"]
    s.plug("slow", slow)
    many("slow", ["four", "again", "third", "last"], "no time is left", wait=400, copied=["four", "again", "third"], left=["last"])
    wanted["slow"][0].update({"FOUR": four, "AGAIN": four, "THIRD": four})
    s.listed(slow, "FOUR", "AGAIN", "THIRD")

    # A program changes the second, or removes it, while the first is written.
    for first, second, why in (("last", "out/later", "it was changed after the copy had begun"), ("long", "out/gone", "no such file")):
        if first == "long":
            # A name that is new on the stick; the pool has no room for more files as large.
            b.answered("rename last long", "")
        b.start(f"run --write /out /check change 30 {second[4:]}")
        b.until(rf"startcheck: changing {second[4:]} later$")
        taken = len(b.lines(r"console taken back: \d+ is still running$"))
        b.serial("\x1d")
        b.until(r"console taken back: (\d+) is still running$", taken + 1)
        b.idle()
        line = f"copy {first} {second} {slow}:"
        said = s.once(line, f"{second}: {why}", "not copied to", wait=200)
        ended(slow, line, said, [first], [second[4:]])
        wanted["slow"][0][first.upper()] = four
        s.listed(slow, first.upper())


def save_refused(s, wanted):
    for one, why in (("plain", "make an empty file of that name in its top folder"), ("efi", None), ("two", None),
                     ("locked", "the stick takes no writes"), ("dirty", "needs a check on another computer"),
                     ("full", "the stick is full")):
        called = s.sticks[one][1]
        s.plug(one, called if why else None)
        if one == "plain":
            s.refused(f"copy odd {called}:NEW.BIN", "it has no NACRE.RPT", why)
        elif not why:
            s.refused(f"copy odd {called}:NEW.BIN", f"there is no volume {called}")
        else:
            s.refused(f"copy {'four' if one == 'full' else 'odd'} {called}:NEW.BIN", why, wait=180)
        if why:
            s.listed(called)
        s.keyboard(one)
        s.unplug()


def save_pulled(s, wanted):
    b = s.b

    def pulled(one, pattern, after, put=None):
        """The stick `one` is pulled `after` seconds after `pattern` is said in a save to it; `put` takes its place."""
        called = s.sticks[one][1]
        s.plug(one, called)
        seen, gone, mark = len(b.lines(pattern)), len(b.lines(USB_GONE)), len(b.output())
        line = f"copy four {called}:FOUR.BIN"
        b.serial(line + "\r")
        b.until(pattern, seen + 1)
        time.sleep(after)
        b.monitor.command(f"device_del {one}")
        if put:
            b.monitor.command(f"device_add usb-storage,id={put},drive={put},bus=usb.0,port=1,removable=on")
            s.held = put
        b.until(USB_GONE, gone + 1)
        prompt_after(b.output, b.wait, b.serial, mark, line)
        said = b.output()[mark:]
        if re.search(r"copied \d", said) or not said_in(f"{called}: ", said.split("\n", 1)[-1]):
            raise OSError(f"a save to a stick that was pulled ended with {said[-900:]!r}")
        b.idle()
        s.keyboard(f"after {one}")
        return said

    pulled("early", SAVE_AWAY, 0)
    said = pulled("late", r"writing to \S+: leave the stick in$", 2)
    wanted["late"] = ({}, ("FOUR.BIN", SAVE_FILES["four"]))
    if not said_in("NOT CONFIRMED", said):
        raise OSError(f"pulled while it was written: {said[-900:]!r}")
    pulled("mine", SAVE_AWAY, 0, put="other")
    # The other one is read, and was not written: nor is it now, without being asked for again.
    s.listed(s.sticks["other"][1], "OTHER.TXT")
    s.refused(f"show {s.sticks['other'][1]}:FOUR.BIN", "not found on the stick")


# What `usbput` does for a file of this name (user/src/bin/usbput.rs): what is said then, and whether a write was asked for.
SAVE_CRASHES = {
    "ENDPUT": (r"usbput: ending, as the test asks$", False),
    "ENDWR": (r"usbput: ending, as the test asks$", True),
    "KILLDSK": (r"usbput: asking for usbdisk to be ended, as the test asks$", True),
    "KILLHC": (r"usbput: asking for xhci to be ended, as the test asks$", True),
    "HANGWR": (r"usbput: hanging, as the test asks$", True),
}


def save_crashes(s, wanted):
    b = s.b
    for one, (pattern, writes) in SAVE_CRASHES.items():
        called = s.sticks[one][1]
        s.plug(one, called)
        seen, types, mark = len(b.lines(pattern)), len(b.lines(KBD_TYPES)), len(b.output())
        line = f"copy four {called}:{one}.T"
        b.serial(line + "\r")
        b.until(pattern, seen + 1)
        if writes:
            wanted[one] = ({}, (f"{one}.T", SAVE_FILES["four"]))
        end = time.monotonic() + SAVE_HUNG_S
        b.wait(lambda: said_in("NOT CONFIRMED" if writes else f"{called}: ", b.output()[mark:].split("\n", 1)[-1])
               or time.monotonic() > end, f"the end of '{line}'")
        if one == "KILLHC":
            b.until(KBD_TYPES, types + 1)
        prompt_after(b.output, b.wait, b.serial, mark, line)
        said = b.output()[mark:]
        if re.search(r"copied \d", said) or writes != said_in("NOT CONFIRMED", said):
            raise OSError(f"'{line}' ended with {said[-900:]!r}")
        s.keyboard(one.lower())
        # Read again by itself, and by nothing that writes.
        s.listed(called)
        s.unplug()


def pool_differs_tree(found, wanted):
    """As `pool_differs`, where a folder is None."""
    return [f"{path}: " + ("not there" if path not in found else "should not be there" if path not in wanted
                           else "is not what was wanted")
            for path in sorted(found.keys() | wanted.keys())
            if path not in found or path not in wanted or found[path] != wanted[path]]


def full_machines():
    """The lines of `full` (docs/design-one-kernel.md stages 3 to 5)."""
    return [
        full_net_machine("virtio-net"),
        full_net_machine("igb"),
        tls_machine("tls"),
        tls_machine("noseed"),
        tls_machine("noclock"),
        tls_machine("crash"),
        tls_machine("hostile"),
        tls_machine("speed"),
        tls_machine("history"),
        tls_machine("redirect"),
        time_machine(),
        full_cards_machine(),
        full_usbnet_machine("", "no card: DHCP and fetches over the USB network adapter, compared on the host"),
        full_usbnet_machine("card", "usb-net= leaves a network card alone; without it the card is used and the adapter is not bound"),
        full_usbnet_machine("pull", "the adapter plugged late, pulled under a fetch and put back six times, then one with another MAC"),
        full_usbnet_machine("kill", "usbnet, net and xhci ended under a fetch; usbnet ended until its port is off", "fullcrash"),
        full_usbnet_machine("hub", "the adapter behind a hub beside keyboard and stick; the hub pulled and put back"),
        full_usbnet_machine("ends", "usbroot ends, then xhci; netroot ends; USB is given up", "fullcrash"),
        full_usbnet_machine("reader", "an empty card reader, the adapter, a keyboard and a card"),
        full_usbnet_machine("lost", "usbroot held in the bind: the offer is not received, the next one works", "fullcrash"),
        full_usbnet_machine("macs", "seven changes of MAC: the network still works"),
        full_usbnet_machine("off", "the port off and then a new connection; net given up, and back on a replug", "fullcrash"),
        full_usbnet_machine("thrice", "net given up three times: twice back on a replug, the third for the boot", "fullcrash"),
        full_usbnet_machine("dma", "DMA faults turn off the stick's port, then the adapter's, then the keyboard's", "fullcrash"),
        full_usbnet_machine("seed", "no seeded generator: net is given up for that, the adapter is not blamed"),
        full_usbnet_machine("said", "usb-net= that cannot be meant: the card is used and the log says why"),
        usb_keyboard_machine("x86-usb-kbd", "full",
                             "a USB keyboard types at the shell of `full`, beside disk and network; unnamed ones do "
                             "not; pulled and put back; test options have no effect"),
        usb_keyboard_hub_machine("a keyboard behind a hub, named by its path, pulled with and without the hub"),
        usb_keyboard_machine("x86-usb-kbd-kill", "fullcrash",
                             "usbkbd ended, hung and ended until its port is off; xhci given up while files and "
                             "network go on"),
        usb_keyboard_machine("x86-usb-root-ends", "fullcrash",
                             "the USB supervisor ends; the keyboard, disk, files, network and serial shell go on",
                             ends=True),
        full_console_machine(),
        full_stick_machine("x86-full-stick", "full",
                           "`stick` lists sticks that are plugged and pulled: odd and hostile names, NTFS and a boot "
                           "stick that make way, Ctrl-C and a pull in the middle; nothing is written"),
        full_stick_machine("x86-full-stick-kill", "fullcrash",
                           "usbread and usbdisk ended while the shell lists; the next command works"),
        full_stick_hub_machine("x86-full-stick-hub",
                               "a hub's port turned off for its stick stays off across a restart of xhci, beside a "
                               "keyboard on the hub; what is put there later is not turned off"),
        full_copy_machine("x86-full-copy", "full",
                          "`copy` from a stick: small, empty, 5 MiB, over a file, a blank in a name, after a fetch; "
                          "Ctrl-C, a pull, a bad sector, a full disk: the old file is whole and no part is left; the "
                          "host reads the disk and compares"),
        full_copy_machine("x86-full-copy-kill", "fullcrash",
                          "usbread, usbdisk, xhci and the file service each ended in the middle of a copy"),
        full_copy_machine("x86-full-copy-slow", "full",
                          "a flush of the disk takes 4 s after a copy is interrupted, and under a durable change",
                          slow=True),
        full_faults_machine(),
        full_faults_machine(usbnet=True),
        *full_stick_boot_machines(),
        *full_nvme_machines(),
        *full_off_machines(),
        *full_save_machines(),
        full_folders_machine(),
        full_versions_machine(),
        full_volumes_machine(),
        full_volumes_paths_machine(),
        full_volumes_alias_machine(),
        full_volumes_copy_machine(),
        full_volumes_run_machine(),
    ]


def shell_restart_machine(case):
    """`shell_net_machine` on the `full-crash` kernel: `net` or `vnet` is
    made to fault under the shell (docs/design-net-supervisor.md section 7)."""
    machine = shell_net_machine()
    command = [a.replace(nvme_file(STICK, "full"), nvme_file(STICK, "fullcrash")) for a in machine["command"]]
    assert command != machine["command"]
    name, note = {
        "net": ("x86-full-net-restart", "`net` faults at the shell's prompt and under a fetch, and is restarted"),
        "vnet": ("x86-full-vnet-restart", "`vnet` faults at the shell's prompt and under a fetch, and is restarted"),
        "giveup": ("x86-full-net-giveup", "`net` faults six times and is given up on; files go on"),
    }[case]
    return dict(machine, name=name, command=command, kernel="fullcrash", runner=run_shell_restart, case=case,
                note=note)


def run_shell_restart(machine, name, log, timeout):
    """One boot of `shell_restart_machine`."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    case = machine["case"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    random_bytes = random.Random(11).randbytes
    old, one, two, slow = random_bytes(3_000), random_bytes(5_000), random_bytes(7_000), random_bytes(30_000)
    ok = b"HTTP/1.1 200 OK\r\n"

    def sized(body):
        return ok + b"Content-Length: %d\r\n\r\n" % len(body) + body

    sent = [0]

    def trickle():
        yield ok + b"Content-Length: %d\r\n\r\n" % len(slow)
        for at in range(0, len(slow), 1000):
            time.sleep(0.5)
            sent[0] += 1
            yield slow[at:at + 1000]

    web = Web({"/old": sized(old), "/one": sized(one), "/two": sized(two), "/slow": trickle})
    at = f"http://10.0.2.2:{web.port}"
    problems = []
    who = "vnet" if case == "vnet" else "net"

    def said(text):
        return log_text(log).count(text)

    def until(text, count):
        return ([], ("wait", lambda: said(text) >= count))

    def restarted(instance):
        steps = [until(f"root: {who} restarted (instance {instance},", 1)]
        # A new `vnet` is joined. For a new `net` nothing is waited for: it asks
        # for its address again, and the shell's command waits for that.
        if who == "vnet":
            steps.append(until("root: net rewired", instance))
        return steps

    def crash(seconds):
        return [([], f"lookup crash-{who}-{seconds}.test\r"), (["there is no such name", "> "], None)]

    script = [
        (["nacre shell; type help", "> "], "ping 10.0.2.2\r"),
        (["4 of 4 answered", "> "], f"fetch {at}/old target\r"),
        (["fetched 3000 bytes", "> "], None),
    ]
    wanted = {}
    if case == "giveup":
        for instance in range(1, 6):
            script += crash(1) + restarted(instance)
        # The last one comes under a ping: its session is lost, and there is
        # no next instance to say so of.
        script += crash(2) + [
            ([], "ping 10.0.2.2\r"),
            until("root: net given up after 5 restarts", 1),
            (["the network is gone", "> "], "ping 10.0.2.2\r"), (["the network is gone", "> "], f"fetch {at}/one one\r"),
            (["the network is gone", "> "], "write note still here\r"),
            (["> "], "show note\r"),
            (["still here", "> "], "files\r"),
            (["  note  ", "  target  3000 bytes", "> "], None),
        ]
        wanted = {"target": old, "note": b"still here\n"}
    else:
        # At an idle prompt.
        script += crash(1) + restarted(1) + [
            ([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], f"fetch {at}/one one\r"),
            (["fetched 5000 bytes", "> "], None),
        ]
        # Under a ping, which takes some seconds.
        lost = "the network service was restarted; the command did not finish"
        at_fault = {}

        def fault(number):
            """Waits for fault `number`, and notes when it came."""
            def came():
                if said(f"{who}: TEST BUILD: faulting now") < number:
                    return False
                at_fault.setdefault(number, time.monotonic())
                return True
            return ([], ("wait", came))

        def soon(number):
            """Right after the message: within `LOST_S` of the fault."""
            def check():
                took = time.monotonic() - at_fault[number]
                if took > LOST_S:
                    problems.append(f"the shell noticed fault {number} only after {took:.1f} s")
                return True
            return ([], ("wait", check))

        if case == "net":
            # Two seconds to type the command and open its session before the
            # fault; the ping itself takes three.
            script += crash(2) + [
                ([], "ping 10.0.2.2\r"), fault(2), ([lost, "> "], None), soon(2),
            ] + restarted(2) + [([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], None)]
        # Under a fetch: the fault is asked for first, and comes while the
        # server is still sending.
        number = 3 if case == "net" else 2
        faults = []
        script += crash(6) + [
            ([], f"fetch {at}/slow target\r"),
            ([], ("wait", lambda: sent[0] >= 2)),
            ([], ("wait", lambda: faults.append(said(f"{who}: TEST BUILD: faulting now")) or True)),
            fault(number),
        ]
        if case == "net":
            script += [([lost, "> "], None), soon(number)]
        else:
            script += [(["fetched 30000 bytes", "> "], None)]
        script += restarted(number) + [
            ([], f"fetch {at}/two two\r"), (["fetched 7000 bytes", "> "], "files\r"),
            (["  one  5000 bytes", "  two  7000 bytes", "> "], None),
        ]
        wanted = {"target": slow if case == "vnet" else old, "one": one, "two": two}
    text = ""
    try:
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
    finally:
        web.close()
    problems += [problem] if problem else []
    if case != "giveup" and faults != [2 if case == "net" else 1]:
        problems.append(f"the second fault did not land under the fetch ({faults})")
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    problems += [f"saw '{wrong}'" for wrong in ("WRONG", "  .incoming-", "root: files restarted", "storage driver")
                 if wrong in text]
    # Never the other message. Looked for as it is written: `find` also takes
    # a string with others in the middle, and one message holds the other so.
    other = "the network service was restarted" if case == "giveup" else "the network is gone"
    if other in text:
        problems.append(f"saw '{other}'")
    if text.count("net: a ring longer than claimed was refused") != 1:
        problems.append("the first `net` did not have a ring longer than claimed refused")
    restarts = {"net": 3, "vnet": 2, "giveup": 5}[case]
    # The doorbell of a session says that its instance is gone.
    if case == "net" and text.count("net client: TEST BUILD: the doorbell answers Gone") < 2:
        problems.append("a lost session's doorbell did not answer Gone")
    if case == "vnet" and "the doorbell answers" in text:
        problems.append("a session was taken for lost under a restart of `vnet`")
    count = len(re.findall(r"root: (net|vnet) restarted \(instance", text))
    if count != restarts:
        problems.append(f"{count} restarts, not {restarts}")
    free = re.findall(r"root: netroot has (\d+) slots free", text)
    if len(free) != restarts or len(set(free)) != 1:
        problems.append(f"netroot's free slots after the restarts: {free}")
    # What was asked of the server, once each: nothing is sent again by the shell.
    paths = sorted(r.split()[1].decode() for r in web.asked)
    expected = {"net": ["/old", "/one", "/slow", "/two"], "vnet": ["/old", "/one", "/slow", "/two"],
                "giveup": ["/old"]}[case]
    if paths != sorted(expected):
        problems.append(f"the server was asked for {paths}, not {sorted(expected)}")
    if len(crash_marks(machine["kernel"])) != len(CRASH_MARKS):
        problems.append("the test image lacks the marks the check of the other image looks for")
    problems += check_memory(text, machine["ram"]) + host_check(disk)
    for path, body in wanted.items():
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, path, body)]
    if case == "net":
        more, found = run_no_address(machine, command, log + ".quiet", timeout)
        text += "\n===== no DHCP server =====\n" + more
        problems += found
    os.remove(disk)
    return text, problems


def run_no_address(machine, command, log, timeout):
    """A boot of `command` on a network where nothing answers, and then with the
    link taken down: what the shell says without an address, and how soon."""
    at = command.index("-netdev") + 1
    command = command[:at] + ["hubport,id=n0,hubid=0"] + command[at + 1:]
    problems, started = [], []

    def timed(typed, said, least, most):
        def check():
            took = time.monotonic() - started[-1]
            if not least <= took <= most:
                problems.append(f"without an address, '{said}' took {took:.1f} s")
            return True
        return [([], ("wait", lambda: started.append(time.monotonic()) or True)), ([], typed + "\r"),
                ([said, "> "], None), ([], ("wait", check))]

    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(command + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            monitor = Monitor(path, process)
            script = [(["nacre shell; type help", "> "], None)]
            # A URL that cannot be fetched, with no address to wait for.
            script += timed("fetch ftp://10.0.2.2/ target", "not a URL this understands", 0, NO_WAIT_S)
            # There is none: the wait is there.
            script += timed("network", "this machine has no address yet", 9, 15)
            script += [([], ("wait", lambda: monitor.command("set_link n0 off") or True)),
                       (["net: link down"], None)]
            script += timed("ping 10.0.2.2", "the network cable is out", 0, NO_WAIT_S)
            problem = type_script(process, log, timeout, script=script)
        except OSError as error:
            problem = f"the monitor failed: {error}"
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    os.remove(log)
    problems += [f"without an address: {problem}"] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    return text, problems + check_memory(text, machine["ram"])


def run_shell_net(machine, name, log, timeout):
    """One boot of `shell_net_machine`, ended by killing QEMU as soon as the
    last file is there, and the host's look at the disk."""
    if not slirp_present():
        return "", ["this QEMU has no user network (-netdev user, libslirp)"]
    disk = os.path.join(OUT, name + "-disk.img")
    command = on_disk(machine, disk)
    with open(disk, "wb") as f:
        f.write(virtio_gpt())
    random_bytes = random.Random(7).randbytes
    # More than one transaction of the file service's, and of an odd length.
    large, plain, last = random_bytes(1_300_001), random_bytes(70_000), random_bytes(5_000)
    ok = b"HTTP/1.1 200 OK\r\n"

    def sized(body):
        return ok + b"Content-Length: %d\r\n\r\n" % len(body) + body

    def endless(piece):
        def pieces():
            yield ok
            while True:
                yield piece
        return pieces

    def silent():
        yield ok + b"Content-Length: 10\r\n\r\nfive?"
        time.sleep(40)

    web = Web({
        "/large": sized(large), "/plain": ok + b"\r\n" + plain, "/last": sized(last), "/empty": sized(b""),
        "/escape": sized(b"\x1b[2J\x1b]0;mine\x07 seen\n"),
        "/short": ok + b"Content-Length: 9000\r\n\r\n" + bytes(4000),
        "/chunked": ok + b"Transfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n",
        "/two": ok + b"Content-Length: 3\r\nContent-Length: 4\r\n\r\nabcd",
        "/moved": b"HTTP/1.1 302 Found\r\nLocation: http://10.0.2.2/\r\n\r\n",
        "/along": b"HTTP/1.1 301 Moved\r\nLocation: /there/it-is\r\n\r\n",
        "/nowhere": b"HTTP/1.1 302 Found\r\nLocation: /\x1b[2J\r\n\r\n",
        "/secure": b"HTTP/1.1 308 Moved\r\nLocation: https://10.0.2.2:1/there\r\n\r\n",
        "/noise": random_bytes(3000).replace(b"\n", b"") + b"\n",
        "/head": endless(b"X-More: of it\r\n" * 50), "/claims": ok + b"Content-Length: 99999999999\r\n\r\nx",
        "/endless": lambda: (p for p in [ok + b"\r\n", *[bytes(1 << 16)] * 300]), "/silent": silent,
    })
    at = f"http://10.0.2.2:{web.port}"
    refusals = [
        ("/nothere", "the server answered with status 404"), ("/moved", "the server answered with status 302; it points to an address without https, which is not followed"),
        ("/along", f"the server answered with status 301; it points to {at}/there/it-is, which is not followed: type it to fetch it"),
        ("/nowhere", "the server answered with status 302: it has moved, and redirects are not followed"),
        ("/secure", "the server answered with status 308; it points to https://10.0.2.2:1/there, which is not followed: type it to fetch it"),
        ("/short", "the connection ended before all of it came"), ("/chunked", "the server sent it in a form that was not asked for"),
        ("/two", "the server's answer makes no sense"), ("/noise", "the server's answer makes no sense"),
        ("/head", "the server's answer does not come to the point"), ("/claims", "it is larger than 16 MiB"),
        ("/endless", "it is larger than 16 MiB"),
    ]
    def files_ready():
        """The shell's prompt does not wait for its file service, whose last
        line at the start would land in the middle of the help text."""
        return re.search(r"files: opened a pool [^\n]* sessions at most", log_text(log))

    script = [
        (["nacre shell; type help", "> "], ("wait", files_ready)),
        ([], "help\r"),
        (["fetch <url> <file>", "> "], None),
    ]
    # The address comes from DHCP, a moment after the prompt.
    script += [([], "ping 10.0.2.2\r"), (["4 of 4 answered", "> "], "network\r")]
    script += [
        (["address 10.0.2.15/24", "router 10.0.2.2", "name server 10.0.2.3", "> "], "lookup a..b\r"),
        (["that is not a name or an address", "> "], "ping no such\r"),
        (["too many arguments", "> "], f"fetch {at}/large large\r"),
        (["fetched 1300001 bytes", "> "], f"fetch {at}/plain target\r"),
        (["fetched 70000 bytes", "> "], f"fetch {at}/empty empty\r"),
        (["fetched 0 bytes", "> "], f"fetch {at}/escape escape\r"),
        (["fetched 19 bytes", "> "], "show escape\r"),
        (["\\x1b[2J\\x1b]0;mine\\x07 seen", "> "], "fetch https://10.0.2.2:1/ target\r"),
        (["fetch: https://10.0.2.2:1/ refused: the server refused the connection", "> "], "fetch http://10.0.2.2:1/ target\r"),
        (["the server refused the connection", "> "], None),
    ]
    for path, said in refusals:
        # Over a file that is there, which stays as it is.
        script += [([], f"fetch {at}{path} target\r"), ([said, "> "], None)]
    script += [
        ([], f"fetch {at}/silent target\r"),
        # Ctrl-C ends one that hangs.
        (["\n"], None), ([], ("wait", lambda: any(b" /silent " in r for r in web.asked))), ([], "\x03"),
        (["interrupted", "> "], "show large\r"),
        # As many lines as this has take a minute to print.
        (["\\x"], "\x03"), (["interrupted", "> "], "files\r"),
        (["  empty  0 bytes", "  escape  19 bytes", "  large  1300001 bytes", "  target  70000 bytes", "> "], "run demo\r"),
        (["demo: type a line: "], "x\r"),
        (["demo: you typed: x", "> "], f"fetch {at}/last large\r"),
        (["fetched 5000 bytes", "> "], f"fetch {at}/last .incoming-x\r"),
        (["are for files on their way", "> "], None),
    ]
    text, problems = "", []
    try:
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                problem = type_script(process, log, timeout, script=script)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
    finally:
        web.close()
    problems += [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    problems += [f"saw '{wrong}'" for wrong in ("WRONG", "  .incoming-") if wrong in text]
    with_card, without = machine["places"]
    problems += check_places(text, *with_card)
    problems += check_memory(text, machine["ram"]) + host_check(disk)
    for path, wanted in (("target", plain), ("large", last), ("empty", b"")):
        problems += [f"on the host: {p[:200]}" for p in host_reads(disk, path, wanted)]
    if not all(r.startswith(b"GET /") and b" HTTP/1.0\r\nHost: 10.0.2.2:" in r for r in web.asked):
        problems.append("a request is not what it should be")
    # The same disk without a network card: files as before, and no wait.
    bare = command[:command.index("-netdev")] + ["-net", "none"] + command[command.index("-netdev") + 4:]
    with open(log + ".bare", "wb") as out:
        process = subprocess.Popen(bare, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log + ".bare", timeout, script=[
                (["root: no network: ", "nacre shell; type help", "> "], "ping 10.0.2.2\r"),
                (["there is no network", "> "], "show escape\r"),
                (["mine\\x07 seen", "> "], None),
            ])
        finally:
            process.kill()
            process.wait()
    more = log_text(log + ".bare")
    os.remove(log + ".bare")
    found = check_places(more, *without) + check_memory(more, machine["ram"])
    problems += [f"without a card: {p}" for p in ([problem] if problem else []) + found]
    os.remove(disk)
    return text + "\n===== without a card =====\n" + more, problems


# docs/design-usb.md stage U8: `usbfat`, the write build of the USB stack, on a
# virtio-blk disk until `usbdisk` exists. The stick is an MBR disk this script
# makes: an EFI system partition that also has NACRE.RPT, which is never to be
# written, and a FAT32 volume with other files on it. What is on it after a
# boot is read by the code below, which shares nothing with the `fat` crate.
USBFAT_TARGET = os.path.join(ROOT, "target", "usbfat")
USBFAT_KERNEL = os.path.join(USBFAT_TARGET, X86_TARGET, "debug", "kernel.efi")
USBFAT_STICK = os.path.join(OUT, "usbfat-stick.img")
# What only the write build holds: the program's name, and the file that
# allows a write. `make_stick` refuses any other kernel that holds either.
USB_WRITE_MARKS = (b"usbfat", b"NACRE.RPT")
# Root's report (`user/src/bin/root/usbreport.rs`).
USB_REPORT = b"".join(b"line %05d of the report of this boot.\r\n" % n for n in range(5000))
USB_CLUSTERS = 66000
USB_FIRST = 2048


def build_usbfat():
    subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", X86_TARGET,
                    "--features", "usb-write", "--target-dir", USBFAT_TARGET], cwd=ROOT, check=True)


def usb_volume(files, dirty=False, leave=None, serial=0, label=None):
    """A FAT32 volume of one sector to a cluster holding `files` in its root
    (`name`: bytes, or a dict for a directory of files). `leave`: how many
    clusters are free, the rest taken by FILL.BIN. `serial`: the volume's
    serial number. A base of over 8 characters gets long-name entries, as
    does a name given with its short one: (long, the 11 bytes). `label`: the
    volume's label, at most 11 bytes, in the root and the boot sector."""
    reserved = 32
    fat_sectors = -(-(USB_CLUSTERS + 2) * 4 // SECTOR)
    sectors = reserved + 2 * fat_sectors + USB_CLUSTERS
    fat = [0] * (fat_sectors * SECTOR // 4)
    fat[0], fat[1] = 0x0FFFFFF8, 0x0FFFFFFF
    data = bytearray(USB_CLUSTERS * SECTOR)
    free = [2]

    def take(content, clusters=None):
        count = clusters or -(-len(content) // SECTOR)
        first = free[0]
        for i in range(count):
            fat[first + i] = first + i + 1 if i + 1 < count else 0x0FFFFFFF
        data[(first - 2) * SECTOR:(first - 2) * SECTOR + len(content)] = content
        free[0] += count
        return first if count else 0

    def entry(name, attr, cluster, size):
        given = None
        if isinstance(name, tuple):
            name, given = name
        base, _, ext = name.partition(".") if name.strip(".") else (name, "", "")
        short = given.encode() if given else base.ljust(8).encode() + ext.ljust(3).encode()
        long = b""
        if given or len(base) > 8:
            if not given:
                short = base[:6].encode() + b"~1" + ext.ljust(3).encode()
            total = 0
            for byte in short:
                total = (((total & 1) << 7) + (total >> 1) + byte) & 0xFF
            units = [*name.encode("utf-16-le"), 0, 0] if len(name) % 13 else [*name.encode("utf-16-le")]
            units += [0xFF] * (-len(units) % 26)
            for n in range(len(units) // 26, 0, -1):
                part = bytes(units[(n - 1) * 26:n * 26])
                long += struct.pack("<B10sBBB12sH4s", n | (0x40 if n * 26 == len(units) else 0), part[:10], 0x0F,
                                    0, total, part[10:22], 0, part[22:])
        return long + struct.pack("<11sBBBHHHHHHHI", short, attr, 0, 0, 0x6000, 0x5A21, 0x5A21, cluster >> 16,
                                  0x6000, 0x5A21, cluster & 0xFFFF, size)

    def directory(here, parent, held, clusters=1):
        out = b"" if here == 2 else entry(".", 0x10, here, 0) + entry("..", 0x10, 0 if parent == 2 else parent, 0)
        if here == 2 and label is not None:
            out = struct.pack("<11sB20x", label.ljust(11), 0x08)
        for name, content in held.items():
            if isinstance(content, dict):
                # Contiguous clusters: the entries, long names' among them,
                # and the dot entries.
                slots = sum(len(entry(held_name, 0, 0, 0)) // 32 for held_name in content)
                size = -(-(slots + 2) * 32 // SECTOR)
                cluster = take(b"", size)
                directory(cluster, here, content, size)
                out += entry(name, 0x10, cluster, 0)
            else:
                out += entry(name, 0x20, take(content), len(content))
        assert len(out) <= clusters * SECTOR, "a directory that does not fit its clusters"
        data[(here - 2) * SECTOR:(here - 2) * SECTOR + len(out)] = out

    take(b"", 1)
    if leave is not None:
        room = USB_CLUSTERS - leave - len(files) - 8
        files = dict(files, **{"FILL.BIN": b"\xa5" * (room * SECTOR)})
    directory(2, 0, files)
    if dirty:
        fat[1] &= ~0x08000000
    boot = bytearray(SECTOR)
    boot[0:3] = b"\xeb\x58\x90"
    boot[3:11] = b"NACRE   "
    struct.pack_into("<HBHBHHBHHHII", boot, 11, SECTOR, 1, reserved, 2, 0, 0, 0xF8, 0, 32, 64, USB_FIRST, sectors)
    struct.pack_into("<IHHIHH", boot, 36, fat_sectors, 0, 0, 2, 1, 6)
    boot[66] = 0x29
    struct.pack_into("<I", boot, 67, serial)
    boot[71:82] = (label or b"NO NAME").ljust(11)
    boot[82:90] = b"FAT32   "
    boot[510:512] = b"\x55\xaa"
    info = bytearray(SECTOR)
    struct.pack_into("<I", info, 0, 0x41615252)
    used = free[0] - 2
    struct.pack_into("<III", info, 484, 0x61417272, USB_CLUSTERS - used, free[0])
    info[510:512] = b"\x55\xaa"
    volume = bytearray(reserved * SECTOR)
    for at, sector in ((0, boot), (1, info), (6, boot), (7, info)):
        volume[at * SECTOR:(at + 1) * SECTOR] = sector
    table = struct.pack(f"<{len(fat)}I", *fat)
    return bytes(volume) + table + table + bytes(data)


def usb_files(taken=False):
    files = {"NACRE.RPT": b"", "KEEP.TXT": b"somebody's file\n" * 100, "PHOTO.JPG": bytes(range(256)) * 41,
             "DOCS": {"NOTE.TXT": b"a note\n"}, "EMPTY.DAT": b""}
    if taken:
        files["BENCH.TXT"] = b"an older report\n"
    return files


def usb_disk(volume):
    """An MBR disk: an EFI system partition with NACRE.RPT, then `volume`."""
    decoy = usb_volume({"NACRE.RPT": b"", "BOOT.TXT": b"a computer boots from this\n"})
    disk = bytearray(USB_FIRST * SECTOR)
    at = USB_FIRST
    for i, (kind, part) in enumerate(((0xEF, decoy), (0x0C, volume))):
        struct.pack_into("<B3sB3sII", disk, 446 + 16 * i, 0, b"\0\0\0", kind, b"\0\0\0", at, len(part) // SECTOR)
        at += len(part) // SECTOR
    disk[510:512] = b"\x55\xaa"
    return bytes(disk) + decoy + volume


def usb_parts(disk):
    """What is before the data partition, and the data partition: the second
    of the MBR's, or the only one."""
    at = (struct.unpack_from("<I", disk, 446 + 16 + 8)[0] or struct.unpack_from("<I", disk, 446 + 8)[0]) * SECTOR
    return disk[:at], disk[at:]


def usb_read(volume):
    """What is on the volume: each path's 32-byte entry and bytes, whether it
    is marked dirty, and what is wrong with the volume apart from that."""
    reserved = struct.unpack_from("<H", volume, 14)[0]
    fat_sectors = struct.unpack_from("<I", volume, 36)[0]
    start = (reserved + 2 * fat_sectors) * SECTOR
    fats = [volume[(reserved + n * fat_sectors) * SECTOR:(reserved + (n + 1) * fat_sectors) * SECTOR] for n in (0, 1)]
    fat = struct.unpack(f"<{len(fats[0]) // 4}I", fats[0])
    files, seen, wrong = {}, set(), []

    def chain(cluster):
        out = []
        while 2 <= cluster < USB_CLUSTERS + 2:
            if cluster in seen:
                wrong.append(f"cluster {cluster} is in two chains or a loop")
                return out
            seen.add(cluster)
            out.append(cluster)
            cluster = fat[cluster] & 0x0FFFFFFF
        if cluster < 0x0FFFFFF8:
            wrong.append(f"a chain ends in {cluster:#x}")
        return out

    def content(cluster):
        return b"".join(volume[start + (c - 2) * SECTOR:start + (c - 1) * SECTOR] for c in chain(cluster))

    def walk(cluster, path):
        held = content(cluster)
        for at in range(0, len(held), 32):
            raw = held[at:at + 32]
            if raw[0] == 0:
                break
            # Deleted, a dot entry, or a part of a long name (only the
            # firmware writes those here).
            if raw[0] in (0xE5, 0x2E) or raw[11] == 0x0F:
                continue
            name = raw[:8].decode("ascii", "replace").rstrip()
            ext = raw[8:11].decode("ascii", "replace").rstrip()
            full = path + name + ("." + ext if ext else "")
            first = struct.unpack_from("<H", raw, 20)[0] << 16 | struct.unpack_from("<H", raw, 26)[0]
            size = struct.unpack_from("<I", raw, 28)[0]
            if full in files:
                wrong.append(f"two entries named {full}")
            if raw[11] & 0x10:
                files[full + "/"] = (raw, b"")
                walk(first, full + "/")
            else:
                data = content(first) if first else b""
                if -(-size // SECTOR) != len(data) // SECTOR:
                    wrong.append(f"{full}: {size} bytes in {len(data) // SECTOR} clusters")
                files[full] = (raw, data[:size])

    walk(2, "")
    lost = sum(1 for c in range(2, USB_CLUSTERS + 2) if fat[c] and c not in seen)
    if lost:
        wrong.append(f"{lost} clusters belong to no file")
    if fats[0] != fats[1]:
        wrong.append("the two FATs differ")
    free = struct.unpack_from("<I", volume, SECTOR + 488)[0]
    if free != USB_CLUSTERS - sum(1 for c in range(2, USB_CLUSTERS + 2) if fat[c]):
        wrong.append(f"FSInfo says {free} clusters are free")
    return files, fat[1] & 0x0C000000 != 0x0C000000, wrong


def usb_kept(found, after, taken, label):
    """`after` differs from `found`, the disk as `usbfat` got it, only where a
    new file is written: nothing outside the data partition; in it, FSInfo,
    the FATs' entries for clusters that were free, the root directory, and the
    data of the clusters `taken` (those of them that were free)."""
    (outside, old), (now, new) = usb_parts(found), usb_parts(after)
    problems = [] if now == outside and len(new) == len(old) else \
        [f"{label}: the disk changed outside the data partition"]
    reserved = struct.unpack_from("<H", old, 14)[0]
    fat_sectors = struct.unpack_from("<I", old, 36)[0]
    fat = struct.unpack_from(f"<{USB_CLUSTERS + 2}I", old, reserved * SECTOR)
    for n in range(reserved):
        if n != 1 and new[n * SECTOR:(n + 1) * SECTOR] != old[n * SECTOR:(n + 1) * SECTOR]:
            problems.append(f"{label}: reserved sector {n} changed")
    for copy in (0, 1):
        held = struct.unpack_from(f"<{USB_CLUSTERS + 2}I", new, (reserved + copy * fat_sectors) * SECTOR)
        used = [c for c in range(USB_CLUSTERS + 2) if c != 1 and fat[c] and held[c] != fat[c]]
        if used:
            problems.append(f"{label}: FAT {copy}: entries of used clusters changed: {used[:4]}")
    start = (reserved + 2 * fat_sectors) * SECTOR
    changed = [c for c in range(3, USB_CLUSTERS + 2) if (fat[c] or c not in taken)
               and new[start + (c - 2) * SECTOR:start + (c - 1) * SECTOR]
               != old[start + (c - 2) * SECTOR:start + (c - 1) * SECTOR]]
    if changed:
        problems.append(f"{label}: {len(changed)} clusters the report did not take changed: {changed[:4]}")
    return problems


def usb_chain(volume, name):
    """The clusters of the root file `name`."""
    files, *_ = usb_read(volume)
    if name not in files:
        return set()
    raw = files[name][0]
    reserved = struct.unpack_from("<H", volume, 14)[0]
    cluster = struct.unpack_from("<H", raw, 20)[0] << 16 | struct.unpack_from("<H", raw, 26)[0]
    taken = set()
    while 2 <= cluster < USB_CLUSTERS + 2 and cluster not in taken:
        taken.add(cluster)
        cluster = struct.unpack_from("<I", volume, reserved * SECTOR + 4 * cluster)[0] & 0x0FFFFFFF
    return taken


def fsck_volume(volume, name):
    """The host's checker's opinion of the volume, as a file; none where the
    host has no checker."""
    tool = shutil.which("fsck_msdos") or shutil.which("fsck.fat")
    if not tool:
        return []
    path = os.path.join(OUT, name + "-volume.img")
    with open(path, "wb") as f:
        f.write(volume)
    got = subprocess.run([tool, "-n", path], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120)
    os.remove(path)
    if got.returncode != 0:
        return [f"{os.path.basename(tool)} -n: {got.returncode}: {(got.stdout + got.stderr).strip()[-300:]}"]
    return []


def usb_command(machine, disk):
    command = list(machine["command"])
    at = command.index("-device", command.index("intel-iommu,intremap=on"))
    return command[:at] + ["-drive", f"if=none,id=disk,format=raw,file={disk}"] + command[at:]


def usb_read_file(path):
    with open(path, "rb") as f:
        return f.read()


def usb_prepare(name):
    """The boot stick, with the write build, and the check that the marks the
    other kernels are refused for are there to be found."""
    make_stick(USBFAT_KERNEL, USBFAT_STICK)
    with open(USBFAT_KERNEL, "rb") as f:
        image = f.read()
    return [f"the write build lacks the mark {m}" for m in USB_WRITE_MARKS if m not in image]


def usb_boot(machine, name, log, timeout, image, flushes=True):
    """One boot on the disk `image`: what was said, the disk as `usbfat` got
    it (read when it says it is ready, after all the firmware writes there) and
    the disk afterwards. `flushes`: whether the disk has a cache to flush."""
    disk = os.path.join(OUT, name + "-disk.img")
    with open(disk, "wb") as f:
        f.write(image)
    command = usb_command(machine, disk)
    if not flushes:
        command = [a + ",cache=writethrough" if a.startswith("if=none,id=disk,")
                   else a + ",config-wce=off" if a.startswith("virtio-blk-pci,drive=disk") else a for a in command]
    found = None
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            start = time.monotonic()
            while time.monotonic() - start < timeout and process.poll() is None:
                time.sleep(0.01)
                said = log_text(log)
                if found is None and "usbfat: ready" in said:
                    held = usb_read_file(disk)
                    # Only good if nothing was being written yet.
                    found = held if "usbfat: writing" not in log_text(log) else b""
                # A test that went wrong leaves programs serving: do not wait.
                if "all programs done" in said or "WRONG" in said or PANIC.search(said):
                    time.sleep(0.5)
                    break
        finally:
            process.kill()
            process.wait()
    return log_text(log), found, usb_read_file(disk)


def usb_said(text, lines):
    problems = [f"missing: {line}" for line in lines if not re.search("^" + re.escape(line), text, re.MULTILINE)]
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    if "WRONG" in text:
        problems.append("saw " + text[text.index("WRONG"):].splitlines()[0])
    return problems


def usb_saved(before, found, after, name, label):
    """The volume holds the report as `name`, every other entry and file as
    before, and nothing else was written."""
    if not found:
        return [f"{label}: the disk was not read before the report was written"]
    problems = usb_kept(found, after, usb_chain(usb_parts(after)[1], name), label)
    old, *_ = usb_read(usb_parts(before)[1])
    new, dirty, wrong = usb_read(usb_parts(after)[1])
    problems += [f"{label}: {w}" for w in wrong]
    if dirty:
        problems.append(f"{label}: the volume is left dirty")
    if name not in new:
        return problems + [f"{label}: no file {name} on the volume"]
    if new[name][1] != USB_REPORT:
        problems.append(f"{label}: {name} is not the report ({len(new[name][1])} bytes)")
    others = {path: held for path, held in new.items() if path != name}
    if others != old:
        changed = sorted(path for path in set(others) | set(old) if others.get(path) != old.get(path))
        problems.append(f"{label}: entries or bytes other than the report's changed: {changed}")
    return problems + [f"{label}: {p}" for p in fsck_volume(usb_parts(after)[1], label)]


USB_DONE = ("root: the report test is done", "all programs done")


def run_usb_report(machine, name, log, timeout):
    problems = usb_prepare(name)
    before = usb_disk(usb_volume(usb_files()))
    text, found, after = usb_boot(machine, name, log, timeout, before)
    size = len(USB_REPORT)
    problems += usb_said(text, USB_DONE + (
        "sender: ending half way through a report",
        "root: report not saved: another report is being written",
        "usbfat: a report whose sender ended was given up: no file",
        "root: report not saved: the report holds characters other than plain text",
        f"usbfat: writing BENCH.TXT, {size} bytes",
        f"usbfat: saved BENCH.TXT, {size} bytes, read back and the same",
        f"root: report saved as BENCH.TXT, {size} bytes",
    ))
    return text, problems + usb_saved(before, found, after, "BENCH.TXT", name)


def run_usb_refused(machine, name, log, timeout):
    problems = usb_prepare(name)
    unmarked = {k: v for k, v in usb_files().items() if k != "NACRE.RPT"}
    cases = (
        # Only the EFI system partition has the marker.
        ("unmarked", usb_volume(unmarked), True, "this is a boot stick: use another"),
        ("dirty", usb_volume(usb_files(), dirty=True), True, "this stick needs a check on another computer"),
        ("full", usb_volume(usb_files(), leave=100), True, "the stick is full"),
        ("no flush", usb_volume(usb_files()), False, "this stick cannot confirm that data is stored"),
    )
    said = ""
    for case, volume, flushes, why in cases:
        before = usb_disk(volume)
        text, found, after = usb_boot(machine, name, log, timeout, before, flushes)
        said += f"--- {case}\n{text}"
        problems += [f"{case}: {p}" for p in usb_said(text, USB_DONE + (f"root: report not saved: {why}",))]
        if "report saved" in text or "usbfat: saved" in text:
            problems.append(f"{case}: something was said to be saved")
        if not found or after != found or usb_parts(after)[1] != usb_parts(before)[1]:
            problems.append(f"{case}: the disk changed")
    before = usb_disk(usb_volume(usb_files(taken=True)))
    text, found, after = usb_boot(machine, name, log, timeout, before)
    said += f"--- taken\n{text}"
    problems += usb_said(text, USB_DONE + (f"root: report saved as BENCH1.TXT, {len(USB_REPORT)} bytes",))
    return said, problems + usb_saved(before, found, after, "BENCH1.TXT", "taken")


# The disk is held to USB_IOPS writes a second from the moment `usbfat` is
# ready (not before: the firmware writes its variables there), so that each
# state of the volume during the write lasts long enough to be seen in the
# image file and QEMU to be killed in it.
USB_IOPS = 8


def usb_cut_points(before):
    """Where QEMU is killed: a name, what the report must then be, and whether
    the data partition of the image (read while QEMU runs) has got there."""
    at = len(usb_parts(before)[0])
    volume = usb_parts(before)[1]
    fat = 32 * SECTOR
    fat_bytes = struct.unpack_from("<I", volume, 36)[0] * SECTOR
    data = fat + 2 * fat_bytes
    first = struct.unpack_from("<I", volume, SECTOR + 492)[0]

    def held(offset, length):
        return lambda f, text: os.pread(f.fileno(), length, at + offset)

    cluster = held(data + (first - 2) * SECTOR, SECTOR)
    link = held(fat + 4 * first, 4)
    root = held(data, SECTOR)
    return (
        ("data on the disk", "absent", lambda *a: cluster(*a) == USB_REPORT[:SECTOR]),
        ("the chain in the FAT", "absent", lambda *a: link(*a) != bytes(4)),
        ("the entry in the directory", "whole", lambda *a: b"BENCH   TXT" in root(*a)),
    )


def run_usb_cut(machine, name, log, timeout):
    """QEMU killed while the report is written: the file is absent before the
    directory has it and whole after, and every other file as it was. The
    volume may be left dirty, with clusters of no file."""
    problems = usb_prepare(name)
    before = usb_disk(usb_volume(usb_files()))
    old, *_ = usb_read(usb_parts(before)[1])
    disk = os.path.join(OUT, name + "-disk.img")
    said, states = "", []
    for point, expected, there in usb_cut_points(before):
        with open(disk, "wb") as f:
            f.write(before)
        found = None
        with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
            path = os.path.join(sockets, "monitor")
            command = usb_command(machine, disk) + ["-monitor", f"unix:{path},server=on,wait=off"]
            process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
            try:
                monitor = Monitor(path, process)
                start = time.monotonic()
                throttled = False
                with open(disk, "rb") as image:
                    while True:
                        text = log_text(log)
                        if not throttled and "usbfat: ready" in text:
                            found = usb_read_file(disk)
                            if "usbfat: writing" in log_text(log):
                                found = None
                            monitor.command(f"block_set_io_throttle disk 0 0 0 0 0 {USB_IOPS}")
                            throttled = True
                        if "usbfat: writing BENCH.TXT" in text and there(image, text):
                            break
                        if time.monotonic() - start >= timeout or process.poll() is not None \
                                or "all programs done" in text:
                            problems.append(f"never reached the cut with {point}")
                            break
                        time.sleep(0.005)
            finally:
                process.kill()
                process.wait()
        text = log_text(log)
        said += f"--- cut with {point}\n{text}"
        with open(disk, "rb") as f:
            after = f.read()
        label = f"cut with {point}"
        if found:
            # Not yet in the FAT, the report's clusters are the ones it is to
            # take: from the first free one on.
            first = struct.unpack_from("<I", usb_parts(found)[1], SECTOR + 492)[0]
            problems += usb_kept(found, after, set(range(first, first - (-len(USB_REPORT) // SECTOR))), label)
        else:
            problems.append(f"{label}: the disk was not read before the report was written")
        new, dirty, wrong = usb_read(usb_parts(after)[1])
        report = new.pop("BENCH.TXT", None)
        if new != old:
            problems.append(f"{label}: entries or bytes other than the report's changed")
        if report and report[1] != USB_REPORT:
            problems.append(f"{label}: a part of the report is in the file")
        if (report is None) != (expected == "absent"):
            problems.append(f"{label}: the report is {'absent' if report is None else 'there'}")
        if "usbfat: saved" in text and (not report or dirty or wrong):
            problems.append(f"{label}: said to be saved, but the volume is not whole")
        # Only what a cut may leave.
        for w in wrong:
            if not ("belong to no file" in w or "FATs differ" in w or "FSInfo" in w):
                problems.append(f"{label}: {w}")
        if not dirty and wrong:
            problems.append(f"{label}: a volume marked clean has: {wrong}")
        state = f"{'dirty' if dirty else 'clean'}, {'the file whole' if report else 'no file'}"
        states.append(f"{point}: {state}")
        said += f"{label}: {state}\n"
    machine["bench_note"] = "; ".join(states)
    return said, problems


def usbfat_machine(name, note, runner):
    machine = x86(
        name,
        1,
        devices=(
            "intel-iommu,intremap=on",
            "virtio-blk-pci,drive=disk,addr=0x11,disable-legacy=on,iommu_platform=on",
        ),
        note=note,
    )
    command = [a.replace(f"file={STICK}", f"file={USBFAT_STICK}") for a in machine["command"]]
    assert command != machine["command"]
    return dict(machine, command=command, variants=False, usbfat=True, runner=runner)


def usbfat_machines():
    return [
        usbfat_machine("x86-usbfat-report", "a report written to a FAT32 volume, checked from outside",
                    run_usb_report),
        usbfat_machine("x86-usbfat-refused", "no NACRE.RPT, a dirty volume, a full one, a disk that cannot flush, the name taken",
                    run_usb_refused),
        usbfat_machine("x86-usbfat-cut", "QEMU killed while the report is written", run_usb_cut),
    ]


def scale_machines():
    return [scale_machine(m) for m in (
        x86("x86-usb-q35-8", 8, memory="512M"),
        arm("arm-virt-8-gicv3", 8, gic=3, memory="512M"),
        arm("arm-hvf-8", 8, gic=3, cpu="host", accel="hvf", memory="512M"),
    )]


def check_scale(text, cores):
    problems = []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    for line in (f"{cores} cores running", "scale: done", "all programs done"):
        if line not in text:
            problems.append(f"missing '{line}'")
    if "WRONG" in text:
        problems.append("saw 'WRONG'")
    return problems


def shell_machine(machine):
    """The same machine booting the kernel with the shell."""
    command = machine["command"]
    for path in (ARM_IMAGE, ARM_IMAGE_RELEASE, STICK, STICK_RELEASE):
        command = [a.replace(path, shell_file(path)) for a in command]
    return dict(machine, name=machine["name"] + "-shell", command=command, shell=True,
                note="types at the shell")


def known_answer_machines(everything):
    """`run tls` in the kernel with the shell, on each architecture (docs/design-tls.md 8, 10): the known answers of the TLS
    client's cryptography, run by the program that will do the handshakes, on a machine where no handshake is made. x86-64 has the
    CPU that has no AES or carry-less multiply (the default model) and AArch64 the one that has them, and the portable code of
    the program is what both run."""
    pick = {m["name"]: m for m in everything}
    return [dict(shell_machine(pick[source]), name=name, runner=run_known_answers, shell=False,
                 note=f"`run tls` in the kernel with the shell: the known answers of the TLS client's cryptography")
            for name, source in (("x86-shell-tls-answers", "x86-usb-q35-4"), ("arm-shell-tls-answers", "arm-virt-4"))]


def run_known_answers(machine, name, log, timeout):
    with open(log, "wb") as out:
        process = subprocess.Popen(machine["command"], stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            problem = type_script(process, log, timeout, script=[
                (["nacre shell; type help", "> "], "run tls\r"),
                (["tls: known answers: ", "all as published", "> "], None),
            ])
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    problems = [problem] if problem else []
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    problems += [f"saw '{wrong}'" for wrong in ("WRONG",) if wrong in text]
    return text, problems + check_memory(text, machine["ram"])


# What is typed into the serial port, each after what it waits for has been
# printed since the last thing typed. `cargo arm-shell` shows the same by hand.
SCRIPT = [
    (["nacre shell; type help", "> "], "help\r"),
    (["run <name>  start a program", "stats       counters", "> "], "list\r"),
    (["programs:", "  demo", "  hog", "running:", "> "], "run demo\r"),
    (["started 1", "demo: type a line: "], "hello there\r"),
    (["demo: you typed: hello there", "> "], "run hog\r"),
    # Ctrl-C is the program's, which ignores it; Ctrl-] takes the terminal.
    (["hog: I will not let go"], "\x03"),
    (["^C"], "\x1d"),
    (["console taken back: 2 is still running", "> "], "list\r"),
    (["  2 hog", "> "], "end 2\r"),
    (["ended 2", "> "], "run spinner\r"),
    # The spinner may be done before the key; either way the prompt comes back.
    (["started 3", "> "], "run clock\r"),
    (["clock: timed out after", "> "], "frobnicate\r"),
    (["unknown command; try help", "> "], "abandoned\x03"),
    (["> "], "run demo\r"),
    (["demo: type a line: "], "\x03"),
    (["demo: interrupted", "> "], "stats\r"),
    (["programs: 5 started, 5 ended, 0 refused", "console take-backs: ",
      "resets", "> "], "run crash\r"),
    # The shell is its handler: it says what happened and ends it.
    (["shell: 6 crash crashed: write of 0x4000dead0000", "> "], "run hog\r"),
]
# Programs that stay use up the shell's budget: seven fit, the eighth is
# refused, and the shell carries on.
for number in range(7, 14):
    SCRIPT += [
        (["hog: I will not let go"], "\x1d"),
        ([f"console taken back: {number} is still running", "> "], "run hog\r"),
    ]
SCRIPT += [(["no room to start it", "> "], None)]


KEYS = {" ": "spc", "\r": "ret", "\x03": "ctrl-c", "\x1d": "ctrl-bracket_right",
        "\x08": "backspace", "-": "minus", "_": "shift-minus"}


def key_of(character):
    """The name the QEMU monitor gives the keys that type `character`."""
    if character in KEYS:
        return KEYS[character]
    if character.isupper():
        return "shift-" + character.lower()
    return character


class Monitor:
    """QEMU's monitor on a socket: keys, and pictures of the screen."""

    def __init__(self, path, process):
        self.path = path
        self.socket = socket.socket(socket.AF_UNIX)
        for _ in range(200):
            try:
                self.socket.connect(path)
                break
            except OSError:
                if process.poll() is not None:
                    raise
                time.sleep(0.05)
        self.socket.settimeout(10)
        self.answer()

    def answer(self):
        text = b""
        while not text.endswith(b"(qemu) "):
            got = self.socket.recv(4096)
            if not got:
                break
            text += got
        return text.decode("utf-8", "replace")

    def command(self, line):
        self.socket.sendall(line.encode() + b"\n")
        return self.answer()

    def config(self, at, offset):
        """A register of the configuration space of the function at `at`
        (bus, device, function), read from outside the guest through the
        ports 0xcf8 and 0xcfc. The guest uses the memory window."""
        bus, device, function = at
        self.command(f"o /w 0xcf8 {0x80000000 | bus << 16 | device << 11 | function << 8 | offset:#x}")
        answer = self.command("i /w 0xcfc")
        found = re.search(r"= (0x[0-9a-f]+)", answer)
        if not found:
            raise OSError(f"the monitor gave no register: {answer!r}")
        return int(found.group(1), 16)

    def configure(self, at, offset, value):
        bus, device, function = at
        self.command(f"o /w 0xcf8 {0x80000000 | bus << 16 | device << 11 | function << 8 | offset:#x}")
        self.command(f"o /w 0xcfc {value:#x}")

    def type(self, text):
        for character in text:
            self.key(key_of(character))

    def key(self, name):
        self.command(f"sendkey {name} 10")
        # Released before the next goes down, and no more than the keyboard's
        # small buffer waiting on a slow machine.
        time.sleep(0.04)

    def picture(self):
        """The screen now, as a PPM picture."""
        dump = self.path + ".ppm"
        self.command(f"screendump {dump}")
        with open(dump, "rb") as f:
            picture = f.read()
        os.remove(dump)
        return picture

    def screen(self):
        """What `read_screen` makes of the screen now."""
        return read_screen(self.picture())


def load_font():
    """The kernel's glyphs, as cells of 8 by 16 dots, to their characters."""
    with open(os.path.join(ROOT, "font", "src", "lib.rs")) as f:
        table = f.read().split("pub const FONT", 1)[1].split("\n];", 1)[0]
    glyphs = {}
    for number, row in enumerate(re.findall(r"\[(0x.*?)\], //", table)):
        # Bit 7 is the leftmost dot there; bit x is column x here.
        cell = tuple(int(f"{int(b, 16):08b}"[::-1], 2) for b in row.split(","))
        glyphs.setdefault(cell, chr(32 + number))
    assert len(glyphs) == 95
    return glyphs


def read_screen(picture, console_too=True):
    """(console, kernel strip, console inks, kernel inks) of a PPM picture
    (docs/terminal.md): the text of each, read with the font, and the colours
    (red, green, blue) its characters are drawn in. A cell is two colours, and
    either may be the character's: the cursor and `inverse` swap them."""
    header = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255\s", picture)
    width, height = int(header.group(1)), int(header.group(2))
    pixels = picture[header.end():]
    glyphs = load_font()
    scale = min(max(width // 960, 1), 4)
    cell_width, cell_height = 8 * scale, 16 * scale
    strip = 4 + 5 * cell_height

    def line(top, inks):
        text = ""
        for column in range(width // cell_width):
            dots = []
            for y in range(16):
                at = ((top + y * scale + scale // 2) * width + column * cell_width + scale // 2) * 3
                dots.append([bytes(pixels[at + x * scale * 3:at + x * scale * 3 + 3]) for x in range(8)])
            first = dots[0][0]
            cell = tuple(sum(1 << x for x in range(8) if row[x] != first) for row in dots)
            other = next((c for row in dots for c in row if c != first), None)
            if cell in glyphs:
                character, ink = glyphs[cell], other
            else:
                character, ink = glyphs.get(tuple(d ^ 0xff for d in cell), "?"), first
            if character != " " and ink:
                inks.add(tuple(ink))
            text += character
        return text.rstrip()

    inks, kernel_inks = set(), set()
    rows = (height - strip) // cell_height if console_too else 0
    console = [line(row * cell_height, inks) for row in range(rows)]
    kernel = [line(height - strip + 4 + row * cell_height, kernel_inks) for row in range(5)]
    return "\n".join(console).rstrip(), "\n".join(kernel).rstrip(), inks, kernel_inks


# Typed at a PC with no serial port, each with what the screen then shows.
SCREEN_SCRIPT = [
    (None, ["nacre shell; type help\n>"]),
    ("help\r", ["stats       counters"]),
    # Backspace, on the screen too.
    ("lisx\x08t\r", ["> list\nprograms:"]),
    # Since 6.0 what a program says goes to its own terminal, not to the log.
    ("run demo\r", ["started 1\ndemo: at code ", "demo: type a line:"]),
    ("Hello There\r", ["demo: you typed: Hello There"]),
    ("run demo\r", ["started 2\ndemo: at code ", "demo: type a line:"]),
    (["caps_lock"], []),
    ("ab-1", []),
    (["caps_lock"], []),
    ("c\r", ["demo: you typed: AB-1c"]),
    ("run hog\r", ["hog: I will not let go"]),
    ("\x03", ["^C"]),
    ("\x1d", ["console taken back: 3 is still running"]),
    ("end 3\r", ["ended 3"]),
    # Enough to scroll, several times over.
    ("help\r", []),
    ("help\r", []),
    ("help\r", []),
    ("help\r", []),
    ("help\r", []),
    ("frobnicate\r", ["unknown command; try help"]),
    # How long drawing takes (docs/terminal.md).
    ("stats\r", ["console: screen drawn "]),
    ("run demo\r", ["demo: type a line:"]),
    ("scrolled\r", ["demo: you typed: scrolled\n"]),
]

# What must be drawn in these colours (the VGA ones, docs/terminal.md): the
# prompt, an error, typed text, and the kernel's strip. Red and cyan differ
# from themselves with red and blue swapped, so they show the pixel order.
PROMPT_INK = (85, 255, 85)
ERROR_INK = (255, 85, 85)
TEXT_INK = (170, 170, 170)
KERNEL_INK = (85, 255, 255)


class StripWatch(threading.Thread):
    """Takes pictures of the screen without a pause while others are read, for
    as long as the `with` lasts: a line is in the kernel's strip for as long as
    four more take to be written, which is less than reading a picture does.
    Nobody else may use the monitor meanwhile."""

    def __init__(self, monitor):
        super().__init__(daemon=True)
        self.monitor, self.ended, self.taken = monitor, threading.Event(), threading.Event()
        # The newest picture, one for each strip that differs, and what went wrong.
        self.newest, self.strips, self.error = None, {}, None

    def run(self):
        try:
            while not self.ended.is_set():
                picture = self.monitor.picture()
                header = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255\s", picture)
                width = int(header.group(1))
                # The strip is the last lines of the picture: `read_screen`.
                high = 4 + 5 * 16 * min(max(width // 960, 1), 4)
                self.strips.setdefault(picture[-high * width * 3:], picture)
                self.newest = picture
                self.taken.set()
        except Exception as error:
            self.error = error
            self.taken.set()

    def picture(self):
        """The first picture taken after this call."""
        self.taken.clear()
        self.taken.wait(30)
        if self.error is not None or self.newest is None:
            raise self.error or RuntimeError("no picture of the screen in 30 s")
        return self.newest

    def __enter__(self):
        self.start()
        return self

    def __exit__(self, *_):
        self.ended.set()
        self.join(30)


def screen_script(monitor, process, log, timeout):
    """Carries out SCREEN_SCRIPT and writes the screens to the log; returns the
    problem, or None."""
    start = time.monotonic()
    for typed, expected in SCREEN_SCRIPT:
        if isinstance(typed, str):
            monitor.type(typed)
        for name in typed if isinstance(typed, list) else []:
            monitor.key(name)
        def look(screen):
            """Reads the screen until it shows what is expected; returns the
            problem, or None."""
            while True:
                console, kernel, *_ = screen()
                with open(log, "a") as f:
                    f.write(f"--- after {typed!r}\n{console}\n--- kernel\n{kernel}\n")
                if all(want in console + "\n" for want in expected):
                    return None
                if process.poll() is not None or time.monotonic() - start > timeout:
                    return f"no '{expected}' on the screen after {typed!r}"
                if typed is not None:
                    time.sleep(0.2)

        if typed is not None:
            problem = look(monitor.screen)
        else:
            # What programs say while the shell starts can push a line off the
            # kernel's strip before the prompt is there: it counts if it was on
            # any of the pictures, which are taken all the while.
            with StripWatch(monitor) as watch:
                problem = look(lambda: read_screen(watch.picture()))
            if problem is None and not any("console: no serial port" in read_screen(one, False)[1]
                                           for one in watch.strips.values()):
                problem = f"the console did not say there is no serial port ({len(watch.strips)} strips seen)"
        if problem is not None:
            return problem
    # The kernel's lines stay in its strip, and the console's above it. The
    # shell's prompt follows the program's end by a moment.
    for _ in range(50):
        console, kernel, inks, kernel_inks = monitor.screen()
        if "[kernel] demo exited" in kernel and console.endswith("\n>"):
            break
        time.sleep(0.2)
    else:
        return "no prompt below the text, or the kernel's strip lacks the last program ending"
    if "nacre shell" in console:
        return "the screen did not scroll"
    if "[kernel]" in console:
        return "the kernel wrote on the console's part of the screen"
    if not {PROMPT_INK, ERROR_INK, TEXT_INK} <= inks:
        return f"the console's colours are {sorted(inks)}, without the prompt's, an error's or the text's"
    if kernel_inks != {KERNEL_INK}:
        return f"the kernel's strip is drawn in {sorted(kernel_inks)}"
    return scroll_back(monitor, log) or crash_screen(monitor, log)


def crash_screen(monitor, log):
    """A panic (an NMI) takes the whole screen: the last lines written and
    the report below them; returns the problem, or None."""
    _, strip, *_ = monitor.screen()
    # The lines of the strip that have been written: the newest last.
    kept = [line for line in strip.split("\n") if line.strip("? ")]
    monitor.command("nmi")
    said = "kernel " + "panic: "
    for _ in range(50):
        console, *_ = monitor.screen()
        if said in console:
            break
        time.sleep(0.2)
    else:
        return "the crash is not on the screen"
    # Not the report itself: the log is searched for that word.
    lines = console.split("\n")
    at = next(n for n, line in enumerate(lines) if said in line)
    with open(log, "a") as f:
        f.write("--- the crash screen, above the report\n" + "\n".join(lines[:at]) + "\n")
    if not kept or kept[-1] not in lines[:at]:
        return f"the crash screen lacks the last line written before it, {kept[-1:]}"
    return None


def scroll_back(monitor, log):
    """Shift+PageUp and PageDown over what has scrolled off the screen
    SCREEN_SCRIPT leaves (docs/terminal.md); returns the problem, or None."""

    def press(name, wanted, what):
        """Presses `name` and waits for a screen that is `wanted`."""
        if name:
            monitor.key(name)
        for _ in range(50):
            screen = monitor.screen()
            if wanted(screen[0]):
                break
            time.sleep(0.1)
        with open(log, "a") as f:
            f.write(f"--- after {name}: {what}\n{screen[0]}\n")
        return screen if wanted(screen[0]) else None

    # So that more than a page of history is above the screen.
    for _ in range(4):
        monitor.type("help\r")
    monitor.type("list\r")
    listed = press(None, lambda s: s.endswith("running:\n>"), "more lines")
    if not listed:
        return "no prompt below the lines that fill the history"
    bottom = listed[0]
    # The last line has the prompt, so these are all the screen's lines.
    rows = len(bottom.split("\n"))
    older = press("shift-pgup", lambda s: s != bottom, "a page back")
    if not older:
        return "Shift+PageUp left the screen as it was"
    lines = older[0].split("\n")
    lines += [""] * (rows - len(lines))
    if lines[-1] != bottom.split("\n")[0]:
        return "a page back does not end with the line the screen began with"
    for _ in range(20):
        older = monitor.screen()
        if "nacre shell; type help" in older[0]:
            break
        monitor.key("shift-pgup")
    else:
        return "Shift+PageUp did not reach the shell's first line"
    if PROMPT_INK not in older[2] or older[3] != {KERNEL_INK}:
        return f"scrolled back, the colours are {sorted(older[2])} and the strip's {sorted(older[3])}"
    for _ in range(20):
        monitor.key("shift-pgdn")
    if not press(None, lambda s: s == bottom, "back down"):
        return "Shift+PageDown did not come back to the screen as it was"
    if not press("shift-pgup", lambda s: s != bottom, "back again"):
        return "Shift+PageUp left the screen as it was, the second time"
    # A typed key shows the bottom again, with the key on it.
    if not press("x", lambda s: s == bottom + " x", "a key typed"):
        return "typing did not return to the bottom"
    if not press("backspace", lambda s: s == bottom, "erased"):
        return "the typed key was not erased"
    return None


def find(text, want, start=0):
    """Where `want` ends in `text` from `start`, or -1 (see `find_how`)."""
    return find_how(text, want, start)[0]


class Whole(str):
    """A line that is found where it stands alone: the number at its start is not the end of a longer one (`7 check` in `17 check`), and
    what ends it is not the start of a longer one (`code 1` in `code 126`)."""


# What may stand before a `Whole` line: no letter or digit, but for the end of a
# colour code of the shell (ESC [ 0 m, ESC [ 91 m, ESC [ 1;32 m).
WHOLE_BEFORE = r"(?:(?<![0-9A-Za-z])|(?<=\x1b\[[0-9]m)|(?<=\x1b\[[0-9]{2}m)|(?<=\x1b\[[0-9];[0-9]{2}m))"


def find_whole(text, want, start=0):
    """The end of `want` (a `Whole`) in `text` from `start` where it stands alone, or -1."""
    match = re.compile(WHOLE_BEFORE + re.escape(want) + r"(?![0-9A-Za-z])").search(text, start)
    return match.end() if match else -1


def find_how(text, want, start=0):
    """Where `want` ends in `text` from `start`, or -1, and whether it was found only with pieces of the log inside it.

    The kernel writes to the serial port the console driver writes to
    (docs/terminal.md), so on several cores either's line can have the other's
    bytes in the middle of it. A long enough string is therefore also found
    with WHOLE pieces of the log inside it: a piece begins at one of
    `LOG_STARTS` and runs to the end of its line, and nothing else may stand
    between the letters of what is looked for ("code 0" is not found in
    "code 1 ... 0", nor "input 0 bytes" in "input 10 bytes").
    """
    if isinstance(want, Whole):
        at = find_whole(text, want, start)
        if at >= 0:
            return at, False
    else:
        at = text.find(want, start)
        if at >= 0:
            return at + len(want), False
    if len(want) < 12:
        return -1, False
    found_pieces = list(LOG_PIECE.finditer(text, start))
    if not found_pieces:
        return -1, False
    pieces = [m.start() for m in found_pieces]
    bodies = {m.start(): m.end() for m in found_pieces}
    ends = {}

    def piece_end(begin):
        if begin not in ends:
            stop = text.find("\n", bodies[begin])
            ends[begin] = stop + 1 if stop >= 0 else -1
        return ends[begin]

    def after(position, done, depth):
        """The end of `want[done:]` that begins at `position`, or -1."""
        rest = want[done:]
        if text.startswith(rest, position):
            return position + len(rest)
        if depth == 0:
            return -1
        same = 0
        while same < len(rest) and position + same < len(text) and text[position + same] == rest[same]:
            same += 1
        for begin in pieces:
            if begin < position or begin > position + same:
                continue
            end = piece_end(begin)
            if end < 0:
                continue
            found = after(end, done + (begin - position), depth - 1)
            if found >= 0:
                return found
        return -1

    # Where a part of `want` that was cut can end, by the character it ends with.
    lengths = {}
    for length in range(1, len(want)):
        lengths.setdefault(want[length - 1], []).append(length)
    for begin in pieces:
        end = piece_end(begin)
        if end < 0:
            continue
        # What stands before the piece is the first part of `want`: at least one character of it.
        for length in reversed(lengths.get(text[begin - 1:begin], ())):
            if length <= begin - start and text.startswith(want[:length], begin - length):
                found = after(end, length, 3)
                if found >= 0:
                    return found, True
    return -1, False


def loose_find(text, want, start=0):
    """What the matcher was before: where `want` ends with up to 160 other characters of any kind inside it, or -1. Used to say what is
    near when `find` does not find a line."""
    first = text.find(want[0], start)
    while first >= 0:
        end = first + 1
        for character in want[1:]:
            end = text.find(character, end, first + len(want) + 160) + 1
            if end == 0:
                break
        else:
            return end
        first = text.find(want[0], first + 1)
    return -1


# By log: the lines that were found only with pieces of the log between their letters. Said once for the boot, when its script ends.
PIECED = {}


def next_prompt(text, line, start=0):
    """Where the first prompt from `start` ends that has nothing of `line`, the
    last typed, behind it, or -1."""
    end = find(text, "> ", start)
    while end >= 0 and of_the_line(text[end:], line):
        end = find(text, "> ", end)
    return end


def type_script(process, log, timeout, type_text=None, script=None, ends=False):
    """Carries out `script` (`SCRIPT` if not said), typing with `type_text` or at the serial port;
    returns the problem, or None. Says, once for the boot, which lines were found only with pieces of the log inside them.
    `ends`: what is waited for is said before the prompt that follows the line, or never: the boot ends there, and does
    not wait out its time."""
    try:
        return type_script_lines(process, log, timeout, type_text, script, ends)
    finally:
        pieced = PIECED.pop(log, [])
        if pieced:
            print(f"matcher: {os.path.basename(log)}: found with pieces of the log between their letters: {pieced!r}", flush=True)


def type_script_lines(process, log, timeout, type_text=None, script=None, ends=False):
    start = time.monotonic()
    seen, line = 0, ""
    said, since = -1, 0.0
    typed_at = 0

    def send(text):
        if type_text:
            type_text(text)
        else:
            process.stdin.write(text.encode())
            process.stdin.flush()

    def stuck(want, before):
        """Asks a machine that still runs where it is, for the log: Ctrl-]
        takes the terminal back from a program that has it, and `stats` says
        where the console sent each Ctrl-C (to a read, to a watch, or kept
        for the next read). No answer at all says input no longer arrives."""
        try:
            for text in ("\x1d", "stats\r", "list\r"):
                send(text)
                time.sleep(2)
        except Exception:  # whatever it is, the problem to report is the first
            pass
        # Said of the log as it was before anything was typed here: what `stats` and `list` add is not what was waited for. Not there, or
        # there but cut by something that is no whole piece of the log: the old, loose match says which, from this step on and before it.
        if len(want) >= 12:
            near = loose_find(before, want, seen)
            if near >= 0:
                cut = before[max(0, near - len(want) - 160):near].replace("\n", "\\n")
                return f"no '{want}' after typing; only a loose match, with text between its letters that is no whole log line: ...{cut[-240:]!r}"
            if loose_find(before, want) >= 0:
                return f"no '{want}' after typing; found only before this step (the log has it earlier)"
        return f"no '{want}' after typing (not in the log, not even loosely)"

    for expected, typed in script or SCRIPT:
        for want in expected:
            while True:
                text = log_text(log)
                if len(text) != said:
                    said, since = len(text), time.monotonic()
                if want == "> ":
                    end = next_prompt(text, line, seen)
                else:
                    end, pieced = find_how(text, want, seen)
                    if pieced and want not in PIECED.setdefault(log, []):
                        PIECED[log].append(want)
                # A prompt with nothing after it, where the log has spoken,
                # may be one still being written again: as `prompt_after`.
                if (end >= 0 and want == "> " and not unmarked(text[end:]) and time.monotonic() - since < 0.3
                        and re.search(LOG_STARTS, text[seen:end])):
                    end = -1
                if end >= 0:
                    seen = end
                    break
                if PANIC.search(text):
                    return f"saw '{PANIC.search(text).group(0)}'"
                if (ends and want != "> " and line and time.monotonic() - since > 5
                        and prompt_behind(text[typed_at:], line) is not None):
                    return f"no '{want}' before the prompt after `{line}`"
                if process.poll() is not None:
                    return f"no '{want}' after typing"
                if time.monotonic() - start > timeout:
                    return stuck(want, text)
                time.sleep(0.05)
        if isinstance(typed, tuple):
            # Not typed: something on the host to wait for.
            while not typed[1]():
                if time.monotonic() - start > timeout:
                    return "the host waited in vain"
                time.sleep(0.05)
        elif typed is not None:
            # Or made from what was said so far.
            if callable(typed):
                typed = typed(text)
            line = typed.rstrip("\r\x03")
            typed_at = seen
            send(typed)
    return None


def check_shell(text, problem, machine=None):
    problems = [problem] if problem else []
    # The root task of a shell kernel is given the device tree, which must not
    # still hold the seed the kernel took from it: the property is removed,
    # not zeroed (docs/entropy-and-time.md). That it was there is the
    # generator's source, which check_services checks.
    if machine and "tree" in machine["entropy"] and "root: the device tree holds no seed property" not in text:
        problems.append("root did not find the device tree's seed removed")
    if PANIC.search(text):
        problems.append(f"saw '{PANIC.search(text).group(0)}'")
    for wrong in ("WRONG", "[kernel] console killed", "[kernel] shell killed"):
        if wrong in text:
            problems.append(f"saw '{wrong}'")
    # `hog` cannot say that its console was taken back: a program of the shell holds no right to the
    # kernel's log, and the console it was lent is the one taken. It ends if it could still write
    # (or had no notification): the shell then says it ended, and it is not "destroyed with its
    # budget" below.
    if re.search(r"\d+ hog (exited with code|ended without an exit code)", text):
        problems.append("`hog` could still write to its console after it was taken back")
    for line in ("[kernel] root exited",
                 "[kernel] demo exited",
                 # `end` destroys the program's budget: it goes, however it
                 # would not.
                 "[kernel] hog destroyed with its budget",
                 "[kernel] crash killed by its fault handler"):
        if find(text, line) < 0:
            problems.append(f"missing '{line}'")
    return problems


def keyboard_machine(machine, name, serial, note):
    """A PC with the shell, driven through its monitor. With `serial`, typed at
    through the PS/2 keyboard and read from the serial port."""
    command = [a for a in machine["command"] if a != "-nographic"]
    command += ["-display", "none", "-serial", "stdio" if serial else "none"]
    return dict(machine, name=name, command=command, shell=True, note=note,
                monitor=True, serial=serial)


def keyboard_machines(shells):
    """From the shell machines of the four-core q35 PC, debug and release."""
    named = {m["name"]: m for m in shells}
    debug, release = named["x86-usb-q35-4-shell"], named["x86-usb-q35-4-release-shell"]
    # Typed at through the serial port, as the others are.
    without = dict(debug, name="x86-usb-q35-4-noi8042-shell", note="no keyboard controller",
                   command=["q35,i8042=off" if a == "q35" else a for a in debug["command"]])
    return [
        keyboard_machine(debug, "x86-usb-q35-4-keyboard-shell", True, "types on the PS/2 keyboard"),
        keyboard_machine(debug, "x86-usb-q35-4-screen-shell", False,
                         "no serial port: keyboard and screen"),
        keyboard_machine(release, "x86-usb-q35-4-screen-release-shell", False,
                         "no serial port, release kernel"),
        without,
    ]


# `could not start` is the kernel's (for the root task) or root's (for a program).
# The checks that measure time, and so can fail on a loaded host with nothing
# wrong in the kernel. A machine whose only problems are these is booted again
# alone, once, with nothing else running (see main); only a second failure
# counts. A real regression (a wake-up path that is slow, an interrupt not
# sent) fails every time, so it does not pass the second run by luck.
TIMING_PRIORITY = "a higher thread woken from another core was slow to run"
TIMING_LATENCY = "a higher thread was late, or the latency measurement failed"
TIMING = (TIMING_PRIORITY, TIMING_LATENCY)

PANIC = re.compile(r"kernel panic|unrecoverable fault|could not start|stopped: waiting")


# The bits of the quality word `random` prints (abi::entropy::quality), by the
# names machines use for the sources they must have.
SOURCES = {"seed": 0x100, "generator": 0x200, "firmware": 0x400, "tree": 0x800}


def abi_version():
    """The version `call::VERSION` reports, as `abi` has it."""
    with open(os.path.join(ROOT, "abi", "src", "lib.rs")) as f:
        text = f.read()
    return ".".join(re.search(rf"^pub const VERSION_{part}: u64 = (\d+);", text, re.MULTILINE).group(1)
                    for part in ("MAJOR", "MINOR"))


def abi_features():
    """The feature bits `call::VERSION` reports: `feature::ALL` of `abi`."""
    with open(os.path.join(ROOT, "abi", "src", "lib.rs")) as f:
        text = f.read()
    body = re.search(r"^pub mod feature \{$(.*?)^\}$", text, re.MULTILINE | re.DOTALL).group(1)
    bits = {name: int(bit) for name, bit in re.findall(r"^    pub const (\w+): u64 = (\d+);", body, re.MULTILINE)}
    names = re.search(r"^    pub const ALL: u64 = ([^;]*);", body, re.MULTILINE).group(1)
    return sum(bits[name] for name in re.split(r"[\s|]+", names))


def check_services(text, machine, window):
    """The random number generator and the wall clock
    (docs/entropy-and-time.md): the generator is seeded from the sources this
    machine has and from no CPU source it lacks, or says it is not seeded and
    refuses; its output passes `random`'s crude checks; and the wall clock
    reads the host's time, where the machine has a clock."""
    problems = []
    for line in ["root: boot seed of 32 bytes", "random: 4096 bytes: no block repeated",
                 "random: a reader can neither add to the generator nor set the clock",
                 "random: done", "[kernel] random exited"]:
        if line not in text:
            problems.append(f"missing '{line}'")
    if "random: WRONG" in text:
        problems.append("the random program saw something wrong")
    want = machine["entropy"]
    quality = re.search(r"random: the generator is (seeded|NOT seeded), sources (0x[0-9a-f]+)", text)
    counts = re.search(r"^entropy: (\d+) reads \((\d+) weak\), (\d+) refused, (\d+) reseeds", text, re.MULTILINE)
    if not quality or not counts:
        return problems + ["the generator did not say what it is seeded from, or what it counted"]
    bits = int(quality.group(2), 16)
    reads, weak, refused, reseeds = (int(n) for n in counts.groups())
    if (quality.group(1) == "seeded") != bool(want) or bool(bits & 1) != bool(want):
        problems.append(f"the generator is {quality.group(1)}, with sources {bits:#x}; expected {want or 'none'}")
    for name, bit in SOURCES.items():
        # The firmware's generator and the tree's seed depend on the version
        # of QEMU and its firmware, so one that was not expected is no error.
        if name in want and not bits & bit:
            problems.append(f"the generator lacks the source '{name}' (sources {bits:#x})")
        if name in ("seed", "generator") and name not in want and bits & bit:
            problems.append(f"the generator has a CPU source '{name}' this CPU lacks")
    if want:
        if "entropy: seeded from " not in text or "root: boot seed of 32 bytes, from a seeded" not in text:
            problems.append("the kernel or root does not say the generator is seeded")
        if weak or refused:
            problems.append(f"a seeded generator refused {refused} reads and gave {weak} weak ones")
    else:
        if "entropy: NOT SEEDED" not in text or "root: boot seed of 32 bytes, WEAK" not in text:
            problems.append("the kernel or root does not say the generator is not seeded")
        # `random` and root are each refused before they ask for weak output.
        if refused < 2 or weak < 128:
            problems.append(f"an unseeded generator refused {refused} reads and gave {weak} weak ones")
    if reads < 128 or not reseeds:
        problems.append(f"the generator counted {reads} reads and {reseeds} reseeds")
    wall = re.search(r"random: wall clock (\d+) s since 1970 UTC, source (\d+), boot at (\d+) s", text)
    sets = re.search(r"^wall clock: (\d+) reads, set (\d+) times", text, re.MULTILINE)
    if machine["clock"]:
        # QEMU's clocks follow the host's, in UTC, to the second.
        if not wall:
            problems.append("the wall clock was not read")
        elif int(wall.group(2)) != machine["clock"]:
            problems.append(f"the wall clock's source is {wall.group(2)}, not {machine['clock']}")
        elif not window[0] - 3 <= int(wall.group(3)) <= int(wall.group(1)) <= window[1] + 3:
            problems.append(f"the wall clock read {wall.group(1)} s (boot at {wall.group(3)} s); "
                            f"the host's was {window[0]:.0f} to {window[1]:.0f}")
        if "root: set the wall clock forward an hour and back" not in text or not sets or sets.group(2) != "2":
            problems.append("the wall clock was not set forward and back")
        # A PC has two readings of its clock; both are taken at boot, and they
        # must agree. The kernel may call the clock confirmed only if the
        # firmware gave a time zone; edk2 gives none unless one was stored, so
        # "unconfirmed" is what these machines are expected to say.
        agreed = re.search(r"from the CMOS clock, (confirmed as UTC by the firmware's time and zone"
                           r"|taken to be UTC: unconfirmed \(firmware gave no zone\))\s*$", text, re.MULTILINE)
        if machine["clock"] == 2 and not agreed:
            problems.append("the CMOS clock does not agree with the firmware's time, or there was none")
    else:
        if "random: no wall clock on this machine" not in text or "wall clock: none until a program sets it" not in text:
            problems.append("a machine with no clock did not say so")
        if "root: the machine has no clock; set the wall clock, and it reads back" not in text or not sets or sets.group(2) != "1":
            problems.append("the wall clock of a machine with none was not set")
    return problems


def check_large(text, cores, ram):
    """The `large` program (docs/limits.md 4.4 step 3): one memory object of a
    quarter of the machine's free memory (at most root's `LARGE_MOST`), made, mapped, shared, freed in
    steps while another thread runs, a domain ended holding it, its budget run
    to its edge and then destroyed with such an object mapped."""
    problems = []
    made = re.search(r"large: (\d+) pages \((\d+) MiB\) in one object: made in", text)
    # A quarter of what is free: at least a fifth of the RAM less what the
    # kernel and the firmware keep (`check_memory`), so 3 GiB of 16.
    least = min((ram - min(ram // 16, 256) - max(ram // 50, 80)) // 5, 300_000 // 256)
    if not made or int(made.group(2)) < least:
        problems.append(f"no memory object of {least} MiB or more was made")
    # A second thread ran while the first was in the kernel, unmapping and
    # then freeing: on another core it counted, if the call lasted long enough
    # for an emulated core to be given time by the host (a release kernel
    # frees 60 MiB in under a millisecond); on one core only if the call
    # outlasted a time slice, which is not asked.
    for what in (r"unmapped here", r"freed in steps"):
        found = re.search(rf"large: .*{what} in (\d+) ms while another thread counted to (\d+)", text)
        if not found:
            problems.append(f"no large object was {what}")
        elif cores > 1 and int(found.group(1)) >= 20 and int(found.group(2)) == 0:
            problems.append(f"nothing else ran while a large object was {what}")
    return problems


def check_dma(text, dma, edu=EDU_ADDRESS):
    """What the kernel and the driver test program say of DMA
    (docs/iommu.md): counts and order, nothing timed. `edu` is where the
    test device is."""
    confined = "dma: test device handed out confined"
    refused = re.search(rf"dma: {edu}: (\d+) requests refused by the IOMMU", text)
    if dma in ("confined", "weaker"):
        on = dma == "confined"
        expected = [
            "iommu: unit 0 at 0xfed90000 driven",
            "iommu: 1 of 1 units driven; interrupt remapping " + ("on" if on else "OFF"),
            f"[kernel] pci {edu}: handed out, confined" + ("" if on else ", WEAKER"),
            confined + ("\n" if on else ", WEAKER: interrupts are not remapped\n"),
            "dma: inside its window: 4096 bytes out and back, no fault",
            "dma: a read-only window was read through, and a write to it was refused",
            "dma: outside its window and after the unmap: refused and counted",
            "dma: functions handed out: " + ("1 confined, 0" if on else "0 confined, 1") + " confined but WEAKER, 0 TRUSTED",
        ]
        if edu != EDU_ADDRESS:
            expected.append(f"pci {edu}: behind a bridge: may be handed out")
    elif dma == "refused":
        expected = [
            "iommu: none (no DMAR table)",
            "dma: the test device is not handed out (reason ",
        ]
    elif dma == "trusted":
        expected = [
            "iommu: none (no DMAR table)",
            f"pci {EDU_ADDRESS}: TRUSTED by the boot option",
            f"[kernel] pci {EDU_ADDRESS}: handed out, TRUSTED",
            "dma: test device handed out TRUSTED: no IOMMU confines it",
            "dma: trusted: 4096 bytes out and back by physical address",
            "dma: functions handed out: 0 confined, 0 confined but WEAKER, 1 TRUSTED",
        ]
    else:
        # A machine with no test device: nothing is handed out or refused.
        expected = []
        if "dma: functions handed out" in text or "requests refused by the IOMMU" in text:
            return ["DMA on a machine with no test device"]
    problems = [f"missing '{line.strip()}'" for line in expected if line not in text]
    if dma in ("confined", "weaker"):
        # A write to the read-only window, one outside the window, and one
        # after the unmap. A transfer can be counted more than once.
        if not refused or int(refused.group(1)) < 3:
            problems.append("the kernel did not count the test device's three refused transfers")
        if text.find("dma: inside its window") > text.find("dma: outside its window"):
            problems.append("the transfers are out of order")
    elif refused or (dma != "trusted" and "dma: functions handed out" in text):
        problems.append("DMA counted on a machine that confines nothing")
    if "dma: WRONG" in text:
        problems.append("the driver test program saw something wrong with DMA")
    return problems


def check(text, cores, arm=False, machine=None, window=None):
    """Returns a list of problems; empty means it passed."""
    problems = []
    if machine:
        problems += check_dma(text, machine.get("dma"), machine.get("edu", EDU_ADDRESS))
        problems += check_services(text, machine, window)
        problems += check_large(text, cores, machine["ram"])
        problems += check_files_budget(text, machine["ram"])
    if PANIC.search(text):
        line = PANIC.search(text).group(0)
        problems.append(f"saw '{line}'")
    expected = [
        "page tables on: kernel",
        f"{cores} cores running",
        "no direct map: sandbox frame ",
        "unmapped in the kernel half; kernel pool ",
        "kernel pool: at most ",
        "kernel memory grows: sandbox frame ",
        # What the other cores do about a frame unmapped from the kernel's
        # half: Arm tells them at once, x86 counts it for them to catch up.
        ("given back; its translation forgotten on every core at once" if arm
         else "given back; its translation counted, and forgotten by a core that catches up"),
        "consumer: received 12 messages through the ring",
        "producer: all 12 delivered",
        # Its guarded copy fails first and it is told why (docs/ipc.md 4.15);
        # the plain read after that ends it, as it always did.
        "consumer: access revoked, told",
        "[kernel] intruder killed",
        "[kernel] spinner exited",
        # The heap grows by one object of any size (docs/limits.md 4.4 step 4).
        "reused after freeing; a block of 2800 KiB in one object; split budget enforced; ",
        "objects paid for and given back; 8 MiB over the limit refused",
        # A program whose image has a segment larger than 2 MiB.
        "large: started from an image with a segment of 3 MiB, all of it here",
        # A domain with more page tables than one hold frees: ended, and
        # freed in steps by its own thread and by its budget's DESTROY.
        "heap: two domains of 41 page tables each ended and freed in steps",
        # Mappings without a limit: a domain mapped into until its budget
        # cannot pay, ended with them all; a DELETE in steps.
        "heap: a domain mapped into to its budget's edge (",
        "mappings) and ended; a capability mapped 300 times deleted",
        "deletion: ",
        "[kernel] heap exited",
        "fuzzer: survived",
        "allocating after: answered",
        "fuzzer: a call that does not exist is invalid",
        f"version: {abi_version()} features {abi_features():#x}",
        # A fault handler maps the missing page and resumes, then ends it.
        "root: lazy: mapped the page it wrote to and resumed it",
        "lazy: the page is here, and holds 42",
        "lazy: demand page holds 73",
        "root: lazy: ended it at its second fault",
        "[kernel] lazy killed by its fault handler",
        # A frame one core ran, remapped as code by another, runs anew.
        ("root: code: a frame remapped as code from another core ran the new code" if cores > 1
         else "root: code: a frame remapped as code ran the new code"),
        "serial: woken by the transmit interrupt twice",
        "[kernel] serial killed",
        "clock: timed out after",
        "clock: a deadline that has passed times out",
        "consumer: was handed capabilities in slots",
        "echo: answered 4000 calls from 4 clients",
        "threads: 4 threads, counter 4000, all answered",
        "threads: stopped a spinning thread; it stayed stopped, and its capability is gone",
        "threads: exiting with a thread still running",
        "[kernel] threads exited",
        # A program spawned by another: lent an endpoint, which is taken back
        # with REVOKE, then ended with DOMAIN_END.
        "lodger: the endpoint was taken back",
        "[kernel] lodger ended by another",
        "root: lodger was lent an endpoint, had it revoked and was ended",
        # A child that will not exit goes with its budget, and every page it
        # took comes back.
        "[kernel] stubborn destroyed with its budget",
        "root: destroyed a child that would not exit; its 256 pages came back",
        # One object of a quarter of the machine's memory (`check_large`).
        "large: shared with a child domain; unmapped here in ",
        "[kernel] sharer ended by another",
        "large: the child ended holding it; all ",
        "made and mapped again, every page cleared",
        "large: the budget run to its edge: ",
        "[kernel] large destroyed with its budget",
        "root: destroyed the budget of a domain with ",
        "teardown: ",
        # REVOKE of more copies than one hold of the lock deletes, preempted.
        "root: revoked 20 copies of a capability",
        "root: started 13 of 13 programs",
        # Fixed priorities (docs/realtime.md): a higher thread runs the moment
        # it is woken, ahead of a lower one and of busy best-effort ones.
        "priority: the higher thread ran at every one of 50 signals, before the lower one went on",
        # CPU budgets (docs/realtime.md 7a): a thread that never waits is set
        # aside when its budget is spent, a lower one runs meanwhile, and the
        # budget comes back at each period. Counters and order, no times.
        # Admission (7b): refused by the core's test, and by the share.
        "reserve: a budget its core cannot keep and one beyond the share were refused",
        "reserve: a lower thread ran beside a higher one that never waits",
        "reserve: unbound, its thread ran on and ended",
        "reserve: a budget of 2 ms in 20 ms ran out 3 times and came back",
        # The deadline class (7c): two reservations and a band thread that
        # spins, on one core, miss no period.
        "deadline: two reservations and a band thread that spins ran, none missing a period",
        # Donation (docs/realtime.md 9): a server is moved to its
        # caller's context and back without leaving its core, whose budget
        # timer must follow.
        "donation: a server was sent home when its caller's budget ran out",
        # Unmap notices and recoverable faults (docs/ipc.md 4.15): a service
        # reads memory a client paid for while the client's budget is
        # destroyed, and lives: its copy fails and the notice says why.
        "recover: a copy from revoked memory failed at its address, and the notice was there",
        "recover: a service thread reading a client's memory outlived the client",
        "recover: its copy failed, it closed the session and found the notice, after ",
        # A hostile handover: the mapping is there and may not be written.
        # The copy fails, no notice comes, and the service does not wait.
        "recover: a write to memory handed over read-only failed; closing the session brought the notice",
        "[kernel] root exited",
        "all programs done, kernel still running",
    ]
    # The file service on a pool in memory (docs/filesystem-service.md),
    # in a kernel that carries its image: the root task says so, and then
    # every line of the test is owed.
    if "root: starting the file service" in text:
        expected += [
            "files: serving a pool of 4096 KiB in memory, 8 sessions at most",
            "root: ended a client of the file service in the middle of a transaction",
            "[kernel] fileclient destroyed with its budget",
            "filetest: filled every session and ended between requests",
            "[kernel] filebetween exited",
            "root: a client of the file service exited between requests",
            "filetest: an OPEN with no token, or a token that has ended, was refused",
            "filetest: created, wrote, read, renamed and removed files",
            "filetest: a transaction landed whole, an aborted one left nothing, and a checkpoint made it durable",
            "filetest: faulted in an older version and read its zero tail",
            "filetest: mapped a read-only version and revoked it",
            "filetest: private changes became visible at write-back",
            "filetest: read an older version of a file that had moved, and a folder as it was",
            "filetest: a file without history kept only what it holds now; the never-purge mark was set and cleared; a retention pass ran",
            "filetest: a file removed under an open handle answered REMOVED, and its history still read",
            "filetest: the service outlived a client ended in a transaction, and nothing of that transaction landed",
            "filetest: a client that exited between requests was reaped, and nothing it left open landed",
            "filegreedy: a cap of 1024 KiB held after",
            "filetest: a caller that gave up while it was served lost its session, and the service went on",
            "filetest: 8 sessions open, and one more was refused",
            "filetest: done",
            "[kernel] filetest exited",
            "[kernel] files destroyed with its budget",
            "root: the file service ran its test and went with its budget",
        ]
    if "filetest: WRONG" in text or "files: WRONG" in text:
        problems.append("the file service or its test reported an error")
    if "(x86_64)" in text:
        expected += [
            # QEMU's qemu64 is an AMD CPU without XSaveErPtr, and so is the
            # `max` machine with that taken off: the kernel's own clearing of
            # the x87 pointers runs on both. QEMU keeps no pointers, so no
            # boot here can show what it is for.
            "x87 pointers: cleared by the kernel",
            "spinner: SIMD registers intact across preemption",
            "fuzzer: SIMD registers intact across system calls",
        ]
    # What a program writes without the kernel, AArch64's TPIDR_EL0 and
    # x86-64's selectors: programs of different domains leave marks there and
    # never read another's (user/src/userreg.rs).
    register = "TPIDR_EL0" if "(aarch64)" in text else "DS, ES, FS, GS or the x87 data pointer"
    expected += [f"{name}: {register} held no other program's value" for name in ("echo", "spinner", "threads")]
    if text.count(f"client: {register} held no other program's value") != 3:
        problems.append(f"not all 3 clients saw {register} hold no other program's value")
    for name in re.findall(r"(\w+): WRONG, [\w, ]+ held another program's value", text):
        problems.append(f"{name} read another program's {register}")
    # Registers no switch saves, which `root` has `intruder` try one by one.
    attempts = 9 if "(aarch64)" in text else 4
    expected.append(f"root: intruders tried {attempts} register accesses")
    if "intruder: WRONG" in text:
        problems.append("a program reached a register it must not")
    if "[kernel] intruder killed: Memory" not in text:
        problems.append("the intruder was not ended for reading kernel memory")
    if "fuzzer: result words WRONG" in text:
        problems.append("a system call returned a word it does not give")
    if "SIMD registers CORRUPTED" in text:
        problems.append("a program's SIMD registers changed")
    # The fuzzer's own revocations vary; `root`'s is longer than one hold of
    # the lock, so at least one was preempted.
    if not re.search(r"revocation: \d+ calls, \d+ capabilities deleted, [1-9]\d* times preempted", text):
        problems.append("no revocation was preempted")
    for line in expected:
        if line not in text:
            problems.append(f"missing '{line}'")
    # Its ring is at a place of this boot (docs/design-aslr.md): the kernel
    # ended it for reading exactly there.
    ring = re.search(r"root: consumer's ring is at ([0-9a-f]+)", text)
    killed = re.search(r"\[kernel\] consumer killed: Memory \{ address: ([0-9a-f]+)", text)
    if not ring or not killed or ring.group(1) != killed.group(1):
        problems.append(f"the consumer was not ended at its ring: {ring and ring.group(1)}, {killed and killed.group(1)}")
    # Doorbell suppression: 12 messages must cost fewer than 12 wake-ups.
    doorbells = re.search(r"consumer: 12 messages, (\d+) doorbells", text)
    if not doorbells:
        problems.append("missing 'consumer: 12 messages, N doorbells'")
    elif int(doorbells.group(1)) >= 12:
        problems.append(f"{doorbells.group(1)} doorbells for 12 messages: suppression does nothing")
    # The clock program waits 10 ms for a signal that never comes. Its wait
    # cannot end sooner than that; a long overrun means the deadline was not
    # what woke the core (or the host was slow, which 500 ms allows for).
    waited = re.search(r"clock: timed out after (\d+) ms", text)
    if waited and not 10 <= int(waited.group(1)) <= 500:
        problems.append(f"clock waited {waited.group(1)} ms for a 10 ms deadline")
    if "clock: WRONG" in text:
        problems.append("the clock program saw a wrong answer")
    # Three clients call the echo server 1000 times each, on whatever cores
    # there are, and every answer, and the badge the server saw, is checked.
    answered = len(re.findall(r"client: 1000 calls answered, badge 0xc11e000[123]", text))
    if answered != 3:
        problems.append(f"{answered} of 3 clients had all 1000 calls answered")
    if "client: WRONG" in text or "echo: WRONG" in text:
        problems.append("the echo server or a client saw a wrong answer")
    if "root: WRONG" in text or "lodger: WRONG" in text:
        problems.append("root's check of a child it spawned saw something wrong")
    if "priority: WRONG" in text:
        problems.append("the priority program saw something wrong")
    if "donation: WRONG" in text:
        problems.append("the test of donation saw something wrong")
    # With one core there is no other to take a loan back from.
    if cores > 1 and "donation: a server that runs on after its loan is taken back is seen to" not in text:
        problems.append("no sign that the test of donation can see a server run on")
    if ("donation: a loan taken back from another core left the server on its own budget" if cores > 1
            else "donation: one core, no other to take a loan back from") not in text:
        problems.append("no line for the loan taken back from another core")
    if "reserve: WRONG" in text:
        problems.append("the test of CPU budgets saw something wrong")
    if "deadline: WRONG" in text:
        problems.append("the test of the deadline class saw something wrong")
    if "recover: WRONG" in text or "consumer: WRONG" in text:
        problems.append("the test of unmap notices and recoverable faults saw something wrong")
    # The kernel counts the faults a recovery range took, in the exit line:
    # two copies alone and one by the thread, at least.
    recovered = re.search(r"\[kernel\] threads exited, .*?, (\d+) faults recovered", text)
    if not recovered or int(recovered.group(1)) < 3:
        problems.append("the threads program's recovered faults were not counted")
    # Across cores it is the interrupt that makes it prompt: without it most
    # wake-ups would wait out the lower thread's 10 ms slice. "Prompt" is
    # within 2 ms, or on a host too slow for that within 6 round trips between
    # the two cores through memory, but never 7 ms or more (user/src/priority.rs):
    # a wake-up that waits for the slice fails on any host.
    prompt = re.search(r"priority: (\d+) of 20 wake-ups ran within (\d+) us", text)
    if not prompt or int(prompt.group(1)) < 8 or not 2000 <= int(prompt.group(2)) <= 7000:
        problems.append(TIMING_PRIORITY)
    # A higher thread's timed wake-ups while a lower one on its core does the
    # longest kernel operations (docs/realtime.md). The threshold is far above
    # what is measured, so a loaded host does not fail it.
    late = re.search(r"latency: (\d+) of 50 timed wake-ups", text)
    if not late or int(late.group(1)) < 40 or "latency: WRONG" in text:
        problems.append(TIMING_LATENCY)
    if "threads: WRONG" in text:
        problems.append("the threads program saw something wrong")
    if "serial: WRONG" in text:
        problems.append("the serial program saw something wrong")
    fired = re.search(r"\[kernel\] interrupt \d+: fired (\d+) times", text)
    if not fired or int(fired.group(1)) < 2:
        problems.append("the kernel did not count two serial interrupts")
    # With one core every client and the server share it, so a call finds the
    # server waiting, and a reply the caller, nearly every time: the kernel
    # says how many of each program's calls it handed straight to the partner.
    # Other machines may or may not, as the processes land on other cores.
    if cores == 1:
        clients = sum(int(n) for n in re.findall(r"\[kernel\] client exited, .*?, (\d+) direct switches", text))
        server = re.search(r"\[kernel\] echo exited, .*?, (\d+) direct switches", text)
        server = int(server.group(1)) if server else 0
        # 3003 calls and as many replies; preemption by the other programs
        # costs a few, and the end of the run some. Under TCG (--ci, Linux)
        # emulation is slow, so the timer preempts more often in the middle of
        # an exchange: a hosted run gave 2661 and 2676. 2400 still fails a
        # broken fast path, which hands over almost none.
        floor = FAST_PATH_FLOOR
        if clients < floor:
            problems.append(f"only {clients} of 3003 client calls took the same-core fast path")
        if server < floor:
            problems.append(f"only {server} of 3003 server replies took the same-core fast path")
    # The spinner never gives up the CPU: only the timer can take it away.
    # With one core the other programs are queued beside it, so the timer
    # must. With more it may be alone on its core, and then no timer is set
    # for it at all (docs/realtime.md 7a: the slice only while something else
    # is queued), so no preemption is no error.
    spinner = re.search(r"spinner exited, preempted (\d+) times", text)
    if cores == 1 and spinner and int(spinner.group(1)) == 0:
        problems.append("the timer never preempted the spinner")
    # CPU time is exact (docs/metrics.md): every exit line says it, and the
    # spinner, which never gives up the CPU, used a good part of a slice at
    # least.
    exits = re.findall(r"\[kernel\] \w+ exited, preempted \d+ times, (.*?), ran on cores", text)
    if not exits or any(not re.fullmatch(r"used \d+\.\d{3} ms CPU", e) for e in exits):
        problems.append("an exit line does not say its CPU time")
    cpu = re.search(r"spinner exited, preempted \d+ times, used (\d+)\.(\d{3}) ms CPU", text)
    if cpu and int(cpu.group(1)) == 0 and int(cpu.group(2)) == 0:
        problems.append("the spinner used no CPU time")
    # Only the Arm spinner does floating-point work across preemption.
    if "floating point across preemption: CORRUPTED" in text:
        problems.append("floating-point registers were corrupted across preemption")
    if arm and "floating point across preemption: intact" not in text:
        problems.append("missing 'floating point across preemption: intact'")
    return problems


def wait_for_end(process, log, timeout):
    """Until the boot says it is done, panics or stops, or the time is up."""
    start = time.monotonic()
    while time.monotonic() - start < timeout:
        time.sleep(0.25)
        text = log_text(log)
        if "all programs done" in text or PANIC.search(text) or process.poll() is not None:
            time.sleep(0.5)
            break


# A line of a program in a kernel with the shell starts with the tag the kernel puts
# there, `[name] ` (docs/design-write-capability.md): `untag` takes it off so that the
# patterns of every machine, which say `^net: ...`, read the same lines in both. Only a
# line whose text has the shape of a program's (`word: `) loses its tag, and not one
# whose word is one the kernel's or the root task's own lines begin with: a program
# cannot make a line of the kernel's or the root's by tagging it. The two copies of the
# root task (`usbroot`, `netroot`) do print `root: ` lines, under their own names.
KERNEL_WORDS = frozenset(("root", "kernel", "iommu", "pci", "ioapic", "apic", "acpi", "efi", "gic", "smp", "timer", "cpu", "memory"))
ROOT_COPIES = frozenset(("usbroot", "netroot"))
# Colour sequences the shell wrote just before may stand in front of the tag; they go with it, so that `^root: ` finds the line.
TAGGED_LINE = re.compile(r"^((?:\x1b\[[0-9;]*m)*)\[([A-Za-z0-9_.-]{1,11})\] (?=([a-z0-9]+): )", re.MULTILINE)


def untag(text):
    def strip(m):
        tag, word = m.group(2), m.group(3)
        if word in KERNEL_WORDS and not (word == "root" and tag in ROOT_COPIES):
            return m.group(0)
        return ""
    return TAGGED_LINE.sub(strip, text)


def check_untag():
    assert untag("[net] net: up\n") == "net: up\n"
    assert untag("root: up\n[files] files: ready\n") == "root: up\nfiles: ready\n"
    # Not a program's line: the kernel's, or a spoof of it, keeps its tag and so does not match.
    assert untag("[net] kernel: fault\n") == "[net] kernel: fault\n"
    assert untag("[net] timer 1\n") == "[net] timer 1\n"
    assert not re.search(r"^kernel: ", untag("[net] kernel: fault\n"), re.MULTILINE)
    # The root task prints with no tag, and its two copies under their names: a driver that
    # says it is the root keeps its tag, and its line does not match `^root: `.
    assert untag("[nvme] root: up\n") == "[nvme] root: up\n"
    assert not re.search(r"^root: ", untag("[nvme] root: up\n[files] root: up\n"), re.MULTILINE)
    assert untag("[usbroot] root: usb: up\n") == "root: usb: up\n"
    assert untag("[netroot] root: net: up\n") == "root: net: up\n"
    assert re.search(r"^root: usb: up$", untag("[usbroot] root: usb: up\n"), re.MULTILINE)
    # Colours written by the shell just before a tag do not hide it.
    assert untag("\x1b[91m\x1b[0m[usbroot] root: usb: up\n") == "root: usb: up\n"
    # A tag in the middle of a line, or too long, is left alone.
    assert untag("x [net] net: up\n") == "x [net] net: up\n"
    assert untag("[twelve-chars] net: up\n") == "[twelve-chars] net: up\n"


check_untag()


def log_text(log):
    with open(log, "rb") as f:
        return untag(f.read().decode("utf-8", "replace").replace("\r", "").replace("\0", ""))


def boot_once(command, log, timeout):
    """Boots `command`, waits for the end, kills it and answers what it said."""
    start = time.monotonic()
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            wait_for_end(process, log, timeout)
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    if time.monotonic() - start >= timeout:
        text += f"\n(timed out after {timeout} s)\n"
    return text


def switches(monitor, at):
    """The switches of the function at `at` that holding off turns off: its
    command register, and whether its MSI and MSI-X are on."""
    command = monitor.config(at, 4) & 0xffff
    on = []
    if monitor.config(at, 4) >> 16 & 0x10:
        offset, seen = monitor.config(at, 0x34) & 0xfc, 0
        while offset and seen < 48:
            word = monitor.config(at, offset)
            if word & 0xff == 0x05 and word & 1 << 16:
                on.append("MSI")
            if word & 0xff == 0x11 and word & 1 << 31:
                on.append("MSI-X")
            offset, seen = word >> 8 & 0xfc, seen + 1
    return command, on


def check_switches(monitor, off, claimed, decoding=2):
    """Read from outside the guest: each function of `off` decodes nothing,
    masters no bus, raises no line and no message, and each of `claimed` has
    the command bits `decoding` of memory decoding and bus mastering."""
    problems = []
    for at in off:
        command, on = switches(monitor, at)
        if command & 0x407 != 0x400 or on:
            problems.append(f"{at} is not switched off: command {command:#06x}, {on}")
    for at in claimed:
        command, _ = switches(monitor, at)
        if command & 2 != decoding:
            problems.append(f"{at}: command {command:#06x}, memory decoding should be {bool(decoding)}")
    return problems


def shared_machine(name, note, devices, iommu="intel-iommu,intremap=on", stick=None, expect=(), absent=(),
                   claimed=None, off=(), untouched=(), disturb=False):
    """The test kernel on a PC with devices that share an isolation group
    (docs/iommu.md 11.10). `claimed` is the function the test program takes and
    `off` those then held off, both as (bus, device, function) and read from
    outside the guest; `untouched` are functions that must still decode."""
    machine = x86(name, 1, devices=((iommu,) if iommu else ()) + (EDU,) + devices, note=note)
    if stick:
        machine["command"] = [a.replace(f"file={STICK}", f"file={stick}") for a in machine["command"]]
    return dict(machine, runner=run_shared, variants=False, expect=expect, absent=absent, claimed=claimed,
                off=off, untouched=untouched, disturb=disturb)


def run_shared(machine, name, log, timeout):
    problems = []
    deadline = time.monotonic() + timeout
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(machine["command"] + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern):
                while True:
                    text = log_text(log)
                    whole = text[:text.rfind("\n") + 1]
                    found = re.search(pattern, whole, re.MULTILINE)
                    if found:
                        return found
                    stop = PANIC.search(text) or re.search(r"WRONG.*$|^all programs done.*$", whole, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            monitor = Monitor(path, process)
            claimed, off = machine["claimed"], machine["off"]
            if claimed:
                until(r"^shared: attached; watching \d+$")
                problems += check_switches(monitor, off, [claimed])
                if machine["disturb"]:
                    # A sibling switched on again behind the kernel's back.
                    monitor.configure(off[0], 4, 0x6)
                    until(r"^shared: the group changed: the driver is cut off, and may not attach again$")
                else:
                    until(r"^shared: nothing was switched on again$")
                until(r"^shared: given up; nothing of the group is handed out again$")
                until(r"all programs done")
                # Given up, the claimed function decodes nothing either.
                problems += check_switches(monitor, off[1:] if machine["disturb"] else off, [claimed], decoding=0)
            else:
                until(r"all programs done")
                for at in machine["untouched"]:
                    command, _ = switches(monitor, at)
                    if command & 2 != 2:
                        problems.append(f"{at} was switched off: command {command:#06x}")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    problems += expect_lines(text, machine["expect"])
    problems += [f"saw '{line}'" for line in machine["absent"] if line in text]
    return text, problems


def shared_machines():
    """docs/design-shared-groups.md 8.2. One device with a USB controller and a
    network function, `e1000e`, on the root bus at 00:05 or behind a root
    port; `edu` is only what the test program knows a test machine by, and is
    of no listed class."""
    def pair(first, second, at="addr=0x5", bus=""):
        names = {"usb": "qemu-xhci", "net": "e1000e,romfile="}
        place = f"{bus},addr=0x0" if bus else at
        return (f"{names[first]},{place}.0,multifunction=on", f"{names[second]},{place}.1")

    def shared_line(where):
        return f"pci 0000:{where}: SHARED GROUP: confined by unit 0, but functions of one device may reach each other"

    def handed(at, held):
        return f"[kernel] pci 0000:{at}: handed out, confined, SHARED: held off for this boot: 0000:{held}"

    port = "pcie-root-port,id=rp,chassis=1,addr=0x1c.0,hotplug=off"
    hot = "pcie-root-port,id=hp,chassis=2,addr=0x1d.0"
    off = "pci: shared groups are off (shared-groups=off)"
    pair_off = dict(absent=("SHARED GROUP", "SHARED:"), untouched=[(0, 5, 0), (0, 5, 1)])

    def one(name, note, order, **kind):
        # The controller's switches are read, claimed or to be held off.
        usb = "00:05.0" if order[0] == "usb" else "00:05.1"
        return shared_machine(name, note, pair(*order), claimed=(0, 5, 0), off=[(0, 5, 1)],
                              expect=(shared_line("00:05.0"), handed("00:05.0", "00:05.1"),
                                      f"pci usb-switches 0000:{usb}: reading, for the claim of 0000:00:05.0",
                                      f"pci usb-switches 0000:{usb}: no legacy support capability; USBCMD ",
                                      "pci 0000:00:05.0: switching off the other functions of its group",
                                      "pci 0000:00:05.0: measuring its registers",
                                      "dma: 1 of them SHARED"), **kind)

    return [
        one("x86-shared-net", "a network function claimed; the USB controller of its device is held off",
            ("net", "usb")),
        one("x86-shared-usb", "a USB controller claimed; the network function of its device is held off",
            ("usb", "net")),
        one("x86-shared-changed", "a function held off is switched on again from outside: the claim is cut off",
            ("net", "usb"), disturb=True),
        shared_machine("x86-shared-rootport", "the same device behind a root port",
                       (port,) + pair("net", "usb", bus="bus=rp"), claimed=(1, 0, 0), off=[(1, 0, 1)],
                       expect=(shared_line("01:00.0"), handed("01:00.0", "01:00.1"))),
        shared_machine("x86-shared-off", "shared-groups=off: the old rule, nothing switched off",
                       pair("net", "usb"), stick=STICK_UNSHARED, expect=(off,), **pair_off),
        shared_machine("x86-shared-cut", "an options file cut short turns sharing off",
                       pair("net", "usb"), stick=STICK_CUT,
                       expect=("options: NACRE.CFG is longer than that and was cut: shared groups are off", off),
                       **pair_off),
        shared_machine(
            "x86-shared-refused", "groups that are not shared: an unlisted class, a hot-plug port, a chipset",
            ("e1000e,romfile=,addr=0x5.0,multifunction=on", "virtio-rng-pci,addr=0x5.1", hot)
            + pair("net", "usb", bus="bus=hp"),
            expect=("pci 0000:00:05.0: group not shared: 00:05.1 is of a kind that is not on the list of those "
                    "that may be switched off (reason 13)",
                    "pci 0000:01:00.0: group not shared: the root port's slot can be plugged while running (reason 12)",
                    "group not shared: 00:1f.0 is the bridge to the firmware's buses (reason 13)"),
            absent=("SHARED GROUP",), untouched=[(0, 5, 0), (0, 5, 1), (1, 0, 0), (1, 0, 1)]),
        shared_machine("x86-shared-noiommu", "no IOMMU: nothing is shared", pair("net", "usb"), iommu=None,
                       expect=("pci 0000:00:05.0: group not shared: there is no IOMMU in its path (reason 5)",),
                       **pair_off),
        shared_machine("x86-shared-weaker", "no interrupt remapping: nothing is shared", pair("net", "usb"),
                       iommu="intel-iommu,intremap=off",
                       expect=("pci 0000:00:05.0: group not shared: interrupts are not remapped, so one could raise "
                               "another's (reason 13)",),
                       **pair_off),
    ]


# Root ports that are functions of the device 00:1c
# (docs/design-shared-ports.md 7.3). QEMU's ports take and keep the ACS bits
# and do nothing with them, so these show what the kernel sets and reads, not
# that the ports isolate. `ioh3420` is a root port without ACS.
def shared_port(n, more="", model="pcie-root-port"):
    first = ",multifunction=on" if n == 0 else ""
    return f"{model},id=p{n},chassis={n + 1},addr=0x1c.{n}{first}{more}"


def ports_lines(isolate, closed=""):
    head = f"pci 0000:00:1c: root ports of one device: isolate {isolate}"
    if closed:
        head += f"; closed upwards once a device behind another is claimed: {closed}"
    return (head, PORTS_MARK)


def behind_ports(machine, name, note, kernel):
    """`machine`, a shell's, with its disk and its card each behind a port of
    the device 00:1c, one more port empty and able to take a device, and one
    without ACS."""
    command = []
    for arg in machine["command"]:
        arg = arg.replace("addr=0x11", "bus=p0").replace("addr=0x12", "bus=p1")
        command.append(arg.replace(nvme_file(STICK, machine["kernel"]), nvme_file(STICK, kernel)))
    # The ports before anything that names one, and not between the card and
    # its network, which the boot without a card takes out together.
    first = command.index("-netdev")
    ports = (shared_port(0, ",hotplug=off"), shared_port(1, ",hotplug=off"), shared_port(2),
             shared_port(3, model="ioh3420"))
    command[first:first] = [word for port in ports for word in ("-device", port)]
    expect = ports_lines("00:1c.0, 00:1c.1, 00:1c.2", "00:1c.3 (no ACS)") + (
        "pci 0000:00:1c: ",
        "pci 0000:01:00.0: root ports set; closed upwards: 00:1c.3",
        "pci 0000:02:00.0: root ports set; closed upwards: 00:1c.3",
    )
    inner = machine["runner"]

    def both(machine, name, log, timeout):
        text, problems = inner(machine, name, log, timeout)
        return text, problems + expect_lines(text, machine["expect"])

    return dict(machine, name=name, note=note, kernel=kernel, command=command, expect=expect, runner=both)


def check_ports(monitor, redirect, closed):
    """Read from outside the guest, through its memory window: each port
    `00:1c.n` of `redirect` has SV, TB, RR, CR and UF on and forwards, and each
    of `closed` does not forward its requests."""
    problems = []
    window = monitor.config((0, 0, 0), 0x60) & ~0xfff_ffff
    for n in redirect:
        answer = monitor.command(f"xp /1wx {window + (0x1c << 15 | n << 12) + 0x14c:#x}")
        found = re.findall(r": (0x[0-9a-f]{8})", answer)
        if not found or int(found[0], 16) >> 16 != 0x1f:
            problems.append(f"00:1c.{n}: ACS control not set: {found}")
    for n in closed:
        command = monitor.config((0, 0x1c, n), 4) & 0xffff
        if command & 4:
            problems.append(f"00:1c.{n} still masters the bus: command {command:#06x}")
    return problems


def trusted_virtio_machine():
    """A PC with no IOMMU whose options hand out `edu` and a virtio device
    trusted: the virtio region query answers for the second."""
    machine = x86("x86-virtio-trusted", 1, devices=(EDU, "virtio-rng-pci,addr=0x12,disable-legacy=on"),
                  note="no IOMMU, a virtio device trusted by the options: its region is answered")
    command = [a.replace(f"file={STICK}", f"file={STICK_VIRTIO_TRUSTED}") for a in machine["command"]]
    assert command != machine["command"]
    return dict(machine, command=command, runner=run_ports, variants=False, watch=False, disturb=False,
                sweep=False, absent=("virtio: WRONG",),
                expect=("virtio: a trusted function's common configuration is in BAR ",))


def ports_machine(name, note, devices, expect, absent=(), stick=None, watch=False, disturb=False,
                  sweep=False):
    """The test programs on a PC with devices behind root ports of one
    device."""
    machine = x86(name, 1, devices=("intel-iommu,intremap=on", EDU) + devices, note=note)
    stick = stick or nvme_file(STICK, "portstest")
    machine["command"] = [a.replace(f"file={STICK}", f"file={stick}") for a in machine["command"]]
    if sweep:
        machine["command"] += ["-trace", "pci_cfg_write"]
    return dict(machine, runner=run_ports, variants=False, kernel="portstest", expect=expect, absent=absent,
                watch=watch, disturb=disturb, sweep=sweep)


def run_ports(machine, name, log, timeout):
    problems = []
    deadline = time.monotonic() + timeout
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(machine["command"] + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern):
                while True:
                    text = log_text(log)
                    whole = text[:text.rfind("\n") + 1]
                    if re.search(pattern, whole, re.MULTILINE):
                        return
                    stop = PANIC.search(text) or re.search(r"WRONG.*$|^all programs done.*$", whole, re.MULTILINE)
                    if stop or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' ({stop.group(0) if stop else 'ended or out of time'})")
                    time.sleep(0.05)

            monitor = Monitor(path, process)
            if machine["watch"]:
                until(r"^ports: attached; watching$")
                problems += check_ports(monitor, (0, 1, 2), (3,))
                if machine["disturb"]:
                    # The empty port is given other bus numbers behind the
                    # kernel's back.
                    monitor.configure((0, 0x1c, 2), 0x18, 0x00090900)
            until(r"all programs done")
            if machine["watch"]:
                problems += check_ports(monitor, (0, 1, 2), (3,))
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    problems += expect_lines(text, machine["expect"])
    problems += [f"saw '{line}'" for line in machine["absent"] if line in text]
    said = [text.find(line) for line in machine.get("order", ())]
    if said != sorted(said):
        problems.append(f"the claim's lines are out of order: {said}")
    if machine["sweep"]:
        # Asking for virtio regions measures virtio functions and no other.
        swept = re.search(r"^ports: sweep begins$(.*?)^ports: sweep ends", text, re.MULTILINE | re.DOTALL)
        writes = re.findall(r"pci_cfg_write (\S+) (\S+)", swept.group(1) if swept else "")
        others = sorted({f"{who} {at}" for who, at in writes if not who.startswith("virtio")})
        if not writes:
            problems.append("the trace shows no write at all during the sweep")
        if others:
            problems.append(f"the sweep wrote to {others}")
    return text, problems


def port_machines():
    rng = "virtio-rng-pci,disable-legacy=on"

    def behind(address, answer):
        return f"pci 0000:{address}: behind a bridge: {answer}"

    out = "may be handed out"

    def not_out(reason):
        return f"not handed out (reason {reason})"

    pair = (shared_port(0, ",hotplug=off"), f"{rng},bus=p0", shared_port(1, ",hotplug=off"), f"{rng},bus=p1",
            shared_port(2), shared_port(3, model="ioh3420"))
    pair_lines = ports_lines("00:1c.0, 00:1c.1, 00:1c.2", "00:1c.3 (no ACS)") + (
        behind("01:00.0", out), behind("02:00.0", out),
        "pci 0000:01:00.0: setting the root ports of its port's device",
        "pci 0000:01:00.0: root ports set; closed upwards: 00:1c.3",
    )
    usb_claim = (
        "pci usb-switches 0000:02:00.0: reading, for the claim of 0000:02:00.0",
        "pci usb-switches 0000:02:00.0: no legacy support capability",
        "pci 0000:02:00.0: setting the root ports of its port's device",
        "pci 0000:02:00.0: setting up its path",
        "pci 0000:02:00.0: root ports set; closed upwards: 00:1c.3",
    )
    refused = (shared_port(0, ",hotplug=off"), f"{rng},bus=p0,addr=0x0.0,multifunction=on",
               f"{rng},bus=p0,addr=0x0.1", shared_port(1), f"{rng},bus=p1", shared_port(2, ",hotplug=off"),
               f"{rng},bus=p2", shared_port(3, ",hotplug=off", "ioh3420"), f"{rng},bus=p3")
    return [
        ports_machine("x86-ports", "two devices behind root ports of one device, claimed and attached", pair,
                      pair_lines + ("ports: both claimed and attached, each behind its own port",), watch=True,
                      sweep=True),
        ports_machine("x86-ports-changed", "a port beside is changed from outside: the claim is cut off", pair,
                      pair_lines + (
                          "pci 0000:02:00.0: claim refused: a root port of its port's device changed since they were set",
                          "pci 0000:01:00.0: a root port of its port's device changed: its DMA is cut off",
                          "ports: a port changed: the driver is cut off",
                      ), watch=True, disturb=True),
        ports_machine("x86-ports-attach-changed", "a port changed between two attaches: both are cut off",
                      pair + (f"{rng},addr=0x18",),
                      pair_lines + (
                          "pci 0000:02:00.0: attach refused: it or its root port changed since the claim",
                          "pci 0000:01:00.0: a root port of its port's device changed: its DMA is cut off",
                          "pci 0000:02:00.0: a root port of its port's device changed: refused for this boot",
                          "ports: a port changed before the second attach: both are cut off",
                      ), watch=True, disturb=True),
        ports_machine(
            "x86-ports-refused", "behind ports of one device: two functions, hot-plug, a port without ACS", refused,
            ports_lines("00:1c.0, 00:1c.1, 00:1c.2", "00:1c.3 (no ACS)") + (
                behind("01:00.0", not_out(9)), behind("02:00.0", not_out(12)), behind("03:00.0", out),
                behind("04:00.0", not_out(9)),
            ), absent=("ports: ",)),
        dict(ports_machine(
            "x86-ports-usb", "a USB controller behind a port of one device: read, then the ports set",
            (shared_port(0, ",hotplug=off"), f"{rng},bus=p0", shared_port(1, ",hotplug=off"), "qemu-xhci,id=behind,bus=p1",
             shared_port(2, ",hotplug=off"), shared_port(3, model="ioh3420")),
            ports_lines("00:1c.0, 00:1c.1, 00:1c.2", "00:1c.3 (no ACS)") + usb_claim
            + ("ports: a USB controller behind a port claimed",)), order=usb_claim),
        ports_machine("x86-ports-off", "shared-groups=off: today's rule, no port written", pair,
                      ("pci: shared groups are off (shared-groups=off)", behind("01:00.0", not_out(9)),
                       behind("02:00.0", not_out(9))),
                      absent=("root ports of one device", "root ports set", "ports: "), stick=STICK_PORTS_OFF),
        behind_ports(shell_net_machine(), "x86-ports-shell-net",
                     "the shell's disk and card behind root ports of one device, both in use", "portsnet"),
        behind_ports(shell_restart_machine("vnet"), "x86-ports-restart",
                     "the same, `vnet` ended and started again while the disk works", "portscrash"),
        nvme_machine("x86-ports-nvme", "the NVMe drive behind a root port of a shared device, written",
                     low=False, kernel="portsnvme",
                     behind=(shared_port(0, ",hotplug=off"), f"nvme,serial={NVME_SERIAL},drive=disk,bus=p0",
                             shared_port(1, ",hotplug=off"), "edu,bus=p1"),
                     expect=ports_lines("00:1c.0, 00:1c.1") + (behind("01:00.0", out),)),
    ]


# How long a machine that has panicked is watched for anything more. QEMU acts
# on an INIT sent to core 0 about ten seconds later, so less would not see one.
PANIC_WATCH_S = 25


def panic_machine(name, note, kernel=None, nmi=False, cpu=None, x2apic=None):
    """A PC with four cores that panics: on its own (`ap-panic-test`, cores 1
    and 2 at once; `ap-stack-test`, core 1 before it has started, in the mode
    `x2apic` says) or by the monitor's NMI, which core 0 takes. One report is
    made and stays: no core is reset (`-d cpu_reset` says so in the same output), no
    firmware starts, nothing more is printed, and every core is halted in the
    kernel."""
    machine = x86(name, 4, cpu=cpu, note=note)
    if kernel:
        machine["command"] = [a.replace(f"file={STICK}", f"file={nvme_file(STICK, kernel)}")
                              for a in machine["command"]]
    machine["command"] += ["-d", "cpu_reset"]
    return dict(machine, runner=run_panic, variants=False, nmi=nmi, x2apic=x2apic,
                **({"kernel": kernel} if kernel else {}))


def run_panic(machine, name, log, timeout):
    problems = []
    deadline = time.monotonic() + timeout
    before = None
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        path = os.path.join(sockets, "monitor")
        process = subprocess.Popen(machine["command"] + ["-monitor", f"unix:{path},server=on,wait=off"],
                                   stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
        try:
            def until(pattern):
                while not re.search(pattern, log_text(log)):
                    if process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no '{pattern}' (ended or out of time)")
                    time.sleep(0.05)

            monitor = Monitor(path, process)
            if machine["nmi"]:
                until(r"all programs done")
                before = len(log_text(log))
                monitor.command("nmi")
            until(r"kernel panic: ")
            time.sleep(PANIC_WATCH_S)
            if process.poll() is not None:
                problems.append("the machine restarted or stopped")
            else:
                cores = monitor.command("info registers -a")
                halted = re.findall(r"HLT=(\d)", cores)
                at = re.findall(r"RIP=([0-9a-f]{16})", cores)
                if halted != ["1"] * machine["cores"] or not all(rip.startswith("ffff8") for rip in at):
                    problems.append(f"not every core is halted in the kernel: HLT {halted}, RIP {at}")
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    text = log_text(log)
    early = machine.get("kernel") == "apstack"
    if before is None:
        # The test build panics some way into the run: what is after the last line
        # that says all cores run is what a reset could follow. `ap-stack-test`
        # never gets that far, and says when it starts.
        before = max(text.find(AP_STACK if early else "cores running"), 0)
    if early:
        said = f"{AP_STACK} (x2APIC: kernel {str(machine['x2apic']).lower()}, this core false)"
        if said not in text.splitlines():
            problems.append("core 1 did not overflow in the x2APIC mode this line is for")
    after = text[before:]
    if "CPU Reset" in after:
        problems.append("a core was reset after the panic")
    if "BdsDxe" in after:
        problems.append("the firmware started again")
    if text.count("kernel panic: ") != 1:
        problems.append(f"{text.count('kernel panic: ')} panics reported, not 1")
    else:
        report = text[text.index("kernel panic: "):]
        if early:
            # The fault, its registers, and nothing after: core 0 does not go on.
            rest = [line for line in report.splitlines()[1:] if line.strip()]
            if ("fault: " not in text or rest[:1] != ["unrecoverable fault"] or not re.search(r"vector 14 ", report)
                    or not all(re.match(r"(rip|vector|r\w+) ", line) for line in rest[1:])):
                problems.append(f"the report is not the one fault's: {rest[:4]}, ending {rest[-2:]}")
        elif not machine["nmi"]:
            # The panic's place and its message, and nothing after.
            rest = [line for line in report.splitlines()[1:] if line.strip()]
            if rest != [AP_PANIC]:
                problems.append(f"the report is followed by {rest[:4]}")
        elif "fault: " not in text or not re.search(r"vector 2 ", report):
            problems.append("the NMI was not reported as the fault it is")
    return text, problems


def panic_machines():
    return [
        panic_machine("x86-panic-ap", "cores 1 and 2 panic at once: one report, which stays", kernel="appanic"),
        panic_machine("x86-panic-ap-early", "a core panics before it has started: core 0 is stopped too",
                      kernel="apstack", x2apic=False),
        panic_machine("x86-panic-ap-early-x2apic", "the same in x2APIC mode, which the core has not switched to",
                      kernel="apstack", cpu="max", x2apic=True),
        panic_machine("x86-panic-nmi", "an NMI with no crash is fatal, and its report stays", nmi=True),
    ]


def run(machine, attempt, timeout):
    name = machine["name"] + (f"-{attempt}" if attempt else "")
    log = os.path.join(OUT, name + ".log")
    # A line whose machine needs longer than `--timeout` says how long.
    timeout = max(timeout, machine.get("timeout", 0))
    start = time.monotonic()
    # The host's wall clock over the run, which the machine's must read within.
    began = time.time()
    shell = machine.get("shell", False)
    problem = None
    driven = machine.get("monitor", False)
    if machine.get("net"):
        with NET_PORTS:
            # The wait for the ports is not the machine's time.
            start = time.monotonic()
            text, problems, notes = run_net(machine, name, log, timeout)
            seconds = time.monotonic() - start
        if text and machine["supported"]:
            problems += check_memory(text, machine["ram"])
        if seconds >= timeout * len(machine.get("boots", (None,))):
            problems.insert(0, f"timed out after {timeout} s")
        result = dict(name=name, machine=machine, problems=problems, seconds=seconds, log=log)
        if notes:
            result["note"] = "; ".join(notes)
        return result
    if machine.get("persist") or machine.get("crash") or machine.get("untouched") or machine.get("runner"):
        many = machine.get("runner") or (run_persist if machine.get("persist") else run_crash if machine.get("crash") else run_untouched)
        text, problems = many(machine, name, log, timeout)
        with open(log, "w") as f:
            f.write(text)
        result = dict(name=name, machine=machine, problems=problems, seconds=time.monotonic() - start, log=log)
        if machine.get("bench_note"):
            result["note"] = machine["bench_note"]
        return result
    with open(log, "wb") as out, tempfile.TemporaryDirectory() as sockets:
        stdin = subprocess.PIPE if shell and not driven else subprocess.DEVNULL
        command = machine["command"]
        if driven:
            path = os.path.join(sockets, "monitor")
            command = command + ["-monitor", f"unix:{path},server=on,wait=off"]
        process = subprocess.Popen(command, stdin=stdin, stdout=out,
                                   stderr=subprocess.STDOUT)
        if driven:
            try:
                monitor = Monitor(path, process)
                if machine["serial"]:
                    problem = type_script(process, log, timeout, monitor.type)
                    # The screen is drawn a moment after the port has the text
                    # (docs/terminal.md).
                    for _ in range(20):
                        console, *_ = monitor.screen()
                        if console.endswith("no room to start it\n>"):
                            break
                        time.sleep(0.1)
                    if not problem and not console.endswith("no room to start it\n>"):
                        problem = "the screen does not end as the serial port does"
                else:
                    problem = screen_script(monitor, process, log, timeout)
            except OSError as error:
                problem = f"the monitor failed: {error}"
        elif shell:
            problem = type_script(process, log, timeout)
        if not shell:
            wait_for_end(process, log, timeout)
        process.kill()
        process.wait()
    seconds = time.monotonic() - start
    text = log_text(log)
    if driven and not machine["serial"]:
        problems = [problem] if problem else []
        if PANIC.search(text):
            problems.append(f"saw '{PANIC.search(text).group(0)}'")
    elif shell:
        problems = check_shell(text, problem, machine)
    elif machine.get("scale"):
        problems = check_scale(text, machine["cores"])
    elif machine.get("kernel") == "ramdisk":
        problems = expect_lines(text, machine["expect"])
    elif machine.get("block"):
        problems = check_block(text, 1, machine.get("nvme", False), machine.get("layout", SMALL))
        problems += expect_lines(text, machine.get("expect", ()))
    else:
        problems = check(text, machine["cores"], "qemu-system-aarch64" in machine["command"],
                         machine, (began, time.time()))
    if not (driven and not machine["serial"]) and machine["supported"]:
        problems += check_memory(text, machine["ram"])
    if seconds >= timeout:
        problems.insert(0, f"timed out after {timeout} s")
    return dict(name=name, machine=machine, problems=problems, seconds=seconds, log=log)


def shard_of(text):
    """`I/N` as two numbers, I from 1 to N."""
    index, _, count = text.partition("/")
    if not (index.isdecimal() and count.isdecimal() and 1 <= int(index) <= int(count)):
        raise argparse.ArgumentTypeError(f"{text!r} is not I/N with I from 1 to N")
    return int(index), int(count)


def part(machines, index, count):
    """Every `count`-th machine, from the `index`-th on: slow neighbours are
    spread over the parts, and the parts together are all of them."""
    return machines[index - 1::count]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=150)
    parser.add_argument("--only")
    parser.add_argument("--min-cores", type=int, default=0, help="only machines with at least this many cores")
    parser.add_argument("--max-cores", type=int, help="only machines with at most this many cores")
    parser.add_argument("--shard", type=shard_of, metavar="I/N",
                        help="only the I-th of N equal parts of the machines chosen (I from 1), every N-th of them")
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--kills", type=int, default=3, help="times x86-virtio-blk-crash kills QEMU")
    parser.add_argument("--service-kills", type=int, default=3, help="times x86-files-restart ends the file service")
    parser.add_argument("--seed", type=int, help="what x86-virtio-blk-crash and x86-files-restart draw their kills from")
    parser.add_argument("--ci", action="store_true",
                        help="a CI runner: machines the host cannot run faithfully under TCG "
                             "(more emulated cores than the host has, or 6 GiB or more of RAM) run and are reported, "
                             "but do not fail the matrix")
    parser.add_argument("--list", action="store_true", help="print the machines that would run")
    parser.add_argument("--needs-c", action="store_true",
                        help="print `needed=true` if a machine that would run builds a C program, else `needed=false`")
    parser.add_argument("--needs-wasm", action="store_true",
                        help="print `wasm=true` if a machine that would run needs the WebAssembly test programs (scripts/wasm-build.sh), else `wasm=false`")
    parser.add_argument("--self-test", action="store_true", help="only check this script's own checks")
    parser.add_argument("--make-disk", metavar="FILE", help="only make an empty test disk, for scripts/run-x86_64.sh")
    args = parser.parse_args()
    args.list = args.list or args.needs_c or args.needs_wasm
    no_public_time_servers()
    sys.modules[__name__].LISTING = args.list
    if args.self_test:
        self_test()
        print("test-matrix: self-test passed")
        return 0
    if args.make_disk:
        # Never over a file that is there.
        with open(args.make_disk, "xb") as f:
            f.write(virtio_gpt())
        return 0
    if not args.list:
        refuse_mac_boots()
    if not 1 <= args.service_kills <= 5:
        parser.error("--service-kills: 1 to 5 (a sixth restart in ten minutes is given up on)")
    global FAST_PATH_FLOOR
    if args.ci:
        FAST_PATH_FLOOR = 2400

    everything = machines()
    shells = [shell_machine(m) for m in everything if m["supported"] and m.get("variants", True)]
    everything += [console_lines_machine(m) for m in everything if m["name"] == "arm-virt-4"]
    everything += shells + known_answer_machines(everything) + keyboard_machines(shells) + scale_machines() + shared_machines() + [
        usb_machine("x86-usb-shared-list", "qemu-xhci", "the controller shares its device with a network function", shared=True),
        usb_restart_machine("kill", "as x86-usb-kill, the network function of the controller's device held off", shared=True),
        block_machine(), flush_doubt_machine(), ramdisk_machine(), persist_machine(), crash_machine(), shell_files_machine(), shell_date_machine(), wasm1_machine(), wasm1_machine(smash=True), wasm2_machine(), wasm3_machine(), wasm4_machine(), wasm_large_machine(), posix_arm_machine(),
        posix_machine("run", "a program from a file: arguments, its exit code, `--mem`"),
        posix_machine("output", "`run --input` and `--output`: the output is made whole when the program ends with 0, and not otherwise"),
        posix_machine("output2", "`--input` and `--output` refused before a start (a file of 5 MiB, `.nacre`, a kept file, a name taken), and programs that stay: `access`, `end`, a later command, `off`"),
        dict(posix_machine("files", "folders handed to a program: it reads below them and reaches nothing else"), c=True),
        posix_machine("denied", "a program from a file holds the console and its budget, and reaches for more"),
        posix_machine("damaged", "damaged program files and files that are none are refused"),
        std_machine(),
        translate_machine(),
        dict(posix_machine("limits", "a program file of 8 MiB, and `--mem` where the shell has 16 MiB"), c=True),
        dict(limits_large_machine(), c=True),
        limits_restart_machine(),
        dict(posix_machine("lua", "Lua, read from the pool, runs a script handed to it, and its exit code is shown"), c=True),
        dict(posix_machine("stick", "a program copied from a USB stick and started, and a folder of the stick handed to Lua"), c=True),
        lib_machine("plugin", "Lua loads a C module, a shared library that `run --lib` handed it"),
        lib_machine("refused", "a library that was not handed is not found, and one that cannot be joined starts nothing"), lib_machine("policy", "`run --policy` shows what a file gives a program and asks; only `y` starts it"), lib_machine("needed", "zlib's own example, built by its `configure` and `make`, needs `libz.so` and the shipped `libc.so.1`"), lib_machine("list", "a program starts with no `--lib` because the owner's list allows it, over restarts and damage"), shell_restart_machine("net"), shell_restart_machine("vnet"), shell_restart_machine("giveup"), restart_machine(), restart_machine(stale=True), driver_restart_machine(), driver_restart_machine("on"), driver_restart_machine("refuse"), driver_restart_machine("on", grouped=False), nvme_restart_machine(), nvme_restart_machine("on"), nvme_restart_machine("refuse"), nvme_restart_machine("on", grouped=False), nvme_giveup_machine(), stuck_machine(False), stuck_machine(True)] + full_machines() + log_machines() + aslr_machines() + nvme_machines() + [trusted_virtio_machine()] + port_machines() + panic_machines() + bench_machines() + [net_machine(), net_machine(service=True), net_machine(service="dhcp"), net_machine(service="tcp"), net_machine(service="restart"), net_machine(service="restart", vnet=True), net_machine(service="restart", vnet=True, rewire=True), net_machine(service="restart", vnet=True, rewire="refuse"), net_machine(service="restart", vnet=True, rewire="race"),
                  *usbfat_machines(),
                  igb_machine("rootport"), igb_machine("restart"), igb_machine("shared"), message_machine(),
                  usb_machine("x86-usb-list", "qemu-xhci", "USB devices listed, pulled and plugged; nothing driven"),
                  usb_machine("x86-usb-list-nec", "nec-usb-xhci", "the same on QEMU's NEC controller"),
                  usb_machine("x86-usb-list-timer", "qemu-xhci", "the same with no message interrupt", remap=False),
                  usb_disk_machine("x86-usb-read", "qemu-xhci", "a USB stick read whole and at its end; another never driven"),
                  usb_disk_machine("x86-usb-read-nec", "nec-usb-xhci", "the same on QEMU's NEC controller"),
                  usb_disk_machine("x86-usb-pull", "qemu-xhci", "a stick pulled in the middle of a read", pull=True),
                  usb_restart_machine("cycle", "a stick pulled and put back twenty times"),
                  usb_restart_machine("empty", "a drive with no disc costs only itself"),
                  usb_restart_machine("error", "a stick with a sector that cannot be read costs only its check"),
                  usb_restart_machine("kill", "xhci and usbdisk ended by the seed"),
                  usb_restart_machine("kill", "as x86-usb-kill, with hubs and sticks behind them", hubs=True),
                  usb_restart_machine("hang", "xhci and usbdisk hang, and are started again"),
                  usb_restart_machine("halt", "a halted controller, and one that does not halt"),
                  usb_restart_machine("off", "a stick whose driver keeps ending turns its port off"),
                  usb_restart_machine("card", "a card put into an empty reader is seen; an empty drive costs nothing"),
                  usb_restart_machine("slot", "a slot that cannot be disabled turns the port off, not USB"),
                  usb_restart_machine("fault", "DMA faults turn the stick's port off before USB"),
                  usb_look_machine("gpt", "the report of a stick with a GPT and FAT32"),
                  usb_look_machine("nec", "the same on QEMU's NEC controller", "nec-usb-xhci"),
                  usb_look_machine("floppy", "a FAT32 volume without a partition table"),
                  usb_look_machine("empty", "an empty stick of 4096-byte blocks"),
                  usb_look_machine("none", "no stick at all"),
                  usb_look_machine("hub", "a stick behind a hub, read as on a port"),
                  usb_look_machine("hubs", "a stick behind two hubs, with a keyboard beside them"),
                  usb_look_machine("hubpull", "a hub pulled while the stick behind it is read"),
                  usb_look_machine("bad", "a stick with a sector that cannot be read"),
                  usb_look_machine("pull", "a stick pulled while it is read"),
                  usb_look_machine("file", "the report written to the boot stick at the next boot"),
                  usb_look_machine("shared", "a controller that shares its device: the other function is held off"),
                  usb_look_machine("refused", "a controller the kernel refuses, said with its reason"),
                  usb_look_machine("odd", "a stick that cannot be served, said in the report"),
                  usb_look_machine("short", "a short report where the whole one does not fit"),
                  usb_look_machine("off", "usb=off in the boot options: no controller is taken"),
                  usb_trace_machine("claim", "stopped in a claim of a shared device, as its other function goes off"),
                  usb_trace_machine("driver", "stopped as a driver starts: the next boot writes where"),
                  usb_trace_machine("reset", "stopped after a controller's reset, before it is started"),
                  usb_trace_machine("start", "stopped once a controller is started"),
                  usb_trace_machine("panic", "the kernel panics as a stick is read: the trace holds what it said"),
                  usb_trace_machine("panic-ap", "another core panics: the trace holds what it said, too"),
                  usb_trace_machine("panic-fault", "a panic in a fault's handler: the screen alone says it"),
                  usb_trace_machine("stick", "stopped as a stick is read, then a stick that takes no file"),
                  usb_trace_machine("done", "a run that ends leaves no trace"),
                  usb_trace_machine("full", "a variable store with room for the short report only"),
                  usb_save_machine("marked", "the report saved to a marked stick and read back"),
                  usb_save_machine("unmarked", "no NACRE.RPT: nothing is written"),
                  usb_save_machine("protected", "a write-protected marked stick"),
                  usb_save_machine("full", "a marked stick with no room"),
                  usb_save_machine("pull", "the marked stick pulled while it is written"),
                  usb_save_machine("two", "two marked sticks: neither is written"),
                  usb_save_machine("two-controllers", "a marked stick on each of two controllers"),
                  usb_save_machine("unread", "a second stick whose mark cannot be read: nothing is written"),
                  usb_save_machine("exchanged", "another marked stick in the port after the look"),
                  usb_save_machine("again", "a second run: the first report is kept, the new one is beside it"),
                  usb_save_machine("boot", "the boot stick itself, marked: an MBR stick with the EFI folder"),
                  usb_save_machine("boot-esp", "a boot stick marked on an EFI system partition is not written"),
                  usb_save_machine("shared", "a controller that shares its device"),
                  usb_save_machine("refused", "a controller the kernel refuses: its marked stick is not written"),
                  nvme_save_machine("saved", "marked", "the NVMe report saved to a marked stick; the drive unchanged"),
                  nvme_save_machine("unmarked", "unmarked", "no marked stick"),
                  nvme_save_machine("two", "two", "two marked sticks: neither is written"),
                  nvme_save_machine("protected", "protected", "a write-protected stick"),
                  nvme_save_machine("full", "full", "a marked stick with no room"),
                  nvme_save_machine("taken", "again", "a stick that holds an earlier report: it stays"),
                  nvme_save_machine("pull", "pull", "the marked stick pulled while it is written"),
                  nvme_save_machine("no-iommu", "no-iommu", "no IOMMU: neither the drive nor a stick is touched"),
                  nvme_save_machine("laptop", "boot", "the marked boot stick on the second controller, as on the laptop"),
                  nvme_save_machine("shared", "shared", "a controller that shares its device"),
                  rt_report_machine("the real-time report, made and saved to a marked stick; its figures gate nothing"),
                  usb_write_machine("x86-usb-write", "write", "one client writes a stick, another may not; the image compared"),
                  usb_write_machine("x86-usb-write-protect", "protect", "a write-protected stick"),
                  usb_write_machine("x86-usb-write-unsigned", "unsigned",
                                    "a stick without the test's signature is not written"),
                  usb_write_machine("x86-usb-write-flush", "flush", "a stick whose flush fails is never answered OK"),
                  usb_write_machine("x86-usb-write-pull", "pull", "a stick pulled in the middle of a write"),
                  usb_join_machine("x86-usb-join-report", "report", "two reports saved to a stick that was put in"),
                  usb_join_machine("x86-usb-join-refused", "refused", "no NACRE.RPT, write protected, full, then a good stick"),
                  usb_join_machine("x86-usb-join-pull", "pull", "the stick pulled at three moments and put back"),
                  usb_join_machine("x86-usb-join-kill-usbfat", "kill-usbfat", "usbfat ended while it writes"),
                  usb_join_machine("x86-usb-join-kill-usbdisk", "kill-usbdisk", "usbdisk ended while a report is written"),
                  usb_join_machine("x86-usb-join-kill-xhci", "kill-xhci", "xhci ended while a report is written"),
                  usb_join_machine("x86-usb-join-hang", "hang", "a usbfat that does not finish is ended"),
                  usb_join_machine("x86-usb-join-product", "product",
                                   "the kernel as it is: usbfat starts for each stick, and with no sender nothing is written")]
    # Apple's hypervisor exists only on a Mac: those machines are macOS-only.
    everything = [m for m in everything if sys.platform == "darwin" or "hvf" not in m["command"]]
    seed = random.randrange(1 << 32) if args.seed is None else args.seed
    for m in everything:
        if m.get("crash"):
            m.update(kills=args.kills, seed=seed, note=f"{args.kills} kills, --seed {seed}")
        if m.get("restart"):
            m.update(kills=args.service_kills, seed=seed,
                     note=f"{1 if m['stale'] else args.service_kills} service kills, --seed {seed}")
        if m.get("what") == "kill":
            m.update(seed=seed, note=f"{m['note']}, --seed {seed}")
        if m.get("service") == "restart" and not m.get("refused"):
            m.update(kills=args.service_kills, seed=seed, note=f"{m['note']}; {args.service_kills} kills, --seed {seed}")
    for m in everything:
        m["gating"] = not (args.ci and (m["cores"] > host_cores() or m["ram"] >= 6144))
    # A name that is gone must not pass as "0 of 0". The number of cores does
    # not count here: CI's jobs split one filter by it.
    def asked(name):
        return name == args.only[1:] if args.only.startswith("=") else args.only in name

    if args.only and not any(asked(m["name"]) for m in everything):
        sys.exit(f"test-matrix: no machine's name contains {args.only!r}")
    chosen = [m for m in everything if (not args.only or asked(m["name"]))
              and m["cores"] >= args.min_cores
              and (args.max_cores is None or m["cores"] <= args.max_cores)]
    if args.shard:
        chosen = part(chosen, *args.shard)
        if not chosen:
            sys.exit("test-matrix: this part of the machines is empty")
    # A run of only the machines with a disk needs one kernel and no Arm tool.
    # `usbfat`'s have a kernel of their own and need nothing else.
    usb = any(m.get("usbfat") for m in chosen)
    # The `log` lines and those that save a report build their own kernels, and
    # make their own sticks.
    others = [m for m in chosen if not any(m.get(k) for k in ("usbfat", "log", "usbsave", "nvmesave", "message_test"))]
    block_only = bool(others) and all(m.get("block") for m in others)
    net_only = bool(others) and all(m.get("net") for m in others)
    x86_only = all(m.get("block") or m.get("net") for m in others)
    if x86_only and others and not (block_only or net_only):
        block_only = net_only = True
    usb_only = bool(others) and all(m.get("usb") for m in others)
    needed = ["qemu-system-x86_64"] if x86_only or usb_only else ["qemu-system-x86_64", "qemu-system-aarch64", "dtc"]
    if any(m.get("log") and m["log"][0] == ARM_TARGET for m in chosen):
        needed.append("qemu-system-aarch64")
    if not args.no_build:
        needed.append("cargo")
    if not args.list:
        check_tools(needed)

    # Which of the three net kernels the chosen machines boot.
    wanted = {k for m in chosen if m.get("net") for k in m["kernels"]}
    services = tuple(k for k in ALL_NET_KERNELS if k in wanted) or ALL_NET_KERNELS
    kernels = sorted({m.get("kernel", "write") for m in chosen if (m.get("nvme") or m.get("kernel")) and m.get("kernel") != "readonly"}
                     | {k for m in chosen for k in m.get("also", ())})
    if not args.list and not args.no_build:
        # First: the shell of every kernel built after it holds these hashes.
        if any(m.get("libs") for m in chosen):
            lib_needed_build()
        if usb:
            build_usbfat()
        if any(m.get("usbwrite") for m in chosen):
            build_usbwrite()
        if any(m.get("usbsave") for m in chosen):
            build_usbsave()
        if any(m.get("nvmesave") for m in chosen):
            build_nvmesave()
        if any(m.get("rtreport") for m in chosen):
            build_rtreport()
        if any(m.get("message_test") for m in chosen):
            build_message()
        for kind in sorted({m["usbjoin"] for m in chosen if m.get("usbjoin")}):
            build_usbjoin(kind)
        if usb_only:
            build_usb()
        elif others:
            build(block_only, net_only, services, kernels if block_only else None,
                  restart=any(m.get("restart") for m in chosen))
        build_logs(chosen)
        if any(m.get("tls") for m in chosen):
            build_tls_host()
    if not args.list:
        os.makedirs(OUT, exist_ok=True)
        if usb_only:
            make_stick(in_usb_target(X86_KERNEL), usb_file(STICK))
        elif others:
            make_files(block_only, net_only, services, kernels if block_only else None)
    if not args.ci:
        over = [m["name"] for m in chosen if m["cores"] > host_cores()]
        if over:
            print(f"left out, more cores than the host's {host_cores()}: {' '.join(over)}")
        chosen = [m for m in chosen if m["cores"] <= host_cores()]
    if args.needs_c:
        print(f"needed={str(any(m.get('c') for m in chosen)).lower()}")
        return 0
    if args.needs_wasm:
        print(f"wasm={str(any(m.get('wasm') for m in chosen)).lower()}")
        return 0
    if args.list:
        for m in chosen:
            print(m["name"], "" if m["gating"] else "(not gating)")
        return 0
    return run_all(chosen, args)


def make_files(block_only=False, net_only=False, net_services=ALL_NET_KERNELS, kernels=None):
    if block_only or net_only:
        if block_only:
            make_stick(in_block_target(X86_KERNEL), block_file(STICK))
            for kind in kernels if kernels is not None else NVME_KERNELS:
                make_stick(in_nvme_target(X86_KERNEL, kind), nvme_file(STICK, kind))
            make_virtio_disk()
        if net_only:
            for service in net_services:
                make_stick(in_net_target(X86_KERNEL, service), net_file(STICK, service))
        return
    make_stick()
    make_stick(X86_KERNEL_RELEASE, STICK_RELEASE)
    make_stick(stick=STICK_TRUSTED, options=TRUSTED_OPTIONS)
    make_stick(stick=STICK_VIRTIO_TRUSTED, options=VIRTIO_TRUSTED_OPTIONS)
    make_stick(stick=STICK_UNSHARED, options=UNSHARED_OPTIONS)
    make_stick(stick=STICK_CUT, options=CUT_OPTIONS)
    for kernel, stick in ((X86_KERNEL, STICK), (X86_KERNEL_RELEASE, STICK_RELEASE)):
        make_stick(in_shell_target(kernel), shell_file(stick))
    make_stick(in_scale_target(X86_KERNEL), scale_file(STICK))
    make_stick(in_block_target(X86_KERNEL), block_file(STICK))
    for kind in NVME_KERNELS:
        make_stick(in_nvme_target(X86_KERNEL, kind), nvme_file(STICK, kind))
    make_stick(in_nvme_target(X86_KERNEL, "portstest"), STICK_PORTS_OFF, UNSHARED_OPTIONS)
    for service in ALL_NET_KERNELS:
        make_stick(in_net_target(X86_KERNEL, service), net_file(STICK, service))
    make_virtio_disk()
    make_stick(in_usb_target(X86_KERNEL), usb_file(STICK))
    make_arm_files()


# The kernels of the `log` lines (docs/terminal.md, "The kernel's log"), by the
# features they are built with. `log-wrap-test` has a ring that boot fills.
LOG_FULL = "full"
LOG_WRAP = "log-wrap-test"
LOG_MORE = "-- Enter for more, q and Enter to stop -- "
LOG_LOST = "[older lines were lost]"


def log_target(features):
    return os.path.join(ROOT, "target", "log-" + features.replace(",", "-"))


def build_logs(chosen):
    """The kernels that the chosen `log` lines boot, and what is made of them."""
    for target, features in sorted({m["log"] for m in chosen if m.get("log")}):
        subprocess.run(["cargo", "build", "-q", "-p", "kernel", "--target", target, "--features", features,
                        "--target-dir", log_target(features)], cwd=ROOT, check=True)


def log_machine(name, features, note):
    """A PC with the stick, or an Arm virtual machine, booting a kernel built
    with `features`, typed at on the serial port."""
    machine = arm(name, 4) if name.startswith("arm") else x86(name, 4)
    triple = ARM_TARGET if name.startswith("arm") else X86_TARGET
    return dict(machine, name=name, note=note, log=(triple, features), runner=run_log, variants=False)


def log_machines():
    return [
        log_machine("x86-full-log", LOG_FULL, "`log` in `full`: from the kernel's first line, a screenful at a time"),
        log_machine("x86-full-log-lost", f"{LOG_FULL},{LOG_WRAP}", "the same with a ring that boot fills: lines are lost, and it says so"),
        log_machine("arm-shell-log", "shell", "`log` on AArch64, in the kernel with the shell"),
        log_machine("arm-shell-log-lost", LOG_WRAP, "the same with a ring that boot fills"),
    ]


# The `aslr` lines (docs/design-aslr.md): the kernel with the shell, and the
# same built to place nothing.
ASLR = "shell"
ASLR_FIXED = "fixed-layout,shell"


def aslr_machine(name, fixed, note):
    machine = log_machine(name, ASLR_FIXED if fixed else ASLR, note)
    return dict(machine, runner=run_aslr)


def aslr_machines():
    return [
        # QEMU's PC with no CPU model named has no random source: addresses are
        # weak, and the machine says so once and runs.
        aslr_machine("x86-aslr-weak", False, "one program twice, two layouts; no random source, said once; read-only data"),
        aslr_machine("arm-aslr", False, "one program twice, two layouts, and others in a second boot; read-only data"),
        aslr_machine("x86-aslr-fixed", True, "`fixed-layout`: one program twice at the same addresses"),
        aslr_machine("arm-aslr-fixed", True, "the same on AArch64"),
    ]


def aslr_problems(text, fixed):
    """What is wrong with the output of a shell that ran `demo` twice and then
    had it write to its read-only data, and the places of the two."""
    problems = []
    # The kernel says whether the machine has a source; the root task must then
    # say that addresses are weak, once, and otherwise not at all.
    weak = "entropy: NOT SEEDED" in text
    said = len(re.findall(r"^root: no good random number source: programs' addresses are weak", text, re.MULTILINE))
    if said != int(weak and not fixed):
        problems.append(f"weak addresses were said {said} times")
    lines = re.findall(r"^(?:\[shell\] )?loaded demo at (0x[0-9a-f]+) \(([^)\r\n]*)\)", text, re.MULTILINE)
    own = re.findall(r"demo: at code (0x[0-9a-f]+) stack (0x[0-9a-f]+) heap (0x[0-9a-f]+) windows (0x[0-9a-f]+)", text)
    if len(lines) != 3 or len(own) != 3:
        return problems + [f"wanted `demo` loaded three times, and each to say where it is: {lines}, {own}"], []
    places = []
    for address, rest in lines:
        more = re.fullmatch(r"stack (0x[0-9a-f]+), heap (0x[0-9a-f]+)", rest)
        if fixed:
            if (address, rest) != ("0x400000000000", "fixed layout build"):
                problems.append(f"a fixed layout moved: {address} ({rest})")
            places.append([0x4000_0000_0000, 0x4000_4000_0000, 0x4040_0000_0000])
        elif more:
            places.append([int(x, 16) for x in (address, *more.groups())])
        else:
            return problems + [f"`demo` was not placed: {lines}"], []
    # What the program sees of itself is where its parent said: it took what it
    # was told at its start.
    for (image, top, heap), said_there in zip(places, own):
        code, stack, held, _ = (int(x, 16) for x in said_there)
        if not (image <= code < image + (16 << 20) and top - 16384 <= stack < top and heap <= held < heap + (1 << 20)):
            problems.append(f"`demo` is at {said_there}, its parent said {image:#x}, {top:#x}, {heap:#x}")
    # Where its mapping windows start, which its parent does not say.
    places = [place + [int(said_there[3], 16)] for place, said_there in zip(places, own)][:2]
    if fixed:
        if any(int(x[3], 16) != 0x4060_0000_0000 for x in own):
            problems.append(f"a fixed layout's mapping windows moved: {own}")
    else:
        for what, one, two, low in zip(("image", "stack", "heap", "windows' base"), *places, (64, 128, 192, 384)):
            one, two = one - 0x4000_0000_0000, two - 0x4000_0000_0000
            if one == two:
                problems.append(f"the {what} is at the same place twice: {one:#x}")
            # A stack's top may be its range's.
            if not all(low << 30 <= x <= (low + 64) << 30 and x % 4096 == 0 for x in (one, two)):
                problems.append(f"the {what} is outside its range: {one:#x}, {two:#x}")
    refused = re.search(r"demo: writing read-only data at (0x[0-9a-f]+)", text)
    crashed = re.search(r"demo crashed: write of (0x[0-9a-f]+)", text)
    if not refused or not crashed or refused.group(1) != crashed.group(1) or "demo: WRONG" in text:
        problems.append("a write to relocated read-only data was not refused")
    return problems, places


def run_aslr(machine, name, log, timeout):
    """One boot of the shell: `demo` run twice and then made to write its
    read-only data. On Arm with a seeded generator, a second boot: its places
    are not the first's."""
    triple, features = machine["log"]
    kernel = os.path.join(log_target(features), triple, "debug", "kernel")
    os.makedirs(OUT, exist_ok=True)
    made = os.path.join(OUT, name + "-aslr.img")
    if triple == ARM_TARGET:
        subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"), kernel, made], check=True)
        command = [a.replace(ARM_IMAGE, made) for a in machine["command"]]
    else:
        make_stick(kernel + ".efi", made)
        command = [a.replace(STICK, made) for a in machine["command"]]
    assert command != machine["command"]
    fixed = features == ASLR_FIXED

    def boot():
        problems = []
        deadline = time.monotonic() + timeout
        with open(log, "wb") as out:
            process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
            try:
                def wait(wanted, mark=0):
                    while not all(w in plain_serial(log)[mark:] for w in wanted):
                        if PANIC.search(plain_serial(log)) or process.poll() is not None or time.monotonic() > deadline:
                            raise OSError(f"no {wanted}: {plain_serial(log)[-500:]!r}")
                        time.sleep(0.05)

                def enter(line, *wanted):
                    mark = len(plain_serial(log))
                    process.stdin.write((line + "\r").encode())
                    process.stdin.flush()
                    wait(wanted, mark)
                    time.sleep(0.3)

                wait(("nacre shell; type help", "> "))
                time.sleep(2)
                for _ in range(2):
                    enter("run demo", "type a line")
                    enter("x", "demo exited", "> ")
                enter("run demo", "type a line")
                enter("relro", "demo crashed: write of", "> ")
            except OSError as error:
                problems.append(str(error))
            finally:
                process.kill()
                process.wait()
        return (problems, []) if problems else aslr_problems(plain_serial(log), fixed)

    problems, places = boot()
    if not problems and not fixed and triple == ARM_TARGET:
        first = log_text(log)
        problems, again = boot()
        if not problems and any(one == two for one, two in zip(places[0], again[0])):
            problems.append(f"the same place in two boots, as with a seed that never changes: {places[0]}, {again[0]}")
        return first + log_text(log), problems
    return log_text(log), problems


def run_log(machine, name, log, timeout):
    """One boot: `help` names `log`; `log` shows the kernel's lines and no
    program's, is left early, and is read to its end."""
    triple, features = machine["log"]
    kernel = os.path.join(log_target(features), triple, "debug", "kernel")
    os.makedirs(OUT, exist_ok=True)
    made = os.path.join(OUT, name + "-log.img")
    if triple == ARM_TARGET:
        subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "make-image.py"), kernel, made], check=True)
        command = [a.replace(ARM_IMAGE, made) for a in machine["command"]]
    else:
        make_stick(kernel + ".efi", made)
        command = [a.replace(STICK, made) for a in machine["command"]]
    assert command != machine["command"]
    problems = []
    deadline = time.monotonic() + timeout
    with open(log, "wb") as out:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT)
        try:
            def said(mark=0):
                return plain_serial(log)[mark:]

            def wait(ready, what):
                while not ready():
                    if PANIC.search(said()) or process.poll() is not None or time.monotonic() > deadline:
                        raise OSError(f"no {what}: {said()[-500:]!r}")
                    time.sleep(0.05)

            def settled():
                """Waits until the services have stopped printing."""
                seen, since = -1, 0.0
                while True:
                    if len(said()) != seen:
                        seen, since = len(said()), time.monotonic()
                    elif time.monotonic() - since > 2:
                        return
                    wait(lambda: True, "quiet")
                    time.sleep(0.1)

            def enter(line, ends, after="\r"):
                """Types `line` and `after`; what was printed up to the first of `ends`."""
                mark = len(said())
                process.stdin.write((line + after).encode())
                process.stdin.flush()
                wait(lambda: any(end in said(mark) for end in ends), f"{ends} after {line!r}")
                time.sleep(0.3)
                return said(mark)

            wait(lambda: "nacre shell; type help" in said() and "> " in said(), "shell")
            settled()
            if "the kernel's own messages" not in enter("help", ["the kernel's own messages"]):
                raise OSError("`help` does not name `log`")
            settled()
            if features.endswith(LOG_WRAP):
                shown = enter("log", ["\n> "])
                # The notice alone is not enough: what is left is shown.
                if LOG_LOST not in shown or "hello from nacre" in shown or "root exited" not in shown:
                    raise OSError(f"a ring that was written over: {shown!r}")
            else:
                # A short boot fits one screenful, the more so on a tall
                # screen: each program that ends adds a line of the kernel's.
                for _ in range(40):
                    enter("run demo", ["type a line"])
                    enter("x", ["demo exited"])
                settled()
                first = enter("log", [LOG_MORE])
                if "hello from nacre" not in first or LOG_LOST in first:
                    raise OSError(f"the first screenful: {first!r}")
                # Left early: the next line is the shell's again.
                enter("q", ["> "])
                enter("stats", ["programs:"])
                settled()
                # So does Ctrl-C.
                enter("log", [LOG_MORE])
                enter("", ["> "], after="\x03")
                enter("stats", ["programs:"])
                settled()
                pages = [enter("log", [LOG_MORE])]
                while LOG_MORE in pages[-1]:
                    pages.append(enter("", [LOG_MORE, "\n> "]))
                    if len(pages) > 40:
                        raise OSError("no end of the log")
                shown = "".join(pages)
                for line in ("hello from nacre", "cores running", "kernel memory grows"):
                    if line not in shown:
                        problems.append(f"`log` lacks '{line}'")
            # The kernel's lines alone.
            for line in ("nacre shell", "root: ", "type help"):
                if line in shown:
                    problems.append(f"`log` shows '{line}'")
            enter("stats", ["programs:"])
        except OSError as error:
            problems.append(str(error))
        finally:
            process.kill()
            process.wait()
    return log_text(log), problems


def host_cores():
    return os.cpu_count() or 4


class Cores:
    """The host's cores, taken by each machine for as long as it runs."""

    def __init__(self, count):
        self.count = self.free = count
        self.changed = threading.Condition()

    @contextlib.contextmanager
    def take(self, wanted):
        wanted = min(wanted, self.count)
        with self.changed:
            self.changed.wait_for(lambda: self.free >= wanted)
            self.free -= wanted
        try:
            yield
        finally:
            with self.changed:
                self.free += wanted
                self.changed.notify_all()


def stack_checked(result):
    """Any boot fails in which the root program or `usbroot` came near the end
    of its stack and said so (user/src/bin/root.rs `check_stack`): a change
    that makes their frames larger is caught before one is killed for it."""
    said = re.search(r"root: WRONG: \d+ of \d+ bytes of the stack have been used", log_text(result["log"]))
    if said:
        result["problems"].append(f"saw '{said.group(0)}'")
    return result


def run_all(chosen, args):
    cores = Cores(host_cores())

    def booted(w):
        machine, attempt = w
        with cores.take(machine["cores"]):
            return stack_checked(run(machine, attempt, args.timeout if machine["supported"] else 20))

    work = [(m, a if args.repeat > 1 else 0) for m in chosen for a in range(1, args.repeat + 1)]
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        # A machine expected to fail is not worth waiting long for.
        results = list(pool.map(booted, work))
    # A machine that failed only a timing check, on a host running `jobs`
    # machines at once, is booted again alone.
    for i, r in enumerate(results):
        if r["machine"]["supported"] and r["problems"] and all(p in TIMING for p in r["problems"]):
            again = stack_checked(run(r["machine"], f"retry{i}", args.timeout))
            again["note"] = "passed on a rerun alone; first run: " + "; ".join(r["problems"]) if not again["problems"] \
                else "failed again alone"
            results[i] = again

    regressions = 0
    for r in results:
        supported = r["machine"]["supported"]
        if not r["problems"]:
            verdict = "pass" if supported else "PASS (unexpected: marked not yet supported)"
        elif supported and not r["machine"]["gating"]:
            verdict = "FAIL (not gating)"
        elif supported:
            verdict = "FAIL"
            regressions += 1
        else:
            verdict = "fails, not yet supported"
        print(f"{r['name']:<30} {verdict:<26} {r['seconds']:5.1f} s  {r['machine']['note']}")
        if r.get("note"):
            print(f"    {r['note']}")
        for problem in r["problems"][:3]:
            print(f"    {problem}")
    print(f"\n{len(results) - regressions} of {len(results)} as expected; logs in {OUT}")
    return 1 if regressions else 0


if __name__ == "__main__":
    sys.exit(main())
