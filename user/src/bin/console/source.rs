//! A picture another program draws (docs/design-ui.md 2.2): the screen
//! program's of the windows, and the shell's of the space. Its memory is the
//! other program's, which may change it or take it away at any time: it is
//! reached only by guarded copies, its header is checked by
//! `console::picture`, and nothing is decided from a pixel.

use console::bar;
use console::draw::Rect;
use console::picture::{self, Alive, HEADER, Header, READ, RECTS};
use console::pointer::ARROW_SPAN;
use console::render::{Format, Surface};
use user::mapping::Spot;
use user::{clock, delete, guarded, map};

use super::{Framebuffer, PICTURE_MOST, SPAN};

/// What is left of the frame being copied.
#[derive(Default)]
struct Work {
    rects: [Rect; RECTS],
    count: usize,
    next: usize,
    /// Lines of the rectangle `next` that are copied.
    line: usize,
}

impl Work {
    fn of(rects: &[Rect]) -> Work {
        let mut work = Work { count: rects.len().min(RECTS), ..Work::default() };
        work.rects[..work.count].copy_from_slice(&rects[..work.count]);
        work
    }

    fn is_done(&self) -> bool {
        self.next >= self.count
    }
}

/// What a turn of copying came to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do until a frame or the next look at the beat.
    Idle,
    /// More of this frame is left.
    More,
    /// The frame is on the screen.
    Done,
    /// The program does not answer, or its memory is gone: the picture is
    /// given up.
    Gone,
}

pub struct Source {
    /// Where it is mapped.
    at: Spot,
    /// Its size in its own pixels, each of which is `by` by `by` on the
    /// screen.
    width: usize,
    height: usize,
    by: usize,
    /// The capability its memory is mapped through.
    memory: Option<u64>,
    alive: Alive,
    frame: u64,
    work: Work,
    /// The copy under way is of the whole picture, and the time spent on it.
    whole: Option<u64>,
    /// Microseconds the last copy of the whole picture took.
    pub took: u64,
}

impl Source {
    pub fn new(at: Spot) -> Source {
        Source {
            at,
            width: 0,
            height: 0,
            by: 1,
            memory: None,
            alive: Alive::new(0, 0),
            frame: 0,
            work: Work::default(),
            whole: None,
            took: 0,
        }
    }

    pub fn is_there(&self) -> bool {
        self.memory.is_some()
    }

    /// Takes on the picture in the memory in `memory`, of `width` by `height`
    /// pixels: whether it did. The capability is this one's then, and the one
    /// before it is deleted.
    pub fn take(&mut self, memory: u64, width: usize, height: usize, by: usize) -> bool {
        let Some(bytes) = picture::bytes(width, height).filter(|&bytes| bytes < PICTURE_MOST) else {
            return false;
        };
        // The one before goes first: they are mapped at one address.
        self.drop_picture();
        // What is longer than the largest picture meets the page mapped
        // behind it.
        if map(memory, self.at.at(bytes)).is_err() {
            return false;
        }
        self.memory = Some(memory);
        (self.width, self.height, self.by) = (width, height, by);
        true
    }

    /// Whether its program still answers at `now`, for a picture that was not
    /// shown for a while. That the memory is there says nothing: it stays for
    /// as long as this program has it, also when the other has ended.
    pub fn answers(&self, now: u64) -> bool {
        self.header().is_some_and(|header| picture::is_recent(header.beat, now))
    }

    /// Lets the picture go, if there is one.
    pub fn drop_picture(&mut self) {
        self.rest();
        if let Some(memory) = self.memory.take() {
            // Deleting what it was mapped through takes the mapping.
            let _ = delete(memory);
        }
    }

    /// Stops the copy under way.
    pub fn rest(&mut self) {
        self.work = Work::default();
        self.whole = None;
    }

    fn header(&self) -> Option<Header> {
        self.memory?;
        let mut raw = [0; READ];
        // SAFETY: the picture is mapped there, longer than the header is
        // read, or gone, which the copy answers; `raw` is this program's own.
        unsafe { guarded::copy_in(self.at.here() as *const u8, &mut raw) }.ok()?;
        Some(Header::parse(&raw, self.width, self.height))
    }

