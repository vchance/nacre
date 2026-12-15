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

    /// Where the kernel sees `physical`, a frame of the kernel pool, which it
    /// keeps mapped. Debug builds refuse any other frame.
    fn kernel_virt(physical: usize) -> usize;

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

    /// Makes instructions just written at `address` runnable.
    fn sync_code(address: usize, length: usize);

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
