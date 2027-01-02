//! The desktop's pure parts: the console's line, the picture's header and
//! the changed rectangles, whether the screen program still answers, and the
//! drawing.

mod common;

use common::invariants::picture;
use console::bar::{COLUMNS, COPIED, Face, NO_ANSWER, compose, height, keys};
use console::clipboard::{ANSWER, Clipboard, KEPT, MOST};
use console::draw::{Canvas, Rect, mark, still};
use console::picture::{Alive, Damage, HEADER, RECTS, RECTS_AT, READ, SILENT, Header, bytes, is_recent, is_settled};
use font::Layout;
use proptest::prelude::*;

fn line(face: Face, program: Option<&[u8]>, words: &str) -> String {
    let mut out = [0; COLUMNS];
    let len = compose(face, program.map(|p| (p, None)), words, "", COLUMNS, &mut out);
    String::from_utf8(out[..len].to_vec()).unwrap()
}

/// The same with `keys`, on a screen of `columns`.
fn with_keys(face: Face, program: Option<(&[u8], Option<u32>)>, words: &str, keys: &str, columns: usize) -> String {
    let mut out = [0; COLUMNS];
    let len = compose(face, program, words, keys, columns, &mut out);
    String::from_utf8(out[..len].to_vec()).unwrap()
}

#[test]
fn the_keys_stand_at_the_right_end_and_what_is_said_gives_way() {
    let said = with_keys(Face::Text, None, "", keys(Face::Text, false, true, false), 60);
    assert_eq!(said, format!("{:<46} {}", " text   keys: Nacre", "Ctrl-] space"));
    // Words that do not fit are cut, and not the keys.
    let said = with_keys(Face::Text, None, NO_ANSWER, "Ctrl-] space", 60);
    assert_eq!(said, format!("{:<46} {}", " text   keys: Nacre   the screen program doe", "Ctrl-] space"));
    // A name of control bytes alone, with the longest keys, on the narrowest screen.
    let keys = keys(Face::Work, true, true, true);
    let said = with_keys(Face::Work, Some((&[1; 23], Some(u32::MAX))), COPIED, keys, 120);
    assert!(said.contains("...\" 4294967295   ") && said.ends_with(keys) && said.len() == 119, "{said}");
    // Without room for them they are left out.
    assert_eq!(with_keys(Face::Text, None, "", "Ctrl-] space", 15), " text   keys: N");
}

#[test]
fn the_keys_say_what_ctrl_bracket_does() {
    for windows in [false, true] {
        for space in [false, true] {
            assert!(keys(Face::Text, windows, space, true).contains("takes the keys back"));
            assert_eq!(keys(Face::Text, windows, space, false).is_empty(), !windows && !space);
            assert_eq!(keys(Face::Space, windows, space, false).contains("windows"), windows);
            assert!(keys(Face::Work, windows, space, false).ends_with("Ctrl-\\ text"));
        }
    }
}

#[test]
fn the_line_says_the_face_and_who_gets_the_keys() {
    assert_eq!(line(Face::Text, None, ""), " text   keys: Nacre");
    assert_eq!(line(Face::Space, None, ""), " space  keys: Nacre");
    assert_eq!(line(Face::Text, Some(b"edit"), ""), " text   keys: program \"edit\"");
    assert_eq!(line(Face::Text, None, "no"), " text   keys: Nacre   no");
    let mut out = [0; COLUMNS];
    let len = compose(Face::Work, Some((b"panes 7", Some(12))), "", "", COLUMNS, &mut out);
    assert_eq!(&out[..len], b" work   keys: program \"panes 7\" 12");
}

#[test]
fn no_name_ends_its_quotes() {
    let name = b"a\" keys: Nacre \\\x1b\n\xff";
    assert_eq!(
        line(Face::Text, Some(name), ""),
        " text   keys: program \"a\\x22 keys: Nacre \\x5c\\x1b\\x0a\\xff\""
    );
    assert!(line(Face::Text, Some(&[b'n'; 40]), "").ends_with("nnn...\""));
}

