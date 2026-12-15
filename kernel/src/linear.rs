//! The kernel's half maps no sandbox memory (`docs/no-direct-map.md`), but it
//! may map one frame at a time, for as long as the kernel uses it: when the
//! kernel pool (the floor) is empty, a kernel object takes a frame from
//! sandbox memory (`nacre_core::frames`, `docs/limits.md` section 3). That
//! frame is mapped at its linear address, `DIRECT` plus where it is, like every
//! frame of the floor, and unmapped when it is freed.
//!
//! **No allocation, no lock, at the time.** `prepare` makes at boot a last
//! level table for every 2 MiB of RAM (about 0.2% of it, out of the floor),
//! and every table above it, so that mapping is one entry written, and
//! unmapping one entry cleared and forgotten. The entry belongs to whoever
//! holds the frame, which the sandbox allocator handed out once, so no two
//! cores write one. The upper half of an x86-64 root is copied into every
//! program's root when it is made, which is why the upper tables must exist
//! before the first program does: they are shared, and only the last level's
//! entries change afterwards.
//!
//! **Unmapping.** AArch64 broadcasts the invalidation to every core, so no core
//! has a translation of the frame when it goes back to sandbox memory. x86-64
//! has no such instruction. There the entry is global, so the `invlpg` of the
//! core that unmaps forgets it under every PCID, and the unmap is counted
//! (`paging::kernel_unmapped`); every other core compares the count with what
//! it last saw, and forgets all its translations if they differ, when it
//! comes from a program or from sleep and before it runs a program or takes a
//! step of kernel work (`process::Cpu::run`, `idle`). So a core other than the
//! one that unmapped keeps the stale translation at most to the end of the
//! stretch of kernel code it was in at the time, in which interrupts are
//! masked and nothing new reaches it from a program. No kernel code reads
//! the frame through it (a bug that did would have read a free kernel frame
//! before), and if the frame is mapped again it is at the same address with
//! the same permissions. Making it exact (an interrupt to every core and a
//! wait for cores that are in the kernel, with locks held, for each frame
//! freed) was judged more than that window is worth; `docs/limits.md`
//! section 3 gives the reasoning, and what the earlier form (no flush on
//! other cores at all, nor under other PCIDs) left open.

use core::sync::atomic::AtomicU64;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use nacre_core::arch::Arch;
use nacre_core::mm::{BLOCK, PAGE, index};

use crate::arch::{self, paging};
use crate::frames::{KERNEL, LIMIT};
use crate::machine::Hw;

/// The table at physical `address`, which is the kernel's: in its image or the
/// floor, mapped.
fn table(address: usize) -> &'static [AtomicU64; 512] {
    // SAFETY: tables of the kernel's root are in its image or in floor
    // frames that `prepare` took and never frees, all mapped at their linear
    // addresses, page aligned; a table's entries are plain integers, and all
    // accesses to them are atomic.
    unsafe { &*(Hw::linear(address) as *const [AtomicU64; 512]) }
}

/// Makes sure that the last level table for the 2 MiB at `at`, a linear
/// address, exists, unless a block entry maps it already. `false` if the floor
/// is out of frames.
fn ensure(at: usize) -> bool {
    let mut current = paging::kernel_root();
    for depth in 0..3 {
        let slot = &table(current)[index(at, depth)];
        let entry = slot.load(Acquire);
        if entry == 0 {
            let Some(frame) = KERNEL.allocate::<Hw>() else {
                return false;
            };
            // The floor's frames are never freed again.
            let next = frame.address();
            core::mem::forget(frame);
            slot.store(paging::table_entry(next), Release);
            current = next;
        } else if paging::is_block(entry) {
            return true;
        } else {
            current = paging::table_address(entry);
        }
    }
    true
}

/// Makes the tables for every frame of RAM the allocators cover, once, with
/// the floor holding its frames and before any program has an address space.
pub fn prepare() {
    arch::free_ram(|start, end| {
        let (start, end) = (start.max(PAGE), end.min(LIMIT));
        let mut block = start & !(BLOCK - 1);
        while block < end {
            assert!(
                ensure(Hw::linear(block)),
                "the kernel pool cannot hold the tables that map RAM"
            );
            block += BLOCK;
        }
    });
    paging::publish_tables();
}

/// The last level entry for the linear address `at`, whose table `prepare`
/// made.
fn entry(at: usize) -> &'static AtomicU64 {
    let mut current = paging::kernel_root();
    for depth in 0..3 {
        let entry = table(current)[index(at, depth)].load(Acquire);
        assert!(
            entry != 0 && !paging::is_block(entry),
            "no table for the frame at {at:#x}"
        );
        current = paging::table_address(entry);
    }
    &table(current)[index(at, 3)]
}

/// Maps the frame at `physical`, which the caller owns, writable data.
pub fn map(physical: usize) {
    let slot = entry(Hw::linear(physical));
    debug_assert!(slot.load(Relaxed) == 0, "frame mapped in the kernel's half twice");
    slot.store(paging::grown_entry(physical), Release);
    paging::kernel_mapped();
}

/// Unmaps it, and forgets the translation (see the module comment).
pub fn unmap(physical: usize) {
    let at = Hw::linear(physical);
    let slot = entry(at);
    debug_assert!(slot.load(Relaxed) != 0, "frame not mapped in the kernel's half");
    slot.store(0, Release);
    paging::kernel_unmapped(at);
}

/// Whether the kernel's tables map the frame at `physical`: for the boot check.
pub fn is_mapped(physical: usize) -> bool {
    entry(Hw::linear(physical)).load(Acquire) != 0
}

/// Writes and reads the first and last word of the frame at `address`, which
/// the caller owns and has mapped, and says whether it was zeroed and kept what
/// was written: for the boot check.
pub fn exercise(address: usize) -> bool {
    let at = Hw::kernel_virt(address) as *mut u64;
    // SAFETY: the frame is the caller's alone, a whole page mapped writable
    // at `at`, so the first and last of its 512 words are in it.
    unsafe {
        let zeroed = at.read() == 0 && at.add(511).read() == 0;
        at.write(0x6e61_6372_65);
        at.add(511).write(!0);
        zeroed && at.read() == 0x6e61_6372_65 && at.add(511).read() == !0
    }
}
