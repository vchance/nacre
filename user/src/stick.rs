//! The calls on a stick (`docs/design-one-kernel.md` 3.2): the shell's side,
//! and where the root task puts things for `usbread`. The messages, their
//! limits and the checks of every answer are `nacre-stick`'s, which has no
//! system calls; here are the calls and the buffer.
//!
//! The buffer is this program's own memory, so that a `usbread` that dies
//! takes nothing from under it. `usbread` may write to it at any time: what is
//! in it is copied out once, and then looked at.

use crate::mapping::Spot;
use core::sync::atomic::{fence, AtomicU64, Ordering};

use nacre_stick::client::give_back;
pub use nacre_stick::client::{Client, Error, Failed, Link};
pub use nacre_stick::save::{NotSaved, Saving};
pub use nacre_stick::{answer_wait_ns, op, save_name, typed, Entry, Facts, Seen, Status, ANSWER_WAIT_NS, BUFFER, MAX_FILE, MAX_SAVE, MAX_SAVES, MAX_PATH, PAGES, ROOTS, UNGRANT_WAIT_NS};

use crate::{allocate, call, clock, delete, map, revoke, Message, NO_SLOT};

/// No grant is held.
const NO_GRANT: u64 = u64::MAX;
/// The one grant the shell holds on a Pearl stick's file service (`docs/design-pearl-sticks.md` 5): the root task
/// answers `TAKE` with it while the stick is served as a Pearl volume, and revokes what it derived when the stick or
/// its service goes. A newer one replaces the older.
static GRANT: AtomicU64 = AtomicU64::new(NO_GRANT);

/// The capability to call the reader of the stick that is served, as the USB supervisor last gave it. The supervisor takes it back when that
/// reader ends.
static READER: AtomicU64 = AtomicU64::new(NO_GRANT);

/// The slot of the capability to call the stick's reader, if one is held: what the grants for programs are made from and taken back on.
pub fn reader() -> Option<u64> {
    Some(READER.load(Ordering::SeqCst)).filter(|&slot| slot != NO_GRANT)
}

/// Gives the reader's capability up.
pub fn drop_reader() {
    let held = READER.swap(NO_GRANT, Ordering::SeqCst);
    if held != NO_GRANT {
        let _ = delete(held);
    }
}

/// The slot of the grant on a Pearl stick's file service, if the last `TAKE` brought one.
pub fn grant() -> Option<u64> {
    Some(GRANT.load(Ordering::SeqCst)).filter(|&slot| slot != NO_GRANT)
}

/// Gives the grant up: no stick is served as a Pearl volume now.
pub fn drop_grant() {
    let held = GRANT.swap(NO_GRANT, Ordering::SeqCst);
    if held != NO_GRANT {
        let _ = delete(held);
    }
}

fn keep_grant(slot: u64) {
    let old = GRANT.swap(slot, Ordering::SeqCst);
    if old != NO_GRANT && old != slot {
        let _ = delete(old);
    }
}

/// Where the root task puts things.
pub mod wiring {
    /// `usbread`'s block session on its `usbdisk`, to send and to give, with
    /// the badge of a client that reads.
    pub const DRIVER: u64 = 0;
    /// This reader's own endpoint, which `usbread` receives on. `usbput` has
    /// the save endpoint here instead.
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
    /// In a kernel that saves to sticks: signalled by `usbread` when it makes
    /// way, and by `usbput`, which has the other slots as `usbread` does, when
    /// it is done.
    pub const SWITCH: u64 = 7;
    /// What `usbread` signals once if the stick holds one Pearl partition, after it wrote where
    /// it is in [`REPORT`].
    pub const PEARL: u64 = 8;
    /// A page of memory, to read and write, for the Pearl partition's place
    /// (`nacre_stick::pearl`).
    pub const REPORT: u64 = 9;
    /// The shell's capability to call the stick endpoint, on which the USB
    /// supervisor alone receives (`docs/plan-more-programs.md` 5.2): which
    /// sticks are there, the way to the one that is served, and an eject. The
    /// reader's own endpoint and a Pearl volume's grant come from `TAKE`.
    pub const SHELL: u64 = 4;
    /// In a kernel that saves to sticks, the shell's capability to call the
    /// save endpoint, on which only `usbput` and the USB supervisor receive:
    /// a `usbread` that a stick has captured is not asked to save, and does
    /// not see the file (`docs/design-stick-write.md` 1).
    pub const SHELL_SAVE: u64 = 5;
    const _: () = assert!((SHELL_SAVE as usize) < abi::boot::IMAGE_SLOTS);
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

/// Which sticks are there, asked of the USB supervisor on `endpoint` (`nacre_stick::list`): one call for each, at most [`nacre_stick::list::MOST`],
/// each for a moment. What it says, and nothing where it does not answer; every answer is checked. The second: the list was heard whole.
/// The third: there are more than it can hold.
pub fn which(endpoint: u64) -> (alloc::vec::Vec<nacre_stick::list::Listed>, bool, bool) {
    use nacre_stick::list;
    let mut found = alloc::vec::Vec::new();
    // Whether the list was heard whole: every one of the number it says, or its end.
    let mut whole = false;
    let mut cut = false;
    for index in 0..list::MOST {
        let asked = Message::new(list::WHICH, [index as u64, 0, 0, 0]);
        // The first answer may wait for the supervisor's pass; the rest follow at once.
        let wait = if index == 0 { list::FIRST_WAIT_NS } else { list::WAIT_NS };
        let Ok(answer) = call(endpoint, &asked, 0, clock().saturating_add(wait)) else {
            break;
        };
        let Some((count, at, one, more)) = (answer.label == list::OK).then(|| list::decode(answer.words)).flatten() else {
            break;
        };
        if at != index {
            break;
        }
        found.push(one);
        cut = more;
        if found.len() >= count {
            whole = true;
            break;
        }
    }
    (found, whole, cut)
}

/// The endpoint alone, for a call that needs no buffer.
struct Bare(u64);

impl Link for Bare {
    fn call(&mut self, label: u32, words: [u64; 4], _: bool) -> Result<(u32, [u64; 4]), Failed> {
        answered(self.0, &Message::new(label, words), UNGRANT_WAIT_NS)
    }

