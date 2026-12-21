#!/usr/bin/env python3
"""Builds the USB stick that measures a revision on an x86-64 PC
(docs/laptop-measurements.md).

Usage: scripts/laptop-stick.py REVISION
       scripts/laptop-stick.py --hardware-report REVISION

With --hardware-report nothing is measured: the kernel is REVISION's `hw-report`
build, which writes what the PC's PCI tree and DMAR table hold to the stick and
does nothing else (docs/design-nvme.md section 7). It leaves
target/laptop/hwreport-<rev>/EFI and target/laptop/nacre-hwreport-<rev>.img.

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
    arguments = sys.argv[1:]
    report = arguments[:1] == ["--hardware-report"]
    if report:
        del arguments[0]
    if len(arguments) != 1 or arguments[0].startswith("-"):
        sys.exit(__doc__)
    revision = git("rev-parse", "--verify", arguments[0] + "^{commit}")
    short = revision[:7]
    # The report is not added to a revision that lacks it.
    overlay = [] if report else git("log", "--reverse", "--no-merges", "--format=%H", f"--grep={MARK}", "HEAD",
                                    "^" + revision).split()

    source = os.path.join(OUT, "source-" + short)
    shutil.rmtree(source, ignore_errors=True)
    os.makedirs(OUT, exist_ok=True)
    git("clone", "-q", "--shared", "--no-checkout", git("rev-parse", "--git-common-dir"), source)
    git("checkout", "-q", "--detach", revision, cwd=source)
    if overlay:
        applied = subprocess.run(["git", "cherry-pick", "--no-commit", *overlay], cwd=source)
        if applied.returncode:
            sys.exit(f"the measuring code does not apply to {short}: resolve it in {source}")
    what = "reporting with" if report else "measuring"
    print(f"{what} {short}" + (f" with {len(overlay)} commit(s) of measuring code added" if overlay else ""))

    build = os.path.join(OUT, "build-hwreport" if report else "build")
    feature, variable = ("hw-report", "NACRE_REPORT_REV") if report else ("bench", "NACRE_BENCH_REV")
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--features", feature,
                    "--target", TARGET, "--target-dir", build],
                   cwd=source, check=True, env=dict(os.environ, **{variable: short}))
    kernel = os.path.join(build, TARGET, "release", "kernel.efi")

    folder = f"hwreport-{short}" if report else short
    boot = os.path.join(OUT, folder, "EFI", "BOOT")
    os.makedirs(boot, exist_ok=True)
    shutil.copy(kernel, os.path.join(boot, "BOOTX64.EFI"))
    spec = importlib.util.spec_from_file_location("matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
    matrix = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(matrix)
    image = os.path.join(OUT, f"nacre-{'hwreport' if report else 'bench'}-{short}.img")
    matrix.make_stick(kernel, image)
    print(f"copy  {os.path.join(OUT, folder, 'EFI')}  to the top of a FAT32 stick\nimage {image}")


if __name__ == "__main__":
    main()
