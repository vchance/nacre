//! The space (docs/design-ui.md 1.1 and 9e): folders as slabs, the runs that
//! changed them as panes of glass lying on them, and what running programs
//! hold as threads. Pure: what is known of them, where each lies, how the
//! arrows go from one to the next, and the drawing. It shows and changes
//! nothing.
//!
//! **Everything is bounded**, whatever the volume holds: what is past a limit
//! is counted, and said.
//!
//! **Names are between quotes and Nacre's words never are.** A name is written
//! by [`Label`] alone, which escapes a quote, a backslash and every byte that is
//! not printable ASCII: so no file, folder or program can be called something
//! that reads as Nacre's own.

use core::fmt::Write;

use crate::draw::{Canvas, Rect};

/// The most slabs.
pub const SLABS: usize = 12;
/// The most panes: the runs the shell remembers.
pub const RUNS: usize = 8;
/// The most programs: those the shell runs at once.
pub const PROGRAMS: usize = 8;
/// The names kept of a folder, and the changes kept of a run.
pub const ROWS: usize = 32;
/// The things kept of what a program holds, and the folders of a run.
pub const HOLDS: usize = 8;
/// The bytes kept of a name as it is shown, without its quotes.
pub const LABEL: usize = 56;

/// How many dots of the font one pixel of the space's picture is, where the
/// font's own size on the screen allows it: with 2 and a font four pixels a
/// dot, the picture is half the screen's width and its text is at twice the
/// size. Here alone: a smaller number is finer and costs more to draw.
const DOTS: usize = 2;

/// By what whole number the console enlarges the space's picture on a screen
/// `width` pixels wide: 1 where the font's size does not divide.
pub const fn enlarged(width: usize) -> usize {
    let scale = font::scale(width);
    if scale.is_multiple_of(DOTS) { scale / DOTS } else { 1 }
}

/// The size of the text in that picture, in pixels a dot: so that on the
/// screen it is the console's own.
pub const fn text_scale(width: usize) -> usize {
    font::scale(width) / enlarged(width)
}

/// A line of text being put together: what does not fit is left out.
pub struct Line {
    bytes: [u8; 240],
    len: usize,
}

impl Line {
    pub const fn new() -> Line {
        Line { bytes: [0; 240], len: 0 }
    }

    pub fn as_str(&self) -> &str {
        // Only ASCII is ever put in.
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("?")
    }

    /// The first `columns` of it.
    fn first(&self, columns: usize) -> &str {
        let text = self.as_str();
        text.get(..columns).unwrap_or(text)
    }

    /// What is left of `columns`.
    fn room(&self, columns: usize) -> usize {
        columns.min(self.bytes.len()).saturating_sub(self.len)
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for byte in s.bytes() {
            if let Some(into) = self.bytes.get_mut(self.len) {
                *into = if byte.is_ascii() { byte } else { b'?' };
                self.len += 1;
            }
        }
        Ok(())
    }
}

/// A name that anyone may have chosen, as it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Label {
    bytes: [u8; LABEL],
    len: u8,
    /// Some of it was left out.
    cut: bool,
    /// A path: where it is cut its end is kept, and not its start.
    path: bool,
}

/// How `byte` is written in a name, and how many of the four bytes that is.
fn escaped(byte: u8) -> ([u8; 4], usize) {
    if matches!(byte, b' '..=b'~') && byte != b'"' && byte != b'\\' {
        return ([byte, 0, 0, 0], 1);
    }
    let hex = |n: u8| b"0123456789abcdef"[usize::from(n)];
    ([b'\\', b'x', hex(byte >> 4), hex(byte & 15)], 4)
}

impl Label {
    const EMPTY: Label = Label { bytes: [0; LABEL], len: 0, cut: false, path: false };

    fn put(&mut self, byte: u8) -> bool {
        let (piece, count) = escaped(byte);
        let at = usize::from(self.len);
        let Some(into) = self.bytes.get_mut(at..at + count) else {
            return false;
        };
        into.copy_from_slice(&piece[..count]);
        self.len += count as u8;
        true
    }

    /// The name of a file, a folder or a program; of a long one its start.
    pub fn name(name: &[u8]) -> Label {
        let mut label = Label::EMPTY;
        label.cut = !name.iter().all(|&byte| label.put(byte));
        label
    }

    /// A path from the top of a volume, written with a `/` before it; of a
    /// long one its end, which says more than its start.
    pub fn path(path: &[u8]) -> Label {
        let mut label = Label { path: true, ..Label::EMPTY };
        let mut room = LABEL;
        // How many bytes from the end fit.
        let fit = path.iter().rev().take_while(|&&byte| match room.checked_sub(escaped(byte).1) {
            Some(left) => {
                room = left;
                true
            }
            None => false,
        });
        let fit = fit.count();
        label.cut = fit < path.len() || room == 0;
        if !label.cut {
            label.put(b'/');
        }
        for &byte in &path[path.len() - fit..] {
            label.put(byte);
        }
        label
    }

