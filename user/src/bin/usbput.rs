//! Writes one file of the shell's to a stick (`docs/design-stick-write.md`).
//! Only in the kernel `full-save` (the feature `stick-save`).
//!
//! The root task starts it in `usbread`'s place when the shell has asked for a
//! save, on a `usbdisk` of its own, with the one badge that may write, and
//! ends both when it says that it is done. So the right to write a stick is
//! there for one save and no longer, and the program that parses every stick
//! put in has none.
//!
//! Slots as `user::stick::wiring` says. What it does with a call is
//! `nacre_report::put`'s. The shell's buffer is touched only through
//! `user::guarded`; after a disk call that timed out the block buffer is not
//! touched until a new `OPEN` succeeded (`nacre_report::Session`).

#![no_std]
#![no_main]

extern crate alloc;

use user::mapping::Spot;
use core::sync::atomic::{fence, Ordering};

use nacre_blk::{answer, op};
use nacre_fat::MAX_TRANSFER;
use nacre_report::put::Put;
use nacre_report::{Session, Wire};
use nacre_stick::server::Buffer;
use nacre_stick::MAX_SAVE;
use user::stick::{wiring, BUFFER};
use user::{
    allocate, call, clock, create_reply, delete, guarded, map, println, receive, reply, signal, Message, BUDGET, NO_SLOT,
};

/// The block session's buffer.
const AT: Spot = user::spot!(0xb000_0000, PAGES * 4096);
/// The shell's buffer.
const CALLER: Spot = user::spot!(0xb800_0000, 1 << 20);
/// The file, whole before anything on the stick changes.
const FILE: Spot = user::spot!(0xb900_0000, MAX_SAVE);
/// The block session's buffer: one transfer of the FAT code.
const PAGES: usize = MAX_TRANSFER / 4096;
const PATIENCE_NS: u64 = nacre_blk::DRIVER_CALL_WAIT_NS;
/// The longest wait without a word to the root task.
const BEAT_NS: u64 = 1_000_000_000;

user::program!(main);

fn main(_argument: usize) {
    for slot in [wiring::DRIVER, wiring::STICK, wiring::ALIVE, wiring::SWITCH] {
        user::slots::reserve(slot);
    }
    #[cfg(feature = "usb-crash-test")]
    for slot in [wiring::TEST, wiring::TEST_CONTROLLER] {
        user::slots::reserve(slot);
    }
    if let Err(what) = run() {
        println!("usbput: WRONG, {what}");
    }
}

/// The calls of the block session, and its buffer at `AT`.
struct Driver {
    /// The buffer's capability, kept to open the session again.
    buffer: u16,
    /// A call since [`Wire::unanswered`] last said so got no answer in time.
    late: bool,
    /// The last call was answered `UNSUPPORTED`.
    unsupported: bool,
}

impl Driver {
    fn ask(&mut self, message: &Message) -> Option<Message> {
        self.unsupported = false;
        match call(wiring::DRIVER, message, 0, clock().saturating_add(PATIENCE_NS)) {
            Ok(answered) => {
                self.unsupported = answered.label == answer::UNSUPPORTED;
                (answered.label == answer::OK).then_some(answered)
            }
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
        #[cfg(feature = "usb-crash-test")]
        harm::at_disk_call(label);
        self.ask(&Message::new(label, words)).map(|answered| answered.words)
    }

    fn copy_in(&mut self, into: &mut [u8]) {
        fence(Ordering::Acquire);
        let len = into.len().min(MAX_TRANSFER);
        // SAFETY: the buffer is `MAX_TRANSFER` bytes mapped at `AT`, which
        // `len` is no more than; the driver answered, so it writes it no more.
        unsafe { core::ptr::copy_nonoverlapping(AT.here() as *const u8, into.as_mut_ptr(), len) };
    }

    fn copy_out(&mut self, from: &[u8]) {
        let len = from.len().min(MAX_TRANSFER);
        // SAFETY: as in `copy_in`; no request of this session is in flight.
        unsafe { core::ptr::copy_nonoverlapping(from.as_ptr(), AT.here() as *mut u8, len) };
        fence(Ordering::Release);
    }

    fn unanswered(&mut self) -> bool {
        core::mem::take(&mut self.late)
    }

    fn unsupported(&self) -> bool {
        self.unsupported
    }
}

/// The shell's buffer, mapped at `CALLER` while this is there. There is one at
/// a time: a second `BEGIN` ends the save, and is not mapped before.
struct Theirs {
    slot: u64,
}

/// A copy that found the buffer gone. One that faulted elsewhere is this
/// program's own fault, which would have ended it.
fn lost(lost: guarded::Lost) {
    assert!(lost.within(CALLER.here(), BUFFER), "usbput: a copy went outside the shell's buffer");
}

impl Theirs {
    /// Maps the memory in `slot`, if it is 16 pages of memory; else the
    /// capability is given up.
    fn map(slot: u64) -> Option<Theirs> {
        if map(slot, CALLER.part(0, BUFFER)).is_err() {
            let _ = delete(slot);
            return None;
        }
        let theirs = Theirs { slot };
        let mut last = [0];
        // SAFETY: what is mapped there is the caller's object, and nothing is
        // past it: the copies are the guarded ones.
        let whole = unsafe { guarded::copy_in((CALLER.here() + BUFFER - 1) as *const u8, &mut last) }.is_ok();
        // SAFETY: as above.
        let longer = unsafe { guarded::reaches_past(CALLER.here(), BUFFER) };
        (whole && !longer).then_some(theirs)
    }
}

impl Buffer for Theirs {
    fn copy_in(&mut self, into: &mut [u8]) -> Result<(), ()> {
        let len = into.len().min(BUFFER);
        // SAFETY: `len` bytes of the caller's buffer at `CALLER`, or gone,
        // which the copy answers; `into` is this program's own.
        unsafe { guarded::copy_in(CALLER.here() as *const u8, &mut into[..len]) }.map_err(lost)
    }

