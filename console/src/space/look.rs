//! How the space looks: where each thing lies, and the drawing.
//!
//! The names are written on the glass itself. That they can be read there is
//! the glass's doing: the slab and every pane are dark enough that no stack of
//! them is too light to write on, whatever lies on what.

use core::fmt::Write;

use super::{At, How, Line, List, Listing, More, PROGRAMS, Program, Row, SLABS, Slab, Space};
use crate::draw::{Canvas, Rect};
use crate::picture::Damage;

// The sizes below are in dots of the font.

/// The heights of the words over the slabs and of the words about what the
/// person is at, under everything, and how far both are from the edge.
const TOP: usize = 30;
const FOOT: usize = 26;
const MARGIN: usize = 14;
/// The height of the programs' blocks.
const BLOCK: usize = 58;
/// Between two threads that run side by side.
const LANE: usize = 3;
/// What the threads of all programs take side by side: the gap between the
/// slabs and the programs, and the one left of each column of slabs.
const GAP: usize = PROGRAMS * LANE + 8;
/// Between a slab and the row under it: its shadow falls there.
const UNDER: usize = 14;
/// The least of a slab with all that belongs to it, and its greatest width.
const LEAST: (usize, usize) = (GAP + 140, 106 + UNDER);
const WIDEST: usize = 440;
/// The height of a pane's tab.
const TAB: usize = font::HEIGHT + 2;
/// The thickness of the frame round what the person is at, and from a slab's
/// edge to its words.
const FRAME: usize = 3;
const EDGE: usize = 7;
/// The slab's own side, seen under its face.
const SIDE: usize = 4;
const ROUND: usize = 7;
/// How round a thread's corners are.
const BEND: usize = 6;
/// Where the line over the slabs is.
const HEADLINE: usize = 8;
/// How far a shadow falls.
const SHADOW: usize = 10;
/// The height of a title in large letters, and of one in small.
const TITLE: (usize, usize) = (2 * font::HEIGHT + 6, font::HEIGHT + 4);

/// How far each of `panes` sheets lies up and left of the one under it, where
/// there is room.
const fn step(panes: usize) -> usize {
    match panes {
        0..=3 => 11,
        4 | 5 => 7,
        _ => 4,
    }
}

/// Where everything lies in a picture `width` by `height` pixels, with text of
/// `dot` pixels a dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Places {
    width: usize,
    height: usize,
    dot: usize,
    pub(super) columns: usize,
    /// The slabs that fit, the first of them.
    pub shown: usize,
    programs: usize,
    /// Of each row of slabs, where it begins.
    tops: [usize; SLABS],
    /// The height of each slab with its panes and tabs.
    highs: [usize; SLABS],
    /// The folders' names are in large letters: all of them or none, as one
    /// that differs would seem to mean something.
    large: bool,
}

/// A slab and the sheets on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stack {
    /// The slab itself.
    pub body: Rect,
    /// The tabs' row.
    tabs: Rect,
    step: usize,
    panes: usize,
    dot: usize,
}

impl Stack {
    /// The sheet of pane `index`, the oldest being 0 and the lowest.
    pub fn sheet(&self, index: usize) -> Rect {
        let off = (index + 1) * self.step;
        Rect { x: self.body.x.saturating_sub(off), y: self.body.y.saturating_sub(off), ..self.body }
    }

    /// Where the words are: on the part that the slab and all its sheets
    /// share, clear of every edge and of the frame round any of them.
    pub fn words(&self) -> Rect {
        let edge = EDGE * self.dot;
        // The newest sheet ends first, at the right and at the bottom.
        let off = self.panes * self.step;
        Rect::new(
            self.body.x + edge,
            self.body.y + edge,
            self.body.width.saturating_sub(2 * edge + off),
            self.body.height.saturating_sub(2 * edge + off),
        )
    }
}

/// The lines a list of names takes.
fn lines(names: List<'_>) -> usize {
    (names.count + usize::from(!names.more.is_none())).max(1)
}

/// The height, in dots, that the slab at `index` needs to show all it keeps
/// under a title `title` high. It is of the folder's own names and of every
/// run's, so that going from one to the other moves nothing.
fn need(space: &Space, index: usize, slab: &Slab, title: usize) -> usize {
    let own = if let Listing::There(names) = &slab.listing { lines(names.list()) } else { 1 };
    // And of what it was, while a pane is lifted, with the line that says so.
    let own = match space.lifted.as_ref().filter(|lifted| lifted.slab == slab.id).map(|lifted| &lifted.was) {
        Some(Listing::There(names)) => own.max(lines(names.list()) + 1),
        Some(_) => own.max(2),
        None => own,
    };
    let (panes, most) =
        space.panes(slab.id).fold((0, own), |(n, most), run| (n + 1, most.max(lines(run.list(index)))));
    need_empty(panes) + title + most * font::HEIGHT
}

/// The same for a slab with `panes` and no words.
fn need_empty(panes: usize) -> usize {
    let tabs = if panes == 0 { 0 } else { TAB };
    tabs + 2 * panes * step(panes) + 2 * EDGE
}