    /// Writes it between quotes, in `most` columns at most: three dots outside
    /// the quotes say that some of it is not shown. Nothing in less than the
    /// six columns that quotes, dots and one letter take.
    fn write(&self, out: &mut Line, most: usize) {
        let text = core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("?");
        if !self.cut && text.len() + 2 <= most {
            let _ = write!(out, "\"{text}\"");
            return;
        }
        if most < 6 {
            return;
        }
        let room = (most - 5).min(text.len());
        let _ = match self.path {
            true => write!(out, "...\"{}\"", &text[text.len() - room..]),
            false => write!(out, "\"{}\"...", &text[..room]),
        };
    }
}

/// How many were left out: `least` of them were counted, and there are others
/// unless `exact`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct More {
    pub least: usize,
    pub exact: bool,
}

impl More {
    pub const NONE: More = More { least: 0, exact: true };

    pub fn is_none(&self) -> bool {
        *self == More::NONE
    }

    fn plus(self, more: usize) -> More {
        More { least: self.least.saturating_add(more), ..self }
    }

    fn write(&self, out: &mut Line) {
        let _ = match (self.least, self.exact) {
            (0, true) => Ok(()),
            (0, false) => write!(out, "and more"),
            (n, true) => write!(out, "and {n} more"),
            (n, false) => write!(out, "and at least {n} more"),
        };
    }
}

/// What a run did to a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Did {
    Changed,
    Replaced,
    Renamed,
    Removed,
    Made,
    MovedIn,
    /// Something in this folder, further down.
    Inside,
}

impl Did {
    fn word(self) -> &'static str {
        match self {
            Did::Changed => "changed",
            Did::Replaced => "replaced",
            Did::Renamed => "renamed",
            Did::Removed => "removed",
            Did::Made => "made",
            Did::MovedIn => "moved in",
            Did::Inside => "inside",
        }
    }
}

/// A name of a list, and what was done to it by which run.
#[derive(Clone, Copy, Debug)]
struct Row {
    label: Label,
    folder: bool,
    mark: Option<(Did, u32)>,
}

/// The first names of a folder or of a run's changes, and how many more.
#[derive(Clone, Copy, Debug)]
pub struct Names {
    rows: [Row; ROWS],
    count: usize,
    more: More,
}

impl Names {
    pub const fn new() -> Names {
        const ROW: Row = Row { label: Label::EMPTY, folder: false, mark: None };
        Names { rows: [ROW; ROWS], count: 0, more: More::NONE }
    }

    /// The next name; after [`ROWS`] of them they are only counted.
    pub fn add(&mut self, name: &[u8], folder: bool, mark: Option<(Did, u32)>) {
        match self.rows.get_mut(self.count) {
            Some(row) => {
                *row = Row { label: Label::name(name), folder, mark };
                self.count += 1;
            }
            None => self.more = self.more.plus(1),
        }
    }

    /// There are others that were not looked at.
    pub fn unfinished(&mut self) {
        self.more.exact = false;
    }

    /// How many names are kept, and how many were left out.
    pub fn counts(&self) -> (usize, More) {
        (self.count, self.more)
    }

    fn is_empty(&self) -> bool {
        self.count == 0 && self.more.is_none()
    }
}

impl Default for Names {
    fn default() -> Self {
        Self::new()
    }
}

/// What is known of a folder's names.
// The names are in it and not behind a pointer: this crate has no heap.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug)]
pub enum Listing {
    /// They have been asked for.
    Waiting,
    /// The file service did not answer.
    Silent,
    /// It refused.
    Refused,
    There(Names),
}

#[derive(Clone, Copy, Debug)]
struct Slab {
    id: u64,
    path: Label,
    listing: Listing,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    number: u32,
    program: Label,
    /// The slabs it lies on, the first `lies` of them.
    on: [u64; HOLDS],
    lies: usize,
    changes: Names,
    /// Something else may have written there too.
    others: bool,
}

/// How a program holds a thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Read,
    Change,
}

#[derive(Clone, Copy, Debug)]
struct Hold {
    path: Label,
    how: How,
    /// The slab it is, or is in.
    slab: u64,
}

#[derive(Clone, Copy, Debug)]
struct Program {
    number: u32,
    name: Label,
    holds: [Option<Hold>; HOLDS],
    count: usize,
    more: usize,
}

