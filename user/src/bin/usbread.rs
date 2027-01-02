//! Reads a stick for the shell (`docs/design-one-kernel.md` 3.1 and 3.2). A
//! stick is hostile input, and this program alone parses it: its only
//! capabilities are a block session on that stick and the shell's calls.
//!
//! The root task starts one for each `usbdisk` that serves, and ends both
//! together, so nothing one stick did to it reaches the next. Slots as
//! `user::stick::wiring` says. It writes nothing: its disk has no write
//! (`nacre_stick::disk`), and `usbdisk` is built without one.
//!
//! The caller's buffer is touched only through `user::guarded`. A disk call
//! that was not answered leaves the block buffer alone until a new `OPEN` of
//! the block session was (`nacre_stick::disk`).

#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use core::cell::RefCell;
use core::sync::atomic::{fence, Ordering};

use nacre_blk::{answer, op};
use nacre_fat::MAX_TRANSFER;
use nacre_stick::disk::{Disk, Wire};
use nacre_stick::server::{Buffer, Limit, Server, BUFFERS};
use nacre_stick::Status;
use user::stick::{wiring, BUFFER};
use user::{
    allocate, call, clock, create_reply, delete, guarded, map, println, receive, reply, signal, Message, BUDGET, NO_SLOT,
};

/// The block session's buffer.
const AT: Spot = user::spot!(0xb000_0000, PAGES * 4096);
/// The callers' buffers, each in a place of its own ([`Server::takes`]): the
/// shell's in the first, then the programs'.
const CALLER: Spot = user::spot!(0xb800_0000, 64 << 20);
const APART: usize = 1 << 20;
/// The block session's buffer: one transfer of the FAT code.
const PAGES: usize = MAX_TRANSFER / 4096;
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;
/// The longest wait without a word to the root task.
const BEAT_NS: u64 = 1_000_000_000;
/// The page where the Pearl partition is said.
const REPORT_AT: Spot = user::spot!(0xbd00_0000, 4096);

user::program!(main);

fn main(argument: usize) {
    for slot in [wiring::DRIVER, wiring::STICK, wiring::ALIVE, wiring::UNREADABLE, wiring::PEARL, wiring::REPORT] {
        user::slots::reserve(slot);
    }
    #[cfg(feature = "stick-save")]
    user::slots::reserve(wiring::SWITCH);
    #[cfg(feature = "usb-crash-test")]
    user::slots::reserve(wiring::TEST);
    // The argument is the USB port of the stick, as `usb-net=` writes one; in
    // a kernel that saves to sticks, above its 32 bits, the second since the
    // start of the clock before which no save may be asked for.
    if let Err(what) = run(argument as u64) {
        println!("usbread: WRONG, {what}");
    }
}

/// The calls of the block session, and its buffer at `AT`.
struct Driver {
    /// The buffer's capability, kept to open the session again.
    buffer: u16,
    /// A call since [`Wire::unanswered`] last said so got no answer in time.
    late: bool,
}

impl Driver {
    fn ask(&mut self, message: &Message) -> Option<Message> {
        match call(wiring::DRIVER, message, 0, clock().saturating_add(PATIENCE_NS)) {
            Ok(answered) => (answered.label == answer::OK).then_some(answered),
            Err(error) => {
                self.late |= error == user::Error::TimedOut;
                None
            }
        }
    }
}

impl Wire for Driver {
    fn open(&mut self) -> bool {
        let open = Message::new(op::OPEN, [PAGES as u64, 0, 0, 0]).with_capabilities(&[self.buffer], false);
        self.ask(&open).is_some()
    }

    fn call(&mut self, label: u32, words: [u64; 4]) -> Option<[u64; 4]> {
        self.ask(&Message::new(label, words)).map(|answered| answered.words)
    }

    fn copy_in(&mut self, into: &mut [u8]) {
        fence(Ordering::Acquire);
        let len = into.len().min(MAX_TRANSFER);
        // SAFETY: the buffer is `MAX_TRANSFER` bytes mapped at `AT`, which
        // `len` is no more than; the driver answered, so it writes it no more.
        unsafe { core::ptr::copy_nonoverlapping(AT.here() as *const u8, into.as_mut_ptr(), len) };
    }

    fn unanswered(&mut self) -> bool {
        core::mem::take(&mut self.late)
    }
}

/// A caller's buffer, mapped in its place of `CALLER` while this is there.
struct Theirs {
    slot: u64,
    /// Where it is, from `CALLER`.
    from: usize,
}

/// A copy that found the buffer gone. One that faulted elsewhere is this
/// program's own fault, which would have ended it.
fn lost(lost: guarded::Lost) {
    assert!(lost.within(CALLER.here(), BUFFERS * APART), "usbread: a copy went outside the callers' buffers");
}