    /// Sets up the copy of the whole picture, and watches its beat from
    /// `now`; false if there is none to read.
    pub fn begin(&mut self, now: u64) -> bool {
        let Some(header) = self.header() else {
            return false;
        };
        self.alive = Alive::new(header.beat, now);
        self.frame = header.frame;
        self.again(self.height);
        self.whole = Some(0);
        true
    }

    /// Has the first `height` lines copied again.
    pub fn again(&mut self, height: usize) {
        self.work = Work::of(&[Rect::new(0, 0, self.width, height)]);
        self.whole = None;
    }

    /// Reads the pixels from `x` of line `y` on into `pixels`: false if they
    /// are gone.
    pub fn read(&self, x: usize, y: usize, pixels: &mut [u32]) -> bool {
        // SAFETY: the pixels' bytes, of this program's own.
        let into = unsafe { core::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), pixels.len() * 4) };
        let from = self.at.here() + HEADER + (y * self.width + x) * 4;
        // SAFETY: a part of a line of the picture, which is mapped (`take`) or
        // gone, which the copy answers; `into` is not part of it.
        self.memory.is_some() && unsafe { guarded::copy_in(from as *const u8, into) }.is_ok()
    }

    /// As [`Source::read`], from pixel `x` of line `y` of the screen's part
    /// below the line, as the picture lies there: black where the enlarged
    /// one does not reach.
    pub fn read_shown(&self, x: usize, y: usize, pixels: &mut [u32]) -> bool {
        pixels.fill(0);
        let (from, line) = (x / self.by, y / self.by);
        if line >= self.height || from >= self.width {
            return self.is_there();
        }
        let mut own = [0; ARROW_SPAN];
        let count = (x % self.by + pixels.len()).div_ceil(self.by).min(self.width - from).min(own.len());
        if !self.read(from, line, &mut own[..count]) {
            return false;
        }
        for (n, pixel) in pixels.iter_mut().enumerate() {
            *pixel = own[..count].get((x + n) / self.by - from).copied().unwrap_or(0);
        }
        true
    }

    /// Copies a piece of what changed below the line of a screen `width`
    /// wide, of the picture's first `limit` lines, for at most about `most`
    /// nanoseconds.
    pub fn piece(&mut self, format: &Format, width: usize, limit: usize, most: u64) -> Step {
        let started = clock();
        if self.work.is_done() {
            let Some(header) = self.header() else {
                return Step::Gone;
            };
            if !self.alive.seen(header.beat, started) {
                return Step::Gone;
            }
            if header.frame == self.frame {
                return Step::Idle;
            }
            // The header names the newest frame's rectangles only: after a
            // frame that was missed the whole picture is copied.
            let next = header.frame == self.frame.wrapping_add(1);
            self.frame = header.frame;
            self.work = if next {
                Work::of(header.rects())
            } else {
                Work::of(&[Rect::new(0, 0, self.width, self.height)])
            };
            if self.work.is_done() {
                return Step::Idle;
            }
        }
        let mut pixels = [0u32; SPAN];
        let (by, top) = (self.by, bar::height(width));
        while !self.work.is_done() && clock().saturating_sub(started) < most {
            let rect = self.work.rects[self.work.next].clip(self.width, limit);
            let y = rect.y + self.work.line;
            if self.work.line >= rect.height {
                self.work.next += 1;
                self.work.line = 0;
                continue;
            }
            for x in (rect.x..rect.x + rect.width).step_by(SPAN / by) {
                let count = (SPAN / by).min(rect.x + rect.width - x);
                if !self.read(x, y, &mut pixels[..count]) {
                    return Step::Gone;
                }
                // Each pixel `by` times, from the last to the first, so that
                // none is written over before it is read.
                if by > 1 {
                    for n in (0..count * by).rev() {
                        pixels[n] = pixels[n / by];
                    }
                }
                for line in 0..by {
                    let at = (top + y * by + line) * format.stride + x * by;
                    Framebuffer(0).write(at, &pixels[..count * by]);
                }
            }
            self.work.line += 1;
            if self.work.line >= rect.height {
                self.work.next += 1;
                self.work.line = 0;
            }
        }
        if let Some(spent) = &mut self.whole {
            *spent += clock().saturating_sub(started);
        }
        if !self.work.is_done() {
            return Step::More;
        }
        if let Some(spent) = self.whole.take() {
            self.took = (spent / 1000).max(1);
        }
        Step::Done
    }
}
