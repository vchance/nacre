//! The text of the report sticks and of the trace a USB run leaves
//! (`docs/design-usb.md` 10.5): the kernel's file, which touches no machine.

#[path = "../../kernel/src/arch/x86_64/reporttext.rs"]
mod reporttext;

use reporttext::{NO_MORE, RECORD_MOST, Panicking, RECORDS, REPORT_ROOM, SHORT_MOST, TRACE_MOST, Trace, may_store, may_store_panic, panicked, shorten, stopped};

/// The short report of a whole one whose USB part is `usb` and whose kernel
/// part is `kernel`, with plain line ends.
fn short(kernel: &str, usb: &str) -> String {
    let mut into = [0u8; SHORT_MOST];
    let whole = format!("head\n{kernel}\n== USB ==\n{usb}\nreport: end\n");
    let bytes = shorten(&whole, "abc", "a test", &mut into);
    assert!(bytes.len() <= SHORT_MOST);
    let text = String::from_utf8(bytes.to_vec()).unwrap().replace('\r', "");
    assert!(text.ends_with("report: end\n"));
    text
}

fn ports(long: usize) -> String {
    let pad = "x".repeat(long);
    (1..=30).map(|p| format!("port {p}: device 1234:5678 {pad}\n")).collect()
}

#[test]
fn what_matters_most_is_kept_and_the_rest_counted() {
    let kernel = "[kernel] pci 0000:00:03.0: handed out, confined\n\
                  [kernel] pci usb-switches 00:14.0: reading, for the claim of 00:0d.0\n\
                  [kernel] pci usb-switches 00:14.0: USBLEGSUP 0x01000401 USBLEGCTLSTS 0x00000000, firmware does not own it\n\
                  [kernel] pci 00:0d.0: claim refused: it does not answer\n";
    let failure = format!("port 1: the first block could not be read: {}", "r".repeat(100));
    let usb = format!("{}{failure}\ncontroller 00:03.0: claimed\nport 2: partition table: none\ndone", ports(100));
    let text = short(kernel, &usb);
    assert!(text.contains("USBLEGSUP 0x01000401"), "{text}");
    assert!(text.contains("claim refused"), "{text}");
    assert!(!text.contains("handed out, confined"));
    // The kernel's lines stand first, a reading among them.
    let first: Vec<_> = text.lines().skip(1).take(3).collect();
    assert!(first[0].contains(": reading,") && first[1].contains("USBLEGSUP") && first[2].contains("claim refused"));
    assert!(text.contains("could not be read") && text.contains("controller 00:03.0") && text.contains("\ndone\n"));
    // 3 lines of the kernel's and 34 of the USB part are candidates.
    let kept = text.lines().count() - 3;
    assert!(text.contains(&format!("\n{} lines left out\n", 37 - kept)), "{text}");
}

#[test]
fn the_kernels_lines_outrank_every_other() {
    let line = format!("[kernel] pci usb-switches 00:14.0: USBLEGSUP {}", "9".repeat(150));
    let kernel = format!("{line}\n").repeat(5);
    let usb = format!("controller 00:03.0: {}\n", "c".repeat(150)).repeat(20);
    let text = short(&kernel, &usb);
    assert_eq!(text.matches("USBLEGSUP").count(), 5, "{text}");
}

#[test]
fn a_kind_of_line_ends_at_its_first_that_does_not_fit() {
    let long = format!("port 1: partition table: {}", "a".repeat(2000));
    let usb = format!("{long}\nport 2: partition table: none\ndone");
    let text = short("", &usb);
    assert!(!text.contains("port 2"), "{text}");
    assert!(text.contains("\ndone\n") && text.contains("\n2 lines left out\n"), "{text}");
}

#[test]
fn nothing_left_out_is_not_said() {
    assert!(!short("", "port 2: a disk\ndone").contains("left out"));
}

/// The records a run of these lines stores.
fn records(lines: &[&str]) -> Vec<String> {
    let mut trace = Trace::new();
    let mut into = [0; RECORD_MOST];
    let mut stored = Vec::new();
    for line in lines {
        if let Some(length) = trace.line(line, "abc", stored.is_empty(), &mut into) {
            stored.push(String::from_utf8(into[..length].to_vec()).unwrap().replace('\r', ""));
        }
    }
    stored
}

#[test]
fn a_record_is_stored_at_each_stage_and_one_in_a_claim() {
    let values = "[kernel] pci usb-switches 00:14.0: USBLEGSUP 0x00010401 USBLEGCTLSTS 0x0000e011, firmware owns it";
    let got = records(&[
        "usbr: stage: controller 00:0d.0: claiming it",
        "[kernel] pci usb-switches 00:14.0: reading, for the claim of 00:0d.0",
        values,
        "[kernel] pci 00:0d.0: setting up its path",
        "usbr: firmware: let go of the controller after 3 ms",
        "usbr: interrupt: a message",
        "usbr: stage: halting and resetting the controller",
    ]);
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[0], "revision abc\nstage: controller 00:0d.0: claiming it\n");
    assert!(got[1].starts_with("stage: the claim: its switches") && got[1].contains("USBLEGCTLSTS 0x0000e011"), "{got:?}");
    assert!(got[1].contains(": reading,"), "{got:?}");
    assert_eq!(got[2], "stage: halting and resetting the controller\nfirmware: let go of the controller after 3 ms\n");
}