/// Shares `all` among `rows`, each of which has what it needs in it: one that
/// needs less than its share has that, and the others share what it leaves.
fn share(rows: &mut [usize], all: usize) {
    let (mut left, mut count) = (all, rows.len());
    let mut given = [false; SLABS];
    loop {
        let each = left / count.max(1);
        let Some(at) = (0..rows.len()).find(|&n| !given[n] && rows[n] <= each) else {
            for (n, row) in rows.iter_mut().enumerate() {
                if !given[n] {
                    *row = each;
                }
            }
            return;
        };
        given[at] = true;
        left -= rows[at];
        count -= 1;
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
        let columns = wanted.min(width / (LEAST.0 * dot)).max(1);
        let programs = if space.program_count == 0 { 0 } else { BLOCK + GAP };
        let all = height.saturating_sub((TOP + FOOT + programs) * dot);
        // Fewer columns than wanted are more rows, if they fit.
        let rows = space.slab_count.div_ceil(columns).min(all / (LEAST.1 * dot)).max(1);
        let shown = space.slab_count.min(columns * rows);
        let (mut tops, mut highs, mut high) = ([0; SLABS], [0; SLABS], [0; SLABS]);
        // With large titles if all then fits, else with small ones.
        for title in [TITLE.0, TITLE.1] {
            high = [0; SLABS];
            for (n, slab) in space.slabs.iter().flatten().take(shown).enumerate() {
                highs[n] = (need(space, n, slab, title).max(LEAST.1 - UNDER) + UNDER) * dot;
                high[n / columns] = high[n / columns].max(highs[n]);
            }
            if high.iter().sum::<usize>() <= all {
                break;
            }
        }
        share(&mut high[..rows], all);
        let mut top = TOP * dot;
        for (into, high) in tops.iter_mut().zip(high).take(rows) {
            *into = top;
            top += high;
        }
        for (n, slab) in highs.iter_mut().enumerate().take(shown) {
            *slab = (*slab).min(high[n / columns]).saturating_sub(UNDER * dot);
        }
        let places = Places { width, height, dot, columns, shown, programs: space.program_count, tops, highs, large: false };
        let large = (0..shown).all(|n| space.slab_at(n).is_some_and(|slab| places.fits_large(space, n, slab)));
        Places { large, ..places }
    }

    /// Whether the name of the slab at `index` fits in large letters, whole,
    /// and pushes no name out of the slab, or leaves eight of them.
    fn fits_large(&self, space: &Space, index: usize, slab: &Slab) -> bool {
        let mut title = Line::new();
        slab.path.write(&mut title, usize::MAX);
        let panes = space.panes(slab.id).count();
        let inner = self.stack(index, panes).words();
        let most = (need(space, index, slab, 0) - need_empty(panes)) / font::HEIGHT;
        title.len * 2 * font::WIDTH * self.dot <= inner.width
            && inner.height >= (TITLE.0 + most.clamp(1, 8) * font::HEIGHT) * self.dot
    }

    /// All that belongs to slab `index`: itself, its panes and their tabs, but
    /// not its shadow.
    pub fn slab(&self, index: usize) -> Rect {
        let wide = (self.width / self.columns).min(WIDEST * self.dot);
        let (top, high) = (self.tops.get(index / self.columns), self.highs.get(index));
        Rect::new(
            index % self.columns * wide + GAP * self.dot,
            top.copied().unwrap_or(0),
            wide.saturating_sub((GAP + MARGIN) * self.dot),
            high.copied().unwrap_or(0),
        )
    }

    /// The same with what falls beside it.
    fn slab_with_shadow(&self, index: usize) -> Rect {
        let (slab, far) = (self.slab(index), SHADOW * self.dot);
        Rect { width: slab.width + far, height: slab.height + far, ..slab }
    }

    /// Where the line under everything is.
    fn foot(&self) -> usize {
        self.height.saturating_sub((FOOT - 4) * self.dot)
    }

    /// Slab `index` with `panes` of them on it.
    pub fn stack(&self, index: usize, panes: usize) -> Stack {
        let all = self.slab(index);
        // The sheets take two fifths of a low slab's height at most, and leave
        // the words some columns; but each is seen.
        let tab = if panes == 0 { 0 } else { TAB * self.dot };
        let high = all.height.saturating_sub(tab + 2 * EDGE * self.dot) * 2 / 5;
        let wide = all.width.saturating_sub((2 * EDGE + 60) * self.dot);
        let room = high.min(wide) / (2 * panes.max(1) * self.dot);
        let step = room.clamp(2, step(panes)) * self.dot;
        let off = panes * step;
        Stack {
            body: Rect::new(
                all.x + off,
                all.y + tab + off,
                all.width.saturating_sub(off),
                all.height.saturating_sub(tab + off),
            ),
            tabs: Rect::new(all.x + ROUND * self.dot, all.y, all.width.saturating_sub(2 * ROUND * self.dot), tab),
            step,
            panes,
            dot: self.dot,
        }
    }

    /// What is at `x`, `y` of the picture, drawn with the person at `at`: a
    /// pane by its tab or by its sheet where no newer one lies on it, also one
    /// that is lifted, as far as its edge goes round; the folder by its words,
    /// which show through them all; or a program's block.
    pub fn under(&self, space: &Space, at: Option<At>, x: usize, y: usize) -> Option<At> {
        let inside = |rect: Rect| rect.intersection(Rect::new(x, y, 1, 1)).is_some();
        for (index, program) in space.programs.iter().flatten().enumerate() {
            if inside(self.program(index)) {
                return Some(At::Program(program.number));
            }
        }
        let index = (0..self.shown).find(|&index| inside(self.slab(index)))?;
        let id = space.slab_at(index)?.id;
        let stack = self.stack(index, space.panes(id).count());
        let tabs = Tabs::of(space, id, &stack, space.chosen(id, at), self.dot);
        let pane = |run: &super::Run| At::Pane { slab: id, run: run.number };
        if let Some((_, run)) = tabs.shown(space, id).find(|(n, _)| inside(tabs.tab(*n))) {
            return Some(pane(run));
        }
        if inside(stack.words()) {
            return Some(At::Slab(id));
        }
        // The newest lies on top.
        let sheet = space.panes(id).enumerate().filter(|(n, _)| inside(stack.sheet(*n))).last();
        sheet.map(|(_, run)| pane(run)).or(inside(stack.body).then_some(At::Slab(id)))
    }

    /// The block of program `index`.
    pub fn program(&self, index: usize) -> Rect {
        let wide = (self.width.saturating_sub(2 * (MARGIN - 4) * self.dot) / self.programs.max(1)).min(280 * self.dot);
        let y = self.height.saturating_sub((FOOT + BLOCK) * self.dot);
        Rect::new((MARGIN - 4) * self.dot + index * wide + 4 * self.dot, y, wide.saturating_sub(8 * self.dot), BLOCK * self.dot)
    }
}

