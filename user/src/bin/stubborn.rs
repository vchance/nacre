//! A child that will not exit (root's check of `DESTROY`, docs/teardown.md):
//! it takes memory, objects and a budget of its own from what it was given,
//! starts a thread that only waits, tells its parent it is ready, and then
//! computes for ever. Nothing but the destruction of its budget ends it.
#![no_std]
#![no_main]

use user::mapping::Spot;
use user::link::stubborn::{REPORT, READY};
use user::{
    BUDGET, Error, Message, NEVER, allocate, allocate_from, create_endpoint, create_notification,
    map, println, send, split, thread_create, thread_start, wait,
};

/// Where it maps a page of its own, and the stack of its second thread.
const PAGE_AT: Spot = user::spot!(0xa000_0000, 4096);
const STACK: Spot = user::spot!(0xb000_0000, STACK_PAGES * 4096);
const STACK_PAGES: usize = 2;

extern "C" fn waiter(never: usize) -> ! {
    loop {
        let _ = wait(never as u64);
    }
}

fn hoard() -> Result<(), Error> {
    let page = allocate(1)?;
    map(page, PAGE_AT.at(4096))?;
    let sub = split(BUDGET, 16)?;
    let _ = allocate_from(sub, 4)?;
    let _ = create_endpoint(sub)?;
    let never = create_notification(BUDGET)?;
    let stack = allocate(STACK_PAGES)?;
    map(stack, STACK.at(STACK_PAGES * 4096))?;
    let thread = thread_create(BUDGET)?;
    thread_start(thread, waiter, STACK.here() + STACK_PAGES * 4096, never as usize)
}

user::program!(main);

fn main(_: usize) {
    if let Err(error) = hoard() {
        println!("stubborn: WRONG, could not take what it was to: {error:?}");
    }
    if send(REPORT, &Message::new(READY, [0; 4]), NEVER).is_err() {
        println!("stubborn: WRONG, could not say it was ready");
    }
    println!("stubborn: I will not exit");
    loop {
        core::hint::spin_loop();
    }
}

const _: () = assert!(user::mapping::apart(&[
    &[PAGE_AT, STACK],
]));
