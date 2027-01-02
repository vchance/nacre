//! What the console reads of the screen program's picture (docs/design-ui.md
//! 2.2): the memory it shares, its header, the changed rectangles, and
//! whether it still answers. Nothing of that memory is trusted: every number
//! is brought inside the screen before it is used, and nothing is decided from
//! a pixel.
//!
//! The memory is one page of header and then the pixels, `width` by `height`
//! of four bytes, a line after another:
//!
//! | offset | what |
//! |---|---|
//! | 0 | the beat, 8 bytes: the clock's time, written again and again while the program is alive |
//! | 8 | the frame, 8 bytes: counted up when a frame is ready |
//! | 16 | rectangles changed since the last frame, 4 bytes |
//! | 20 | nothing, 4 bytes |
//! | 24 | that many rectangles: x, y, width, height, 4 bytes each |

use crate::draw::Rect;

/// The bytes of the header's page.
pub const HEADER: usize = 4096;
/// The most rectangles a frame names; more mean the whole picture.
pub const RECTS: usize = 32;
/// What of the header is read.
pub const READ: usize = 24 + RECTS * 16;
pub const BEAT_AT: usize = 0;
pub const FRAME_AT: usize = 8;
pub const COUNT_AT: usize = 16;
pub const RECTS_AT: usize = 24;
/// The widest and highest picture, as the screen can be (5120 by 2880).
pub const MOST: usize = 8192;
/// A program whose beat has stood this long does not answer.
pub const SILENT: u64 = 2_000_000_000;

/// The bytes of the memory of a picture of `width` by `height`, in whole
/// pages; `None` for none or one too large.
pub const fn bytes(width: usize, height: usize) -> Option<usize> {
    if width == 0 || height == 0 || width > MOST || height > MOST {
        return None;
    }
    Some(HEADER + (width * height * 4).next_multiple_of(4096))
}

/// What changed of a picture: at most [`RECTS`] rectangles that hold all of it,
/// and more where they do not suffice. Kept small, as the console puts its
/// state together on a stack of a few pages: no picture is larger than
/// [`MOST`], which 16 bits hold.
#[derive(Clone, Copy, Debug)]
pub struct Damage {
    /// x, y, width and height of each.
    rects: [[u16; 4]; RECTS],
    count: usize,
}

const _: () = assert!(MOST <= u16::MAX as usize);

fn area(rect: Rect) -> usize {
    rect.width.saturating_mul(rect.height)
}

impl Damage {
    pub const NONE: Damage = Damage { rects: [[0; 4]; RECTS], count: 0 };

    /// A whole picture of that size.
    pub fn whole(width: usize, height: usize) -> Damage {
        let mut damage = Damage::NONE;
        damage.add(Rect::new(0, 0, width, height));
        damage
    }

    pub fn is_none(&self) -> bool {
        self.count == 0
    }

    /// How many rectangles there are.
    pub const fn count(&self) -> usize {
        self.count
    }

    /// The one at `n`, if there are so many.
    pub fn rect(&self, n: usize) -> Option<Rect> {
        let [x, y, width, height] = self.rects[..self.count].get(n)?.map(usize::from);
        Some(Rect::new(x, y, width, height))
    }

    pub fn rects(&self) -> impl Iterator<Item = Rect> {
        (0..self.count).filter_map(|n| self.rect(n))
    }

    /// The pixels of them all, one in two of them twice.
    pub fn pixels(&self) -> usize {
        self.rects().fold(0, |all: usize, rect| all.saturating_add(area(rect)))
    }

    /// `rect` changed too. Two are made one that holds both where that is no
    /// more to copy, and where there is no room for another the two that cost
    /// least that way. What is past [`MOST`] is in no picture, and left out.
    pub fn add(&mut self, rect: Rect) {
        let mut rect = rect.clip(MOST, MOST);
        if area(rect) == 0 {
            return;
        }
        loop {
            let more = |one: Rect| area(one.union(rect)).saturating_sub(area(one).saturating_add(area(rect)));
            let Some((n, cost)) = self.rects().map(more).enumerate().min_by_key(|(_, cost)| *cost) else {
                break;
            };
            if cost != 0 && self.count < RECTS {
                break;
            }
            rect = self.rect(n).map_or(rect, |one| one.union(rect));
            self.count -= 1;
            self.rects[n] = self.rects[self.count];
        }
        self.rects[self.count] = [rect.x, rect.y, rect.width, rect.height].map(|n| n as u16);
        self.count += 1;
    }

