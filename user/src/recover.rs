//! The test of unmap notices and recoverable faults (`docs/ipc.md` 4.15,
//! step 9), which the `threads` program runs after its other tests.
//!
//! This program plays a service, and follows the rule of `user::guarded`:
//! a copy that fails says only that a byte was not there, so the session is
//! closed by deleting its capability, and the notice is then taken without
//! waiting. Three cases:
//!
//! * memory mapped through a capability that is then revoked, as a client
//!   taking its memory back would: the next guarded copy answers an error
//!   with the address, and the notice is there;
//! * memory handed over without the right to write, as a hostile client
//!   would: a guarded write fails though the mapping is still there, and no
//!   notice comes until the service closes the session itself. A service
//!   that waited for one would wait for ever;
//! * with a thread, as a service has: the memory is paid for by a budget
//!   split off for a client, a thread copies from it without pause, and the
//!   budget is destroyed under it, which is how a client ends. The thread
//!   must run on, see the copy fail, close the session, find the notice,
//!   and say so; were the fault not recovered, the kernel would end the
//!   whole program, and none of the lines after would be printed.
use crate::mapping::Spot;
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
const STACKS: Spot = crate::spot!(0xac00_0000, 16 << 20);
const STACK_PAGES: usize = 4;
/// Where the memory that is taken away is mapped.
const ALONE: Spot = crate::spot!(0xad00_0000, 1 << 20);
const SESSION: Spot = crate::spot!(0xad10_0000, SESSION_PAGES * PAGE);
const SESSION_PAGES: usize = 2;
/// The bits of the notices: one for each mapping.
const REVOKED: u64 = 1;
const READ_ONLY: u64 = 2;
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
/// The slot of the session's memory, which the service thread deletes.
static SESSION_SLOT: AtomicU64 = AtomicU64::new(0);

/// The service thread: copies from the session's memory until a copy fails,
/// then closes the session and takes its notice, without waiting for it.
extern "C" fn reader(_: usize) -> ! {
    let give_up = clock() + PATIENCE_NS;
    let mut buffer = [0u8; 64];
    let mut turns = 0u64;
    loop {
        let from = SESSION.here() + (turns as usize % SESSION_PAGES) * PAGE + 128;
        // SAFETY: the session's pages, mapped readable, or gone.
        match unsafe { guarded::copy_in(from as *const u8, &mut buffer) } {
            Ok(()) => {
                COPIES.fetch_add(1, SeqCst);
            }
            Err(lost) => {
                LOST_AT.store(lost.address as u64 + 1, SeqCst);
                // Outside the session it would be this program's bug, and
                // there is nothing to close: the main thread reports it.
                if lost.within(SESSION.here(), SESSION_PAGES * PAGE) {
                    // Whatever took the pages may not be done; the delete
                    // takes out what is left, and then the notice is there.
                    let _ = delete(SESSION_SLOT.load(SeqCst));
                    let noticed = wait_until(NOTICES.load(SeqCst), CLIENT_GONE, 0);
                    NOTICED.store(noticed.unwrap_or(0), SeqCst);
                }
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

/// The service alone: a mapping that is revoked, and one it may not write.
fn alone(notices: u64) -> Result<(), Error> {
    let memory = allocate(1)?;
    map(memory, ALONE.part(PAGE, PAGE))?;
    // SAFETY: the page just mapped, this program's own.
    unsafe { ((ALONE.here() + PAGE) as *mut u8).write_bytes(0x5a, 64) };
    let lent = derive(memory, READ | WRITE, 0)?;
    map_with_notice(lent, ALONE.at(PAGE), notices, REVOKED)?;
    let mut buffer = [0u8; 64];
    // SAFETY: the same page through the second mapping, or nothing.
    let before = unsafe { guarded::copy_in(ALONE.here() as *const u8, &mut buffer) };
    let early = wait_until(notices, 0, 0);
    revoke(memory)?;
    // SAFETY: as above; it is nothing now.
    let after = unsafe { guarded::copy_in((ALONE.here() + 8) as *const u8, &mut buffer[..16]) };
    let inside = after.is_err_and(|lost| lost.within(ALONE.here(), PAGE));
    // Closing the session: the revoked capability is gone from its slot
    // already, and this frees the slot. Then the notice, without waiting.
    let _ = delete(lent);
    let told = wait_until(notices, 0, 0);
    let lost = Lost { address: ALONE.here() + 8, left: 16 };
    if (before, early, after, told) == (Ok(()), Err(Error::TimedOut), Err(lost), Ok(REVOKED))
        && inside
        && buffer[16..] == [0x5a; 48]
    {
        println!("recover: a copy from revoked memory failed at its address, and the notice was there");
    } else {
        println!("recover: WRONG, revoked: {before:?} {early:?} {after:?} {told:?}");
    }
    // Memory handed over without the right to write. The write fails
    // though the mapping is there, so no notice comes by itself: the
    // service closes the session, and that brings it.
    let reading = derive(memory, READ, 0)?;
    map_with_notice(reading, ALONE.at(PAGE), notices, READ_ONLY)?;
    // SAFETY: the page mapped read-only: the write is refused, not made.
    let written = unsafe { guarded::copy_out(&buffer[..8], ALONE.here() as *mut u8) };
    let silent = wait_until(notices, 0, 0);
    // SAFETY: it can still be read.
    let read = unsafe { guarded::copy_in(ALONE.here() as *const u8, &mut buffer[..8]) };
    delete(reading)?;
    let closed = wait_until(notices, 0, 0);
    let refused = Lost { address: ALONE.here(), left: 8 };
    if (written, silent, read, closed) == (Err(refused), Err(Error::TimedOut), Ok(()), Ok(READ_ONLY)) {
        println!("recover: a write to memory handed over read-only failed; closing the session brought the notice");
    } else {
        println!("recover: WRONG, read-only: {written:?} {silent:?} {read:?} {closed:?}");
    }
    delete(memory)
}

/// The service with a thread, and a client that ends.
fn with_a_client(notices: u64, done: u64) -> Result<(), Error> {
    let stacks = allocate(STACK_PAGES)?;
    map(stacks, STACKS.at(STACK_PAGES * PAGE))?;
    let client = split(BUDGET, 16)?;
    let session = allocate_from(client, SESSION_PAGES)?;
    SESSION_SLOT.store(session, SeqCst);
    map_with_notice(session, SESSION.at(SESSION_PAGES * PAGE), notices, CLIENT_GONE)?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, reader, STACKS.here() + STACK_PAGES * PAGE, 0)?;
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
    let within = (SESSION.here() + 1..SESSION.here() + SESSION_PAGES * PAGE + 1).contains(&(lost as usize));
    if early == 0 && copies >= WARM && within && noticed == CLIENT_GONE {
        println!("recover: a service thread reading a client's memory outlived the client");
        println!("recover: its copy failed, it closed the session and found the notice, after {copies} copies");
    } else {
        println!(
            "recover: WRONG, {copies} copies, lost at {lost:#x} (early {early:#x}), noticed {noticed:#x}"
        );
    }
    // The thread deleted the session's capability; the budget's is dead,
    // and its slot comes back.
    let again = map(session, SESSION.at(SESSION_PAGES * PAGE));
    if again.is_ok() {
        println!("recover: WRONG, the session's memory could be mapped again");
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

/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[crate::mapping::Spot] = &[STACKS, ALONE, SESSION];
