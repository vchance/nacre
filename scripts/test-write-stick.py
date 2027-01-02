#!/usr/bin/env python3
"""Tests of what `scripts/laptop-stick.py --nvme-write`, `--nvme-zero`,
`--full-write` and `--everyday` decide without building anything: which report they will make a stick from, which
features and environment, and which kernel image they accept
(docs/laptop-write-setup.md).

Usage: scripts/test-write-stick.py
"""
import hashlib
import tempfile
import importlib.util
import os
import subprocess
import sys
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
spec = importlib.util.spec_from_file_location("stick", os.path.join(ROOT, "scripts", "laptop-stick.py"))
stick = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stick)

NACRE = "48b6bc8e-8ee2-4916-8b74-dcfd944aabca"
BLOCKS = 2000409264
# The laptop's partitions, as the report prints them.
RECOVERY = "de94bba4-06d1-4d40-a16a-bfd50179d6ac"
PARTITIONS = (
    ("c12a7328-f81f-11d2-ba4b-00a0c93ec93b", "EFI system partition", 2048, 534527),
    ("e3c9e316-0b5c-4db8-817d-f92df00215ae", "Microsoft reserved", 534528, 567295),
    ("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", "Windows basic data", 567296, 1955739647),
    (NACRE, "Nacre pool", 1955739648, 1997682687),
    ("de94bba4-06d1-4d40-a16a-bfd50179d6ac", "Windows recovery", 1997682688, 2000408575),
)


def report(partitions=PARTITIONS, serial="S6XYNX0T123456A", blocks=BLOCKS, block=512, drop=(), extra=(), run="0000000000000001"):
    lines = [
        "nacre NVMe read-only report, revision abc1234",
        "driver build: read-only (no Write command exists in this build)",
        f"run: {run}",
        "model: QEMU NVMe Ctrl",
        f"serial number: {serial}",
        f"namespace 1: {blocks} blocks of {block} bytes, {blocks * block >> 20} MiB",
        f"gpt: header at LBA 1, backup at LBA {blocks - 1}, revision 0x00010000, header size 92, header CRC ok",
        "gpt: entries CRC ok",
    ]
    for n, (kind, name, first, last) in enumerate(partitions, 1):
        lines.append(f"gpt: partition {n} type {kind} ({name}), id 30303030-3030-3030-3030-303030303030, "
                     f"LBA {first} to {last}, attributes 0x0000000000000000, name \"{name}\"")
    # What the report stick prints after the first blocks.
    hashes = ["sha256 of LBA 0 to 33 (34 blocks, 17408 bytes): " + "5" * 64,
              f"sha256 of backup GPT, LBA {blocks - 33} to {blocks - 1} (33 blocks, 16896 bytes): " + "0" * 64]
    for n, (kind, name, first, last) in enumerate(partitions, 1):
        if what := stick.WHOLE_TYPES.get(kind):
            hashes.append(f"sha256 of {what} (partition {n}), LBA {first} to {last} "
                          f"({last - first + 1} blocks, {(last - first + 1) * 512} bytes): " + "4" * 64)
        if kind == NACRE:
            hashes += [f"sha256 of blocks before the Nacre partition (partition {n}), LBA {first - 64} to {first - 1} "
                       f"(64 blocks, 32768 bytes): " + "1" * 64,
                       f"sha256 of blocks after the Nacre partition (partition {n}), LBA {last + 1} to {last + 64} "
                       f"(64 blocks, 32768 bytes): " + "2" * 64]
        if kind == RECOVERY:
            hashes.append(f"sha256 of recovery partition (partition {n}), LBA {first} to {last} "
                          f"({last - first + 1} blocks, {(last - first + 1) * 512} bytes): " + "3" * 64)
    lines += [*hashes, "controller reset: done: CC.EN cleared and CSTS.RDY dropped", "status: complete", "report: end", *extra]
    return "\r\n".join(line for line in lines if not any(line.startswith(d) for d in drop))


