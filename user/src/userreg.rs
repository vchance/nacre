//! AArch64 only: `TPIDR_EL0`, a register a program writes and reads without
//! the kernel. Programs of different domains run these checks while they call
//! each other, block and are preempted: none may read what another wrote. A
//! program is not promised its own value back (the kernel may clear it
//! whenever it enters the program), so only another's is wrong.

use core::arch::asm;

use crate::println;

/// Each program's own mark; a domain's threads share it.
pub const ECHO: u64 = 0x5eed_7b1d_0000_0001;
pub const SPINNER: u64 = 0x5eed_7b1d_0000_0002;
pub const THREADS: u64 = 0x5eed_7b1d_0000_0003;
/// The client with number `n` has `CLIENT + n`.
pub const CLIENT: u64 = 0x5eed_7b1d_0000_0010;

fn read() -> u64 {
    let value;
    // SAFETY: reads a register of this thread's own; nothing else in the
    // program uses it.
    unsafe { asm!("mrs {}, tpidr_el0", out(reg) value, options(nomem, nostack)) };
    value
}

/// Leaves `mark` in the register for another domain to find, if it can.
pub fn write(mark: u64) {
    // SAFETY: as `read`.
    unsafe { asm!("msr tpidr_el0, {}", in(reg) mark, options(nomem, nostack)) };
}

/// Whether the register holds nothing but zero or this program's `mark`.
pub fn clean(mark: u64) -> bool {
    let value = read();
    value == 0 || value == mark
}

/// Whether the register is zero, as a thread that has not run must find it.
pub fn fresh() -> bool {
    read() == 0
}

/// Says what `name` saw over its whole run.
pub fn report(name: &str, clean: bool) {
    if clean {
        println!("{name}: TPIDR_EL0 held no other program's value");
    } else {
        println!("{name}: WRONG, TPIDR_EL0 held another program's value");
    }
}