/// The ground, at the top and at the bottom.
const GROUND: (u32, u32) = (0x10_2a33, 0x05_1016);
const SLAB: u32 = 0x12_343c;
const SLAB_SIDE: u32 = 0x08_1b20;
const SLAB_EDGE: u32 = 0x4c_8088;
/// The glass of the lowest pane and of the one on top, and of 256 parts how
/// much of it is seen over what is under it.
const GLASS: (u32, u32) = (0x16_3c4c, 0x25_4c66);
const TINT: u32 = 150;
/// How bright, of 256 parts, the edge of a pane is that is lifted.
const LIFTED: u32 = 130;
/// What falls on the glass's upper edge.
const SHEEN: u32 = 0xff_ffff;
const WORDS: u32 = 0xf0_f8f6;
/// The patch under a program's words.
const PATCH: u32 = 0x0c_2028;
const THREAD: u32 = 0xcf_bcff;
const THREAD_FAINT: u32 = 0x64_759f;
/// A faint thread and the lightest ground it is drawn on: it still has to be
/// seen, as it says who may change a folder.
pub const FAINTEST: (u32, u32) = (THREAD_FAINT, GROUND.0);
/// The frame round what the person is at, and nothing else.
const FOCUS: u32 = 0xff_c040;
/// Mother of pearl: what the edges of the glass go through, and round again.
const PEARL: [u32; 5] = [0xf8_c8dc, 0xf6_e3bc, 0xbc_f0d8, 0xb0_d8fa, 0xd8_c2f8];
/// The dots from one of them to the next.
const PEARL_RUN: usize = 48;

/// `part` of `whole` from the colour `from` to `to`.
fn mix(from: u32, to: u32, part: usize, whole: usize) -> u32 {
    let one = |shift: u32| {
        let of = |colour: u32| (colour >> shift & 0xff) as usize;
        ((of(from) * (whole - part) + of(to) * part) / whole) as u32
    };
    one(16) << 16 | one(8) << 8 | one(0)
}

/// The colour of a pearl edge at `along` dots: of the place alone, so that it
/// never moves.
fn pearl(along: usize) -> u32 {
    let (n, part) = (along / PEARL_RUN, along % PEARL_RUN);
    mix(PEARL[n % PEARL.len()], PEARL[(n + 1) % PEARL.len()], part, PEARL_RUN)
}

/// How far in a rectangle with corners of radius `round` begins on line `y` of
/// its `high`.
fn inset(round: usize, y: usize, high: usize) -> usize {
    let from_edge = y.min(high - 1 - y);
    if from_edge >= round {
        return 0;
    }
    // To the middle of the pixels, in halves of them.
    let up = 2 * (round - from_edge) - 1;
    round - (4 * round * round - up * up).isqrt() / 2
}

/// A side of an edge: the light comes from above and from the left.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lit {
    Bright,
    Dim,
}

/// A direction along a line of pixels or across them.
type Point = (isize, isize);

/// Draws with sizes in dots of the text.
struct Pen<'a, 'b> {
    canvas: &'a mut Canvas<'b>,
    dot: usize,
}