class Parse(unittest.TestCase):
    def test_the_laptops_report(self):
        window = stick.parse_report(report())
        self.assertEqual(window, dict(serial="S6XYNX0T123456A", nsid=1, block=512, first=1955739648,
                                      count=41943040, blocks=BLOCKS, pearl=None, partition=4))
        self.assertEqual(stick.gate_text(window),
                         "nacre-gate: serial=S6XYNX0T123456A nsid=1 block=512 first=1955739648 count=41943040;")

    def test_the_pearl_lines_are_read_when_there_and_not_needed(self):
        # An older report has none and parses; the hash lines are still required.
        self.assertIsNone(stick.parse_report(report())["pearl"])
        for verdict in ("formatted pool", "window is zero", "window holds unknown data",
                        "window holds unknown data (a label magic without a valid label)"):
            text = report(extra=("pearl: label at start: zero", "pearl: label at end: zero", f"pearl: {verdict}"))
            self.assertEqual(stick.parse_report(text)["pearl"], verdict)
        self.refused(report(drop=("sha256 of backup GPT",),
                            extra=("pearl: window is zero",)), "lacks the hash lines")
        # Two verdicts are not believed.
        text = report(extra=("pearl: window is zero", "pearl: formatted pool"))
        self.assertIsNone(stick.parse_report(text)["pearl"])

    def refused(self, text, why):
        with self.assertRaises(stick.Refused) as caught:
            stick.parse_report(text)
        self.assertIn(why, str(caught.exception))

    def test_no_nacre_partition(self):
        self.refused(report(PARTITIONS[:3] + PARTITIONS[4:]), "0 partitions of the Nacre type")

    def test_several_nacre_partitions(self):
        two = PARTITIONS + ((NACRE, "Nacre pool", 2000408576, 2000408700),)
        self.refused(report(two), "2 partitions of the Nacre type")

    def test_a_window_that_reaches_the_backup_gpt(self):
        end = BLOCKS - 33
        for last, ok in ((end - 1, True), (end, False), (BLOCKS - 1, False)):
            parts = PARTITIONS[:3] + ((NACRE, "Nacre pool", 1955739648, last),)
            if ok:
                stick.parse_report(report(parts))
            else:
                self.refused(report(parts), "backup GPT")

    def test_a_window_over_the_start_of_the_disk(self):
        parts = ((NACRE, "Nacre pool", 33, 4000),)
        self.refused(report(parts), "start of the disk")

    def test_another_partition_over_the_window(self):
        parts = PARTITIONS[:3] + ((NACRE, "Nacre pool", 1955739648, 1997682687),
                                  ("de94bba4-06d1-4d40-a16a-bfd50179d6ac", "Windows recovery", 1997000000, 2000408575))
        self.refused(report(parts), "overlaps the Nacre partition")

    def test_a_4096_byte_drive_has_a_shorter_table(self):
        blocks = 250_000_000
        parts = ((NACRE, "Nacre pool", 1000, blocks - 5 - 1),)
        stick.parse_report(report(parts, blocks=blocks, block=4096))
        parts = ((NACRE, "Nacre pool", 1000, blocks - 5),)
        self.refused(report(parts, blocks=blocks, block=4096), "backup GPT")

    def test_a_report_that_is_not_the_whole_read_only_report(self):
        self.refused(report(drop=("driver build",)), "not the report of the read-only build")
        self.refused(report().replace("read-only (no Write command exists in this build)",
                                      "write (a Write command exists in this build)"), "read-only build")
        self.refused(report(drop=("status:",)), "status: complete")
        self.refused(report(drop=("gpt: entries CRC",)), "CRCs")
        self.refused(report().replace("header CRC ok", "header CRC WRONG"), "CRCs")
        self.refused(report(drop=("controller reset",)), "controller was reset")
        self.refused(report(drop=("serial number",)), "serial number")
        self.refused(report(serial="?"), "not readable")
        self.refused(report(drop=("namespace",)), "the namespace")
        self.refused(report(block=1024), "block size")
        self.refused(report(extra=("status: STOPPED: the drive failed a read",)), "status: complete")


class OldReport(unittest.TestCase):
    """The report sticks of master do not hash the backup GPT, the recovery
    partition or the blocks around the window: no stick is made from them."""

    def test_each_hash_line_is_required(self):
        for line in ("sha256 of backup GPT", "sha256 of blocks before", "sha256 of blocks after", "sha256 of recovery"):
            with self.assertRaises(stick.Refused) as caught:
                stick.parse_report(report(drop=(line,)))
            self.assertIn("built from this branch", str(caught.exception))
            self.assertIn("lacks the hash lines", str(caught.exception))

    def test_an_older_report_without_the_system_partitions_parses_and_is_named(self):
        self.assertEqual(stick.unhashed(report()), [])
        older = report(drop=("sha256 of EFI system", "sha256 of reserved"))
        self.assertEqual(stick.parse_report(older), stick.parse_report(report()))
        self.assertEqual(stick.unhashed(older), ["EFI system partition (partition 1)", "reserved partition (partition 2)"])

    def test_a_report_that_says_it_is_not_whole_is_refused(self):
        for line in ("(CUT SHORT: some lines were more than the report holds)", "lines left out: the report was full",
                     "INCOMPLETE: the drive was not read to the end; no stick is made from this report"):
            with self.assertRaises(stick.Refused):
                stick.parse_report(report(extra=(line,)))

    def test_a_report_of_a_driver_ended_at_its_limit_is_refused_and_not_compared(self):
        cut = report(drop=("controller reset", "status:"), extra=(
            "status: STOPPED: the NVMe driver was ended at its time limit of 360 s",)).replace("report: end", "")
        first, rest = cut.split("\n", 1)
        cut = f"{first}\nINCOMPLETE: the NVMe driver was ended at its time limit. No stick is made from this report.\n{rest}"
        with self.assertRaises(stick.Refused):
            stick.parse_report(cut)
        with self.assertRaises(stick.Refused):
            stick.compare(report(), cut)

    def test_fewer_partition_lines_than_were_found_are_refused(self):
        stick.parse_report(report(extra=("found: mbr true, gpt true, 5 partitions",)))
        with self.assertRaises(stick.Refused):
            stick.parse_report(report(extra=("found: mbr true, gpt true, 6 partitions",)))

    def test_a_recovery_partition_too_large_to_read_is_said_so(self):
        text = report().replace("sha256 of recovery partition", "not read, larger than 8 GiB: recovery partition")
        stick.parse_report(text)

    def test_no_recovery_partition_needs_no_line(self):
        stick.parse_report(report(PARTITIONS[:4]))


