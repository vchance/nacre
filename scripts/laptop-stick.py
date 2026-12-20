#!/usr/bin/env python3
"""Builds the USB stick that measures a revision on an x86-64 PC
(docs/laptop-measurements.md).

Usage: scripts/laptop-stick.py REVISION

The kernel measured is REVISION's. The measuring itself (the `bench` feature on
a PC) is added to it if it has not got it: the commits of the checked-out
branch marked "Bench-Overlay: laptop" that REVISION lacks are applied to a
private copy of it. Nothing in this repository is changed, and no device is
written. It leaves

    target/laptop/<rev>/EFI/BOOT/BOOTX64.EFI   to copy onto a FAT32 stick
    target/laptop/nacre-bench-<rev>.img        or the whole stick as an image
"""
import importlib.util
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "target", "laptop")
TARGET = "x86_64-unknown-uefi"
MARK = "^Bench-Overlay: laptop$"


def git(*args, cwd=ROOT):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def main():
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        sys.exit(__doc__)
    revision = git("rev-parse", "--verify", sys.argv[1] + "^{commit}")
    short = revision[:7]
    overlay = git("log", "--reverse", "--no-merges", "--format=%H", f"--grep={MARK}", "HEAD", "^" + revision).split()

    source = os.path.join(OUT, "source-" + short)
    shutil.rmtree(source, ignore_errors=True)
    os.makedirs(OUT, exist_ok=True)
    git("clone", "-q", "--shared", "--no-checkout", git("rev-parse", "--git-common-dir"), source)
    git("checkout", "-q", "--detach", revision, cwd=source)
    if overlay:
        applied = subprocess.run(["git", "cherry-pick", "--no-commit", *overlay], cwd=source)
        if applied.returncode:
            sys.exit(f"the measuring code does not apply to {short}: resolve it in {source}")
    print(f"measuring {short}" + (f" with {len(overlay)} commit(s) of measuring code added" if overlay else ""))

    build = os.path.join(OUT, "build")
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--features", "bench",
                    "--target", TARGET, "--target-dir", build],
                   cwd=source, check=True, env=dict(os.environ, NACRE_BENCH_REV=short))
    kernel = os.path.join(build, TARGET, "release", "kernel.efi")

    boot = os.path.join(OUT, short, "EFI", "BOOT")
    os.makedirs(boot, exist_ok=True)
    shutil.copy(kernel, os.path.join(boot, "BOOTX64.EFI"))
    spec = importlib.util.spec_from_file_location("matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
    matrix = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(matrix)
    image = os.path.join(OUT, f"nacre-bench-{short}.img")
    matrix.make_stick(kernel, image)
    print(f"copy  {os.path.join(OUT, short, 'EFI')}  to the top of a FAT32 stick\nimage {image}")


if __name__ == "__main__":
    main()
