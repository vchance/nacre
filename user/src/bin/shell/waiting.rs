//! Says what is waited for where an answer is long in coming: a call on a
//! stick may take 100 s, and nothing else would be seen of it. A thread of its
//! own says it, as the shell's other one is in the call. The two write to one
//! console, so the other one writes nothing of the answer while that thread is
//! in its line: [`for_answer`] returns only when the line is whole.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};

use user::link::shell::CONSOLE;
use user::mapping::Spot;
use user::terminal::Client;
use user::{BUDGET, Error, allocate, clock, create_notification, delete, map, signal, thread_create, thread_start, wait_until, NEVER};

/// How long an answer is waited for before it is said.
const PATIENCE_NS: u64 = 1_000_000_000;

const STACK: Spot = user::spot!(0x8001_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 4;
/// Where this module maps (`mapping::apart`).
pub const SPOTS: &[Spot] = &[STACK];

/// The thread's notification; 0 until there is one.
static NOTE: AtomicU64 = AtomicU64::new(0);
/// Odd while something is waited for, and another number for each wait.
static SEQ: AtomicU32 = AtomicU32::new(0);
static FOR: AtomicU32 = AtomicU32::new(0);
/// The thread may be writing its line.
static SAYING: AtomicBool = AtomicBool::new(false);
/// How long between two looks at whether the line is written.
const LOOK_NS: u64 = 1_000_000;

/// What is waited for.
#[derive(Clone, Copy)]
pub enum What {
    Files,
    Stick,
    /// A stick between its reader and the program that saves.
    #[cfg(feature = "stick-save")]
    Switch,
}

extern "C" fn teller(note: usize) -> ! {
    let note = note as u64;
    let mut console = Client { endpoint: CONSOLE };
    let still = |seq| SEQ.load(SeqCst) == seq;
    loop {
        if wait_until(note, 0, NEVER).is_err() {
            user::thread_exit()
        }
        let mut seq = SEQ.load(SeqCst);
        while seq & 1 != 0 {
            if wait_until(note, 0, clock().saturating_add(PATIENCE_NS)) == Err(Error::TimedOut) && still(seq) {
                let what = match FOR.load(SeqCst) {
                    0 => "the file system",
                    1 => "the stick",
                    _ => "the stick: it is started anew around a save",
                };
                // Said first, then looked at again: with the answer here nothing is written, and without it [`for_answer`] sees this.
                SAYING.store(true, SeqCst);
                if still(seq) {
                    let _ = writeln!(console, "waiting for {what}");
                }
                SAYING.store(false, SeqCst);
                while still(seq) && wait_until(note, 0, NEVER).is_ok() {}
            }
            seq = SEQ.load(SeqCst);
        }
    }
}

/// Starts the thread. Without it nothing is said, and all else is as it was.
pub fn start() -> Result<(), Error> {
    let note = create_notification(BUDGET)?;
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, teller, STACK.here() + STACK_PAGES * 4096, note as usize)?;
    // It runs on; a slot is worth more than naming it.
    delete(thread)?;
    NOTE.store(note, SeqCst);
    Ok(())
}

/// Asks, and has `what` said if the answer does not come soon.
pub fn for_answer<T>(what: What, ask: impl FnOnce() -> T) -> T {
    let note = NOTE.load(SeqCst);
    let tell = || {
        SEQ.fetch_add(1, SeqCst);
        if note != 0 {
            let _ = signal(note);
        }
    };
    FOR.store(what as u32, SeqCst);
    tell();
    let answer = ask();
    tell();
    // A line that is being written is written out before anything of the answer is. Rare, and short: a notification is made for
    // the wait, so that no slot is held for it.
    while SAYING.load(SeqCst) {
        if let Ok(never) = create_notification(BUDGET) {
            let _ = wait_until(never, u64::MAX, clock().saturating_add(LOOK_NS));
            let _ = delete(never);
        }
    }
    answer
}