/// All that is shown. Some tens of KiB: kept in a static or on the heap, not
/// on a thread's small stack.
#[derive(Clone, Debug)]
pub struct Space {
    slabs: [Option<Slab>; SLABS],
    slab_count: usize,
    slabs_more: More,
    runs: [Option<Run>; RUNS],
    run_count: usize,
    programs: [Option<Program>; PROGRAMS],
    program_count: usize,
}

impl Default for Space {
    fn default() -> Self {
        Self::new()
    }
}

/// What the person is at. By what names a thing and not by its place, so that
/// it stays the same one when others come and go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    Slab(u64),
    /// Run `run`'s pane on that slab.
    Pane { slab: u64, run: u32 },
    Program(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow {
    Left,
    Right,
    Up,
    Down,
}

/// The name directly in the folder `slab` that the path `changed` is at or
/// under, and whether it is under it; both paths from the top, with no `/`
/// before them. `None` if it is not in that folder.
pub fn child<'a>(slab: &str, changed: &'a str) -> Option<(&'a str, bool)> {
    let rest = match slab {
        "" => changed,
        _ => changed.strip_prefix(slab)?.strip_prefix('/')?,
    };
    match rest.split_once('/') {
        Some((name, _)) => Some((name, true)),
        None => Some((rest, false)),
    }
    .filter(|(name, _)| !name.is_empty())
}

impl Space {
    pub const fn new() -> Space {
        Space {
            slabs: [None; SLABS],
            slab_count: 0,
            slabs_more: More::NONE,
            runs: [None; RUNS],
            run_count: 0,
            programs: [None; PROGRAMS],
            program_count: 0,
        }
    }

    /// A folder, as the slab `id`, which is always the same for one path. One
    /// that is there already is not added again; after [`SLABS`] of them they
    /// are only counted. Whether it is there now.
    pub fn slab(&mut self, id: u64, path: &str) -> bool {
        if self.index_of(id).is_some() {
            return true;
        }
        match self.slabs.get_mut(self.slab_count) {
            Some(slab) => {
                *slab = Some(Slab { id, path: Label::path(path.as_bytes()), listing: Listing::Waiting });
                self.slab_count += 1;
                true
            }
            None => {
                self.slabs_more = self.slabs_more.plus(1);
                false
            }
        }
    }

    /// There are folders that were not looked at.
    pub fn slabs_unfinished(&mut self) {
        self.slabs_more.exact = false;
    }

    /// What is known of the names in the slab `id`.
    pub fn listing(&mut self, id: u64, listing: Listing) {
        if let Some(slab) = self.slabs.iter_mut().flatten().find(|slab| slab.id == id) {
            slab.listing = listing;
        }
    }

    /// A run that has ended, the oldest first. It lies on the slabs `on`, of
    /// which [`HOLDS`] are kept. False if there are [`RUNS`] already.
    pub fn run(&mut self, number: u32, program: &[u8], on: &[u64], changes: Names, others: bool) -> bool {
        let Some(run) = self.runs.get_mut(self.run_count) else {
            return false;
        };
        let lies = on.len().min(HOLDS);
        let mut slabs = [0; HOLDS];
        slabs[..lies].copy_from_slice(&on[..lies]);
        *run = Some(Run { number, program: Label::name(program), on: slabs, lies, changes, others });
        self.run_count += 1;
        true
    }

    /// A running program. False if there are [`PROGRAMS`] already.
    pub fn program(&mut self, number: u32, name: &[u8]) -> bool {
        let Some(program) = self.programs.get_mut(self.program_count) else {
            return false;
        };
        *program = Some(Program { number, name: Label::name(name), holds: [None; HOLDS], count: 0, more: 0 });
        self.program_count += 1;
        true
    }

    /// The program added last holds `path`, which is the slab `slab` or is in
    /// it; what is past [`HOLDS`] is counted.
    pub fn holds(&mut self, path: &str, how: How, slab: u64) {
        let Some(program) = self.program_count.checked_sub(1).and_then(|last| self.programs[last].as_mut()) else {
            return;
        };
        match program.holds.get_mut(program.count) {
            Some(hold) => {
                *hold = Some(Hold { path: Label::path(path.as_bytes()), how, slab });
                program.count += 1;
            }
            None => program.more += 1,
        }
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.slabs.iter().flatten().position(|slab| slab.id == id)
    }

    fn slab_at(&self, index: usize) -> Option<&Slab> {
        self.slabs.get(index)?.as_ref()
    }

    /// The runs that lie on slab `id`, the oldest first.
    fn panes(&self, id: u64) -> impl DoubleEndedIterator<Item = &Run> {
        self.runs.iter().flatten().filter(move |run| run.on[..run.lies].contains(&id))
    }