impl Pen<'_, '_> {
    fn round(&self, r: Rect) -> usize {
        (ROUND * self.dot).min(r.width / 2).min(r.height / 2)
    }

    /// The lines of `r` with round corners, as `paint` paints them.
    fn rows(&mut self, r: Rect, mut paint: impl FnMut(&mut Canvas<'_>, Rect)) {
        let round = self.round(r);
        for y in 0..r.height {
            let inset = inset(round, y, r.height);
            paint(self.canvas, Rect::new(r.x + inset, r.y + y, r.width - 2 * inset, 1));
        }
    }

    /// The edge of `r`, `thick` pixels inside it, a piece of a line at a time.
    fn ring(&mut self, r: Rect, thick: usize, mut paint: impl FnMut(&mut Canvas<'_>, Rect, Lit)) {
        let round = self.round(r);
        for y in 0..r.height {
            let outer = inset(round, y, r.height);
            let line = |from: usize, to: usize| Rect::new(r.x + from, r.y + y, to - from, 1);
            if y < thick || y + thick >= r.height || 2 * thick >= r.width {
                let lit = if y < thick { Lit::Bright } else { Lit::Dim };
                paint(self.canvas, line(outer, r.width - outer), lit);
                continue;
            }
            let inner = thick + inset(round.saturating_sub(thick), y - thick, r.height - 2 * thick);
            let inner = inner.min(r.width / 2);
            paint(self.canvas, line(outer, inner), if y < r.height - round { Lit::Bright } else { Lit::Dim });
            paint(self.canvas, line(r.width - inner, r.width - outer), if y < round { Lit::Bright } else { Lit::Dim });
        }
    }

    fn outline(&mut self, r: Rect, thick: usize, colour: u32) {
        self.ring(r, thick, |canvas, part, _| canvas.fill(part, colour));
    }

    /// An edge of mother of pearl, `bright` of 256 parts where the light falls.
    fn pearl(&mut self, r: Rect, thick: usize, bright: u32) {
        let dot = self.dot;
        let run = 4 * dot;
        self.ring(r, thick, |canvas, part, lit| {
            let alpha = if lit == Lit::Bright { bright } else { bright * 2 / 5 };
            let mut x = part.x;
            while x < part.x + part.width {
                let width = run.min(part.x + part.width - x);
                canvas.glaze(Rect { x, width, ..part }, pearl((x + 2 * part.y) / dot), alpha);
                x += width;
            }
        });
    }

    /// The soft shadow of `r` on what is right of it and under it.
    fn shadow(&mut self, r: Rect) {
        let (far, round) = (SHADOW * self.dot, self.round(r));
        // It begins as far down and right as it reaches.
        for y in r.y + far..r.y + r.height + far {
            let below = (y + 1).saturating_sub(r.y + r.height);
            let begins = if below == 0 { inset(round, y - r.y, r.height) } else { 0 };
            let from = if below == 0 { r.x + r.width - begins } else { r.x + far };
            let starts = (y - r.y - far + 1).min(far);
            // Under the middle it is the same all along.
            let even = if below == 0 { from..from } else { (r.x + 2 * far).min(r.x + r.width)..r.x + r.width };
            if !even.is_empty() && below < far {
                let alpha = (120 * (far - below) / far) as u32;
                self.canvas.glaze(Rect::new(even.start, y, even.len(), 1), 0, alpha);
            }
            for x in (from..r.x + r.width + far).filter(|x| !even.contains(x)) {
                let beside = (x + 1).saturating_sub(r.x + r.width);
                // The distance, near enough: the longer and half the shorter.
                let away = beside.max(below) + beside.min(below) / 2;
                let started = if below == 0 { starts } else { (x - r.x - far + 1).min(far) };
                if away < far {
                    let alpha = 120 * (far - away) * started / (far * far);
                    self.canvas.glaze(Rect::new(x, y, 1, 1), 0, alpha as u32);
                }
            }
        }
    }

    /// A pane of glass, `rank` of `of` from below: the higher the lighter.
    fn glass(&mut self, r: Rect, rank: usize, of: usize) {
        self.shadow(r);
        let colour = if of == 1 { GLASS.1 } else { mix(GLASS.0, GLASS.1, rank, of - 1) };
        let sheen = EDGE * self.dot;
        let top = r.y;
        self.rows(r, |canvas, line| {
            canvas.glaze(line, colour, TINT);
            // Lighter at its upper edge, and no more where the words begin.
            if line.y - top < sheen {
                canvas.glaze(line, SHEEN, (28 * (sheen - (line.y - top)) / sheen) as u32);
            }
        });
        let bright = 250 - 90 * (of - 1 - rank) as u32 / of as u32;
        self.pearl(r, if rank + 1 == of { 2 * self.dot } else { self.dot }, bright);
    }

    fn columns(&self, wide: usize, size: usize) -> usize {
        wide / (font::WIDTH * self.dot * size)
    }

    /// The height of a line of text.
    fn high(&self) -> usize {
        font::HEIGHT * self.dot
    }

    /// Writes `line`, cut to `wide` pixels, `size` times as large as text is.
    fn write(&mut self, (x, y): (usize, usize), wide: usize, line: &Line, size: usize) {
        let text = line.first(self.columns(wide, size));
        self.canvas.text(x, y, text, self.dot * size, WORDS);
    }

    /// One name of a list across the top of `r`: the name, and at the right
    /// what was done to it, `with_run` also by which run.
    fn row(&mut self, r: Rect, row: &Row, with_run: bool) {
        let columns = self.columns(r.width, 1);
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
        self.write((r.x, r.y), r.width, &line, 1);
        let from = r.width.saturating_sub(mark.len * font::WIDTH * self.dot);
        self.write((r.x + from, r.y), r.width - from, &mark, 1);
        // From the name to the word, a fine line of dots: whose word it is.
        let (dot, middle) = (self.dot, r.y + self.high() / 2 + 2 * self.dot);
        let begin = r.x + (line.len + 1) * font::WIDTH * dot;
        if mark.len > 1 {
            for x in (begin..(r.x + from).saturating_sub(font::WIDTH * dot)).step_by(4 * dot) {
                self.canvas.glaze(Rect::new(x, middle, dot, dot), pearl((x + 2 * middle) / dot), 130);
            }
        }
    }

    /// Writes `names` down `r`, as many as fit, and how many do not.
    fn list(&mut self, r: Rect, names: List<'_>, with_run: bool) {
        let high = self.high();
        let lines = r.height / high;
        let all = names.count <= lines && names.more.is_none();
        let fit = if all { names.count } else { lines.saturating_sub(1).min(names.count) };
        for (n, row) in names.iter().take(fit).enumerate() {
            self.row(Rect { y: r.y + n * high, height: high, ..r }, row, with_run);
        }
        if !all && lines > 0 {
            let mut line = Line::new();
            names.more.plus(names.count - fit).write(&mut line);
            self.write((r.x, r.y + fit * high), r.width, &line, 1);
        }
    }

    /// A line `thick` wide along `points`, each level with or under the one
    /// before, with its corners round.
    fn path(&mut self, points: &[Point], thick: usize, colour: u32) {
        let (thick, most) = (thick as isize, (BEND * self.dot) as isize);
        let way = |a: Point, b: Point| ((b.0 - a.0).signum(), (b.1 - a.1).signum());
        let long = |a: Point, b: Point| (b.0 - a.0).abs() + (b.1 - a.1).abs();
        let round = |n: usize| match (n.checked_sub(1).map(|before| points[before]), points.get(n + 1)) {
            (Some(before), Some(&after)) => most.min(long(before, points[n]) / 2).min(long(points[n], after) / 2),
            _ => 0,
        };
        let mut fill = |x: isize, y: isize, wide: isize, high: isize| {
            let (x, y) = (x.max(0), y.max(0));
            self.canvas.fill(Rect::new(x as usize, y as usize, wide.max(0) as usize, high.max(0) as usize), colour);
        };
        for n in 0..points.len().saturating_sub(1) {
            let (a, b) = (points[n], points[n + 1]);
            let (d, from, to) = (way(a, b), round(n), round(n + 1));
            let (a, b) = ((a.0 + d.0 * from, a.1 + d.1 * from), (b.0 - d.0 * to, b.1 - d.1 * to));
            let low = (a.0.min(b.0) - thick / 2, a.1.min(b.1) - thick / 2);
            fill(low.0, low.1, (a.0 - b.0).abs() + thick, (a.1 - b.1).abs() + thick);
        }
        for n in 1..points.len().saturating_sub(1) {
            let (r, p) = (round(n), points[n]);
            if r == 0 {
                continue;
            }
            // In halves of a pixel, as the middle of an even line is between two.
            let (into, out) = (way(points[n - 1], p), way(p, points[n + 1]));
            let middle = |c: isize| 2 * (c - thick / 2) + thick;
            let corner = (into.0 - out.0, into.1 - out.1);
            let centre = (middle(p.0) - 2 * r * corner.0, middle(p.1) - 2 * r * corner.1);
            let (near, far) = ((2 * r - thick).max(0), 2 * r + thick);
            for i in 0..=r + thick {
                for j in 0..=r + thick {
                    let (x, y) = (centre.0.div_euclid(2) + corner.0 * i, centre.1.div_euclid(2) + corner.1 * j);
                    let (dx, dy) = (2 * x + 1 - centre.0, 2 * y + 1 - centre.1);
                    let away = dx * dx + dy * dy;
                    if near * near <= away && away < far * far && dx * corner.0 >= 0 && dy * corner.1 >= 0 {
                        fill(x, y, 1, 1);
                    }
                }
            }
        }
    }
}

/// Draws the whole of it into `canvas`, with text of `dot` pixels a dot and a
/// frame round `at`.
pub fn draw(canvas: &mut Canvas<'_>, space: &Space, at: Option<At>, dot: usize) {
    let (width, height) = canvas.size();
    redraw(canvas, space, at, dot, &Damage::whole(width, height));
}

/// As [`draw`], but for what is outside `damage`, which is left as it is.
/// Each of its rectangles is drawn from the ground up, so that glass never
/// lies on what was there before.
pub fn redraw(canvas: &mut Canvas<'_>, space: &Space, at: Option<At>, dot: usize, damage: &Damage) {
    let (width, height) = canvas.size();
    let places = Places::of(space, width, height, dot);
    let at = space.settle(at, &places);
    for &rect in damage.rects() {
        canvas.clip(rect);
        paint(canvas, space, at, &places);
    }
    canvas.unclip();
}

/// What is not as it was where `new` is drawn, with the person at `at`, over a
/// whole picture of `old` with the person at `was`: of `size` (width, height)
/// and with text of `dot` both times. All of it where anything lies at another
/// place. **What the drawing of a thing depends on is compared here**, and
/// what is added there is to be added here.
pub fn changed((old, was): (&Space, Option<At>), (new, at): (&Space, Option<At>), size: (usize, usize), dot: usize) -> Damage {
    let (width, height) = size;
    let places = Places::of(new, width, height, dot);
    if places != Places::of(old, width, height, dot) {
        return Damage::whole(width, height);
    }
    let dot = places.dot;
    let (was, at) = (old.settle(was, &places), new.settle(at, &places));
    let mut damage = Damage::NONE;
    let mut add = |rect: Rect| damage.add(rect.clip(width, height));

    let mut words = |before: Line, now: Line, y: usize| {
        if before.as_str() != now.as_str() {
            add(Rect::new(MARGIN * dot, y, before.len.max(now.len) * font::WIDTH * dot, font::HEIGHT * dot));
        }
    };
    words(headline(old, &places), headline(new, &places), HEADLINE * dot);
    words(footline(old, was), footline(new, at), places.foot());

    for index in 0..places.shown {
        let same = match (old.slab_at(index), new.slab_at(index)) {
            (Some(before), Some(now)) => same_slab((old, before, was), (new, now, at), index),
            _ => false,
        };
        if !same {
            add(places.slab_with_shadow(index));
        }
    }
    for (index, (before, now)) in old.programs.iter().zip(&new.programs).enumerate() {
        let (Some(before), Some(now)) = (before, now) else {
            continue;
        };
        let chosen = |program: &Program, at| at == Some(At::Program(program.number));
        if before != now || chosen(before, was) != chosen(now, at) {
            add(places.program(index));
        }
        for slab in 0..places.shown {
            let before = Thread::of(old, before, &places, (index, slab), was);
            let now = Thread::of(new, now, &places, (index, slab), at);
            if before != now {
                before.iter().chain(&now).flat_map(|thread| thread.covers(dot)).for_each(&mut add);
            }
        }
    }
    damage
}

/// Whether the slab at `index` and all that lies on it look the same in both.
fn same_slab(before: (&Space, &Slab, Option<At>), now: (&Space, &Slab, Option<At>), index: usize) -> bool {
    // How the person is at it: at the slab, or at which run's pane.
    let here = |(_, slab, at): (&Space, &Slab, Option<At>)| match at {
        Some(At::Slab(id)) if id == slab.id => Some(None),
        Some(At::Pane { slab: id, run }) if id == slab.id => Some(Some(run)),
        _ => None,
    };
    let panes = |(space, slab, _): (&Space, &Slab, Option<At>)| space.panes(slab.id).count();
    let mut both = before.0.panes(before.1.id).zip(now.0.panes(now.1.id));
    (before.1.path, here(before), panes(before)) == (now.1.path, here(now), panes(now))
        && before.1.listing == now.1.listing
        && before.0.was(before.1.id, before.2) == now.0.was(now.1.id, now.2)
        && both.all(|(one, other)| one.number == other.number && one.list(index) == other.list(index))
}

/// The line over the slabs: how many there are.
fn headline(space: &Space, places: &Places) -> Line {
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
        let _ = write!(line, " not shown");
    }
    line
}

/// The line under everything: what the person is at.
fn footline(space: &Space, at: Option<At>) -> Line {
    let mut line = Line::new();
    space.say(at, &mut line);
    line
}

/// Draws what the canvas lets through of it, the person at `at`, which is
/// shown.
fn paint(canvas: &mut Canvas<'_>, space: &Space, at: Option<At>, places: &Places) {
    let (width, height) = canvas.size();
    let dot = places.dot;
    for y in 0..height {
        canvas.fill(Rect::new(0, y, width, 1), mix(GROUND.0, GROUND.1, y, height));
    }
    let pen = &mut Pen { canvas, dot };
    let wide = width.saturating_sub(2 * MARGIN * dot);
    pen.write((MARGIN * dot, HEADLINE * dot), wide, &headline(space, places), 1);

    for index in 0..places.shown {
        if let Some(slab) = space.slab_at(index)
            && pen.canvas.sees(places.slab_with_shadow(index))
        {
            draw_slab(pen, space, slab, places, index, at);
        }
    }
    // Those of what the person is at lie over the others.
    for strong in [false, true] {
        for (index, program) in space.programs.iter().flatten().enumerate() {
            for slab in 0..places.shown {
                if let Some(thread) = Thread::of(space, program, places, (index, slab), at)
                    && thread.strong == strong
                    && thread.covers(dot).iter().any(|&rect| pen.canvas.sees(rect))
                {
                    thread.draw(pen);
                }
            }
        }
    }
    for (index, program) in space.programs.iter().flatten().enumerate() {
        if pen.canvas.sees(places.program(index)) {
            draw_program(pen, program, places.program(index), at == Some(At::Program(program.number)));
        }
    }
    pen.write((MARGIN * dot, places.foot()), wide, &footline(space, at), 1);
}

fn draw_slab(pen: &mut Pen<'_, '_>, space: &Space, slab: &Slab, places: &Places, index: usize, at: Option<At>) {
    let dot = pen.dot;
    let count = space.panes(slab.id).count();
    let stack = places.stack(index, count);
    let body = stack.body;
    if body.width == 0 || body.height == 0 {
        return;
    }
    pen.shadow(body);
    let face = (body.y + body.height).saturating_sub(SIDE * dot);
    pen.rows(body, |canvas, line| canvas.fill(line, if line.y < face { SLAB } else { SLAB_SIDE }));
    pen.outline(body, dot.div_ceil(2), SLAB_EDGE);
    let chosen = match at {
        Some(At::Pane { slab: id, run }) if id == slab.id => space.panes(id).enumerate().find(|(_, r)| r.number == run),
        _ => None,
    };
    // A lifted pane and those above it are off the slab: their edges are left,
    // where they were, and no glass.
    let was = space.was(slab.id, at);
    let lying = chosen.as_ref().filter(|_| was.is_some()).map_or(count, |(n, _)| *n);
    for n in 0..count {
        match n < lying {
            true => pen.glass(stack.sheet(n), n, count),
            false => pen.pearl(stack.sheet(n), dot, LIFTED),
        }
    }
    draw_tabs(pen, space, slab.id, &stack, chosen.map(|(n, _)| n));
    match (at, chosen) {
        (_, Some((n, _))) => pen.outline(stack.sheet(n), FRAME * dot, FOCUS),
        (Some(At::Slab(id)), _) if id == slab.id => pen.outline(body, FRAME * dot, FOCUS),
        _ => {}
    }

    let inner = stack.words();
    let (size, under) = if places.large { (2, TITLE.0 * dot) } else { (1, TITLE.1 * dot) };
    let mut title = Line::new();
    slab.path.write(&mut title, pen.columns(inner.width, size));
    if inner.height >= pen.high() {
        pen.write((inner.x, inner.y), inner.width, &title, size);
    }
    let rest = Rect { y: inner.y + under, height: inner.height.saturating_sub(under), ..inner };
    let (rest, listing) = match (chosen, was) {
        (Some((_, run)), Some(was)) => {
            let mut line = Line::new();
            let _ = write!(line, "before run {}:", run.number);
            if rest.height >= pen.high() {
                pen.write((rest.x, rest.y), rest.width, &line, 1);
            }
            let high = pen.high();
            (Rect { y: rest.y + high, height: rest.height.saturating_sub(high), ..rest }, was)
        }
        (Some((_, run)), None) => return pen.list(rest, run.list(index), false),
        (None, _) => (rest, &slab.listing),
    };
    let words = match listing {
        Listing::Waiting => "reading",
        Listing::Silent => "no answer",
        Listing::Refused => "cannot be read",
        Listing::NotKept => "no longer kept",
        Listing::WasNot => "was not there",
        Listing::There(names) if names.is_empty() => "empty",
        Listing::There(names) => return pen.list(rest, names.list(), true),
    };
    if rest.height >= pen.high() {
        let mut line = Line::new();
        let _ = write!(line, "{words}");
        pen.write((rest.x, rest.y), rest.width, &line, 1);
    }
}

/// The tabs of a slab with the runs' numbers, the newest at the right; where
/// not all fit, those up to the newest, or from the one the person is at.
struct Tabs {
    row: Rect,
    wide: usize,
    fit: usize,
    first: usize,
    dot: usize,
}

impl Tabs {
    fn of(space: &Space, slab: u64, stack: &Stack, chosen: Option<usize>, dot: usize) -> Tabs {
        let (count, most) = space.panes(slab).fold((0usize, 0), |(n, most), run| (n + 1, run.number.max(most)));
        let digits = most.checked_ilog10().unwrap_or(0) as usize + 1;
        let wide = ((digits + 1) * font::WIDTH + 4) * dot;
        let fit = stack.tabs.width / wide;
        let first = count.saturating_sub(fit).min(chosen.unwrap_or(count));
        Tabs { row: stack.tabs, wide, fit, first, dot }
    }

