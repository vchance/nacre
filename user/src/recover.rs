//! The test of unmap notices and recoverable faults (`docs/ipc.md` 4.15,
//! step 9), which the `threads` program runs after its other tests.
//!
//! This program plays a service. First alone: it maps memory through a
//! capability that is then revoked, as a client taking its memory back
//! would, and its next guarded copy answers an error with the address, and
//! the mapping's notice is there. Then with a thread, as a service has: the
//! memory is paid for by a budget split off for a client, a thread copies
//! from it without pause, and the budget is destroyed under it, which is how
//! a client ends. The thread must run on, see the copy fail, find the
//! notice, and say so; were the fault not recovered, the kernel would end
//! the whole program, and none of the lines after would be printed.
use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::SeqCst;

use crate::guarded::{self, Lost};
use crate::rights::{READ, WRITE};
use crate::{
    BUDGET, Error, allocate, allocate_from, clock, create_notification, delete, derive, destroy,
    map, map_with_notice, println, revoke, signal, split, thread_create, thread_exit,
    thread_start, wait, wait_until,
};

const PAGE: usize = 4096;
const STACKS: usize = 0x4000_ac00_0000;
const STACK_PAGES: usize = 4;
/// Where the memory that is taken away is mapped.
const ALONE: usize = 0x4000_ad00_0000;
const SESSION: usize = 0x4000_ad10_0000;
const SESSION_PAGES: usize = 2;
/// The bits of the notices: one for each mapping.
const REVOKED: u64 = 1;
const DELETED: u64 = 2;
const CLIENT_GONE: u64 = 4;
/// A bit of the same notification that nothing signals: waiting for it with
/// a deadline is a sleep.
const NEVER_SET: u64 = 1 << 40;
/// No thread spins longer than this, whatever goes wrong.
const PATIENCE_NS: u64 = 4_000_000_000;
/// Copies the service thread makes before the client is ended.
const WARM: u64 = 200;

/// The slots of the notification the notices come to, and of the one the
/// service thread signals when it is done.
static NOTICES: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
/// Copies the service thread has finished.
static COPIES: AtomicU64 = AtomicU64::new(0);
/// What its failed copy said: the address and one, or 0 if none failed.
static LOST_AT: AtomicU64 = AtomicU64::new(0);
/// The notice bits it then found.
static NOTICED: AtomicU64 = AtomicU64::new(0);

/// The service thread: copies from the session's memory until a copy fails,
/// then looks for the notice.
extern "C" fn reader(_: usize) -> ! {
    let give_up = clock() + PATIENCE_NS;
    let mut buffer = [0u8; 64];
    let mut turns = 0u64;
    loop {
        let from = SESSION + (turns as usize % SESSION_PAGES) * PAGE + 128;
        // SAFETY: the session's pages, mapped readable, or gone.
        match unsafe { guarded::copy_in(from as *const u8, &mut buffer) } {
            Ok(()) => {
                COPIES.fetch_add(1, SeqCst);
            }
            Err(Lost { address, .. }) => {
                LOST_AT.store(address as u64 + 1, SeqCst);
                // The notice is given when the last page is out, which may
                // be a moment after the first fault.
                let noticed = wait_until(NOTICES.load(SeqCst), CLIENT_GONE, give_up);
                NOTICED.store(noticed.unwrap_or(0), SeqCst);
                break;
            }
        }
        turns += 1;
        if turns % 4096 == 0 && clock() > give_up {
            break;
        }
    }
    let _ = signal(DONE.load(SeqCst));
    thread_exit()
}