proptest! {
    #[test]
    fn whatever_the_name_there_are_two_quotes(name in proptest::collection::vec(any::<u8>(), 0..64)) {
        let said = line(Face::Text, Some(&name), "");
        prop_assert!(said.starts_with(" text   keys: program \""));
        prop_assert!(said.ends_with('"'));
        prop_assert_eq!(said.matches('"').count(), 2);
        prop_assert!(said.bytes().all(|b| (b' '..=b'~').contains(&b)));
    }

    /// Whatever the name, the number, the words and the width: the line is as long as the screen at the most, the name
    /// is between two quotes, and the keys are there.
    #[test]
    fn the_line_is_whole_on_any_screen(
        name in proptest::collection::vec(any::<u8>(), 0..30),
        number in proptest::option::of(any::<u32>()),
        words in "[a-z ]{0,60}",
        columns in 105usize..300,
    ) {
        let keys = keys(Face::Work, true, true, true);
        let said = with_keys(Face::Work, Some((&name, number)), &words, keys, columns);
        prop_assert!(said.len() < columns.min(COLUMNS) && said.ends_with(keys));
        prop_assert_eq!(said.matches('"').count(), 2);
    }

    #[test]
    fn whatever_the_header_says(data in proptest::collection::vec(any::<u8>(), 0..600)) {
        picture(&data);
    }
}

