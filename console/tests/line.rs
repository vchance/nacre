//! The line discipline, key by key.

use console::protocol::{DATA, Mode};
use console::{LINE, LineDiscipline, LineEvent, QUEUE, Read};

fn typed(line: &mut LineDiscipline, input: &[u8]) -> (Vec<u8>, usize) {
    let mut echo = Vec::new();
    let mut interrupts = 0;
    for &b in input {
        let event = line.input(b, &mut |out| {
            echo.extend_from_slice(out);
            true
        });
        interrupts += usize::from(event == LineEvent::Interrupt);
    }
    (echo, interrupts)
}

/// One string per read; `None` for end of input.
fn reads(line: &mut LineDiscipline) -> Vec<Option<Vec<u8>>> {
    core::iter::from_fn(|| line.read(DATA))
        .map(|r| match r {
            Read::Data(d) => Some(d.as_bytes().to_vec()),
            Read::End => None,
        })
        .collect()
}

fn some(s: &str) -> Option<Vec<u8>> {
    Some(s.as_bytes().to_vec())
}

#[test]
fn every_line_ending_ends_one_line() {
    let mut line = LineDiscipline::new();
    let (echo, _) = typed(&mut line, b"a\rb\nc\r\nd\r\r\n\n");
    assert_eq!(echo, b"a\r\nb\r\nc\r\nd\r\n\r\n\r\n");
    assert_eq!(
        reads(&mut line),
        ["a\n", "b\n", "c\n", "d\n", "\n", "\n"].map(some)
    );
}

#[test]
fn nothing_is_read_before_the_line_ends() {
    let mut line = LineDiscipline::new();
    typed(&mut line, b"abc");
    assert!(!line.has_input());
    assert_eq!(line.read(DATA), None);
    assert_eq!(line.editing(), b"abc");
}

#[test]
fn backspace_and_delete_erase() {
    let mut line = LineDiscipline::new();
    let (echo, _) = typed(&mut line, b"\x08ab\x7fc\x08d\n");
    assert_eq!(echo, b"ab\x08 \x08c\x08 \x08d\r\n");
    assert_eq!(reads(&mut line), [some("ad\n")]);
}

#[test]
fn erasing_takes_a_whole_character() {
    let mut line = LineDiscipline::new();
    let (echo, _) = typed(&mut line, "aé€\x7f\x7f".as_bytes());
    assert_eq!(line.editing(), b"a");
    assert!(echo.ends_with(b"\x08 \x08\x08 \x08"));
}

#[test]
fn kill_line_erases_all() {
    let mut line = LineDiscipline::new();
    let (echo, _) = typed(&mut line, b"ab\x15c\n");
    assert_eq!(echo, b"ab\x08 \x08\x08 \x08c\r\n");
    assert_eq!(reads(&mut line), [some("c\n")]);
}

#[test]
fn interrupt_discards_the_line_but_not_what_was_entered() {
    let mut line = LineDiscipline::new();
    let (echo, interrupts) = typed(&mut line, b"one\ntwo\x03three\n");
    assert_eq!(interrupts, 1);
    assert_eq!(echo, b"one\r\ntwo^C\r\nthree\r\n");
    assert_eq!(reads(&mut line), [some("one\n"), some("three\n")]);
}

#[test]
fn end_of_input() {
    let mut line = LineDiscipline::new();
    typed(&mut line, b"\x04ab\x04cd\n\x04");
    assert_eq!(reads(&mut line), [None, some("ab"), some("cd\n"), None]);
}

#[test]
fn a_long_line_comes_in_pieces() {
    let mut line = LineDiscipline::new();
    typed(&mut line, &[b'x'; DATA * 2 + 1]);
    typed(&mut line, b"\n");
    let lengths: Vec<_> = reads(&mut line).iter().flatten().map(Vec::len).collect();
    assert_eq!(lengths, [DATA, DATA, 2]);
}

#[test]
fn keys_that_send_sequences_do_nothing() {
    let mut line = LineDiscipline::new();
    let (echo, _) = typed(&mut line, b"a\x1b[A\x1b[1;5C\x1bOPb\x1bc\x00\x07\n");
    assert_eq!(echo, b"abc\r\n");
    assert_eq!(reads(&mut line), [some("abc\n")]);
}

#[test]
fn a_tab_shows_as_a_space() {
    let mut line = LineDiscipline::new();
    let (echo, _) = typed(&mut line, b"\t\n");
    assert_eq!(echo, b" \r\n");
    assert_eq!(reads(&mut line), [some("\t\n")]);
}

#[test]
fn echo_off() {
    let mut line = LineDiscipline::new();
    line.set_mode(Mode {
        raw: false,
        echo: false,
    });
    let (echo, interrupts) = typed(&mut line, b"secret\x7f\n\x03");
    assert_eq!((echo.len(), interrupts), (0, 1));
    assert_eq!(reads(&mut line), [some("secre\n")]);
}

#[test]
fn raw_mode_passes_every_byte() {
    let mut line = LineDiscipline::new();
    line.set_mode(Mode::RAW);
    let (echo, interrupts) = typed(&mut line, b"a\x03\x04\r\n\x7f\x1b");
    assert_eq!((echo.len(), interrupts), (0, 0));
    assert_eq!(reads(&mut line), [some("a\x03\x04\r\n\x7f\x1b")]);
}

#[test]
fn leaving_line_mode_keeps_the_unfinished_line() {
    let mut line = LineDiscipline::new();
    typed(&mut line, b"one\ntw");
    line.set_mode(Mode::RAW);
    assert_eq!(reads(&mut line), [some("one\ntw")]);
}

#[test]
fn a_full_line_drops_and_counts() {
    let mut line = LineDiscipline::new();
    typed(&mut line, &[b'x'; LINE + 5]);
    assert_eq!((line.editing().len(), line.dropped()), (LINE, 5));
    typed(&mut line, b"\n");
    assert!(line.has_input());
}

#[test]
fn a_full_queue_keeps_the_line_until_there_is_room() {
    let mut line = LineDiscipline::new();
    let text = [b'x'; LINE];
    for _ in 0..QUEUE / (LINE + 1) {
        typed(&mut line, &text);
        typed(&mut line, b"\n");
    }
    typed(&mut line, &text);
    let (echo, _) = typed(&mut line, b"\n");
    assert_eq!((echo.len(), line.dropped()), (0, 1));
    assert_eq!(line.editing().len(), LINE);
    reads(&mut line);
    typed(&mut line, b"\n");
    assert_eq!(line.editing().len(), 0);
}

#[test]
fn a_refused_echo_loses_no_input() {
    let mut line = LineDiscipline::new();
    for &b in b"ok\n" {
        line.input(b, &mut |_| false);
    }
    assert_eq!(reads(&mut line), [some("ok\n")]);
}
