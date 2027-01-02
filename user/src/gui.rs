//! Windows (docs/design-ui.md 2.3): the messages of `console::window` over
//! this program's system calls, and what a program with a window is written
//! against.

use console::draw::{Canvas, Rect};
use console::protocol;
use console::window::{Event, PAGE, Receiver, Reply, Request};
use font::Layout;
use ring::Plain;

use crate::mapping::Spot;
use crate::rights::{READ, SIGNAL, WRITE};
use crate::stream::Mapped;
use crate::{Message, NEVER, NO_SLOT, allocate, call, clock, delete, derive, map, wait_until};

/// A message with its capabilities.
pub fn to_message(m: &protocol::Message, caps: [Option<u64>; 2]) -> Message {
    let message = Message::new(m.info as u32, m.words);
    match caps {
        [Some(a), Some(b)] if m.caps == 2 => message.with_capabilities(&[a as u16, b as u16], false),
        [Some(a), None] if m.caps == 1 => message.with_capabilities(&[a as u16], false),
        _ => message,
    }
}

/// A message received, as the protocol sees it: it says how many capabilities
/// came with it.
pub fn from_message(m: &Message) -> protocol::Message {
    protocol::Message {
        info: u64::from(m.label),
        words: m.words,
        caps: m.slots.iter().filter(|&&slot| slot != NO_SLOT).count() as u8,
    }
}

/// The capabilities of the first two places of a received message.
pub fn capabilities(m: &Message) -> [Option<u64>; 2] {
    [0, 1].map(|n| (m.slots[n] != NO_SLOT).then_some(u64::from(m.slots[n])))
}

/// Asks the server behind `endpoint`, giving up at `deadline`: `None` if it
/// did not answer with a reply of this protocol.
pub fn ask(endpoint: u64, request: Request, caps: [Option<u64>; 2], deadline: u64) -> Option<Reply> {
    let answer = call(endpoint, &to_message(&request.encode(), caps), 0, deadline).ok()?;
    Reply::decode(&from_message(&answer))
}

/// Answers a copy the person asked a window for, with `text`, through the
/// window's capability at the console. Whether the console took it.
pub fn copied(console: u64, text: &[u8]) -> bool {
    let Ok(memory) = allocate(1) else {
        return false;
    };
    let len = text.len().min(PAGE);
    let mut taken = false;
    if map(memory, COPY_AT.at(PAGE)).is_ok() {
        // SAFETY: the page mapped there, this program's own, which holds
        // `len` bytes.
        unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), COPY_AT.here() as *mut u8, len) };
        if let Ok(shared) = derive(memory, READ, 0) {
            let request = Request::Copied { len: len as u32 };
            let deadline = clock().saturating_add(PATIENCE);
            taken = ask(console, request, [Some(shared), None], deadline) == Some(Reply::Done);
            let _ = delete(shared);
        }
    }
    // Deleting what it was mapped through takes the mapping.
    let _ = delete(memory);
    taken
}

/// The most windows one program has.
pub const PLACES: usize = 8;
/// The most bytes of one window's picture.
const PICTURE_MOST: usize = 64 << 20;
const EVENTS_AT: Spot = crate::spot!(0x2_0000_0000, PLACES * PAGE);
const PICTURES_AT: Spot = crate::spot!(0x3_0000_0000, PLACES * PICTURE_MOST);
/// Where a copy's page is while it is written.
const COPY_AT: Spot = crate::spot!(0x2_1000_0000, PAGE);
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[EVENTS_AT, PICTURES_AT, COPY_AT];
/// How long an answer of the screen program or the console is waited for.
const PATIENCE: u64 = 2_000_000_000;

/// A window of this program.
pub struct Window {
    desk: u64,
    console: u64,
    /// Which of this program's windows it is.
    place: usize,
    /// The notification that says there is news, and the bits of this
    /// window's.
    note: u64,
    width: usize,
    height: usize,
    layout: Layout,
    /// The picture's memory, and the page of events'.
    picture: Option<u64>,
    page: Option<u64>,
    events: Receiver,
}

/// The bit of the window at `place` that says there are events.
pub const fn events_bit(place: usize) -> u64 {
    1 << (2 * place)
}

/// The bit that says a change is on the screen.
pub const fn shown_bit(place: usize) -> u64 {
    2 << (2 * place)
}

