//! Copies that survive losing the memory they touch (`docs/ipc.md` 4.15).
//!
//! A service maps memory a client pays for. When the client goes, or takes
//! its memory back, the mapping goes from under the service: the kernel
//! signals the mapping's unmap notice (`map_with_notice`), and a thread of the
//! service that was reading the memory at that moment takes a fault. The
//! kernel lets a domain name one range of its code in which a data fault is
//! not the end of anything (`recover`): the thread goes on at an address the
//! domain chose. The range is the copy loop below, and the address is its
//! error exit, so a copy answers `Err` in place of ending the program.
//!
//! A domain has one such range, and this module's is it: a program that
//! calls `arm` leaves `recover` alone.
//!
//! The loops copy a byte at a time. They are for descriptors and messages;
//! a faster one is the same few lines with a wider move.

use core::arch::global_asm;

use crate::Error;

// x0 to, x1 from, x2 length. Answers (bytes left, address) in x0 and x1: both
// zero when all were copied. The kernel resumes at `nacre_guarded_fault` with
// the address in x0 and everything else as the faulting load or store left
// it: x2 still counts the byte that was not copied. Nothing here uses the
// stack, so the return address in x30 is the caller's on both ways out.
#[cfg(target_arch = "aarch64")]
global_asm!(
    ".pushsection .text.nacre_guarded,\"ax\",%progbits",
    ".balign 4",
    ".global nacre_guarded_copy",
    "nacre_guarded_copy:",
    "cbz x2, 2f",
    ".global nacre_guarded_start",
    "nacre_guarded_start:",
    "1:",
    "ldrb w3, [x1], #1",
    "strb w3, [x0], #1",
    "subs x2, x2, #1",
    "b.ne 1b",
    ".global nacre_guarded_end",
    "nacre_guarded_end:",
    "2:",
    "mov x0, #0",
    "mov x1, #0",
    "ret",
    ".global nacre_guarded_fault",
    "nacre_guarded_fault:",
    "mov x1, x0",
    "mov x0, x2",
    "ret",
    ".popsection",
);

// rdi to, rsi from, rdx length (System V). Answers (bytes left, address) in
// rax and rdx. A fault leaves the instruction pointer on the `rep movsb`,
// with rcx the bytes not yet copied; the kernel resumes at
// `nacre_guarded_fault` with the address in rdi. Nothing here uses the stack.
// The direction flag is clear, as the call convention has it.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".pushsection .text.nacre_guarded,\"ax\",@progbits",
    ".global nacre_guarded_copy",
    "nacre_guarded_copy:",
    "mov rcx, rdx",
    ".global nacre_guarded_start",
    "nacre_guarded_start:",
    "rep movsb",
    ".global nacre_guarded_end",
    "nacre_guarded_end:",
    "xor eax, eax",
    "xor edx, edx",
    "ret",
    ".global nacre_guarded_fault",
    "nacre_guarded_fault:",
    "mov rax, rcx",
    "mov rdx, rdi",
    "ret",
    ".popsection",
);

/// What the copy routine answers, in the two result registers.
#[repr(C)]
struct Answer {
    left: usize,
    address: usize,
}

unsafe extern "C" {
    fn nacre_guarded_copy(to: *mut u8, from: *const u8, length: usize) -> Answer;
    static nacre_guarded_start: u8;
    static nacre_guarded_end: u8;
    static nacre_guarded_fault: u8;
}

/// A copy that could not be finished: the memory was not there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lost {
    /// The address that could not be read or written.
    pub address: usize,
    /// How many bytes were not copied, the one at `address` among them.
    pub left: usize,
}

/// Makes the copy routines of this module the domain's recovery range. Once
/// for the program, before the first copy that may fault; until then a copy
/// from memory that has gone ends the program as any fault does.
pub fn arm() -> Result<(), Error> {
    let [start, end, resume] = [
        &raw const nacre_guarded_start,
        &raw const nacre_guarded_end,
        &raw const nacre_guarded_fault,
    ]
    .map(|label| label as usize);
    crate::recover(start, end, resume)
}

/// Copies `length` bytes from `from` to `to`, and answers `Err` if one of
/// them was not there to read or write.
///
/// # Safety
/// Each of the two ranges must be memory the caller may read (`from`) or
/// write (`to`) for as long as it is mapped, and must not overlap the other.
/// One of them may stop being mapped at any moment, which is the point; the
/// kernel then recovers the fault whatever the address, so a range that was
/// never the caller's is not caught here.
pub unsafe fn copy(to: *mut u8, from: *const u8, length: usize) -> Result<(), Lost> {
    // SAFETY: the caller's promise; the routine touches nothing else, keeps
    // to the C call convention, and its fault exit returns as its end does.
    let Answer { left, address } = unsafe { nacre_guarded_copy(to, from, length) };
    if left == 0 { Ok(()) } else { Err(Lost { address, left }) }
}

/// Fills `into` from shared memory at `from`.
///
/// # Safety
/// As `copy`: `from` is `into.len()` bytes the caller may read while they
/// are mapped, and not part of `into`.
pub unsafe fn copy_in(from: *const u8, into: &mut [u8]) -> Result<(), Lost> {
    // SAFETY: `into` is the caller's own, and the rest is its promise.
    unsafe { copy(into.as_mut_ptr(), from, into.len()) }
}

/// Writes `from` to shared memory at `to`.
///
/// # Safety
/// As `copy`: `to` is `from.len()` bytes the caller may write while they
/// are mapped, and not part of `from`.
pub unsafe fn copy_out(from: &[u8], to: *mut u8) -> Result<(), Lost> {
    // SAFETY: `from` is the caller's own, and the rest is its promise.
    unsafe { copy(to, from.as_ptr(), from.len()) }
}
