//! The NVMe report that the kernel `nvme-save` makes (`docs/design-usb.md`
//! 10.8).

use nacre_report::{nvme_report, Lines, Look};

const WHOLE: &str = "pci 0000:01:00.0: handed out, confined\n\
    nvr: driver build: read-only (no Write command exists in this build)\n\
    iommu: unit 0 on\n\
    nvr: sha256 of LBA 0 to 33 (34 blocks, 17408 bytes): 00\n\
    nvr: status: complete\n\
    nvr: end\n";

fn compose(log: &str, lost: bool, missing: Option<usize>, room: usize) -> (String, Look) {
    let bytes = log.as_bytes();
    let get = |i: usize| (Some(i) != missing).then(|| bytes[i]);
    let mut into = vec![0; room];
    let (used, look) = nvme_report(&Lines { get: &get, len: bytes.len(), lost }, "abc1234", &mut into);
    (String::from_utf8(into[..used].to_vec()).unwrap(), look)
}

#[test]
fn the_kernels_lines_stand_before_the_drives_and_the_report_ends() {
    let (text, look) = compose(WHOLE, false, None, 8192);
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
    let stopped = WHOLE.replace("status: complete", "status: STOPPED: the drive failed a read");
    let no_end = WHOLE.replace("nvr: end\n", "");
    for (what, (text, look)) in [
        ("lines lost", compose(WHOLE, true, None, 8192)),
        ("a byte missing", compose(WHOLE, false, Some(150), 8192)),
        ("stopped", compose(&stopped, false, None, 8192)),
        ("no last line", compose(&no_end, false, None, 8192)),
        ("cut in a line", compose(&WHOLE[..WHOLE.len() - 2], false, None, 8192)),
        ("nothing", compose("", false, None, 8192)),
        ("no room", compose(WHOLE, false, None, 700)),
    ] {
        assert!(matches!(look, Look::Incomplete(_)), "{what}: {look:?}");
        assert!(!text.contains("report: end"), "{what}: {text}");
    }
}

#[test]
fn a_drive_that_was_not_touched_is_said_whole_and_without_a_status_of_complete() {
    let log = "pci 0000:01:00.0: not handed out (reason 6)\nnvr: status: nothing written: no drive; the drive was \
               not touched\nnvr: end\n";
    let (text, look) = compose(log, false, None, 8192);
    assert_eq!(look, Look::NotRead);
    assert!(text.ends_with("report: end\n") && !text.contains("status: complete"));
}
