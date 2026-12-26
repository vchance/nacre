//! The reading of `xhci`'s list ends, whatever the driver answers.

use nacre_usb::list::{Answer, Listed, PAST, most_calls, read};

/// A driver with `records` records.
fn honest(records: u64) -> impl FnMut(u64) -> Result<Answer, ()> {
    move |index| {
        Ok(if index < records {
            Answer::Record([index; 4])
        } else {
            Answer::End(7)
        })
    }
}

fn kept(listed: &Listed<4>) -> (usize, u64, bool) {
    (listed.count, listed.busy, listed.more)
}

#[test]
fn an_honest_list() {
    for (records, count, more) in [(0, 0, false), (3, 3, false), (4, 4, false), (9, 4, true)] {
        let listed: Listed<4> = read(honest(records), || None).unwrap();
        assert_eq!(kept(&listed), (count, 7, more), "{records} records");
    }
}

#[test]
fn a_list_that_never_ends() {
    let mut asked = Vec::new();
    let listed: Listed<4> = read(
        |index| {
            asked.push(index);
            assert!(asked.len() <= most_calls(4), "the reading does not end");
            Ok::<_, ()>(Answer::Record([1; 4]))
        },
        || None,
    )
    .unwrap();
    assert_eq!(kept(&listed), (4, 0, true));
    assert_eq!(asked, [0, 1, 2, 3, 4, PAST]);
}

#[test]
fn a_late_one_is_given_up() {
    let mut calls = 0;
    let mut left = 3;
    let read: Result<Listed<4>, &str> = read(
        |_| {
            calls += 1;
            Ok(Answer::Record([1; 4]))
        },
        || {
            left -= 1;
            (left < 0).then_some("late")
        },
    );
    assert_eq!((read, calls), (Err("late"), 3));
}

#[test]
fn a_call_that_fails_ends_it() {
    let read: Result<Listed<4>, &str> = read(|_| Err("refused"), || None);
    assert_eq!(read, Err("refused"));
    let listed: Listed<4> = nacre_usb::list::read(|_| Ok::<_, ()>(Answer::Other), || None).unwrap();
    assert_eq!(kept(&listed), (0, 0, false));
}