class Build(unittest.TestCase):
    window = dict(serial="S6XYNX0T123456A", nsid=1, block=512, first=1955739648, count=41943040, blocks=BLOCKS)

    def image(self, zero=False, *more):
        mark = stick.ZERO_MARK + b"a Write command exists in this build)\0" + stick.ASK_MARK if zero else stick.WRITE_MARK + b" (a Write command exists in this build)"
        return b"\0".join((b"junk", mark, stick.gate_text(self.window).encode(), b"more", *more))

    def test_the_build_environment_has_nothing_that_changes_what_is_compiled(self):
        dirty = {"RUSTFLAGS": "-C opt-level=0", "CARGO_ENCODED_RUSTFLAGS": "x", "CARGO_BUILD_RUSTFLAGS": "y",
                 "CARGO_BUILD_TARGET": "z", "CARGO_FEATURE_FOO": "1", "CARGO_HOME": "/h", "PATH": "/bin",
                 "NACRE_BOOT_OPTIONS": "trusted-dma=0:1.0"}
        env = stick.write_environment(dirty, self.window)
        self.assertEqual({k for k in env if not k.startswith("NACRE_NVME_")}, {"CARGO_HOME", "PATH"})
        self.assertNotIn("NACRE_BOOT_OPTIONS", stick.read_only_environment(dirty))

    def test_a_read_only_stick_takes_nothing_of_the_callers_that_compiles(self):
        dirty = {"RUSTFLAGS": "x", "CARGO_ENCODED_RUSTFLAGS": "x", "CARGO_BUILD_RUSTFLAGS": "y",
                 "CARGO_FEATURE_NVME_WRITE": "1", "CARGO_FEATURE_USB_WRITE": "1", "NACRE_NVME_SERIAL": "S",
                 "NACRE_TEST_USB_STOP": "z", "NACRE_USB_REPORT_REV": "abc", "CARGO_HOME": "/h", "PATH": "/bin"}
        self.assertEqual(stick.read_only_environment(dirty), {"CARGO_HOME": "/h", "PATH": "/bin"})
        self.assertEqual(stick.read_only_environment(dirty, keep=("NACRE_USB_REPORT_REV",))["NACRE_USB_REPORT_REV"],
                         "abc")

    def test_a_write_stick_with_the_muting_driver_is_refused(self):
        self.assertEqual(stick.INFO_MUTE_MARK, stick.load_matrix().INFO_MUTE_MARK)
        stick.check_write_image(self.image(), self.window, zero=False)
        with self.assertRaisesRegex(stick.Refused, "a test's driver"):
            stick.check_write_image(self.image(False, stick.INFO_MUTE_MARK), self.window, zero=False)

    def test_a_full_that_can_write_is_refused(self):
        matrix = stick.load_matrix()
        good = b"\0".join((b"junk", stick.READ_ONLY_MARK, b"nacre-gate: none;", b"more"))
        stick.check_full_image(good, matrix)
        write = b"\0".join((b"junk", stick.WRITE_MARK + b" (a Write command exists in this build)",
                            stick.gate_text(self.window).encode()))
        for image in (write, good + stick.WRITE_MARK, good + stick.ZERO_MARK, good + stick.READ_ONLY_MARK,
                      good + b"nacre-gate: none;", good + stick.gate_text(self.window).encode(),
                      good.replace(b"nacre-gate: none;", b""), good + matrix.USB_STOR_WRITE_MARK,
                      good + b"NACRE.RPT", good + matrix.USB_HOOKS_MARK, good + matrix.CRASH_MARKS[0]):
            with self.assertRaises(stick.Refused):
                stick.check_full_image(image, matrix)

    def test_no_stick_takes_a_variable_that_compiles(self):
        for name in ("CARGO_TARGET_X86_64_UNKNOWN_UEFI_RUSTFLAGS", "CARGO_TARGET_DIR", "CARGO_PROFILE_RELEASE_LTO",
                     "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTFLAGS", "RUSTC_BOOTSTRAP",
                     "RUSTUP_TOOLCHAIN"):
            dirty = {name: "x", "PATH": "/bin"}
            self.assertEqual(stick.read_only_environment(dirty), {"PATH": "/bin"}, name)
            self.assertNotIn(name, stick.write_environment(dirty, self.window), name)

    def test_a_cargo_config_that_changes_the_build_is_refused(self):
        with tempfile.TemporaryDirectory() as top:
            source, home = os.path.join(top, "a", "source"), os.path.join(top, "home")
            for folder in (os.path.join(source, ".cargo"), home):
                os.makedirs(folder)

            def config(folder, text):
                with open(os.path.join(folder, "config.toml"), "w") as f:
                    f.write(text)

            environment = {"CARGO_HOME": home}
            repository = '[target.aarch64-unknown-none-softfloat]\nrustflags = ["-Cx"]\n[alias]\nx = "run"\n'
            config(os.path.join(source, ".cargo"), repository)
            config(home, "[profile.dev]\ndebug = true\n")
            stick.check_cargo_config(source, environment)
            for text in ('[build]\nrustflags = ["--cfg", "x"]\n', '[build]\nrustc-wrapper = "w"\n',
                         '[target.x86_64-unknown-uefi]\nrustflags = []\n',
                         "[target.'cfg(all())']\nrustflags = []\n", '[env]\nNACRE_BOOT_OPTIONS = "x"\n',
                         "[profile.release]\nlto = false\n", 'paths = ["x"]\n', '[patch.crates-io]\nx = { path = "x" }\n',
                         '[source.crates-io]\nreplace-with = "x"\n', "not toml ["):
                config(home, text)
                with self.assertRaises(stick.Refused, msg=text):
                    stick.check_cargo_config(source, environment)
            # An ancestor of the source's counts too.
            config(home, "")
            os.makedirs(os.path.join(top, "a", ".cargo"))
            config(os.path.join(top, "a", ".cargo"), '[build]\nrustflags = []\n')
            with self.assertRaises(stick.Refused):
                stick.check_cargo_config(source, environment)

    def test_nvme_off_is_in_the_image_exactly_when_asked_for(self):
        matrix = stick.load_matrix()
        plain = b"\0".join((b"junk", stick.READ_ONLY_MARK, b"nacre-gate: none;", b"more"))
        old = plain + stick.NVME_OFF_OPTIONS.encode()
        off = old + stick.KEEPS_NVME_OFF
        stick.check_full_image(off, matrix, True)
        # And a revision whose kernel lets a file take the option back.
        for image, asked in ((plain, True), (off, False), (old, True)):
            with self.assertRaises(stick.Refused):
                stick.check_full_image(image, matrix, asked)

    def test_the_features_are_one_build_or_the_other(self):
        self.assertEqual(stick.write_features(False), ["nvme-write"])
        self.assertEqual(stick.write_features(True), ["nvme-zero"])

    def test_the_environment_is_the_reports_and_no_other(self):
        env = stick.write_environment({"NACRE_NVME_FIRST": "1", "NACRE_NVME_EXPECT_SERIAL": "x", "PATH": "/bin"}, self.window)
        self.assertEqual(env["NACRE_NVME_FIRST"], "1955739648")
        self.assertEqual(env["NACRE_NVME_COUNT"], "41943040")
        self.assertEqual(env["NACRE_NVME_SERIAL"], "S6XYNX0T123456A")
        self.assertEqual((env["NACRE_NVME_NSID"], env["NACRE_NVME_BLOCK"]), ("1", "512"))
        self.assertNotIn("NACRE_NVME_EXPECT_SERIAL", env)
        self.assertEqual(env["PATH"], "/bin")

    def refused(self, image, zero=False):
        with self.assertRaises(stick.Refused):
            stick.check_write_image(image, self.window, zero)

    def test_the_right_images_pass(self):
        stick.check_write_image(self.image(), self.window, False)
        stick.check_write_image(self.image(True), self.window, True)

    def test_a_clearing_stick_that_does_not_ask_is_refused(self):
        # A revision whose stick erases when it is started.
        with self.assertRaisesRegex(stick.Refused, "does not ask for a typed line"):
            stick.check_write_image(self.image(True).replace(stick.ASK_MARK, b""), self.window, True)

    def test_the_bench_stick_needs_its_revision_next_to_the_report_header(self):
        header = b"nacre storage bench report, revision "
        good = self.image() + b"\0" + header + b"abc1234" + b"\0" * 20
        stick.check_write_image(good, self.window, False, True, "abc1234")
        for image, revision in ((self.image(), "abc1234"),                      # no report text
                                (good, "def5678"),                              # another revision
                                (good + header + b"abc1234", "abc1234"),        # twice
                                (good, None)):                                   # no revision given
            with self.assertRaises(stick.Refused):
                stick.check_write_image(image, self.window, False, True, revision)

    def test_the_two_builds_are_never_taken_for_each_other(self):
        self.refused(self.image(True), False)
        self.refused(self.image(False), True)
        both = self.image(False, stick.ZERO_MARK)
        self.refused(both, False)
        self.refused(self.image(False, stick.READ_ONLY_MARK), False)
        self.refused(self.image(False, b"nvz: nacre NVMe zeroing stick"), False)

    def test_the_gate_must_be_the_reports_and_once(self):
        other = dict(self.window, first=self.window["first"] + 1)
        for text in (stick.gate_text(other).encode(), b"nacre-gate: none;"):
            image = b"\0".join((stick.WRITE_MARK + b" (a Write command exists in this build)", text))
            self.refused(image)
        # Twice, or a second different one.
        self.refused(self.image(False, stick.gate_text(self.window).encode()))
        self.refused(self.image(False, stick.gate_text(dict(self.window, count=1)).encode()))
        self.refused(b"nothing")


