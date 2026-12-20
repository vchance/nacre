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
    terminal.flush(&mut |c, r, b, _, _, cursor| drawn.push((c, r, b, cursor)));
    assert_eq!(drawn.len(), 8);
    assert_eq!(drawn[0], (0, 0, b' ', true));
    terminal.feed(b'x');
    drawn.clear();
    terminal.flush(&mut |c, r, b, _, _, cursor| drawn.push((c, r, b, cursor)));
    assert_eq!(drawn, [(0, 0, b'x', false), (1, 0, b' ', true)]);
}

/// The colours of the first `count` cells of the top line.
fn coloured(output: &str, count: usize) -> Vec<(u8, u8)> {
    let mut terminal = Small::new();
    terminal.resize(8, 2);
    output.bytes().for_each(|b| terminal.feed(b));
    (0..count).map(|c| terminal.colours(c, 0)).collect()
}

#[test]
fn colours_and_attributes() {
    // Plain, a foreground, a background, bold (bright), and reset.
    assert_eq!(
        coloured("a\x1b[31mb\x1b[44mc\x1b[1md\x1b[me", 5),
        [(7, 0), (1, 0), (1, 4), (9, 4), (7, 0)]
    );
    // The bright sixteen, the defaults back, inverse and not.
    assert_eq!(
        coloured("\x1b[97;103ma\x1b[39mb\x1b[49mc\x1b[32;7md\x1b[27;0me", 5),
        [(15, 11), (7, 11), (7, 0), (0, 2), (7, 0)]
    );
    // Bold of the default is white, and does not brighten a bright colour.
    assert_eq!(
        coloured("\x1b[1ma\x1b[95mb\x1b[22mc", 3),
        [(15, 0), (13, 0), (13, 0)]
    );
}

#[test]
fn colours_that_are_not_ours_are_ignored() {
    // Extended colours with their operands, unknown numbers, private and
    // intermediate bytes, and a huge or endless list.
    for output in [
        "\x1b[38;5;31ma",
        "\x1b[48;2;1;31;44ma",
        "\x1b[38ma",
        "\x1b[38;9;31ma",
        "\x1b[4;5;99999999999ma",
        "\x1b[>4;1ma",
        "\x1b[38:5:1ma",
        "\x1b[?31ma",
    ] {
        assert_eq!(coloured(output, 1), [(7, 0)], "{output:?}");
    }
    let long = format!("\x1b[{}31ma", "0;".repeat(100));
    assert_eq!(coloured(&long, 1), [(7, 0)]);
    assert_eq!(coloured("\x1b[38;5;9;32ma", 1), [(2, 0)]);
}

#[test]
fn an_escape_left_unfinished_does_not_eat_the_next() {
    assert_eq!(coloured("\x1b[31ma\x1b[1;\x1b[0mb", 2), [(1, 0), (7, 0)]);
    assert_eq!(shows(4, 1, "\x1b\x1b[0mab").0, ["ab  "]);
}

#[test]
fn erasing_and_scrolling_take_the_background() {
    let mut terminal = Small::new();
    terminal.resize(2, 2);
    "ab\r\n\x1b[31;42;7m\n"
        .bytes()
        .for_each(|b| terminal.feed(b));
    assert_eq!(terminal.colours(0, 1), (7, 2));
    "\x1b[0;44m\x1b[2J".bytes().for_each(|b| terminal.feed(b));
    assert_eq!(terminal.colours(1, 0), (7, 4));
}

#[test]
fn the_cursor_swaps_the_colours_and_a_colour_change_is_drawn() {
    let mut terminal = Small::new();
    terminal.resize(2, 1);
    "\x1b[31ma".bytes().for_each(|b| terminal.feed(b));
    let mut drawn = Vec::new();
    terminal.flush(&mut |c, _, b, fg, bg, _| drawn.push((c, b, fg, bg)));
    assert_eq!(drawn, [(0, b'a', 1, 0), (1, b' ', 0, 7)]);
    "\x1b[1D\x1b[32ma".bytes().for_each(|b| terminal.feed(b));
    drawn.clear();
    terminal.flush(&mut |c, _, b, fg, bg, _| drawn.push((c, b, fg, bg)));
    assert_eq!(drawn, [(0, b'a', 2, 0)]);
}

#[test]
fn no_room_takes_output_and_draws_nothing() {
    let mut terminal = Small::new();
    terminal.resize(100, 100);
    assert_eq!(terminal.size(), (64, 1));
    terminal.resize(0, 5);
    terminal.feed(b'a');
    terminal.flush(&mut |_, _, _, _, _, _| panic!("drew"));
}

proptest! {
    #[test]
    fn any_output(script in proptest::collection::vec(prop_oneof![
        any::<u8>(),
        prop::sample::select(b"\x1b[;:?0123456789ABCDHJKfm\r\n\x08\t ab".to_vec()),
    ], 0..600)) {
        common::invariants::terminal(&script);
    }
}
