//! A program whose parent gives it memory when it first touches it (root's
//! check of fault handlers, docs/faults.md): the first write finds nothing
//! there, and goes through once the parent has mapped a page and resumed it.
//! Between supervisor faults a pager supplies another page.
//! Its second supervisor fault the parent does not mend, and ends it.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release}};

use user::link::lazy::{AT, DONE, GO, MAILBOX, NOWHERE, PAGE_AT, RUN_CODE, STOP};
use user::{clock, println};

user::program!(main);

/// Longer than any turn takes: then `root` is not coming.
const PATIENCE_NS: u64 = 10_000_000_000;

/// Calls what `root` says, turn after turn, without giving up the core
/// between them: what its instruction cache holds is what it last ran.
fn run_code() {
    // SAFETY: `root` maps the mailbox before this program starts, and both
    // use it only atomically.
    let mail = unsafe { &*(MAILBOX.here() as *const [AtomicU64; 3]) };
    let mut taken = 0;
    let mut since = clock();
    let mut spins = 0u32;
    loop {
        let turn = mail[GO].load(Acquire);
        if turn == STOP {
            return;
        }
        if turn == taken {
            spins += 1;
            if spins % 4096 == 0 && clock() > since + PATIENCE_NS {
                return;
            }
            core::hint::spin_loop();
            continue;
        }
        taken = turn;
        // What was mapped for this turn is fetched afresh. On x86 the
        // interrupt that unmapped the last one serialized the core.
        #[cfg(target_arch = "aarch64")]
        // SAFETY: a barrier.
        unsafe {
            core::arch::asm!("isb", options(nostack));
        }
        // SAFETY: before this turn `root` mapped there, as code, a function
        // of no arguments that returns a number, and it leaves it until
        // `DONE` says the turn is over.
        let code = unsafe {
            core::mem::transmute::<usize, extern "C" fn() -> u32>(mail[AT].load(Relaxed) as usize)
        };
        mail[DONE].store(turn << 32 | u64::from(code()), Release);
        since = clock();
    }
}

fn main(argument: usize) {
    if argument as u64 == RUN_CODE {
        return run_code();
    }
    let page = PAGE_AT.here() as *mut u64;
    // SAFETY: nothing of this program's is mapped there: the write faults, and
    // runs again only when its parent has mapped writable memory there, which
    // nothing else refers to.
    let value = unsafe {
        core::ptr::write_volatile(page, 42);
        core::ptr::read_volatile(page)
    };
    println!("lazy: the page is here, and holds {value}");
    let demand = user::link::lazy::REGION_AT.here() as *mut u64;
    // SAFETY: the parent reserves this page before retrying PAGE_AT.
    // The pager supplies a private writable frame on the first store.
    let value = unsafe {
        core::ptr::write_volatile(demand, 73);
        core::ptr::read_volatile(demand)
    };
    println!("lazy: demand page holds {value}");
    // SAFETY: none; nothing is ever mapped there, so this faults and touches
    // nothing.
    unsafe { core::ptr::write_volatile(NOWHERE as *mut u64, 1) };
    println!("lazy: WRONG, the second write went through");
}

const _: () = assert!(user::mapping::apart(&[
    user::link::lazy::SPOTS,
]));
