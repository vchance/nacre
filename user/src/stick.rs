//! The calls on a stick (`docs/design-one-kernel.md` 3.2): the shell's side,
//! and where the root task puts things for `usbread`. The messages, their
//! limits and the checks of every answer are `nacre-stick`'s, which has no
//! system calls; here are the calls and the buffer.
//!
//! The buffer is this program's own memory, so that a `usbread` that dies
//! takes nothing from under it. `usbread` may write to it at any time: what is
//! in it is copied out once, and then looked at.

use crate::mapping::Spot;
use core::sync::atomic::{fence, Ordering};

use nacre_stick::client::give_back;
pub use nacre_stick::client::{Client, Error, Failed, Link};
pub use nacre_stick::{op, typed, Entry, Facts, Seen, Status, ANSWER_WAIT_NS, BUFFER, MAX_FILE, MAX_PATH, PAGES};

use crate::{allocate, call, clock, delete, map, revoke, Message};

/// Where the root task puts things.
pub mod wiring {
    /// `usbread`'s block session on its `usbdisk`, to send and to give, with
    /// the badge of a client that reads.
    pub const DRIVER: u64 = 0;
    /// The stick endpoint, which `usbread` receives on.
    pub const STICK: u64 = 1;
    /// What `usbread` signals between requests to say that it is alive.
    pub const ALIVE: u64 = 2;
    /// What `usbread` signals once, at its start, if the volume cannot be read:
    /// the stick may then make way for another.
    pub const UNREADABLE: u64 = 3;
    /// In the test kernel `full-crash` alone: signalled by `usbread` to have its
    /// `usbdisk` ended while it lists.
    pub const TEST: u64 = 5;
    /// The same for `xhci`.
    pub const TEST_CONTROLLER: u64 = 6;
    /// The shell's capability to call the stick endpoint: to send, and to
    /// give, for `OPEN` carries the buffer's capability.
    pub const SHELL: u64 = 4;
}

/// Where the buffer is mapped: a program has one session at a time.
const AT: Spot = crate::spot!(0xe900_0000, 16 << 20);

/// An open session's calls and buffer.
pub struct Shared {
    endpoint: u64,
    memory: u64,
}

/// An open session.
pub type Session = Client<Shared>;

/// Opens the stick through `endpoint`.
pub fn open(endpoint: u64) -> Result<Session, Error> {
    look(endpoint).map_err(|(error, _)| error)
}

/// The same, and with a refusal the USB port it was said of (0: none).
pub fn look(endpoint: u64) -> Result<Session, (Error, u32)> {
    let failed = |_| (Error::Call(Failed::Other), 0);
    let memory = allocate(PAGES).map_err(failed)?;
    let shared = Shared { endpoint, memory };
    map(memory, AT.at(PAGES * 4096)).map_err(failed)?;
    Client::look(shared)
}

impl Link for Shared {
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed> {
        let mut message = Message::new(label, words);
        if give {
            let memory = u16::try_from(self.memory).map_err(|_| Failed::Other)?;
            message = message.with_capabilities(&[memory], false);
        }
        // What was put in the buffer is there before the call says so.
        fence(Ordering::Release);
        match call(self.endpoint, &message, 0, clock().saturating_add(ANSWER_WAIT_NS)) {
            Ok(answer) => Ok((answer.label, answer.words)),
            Err(crate::Error::Gone | crate::Error::NoCapability) => Err(Failed::Gone),
            Err(crate::Error::TimedOut) => Err(Failed::TimedOut),
            Err(_) => Err(Failed::Other),
        }
    }

    fn put(&mut self, from: &[u8]) {
        let len = from.len().min(BUFFER);
        // SAFETY: the buffer is `BUFFER` bytes of this program's own memory,
        // mapped at `AT` as long as `self` is, and `from` is not part of it.
        unsafe { core::ptr::copy_nonoverlapping(from.as_ptr(), AT.here() as *mut u8, len) };
    }

    fn take(&mut self, into: &mut [u8]) {
        fence(Ordering::Acquire);
        let len = into.len().min(BUFFER);
        // SAFETY: as in `put`, read this time.
        unsafe { core::ptr::copy_nonoverlapping(AT.here() as *const u8, into.as_mut_ptr(), len) };
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Revoking takes `usbread`'s copy of the memory, and its mapping with
        // it: a call that is still running writes nothing afterwards. Deleting
        // alone removes only this program's own.
        give_back(
            || {
                let _ = revoke(self.memory);
            },
            || {
                let _ = delete(self.memory);
            },
        );
    }
}

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[AT];