impl Theirs {
    /// Maps the memory in `slot`, if it is 16 pages of memory; else the
    /// capability is given up.
    fn map(slot: u64, place: usize) -> Option<Theirs> {
        let from = place * APART;
        if map(slot, CALLER.part(from, BUFFER)).is_err() {
            let _ = delete(slot);
            return None;
        }
        let theirs = Theirs { slot, from };
        let start = CALLER.here() + from;
        let mut last = [0];
        // SAFETY: what is mapped there is the caller's object, and nothing is
        // past it: the copies are the guarded ones.
        let whole = unsafe { guarded::copy_in((start + BUFFER - 1) as *const u8, &mut last) }.is_ok();
        // A longer one would take more of this program's address space.
        // SAFETY: as above.
        let longer = unsafe { guarded::reaches_past(start, BUFFER) };
        (whole && !longer).then_some(())?;
        Some(theirs)
    }
}

impl Buffer for Theirs {
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()> {
        let len = into.len().min(BUFFER);
        // SAFETY: `len` bytes of the caller's buffer at `CALLER`, or gone,
        // which the copy answers; `into` is this program's own.
        unsafe { guarded::copy_in((CALLER.here() + self.from) as *const u8, &mut into[..len]) }.map_err(lost)
    }

    fn copy_out(&mut self, from: &[u8]) -> Result<(), ()> {
        let len = from.len().min(BUFFER);
        // SAFETY: as in `copy_in`, written this time.
        unsafe { guarded::copy_out(&from[..len], (CALLER.here() + self.from) as *mut u8) }.map_err(lost)
    }
}

impl Drop for Theirs {
    fn drop(&mut self) {
        // Deleting the capability removes the mapping, if it is there.
        let _ = delete(self.slot);
    }
}

/// Test only, in `full-crash`: a `LIST` of a folder of one of these names ends
/// this program, or has the root task end its `usbdisk`, with the call taken.
/// A file of one of those names does it in the middle of a copy: at the first
/// `READ` a megabyte in or further.
#[cfg(feature = "usb-crash-test")]
fn harm(label: u32, words: [u64; 4], armed: &mut u8) {
    match label {
        nacre_stick::op::LIST => match named(words[1]).as_ref().map(|(path, length)| &path[..*length]) {
            Some(b"CRASH.ME") => end(),
            Some(b"KILL.DSK") => ask(wiring::TEST, "usbdisk"),
            _ => {}
        },
        nacre_stick::op::FILE => {
            *armed = match named(words[1]).as_ref().map(|(path, length)| &path[..*length]) {
                Some(b"END.RD") => 1,
                Some(b"END.DSK") => 2,
                Some(b"END.HC") => 3,
                _ => 0,
            }
        }
        nacre_stick::op::READ if words[1] >= 1 << 20 => match core::mem::take(armed) {
            1 => end(),
            2 => ask(wiring::TEST, "usbdisk"),
            3 => ask(wiring::TEST_CONTROLLER, "xhci"),
            _ => {}
        },
        _ => {}
    }
}

/// The path in the caller's buffer, if it is a short one.
#[cfg(feature = "usb-crash-test")]
fn named(length: u64) -> Option<([u8; 16], usize)> {
    let mut path = [0; 16];
    let length = usize::try_from(length).ok().filter(|&length| length <= path.len())?;
    // SAFETY: the caller's buffer at `CALLER`, or nothing, which the copy
    // answers.
    unsafe { guarded::copy_in(CALLER.here() as *const u8, &mut path[..length]) }.ok()?;
    Some((path, length))
}

#[cfg(feature = "usb-crash-test")]
fn end() {
    println!("usbread: ending, as the test asks");
    user::exit();
}

/// Has the root task end `what`, by signalling `slot`.
#[cfg(feature = "usb-crash-test")]
fn ask(slot: u64, what: &str) {
    println!("usbread: asking for {what} to be ended, as the test asks");
    let _ = signal(slot);
    // The call is not answered: the root task ends this program too.
    if let Ok(never) = user::create_notification(BUDGET) {
        let _ = user::wait_until(never, u64::MAX, clock().saturating_add(10 * BEAT_NS));
    }
}

