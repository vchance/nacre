//! Tries to read the kernel address it is given, which must get it killed. On
//! AArch64 a second one, given no address, writes `SCXTNUM_EL0`, a register
//! the kernel does not save: that must get it killed too.
#![no_std]
#![no_main]

use user::println;

user::program!(main);

fn main(address: usize) {
    #[cfg(target_arch = "aarch64")]
    if address == 0 {
        println!("intruder: writing SCXTNUM_EL0");
        // SAFETY: none; this is the attack. The register by its encoding,
        // which the assembler names only for CPUs that have it.
        unsafe { core::arch::asm!("msr s3_3_c13_c0_7, {}", in(reg) 1u64, options(nomem, nostack)) };
        println!("intruder: WRONG, wrote SCXTNUM_EL0, which another program could read");
        return;
    }
    println!("intruder: reading kernel memory at {address:#x}");
    // SAFETY: none; this is the attack.
    let value = unsafe { core::ptr::read_volatile(address as *const u8) };
    println!("intruder: read {value}, which should be impossible");
}
