#!/usr/bin/env python3
"""Which checks of ci.yml a change needs, from the files it touches.

    scripts/ci-changed.py BASE        for the change from BASE to HEAD
    scripts/ci-changed.py --all       every check (the daily run, or by hand)
    scripts/ci-changed.py --self-test

A pull request is to have its answer in 15 minutes at most (owner, 2026-12-31):
it has the release builds of the kernel, and the host tests and short checks of
what it touches. What takes longer is the daily run's on master (daily.yml),
whatever the change. A change to the checks themselves has all of the host
tests' parts, and one whose files cannot be read every check that a pull request
can have. To try a changed job of the daily run before it is merged, start
`ci.yml` by hand on the branch. Prints `name=value` lines for $GITHUB_OUTPUT.
"""

import importlib.util
import json
import os
import re
import subprocess
import sys
import tomllib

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
            r"|object|pager|queue|scheduler|serial|shootdown|slots|space|sync|tally|timer|tree|wallclock|world)(\.rs|/)",
}

# The parts of the host tests (scripts/ci-parts.py) that a pull request has only
# when it touches their crates, or what those are built from. The others, `core`
# and `rest`, every pull request has.
HOST = {
    "fs": ["fs"],
    "fs-cuts": ["fs"],
    "files": ["files"],
    "usb": ["xhci", "usb", "usbstor", "usbnic"],
}
# What every crate is built with.
COMMON = r"^Cargo\.(toml|lock)$|^\.cargo/"

RELEASE = [
    {"target": "aarch64-unknown-none-softfloat", "profile": "release", "part": "all"},
    {"target": "x86_64-unknown-uefi", "profile": "release", "part": "1/2"},
    {"target": "x86_64-unknown-uefi", "profile": "release", "part": "2/2"},
]
DEBUG = [
    {"target": "aarch64-unknown-none-softfloat", "profile": "debug", "part": "all"},
    {"target": "x86_64-unknown-uefi", "profile": "debug", "part": "all"},
]


def built_from(crates):
    """The folders of `crates` and of the crates of ours they depend on, and the files elsewhere that their source names."""
    found, files, todo = set(), set(), list(crates)
    while todo:
        crate = todo.pop()
        if crate in found:
            continue
        found.add(crate)
        with open(os.path.join(crate, "Cargo.toml"), "rb") as text:
            manifest = tomllib.load(text)
        for table in [manifest, *manifest.get("target", {}).values()]:
            for kind in ("dependencies", "dev-dependencies", "build-dependencies"):
                todo += [os.path.normpath(os.path.join(crate, d["path"]))
                         for d in table.get(kind, {}).values() if isinstance(d, dict) and "path" in d]
        # `include_str!` and `#[path]`: a file of another folder.
        for folder, _, names in os.walk(crate):
            for name in names:
                if name.endswith(".rs"):
                    with open(os.path.join(folder, name), encoding="utf-8") as text:
                        for path in re.findall(r'"((?:\.\./)+[^"\n]+)"', text.read()):
                            path = os.path.normpath(os.path.join(folder, path))
                            if os.path.isfile(path):
                                files.add(path)
    return found, files


def host_parts(files):
    """The parts of the host tests for a change to `files`."""
    parts = ["core", "rest"]
    for part, crates in HOST.items():
        folders, others = built_from(crates)
        if any(re.search(COMMON, f) or f in others or any(f.startswith(d + "/") for d in folders) for f in files):
            parts.append(part)
    return parts


def fuzz_builds(files):
    """Whether a change to `files` can stop a fuzz target from compiling: fuzz/, what its crates are built from, and
    the trees that the TLS crates take theirs from."""
    folders, others = built_from(["fuzz"])
    return any(re.search(COMMON + r"|^(tls|third_party)/", f) or f in others or any(f.startswith(d + "/") for d in folders)
               for f in files)


