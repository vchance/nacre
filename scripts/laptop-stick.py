#!/usr/bin/env python3
"""Builds the USB stick that measures a revision on an x86-64 PC
(docs/laptop-measurements.md).

Usage: scripts/laptop-stick.py REVISION
       scripts/laptop-stick.py --hardware-report REVISION
       scripts/laptop-stick.py --nvme-report REVISION
       scripts/laptop-stick.py --usb-report REVISION
       scripts/laptop-stick.py --usb-save REVISION
       scripts/laptop-stick.py --nvme-save REVISION
       scripts/laptop-stick.py --rt-report REVISION
       scripts/laptop-stick.py --nvme-write NVMEREPORT-<rev>.TXT REVISION
       scripts/laptop-stick.py --nvme-zero NVMEREPORT-<rev>.TXT REVISION
       scripts/laptop-stick.py --nvme-bench NVMEREPORT-<rev>.TXT REVISION
       scripts/laptop-stick.py --full [--nvme-off] REVISION
       scripts/laptop-stick.py --full-pearl REVISION
       scripts/laptop-stick.py --full-desk REVISION
       scripts/laptop-stick.py --full-desk-usb REVISION
       scripts/laptop-stick.py --full-wasm RUNNER TRANSLATOR REVISION
       scripts/laptop-stick.py --everyday RUNNER TRANSLATOR NVMEREPORT-<rev>.TXT REVISION
       scripts/laptop-stick.py --full-write --wasm RUNNER TRANSLATOR NVMEREPORT-<rev>.TXT REVISION
       scripts/laptop-stick.py --full-write NVMEREPORT-<rev>.TXT REVISION
       scripts/laptop-stick.py --compare BEFORE AFTER

With --compare nothing is built: two reports of one laptop, made by two runs of
one build, are compared line by line (docs/laptop-write-setup.md section 7).
Exit status 0 only if every hash and the partition table are equal.

With --full nothing is measured: the kernel is REVISION's plain `full`
(docs/design-one-kernel.md), built with nothing of the caller's environment that
changes what is compiled. It is refused unless its NVMe driver is the one with no
Write command, its gate is none, and it holds no code that writes a USB stick and
no test's hooks: see `check_full_image`. It leaves
target/laptop/full-<rev>/EFI and target/laptop/nacre-full-<rev>.img. With
--nvme-off the option `nvme=off` is compiled in, so that no NVMe drive is claimed
whatever the stick's NACRE.CFG says or whether it is read (Secure Boot); it
leaves full-nvmeoff-<rev>/EFI and nacre-full-nvmeoff-<rev>.img.

With --full-pearl the kernel is REVISION's `full-pearl` (docs/design-pearl-sticks.md 7.1; docs/making-a-pearl-stick.md): `full` whose
`usbdisk` may also write inside a Pearl pool on a USB stick, and nothing else. Its NVMe driver is read-only and it holds no serial number. It is built
with no NACRE_* variable, and refused unless `check_pearl_image` passes (the Pearl write mark exactly once, none of the FAT writer, make program, table
writer, NVMe write or zeroing build, test hooks or stops). Only the kernel comes out (`EFI/BOOT/BOOTX64.EFI`, with its SHA-256); no image is made:
the stick is made by `nacre-fs mkstick --device --boot-file`, on the person's own computer, from this file. The workflow `pearl-stick.yml` does
this on a hosted runner, and builds that tool.

With --full-desk the kernel is REVISION's `full-desk`, the first desktop (docs/design-ui.md 9a to 9c): the console, the shell, windows, the disk and
the files, with no network and no USB driver, and the built-in PS/2 keyboard. Its NVMe driver is read-only and it holds no serial number. It is built
with no NACRE_* variable of the caller's, says its revision at the start, and is refused unless `check_desk_image` passes: see there. It leaves
target/laptop/fulldesk-<rev>/EFI and target/laptop/nacre-fulldesk-<rev>.img; `pearl-stick.yml` builds it on a hosted runner too.

With --full-desk-usb the kernel is REVISION's `full-desk-usb` (docs/design-ui.md 9d): the same desktop with a USB keyboard and a USB mouse on the
ports that `usb-keyboard=` and `usb-mouse=` of the stick's EFI/BOOT/NACRE.CFG name, or where none is named on the devices the console asks about
or that are the only ones of their kind, and no network and no stick's driver. It is refused by the same
check, which asks for the mouse's driver in it and refuses it in `--full-desk`'s. It leaves fulldeskusb-<rev>/EFI and nacre-fulldeskusb-<rev>.img.

With --full-wasm the kernel is the same plain read-only `full`, built with the SHA-256 of two files
(RUNNER, the WebAssembly runner, and TRANSLATOR, the translator: docs/design-wasm-direct.md section 7), which it
holds exactly once; the files are read once, hashed, and put as WASMRUN.BIN and TRANSLAT.BIN beside EFI, in
target/laptop/fullwasm-<rev>/. The image (target/laptop/nacre-fullwasm-<rev>.img) does not hold them. No other
stick holds those hashes: `--full` refuses an image that does. LIMIT: this kernel's NVMe driver has no Write
command, so on a computer whose pool lies on an NVMe drive nothing can be copied into it, `wasm setup` and
`run x.wasm` end in "the file system takes no writes", and no .wasm starts; it works where the pool takes writes
(a virtio disk). For an NVMe drive use `--full-write --wasm RUNNER TRANSLATOR NVMEREPORT-<rev>.TXT REVISION`: the
stick that writes the drive (below), with the same hashes, the same two files beside EFI (fullwritewasm-<rev>/),
and the same refusals; it holds the drive's serial number as --full-write does.

With --full-write the kernel is REVISION's `full-nvme-write`, whose shell writes
files on the drive's Nacre partition (docs/design-laptop-write.md). THIS STICK
WRITES TO THE DRIVE. The window comes from a report as for --nvme-write below,
never typed, and the report must also say that the partition holds a formatted
pool: a stick for everyday use formats nothing. The image passes what --full asks
of one, the driver aside, and what --nvme-write asks of the driver and its gate:
see `check_full_write_image`. --nvme-off is not taken with it. It leaves
target/laptop/fullwrite-<rev>/EFI and target/laptop/nacre-fullwrite-<rev>.img,
which hold the drive's serial number: they are not to be published or committed.

With --everyday the kernel is REVISION's `full-everyday` (docs/design-laptop-write.md 7): `--full-write --wasm` that also writes inside an existing
Pearl pool on a USB stick, as `--full-pearl` does. THIS STICK WRITES TO THE DRIVE AND TO PEARL STICKS. It takes the same arguments as
--full-write --wasm, refuses what that refuses, and the image must hold the marks of exactly those two writers: see `check_everyday_image`. It leaves
target/laptop/everyday-<rev>/ (EFI, WASMRUN.BIN, TRANSLAT.BIN, STARTCHK) and target/laptop/nacre-everyday-<rev>.img, which hold the drive's serial
number: they are not to be published or committed.

The report that --full-write and --everyday are made from says what the partition held when it was made. `pearl: formatted pool` of an earlier
report may be of a volume that this revision cannot read, or that was erased since: it is a condition for making the stick, and no promise. The
kernel formats nothing, whatever the partition holds, and reads the partition table itself at every start.

No stick's build takes anything of the caller's environment that changes what
is compiled, and none is made where a cargo configuration would: see
`compiles` and `check_cargo_config`.

With --hardware-report nothing is measured: the kernel is REVISION's `hw-report`
build, which writes what the PC's PCI tree and DMAR table hold to the stick and
does nothing else (docs/design-nvme.md section 7). It leaves
target/laptop/hwreport-<rev>/EFI and target/laptop/nacre-hwreport-<rev>.img.

With --nvme-report nothing is measured either: the kernel is REVISION's
`nvme-report` build, which hands the PC's NVMe drive to the READ-ONLY driver,
reads LBA 0 to 33 of it (Identify data, the GPT, a SHA-256), and the first and last 64 KiB of the Nacre
partition, which say whether it holds a formatted Pearl pool, times reads of the
first 128 MiB of that partition with 1 to 16 in flight, and writes one
report file to the stick it was loaded from; never anything to the drive
(docs/laptop-measurements.md). The stick is refused unless the driver in it is
the build with no Write command at all: see `check_read_only`. It leaves
target/laptop/nvmereport-<rev>/EFI and target/laptop/nacre-nvmereport-<rev>.img.

With --usb-report the kernel is REVISION's `usb-report` build, which looks at
the PC's USB controllers and the sticks on them, only reads them, and writes one
report file to the stick it was loaded from (docs/design-usb.md 10.5). The
stick is refused if the image can write to a USB stick: see `check_usb_read_only`.
It leaves target/laptop/usbreport-<rev>/EFI and
target/laptop/nacre-usbreport-<rev>.img.

With --usb-save the kernel is REVISION's `usb-save` build (docs/design-usb.md
10.7). THIS STICK'S KERNEL WRITES TO A USB STICK: it looks as --usb-report does,
then saves what it saw as a new file on the one stick that has an empty file
NACRE.RPT in its root. It writes no firmware variable and does not restart. It
leaves target/laptop/usbsave-<rev>/EFI and target/laptop/nacre-usbsave-<rev>.img.

With --nvme-save the kernel is REVISION's `nvme-save` build (docs/design-usb.md
10.8). It looks at the drive as --nvme-report does, with the same READ-ONLY
driver, and then saves that report as --usb-save saves its own: THIS STICK'S
KERNEL WRITES TO A USB STICK, a new file NVMEREP.TXT (then NVMEREP1.TXT, ...)
on the one stick that has NACRE.RPT in its root. One start, no firmware
variable, no restart. It leaves target/laptop/nvmesave-<rev>/EFI and
target/laptop/nacre-nvmesave-<rev>.img.

With --rt-report the kernel is REVISION's `rt-report` build
(docs/realtime-measurement.md). It measures how late priority threads run and
the longest times a core could not switch threads, with no driver for any drive
in it, and saves the report as --usb-save saves its own: THIS STICK'S KERNEL
WRITES TO A USB STICK, a new file RTREPORT.TXT (then RTREPORT1.TXT, ...) on the
one stick that has NACRE.RPT in its root. It leaves
target/laptop/rtreport-<rev>/EFI and target/laptop/nacre-rtreport-<rev>.img.

NACRE_LAPTOP_OUT names another folder than target/laptop for everything made.

With --nvme-write the kernel is REVISION's `nvme-write` build, whose driver may
write to the drive inside one window and nowhere else; with --nvme-zero it is
REVISION's `nvme-zero` build, the clearing stick, which shows what it is about to
erase, waits for a typed line, zeroes that window once, makes an empty volume in
it and serves nothing (docs/laptop-write-setup.md). The window is not typed in: it is read
from a NVMEREPORT file that the read-only report stick wrote, which must show
exactly one partition of the Nacre type, a good partition table, and a window
that stays off the backup GPT; serial number, namespace, block size, first
block and count come from it. The built image must hold the matching build line
and the gate's own text (`nacre-gate: ...;`) exactly once, with the numbers of
the report, or the stick is refused. The two builds are never combined. They
leave target/laptop/nvmewrite-<rev>/EFI (or nvmezero-<rev>) and
target/laptop/nacre-nvmewrite-<rev>.img (or nacre-nvmezero-<rev>.img).

With --nvme-bench the kernel is REVISION's `nvme-write` build with `storage-bench`
(docs/storage-bench.md): the same gate and window as --nvme-write, and the client on
the pool is the storage bench, which writes and reads files inside the window
and prints its figures on the screen. It also has them written, once the run has ended
(a restart in between, in which the drive is not started), to the stick it was loaded
from as BENCH-NVME-<rev>.TXT: every `bench:` and `files: timing:` line, the pool-reopen
verdict, the gate line and the revision. That file goes only to the stick's FAT volume. It is a write stick: the owner builds and
runs it, in the window and with the checks of docs/laptop-write-setup.md. It leaves
target/laptop/nvmebench-<rev>/EFI and target/laptop/nacre-nvmebench-<rev>.img.

The kernel measured is REVISION's. The measuring itself (the `bench` feature on
a PC) is added to it if it has not got it: the commits of the checked-out
branch marked "Bench-Overlay: laptop" that REVISION lacks are applied to a
private copy of it. Nothing in this repository is changed, and no device is
written. It leaves

    target/laptop/<rev>/EFI/BOOT/BOOTX64.EFI   to copy onto a FAT32 stick
    target/laptop/nacre-bench-<rev>.img        or the whole stick as an image
"""
import hashlib
import importlib.util
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.abspath(os.environ.get("NACRE_LAPTOP_OUT") or os.path.join(ROOT, "target", "laptop"))
TARGET = "x86_64-unknown-uefi"
MARK = "^Bench-Overlay: laptop$"