    fn put(&mut self, _: &[u8]) {}

    fn take(&mut self, _: &mut [u8]) {}
}

/// Asks the USB supervisor on `endpoint` for the way to the stick (`op::TAKE`) and keeps what comes: the capability to call its reader, which
/// is returned, or the grant on a Pearl volume's file service, with the answer `Pearl`. Nothing else that is brought is kept.
fn take(endpoint: u64) -> Result<u64, (Error, u32)> {
    let asked = Message::new(op::TAKE, [0; 4]);
    let until = clock().saturating_add(answer_wait_ns(op::OPEN));
    let answer = loop {
        let answer = call(endpoint, &asked, 1, until).map_err(|error| {
            let failed = match error {
                crate::Error::Gone | crate::Error::NoCapability => Failed::Gone,
                crate::Error::TimedOut => Failed::TimedOut,
                _ => Failed::Other,
            };
            (Error::Call(failed), 0)
        })?;
        // The stick's reader has not said yet what it reads: asked again, for as long as one call would be waited for.
        if Status::of(answer.label) != Some(Status::Later) || clock() >= until {
            break answer;
        }
        ask_again_soon();
    };
    let brought = Some(answer.slots[0]).filter(|&slot| slot != NO_SLOT).map(u64::from);
    let port = u32::try_from(answer.words[3]).unwrap_or(0);
    match (Status::of(answer.label), brought) {
        (Some(Status::Ok), Some(reader)) => {
            drop_grant();
            drop_reader();
            READER.store(reader, Ordering::SeqCst);
            Ok(reader)
        }
        (Some(Status::Pearl), Some(grant)) => {
            drop_reader();
            keep_grant(grant);
            Err((Error::Status(Status::Pearl), port))
        }
        (status, brought) => {
            if let Some(slot) = brought {
                let _ = delete(slot);
            }
            // `Ok` or `Pearl` with nothing brought is no answer.
            let error = match status {
                Some(Status::Ok | Status::Pearl) | None => Error::Answer,
                Some(status) => Error::Status(status),
            };
            Err((error, port))
        }
    }
}

fn answered(endpoint: u64, message: &Message, within: u64) -> Result<(u32, [u64; 4]), Failed> {
    match call(endpoint, message, 0, clock().saturating_add(within)) {
        Ok(answer) => Ok((answer.label, answer.words)),
        Err(crate::Error::Gone | crate::Error::NoCapability) => Err(Failed::Gone),
        Err(crate::Error::TimedOut) => Err(Failed::TimedOut),
        Err(_) => Err(Failed::Other),
    }
}

/// The wait before the supervisor is asked again after `Later`: its answer comes at its next look, so this only keeps the asks apart.
fn ask_again_soon() {
    let then = clock().saturating_add(100_000_000);
    if let Ok(never) = crate::create_notification(crate::BUDGET) {
        let _ = crate::wait_until(never, u64::MAX, then);
        let _ = delete(never);
    }
}

/// One round of an eject of the Pearl stick served behind `endpoint`. While the stick's reader has not said what it reads, the same ask is
/// made again, for as long as one call would be waited for.
pub fn eject(endpoint: u64, repeat: bool) -> Result<nacre_stick::client::Ejecting, Error> {
    let until = clock().saturating_add(UNGRANT_WAIT_NS);
    loop {
        let answer = nacre_stick::client::eject(&mut Bare(endpoint), repeat);
        if answer != Err(Error::Status(Status::Later)) || clock() >= until {
            return answer;
        }
        ask_again_soon();
    }
}

/// Takes the grant `number` back.
pub fn ungrant(endpoint: u64, number: u64) -> Result<(), Error> {
    nacre_stick::client::ungrant(&mut Bare(endpoint), number)
}

/// A link with a buffer of its own: a program's, through the capability it was
/// handed for folders of a stick, which `Client::attach` takes; and the
/// shell's to `usbput`.
pub fn link(endpoint: u64) -> Result<Shared, crate::Error> {
    shared(endpoint)
}

fn shared(endpoint: u64) -> Result<Shared, crate::Error> {
    let memory = allocate(PAGES)?;
    let shared = Shared { endpoint, memory };
    map(memory, AT.at(PAGES * 4096))?;
    Ok(shared)
}

/// Opens the stick through `endpoint`.
pub fn open(endpoint: u64) -> Result<Session, Error> {
    look(endpoint).map_err(|(error, _)| error)
}

/// The same, and with a refusal the USB port it was said of (0: none). `endpoint` is the USB supervisor's: the reader's own, once given, is
/// asked first, and its end (the stick pulled, ejected or switched) has the supervisor asked again.
pub fn look(endpoint: u64) -> Result<Session, (Error, u32)> {
    let session = |reader| Client::look(shared(reader).map_err(|_| (Error::Call(Failed::Other), 0))?);
    if let Some(held) = reader() {
        match session(held) {
            Err((Error::Call(Failed::Gone), _)) => drop_reader(),
            other => return other,
        }
    }
    session(take(endpoint)?)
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
        answered(self.endpoint, &message, answer_wait_ns(label))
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
