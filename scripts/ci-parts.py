#!/usr/bin/env python3
"""The two longest pull request checks, each in parts that run at once (ci.yml).

    scripts/ci-parts.py host core|fs|fs-cuts|files|usb|rest   the host tests of some crates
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
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# What takes minutes has a part of its own: the scheduler's tests, the file
# system's, its power cuts, the file service's tests, and the USB controller's hubs.
# On a pull request the file system's long tests run in a short form
# (NACRE_SHORT, ci.yml), and those of DAILY not at all. ci-changed.py says which
# parts a pull request has.
HOST = {
    "core": ["nacre-core"],
    "fs": ["nacre-fs"],
    "fs-cuts": ["nacre-fs"],
    "files": ["nacre-files"],
    "usb": ["nacre-xhci", "nacre-usb", "nacre-usbstor", "nacre-usbnic"],
}
# The files of fs/tests/ that are the part `fs-cuts`: minutes each, and a test
# program runs only after the one before it. Every other file is in `fs` by itself.
FS_CUTS = ["crash", "promises"]
# Run after the crates of the part.
HOST_MORE = {
    # What a hold looks at, with tables of another size (docs/realtime.md 7): the same formulas must fit.
    "core": ["cargo test -p nacre-core --lib --features domains-64 tests::holds"],
    # Cargo runs the examples in the documentation only by themselves. The file system and its service must also build without std.
    "fs": ["cargo test -p nacre-fs --doc", "cargo build -p nacre-fs --lib --no-default-features"],
    "fs-cuts": [],
    "files": ["cargo build -p nacre-files --lib"],
    # docs/design-usb.md stage U5: a fake stick and a hostile one, write build.
    "usb": ["cargo test -p nacre-usbstor --features write", "cargo test -p nacre-usbstor --features write,strict-attention in_the_strict_build"],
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

# Tests of 20 seconds to minutes each: random plans, every cut of a sequence. The
# daily run has them; a pull request (NACRE_SHORT) leaves them out, by these names.
DAILY = {
    "core": ["any_state_is_decided_as_before", "faults_to_be_delivered_again_are_decided_as_before",
             "broken_chains_are_decided_as_before", "revocation_matches_the_search_it_replaced",
             "random_calls_answers_and_ends_keep_the_loans_whole", "random_calls_in_the_windows_lose_nothing",
             "random_calls_keep_the_books_and_leak_nothing"],
    "fs": ["batches_cut_at_every_extent_last_first", "batches_cut_at_every_extent_rotated",
           "a_write_flush_or_read_that_fails_leaves_the_pool_sound", "every_removal_succeeds_on_a_full_pool",
           "histories_on_full_pools", "an_append_never_fails_the_pool_when_making_room_ends_a_version",
           "making_room_tries_only_a_few_commits_it_cannot_give_up"],
    "usb": ["a_hub_pulled_at_every_moment", "a_hub_started_again_leaves_no_device_at_the_default_address",
            "a_hub_whose_requests_fail_or_go_unanswered", "hubs_leave_places_for_the_controllers_ports",
            "pulled_at_every_moment_of_enumeration"],
}
DAILY["fs-cuts"] = DAILY["fs"]

UNSAFE = "-- -A clippy::all -D clippy::undocumented_unsafe_blocks"
HOST_CRATES = """nacre-core nacre-ring abi loader console fdt font pci iommu nacre-fs nacre-files nacre-virtio
    nacre-igb nacre-blk nacre-nvme nacre-gpt nacre-store nacre-fat nacre-net nacre-usb nacre-xhci
    nacre-usbstor nacre-usbnic nacre-report nacre-stick nacre-klog nacre-sha256 nacre-start nacre-posix nacre-linker nacre-heap nacre-timerule""".split()
KERNEL_X86 = """block ramdisk-test restart-test storage-bench nvme-write nvme-zero net net-service net-dhcp
    net-tcp net-restart-test net-service,igb net-restart-test,igb bench hw-report nvme-report nvme-save usb
    usb-restart-test usb-report usb,usb-write usb-save rt-report usb-write-test usb-report-test full full-crash full-tls-test
    full-save full-save-crash full-pearl full-pearl-crash full-desk full-desk-test full-desk-usb
    full-nvme-write full-everyday log-wrap-test usb-write""".split()
# Their builds want the gate of QEMU's test drive.
KERNEL_NVME = ["nvme-restart-test", "full-nvme-crash"]
NVME_GATE = ("NACRE_NVME_SERIAL=NACRE-QEMU-0001 NACRE_NVME_NSID=1 NACRE_NVME_BLOCK=512 "
             "NACRE_NVME_FIRST=2048 NACRE_NVME_COUNT=65536 ")
PROGRAMS = ["", "nvme-write", "nvme-write,usb-crash-test", "nvme-zero", "net-crash-test", "ramdisk-test",
            "usb-crash-test", "usb-report", "usb-save", "nvme-save", "rt-report", "stick-save", "stick-save,usb-crash-test", "pearl-writes", "pearl-writes,usb-crash-test", "nvme-write,never-format,pearl-writes", "desk-test"]
PROGRAMS_X86 = ["usb-write", "usb-write-test", "usb-report-test"]


def host_crates():
    """The crates of `cargo host-test`."""
    alias = re.search(r'^host-test = "test (.*)"$', (ROOT / ".cargo/config.toml").read_text(), re.M)
    words = alias.group(1).split()
    assert words[::2] == ["-p"] * (len(words) // 2), "host-test is more than a list of crates"
    return words[1::2]


def fs_targets(name):
    """What of nacre-fs the part `name` tests, as cargo's options; nothing for a part of other crates."""
    if name == "fs-cuts":
        return "".join(f" --test {test}" for test in FS_CUTS)
    others = sorted(f.stem for f in (ROOT / "fs/tests").glob("*.rs") if f.stem not in FS_CUTS)
    return " --lib" + "".join(f" --test {test}" for test in others) if name == "fs" else ""