class Compare(unittest.TestCase):
    FIRST, SECOND = report(), report(run="0000000000000002")

    def test_equal_reports_compare_either_way_round(self):
        for a, b in ((self.FIRST, self.SECOND), (self.SECOND, self.FIRST)):
            status, said = stick.compare(a, b)
            self.assertEqual(status, 0)
            self.assertIn("compared 7 hash lines of 7 expected", said)

    def test_one_changed_digit_is_named(self):
        changed = self.SECOND.replace("4" * 64, "4" * 63 + "5", 1)
        status, said = stick.compare(self.FIRST, changed)
        self.assertEqual(status, 1)
        self.assertEqual([line.split("\n")[0] for line in said if line.startswith("DIFFERS")],
                         ["DIFFERS: EFI system partition (partition 1)"])

    def test_a_missing_or_damaged_line(self):
        for name in ("sha256 of LBA 0", "sha256 of backup GPT", "sha256 of EFI", "sha256 of reserved",
                     "sha256 of blocks before"):
            without = report(drop=(name,), run="0000000000000002")
            for a, b in ((self.FIRST, without), (report(drop=(name,)), without)):
                try:
                    status, _ = stick.compare(a, b)
                except stick.Refused:
                    continue
                self.assertEqual(status, 1, name)
        for damaged in (self.SECOND.replace("5" * 64, "5" * 63), self.SECOND.replace("5" * 64, "5" * 63 + "g")):
            with self.assertRaisesRegex(stick.Refused, "damaged hash line"):
                stick.compare(self.FIRST, damaged)

    def test_what_cannot_be_compared(self):
        for a, b, why in (("", self.SECOND, "the first report"), (self.FIRST, "", "the second report"),
                          (self.FIRST, self.FIRST, "one run"),
                          (self.FIRST, self.SECOND.replace("abc1234", "def5678"), "two builds"),
                          (self.FIRST, self.SECOND.replace("T123456A", "T000000B"), "same drive"),
                          (self.FIRST, report(), "one run")):
            with self.assertRaisesRegex(stick.Refused, why):
                stick.compare(a, b)

    def test_the_command(self):
        script = os.path.join(ROOT, "scripts", "laptop-stick.py")
        with tempfile.TemporaryDirectory() as folder:
            paths = [os.path.join(folder, name) for name in ("before", "after", "changed")]
            for path, text in zip(paths, (self.FIRST, self.SECOND, self.SECOND.replace("2" * 64, "3" * 64))):
                with open(path, "w", newline="") as f:
                    f.write(text)
            def run(a, b):
                return subprocess.run([sys.executable, script, "--compare", a, b], capture_output=True, text=True)
            for a, b, status in ((paths[0], paths[1], 0), (paths[0], paths[2], 1), (paths[0], paths[0], 1)):
                done = run(a, b)
                self.assertEqual(done.returncode, status, done.stderr)
                self.assertNotIn("S6XYNX0T", done.stdout + done.stderr)
            self.assertIn("the same file", run(paths[0], paths[0]).stderr)


