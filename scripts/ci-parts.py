#!/usr/bin/env python3
"""The two longest pull request checks, each in parts that run at once (ci.yml).

    scripts/ci-parts.py host core|fs|files|usb|rest   the host tests of some crates
    scripts/ci-parts.py unsafe I/N              every N-th clippy run, from the I-th
    scripts/ci-parts.py --self-test             the parts together are everything, once

`--list` prints the commands and runs nothing. The first command that fails
ends the part. A crate added to `cargo host-test` is in `rest` by itself; a
kernel feature with `unsafe` of its own goes into KERNEL_X86 below.
"""

import os
import re
import shlex
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# What takes minutes has a part of its own: the scheduler's tests, the file
# system's power cuts, the file service's tests, and the USB controller's hubs.
# On a pull request the file system's long tests run in a short form
# (NACRE_SHORT, ci.yml).
HOST = {
    "core": ["nacre-core"],
    "fs": ["nacre-fs"],
    "files": ["nacre-files"],
    "usb": ["nacre-xhci", "nacre-usb", "nacre-usbstor", "nacre-usbnic"],
}
# Run after the crates of the part.
HOST_MORE = {
    "core": [],
    # The file system and its service must also build without std.
    "fs": ["cargo build -p nacre-fs --lib --no-default-features"],
    "files": ["cargo build -p nacre-files --lib"],
    # docs/design-usb.md stage U5: a fake stick and a hostile one, write build.
    "usb": ["cargo test -p nacre-usbstor --features write"],
    "rest": [
        # docs/design-nvme.md 5.2: the command gate is tested in both builds.
        "cargo test -p nacre-nvme --features write",
        "cargo ring-test",
        # Builds the programs for both targets.
        "cargo test -p loader",
        "cargo test -p console",
        "cargo test -p font",
        "cargo test -p fdt",
        "cargo test -p pci",
        "cargo test -p iommu",
    ],
}

UNSAFE = "-- -A clippy::all -D clippy::undocumented_unsafe_blocks"
HOST_CRATES = """nacre-core nacre-ring abi loader console fdt font pci iommu nacre-fs nacre-files nacre-virtio
    nacre-igb nacre-blk nacre-nvme nacre-gpt nacre-store nacre-fat nacre-net nacre-usb nacre-xhci
    nacre-usbstor nacre-usbnic nacre-report nacre-stick nacre-klog nacre-sha256 nacre-start nacre-posix nacre-linker nacre-heap""".split()
KERNEL_X86 = """block ramdisk-test restart-test storage-bench nvme-write nvme-zero net net-service net-dhcp
    net-tcp net-restart-test net-service,igb net-restart-test,igb bench hw-report nvme-report nvme-save usb
    usb-restart-test usb-report usb,usb-write usb-save rt-report usb-write-test usb-report-test full full-crash full-tls-test
    full-save full-save-crash
    full-nvme-write log-wrap-test usb-write""".split()
# Their builds want the gate of QEMU's test drive.
KERNEL_NVME = ["nvme-restart-test", "full-nvme-crash"]
NVME_GATE = ("NACRE_NVME_SERIAL=NACRE-QEMU-0001 NACRE_NVME_NSID=1 NACRE_NVME_BLOCK=512 "
             "NACRE_NVME_FIRST=2048 NACRE_NVME_COUNT=65536 ")
PROGRAMS = ["", "nvme-write", "nvme-write,usb-crash-test", "nvme-zero", "net-crash-test", "ramdisk-test",
            "usb-crash-test", "usb-report", "usb-save", "nvme-save", "rt-report", "stick-save", "stick-save,usb-crash-test"]
PROGRAMS_X86 = ["usb-write", "usb-write-test", "usb-report-test"]


def host_crates():
    """The crates of `cargo host-test`."""
    alias = re.search(r'^host-test = "test (.*)"$', (ROOT / ".cargo/config.toml").read_text(), re.M)
    words = alias.group(1).split()
    assert words[::2] == ["-p"] * (len(words) // 2), "host-test is more than a list of crates"
    return words[1::2]


def host(name):
    crates = HOST[name] if name in HOST else [c for c in host_crates() if not any(c in p for p in HOST.values())]
    return ["cargo test " + " ".join(f"-p {c}" for c in crates)] + HOST_MORE[name]


def unsafe():
    def clippy(what, features, target):
        return " ".join(filter(None, ["cargo clippy", what, features and f"--features {features}",
                                      f"--target {target}", UNSAFE]))
    runs = ["cargo clippy " + " ".join(f"-p {c}" for c in HOST_CRATES) + f" --all-targets {UNSAFE}"]
    for target in ("aarch64-unknown-none-softfloat", "x86_64-unknown-uefi"):
        runs += [clippy("-p kernel", f, target) for f in ("", "shell")]
    runs += [clippy("-p kernel", f, "x86_64-unknown-uefi") for f in KERNEL_X86]
    runs += [NVME_GATE + clippy("-p kernel", f, "x86_64-unknown-uefi") for f in KERNEL_NVME]
    for target in ("aarch64-unknown-none", "x86_64-unknown-none"):
        runs += [clippy("-p user --bins", f, target) for f in PROGRAMS]
        # What `user` re-exports and the `tls` program is built on, linted on its own (a dependency is not linted by `-p user`).
        runs += [clippy("-p nacre-rt", f, target) for f in ("", "net-crash-test,fixed-layout")]
    # posix/ is a workspace of its own. Its C is not compiled for this (posix/lua/build.rs).
    runs += [f"cargo clippy --manifest-path posix/Cargo.toml -p nacre-libc -p nacre-lua --target {target} "
             "-- -D warnings -D clippy::undocumented_unsafe_blocks"
             for target in ("aarch64-unknown-none", "x86_64-unknown-none")]
    return runs + [clippy("-p user --bins", f, "x86_64-unknown-none") for f in PROGRAMS_X86]


def part(runs, text):
    index, _, count = text.partition("/")
    if not (index.isdecimal() and count.isdecimal() and 1 <= int(index) <= int(count) <= len(runs)):
        sys.exit(f"ci-parts: {text!r} is not I/N with I from 1 to N, N at most {len(runs)}")
    return runs[int(index) - 1::int(count)]


def self_test():
    tested = [w for name in HOST_MORE for w in host(name)[0].split()[3::2]]
    assert sorted(tested) == sorted(host_crates()), "a crate of host-test is in no part, or in two"
    runs = unsafe()
    assert len(set(runs)) == len(runs), "a clippy run is there twice"
    for count in range(1, 9):
        assert sorted(r for i in range(count) for r in part(runs, f"{i + 1}/{count}")) == sorted(runs)
    print(f"ci-parts: self-test passed ({len(tested)} crates, {len(runs)} clippy runs)")


def main():
    args = [a for a in sys.argv[1:] if a != "--list"]
    if args == ["--self-test"]:
        return self_test()
    if len(args) == 2 and args[0] == "host" and args[1] in HOST_MORE:
        runs = host(args[1])
    elif len(args) == 2 and args[0] == "unsafe":
        runs = part(unsafe(), args[1])
    else:
        sys.exit(__doc__)
    for run in runs:
        print(run if "--list" in sys.argv else f"+ {run}", flush=True)
        if "--list" in sys.argv:
            continue
        words = shlex.split(run)
        env = dict(os.environ)
        while "=" in words[0]:
            name, _, value = words.pop(0).partition("=")
            env[name] = value
        done = subprocess.run(words, cwd=ROOT, env=env)
        if done.returncode:
            sys.exit(f"ci-parts: failed: {run}")


if __name__ == "__main__":
    main()
