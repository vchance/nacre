//! A text terminal on a grid of cells: what the console program draws on a
//! screen (docs/terminal.md). ASCII only; output is untrusted and nothing here
//! panics on any of it.
//!
//! Output changes `cells`; [`Terminal::flush`] draws the cells that differ
//! from what was last drawn. So a screen is never read, and many scrolls
//! between two flushes cost one redraw of what changed.
//!
//! Understood: `\r`, `\n` (down, keeping the column: the console sends
//! `\r\n`), backspace (back a cell, and up over a wrap), tab (to the next
//! eighth column), and `ESC [` with `A B C D` (move), `H f` (position), `J`
//! (erase below, above or all) and `K` (erase in line). Other escape sequences
//! and control bytes are ignored; a character outside ASCII is one `?`.

/// The most lines a terminal has.
pub const ROWS: usize = 256;
/// The most numbers of an escape sequence kept.
const PARAMETERS: usize = 2;
const BLANK: u8 = b' ';
/// Set in a drawn cell that had the cursor.
const CURSOR: u8 = 0x80;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    Escape,
    Sequence,
}

pub struct Terminal<const CELLS: usize> {
    cells: [u8; CELLS],
    /// What is on the screen: a byte and `CURSOR`, or 0 for not yet drawn.
    drawn: [u8; CELLS],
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
}

impl<const CELLS: usize> Default for Terminal<CELLS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CELLS: usize> Terminal<CELLS> {
    /// A terminal of no size, which takes output and draws nothing.
    pub const fn new() -> Self {
        Terminal {
            cells: [0; CELLS],
            drawn: [0; CELLS],
            wrapped: [false; ROWS],
            columns: 0,
            rows: 0,
            column: 0,
            row: 0,
            full: false,
            state: State::Text,
            numbers: [0; PARAMETERS],
            number: 0,
        }
    }

    /// Makes it `columns` by `rows`, fewer rows if `CELLS` cannot hold them,
    /// and empties it: the next `flush` draws every cell.
    pub fn resize(&mut self, columns: usize, rows: usize) {
        self.columns = columns.min(CELLS);
        self.rows = match self.columns {
            0 => 0,
            columns => rows.min(ROWS).min(CELLS / columns),
        };
        if self.rows == 0 {
            self.columns = 0;
        }
        self.cells.fill(BLANK);
        self.drawn.fill(0);
        self.wrapped.fill(false);
        (self.column, self.row, self.full) = (0, 0, false);
        self.state = State::Text;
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

    pub fn feed(&mut self, byte: u8) {
        if self.rows == 0 {
            return;
        }
        match self.state {
            State::Text => self.text(byte),
            State::Escape => {
                self.state = if byte == b'[' {
                    self.numbers = [0; PARAMETERS];
                    self.number = 0;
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
                0x20..=0x3f => {}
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
            0x1b => self.state = State::Escape,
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
        self.cells[self.row * self.columns + self.column] = byte;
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
            let end = self.rows * self.columns;
            self.cells.copy_within(self.columns..end, 0);
            self.cells[end - self.columns..end].fill(BLANK);
            self.wrapped.copy_within(1..self.rows, 0);
        }
        self.wrapped[self.row] = wrap;
    }

    fn sequence(&mut self, last: u8) {
        let [first, second] = self.numbers;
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
    }

    /// Calls `draw` with each cell that has changed: its column, line, byte
    /// and whether the cursor is on it.
    pub fn flush(&mut self, draw: &mut dyn FnMut(usize, usize, u8, bool)) {
        for row in 0..self.rows {
            for column in 0..self.columns {
                let at = row * self.columns + column;
                let cursor = (column, row) == (self.column, self.row);
                let now = self.cells[at] | if cursor { CURSOR } else { 0 };
                if self.drawn[at] != now {
                    self.drawn[at] = now;
                    draw(column, row, now & !CURSOR, cursor);
                }
            }
        }
    }
}
