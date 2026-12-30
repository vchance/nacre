//! Output to the console through memory this program shares with it
//! (docs/design-console-stream.md), and the memory as either side reaches it.

use core::marker::PhantomData;
use core::sync::atomic::Ordering::{Acquire, Release};

use console::protocol::Then;
use console::stream::{BYTES, DATA_AT, Lost, PAGES, RING, Shared, Writer};
use ring::{Access, Plain};

use crate::mapping::Spot;
use crate::rights::{READ, WRITE};
use crate::terminal::{Client, Failed};
use crate::{allocate, delete, derive, map};

/// A ring's memory mapped at `base`, reached through `A`: `Plain` for a
/// program's own, which does not go away, `Guarded` for another's.
pub struct Mapped<A> {
    base: usize,
    how: PhantomData<A>,
}

impl<A> Clone for Mapped<A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<A> Copy for Mapped<A> {}

impl<A: Access> Mapped<A> {
    /// # Safety
    /// [`BYTES`] bytes are mapped at `base`, read and write, or were: with a
    /// guarded `A` they may have gone, after `guarded::arm`, and nothing else
    /// of this program's is mapped there while this is used.
    pub unsafe fn new(base: usize) -> Mapped<A> {
        Mapped {
            base,
            how: PhantomData,
        }
    }

    fn word(&self, at: usize) -> *mut u8 {
        (self.base + (at.min(DATA_AT - 4) & !3)) as *mut u8
    }

    /// Where `length` bytes of the ring from `at` are, if they are in it.
    fn bytes(&self, at: usize, length: usize) -> Result<*mut u8, Lost> {
        match at.checked_add(length) {
            Some(end) if end <= RING => Ok((self.base + DATA_AT + at) as *mut u8),
            _ => Err(Lost),
        }
    }
}

impl<A: Access> Shared for Mapped<A> {
    fn load(&self, at: usize) -> Result<u32, Lost> {
        // SAFETY: an aligned word of the first page (`new`).
        unsafe { A::load_u32(self.word(at), Acquire) }.map_err(|_| Lost)
    }

    fn store(&self, at: usize, value: u32) -> Result<(), Lost> {
        // SAFETY: as in `load`, mapped writable.
        unsafe { A::store_u32(self.word(at), value, Release) }.map_err(|_| Lost)
    }

    fn fence(&self) {
        A::fence();
    }

    fn read(&self, at: usize, into: &mut [u8]) -> Result<(), Lost> {
        let from = self.bytes(at, into.len())?;
        // SAFETY: bytes of the ring, and `into` is this program's own.
        unsafe { A::read_bytes(from, into.as_mut_ptr(), into.len()) }.map_err(|_| Lost)
    }

    fn write(&self, at: usize, from: &[u8]) -> Result<(), Lost> {
        let to = self.bytes(at, from.len())?;
        // SAFETY: as in `read`, the other way.
        unsafe { A::write_bytes(from.as_ptr(), to, from.len()) }.map_err(|_| Lost)
    }
}

/// Where a program that writes has its ring.
const RING_AT: Spot = crate::spot!(0x2600_0000, BYTES);
pub const SPOTS: &[Spot] = &[RING_AT];

enum Way {
    /// Nothing written yet.
    Untried,
    Ring(Writer<Mapped<Plain>>),
    /// No ring, or one the console dropped: write messages.
    Messages,
}

/// A program's output, one for the program: by a ring if the console takes
/// one, and by messages if not.
pub struct Out {
    console: Client,
    way: Way,
}

/// A ring of this program's, handed to `console`.
fn open(console: Client) -> Option<Writer<Mapped<Plain>>> {
    let memory = allocate(PAGES).ok()?;
    let made = map(memory, RING_AT.at(BYTES)).ok().and_then(|()| {
        let lent = derive(memory, READ | WRITE, 0).ok()?;
        let taken = console.stream(lent);
        let _ = delete(lent);
        taken.ok()
    });
    if made.is_none() {
        let _ = delete(memory);
        return None;
    }
    // SAFETY: just mapped, this program's own, and kept: `memory` is not
    // deleted.
    Some(Writer::new(unsafe { Mapped::new(RING_AT.here()) }))
}

impl Out {
    pub const fn new(console: Client) -> Out {
        Out {
            console,
            way: Way::Untried,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Failed> {
        if bytes.is_empty() {
            return Ok(());
        }
        if matches!(self.way, Way::Untried) {
            self.way = open(self.console).map_or(Way::Messages, Way::Ring);
        }
        let console = self.console;
        let Way::Ring(ring) = &mut self.way else {
            return console.write(bytes);
        };
        match ring.write(bytes, &mut || console.drain(Then::Stay).map(drop)) {
            Ok(()) => Ok(()),
            Err(stopped) => match stopped.error {
                Some(error) => Err(error),
                // The console dropped the ring: the rest goes as it can.
                None => {
                    self.way = Way::Messages;
                    console.write(&bytes[stopped.done..])
                }
            },
        }
    }

    /// Returns when the console has all that was written.
    pub fn flush(&mut self) -> Result<(), Failed> {
        let Way::Ring(ring) = &self.way else {
            return Ok(());
        };
        while !ring.is_taken() && !ring.is_closed() {
            self.console.drain(Then::Stay)?;
        }
        Ok(())
    }
}

impl core::fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.write(s.as_bytes()).map_err(|_| core::fmt::Error)
    }
}
