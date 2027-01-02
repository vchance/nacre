//! The screen's terminal.

mod common;

use console::terminal::{Scroll, Terminal};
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

/// A terminal of 4 by 3 with history for 5 lines, and what its screen shows,
/// built from what `flush` draws: (byte, foreground, cursor) of each cell.
struct Viewed {
    terminal: Terminal<64, 20>,
    screen: [[(u8, u8, bool); 4]; 3],
}

impl Viewed {
    fn new() -> Viewed {
        let mut terminal = Terminal::new();
        terminal.resize(4, 3);
        Viewed {
            terminal,
            screen: Default::default(),
        }
    }

    fn feed(&mut self, output: &str) {
        output.bytes().for_each(|b| self.terminal.feed(b));
    }

    /// The lines shown, and how many cells had to be drawn for them.
    fn shows(&mut self) -> ([String; 3], usize) {
        let mut drawn = 0;
        let screen = &mut self.screen;
        self.terminal.flush(&mut |c, r, b, fg, bg, cursor| {
            screen[r][c] = (b, if cursor { bg } else { fg }, cursor);
            drawn += 1;
        });
        let lines = self
            .screen
            .map(|line| line.iter().map(|&(b, ..)| char::from(b)).collect());
        (lines, drawn)
    }

    fn lines(&mut self) -> [String; 3] {
        self.shows().0
    }

    fn cursor(&mut self) -> Option<(usize, usize)> {
        self.shows();
        (0..12)
            .map(|at| (at % 4, at / 4))
            .find(|&(c, r)| self.screen[r][c].2)
    }

    fn up(&mut self) {
        self.terminal.scroll(Scroll::Up);
    }

    fn down(&mut self) {
        self.terminal.scroll(Scroll::Down);
    }
}

#[test]
fn a_page_at_a_time_through_what_scrolled_off_with_its_colours() {
    let mut view = Viewed::new();
    assert_eq!(view.terminal.capacity(), 5);
    // With nothing above, nothing moves.
    view.up();
    assert_eq!(view.terminal.scrolled(), 0);
    view.feed("\x1b[31m1\r\n\x1b[32m2\r\n\x1b[0m3\r\n4\r\n5\r\n6\r\n7");
    assert_eq!(view.lines(), ["5   ", "6   ", "7   "]);
    assert_eq!(view.cursor(), Some((1, 2)));
    view.up();
    assert_eq!(view.lines(), ["3   ", "4   ", "5   "]);
    // The cursor is below the view.
    assert_eq!(view.cursor(), None);
    view.up();
    assert_eq!(view.lines(), ["1   ", "2   ", "3   "]);
    assert_eq!(
        [
            view.screen[0][0].1,
            view.screen[1][0].1,
            view.screen[2][0].1
        ],
        [1, 2, 7]
    );
    // No further than the oldest.
    view.up();
    assert_eq!(view.terminal.scrolled(), 4);
    view.down();
    assert_eq!(view.lines(), ["3   ", "4   ", "5   "]);
    view.down();
    view.down();
    assert_eq!(view.lines(), ["5   ", "6   ", "7   "]);
    assert_eq!(view.cursor(), Some((1, 2)));
}

#[test]
fn output_does_not_move_a_view_that_is_back() {
    let mut view = Viewed::new();
    view.feed("1\r\n2\r\n3\r\n4\r\n5");
    view.up();
    assert_eq!(view.lines(), ["1   ", "2   ", "3   "]);
    view.feed("\r\n6\r\n7");
    assert_eq!(
        view.shows(),
        (["1   ".into(), "2   ".into(), "3   ".into()], 0)
    );
    // The history holds five: line 1 falls out of it, then line 2.
    view.feed("\r\n8\r\n9");
    assert_eq!(view.lines(), ["2   ", "3   ", "4   "]);
    view.feed("\r\na");
    assert_eq!(view.lines(), ["3   ", "4   ", "5   "]);
    view.terminal.to_bottom();
    assert_eq!(view.lines(), ["8   ", "9   ", "a   "]);
}

#[test]
fn a_view_partly_on_the_screen_has_the_cursor_and_the_changes() {
    let mut view = Viewed::new();
    view.feed("1\r\n2\r\n3\r\n4");
    view.up();
    assert_eq!(view.terminal.scrolled(), 1);
    assert_eq!(view.lines(), ["1   ", "2   ", "3   "]);
    view.feed("\x1b[1;1Hx");
    assert_eq!(view.lines(), ["1   ", "x   ", "3   "]);
    assert_eq!(view.cursor(), Some((1, 1)));
}

#[test]
fn only_changed_cells_are_drawn_when_scrolling_and_erasing_keeps_nothing() {
    let mut view = Viewed::new();
    view.feed("a\r\na\r\na\r\na");
    view.shows();
    view.up();
    // Only the cursor left the screen.
    assert_eq!(view.shows().1, 1);
    view.terminal.to_bottom();
    view.feed("\x1b[2J");
    view.shows();
    view.up();
    assert_eq!(view.terminal.scrolled(), 1);
}

#[test]
fn resizing_and_no_room_empty_the_history() {
    let mut view = Viewed::new();
    view.feed("1\r\n2\r\n3\r\n4");
    view.up();
    view.terminal.resize(4, 3);
    assert_eq!(view.terminal.scrolled(), 0);
    view.up();
    assert_eq!(view.terminal.scrolled(), 0);
    // Wider than the whole history: nothing is kept.
    let mut narrow = Terminal::<64, 3>::new();
    narrow.resize(4, 2);
    b"1\n2\n3\n4".iter().for_each(|&b| narrow.feed(b));
    narrow.scroll(Scroll::Up);
    assert_eq!((narrow.capacity(), narrow.scrolled()), (0, 0));
}

proptest! {
    #[test]
    fn any_output(script in proptest::collection::vec(prop_oneof![
        any::<u8>(),
        prop::sample::select(b"\x1b[;:?0123456789ABCDHJKfm\r\n\x08\t ab\x80\x81\x82".to_vec()),
    ], 0..600)) {
        common::invariants::terminal(&script);
    }
}

#[test]
fn what_is_marked_is_copied_and_output_takes_the_mark_away() {
    let mut terminal = console::terminal::Terminal::<64, 64>::new();
    terminal.resize(8, 4);
    b"ab cd\r\nef\r\nghij".iter().for_each(|&b| terminal.feed(b));
    let mut out = [0; 32];
    assert_eq!(terminal.selected(&mut out), 0, "no mark");
    // Given backwards: from the `d` to the `h`, blanks at a line's end left out.
    terminal.select((1, 2), (4, 0));
    let len = terminal.selected(&mut out);
    assert_eq!(&out[..len], b"d\nef\ngh");
    // No more than there is room for, and a place beyond the screen is its edge.
    assert_eq!(terminal.selected(&mut out[..3]), 3);
    terminal.select((0, 0), (99, 99));
    let len = terminal.selected(&mut out);
    assert_eq!(&out[..len], b"ab cd\nef\nghij\n");
    terminal.feed(b'k');
    assert_eq!(terminal.selected(&mut out), 0);
}