    /// Where the arrows start.
    pub fn first(&self) -> Option<At> {
        match (self.slab_at(0), self.programs[0].as_ref()) {
            (Some(slab), _) => Some(At::Slab(slab.id)),
            (None, Some(program)) => Some(At::Program(program.number)),
            _ => None,
        }
    }

    /// `at` if it is still there and shown; the slab of a pane that is gone;
    /// else where the arrows start.
    pub fn settle(&self, at: Option<At>, places: &Places) -> Option<At> {
        let is_shown = |id| self.index_of(id).is_some_and(|index| index < places.shown);
        match at {
            Some(At::Slab(id)) if is_shown(id) => at,
            Some(At::Pane { slab, run }) if is_shown(slab) => match self.panes(slab).any(|r| r.number == run) {
                true => at,
                false => Some(At::Slab(slab)),
            },
            Some(At::Program(number)) if self.programs.iter().flatten().any(|p| p.number == number) => at,
            _ => self.first(),
        }
    }

    /// Where an arrow leads from `at`. A slab's panes are above it: up from
    /// the slab is its newest pane, left and right from there are the others,
    /// and the programs are below the last row. At an edge it stays.
    pub fn moved(&self, at: Option<At>, arrow: Arrow, places: &Places) -> Option<At> {
        let at = self.settle(at, places)?;
        let slab = |index: usize| self.slab_at(index).filter(|_| index < places.shown).map(|slab| At::Slab(slab.id));
        // Coming from above, the pane on top is met first.
        let top = |index: usize| {
            let id = self.slab_at(index).filter(|_| index < places.shown)?.id;
            let newest = self.panes(id).next_back();
            Some(newest.map_or(At::Slab(id), |run| At::Pane { slab: id, run: run.number }))
        };
        let program = |index: usize| self.programs.get(index)?.as_ref().map(|p| At::Program(p.number));
        let above = |index: usize| index.checked_sub(places.columns).and_then(slab);
        let to = match at {
            At::Slab(id) => {
                let index = self.index_of(id)?;
                let last = places.shown.saturating_sub(1);
                match arrow {
                    Arrow::Left => index.checked_sub(1).and_then(slab),
                    Arrow::Right => slab(index + 1),
                    Arrow::Up if self.panes(id).next().is_some() => top(index),
                    Arrow::Up => above(index),
                    Arrow::Down if index / places.columns < last / places.columns => {
                        top((index + places.columns).min(last))
                    }
                    Arrow::Down => program(index % places.columns * self.program_count / places.columns),
                }
            }
            At::Pane { slab: id, run } => {
                let pane = |run: &Run| At::Pane { slab: id, run: run.number };
                match arrow {
                    Arrow::Left => self.panes(id).take_while(|r| r.number != run).last().map(pane),
                    Arrow::Right => self.panes(id).skip_while(|r| r.number != run).nth(1).map(pane),
                    Arrow::Up => above(self.index_of(id)?),
                    Arrow::Down => Some(At::Slab(id)),
                }
            }
            At::Program(number) => {
                let index = self.programs.iter().flatten().position(|p| p.number == number)?;
                match arrow {
                    Arrow::Left => index.checked_sub(1).and_then(program),
                    Arrow::Right => program(index + 1),
                    Arrow::Up => places.shown.checked_sub(1).and_then(|last| {
                        let row = last / places.columns * places.columns;
                        slab((row + index * places.columns / self.program_count.max(1)).min(last))
                    }),
                    Arrow::Down => None,
                }
            }
        };
        Some(to.unwrap_or(at))
    }

    /// What `at` is, in words.
    pub fn say(&self, at: Option<At>, out: &mut Line) {
        const NAME: usize = 48;
        let _ = match at {
            None => write!(out, "nothing to show yet"),
            Some(At::Slab(id)) => {
                let Some(slab) = self.index_of(id).and_then(|index| self.slab_at(index)) else {
                    return;
                };
                let _ = write!(out, "folder ");
                slab.path.write(out, NAME);
                match self.panes(id).count() {
                    0 => write!(out, ": no remembered run changed it"),
                    1 => write!(out, ": one remembered run changed it"),
                    runs => write!(out, ": {runs} remembered runs changed it"),
                }
            }
            Some(At::Pane { run, .. }) => {
                let Some(run) = self.runs.iter().flatten().find(|r| r.number == run) else {
                    return;
                };
                let _ = write!(out, "run {} of program ", run.number);
                run.program.write(out, NAME);
                let others = if run.others { "; something else may have written there too" } else { "" };
                write!(out, "{others}; the command changes {} lists all", run.number)
            }
            Some(At::Program(number)) => {
                let Some(program) = self.programs.iter().flatten().find(|p| p.number == number) else {
                    return;
                };
                let _ = write!(out, "program {} ", program.number);
                program.name.write(out, NAME);
                match program.count + program.more {
                    0 => write!(out, " runs and was handed no folder"),
                    1 => write!(out, " runs and holds one thing; the command access lists it"),
                    n => write!(out, " runs and holds {n} things; the command access lists them"),
                }
            }
        };
    }
}