def needed(files, daily=False):
    """The checks of a pull request that changes `files` (None: not known); with `daily`, every one there is."""
    every = daily or not files
    wants = {part: every or any(re.search(pattern, f) for f in files) for part, pattern in PARTS.items()}
    wants["fuzz"] = every or any(re.search(ALL, f) for f in files) or fuzz_builds(files)
    return dict(wants, daily=daily, host=["core", "rest", *HOST] if every or any(re.search(ALL, f) for f in files) else host_parts(files),
                kernels=RELEASE + DEBUG if daily else RELEASE)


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
        assert wants["daily"] is False and wants["kernels"] == RELEASE
        return {part for part in PARTS if wants[part]}

    def host(*files):
        return set(needed(list(files))["host"]) - {"core", "rest"}

    every = set(PARTS)
    assert on("docs/a.md", "README.md", "files/src/service.rs") == set()
    assert on("third_party/crates/x/src/lib.rs") == on("tls/Cargo.lock") == on("wasm/Cargo.lock") == {"outside"}
    assert on("deny.toml") == on("scripts/third-party.py") == {"outside", "ruststd"}
    assert on(".cargo/config.toml") == {"ruststd"}
    assert on("rust-std/hello/Cargo.lock") == on("rust-std/deny.toml") == on("scripts/rust-std.py") == {"ruststd"}
    assert all("ruststd" in on(name) for name in ("abi/src/lib.rs", "start/src/lib.rs", "rt/src/blocks.rs", "loader/src/place.rs"))
    assert all("ruststd" in on(name) for name in ("abi/Cargo.toml", "wasm/engine/src/config.rs", "wasm/engine/src/kind.rs", "wasm-tools/Cargo.lock"))
    assert "ruststd" not in on("start/tests/start.rs", "rt/src/heap.rs", "loader/src/elf.rs")
    assert on("posix/third_party/lua/src/lvm.c") == on("scripts/posix-third-party.py") == {"posix"}
    assert on("ring/src/doorbell.rs") == on("core/src/scheduler/budget.rs") == {"loom"}
    assert on("core/src/elf.rs") == set()
    assert on("kernel/src/arch/x86_64/options.rs") == on("report/src/nvme.rs") == set()
    assert host("docs/a.md", "kernel/src/main.rs", "console/src/shell.rs", "core/src/elf.rs") == set()
    assert host("fs/src/fs.rs") == {"fs", "fs-cuts", "files"}
    assert host("files/src/service.rs") == host("user/src/bin/root.rs") == host("rt/src/blocks.rs") == {"files"}
    assert host("usb/src/lib.rs") == host("xhci/src/tests.rs") == {"usb"}
    assert host("Cargo.lock") == host(".cargo/config.toml") == host("scripts/ci-parts.py") == set(HOST)
    assert on("docs/a.md", "ring/src/lib.rs", "tls/src/lib.rs") == {"loom", "outside"}
    for name in ("fuzz/fuzz_targets/console.rs", "console/src/pointer.rs", "console/tests/common/invariants.rs", "abi/src/lib.rs",
                 "tls/Cargo.lock", ".github/workflows/ci.yml"):
        assert needed([name])["fuzz"], name
    assert not needed(["docs/a.md", "kernel/src/main.rs", "README.md"])["fuzz"]
    assert needed(None)["fuzz"]
    # A name that only holds one of these is another file.
    assert on("docs/tls/x.md", "docs/ring/x.md", "kernel/src/arch/aarch64/user.rs") == set()
    assert on(".github/workflows/ci.yml") == on("scripts/ci-parts.py") == set()
    assert {p for p, on_ in needed(None).items() if on_ is True} == every | {"fuzz"}
    # The daily run has everything.
    assert {p for p, on_ in needed(None, daily=True).items() if on_ is True} == every | {"fuzz", "daily"}
    assert set(needed(None, daily=True)["host"]) == set(needed(None)["host"]) == {"core", "rest", *HOST}
    assert needed(None, daily=True)["kernels"] == RELEASE + DEBUG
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
    for name, value in (needed(None, daily=True) if sys.argv[1] == "--all" else needed(changed(sys.argv[1]))).items():
        print(f"{name}={json.dumps(value)}")


if __name__ == "__main__":
    main()
