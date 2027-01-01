//! The program's files: the one `posix::files::Files` a program has, and what it
//! asks the file service through (docs/plan-rust-std.md, S2). `Files` is the
//! C library's own logic (`posix-logic`), copied in whole: what a path names,
//! which refusals there are, what is durable. What is here is only the wire
//! under it, as `posix/libc/src/fd.rs` and `user/src/files.rs` have it, and
//! the start block's handles.
//!
//! One thread, as everything of `std` here (`pal/mod.rs`): the state is one
//! static that a call takes for its time, and a call made while another holds
//! it (a panic message that reads a file, say) answers `EIO` and does nothing.

use core::ffi::c_int;

use super::posix::errno::EIO;
use super::posix::files::{Files, Refused, Wire};
use super::posix::notes;
use super::posix::proto::{BUFFER, VERSION, op, status};
use super::posix::stick::client::{Failed, Link as StickLink};
use super::posix::stick;
use super::rt::{self, Message};
use super::sys::{WINDOWS, started};
use super::{abi, guarded, slots, start};
use crate::cell::UnsafeCell;
use crate::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use crate::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, fence};

/// Where the handed files are mapped, each in a place of its own, and where the
/// notes page is: offsets from the windows' start, as `posix/libc/src/fd.rs`
/// has them.
const FILES: usize = 8;
const FILE_MOST: usize = 16 << 20;
const HANDED: usize = 0x7_4000_0000;
const NOTES: usize = 0x7_5000_0000;
/// Where the buffers of sessions are, a megabyte of addresses each
/// (`user/src/files.rs`).
const BUFFERS: usize = 0xc000_0000;
const SPAN: usize = 1 << 20;

/// How often a request is made again that was answered `LATER`, and how long
/// after (`user/src/files.rs`).
const LATER_TRIES: u32 = 50;
const CHECKPOINT_GAP_NS: u64 = 20_000_000;

/// The places at `BUFFERS` that are taken: a bit each.
static PLACES: AtomicU32 = AtomicU32::new(0);

fn windows() -> usize {
    WINDOWS.load(Relaxed)
}

fn take_place() -> Option<usize> {
    let mut taken = PLACES.load(Relaxed);
    loop {
        let place = (!taken).trailing_zeros() as usize;
        if place >= 32 {
            return None;
        }
        match PLACES.compare_exchange(taken, taken | 1 << place, Relaxed, Relaxed) {
            Ok(_) => return Some(place),
            Err(now) => taken = now,
        }
    }
}

/// Why a request did not do what was asked (`user::files::Error`, as far as
/// the wire needs it).
enum Failure {
    /// The service's answer.
    Status(u32),
    /// The session is lost: what the request did is not known.
    Lost,
    /// Anything else.
    Other,
}

/// An open session of the service: its endpoint, and its buffer, which the
/// service pays for and is mapped at `place`.
struct Session {
    endpoint: u64,
    memory: u64,
    place: usize,
    open: bool,
}

/// The slot of this program's token, plus one; 0 before there is one. An
/// endpoint nobody receives on: the kernel closes it when the program ends, and
/// the service learns so (`user/src/files.rs`, `token`).
static TOKEN: AtomicU32 = AtomicU32::new(0);

fn token() -> Result<u64, rt::Error> {
    match TOKEN.load(Relaxed) {
        0 => {
            let made = rt::create_endpoint(rt::BUDGET)?;
            TOKEN.store(made as u32 + 1, Relaxed);
            Ok(made)
        }
        slot => Ok(u64::from(slot) - 1),
    }
}

/// `guarded::arm`, once.
fn arm() -> Result<(), rt::Error> {
    static ARMED: AtomicBool = AtomicBool::new(false);
    if ARMED.load(Relaxed) {
        return Ok(());
    }
    guarded::arm()?;
    ARMED.store(true, Relaxed);
    Ok(())
}