    /// The runs that have one, by the places of their panes.
    fn shown<'a>(&self, space: &'a Space, slab: u64) -> impl Iterator<Item = (usize, &'a super::Run)> {
        space.panes(slab).enumerate().skip(self.first).take(self.fit)
    }

    /// That of pane `n`, which has one.
    fn tab(&self, n: usize) -> Rect {
        Rect::new(self.row.x + (n - self.first) * self.wide, self.row.y, self.wide - 3 * self.dot, TAB * self.dot)
    }
}

fn draw_tabs(pen: &mut Pen<'_, '_>, space: &Space, slab: u64, stack: &Stack, chosen: Option<usize>) {
    let dot = pen.dot;
    let tabs = Tabs::of(space, slab, stack, chosen, dot);
    for (n, run) in tabs.shown(space, slab) {
        let tab = tabs.tab(n);
        pen.canvas.fill(Rect { y: tab.y + dot, height: tab.height - dot, ..tab }, GLASS.1);
        let top = Rect { height: dot, ..tab };
        pen.canvas.glaze(top, pearl((tab.x + 2 * tab.y) / dot), 250);
        if chosen == Some(n) {
            pen.canvas.fill(Rect { height: FRAME * dot, ..tab }, FOCUS);
        }
        let mut line = Line::new();
        let _ = write!(line, "{}", run.number);
        pen.write((tab.x + 3 * dot, tab.y + 2 * dot), tab.width, &line, 1);
    }
}

