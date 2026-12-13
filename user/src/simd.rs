//! x86-64 only: a check that SSE registers keep their values while the kernel
//! preempts the program, moves it between cores, and takes its system calls.
//! The programs are built soft-float, so the compiler never touches xmm
//! registers, and no clobber is declared: nothing else in the program touches
//! them. These functions set and read a few directly.

use core::arch::asm;

/// Three registers' worth, derived from `seed`, so two programs can tell their
/// registers from each other's.
fn pattern(seed: u64) -> [u64; 6] {
    let mut x = seed | 1;
    let mut out = [0; 6];
    for slot in &mut out {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *slot = x;
    }
    out
}

/// Fills xmm6, xmm7 and xmm15 from `seed`.
///
/// # Safety
/// Nothing else may use these registers meanwhile, which holds for code the
/// compiler builds soft-float.
pub unsafe fn load(seed: u64) {
    let p = pattern(seed);
    // SAFETY: reads 48 bytes of `p`; only the named registers change.
    unsafe {
        asm!(
            "movups xmm6, [{p}]",
            "movups xmm7, [{p} + 16]",
            "movups xmm15, [{p} + 32]",
            p = in(reg) p.as_ptr(),
            options(nostack),
        );
    }
}

/// Whether xmm6, xmm7 and xmm15 still hold what `load(seed)` put there.
///
/// # Safety
/// As `load`.
pub unsafe fn intact(seed: u64) -> bool {
    let mut found = [0u64; 6];
    // SAFETY: writes 48 bytes of `found`.
    unsafe {
        asm!(
            "movups [{f}], xmm6",
            "movups [{f} + 16], xmm7",
            "movups [{f} + 32], xmm15",
            f = in(reg) found.as_mut_ptr(),
            options(nostack),
        );
    }
    found == pattern(seed)
}
