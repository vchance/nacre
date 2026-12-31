#!/usr/bin/env python3
"""Which checks of ci.yml a change needs, from the files it touches.

    scripts/ci-changed.py BASE        for the change from BASE to HEAD
    scripts/ci-changed.py --all       every check (the daily run, or by hand)
    scripts/ci-changed.py --self-test

Every pull request has the host tests and the release builds of the kernel. The
rest runs when the change touches its part, and all of it once a day on master
(daily.yml; owner, 2026-12-29). Prints `name=value` lines for $GITHUB_OUTPUT.
A change to the checks themselves needs every check, and so does one whose files
cannot be read.
"""

import importlib.util
import json
import os
import re
import subprocess
import sys

ALL = r"^\.github/workflows/ci\.yml$|^scripts/ci-(changed|parts)\.py$|^rust-toolchain\.toml$"



def std_files():
    """The files of the repository that go into `std` from outside rust-std/, by the list the build goes by."""
    spec = importlib.util.spec_from_file_location("rust_std", os.path.join(os.path.dirname(os.path.abspath(__file__)), "rust-std.py"))
    module = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(module)
    return [name for name in module.COPIED if not name.startswith("rust-std/")]


# A check, and the files (a regular expression, searched for) that need it.
PARTS = {
    # `std` for Nacre: its programs, their outside crates, and what of the repository goes into it.
    "ruststd": r"^rust-std/|^scripts/(rust-std|third-party)\.py$|^deny\.toml$|^\.cargo/|" + "|".join(f"^{re.escape(name)}$" for name in std_files()),
    # The crates.io tree, and the TLS client that is built from it.
    "outside": r"^(third_party|tls|tls-host|tlswire|wasm)/|^deny\.toml$|^THIRD-PARTY-NOTICES$"
               r"|^scripts/(third-party|check-tls|make-vectors|mutate-tls)\.py$|^scripts/update-roots",
    # The C programs: the outside C they are built from, and the build of it.
    "posix": r"^posix(-logic)?/|^scripts/posix-(third-party|float|toolchain)\.py$",
    # The locks and shared memory: each file of core/ with a part for loom.
    "loom": r"^(ring|ringloom|klog)/|^console/(Cargo\.toml|src/stream\.rs|tests/stream_loom\.rs)$|^core/Cargo\.toml$|^core/src/(cores|dma|entropy|frames|ipc|lib|loom_\w+|memory|metrics"
            r"|object|pager|queue|scheduler|serial|shootdown|slots|space|sync|timer|tree|wallclock|world)(\.rs|/)",
    # Start-up under UEFI and what is signed.
    "secureboot": r"^core/src/(tests/)?secureboot\.rs$|^kernel/src/arch/x86_64/(efi|firmware|options)\.rs$"
                  r"|^scripts/(test-secure-boot|laptop-stick|make-image)\.py$",
    # The report builds, and the drivers and programs in them.
    "sticks": r"^(report|stick|nvme|xhci|igb|usbstor|fat)/|^scripts/(laptop-stick|test-laptop-stick|test-write-stick)\.py$"
              r"|^kernel/src/(klog|rtholds)\.rs$|^kernel/build\.rs$"
              r"|^kernel/src/arch/x86_64/(laptop/|(benchreport|hwreport|nvmereport|nvmesave|reporttext|usbfile|varstore)\.rs$)"
              r"|^user/src/bin/(xhci/|(nvme|xhci|igb|usbdisk|usbfat|rtlat)\.rs$|root/usb(look|save|saver|report|reader)\.rs$)",
    # How a program enters the kernel and leaves it, on a real processor.
    "kvm": r"^kernel/src/(trap|percore)\.rs$"
           r"|^kernel/src/arch/x86_64/((user|smp|trampoline|vectors)\.s$|(user|exception|fpu|local|mod|paging|smp|timer)\.rs$)",
}

RELEASE = [
    {"target": "aarch64-unknown-none-softfloat", "profile": "release", "part": "all"},
    {"target": "x86_64-unknown-uefi", "profile": "release", "part": "1/2"},
    {"target": "x86_64-unknown-uefi", "profile": "release", "part": "2/2"},
]
DEBUG = [
    {"target": "aarch64-unknown-none-softfloat", "profile": "debug", "part": "all"},
    {"target": "x86_64-unknown-uefi", "profile": "debug", "part": "all"},
]