/// From a program's block to a slab it holds something of, in a lane of the
/// program's own, and no further than the slab's edge: thin to read, thick to
/// change. `strong` are those of what the person is at, the others faint.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Thread {
    points: [Point; 5],
    thick: usize,
    strong: bool,
}

impl Thread {
    /// Half the side of the square where it is fastened, in dots.
    const KNOT: usize = 3;

    /// That of `program`, the one at `index`, to the slab at `slab`, if it
    /// holds anything there.
    fn of(space: &Space, program: &Program, places: &Places, (index, slab): (usize, usize), at: Option<At>) -> Option<Thread> {
        let dot = places.dot;
        // A thing handed over twice, or two things in one folder, are one
        // thread: thick if any of them may be changed.
        let (how, held) = ((*program.threads.get(slab)?)?, space.slab_at(slab)?.id);
        let strong = match at {
            Some(At::Program(number)) => number == program.number,
            Some(At::Slab(id) | At::Pane { slab: id, .. }) => id == held,
            None => false,
        };
        let block = places.program(index);
        let lane = block.y.saturating_sub((GAP - 6 - index * LANE) * dot);
        let from = block.x + 14 * dot;
        let thick = if how == How::Change { 3 * dot } else { dot };
        let panes = space.panes(held).count();
        let stack = places.stack(slab, panes);
        // The sheet on top is the one that reaches furthest left.
        let end = if panes == 0 { stack.body } else { stack.sheet(panes - 1) };
        let across = places.slab(slab).x.saturating_sub((GAP - 4 - index * LANE) * dot);
        let to = (end.y + end.height).saturating_sub((ROUND + 4 + index * LANE) * dot).max(end.y);
        let points = [(from, block.y), (from, lane), (across, lane), (across, to), (end.x, to)];
        Some(Thread { points: points.map(|(x, y)| (x as isize, y as isize)), thick, strong })
    }

