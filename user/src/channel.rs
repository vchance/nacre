//! A one-way channel: a ring of fixed-size messages in one shared page, plus
//! two notifications, `ready` (from producer to consumer) and `space` (back).
//!
//! The producer writes only `head` and the slots; the consumer writes only
//! `tail`. The other side may be hostile and change the page at any moment, so
//! each side copies out what it reads, then checks it.

use core::sync::atomic::AtomicU32;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use crate::{Error, signal, wait};

pub const CAPACITY: u32 = 8;
/// Largest message, in bytes.
pub const MESSAGE: usize = 60;

const HEAD: usize = 0;
const TAIL: usize = 64;
const SLOTS: usize = 128;
const SLOT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelError {
    Kernel(Error),
    /// The other side broke the ring's rules.
    Corrupt,
}

impl From<Error> for ChannelError {
    fn from(error: Error) -> Self {
        ChannelError::Kernel(error)
    }
}

struct Ring {
    base: usize,
}

impl Ring {
    fn index(&self, offset: usize) -> &AtomicU32 {
        // SAFETY: `new`'s caller promised a mapped page; atomics are sound to
        // share with another process.
        unsafe { &*((self.base + offset) as *const AtomicU32) }
    }

    fn slot(&self, position: u32) -> usize {
        self.base + SLOTS + (position % CAPACITY) as usize * SLOT
    }
}

pub struct Producer {
    ring: Ring,
    ready: u64,
    space: u64,
}

impl Producer {
    /// # Safety
    /// `base` must be a mapped, writable, zeroed page that only the consumer
    /// shares, and stays mapped while this exists.
    pub unsafe fn new(base: usize, ready: u64, space: u64) -> Self {
        Producer {
            ring: Ring { base },
            ready,
            space,
        }
    }

    fn used(&self, head: u32) -> Result<u32, ChannelError> {
        let used = head.wrapping_sub(self.ring.index(TAIL).load(Acquire));
        if used > CAPACITY {
            Err(ChannelError::Corrupt)
        } else {
            Ok(used)
        }
    }

    /// Waits for room, then queues `message`, cut to `MESSAGE` bytes.
    pub fn send(&mut self, message: &[u8]) -> Result<(), ChannelError> {
        let head = self.ring.index(HEAD).load(Relaxed);
        while self.used(head)? == CAPACITY {
            wait(self.space)?;
        }
        let slot = self.ring.slot(head);
        let length = message.len().min(MESSAGE);
        // SAFETY: inside the shared page, in a slot the consumer has finished
        // with. Volatile, because the consumer may read it at any time.
        unsafe {
            (slot as *mut u32).write_volatile(length as u32);
            for (k, &byte) in message[..length].iter().enumerate() {
                ((slot + 4 + k) as *mut u8).write_volatile(byte);
            }
        }
        self.ring.index(HEAD).store(head.wrapping_add(1), Release);
        signal(self.ready)?;
        Ok(())
    }

    /// Waits until the consumer has taken every message.
    pub fn flush(&self) -> Result<(), ChannelError> {
        let head = self.ring.index(HEAD).load(Relaxed);
        while self.used(head)? > 0 {
            wait(self.space)?;
        }
        Ok(())
    }
}

pub struct Consumer {
    ring: Ring,
    /// Our own copy, so the producer cannot make us reread slots.
    tail: u32,
    ready: u64,
    space: u64,
}

impl Consumer {
    /// # Safety
    /// `base` must be a mapped, writable page that only the producer shares,
    /// zeroed before either side used it, and that stays mapped while this exists.
    pub unsafe fn new(base: usize, ready: u64, space: u64) -> Self {
        Consumer {
            ring: Ring { base },
            tail: 0,
            ready,
            space,
        }
    }

    /// Waits for a message, copies it into `out`, and returns its length.
    pub fn receive(&mut self, out: &mut [u8; MESSAGE]) -> Result<usize, ChannelError> {
        loop {
            let available = self.ring.index(HEAD).load(Acquire).wrapping_sub(self.tail);
            if available > CAPACITY {
                return Err(ChannelError::Corrupt);
            }
            if available > 0 {
                break;
            }
            wait(self.ready)?;
        }
        let slot = self.ring.slot(self.tail);
        // SAFETY: inside the shared page. The length is read once, then checked.
        let length = unsafe { (slot as *const u32).read_volatile() } as usize;
        if length > MESSAGE {
            return Err(ChannelError::Corrupt);
        }
        for (k, byte) in out[..length].iter_mut().enumerate() {
            // SAFETY: as above.
            *byte = unsafe { ((slot + 4 + k) as *const u8).read_volatile() };
        }
        self.tail = self.tail.wrapping_add(1);
        self.ring.index(TAIL).store(self.tail, Release);
        signal(self.space)?;
        Ok(length)
    }
}