// The sizes below are in dots of the font.

/// The heights of the words over the slabs and of the words about what the
/// person is at, under everything.
const TOP: usize = 24;
const FOOT: usize = 20;
/// The height of the programs' blocks.
const BLOCK: usize = 56;
/// Between two threads that run side by side.
const LANE: usize = 4;
/// What the threads of all programs take side by side: the gap between the
/// slabs and the programs, and the one left of each column of slabs.
const GAP: usize = PROGRAMS * LANE + 4;
/// The least of a slab with all that belongs to it.
const LEAST: (usize, usize) = (GAP + 124, 120);
/// The height of a pane's tab.
const TAB: usize = font::HEIGHT + 2;
/// The thickness of the frame round what the person is at.
const FRAME: usize = 3;
/// The slab's own side, seen under its face.
const SIDE: usize = 4;

/// Where everything lies in a picture `width` by `height` pixels, with text of
/// `dot` pixels a dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Places {
    width: usize,
    height: usize,
    dot: usize,
    columns: usize,
    rows: usize,
    /// The slabs that fit, the first of them.
    pub shown: usize,
    programs: usize,
}

/// A slab and the sheets on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stack {
    /// The slab itself.
    pub body: Rect,
    /// The tabs' row.
    tabs: Rect,
    /// How far each sheet lies up and left of the one under it.
    step: usize,
    /// The sheets, and the pixels of a dot.
    panes: usize,
    dot: usize,
}

impl Stack {
    /// Where the words are: on the part that the slab and all its sheets
    /// share, clear of the frame round any of them.
    pub fn words(&self) -> Rect {
        let edge = (FRAME + 3) * self.dot;
        // The newest sheet ends first, at the right and at the bottom.
        let off = self.panes * self.step;
        Rect::new(
            self.body.x + edge,
            self.body.y + edge,
            self.body.width.saturating_sub(2 * edge + off),
            self.body.height.saturating_sub(2 * edge + off),
        )
    }

    /// The sheet of pane `index`, the oldest being 0 and the lowest.
    pub fn sheet(&self, index: usize) -> Rect {
        let off = (index + 1) * self.step;
        Rect { x: self.body.x.saturating_sub(off), y: self.body.y.saturating_sub(off), ..self.body }
    }
}

impl Places {
    pub fn of(space: &Space, width: usize, height: usize, dot: usize) -> Places {
        let dot = dot.max(1);
        let wanted = match space.slab_count {
            0 | 1 => 1,
            n @ 2..=4 => n,
            5 | 6 => 3,
            _ => 4,
        };
        let mut places = Places { width, height, dot, columns: 1, rows: 1, shown: 0, programs: space.program_count };
        places.columns = wanted.min(width / (LEAST.0 * dot)).max(1);
        // Fewer columns than wanted are more rows, if they fit.
        let rows = space.slab_count.div_ceil(places.columns);
        places.rows = rows.min(places.slabs_height() / (LEAST.1 * dot)).max(1);
        places.shown = space.slab_count.min(places.columns * places.rows);
        places
    }

    /// The height of the part the slabs are in.
    fn slabs_height(&self) -> usize {
        let programs = if self.programs == 0 { 0 } else { BLOCK + GAP };
        self.height.saturating_sub((TOP + FOOT + programs) * self.dot)
    }

    /// All that belongs to slab `index`: itself, its panes and their tabs.
    pub fn slab(&self, index: usize) -> Rect {
        let (wide, high) = (self.width / self.columns, self.slabs_height() / self.rows);
        Rect::new(
            index % self.columns * wide + GAP * self.dot,
            TOP * self.dot + index / self.columns * high,
            wide.saturating_sub((GAP + 4) * self.dot),
            high.saturating_sub(8 * self.dot),
        )
    }

    /// Slab `index` with `panes` of them on it.
    pub fn stack(&self, index: usize, panes: usize) -> Stack {
        let all = self.slab(index);
        let step = if panes > 4 { 3 } else { 6 } * self.dot;
        let (tab, off) = (if panes == 0 { 0 } else { TAB * self.dot }, panes * step);
        Stack {
            body: Rect::new(
                all.x + off,
                all.y + tab + off,
                all.width.saturating_sub(off),
                all.height.saturating_sub(tab + off),
            ),
            tabs: Rect::new(all.x, all.y, all.width, tab),
            step,
            panes,
            dot: self.dot,
        }
    }

