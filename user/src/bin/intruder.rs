//! Tries what a program may not do, which must get it killed: its argument is
//! the kernel address it is to read, or, below `ATTEMPTS`, the number of a
//! register access that the kernel refuses (`attempt`).
#![no_std]
#![no_main]

use user::println;

user::program!(main);

/// More than any attempt's number, and no kernel address.
const ATTEMPTS: usize = 64;

/// One access, by its number: the registers that the kernel does not save, or
/// that the firmware may have left open. The names of those a CPU may lack are
/// written as their encodings. Returns what was tried; none past the last.
#[cfg(target_arch = "aarch64")]
fn attempt(number: usize) -> Option<&'static str> {
    macro_rules! tries {
        ($name:literal, $code:literal) => {{
            println!("intruder: trying {}", $name);
            // SAFETY: none; this is the attack. x9 is the only register any
            // of these writes.
            unsafe { core::arch::asm!($code, out("x9") _, options(nostack)) };
            Some($name)
        }};
    }
    match number {
        // SCXTNUM_EL0.
        0 => tries!("SCXTNUM_EL0", "mov x9, #1\n msr s3_3_c13_c0_7, x9"),
        1 => tries!("CNTVCT_EL0", "mrs x9, cntvct_el0"),
        2 => tries!("CNTV_CVAL_EL0", "mov x9, #-1\n msr cntv_cval_el0, x9"),
        3 => tries!("PMCCNTR_EL0", "mrs x9, pmccntr_el0"),
        // DBGDTR_EL0.
        4 => tries!("DBGDTR_EL0", "mov x9, #1\n msr s2_3_c0_c4_0, x9"),
        // RDVL x9, #1 (SVE) and RDSVL x9, #1 (SME).
        5 => tries!("SVE", ".inst 0x04bf5029"),
        6 => tries!("SME", ".inst 0x04bf5829"),
        // TPIDR2_EL0.
        7 => tries!("TPIDR2_EL0", "mov x9, #1\n msr s3_3_c13_c0_5, x9"),
        8 => tries!("DAIF", "msr daifset, #2"),
        _ => None,
    }
}

#[cfg(target_arch = "x86_64")]
fn attempt(number: usize) -> Option<&'static str> {
    macro_rules! tries {
        ($name:literal, $code:literal) => {{
            println!("intruder: trying {}", $name);
            // SAFETY: none; this is the attack. The registers each names are
            // declared.
            unsafe { core::arch::asm!($code, out("rax") _, out("rcx") _, out("rdx") _, options(nostack)) };
            Some($name)
        }};
    }
    match number {
        // By their bytes, as the target has not these features.
        0 => tries!("WRFSBASE", "xor eax, eax\n .byte 0xf3, 0x48, 0x0f, 0xae, 0xd0"),
        1 => tries!("WRGSBASE", "xor eax, eax\n .byte 0xf3, 0x48, 0x0f, 0xae, 0xd8"),
        // WRPKRU: eax the rights, ecx and edx zero.
        2 => tries!("WRPKRU", "xor eax, eax\n xor ecx, ecx\n xor edx, edx\n .byte 0x0f, 0x01, 0xef"),
        3 => tries!("RDPMC", "xor ecx, ecx\n rdpmc"),
        _ => None,
    }
}

fn main(argument: usize) {
    if argument < ATTEMPTS {
        match attempt(argument) {
            Some(name) => println!("intruder: WRONG, {name} was not refused"),
            None => println!("intruder: nothing more to try"),
        }
        return;
    }
    println!("intruder: reading kernel memory at {argument:#x}");
    // SAFETY: none; this is the attack.
    let value = unsafe { core::ptr::read_volatile(argument as *const u8) };
    println!("intruder: read {value}, which should be impossible");
}
