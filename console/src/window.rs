//! Windows (docs/design-ui.md 2.3 and 2.4): what a program, the shell, the
//! console and the screen program say to each other about them, the ring of
//! events the console writes into a program's page, the list of windows and
//! where each one lies. Pure: the console and the screen program both keep the
//! list and both work out the same places from it, and neither asks the other.
//!
//! | operation | request words | caps | reply words |
//! |---|---|---|---|
//! | 1 add | number \| name's length << 32 \| focus << 40, 24 bytes of a name | 0 | |
//! | 2 remove | number | 0 | |
//! | 3 ring | [`PAGE`] | 2: the page, a notification | |
//! | 4 size | | 0 | width \| height << 32 |
//! | 5 picture | width \| height << 32 | 2: the pixels, a notification | |
//! | 6 show | x \| y << 32, width \| height << 32 | 0 | |
//! | 7 bare | | 0 | |
//! | 13 space | width \| height << 32 | 1: a picture (`crate::picture`) | |
//!
//! Who may ask what is [`gate`]'s to say.

use core::sync::atomic::{AtomicU32, Ordering::SeqCst};

use crate::draw::Rect;
use crate::protocol::{Chunk, DATA, Message, SESSION, WINDOW_BADGE};
use crate::stream::{HEAD, Lost, Shared, TAIL};

/// The top half of every label: "WI".
pub const PROTOCOL: u64 = 0x5749;
/// Set in the operation byte of a reply.
const REPLY: u64 = 0x80;
/// The most windows there are at once.
pub const MOST: usize = 8;
/// The bytes of the page of a window's events.
pub const PAGE: usize = 4096;
/// The widest and highest picture of a window.
pub const SIDE: usize = 8192;

/// The badge of the capabilities of window `number`: one at the console and
/// one at the screen program.
pub const fn badge(number: u32) -> u64 {
    WINDOW_BADGE | SESSION << 32 | number as u64
}

/// The window whose badge this is.
pub fn number_of(badge: u64) -> Option<u32> {
    (badge >> 32 == (WINDOW_BADGE | SESSION << 32) >> 32).then_some(badge as u32)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// The shell's: there is a window `number`, called `name`; with `focus`
    /// it takes the keys.
    Add { number: u32, focus: bool, name: Chunk },
    /// The window is gone: the shell's, or the window's own.
    Remove { number: u32 },
    /// The page the console writes the window's events into, and the
    /// notification it then signals.
    Ring,
    /// The size of what the window shows.
    Size,
    /// The pixels of the window, `width` by `height`, and the notification
    /// that says a change is on the screen.
    Picture { width: u32, height: u32 },
    /// A part of the picture changed.
    Show(Rect),
    /// The picture is let go of, before another is made: its memory is then
    /// the program's alone.
    Bare,
    /// The shell's, to `term`: show the text program of window `number` in
    /// it. The two capabilities are the window's, at the screen program and
    /// at the console.
    Open { number: u32 },
    /// The shell's, to `term`: the program of window `number` has ended. The
    /// answer is `Done` once `term` no longer shows it, and the shell may then
    /// take it off the screen; until then the shell asks again.
    Ended { number: u32 },
    /// The shell's, to the console: was the last line typed into the shell's
    /// pane among the windows?
    Where,
    /// A window's answer to a copy it was asked for: the first `len` bytes of
    /// the memory are the text.
    Copied { len: u32 },
    /// The console's, to the screen program: the order of the tiles, after the
    /// person dragged one window onto another. The numbers, then zeros. It is
    /// sent, not called: nothing answers it.
    Order { numbers: [u32; MOST] },
    /// The shell's, to the console: the memory of its picture of the space
    /// (docs/design-ui.md 9e), laid out as `crate::picture` says, `width` by
    /// `height` pixels. The console enlarges it by a whole number.
    Space { width: u32, height: u32 },
    /// The shell's, to the console: that picture has another frame, which its
    /// header tells of.
    Drawn,
    /// The shell's, to the console: the person chose something to do in the
    /// space. The text is to be shown and the shell's waiting prompt ended
    /// with an empty line; refused where no prompt of the shell's own waits
    /// with nothing typed on it (docs/design-ui.md 9f).
    Act,
}