    /// The block of program `index`.
    pub fn program(&self, index: usize) -> Rect {
        let wide = (self.width / self.programs.max(1)).min(280 * self.dot);
        let y = self.height.saturating_sub((FOOT + BLOCK) * self.dot);
        Rect::new(index * wide + 4 * self.dot, y, wide.saturating_sub(8 * self.dot), BLOCK * self.dot)
    }
}

/// The ground, at the top and at the bottom.
const GROUND: (u32, u32) = (0x12_353c, 0x07_181d);
const SLAB: u32 = 0x1f_4d57;
const SLAB_SIDE: u32 = 0x10_2c33;
/// Glass, and of 256 parts how much of it is seen over what is under it.
const GLASS: u32 = 0x8f_d6d6;
const CLEAR: u32 = 38;
const EDGE: u32 = 0x9f_d8d0;
const WORDS: u32 = 0xe8_f4f2;
/// What words are written on: never on glass.
const PATCH: u32 = 0x0d_262c;
/// A row of a name that a run changed.
const MARKED: u32 = 0x1c_4c54;
const THREAD: u32 = 0xc8_b6ff;
/// The frame round what the person is at, and nothing else.
const FOCUS: u32 = 0xff_c040;

/// Draws with sizes in dots of the text where it says so.
struct Pen<'a, 'b> {
    canvas: &'a mut Canvas<'b>,
    dot: usize,
}

impl Pen<'_, '_> {
    /// The thinnest line: finer than a dot where the picture is.
    fn hair(&self) -> usize {
        self.dot.div_ceil(2)
    }

    fn outline(&mut self, r: Rect, thick: usize, colour: u32) {
        let (wide, high) = (thick.min(r.width), thick.min(r.height));
        self.canvas.fill(Rect::new(r.x, r.y, r.width, high), colour);
        self.canvas.fill(Rect::new(r.x, r.y + r.height - high, r.width, high), colour);
        self.canvas.fill(Rect::new(r.x, r.y, wide, r.height), colour);
        self.canvas.fill(Rect::new(r.x + r.width - wide, r.y, wide, r.height), colour);
    }

    fn columns(&self, wide: usize) -> usize {
        wide / (font::WIDTH * self.dot)
    }

    /// The part of a patch `r` that its words are in: not at its very edge.
    fn inside(&self, r: Rect) -> Rect {
        let margin = 4 * self.dot;
        Rect { x: r.x + margin, width: r.width.saturating_sub(2 * margin), ..r }
    }

    /// The height of a line of text.
    fn high(&self) -> usize {
        font::HEIGHT * self.dot
    }

    /// Writes `line`, cut to `wide` pixels.
    fn write(&mut self, x: usize, y: usize, wide: usize, line: &Line, colour: u32) {
        let text = line.first(self.columns(wide));
        self.canvas.text(x, y, text, self.dot, colour);
    }

    /// Writes `line` at the top of `r`, on a patch as wide as `r`.
    fn patch(&mut self, r: Rect, line: &Line, colour: u32) {
        let high = self.high().min(r.height);
        self.canvas.fill(Rect { height: high, ..r }, PATCH);
        if high == self.high() {
            let words = self.inside(r);
            self.write(words.x, r.y, words.width, line, colour);
        }
    }

    /// One name of a list across the top of `r`: the name, and at the right
    /// what was done to it, `with_run` also by which run.
    fn row(&mut self, r: Rect, row: &Row, with_run: bool) {
        let words = self.inside(r);
        let columns = self.columns(words.width);
        let mut mark = Line::new();
        if let Some((did, run)) = row.mark {
            let _ = match with_run {
                true => write!(mark, "{} {run}", did.word()),
                false => write!(mark, "{}", did.word()),
            };
            // The name keeps eight columns at least: a star then stands for
            // the word, which the pane itself says.
            if mark.len + 9 > columns {
                mark = Line::new();
                let _ = write!(mark, "*");
            }
        }
        let mut line = Line::new();
        let slash = usize::from(row.folder);
        row.label.write(&mut line, columns.saturating_sub(mark.len + usize::from(mark.len != 0) + slash));
        if row.folder {
            let _ = write!(line, "/");
        }
        let ground = if row.mark.is_some() { MARKED } else { PATCH };
        self.canvas.fill(Rect { height: self.high(), ..r }, ground);
        self.write(words.x, r.y, words.width, &line, WORDS);
        let from = words.width.saturating_sub(mark.len * font::WIDTH * self.dot);
        self.write(words.x + from, r.y, words.width - from, &mark, WORDS);
    }

