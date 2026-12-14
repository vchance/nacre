//! The screen's terminal.

mod common;

use console::terminal::Terminal;
use proptest::prelude::*;

type Small = Terminal<64>;

fn shows(columns: usize, rows: usize, output: &str) -> (Vec<String>, (usize, usize)) {
    let mut terminal = Small::new();
    terminal.resize(columns, rows);
    output.bytes().for_each(|b| terminal.feed(b));
    let lines = (0..rows)
        .map(|r| String::from_utf8(terminal.line(r).to_vec()).unwrap())
        .collect();
    (lines, terminal.cursor())
}

#[test]
fn lines_wrap_and_scroll() {
    assert_eq!(
        shows(4, 3, "ab\r\ncd"),
        (vec!["ab  ".into(), "cd  ".into(), "    ".into()], (2, 1))
    );
    // A full line does not move the cursor until the next character.
    assert_eq!(shows(4, 3, "abcd").1, (3, 0));
    assert_eq!(shows(4, 3, "abcd\r\ne").0, ["abcd", "e   ", "    "]);
    assert_eq!(shows(4, 3, "abcde").0, ["abcd", "e   ", "    "]);
    assert_eq!(shows(4, 3, "1\r\n2\r\n3\r\n4").0, ["2   ", "3   ", "4   "]);
}

#[test]
fn backspace_erases_as_the_line_discipline_does_it() {
    let erase = "\x08 \x08";
    assert_eq!(
        shows(4, 2, &format!("abc{erase}")),
        (vec!["ab  ".into(), "    ".into()], (2, 0))
    );
    // The last column, and back over a wrap.
    assert_eq!(
        shows(4, 2, &format!("abcd{erase}")),
        (vec!["abc ".into(), "    ".into()], (3, 0))
    );
    let text = format!("abcde{erase}{erase}");
    assert_eq!(
        shows(4, 2, &text),
        (vec!["abc ".into(), "    ".into()], (3, 0))
    );
    // But not over a line that ended.
    assert_eq!(shows(4, 2, "ab\r\n\x08").1, (0, 1));
}

#[test]
fn escape_sequences() {
    assert_eq!(shows(4, 2, "abcd\x1b[1;2H\x1b[K").0, ["a   ", "    "]);
    assert_eq!(shows(4, 2, "ab\r\ncd\x1b[2J").0, ["    ", "    "]);
    assert_eq!(shows(4, 2, "ab\x1b[31mc").0, ["abc ", "    "]);
    assert_eq!(shows(4, 2, "a\x1b[5Cb").0, ["a  b", "    "]);
    assert_eq!(shows(4, 2, "ab\x1b[2Dc\x1b[1Bd").0, ["cb  ", " d  "]);
    assert_eq!(shows(4, 2, "\x1b7x\u{e9}").0, ["x?  ", "    "]);
}

#[test]
fn only_what_changed_is_drawn() {
    let mut terminal = Small::new();
    terminal.resize(4, 2);
    let mut drawn = Vec::new();
    terminal.flush(&mut |c, r, b, cursor| drawn.push((c, r, b, cursor)));
    assert_eq!(drawn.len(), 8);
    assert_eq!(drawn[0], (0, 0, b' ', true));
    terminal.feed(b'x');
    drawn.clear();
    terminal.flush(&mut |c, r, b, cursor| drawn.push((c, r, b, cursor)));
    assert_eq!(drawn, [(0, 0, b'x', false), (1, 0, b' ', true)]);
}

#[test]
fn no_room_takes_output_and_draws_nothing() {
    let mut terminal = Small::new();
    terminal.resize(100, 100);
    assert_eq!(terminal.size(), (64, 1));
    terminal.resize(0, 5);
    terminal.feed(b'a');
    terminal.flush(&mut |_, _, _, _| panic!("drew"));
}

proptest! {
    #[test]
    fn any_output(script in proptest::collection::vec(prop_oneof![
        any::<u8>(),
        prop::sample::select(b"\x1b[;0123456789ABCDHJKf\r\n\x08\t ab".to_vec()),
    ], 0..600)) {
        common::invariants::terminal(&script);
    }
}