/// The service alone: a revoked mapping, and one it deletes itself.
fn alone(notices: u64) -> Result<(), Error> {
    let memory = allocate(1)?;
    map(memory, ALONE + PAGE)?;
    // SAFETY: the page just mapped, this program's own.
    unsafe { ((ALONE + PAGE) as *mut u8).write_bytes(0x5a, 64) };
    let lent = derive(memory, READ | WRITE, 0)?;
    map_with_notice(lent, ALONE, notices, REVOKED)?;
    let mut buffer = [0u8; 64];
    // SAFETY: the same page through the second mapping, or nothing.
    let before = unsafe { guarded::copy_in(ALONE as *const u8, &mut buffer) };
    let early = wait_until(notices, 0, 0);
    revoke(memory)?;
    // SAFETY: as above; it is nothing now.
    let after = unsafe { guarded::copy_in((ALONE + 8) as *const u8, &mut buffer[..16]) };
    let told = wait_until(notices, 0, 0);
    // The revoked capability is gone from its slot; this frees the slot.
    let _ = delete(lent);
    let lost = Lost { address: ALONE + 8, left: 16 };
    if (before, early, after, told) == (Ok(()), Err(Error::TimedOut), Err(lost), Ok(REVOKED))
        && buffer[16..] == [0x5a; 48]
    {
        println!("recover: a copy from revoked memory failed at its address, and the notice was there");
    } else {
        println!("recover: WRONG, revoked: {before:?} {early:?} {after:?} {told:?}");
    }
    // A write is recovered as a read is.
    // SAFETY: nothing is mapped there.
    let written = unsafe { guarded::copy_out(&buffer[..8], ALONE as *mut u8) };
    if written != Err(Lost { address: ALONE, left: 8 }) {
        println!("recover: WRONG, a write to revoked memory gave {written:?}");
    }
    // Its own `delete` of what it mapped through is no news to it.
    let through = derive(memory, READ, 0)?;
    map_with_notice(through, ALONE, notices, DELETED)?;
    delete(through)?;
    let quiet = wait_until(notices, 0, 0);
    if quiet != Err(Error::TimedOut) {
        println!("recover: WRONG, its own delete was noticed: {quiet:?}");
    }
    delete(memory)
}

/// The service with a thread, and a client that ends.
fn with_a_client(notices: u64, done: u64) -> Result<(), Error> {
    let stacks = allocate(STACK_PAGES)?;
    map(stacks, STACKS)?;
    let client = split(BUDGET, 16)?;
    let session = allocate_from(client, SESSION_PAGES)?;
    map_with_notice(session, SESSION, notices, CLIENT_GONE)?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, reader, STACKS + STACK_PAGES * PAGE, 0)?;
    delete(thread)?;
    // It reads for a while first, whichever core it is on: this thread
    // sleeps meanwhile, on a bit nobody sets, so that one core is enough.
    let give_up = clock() + PATIENCE_NS;
    while COPIES.load(SeqCst) < WARM && LOST_AT.load(SeqCst) == 0 && clock() < give_up {
        let _ = wait_until(notices, NEVER_SET, clock() + 1_000_000);
    }
    let early = LOST_AT.load(SeqCst);
    // The client ends: everything its budget paid for goes, the session's
    // memory from under the thread that reads it.
    destroy(client)?;
    wait(done)?;
    let (copies, lost, noticed) = (COPIES.load(SeqCst), LOST_AT.load(SeqCst), NOTICED.load(SeqCst));
    let within = (SESSION + 1..SESSION + SESSION_PAGES * PAGE + 1).contains(&(lost as usize));
    if early == 0 && copies >= WARM && within && noticed == CLIENT_GONE {
        println!("recover: a service thread reading a client's memory outlived the client");
        println!("recover: its copy failed and the notice came, after {copies} copies");
    } else {
        println!(
            "recover: WRONG, {copies} copies, lost at {lost:#x} (early {early:#x}), noticed {noticed:#x}"
        );
    }
    // What the dead capabilities name is gone; their slots come back.
    let again = map(session, SESSION);
    if again != Err(Error::Gone) {
        println!("recover: WRONG, the session's memory could be mapped again: {again:?}");
    }
    let _ = delete(session);
    let _ = delete(client);
    // The stack stays mapped until the program ends: the thread signals
    // that it is done and only then exits, on its stack (see `reserve`).
    let _ = stacks;
    Ok(())
}

fn test() -> Result<(), Error> {
    guarded::arm()?;
    let notices = create_notification(BUDGET)?;
    let done = create_notification(BUDGET)?;
    NOTICES.store(notices, SeqCst);
    DONE.store(done, SeqCst);
    alone(notices)?;
    with_a_client(notices, done)?;
    delete(notices)?;
    delete(done)
}

/// Runs the test and prints what it saw.
pub fn run() {
    if let Err(error) = test() {
        println!("recover: WRONG, {error:?}");
    }
}