/// A Pearl partition: says where it is, and waits for the root task to end this program, which it does
/// for a planned end. Nothing is answered meanwhile, and nobody has been given the way here: the root task
/// hands out this reader's endpoint only after it is said not to be a Pearl stick.
fn pearl(place: nacre_fat::Place, disk: &RefCell<Disk<Driver>>) -> Result<(), &'static str> {
    use nacre_fat::Device;
    let (total, logical) = {
        let disk = disk.borrow();
        (disk.blocks(), disk.block_bytes() as u64)
    };
    let report = nacre_stick::pearl::Report { start: place.start, blocks: place.blocks, total, logical, read_only: place.read_only };
    map(wiring::REPORT, REPORT_AT.at(4096)).map_err(|_| "could not map the report")?;
    // The magic last: a page that has it is whole.
    for (n, word) in report.words().iter().enumerate().rev() {
        // SAFETY: the page is 4,096 bytes mapped at `REPORT_AT`; `n` is below `WORDS`, which is far less.
        unsafe { (REPORT_AT.here() as *mut u64).add(n).write_volatile(*word) };
    }
    fence(Ordering::Release);
    println!("usbread: a Pearl partition, blocks {} to {} of {}", place.start, place.start + place.blocks, total);
    let _ = signal(wiring::ALIVE);
    let _ = signal(wiring::PEARL);
    let never = user::create_notification(BUDGET).map_err(|_| "could not make a notification")?;
    loop {
        let _ = signal(wiring::ALIVE);
        let _ = user::wait_until(never, u64::MAX, clock().saturating_add(BEAT_NS));
    }
}

/// Says that this is not a Pearl stick: the page's first word, and the signal.
fn not_pearl() {
    if map(wiring::REPORT, REPORT_AT.at(4096)).is_ok() {
        // SAFETY: the page is 4,096 bytes mapped at `REPORT_AT`.
        unsafe { (REPORT_AT.here() as *mut u64).write_volatile(nacre_stick::pearl::NOT_PEARL) };
        fence(Ordering::Release);
        let _ = signal(wiring::PEARL);
    }
}

fn run(port: u64) -> Result<(), &'static str> {
    guarded::arm().map_err(|_| "could not arm the guarded copies")?;
    let buffer = allocate(PAGES).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT.at(PAGES * 4096)).map_err(|_| "could not map the buffer")?;
    let buffer = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    let disk = RefCell::new(Disk::new(Driver { buffer, late: false })?);
    // The time it started at: no earlier one of this boot had it.
    let number = clock();
    let limit = Limit::new(&clock);
    let mut server = Server::new(&disk, &limit, number);
    server.set_port(port & 0xffff_ffff);
    #[cfg(feature = "stick-save")]
    {
        server.set_saves(nacre_stick::MARKER);
        server.no_saves_before((port >> 32).saturating_mul(1_000_000_000));
    }
    // A Pearl partition is not read here: it is said where it is, and the root task has a file service serve
    // it in this program's place. A mix of a Pearl partition and another volume is refused by the server.
    match server.classify() {
        Ok(nacre_fat::Class::Pearl(place)) => return pearl(place, &disk),
        // Anything else is read here as before: the root task is told, so that it gives up what only a Pearl partition needs.
        _ => not_pearl(),
    }
    let answer_slot = create_reply(BUDGET).map_err(|_| "could not make a reply")?;
    println!("usbread: ready");
    // Before anybody asks: a stick that cannot be read makes way for another.
    let _ = signal(wiring::ALIVE);
    if server.probe() != Status::Ok {
        let _ = signal(wiring::UNREADABLE);
    }
    #[cfg(feature = "usb-crash-test")]
    let mut armed = 0;
    loop {
        // Between requests only: one that does not end is silence, and the
        // root task ends the program for it.
        let _ = signal(wiring::ALIVE);
        let incoming = match receive(wiring::STICK, answer_slot, 1, clock().saturating_add(BEAT_NS)) {
            Ok(incoming) => incoming,
            Err(user::Error::TimedOut) => continue,
            Err(_) => return Err("its endpoint is gone"),
        };
        let (message, badge) = (incoming.message, incoming.badge);
        let slot = message.slots[0];
        let came = (slot != NO_SLOT).then(|| u64::from(slot));
        if !message.called() {
            if let Some(slot) = came {
                let _ = delete(slot);
            }
            continue;
        }
        // Which calls of which badge bring a buffer is the server's to say,
        // and it gives the one before up.
        let brought = came.and_then(|slot| match server.takes(badge, message.label) {
            Some(place) => Theirs::map(slot, place),
            None => {
                let _ = delete(slot);
                None
            }
        });
        #[cfg(feature = "usb-crash-test")]
        if badge == 0 {
            harm(message.label, message.words, &mut armed);
        }
        let (status, words) = server.handle(badge, message.label, message.words, brought);
        // A caller that has ended is not there to hear it.
        let _ = reply(answer_slot, &Message::new(status as u32, words));
        // Once the shell knows: the root task ends this program then.
        #[cfg(feature = "stick-save")]
        if server.leaving() {
            let _ = signal(wiring::SWITCH);
        }
        if disk.borrow().changed() {
            return Err("the disk is not the one the session began on");
        }
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[AT, CALLER, REPORT_AT],
    user::stick::SPOTS,
]));
