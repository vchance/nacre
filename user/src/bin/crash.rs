//! Writes where it has no memory, to show what the shell does with a program
//! that crashes (docs/faults.md).
#![no_std]
#![no_main]

use core::fmt::Write;

use user::link::shell::LENT_CONSOLE;
use user::terminal::Client;

/// An address of program space nothing is mapped at.
const NOWHERE: usize = 0x4000_dead_0000;

user::program!(main);

fn main(_: usize) {
    let mut console = Client {
        endpoint: LENT_CONSOLE,
    };
    let _ = writeln!(console, "crash: writing to {NOWHERE:#x}");
    // SAFETY: none; this is the fault. Nothing is mapped there, so the write
    // touches no memory of this program's.
    unsafe { core::ptr::write_volatile(NOWHERE as *mut u64, 1) };
    let _ = writeln!(console, "crash: WRONG, the write went through");
}