impl Session {
    fn open(grant: u64) -> Result<Session, Failure> {
        arm().map_err(|_| Failure::Other)?;
        let alive = token().and_then(|token| rt::derive(token, abi::rights::SEND, 0)).map_err(|_| Failure::Other)?;
        let asked = Message::new(op::OPEN, [VERSION, 0, 0, 0]).with_capabilities(&[alive as u16], true);
        let answer = match rt::call_endpoint(grant, &asked, 2, rt::NEVER) {
            Ok(answer) => answer,
            Err(_) => {
                // It was not sent, and is still here.
                let _ = rt::delete(alive);
                return Err(Failure::Other);
            }
        };
        let [endpoint, memory, ..] = answer.slots.map(u64::from);
        if answer.label != status::OK {
            return Err(Failure::Status(answer.label));
        }
        let give_back = |failure| {
            let _ = rt::delete(endpoint);
            let _ = rt::delete(memory);
            failure
        };
        let place = take_place().ok_or_else(|| give_back(Failure::Status(status::FULL)))?;
        if rt::map(memory, windows() + BUFFERS + place * SPAN).is_err() {
            PLACES.fetch_and(!(1 << place), Relaxed);
            return Err(give_back(Failure::Other));
        }
        Ok(Session { endpoint, memory, place, open: true })
    }

    fn base(&self) -> usize {
        windows() + BUFFERS + self.place * SPAN
    }

    /// Gives up this program's side of the session.
    fn drop_side(&mut self) {
        if self.open {
            self.open = false;
            // Deleting the capability removes the mapping, if it is there.
            let _ = rt::delete(self.memory);
            let _ = rt::delete(self.endpoint);
            PLACES.fetch_and(!(1 << self.place), Relaxed);
        }
    }

    /// A copy to or from the buffer failed (`guarded`, the rule for `Lost`).
    fn lost(&mut self, lost: guarded::Lost) -> Failure {
        if !lost.within(self.base(), BUFFER) {
            // Not the buffer: this program's own fault, which a fault would
            // have ended it for.
            panic!("files: a copy went outside the session's buffer, at {:#x}", lost.address);
        }
        self.drop_side();
        Failure::Lost
    }

    fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Failure> {
        for _ in 0..LATER_TRIES {
            match self.request_once(label, words, input) {
                Err(Failure::Status(status::LATER)) => pause(rt::clock().saturating_add(CHECKPOINT_GAP_NS)),
                answer => return answer,
            }
        }
        self.request_once(label, words, input)
    }

