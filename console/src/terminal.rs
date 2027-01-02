//! A text terminal on a grid of cells: what the console program draws on a
//! screen (docs/terminal.md). ASCII only; output is untrusted and nothing here
//! panics on any of it.
//!
//! A cell is a character and two colours, numbers of the 16 standard ones.
//!
//! Output changes `cells` and marks their lines; [`Terminal::flush_line`]
//! compares a marked line with what was last drawn and gives the stretch that
//! differs. So a screen is never read, a line nothing touched is not looked
//! at, and many scrolls between two pictures cost one redraw of what changed.
//!
//! Understood: `\r`, `\n` (down, keeping the column: the console sends
//! `\r\n`), backspace (back a cell, and up over a wrap), tab (to the next
//! eighth column), and `ESC [` with `A B C D` (move), `H f` (position), `J`
//! (erase below, above or all), `K` (erase in line) and `m` (colours, below).
//! Other escape sequences and control bytes are ignored; a character outside
//! ASCII is one `?`. An escape byte starts a sequence anew wherever it comes.
//!
//! `m` takes: 0 reset; 1 bold, drawn as the bright colour, and 22 not; 7
//! inverse and 27 not; 30 to 37 and 90 to 97 the foreground, 39 its default;
//! 40 to 47 and 100 to 107 the background, 49 its default. 38 and 48 (other
//! colours) are skipped with their operands, and anything else is ignored.
//! Erasing and scrolling fill with the background in force.
//!
//! A line that scrolls off the top is kept, with its colours, in a history of
//! `HISTORY` cells, so of `HISTORY / columns` lines, the oldest going first.
//! [`Terminal::scroll`] moves the view a page into it and
//! [`Terminal::to_bottom`] back. Output never moves a view that is scrolled
//! back: it stays on its lines until they fall out of the history. Erasing
//! adds nothing to the history.

/// The most lines a terminal has.
pub const ROWS: usize = 256;
/// The most numbers of an escape sequence kept.
const PARAMETERS: usize = 16;
const BLANK: u8 = b' ';
/// The colours of a cell nothing has coloured: grey on black.
const DEFAULT_FG: u8 = 7;
const DEFAULT_BG: u8 = 0;

/// The colours and attributes the next character is written with. All zero is
/// the default, so that an empty terminal is all zero.
#[derive(Clone, Copy)]
struct Pen {
    /// 0 for the default, else the colour's number plus one.
    fg: u8,
    bg: u8,
    bold: bool,
    inverse: bool,
}

const PLAIN: Pen = Pen {
    fg: 0,
    bg: 0,
    bold: false,
    inverse: false,
};

impl Pen {
    /// Foreground in the low four bits, background in the high four.
    fn colours(self) -> u8 {
        let mut fg = self.fg.checked_sub(1).unwrap_or(DEFAULT_FG);
        let mut bg = self.bg.checked_sub(1).unwrap_or(DEFAULT_BG);
        if self.bold && fg < 8 {
            fg += 8;
        }
        if self.inverse {
            (fg, bg) = (bg, fg);
        }
        fg | bg << 4
    }

    /// What `m` with these numbers does.
    fn select(&mut self, numbers: &[usize]) {
        let mut numbers = numbers.iter().copied();
        while let Some(n) = numbers.next() {
            // Under 16 wherever it is used.
            let colour = |from: usize, first: u8| (n - from) as u8 + first + 1;
            match n {
                0 => *self = PLAIN,
                1 => self.bold = true,
                22 => self.bold = false,
                7 => self.inverse = true,
                27 => self.inverse = false,
                30..=37 => self.fg = colour(30, 0),
                39 => self.fg = 0,
                40..=47 => self.bg = colour(40, 0),
                49 => self.bg = 0,
                90..=97 => self.fg = colour(90, 8),
                100..=107 => self.bg = colour(100, 8),
                // 5;n or 2;r;g;b follow: not to be read as colours of ours.
                38 | 48 => match numbers.next() {
                    Some(5) => _ = numbers.next(),
                    Some(2) => _ = numbers.nth(2),
                    _ => return,
                },
                _ => {}
            }
        }
    }
}

/// A move of the view by one page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    /// Towards older lines.
    Up,
    Down,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    Escape,
    Sequence,
}