def git_environment(environment):
    """Without the caller's GIT_DIR, GIT_WORK_TREE and the rest, which would
    have git work on another repository than the folder it is run in."""
    return {k: v for k, v in environment.items() if not k.startswith("GIT_")}


def git(*args, cwd=None):
    return subprocess.run(["git", *args], cwd=cwd or ROOT, check=True, capture_output=True, text=True,
                          env=git_environment(os.environ)).stdout.strip()


def check_source(source, revision):
    """Raises `Refused` unless `source` holds its own checkout of exactly
    `revision`: without its own Cargo.toml cargo builds whatever workspace is
    above the folder."""
    if not os.path.isfile(os.path.join(source, "Cargo.toml")):
        raise Refused(f"{source} has no Cargo.toml of its own")
    top = git("rev-parse", "--show-toplevel", cwd=source)
    if os.path.realpath(top) != os.path.realpath(source):
        raise Refused(f"{source} is not a checkout of its own (git says {top})")
    head = git("rev-parse", "HEAD", cwd=source)
    if head != revision:
        raise Refused(f"{source} holds {head}, not {revision}")
    # The files themselves, which HEAD says nothing of.
    changed = git("status", "--porcelain", "--untracked-files=all", cwd=source)
    if changed:
        raise Refused(f"{source} is not as {revision} has it: {changed.splitlines()[0]!r}")


def make_source(revision):
    """A private copy of the repository at `revision`, under `OUT`."""
    source = os.path.join(OUT, "source-" + revision[:7])
    shutil.rmtree(source, ignore_errors=True)
    os.makedirs(OUT, exist_ok=True)
    common = os.path.join(ROOT, git("rev-parse", "--git-common-dir"))
    git("clone", "-q", "--shared", "--no-checkout", common, source)
    git("checkout", "-q", "--detach", revision, cwd=source)
    check_source(source, revision)
    return source


# What the NVMe driver says of its build, in the binary, as the program's
# source has it (user/src/bin/nvme.rs, `BUILD`). The write build has the second
# and not the first.
READ_ONLY_MARK = b"driver build: read-only (no Write command exists in this build)"
WRITE_MARK = b"driver build: write"
# The zeroing stick's, which is a write build that serves nobody.
ZERO_MARK = b"driver build: zero ("
# What it says before it asks for the line without which it writes nothing
# (user/src/bin/nvme/clear.rs, `ask`).
ASK_MARK = b"nvz: THIS STICK ERASES ONE PARTITION OF THIS COMPUTER'S DRIVE."
# Only a test's driver says it, one that turns down a call of the root task's
# (user/src/blockserve.rs).
INFO_MUTE_MARK = b"INFO-MUTE TEST"
# The build-time window of the write build (docs/design-nvme.md section 5.2).
GATE_VARIABLES = ("SERIAL", "NSID", "BLOCK", "FIRST", "COUNT")
# The type of a Nacre pool partition, as the report prints it.
NACRE_TYPE = "48b6bc8e-8ee2-4916-8b74-dcfd944aabca"
RECOVERY_TYPE = "de94bba4-06d1-4d40-a16a-bfd50179d6ac"
# What a report stick has hashed whole since this: an older report has no such
# line and parses all the same.
WHOLE_TYPES = {"c12a7328-f81f-11d2-ba4b-00a0c93ec93b": "EFI system partition",
               "e3c9e316-0b5c-4db8-817d-f92df00215ae": "reserved partition"}
# The backup GPT: its 32 blocks of entries and its header, at the end of the
# drive, on 512-byte blocks. A window may not reach them
# (nacre_nvme::guard).
BACKUP_BLOCKS = 33


# A whole hash line: the name (none for the first blocks), the range, the digest.
HASH_LINE = re.compile(r"sha256 of (?:(.+?), )?LBA (\d+) to (\d+) \((\d+) blocks, (\d+) bytes\): ([0-9a-f]{64})")
# The name the hash line of LBA 0 to 33 is given here.
FIRST_BLOCKS = "LBA 0 to 33"


def report_lines(text):
    return [line.strip() for line in text.replace("\r", "").split("\n")]


def hash_lines(lines):
    """The hash lines of a report by name. Raises `Refused` for a damaged one
    or a name that is there twice."""
    found = {}
    for line in lines:
        if not line.startswith("sha256 of"):
            continue
        m = HASH_LINE.fullmatch(line)
        if not m:
            raise Refused(f"the report has a damaged hash line: {line!r}")
        name = m.group(1) or f"LBA {m.group(2)} to {m.group(3)}"
        if name in found:
            raise Refused(f"the report has two hash lines of {name}")
        found[name] = line
    return found


