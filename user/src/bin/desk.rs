//! The screen program (docs/design-ui.md 2.1 and 2.3): it puts the windows
//! together into a picture in memory of its own, hands the console a
//! read-only capability to it, and counts that it is alive. It holds no file,
//! no key, no device and no part of the screen: the console copies the
//! picture below a line of its own.
//!
//! One thread. The shell tells it which windows there are; each window's
//! program hands it its picture, read-only, and says what of it changed. It
//! keeps no copy of a program's picture, reads it by guarded copies, and
//! answers every call at once.
//!
//! The test build (`desk-test`) is also told by the console's test keys to
//! change its picture, to stop counting, or to end.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Release, Ordering::SeqCst, fence};

#[cfg(feature = "desk-test")]
use console::draw::mark;
use console::draw::{Canvas, Rect};
use console::picture::{self, BEAT_AT, COUNT_AT, FRAME_AT, HEADER, RECTS_AT};
use console::protocol::{Reply, Request};
use console::scene::{self, Title};
use console::window::{self, MOST, Reply as Answer, Request as Ask, SIDE, Server, Windows};
use user::gui::{capabilities, from_message as from_window, to_message as window_message};
use user::link::desk::{Argument, CONSOLE, FRAMES, SERVICE};
use user::mapping::Spot;
use user::terminal::{from_message, to_message};
use user::{
    BUDGET, Error, Message, NEVER, allocate, call, clock, create_reply, delete, derive, guarded, map, println, receive,
    reply, rights, signal,
};

/// Where its picture is.
const PICTURE: Spot = user::spot!(0x1000_0000, picture::HEADER + (64 << 20));
/// The most bytes of one window's picture that are mapped, and from one
/// window's place to the next.
const PICTURE_MOST: usize = 64 << 20;
const APART: usize = PICTURE_MOST + 4096;
const THEIRS: Spot = user::spot!(0x1_0000_0000, MOST * APART);
/// Between two writes of the beat: the console gives up after two seconds.
const BEAT: u64 = 500_000_000;
/// The least between two frames (docs/design-ui.md 2.3).
const FRAME_GAP: u64 = 16_700_000;

/// The word of the header at `offset`.
fn long(offset: usize) -> &'static AtomicU64 {
    // SAFETY: an aligned word of the header's page, mapped for as long as this
    // program runs; only this program writes it.
    unsafe { &*((PICTURE.here() + offset) as *const AtomicU64) }
}

fn word(offset: usize, value: usize) {
    // SAFETY: as for `long`.
    unsafe { &*((PICTURE.here() + offset) as *const AtomicU32) }.store(value as u32, SeqCst);
}

/// A program's picture as it is mapped here.
#[derive(Clone, Copy)]
struct Theirs {
    memory: u64,
    /// The page behind it, which a longer one would meet.
    guard: u64,
    place: usize,
    width: usize,
    height: usize,
}

impl Theirs {
    fn give_up(self) {
        // Deleting what it was mapped through takes the mapping.
        let _ = delete(self.memory);
        let _ = delete(self.guard);
    }
}

#[derive(Default)]
struct Pane {
    picture: Option<Theirs>,
    /// The notification that says a change is on the screen.
    note: Option<u64>,
    /// A `show` that has not been drawn yet.
    waiting: bool,
}

impl Pane {
    fn give_up(&mut self) {
        if let Some(picture) = self.picture.take() {
            picture.give_up();
        }
        if let Some(note) = self.note.take() {
            let _ = delete(note);
        }
    }
}

struct Desk {
    width: usize,
    height: usize,
    layout: font::Layout,
    windows: Windows<Pane>,
    /// What is to be drawn anew.
    damage: Rect,
    frame: u64,
    /// The test's square is drawn over the picture.
    marked: bool,
    /// The test has the next picture handed in refused.
    refuses: bool,
}

impl Desk {
    fn whole(&mut self) {
        self.damage = Rect::new(0, 0, self.width, self.height);
    }

