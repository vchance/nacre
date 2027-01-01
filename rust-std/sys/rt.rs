//! The calls of `rt/src/lib.rs` that the file layer makes, with the same
//! meanings (docs/plan-rust-std.md, S2): `std` cannot use `rt`, so these few are
//! written again here over `syscall`, and the module `slots` (`rt/src/slots.rs`)
//! and `guarded` (`rt/src/guarded.rs`) are copied in whole. A change to a call
//! belongs in `rt` first.

use super::abi::{self, call, kind, status};
use super::sys::syscall;

/// `rt::Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NoCapability,
    NotPermitted,
    BadAddress,
    Gone,
    Full,
    Occupied,
    OutOfMemory,
    Invalid,
    TimedOut,
    Refused,
    NotReady,
    NotAdmitted,
    Unknown(u64),
}

/// `rt::check`.
pub fn check(code: u64) -> Result<(), Error> {
    match code {
        status::OK => Ok(()),
        status::NO_CAPABILITY => Err(Error::NoCapability),
        status::NOT_PERMITTED => Err(Error::NotPermitted),
        status::BAD_ADDRESS => Err(Error::BadAddress),
        status::GONE => Err(Error::Gone),
        status::FULL => Err(Error::Full),
        status::OCCUPIED => Err(Error::Occupied),
        status::NO_MEMORY => Err(Error::OutOfMemory),
        status::INVALID => Err(Error::Invalid),
        status::TIMED_OUT => Err(Error::TimedOut),
        status::REFUSED => Err(Error::Refused),
        status::NOT_READY => Err(Error::NotReady),
        status::NOT_ADMITTED => Err(Error::NotAdmitted),
        other => Err(Error::Unknown(other)),
    }
}

fn syscall8(number: u64, args: [u64; 8]) -> [u64; 8] {
    // SAFETY: each caller below makes one call that changes no memory but what
    // it says (`map` maps an object where the caller chose), as `rt` does.
    unsafe { syscall(number, args) }
}

/// `rt::syscall`.
fn call4(number: u64, args: [u64; 4]) -> Result<[u64; 2], Error> {
    let [a, b, c, d] = args;
    let [code, first, second, ..] = syscall8(number, [a, b, c, d, 0, 0, 0, 0]);
    check(code).map(|()| [first, second])
}

pub const NEVER: u64 = abi::NEVER;
pub const NO_SLOT: u16 = abi::NO_SLOT as u16;
/// The slot of the program's own budget.
pub const BUDGET: u64 = abi::BUDGET_SLOT as u64;

/// The kernel's monotonic clock, in nanoseconds.
pub fn clock() -> u64 {
    call4(call::CLOCK, [0; 4]).map_or(0, |[now, _]| now)
}

/// `rt::wait_until`.
pub fn wait_until(notification: u64, mask: u64, deadline: u64) -> Result<u64, Error> {
    call4(call::WAIT, [notification, mask, 0, deadline]).map(|[bits, _]| bits)
}

/// `rt::map`, at an address the caller worked out.
pub fn map(memory: u64, address: usize) -> Result<(), Error> {
    call4(call::MAP, [memory, address as u64, 0, 0]).map(drop)
}

/// `rt::delete`.
pub fn delete(slot: u64) -> Result<(), Error> {
    let result = call4(call::DELETE, [slot, 0, 0, 0]).map(drop);
    if matches!(result, Ok(()) | Err(Error::Gone | Error::NoCapability)) {
        super::slots::release(slot);
    }
    result
}

/// `rt::revoke`: deletes every capability derived from the one in `slot`.
pub fn revoke(slot: u64) -> Result<u64, Error> {
    call4(call::REVOKE, [slot, 0, 0, 0]).map(|[count, ..]| count)
}

/// `rt::allocate`: a new memory object of `pages` pages, paid by the program's budget: its slot.
pub fn allocate(pages: usize) -> Result<u64, Error> {
    super::slots::placed(|slot| call4(call::ALLOCATE, [BUDGET, pages as u64, slot, 0]).map(drop))
}

/// `rt::derive`.
pub fn derive(slot: u64, keep: u64, badge: u64) -> Result<u64, Error> {
    super::slots::placed(|destination| call4(call::DERIVE, [slot, keep, badge, destination]).map(drop))
}

fn create(budget: u64, made: u64) -> Result<u64, Error> {
    super::slots::placed(|slot| call4(call::CREATE, [budget, made, slot, 0]).map(drop))
}

