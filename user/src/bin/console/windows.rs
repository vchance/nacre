//! The console's side of the windows (docs/design-ui.md 2.4): which there
//! are, which has the keys, and the page of each one's events. The console
//! decides the focus by the person's chord alone and asks nobody, so the
//! chord works whatever the shell and the screen program are doing.

use console::keyboard::Chord;
use console::protocol::Chunk;
use console::window::{self, Event, Focus, MOST, PAGE, Sender, Windows};
use ring::Guarded;
use user::mapping::Spot;
use user::stream::Mapped;
use user::{Error, allocate, delete, guarded, map, signal};

/// From one window's page to the next: the page, and the guard behind it.
const APART: usize = PAGE + 4096;
/// One more than there are windows: the last is the space's (`Events::SPACE`).
const PAGES_AT: Spot = user::spot!(0x2400_0000, (MOST + 1) * APART);
/// A window's answer to a copy, while it is read: a page, and the guard.
const COPY_AT: Spot = user::spot!(0x2500_0000, APART);
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[PAGES_AT, COPY_AT];

/// The first `into.len()` bytes, at most a page, of the memory in `memory`,
/// which is another program's and is deleted: false if it is not a page or
/// is gone.
pub fn copied(memory: u64, into: &mut [u8]) -> bool {
    let read = map(memory, COPY_AT.part(0, PAGE)).is_ok() && {
        let len = into.len().min(PAGE);
        // SAFETY: the page is mapped there, or gone with the program's
        // memory, which the guarded copy answers; `into` is this program's.
        unsafe { guarded::copy_in(COPY_AT.here() as *const u8, &mut into[..len]) }.is_ok()
    };
    // Deleting what it was mapped through takes the mapping.
    let _ = delete(memory);
    read
}

/// Maps a page of its own behind each window's place, and keeps it: what is
/// longer than a page is refused (as `make_guards` of the streams).
pub fn make_guards() -> Result<(), Error> {
    let guard = allocate(1)?;
    for place in 0..=MOST {
        map(guard, PAGES_AT.part(place * APART + PAGE, 4096))?;
    }
    map(guard, COPY_AT.part(PAGE, 4096))?;
    Ok(())
}

/// The ring of events of a window, or of the space.
pub struct Events {
    memory: u64,
    note: u64,
    place: usize,
    sender: Sender,
}

impl Events {
    /// The place of the space's, which no window has.
    pub const SPACE: usize = MOST;

    /// Maps the page of events in `memory` at `place`, which is free: the
    /// capabilities are the ring's if there is one then.
    pub fn open(memory: u64, note: u64, place: usize) -> Option<Events> {
        map(memory, PAGES_AT.part(place * APART, PAGE)).is_ok().then(|| Events { memory, note, place, sender: Sender::default() })
    }

    pub fn send(&mut self, event: Event) {
        // SAFETY: the page is mapped there, or gone with the program's memory,
        // which the guarded accesses answer; only words of that page are used.
        let page: Mapped<Guarded> = unsafe { Mapped::new(PAGES_AT.here() + self.place * APART) };
        if self.sender.send(&page, event).is_ok_and(|wrote| wrote) {
            let _ = signal(self.note);
        }
    }

    /// Signals whoever reads it, also where nothing could be written.
    pub fn wake(&self) {
        let _ = signal(self.note);
    }

    /// As [`Events::send`], for what may be dropped.
    fn send_spare(&mut self, event: Event) {
        // SAFETY: as for `send`.
        let page: Mapped<Guarded> = unsafe { Mapped::new(PAGES_AT.here() + self.place * APART) };
        if self.sender.send_spare(&page, event).is_ok_and(|wrote| wrote) {
            let _ = signal(self.note);
        }
    }

    pub fn give_up(self) {
        // Deleting what it was mapped through takes the mapping.
        let _ = delete(self.memory);
        let _ = delete(self.note);
    }
}

#[derive(Default)]
struct Pane {
    events: Option<Events>,
    /// The size the window was last told, or has by asking.
    sized: (usize, usize),
}

#[derive(Default)]
pub struct Manager {
    list: Windows<Pane>,
    focus: Focus,
}

impl Manager {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// The window with the keys: its tile among how many, its name and number.
    pub fn focused(&self) -> Option<(usize, usize, Chunk, u32)> {
        let Focus::Window(number) = self.focus else {
            return None;
        };
        let index = self.list.index_of(number)?;
        let window = self.list.at(index)?;
        Some((index, self.list.len(), window.name, window.number))
    }

