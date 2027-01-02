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

use crate::pointer::ARROW_SPAN;

mod chosen;
mod look;

pub use chosen::{Chosen, Deed};

pub use look::{FAINTEST, Places, Stack, changed, draw, redraw};

/// The most slabs.
pub const SLABS: usize = 12;
/// The most panes: the runs the shell remembers.
pub const RUNS: usize = 8;
/// The most programs: those the shell runs at once.
pub const PROGRAMS: usize = 8;
/// The names kept of a folder, and the changes kept of a run.
pub const ROWS: usize = 32;
/// The things kept of what a program holds.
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

/// The pixels from `x` of line `y` on of a picture of `size` (width, height)
/// enlarged `by` times, as they lie on the screen, at most [`ARROW_SPAN`] of
/// them: black where it does not reach. `read` gives the picture's own pixels
/// from a place in it on, all of one line, or false, which is answered then.
pub fn read_enlarged(
    by: usize,
    size: (usize, usize),
    (x, y): (usize, usize),
    pixels: &mut [u32],
    read: impl FnOnce(usize, usize, &mut [u32]) -> bool,
) -> bool {
    pixels.fill(0);
    let by = by.max(1);
    let (from, line) = (x / by, y / by);
    if line >= size.1 || from >= size.0 {
        return true;
    }
    let mut own = [0; ARROW_SPAN];
    let count = (x % by + pixels.len()).div_ceil(by).min(size.0 - from).min(own.len());
    let own = &mut own[..count];
    if !read(from, line, own) {
        return false;
    }
    for (n, pixel) in pixels.iter_mut().enumerate() {
        *pixel = own.get((x + n) / by - from).copied().unwrap_or(0);
    }
    true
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    label: Label,
    folder: bool,
    mark: Option<(Did, u32)>,
}

impl Row {
    const NONE: Row = Row { label: Label::EMPTY, folder: false, mark: None };
}

/// The first names of a folder, and how many more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Names {
    rows: [Row; ROWS],
    count: usize,
    more: More,
}

impl Names {
    pub const fn new() -> Names {
        Names { rows: [Row::NONE; ROWS], count: 0, more: More::NONE }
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

    /// There are `more` besides, which were counted and not kept.
    pub fn left_out(&mut self, more: usize) {
        self.more = self.more.plus(more);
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

    fn list(&self) -> List<'_> {
        List { rows: &self.rows[..self.count], of: None, count: self.count, more: self.more }
    }
}

/// The names to write down one slab: `count` of `rows`, and how many more.
struct List<'a> {
    rows: &'a [Row],
    /// Only those that are of this slab, and which each row is of.
    of: Option<(u8, &'a [u8])>,
    count: usize,
    more: More,
}

impl<'a> List<'a> {
    fn iter(&self) -> impl Iterator<Item = &'a Row> + use<'a> {
        let of = self.of;
        let here = move |n: usize| of.is_none_or(|(slab, all)| all.get(n) == Some(&slab));
        self.rows.iter().enumerate().filter(move |(n, _)| here(*n)).map(|(_, row)| row)
    }
}

/// Whether they look the same.
impl PartialEq for List<'_> {
    fn eq(&self, other: &List<'_>) -> bool {
        (self.count, self.more) == (other.count, other.more) && self.iter().eq(other.iter())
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    /// They have been asked for.
    Waiting,
    /// The file service did not answer.
    Silent,
    /// It refused.
    Refused,
    /// Of a folder as it was: the file service keeps nothing that old.
    NotKept,
    /// Of a folder as it was: there was none at that path.
    WasNot,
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
    /// The first changes, `kept` of them, and by its place the slab that each
    /// is in.
    rows: [Row; ROWS],
    of: [u8; ROWS],
    kept: usize,
    /// All its changes in each slab, kept or not. It lies on those where there
    /// are any.
    total: [usize; SLABS],
    /// There are changes that were not looked at, in whatever folder.
    unfinished: bool,
    /// Something else may have written there too.
    others: bool,
}

impl Run {
    /// What it changed in the slab at `index`, and nothing of another slab's.
    fn list(&self, index: usize) -> List<'_> {
        let (slab, of) = (index as u8, &self.of[..self.kept]);
        let count = of.iter().filter(|&&one| one == slab).count();
        let total = self.total.get(index).copied().unwrap_or(0);
        let more = More { least: total.saturating_sub(count), exact: !self.unfinished };
        List { rows: &self.rows[..self.kept], of: Some((slab, of)), count, more }
    }
}

