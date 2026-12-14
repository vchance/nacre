//! A program that will not give its console back: it ignores the interrupt
//! key, goes on reading and asks to be told of the key itself. Its lender takes
//! the console back with `REVOKE` all the same (docs/terminal.md section 2),
//! which this reports to the kernel's log before it waits to be ended.
#![no_std]
#![no_main]

use user::link::shell::LENT_CONSOLE;
use user::terminal::Client;
use user::{BUDGET, create_notification, println, wait};

user::program!(main);

fn main(_: usize) {
    let console = Client {
        endpoint: LENT_CONSOLE,
    };
    let Ok(never) = create_notification(BUDGET) else {
        println!("hog: WRONG, no notification");
        return;
    };
    // It cannot displace its lender's watch.
    let _ = console.watch(never, 1);
    let _ = console.write(b"hog: I will not let go\n");
    while console.read().is_ok() {}
    // Nothing more can be written either.
    if console.write(b"hog: WRONG, still writing\n").is_ok() {
        println!("hog: WRONG, the console was not taken back");
    } else {
        println!("hog: the console was taken back");
    }
    loop {
        let _ = wait(never);
    }
}
