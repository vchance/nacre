//! What the kernel `usb-save` decides (`docs/design-usb.md` 10.7).

use nacre_report::{end, keep, left_out, marked, not_saved, Marked, Marks, NotChosen, Status, CUT, END};

/// A disk of one volume of no file system but the mark: enough for `marked`.
/// The ones `marked` reads with files on are in `report.rs`.
struct Bad;

impl nacre_fat::Device for Bad {
    fn block_bytes(&self) -> usize {
        512
    }
    fn blocks(&self) -> u64 {
        100_000
    }
    fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), nacre_fat::Fault> {
        Err(nacre_fat::Fault)
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), nacre_fat::Fault> {
        panic!("a look writes nothing")
    }
    fn flush(&mut self) -> Result<(), nacre_fat::Fault> {
        panic!("a look writes nothing")
    }
}

#[test]
fn a_stick_that_could_not_be_read_keeps_every_other_from_being_chosen() {
    assert_eq!(marked(&mut Bad), Marked::Unread);
    let mut marks = Marks::default();
    assert!(!marks.take(Marked::Unread));
    assert_eq!(marks.chosen(), Err(NotChosen::Unread));
    assert!(NotChosen::Unread.say().starts_with("NOT SAVED: a stick could not be read"));
    marks.take(Marked::BootOnly);
    assert_eq!(marks.chosen(), Err(NotChosen::Unread));
}

#[test]
fn a_report_that_may_be_there_is_not_said_to_be_missing() {
    for status in [Status::Unknown, Status::Broken, Status::Mismatch] {
        assert_eq!(not_saved(status), "NOT CONFIRMED SAVED", "{status:?}");
    }
    for status in [Status::ReadOnly, Status::Full, Status::Failed, Status::NoStick] {
        assert_eq!(not_saved(status), "NOT SAVED", "{status:?}");
    }
}

#[test]
fn the_text_is_plain_holds_no_stage_and_says_what_it_left_out() {
    let mut into = [0; 100];
    let used = keep(&mut into, 0, format_args!("one \u{e9}\u{1}"));
    let used = keep(&mut into, used, format_args!("stage: not kept"));
    let used = keep(&mut into, used, format_args!("two"));
    assert_eq!(&into[..used], b"one ??\ntwo\n");
    assert!(!left_out(&into[..used]));
    let full = keep(&mut into, used, format_args!("{}", "x".repeat(200)));
    assert_eq!(&into[used..used + CUT.len()], CUT.as_bytes());
    assert_eq!(full, used + CUT.len());
    assert!(left_out(&into[..full]));
}

#[test]
fn a_full_text_still_ends_and_says_that_lines_are_missing() {
    // Whatever room is left over when the lines stop fitting.
    for size in 80..200 {
        let mut into = vec![0; size];
        let mut used = 0;
        for n in 0..20 {
            used = keep(&mut into, used, format_args!("line {n} of the look"));
        }
        used = keep(&mut into, used, format_args!("x"));
        let used = end(&mut into, used);
        assert!(used <= size);
        assert!(into[..used].ends_with(END.as_bytes()), "{size}");
        assert!(left_out(&into[..used]), "{size}");
    }
    // A stage is never kept, so none is missed.
    let mut into = [0; 60];
    let used = keep(&mut into, 0, format_args!("stage: {}", "x".repeat(100)));
    assert_eq!(used, 0);
}
