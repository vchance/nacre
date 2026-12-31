//! A program that will not give its console back: it ignores Ctrl-C, goes on
//! reading and asks to be told of keys itself. Its lender takes
//! the console back with `REVOKE` all the same (docs/terminal.md section 2),
//! which it checks by writing once more (it has no right to the kernel's log, so it cannot say
//! so); it ends if that works, and otherwise waits to be ended.
#![no_std]
#![no_main]

use user::link::shell::LENT_CONSOLE;
use user::terminal::Client;
use user::{BUDGET, create_notification, wait};

user::program!(main);

fn main(_: usize) {
    let console = Client {
        endpoint: LENT_CONSOLE,
    };
    let Ok(never) = create_notification(BUDGET) else {
        return;
    };
    // It cannot displace its lender's watch.
    let _ = console.watch(never, 1);
    let _ = console.write(b"hog: I will not let go\n");
    while console.read().is_ok() {}
    // Nothing more can be written either. It has no right to the kernel's log to say so, and
    // what it says to the console it lost is not heard: a program that could still write ends
    // (the shell says "ended"), which the test does not accept.
    if console.write(b"hog: WRONG, still writing\n").is_ok() {
        return;
    }
    loop {
        let _ = wait(never);
    }
}