/// The badge of the capability the console is given to the screen program,
/// which may send [`Request::Order`] and nothing else.
pub const ORDER_BADGE: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Done,
    /// The size of the window's content, and how the screen keeps a colour
    /// (`font::Layout::code`), which the picture has to be made in.
    Size { width: u32, height: u32, layout: u8 },
    Refused,
    /// `Done`, for a window added while the screen shows the text: the person
    /// does not see it, and the shell says how to get to it.
    Unseen,
}

fn label(op: u64, error: u64) -> u64 {
    PROTOCOL << 16 | error << 8 | op
}

fn pair(low: usize, high: usize) -> u64 {
    (low as u64 & 0xffff_ffff) | (high as u64) << 32
}

impl Request {
    /// How many capabilities it carries.
    pub fn caps(&self) -> u8 {
        match self {
            Request::Ring | Request::Picture { .. } | Request::Open { .. } => 2,
            Request::Copied { .. } | Request::Space { .. } => 1,
            _ => 0,
        }
    }

    pub fn encode(&self) -> Message {
        let mut words = [0; 4];
        let op = match *self {
            Request::Add { number, focus, name } => {
                words[0] = u64::from(number) | (name.len() as u64) << 32 | u64::from(focus) << 40;
                name.encode(&mut words);
                1
            }
            Request::Remove { number } => {
                words[0] = u64::from(number);
                2
            }
            Request::Ring => {
                words[0] = PAGE as u64;
                3
            }
            Request::Size => 4,
            Request::Picture { width, height } => {
                words[0] = pair(width as usize, height as usize);
                5
            }
            Request::Show(r) => {
                words[0] = pair(r.x, r.y);
                words[1] = pair(r.width, r.height);
                6
            }
            Request::Bare => 7,
            Request::Open { number } => {
                words[0] = u64::from(number);
                8
            }
            Request::Ended { number } => {
                words[0] = u64::from(number);
                9
            }
            Request::Where => 10,
            Request::Copied { len } => {
                words[0] = u64::from(len);
                11
            }
            Request::Order { numbers } => {
                for (word, two) in words.iter_mut().zip(numbers.chunks(2)) {
                    *word = pair(two[0] as usize, two[1] as usize);
                }
                12
            }
            Request::Space { width, height } => {
                words[0] = pair(width as usize, height as usize);
                13
            }
            Request::Drawn => 14,
            Request::Act => 15,
        };
        Message { info: label(op, 0), words, caps: self.caps() }
    }

    pub fn decode(message: &Message) -> Option<Request> {
        let tag = message.info & abi::info::LABEL;
        if tag >> 16 != PROTOCOL || tag >> 8 & 0xff != 0 {
            return None;
        }
        let w = &message.words;
        let low = |v: u64| v as u32;
        let high = |v: u64| (v >> 32) as u32;
        let request = match tag & 0xff {
            1 if w[0] >> 41 == 0 => {
                let len = w[0] >> 32 & 0xff;
                if len > DATA as u64 {
                    return None;
                }
                let name = Chunk::decode(len, w).ok()?;
                Request::Add { number: low(w[0]), focus: w[0] >> 40 & 1 != 0, name }
            }
            2 if high(w[0]) == 0 && w[1..] == [0; 3] => Request::Remove { number: low(w[0]) },
            3 if *w == [PAGE as u64, 0, 0, 0] => Request::Ring,
            4 if *w == [0; 4] => Request::Size,
            5 if w[1..] == [0; 3] => Request::Picture { width: low(w[0]), height: high(w[0]) },
            6 if w[2..] == [0; 2] => {
                let r = Rect::new(low(w[0]) as usize, high(w[0]) as usize, low(w[1]) as usize, high(w[1]) as usize);
                Request::Show(r)
            }
            7 if *w == [0; 4] => Request::Bare,
            op @ (8 | 9 | 11) if high(w[0]) == 0 && w[1..] == [0; 3] => {
                let value = low(w[0]);
                match op {
                    8 => Request::Open { number: value },
                    9 => Request::Ended { number: value },
                    _ => Request::Copied { len: value },
                }
            }
            10 if *w == [0; 4] => Request::Where,
            12 => {
                let numbers = core::array::from_fn(|n| (w[n / 2] >> (32 * (n % 2))) as u32);
                // Nothing after the first 0.
                let mut ended = false;
                for &number in &numbers {
                    if ended && number != 0 {
                        return None;
                    }
                    ended |= number == 0;
                }
                Request::Order { numbers }
            }
            13 if w[1..] == [0; 3] => Request::Space { width: low(w[0]), height: high(w[0]) },
            14 if *w == [0; 4] => Request::Drawn,
            15 if *w == [0; 4] => Request::Act,
            _ => return None,
        };
        (message.caps == request.caps()).then_some(request)
    }
}