pub struct Terminal<const CELLS: usize, const HISTORY: usize = 0> {
    cells: [u8; CELLS],
    colours: [u8; CELLS],
    /// What is on the screen: a byte and its colours, or a byte of 0 for not
    /// yet drawn.
    drawn: [(u8, u8); CELLS],
    /// The lines of the view that may differ from `drawn`, the cursor's moves
    /// apart: those are looked for when a line is flushed.
    changed: [bool; ROWS],
    /// Where the cursor was in the view when its moves were last marked.
    seen: (usize, usize),
    /// Whether a line is the rest of the one above, which was full.
    wrapped: [bool; ROWS],
    columns: usize,
    rows: usize,
    column: usize,
    row: usize,
    /// The last column has been written: the next character wraps first.
    full: bool,
    state: State,
    numbers: [usize; PARAMETERS],
    number: usize,
    /// The sequence has bytes that make it none of ours to colour by.
    private: bool,
    pen: Pen,
    /// The lines that have scrolled off, `columns` cells each: a ring of
    /// which `oldest` is the first of `kept` lines.
    history: [u8; HISTORY],
    history_colours: [u8; HISTORY],
    oldest: usize,
    kept: usize,
    /// Lines the view is above the bottom, at most `kept`.
    back: usize,
    /// The cells of the view that are marked, the first and the last.
    selection: Option<(usize, usize)>,
}

impl<const CELLS: usize, const HISTORY: usize> Default for Terminal<CELLS, HISTORY> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CELLS: usize, const HISTORY: usize> Terminal<CELLS, HISTORY> {
    /// A terminal of no size, which takes output and draws nothing.
    pub const fn new() -> Self {
        Terminal {
            cells: [0; CELLS],
            colours: [0; CELLS],
            drawn: [(0, 0); CELLS],
            changed: [false; ROWS],
            seen: (0, 0),
            wrapped: [false; ROWS],
            columns: 0,
            rows: 0,
            column: 0,
            row: 0,
            full: false,
            state: State::Text,
            numbers: [0; PARAMETERS],
            number: 0,
            private: false,
            pen: PLAIN,
            history: [0; HISTORY],
            history_colours: [0; HISTORY],
            oldest: 0,
            kept: 0,
            back: 0,
            selection: None,
        }
    }

    /// Makes it `columns` by `rows`, fewer rows if `CELLS` cannot hold them,
    /// and empties it and its history: the next `flush` draws every cell.
    pub fn resize(&mut self, columns: usize, rows: usize) {
        self.columns = columns.min(CELLS);
        self.rows = match self.columns {
            0 => 0,
            columns => rows.min(ROWS).min(CELLS / columns),
        };
        if self.rows == 0 {
            self.columns = 0;
        }
        self.pen = PLAIN;
        self.cells.fill(BLANK);
        self.colours.fill(PLAIN.colours());
        self.drawn.fill((0, 0));
        self.changed.fill(true);
        self.seen = (0, 0);
        self.wrapped.fill(false);
        (self.column, self.row, self.full) = (0, 0, false);
        self.state = State::Text;
        (self.oldest, self.kept, self.back) = (0, 0, 0);
        self.selection = None;
    }

    /// The screen no longer shows what was drawn, as after another picture
    /// was over it: the next flush draws every cell.
    pub fn redraw(&mut self) {
        self.drawn.fill((0, 0));
        self.changed.fill(true);
    }

    /// The most lines of history at this width.
    pub fn capacity(&self) -> usize {
        HISTORY.checked_div(self.columns).unwrap_or(0)
    }

    /// How many lines the view is scrolled back.
    pub fn scrolled(&self) -> usize {
        self.back
    }

    /// Moves the view a page, which is a line less than the screen so that
    /// one stays in sight, but no further than the history goes.
    pub fn scroll(&mut self, way: Scroll) {
        self.scroll_of(way, self.rows);
    }

    /// As [`Terminal::scroll`], where only `rows` lines of the view are shown.
    pub fn scroll_of(&mut self, way: Scroll, rows: usize) {
        let page = rows.saturating_sub(1).max(1);
        let before = self.back;
        self.back = match way {
            Scroll::Up => (self.back + page).min(self.kept),
            Scroll::Down => self.back.saturating_sub(page),
        };
        if self.back != before {
            self.selection = None;
            self.changed.fill(true);
        }
    }

