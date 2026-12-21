#!/usr/bin/env python3
"""Builds the USB stick that measures a revision on an x86-64 PC
(docs/laptop-measurements.md).

Usage: scripts/laptop-stick.py REVISION
       scripts/laptop-stick.py --hardware-report REVISION
       scripts/laptop-stick.py --nvme-report REVISION

With --hardware-report nothing is measured: the kernel is REVISION's `hw-report`
build, which writes what the PC's PCI tree and DMAR table hold to the stick and
does nothing else (docs/design-nvme.md section 7). It leaves
target/laptop/hwreport-<rev>/EFI and target/laptop/nacre-hwreport-<rev>.img.

With --nvme-report nothing is measured either: the kernel is REVISION's
`nvme-report` build, which hands the PC's NVMe drive to the READ-ONLY driver,
reads LBA 0 to 33 of it (Identify data, the GPT, a SHA-256), and writes one
report file to the stick it was loaded from; never anything to the drive
(docs/laptop-measurements.md). The stick is refused unless the driver in it is
the build with no Write command at all: see `check_read_only`. It leaves
target/laptop/nvmereport-<rev>/EFI and target/laptop/nacre-nvmereport-<rev>.img.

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


# What the NVMe driver says of its build, in the binary, as the program's
# source has it (user/src/bin/nvme.rs, `BUILD`). The write build has the second
# and not the first.
READ_ONLY_MARK = b"driver build: read-only (no Write command exists in this build)"
WRITE_MARK = b"driver build: write"
# The build-time window of the write build (docs/design-nvme.md section 5.2).
GATE_VARIABLES = ("SERIAL", "NSID", "BLOCK", "FIRST", "COUNT")


def read_only_features(features):
    """The features of a stick that touches the owner's disk, or an exit."""
    if any("write" in part for part in features):
        sys.exit(f"refusing to build the NVMe report with {features}: a Write command must not exist in it")
    return features


def read_only_environment(environment):
    """The build environment without the write gate's window, so that nothing
    the owner's shell holds can name a window."""
    return {k: v for k, v in environment.items()
            if not (k.startswith("NACRE_NVME_") and k[len("NACRE_NVME_"):] in GATE_VARIABLES)
            and k != "CARGO_FEATURE_NVME_WRITE"}


def check_read_only(kernel):
    """Exits unless the kernel image holds the driver of the read-only build:
    the driver says which it is in a line of its report, and the write build's
    line is not in this image. Not a proof by itself: the build was made
    without the write feature (read_only_features), and the host tests show
    that build refuses every opcode but Read and Flush."""
    with open(kernel, "rb") as f:
        image = f.read()
    if image.count(READ_ONLY_MARK) != 1:
        sys.exit(f"{kernel}: the read-only driver is not in it exactly once; not a stick for the owner's disk")
    if WRITE_MARK in image:
        sys.exit(f"{kernel}: it holds the write build of the NVMe driver; not a stick for the owner's disk")


def main():
    arguments = sys.argv[1:]
    nvme = arguments[:1] == ["--nvme-report"]
    report = arguments[:1] == ["--hardware-report"]
    if report or nvme:
        del arguments[0]
    if len(arguments) != 1 or arguments[0].startswith("-"):
        sys.exit(__doc__)
    revision = git("rev-parse", "--verify", arguments[0] + "^{commit}")
    short = revision[:7]
    # The report is not added to a revision that lacks it.
    overlay = [] if report or nvme else git("log", "--reverse", "--no-merges", "--format=%H", f"--grep={MARK}", "HEAD",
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
    what = "reporting with" if report or nvme else "measuring"
    print(f"{what} {short}" + (f" with {len(overlay)} commit(s) of measuring code added" if overlay else ""))

    build = os.path.join(OUT, "build-nvmereport" if nvme else "build-hwreport" if report else "build")
    feature, variable = ("nvme-report", "NACRE_NVME_REPORT_REV") if nvme else \
        ("hw-report", "NACRE_REPORT_REV") if report else ("bench", "NACRE_BENCH_REV")
    environment = dict(os.environ, **{variable: short})
    if nvme:
        feature = ",".join(read_only_features([feature]))
        environment = read_only_environment(environment)
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--features", feature,
                    "--target", TARGET, "--target-dir", build],
                   cwd=source, check=True, env=environment)
    kernel = os.path.join(build, TARGET, "release", "kernel.efi")
    if nvme:
        check_read_only(kernel)

    kind = "nvmereport" if nvme else "hwreport"
    folder = f"{kind}-{short}" if report or nvme else short
    boot = os.path.join(OUT, folder, "EFI", "BOOT")
    os.makedirs(boot, exist_ok=True)
    shutil.copy(kernel, os.path.join(boot, "BOOTX64.EFI"))
    spec = importlib.util.spec_from_file_location("matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
    matrix = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(matrix)
    image = os.path.join(OUT, f"nacre-{kind if report or nvme else 'bench'}-{short}.img")
    matrix.make_stick(kernel, image)
    print(f"copy  {os.path.join(OUT, folder, 'EFI')}  to the top of a FAT32 stick\nimage {image}")


if __name__ == "__main__":
    main()