/// `rt::create_endpoint`.
pub fn create_endpoint(budget: u64) -> Result<u64, Error> {
    create(budget, kind::ENDPOINT)
}

/// `rt::create_notification`.
pub fn create_notification(budget: u64) -> Result<u64, Error> {
    create(budget, kind::NOTIFICATION)
}

/// Whether the kernel has `RECOVER` (`rt::has_recovery`): asked each time,
/// which is once for a program.
pub fn has_recovery() -> bool {
    let [code, _, _, features, ..] = syscall8(call::VERSION, [0; 8]);
    code == status::OK && features & abi::feature::RECOVERY != 0
}

/// `rt::recover`: the one range of this domain where a data fault is not the
/// end (`rt/src/guarded.rs` owns it).
pub fn recover(start: usize, end: usize, resume: usize) -> Result<(), Error> {
    call4(call::RECOVER, [start as u64, end as u64, resume as u64, 0]).map(drop)
}

/// `rt::Message`: a label, up to four capabilities by slot, four words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Message {
    pub label: u32,
    pub flags: u32,
    pub slots: [u16; 4],
    pub words: [u64; 4],
}

impl Message {
    pub const fn new(label: u32, words: [u64; 4]) -> Self {
        Message { label, flags: 0, slots: [NO_SLOT; 4], words }
    }

    /// With the capabilities in `slots`, moved if `moving`.
    pub fn with_capabilities(mut self, slots: &[u16], moving: bool) -> Self {
        for (to, from) in self.slots.iter_mut().zip(slots) {
            *to = *from;
        }
        if moving {
            self.flags |= (abi::info::MOVE >> abi::info::FLAGS_SHIFT) as u32;
        }
        self
    }

    fn moves(&self) -> bool {
        self.flags & (abi::info::MOVE >> abi::info::FLAGS_SHIFT) as u32 != 0
    }

    fn info(&self) -> u64 {
        u64::from(self.label) | u64::from(self.flags) << abi::info::FLAGS_SHIFT
    }

    fn slots_word(&self) -> u64 {
        self.slots.iter().enumerate().fold(0, |word, (k, &slot)| word | u64::from(slot) << (16 * k))
    }

    fn from_results(results: [u64; 8]) -> Self {
        let [_, info, slots, _, w0, w1, w2, w3] = results;
        Message {
            label: info as u32,
            flags: (info >> abi::info::FLAGS_SHIFT) as u32,
            slots: core::array::from_fn(|k| (slots >> (16 * k)) as u16),
            words: [w0, w1, w2, w3],
        }
    }
}

/// `rt::call`: sends `message` and waits for the answer until `deadline`,
/// which may carry up to `accept` capabilities.
pub fn call_endpoint(endpoint: u64, message: &Message, accept: u64, deadline: u64) -> Result<Message, Error> {
    if accept > abi::MAX_ACCEPT {
        return Err(Error::Invalid);
    }
    let base = super::slots::take_run(accept)?;
    let [m0, m1, m2, m3] = message.words;
    let target = endpoint | accept << abi::ACCEPT_SHIFT | base << abi::RECEIVE_BASE_SHIFT;
    let results = syscall8(call::CALL, [target, message.info(), message.slots_word(), deadline, m0, m1, m2, m3]);
    let answer = check(results[0]).map(|()| Message::from_results(results));
    if answer.is_ok() && message.moves() {
        for &slot in message.slots.iter().filter(|&&slot| slot != NO_SLOT) {
            super::slots::release(u64::from(slot));
        }
    }
    // The slots of the window that nothing landed in are the library's again.
    let kept = answer.as_ref().map(|m| m.slots).unwrap_or([NO_SLOT; 4]);
    for slot in base..base + accept {
        if !kept.iter().any(|&k| u64::from(k) == slot) {
            super::slots::release(slot);
        }
    }
    answer
}

/// `rt::entropy`'s one call: 32 bytes from the generator through `entropy`, or why not (`NotReady` while it is not seeded: it
/// never gives weak bytes, as no flag is asked).
pub fn entropy_read(entropy: u64) -> Result<[u8; abi::entropy::BYTES], Error> {
    let [code, _quality, words @ ..] = syscall8(call::ENTROPY_READ, [entropy, 0, 0, 0, 0, 0, 0, 0]);
    check(code)?;
    let mut bytes = [0; abi::entropy::BYTES];
    for (chunk, word) in bytes.chunks_exact_mut(8).zip(words) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    Ok(bytes)
}