def host(name, short=False):
    crates = HOST[name] if name in HOST else [c for c in host_crates() if not any(c in p for p in HOST.values())]
    skip = " --" + "".join(f" --skip {test}" for test in DAILY[name]) if short and name in DAILY else ""
    return ["cargo test " + " ".join(f"-p {c}" for c in crates) + fs_targets(name) + skip] + HOST_MORE[name]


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
    def after(option, name):
        words = host(name)[0].split()
        return [b for a, b in zip(words, words[1:]) if a == option]

    assert set(HOST) < set(HOST_MORE)
    tested = [c for name in HOST_MORE if name != "fs-cuts" for c in after("-p", name)]
    assert sorted(tested) == sorted(host_crates()), "a crate of host-test is in no part, or in two"
    # nacre-fs is in two parts, by its test files. What else cargo would test there, it must not have.
    assert after("-p", "fs") == after("-p", "fs-cuts") == ["nacre-fs"] and " --lib " in host("fs")[0]
    assert sorted(after("--test", "fs") + after("--test", "fs-cuts")) == sorted(f.stem for f in (ROOT / "fs/tests").glob("*.rs"))
    manifest = tomllib.loads((ROOT / "fs/Cargo.toml").read_text(encoding="utf-8"))
    assert "test" not in manifest and not list((ROOT / "fs/tests").glob("*/main.rs")), "a test of nacre-fs that is no file of fs/tests/"
    assert not any((ROOT / "fs" / other).exists() for other in ("examples", "benches", "src/main.rs"))
    untested = {b["path"] for b in manifest["bin"] if b.get("test") is False}
    assert {f"src/bin/{f.name}" for f in (ROOT / "fs/src/bin").iterdir()} == untested, "a program of nacre-fs with tests is in no part"
    # A test of DAILY that is renamed would be back in every pull request, unseen.
    for name, tests in DAILY.items():
        source = "".join(f.read_text(encoding="utf-8") for c in HOST[name] for f in (ROOT / c.removeprefix("nacre-")).rglob("*.rs"))
        for test in tests:
            assert re.search(rf"\bfn {test}\b", source), f"{test} is in DAILY, but is no test of {name}"
        assert " --skip " not in host(name)[0] and host(name, True)[0].count(" --skip ") == len(tests)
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
        runs = host(args[1], os.environ.get("NACRE_SHORT") == "1")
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
