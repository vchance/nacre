//! The NVMe report that the kernel `nvme-save` makes (`docs/design-usb.md`
//! 10.8).

use nacre_report::{nvme_report, Lines, Look, Wrong};

/// A report one can write the drive from; `{H}` stands for a digest.
const LINES: &str = "pci 0000:01:00.0: handed out, confined\n\
    nvr: driver build: read-only (no Write command exists in this build)\n\
    iommu: unit 0 on\n\
    nvr: gpt: header at LBA 1, backup at LBA 99, revision 0x00010000, header size 92, header CRC ok\n\
    nvr: gpt: entries CRC ok\n\
    nvr: gpt: partition 1 type c12a7328-f81f-11d2-ba4b-00a0c93ec93b (EFI system partition), id 1\n\
    nvr: gpt: partition 2 type e3c9e316-0b5c-4db8-817d-f92df00215ae (Microsoft reserved), id 2\n\
    nvr: gpt: partition 3 type 48b6bc8e-8ee2-4916-8b74-dcfd944aabca (Nacre pool), id 3\n\
    nvr: gpt: partition 4 type de94bba4-06d1-4d40-a16a-bfd50179d6ac (Windows recovery), id 4\n\
    nvr: sha256 of LBA 0 to 33 (34 blocks, 17408 bytes): {H}\n\
    nvr: sha256 of backup GPT, LBA 1 to 2 (2 blocks, 1 bytes): {H}\n\
    nvr: sha256 of EFI system partition (partition 1), LBA 1 to 2 (2 blocks, 1 bytes): {H}\n\
    nvr: sha256 of reserved partition (partition 2), LBA 1 to 2 (2 blocks, 1 bytes): {H}\n\
    nvr: sha256 of blocks before the Nacre partition (partition 3), LBA 1 to 2 (2 blocks, 1 bytes): {H}\n\
    nvr: sha256 of blocks after the Nacre partition (partition 3), LBA 1 to 2 (2 blocks, 1 bytes): {H}\n\
    nvr: not read, larger than 8 GiB: recovery partition (partition 4), LBA 1 to 2 (2 blocks, 1 bytes)\n\
    nvr: controller reset: done: CC.EN cleared and CSTS.RDY dropped\n\
    nvr: status: complete\n\
    nvr: end\n";

fn whole() -> String {
    LINES.replace("{H}", &"0".repeat(64))
}

fn compose(log: &str, lost: bool, missing: Option<usize>, room: usize) -> (String, Look) {
    let bytes = log.as_bytes();
    let get = |i: usize| (Some(i) != missing).then(|| bytes[i]);
    let mut into = vec![0; room];
    let (used, look) = nvme_report(&Lines { get: &get, len: bytes.len(), lost }, "abc1234", &mut into);
    (String::from_utf8(into[..used].to_vec()).unwrap(), look)
}

#[test]
fn the_kernels_lines_stand_before_the_drives_and_the_report_ends() {
    let (text, look) = compose(&whole(), false, None, 8192);
    assert_eq!(look, Look::Complete);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "nacre NVMe read-only report, revision abc1234");
    let at = |line: &str| lines.iter().position(|&l| l == line).unwrap_or_else(|| panic!("no {line:?} in {text}"));
    let kernel = at("== the kernel's lines about PCI functions and the IOMMU ==");
    let drive = at("== the drive ==");
    assert!(kernel < at("pci 0000:01:00.0: handed out, confined") && at("iommu: unit 0 on") < drive);
    assert!(drive < at("driver build: read-only (no Write command exists in this build)"));
    assert!(drive < at("status: complete"));
    assert_eq!(*lines.last().unwrap(), "report: end");
    assert!(!text.contains("nvr:") && !text.contains("INCOMPLETE"));
}

#[test]
fn a_report_that_is_not_whole_never_ends_as_one() {
    let stopped = whole().replace("status: complete", "status: STOPPED: the drive failed a read");
    let no_end = whole().replace("nvr: end\n", "");
    for (what, (text, look)) in [
        ("lines lost", compose(&whole(), true, None, 8192)),
        ("a byte missing", compose(&whole(), false, Some(150), 8192)),
        ("stopped", compose(&stopped, false, None, 8192)),
        ("no last line", compose(&no_end, false, None, 8192)),
        ("cut in a line", compose(&whole()[..whole().len() - 2], false, None, 8192)),
        ("nothing", compose("", false, None, 8192)),
        ("a byte dropped", compose(&format!("nvr-lost\n{}", whole()), false, None, 8192)),
        ("no room", compose(&whole(), false, None, 700)),
    ] {
        assert!(matches!(look, Look::Incomplete(_)), "{what}: {look:?}");
        assert!(!text.contains("report: end"), "{what}: {text}");
    }
}