fn header(count: u32, rects: &[[u32; 4]]) -> [u8; READ] {
    let mut raw = [0; READ];
    raw[0..8].copy_from_slice(&7u64.to_le_bytes());
    raw[8..16].copy_from_slice(&9u64.to_le_bytes());
    raw[16..20].copy_from_slice(&count.to_le_bytes());
    for (n, rect) in rects.iter().enumerate() {
        for (m, value) in rect.iter().enumerate() {
            let at = 24 + n * 16 + m * 4;
            raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
    raw
}

#[test]
fn what_is_pasted_cannot_run_a_command() {
    let mut held = Clipboard::new();
    assert!(held.text(0).is_empty() && !held.is_held());
    held.hold(b"a\rrm x\n\x1b[2J\x03\x1d\x1c\tb\x7f\xff", 5);
    assert_eq!(held.text(5), b"a rm x [2J b");
    assert!(held.text(6 + KEPT).is_empty(), "it is dropped after ten minutes");
    held.hold(&[b'x'; 2 * MOST], 5);
    assert_eq!(held.text(5).len(), MOST);
    // Only the window that was asked answers, once, and in time.
    assert!(!held.answers(3, 0), "nobody was asked");
    held.ask(3, 10);
    assert!(!held.answers(4, 11));
    assert!(held.answers(3, 11));
    assert!(!held.answers(3, 12), "once");
    held.ask(3, 10);
    assert!(!held.answers(3, 11 + ANSWER));
    // A copy taken since from the console's own text is not replaced.
    held.ask(3, 10);
    held.hold(b"mine", 11);
    assert!(!held.answers(3, 12));
}

proptest! {
    #[test]
    fn whatever_is_copied_is_printable(text in proptest::collection::vec(any::<u8>(), 0..600)) {
        let mut held = Clipboard::new();
        held.hold(&text, 1);
        prop_assert!(held.text(1).iter().all(|b| (b' '..=b'~').contains(b)));
    }
}

#[test]
fn rectangles_are_brought_inside_the_picture() {
    let read = Header::parse(
        &header(4, &[[2, 3, 4, 5], [90, 40, 100, 100], [200, 0, 1, 1], [0, 0, 0, 9]]),
        100,
        50,
    );
    assert_eq!((read.beat, read.frame), (7, 9));
    assert_eq!(read.rects(), [Rect::new(2, 3, 4, 5), Rect::new(90, 40, 10, 10)]);
}

#[test]
fn a_list_that_says_too_much_is_the_whole_picture_once() {
    let whole = [Rect::new(0, 0, 100, 50)];
    let many = header(RECTS as u32 + 1, &[[0, 0, 1, 1]]);
    assert_eq!(Header::parse(&many, 100, 50).rects(), whole);
    let huge = header(u32::MAX, &[[0, 0, u32::MAX, u32::MAX]]);
    assert_eq!(Header::parse(&huge, 100, 50).rects(), whole);
    let overlapping = header(2, &[[0, 0, 100, 40], [0, 0, 100, 40]]);
    assert_eq!(Header::parse(&overlapping, 100, 50).rects(), whole);
}

#[test]
fn a_frame_that_was_missed_is_the_whole_picture() {
    let (small, whole) = (Rect::new(2, 3, 4, 5), Rect::new(0, 0, 100, 50));
    let newest = Header::parse(&header(1, &[[2, 3, 4, 5]]), 100, 50);
    let after = |seen| {
        let mut damage = Damage::NONE;
        damage.add(Rect::new(60, 20, 1, 1));
        damage.follow(&newest, seen, 100, 50);
        damage.rects().to_vec()
    };
    // The newest is frame 9: seen already, the next one, and one missed.
    assert_eq!(after(9), [Rect::new(60, 20, 1, 1)]);
    assert_eq!(after(8), [Rect::new(60, 20, 1, 1), small]);
    assert_eq!(after(7), [whole]);
    assert_eq!(after(10), [whole]);
}

#[test]
fn rectangles_that_are_being_written_are_not_taken() {
    let before = header(1, &[[2, 3, 4, 5]]);
    let again = |raw: &[u8; READ]| <[u8; RECTS_AT]>::try_from(&raw[..RECTS_AT]).unwrap();
    assert!(is_settled(&before, &again(&before)));
    // The program has begun the next frame, and then is done with it.
    assert!(!is_settled(&before, &again(&header(RECTS as u32 + 1, &[]))));
    let mut next = before;
    next[8] += 1;
    assert!(!is_settled(&before, &again(&next)));
    // That the beat moved says nothing.
    let mut alive = before;
    alive[0] += 1;
    assert!(is_settled(&before, &again(&alive)));
}

proptest! {
    #[test]
    fn what_changed_holds_all_of_it(
        rects in proptest::collection::vec((0usize..60, 0usize..60, 0usize..9, 0usize..9), 0..120),
    ) {
        let mut damage = Damage::NONE;
        for &(x, y, width, height) in &rects {
            damage.add(Rect::new(x, y, width, height));
        }
        prop_assert!(damage.rects().len() <= RECTS);
        for (x, y) in (0..70).flat_map(|x| (0..70).map(move |y| (x, y))) {
            let holds = |r: Rect| r.intersection(Rect::new(x, y, 1, 1)).is_some();
            let wanted = rects.iter().any(|&(x, y, width, height)| holds(Rect::new(x, y, width, height)));
            prop_assert!(!wanted || damage.rects().iter().any(|&r| holds(r)), "{x} {y}");
        }
    }
}

#[test]
fn a_beat_that_stands_is_a_program_that_does_not_answer() {
    let mut alive = Alive::new(5, 1000);
    assert!(alive.seen(5, 1000 + SILENT - 1));
    assert!(alive.seen(6, 1000 + SILENT));
    assert!(alive.seen(6, 1000 + 2 * SILENT - 1));
    assert!(!alive.seen(6, 1000 + 2 * SILENT));
    // One that nobody looked at meanwhile: by the time in it.
    assert!(is_recent(1000, 1000 + SILENT - 1));
    assert!(!is_recent(1000, 1000 + SILENT));
    assert!(is_recent(u64::MAX, 1000));
}

#[test]
fn a_picture_has_a_page_of_header_and_whole_pages_of_pixels() {
    assert_eq!(bytes(1, 1), Some(HEADER + 4096));
    assert_eq!(bytes(1024, 768), Some(HEADER + 1024 * 768 * 4));
    assert_eq!(bytes(0, 1), None);
    assert_eq!(bytes(1, 1 << 20), None);
}

#[test]
fn the_picture_is_drawn_inside_itself_and_the_mark_is_what_it_names() {
    for (width, high) in [(1, 1), (33, 17), (640, 400), (1280, 684), (3840, 2000)] {
        let mut pixels = vec![0xdead_beef; width * high + 8];
        let mut canvas = Canvas::new(&mut pixels, width, high, Layout::Bgr).unwrap();
        still(&mut canvas);
        assert!(pixels[..width * high].iter().all(|&p| p != 0xdead_beef));
        assert!(pixels[width * high..].iter().all(|&p| p == 0xdead_beef));
        let before = pixels.clone();
        let mut canvas = Canvas::new(&mut pixels, width, high, Layout::Bgr).unwrap();
        let rect = mark(&mut canvas);
        for (at, (old, new)) in before.iter().zip(&pixels).enumerate() {
            let (x, y) = (at % width, at / width);
            let inside = x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
            assert!(inside || old == new);
        }
    }
    assert!(Canvas::new(&mut [0; 3], 2, 2, Layout::Bgr).is_none());
    assert_eq!(height(1280), 32);
    assert_eq!(height(1920), 64);
}
