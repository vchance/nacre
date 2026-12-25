//! Copies and word accesses that survive losing the memory they touch
//! (`docs/ipc.md` 4.15, decision 52).
//!
//! A service maps memory a client pays for. When the client goes, or takes
//! its memory back, the mapping goes from under the service: the kernel
//! signals the mapping's unmap notice (`map_with_notice`), and a thread of the
//! service that was reading the memory at that moment takes a fault. The
//! kernel lets a domain name one range of its code in which a data fault is
//! not the end of anything (`recover`): the thread goes on at one address the
//! domain chose. The range is the section below, the copy loop and the word
//! accesses together, and the address is their one error exit. A copy answers
//! `Err` in place of ending the program. A word access answers a fault in its
//! second result, which the ring crate turns into `ring::ProtocolError::Lost`.
//!
//! A domain has one such range, and this module's is it: a program that
//! calls `arm` leaves `recover` alone. `recover` is crate-private, so another
//! library cannot take the range.
//!
//! # What `Lost` means, and what to do about it
//!
//! The kernel recovers **every** read or write fault in the range. It
//! does not ask what the address was (`docs/ipc.md`, decision 49). So `Lost`
//! says that one byte could not be read or written, and not why:
//!
//! * the mapping has gone, or is going (its upper pages go first);
//! * the mapping is there, and does not allow the access: a client handed
//!   over memory without the right to write, and the copy wrote;
//! * the address was never the mapping's: a bug of this program.
//!
//! The rule, which the two programs that use this module follow
//! (`user/src/recover.rs`, `user/src/bin/consumer.rs`):
//!
//! 1. Check the address with `Lost::within`, against the mapping the copy
//!    was for. Outside it, the program is wrong: end, as a fault would have.
//! 2. Inside it, **close the session by deleting the capability the memory
//!    was mapped through.** That removes the mapping if it is still there,
//!    and is harmless if it is not.
//! 3. **Never wait for the unmap notice.** In the second case above none is
//!    on its way, and a thread that waits serves nobody again. The notice
//!    is given whenever the mapping's last page goes, the program's own
//!    `delete` included, so once `delete` has returned the bits are there:
//!    take them without waiting (`wait_until` with a deadline of 0) before
//!    the bits are used for another session.
//!
//! The thread that waits on the notification to reap sessions nobody was
//! copying from does block, on the notification alone; it is told of every
//! mapping that goes, and ignores the bits of sessions already closed.
//!
//! What is copied in is checked after the copy, never before: the peer can
//! change the memory at any moment, and the loop moves a byte at a time.
//!
//! The machines differ in what else recovers. On AArch64 every data abort
//! in the range does, an alignment fault among them; on x86-64 an access to
//! a non-canonical address is a general-protection fault and does not.
//!
//! The copy loops move a byte at a time. They are for descriptors and
//! messages; a faster one is the same few lines with a wider move. The word
//! routines are one access each, with the ordering in the instruction. The
//! ring uses relaxed and acquire loads, relaxed and release stores, a
//! relaxed swap, volatile lines and bytes, and one sequentially consistent
//! fence. The fence does not touch the peer's memory and sits outside the
//! range. A loaded word may be all ones, and a fault address may be zero,
//! so a word's failure is a nonzero second result, never the value itself.

use core::arch::global_asm;

use crate::Error;