    /// The content of window `index`.
    fn content(&self, index: usize) -> Rect {
        let tiles = window::tiles_height(self.width, self.height, console::bar::height(self.width));
        let tile = window::outer(self.width, tiles, self.windows.len(), index);
        window::content(tile, font::scale(self.width))
    }

    fn damaged(&mut self, rect: Rect) {
        self.damage = self.damage.union(rect);
    }

    /// Draws what changed and says so to the console, and to the programs
    /// whose changes are in it.
    fn compose(&mut self) {
        let damage = self.damage.clip(self.width, self.height);
        self.damage = Rect::default();
        // SAFETY: the pixels after the header's page, mapped writable and this
        // program's alone to write.
        let pixels = unsafe {
            core::slice::from_raw_parts_mut((PICTURE.here() + HEADER) as *mut u32, self.width * self.height)
        };
        let Some(mut canvas) = Canvas::new(pixels, self.width, self.height, self.layout) else {
            return;
        };
        let mut titles = [Title { number: 0, name: b"" }; MOST];
        let mut shown = [None; MOST];
        for (n, window) in self.windows.iter().enumerate() {
            titles[n] = Title { number: window.number, name: window.name.as_bytes() };
            shown[n] = window.own.picture;
        }
        let count = self.windows.len();
        scene::compose(&mut canvas, &titles[..count], damage, &mut |index, x, y, into| {
            let Some(theirs) = shown.get(index).copied().flatten() else {
                return 0;
            };
            if x >= theirs.width || y >= theirs.height {
                return 0;
            }
            let got = into.len().min(theirs.width - x);
            let from = THEIRS.here() + theirs.place * APART + (y * theirs.width + x) * 4;
            // SAFETY: the pixels' bytes, of this program's own.
            let bytes = unsafe { core::slice::from_raw_parts_mut(into.as_mut_ptr().cast::<u8>(), got * 4) };
            // SAFETY: a line of the program's picture, which is mapped or gone
            // with its memory, which the copy answers.
            match unsafe { guarded::copy_in(from as *const u8, bytes) } {
                Ok(()) => got,
                Err(_) => 0,
            }
        });
        #[cfg(feature = "desk-test")]
        let damage = if self.marked { damage.union(mark(&mut canvas)) } else { damage };
        // The still picture is drawn whole.
        let damage = if count == 0 { Rect::new(0, 0, self.width, self.height) } else { damage };
        // Whoever reads the rectangle while it is written sees that
        // (`picture::is_settled`).
        word(COUNT_AT, picture::RECTS + 1);
        fence(SeqCst);
        for (n, value) in [damage.x, damage.y, damage.width, damage.height].into_iter().enumerate() {
            word(RECTS_AT + n * 4, value);
        }
        word(COUNT_AT, 1);
        self.frame += 1;
        // The pixels and the rectangle are there before the number says so.
        fence(SeqCst);
        long(FRAME_AT).store(self.frame, Release);
        let _ = signal(FRAMES);
        for index in 0..self.windows.len() {
            if let Some(window) = self.windows.at_mut(index)
                && core::mem::take(&mut window.own.waiting)
                && let Some(note) = window.own.note
            {
                let _ = signal(note);
            }
        }
    }

    /// A place for one more program's picture.
    fn place(&self) -> Option<usize> {
        let taken = |place| self.windows.iter().any(|w| w.own.picture.is_some_and(|p| p.place == place));
        (0..MOST).find(|&place| !taken(place))
    }

