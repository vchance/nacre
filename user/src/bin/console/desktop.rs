//! The console's side of a desktop (docs/design-ui.md 1.3 and 2.2): its line
//! at the top, and the screen program's picture below it. The picture's
//! memory is another program's, which may change it or take it away at any
//! time: it is reached only by guarded copies, its header is checked by
//! `console::picture`, and nothing is decided from a pixel.

use console::bar::{self, COLUMNS, Face};
use console::keyboard::Chord;
use console::draw::{Rect, screen_colour};
use console::picture::{self, Alive, HEADER, Header, READ, RECTS};
use console::protocol::Chunk;
use console::render::{Format, Surface};
use console::pointer;
use console::scene;
use console::window::{self, Event, Focus, MOST};
use user::gui::to_message as window_message;
use user::link::console::DESK_ORDER;
use user::{clock, delete, guarded, map, send};

use super::windows::Manager;
use super::{Framebuffer, PICTURE, SPAN};

/// The least between two pictures that are taken on.
const PICTURE_GAP: u64 = 1_000_000_000;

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
    /// The screen program does not answer, or its memory is gone: the
    /// picture is given up.
    Gone,
}

pub struct Desktop {
    format: Format,
    /// The picture's size: the console's part below the line.
    width: usize,
    area: usize,
    /// The program that has the terminal, empty for none.
    holder: Chunk,
    /// The capability the picture's memory is mapped through.
    memory: Option<u64>,
    /// When a picture was last handed in.
    taken_at: Option<u64>,
    shown: bool,
    /// It stopped answering: said in the line until it hands in a picture.
    silent: bool,
    alive: Alive,
    frame: u64,
    work: Work,
    /// The copy under way is of the whole picture, and the time spent on it.
    whole: Option<u64>,
    /// Microseconds the last copy of the whole picture took.
    pub took: u64,
    windows: Manager,
    /// The pane is to be drawn anew.
    pane_fresh: bool,
    /// Copied text is held: said in the line.
    copied: bool,
    /// Two windows that are to change places once the screen program takes
    /// the order.
    swap_asked: Option<(u32, u32)>,
}

impl Desktop {
    pub fn new(format: Format, width: usize, area: usize) -> Desktop {
        Desktop {
            format,
            width,
            area,
            holder: Chunk::default(),
            memory: None,
            taken_at: None,
            shown: false,
            silent: false,
            alive: Alive::new(0, 0),
            frame: 0,
            work: Work::default(),
            whole: None,
            took: 0,
            windows: Manager::default(),
            pane_fresh: false,
            copied: false,
            swap_asked: None,
        }
    }

    /// Whether the picture is shown, and not the text.
    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// Whether the screen shows windows, whose keys are theirs.
    pub fn is_work(&self) -> bool {
        self.shown && !self.windows.is_empty()
    }

    /// Draws the console's line.
    pub fn line(&self) {
        self.line_on(&mut Framebuffer(0));
    }

    fn line_on(&self, surface: &mut impl Surface) {
        let mut text = [0; COLUMNS];
        let focused = self.windows.focused();
        let face = match (self.shown, self.windows.is_empty()) {
            (false, _) => Face::Text,
            (true, true) => Face::Space,
            (true, false) => Face::Work,
        };
        // With no window in the picture no program has the keys. In the
        // shell's pane they go where the text face's go: to a program, if
        // one has the terminal, which the line then names.
        let terminal = !self.shown || self.is_work() && self.windows.focus() == Focus::Shell;
        let holder = match (self.shown, &focused) {
            (true, Some((_, _, name, number))) => Some((name.as_bytes(), Some(*number))),
            _ if terminal && self.is_lent() => Some((self.holder.as_bytes(), None)),
            _ => None,
        };
        let words = if self.silent {
            bar::NO_ANSWER
        } else if self.is_work() && self.windows.focus() == Focus::Nobody {
            bar::NOBODY
        } else if self.copied {
            bar::COPIED
        } else {
            ""
        };
        let len = bar::compose(face, holder, words, &mut text);
        bar::draw(&self.format, surface, self.width, &text[..len]);
    }

