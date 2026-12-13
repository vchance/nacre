//! A simulated machine, so the portable code runs on the host. Physical memory
//! is a heap buffer, aligned to pages, and the kernel sees physical address `p`
//! at the buffer's address plus `p`. Page table entries use a simple format of
//! their own, which `decode` reads back.
//!
//! One machine per thread, installed by `World::new` and removed when it is
//! dropped, so tests run in parallel without sharing memory.

use std::cell::{Cell, RefCell};
use std::vec::Vec;

use crate::arch::Arch;
use crate::frames::FrameAllocator;
use crate::mm::{Kind, PAGE};
use crate::sync::atomic::AtomicU64;

const VALID: u64 = 1;
/// Set for a table or a page, clear for a block.
const TABLE_OR_PAGE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const WRITABLE: u64 = 1 << 3;
const EXECUTABLE: u64 = 1 << 4;
const DEVICE: u64 = 1 << 5;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;

#[repr(C, align(4096))]
struct Page([u8; PAGE]);

thread_local! {
    /// Where physical address 0 is, and the allocator.
    static MACHINE: Cell<Option<(usize, &'static FrameAllocator)>> = const { Cell::new(None) };
    /// The ranges `sync_code` was called for.
    static SYNCED: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
}

/// The simulated machine, as a type for the portable code to be generic over.
pub struct Fake;

/// What a page table entry says, for tests to check against what was asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub address: usize,
    pub block: bool,
    pub user: bool,
    pub writable: bool,
    pub executable: bool,
    pub device: bool,
}

/// A machine's memory. Dropping it removes the machine.
pub struct World {
    memory: Vec<Page>,
    frames: &'static FrameAllocator,
    total: usize,
}

impl World {
    /// `frames` frames of memory, all of them free except frame 0.
    pub fn new(frames: usize) -> World {
        assert!(MACHINE.get().is_none(), "one machine per thread");
        let memory: Vec<Page> = (0..frames).map(|_| Page([0xa5; PAGE])).collect();
        let words: &'static [AtomicU64] = std::boxed::Box::leak(
            (0..frames.div_ceil(64).max(1))
                .map(|_| AtomicU64::new(0))
                .collect(),
        );
        let allocator = std::boxed::Box::leak(std::boxed::Box::new(FrameAllocator::new(words)));
        allocator.add(0, frames * PAGE);
        let base = memory.as_ptr() as usize;
        MACHINE.set(Some((base, allocator)));
        SYNCED.with(|synced| synced.borrow_mut().clear());
        World {
            memory,
            frames: allocator,
            total: allocator.free_count(),
        }
    }

    /// How many frames the allocator was given.
    pub fn total(&self) -> usize {
        self.total
    }

    pub fn free_count(&self) -> usize {
        self.frames.free_count()
    }

    /// Physical addresses the machine has.
    pub fn size(&self) -> usize {
        self.memory.len() * PAGE
    }

    /// The ranges passed to `sync_code` so far, as (address, length).
    pub fn synced(&self) -> Vec<(usize, usize)> {
        SYNCED.with(|synced| synced.borrow().clone())
    }
}

impl Drop for World {
    fn drop(&mut self) {
        MACHINE.set(None);
    }
}

/// Reads a page table entry made by `Fake`.
pub fn decode(entry: u64) -> Decoded {
    Decoded {
        address: (entry & ADDRESS) as usize,
        block: entry & TABLE_OR_PAGE == 0,
        user: entry & USER != 0,
        writable: entry & WRITABLE != 0,
        executable: entry & EXECUTABLE != 0,
        device: entry & DEVICE != 0,
    }
}

fn permissions(kind: Kind) -> u64 {
    match kind {
        Kind::Code => EXECUTABLE,
        Kind::ReadOnly => 0,
        Kind::Data => WRITABLE,
        Kind::Device => WRITABLE | DEVICE,
    }
}

impl Arch for Fake {
    const ELF_MACHINE: u16 = 183;

    fn virt(physical: usize) -> usize {
        MACHINE.get().expect("no machine on this thread").0 + physical
    }

    fn frames() -> &'static FrameAllocator {
        MACHINE.get().expect("no machine on this thread").1
    }

    fn sync_code(address: usize, length: usize) {
        SYNCED.with(|synced| synced.borrow_mut().push((address, length)));
    }

    fn table_entry(address: usize) -> u64 {
        address as u64 | VALID | TABLE_OR_PAGE
    }

    fn table_address(entry: u64) -> usize {
        (entry & ADDRESS) as usize
    }

    fn is_block(entry: u64) -> bool {
        entry & (VALID | TABLE_OR_PAGE) == VALID
    }

    fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64 {
        let form = if block { 0 } else { TABLE_OR_PAGE };
        address as u64 | VALID | form | permissions(kind)
    }

    fn user_table_entry(address: usize) -> u64 {
        Self::table_entry(address)
    }

    fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
        assert!(!matches!(kind, Kind::Device), "programs get no devices");
        address as u64 | VALID | TABLE_OR_PAGE | USER | permissions(kind)
    }

    fn user_frame(entry: u64) -> Option<usize> {
        let wanted = VALID | TABLE_OR_PAGE | USER;
        (entry & wanted == wanted).then(|| Self::table_address(entry))
    }

    fn prepare_user_root(_root: &mut [u64; 512]) {}
}
