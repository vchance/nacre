//! The console's side of the windows (docs/design-ui.md 2.4): which there
//! are, which has the keys, and the page of each one's events. The console
//! decides the focus by the person's chord alone and asks nobody, so the
//! chord works whatever the shell and the screen program are doing.

use console::keyboard::Chord;
use console::protocol::Chunk;
use console::window::{self, Event, MOST, PAGE, Sender, Windows};
use ring::Guarded;
use user::mapping::Spot;
use user::stream::Mapped;
use user::{Error, allocate, delete, map, signal};

/// From one window's page to the next: the page, and the guard behind it.
const APART: usize = PAGE + 4096;
const PAGES_AT: Spot = user::spot!(0x2400_0000, MOST * APART);
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[PAGES_AT];

/// Maps a page of its own behind each window's place, and keeps it: what is
/// longer than a page is refused (as `make_guards` of the streams).
pub fn make_guards() -> Result<(), Error> {
    let guard = allocate(1)?;
    for place in 0..MOST {
        map(guard, PAGES_AT.part(place * APART + PAGE, 4096))?;
    }
    Ok(())
}

/// A window's ring of events.
struct Events {
    memory: u64,
    note: u64,
    place: usize,
    sender: Sender,
}

impl Events {
    fn send(&mut self, event: Event) {
        // SAFETY: the page is mapped there, or gone with the program's memory,
        // which the guarded accesses answer; only words of that page are used.
        let page: Mapped<Guarded> = unsafe { Mapped::new(PAGES_AT.here() + self.place * APART) };
        if self.sender.send(&page, event).is_ok_and(|wrote| wrote) {
            let _ = signal(self.note);
        }
    }

    fn give_up(self) {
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
    focus: Option<u32>,
}

impl Manager {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The window with the keys: its tile among how many, its name and number.
    pub fn focused(&self) -> Option<(usize, usize, Chunk, u32)> {
        let index = self.list.index_of(self.focus?)?;
        let window = self.list.at(index)?;
        Some((index, self.list.len(), window.name, window.number))
    }

    pub fn add(&mut self, number: u32, focus: bool, name: Chunk) -> bool {
        if !self.list.add(number, name, Pane::default()) {
            return false;
        }
        if focus || self.focus.is_none() {
            self.focus = Some(number);
        }
        true
    }

    pub fn remove(&mut self, number: u32) -> bool {
        let Some(index) = self.list.index_of(number) else {
            return false;
        };
        if let Some(events) = self.list.remove(number).and_then(|w| w.own.events) {
            events.give_up();
        }
        if self.focus == Some(number) {
            let before = index.saturating_sub(1);
            self.focus = self.list.at(before).map(|w| w.number);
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
        if window.own.events.is_some() || map(memory, PAGES_AT.part(place * APART, PAGE)).is_err() {
            return false;
        }
        window.own.events = Some(Events { memory, note, place, sender: Sender::default() });
        window.own.sized = size;
        true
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

    /// Gives the keys to the next window, or the one before: whether another
    /// has them.
    pub fn cycle(&mut self, chord: Chord) -> bool {
        let count = self.list.len();
        let Some(at) = self.focus.and_then(|number| self.list.index_of(number)) else {
            return false;
        };
        let step = match chord {
            Chord::Next => 1,
            Chord::Before => count - 1,
        };
        let next = self.list.at((at + step) % count).map(|w| w.number);
        core::mem::replace(&mut self.focus, next) != next
    }

    /// Writes `event` for the window with the keys.
    pub fn send(&mut self, event: Event) {
        let focus = self.focus;
        if let Some(window) = focus.and_then(|number| self.list.get_mut(number))
            && let Some(events) = &mut window.own.events
        {
            events.send(event);
        }
    }
}