    /// The windows' numbers in the order of their tiles, and how many.
    pub fn numbers(&self) -> ([u32; MOST], usize) {
        self.windows.numbers()
    }

    /// Where things are, for the pointer.
    pub fn layout<'a>(&self, windows: &'a [u32]) -> pointer::Layout<'a> {
        pointer::Layout { width: self.width, area: self.area, line: bar::height(self.width), windows }
    }

    /// A press chose the window or the pane: whether another has the keys now.
    pub fn choose(&mut self, focus: Focus) -> bool {
        let chosen = self.windows.choose(focus);
        if chosen {
            self.changed();
        }
        chosen
    }

    /// Writes `event` for window `number`.
    pub fn tell(&mut self, number: u32, event: Event, spare: bool) {
        self.windows.tell(number, event, spare);
    }

    /// Two windows change places, here and then in the screen program.
    pub fn swap(&mut self, a: u32, b: u32) -> bool {
        self.swap_asked = Some((a, b));
        self.try_swap()
    }

    /// Makes the swap the person asked for, once the screen program has taken
    /// the new order, and not before: **until then this list is as the picture
    /// is**, so that a press and the keys go to what is seen. It is not waited
    /// for: the send's deadline has passed, so that it goes only if the program
    /// is waiting to receive, and is tried again at the next turn if not. A
    /// program that keeps it busy can make the swap late, and nothing else.
    /// Whether it was made now.
    fn try_swap(&mut self) -> bool {
        let Some((a, b)) = self.swap_asked else {
            return false;
        };
        let (mut numbers, count) = self.windows.numbers();
        let at = |number| numbers[..count].iter().position(|&n| n == number);
        let (Some(first), Some(second)) = (at(a), at(b)) else {
            // One of the two has gone.
            self.swap_asked = None;
            return false;
        };
        numbers.swap(first, second);
        let message = window_message(&window::Request::Order { numbers }.encode(), [None, None]);
        if send(DESK_ORDER, &message, 0).is_err() {
            return false;
        }
        self.swap_asked = None;
        self.windows.swap(a, b);
        self.changed();
        true
    }

    /// Draws `rect` of the console's part as it is with the picture shown, but
    /// for the shell's pane: for putting back what the pointer covered.
    pub fn paint(&self, rect: Rect, surface: &mut impl Surface) {
        let above = bar::height(self.width);
        if rect.y < above {
            self.line_on(surface);
        }
        let limit = above + self.copied_height();
        let mut pixels = [0u32; pointer::ARROW_SPAN];
        for y in rect.y.max(above)..(rect.y + rect.height).min(limit) {
            let count = pixels.len().min(rect.width).min(self.width.saturating_sub(rect.x));
            // SAFETY: the pixels' bytes, of this program's own.
            let into = unsafe { core::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), count * 4) };
            let from = PICTURE.here() + HEADER + ((y - above) * self.width + rect.x) * 4;
            // SAFETY: a part of a line of the picture, which is mapped (`take`)
            // or gone, which the copy answers; `into` is not part of it.
            if self.memory.is_some() && unsafe { guarded::copy_in(from as *const u8, into) }.is_ok() {
                surface.write(y * self.format.stride + rect.x, &pixels[..count]);
            }
        }
        self.frame_focus_on(surface);
    }

    /// The list of windows or the focus changed: the line says so, a window
    /// whose size changed is told, and the picture is copied whole again, so
    /// that the focus frame is where it belongs.
    fn changed(&mut self) {
        self.windows.laid_out(self.width, self.tiles());
        self.line();
        if self.shown {
            self.work = Work::of(&[Rect::new(0, 0, self.width, self.copied_height())]);
            self.whole = None;
            self.pane_fresh = true;
        }
    }

    /// The height of the part of the picture the tiles are in.
    fn tiles(&self) -> usize {
        window::tiles_height(self.width, self.area, bar::height(self.width))
    }

    /// The lines of the picture that are copied: with windows the shell's
    /// pane lies over the rest.
    fn copied_height(&self) -> usize {
        if self.windows.is_empty() { self.area } else { self.tiles() }
    }

    /// The shell's pane, while it is on the screen: its first line of pixels
    /// and its lines of text.
    pub fn pane(&self) -> Option<(usize, usize)> {
        let above = bar::height(self.width);
        let top = above + self.tiles() + window::edge(font::scale(self.width));
        self.is_work().then(|| (top, window::pane_rows(self.width, self.area)))
    }

    /// Whether the pane is to be drawn anew, once.
    pub fn take_pane_fresh(&mut self) -> bool {
        core::mem::take(&mut self.pane_fresh)
    }

    pub fn focus(&self) -> Focus {
        self.windows.focus()
    }

    pub fn set_copied(&mut self, copied: bool) {
        if self.copied != copied {
            self.copied = copied;
            self.line();
        }
    }

    /// With `asked` the window was asked for by the person at this keyboard,
    /// who has typed nothing since.
    pub fn add_window(&mut self, number: u32, focus: bool, asked: bool, name: Chunk) -> bool {
        // A new window takes the keys only while the text is shown, or when
        // it was just asked for in the shell's pane: whoever types into a
        // window keeps them, whatever the serial port starts.
        let added = self.windows.add(number, focus && (!self.shown || asked), name);
        if added {
            self.changed();
        }
        added
    }

    pub fn remove_window(&mut self, number: u32) -> bool {
        let removed = self.windows.remove(number);
        if removed {
            self.changed();
        }
        removed
    }

    pub fn attach_window(&mut self, number: u32, memory: u64, note: u64) -> bool {
        let size = self.windows.size_of(number, self.width, self.tiles());
        size.is_some_and(|size| self.windows.attach(number, memory, note, size))
    }

    /// The chord for the next window: whether the picture is to be copied.
    pub fn cycle(&mut self, chord: Chord) -> bool {
        let moved = self.windows.cycle(chord);
        if moved {
            self.changed();
        }
        moved
    }

    /// Writes `event` for the window with the keys.
    pub fn send(&mut self, event: Event) {
        self.windows.send(event);
    }

    /// Fills `rect` of the picture's part of the screen with `colour`.
    fn fill(&self, surface: &mut impl Surface, rect: Rect, colour: u32) {
        let pixels = [screen_colour(self.format.layout, colour); SPAN];
        let top = bar::height(self.width);
        for y in rect.y..rect.y + rect.height {
            for x in (rect.x..rect.x + rect.width).step_by(SPAN) {
                let count = SPAN.min(rect.x + rect.width - x);
                surface.write((top + y) * self.format.stride + x, &pixels[..count]);
            }
        }
    }

    /// Draws what says which has the keys: the frame of a window, over the
    /// one the screen program drew, and the strip over the shell's pane.
    fn frame_focus_on(&self, surface: &mut impl Surface) {
        if self.windows.is_empty() {
            return;
        }
        let scale = font::scale(self.width);
        let strip = if self.windows.focus() == Focus::Shell { scene::FOCUS } else { scene::FRAME };
        self.fill(surface, Rect::new(0, self.tiles(), self.width, window::edge(scale)), strip);
        if let Some((index, count, ..)) = self.windows.focused() {
            let tile = window::outer(self.width, self.tiles(), count, index);
            for side in scene::focus(tile, scale) {
                self.fill(surface, side, scene::FOCUS);
            }
        }
    }

    /// Whether a program has the terminal.
    pub fn is_lent(&self) -> bool {
        !self.holder.is_empty()
    }

    pub fn set_holder(&mut self, name: Chunk) {
        self.holder = name;
        self.line();
    }

    /// Takes on the picture in the memory in `memory`, of `bytes` bytes, if
    /// it is the size of the part below the line: whether it was. The
    /// capability is the desktop's then, and the one before it is deleted.
    pub fn take(&mut self, memory: u64, bytes: u64, width: u32, height: u32) -> bool {
        // Each one is unmapped and mapped with the lock held: not more often
        // than this, whatever the screen program does.
        let now = clock();
        if self.taken_at.is_some_and(|then| now.saturating_sub(then) < PICTURE_GAP) {
            return false;
        }
        let wanted = picture::bytes(self.width, self.area);
        if (width as usize, height as usize) != (self.width, self.area) || wanted != usize::try_from(bytes).ok() {
            return false;
        }
        let Some(wanted) = wanted.filter(|&wanted| wanted < super::PICTURE_MOST) else {
            return false;
        };
        self.taken_at = Some(now);
        // The one before goes first: they are mapped at one address.
        if let Some(old) = self.memory.take() {
            let _ = delete(old);
        }
        // What is longer than a picture meets the page mapped behind it.
        if map(memory, PICTURE.at(wanted)).is_err() {
            return false;
        }
        self.memory = Some(memory);
        self.silent = false;
        // The new one is copied whole, if the picture is what is shown.
        if self.shown {
            self.begin(clock());
        }
        true
    }

    fn header(&self) -> Option<Header> {
        self.memory?;
        let mut raw = [0; READ];
        // SAFETY: the picture is mapped there, longer than the header is
        // read, or gone, which the copy answers; `raw` is this program's own.
        unsafe { guarded::copy_in(PICTURE.here() as *const u8, &mut raw) }.ok()?;
        Some(Header::parse(&raw, self.width, self.area))
    }

    /// Sets up the copy of the whole picture; false if there is none to read.
    fn begin(&mut self, now: u64) -> bool {
        let Some(header) = self.header() else {
            return false;
        };
        self.alive = Alive::new(header.beat, now);
        self.frame = header.frame;
        self.work = Work::of(&[Rect::new(0, 0, self.width, self.area)]);
        self.whole = Some(0);
        self.pane_fresh = true;
        true
    }

    /// Goes from the text to the picture, if there is a program that may
    /// still answer: whether it did. The copying is the caller's to start.
    pub fn show(&mut self, now: u64) -> bool {
        if self.shown || self.silent || !self.begin(now) {
            return false;
        }
        self.shown = true;
        self.line();
        true
    }

    /// Stops showing the picture: whether it was shown. The text and the
    /// line are the caller's to draw.
    pub fn hide(&mut self) -> bool {
        self.work = Work::default();
        self.whole = None;
        core::mem::replace(&mut self.shown, false)
    }

    /// Gives the picture up.
    fn gone(&mut self) -> Step {
        if let Some(memory) = self.memory.take() {
            let _ = delete(memory);
        }
        self.silent = true;
        Step::Gone
    }

    /// Copies a piece of what changed, for at most about `most` nanoseconds.
    pub fn piece(&mut self, most: u64) -> Step {
        if !self.shown {
            return Step::Idle;
        }
        self.try_swap();
        let started = clock();
        if self.work.is_done() {
            let Some(header) = self.header() else {
                return self.gone();
            };
            if !self.alive.seen(header.beat, started) {
                return self.gone();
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
                Work::of(&[Rect::new(0, 0, self.width, self.area)])
            };
            if self.work.is_done() {
                return Step::Idle;
            }
        }
        let mut pixels = [0u32; SPAN];
        let limit = self.copied_height();
        while !self.work.is_done() && clock().saturating_sub(started) < most {
            // The shell's pane is the console's own text: nothing of the
            // picture is copied over it.
            let rect = self.work.rects[self.work.next].clip(self.width, limit);
            let y = rect.y + self.work.line;
            if self.work.line >= rect.height {
                self.work.next += 1;
                self.work.line = 0;
                continue;
            }
            for x in (rect.x..rect.x + rect.width).step_by(SPAN) {
                let count = SPAN.min(rect.x + rect.width - x);
                // SAFETY: the pixels' bytes, of this program's own.
                let into = unsafe { core::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), count * 4) };
                let from = PICTURE.here() + HEADER + (y * self.width + x) * 4;
                // SAFETY: a line of the picture, which is mapped (`take`) or
                // gone, which the copy answers; `into` is not part of it.
                if unsafe { guarded::copy_in(from as *const u8, into) }.is_err() {
                    return self.gone();
                }
                let top = bar::height(self.width);
                Framebuffer(0).write((top + y) * self.format.stride + x, &pixels[..count]);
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
        self.frame_focus_on(&mut Framebuffer(0));
        if let Some(spent) = self.whole.take() {
            self.took = (spent / 1000).max(1);
        }
        Step::Idle
    }
}