/// How a program holds a thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    Read,
    Change,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hold {
    path: Label,
    how: How,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Program {
    number: u32,
    name: Label,
    holds: [Option<Hold>; HOLDS],
    count: usize,
    more: usize,
    /// The most it may do in each slab, by all it holds there, kept or not.
    threads: [Option<How>; SLABS],
    /// The things it holds that are in no slab.
    elsewhere: usize,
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
    /// The run and the program named last were past the limit: what is said of
    /// them next is not of the one that was kept last.
    run_refused: bool,
    program_refused: bool,
    lifted: Option<Lifted>,
    notice: Option<&'static str>,
}

/// A pane that is lifted: run `run`'s on the slab `slab`, and what that folder
/// held before the run.
#[derive(Clone, Copy, Debug)]
struct Lifted {
    slab: u64,
    run: u32,
    was: Listing,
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
            run_refused: false,
            program_refused: false,
            lifted: None,
            notice: None,
        }
    }

    /// Empties it where it lies, a piece at a time: a whole new one would be
    /// put together on the stack first.
    pub fn clear(&mut self) {
        self.slabs.iter_mut().for_each(|slab| *slab = None);
        self.runs.iter_mut().for_each(|run| *run = None);
        self.programs.iter_mut().for_each(|program| *program = None);
        (self.slab_count, self.run_count, self.program_count) = (0, 0, 0);
        self.slabs_more = More::NONE;
        (self.run_refused, self.program_refused) = (false, false);
        self.lifted = None;
        self.notice = None;
    }

    /// What the words below say instead of what the person is at: why the last
    /// key did nothing. Nacre's own words.
    pub fn notice(&mut self, words: Option<&'static str>) {
        self.notice = words;
    }

    /// Lifts run `run`'s pane, and with it those above, off the slab `slab`:
    /// while the person is at it the slab shows `was`, what the folder held
    /// before that run. One at a time; nothing is changed by it but the look.
    /// Whether there is such a pane.
    pub fn lift(&mut self, slab: u64, run: u32, was: Listing) -> bool {
        let there = self.panes(slab).any(|r| r.number == run);
        self.lifted = there.then_some(Lifted { slab, run, was });
        there
    }

    /// Puts it back.
    pub fn put_back(&mut self) {
        self.lifted = None;
    }

    /// What slab `id` held, if the person is `at` a pane of it that is lifted.
    fn was(&self, id: u64, at: Option<At>) -> Option<&Listing> {
        let lifted = self.lifted.as_ref().filter(|lifted| lifted.slab == id)?;
        (at == Some(At::Pane { slab: lifted.slab, run: lifted.run })).then_some(&lifted.was)
    }

    /// The run named last, if it was kept.
    fn last_run(&mut self) -> Option<&mut Run> {
        let last = self.run_count.checked_sub(1).filter(|_| !self.run_refused)?;
        self.runs[last].as_mut()
    }

    /// A folder, as the slab `id`, which is always the same for one path. One
    /// that is there already is not added again; after [`SLABS`] of them they
    /// are only counted, and which they were is not kept: the caller names
    /// each of those once. Whether it is there now.
    ///
    /// All slabs come before the runs and the programs, which are kept by
    /// where they lie.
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

    /// A run that has ended, the oldest first; `others` if something else may
    /// have written there too. False if there are [`RUNS`] already: what is then
    /// said of it is dropped.
    pub fn run(&mut self, number: u32, program: &[u8], others: bool) -> bool {
        self.run_refused = self.run_count == RUNS;
        let Some(run) = self.runs.get_mut(self.run_count) else {
            return false;
        };
        *run = Some(Run {
            number,
            program: Label::name(program),
            rows: [Row::NONE; ROWS],
            of: [0; ROWS],
            kept: 0,
            total: [0; SLABS],
            unfinished: false,
            others,
        });
        self.run_count += 1;
        true
    }

    /// The run added last changed `name` in the slab `slab`, and so lies on
    /// it. The first [`ROWS`] of a run are kept, the others counted for each
    /// slab. What is in no slab is not shown.
    pub fn changed(&mut self, slab: u64, name: &[u8], folder: bool, did: Did) {
        let Some(index) = self.index_of(slab) else {
            return;
        };
        let Some(run) = self.last_run() else {
            return;
        };
        run.total[index] = run.total[index].saturating_add(1);
        if let Some(row) = run.rows.get_mut(run.kept) {
            *row = Row { label: Label::name(name), folder, mark: Some((did, run.number)) };
            run.of[run.kept] = index as u8;
            run.kept += 1;
        }
    }

    /// The run added last made changes that were not looked at.
    pub fn run_unfinished(&mut self) {
        if let Some(run) = self.last_run() {
            run.unfinished = true;
        }
    }

    /// A running program. False if there are [`PROGRAMS`] already: what is then
    /// said of it is dropped.
    pub fn program(&mut self, number: u32, name: &[u8]) -> bool {
        self.program_refused = self.program_count == PROGRAMS;
        let Some(program) = self.programs.get_mut(self.program_count) else {
            return false;
        };
        *program = Some(Program {
            number,
            name: Label::name(name),
            holds: [None; HOLDS],
            count: 0,
            more: 0,
            threads: [None; SLABS],
            elsewhere: 0,
        });
        self.program_count += 1;
        true
    }

    /// The program added last holds `path`, which is the slab `slab` or is in
    /// it. What is past [`HOLDS`] is counted, and has its thread all the same;
    /// what is in no slab has none, and is counted too.
    pub fn holds(&mut self, path: &str, how: How, slab: u64) {
        self.hold(Label::path(path.as_bytes()), how, self.index_of(slab));
    }

    /// The program added last holds a thing of another volume, by the name the
    /// shell has for it: it is in no slab.
    pub fn holds_elsewhere(&mut self, name: &str, how: How) {
        self.hold(Label::name(name.as_bytes()), how, None);
    }

    fn hold(&mut self, path: Label, how: How, index: Option<usize>) {
        let last = self.program_count.checked_sub(1).filter(|_| !self.program_refused);
        let Some(program) = last.and_then(|last| self.programs[last].as_mut()) else {
            return;
        };
        match index {
            Some(index) if how == How::Change => program.threads[index] = Some(How::Change),
            Some(index) => program.threads[index] = program.threads[index].or(Some(How::Read)),
            None => program.elsewhere += 1,
        }
        match program.holds.get_mut(program.count) {
            Some(hold) => {
                *hold = Some(Hold { path, how });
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
        let index = self.index_of(id);
        self.runs.iter().flatten().filter(move |run| index.is_some_and(|index| run.total[index] != 0))
    }

    /// Which of slab `id`'s panes the person is at, if `at` is one.
    fn chosen(&self, id: u64, at: Option<At>) -> Option<usize> {
        match at {
            Some(At::Pane { slab, run }) if slab == id => self.panes(id).position(|r| r.number == run),
            _ => None,
        }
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
    /// else the first slab. **Before any folder is known that is nothing**, and
    /// never a program: it would be kept when the folders come, and where the
    /// person begins would hang on which was known first.
    pub fn settle(&self, at: Option<At>, places: &Places) -> Option<At> {
        let is_shown = |id| self.index_of(id).is_some_and(|index| index < places.shown);
        match at {
            Some(At::Slab(id)) if is_shown(id) => at,
            Some(At::Pane { slab, run }) if is_shown(slab) => match self.panes(slab).any(|r| r.number == run) {
                true => at,
                false => Some(At::Slab(slab)),
            },
            Some(At::Program(number)) if self.programs.iter().flatten().any(|p| p.number == number) => at,
            _ => self.slab_at(0).map(|slab| At::Slab(slab.id)),
        }
    }

    /// Where an arrow leads from `at`. A slab's panes are above it: up from
    /// the slab is its newest pane, left and right from there are the others,
    /// and the programs are below the last row. At an edge it stays.
    pub fn moved(&self, at: Option<At>, arrow: Arrow, places: &Places) -> Option<At> {
        let at = self.settle(at, places).or_else(|| self.first())?;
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
        if let Some(words) = self.notice {
            let _ = write!(out, "{words}");
            return;
        }
        let _ = match at {
            None => write!(out, "nothing to show yet"),
            Some(At::Slab(id)) => {
                let Some(slab) = self.index_of(id).and_then(|index| self.slab_at(index)) else {
                    return;
                };
                let _ = write!(out, "folder ");
                slab.path.write(out, NAME);
                let runs = self.panes(id).count();
                // A run whose changes are not all known may have changed this
                // folder too.
                let all = self.runs.iter().flatten().filter(|run| run.unfinished).count()
                    == self.panes(id).filter(|run| run.unfinished).count();
                let least = if all { "" } else { "at least " };
                match runs {
                    0 if !all => write!(out, ": no change is known; of some runs not all changes are"),
                    0 => write!(out, ": no remembered run changed it"),
                    1 => write!(out, ": {least}one remembered run changed it"),
                    runs => write!(out, ": {least}{runs} remembered runs changed it"),
                }
            }
            Some(At::Pane { slab, run }) => {
                let Some(run) = self.runs.iter().flatten().find(|r| r.number == run) else {
                    return;
                };
                if self.was(slab, at).is_some() {
                    let _ = write!(out, "the folder as it was before run {} of program ", run.number);
                    run.program.write(out, NAME);
                    let _ = write!(out, "; nothing is changed, and Enter puts the pane back");
                    return;
                }
                let _ = write!(out, "run {} of program ", run.number);
                run.program.write(out, NAME);
                let others = if run.others { "; something else may have written there too" } else { "" };
                write!(out, "{others}; u undoes it, after asking; the command changes {} lists more", run.number)
            }
            Some(At::Program(number)) => {
                let Some(program) = self.programs.iter().flatten().find(|p| p.number == number) else {
                    return;
                };
                let _ = write!(out, "program {} ", program.number);
                program.name.write(out, NAME);
                let _ = match program.count + program.more {
                    0 => write!(out, " runs and was handed no folder"),
                    1 => write!(out, " runs and holds one thing; the command access lists it"),
                    n => write!(out, " runs and holds {n} things; the command access lists them"),
                };
                match program.elsewhere {
                    0 => Ok(()),
                    n => write!(out, "; {n} in folders not shown"),
                }
            }
        };
    }
}