    /// Maps the picture of `width` by `height` in `memory` for window
    /// `number`: whether it was taken, with the memory and the notification
    /// then this program's.
    fn take(&mut self, number: u32, width: usize, height: usize, memory: u64, note: u64) -> bool {
        let Some(index) = self.windows.index_of(number) else {
            return false;
        };
        let bytes = width.checked_mul(height).and_then(|n| n.checked_mul(4)).map(|n| n.next_multiple_of(4096));
        let Some(bytes) = bytes.filter(|&bytes| bytes <= PICTURE_MOST && width <= SIDE && height <= SIDE && bytes > 0)
        else {
            return false;
        };
        if let Some(window) = self.windows.at_mut(index) {
            window.own.give_up();
        }
        let (Some(place), Ok(guard)) = (self.place(), allocate(1)) else {
            return false;
        };
        let at = place * APART;
        // What is longer than it says it is meets the guard.
        if map(guard, THEIRS.part(at + bytes, 4096)).is_err() || map(memory, THEIRS.part(at, bytes)).is_err() {
            let _ = delete(guard);
            return false;
        }
        if let Some(window) = self.windows.at_mut(index) {
            window.own.picture = Some(Theirs { memory, guard, place, width, height });
            window.own.note = Some(note);
        }
        let content = self.content(index);
        self.damaged(content);
        true
    }

    /// One request about a window, through `badge`.
    fn asked(&mut self, message: &Message, badge: u64) -> Answer {
        let mut caps = capabilities(message);
        let number = window::number_of(badge);
        let done = match window::gate(Server::Desk, badge, &from_window(message)) {
            Some(Ask::Add { number, name, .. }) => {
                let added = self.windows.add(number, name, Pane::default());
                if added {
                    self.whole();
                }
                added
            }
            Some(Ask::Remove { number }) => match self.windows.remove(number) {
                Some(mut window) => {
                    window.own.give_up();
                    self.whole();
                    true
                }
                None => false,
            },
            Some(Ask::Size) => {
                return match number.and_then(|number| self.windows.index_of(number)) {
                    Some(index) => {
                        let content = self.content(index);
                        let layout = self.layout.code() as u8;
                        Answer::Size { width: content.width as u32, height: content.height as u32, layout }
                    }
                    None => Answer::Refused,
                };
            }
            Some(Ask::Picture { width, height }) => match (number, caps) {
                (Some(number), [Some(memory), Some(note)])
                    if !core::mem::take(&mut self.refuses)
                        && self.take(number, width as usize, height as usize, memory, note) =>
                {
                    caps = [None, None];
                    true
                }
                _ => false,
            },
            Some(Ask::Bare) => match number.and_then(|number| self.windows.get_mut(number)) {
                Some(window) => {
                    window.own.give_up();
                    true
                }
                None => false,
            },
            Some(Ask::Show(rect)) => self.show(number, rect),
            _ => false,
        };
        for slot in caps.into_iter().flatten() {
            let _ = delete(slot);
        }
        if done { Answer::Done } else { Answer::Refused }
    }

    fn show(&mut self, number: Option<u32>, rect: Rect) -> bool {
        let Some(index) = number.and_then(|number| self.windows.index_of(number)) else {
            return false;
        };
        let content = self.content(index);
        let Some(window) = self.windows.at_mut(index) else {
            return false;
        };
        let Some(picture) = window.own.picture else {
            return false;
        };
        window.own.waiting = true;
        let part = rect.clip(picture.width, picture.height);
        let on_screen = Rect::new(content.x + part.x, content.y + part.y, part.width, part.height);
        // Nothing of it in the window's rectangle: the program is still told.
        if let Some(on_screen) = on_screen.intersection(content) {
            self.damaged(on_screen);
        } else if self.damage.width == 0 {
            self.damaged(Rect::new(content.x, content.y, 1, 1));
        }
        true
    }
}

