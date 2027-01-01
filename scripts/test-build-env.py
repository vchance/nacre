#!/usr/bin/env python3
"""Builds `full` with the environment a careless shell might hold, and reads
the image: what may write is decided by the kernel's features alone
(kernel/build.rs), never by a variable of the caller's.

Also builds `full-nvme-write` and sees `laptop-stick.py --full`'s check refuse
it, so that the check is known to tell the two apart; and, built in a dirty
environment as `--full-write` builds it, sees that option's check pass it and
refuse the reading `full` and the `nvme-write` test build. Writes no device."""

import importlib.util
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGET = "x86_64-unknown-uefi"
# Every name cargo would set for a feature that lets something write or puts a
# test's hooks in, and a whole write gate.
DIRTY = {f"CARGO_FEATURE_{name}": "1" for name in (
    "NVME_WRITE", "FULL_NVME_WRITE", "NVME_ZERO", "FULL_NVME_CRASH", "FULL_CRASH", "USB_RESTART_TEST",
    "RESTART_TEST", "USB_REPORT", "USB_SAVE", "USB_WRITE", "USB_WRITE_TEST",
    "USB_REPORT_TEST", "RAMDISK_TEST", "FULL_NVME_MUTE_TEST")}
# What a stray value of a caller's would be: the hashes of a WebAssembly runner and translator that no file beside the stick has.
WASM = dict(NACRE_WASM_RUNNER_SHA256="ab" * 32, NACRE_WASM_TRANSLATE_SHA256="cd" * 32)
GATE = dict(NACRE_NVME_SERIAL="NACRE-QEMU-0001", NACRE_NVME_NSID="1", NACRE_NVME_BLOCK="512",
            NACRE_NVME_FIRST="2048", NACRE_NVME_COUNT="65536")


# Stands for the revision the stick is made from.
REVISION = "abc1234"


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(ROOT, "scripts", file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build(feature, environment):
    target = os.path.join(ROOT, "target", "build-env")
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--features", feature,
                    "--target", TARGET, "--target-dir", target], cwd=ROOT, check=True, env=environment)
    with open(os.path.join(target, TARGET, "release", "kernel.efi"), "rb") as f:
        return f.read()


def main():
    stick, matrix = load("stick", "laptop-stick.py"), load("matrix", "test-matrix.py")
    # Nothing set: the time servers are the two public ones, as people run it (a test's build says `none`: scripts/test-matrix.py).
    environment = {k: v for k, v in dict(os.environ, **DIRTY, **GATE).items() if k != "NACRE_TIME_SERVERS"}
    reading = build("full", environment)
    # The shell says in its image what the build's setting was: nothing set is the default (the two public servers), which no test's build has.
    if b"NACRE-TIME-SERVERS-DEFAULT" not in reading or b"NACRE-TIME-SERVERS-SET" in reading:
        sys.exit("test-build-env: `full`, built with nothing set, does not say that it has the public time servers")
    try:
        stick.check_full_image(reading, matrix)
    except stick.Refused as why:
        sys.exit(f"test-build-env: `full` built in a dirty environment: {why}")
    # The image of a build that took such values from its environment is refused by the stick's check, and the stick's own builder (which keeps
    # no NACRE_* variable) never takes them.
    stray = build("full", dict(environment, **WASM))
    try:
        stick.check_full_image(stray, matrix)
    except stick.Refused:
        pass
    else:
        sys.exit("test-build-env: `--full` passed an image that holds the hashes of a WebAssembly runner and translator")
    clean = build("full", stick.read_only_environment(dict(environment, **WASM)))
    try:
        stick.check_full_image(clean, matrix)
    except stick.Refused as why:
        sys.exit(f"test-build-env: `full` built as a stick builds it, with stray wasm hashes in the environment: {why}")
    window = dict(serial=GATE["NACRE_NVME_SERIAL"], nsid=1, block=512, first=2048, count=65536)
    writing = build("full-nvme-write", dict(stick.full_write_environment(environment, window), NACRE_FULL_REV=REVISION))
    try:
        stick.check_full_write_image(writing, matrix, window, REVISION)
    except stick.Refused as why:
        sys.exit(f"test-build-env: `full-nvme-write` built as --full-write builds it: {why}")
    for name, check in (("`--full` passed `full-nvme-write`", lambda: stick.check_full_image(writing, matrix)),
                        ("`--full-write` passed the reading `full`",
                         lambda: stick.check_full_write_image(reading, matrix, window, REVISION)),
                        ("`--full-write` passed it as another revision",
                         lambda: stick.check_full_write_image(writing, matrix, window, "def5678")),
                        ("`--full-write` passed the `nvme-write` test build", lambda: stick.check_full_write_image(
                            build("nvme-write", stick.full_write_environment(os.environ, window)), matrix, window,
                            REVISION))):
        try:
            check()
        except stick.Refused:
            continue
        sys.exit(f"test-build-env: {name}")
    print("test-build-env: passed")


if __name__ == "__main__":
    main()
