//! Registers a program writes and reads without the kernel: `TPIDR_EL0` on
//! AArch64, the selectors in DS, ES, FS and GS on x86-64. Programs of
//! different domains run these checks while they call each other, block and are
//! preempted: none may read what another wrote. A program is not promised its
//! own value back (the kernel may clear it whenever it enters the program), so
//! only another's is wrong.

use core::arch::asm;

use crate::println;

#[cfg(target_arch = "aarch64")]
mod register {
    use super::asm;

    pub const NAME: &str = "TPIDR_EL0";
    /// Each program's own mark; a domain's threads share it.
    pub const ECHO: u64 = 0x5eed_7b1d_0000_0001;
    pub const SPINNER: u64 = 0x5eed_7b1d_0000_0002;
    pub const THREADS: u64 = 0x5eed_7b1d_0000_0003;

    /// The mark of the client with number `number`.
    pub fn client(number: usize) -> u64 {
        0x5eed_7b1d_0000_0010 + number as u64
    }

    /// The register, as the one value it holds.
    pub fn read() -> [u64; 4] {
        let value;
        // SAFETY: reads a register of this thread's own; nothing else in the
        // program uses it.
        unsafe { asm!("mrs {}, tpidr_el0", out(reg) value, options(nomem, nostack)) };
        [value, 0, 0, 0]
    }

    /// Leaves `mark` in the register for another domain to find, if it can.
    pub fn write(mark: u64) {
        // SAFETY: as `read`.
        unsafe { asm!("msr tpidr_el0, {}", in(reg) mark, options(nomem, nostack)) };
    }
}

#[cfg(target_arch = "x86_64")]
mod register {
    use super::asm;

    pub const NAME: &str = "DS, ES, FS and GS";
    /// What ring 3 can load is the user data selector (0x1b) and the null
    /// selector under each privilege, 0 to 3: the marks are those but 0.
    pub const ECHO: u64 = 0x1b;
    pub const SPINNER: u64 = 3;
    pub const THREADS: u64 = 2;

    /// The clients share one mark.
    pub fn client(_number: usize) -> u64 {
        1
    }

    /// The four selectors.
    pub fn read() -> [u64; 4] {
        let (ds, es, fs, gs): (u64, u64, u64, u64);
        // SAFETY: reads four selectors.
        unsafe {
            asm!(
                "mov {:e}, ds",
                "mov {:e}, es",
                "mov {:e}, fs",
                "mov {:e}, gs",
                out(reg) ds,
                out(reg) es,
                out(reg) fs,
                out(reg) gs,
                options(nomem, nostack),
            );
        }
        [ds, es, fs, gs]
    }

    /// Leaves `mark` in all four for another domain to find, if it can.
    pub fn write(mark: u64) {
        // SAFETY: a null selector or the user data one, which the CPU loads in
        // ring 3. In 64-bit mode DS and ES are not used, and the program
        // addresses nothing through FS or GS.
        unsafe {
            asm!(
                "mov ds, {0:e}",
                "mov es, {0:e}",
                "mov fs, {0:e}",
                "mov gs, {0:e}",
                in(reg) mark,
                options(nostack),
            );
        }
    }
}

pub use register::{ECHO, SPINNER, THREADS, client, write};

/// Whether the register holds nothing but zero or this program's `mark`.
pub fn clean(mark: u64) -> bool {
    register::read().iter().all(|&value| value == 0 || value == mark)
}

/// Whether the register is zero, as a thread that has not run must find it.
pub fn fresh() -> bool {
    register::read() == [0; 4]
}

/// Says what `name` saw over its whole run.
pub fn report(name: &str, clean: bool) {
    if clean {
        println!("{name}: {} held no other program's value", register::NAME);
    } else {
        println!("{name}: WRONG, {} held another program's value", register::NAME);
    }
}
