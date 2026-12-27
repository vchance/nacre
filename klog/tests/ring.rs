#![cfg(not(loom))]

use nacre_klog::{HEADER, Reader, Ring};

/// Every page of a reading, and how many there were.
fn read<const N: usize>(ring: &Ring<N>, rows: usize) -> (String, usize) {
    let mut reader = Reader::new(ring.view());
    let (mut all, mut pages) = (String::new(), 1);
    while reader.page(ring.view(), rows, 80, &mut all).unwrap() {
        pages += 1;
    }
    (all, pages)
}

#[test]
fn whole_pages_of_nothing_else() {
    assert_eq!(size_of::<Ring<16384>>(), HEADER + 8 * 4096);
    assert_eq!(size_of::<Ring<512>>(), HEADER + 4096);
    assert_eq!(align_of::<Ring<512>>(), 4096);
}

#[test]
fn lines_in_pages_oldest_first() {
    let ring = Box::new(Ring::<256>::new());
    ring.push(b"one\ntwo\n");
    ring.push(b"three\n");
    ring.push(b"four");
    assert_eq!(read(&ring, 2), ("one\ntwo\nthree\nfour\n".into(), 2));
    assert_eq!(read(&ring, 99).1, 1);
}

#[test]
fn a_wrapped_ring_says_that_lines_were_lost_and_shows_whole_ones() {
    let ring = Box::new(Ring::<32>::new());
    for n in 0..1000 {
        ring.push(format!("line {n}\n").as_bytes());
    }
    let (all, _) = read(&ring, 99);
    assert_eq!(all, "[older lines were lost]\nline 997\nline 998\nline 999\n");
}

#[test]
fn what_is_written_over_between_two_pages_is_said() {
    let ring = Box::new(Ring::<64>::new());
    for n in 0..5 {
        ring.push(format!("old {n}\n").as_bytes());
    }
    let mut reader = Reader::new(ring.view());
    let mut first = String::new();
    assert!(reader.page(ring.view(), 1, 80, &mut first).unwrap());
    assert_eq!(first, "old 0\n");
    for _ in 0..20 {
        ring.push(b"new\n");
    }
    let mut rest = String::new();
    // It ends where the log ended when it began.
    assert!(!reader.page(ring.view(), 99, 80, &mut rest).unwrap());
    assert_eq!(rest, "[older lines were lost]\n");
}

#[test]
fn what_is_partly_written_over_between_two_pages_is_said_and_the_rest_shown() {
    let ring = Box::new(Ring::<64>::new());
    for n in 0..5 {
        ring.push(format!("old {n}\n").as_bytes());
    }
    let mut reader = Reader::new(ring.view());
    let mut first = String::new();
    assert!(reader.page(ring.view(), 1, 80, &mut first).unwrap());
    // 76 bytes in 64 places: the oldest left is where `old 2` begins, which
    // cannot be known to be whole.
    ring.push(&[b'n'; 45]);
    ring.push(b"\n");
    let mut rest = String::new();
    assert!(!reader.page(ring.view(), 99, 80, &mut rest).unwrap());
    assert_eq!(rest, "[older lines were lost]\nold 3\nold 4\n");
}

#[test]
fn no_byte_reaches_the_terminal_as_a_control() {
    let ring = Box::new(Ring::<64>::new());
    ring.push(b"a\x1b[2J\x07\x00\xff\r\tb\n");
    assert_eq!(read(&ring, 9).0, "a\\x1b[2J\\x07\\x00\\xff b\n");
}

#[test]
fn a_long_line_fills_rows() {
    let ring = Box::new(Ring::<1024>::new());
    ring.push(&[b'x'; 200]);
    ring.push(b"\nnext\n");
    let mut reader = Reader::new(ring.view());
    let mut first = String::new();
    // Three rows of 80 columns, and the line is not cut.
    assert!(reader.page(ring.view(), 3, 80, &mut first).unwrap());
    assert_eq!(first.len(), 201);
}

#[test]
fn a_slot_of_another_time_round_is_not_read() {
    let ring = Box::new(Ring::<4>::new());
    assert_eq!(ring.view().get(0), None);
    ring.push(b"abcde");
    let view = ring.view();
    assert_eq!((view.get(0), view.get(1), view.get(4), view.get(5)), (None, Some(b'b'), Some(b'e'), None));
}
