//! How long a call waits while the kernel logs line after line, and that one
//! line arrives among another's flood (`docs/design-log-ring.md` 10).

use core::sync::atomic::{AtomicU64, Ordering::SeqCst};

use crate::mapping::Spot;
use crate::{
    BUDGET, Error, NEVER, allocate, clock, context_bind, context_set_reservation, create_context,
    create_notification, create_reply, delete, map, println, reply_info, signal, thread_create, thread_exit,
    thread_start, wait_until,
};

const MS: u64 = 1_000_000;
const STACK_PAGES: usize = 4;
const PAGE: usize = 4096;
const STACKS: Spot = crate::spot!(0xae80_0000, STACK_PAGES * PAGE);
/// Lines of the flood, far more than the print queue holds.
const FLOOD: usize = 100;

static STOP: AtomicU64 = AtomicU64::new(0);
static LONGEST: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);
static REPLY: AtomicU64 = AtomicU64::new(0);
static NEVER_SAID: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);

/// On core 1: asks after a reply object, which needs this domain's capability
/// table, and keeps the longest it took. It waits between calls, so that its
/// budget does not run out.
extern "C" fn watcher(_: usize) -> ! {
    while STOP.load(SeqCst) == 0 {
        let from = clock();
        let _ = reply_info(REPLY.load(SeqCst));
        LONGEST.fetch_max(clock().saturating_sub(from), SeqCst);
        CALLS.fetch_add(1, SeqCst);
        let _ = wait_until(NEVER_SAID.load(SeqCst), u64::MAX, clock() + MS / 5);
    }
    let _ = signal(DONE.load(SeqCst));
    thread_exit()
}

/// A watcher that runs, and what [`Watch::end`] takes apart.
pub struct Watch {
    slots: [u64; 4],
    stack: u64,
}

/// Starts the watcher; `None` with one core, which has nobody to measure from.
pub fn start() -> Result<Option<Watch>, Error> {
    let context = create_context(BUDGET)?;
    match context_set_reservation(context, 1, 5 * MS, 10 * MS) {
        Ok(()) => {}
        Err(Error::Invalid) => {
            delete(context)?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    for word in [&STOP, &LONGEST, &CALLS] {
        word.store(0, SeqCst);
    }
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACKS.at(STACK_PAGES * PAGE))?;
    let slots = [context, create_reply(BUDGET)?, create_notification(BUDGET)?, create_notification(BUDGET)?];
    REPLY.store(slots[1], SeqCst);
    NEVER_SAID.store(slots[2], SeqCst);
    DONE.store(slots[3], SeqCst);
    let thread = thread_create(BUDGET)?;
    context_bind(context, thread)?;
    thread_start(thread, watcher, STACKS.here() + STACK_PAGES * PAGE, 0)?;
    delete(thread)?;
    Ok(Some(Watch { slots, stack }))
}

impl Watch {
    /// Stops the watcher and says what it saw while `what` happened.
    pub fn end(self, what: &str) -> Result<(), Error> {
        STOP.store(1, SeqCst);
        wait_until(self.slots[3], u64::MAX, NEVER)?;
        println!(
            "printwait: while {what}, the longest of {} calls took {} us",
            CALLS.load(SeqCst),
            LONGEST.load(SeqCst) / 1000
        );
        for slot in self.slots {
            delete(slot)?;
        }
        crate::let_contexts_go(10 * MS)?;
        delete(self.stack)
    }
}

/// One badge prints without pause, then another prints one line, which must
/// arrive: no badge fills the queue alone. `flood` and `one` are print
/// capabilities with badges.
pub fn flood(flood: u64, one: u64) {
    let print = |slot: u64, text: &[u8]| {
        let _ = crate::syscall(abi::call::PRINT, [slot, text.as_ptr() as u64, text.len() as u64, 0]);
    };
    for _ in 0..FLOOD {
        print(flood, b"printwait: a line of a flood, as long as a line of a driver's may well be, and printed over and over\n");
    }
    print(one, b"printwait: one line among a flood\n");
}
