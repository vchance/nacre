//! What the portable code needs from a machine. The kernel implements it once
//! per architecture; tests implement it with a simulated machine (`fake`).
//!
//! Everything is an associated function, not a method, because there is one
//! machine and the portable types are generic over it rather than holding it.

use crate::frames::FrameAllocator;
use crate::mm::Kind;

pub trait Arch: 'static + Send + Sync {
    /// The machine's number in an ELF header.
    const ELF_MACHINE: u16;

    /// Where the kernel's linear layout puts the physical address `physical`:
    /// an address for building tables. Nothing says it is mapped; the kernel
    /// maps only its image, the kernel pool, device registers and the windows.
    fn linear(physical: usize) -> usize;

    /// Where the kernel sees `physical`, a frame it has: one of the kernel
    /// pool (the floor), which it keeps mapped, or one it took from sandbox
    /// memory with `kernel_map` and has not given back. Debug builds refuse any
    /// other frame.
    fn kernel_virt(physical: usize) -> usize;

    /// `kernel_virt` as a pointer, which is how the portable code reaches the
    /// frames it has. A test's machine derives it from the memory it owns:
    /// Miri does not know where a pointer made from a number came from, and
    /// keeps a record of every reference made through one for good, so that
    /// each access of a test costs more than the one before.
    #[inline]
    fn kernel_ptr(physical: usize) -> *mut u8 {
        Self::kernel_virt(physical) as *mut u8
    }

    /// Maps `physical`, a frame of sandbox memory the caller has claimed, at
    /// its linear address in the kernel's half, writable data, never
    /// executable. The tables that hold the entry exist already (they were
    /// made at boot for all of RAM), so this writes one entry, which nobody
    /// else writes: no lock, no allocation. Makes the entry visible to every
    /// core's table walker before it returns.
    fn kernel_map(physical: usize);

    /// Removes the mapping `kernel_map` made, and forgets translations of it:
    /// on every core on AArch64 (a broadcast invalidation); on this core on
    /// x86-64, where another core's stale translation is harmless (nothing
    /// reads the frame through it, and any new mapping of the frame is at the
    /// same address with the same permissions; `docs/limits.md` section 3).
    fn kernel_unmap(physical: usize);

    /// Runs `f` with a pointer to the `PAGE` bytes of `physical`, a sandbox
    /// frame, mapped in this core's window slot `slot` (0 or 1) for as long as
    /// `f` runs, and unmapped after. This is the only way the kernel reaches a
    /// sandbox frame. No other core can see the mapping, and `f` runs with
    /// interrupts masked, so nothing on this core can use the slot meanwhile;
    /// using a slot already in use is a bug. `f` must not block, and must not
    /// keep the pointer.
    fn with_window<R>(slot: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R;

    /// The number of the core the caller runs on, from 0. The allocators ask
    /// only once their cores have cursors (`FrameAllocator::set_cursors`).
    fn core() -> usize;

    /// The allocator over this machine's sandbox memory: pages programs use.
    fn frames() -> &'static FrameAllocator;
    /// The allocator over the kernel pool: page tables, kernel objects.
    fn kernel_frames() -> &'static FrameAllocator;

    /// Orders the page-table writes made so far before anything after it, as
    /// the table walkers of every core see them. Needed after adding or
    /// clearing an entry, and before linking a freshly zeroed table. A
    /// processor whose walkers see writes in order (x86-64) needs nothing, and
    /// neither do the host fakes, which have no walkers.
    fn publish_tables() {}

    /// Cleans instructions just written at `address` out of the data side.
    /// Nothing may run them until `invalidate_code` has followed.
    fn clean_code(address: usize, length: usize);

    /// After `clean_code` of every page of a batch and before any entry that
    /// lets one be run is written: every core forgets what it had fetched.
    /// Once a batch, not once a page.
    fn invalidate_code() {}

    /// An entry pointing at the table at physical `address`.
    fn table_entry(address: usize) -> u64;
    /// The physical address a table entry points at.
    fn table_address(entry: u64) -> usize;
    /// Whether an entry maps a block of memory rather than pointing at a table.
    fn is_block(entry: u64) -> bool;
    /// A kernel entry mapping physical `address`; a 2 MiB block if `block`.
    fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64;
    /// Like `table_entry`, for a program's tables.
    fn user_table_entry(address: usize) -> u64;
    /// An entry for a page a program can reach and the kernel cannot execute.
    fn user_leaf_entry(address: usize, kind: Kind) -> u64;
    /// The frame behind a page a program can read, if `entry` maps one.
    fn user_frame(entry: u64) -> Option<usize>;
    /// Prepares the root table of a new program's address space.
    fn prepare_user_root(root: &mut [u64; 512]);
}