class Refused(Exception):
    """The report or the build is not one a write stick may be made from."""


def parse_report(text):
    """The window a NVMEREPORT file names: serial, nsid, block, first, count.
    Raises `Refused` unless the file is a complete report of the read-only
    build, whose partition table checks, with exactly one partition of the
    Nacre type, which nothing else overlaps and which stays off the backup
    GPT."""
    lines = report_lines(text)

    def one(pattern, what):
        found = [m for m in (re.fullmatch(pattern, line) for line in lines) if m]
        if len(found) != 1:
            raise Refused(f"the report has {len(found)} lines for {what}, not one")
        return found[0]

    def has(text):
        return any(line.startswith(text) for line in lines)

    if READ_ONLY_MARK.decode() not in lines or has("driver build: write") or has("driver build: zero"):
        raise Refused("this is not the report of the read-only build")
    if "status: complete" not in lines or has("status: STOPPED") or "report: end" not in lines:
        raise Refused("the report does not say 'status: complete'")
    # What a report that lost lines says of itself.
    if has("(CUT SHORT") or has("INCOMPLETE") or has("lines left out"):
        raise Refused("the report says it is not whole")
    if not any("header CRC ok" in line for line in lines) or "gpt: entries CRC ok" not in lines:
        raise Refused("the report does not show a partition table whose CRCs are right")
    if not has("controller reset: done"):
        raise Refused("the report does not say the controller was reset")
    serial = one(r"serial number: (\S.*?)", "the serial number").group(1)
    if serial == "?" or not serial.isprintable():
        raise Refused(f"the serial number is not readable: {serial!r}")
    namespace = one(r"namespace (\d+): (\d+) blocks of (\d+) bytes, \d+ MiB", "the namespace")
    nsid, blocks, block = (int(namespace.group(i)) for i in (1, 2, 3))
    if block not in (512, 4096):
        raise Refused(f"the block size is {block}, not 512 or 4096")
    parts = []
    for line in lines:
        m = re.fullmatch(r"gpt: partition (\d+) type ([0-9a-f-]{36}) \(.*?\), id \S+, LBA (\d+) to (\d+), .*", line)
        if m:
            parts.append((int(m.group(1)), m.group(2), int(m.group(3)), int(m.group(4))))
        elif NACRE_TYPE in line.lower() or re.match(r"(?i)\W*gpt\W*partition\b", line):
            # A partition that is not counted could be a second Nacre one, or
            # one over the window.
            raise Refused(f"the report has a partition line that does not parse: {line!r}")
    for line in lines:
        m = re.fullmatch(r"found: mbr \w+, gpt \w+, (\d+) partitions", line)
        if m and int(m.group(1)) != len(parts):
            raise Refused(f"the report found {m.group(1)} partitions and lists {len(parts)}: lines are missing from it")
    ours = [p for p in parts if p[1] == NACRE_TYPE]
    if len(ours) != 1:
        raise Refused(f"the report shows {len(ours)} partitions of the Nacre type; a stick is made for exactly one")
    number, _, first, last = ours[0]
    if last < first:
        raise Refused("the Nacre partition ends before it starts")
    count = last - first + 1
    back = blocks - (1 + -(-16384 // block))
    if first < 34 or first + count > back:
        raise Refused(f"the partition (LBA {first} to {last}) reaches the start of the disk or the backup GPT (LBA {back} on)")
    for other, _, a, b in parts:
        if other != number and a <= last and b >= first:
            raise Refused(f"partition {other} (LBA {a} to {b}) overlaps the Nacre partition")
    # The before and after comparison (docs/laptop-write-setup.md section 7)
    # needs these lines, which only a report stick built from this branch prints.
    wanted = ["backup GPT", "blocks before the Nacre partition", "blocks after the Nacre partition"]
    wanted += [f"recovery partition (partition {n})" for n, kind, _, _ in parts if kind == RECOVERY_TYPE]
    hashes = hash_lines(lines)
    missing = [w for w in [FIRST_BLOCKS, *wanted]
               if not any(name == w or name.startswith(w + " (partition ") for name in hashes)
               and not any(re.match(rf"not read, larger than \d+ GiB: {re.escape(w)},", line) for line in lines)]
    if missing:
        raise Refused("the report lacks the hash lines of " + ", ".join(missing) + ": the report must come from a "
                      "report stick built from this branch (the older ones do not hash the backup GPT, the "
                      "recovery partition or the blocks around the window); build one and make a new report")
    # What a report stick built since the Pearl check says of the window; an
    # older report has no such line and parses all the same. It is information,
    # not a condition: the zeroing stick looks at the window itself.
    verdicts = [line for line in lines if line in PEARL_VERDICTS or line.startswith("pearl: window holds unknown data")
                or line.startswith("pearl: formatted pool")]
    pearl = verdicts[-1][len("pearl: "):] if len(verdicts) == 1 else None
    return dict(serial=serial, nsid=nsid, block=block, first=first, count=count, blocks=blocks, pearl=pearl,
                partition=number)


def unhashed(text):
    """The EFI system and reserved partitions of a report's table that it has
    no hash line of."""
    lines = report_lines(text)
    found = (re.fullmatch(r"gpt: partition (\d+) type ([0-9a-f-]{36}) .*", line) for line in lines)
    wanted = [f"{WHOLE_TYPES[m.group(2)]} (partition {m.group(1)})" for m in found if m and m.group(2) in WHOLE_TYPES]
    hashes = hash_lines(lines)
    return [w for w in wanted if w not in hashes]


# The verdict lines of the report's Pearl check (nvme/src/report.rs `verdict`),
# less the two that carry a detail.
PEARL_VERDICTS = ("pearl: formatted pool", "pearl: window is zero", "pearl: window not checked")


def full_window(text):
    """`parse_report`'s window, for a stick whose shell writes files: the
    report must also say that the partition holds a formatted pool, both of its
    labels valid. Plain use never formats the owner's partition, and the file
    service would format one that is all zero. It must also hash the EFI system
    and reserved partitions, or the comparison after the run would not see a
    write to them."""
    window = parse_report(text)
    if missing := unhashed(text):
        raise Refused("the report has no hash line of the " + " and the ".join(missing) + ": make a new one with a "
                      "report stick built from this revision")
    if window["pearl"] != "formatted pool":
        said = "nothing certain" if window["pearl"] is None else repr(window["pearl"])
        raise Refused(f"the report says {said} of the Nacre partition, not 'formatted pool': this stick formats "
                      "nothing and is made only for a partition that holds a pool")
    return window


def expected_hashes(text):
    """The names of the hash lines a report of this partition table has."""
    parts = [m for m in (re.fullmatch(r"gpt: partition (\d+) type ([0-9a-f-]{36}) .*", line)
                         for line in report_lines(text)) if m]
    names = [FIRST_BLOCKS, "backup GPT"]
    for m in parts:
        number, kind = m.group(1), m.group(2)
        if kind == NACRE_TYPE:
            names += [f"blocks before the Nacre partition (partition {number})",
                      f"blocks after the Nacre partition (partition {number})"]
        elif kind == RECOVERY_TYPE:
            names.append(f"recovery partition (partition {number})")
        elif kind in WHOLE_TYPES:
            names.append(f"{WHOLE_TYPES[kind]} (partition {number})")
    return names


def compare(before, after):
    """Compares the texts of two reports of one laptop: (exit status, lines to
    print). No line printed holds the serial number. Raises `Refused` for
    reports that cannot be compared."""
    reports = []
    for label, text in (("the first report", before), ("the second report", after)):
        try:
            window = parse_report(text)
            lines = report_lines(text)

            def one(pattern, what):
                found = [m.group(1) for m in (re.fullmatch(pattern, line) for line in lines) if m]
                if len(found) != 1:
                    raise Refused(f"the report has {len(found)} lines for {what}, not one")
                return found[0]

            reports.append(dict(
                window=window, lines=lines, hashes=hash_lines(lines), expected=expected_hashes(text),
                run=one(r"run: ([0-9a-f]{16})", "the run number"),
                build=one(r"nacre NVMe read-only report, revision (\S+)", "the revision"),
                model=one(r"model: (.*)", "the model"),
                namespace=one(r"(namespace \d+: .*)", "the namespace"),
                table=[line for line in lines if line.startswith("gpt:")]))
        except Refused as why:
            raise Refused(f"{label}: {why}")
    a, b = reports
    if a["run"] == b["run"]:
        raise Refused("these are two copies of the report of one run")
    if a["build"] != b["build"]:
        raise Refused(f"the reports are of two builds ({a['build']} and {b['build']}): make both with one")
    if (a["window"]["serial"], a["model"]) != (b["window"]["serial"], b["model"]):
        raise Refused("the reports are not of the same drive")
    said, differ = [], 0
    if a["namespace"] != b["namespace"]:
        said.append(f"DIFFERS: the namespace: {a['namespace']!r} and {b['namespace']!r}")
        differ += 1
    for line in dict.fromkeys(a["table"] + b["table"]):
        if a["table"].count(line) != b["table"].count(line):
            said.append(f"DIFFERS: a line of the partition table, in the {'first' if line in a['table'] else 'second'} "
                        f"report only: {line}")
            differ += 1
    if (a["window"]["first"], a["window"]["count"]) != (b["window"]["first"], b["window"]["count"]):
        said.append("DIFFERS: the window")
        differ += 1
    compared, unread = 0, []
    for name in dict.fromkeys(a["expected"] + b["expected"] + list(a["hashes"]) + list(b["hashes"])):
        first, second = a["hashes"].get(name), b["hashes"].get(name)
        # A recovery partition too large to read says so, and is not compared.
        skipped = [[line for line in r["lines"] if line.startswith("not read, ") and f": {name}," in line]
                   for r in reports]
        if first is None and second is None and name.startswith("recovery partition") and skipped[0] == skipped[1] != []:
            unread.append(name)
        elif first is None or second is None:
            where = "both reports" if first is None and second is None else \
                f"the {'first' if first is None else 'second'} report"
            said.append(f"MISSING: no hash line of {name} in {where}")
            differ += 1
        else:
            compared += 1
            if first != second:
                said.append(f"DIFFERS: {name}\n  first:  {first}\n  second: {second}")
                differ += 1
    said += [f"NOT COMPARED, too large to have been read: {name}" for name in unread]
    said.append(f"compared {compared} hash lines of {len(a['expected'])} expected")
    said.append(f"{differ} difference(s): STOP, keep both reports and do not start Windows" if differ else
                "all equal: nothing that the reports hash has changed")
    return (1 if differ else 0), said


def compare_files(before, after):
    try:
        if os.path.samefile(before, after):
            raise Refused("the same file was given twice")
        texts = []
        for path in (before, after):
            with open(path, "rb") as f:
                texts.append(f.read().decode("ascii"))
        status, said = compare(*texts)
    except (Refused, UnicodeDecodeError, OSError) as why:
        sys.exit(f"refusing to compare: {why}")
    print("\n".join(said))
    sys.exit(status)


def gate_text(window):
    """The line the driver holds of its gate (`nacre_nvme::gate::GateText`)."""
    return (f"nacre-gate: serial={window['serial']} nsid={window['nsid']} block={window['block']} "
            f"first={window['first']} count={window['count']};")


def write_features(zero, bench=False):
    """The features of a stick that may write, or an exit: the serving build
    and the zeroing build are separate, and never one image."""
    return ["nvme-zero"] if zero else ["nvme-write", "storage-bench"] if bench else ["nvme-write"]


# The boot options compiled in by `--full --nvme-off`, comment and all: a text
# that no kernel holds for another reason, so that the image says whether it
# was made so.
NVME_OFF_OPTIONS = "nvme=off # laptop-stick: the NVMe drive is off"
# In a kernel that keeps the compiled-in `nvme=off` when a file stands in its
# place; one that says this is one that does both.
KEEPS_NVME_OFF = b"nacre-options=secure-boot"


def compiles(name):
    """Whether the environment variable `name` can change what cargo compiles,
    or with what."""
    return name.startswith(("CARGO_BUILD_", "CARGO_FEATURE_", "CARGO_TARGET_", "CARGO_PROFILE_")) \
        or name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
                    "RUSTC_BOOTSTRAP", "RUSTUP_TOOLCHAIN")


def cargo_configs(source, environment):
    """The configuration files cargo would read for a build in `source`."""
    folders, at = [], os.path.abspath(source)
    while True:
        folders.append(os.path.join(at, ".cargo"))
        if os.path.dirname(at) == at:
            break
        at = os.path.dirname(at)
    folders.append(environment.get("CARGO_HOME") or os.path.expanduser("~/.cargo"))
    return [path for folder in folders for name in ("config.toml", "config")
            if os.path.isfile(path := os.path.join(folder, name))]


def check_cargo_config(source, environment):
    """Raises `Refused` if a cargo configuration that applies in `source` sets
    what is compiled or with what. The repository's own flags for the AArch64
    target are no part of an x86-64 build."""
    import tomllib
    for path in cargo_configs(source, environment):
        with open(path, "rb") as f:
            try:
                config = tomllib.load(f)
            except (tomllib.TOMLDecodeError, UnicodeDecodeError) as why:
                raise Refused(f"{path} cannot be read: {why}")
        build = config.get("build", {})
        found = [f"build.{key}" for key in ("rustflags", "rustc", "rustc-wrapper", "rustc-workspace-wrapper")
                 if key in build]
        found += [f"target.{target}.{key}" for target, table in config.get("target", {}).items()
                  if target != "aarch64-unknown-none-softfloat" for key in ("rustflags", "linker") if key in table]
        found += [f"env.{key}" for key in config.get("env", {}) if key.startswith("NACRE_") or compiles(key)]
        found += ["profile.release"] if "release" in config.get("profile", {}) else []
        # Other code than the revision's.
        found += [key for key in ("include", "paths", "patch", "source") if key in config]
        if found:
            raise Refused(f"{path} sets {', '.join(found)}")


def write_environment(environment, window):
    """The build environment with the window of the report and nothing else's
    NACRE_NVME_ variables, and nothing of the caller's that changes what is
    compiled (`compiles`) or the boot options (NACRE_BOOT_OPTIONS)."""
    clean = {k: v for k, v in environment.items()
             if not (compiles(k) or k.startswith("NACRE_NVME_") or k == "NACRE_BOOT_OPTIONS")}
    return dict(clean, NACRE_NVME_SERIAL=window["serial"], NACRE_NVME_NSID=str(window["nsid"]),
                NACRE_NVME_BLOCK=str(window["block"]), NACRE_NVME_FIRST=str(window["first"]),
                NACRE_NVME_COUNT=str(window["count"]))


def check_write_image(image, window, zero, bench=False, revision=None):
    """Raises `Refused` unless the kernel image holds exactly the driver the
    stick is for: the write build's line (or the zeroing build's) once, the
    other builds' never, and the gate's own text, with the report's numbers,
    once."""
    wanted, others = (ZERO_MARK, (READ_ONLY_MARK, WRITE_MARK)) if zero else (WRITE_MARK, (READ_ONLY_MARK, ZERO_MARK))
    if image.count(wanted) != 1:
        raise Refused(f"the driver build line {wanted.decode()!r} is not in the image exactly once")
    for other in others:
        # The write build's line is a prefix of nothing else's: the zeroing build says "zero (".
        if other in image:
            raise Refused(f"the image holds another build of the driver: {other.decode()!r}")
    if bench:
        # The report's first line, with the revision the stick is for, is one piece of the image.
        tag = b"nacre storage bench report, revision " + (revision or "").encode()
        if not revision or image.count(tag) != 1:
            raise Refused(f"the bench's report header with revision {revision!r} is not in the image exactly once")
    if INFO_MUTE_MARK in image:
        raise Refused("the image holds a test's driver, which turns down a call of the root task's")
    if not zero and b"nvz: nacre NVMe zeroing stick" in image:
        raise Refused("the serving stick holds the zeroing stick's text")
    if zero and ASK_MARK not in image:
        raise Refused("this revision's zeroing stick erases as soon as it is started: it does not ask for a typed line first")
    text = gate_text(window).encode()
    if image.count(text) != 1:
        raise Refused(f"the gate text {text.decode()!r} is not in the image exactly once")
    # However a second one is spelled.
    if image.lower().count(b"nacre-gate") != 1:
        raise Refused("the image holds another gate text")


def read_only_features(features):
    """The features of a stick that touches the owner's disk, or an exit."""
    if any("write" in part for part in features):
        sys.exit(f"refusing to build the NVMe report with {features}: a Write command must not exist in it")
    return features


def read_only_environment(environment, keep=()):
    """The build environment of a stick that may write nothing: nothing of the
    caller's that changes what is compiled (`compiles`) and no NACRE_*
    variable, a write gate's window among them, but those named in `keep`."""
    return {k: v for k, v in environment.items()
            if k in keep or not (compiles(k) or k.startswith("NACRE_"))}


WASM_RUNNER_FILE, WASM_TRANSLATE_FILE = "WASMRUN.BIN", "TRANSLAT.BIN"
WASM_VARIABLES = ("NACRE_WASM_RUNNER_SHA256", "NACRE_WASM_TRANSLATE_SHA256")
# The most the shell reads of either (`storage::PROGRAM_MOST`).
WASM_FILE_MOST = 8 << 20


def wasm_files(runner, translator):
    """The bytes of the two files `--full-wasm` puts beside the image, read once, and their SHA-256 in digits: what is hashed is what is
    copied to the stick. Raises `Refused` for a file that cannot be read, is empty or is more than the shell reads."""
    found = []
    for what, path in (("runner", runner), ("translator", translator)):
        try:
            data = contents(path)
        except OSError as why:
            raise Refused(f"the {what} {path} cannot be read: {why}")
        if not data or len(data) > WASM_FILE_MOST:
            raise Refused(f"the {what} {path} is {len(data)} bytes: it must be 1 to {WASM_FILE_MOST}")
        found.append(data)
    if found[0] == found[1]:
        raise Refused("the runner and the translator are the same file")
    return found[0], found[1], tuple(hashlib.sha256(data).hexdigest() for data in found)


def with_wasm_hashes(environment, hashes):
    """`environment` with the two hashes the shell is built to hold."""
    return dict(environment, **dict(zip(WASM_VARIABLES, hashes)))


def wasm_environment(hashes):
    """As a read-only stick's environment, with the two hashes the shell is built to hold and nothing else of NACRE_*."""
    return dict(read_only_environment(os.environ, keep=WASM_VARIABLES), **dict(zip(WASM_VARIABLES, hashes)))


def wasm_mark(hashes):
    """What the image says of them (`WASM_MARK` in user/src/bin/shell/wasm_run.rs)."""
    return f"nacre-wasm: runner={hashes[0]}; translate={hashes[1]};".encode()


def check_wasm_mark(image, matrix, wasm):
    """Raises `Refused` unless the image holds the hashes `wasm` exactly once and no other pair."""
    if image.count(wasm_mark(wasm)) != 1:
        raise Refused("the image does not hold the hashes of the WebAssembly runner and translator exactly once")
    if image.count(matrix.WASM_MARK_HASHED) != 1:
        raise Refused("the image holds another hash of a WebAssembly runner")


def check_full_image(image, matrix, nvme_off=False, wasm=None):
    """Raises `Refused` unless the kernel image is a plain `full`: the NVMe
    driver's read-only line and `nacre-gate: none;` exactly once each, no
    window, no write or zeroing build's line, no code that writes a USB stick,
    and no test's hooks or stop; and `nvme=off` compiled in exactly if
    `nvme_off`. `wasm`: the two SHA-256 of the files put beside it, which the
    image holds exactly once; without, it holds no hash of either."""
    if wasm is not None:
        check_wasm_mark(image, matrix, wasm)
    if image.count(NVME_OFF_OPTIONS.encode()) != int(nvme_off):
        raise Refused("nvme=off is not compiled in as asked" if nvme_off else "nvme=off is compiled in, unasked")
    if nvme_off and KEEPS_NVME_OFF not in image:
        raise Refused("this revision lets the stick's NACRE.CFG replace the compiled-in nvme=off")
    for mark in (READ_ONLY_MARK, b"nacre-gate: none;", b"nacre-gate: "):
        if image.count(mark) != 1:
            raise Refused(f"{mark.decode()!r} is not in the image exactly once")
    refuse_marks(image, (b"nacre-gate: serial=", WRITE_MARK, ZERO_MARK, *never_in_full(matrix, wasm is not None)))


def check_pearl_image(image, matrix):
    """Raises `Refused` unless the kernel image is `full-pearl` (docs/design-pearl-sticks.md 7.1): the mark of the Pearl write build exactly once
    with the code that writes a stick, and no FAT stick writer, no make program, no table writer, no NVMe write or zeroing build's line, no
    test's hooks or stop; what `check_full_image` holds of the NVMe driver's read-only line and the gate holds too."""
    problems = matrix.pearl_problems(image, True)
    if problems:
        raise Refused("; ".join(problems))
    if image.count(NVME_OFF_OPTIONS.encode()) != 0 or image.count(NO_BUILT_IN) != 1:
        raise Refused("the image holds boot options compiled into it (the options are the stick's file alone), or does not say that it holds none")
    for mark in (READ_ONLY_MARK, b"nacre-gate: none;", b"nacre-gate: "):
        if image.count(mark) != 1:
            raise Refused(f"{mark.decode()!r} is not in the image exactly once")
    held_never = tuple(mark for mark in never_in_full(matrix) if mark != matrix.USB_STOR_WRITE_MARK and mark != matrix.PEARL_WRITE_MARK)
    refuse_marks(image, (b"nacre-gate: serial=", WRITE_MARK, ZERO_MARK, *held_never))


# A line of the screen program `desk` (user/src/bin/desk.rs), which only a desktop kernel embeds.
DESK_MARK = b"the console refused the picture"
# A line of `usbmouse` (user/src/bin/usbmouse.rs), which only `full-desk-usb` embeds.
USB_MOUSE_MARK = b"usbmouse: the mouse is gone"


def check_desk_image(image, matrix, revision, usb=False):
    """Raises `Refused` unless the kernel image is `full-desk` of `revision`, or with `usb` its `full-desk-usb`: the desktop (the screen program in
    it), the USB mouse's driver exactly if `usb`, all that `check_full_image` holds of a plain `full` (the read-only NVMe driver, no serial number
    and no write gate, none of the write marks, no test's hooks or stops), no driver of a network or of a stick, no options compiled in, and the
    revision said exactly once."""
    check_full_image(image, matrix)
    refuse_marks(image, matrix.NET_STICK_MARKS)
    if DESK_MARK not in image:
        raise Refused("the image holds no screen program: not a desktop")
    if (USB_MOUSE_MARK in image) != usb:
        raise Refused("the image holds no driver of a USB mouse" if usb else "the image holds the driver of a USB mouse: not `full-desk`")
    if image.count(NO_BUILT_IN) != 1:
        raise Refused("the image does not say that no options are compiled in")
    built = f"built from revision {revision};".encode()
    if image.count(built) != 1 or image.count(b"built from revision ") != 1:
        raise Refused(f"the image does not say exactly once that it was {built.decode()!r}")


DESK_INSTRUCTIONS = """
This kernel writes nothing: no drive, no stick, no firmware variable. Copy the EFI folder onto an ordinary FAT32 stick. Start the PC, press F12 and
choose the stick. What to type and what to look at: docs/hardware.md, "The desktop"."""


DESK_USB_INSTRUCTIONS = """
This kernel writes nothing: no drive, no stick, no firmware variable. Copy the EFI folder onto an ordinary FAT32 stick. The USB mouse and keyboard
need no EFI/BOOT/NACRE.CFG: docs/hardware.md, "The desktop with a USB mouse", says what is used unasked and what is asked about."""


def never_in_full(matrix, wasm=False):
    """What no `full` that is used holds, whether or not it writes the drive:
    code that writes a USB stick, a test's hooks and stops, and programs at
    fixed addresses (`fixed-layout`), and the hashes of a WebAssembly runner and translator, which only a stick made with `--full-wasm` or
    `--full-write --wasm` holds, with the files beside it (`wasm`); in any other a stray NACRE_WASM_*_SHA256 in the environment of the
    build is what put them there."""
    # Only `--full-wasm`, which puts the two files beside the image, has the hashes (`wasm`).
    return (matrix.PEARL_WRITE_MARK, matrix.MAKE_MARK, matrix.GPT_WRITER_MARK, *matrix.USB_WRITE_MARKS, matrix.USB_STOR_WRITE_MARK, *matrix.CRASH_MARKS, matrix.USB_HOOKS_MARK,
            matrix.PORTS_MARK.encode(), matrix.AP_PANIC.encode(), matrix.AP_STACK.encode(), matrix.FIXED_MARK,
            matrix.INFO_MUTE_MARK, matrix.DESK_TEST_MARK, b"NACRE TEST: the machine is stopped here", *(() if wasm else (matrix.WASM_MARK_HASHED,)))


def refuse_marks(image, marks):
    held = [mark.decode() for mark in marks if mark in image]
    if held:
        raise Refused(f"the image holds {held}")


# What only a kernel with the shell of `full` holds: the `nvme-write` test build
# has the same driver and gate and no shell. The second is also what a revision
# says on the screen of a drive it can write, the third that its file service
# makes no pool.
FULL_MARKS = (b"nacre shell; type help", b"; files on it can be written", b"files: this kernel formats no disk")
# What the kernel holds of the options compiled into it
# (kernel/src/arch/x86_64/options.rs).
NO_BUILT_IN = b"nacre-built-in-options: none;"


def check_everyday_image(image, matrix, window, revision, wasm):
    """Raises `Refused` unless the kernel image is `full-everyday` of `revision`: all that `check_full_write_image` asks of the one that writes the
    drive, the hashes of the two WebAssembly files, and the second writer, `usbdisk` of `pearl-writes`, as `check_pearl_image` asks for it: its mark
    exactly once, beside the code that writes a stick. No other writer: no FAT one (`usbfat`, `NACRE.RPT`), no make program, no table writer."""
    problems = matrix.pearl_problems(image, True)
    if problems:
        raise Refused("; ".join(problems))
    check_full_write_image(image, matrix, window, revision, wasm, pearl=True)


def check_full_write_image(image, matrix, window, revision, wasm=None, pearl=False):
    """Raises `Refused` unless the kernel image is `full-nvme-write` of
    `revision` (as the shell prints it) with the report's gate: the driver and
    gate as `check_write_image` asks for them, the shell's marks, a file service
    that formats nothing, no options compiled in (`nvme=off` among them), and
    nothing that `never_in_full` names. `pearl`: it may hold the writer of Pearl
    sticks, which `check_everyday_image` has looked at."""
    check_write_image(image, window, zero=False)
    for mark in FULL_MARKS:
        if image.count(mark) != 1:
            raise Refused(f"{mark.decode()!r} is not in the image exactly once: not a `full` that says it writes "
                          "and formats nothing")
    # Another build in the same folder at the same time would leave its kernel.
    built = f"built from revision {revision};".encode()
    if image.count(built) != 1 or image.count(b"built from revision ") != 1:
        raise Refused(f"the image does not say exactly once that it was {built.decode()!r}")
    if image.count(NO_BUILT_IN) != 1 or image.count(b"nacre-built-in-options:") != 1:
        raise Refused("the image does not say that no options, nvme=off among them, are compiled in")
    if NVME_OFF_OPTIONS.encode() in image:
        raise Refused("nvme=off is compiled in")
    if wasm is not None:
        check_wasm_mark(image, matrix, wasm)
    allowed = (matrix.PEARL_WRITE_MARK, matrix.USB_STOR_WRITE_MARK) if pearl else ()
    refuse_marks(image, [mark for mark in never_in_full(matrix, wasm is not None) if mark not in allowed])


def full_write_environment(environment, window):
    """Nothing of the caller's that changes what is compiled, no NACRE_
    variable of theirs, and the window of the report."""
    return write_environment(read_only_environment(environment), window)


def check_read_only(kernel, data=None):
    """Exits unless the kernel image holds the driver of the read-only build:
    the driver says which it is in a line of its report, and the write build's
    line is not in this image. Not a proof by itself: the build was made
    without the write feature (read_only_features), and the host tests show
    that build refuses every opcode but Read and Flush."""
    image = contents(kernel) if data is None else data
    if image.count(READ_ONLY_MARK) != 1:
        sys.exit(f"{kernel}: the read-only driver is not in it exactly once; not a stick for the owner's disk")
    if WRITE_MARK in image or ZERO_MARK in image:
        sys.exit(f"{kernel}: it holds the write or zeroing build of the NVMe driver; not a stick for the owner's disk")


def contents(path):
    with open(path, "rb") as f:
        return f.read()


def load_matrix():
    spec = importlib.util.spec_from_file_location("matrix", os.path.join(ROOT, "scripts", "test-matrix.py"))
    matrix = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(matrix)
    return matrix


USB_INSTRUCTIONS = """
To run it, with the stick in: start the PC, press F12 and choose the stick. It
looks, then restarts by itself: press F12 and choose the stick AGAIN, and it
writes USBREPORT-<rev>.TXT to the stick.

- When it has printed `written: USBREPORT-...`, hold the power button and
  take the stick out.
- If a red panic screen shows, or NOT SAVED, or NOT written: write down or
  remember its first line, then hold the power button.
- If the laptop restarts without having shown SAVED, start from the stick again
  as after a freeze (below).
- If Windows starts instead, at either start, nothing is lost: restart, F12,
  the stick.
- If Secure Boot has to be turned off for the stick to start, have the
  BitLocker recovery key at hand first.
- A report that says the controller is refused is a likely and useful result.
- If nothing moves for three minutes: hold the power button until the PC is
  fully off, F12, the same stick ONCE, then take it out. That start runs
  nothing: it writes USBSTOPPED-<rev>.TXT, which says where the run stopped.
- If USB, Bluetooth or Wi-Fi is missing afterwards: shut down, unplug the
  charger, and hold the power button for some seconds.

Before another run, look at the file, and at the free variable storage that a
report gives."""


# In the program that looks and saves, and in no other.
USB_SAVE_MARK = b"marked for reports (NACRE.RPT)"


def check_usb_read_only(kernel, matrix, data=None):
    """Exits if the image holds either mark of code that writes a USB stick:
    the program that writes files (`usbfat`), or the driver's WRITE command."""
    image = contents(kernel) if data is None else data
    held = [mark.decode() for mark in (*matrix.USB_WRITE_MARKS, matrix.USB_STOR_WRITE_MARK) if mark in image]
    if held:
        sys.exit(f"{kernel}: it can write to a USB stick ({held}); not a report stick")
    if b"NACRE TEST: the machine is stopped here" in image:
        sys.exit(f"{kernel}: it is a test's build, which stops on purpose; not a report stick")


USB_SAVE_INSTRUCTIONS = """
THIS KERNEL WRITES TO A USB STICK: a new file, USBSAVE.TXT, on the one stick
that has an empty file NACRE.RPT in its root. Nothing is replaced, no other
stick is written, and no firmware variable is.

To have the report on the stick you start from: copy the EFI folder onto an
ordinary FAT32 stick and make an empty file NACRE.RPT at its top. (A stick
written from the image has an EFI system partition, which is never written.)

Start the PC, press F12 and choose the stick. Once: it does not restart. Wait
for the last line, which begins SAVED, NOT SAVED or NOT CONFIRMED SAVED and
says why; write down or remember it. Then hold the power button and take the
stick out. If a red panic screen shows, or nothing moves for five minutes,
hold the power button."""


def check_usb_save(kernel, matrix, data=None):
    """Exits unless the image is the one that saves its report to a stick,
    with no test's writer, sender or stop in it."""
    image = contents(kernel) if data is None else data
    held = [mark.decode() for mark in matrix.USB_TEST_MARKS if mark in image]
    if held:
        sys.exit(f"{kernel}: it is a test's build ({held}); not a stick for the owner")
    lacks = [mark.decode() for mark in (*matrix.USB_WRITE_MARKS, matrix.USB_STOR_WRITE_MARK, USB_SAVE_MARK)
             if mark not in image]
    if lacks:
        sys.exit(f"{kernel}: it lacks {lacks}; not the kernel that saves its report to a stick")


# In the root task of the kernel that saves the NVMe report, and in no other.
NVME_SAVE_MARK = b"nvmesave: "
NVME_SAVE_INSTRUCTIONS = """
THIS KERNEL WRITES TO A USB STICK: a new file, NVMEREP.TXT (or NVMEREP1.TXT and
so on), on the one stick that has an empty file NACRE.RPT in its root. The NVMe
drive is only read: there is no Write command for it in this kernel. Nothing is
replaced, no other stick is written, and no firmware variable is.

To have the report on the stick you start from: copy the EFI folder onto an
ordinary FAT32 stick and make an empty file NACRE.RPT at its top. (A stick
written from the image has an EFI system partition, which is never written.)

Start the PC, press F12 and choose the stick. Once: it does not restart. It reads
the drive, then looks at the sticks. Wait for the line that begins
`nvmesave: SAVED`, `nvmesave: NOT SAVED` or `nvmesave: NOT CONFIRMED SAVED`; it
stands under every page of the report that follows. Then hold the power button
and take the stick out. No photographs are needed. If a red panic screen shows,
or nothing moves for ten minutes, hold the power button."""


def check_nvme_save(kernel, matrix, data=None):
    """Exits unless the image is the one that saves the NVMe report to a stick:
    the NVMe driver of the read-only build and no gate, the writer of a USB
    stick, and no test's writer, sender or stop."""
    image = contents(kernel) if data is None else data
    check_read_only(kernel, image)
    if b"nacre-gate: serial=" in image:
        sys.exit(f"{kernel}: it holds a drive's window; not a stick for the owner's disk")
    check_usb_save(kernel, matrix, image)
    if NVME_SAVE_MARK not in image:
        sys.exit(f"{kernel}: it is not the kernel that saves the NVMe report")


# In the root task of the kernel that saves the real-time report.
RT_SAVE_MARK = b"rtsave: "
RT_REPORT_INSTRUCTIONS = """
THIS KERNEL WRITES TO A USB STICK: a new file, RTREPORT.TXT (or RTREPORT1.TXT and
so on), on the one stick that has an empty file NACRE.RPT in its root. It has no
driver for any drive. Nothing is replaced, no other stick is written, and no
firmware variable is.

To have the report on the stick you start from: copy the EFI folder onto an
ordinary FAT32 stick and make an empty file NACRE.RPT at its top.

Plug the PC into power. Start it, press F12 and choose the stick. It measures for
some minutes, printing lines that begin `rtload:`, then looks at the sticks.
Wait for the line that begins `rtsave: SAVED`, `rtsave: NOT SAVED` or
`rtsave: NOT CONFIRMED SAVED`; it stands under every page of the report that
follows. Then hold the power button and take the stick out. If a red panic screen
shows, or nothing moves for twenty minutes, hold the power button."""


def check_rt_report(kernel, matrix, data=None):
    """Exits unless the image is the one that saves the real-time report to a
    stick, with no driver for a drive in it."""
    image = contents(kernel) if data is None else data
    held = [mark.decode() for mark in matrix.DRIVE_DRIVER_MARKS if mark in image]
    if held:
        sys.exit(f"{kernel}: it holds a drive's driver ({held}); not the real-time report")
    check_usb_save(kernel, matrix, image)
    if RT_SAVE_MARK not in image:
        sys.exit(f"{kernel}: it is not the kernel that saves the real-time report")


# The test program that goes on the writing stick, under a name a stick's
# `copy` takes (8.3).
PROGRAM_NAME = "STARTCHK"


def put_program(source, build, environment, matrix, folder):
    """`startcheck` of the revision in `source`, built as the programs of a
    disk are, written into `folder`: its path."""
    environment = dict(environment, CARGO_ENCODED_RUSTFLAGS=matrix.POSIX_PIE)
    environment.pop("RUSTFLAGS", None)
    target_dir = build + "-programs"
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "user", "--bin", "startcheck", "--target",
                    "x86_64-unknown-none", "--target-dir", target_dir], cwd=source, check=True, env=environment)
    program = os.path.join(folder, PROGRAM_NAME)
    shutil.copyfile(os.path.join(target_dir, "x86_64-unknown-none", "release", "startcheck"), program)
    return program