impl Reply {
    pub fn encode(&self) -> Message {
        let mut words = [0; 4];
        let error = match *self {
            Reply::Done => 0,
            Reply::Size { width, height, layout } => {
                words[0] = pair(width as usize, height as usize);
                words[1] = u64::from(layout);
                0
            }
            Reply::Refused => 1,
            Reply::Unseen => 0,
        };
        let op = match self {
            Reply::Size { .. } => 4,
            Reply::Unseen => 2,
            _ => 0,
        };
        Message { info: label(REPLY | op, error), words, caps: 0 }
    }

    pub fn decode(message: &Message) -> Option<Reply> {
        let tag = message.info & abi::info::LABEL;
        if tag >> 16 != PROTOCOL || tag & REPLY == 0 || message.caps != 0 {
            return None;
        }
        match (tag >> 8 & 0xff, tag & 0x7f) {
            (1, _) => Some(Reply::Refused),
            (0, 0) => Some(Reply::Done),
            (0, 2) => Some(Reply::Unseen),
            (0, 4) => Some(Reply::Size {
                width: message.words[0] as u32,
                height: (message.words[0] >> 32) as u32,
                layout: message.words[1] as u8,
            }),
            _ => None,
        }
    }
}

/// What the console keeps of the person's last line, to say whether what it
/// starts was asked for in the shell's pane, and may take the keys.
#[derive(Clone, Copy, Debug, Default)]
pub struct LastLine {
    from_pane: bool,
    acted: bool,
}

impl LastLine {
    pub const fn new() -> LastLine {
        LastLine { from_pane: false, acted: false }
    }

    /// A byte of input from either end. `keyboard`: typed on the screen's
    /// keyboard; `in_pane`: into the shell's pane. Both line ends end a line,
    /// as the line discipline has it.
    pub fn typed(&mut self, byte: u8, keyboard: bool, in_pane: bool) {
        if byte == b'\r' || byte == b'\n' {
            *self = LastLine { from_pane: keyboard && in_pane, acted: false };
        } else if keyboard {
            self.acted = true;
        }
    }

    /// The person did something else at the keyboard: a chord, a key for a
    /// window.
    pub fn acted(&mut self) {
        self.acted = true;
    }

    /// Whether the last line was typed in the shell's pane.
    pub fn from_pane(&self) -> bool {
        self.from_pane
    }

    /// Whether a window that appears now was just asked for there, with
    /// nothing done at the keyboard since: then it may take the keys.
    pub fn asks(&self) -> bool {
        self.from_pane && !self.acted
    }
}

/// Which of the servers is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Server {
    Console,
    Desk,
    Term,
}