    fn draw(&self, pen: &mut Pen<'_, '_>) {
        let colour = if self.strong { THREAD } else { THREAD_FAINT };
        pen.path(&self.points, self.thick, colour);
        // Where it is fastened.
        let (half, end) = (Thread::KNOT * pen.dot, self.points[4]);
        let from = |c: isize| (c as usize).saturating_sub(half);
        pen.canvas.fill(Rect::new(from(end.0), from(end.1), 2 * half, 2 * half), colour);
    }

    /// What it may cover: each of its four parts, with room for the round
    /// corners and for its end.
    fn covers(&self, dot: usize) -> [Rect; 4] {
        let room = (BEND.max(Thread::KNOT) * dot + self.thick) as isize;
        core::array::from_fn(|n| {
            let (a, b) = (self.points[n], self.points[n + 1]);
            let (x, y) = ((a.0.min(b.0) - room).max(0), (a.1.min(b.1) - room).max(0));
            let (right, low) = (a.0.max(b.0) + room, a.1.max(b.1) + room);
            Rect::new(x as usize, y as usize, (right - x) as usize, (low - y) as usize)
        })
    }
}

fn draw_program(pen: &mut Pen<'_, '_>, program: &Program, block: Rect, chosen: bool) {
    let (dot, high) = (pen.dot, pen.high());
    if block.width == 0 {
        return;
    }
    pen.rows(block, |canvas, line| canvas.fill(line, PATCH));
    if chosen {
        pen.outline(block, FRAME * dot, FOCUS);
    } else {
        pen.outline(block, dot, THREAD_FAINT);
    }
    let (x, wide) = (block.x + 8 * dot, block.width.saturating_sub(16 * dot));
    let at = |n: usize| (x, block.y + 6 * dot + n * high);
    let columns = pen.columns(wide, 1);
    let mut line = Line::new();
    let _ = write!(line, "{} ", program.number);
    let room = line.room(columns);
    program.name.write(&mut line, room);
    pen.write(at(0), wide, &line, 1);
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
        pen.write(at(n + 1), wide, &line, 1);
    }
}