class NvmeSave(unittest.TestCase):
    """What the image of the kernel that saves the NVMe report must hold."""

    def test_only_a_read_only_driver_and_a_writer_of_sticks_pass(self):
        matrix = stick.load_matrix()
        good = b"\0".join((stick.READ_ONLY_MARK, stick.USB_SAVE_MARK, *matrix.USB_WRITE_MARKS,
                           matrix.USB_STOR_WRITE_MARK, stick.NVME_SAVE_MARK))
        stick.check_nvme_save("kernel", matrix, good)
        for what, bad in (("the writing driver", good + stick.WRITE_MARK),
                          ("the zeroing driver", good + stick.ZERO_MARK),
                          ("two read-only drivers", good + stick.READ_ONLY_MARK),
                          ("no read-only driver", good.replace(stick.READ_ONLY_MARK, b"")),
                          ("a window", good + b"nacre-gate: serial=S nsid=1;"),
                          ("a test's writer", good + matrix.USB_TEST_MARKS[0]),
                          ("no writer of sticks", good.replace(matrix.USB_STOR_WRITE_MARK, b"")),
                          ("another kernel", good.replace(stick.NVME_SAVE_MARK, b""))):
            with self.subTest(what), self.assertRaises(SystemExit):
                stick.check_nvme_save("kernel", matrix, bad)


class FullWrite(unittest.TestCase):
    """`--full-write`: the everyday kernel that writes the drive."""

    window = Build.window
    matrix = stick.load_matrix()
    revision = "abc1234"
    built = b"built from revision abc1234;"

    def image(self, *more, gate=None, marks=stick.FULL_MARKS, built=built, options=stick.NO_BUILT_IN):
        return b"\0".join((b"junk", stick.WRITE_MARK + b" (a Write command exists in this build)",
                           gate or stick.gate_text(self.window).encode(), built, options, *marks, *more))

    def pool(self, **kind):
        return report(extra=("pearl: formatted pool",), **kind)

    def refused(self, image, reason, window=None):
        with self.assertRaisesRegex(stick.Refused, reason):
            stick.check_full_write_image(image, self.matrix, window or self.window, self.revision)

    def refused_report(self, text, reason):
        with self.assertRaisesRegex(stick.Refused, reason):
            stick.full_window(text)

    def test_the_right_report_and_image_pass(self):
        window = stick.full_window(self.pool())
        self.assertEqual((window["first"], window["count"], window["partition"]), (1955739648, 41943040, 4))
        stick.check_full_write_image(self.image(), self.matrix, window, self.revision)

    def test_a_report_that_is_not_good_or_not_of_one_partition(self):
        two = PARTITIONS + ((NACRE, "Nacre pool", 2000408576, 2000408700),)
        self.refused_report(self.pool(partitions=two), "shows 2 partitions of the Nacre type")
        self.refused_report(self.pool(partitions=PARTITIONS[:3] + PARTITIONS[4:]), "shows 0 partitions")
        self.refused_report(self.pool().replace("header CRC ok", "header CRC WRONG"), "CRCs are right")
        self.refused_report(self.pool(drop=("gpt: entries CRC",)), "CRCs are right")

    def test_a_partition_line_that_does_not_parse_is_refused(self):
        # One stray space would hide a second Nacre partition, or one over the
        # window.
        second = (f"gpt: partition 6 type {NACRE} (Nacre pool), id 30303030-3030-3030-3030-303030303030, "
                  "LBA 2000408576 to 2000408700, attributes 0x0000000000000000, name \"x\"")
        for line in (second.replace("partition 6", "partition  6"), second.replace("gpt: ", "gpt:  "),
                     second.replace(", LBA", ",  LBA"), second.replace("gpt: ", "gpt : "),
                     second.replace("gpt: partition", "GPT: Partition"),
                     "gpt: partition 6 type something else"):
            self.refused_report(report(extra=("pearl: formatted pool", line)), "partition line that does not parse")

    def test_a_partition_without_a_formatted_pool_is_refused(self):
        for extra in ((), ("pearl: window is zero",), ("pearl: window holds unknown data",),
                      ("pearl: window not checked",),
                      ("pearl: formatted pool, but the label at one end is not valid",),
                      ("pearl: formatted pool", "pearl: window is zero")):
            self.refused_report(report(extra=extra), "not 'formatted pool'")

    def test_an_image_of_another_report_or_a_wrong_number_is_refused(self):
        for change in (dict(serial="S0ANOTHER000000"), dict(first=self.window["first"] + 1),
                       dict(count=self.window["count"] - 1), dict(nsid=2), dict(block=4096)):
            self.refused(self.image(gate=stick.gate_text(dict(self.window, **change)).encode()),
                         "gate text .* is not in the image exactly once")
        # The image is right for its own report, and not for another.
        other = stick.full_window(self.pool(serial="S0ANOTHER000000"))
        self.refused(self.image(), "gate text .* is not in the image exactly once", window=other)

    def test_the_reading_build_and_the_nvme_write_test_build_are_refused(self):
        self.refused(b"\0".join((b"junk", stick.READ_ONLY_MARK, b"nacre-gate: none;", *stick.FULL_MARKS)),
                     "driver build line .* is not in the image exactly once")
        self.refused(self.image(stick.READ_ONLY_MARK), "another build of the driver")
        self.refused(self.image(stick.ZERO_MARK), "another build of the driver")
        self.refused(self.image(marks=()), "not a `full` that says it writes")
        for mark in stick.FULL_MARKS:
            others = tuple(m for m in stick.FULL_MARKS if m != mark)
            self.refused(self.image(marks=others), "not a `full` that says it writes and formats nothing")

    def test_a_second_gate_however_spelled_is_refused(self):
        for second in (stick.gate_text(self.window).encode(), b"nacre-gate: none;", b"nacre-gate:serial=x;",
                       b"NACRE-GATE: none;", b"nacre-gate = none"):
            self.refused(self.image(second), "gate text")

    def test_an_image_of_another_revision_is_refused(self):
        for built in (b"", b"built from revision abc1235;", b"built from revision abc1234",
                      self.built + b"\0" + self.built, self.built + b"\0built from revision def5678;"):
            self.refused(self.image(built=built), "does not say exactly once that it was")

    def test_compiled_in_options_are_refused(self):
        for options in (b"", b"nacre-built-in-options: set;", stick.NO_BUILT_IN + b"\0nacre-built-in-options: set;"):
            self.refused(self.image(options=options), "no options, nvme=off among them")
        self.refused(self.image(stick.NVME_OFF_OPTIONS.encode()), "nvme=off is compiled in")

    def test_a_usb_writer_or_test_hooks_are_refused(self):
        for mark in stick.never_in_full(self.matrix):
            self.refused(self.image(mark), "the image holds")

    def test_a_dirty_environment_does_not_reach_the_build(self):
        dirty = {"RUSTFLAGS": "x", "CARGO_BUILD_RUSTFLAGS": "y", "CARGO_FEATURE_USB_WRITE": "1", "RUSTC_WRAPPER": "w",
                 "NACRE_NVME_FIRST": "1", "NACRE_NVME_EXPECT_SERIAL": "x", "NACRE_BOOT_OPTIONS": "nvme=off",
                 "NACRE_TEST_USB_STOP": "z", "NACRE_USB_SAVE_REV": "abc", "CARGO_HOME": "/h", "PATH": "/bin"}
        self.assertEqual(stick.full_write_environment(dirty, self.window),
                         {"CARGO_HOME": "/h", "PATH": "/bin", "NACRE_NVME_SERIAL": "S6XYNX0T123456A",
                          "NACRE_NVME_NSID": "1", "NACRE_NVME_BLOCK": "512", "NACRE_NVME_FIRST": "1955739648",
                          "NACRE_NVME_COUNT": "41943040"})

    def test_nvme_off_is_not_taken_with_it(self):
        for arguments in (["--full-write", "--nvme-off", "R", "HEAD"], ["--full-write", "R", "--nvme-off", "HEAD"]):
            done = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "laptop-stick.py"), *arguments],
                                  capture_output=True, text=True)
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("--nvme-off is for --full", done.stderr)