    /// Back to the screen itself.
    pub fn to_bottom(&mut self) {
        if self.back != 0 {
            self.back = 0;
            self.selection = None;
            self.changed.fill(true);
        }
    }

    /// Marks line `row` of the screen. A view that is back shows it lower, or
    /// not at all: every line is marked, and comparing finds what changed.
    fn touch(&mut self, row: usize) {
        if self.back > 0 {
            self.changed.fill(true);
        } else if let Some(changed) = self.changed.get_mut(row) {
            *changed = true;
        }
    }

    /// Where in the history line `n` of it, counted from the oldest, begins.
    fn kept_line(&self, n: usize) -> usize {
        (self.oldest + n) % self.capacity() * self.columns
    }

    /// Keeps the screen's top line, which is about to go.
    fn keep(&mut self) {
        let capacity = self.capacity();
        if capacity == 0 {
            return;
        }
        let at = self.kept_line(self.kept % capacity);
        let width = self.columns;
        self.history[at..at + width].copy_from_slice(&self.cells[..width]);
        self.history_colours[at..at + width].copy_from_slice(&self.colours[..width]);
        if self.kept < capacity {
            self.kept += 1;
        } else {
            self.oldest = (self.oldest + 1) % capacity;
        }
        // A view that is back stays on its lines while the history has them.
        if self.back > 0 {
            self.back = (self.back + 1).min(self.kept);
        }
    }

    /// What the copy chord takes: the nearest line above the cursor's that is
    /// not blank, without the blanks that end it; empty if there is none.
    pub fn last_line(&self) -> &[u8] {
        let (_, row) = self.cursor();
        for row in (0..row).rev() {
            let line = self.line(row);
            if let Some(end) = line.iter().rposition(|&b| b != BLANK) {
                return &line[..=end];
            }
        }
        &[]
    }

    pub fn size(&self) -> (usize, usize) {
        (self.columns, self.rows)
    }

    /// Where the next character goes.
    pub fn cursor(&self) -> (usize, usize) {
        (self.column, self.row)
    }

    /// The characters of line `row`.
    pub fn line(&self, row: usize) -> &[u8] {
        if row >= self.rows {
            return &[];
        }
        &self.cells[row * self.columns..(row + 1) * self.columns]
    }

    /// The foreground and background of the cell at `column`, `row`, which
    /// must be on the screen.
    pub fn colours(&self, column: usize, row: usize) -> (u8, u8) {
        let colours = self.colours[row * self.columns + column];
        (colours & 15, colours >> 4)
    }

    pub fn feed(&mut self, byte: u8) {
        if self.rows == 0 {
            return;
        }
        // What was marked may move or change under the mark.
        self.unselect();
        if byte == 0x1b {
            self.state = State::Escape;
            return;
        }
        match self.state {
            State::Text => self.text(byte),
            State::Escape => {
                self.state = if byte == b'[' {
                    self.numbers = [0; PARAMETERS];
                    self.number = 0;
                    self.private = false;
                    State::Sequence
                } else {
                    State::Text
                };
            }
            State::Sequence => match byte {
                b'0'..=b'9' => {
                    if let Some(n) = self.numbers.get_mut(self.number) {
                        *n = (*n * 10 + usize::from(byte - b'0')).min(9999);
                    }
                }
                b';' => self.number = (self.number + 1).min(PARAMETERS),
                // Intermediate and private bytes.
                0x20..=0x3f => self.private = true,
                0x40..=0x7e => {
                    self.state = State::Text;
                    self.sequence(byte);
                }
                _ => self.state = State::Text,
            },
        }
    }

    fn text(&mut self, byte: u8) {
        match byte {
            b'\r' => (self.column, self.full) = (0, false),
            b'\n' => {
                self.full = false;
                self.down(false);
            }
            0x08 => self.back(),
            b'\t' => {
                self.column = (self.column / 8 * 8 + 8).min(self.columns - 1);
                self.full = false;
            }
            b' '..=b'~' => self.print(byte),
            // The first byte of a longer UTF-8 character; the rest are dropped.
            0xc0..=0xff => self.print(b'?'),
            _ => {}
        }
    }