    /// With `focus` the new window takes the keys.
    pub fn add(&mut self, number: u32, focus: bool, name: Chunk) -> bool {
        if !self.list.add(number, name, Pane::default()) {
            return false;
        }
        if focus {
            self.focus = Focus::Window(number);
        }
        true
    }

    pub fn remove(&mut self, number: u32) -> bool {
        let Some(gone) = self.list.remove(number) else {
            return false;
        };
        if let Some(events) = gone.own.events {
            events.give_up();
        }
        self.focus = window::focus_without(self.focus, number);
        // With no window left there is no pane either.
        if self.list.is_empty() {
            self.focus = Focus::Nobody;
        }
        true
    }

    /// Takes on the window's page of events and the notification that says
    /// there are some: the capabilities are the manager's if it answers true.
    /// `size` is the size of the window's content now.
    pub fn attach(&mut self, number: u32, memory: u64, note: u64, size: (usize, usize)) -> bool {
        let taken = |place| self.list.iter().any(|w| w.own.events.as_ref().is_some_and(|e| e.place == place));
        let Some(place) = (0..MOST).find(|&place| !taken(place)) else {
            return false;
        };
        let Some(window) = self.list.get_mut(number) else {
            return false;
        };
        // One ring a window.
        if window.own.events.is_some() {
            return false;
        }
        window.own.events = Events::open(memory, note, place);
        window.own.sized = size;
        window.own.events.is_some()
    }

    /// The size of the content of window `number` in an area `width` by
    /// `height`.
    pub fn size_of(&self, number: u32, width: usize, height: usize) -> Option<(usize, usize)> {
        let index = self.list.index_of(number)?;
        let tile = window::outer(width, height, self.list.len(), index);
        let inner = window::content(tile, font::scale(width));
        Some((inner.width, inner.height))
    }

    /// Tells every window whose content has another size now.
    pub fn laid_out(&mut self, width: usize, height: usize) {
        for index in 0..self.list.len() {
            let tile = window::outer(width, height, self.list.len(), index);
            let inner = window::content(tile, font::scale(width));
            let Some(window) = self.list.at_mut(index) else {
                continue;
            };
            let size = (inner.width, inner.height);
            if window.own.sized != size
                && let Some(events) = &mut window.own.events
            {
                window.own.sized = size;
                events.send(Event::Resize { width: size.0 as u32, height: size.1 as u32 });
            }
        }
    }

    /// The windows' numbers in the order of their tiles, and how many.
    pub fn numbers(&self) -> ([u32; MOST], usize) {
        let mut numbers = [0; MOST];
        for (into, window) in numbers.iter_mut().zip(self.list.iter()) {
            *into = window.number;
        }
        (numbers, self.list.len())
    }

    /// The person pressed on a window or on the pane: whether another has the
    /// keys now.
    pub fn choose(&mut self, focus: Focus) -> bool {
        let there = match focus {
            Focus::Window(number) => self.list.index_of(number).is_some(),
            Focus::Shell => !self.list.is_empty(),
            Focus::Nobody => false,
        };
        there && core::mem::replace(&mut self.focus, focus) != focus
    }

    /// Writes `event` for window `number`; with `spare` only if its ring has
    /// room to spare, and it is dropped if not.
    pub fn tell(&mut self, number: u32, event: Event, spare: bool) {
        if let Some(window) = self.list.get_mut(number)
            && let Some(events) = &mut window.own.events
        {
            if spare {
                events.send_spare(event);
            } else {
                events.send(event);
            }
        }
    }

    /// `Windows::swap_when_taken` of this list.
    pub fn swap_when_taken(
        &mut self,
        asked: &mut Option<(u32, u32)>,
        taken: impl FnOnce([u32; MOST]) -> bool,
    ) -> bool {
        self.list.swap_when_taken(asked, taken)
    }

    /// Gives the keys to the next window or the shell's pane, or the one
    /// before: whether another has them.
    pub fn cycle(&mut self, chord: Chord) -> bool {
        let next = self.list.cycled(self.focus, chord == Chord::Before);
        core::mem::replace(&mut self.focus, next) != next
    }

    /// Writes `event` for the window with the keys.
    pub fn send(&mut self, event: Event) {
        if let Focus::Window(number) = self.focus
            && let Some(window) = self.list.get_mut(number)
            && let Some(events) = &mut window.own.events
        {
            events.send(event);
        }
    }
}