class FullWasm(unittest.TestCase):
    """`--full-wasm`: the plain `full` with the hashes of the two WebAssembly files that go beside it (docs/design-wasm-direct.md section 7)."""

    def files(self, top, runner=b"runner", translator=b"translator"):
        paths = []
        for name, data in (("run", runner), ("tr", translator)):
            paths.append(os.path.join(top, name))
            with open(paths[-1], "wb") as f:
                f.write(data)
        return paths

    def image(self, extra=b""):
        return b"\0".join((b"junk", stick.READ_ONLY_MARK, b"nacre-gate: none;", extra, b"more"))

    def test_the_hashes_are_of_the_files_as_read(self):
        with tempfile.TemporaryDirectory() as top:
            runner, translator, hashes = stick.wasm_files(*self.files(top))
        self.assertEqual((runner, translator), (b"runner", b"translator"))
        self.assertEqual(hashes, (hashlib.sha256(b"runner").hexdigest(), hashlib.sha256(b"translator").hexdigest()))

    def test_a_file_that_cannot_be_put_beside_the_image_is_refused(self):
        with tempfile.TemporaryDirectory() as top:
            for runner, translator in ((b"", b"t"), (b"r", b""), (b"same", b"same"),
                                       (b"r" * ((8 << 20) + 1), b"t"), (b"r", b"t" * ((8 << 20) + 1))):
                with self.assertRaises(stick.Refused, msg=(len(runner), len(translator))):
                    stick.wasm_files(*self.files(top, runner, translator))
            with self.assertRaises(stick.Refused):
                stick.wasm_files(os.path.join(top, "none"), os.path.join(top, "none too"))
            # The largest the shell reads is taken.
            stick.wasm_files(*self.files(top, b"r" * (8 << 20), b"t"))

    def test_the_environment_has_these_hashes_and_no_other_of_nacre(self):
        hashes = ("a" * 64, "b" * 64)
        saved = dict(os.environ)
        try:
            os.environ.update({"NACRE_WASM_RUNNER_SHA256": "c" * 64, "NACRE_WASM_TRANSLATE_SHA256": "d" * 64, "NACRE_NVME_SERIAL": "S",
                               "NACRE_BOOT_OPTIONS": "x", "RUSTFLAGS": "y"})
            environment = stick.wasm_environment(hashes)
        finally:
            os.environ.clear()
            os.environ.update(saved)
        self.assertEqual((environment["NACRE_WASM_RUNNER_SHA256"], environment["NACRE_WASM_TRANSLATE_SHA256"]), hashes)
        self.assertEqual({k for k in environment if k.startswith("NACRE_")}, set(stick.WASM_VARIABLES))
        self.assertNotIn("RUSTFLAGS", environment)

    def test_the_image_must_hold_exactly_the_hashes_of_the_files(self):
        matrix = stick.load_matrix()
        hashes = ("a" * 64, "b" * 64)
        mark = stick.wasm_mark(hashes)
        stick.check_full_image(self.image(mark), matrix, wasm=hashes)
        other = stick.wasm_mark(("a" * 64, "c" * 64))
        for image in (self.image(), self.image(other), self.image(mark + b"\0" + mark), self.image(mark + b"\0" + other),
                      self.image(b"nacre-wasm: none;")):
            with self.assertRaises(stick.Refused):
                stick.check_full_image(image, matrix, wasm=hashes)

    def test_no_other_stick_holds_these_hashes(self):
        matrix = stick.load_matrix()
        mark = stick.wasm_mark(("a" * 64, "b" * 64))
        with self.assertRaises(stick.Refused):
            stick.check_full_image(self.image(mark), matrix)
        stick.check_full_image(self.image(b"nacre-wasm: none;"), matrix)
        self.assertIn(matrix.WASM_MARK_HASHED, stick.never_in_full(matrix))
        self.assertNotIn(matrix.WASM_MARK_HASHED, stick.never_in_full(matrix, True))

    def test_the_stick_that_writes_the_drive_can_hold_them_too_and_only_then(self):
        writing = FullWrite("test_the_right_report_and_image_pass")
        window = writing.window
        hashes = ("a" * 64, "b" * 64)
        mark = stick.wasm_mark(hashes)
        image = writing.image(mark)
        stick.check_full_write_image(image, writing.matrix, window, writing.revision, hashes)
        # Without the asking, the hashes are refused, as in every other stick; with it, they must be the files'.
        with self.assertRaises(stick.Refused):
            stick.check_full_write_image(image, writing.matrix, window, writing.revision)
        other = writing.image(stick.wasm_mark(("a" * 64, "c" * 64)))
        for bad in (writing.image(), other, writing.image(mark, mark)):
            with self.assertRaises(stick.Refused):
                stick.check_full_write_image(bad, writing.matrix, window, writing.revision, hashes)

    def test_the_writing_stick_environment_has_the_window_and_the_hashes_and_nothing_else_of_nacre(self):
        window = FullWrite.window
        hashes = ("a" * 64, "b" * 64)
        environment = dict(stick.full_write_environment({"NACRE_WASM_RUNNER_SHA256": "c" * 64, "PATH": "/bin"}, window), NACRE_FULL_REV="abc1234")
        self.assertNotIn("NACRE_WASM_RUNNER_SHA256", environment)
        environment = stick.with_wasm_hashes(environment, hashes)
        self.assertEqual(environment["NACRE_WASM_TRANSLATE_SHA256"], hashes[1])

    def test_the_stick_is_refused_by_its_arguments_before_anything_is_built(self):
        script = os.path.join(ROOT, "scripts", "laptop-stick.py")
        with tempfile.TemporaryDirectory() as top:
            runner, translator = self.files(top)
            empty = self.files(top, b"", b"t")[0]
            for arguments in (["--full-wasm", runner, "HEAD"], ["--full-wasm", "--nvme-off", runner, translator, "HEAD"],
                              ["--full-wasm", runner, translator, "HEAD", "extra"], ["--full-wasm", empty, translator, "HEAD"],
                              ["--full-wasm", os.path.join(top, "none"), translator, "HEAD"],
                              ["--full-write", "--wasm", runner, translator, "R"], ["--full-write", "--wasm", runner, "R", "HEAD"],
                              ["--full-write", "--wasm", empty, translator, "R", "HEAD"],
                              ["--full-write", "--wasm", "--nvme-off", runner, translator, "R", "HEAD"]):
                done = subprocess.run([sys.executable, script, *arguments], capture_output=True, text=True, timeout=60)
                self.assertNotEqual(done.returncode, 0, arguments)
                self.assertNotIn("building", done.stdout, arguments)


