//! Registers a program writes and reads without the kernel: `TPIDR_EL0` on
//! AArch64; the selectors in DS, ES, FS and GS on x86-64, and the x87 data
//! pointer there, which some AMD CPUs do not restore. Programs of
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

    /// No x87 here.
    pub fn pend() -> bool {
        false
    }

    pub fn pend_kept() -> bool {
        true
    }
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
    use core::sync::atomic::AtomicU32;

    use super::asm;

    pub const NAME: &str = "DS, ES, FS, GS or the x87 data pointer";
    /// What ring 3 can load is the user data selector (0x1b) and the null
    /// selector under each privilege, 0 to 3: the marks are those but 0.
    pub const ECHO: u64 = 0x1b;
    pub const SPINNER: u64 = 3;
    pub const THREADS: u64 = 2;

    /// The clients share one mark.
    pub fn client(_number: usize) -> u64 {
        1
    }

    /// Where the x87 loads and stores are, a page in every program: the
    /// offset in it says whose they were, wherever the program was placed.
    #[repr(C, align(4096))]
    struct Page([AtomicU32; 1024]);
    static PAGE: Page = Page([const { AtomicU32::new(0) }; 1024]);

    /// The offset of `mark`'s: odd, so that no aligned word of the kernel's is
    /// taken for one.
    fn offset(mark: u64) -> usize {
        0xa01 + 16 * mark as usize
    }

    /// Whether the x87 data pointer is not another program's.
    pub fn pointer_clean(mark: u64) -> bool {
        // The 32-bit environment: the data pointer is its sixth word. FNSTENV
        // stores the pointers whether or not an exception is pending.
        let mut environment = [0u32; 7];
        // SAFETY: writes 28 bytes of `environment`, then masks the x87
        // exceptions, which were.
        unsafe { asm!("fnstenv [{}]", in(reg) environment.as_mut_ptr(), options(nostack)) };
        let found = environment[5] as usize & 0xfff;
        [ECHO, SPINNER, THREADS, client(0)]
            .iter()
            .all(|&other| other == mark || found != offset(other))
    }

    /// Leaves a division by zero pending, unmasked: the state a switch must
    /// keep, and must not raise in the kernel.
    pub fn pend() -> bool {
        let control: u16 = 0x037b;
        // SAFETY: the program uses the x87 nowhere else; no instruction that
        // would raise the exception follows before `pend_kept` clears it.
        unsafe {
            asm!(
                "fninit",
                "fldcw word ptr [{}]",
                "fld1",
                "fldz",
                "fdivp st(1), st",
                in(reg) &control,
                options(nostack),
            );
        }
        true
    }

    /// Whether it is still pending; then clears it. FNSTSW, FNSTCW, FNCLEX and
    /// FNINIT raise nothing.
    pub fn pend_kept() -> bool {
        let (mut status, mut control) = (0u16, 0u16);
        // SAFETY: writes the two words, then resets the x87.
        unsafe {
            asm!(
                "fnstsw word ptr [{}]",
                "fnstcw word ptr [{}]",
                "fnclex",
                "fninit",
                in(reg) &mut status,
                in(reg) &mut control,
                options(nostack),
            );
        }
        // ES and ZE.
        status & 0x84 == 0x84 && control == 0x037b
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
        // SAFETY: an integer loaded from this program's own page and stored
        // back, which leaves the x87 stack as it was and its data pointer
        // there.
        unsafe {
            let at = PAGE.0.as_ptr().cast::<u8>().add(offset(mark));
            asm!("fild dword ptr [{0}]", "fistp dword ptr [{0}]", in(reg) at, options(nostack));
        }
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

pub use register::{ECHO, SPINNER, THREADS, client, pend, pend_kept, write};

/// Whether the register holds nothing but zero or this program's `mark`.
pub fn clean(mark: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    if !register::pointer_clean(mark) {
        return false;
    }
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