/// The request, if `badge` may make it of `server`:
///
/// - the shell, with no badge: add and remove; ask the console where the last
///   line was typed; have `term` open a window or say its program ended; and,
///   at the console, for the space: hand over the ring of its keys, ask the
///   size, hand over its picture, say with [`Request::Bare`] that there is
///   no memory for one, or have its prompt ended for what was chosen there;
/// - a window's badge, at the console: hand over its ring, and answer a copy;
/// - a window's badge, at the screen program: ask its size, hand over its
///   picture, say what of it changed, and let it go;
/// - [`ORDER_BADGE`], the console's, at the screen program: the order of the
///   tiles;
/// - every other badge: nothing. (A text program's badge at `term` is its
///   window's number, and speaks the console's protocol, not this one.)
///
/// **Only the shell changes the list of windows.** The console and the screen
/// program each keep one and work the places out from it: a window that could
/// take itself out of one alone would have another's picture shown where its
/// own keys still go. A program's window goes when the program ends.
pub fn gate(server: Server, badge: u64, message: &Message) -> Option<Request> {
    let request = Request::decode(message)?;
    let allowed = match (request, number_of(badge)) {
        (Request::Add { .. } | Request::Remove { .. }, None) => badge == 0 && server != Server::Term,
        (
            Request::Where
            | Request::Ring
            | Request::Size
            | Request::Bare
            | Request::Space { .. }
            | Request::Drawn
            | Request::Act,
            None,
        ) => badge == 0 && server == Server::Console,
        (Request::Open { .. } | Request::Ended { .. }, None) => badge == 0 && server == Server::Term,
        (Request::Ring | Request::Copied { .. }, Some(_)) => server == Server::Console,
        (Request::Size | Request::Picture { .. } | Request::Show(_) | Request::Bare, Some(_)) => {
            server == Server::Desk
        }
        (Request::Order { .. }, None) => badge == ORDER_BADGE && server == Server::Desk,
        _ => false,
    };
    allowed.then_some(request)
}

/// A window of the list.
#[derive(Clone, Copy, Debug)]
pub struct Window<T> {
    pub number: u32,
    pub name: Chunk,
    pub own: T,
}

/// The windows, in the order they came. The console and the screen program
/// each keep one and hear of the same windows in the same order.
#[derive(Clone, Debug)]
pub struct Windows<T> {
    list: [Option<Window<T>>; MOST],
    count: usize,
}

