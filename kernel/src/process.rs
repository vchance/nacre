//! Runs one program until it exits or faults. Portable.
//!
//! System calls: 0 prints the byte in the argument, 1 exits.
#![forbid(unsafe_code)]

use core::fmt::Write;

use crate::arch::{self, Context, Trap};
use crate::mm::{Kind, PAGE};
use crate::space::{AddressSpace, USER_BASE};

const CODE: usize = USER_BASE;
const STACK: usize = USER_BASE + 16 * PAGE;

const PUT_BYTE: u64 = 0;
const EXIT: u64 = 1;

/// `argument` is in the program's first argument register when it starts.
pub fn run(program: &[u8], argument: usize) {
    let mut space = AddressSpace::new();
    let code = space.map(CODE, Kind::Code, program);
    arch::sync_code(code, program.len());
    space.map(STACK, Kind::Data, &[]);
    let mut context = Context::new(CODE, STACK + PAGE, argument);

    let kernel = arch::paging::active_root();
    arch::paging::switch(space.root());
    loop {
        match arch::run(&mut context) {
            Trap::Syscall { number: PUT_BYTE, argument } => {
                // A failed console write has nowhere to be reported.
                let _ = arch::Console.write_char(char::from(argument as u8));
            }
            Trap::Syscall { number: EXIT, .. } => break,
            Trap::Syscall { number, .. } => {
                let _ = writeln!(arch::Console, "program killed: no system call {number}");
                break;
            }
            Trap::Fault(fault) => {
                let _ = writeln!(arch::Console, "program killed: {fault:x?}");
                break;
            }
        }
    }
    // Leave the space before dropping it frees its tables.
    arch::paging::switch(kernel);
}