    /// Nothing is written to the shell's memory.
    fn copy_out(&mut self, _: &[u8]) -> Result<(), ()> {
        Err(())
    }
}

impl Drop for Theirs {
    fn drop(&mut self) {
        // Deleting the capability removes the mapping, if it is there.
        let _ = delete(self.slot);
    }
}

/// Test only, in `full-save-crash`: what a file of one of these names does
/// while it is saved.
#[cfg(feature = "usb-crash-test")]
mod harm {
    use core::sync::atomic::{AtomicU32, Ordering::SeqCst};

    use nacre_blk::op;
    use user::stick::wiring;
    use user::{clock, create_notification, guarded, println, signal, wait_until, BUDGET};

    static WHICH: AtomicU32 = AtomicU32::new(0);
    static WRITES: AtomicU32 = AtomicU32::new(0);

    fn for_ever() {
        while let Ok(never) = create_notification(BUDGET) {
            let _ = wait_until(never, u64::MAX, clock().saturating_add(1_000_000_000_000));
        }
    }

    fn end() {
        println!("usbput: ending, as the test asks");
        user::exit();
    }

    /// A call of the shell's that is about to be handled.
    pub fn at_call(label: u32, words: [u64; 4]) {
        match label {
            nacre_stick::op::BEGIN => {
                // The first file of the list: its size, its name's length, its name.
                let mut entry = [0; 5 + nacre_stick::NAME_MAX];
                let length = (words[2] as usize).min(entry.len());
                // SAFETY: the shell's buffer at `CALLER`, or nothing, which
                // the copy answers.
                let _ = unsafe { guarded::copy_in(super::CALLER.here() as *const u8, &mut entry[..length]) };
                let which = match entry[5..].get(..usize::from(entry[4])).unwrap_or_default() {
                    b"ENDPUT.T" => 1,
                    b"ENDWR.T" => 2,
                    b"HANGWR.T" => 3,
                    b"KILLDSK.T" => 4,
                    b"KILLHC.T" => 5,
                    _ => 0,
                };
                WHICH.store(which, SeqCst);
            }
            nacre_stick::op::PUT if WHICH.load(SeqCst) == 1 => end(),
            _ => {}
        }
    }

    /// The third block written is in the middle of a file.
    pub fn at_disk_call(label: u32) {
        if label != op::WRITE || WRITES.fetch_add(1, SeqCst) != 2 {
            return;
        }
        match WHICH.load(SeqCst) {
            2 => end(),
            3 => {
                println!("usbput: hanging, as the test asks");
                for_ever();
            }
            4 => {
                println!("usbput: asking for usbdisk to be ended, as the test asks");
                let _ = signal(wiring::TEST);
                for_ever();
            }
            5 => {
                println!("usbput: asking for xhci to be ended, as the test asks");
                let _ = signal(wiring::TEST_CONTROLLER);
                for_ever();
            }
            _ => {}
        }
    }
}

fn run() -> Result<(), &'static str> {
    let began = clock();
    guarded::arm().map_err(|_| "could not arm the guarded copies")?;
    let buffer = allocate(PAGES).map_err(|_| "could not allocate the buffer")?;
    map(buffer, AT.at(PAGES * 4096)).map_err(|_| "could not map the buffer")?;
    let buffer = u16::try_from(buffer).map_err(|_| "could not allocate the buffer")?;
    let file = allocate(MAX_SAVE / 4096).map_err(|_| "could not allocate room for the file")?;
    map(file, FILE.at(MAX_SAVE)).map_err(|_| "could not map room for the file")?;
    // SAFETY: `MAX_SAVE` bytes were just mapped writable at `FILE`, for good,
    // and only this slice names them.
    let file = unsafe { core::slice::from_raw_parts_mut(FILE.here() as *mut u8, MAX_SAVE) };
    let mut session = Session::new(Driver { buffer, late: false, unsupported: false })?;
    let answer_slot = create_reply(BUDGET).map_err(|_| "could not make a reply")?;
    println!("usbput: ready");
    let mut put = Put::new(file, clock()).started(began);
    loop {
        // Between requests only: one that does not end is silence, and the
        // root task ends the program for it.
        let _ = signal(wiring::ALIVE);
        // It is not left to this program to end: until the root task has done
        // so, whoever calls is told to ask again.
        if put.over(clock()) {
            let _ = signal(wiring::SWITCH);
        }
        let incoming = match receive(wiring::STICK, answer_slot, 1, clock().saturating_add(BEAT_NS)) {
            Ok(incoming) => incoming,
            Err(user::Error::TimedOut) => continue,
            Err(_) => return Err("the save endpoint is gone"),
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
        let brought = came.and_then(|slot| {
            if put.takes(badge, message.label) {
                return Theirs::map(slot);
            }
            let _ = delete(slot);
            None
        });
        #[cfg(feature = "usb-crash-test")]
        if badge == 0 {
            harm::at_call(message.label, message.words);
        }
        let (status, words) = put.handle(&mut session, badge, message.label, message.words, brought, clock);
        // A caller that has ended is not there to hear it.
        let _ = reply(answer_slot, &Message::new(status as u32, words));
        if session.changed() {
            return Err("the disk is not the one the session began on");
        }
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[AT, CALLER, FILE],
    user::stick::SPOTS,
]));