def needed(files):
    """The checks for a change to `files`; for None, every one."""
    every = files is None or not files or any(re.search(ALL, f) for f in files)
    wants = {part: every or any(re.search(pattern, f) for f in files) for part, pattern in PARTS.items()}
    return dict(wants, daily=every, kernels=RELEASE + DEBUG if every else RELEASE)


def changed(base):
    """The files between `base` and HEAD, a renamed one by both names; None if git cannot say."""
    run = subprocess.run(["git", "diff", "--name-only", "--no-renames", "-z", base, "HEAD"],
                         capture_output=True, text=True)
    if run.returncode:
        print(f"ci-changed: git diff failed, so every check runs: {run.stderr.strip()}", file=sys.stderr)
        return None
    return [f for f in run.stdout.split("\0") if f]


def self_test():
    def on(*files):
        wants = needed(list(files))
        assert wants["daily"] == (len(wants["kernels"]) == 5)
        return {part for part in PARTS if wants[part]} | ({"daily"} if wants["daily"] else set())

    every = set(PARTS) | {"daily"}
    assert on("docs/a.md", "README.md", "files/src/service.rs") == set()
    assert on("third_party/crates/x/src/lib.rs") == on("tls/Cargo.lock") == on("wasm/Cargo.lock") == {"outside"}
    assert on("deny.toml") == on("scripts/third-party.py") == {"outside", "ruststd"}
    assert on(".cargo/config.toml") == {"ruststd"}
    assert on("rust-std/hello/Cargo.lock") == on("rust-std/deny.toml") == on("scripts/rust-std.py") == {"ruststd"}
    assert all("ruststd" in on(name) for name in ("abi/src/lib.rs", "start/src/lib.rs", "rt/src/blocks.rs", "loader/src/place.rs"))
    assert all("ruststd" in on(name) for name in ("abi/Cargo.toml", "wasm/engine/src/config.rs", "wasm-tools/Cargo.lock"))
    assert "ruststd" not in on("start/tests/start.rs", "rt/src/heap.rs", "loader/src/elf.rs")
    assert on("posix/third_party/lua/src/lvm.c") == on("scripts/posix-third-party.py") == {"posix"}
    assert on("ring/src/doorbell.rs") == on("core/src/scheduler/budget.rs") == {"loom"}
    assert on("core/src/elf.rs") == set()
    assert on("kernel/src/arch/x86_64/options.rs") == {"secureboot"}
    assert on("kernel/src/arch/x86_64/nvmesave.rs") == on("report/src/nvme.rs") == {"sticks"}
    assert on("kernel/src/arch/x86_64/user.s") == {"kvm"}
    assert on("docs/a.md", "ring/src/lib.rs", "tls/src/lib.rs") == {"loom", "outside"}
    # A name that only holds one of these is another file.
    assert on("docs/tls/x.md", "docs/ring/x.md", "kernel/src/arch/aarch64/user.rs") == set()
    assert on(".github/workflows/ci.yml") == on("scripts/ci-parts.py") == every
    assert {p for p, on_ in needed(None).items() if on_ is True} == every
    # Every pattern still names a file that exists, so that a moved one is noticed.
    files = subprocess.run(["git", "ls-files", "-z"], capture_output=True, text=True, check=True).stdout.split("\0")
    for part, pattern in dict(PARTS, all=ALL).items():
        assert any(re.search(pattern, f) for f in files), part
    # Each file of core/ with a part for loom is in `loom`.
    for f in files:
        if re.match(r"core/src/(?!tests/).*\.rs$", f):
            with open(f, encoding="utf-8") as text:
                assert "loom" not in text.read() or re.search(PARTS["loom"], f), f"{f} is not in the pattern of `loom`"
    print("ci-changed: self-test passed")


def main():
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    for name, value in needed(None if sys.argv[1] == "--all" else changed(sys.argv[1])).items():
        print(f"{name}={json.dumps(value)}")


if __name__ == "__main__":
    main()