    fn print(&mut self, byte: u8) {
        if self.full {
            (self.column, self.full) = (0, false);
            self.down(true);
        }
        let at = self.row * self.columns + self.column;
        self.cells[at] = byte;
        self.colours[at] = self.pen.colours();
        self.touch(self.row);
        if self.column + 1 < self.columns {
            self.column += 1;
        } else {
            self.full = true;
        }
    }

    fn back(&mut self) {
        if self.full {
            // The cursor is still on the character just written.
            self.full = false;
        } else if self.column > 0 {
            self.column -= 1;
        } else if self.row > 0 && self.wrapped[self.row] {
            self.row -= 1;
            self.column = self.columns - 1;
        }
    }

    /// To the next line, scrolling at the bottom. `wrap`: the line carries on.
    fn down(&mut self, wrap: bool) {
        if self.row + 1 < self.rows {
            self.row += 1;
        } else {
            self.keep();
            let end = self.rows * self.columns;
            self.cells.copy_within(self.columns..end, 0);
            self.colours.copy_within(self.columns..end, 0);
            self.erase(end - self.columns, end);
            self.wrapped.copy_within(1..self.rows, 0);
            self.changed.fill(true);
        }
        self.wrapped[self.row] = wrap;
    }

    fn sequence(&mut self, last: u8) {
        let [first, second, ..] = self.numbers;
        if last == b'm' {
            if !self.private {
                let count = (self.number + 1).min(PARAMETERS);
                self.pen.select(&self.numbers[..count]);
            }
            return;
        }
        let n = first.max(1);
        self.full = false;
        let at = self.row * self.columns + self.column;
        let line = self.row * self.columns;
        let end = self.rows * self.columns;
        match last {
            b'A' => self.row = self.row.saturating_sub(n),
            b'B' => self.row = (self.row + n).min(self.rows - 1),
            b'C' => self.column = (self.column + n).min(self.columns - 1),
            b'D' => self.column = self.column.saturating_sub(n),
            b'H' | b'f' => {
                self.row = (n - 1).min(self.rows - 1);
                self.column = (second.max(1) - 1).min(self.columns - 1);
            }
            b'J' => match first {
                0 => self.erase(at, end),
                1 => self.erase(0, at + 1),
                2 | 3 => self.erase(0, end),
                _ => {}
            },
            b'K' => match first {
                0 => self.erase(at, line + self.columns),
                1 => self.erase(line, at + 1),
                2 => self.erase(line, line + self.columns),
                _ => {}
            },
            _ => {}
        }
    }

    fn erase(&mut self, from: usize, to: usize) {
        self.cells[from..to].fill(BLANK);
        // The background in force, without the rest of the pen.
        let pen = Pen {
            bg: self.pen.bg,
            ..PLAIN
        };
        self.colours[from..to].fill(pen.colours());
        if from < to {
            for row in from / self.columns..=(to - 1) / self.columns {
                self.touch(row);
            }
        }
    }

    /// Marks the lines the cursor left and came to since this was last asked.
    fn follow_cursor(&mut self) {
        let now = (self.column, self.row + self.back);
        if now != self.seen {
            for row in [self.seen.1, now.1] {
                if let Some(changed) = self.changed.get_mut(row) {
                    *changed = true;
                }
            }
            self.seen = now;
        }
    }

    /// Whether any line may have something to draw.
    pub fn is_changed(&mut self) -> bool {
        self.follow_cursor();
        self.changed[..self.rows].contains(&true)
    }

    /// Whether line `row` of the view would be compared by a flush now.
    pub fn is_line_changed(&mut self, row: usize) -> bool {
        self.follow_cursor();
        row < self.rows && self.changed[row]
    }

