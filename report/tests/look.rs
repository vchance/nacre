//! What the kernel `usb-save` decides (`docs/design-usb.md` 10.7).

use nacre_report::{keep, not_saved, Marks, Marked, NotChosen, Status, CUT};

#[test]
fn exactly_one_marked_stick_is_chosen() {
    let mut marks = Marks::default();
    assert_eq!(marks.chosen(), Err(NotChosen::None));
    assert!(!marks.take(Marked::No));
    assert!(!marks.take(Marked::BootOnly));
    assert_eq!(marks.chosen(), Err(NotChosen::BootOnly));
    assert!(marks.take(Marked::Yes));
    assert_eq!(marks.chosen(), Ok(()));
    // A second one is not taken in its place, and nothing is written.
    assert!(!marks.take(Marked::Yes));
    assert_eq!(marks.chosen(), Err(NotChosen::Several));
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
    let full = keep(&mut into, used, format_args!("{}", "x".repeat(200)));
    assert!(full <= into.len());
    assert_eq!(&into[used..used + CUT.len()], CUT.as_bytes());
    assert_eq!(full, used + CUT.len());
}
