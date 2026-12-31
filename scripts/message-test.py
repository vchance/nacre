#!/usr/bin/env python3
"""The message-interrupt test (ABI 5.2): boots the `message-test` kernel in
QEMU with an Intel 82574 (`e1000e`, which has both MSI and MSI-X) behind a root
port, with interrupt remapping, and checks that `msitest` took one interrupt by
the default `MESSAGE` (MSI-X first) and one by `message::MSI`.

Usage: scripts/message-test.py [--timeout SECONDS] [--no-build]
Builds the kernel with `cargo build -p kernel --target x86_64-unknown-uefi
--features message-test` unless --no-build. Needs qemu-system-x86_64 and OVMF."""
import argparse, os, shutil, subprocess, sys, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXPECT = [
    "msitest: msix (default): interrupt taken",
    "msitest: msi: interrupt taken",
    "msitest: both taken",
    "root: msitest ended",
]
FIRMWARE = ["/usr/share/qemu/edk2-x86_64-code.fd", "/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_CODE.fd"]

ap = argparse.ArgumentParser()
ap.add_argument("--timeout", type=int, default=120)
ap.add_argument("--no-build", action="store_true")
args = ap.parse_args()
if not args.no_build:
    subprocess.check_call(["cargo", "build", "-q", "-p", "kernel", "--target", "x86_64-unknown-uefi",
                           "--features", "message-test"], cwd=ROOT)
efi = os.path.join(ROOT, "target", "x86_64-unknown-uefi", "debug", "kernel.efi")
with tempfile.TemporaryDirectory() as esp:
    os.makedirs(f"{esp}/EFI/BOOT")
    shutil.copy(efi, f"{esp}/EFI/BOOT/BOOTX64.EFI")
    firmware = next(p for p in FIRMWARE if os.path.exists(p))
    command = ["qemu-system-x86_64", "-machine", "q35", "-smp", "1", "-m", "256M", "-nographic", "-net", "none",
               "-no-reboot", "-cpu", "max", "-drive", f"if=pflash,format=raw,readonly=on,file={firmware}",
               "-drive", f"format=raw,file=fat:rw:{esp}",
               "-device", "intel-iommu,intremap=on",
               "-device", "pcie-root-port,id=rp,chassis=1,addr=0x1d.0,hotplug=off",
               "-device", "e1000e,bus=rp,romfile=,mac=52:54:00:12:34:56"]
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, bufsize=1,
                               stdin=subprocess.DEVNULL)
    lines = []

    def read():
        for line in process.stdout:
            line = line.rstrip("\n")
            lines.append(line)
            print(line, flush=True)
            if "[kernel] root exited" in line:
                time.sleep(1)
                process.kill()

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    end = time.time() + args.timeout
    while time.time() < end and process.poll() is None:
        time.sleep(0.5)
    if process.poll() is None:
        print(f"--- timeout after {args.timeout} s", flush=True)
        process.kill()
    reader.join(5)
text = "\n".join(lines)
missing = [e for e in EXPECT if e not in text]
for e in EXPECT:
    print(("ok      " if e not in missing else "MISSING ") + e)
sys.exit(1 if missing else 0)
