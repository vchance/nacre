//! The console's side of a desktop (docs/design-ui.md 1.3, 2.2 and 9e): its
//! line at the top, and below it one of three faces: the console's own text,
//! the screen program's picture of the windows, or the shell's picture of the
//! space. The console alone says which, by the person's keys.

use console::bar::{self, COLUMNS, Face};
use console::keyboard::Chord;
use console::draw::{Rect, screen_colour};
use console::picture::{self, SILENT};
use console::protocol::Chunk;
use console::render::{Format, Surface};
use console::pointer;
use console::scene;
use console::window::{self, Event, Focus, MOST};
use user::gui::to_message as window_message;
use user::link::console::DESK_ORDER;
use user::{clock, send};

use super::source::{Source, Step};
use super::windows::{Events, Manager};
use super::{Framebuffer, PICTURE, SPACE, SPAN};

/// The least between two pictures that are taken on from the screen program.
const PICTURE_GAP: u64 = 1_000_000_000;

pub struct Desktop {
    format: Format,
    /// The size of what is below the line.
    width: usize,
    area: usize,
    face: Face,
    /// The program that has the terminal, empty for none.
    holder: Chunk,
    /// The screen program's picture, and when one was last handed in.
    desk: Source,
    taken_at: Option<u64>,
    /// The screen program stopped answering: said in the line until it hands
    /// in a picture.
    silent: bool,
    /// The shell's picture of the space, while that is shown.
    space: Source,
    /// The ring of the space's keys: without one the shell shows no space.
    space_keys: Option<Events>,
    /// When the space was last gone to.
    opened: u64,
    /// It came in the place of the last window, and nobody asked for it.
    after_windows: bool,
    /// When the last key went to the space, until a frame of it is on the
    /// screen, and the microseconds that took: for `stats`. A key that changes
    /// nothing is counted up to the next frame.
    pressed_at: Option<u64>,
    pub key_took: u64,
    /// Why it was left without the person's asking, until they go somewhere.
    space_says: &'static str,
    /// What is said of a command of the shell's that has worked for a while.
    busy: &'static str,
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
            face: Face::Text,
            holder: Chunk::default(),
            desk: Source::new(PICTURE),
            taken_at: None,
            silent: false,
            space: Source::new(SPACE),
            space_keys: None,
            opened: 0,
            after_windows: false,
            pressed_at: None,
            key_took: 0,
            space_says: "",
            busy: "",
            windows: Manager::default(),
            pane_fresh: false,
            copied: false,
            swap_asked: None,
        }
    }

    pub fn face(&self) -> Face {
        self.face
    }

    /// Whether a picture is shown, and not the text.
    pub fn is_shown(&self) -> bool {
        self.face != Face::Text
    }

    /// Whether the screen shows windows, whose keys are theirs.
    pub fn is_work(&self) -> bool {
        self.face == Face::Work && !self.windows.is_empty()
    }

    /// Microseconds the last copies of the whole pictures took: the screen
    /// program's and the space's.
    pub fn took(&self) -> [u64; 2] {
        [self.desk.took, self.space.took]
    }

    /// Microseconds the copy of the space's last frame took, and its pixels.
    pub fn space_frame(&self) -> [u64; 2] {
        self.space.last
    }

    /// The size of what is below the line, and how the screen keeps a colour.
    pub fn size(&self) -> window::Reply {
        window::Reply::Size {
            width: self.width as u32,
            height: self.area as u32,
            layout: self.format.layout.code() as u8,
        }
    }

    /// Draws the console's line.
    pub fn line(&self) {
        self.line_on(&mut Framebuffer(0));
    }

    fn line_on(&self, surface: &mut impl Surface) {
        let mut text = [0; COLUMNS];
        let focused = self.windows.focused().filter(|_| self.face == Face::Work);
        // Where no text is shown no program has the keys but through its
        // window. In the shell's pane they go where the text face's go: to a
        // program, if one has the terminal, which the line then names.
        let terminal = self.face == Face::Text || self.is_work() && self.windows.focus() == Focus::Shell;
        let lent = terminal && self.is_lent();
        let holder = match &focused {
            Some((_, _, name, number)) => Some((name.as_bytes(), Some(*number))),
            None if lent => Some((self.holder.as_bytes(), None)),
            None => None,
        };
        let words = if !self.space_says.is_empty() {
            self.space_says
        } else if self.silent {
            bar::NO_ANSWER
        } else if self.is_work() && self.windows.focus() == Focus::Nobody {
            bar::NOBODY
        } else if !self.busy.is_empty() {
            self.busy
        } else if self.copied {
            bar::COPIED
        } else {
            ""
        };
        let keys = bar::keys(self.face, self.may_work(), self.space_keys.is_some(), lent);
        let len = bar::compose(self.face, holder, words, keys, bar::columns(self.width), &mut text);
        bar::draw(&self.format, surface, self.width, &text[..len]);
    }

    /// Whether there are windows to go to, on a picture that answers.
    fn may_work(&self) -> bool {
        !self.windows.is_empty() && !self.silent && self.desk.is_there()
    }

    /// The Nacre key: from the text to the windows, or to the space if there
    /// are none; from the windows to the space; from the space to the windows,
    /// or to the text. Whether the face is another now; the copying, and the
    /// text's drawing, are the caller's to start.
    pub fn turn(&mut self, now: u64) -> bool {
        let before = self.face;
        self.look_again(now);
        let next = self.next();
        if next != before && !self.go(next, now) && next == Face::Work {
            // The screen program ended, hung or was held up while its picture
            // was not shown, which is seen only now: the key goes on to where
            // it leads without it. The picture stays, for the next key: that
            // of a program that ended too, as nothing here tells the two
            // apart, and until another is handed in.
            self.silent = true;
            let next = self.next();
            if next == before || !self.go(next, now) {
                self.line();
            }
        }
        self.face != before
    }

    /// A screen program that did not answer, and whose picture is still here,
    /// may do so again by `now`: then there are windows to go to.
    fn look_again(&mut self, now: u64) {
        if self.silent && self.desk.answers(now) {
            self.silent = false;
            self.line();
        }
    }

    fn next(&self) -> Face {
        match self.face {
            Face::Text | Face::Space if self.may_work() => Face::Work,
            Face::Text | Face::Work if self.space_keys.is_some() => Face::Space,
            Face::Space => Face::Text,
            as_it_is => as_it_is,
        }
    }

    /// Goes to `face`: false if there is no picture to show there.
    fn go(&mut self, face: Face, now: u64) -> bool {
        self.space_says = "";
        self.after_windows = false;
        if face == Face::Work && !(self.desk.answers(now) && self.desk.begin(now)) {
            self.line();
            return false;
        }
        if face != Face::Work {
            self.desk.rest();
        }
        if self.face == Face::Space && face != Face::Space {
            self.space.drop_picture();
            self.space_event(Event::Seen { shown: false });
        }
        self.face = face;
        if face == Face::Work {
            self.pane_fresh = true;
        }
        if face == Face::Space {
            self.opened = now;
            self.space_event(Event::Seen { shown: true });
            // The shell may have no ring now: it then hands in a new one.
            if let Some(events) = &self.space_keys {
                events.wake();
            }
        }
        self.line();
        true
    }

    /// Goes to the text: whether it was not shown. The text is the caller's to
    /// draw.
    pub fn hide(&mut self) -> bool {
        self.face != Face::Text && self.go(Face::Text, clock())
    }

    /// Takes on the ring of the space's keys: the first says that the shell
    /// can show the space, and while that is shown each new one takes the
    /// place of the one before, as the shell has a ring only then. The
    /// capabilities are the desktop's if it answers true.
    pub fn attach_space(&mut self, memory: u64, note: u64) -> bool {
        let first = self.space_keys.is_none();
        if !first && self.face != Face::Space {
            return false;
        }
        if let Some(before) = self.space_keys.take() {
            before.give_up();
        }
        self.space_keys = Events::open(memory, note, Events::SPACE);
        if first {
            self.line();
        } else {
            self.space_event(Event::Seen { shown: true });
        }
        self.space_keys.is_some()
    }

    /// Writes `event` for the shell's drawing of the space.
    pub fn space_event(&mut self, event: Event) {
        self.pressed_at = matches!(event, Event::Key { .. } | Event::Pointer { .. }).then(clock);
        if let Some(events) = &mut self.space_keys {
            events.send(event);
        }
    }

    /// Takes on the shell's picture of the space, if that is shown and the
    /// size is the area's divided by a whole number no larger than the font's.
    pub fn take_space(&mut self, memory: u64, width: u32, height: u32) -> bool {
        let size = (width as usize, height as usize);
        let by = (1..=font::scale(self.width)).find(|by| size == (self.width / by, self.area / by));
        let Some(by) = by.filter(|_| self.face == Face::Space) else {
            return false;
        };
        if !self.space.take(memory, size.0, size.1, by) {
            return false;
        }
        // What the division leaves over at the right and at the foot.
        let (wide, high) = (size.0 * by, size.1 * by);
        let surface = &mut Framebuffer(0);
        self.fill(surface, Rect::new(wide, 0, self.width - wide, self.area), 0);
        self.fill(surface, Rect::new(0, high, wide, self.area - high), 0);
        // The capability is the picture's from here on: where the memory is
        // gone again already, the copier finds that, and lets it go.
        self.space.begin(clock());
        true
    }

    /// Whether the space is the face and its picture is still to come: what is
    /// on the screen is the face before.
    pub fn awaits_space(&self) -> bool {
        self.face == Face::Space && !self.space.is_there()
    }

    /// The shell has no memory for a picture of the space: whether the face
    /// was left for it, and the text is to be drawn.
    pub fn no_space(&mut self) -> bool {
        self.leave_space(bar::NO_MEMORY)
    }

    /// Where the space came in the last window's place, the screen program's
    /// still picture takes its own: the person did not ask for the text, and
    /// what they are still typing would be a command there.
    fn leave_space(&mut self, why: &'static str) -> bool {
        if self.face != Face::Space {
            return false;
        }
        let text = !(self.after_windows && self.go(Face::Work, clock()));
        if text {
            self.go(Face::Text, clock());
        }
        self.space_says = why;
        self.line();
        text
    }

    /// What is said of a command of the shell's that works, empty for none.
    pub fn set_busy(&mut self, busy: &'static str) {
        if self.busy != busy {
            self.busy = busy;
            self.line();
        }
    }

    /// The windows' numbers in the order of their tiles, and how many.
    pub fn numbers(&self) -> ([u32; MOST], usize) {
        self.windows.numbers()
    }

    /// Where things are, for the pointer.
    pub fn layout<'a>(&self, windows: &'a [u32]) -> pointer::Layout<'a> {
        let space = self.face == Face::Space;
        pointer::Layout { width: self.width, area: self.area, line: bar::height(self.width), windows, space }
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
        let made = self.windows.swap_when_taken(&mut self.swap_asked, |numbers| {
            let message = window_message(&window::Request::Order { numbers }.encode(), [None, None]);
            send(DESK_ORDER, &message, 0).is_ok()
        });
        if made {
            self.changed();
        }
        made
    }

    /// Draws `rect` of the console's part as it is with the windows shown, but
    /// for the shell's pane: for putting back what the pointer covered.
    pub fn paint(&self, rect: Rect, surface: &mut impl Surface) {
        let above = bar::height(self.width);
        if rect.y < above {
            self.line_on(surface);
        }
        let (shown, limit) = match self.face {
            Face::Space => (&self.space, above + self.area),
            _ => (&self.desk, above + self.copied_height()),
        };
        let mut pixels = [0u32; pointer::ARROW_SPAN];
        for y in rect.y.max(above)..(rect.y + rect.height).min(limit) {
            let count = pixels.len().min(rect.width).min(self.width.saturating_sub(rect.x));
            if shown.read_shown(rect.x, y - above, &mut pixels[..count]) {
                surface.write(y * self.format.stride + rect.x, &pixels[..count]);
            }
        }
        if self.face == Face::Work {
            self.frame_focus_on(surface);
        }
    }

    /// The list of windows or the focus changed: the line says so, a window
    /// whose size changed is told, and the picture is copied whole again, so
    /// that the focus frame is where it belongs.
    fn changed(&mut self) {
        self.windows.laid_out(self.width, self.tiles());
        self.line();
        if self.face == Face::Work {
            self.desk.again(self.copied_height());
            self.pane_fresh = true;
        }
    }

    /// The height of the part of the picture the tiles are in.
    fn tiles(&self) -> usize {
        window::tiles_height(self.width, self.area, bar::height(self.width))
    }

    /// The lines of the screen program's picture that are copied: with
    /// windows the shell's pane lies over the rest.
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
        // A new window takes the keys only while the windows are not shown, or
        // when it was just asked for in the shell's pane: whoever types into a
        // window keeps them, whatever the serial port starts.
        let added = self.windows.add(number, focus && (self.face != Face::Work || asked), name);
        if added {
            self.changed();
        }
        added
    }

    pub fn remove_window(&mut self, number: u32) -> bool {
        let removed = self.windows.remove(number);
        if removed {
            self.changed();
            // The last one: the space comes in the windows' place, and not the
            // text, where what the person is still typing would be a command.
            if self.windows.is_empty() && self.face == Face::Work && self.space_keys.is_some() {
                self.go(Face::Space, clock());
                self.after_windows = true;
            }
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

    /// Takes on the screen program's picture in the memory in `memory`, of
    /// `bytes` bytes, if it is the size of the part below the line: whether it
    /// was. The capability is the desktop's then.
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
        self.taken_at = Some(now);
        if !self.desk.take(memory, self.width, self.area, 1) {
            return false;
        }
        self.silent = false;
        // The new one is copied whole, if it is what is shown.
        if self.face == Face::Work {
            self.desk.begin(now);
            self.pane_fresh = true;
        }
        self.line();
        true
    }

    /// Copies a piece of what changed in the picture that is shown, for at
    /// most about `most` nanoseconds. After [`Step::Gone`] the text is shown
    /// and is the caller's to draw.
    pub fn piece(&mut self, most: u64) -> Step {
        match self.face {
            Face::Text => Step::Idle,
            Face::Space => {
                self.look_again(clock());
                let step = if self.space.is_there() {
                    self.space.piece(&self.format, self.width, self.area, most)
                } else if clock().saturating_sub(self.opened) < SILENT {
                    Step::Idle
                } else {
                    Step::Gone
                };
                if step == Step::Done
                    && let Some(pressed) = self.pressed_at.take()
                {
                    self.key_took = (clock().saturating_sub(pressed) / 1000).max(1);
                }
                if step == Step::Gone && !self.leave_space(bar::NO_SPACE) {
                    return Step::More;
                }
                step
            }
            Face::Work => {
                self.try_swap();
                // The shell's pane is the console's own text: nothing of the
                // picture is copied over it.
                let step = self.desk.piece(&self.format, self.width, self.copied_height(), most);
                match step {
                    Step::Done => self.frame_focus_on(&mut Framebuffer(0)),
                    Step::Gone => {
                        self.desk.drop_picture();
                        self.silent = true;
                        self.go(Face::Text, clock());
                    }
                    Step::Idle | Step::More => {}
                }
                step
            }
        }
    }
}