impl<T> Default for Windows<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Windows<T> {
    pub const fn new() -> Self {
        Windows { list: [const { None }; MOST], count: 0 }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// False if there is no room, or the number is there already.
    pub fn add(&mut self, number: u32, name: Chunk, own: T) -> bool {
        if self.count == MOST || self.index_of(number).is_some() {
            return false;
        }
        self.list[self.count] = Some(Window { number, name, own });
        self.count += 1;
        true
    }

    /// Takes the window out; the ones after it move up.
    pub fn remove(&mut self, number: u32) -> Option<Window<T>> {
        let at = self.index_of(number)?;
        let gone = self.list[at].take();
        self.list[at..self.count].rotate_left(1);
        self.count -= 1;
        gone
    }

    /// The two windows change places: false unless both are there.
    pub fn swap(&mut self, a: u32, b: u32) -> bool {
        let (Some(a), Some(b)) = (self.index_of(a), self.index_of(b)) else {
            return false;
        };
        self.list.swap(a, b);
        a != b
    }

    /// Makes the swap `asked` for, once `taken` has had the new order and
    /// says so, and not before: **the console's list is then never other than
    /// the screen program's**, whose picture the person presses on. Until it
    /// is taken this list stays as it was and `asked` is kept, to be tried
    /// again; it is dropped once one of the two has gone. Whether the swap was
    /// made now.
    pub fn swap_when_taken(
        &mut self,
        asked: &mut Option<(u32, u32)>,
        taken: impl FnOnce([u32; MOST]) -> bool,
    ) -> bool {
        let Some((a, b)) = *asked else {
            return false;
        };
        let (Some(first), Some(second)) = (self.index_of(a), self.index_of(b)) else {
            *asked = None;
            return false;
        };
        let mut numbers = [0; MOST];
        for (into, window) in numbers.iter_mut().zip(self.iter()) {
            *into = window.number;
        }
        numbers.swap(first, second);
        if !taken(numbers) {
            return false;
        }
        *asked = None;
        self.swap(a, b)
    }

    /// The windows `order` names take its order among themselves, in the
    /// places they are in now; one it does not name stays where it is.
    pub fn reorder(&mut self, order: &[u32]) {
        // Those that are there, each once.
        let mut wanted = [0; MOST];
        let mut named = 0;
        for &number in order {
            if named < MOST && self.index_of(number).is_some() && !wanted[..named].contains(&number) {
                wanted[named] = number;
                named += 1;
            }
        }
        let mut places = [false; MOST];
        for (place, window) in places.iter_mut().zip(&self.list) {
            *place = window.as_ref().is_some_and(|w| wanted[..named].contains(&w.number));
        }
        let mut next = wanted[..named].iter();
        for at in 0..self.count {
            if places[at]
                && let Some(&number) = next.next()
                && let Some(from) = self.list[at..self.count].iter().position(|w| w.as_ref().is_some_and(|w| w.number == number))
            {
                self.list.swap(at, at + from);
            }
        }
    }

    pub fn index_of(&self, number: u32) -> Option<usize> {
        self.list[..self.count].iter().position(|w| w.as_ref().is_some_and(|w| w.number == number))
    }

    pub fn at(&self, index: usize) -> Option<&Window<T>> {
        self.list.get(index).and_then(Option::as_ref)
    }

    pub fn at_mut(&mut self, index: usize) -> Option<&mut Window<T>> {
        self.list.get_mut(index).and_then(Option::as_mut)
    }

    pub fn get_mut(&mut self, number: u32) -> Option<&mut Window<T>> {
        let at = self.index_of(number)?;
        self.at_mut(at)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Window<T>> {
        self.list[..self.count].iter().flatten()
    }

    /// Who has the keys after the person's chord for the next, or with
    /// `before` for the one before: the windows in their order and then the
    /// shell's pane. With nobody having them the chord gives them to the
    /// first window, or to the pane. With no window there is nothing to go
    /// round.
    pub fn cycled(&self, focus: Focus, before: bool) -> Focus {
        if self.count == 0 {
            return Focus::Nobody;
        }
        // The pane is place `count`.
        let places = self.count + 1;
        let at = match focus {
            Focus::Nobody => None,
            Focus::Shell => Some(self.count),
            Focus::Window(number) => self.index_of(number),
        };
        let next = match at {
            Some(at) if before => (at + places - 1) % places,
            Some(at) => (at + 1) % places,
            None if before => self.count,
            None => 0,
        };
        self.at(next).map_or(Focus::Shell, |w| Focus::Window(w.number))
    }
}

/// Who has the keys among the windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Focus {
    /// Nobody: what is typed is dropped until the person chooses.
    #[default]
    Nobody,
    /// The shell's pane.
    Shell,
    Window(u32),
}

/// Who has the keys once window `gone` is no longer there. **If it had them,
/// nobody has**, not even the shell: what the person is still typing was for
/// it, and must not land anywhere nobody chose.
pub fn focus_without(focus: Focus, gone: u32) -> Focus {
    if focus == Focus::Window(gone) { Focus::Nobody } else { focus }
}

/// The shell's places for the programs with windows. A place is taken for one
/// window's number until that window has been taken off the screen, and not
/// before: what says that a program has ended names the place.
#[derive(Default)]
pub struct Places {
    numbers: [AtomicU32; MOST],
}

impl Places {
    pub const fn new() -> Places {
        Places { numbers: [const { AtomicU32::new(0) }; MOST] }
    }

    /// A place for window `number`, which is not 0: `None` while all are
    /// taken.
    pub fn take(&self, number: u32) -> Option<usize> {
        let free = |n: &AtomicU32| n.compare_exchange(0, number, SeqCst, SeqCst).is_ok();
        self.numbers.iter().position(free)
    }