#[test]
fn a_report_that_is_not_whole_says_so_under_its_first_line() {
    let limit = format!("nvr: {} of 360 s\n", nacre_report::AT_LIMIT);
    let cut = whole().split("nvr: controller reset").next().unwrap().to_string() + &limit;
    let (text, look) = compose(&cut, false, None, 8192);
    assert!(matches!(look, Look::Incomplete(why) if why.contains("time limit")), "{look:?}");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "nacre NVMe read-only report, revision abc1234");
    assert!(lines[1].starts_with("INCOMPLETE: the NVMe driver was ended at its time limit"), "{text}");
    assert!(lines.contains(&"status: STOPPED: the NVMe driver was ended at its time limit of 360 s"), "{text}");
    assert!(lines.last().unwrap().starts_with("INCOMPLETE: ") && !text.contains("report: end"), "{text}");
    // A driver that had said its last line and not ended is no whole report either.
    let (text, look) = compose(&(whole() + &limit), false, None, 8192);
    assert!(matches!(look, Look::Incomplete(_)) && !text.contains("report: end"), "{text}");
    // A whole report has no such line.
    assert!(!compose(&whole(), false, None, 8192).0.contains("INCOMPLETE"));
}

#[test]
fn a_drive_that_was_not_touched_is_said_whole_and_without_a_status_of_complete() {
    let log = "pci 0000:01:00.0: not handed out (reason 6)\nnvr: status: nothing written: no drive; the drive was \
               not touched\nnvr: end\n";
    let (text, look) = compose(log, false, None, 8192);
    assert_eq!(look, Look::NotRead);
    assert!(text.ends_with("report: end\n") && !text.contains("status: complete"));
}

#[test]
fn a_whole_report_one_cannot_write_the_drive_from_says_what_is_wrong() {
    let without = |start: &str| {
        whole().lines().filter(|l| !l.starts_with(start)).map(|l| format!("{l}\n")).collect::<String>()
    };
    for (log, wrong) in [
        (whole().replace("controller reset: done: CC.EN cleared and CSTS.RDY dropped", "controller reset: FAILED"), Wrong::RESET),
        (whole().replace("header CRC ok", "header CRC WRONG or not checkable"), Wrong::TABLE),
        (whole().replace("entries CRC ok", "entries CRC WRONG"), Wrong::TABLE),
        (without("nvr: sha256 of LBA 0"), Wrong::HASH),
        (without("nvr: sha256 of backup"), Wrong::HASH),
        (without("nvr: sha256 of EFI"), Wrong::HASH),
        (without("nvr: sha256 of reserved"), Wrong::HASH),
        (without("nvr: sha256 of blocks before"), Wrong::HASH),
        (without("nvr: sha256 of blocks after"), Wrong::HASH),
        (without("nvr: not read"), Wrong::HASH),
        (whole().replace("(2 blocks, 1 bytes): 0", "(2 blocks, 1 bytes): "), Wrong::HASH),
        (without("nvr: gpt: partition 3"), Wrong::PARTITION),
    ] {
        let (text, look) = compose(&log, false, None, 8192);
        assert_eq!(look, Look::Unusable(Wrong(wrong)), "{log}");
        assert!(text.ends_with("report: end\n"));
        assert_eq!(Wrong(wrong).say().count(), 1);
    }
}

#[test]
fn the_kernels_mark_of_a_dropped_byte_is_not_copied() {
    let (text, look) = compose(&format!("nvr-lost\n{}", whole()), false, None, 8192);
    assert!(matches!(look, Look::Incomplete(_)));
    assert!(!text.contains("nvr-lost"));
}

/// A laptop's line about the functions that share its USB controller's device
/// was longer than a line was kept, and every report of it said `INCOMPLETE`.
#[test]
fn a_long_line_is_taken_whole_and_one_too_long_is_not_a_whole_report() {
    let long = format!("pci 0000:00:14.0: SHARED GROUP:{}", " 00:14.0 8086:43ed class 0c0330,".repeat(16));
    assert!(long.len() > 500);
    let (text, look) = compose(&format!("{long}\n{}", whole()), false, None, 8192);
    assert_eq!(look, Look::Complete);
    assert!(text.contains(&long));
    let (_, look) = compose(&format!("pci {}\n{}", "x".repeat(1100), whole()), false, None, 8192);
    assert!(matches!(look, Look::Incomplete(_)));
}