def main():
    arguments = sys.argv[1:]
    if arguments[:1] == ["--compare"]:
        if len(arguments) != 3:
            sys.exit(__doc__)
        compare_files(*arguments[1:])
    nvme = arguments[:1] == ["--nvme-report"]
    report = arguments[:1] == ["--hardware-report"]
    usb = arguments[:1] == ["--usb-report"]
    save = arguments[:1] == ["--usb-save"]
    nvme_save = arguments[:1] == ["--nvme-save"]
    rt = arguments[:1] == ["--rt-report"]
    write = arguments[:1] in (["--nvme-write"], ["--nvme-zero"], ["--nvme-bench"])
    zero = arguments[:1] == ["--nvme-zero"]
    bench = arguments[:1] == ["--nvme-bench"]
    full_wasm = arguments[:1] == ["--full-wasm"]
    full_pearl = arguments[:1] == ["--full-pearl"]
    desk_usb = arguments[:1] == ["--full-desk-usb"]
    full_desk = arguments[:1] == ["--full-desk"] or desk_usb
    full = arguments[:1] == ["--full"] or full_wasm or full_pearl or full_desk
    everyday = arguments[:1] == ["--everyday"]
    full_write = arguments[:1] == ["--full-write"] or everyday
    window = None
    if report or nvme or usb or save or nvme_save or rt or write or full or full_write:
        del arguments[0]
    nvme_off = full and not full_wasm and not full_pearl and not full_desk and arguments[:1] == ["--nvme-off"]
    if nvme_off:
        del arguments[0]
    wasm = None
    # `--full-wasm RUNNER TRANSLATOR REVISION`, and `--full-write --wasm RUNNER TRANSLATOR REPORT REVISION`: the two files that go beside the image.
    # `--everyday RUNNER TRANSLATOR REPORT REVISION` always has them.
    with_wasm = everyday or full_write and arguments[:1] == ["--wasm"]
    if with_wasm and not everyday:
        del arguments[0]
    if everyday and "--nvme-off" in arguments:
        sys.exit("refusing: --nvme-off is for --full; a stick that writes the drive does not switch it off")
    if full_wasm or with_wasm:
        if len(arguments) != (3 if full_wasm else 4) or any(a.startswith("-") for a in arguments):
            sys.exit(__doc__)
        try:
            wasm = wasm_files(arguments[0], arguments[1])
        except Refused as why:
            sys.exit(f"refusing to make a stick with WebAssembly files: {why}")
        del arguments[:2]
    if full_write and "--nvme-off" in arguments:
        sys.exit("refusing: --nvme-off is for --full; a stick that writes the drive does not switch it off")
    if write or full_write:
        if len(arguments) != 2 or arguments[1].startswith("-"):
            sys.exit(__doc__)
        try:
            with open(arguments[0], "rb") as f:
                text = f.read().decode("ascii")
            window = (full_window if full_write else parse_report)(text)
            if missing := unhashed(text):
                print("note: this report has no hash of the " + ", the ".join(missing) + ". For the comparison of "
                      "before and after, make one with a report stick built from this revision.")
            features = ["full-everyday"] if everyday else ["full-nvme-write"] if full_write else write_features(zero, bench)
        except (Refused, UnicodeDecodeError, OSError) as why:
            sys.exit(f"refusing to make a write stick from {arguments[0]}: {why}")
        print("window: serial {serial}, namespace {nsid}, {block}-byte blocks, first block {first}, "
              "{count} blocks ({mib} MiB)".format(**window, mib=window["count"] * window["block"] >> 20))
        if window["pearl"]:
            print("the report says of the Nacre partition, as it was when the report was made: " + window["pearl"])
        del arguments[0]
    if len(arguments) != 1 or arguments[0].startswith("-"):
        sys.exit(__doc__)
    revision = git("rev-parse", "--verify", arguments[0] + "^{commit}")
    short = revision[:7]
    # The report is not added to a revision that lacks it.
    overlay = [] if report or nvme or usb or save or nvme_save or rt or write or full or full_write else git("log", "--reverse", "--no-merges", "--format=%H", f"--grep={MARK}", "HEAD",
                                    "^" + revision).split()

    try:
        source = make_source(revision)
    except Refused as why:
        sys.exit(f"refusing to build: {why}")
    if overlay:
        applied = subprocess.run(["git", "cherry-pick", "--no-commit", *overlay], cwd=source,
                                 env=git_environment(os.environ))
        if applied.returncode:
            sys.exit(f"the measuring code does not apply to {short}: resolve it in {source}")
    what = "reporting with" if report or nvme or usb or save or nvme_save or rt else "writing with" if write else \
        "building `full-pearl` of" if full_pearl else "building `full-desk-usb` of" if desk_usb else "building `full-desk` of" if full_desk else "building `full` of" if full else "building the everyday kernel, which writes the drive and Pearl sticks, of" if everyday else \
        "building the `full` that writes the drive, of" if full_write else "measuring"
    print(f"{what} {short}" + (f" with {len(overlay)} commit(s) of measuring code added" if overlay else ""))

    kind = "nvmezero" if zero else "nvmebench" if bench else "nvmewrite" if write else "nvmereport" if nvme else \
        "usbreport" if usb else "usbsave" if save else "nvmesave" if nvme_save else "rtreport" if rt else "fullwasm" if full_wasm else "fullpearl" if full_pearl else "fulldeskusb" if desk_usb else "fulldesk" if full_desk else "full" if full else "everyday" if everyday else "fullwritewasm" if full_write and wasm else "fullwrite" if full_write else "hwreport"
    build = os.path.join(OUT, f"build-{kind}" if (nvme or usb or save or nvme_save or rt or write or full or full_write) else "build-hwreport" if report else "build")
    feature, variable = ("nvme-report", "NACRE_NVME_REPORT_REV") if nvme else \
        ("usb-report", "NACRE_USB_REPORT_REV") if usb else \
        ("usb-save", "NACRE_USB_SAVE_REV") if save else \
        ("nvme-save", "NACRE_NVME_SAVE_REV") if nvme_save else \
        ("rt-report", "NACRE_RT_REPORT_REV") if rt else \
        ("hw-report", "NACRE_REPORT_REV") if report else (("full-pearl" if full_pearl else "full-desk-usb" if desk_usb else "full-desk" if full_desk else "full"), "NACRE_FULL_REV") if full else ("full-everyday" if everyday else "full-nvme-write", "NACRE_FULL_REV") if full_write else ("bench", "NACRE_BENCH_REV")
    environment = {k: v for k, v in os.environ.items() if not compiles(k)}
    environment[variable] = short
    # Options in the shell are not this stick's.
    environment.pop("NACRE_BOOT_OPTIONS", None)
    if nvme or nvme_save:
        feature = ",".join(read_only_features([feature]))
        environment = read_only_environment(environment, keep=(variable,))
    if full:
        environment = wasm_environment(wasm[2]) if full_wasm else read_only_environment(os.environ)
        if nvme_off:
            environment["NACRE_BOOT_OPTIONS"] = NVME_OFF_OPTIONS
        if full_desk:
            environment["NACRE_FULL_REV"] = short
    if full_write:
        environment = dict(full_write_environment(os.environ, window), NACRE_FULL_REV=short)
        if wasm:
            environment = with_wasm_hashes(environment, wasm[2])
    if usb or save or nvme_save or rt:
        # A test's build, which takes the report not to fit.
        environment.pop("NACRE_TEST_USB_REPORT_SHORT", None)
        environment.pop("NACRE_TEST_USB_STOP", None)
    if write:
        feature = ",".join(features)
        environment = write_environment(os.environ, window)
        if bench:
            # The name of the report file the bench writes to the stick (BENCH-NVME-<rev>.TXT).
            environment["NACRE_STORAGE_BENCH_REV"] = short
    try:
        check_cargo_config(source, environment)
    except Refused as why:
        sys.exit(f"refusing to build: {why}")
    subprocess.run(["cargo", "build", "-q", "--release", "-p", "kernel", "--features", feature,
                    "--target", TARGET, "--target-dir", build],
                   cwd=source, check=True, env=environment)
    kernel = os.path.join(build, TARGET, "release", "kernel.efi")
    # Read once: what is checked is what is put on the stick.
    data = contents(kernel)
    if nvme:
        check_read_only(kernel, data)
    if write:
        try:
            check_write_image(data, window, zero, bench, short)
        except Refused as why:
            sys.exit(f"{kernel}: {why}; not a stick for the owner's disk")

    matrix = load_matrix()
    if full_write:
        try:
            if everyday:
                check_everyday_image(data, matrix, window, short, wasm[2])
            else:
                check_full_write_image(data, matrix, window, short, wasm[2] if wasm else None)
        except Refused as why:
            sys.exit(f"{kernel}: {why}; not a stick for the owner's disk")
    if full_desk:
        try:
            check_desk_image(data, matrix, short, desk_usb)
        except Refused as why:
            sys.exit(f"{kernel}: {why}; not a stick for the owner's PC")
    if full and not full_pearl and not full_desk:
        try:
            check_full_image(data, matrix, nvme_off, wasm[2] if full_wasm else None)
        except Refused as why:
            sys.exit(f"{kernel}: {why}; not a stick for the owner's PC")
    if full_pearl:
        try:
            check_pearl_image(data, matrix)
        except Refused as why:
            sys.exit(f"{kernel}: {why}; not a stick for the owner's PC")
    if usb:
        check_usb_read_only(kernel, matrix, data)
    if save:
        check_usb_save(kernel, matrix, data)
    if nvme_save:
        check_nvme_save(kernel, matrix, data)
    if rt:
        check_rt_report(kernel, matrix, data)
    if nvme_off:
        kind = "full-nvmeoff"
    folder = f"{kind}-{short}" if report or nvme or usb or save or nvme_save or rt or write or full or full_write else short
    boot = os.path.join(OUT, folder, "EFI", "BOOT")
    os.makedirs(boot, exist_ok=True)
    image = os.path.join(OUT, f"nacre-{kind if report or nvme or usb or save or nvme_save or rt or write or full or full_write else 'bench'}-{short}.img")
    # First: it refuses a kernel that must not be on this stick, and then none
    # is left to copy to one.
    # `may_write` only for the one kernel `check_usb_save` has passed, and
    # `may_nvme` only for one `check_write_image` has.
    if not full_pearl:
        matrix.make_stick(kernel, image, may_write=save or nvme_save or rt, may_nvme=write or full_write, data=data, may_wasm=wasm is not None,
                          may_pearl=everyday)
    with open(os.path.join(boot, "BOOTX64.EFI"), "wb") as f:
        f.write(data)
    if full_pearl:
        print(f"the kernel of the Pearl stick: {os.path.join(boot, 'BOOTX64.EFI')}\n  SHA-256 {hashlib.sha256(data).hexdigest()}\n  it is not put on a stick by this program: `nacre-fs mkstick DEVICE --device --boot-file <that file>` makes the stick (docs/making-a-pearl-stick.md)")
    else:
        print(f"copy  {os.path.join(OUT, folder, 'EFI')}  to the top of a FAT32 stick\nimage {image}")
    if wasm:
        # Beside EFI, as the shell looks for them; the image holds neither (it is a boot disk, and their hashes are in its kernel).
        for name, file in zip((WASM_RUNNER_FILE, WASM_TRANSLATE_FILE), wasm[:2]):
            with open(os.path.join(OUT, folder, name), "wb") as f:
                f.write(file)
        print(f"copy  {os.path.join(OUT, folder, WASM_RUNNER_FILE)} and {WASM_TRANSLATE_FILE} beside EFI, on a FAT32 stick that the shell can read "
              f"(the boot stick, if it is FAT32, or another). The image does not hold them.\n      Their SHA-256 are in the kernel: "
              f"{wasm[2][0][:8]} and {wasm[2][1][:8]}; a file that is not the one is refused.")
        if full_write:
            print("      `wasm setup` copies them into the pool, which this stick can write, and `run x.wasm` does by itself at its first start.")
        else:
            print("      THIS STICK CANNOT COPY THEM WHERE THE POOL LIES ON AN NVMe DRIVE: its driver has no Write command, so `wasm setup` and `run x.wasm` end "
                  "in \"the file system takes no writes\" and no .wasm starts. It works only where the pool takes writes (a virtio disk, in the tests). "
                  "For a PC's NVMe drive use `--full-write --wasm`.")
    if full_write and os.path.exists(os.path.join(source, "user", "src", "bin", "startcheck.rs")):
        program = put_program(source, build, environment, matrix, os.path.join(OUT, folder))
        print(f"copy  {program}  beside EFI: a program to start from a file (docs/design-posix.md 9.1). The image "
              f"does not hold it.\n      At the shell: `stick` lists it; `copy {PROGRAM_NAME} check`; "
              f"`run /check one two` says what it was given.")
    if full_pearl:
        print("made: `full-pearl`: it reads the Nacre pool of the PC's NVMe drive and cannot write it (no serial number, no write gate in it), and writes inside a Pearl pool on a USB stick and nothing else")
    elif nvme_off:
        print("made: `full` with nvme=off compiled in: it claims no NVMe drive, with or without Secure Boot")
    elif desk_usb:
        print("made: `full-desk-usb`: it reads the Nacre pool of the PC's NVMe drive and cannot write it; a USB mouse and keyboard on named ports; no network")
        print(DESK_USB_INSTRUCTIONS)
    elif full_desk:
        print("made: `full-desk`: it reads the Nacre pool of the PC's NVMe drive and cannot write it; no network, no USB")
        print(DESK_INSTRUCTIONS)
    elif full:
        print("made: plain `full`: where the PC has an NVMe drive with a Nacre pool it reads it, and cannot write it")
    if full_write:
        bytes_ = window["count"] * window["block"]
        print(f"THIS STICK WRITES TO THE DRIVE. Its shell's `write`, `copy` and `remove` change files on the Nacre\n"
              f"partition of the drive with serial number {window['serial']}: partition {window['partition']}, "
              f"LBA {window['first']} to {window['first'] + window['count'] - 1},\n"
              f"{bytes_ / (1 << 30):.1f} GiB ({bytes_} bytes). Nothing outside it is written, and nothing is formatted.\n"
              f"The image and the EFI folder hold the serial number: do not publish or commit them.")
    if everyday:
        print("IT ALSO WRITES TO PEARL STICKS: inside the Pearl partition of a USB stick that holds a volume already, and nowhere else on a stick.\n"
              "It reads and writes volumes of its own format version only. A partition or a stick with a volume of an earlier one is left as it is:\n"
              "the clearing stick (--nvme-zero) makes the drive's partition new, and `nacre-fs mkstick` a stick.")
    if zero:
        print(f"THIS STICK ERASES the Nacre partition of the drive with serial number {window['serial']}, whatever it holds but a volume of the present\n"
              f"format, and makes a new, empty volume in it. It asks first: nothing is written until the line it shows is typed at the computer.\n"
              f"The image and the EFI folder hold the serial number: do not publish or commit them.")
    if usb:
        print(USB_INSTRUCTIONS)
    if save:
        print(USB_SAVE_INSTRUCTIONS)
    if nvme_save:
        print(NVME_SAVE_INSTRUCTIONS)
    if rt:
        print(RT_REPORT_INSTRUCTIONS)


if __name__ == "__main__":
    main()