    /// Takes what line `row` of the view now shows as drawn, calling `differs`
    /// with the column of each cell that was not and what it is now.
    fn update(&mut self, row: usize, differs: &mut dyn FnMut(usize, (u8, u8))) {
        self.follow_cursor();
        if row >= self.rows || !core::mem::take(&mut self.changed[row]) {
            return;
        }
        // Where the line's characters are: in the history or on the screen.
        let (kept, start) = if row < self.back {
            (true, self.kept_line(self.kept - self.back + row))
        } else {
            (false, (row - self.back) * self.columns)
        };
        for column in 0..self.columns {
            let at = row * self.columns + column;
            let cursor = (column, row) == self.seen;
            let (byte, mut colours) = if kept {
                (self.history[start + column], self.history_colours[start + column])
            } else {
                (self.cells[start + column], self.colours[start + column])
            };
            let selected = self.selection.is_some_and(|(from, to)| (from..=to).contains(&at));
            if cursor != selected {
                colours = colours.rotate_left(4);
            }
            // The top bit of a byte of ours is free: the cursor.
            let now = (byte | u8::from(cursor) << 7, colours);
            if self.drawn[at] != now {
                self.drawn[at] = now;
                differs(column, now);
            }
        }
    }

    /// The cells of line `row` of the view as they were last taken as drawn: a
    /// byte of 0 for one that never was. For putting back what the pointer
    /// covered.
    pub fn drawn_line(&self, row: usize) -> &[(u8, u8)] {
        if row >= self.rows {
            return &[];
        }
        &self.drawn[row * self.columns..(row + 1) * self.columns]
    }

    /// Marks the cells of the view from `from` to `to`, each a column and a
    /// line, in the order they are read, whichever is given first. Output, a
    /// scroll and a new size take the mark away.
    pub fn select(&mut self, from: (usize, usize), to: (usize, usize)) {
        if self.rows == 0 {
            return;
        }
        let at = |(column, row): (usize, usize)| row.min(self.rows - 1) * self.columns + column.min(self.columns - 1);
        let (a, b) = (at(from), at(to));
        let new = Some((a.min(b), a.max(b)));
        if self.selection != new {
            self.selection = new;
            self.changed.fill(true);
        }
    }

    pub fn unselect(&mut self) {
        if self.selection.take().is_some() {
            self.changed.fill(true);
        }
    }

    /// The marked text, into `out`, and how much of it there is: 0 with no
    /// mark. The blanks that end a line are left out, and a line end is `\n`.
    pub fn selected(&self, out: &mut [u8]) -> usize {
        let Some((from, to)) = self.selection else {
            return 0;
        };
        let mut len = 0;
        let mut push = |byte| {
            if let Some(into) = out.get_mut(len) {
                *into = byte;
                len += 1;
            }
        };
        for row in from / self.columns..=to / self.columns {
            let start = if row * self.columns < from { from % self.columns } else { 0 };
            let end = if (row + 1) * self.columns > to { to % self.columns + 1 } else { self.columns };
            let byte = |column: usize| match row < self.back {
                true => self.history[self.kept_line(self.kept - self.back + row) + column],
                false => self.cells[(row - self.back) * self.columns + column],
            };
            if row != from / self.columns {
                push(b'\n');
            }
            let end = (start..end).rev().find(|&column| byte(column) != BLANK).map_or(start, |column| column + 1);
            (start..end).for_each(|column| push(byte(column)));
        }
        len
    }

    /// The stretch of line `row` of the view that has changed, from the first
    /// cell that differs to the last, which is now taken as drawn: the column
    /// it starts in and its cells, each the character (the top bit set under
    /// the cursor) and the colours, the foreground in the low four bits,
    /// already swapped under the cursor or the mark. Scrolled back, the view's
    /// top lines are history and the screen's lines are lower by as many, the
    /// cursor with them.
    pub fn flush_line(&mut self, row: usize) -> Option<(usize, &[(u8, u8)])> {
        let (mut first, mut last) = (None, 0);
        self.update(row, &mut |column, _| {
            first.get_or_insert(column);
            last = column;
        });
        let first = first?;
        let line = row * self.columns;
        Some((first, &self.drawn[line + first..=line + last]))
    }

    /// Calls `draw` with each cell of the view that has changed, one at a
    /// time: its column, line, byte, foreground, background and whether the
    /// cursor is on it. [`Terminal::flush_line`] gives them by the stretch.
    pub fn flush(&mut self, draw: &mut dyn FnMut(usize, usize, u8, u8, u8, bool)) {
        for row in 0..self.rows {
            self.update(row, &mut |column, (byte, colours)| {
                draw(column, row, byte & 0x7f, colours & 15, colours >> 4, byte & 0x80 != 0);
            });
        }
    }
}