    /// Takes in what `header` says of a picture of `width` by `height` whose
    /// frame `seen` was the last one looked at. It names what the newest frame
    /// changed only: where one between was missed, all of it may have.
    pub fn follow(&mut self, header: &Header, seen: u64, width: usize, height: usize) {
        if header.frame == seen.wrapping_add(1) {
            header.rects().iter().for_each(|&rect| self.add(rect));
        } else if header.frame != seen {
            *self = Damage::whole(width, height);
        }
    }
}

/// Whether the frame and the number of rectangles are in `again` as they were
/// in `raw`, read before it: if not, the rectangles in `raw` may be of two
/// frames. This holds for a program that, before it writes rectangles, writes
/// a number of them that is more than [`RECTS`], and after them the right one
/// and then the frame.
pub fn is_settled(raw: &[u8; READ], again: &[u8; RECTS_AT]) -> bool {
    raw[FRAME_AT..COUNT_AT + 4] == again[FRAME_AT..COUNT_AT + 4]
}

/// What one look at the header says.
#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub beat: u64,
    pub frame: u64,
    count: usize,
    rects: [Rect; RECTS],
}

fn word(raw: &[u8; READ], at: usize) -> usize {
    let mut four = [0; 4];
    four.copy_from_slice(&raw[at..at + 4]);
    u32::from_le_bytes(four) as usize
}

fn long(raw: &[u8; READ], at: usize) -> u64 {
    let mut eight = [0; 8];
    eight.copy_from_slice(&raw[at..at + 8]);
    u64::from_le_bytes(eight)
}

impl Header {
    /// Reads `raw`, the first [`READ`] bytes, for a picture of `width` by
    /// `height`: every rectangle is brought inside it, empty ones are left
    /// out, and more than [`RECTS`] of them, or rectangles that cover as much
    /// as the picture between them, are the whole picture. So at most one
    /// picture's pixels are copied for a frame, whatever is claimed.
    pub fn parse(raw: &[u8; READ], width: usize, height: usize) -> Header {
        let mut header = Header {
            beat: long(raw, BEAT_AT),
            frame: long(raw, FRAME_AT),
            count: 0,
            rects: [Rect::default(); RECTS],
        };
        let claimed = word(raw, COUNT_AT);
        let mut area = 0usize;
        for n in 0..claimed.min(RECTS) {
            let at = RECTS_AT + n * 16;
            let rect = Rect::new(word(raw, at), word(raw, at + 4), word(raw, at + 8), word(raw, at + 12))
                .clip(width, height);
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            area = area.saturating_add(rect.width * rect.height);
            header.rects[header.count] = rect;
            header.count += 1;
        }
        if claimed > RECTS || (area != 0 && area >= width.saturating_mul(height)) {
            header.rects[0] = Rect::new(0, 0, width, height);
            header.count = 1;
        }
        header
    }

    /// The rectangles that changed, each inside the picture and not empty.
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.count]
    }
}

/// Whether the program of a picture that was not being looked at answered
/// lately, by the time its beat says. A program can only say so of itself, and
/// one that writes a time to come is found out by [`Alive`] once it is shown.
pub fn is_recent(beat: u64, now: u64) -> bool {
    now.saturating_sub(beat) < SILENT
}

/// Whether the program still answers: its beat, as it was last seen to move.
#[derive(Clone, Copy, Debug)]
pub struct Alive {
    beat: u64,
    since: u64,
}

impl Alive {
    /// Watched from `now`, when its beat was `beat`.
    pub fn new(beat: u64, now: u64) -> Alive {
        Alive { beat, since: now }
    }

    /// The beat is `beat` at `now`: false once it has stood for [`SILENT`].
    pub fn seen(&mut self, beat: u64, now: u64) -> bool {
        if beat != self.beat {
            *self = Alive::new(beat, now);
            return true;
        }
        now.saturating_sub(self.since) < SILENT
    }
}