// x0 to, x1 from, x2 length for the copy. x4 is 0 for that routine and 1 for
// a word routine, set before any access, and the fault exit branches on it.
// The kernel resumes at `nacre_guarded_fault` with the address in x0 and
// every other register as the fault left it.
//
// The copy answers (bytes left, address) in x0 and x1, both zero when all
// were copied. x2 still counts the byte that was not copied.
//
// A word routine answers (value, fault) in x0 and x1. The fault word is 0
// on success. On a fault it is the address, or 1 when that address was 0.
// x2 is cleared before the access. Ordering is the instruction: `ldr` /
// `ldar` / `ldar` then `dmb ish`, `str` / `stlr` / `dmb ish` then `stlr`,
// and `ldxr`/`stxr` (with `ldaxr` and `stlxr` where the ordering needs
// them). No LSE: this runs on a Cortex-A72. `nacre_guarded_fence` is
// `dmb ish` and sits outside the range.
//
// Nothing uses the stack, so x30 stays the caller's. The range is
// [nacre_guarded_start, nacre_guarded_end).
#[cfg(target_arch = "aarch64")]
global_asm!(
    ".pushsection .text.nacre_guarded,\"ax\",%progbits",
    ".balign 4",
    ".global nacre_guarded_copy",
    "nacre_guarded_copy:",
    "mov x4, #0",
    "cbz x2, copy_ok",
    ".global nacre_guarded_start",
    "nacre_guarded_start:",
    "1:",
    "ldrb w3, [x1], #1",
    "strb w3, [x0], #1",
    "subs x2, x2, #1",
    "b.ne 1b",
    "b copy_ok",
    ".global nacre_guarded_load32_relaxed",
    "nacre_guarded_load32_relaxed:",
    "mov x4, #1",
    "mov x2, #0",
    "ldr w0, [x0]",
    "b word_ok",
    ".global nacre_guarded_load32_acquire",
    "nacre_guarded_load32_acquire:",
    "mov x4, #1",
    "mov x2, #0",
    "ldar w0, [x0]",
    "b word_ok",
    ".global nacre_guarded_load32_seqcst",
    "nacre_guarded_load32_seqcst:",
    "mov x4, #1",
    "mov x2, #0",
    "ldar w0, [x0]",
    "dmb ish",
    "b word_ok",
    ".global nacre_guarded_store32_relaxed",
    "nacre_guarded_store32_relaxed:",
    "mov x4, #1",
    "mov x2, #0",
    "str w1, [x0]",
    "b word_ok",
    ".global nacre_guarded_store32_release",
    "nacre_guarded_store32_release:",
    "mov x4, #1",
    "mov x2, #0",
    "stlr w1, [x0]",
    "b word_ok",
    ".global nacre_guarded_store32_seqcst",
    "nacre_guarded_store32_seqcst:",
    "mov x4, #1",
    "mov x2, #0",
    "dmb ish",
    "stlr w1, [x0]",
    "b word_ok",
    ".global nacre_guarded_swap32_relaxed",
    "nacre_guarded_swap32_relaxed:",
    "mov x4, #1",
    "mov x2, #0",
    "2:",
    "ldxr w3, [x0]",
    "stxr w5, w1, [x0]",
    "cbnz w5, 2b",
    "mov w0, w3",
    "b word_ok",
    ".global nacre_guarded_swap32_acquire",
    "nacre_guarded_swap32_acquire:",
    "mov x4, #1",
    "mov x2, #0",
    "3:",
    "ldaxr w3, [x0]",
    "stxr w5, w1, [x0]",
    "cbnz w5, 3b",
    "mov w0, w3",
    "b word_ok",
    ".global nacre_guarded_swap32_release",
    "nacre_guarded_swap32_release:",
    "mov x4, #1",
    "mov x2, #0",
    "4:",
    "ldxr w3, [x0]",
    "stlxr w5, w1, [x0]",
    "cbnz w5, 4b",
    "mov w0, w3",
    "b word_ok",
    ".global nacre_guarded_swap32_acqrel",
    "nacre_guarded_swap32_acqrel:",
    "mov x4, #1",
    "mov x2, #0",
    "5:",
    "ldaxr w3, [x0]",
    "stlxr w5, w1, [x0]",
    "cbnz w5, 5b",
    "mov w0, w3",
    "b word_ok",
    ".global nacre_guarded_swap32_seqcst",
    "nacre_guarded_swap32_seqcst:",
    "mov x4, #1",
    "mov x2, #0",
    "6:",
    "ldaxr w3, [x0]",
    "stlxr w5, w1, [x0]",
    "cbnz w5, 6b",
    "dmb ish",
    "mov w0, w3",
    "b word_ok",
    ".global nacre_guarded_read64",
    "nacre_guarded_read64:",
    "mov x4, #1",
    "mov x2, #0",
    "ldr x0, [x0]",
    "b word_ok",
    ".global nacre_guarded_write64",
    "nacre_guarded_write64:",
    "mov x4, #1",
    "mov x2, #0",
    "str x1, [x0]",
    "b word_ok",
    ".global nacre_guarded_end",
    "nacre_guarded_end:",
    "copy_ok:",
    "mov x0, #0",
    "mov x1, #0",
    "ret",
    "word_ok:",
    "mov x1, #0",
    "ret",
    ".global nacre_guarded_fence",
    "nacre_guarded_fence:",
    "dmb ish",
    "ret",
    ".global nacre_guarded_fault",
    "nacre_guarded_fault:",
    "cbnz x4, 7f",
    "mov x1, x0",
    "mov x0, x2",
    "ret",
    "7:",
    "cmp x0, #0",
    "csinc x1, x0, xzr, ne",
    "mov x0, #0",
    "ret",
    ".popsection",
);