impl Window {
    /// Opens the window whose two capabilities are `desk` and `console`, as
    /// the `place`th of this program's, with the notification `note`.
    pub fn open(desk: u64, console: u64, place: usize, note: u64) -> Result<Window, &'static str> {
        if place >= PLACES {
            return Err("too many windows");
        }
        let mut window = Window {
            desk,
            console,
            place,
            note,
            width: 0,
            height: 0,
            layout: Layout::Bgr,
            picture: None,
            page: None,
            events: Receiver::default(),
        };
        let made = window.ring().and_then(|()| window.size()).and_then(|size| window.picture(size));
        match made {
            Ok(()) => Ok(window),
            // Nothing of it stays mapped where the next one will be.
            Err(why) => {
                window.discard();
                Err(why)
            }
        }
    }

    /// Hands the console the page of events.
    fn ring(&mut self) -> Result<(), &'static str> {
        let memory = allocate(1).map_err(|_| "no memory for the events")?;
        self.page = Some(memory);
        let mapped = map(memory, EVENTS_AT.part(self.place * PAGE, PAGE)).is_ok();
        let page = derive(memory, READ | WRITE, 0);
        let note = derive(self.note, SIGNAL, events_bit(self.place));
        let answer = match (mapped, page, note) {
            (true, Ok(page), Ok(note)) => {
                let answer = ask(self.console, Request::Ring, [Some(page), Some(note)], clock().saturating_add(PATIENCE));
                let _ = delete(page);
                let _ = delete(note);
                answer
            }
            _ => None,
        };
        match answer {
            Some(Reply::Done) => Ok(()),
            _ => Err("the console did not take the events"),
        }
    }

    fn size(&mut self) -> Result<(usize, usize), &'static str> {
        match ask(self.desk, Request::Size, [None, None], clock().saturating_add(PATIENCE)) {
            Some(Reply::Size { width, height, layout }) => {
                self.layout = Layout::from_code(u64::from(layout));
                Ok((width as usize, height as usize))
            }
            _ => Err("the screen program did not say the size"),
        }
    }

    /// Makes a picture of `size`, or of fewer lines where the memory is not
    /// there for all of it, and gives the screen program a capability to read
    /// it.
    fn picture(&mut self, (width, height): (usize, usize)) -> Result<(), &'static str> {
        let deadline = clock().saturating_add(PATIENCE);
        if let Some(old) = self.picture.take() {
            let _ = ask(self.desk, Request::Bare, [None, None], deadline);
            let _ = delete(old);
        }
        (self.width, self.height) = (0, 0);
        let mut lines = height.max(1);
        let width = width.clamp(1, console::window::SIDE);
        let (memory, bytes) = loop {
            let bytes = width.saturating_mul(lines).saturating_mul(4).next_multiple_of(4096);
            if bytes <= PICTURE_MOST
                && let Ok(memory) = allocate(bytes / 4096)
            {
                break (memory, bytes);
            }
            if lines == 1 {
                return Err("no memory for the picture");
            }
            lines /= 2;
        };
        self.picture = Some(memory);
        map(memory, PICTURES_AT.part(self.place * PICTURE_MOST, bytes)).map_err(|_| "could not map the picture")?;
        (self.width, self.height) = (width, lines);
        let shared = derive(memory, READ, 0).map_err(|_| "could not derive")?;
        let note = derive(self.note, SIGNAL, shown_bit(self.place)).map_err(|_| "could not derive");
        let answer = note.ok().and_then(|note| {
            let request = Request::Picture { width: width as u32, height: lines as u32 };
            let answer = ask(self.desk, request, [Some(shared), Some(note)], deadline);
            let _ = delete(note);
            answer
        });
        let _ = delete(shared);
        match answer {
            Some(Reply::Done) => Ok(()),
            _ => Err("the screen program refused the picture"),
        }
    }

    pub fn size_of_picture(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn pixels(&mut self) -> &mut [u32] {
        let at = PICTURES_AT.here() + self.place * PICTURE_MOST;
        // SAFETY: mapped there by `picture`, writable, `width` by `height`
        // pixels (none while there is none), and this program's alone to write.
        unsafe { core::slice::from_raw_parts_mut(at as *mut u32, self.width * self.height) }
    }

    /// The picture, to draw in.
    pub fn canvas(&mut self) -> Option<Canvas<'_>> {
        let (width, height, layout) = (self.width, self.height, self.layout);
        Canvas::new(self.pixels(), width, height, layout)
    }

    /// The picture's pixels, its width and height, and how the screen keeps a
    /// colour.
    pub fn surface(&mut self) -> (&mut [u32], usize, usize, Layout) {
        let (width, height, layout) = (self.width, self.height, self.layout);
        (self.pixels(), width, height, layout)
    }

    /// Says `rect` changed, and does not wait for it to be on the screen:
    /// false if the screen program does not answer.
    pub fn post(&mut self, rect: Rect) -> bool {
        ask(self.desk, Request::Show(rect), [None, None], clock().saturating_add(PATIENCE)) == Some(Reply::Done)
    }

    /// Lets go of the window's memory. The window itself stays on the screen
    /// until the shell takes it off.
    pub fn discard(mut self) {
        let _ = ask(self.desk, Request::Bare, [None, None], clock().saturating_add(PATIENCE));
        // Deleting what memory was mapped through takes the mapping.
        for memory in [self.picture.take(), self.page.take()].into_iter().flatten() {
            let _ = delete(memory);
        }
    }

    /// Says `rect` changed, and waits until that is on the screen, or a
    /// moment: false if the screen program does not answer.
    pub fn show(&mut self, rect: Rect) -> bool {
        let _ = wait_until(self.note, shown_bit(self.place), 0);
        let deadline = clock().saturating_add(PATIENCE);
        if ask(self.desk, Request::Show(rect), [None, None], deadline) != Some(Reply::Done) {
            return false;
        }
        let _ = wait_until(self.note, shown_bit(self.place), deadline);
        true
    }

    /// All of it changed.
    pub fn show_all(&mut self) -> bool {
        self.show(Rect::new(0, 0, self.width, self.height))
    }

    /// The next event, if one waits. After a `Resize` there is a new picture
    /// of the new size, with nothing drawn in it yet.
    pub fn event(&mut self) -> Option<Event> {
        let at = EVENTS_AT.here() + self.place * PAGE;
        // SAFETY: this program's own page, mapped for as long as the window
        // is; only words of that page are used.
        let page: Mapped<Plain> = unsafe { Mapped::new(at) };
        let event = self.events.next(&page).ok().flatten()?;
        if let Event::Resize { width, height } = event {
            let _ = self.picture((width as usize, height as usize));
        }
        Some(event)
    }

    /// Waits until there is an event of some window of this program.
    pub fn wait(note: u64, mask: u64) {
        let _ = wait_until(note, mask, NEVER);
    }

}