    fn request_once(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Failure> {
        if !self.open {
            return Err(Failure::Lost);
        }
        if input.len() > BUFFER {
            return Err(Failure::Other);
        }
        // SAFETY: the buffer is `BUFFER` bytes mapped writable at `base`, or
        // gone, which the copy answers; `input` is this program's own.
        if let Err(lost) = unsafe { guarded::copy_out(input, self.base() as *mut u8) } {
            return Err(self.lost(lost));
        }
        let answer = match rt::call_endpoint(self.endpoint, &Message::new(label, words), 0, rt::NEVER) {
            Ok(answer) => answer,
            Err(rt::Error::Gone | rt::Error::NoCapability) => {
                // The instance ended with this request in flight, or already had.
                self.drop_side();
                return Err(Failure::Lost);
            }
            Err(_) => return Err(Failure::Other),
        };
        if answer.label != status::OK {
            if answer.label == status::NO_SESSION {
                self.drop_side();
            }
            return Err(Failure::Status(answer.label));
        }
        Ok(answer.words)
    }

    fn fetch(&mut self, into: &mut [u8]) -> Result<(), Failure> {
        if !self.open {
            return Err(Failure::Lost);
        }
        if into.len() > BUFFER {
            return Err(Failure::Other);
        }
        // SAFETY: as in `request`, read this time.
        match unsafe { guarded::copy_in(self.base() as *const u8, into) } {
            Ok(()) => Ok(()),
            Err(lost) => Err(self.lost(lost)),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.drop_side();
    }
}

/// Waits until `then`, asleep on a notification nobody signals.
fn pause(then: u64) {
    if let Ok(never) = rt::create_notification(rt::BUDGET) {
        let _ = rt::wait_until(never, u64::MAX, then);
        let _ = rt::delete(never);
    }
    while rt::clock() < then {
        crate::hint::spin_loop();
    }
}

fn refused(failure: Failure) -> Refused {
    match failure {
        Failure::Lost | Failure::Status(status::NO_SESSION) => Refused::Lost,
        Failure::Status(said) => Refused::Status(said),
        Failure::Other => Refused::Status(status::FAILED),
    }
}

/// Where a stick session's buffer is mapped, as an offset from the windows' start: a program has one such session at a time
/// (`user/src/stick.rs`, `AT`).
const STICK_AT: usize = 0xe900_0000;

fn stick_at() -> usize {
    windows() + STICK_AT
}

/// What carries the calls on a stick's reader: the calls and the buffer, as `user/src/stick.rs` has them. The buffer is this
/// program's own memory, so that a reader that dies takes nothing from under it; what the reader put in it is copied out once
/// and then looked at.
pub struct StickShared {
    endpoint: u64,
    memory: u64,
}

fn stick_link(endpoint: u64) -> Result<StickShared, rt::Error> {
    let memory = rt::allocate(stick::PAGES)?;
    // The drop gives the memory back if the map fails.
    let shared = StickShared { endpoint, memory };
    rt::map(memory, stick_at())?;
    Ok(shared)
}

impl StickLink for StickShared {
    fn call(&mut self, label: u32, words: [u64; 4], give: bool) -> Result<(u32, [u64; 4]), Failed> {
        let mut message = Message::new(label, words);
        if give {
            let memory = u16::try_from(self.memory).map_err(|_| Failed::Other)?;
            message = message.with_capabilities(&[memory], false);
        }
        // What was put in the buffer is there before the call says so.
        fence(Release);
        let deadline = rt::clock().saturating_add(stick::answer_wait_ns(label));
        match rt::call_endpoint(self.endpoint, &message, 0, deadline) {
            Ok(answer) => Ok((answer.label, answer.words)),
            Err(rt::Error::Gone | rt::Error::NoCapability) => Err(Failed::Gone),
            Err(rt::Error::TimedOut) => Err(Failed::TimedOut),
            Err(_) => Err(Failed::Other),
        }
    }

    fn put(&mut self, from: &[u8]) {
        let len = from.len().min(stick::BUFFER);
        // SAFETY: the buffer is `BUFFER` bytes of this program's own memory, mapped at `stick_at()` as long as `self` is, and
        // `from` is not part of it.
        unsafe { crate::ptr::copy_nonoverlapping(from.as_ptr(), stick_at() as *mut u8, len) };
    }

    fn take(&mut self, into: &mut [u8]) {
        fence(Acquire);
        let len = into.len().min(stick::BUFFER);
        // SAFETY: as in `put`, read this time.
        unsafe { crate::ptr::copy_nonoverlapping(stick_at() as *const u8, into.as_mut_ptr(), len) };
    }
}

impl Drop for StickShared {
    fn drop(&mut self) {
        // Revoking takes the reader's copy of the memory, and its mapping with it: a call that is still running writes
        // nothing afterwards. Deleting alone removes only this program's own.
        stick::client::give_back(
            || {
                let _ = rt::revoke(self.memory);
            },
            || {
                let _ = rt::delete(self.memory);
            },
        );
    }
}

/// The session of the grant of folders (`posix/libc/src/fd.rs`, `Link`).
pub struct Link {
    /// The capability a session is opened through.
    grant: u64,
    session: Option<Session>,
    /// The capability for folders of a stick; 0: none.
    stick: u64,
}

impl Wire for Link {
    type Stick = StickShared;

    fn stick(&mut self) -> Result<StickShared, Refused> {
        stick_link(self.stick).map_err(|_| Refused::Status(status::FAILED))
    }

    fn clock(&mut self) -> u64 {
        rt::clock()
    }

    fn wait(&mut self, ns: u64) {
        pause(rt::clock().saturating_add(ns));
    }

    fn connect(&mut self) -> Result<(), Refused> {
        self.session = None;
        self.session = Some(Session::open(self.grant).map_err(refused)?);
        Ok(())
    }

    fn request(&mut self, label: u32, words: [u64; 4], input: &[u8]) -> Result<[u64; 4], Refused> {
        self.session.as_mut().ok_or(Refused::Lost)?.request(label, words, input).map_err(refused)
    }

    fn fetch(&mut self, into: &mut [u8]) -> Result<(), Refused> {
        self.session.as_mut().ok_or(Refused::Lost)?.fetch(into).map_err(refused)
    }
}

struct State {
    files: Files<'static, Link>,
    /// The start block's handles are taken in.
    adopted: bool,
    /// They could not be: every call answers `EIO`, as a C program whose start fails does not run.
    failed: bool,
}

struct Global {
    locked: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: `locked` gives one caller at a time the state.
unsafe impl Sync for Global {}

static GLOBAL: Global = Global {
    locked: AtomicBool::new(false),
    state: UnsafeCell::new(State { files: Files::new(Link { grant: 0, session: None, stick: 0 }), adopted: false, failed: false }),
};

/// Maps the files of the start block and notes its paths, as `posix/libc/src/fd.rs` `adopt`: `false` if a handed
/// file or the notes page cannot be mapped (then every call answers `EIO`).
fn adopt(state: &mut State) -> bool {
    let Some(block) = started() else { return true };
    for handle in block.handles() {
        slots::reserve(handle.slot);
    }
    let handed = block.handles().filter(|h| h.kind == start::kind::FILE);
    for (i, handle) in handed.take(FILES).enumerate() {
        let at = windows() + HANDED + i * FILE_MOST;
        if rt::map(handle.slot, at).is_err() {
            return false;
        }
        // SAFETY: the object is mapped there and starts with its length; the
        // parent that made it is this program's authority, and nothing writes
        // it: the capability has no write right.
        let bytes = unsafe {
            let base = at as *const u8;
            let length = base.cast::<u64>().read() as usize;
            crate::slice::from_raw_parts(base.add(8), length.min(FILE_MOST - 8))
        };
        state.files.add_file(handle.name.as_bytes(), bytes);
    }
    for handle in block.handles() {
        let write = handle.kind == start::kind::PATH_WRITE;
        if write || handle.kind == start::kind::PATH {
            state.files.wire().grant = handle.slot;
            state.files.add_root(handle.name.as_bytes(), write);
        }
        // A folder of a stick, read only: its reader is asked through the capability of the handle.
        if handle.kind == start::kind::STICK_PATH {
            state.files.wire().stick = handle.slot;
            state.files.add_stick_root(handle.name.as_bytes());
        }
        if handle.kind == start::kind::NOTES {
            if rt::map(handle.slot, windows() + NOTES).is_err() {
                return false;
            }
            // SAFETY: a page is mapped there, to be written, for as long as the
            // program runs, and nothing else here refers to it.
            let page = unsafe { crate::slice::from_raw_parts_mut((windows() + NOTES) as *mut u8, notes::BYTES) };
            state.files.set_notes(page);
        }
    }
    true
}

/// `f` with the program's files, or `EIO` if another call holds them.
pub fn with<T>(f: impl FnOnce(&mut Files<'static, Link>) -> Result<T, c_int>) -> Result<T, c_int> {
    if GLOBAL.locked.compare_exchange(false, true, Acquire, Relaxed).is_err() {
        return Err(EIO);
    }
    // SAFETY: the lock is held.
    let state = unsafe { &mut *GLOBAL.state.get() };
    if !state.adopted {
        state.adopted = true;
        state.failed = !adopt(state);
    }
    if state.failed {
        GLOBAL.locked.store(false, Release);
        return Err(EIO);
    }
    let result = f(&mut state.files);
    GLOBAL.locked.store(false, Release);
    result
}

/// Before the program ends: what was removed while open is gone
/// (`posix/libc/src/fd.rs`, `flush`). Nothing if another call holds the files, or none was ever asked for.
pub fn close_all() {
    if GLOBAL.locked.compare_exchange(false, true, Acquire, Relaxed).is_err() {
        return;
    }
    // SAFETY: the lock is held.
    let state = unsafe { &mut *GLOBAL.state.get() };
    // A program that never asked for a file has nothing to close.
    if state.adopted {
        state.files.close_all();
    }
    GLOBAL.locked.store(false, Release);
}

/// The number of the last error the file layer made: what `io::Error::last_os_error()` says (`sys/io/error/nacre.rs`), as C's
/// variable does. A program has one thread, so one number is enough.
static LAST_ERRNO: AtomicI32 = AtomicI32::new(0);

pub fn note_errno(code: i32) {
    LAST_ERRNO.store(code, Relaxed);
}

pub fn last_errno() -> i32 {
    LAST_ERRNO.load(Relaxed)
}