// rdi to, rsi from, rdx length (System V). r8 is 0 for the copy and 1 for a
// word routine. The copy answers (bytes left, address) in rax and rdx. A
// fault leaves rcx as the bytes not yet copied; the kernel resumes at
// `nacre_guarded_fault` with the address in rdi.
//
// A word routine answers (value, fault) in rax and rdx. The fault word is 0
// on success, else the address, or 1 when that address was 0. rcx is cleared
// before the access. Relaxed and acquire loads are the same `mov`, and so
// are relaxed and release stores. A sequentially consistent load is `mov`
// then `mfence`; a sequentially consistent store, and every swap, is
// `xchg`, which has no weaker form. `nacre_guarded_fence` is `mfence` and
// sits outside the range. Nothing else uses the stack. The direction flag
// is clear, as the call convention has it.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".pushsection .text.nacre_guarded,\"ax\",@progbits",
    ".global nacre_guarded_copy",
    "nacre_guarded_copy:",
    "xor r8d, r8d",
    "mov rcx, rdx",
    ".global nacre_guarded_start",
    "nacre_guarded_start:",
    "rep movsb",
    "jmp copy_ok",
    ".global nacre_guarded_load32_relaxed",
    ".global nacre_guarded_load32_acquire",
    "nacre_guarded_load32_relaxed:",
    "nacre_guarded_load32_acquire:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov eax, dword ptr [rdi]",
    "jmp word_ok",
    ".global nacre_guarded_load32_seqcst",
    "nacre_guarded_load32_seqcst:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov eax, dword ptr [rdi]",
    "mfence",
    "jmp word_ok",
    ".global nacre_guarded_store32_relaxed",
    ".global nacre_guarded_store32_release",
    "nacre_guarded_store32_relaxed:",
    "nacre_guarded_store32_release:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov dword ptr [rdi], esi",
    "jmp word_ok",
    ".global nacre_guarded_store32_seqcst",
    "nacre_guarded_store32_seqcst:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov eax, esi",
    "xchg dword ptr [rdi], eax",
    "jmp word_ok",
    ".global nacre_guarded_swap32_relaxed",
    ".global nacre_guarded_swap32_acquire",
    ".global nacre_guarded_swap32_release",
    ".global nacre_guarded_swap32_acqrel",
    ".global nacre_guarded_swap32_seqcst",
    "nacre_guarded_swap32_relaxed:",
    "nacre_guarded_swap32_acquire:",
    "nacre_guarded_swap32_release:",
    "nacre_guarded_swap32_acqrel:",
    "nacre_guarded_swap32_seqcst:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov eax, esi",
    "xchg dword ptr [rdi], eax",
    "jmp word_ok",
    ".global nacre_guarded_read64",
    "nacre_guarded_read64:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov rax, qword ptr [rdi]",
    "jmp word_ok",
    ".global nacre_guarded_write64",
    "nacre_guarded_write64:",
    "mov r8d, 1",
    "xor ecx, ecx",
    "mov qword ptr [rdi], rsi",
    "jmp word_ok",
    ".global nacre_guarded_end",
    "nacre_guarded_end:",
    "copy_ok:",
    "xor eax, eax",
    "xor edx, edx",
    "ret",
    "word_ok:",
    "xor edx, edx",
    "ret",
    ".global nacre_guarded_fence",
    "nacre_guarded_fence:",
    "mfence",
    "ret",
    ".global nacre_guarded_fault",
    "nacre_guarded_fault:",
    "test r8, r8",
    "jnz 1f",
    "mov rax, rcx",
    "mov rdx, rdi",
    "ret",
    "1:",
    "mov rdx, rdi",
    "test rdx, rdx",
    "jnz 2f",
    "mov edx, 1",
    "2:",
    "xor eax, eax",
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

impl Lost {
    /// Whether the address is among the `length` bytes at `base`: the
    /// mapping the copy was for. If not, the fault was the program's own
    /// (the module comment, rule 1).
    pub fn within(&self, base: usize, length: usize) -> bool {
        self.address >= base && self.address - base < length
    }
}

/// Makes this module's routines the domain's recovery range. Once for the
/// program, before the first copy or ring access that may fault and before
/// any other thread is started; until then a fault ends the program as any
/// fault does. `Invalid` on a kernel without `RECOVER`.
pub fn arm() -> Result<(), Error> {
    if !crate::has_recovery() {
        return Err(Error::Invalid);
    }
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

/// Whether the memory object just mapped at `at` is longer than `window`
/// bytes. `map` maps the whole object, whatever its owner claims of it, and
/// tells no program its size: a byte past the window that reads is the
/// object's. A server asks before it uses a client's buffer, and refuses one
/// that reaches past its window by deleting it.
///
/// # Safety
/// As `copy`: nothing is mapped at `at + window` but what is left of that
/// object, if anything.
pub unsafe fn reaches_past(at: usize, window: usize) -> bool {
    let mut past = [0u8; 1];
    // SAFETY: the caller's promise; the copy is the guarded one.
    unsafe { copy_in((at + window) as *const u8, &mut past) }.is_ok()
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
