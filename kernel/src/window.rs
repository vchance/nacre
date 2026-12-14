//! The per-core window: how the kernel reaches a sandbox frame, which it
//! otherwise never maps (`docs/no-direct-map.md`).
//!
//! A few kernel pages per core, all in one page table that every address space
//! shares. Core `c`'s slot `s` is page `c * SLOTS + s` of that table, and only
//! core `c` ever writes that entry or uses that address, so mapping needs no
//! lock and no shootdown: one entry write to map, one entry write and one
//! local TLB invalidation to unmap.
//!
//! Interrupt safety: `with` masks interrupts on its core for as long as the
//! frame is mapped, so no interrupt handler runs on the core meanwhile and no
//! slot can be taken twice. (The kernel runs with interrupts masked anyway,
//! apart from sleeping in `idle`; the mask makes that a property of the window
//! rather than of its callers.) A debug check catches a slot used twice.

use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::Relaxed;

use crate::arch::{self, paging};
use crate::frames::KERNEL;
use crate::mm::PAGE;

/// Window pages per core: one for the page being written or read, one spare for
/// a copy between two.
pub const SLOTS: usize = 2;

/// Where core 0's slot 0 is: the last root entry, so that the linear layout
/// below it can reach all the physical memory the kernel maps (`frames`).
pub const BASE: usize = arch::DIRECT + (255 << 39);

/// The window's page table: one level-1 table, 2 MiB of addresses.
#[repr(C, align(4096))]
pub struct Table([AtomicU64; 512]);

pub static TABLE: Table = Table([const { AtomicU64::new(0) }; 512]);

const _: () = assert!(arch::MAX_CORES * SLOTS <= 512);

/// Runs `f` with the sandbox frame `physical` mapped in this core's slot.
pub fn with<R>(slot: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R {
    assert!(slot < SLOTS && physical % PAGE == 0);
    debug_assert!(
        !KERNEL.contains(physical),
        "the window is for sandbox frames: {physical:#x}"
    );
    let saved = paging::mask_interrupts();
    let index = arch::core_id() * SLOTS + slot;
    assert!(index < arch::MAX_CORES * SLOTS);
    let entry = &TABLE.0[index];
    let at = BASE + index * PAGE;
    debug_assert!(entry.load(Relaxed) == 0, "window slot used twice");
    entry.store(paging::window_entry(physical), Relaxed);
    paging::window_published();
    let result = f(at as *mut u8);
    entry.store(0, Relaxed);
    paging::window_flush(at);
    paging::restore_interrupts(saved);
    result
}

/// Writes a mark to the sandbox frame `physical` through this core's window and
/// reads it back: that memory is there, for the boot check.
pub fn probe(physical: usize) -> bool {
    const MARK: u64 = 0x6e61_6372_655f_7261;
    with(0, physical, |page| {
        let word = page.cast::<u64>();
        // SAFETY: the window maps the whole frame at `page`, writable, and the
        // caller owns it.
        unsafe {
            word.write_volatile(MARK ^ physical as u64);
            let read = word.read_volatile();
            word.write_volatile(0);
            read == MARK ^ physical as u64
        }
    })
}