    /// The window of `place`, if it is taken.
    pub fn number(&self, place: usize) -> Option<u32> {
        self.numbers.get(place).map(|n| n.load(SeqCst)).filter(|&n| n != 0)
    }

    /// The window of `place` is off the screen.
    pub fn free(&self, place: usize) {
        if let Some(n) = self.numbers.get(place) {
            n.store(0, SeqCst);
        }
    }
}

/// Columns and rows of tiles for `count` windows.
pub const fn grid(count: usize) -> (usize, usize) {
    match count {
        0 => (0, 0),
        1 => (1, 1),
        2 => (2, 1),
        3 | 4 => (2, 2),
        5 | 6 => (3, 2),
        _ => (3, 3),
    }
}

/// The lines of text of the shell's pane, which lies at the foot of the
/// picture while there are windows: a third of an area `width` by `height`.
pub const fn pane_rows(width: usize, height: usize) -> usize {
    let rows = height / (font::HEIGHT * font::scale(width)) / 3;
    if rows < 1 { 1 } else { rows }
}

/// The height of the part above the shell's pane, where the tiles are. The
/// pane's lines lie on the screen's grid of cells, which begins `above`
/// pixels over the area (the console's line), and a strip as high as a
/// frame's edge, over them, says whether the pane has the keys.
pub const fn tiles_height(width: usize, height: usize, above: usize) -> usize {
    let cell = font::HEIGHT * font::scale(width);
    let top = ((above + height) / cell - pane_rows(width, height)) * cell;
    top.saturating_sub(above + edge(font::scale(width)))
}

/// The tile of window `index` of `count` in an area `width` by `height`, its
/// frame included.
pub fn outer(width: usize, height: usize, count: usize, index: usize) -> Rect {
    let (columns, rows) = grid(count);
    if index >= count || columns == 0 {
        return Rect::default();
    }
    let (w, h) = (width / columns, height / rows);
    Rect::new(index % columns * w, index / columns * h, w, h)
}

/// The width of a tile's frame at `scale`.
pub const fn edge(scale: usize) -> usize {
    4 * scale
}

/// The height of a tile's title, its frame's top included.
pub const fn title(scale: usize) -> usize {
    24 * scale
}

/// The part of a tile that the program's picture is shown in.
pub fn content(outer: Rect, scale: usize) -> Rect {
    Rect::new(
        outer.x + edge(scale),
        outer.y + title(scale),
        outer.width.saturating_sub(2 * edge(scale)),
        outer.height.saturating_sub(title(scale) + edge(scale)),
    )
}

/// The events a ring holds.
pub const RECORDS: u32 = 62;
const RECORDS_AT: usize = 128;
const RECORD: usize = 64;
const _: () = assert!(RECORDS_AT + RECORDS as usize * RECORD <= PAGE);
/// The most bytes of one key.
pub const KEY: usize = 8;

/// What the console tells a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The bytes a key gives a terminal, the first `len` of them.
    Key { len: u8, bytes: [u8; KEY] },
    /// Events were lost: treat every key and button as up.
    Lost,
    /// The window's content has this size now.
    Resize { width: u32, height: u32 },
    /// Shift with Page Up or Down.
    Scroll { up: bool },
    /// The person pressed the copy chord: answer with [`Request::Copied`].
    Copy,
    /// The pointer, over this window's content or held from there: where it
    /// is in the content's own pixels, and the buttons that are down.
    Pointer { x: u16, y: u16, buttons: u8 },
    /// The shell's alone: the space is on the screen now, or no longer. Each
    /// time it is, the console waits for its picture to be handed in.
    Seen { shown: bool },
}

impl Event {
    /// A key that gives `bytes`, the first [`KEY`] of them.
    pub fn key(bytes: &[u8]) -> Event {
        let len = bytes.len().min(KEY);
        let mut held = [0; KEY];
        held[..len].copy_from_slice(&bytes[..len]);
        Event::Key { len: len as u8, bytes: held }
    }