#[test]
fn switching_off_what_shares_a_device_is_a_stage() {
    let got = records(&[
        "[kernel] pci usb-switches 00:14.0: no legacy support capability",
        "[kernel] pci 00:14.0: switching off the other functions of its group",
    ]);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].contains("about to be switched off") && got[0].contains("no legacy support"), "{got:?}");
}

#[test]
fn a_refusal_is_no_stage_and_long_lines_keep_the_stage() {
    let refused = format!("[kernel] pci usb-switches REFUSED 00:14.0: USBLEGSUP 0x00010401 {}", "z".repeat(150));
    let got = records(&[&refused, &refused, &refused, "usbr: stage: port 1: looking"]);
    assert_eq!(got.len(), 1);
    assert!(got[0].starts_with("revision abc\nstage: port 1: looking\n") && got[0].contains("REFUSED"), "{got:?}");
    assert!(got[0].len() <= RECORD_MOST + 2);
}

#[test]
fn the_record_of_an_unsaved_report_holds_the_last_refusal() {
    let mut trace = Trace::new();
    let mut into = [0; RECORD_MOST];
    assert!(trace.line("[kernel] pci 00:0d.0: claim refused: it does not answer", "abc", false, &mut into).is_none());
    let length = trace.not_saved("abc", false, &mut into).unwrap();
    let record = core::str::from_utf8(&into[..length]).unwrap();
    assert!(record.contains("could not be saved") && record.contains("claim refused"), "{record}");
}

#[test]
fn storage_is_bounded() {
    let spare = 64 << 10;
    let least = spare + REPORT_ROOM + 100 + 96 + 128;
    assert!(may_store(least, spare, 100, 0, 0));
    assert!(!may_store(least - 1, spare, 100, 0, 0));
    assert!(!may_store(1 << 30, spare, 100, TRACE_MOST - 99, 1));
    // The last record is kept for saying that there are no more.
    assert!(may_store(1 << 30, spare, 100, 0, RECORDS - 2));
    assert!(!may_store(1 << 30, spare, 100, 0, RECORDS - 1));
}

#[test]
fn a_stopped_run_names_the_last_stage() {
    let records = "revision abc\r\nstage: one\r\nstage: two\r\nfirmware: x\r\n";
    let mut into = [0; 2048];
    let text = String::from_utf8(stopped(records, &mut into).to_vec()).unwrap();
    assert!(text.contains("DID NOT FINISH") && text.contains("was STORED: two\r\n"), "{text}");
    assert!(text.contains("cannot tell which") && text.contains("later ones may be missing"), "{text}");
    assert!(text.contains("revision abc") && text.contains("firmware: x") && text.ends_with("report: end\r\n"));
}

#[test]
fn a_panic_is_one_line_and_is_said_first() {
    let mut record = [0; RECORD_MOST];
    let length = panicked(&format!("panicked at a.rs:1:2:\nwhat {}", "é".repeat(400)), &mut record);
    let record = core::str::from_utf8(&record[..length]).unwrap();
    assert!(record.starts_with("the kernel panicked: panicked at a.rs:1:2: what é"), "{record}");
    assert_eq!(record.lines().count(), 1);
    let mut into = [0; 2048];
    let text = String::from_utf8(stopped(&format!("stage: one\r\n{record}{NO_MORE}"), &mut into).to_vec()).unwrap();
    assert!(text.contains("was STORED: one\r\nlater ones may be missing.\r\nthe kernel panicked: "), "{text}");
    assert!(text.contains(NO_MORE), "{text}");
}

#[test]
fn a_panic_of_any_core_is_stored_where_the_firmware_may_be_called() {
    let fine = Panicking { core_stack: true, core: 0, others_halted: true, in_firmware: false };
    assert!(may_store_panic(fine));
    assert!(may_store_panic(Panicking { core: 3, ..fine }));
    // Another core than 0 waits for the others' word; core 0 does as before.
    assert!(!may_store_panic(Panicking { core: 3, others_halted: false, ..fine }));
    assert!(may_store_panic(Panicking { others_halted: false, ..fine }));
    // A call under way, or a stack too small for one: on no core.
    for core in [0, 3] {
        assert!(!may_store_panic(Panicking { core, in_firmware: true, ..fine }));
        assert!(!may_store_panic(Panicking { core, core_stack: false, ..fine }));
    }
}
