#!/usr/bin/env python3
"""Boots a measuring stick (scripts/laptop-stick.py) under QEMU with OVMF and
checks the whole way out: the report is saved in the firmware's variables, the
machine restarts, the second boot writes it to the stick, and the file parses.

Usage: test-laptop-stick.py IMAGE [--cores N] [--threads T] [--not-usb]
                            [--memory SIZE] [--screendump FILE]
                            [--kvm] [--max-call-cycles N]
                            [--hardware-report] [--nvme-report [--no-iommu]]
                            [--hot-plug-port [--hot-plug-option]]
                            [--usb-report]

--hardware-report takes the stick of `laptop-stick.py --hardware-report`
instead: one boot, on a machine with an IOMMU and an NVMe drive behind a root
port, whose report is on the stick and whose drive is not written.

--nvme-report takes the stick of `laptop-stick.py --nvme-report`: the same machine, a
Windows-like GPT on the drive, two boots of the stick (the first saves the report
for the second, which writes the file), the file's fields checked against the
disk image, and the disk image compared byte for byte afterwards. With --not-usb
the stick is booted from a SATA disk: it must say so, write nothing and not look
at the drive. With --no-iommu the drive cannot be confined, so it is not handed
out: the report is shown and nothing is saved or written.

The drive's root port has a slot that is not hot-plug capable (a laptop's M.2
slot is soldered), as QEMU's `hotplug=off`. With --hot-plug-port it keeps QEMU's
default, a Hot-Plug Capable slot, which the rule refuses: the report says so and
the drive is not handed out; with --nvme-report also --hot-plug-option, the
stick's NACRE.CFG says `hot-plug-ports=00:03.0` and the drive is handed out.

--usb-report takes the stick of `laptop-stick.py --usb-report`: a machine with
an IOMMU, on whose one USB controller the stick itself is; two boots, and the
report file on the stick. With --not-usb the stick is booted from a SATA disk:
the report is only shown and no file is written.

--self-test needs no image: the record layout, and that laptop-stick.py refuses
an image that can write to a USB stick.

--not-usb boots the image from a SATA disk, where it must write no file.
The guest has N*T processors, never more than the host has. In a guest the
figures are not results and nothing here keeps them.

--kvm runs the guest on the host's x86 processor, which finds what emulation
hides; --max-call-cycles then fails a run whose system call costs more than N
cycles of the time stamp counter.
"""
import argparse
import importlib.util
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, os.path.join(ROOT, "scripts", file))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def empty_variables():
    """An empty variable store for OVMF's 4 MiB build, which QEMU does not
    always ship: the firmware volume and store headers, erased flash after."""
    size, block = 0x84000, 0x1000
    header = bytearray(16) + uuid.UUID("fff12b8d-7696-4c8b-a985-2747075b4f50").bytes_le
    header += struct.pack("<Q4sIHHHBBIIII", size, b"_FVH", 0x0004FEFF, 0x48, 0, 0, 0, 2,
                          size // block, block, 0, 0)
    total = sum(struct.unpack(f"<{len(header) // 2}H", header)) & 0xFFFF
    struct.pack_into("<H", header, 50, -total & 0xFFFF)
    store = uuid.UUID("aaf32c78-947b-439a-a180-2e144ec37792").bytes_le
    store += struct.pack("<IBBHI", 0x40000 - 0x48, 0x5A, 0xFE, 0, 0)
    return bytes(header + store).ljust(size, b"\xff")


def source_record_words():
    """What the kernel says a raw record is: RECORD words, the first the case, and the
    header line it prints above the raw lines. They must agree, and with this script."""
    laptop = os.path.join(ROOT, "kernel", "src", "arch", "x86_64", "laptop")
    record = int(re.search(r"pub const RECORD: usize = (\d+);", open(os.path.join(laptop, "mod.rs")).read())[1])
    header = re.search(r'"\\nraw: ([a-z0-9_ ]+)"', open(os.path.join(laptop, "report.rs")).read())[1].split()
    return record, header


def raw_fields():
    """The values after `raw: round case cores` on each raw line."""
    record, header = source_record_words()
    assert header[:3] == ["round", "case", "cores"], header
    assert len(header) - 3 == record - 1, f"header names {len(header) - 3} values, record has {record - 1}"
    return record - 1


def self_test():
    """Without an image: the kernel's record, its header and the check cannot drift."""
    fields = raw_fields()
    line = "raw: 0 null-own 1 " + " ".join(["5"] * fields)
    text = "\n" + line + "\n"
    found = re.findall(r"^raw: (\d+) (\S+) (\d+) ([\d ]+)\r?$", text, re.MULTILINE)
    assert found and len(found[0][3].split()) == fields, found
    print(f"ok: a record is {fields + 1} words, {fields} values on a raw line")
    laptop, matrix = load("laptop", "laptop-stick.py"), load("matrix", "test-matrix.py")
    with tempfile.TemporaryDirectory() as work:
        kernel = os.path.join(work, "kernel.efi")
        stop = matrix.USB_STOPPED.encode()
        for mark in (None, *matrix.USB_WRITE_MARKS, matrix.USB_STOR_WRITE_MARK, stop):
            with open(kernel, "wb") as f:
                f.write(b"MZ" + bytes(100) + (mark or b"a kernel that reads") + bytes(100))
            try:
                laptop.check_usb_read_only(kernel, matrix)
                refused = False
            except SystemExit:
                refused = True
            assert refused == (mark is not None), mark
    print("ok: a USB report stick is refused with a write mark or the test's stop in it, and only then")
    with tempfile.TemporaryDirectory() as work:
        kernel, stick = os.path.join(work, "kernel.efi"), os.path.join(work, "stick.img")
        for mark in (None, matrix.USB_HOOKS_MARK, matrix.CRASH_MARKS[0], matrix.FIXED_MARK):
            with open(kernel, "wb") as f:
                f.write(b"MZ" + bytes(100) + (mark or b"a kernel that is used") + bytes(100))
            try:
                matrix.make_stick(kernel, stick)
                refused = False
            except SystemExit:
                refused = True
            assert refused == (mark is not None), mark
    print("ok: no stick is made of a kernel with a test build's hooks")
    saves = b"".join((*matrix.USB_WRITE_MARKS, matrix.USB_STOR_WRITE_MARK, laptop.USB_SAVE_MARK))
    with tempfile.TemporaryDirectory() as work:
        kernel = os.path.join(work, "kernel.efi")
        for image, good in [(saves, True), (b"a kernel that reads", False),
                            (saves.replace(laptop.USB_SAVE_MARK, b""), False),
                            *[(saves + mark, False) for mark in matrix.USB_TEST_MARKS]]:
            with open(kernel, "wb") as f:
                f.write(b"MZ" + bytes(100) + image + bytes(100))
            try:
                laptop.check_usb_save(kernel, matrix)
                refused = False
            except SystemExit:
                refused = True
            assert refused != good, image[-40:]
    print("ok: a USB save stick is refused without the writer or with a test's part in it, and only then")
    # The desktop's stick (`--full-desk`): a made-up image that has all it asks for, and then each thing it refuses, alone.
    rev = "0123abc"
    built = f"built from revision {rev};".encode()
    desk = b"".join((laptop.READ_ONLY_MARK, b" nacre-gate: none; ", laptop.NO_BUILT_IN, laptop.DESK_MARK, built))
    cases = [(desk, True), (desk.replace(laptop.DESK_MARK, b""), False), (desk.replace(built, b""), False),
             (desk + built, False), (desk.replace(laptop.NO_BUILT_IN, b""), False), (desk.replace(laptop.READ_ONLY_MARK, b""), False),
             *[(desk + mark, False) for mark in (b"nacre-gate: serial=", laptop.WRITE_MARK, laptop.ZERO_MARK, matrix.DESK_TEST_MARK,
                                                 matrix.USB_STOR_WRITE_MARK, matrix.PEARL_WRITE_MARK, *matrix.USB_WRITE_MARKS,
                                                 *matrix.CRASH_MARKS, matrix.USB_HOOKS_MARK, *matrix.NET_STICK_MARKS)]]
    for image, good in cases:
        try:
            laptop.check_desk_image(image, matrix, rev)
            refused = False
        except laptop.Refused:
            refused = True
        assert refused != good, image
    # With the USB mouse's driver it is `--full-desk-usb`'s, and each stick refuses the other's image.
    for image, usb, good in [(desk + laptop.USB_MOUSE_MARK, True, True), (desk, True, False), (desk + laptop.USB_MOUSE_MARK, False, False),
                             (desk + laptop.USB_MOUSE_MARK + matrix.USB_STOR_WRITE_MARK, True, False)]:
        try:
            laptop.check_desk_image(image, matrix, rev, usb)
            refused = False
        except laptop.Refused:
            refused = True
        assert refused != good, (image, usb)
    print("ok: a desktop stick is refused with a write mark, a gate, a test's hook, no screen program or no revision, and only then")
    return 0


def files_in_root(image):
    """{name: contents} of the root directory of the image's FAT32 partition."""
    with open(image, "rb") as f:
        disk = f.read()
    volume = disk[2048 * 512:]
    sector, per_cluster, reserved, fats = struct.unpack_from("<HBHB", volume, 11)
    fat_sectors, = struct.unpack_from("<I", volume, 36)
    root, = struct.unpack_from("<I", volume, 44)
    data = (reserved + fats * fat_sectors) * sector

    def chain(cluster):
        out = b""
        while 2 <= cluster < 0x0FFFFFF8:
            at = data + (cluster - 2) * per_cluster * sector
            out += volume[at:at + per_cluster * sector]
            cluster = struct.unpack_from("<I", volume, reserved * sector + 4 * cluster)[0] & 0x0FFFFFFF
        return out

    found, long = {}, {}
    directory = chain(root)
    for at in range(0, len(directory), 32):
        entry = directory[at:at + 32]
        if entry[0] == 0:
            break
        if entry[0] == 0xE5:
            long = {}
        elif entry[11] == 0x0F:
            long[entry[0] & 0x1F] = (entry[1:11] + entry[14:26] + entry[28:32]).decode("utf-16-le")
        else:
            short = entry[:8].decode("latin-1").rstrip() + "." + entry[8:11].decode("latin-1").rstrip()
            name = "".join(long[n] for n in sorted(long)).split("\0")[0] or short
            high, low, size = struct.unpack_from("<H", entry, 20)[0], *struct.unpack_from("<HI", entry, 26)
            if not entry[11] & 0x18:
                found[name] = chain(high << 16 | low)[:size]
            long = {}
    return found


def with_options(image, options):
    """The same stick with `options` as \\EFI\\BOOT\\NACRE.CFG, made again the
    way scripts/test-matrix.py makes a stick, from the kernel on it."""
    matrix = load("matrix", "test-matrix.py")
    with open(image, "rb") as f:
        disk = f.read()
    volume = disk[2048 * 512:]
    reserved, = struct.unpack_from("<H", volume, 14)
    fat_sectors, = struct.unpack_from("<I", volume, 36)
    data = (reserved + 2 * fat_sectors) * 512
    # Clusters 2, 3, 4 are the root, EFI and BOOT directories; the kernel is
    # BOOTX64.EFI, the first file of BOOT, from cluster 5 on.
    entry = volume[data + 2 * 512:data + 3 * 512][2 * 32:3 * 32]
    assert entry[:11] == b"BOOTX64 EFI", entry
    size, = struct.unpack_from("<I", entry, 28)
    kernel = volume[data + 3 * 512:data + 3 * 512 + size]
    sectors = matrix.SECTORS - matrix.FIRST_LBA - 33 - 1
    return matrix.gpt_disk(matrix.fat32_volume(kernel, sectors, options))


def check_report(text, cores, threads):
    """What is wrong with a report's text."""
    problems = []
    if "report: begin" not in text or "report: end" not in text:
        return ["the report is cut off"]
    if f"cores used {cores} of {cores * threads} logical processors ({threads} threads" not in text:
        problems.append("wrong core count")
    if "; complete." not in text:
        problems.append("not complete")
    if "THESE FIGURES ARE NOT RESULTS" not in text:
        problems.append("an emulator was not recognised")
    raw = re.findall(r"^raw: (\d+) (\S+) (\d+) ([\d ]+)\r?$", text, re.MULTILINE)
    rounds = {int(r[0]) for r in raw}
    cases = {(r[1], int(r[2])) for r in raw}
    counts = [c for c in (1, 2, 4, 8) if c <= cores]
    expected = {(name, c) for c in counts for name in
                ("spin-own", "null-own", "null-shared", "null-own-off", "null-shared-off",
                 "unmap-1", "unmap-16", "unmap-512", "delete-16")}
    expected |= {("pagein", c) for c in (1, 2, 4, 6) if c <= cores}
    if rounds != set(range(5)) or cases != expected or len(raw) != 5 * len(expected):
        problems.append(f"raw lines: {len(raw)}, rounds {sorted(rounds)}, "
                        f"missing {expected - cases}, extra {cases - expected}")
    if any(len(r[3].split()) != raw_fields() or r[3].split()[0] == "0" for r in raw):
        problems.append("a raw line with a rate of zero or a field missing")
    for name, c in expected:
        if not re.search(rf"^{name} +{c} +\d+ +\d+\.\.\d+ ", text, re.MULTILINE):
            problems.append(f"no summary of {name} x{c}")
    if not re.search(r"^invlpg 64 +\d+ \+ +\d+ = ", text, re.MULTILINE) or "CR3 reload" not in text:
        problems.append("no M4 table")
    return problems


def direct_io_works(directory):
    """Whether files in `directory` can be opened with O_DIRECT (not tmpfs)."""
    try:
        os.close(os.open(os.path.join(directory, "direct-probe"), os.O_CREAT | os.O_WRONLY | os.O_DIRECT))
        return True
    except (OSError, AttributeError):
        return False
    finally:
        try:
            os.unlink(os.path.join(directory, "direct-probe"))
        except OSError:
            pass


class NotLoaded(Exception):
    """The firmware did not load the image, so nothing of it ran."""


class Machine:
    def __init__(self, work, image, args, tag="", fresh_variables=True, drive_of=None, readonly=False):
        """`tag` names this machine's log; `fresh_variables` False keeps the
        firmware variables of the last machine of `work`; `drive_of` is an earlier
        machine whose NVMe drive (and what it held first) this one has; `readonly`
        attaches the stick write-protected."""
        self.log = os.path.join(work, f"serial{tag}.log")
        variables = os.path.join(work, "vars.fd")
        if fresh_variables:
            with open(variables, "wb") as f:
                f.write(empty_variables())
        matrix = load("matrix", "test-matrix.py")
        monitor = os.path.join(work, f"monitor{tag}")
        disk = ["-device", "ide-hd,drive=stick"] if args.not_usb else \
            ["-device", "qemu-xhci", "-device", "usb-storage,drive=stick,removable=on"]
        stick = f"if=none,id=stick,format=raw,file={image}" + (",readonly=on" if readonly else "")
        if args.kvm and direct_io_works(work):
            # The firmware polls the USB controller flat out, and under KVM on the
            # hosted runners (nested virtualisation) the controller's answer then
            # waits on a hop from QEMU's block thread pool back to its main
            # thread: a read that ought to take microseconds takes a tenth of a
            # second, and about half the boots never got the kernel off the
            # stick ("BdsDxe: failed to load ... Not Found", or no message
            # for minutes). Linux AIO has no such hop: 12 of 12 probe boots loaded, against 4 of 12.
            stick += ",cache.direct=on,aio=native"
        smp = f"{args.cores * args.threads},sockets=1,cores={args.cores},threads={args.threads}"
        machine = "q35"
        if args.usb_report:
            machine += ",kernel-irqchip=split" if args.kvm else ""
            disk += ["-device", "intel-iommu,intremap=on"]
        if args.hardware_report or args.nvme_report or args.nvme_bench:
            # KVM remaps interrupts only with the split irqchip.
            machine += ",kernel-irqchip=split" if args.kvm else ""
            self.drive = os.path.join(work, "nvme.img")
            if drive_of:
                self.drive, self.before = drive_of.drive, drive_of.before
            elif args.nvme_bench:
                # The matrix's test drive: its Nacre partition is the gate's window.
                matrix.make_disk(self.drive)
                with open(self.drive, "rb") as f:
                    self.before = f.read()
            else:
                self.before = bytes(matrix.windows_gpt())
                with open(self.drive, "wb") as f:
                    f.write(self.before)
            # The stick is booted, not whatever is on the drive.
            disk[-1] += ",bootindex=0"
            # QEMU's root port advertises a Hot-Plug Capable slot unless told
            # not to. A laptop's M.2 slot is soldered: the default model is a
            # port with no hot-plug, which the rule hands a drive out behind.
            # --hot-plug-port keeps QEMU's default, which the rule refuses.
            root_port = "" if args.hot_plug_port else ",hotplug=off"
            disk += ([] if args.no_iommu else ["-device", "intel-iommu,intremap=on"]) + [
                     "-device", "pcie-root-port,id=rp0,chassis=1,addr=3" + root_port,
                     "-drive", f"if=none,id=disk,format=raw,file={self.drive}",
                     "-device", "nvme,serial=NACRE-QEMU-0001,drive=disk,bus=rp0"]
        command = (
            ["qemu-system-x86_64", "-machine", machine, *(["-enable-kvm", "-cpu", "host"] if args.kvm else []), "-smp", smp, "-m", args.memory, "-display", "none",
             "-net", "none", "-serial", "file:" + self.log, "-monitor", f"unix:{monitor},server,nowait",
             "-drive", f"if=pflash,format=raw,readonly=on,file={matrix.firmware()}",
             "-drive", f"if=pflash,format=raw,file={variables}",
             "-drive", stick, *disk])
        print("qemu:", " ".join(command), flush=True)
        self.process = subprocess.Popen(command)
        self.monitor = monitor

    def text(self):
        try:
            with open(self.log, encoding="utf-8", errors="replace") as f:
                return f.read()
        except FileNotFoundError:
            return ""

    def wait(self, wanted, seconds):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            text = self.text()
            if re.search(wanted, text):
                return
            if "BdsDxe: failed to load" in text:
                print("the firmware's last words:\n" + text[-1500:], flush=True)
                raise NotLoaded
            if "kernel panic" in text or "fault:" in text or self.process.poll() is not None:
                break
            time.sleep(0.5)
        raise RuntimeError(f"no {wanted!r}; the log ends:\n" + self.text()[-3000:])

    def command(self, line):
        with socket.socket(socket.AF_UNIX) as s:
            s.connect(self.monitor)
            s.recv(1000)
            s.sendall((line + "\n").encode())
            time.sleep(1)

    def stop(self):
        self.process.terminate()
        self.process.wait(10)


def boot(work, image, args):
    """Boots the stick, saves the report, and boots it again."""
    machine = Machine(work, image, args)
    try:
        machine.wait("SAVED in firmware memory|NOT SAVED", args.timeout)
        if "NOT SAVED" in machine.text():
            raise RuntimeError("not saved:\n" + machine.text()[-2000:])
        if args.screendump:
            time.sleep(2)
            machine.command(f"screendump {os.path.abspath(args.screendump)} -f png")
        machine.command("sendkey ret")
        if args.not_usb:
            machine.wait("NOT written: this was not loaded from a USB device", 120)
        else:
            machine.wait("removed from firmware memory", 180)
    finally:
        machine.stop()
        print(f"log: {machine.log}")
    return machine.log


def usb_report(work, image, args):
    """The problems with what the USB report stick did, and wrote."""
    machine = Machine(work, image, args)
    try:
        if args.not_usb:
            machine.wait("NOT WRITTEN: this was not loaded from a USB device", args.timeout)
        else:
            machine.wait("usb report: SAVED in firmware memory", args.timeout)
            machine.wait("written: USBREPORT-", 300)
        time.sleep(1)
    finally:
        machine.stop()
        print(f"log: {machine.log}")
    files = {n: c for n, c in files_in_root(image).items() if n.startswith("USBREPORT-")}
    if args.not_usb:
        return [f"files written: {list(files)}"] if files else []
    if len(files) != 1:
        return [f"expected one report on the stick, found {list(files)}"]
    (name, content), = files.items()
    text = content.decode("ascii")
    print(f"on the stick: {name}, {len(content)} bytes\n{text}")
    wanted = ("nacre USB report, revision ", "handed out, confined", ": claimed,", ": mass storage",
              "FAT32 volume: ", "read twice are the same", "done", "report: end")
    problems = [f"missing {line!r}" for line in wanted if line not in text]
    if "revision unknown" in text:
        problems.append("the report does not say its revision")
    return problems


def hardware_report(work, image, args):
    """One boot of a report stick: the problems with what it left."""
    machine = Machine(work, image, args)
    try:
        if args.not_usb:
            machine.wait("NOT written: this was not loaded from a USB device", args.timeout)
        else:
            machine.wait("Hold the power button", args.timeout)
        time.sleep(1)
    finally:
        machine.stop()
        print(f"log: {machine.log}")
    with open(machine.drive, "rb") as f:
        problems = [] if f.read() == machine.before else ["THE NVMe DRIVE CHANGED"]
    files = {n: c for n, c in files_in_root(image).items() if n.startswith("HWREPORT-")}
    if args.not_usb:
        return problems + ([f"files written: {list(files)}"] if files else [])
    if len(files) != 1:
        return problems + [f"expected one report on the stick, found {list(files)}"]
    (name, content), = files.items()
    text = content.decode("ascii")
    print(f"on the stick: {name}, {len(content)} bytes\n{text}")
    # The report reads no NACRE.CFG: it says what the rule does with no options.
    refused = args.hot_plug_port
    wanted = (
        "== summary ==",
        "VMD/RST: no such function seen",
        "NVMe: 01:00.0 1b36:0010",
        "Some(RootPort)",
        # A Hot-Plug Capable slot is refused unless NACRE.CFG names the port.
        *(("port slot Hot-Plug Capable: yes", "today: not handed out (HotPlug)") if refused else
          ("today: Confined { unit: 0, weaker: false }", "port slot Hot-Plug Capable: no")),
        "the kernel would drive it",
        "== DMAR ==",
        "report: end",
    )
    return problems + [f"missing {line!r}" for line in wanted if line not in text]


def nvme_report(work, image, args):
    """The problems with what the NVMe report stick did, and wrote."""
    import hashlib
    # A drive behind a Hot-Plug Capable slot is refused, as with no IOMMU.
    refused = args.hot_plug_port and not args.hot_plug_option
    machine = Machine(work, image, args)
    try:
        if args.not_usb:
            machine.wait("nacre NVMe report: NOT RUN: this was not loaded from a USB device", args.timeout)
            time.sleep(3)
        elif args.no_iommu or refused:
            machine.wait("==== nvme report ends ====", args.timeout)
            time.sleep(15)
        else:
            machine.wait("nvme report: SAVED in firmware memory", args.timeout)
            machine.wait("Hold the power button", 300)
        time.sleep(1)
    finally:
        machine.stop()
        print(f"log: {machine.log}")
    log = machine.text()
    with open(machine.drive, "rb") as f:
        problems = [] if f.read() == machine.before else ["THE NVMe DRIVE CHANGED"]
    files = {n: c for n, c in files_in_root(image).items() if n.startswith("NVMEREPORT-")}
    if args.not_usb or args.no_iommu or refused:
        problems += [f"files written: {list(files)}"] if files else []
        if args.not_usb and ("hello from nacre" in log or "nvr:" in log):
            problems.append("the kernel went on past the entry point")
        if refused:
            problems += [f"missing {w!r} in the log" for w in
                         ("pci 0000:01:00.0: behind a bridge: not handed out (reason 12)",)
                         if w not in log]
        if args.no_iommu or refused:
            problems += [f"missing {w!r} in the log" for w in
                         ("nvr: status: nothing written", "NOT WRITTEN: the drive was not touched")
                         if w not in log]
            if "SAVED" in log or "controller reset" in log:
                problems.append("a report of an untouched drive was saved, or the drive was reset")
        return problems
    if len(files) != 1:
        return problems + [f"expected one report on the stick, found {list(files)}"]
    (name, content), = files.items()
    text = content.decode("ascii")
    print(f"on the stick: {name}, {len(content)} bytes\n{text}")
    before = machine.before
    # The ranges read after LBA 0 to 33: the backup GPT, 64 blocks each side of
    # the Nacre partition, and the EFI system, reserved and recovery partitions
    # whole (Windows-like disk:
    # the Nacre partition is blocks 2048 up to the recovery partition, which is
    # 2048 blocks and then 4096 blocks of room).
    disk_blocks = len(before) // 512
    recovery = disk_blocks - 4096
    ranges = []
    for what, first, count in (
            ("backup GPT", disk_blocks - 33, 33),
            ("EFI system partition (partition 1)", 34, 128),
            ("reserved partition (partition 2)", 162, 32),
            ("blocks before the Nacre partition (partition 4)", 2048 - 64, 64),
            ("blocks after the Nacre partition (partition 4)", recovery, 64),
            ("recovery partition (partition 5)", recovery, 2048)):
        digest = hashlib.sha256(before[first * 512:(first + count) * 512]).hexdigest()
        ranges.append(f"sha256 of {what}, LBA {first} to {first + count - 1} ({count} blocks, {count * 512} bytes): {digest}")
    # The Pearl check: the first and last 64 KiB (128 blocks) of the window,
    # which is blocks 2048 to the recovery partition. Whatever the window holds
    # of the disk image, the report must say it.
    window = before[2048 * 512:recovery * 512]
    pool_bytes = len(window) // 4096 * 4096
    head, tail = window[:65536], window[pool_bytes - 65536:pool_bytes]
    state = lambda b: "zero" if not any(b) else "present" if b[:8] == b"PearlLB\0" else "other"
    start, end = state(window[:4096]), state(window[pool_bytes - 4096:pool_bytes])
    verdict = ("formatted pool" if start == end == "present" else
               "window is zero" if not any(head) and not any(tail) else "window holds unknown data")
    pearl = (
        f"pearl: label at start: {start}",
        f"pearl: label at end: {end}",
        f"pearl: window all-zero in first 128 blocks: {'yes' if not any(head) else 'no'}",
        f"pearl: window all-zero in last 128 blocks: {'yes' if not any(tail) else 'no'}",
        f"pearl: {verdict}",
    )
    # The depth probe: four shapes, seven passes each (report::PROBE_PASSES), a pass a power of two of reads.
    probe = 0
    for each, most in ((65536, 128 << 20), (65536, 128 << 20), (4096, 16 << 20), (4096, 16 << 20)):
        reads = min(len(window), most) // each
        probe += 7 * (1 << reads.bit_length() - 1) * each // 512
    for shape in ("64 KiB in order", "64 KiB scattered", "4 KiB in order", "4 KiB scattered"):
        if not re.search(rf"depth probe: {shape}: (\d+ \(\d+\), ){{5}}\d+ \(\d+\); \d+ reads a pass, \d+ all zero, passes agree", text):
            problems.append(f"no depth probe line for {shape}")
    total = 34 + 33 + 128 + 32 + 64 + 64 + 2048 + 256 + probe
    wanted = (
        "nacre NVMe read-only report, revision",
        "no Write, no Flush, no other command was sent to the drive",
        "no Flush, no Write, no other LBA",
        "driver build: read-only (no Write command exists in this build)",
        "pci 0000:01:00.0: behind a bridge: may be handed out",
        "[kernel] pci 0000:01:00.0: handed out, confined",
        "model: QEMU NVMe Ctrl",
        "serial number: NACRE-QEMU-0001",
        "firmware: ",
        "controller version 1.4.0",
        f"namespace 1: {len(before) // 512} blocks of 512 bytes",
        "mbr: entry 1 type 0xee (GPT protective)",
        "header CRC ok",
        "entries CRC ok",
        "(EFI system partition)",
        "(Microsoft reserved)",
        "(Windows basic data)",
        "(Windows recovery)",
        'name "EFI system partition"',
        'name "Basic data"',
        'name "nacre"',
        'name "Recovery"',
        "found: mbr true, gpt true, 5 partitions",
        f"sha256 of LBA 0 to 33 (34 blocks, {34 * 512} bytes): {hashlib.sha256(before[:34 * 512]).hexdigest()}",
        *ranges,
        *pearl,
        f"blocks read: {total} of at most {total}",
        "controller reset: done",
        "status: complete",
        "report: end",
    )
    problems += [f"missing {line!r}" for line in wanted if line not in text]
    for forbidden in ("controller reset: FAILED", "STOPPED", "WRONG"):
        if forbidden in text:
            problems.append(f"the report says {forbidden!r}")
    return problems


def bench_files(image):
    return {n: c for n, c in files_in_root(image).items() if n.startswith("BENCH-")}


def bench_text_problems(machine, name, text, log):
    """What is wrong with the report file `text` against what the run printed."""
    problems = []
    if "\r\n" not in text or text.replace("\r\n", "").count("\n"):
        problems.append("the file's line ends are not all CR LF")
    run = log[:log.find("==== bench report begins ====")].replace("\r", "")
    flat = text.replace("\r\n", "\n")
    for prefix in ("bench: ", "files: timing: "):
        lines = [l for l in run.splitlines() if l.startswith(prefix)]
        if not lines:
            problems.append(f"no {prefix!r} lines in the run")
        problems += [f"{name} lacks {l!r}" for l in lines if l + "\n" not in flat]
    for want in ("nacre storage bench report, revision matrix", "nvme: nacre-gate: serial=NACRE-QEMU-0001 nsid=1 block=512 first=2048 count=65536;",
                 "only inside the gate's window", "run: complete", "pool opened again: holds what the bench wrote", "report: end"):
        if want not in flat:
            problems.append(f"{name} lacks {want!r}")
    return problems


def outside_window(machine, matrix):
    with open(machine.drive, "rb") as f:
        after = f.read()
    layout = matrix.SMALL
    outside = lambda d: (d[:layout.first * 512], d[(layout.first + layout.count) * 512:])
    return [] if outside(after) == outside(machine.before) else ["THE NVMe DRIVE CHANGED OUTSIDE THE GATE'S WINDOW"]


def until_saved(machine, args):
    """Waits for the report to be saved and the restart to be set up, then stops the machine
    before the restart, so that the next phase starts from what the firmware kept."""
    machine.wait("bench report: SAVED in firmware memory; BootNext is this stick", args.timeout)
    machine.stop()
    print(f"log: {machine.log}")


def case_normal(work, image, args, matrix):
    """The run, the restart that boots this stick again (BootNext), the file, the marker gone, and a
    third boot that runs the bench again with nothing left over."""
    machine = Machine(work, image, args)
    problems = []
    try:
        machine.wait("bench report: SAVED in firmware memory; BootNext is this stick", args.timeout)
        machine.wait("bench report: written: BENCH-NVME-matrix.TXT", 300)
        time.sleep(1)
        second = machine.text()
        after_second = sorted(bench_files(image))
        # The third boot: a restart that is nobody's BootNext.
        machine.command("system_reset")
        machine.wait(r"(?s)bench report: written.*bench report: boot: BootNext absent.*bench report: SAVED in firmware memory; BootNext is this stick", 400)
    finally:
        machine.stop()
        print(f"log: {machine.log}")
    log = machine.text()
    if second.count("hello from nacre") != 1:
        problems.append(f"the kernel ran {second.count('hello from nacre')} times by the second boot; once is the bench's run")
    if second.count("bench report: boot: BootNext absent") != 2 or "BootNext present" in log:
        problems.append("BootNext was not consumed by the second boot (or is set at the third)")
    if log.count("hello from nacre") != 2:
        problems.append("the third boot did not run the bench again")
    files = bench_files(image)
    problems += outside_window(machine, matrix)
    # The marker of the run is gone when the file is written, and made again by the third run.
    if after_second != ["BENCH-NVME-matrix.TXT"]:
        problems.append(f"after the second boot the stick holds {after_second}, not only the report")
    if sorted(files) != ["BENCH-NVME-matrix.TXT", "BENCH-RUN.MRK"]:
        return problems + [f"after the third boot the stick holds {sorted(files)}"]
    text = files["BENCH-NVME-matrix.TXT"].decode("ascii")
    print(f"on the stick: BENCH-NVME-matrix.TXT, {len(text)} bytes\n{text}")
    return problems + bench_text_problems(machine, "the file", text, log)


def case_write_fails(work, image, args, matrix):
    """The second boot cannot write the stick (write-protected): it stops, says so, does not restart
    and does not run the kernel; the report is still in the variables, and a writable boot writes it."""
    until_saved(Machine(work, image, args), args)
    problems = []
    second = Machine(work, image, args, tag="-ro", fresh_variables=False, readonly=True)
    try:
        second.wait("bench report: NOT written", 120)
        time.sleep(25)
    finally:
        second.stop()
        print(f"log: {second.log}")
    log = second.text()
    if log.count("bench report: boot:") != 1 or "hello from nacre" in log:
        problems.append("it restarted or ran the kernel after the write failed")
    if [n for n in bench_files(image) if n.endswith(".TXT")]:
        problems.append(f"files on the stick: {sorted(bench_files(image))}")
    third = Machine(work, image, args, tag="-rw", fresh_variables=False)
    try:
        third.wait("bench report: written: BENCH-NVME-matrix.TXT", 120)
    finally:
        third.stop()
        print(f"log: {third.log}")
    if "BENCH-NVME-matrix.TXT" not in bench_files(image) or "BENCH-RUN.MRK" in bench_files(image):
        problems.append("the report was not kept in the variables")
    return problems + outside_window(third, matrix)


def case_variables_lost(work, image, args, matrix):
    """The variables are lost across the restart: the marker on the stick keeps the bench from running
    again by itself, and says so; the boot after that runs it."""
    until_saved(Machine(work, image, args), args)
    problems = []
    second = Machine(work, image, args, tag="-lost", fresh_variables=True)
    try:
        second.wait("bench report: NOT RUN: a run started on this stick and left no report", 120)
        time.sleep(25)
    finally:
        second.stop()
        print(f"log: {second.log}")
    log = second.text()
    if "hello from nacre" in log or "nvme:" in log:
        problems.append("the bench ran again by itself")
    if "BENCH-RUN.MRK" in files_in_root(image):
        problems.append("the marker was not removed")
    third = Machine(work, image, args, tag="-again", fresh_variables=False)
    try:
        third.wait("bench report: SAVED in firmware memory", args.timeout)
    finally:
        third.stop()
        print(f"log: {third.log}")
    return problems + outside_window(third, matrix)


def case_stale(work, image, args, matrix):
    """A report of another revision is in the variables: it is written under its own revision's name,
    and then this revision's bench runs."""
    if not args.other_image:
        print("stale: skipped (no --other-image: a bench kernel of another revision)")
        return []
    other = os.path.join(work, "other.img")
    shutil.copy(args.other_image, other)
    until_saved(Machine(work, other, args), args)
    problems = []
    second = Machine(work, image, args, tag="-new", fresh_variables=False)
    try:
        second.wait("bench report: written: BENCH-NVME-matrix.TXT", args.timeout + 300)
        time.sleep(1)
    finally:
        second.stop()
        print(f"log: {second.log}")
    log = second.text()
    if "bench report: STALE" not in log:
        problems.append("no STALE line")
    names = sorted(bench_files(image))
    if names != ["BENCH-NVME-matrix.TXT", "BENCH-NVME-other.TXT"]:
        problems.append(f"on the stick: {names}")
    return problems + outside_window(second, matrix)


def case_not_usb(work, image, args, matrix):
    """Loaded from a disk that is not USB: the bench runs, says NOT SAVED, and does not restart or write."""
    saved = args.not_usb
    args.not_usb = True
    try:
        machine = Machine(work, image, args)
        try:
            machine.wait("bench report: NOT SAVED \\(this was not loaded from a USB device", args.timeout)
            machine.wait("all programs done", 60)
            time.sleep(25)
        finally:
            machine.stop()
            print(f"log: {machine.log}")
    finally:
        args.not_usb = saved
    log = machine.text()
    problems = []
    if log.count("hello from nacre") != 1 or "SAVED in firmware memory" in log:
        problems.append("it restarted or saved")
    if bench_files(image):
        problems.append("it wrote files")
    return problems + outside_window(machine, matrix)


CASES = {"normal": case_normal, "write-fails": case_write_fails, "variables-lost": case_variables_lost,
         "stale": case_stale, "not-usb": case_not_usb}


def nvme_bench(work, image, args):
    """The problems with what the storage bench stick did and wrote: the image is the matrix's bench
    kernel (the write build with `storage-bench`, the matrix's gate, NACRE_STORAGE_BENCH_REV=matrix) on
    a stick. Each case starts from a fresh copy of it, a fresh drive and firmware variables."""
    matrix = load("matrix", "test-matrix.py")
    problems = []
    for name in ([args.case] if args.case else CASES):
        directory = os.path.join(work, name)
        os.makedirs(directory)
        stick = os.path.join(directory, "stick.img")
        shutil.copy(image, stick)
        print(f"== {name}", flush=True)
        for problem in CASES[name](directory, stick, args, matrix):
            problems.append(f"{name}: {problem}")
    return problems


def check_cost(text, ceiling):
    found = re.search(r"^program: cycles of a VERSION call +(\d+) ", text, re.MULTILINE)
    if not found:
        return ["the report says nothing of what a system call costs"]
    print(f"a system call: {found[1]} cycles, at most {ceiling} allowed")
    return [] if int(found[1]) <= ceiling else [f"a system call costs {found[1]} cycles"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", nargs="?")
    parser.add_argument("--self-test", action="store_true", help="check the record layout; no image")
    parser.add_argument("--cores", type=int, default=4)
    parser.add_argument("--threads", type=int, default=2)
    parser.add_argument("--not-usb", action="store_true")
    # More than 4 GiB, so that the kernel is loaded above it, as on a laptop.
    parser.add_argument("--memory", default="6G")
    parser.add_argument("--screendump", help="keep a picture of the first page of the report")
    parser.add_argument("--timeout", type=int, default=900)
    parser.add_argument("--kvm", action="store_true")
    parser.add_argument("--max-call-cycles", type=int)
    parser.add_argument("--hardware-report", action="store_true")
    parser.add_argument("--nvme-report", action="store_true")
    parser.add_argument("--usb-report", action="store_true")
    parser.add_argument("--nvme-bench", action="store_true",
                        help="the matrix's storage bench kernel: runs, saves, restarts, writes BENCH-NVME-matrix.TXT")
    parser.add_argument("--case", choices=["normal", "write-fails", "variables-lost", "stale", "not-usb"],
                        help="with --nvme-bench, one case (default: all)")
    parser.add_argument("--other-image", help="with --nvme-bench, a stick of a bench kernel of another revision (the stale case)")
    parser.add_argument("--no-iommu", action="store_true")
    parser.add_argument("--hot-plug-port", action="store_true",
                        help="the drive's root port has a Hot-Plug Capable slot (refused)")
    parser.add_argument("--hot-plug-option", action="store_true",
                        help="with --nvme-report --hot-plug-port, the stick's NACRE.CFG names the port")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.image:
        parser.error("an image is needed")
    load("matrix", "test-matrix.py").refuse_mac_boots()
    if args.cores * args.threads > os.cpu_count():
        sys.exit("more guest processors than the host has")
    work = tempfile.mkdtemp(prefix="nacre-stick-")
    image = os.path.join(work, "stick.img")
    if args.hardware_report or args.nvme_report or args.nvme_bench or args.usb_report:
        shutil.copy(args.image, image)
        if args.hot_plug_option:
            with open(image, "wb") as f:
                f.write(with_options(args.image, b"hot-plug-ports=00:03.0\n"))
        problems = (nvme_bench if args.nvme_bench else nvme_report if args.nvme_report else
                    usb_report if args.usb_report else hardware_report)(work, image, args)
        for problem in problems:
            print("WRONG:", problem)
        print("ok" if not problems else "failed")
        return 1 if problems else 0
    # The firmware of some hosts now and then fails to load the image.
    for attempt in range(3):
        shutil.copy(args.image, image)
        try:
            log = boot(work, image, args)
            break
        except NotLoaded:
            if attempt == 2:
                raise RuntimeError("the firmware did not load the image, three times")
            print("the firmware did not load the image: again")
    files = {n: c for n, c in files_in_root(image).items() if n.startswith("BENCH-")}
    if args.not_usb:
        problems = [f"files written: {list(files)}"] if files else []
    else:
        problems = [] if len(files) == 1 else [f"expected one report on the stick, found {list(files)}"]
        for name, content in files.items():
            print(f"on the stick: {name}, {len(content)} bytes")
            problems += check_report(content.decode("ascii"), args.cores, args.threads)
            if args.max_call_cycles:
                # A boot on a processor: its figures are worth keeping in the log.
                print(content.decode("ascii"))
                problems += check_cost(content.decode("ascii"), args.max_call_cycles)
        # The serial port's copy is the same, and the runner for Arm reads it.
        runner = load("runner", "bench-kernel.py")
        if ("delete-16", 1) not in runner.parse(log):
            problems.append("bench-kernel.py does not read the serial log")
    for problem in problems:
        print("WRONG:", problem)
    print("ok" if not problems else "failed", "(emulated: no figure from this run is a result)")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