class Everyday(unittest.TestCase):
    """`--everyday`: the one kernel with two writers, the drive's inside the gate and the Pearl stick's inside its pool."""

    writing = FullWrite("test_the_right_report_and_image_pass")
    matrix, window, revision = writing.matrix, writing.window, writing.revision
    hashes = ("a" * 64, "b" * 64)
    both = (matrix.PEARL_WRITE_MARK, matrix.USB_STOR_WRITE_MARK)

    def image(self, *more, **kind):
        return self.writing.image(stick.wasm_mark(self.hashes), *more, **kind)

    def check(self, image, window=None):
        stick.check_everyday_image(image, self.matrix, window or self.window, self.revision, self.hashes)

    def refused(self, image, reason="", window=None):
        with self.assertRaisesRegex(stick.Refused, reason):
            self.check(image, window)

    def test_the_right_image_passes(self):
        self.check(self.image(*self.both))

    def test_each_writer_must_be_there_once(self):
        pearl, sends = self.both
        self.refused(self.image(pearl), "lacks the mark of the code that writes")
        self.refused(self.image(sends), "not in the image exactly once")
        self.refused(self.image(pearl, sends, pearl), "not in the image exactly once")
        self.refused(self.image(), "not in the image exactly once")
        good = self.image(*self.both)
        self.refused(good.replace(stick.WRITE_MARK, stick.READ_ONLY_MARK), "driver build line")
        self.refused(good + stick.WRITE_MARK, "driver build line")
        self.refused(good.replace(stick.gate_text(self.window).encode(), b"nacre-gate: none;"), "gate text")

    def test_nothing_else_that_writes_or_tests_is_taken(self):
        for mark in (*stick.never_in_full(self.matrix, True), stick.ZERO_MARK, stick.READ_ONLY_MARK, stick.ASK_MARK[:5] + b"nacre NVMe zeroing stick",
                     stick.gate_text(self.window).encode(), b"nacre-gate: none;", stick.NVME_OFF_OPTIONS.encode()):
            if mark not in self.both:
                self.refused(self.image(*self.both, mark))

    def test_what_the_writing_stick_refuses_is_refused(self):
        self.refused(self.image(*self.both, gate=stick.gate_text(dict(self.window, first=1)).encode()), "gate text")
        self.refused(self.image(*self.both, built=b"built from revision def5678;"), "exactly once that it was")
        self.refused(self.image(*self.both, marks=stick.FULL_MARKS[:2]), "formats nothing")
        self.refused(self.image(*self.both, options=b""), "no options")
        self.refused(self.writing.image(*self.both), "hashes of the WebAssembly")

    def test_no_other_option_takes_its_image(self):
        image = self.image(*self.both)
        for check in (lambda: stick.check_full_write_image(image, self.matrix, self.window, self.revision, self.hashes),
                      lambda: stick.check_pearl_image(image, self.matrix),
                      lambda: stick.check_full_image(image, self.matrix, wasm=self.hashes),
                      lambda: stick.check_write_image(image, self.window, True)):
            with self.assertRaises(stick.Refused):
                check()
        # Nor is the image of the one writer or of the other taken for it.
        self.refused(self.image())
        self.refused(b"\0".join((b"junk", stick.READ_ONLY_MARK, b"nacre-gate: none;", *self.both, stick.NO_BUILT_IN)))

    def test_it_is_refused_by_its_arguments_before_anything_is_built(self):
        script = os.path.join(ROOT, "scripts", "laptop-stick.py")
        with tempfile.TemporaryDirectory() as top:
            paths = {}
            for name, data in (("run", b"runner"), ("tr", b"translator"), ("good", self.writing.pool().encode()),
                               ("empty", report(extra=("pearl: window is zero",)).encode()),
                               ("two", self.writing.pool(partitions=PARTITIONS + ((NACRE, "Nacre pool", 2000408576, 2000408700),)).encode())):
                paths[name] = os.path.join(top, name)
                with open(paths[name], "wb") as f:
                    f.write(data)
            files = [paths["run"], paths["tr"]]
            for arguments, reason in ((files + [paths["empty"], "HEAD"], "not 'formatted pool'"), (files + [paths["two"], "HEAD"], "shows 2 partitions"),
                                      ([paths["good"], "HEAD"], "Usage"), (["--wasm", *files, paths["good"], "HEAD"], "Usage"),
                                      (["--nvme-off", *files, paths["good"], "HEAD"], "--nvme-off is for --full"),
                                      ([paths["run"], paths["run"], paths["good"], "HEAD"], "the same file")):
                done = subprocess.run([sys.executable, script, "--everyday", *arguments], capture_output=True, text=True, timeout=60)
                self.assertNotEqual(done.returncode, 0, arguments)
                self.assertIn(reason, done.stderr)
                self.assertNotIn("building", done.stdout, arguments)