    fn words(self) -> [u32; 5] {
        match self {
            Event::Key { len, bytes } => {
                let four = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
                [1, u32::from(len), 0, four(0), four(4)]
            }
            Event::Lost => [2, 0, 0, 0, 0],
            Event::Resize { width, height } => [3, width, height, 0, 0],
            Event::Scroll { up } => [4, u32::from(up), 0, 0, 0],
            Event::Copy => [5, 0, 0, 0, 0],
            Event::Pointer { x, y, buttons } => [6, u32::from(x), u32::from(y), u32::from(buttons), 0],
            Event::Seen { shown } => [7, u32::from(shown), 0, 0, 0],
        }
    }

    fn of(words: [u32; 5]) -> Option<Event> {
        Some(match words[0] {
            1 => {
                let mut bytes = [0; KEY];
                bytes[..4].copy_from_slice(&words[3].to_le_bytes());
                bytes[4..].copy_from_slice(&words[4].to_le_bytes());
                Event::Key { len: words[1].min(KEY as u32) as u8, bytes }
            }
            2 => Event::Lost,
            3 => Event::Resize { width: words[1], height: words[2] },
            4 => Event::Scroll { up: words[1] != 0 },
            5 => Event::Copy,
            6 => Event::Pointer { x: words[1] as u16, y: words[2] as u16, buttons: words[3] as u8 & 7 },
            7 => Event::Seen { shown: words[1] != 0 },
            _ => return None,
        })
    }
}

fn record(count: u32) -> usize {
    RECORDS_AT + (count % RECORDS) as usize * RECORD
}

/// The console's side of a window's ring. The program may write anything in
/// the page: the console keeps its own place, reads one word of the program's
/// and never waits.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sender {
    head: u32,
    lost: bool,
}

impl Sender {
    fn put<S: Shared>(&mut self, page: &S, event: Event) -> Result<(), Lost> {
        let at = record(self.head);
        for (n, word) in event.words().into_iter().enumerate() {
            page.store(at + n * 4, word)?;
        }
        self.head = self.head.wrapping_add(1);
        page.store(HEAD, self.head)
    }

    /// Writes `event`, which may be dropped: only if the ring has room to
    /// spare, and nothing is noted if it has not. For the pointer's moves,
    /// which the next one makes good. Whether it was written.
    pub fn send_spare<S: Shared>(&mut self, page: &S, event: Event) -> Result<bool, Lost> {
        let used = self.head.wrapping_sub(page.load(TAIL)?);
        if self.lost || RECORDS.saturating_sub(used) <= RECORDS / 4 {
            return Ok(false);
        }
        self.put(page, event)?;
        Ok(true)
    }

    /// Writes `event`, or notes that it was lost if there is no room; the
    /// next one that finds room says so first. Whether anything was written.
    pub fn send<S: Shared>(&mut self, page: &S, event: Event) -> Result<bool, Lost> {
        let used = self.head.wrapping_sub(page.load(TAIL)?);
        let mut free = RECORDS.saturating_sub(used);
        let mut wrote = false;
        if self.lost && free > 0 {
            self.put(page, Event::Lost)?;
            self.lost = false;
            free -= 1;
            wrote = true;
        }
        if free == 0 {
            self.lost = true;
            return Ok(wrote);
        }
        self.put(page, event)?;
        Ok(true)
    }
}

/// The program's side.
#[derive(Clone, Copy, Debug, Default)]
pub struct Receiver {
    tail: u32,
}

impl Receiver {
    /// The next event, if there is one. No more records than the ring holds
    /// are looked at, whatever the head says.
    pub fn next<S: Shared>(&mut self, page: &S) -> Result<Option<Event>, Lost> {
        for _ in 0..RECORDS {
            if page.load(HEAD)? == self.tail {
                break;
            }
            let at = record(self.tail);
            let mut words = [0; 5];
            for (n, word) in words.iter_mut().enumerate() {
                *word = page.load(at + n * 4)?;
            }
            self.tail = self.tail.wrapping_add(1);
            page.store(TAIL, self.tail)?;
            if let Some(event) = Event::of(words) {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }
}