    /// Writes `names` down `r`, as many as fit, and how many do not.
    fn list(&mut self, r: Rect, names: &Names, with_run: bool) {
        let high = self.high();
        let lines = r.height / high;
        let all = names.count <= lines && names.more.is_none();
        let fit = if all { names.count } else { lines.saturating_sub(1).min(names.count) };
        let at = |n: usize| Rect { y: r.y + n * high, height: high, ..r };
        for (n, row) in names.rows[..fit].iter().enumerate() {
            self.row(at(n), row, with_run);
        }
        if !all && lines > 0 {
            let mut line = Line::new();
            names.more.plus(names.count - fit).write(&mut line);
            self.patch(at(fit), &line, EDGE);
        }
    }
}

/// Draws the whole of it into `canvas`, with text of `dot` pixels a dot and a
/// frame round `at`.
pub fn draw(canvas: &mut Canvas<'_>, space: &Space, at: Option<At>, dot: usize) {
    let (width, height) = canvas.size();
    let places = Places::of(space, width, height, dot);
    let dot = places.dot;
    let at = space.settle(at, &places);
    ground(canvas);
    let pen = &mut Pen { canvas, dot };
    let mut line = Line::new();
    let _ = match places.shown {
        0 => write!(line, "no folder to show"),
        1 => write!(line, "one folder"),
        n => write!(line, "{n} folders"),
    };
    let more = space.slabs_more.plus(space.slab_count - places.shown);
    if !more.is_none() {
        let _ = write!(line, " ");
        more.write(&mut line);
        let _ = write!(line, ": the command files lists them");
    }
    let wide = width.saturating_sub(16 * dot);
    pen.write(8 * dot, 4 * dot, wide, &line, WORDS);

    for index in 0..places.shown {
        if let Some(slab) = space.slab_at(index) {
            draw_slab(pen, space, slab, &places, index, at);
        }
    }
    for (index, program) in space.programs.iter().flatten().enumerate() {
        draw_threads(pen, space, program, &places, index);
    }
    for (index, program) in space.programs.iter().flatten().enumerate() {
        draw_program(pen, program, places.program(index), at == Some(At::Program(program.number)));
    }
    let mut line = Line::new();
    space.say(at, &mut line);
    pen.write(8 * dot, height.saturating_sub((FOOT - 2) * dot), wide, &line, WORDS);
}

/// The ground, darker towards the bottom: of a line's height alone, so that a
/// part drawn again is the same.
fn ground(canvas: &mut Canvas<'_>) {
    let (width, height) = canvas.size();
    for y in 0..height {
        let mix = |shift: u32| {
            let of = |colour: u32| (colour >> shift & 0xff) as usize;
            ((of(GROUND.0) * (height - y) + of(GROUND.1) * y) / height) as u32
        };
        canvas.fill(Rect::new(0, y, width, 1), mix(16) << 16 | mix(8) << 8 | mix(0));
    }
}

fn draw_slab(pen: &mut Pen<'_, '_>, space: &Space, slab: &Slab, places: &Places, index: usize, at: Option<At>) {
    let (dot, hair) = (pen.dot, pen.hair());
    let count = space.panes(slab.id).count();
    let stack = places.stack(index, count);
    let body = stack.body;
    let side = (SIDE * dot).min(body.height);
    pen.canvas.fill(body, SLAB);
    pen.canvas.fill(Rect::new(body.x, body.y + body.height - side, body.width, side), SLAB_SIDE);
    pen.outline(body, hair, EDGE);
    for n in 0..count {
        let sheet = stack.sheet(n);
        pen.canvas.glaze(sheet, GLASS, CLEAR);
        pen.outline(sheet, hair, EDGE);
    }
    let chosen = match at {
        Some(At::Pane { slab: id, run }) if id == slab.id => space.panes(id).enumerate().find(|(_, r)| r.number == run),
        _ => None,
    };
    draw_tabs(pen, space, slab.id, &stack, chosen.map(|(n, _)| n));

    let inner = stack.words();
    let mut title = Line::new();
    slab.path.write(&mut title, pen.columns(pen.inside(inner).width));
    pen.patch(inner, &title, EDGE);
    let under = pen.high();
    let rest = Rect { y: inner.y + under, height: inner.height.saturating_sub(under), ..inner };
    let words = match (chosen, &slab.listing) {
        (Some((_, run)), _) if run.changes.is_empty() => "nothing is known of it",
        (Some((_, run)), _) => {
            pen.list(rest, &run.changes, false);
            ""
        }
        (None, Listing::Waiting) => "reading",
        (None, Listing::Silent) => "no answer from the file system",
        (None, Listing::Refused) => "cannot be read",
        (None, Listing::There(names)) if names.is_empty() => "empty",
        (None, Listing::There(names)) => {
            pen.list(rest, names, true);
            ""
        }
    };
    if !words.is_empty() {
        let mut line = Line::new();
        let _ = write!(line, "{words}");
        pen.patch(rest, &line, WORDS);
    }
    match (at, chosen) {
        (_, Some((n, _))) => pen.outline(stack.sheet(n), FRAME * dot, FOCUS),
        (Some(At::Slab(id)), _) if id == slab.id => pen.outline(body, FRAME * dot, FOCUS),
        _ => {}
    }
}