fn run(argument: Argument) -> Result<(), &'static str> {
    let (width, height) = (argument.width, argument.height);
    let layout = font::Layout::from_code(u64::from(argument.layout));
    let bytes = picture::bytes(width, height)
        .filter(|&bytes| bytes <= picture::HEADER + (64 << 20))
        .ok_or("no such picture")?;
    // A program's picture may be gone as it is read.
    guarded::arm().map_err(|_| "no guarded copies")?;
    let memory = allocate(bytes / 4096).map_err(|_| "no memory for the picture")?;
    map(memory, PICTURE.at(bytes)).map_err(|_| "could not map the picture")?;
    let mut desk = Desk {
        width,
        height,
        layout,
        windows: Windows::new(),
        damage: Rect::default(),
        frame: 0,
        marked: false,
        refuses: false,
    };
    desk.whole();
    desk.compose();
    long(BEAT_AT).store(clock(), Release);
    // The console reads it and no more.
    let shared = derive(memory, rights::READ, 0).map_err(|_| "could not derive")?;
    let request = Request::Picture { bytes: bytes as u64, width: width as u32, height: height as u32 };
    let answer = call(CONSOLE, &to_message(&request.encode(), Some(shared)), 0, NEVER)
        .map_err(|_| "the console did not answer")?;
    let _ = delete(shared);
    if Reply::decode(&from_message(&answer).0) != Ok(Reply::Pictured) {
        return Err("the console refused the picture");
    }
    // The test build says what it is, and `make_stick` refuses the text in
    // any kernel but the test's.
    #[cfg(feature = "desk-test")]
    println!("desk: {}", core::hint::black_box("NACRE-DESK-TEST-IMAGE"));
    let reply_slot = create_reply(BUDGET).map_err(|_| "no reply object")?;
    let mut beat = clock().saturating_add(BEAT);
    let mut frame = 0;
    loop {
        let drawn = desk.damage.width != 0;
        let due = if drawn { beat.min(frame) } else { beat };
        // The test's keys are looked at between two messages.
        #[cfg(feature = "desk-test")]
        let due = due.min(clock().saturating_add(BEAT / 5));
        match receive(SERVICE, reply_slot, 2, due) {
            Ok(got) if got.message.called() && u64::from(got.message.label) >> 16 == window::PROTOCOL => {
                let answer = desk.asked(&got.message, got.badge);
                let _ = reply(reply_slot, &window_message(&answer.encode(), [None, None]));
            }
            Ok(got) => {
                // The console's, sent and not answered: the tiles' new order.
                if !got.message.called()
                    && u64::from(got.message.label) >> 16 == window::PROTOCOL
                    && let Some(Ask::Order { numbers }) =
                        window::gate(Server::Desk, got.badge, &from_window(&got.message))
                {
                    desk.windows.reorder(&numbers);
                    desk.whole();
                }
                for slot in capabilities(&got.message).into_iter().flatten() {
                    let _ = delete(slot);
                }
                if got.message.called() {
                    let refused = Answer::Refused.encode();
                    let _ = reply(reply_slot, &window_message(&refused, [None, None]));
                }
            }
            Err(Error::TimedOut) => {}
            Err(_) => return Err("could not receive"),
        }
        #[cfg(feature = "desk-test")]
        if !test(&mut desk) {
            return Ok(());
        }
        let now = clock();
        if now >= beat {
            long(BEAT_AT).store(now, Release);
            beat = now.saturating_add(BEAT);
        }
        if desk.damage.width != 0 && now >= frame {
            desk.compose();
            frame = now.saturating_add(FRAME_GAP);
        }
    }
}

/// Does what the test keys that came say: false to end.
#[cfg(feature = "desk-test")]
fn test(desk: &mut Desk) -> bool {
    use user::link::desk::{END, HANG, KEYS, LATE, MARK, REFUSE};
    let bits = user::wait_until(KEYS, 0, 0).unwrap_or(0);
    desk.refuses |= bits & REFUSE != 0;
    if bits & (HANG | LATE) != 0
        && let Ok(nap) = user::create_notification(BUDGET)
    {
        let until = if bits & HANG != 0 { NEVER } else { clock().saturating_add(8_000_000_000) };
        let _ = user::wait_until(nap, 0, until);
        let _ = delete(nap);
    }
    if bits & END != 0 {
        return false;
    }
    if bits & MARK != 0 {
        desk.marked = true;
        let side = (desk.width / 16).min(desk.height);
        desk.damaged(Rect::new(desk.width - side, 0, side, side));
    }
    true
}

user::program!(main);

fn main(argument: usize) {
    if let Err(what) = run(Argument::unpack(argument)) {
        println!("desk: {what}");
    }
}

const _: () = assert!(user::mapping::apart(&[&[PICTURE, THEIRS], user::gui::SPOTS]));