class Source(unittest.TestCase):
    """The private copy a stick is built from is of the revision asked for."""

    def repository(self, path, text):
        os.makedirs(path)
        with open(os.path.join(path, "Cargo.toml"), "w") as f:
            f.write(text)
        for arguments in (["init", "-q"], ["add", "Cargo.toml"],
                          ["-c", "user.name=t", "-c", "user.email=t@invalid", "-c", "commit.gpgsign=false",
                           "commit", "-q", "-m", text]):
            stick.git(*arguments, cwd=path)
        return stick.git("rev-parse", "HEAD", cwd=path)

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = os.path.realpath(folder.name)
        for name, value in (("ROOT", os.path.join(self.folder, "asked")), ("OUT", os.path.join(self.folder, "out"))):
            self.addCleanup(setattr, stick, name, getattr(stick, name))
            setattr(stick, name, value)
        self.revision = self.repository(stick.ROOT, "asked")
        other = os.path.join(self.folder, "other")
        self.other = self.repository(other, "other")
        saved = dict(os.environ)
        self.addCleanup(lambda: (os.environ.clear(), os.environ.update(saved)))
        os.environ.update(GIT_DIR=os.path.join(other, ".git"), GIT_WORK_TREE=other)

    def test_the_callers_git_variables_are_not_followed(self):
        source = stick.make_source(self.revision)
        with open(os.path.join(source, "Cargo.toml")) as f:
            self.assertEqual(f.read(), "asked")
        self.assertEqual(stick.git_environment({"GIT_DIR": "a", "GIT_INDEX_FILE": "b", "PATH": "c"}), {"PATH": "c"})

    def test_a_folder_without_its_own_manifest_or_of_another_commit_is_refused(self):
        source = stick.make_source(self.revision)
        with self.assertRaisesRegex(stick.Refused, "holds .*, not "):
            stick.check_source(source, self.other)
        for name, text in (("Cargo.toml", "changed"), ("added.rs", "added")):
            with open(os.path.join(source, name), "w") as f:
                f.write(text)
            with self.assertRaisesRegex(stick.Refused, "is not as .* has it"):
                stick.check_source(source, self.revision)
            source = stick.make_source(self.revision)
        os.remove(os.path.join(source, "Cargo.toml"))
        with self.assertRaisesRegex(stick.Refused, "no Cargo.toml of its own"):
            stick.check_source(source, self.revision)
        # A folder inside another repository is not a copy of its own.
        inside = os.path.join(stick.ROOT, "inside")
        os.makedirs(inside)
        with open(os.path.join(inside, "Cargo.toml"), "w") as f:
            f.write("asked")
        with self.assertRaisesRegex(stick.Refused, "not a checkout of its own"):
            stick.check_source(inside, self.revision)


if __name__ == "__main__":
    unittest.main(argv=[sys.argv[0]] + sys.argv[1:])