/// The tabs with the runs' numbers, the newest at the right; where not all
/// fit, those up to the newest, or from the one the person is at.
fn draw_tabs(pen: &mut Pen<'_, '_>, space: &Space, slab: u64, stack: &Stack, chosen: Option<usize>) {
    let (dot, hair) = (pen.dot, pen.hair());
    let (count, most) = space.panes(slab).fold((0usize, 0), |(n, most), run| (n + 1, run.number.max(most)));
    let digits = most.checked_ilog10().unwrap_or(0) as usize + 1;
    let wide = ((digits + 1) * font::WIDTH + 2) * dot;
    let fit = (stack.tabs.width / wide).max(1);
    let first = count.saturating_sub(fit).min(chosen.unwrap_or(count));
    for (n, run) in space.panes(slab).enumerate().skip(first).take(fit) {
        let tab = Rect::new(stack.tabs.x + (n - first) * wide, stack.tabs.y, wide - 2 * dot, TAB * dot);
        pen.canvas.fill(tab, PATCH);
        pen.outline(tab, hair, EDGE);
        if chosen == Some(n) {
            pen.outline(tab, dot, FOCUS);
        }
        let mut line = Line::new();
        let _ = write!(line, "{}", run.number);
        pen.write(tab.x + 3 * dot, tab.y + dot, tab.width, &line, WORDS);
    }
}

/// From the program's block to each slab it holds something of, in a lane of
/// the program's own: thin to read, thick to change.
fn draw_threads(pen: &mut Pen<'_, '_>, space: &Space, program: &Program, places: &Places, index: usize) {
    let dot = pen.dot;
    let block = places.program(index);
    let lane = block.y.saturating_sub((GAP - 4 - index * LANE) * dot);
    let from = block.x + 12 * dot;
    for hold in program.holds.iter().flatten() {
        let Some(slab) = space.index_of(hold.slab).filter(|&slab| slab < places.shown) else {
            continue;
        };
        // A thing handed over twice, or two things in one folder, are one
        // thread: thick if any of them may be changed.
        let change = program.holds.iter().flatten().any(|h| h.slab == hold.slab && h.how == How::Change);
        let thick = if change { 3 * dot } else { dot };
        let body = places.stack(slab, space.panes(hold.slab).count()).body;
        let across = places.slab(slab).x.saturating_sub((GAP - 2 - index * LANE) * dot);
        let to = (body.y + body.height).saturating_sub((SIDE + 4 + index * LANE) * dot);
        let (left, right) = (from.min(across), from.max(across));
        for part in [
            Rect::new(from, lane, thick, block.y.saturating_sub(lane)),
            Rect::new(left, lane, right - left + thick, thick),
            Rect::new(across, to, thick, lane.saturating_sub(to)),
            Rect::new(across, to, (body.x + 4 * dot).saturating_sub(across), thick),
        ] {
            pen.canvas.fill(part, THREAD);
        }
    }
}

fn draw_program(pen: &mut Pen<'_, '_>, program: &Program, block: Rect, chosen: bool) {
    let (dot, hair, high) = (pen.dot, pen.hair(), pen.high());
    pen.canvas.fill(block, PATCH);
    pen.outline(block, hair, THREAD);
    if chosen {
        pen.outline(block, FRAME * dot, FOCUS);
    }
    let at = |n: usize| {
        Rect::new(block.x + 4 * dot, block.y + 4 * dot + n * high, block.width.saturating_sub(8 * dot), high)
    };
    let columns = pen.columns(pen.inside(at(0)).width);
    let mut line = Line::new();
    let _ = write!(line, "{} ", program.number);
    let room = line.room(columns);
    program.name.write(&mut line, room);
    pen.patch(at(0), &line, EDGE);
    let all = program.count + program.more;
    for (n, hold) in program.holds.iter().take(2).enumerate() {
        let mut line = Line::new();
        if all == 0 && n == 0 {
            let _ = write!(line, "holds no folder");
        } else if n == 1 && all > 2 {
            More { least: all - 1, exact: true }.write(&mut line);
        } else if let Some(hold) = hold {
            let _ = write!(line, "{} ", if hold.how == How::Read { "reads" } else { "changes" });
            let room = line.room(columns);
            hold.path.write(&mut line, room);
        }
        pen.patch(at(n + 1), &line, WORDS);
    }
}
