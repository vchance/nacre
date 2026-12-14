//! Page tables. Portable: AArch64 and x86-64 both use four levels of 512
//! entries over 4 KiB pages, so only the bits in an entry differ, and those come
//! from `Arch`.
//!
//! The kernel's linear layout puts physical memory at an offset from its
//! address, which `Arch::linear` applies, though it maps only some of it. Page table entries and frames hold physical addresses.
#![forbid(unsafe_code)]

use core::marker::PhantomData;

use crate::arch::Arch;

pub const PAGE: usize = 4096;

/// What a block entry maps: 2 MiB.
pub const BLOCK: usize = 512 * PAGE;
const ENTRIES: usize = 512;

/// What memory is for, which decides its permissions. Nothing is both writable
/// and executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Code,
    ReadOnly,
    Data,
    /// Device registers: writable, uncached.
    Device,
    /// Device registers a program may only read.
    DeviceReadOnly,
}

/// `start..end`, both page aligned.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
}

#[repr(C, align(4096))]
pub struct Table([u64; ENTRIES]);

impl Table {
    pub const EMPTY: Table = Table([0; ENTRIES]);
}

/// Builds one set of tables in `pool`. The first table is the root.
pub struct Mapper<'a, A: Arch> {
    pool: &'a mut [Table],
    /// Where `pool` is in physical memory.
    pool_physical: usize,
    used: usize,
    machine: PhantomData<A>,
}

impl<'a, A: Arch> Mapper<'a, A> {
    /// `pool` must be zeroed, at `pool_physical` in physical memory.
    pub fn new(pool: &'a mut [Table], pool_physical: usize) -> Self {
        Mapper {
            pool,
            pool_physical,
            used: 1,
            machine: PhantomData,
        }
    }

    /// How many tables are in use, the root included.
    pub fn table_count(&self) -> usize {
        self.used
    }

    /// The root table's physical address.
    pub fn root(&self) -> usize {
        self.pool_physical
    }

    /// Maps a region, given by physical address, where the linear layout puts it.
    pub fn map(&mut self, region: Region) {
        self.map_at(region, A::linear(region.start));
    }

    /// Maps a region, given by physical address, at `at`. Panics if regions
    /// overlap or the pool runs out: both are kernel bugs.
    pub fn map_at(&mut self, region: Region, at: usize) {
        let Region { start, end, kind } = region;
        assert!(
            start % PAGE == 0 && end % PAGE == 0 && at % PAGE == 0,
            "unaligned region"
        );
        let mut address = start;
        while address < end {
            let virt = at + (address - start);
            // Use a 2 MiB block where one fits, to save tables.
            let block = address % BLOCK == 0 && virt % BLOCK == 0 && end - address >= BLOCK;
            address += if block && self.set(address, virt, 2, kind) {
                BLOCK
            } else {
                assert!(self.set(address, virt, 3, kind), "overlapping regions");
                PAGE
            };
        }
    }

    /// Makes the 2 MiB at `at`, aligned to it, a page table at physical
    /// `table`, which the caller fills, creating the tables above it. Panics if
    /// something is mapped there already.
    pub fn link(&mut self, at: usize, table: usize) {
        assert!(at % BLOCK == 0 && table % PAGE == 0, "unaligned link");
        let mut current = 0;
        for depth in 0..2 {
            let slot = index(at, depth);
            let entry = self.pool[current].0[slot];
            current = if entry == 0 {
                let next = self.used;
                assert!(next < self.pool.len(), "out of page tables");
                self.used += 1;
                self.pool[current].0[slot] =
                    A::table_entry(self.pool_physical + next * size_of::<Table>());
                next
            } else {
                assert!(!A::is_block(entry), "overlapping regions");
                (A::table_address(entry) - self.pool_physical) / size_of::<Table>()
            };
        }
        let slot = &mut self.pool[current].0[index(at, 2)];
        assert!(*slot == 0, "overlapping regions");
        *slot = A::table_entry(table);
    }

    /// The entry that maps `at`: a page's, or a 2 MiB block's. `None` if
    /// nothing is mapped there.
    pub fn lookup(&self, at: usize) -> Option<u64> {
        lookup::<A>(self.pool, self.pool_physical, at)
    }

    /// Writes the entry mapping physical `address` at `at`, at `level` (0 is
    /// the root). Returns false
    /// if something is already mapped there.
    fn set(&mut self, address: usize, at: usize, level: usize, kind: Kind) -> bool {
        let mut table = 0;
        for depth in 0..level {
            let index = index(at, depth);
            let entry = self.pool[table].0[index];
            table = if entry == 0 {
                let next = self.used;
                assert!(next < self.pool.len(), "out of page tables");
                self.used += 1;
                let next_table = self.pool_physical + next * size_of::<Table>();
                self.pool[table].0[index] = A::table_entry(next_table);
                next
            } else {
                assert!(!A::is_block(entry), "overlapping regions");
                (A::table_address(entry) - self.pool_physical) / size_of::<Table>()
            };
        }
        let slot = &mut self.pool[table].0[index(at, level)];
        if *slot != 0 {
            return false;
        }
        *slot = A::leaf_entry(address, kind, level == 2);
        true
    }
}

pub fn index(address: usize, depth: usize) -> usize {
    (address >> (39 - 9 * depth)) % ENTRIES
}

/// The entry that maps `at` in the tables built in `pool`, which is at
/// `pool_physical` in physical memory, from the root, its first table: a page's,
/// or a 2 MiB block's. `None` if nothing is mapped there.
pub fn lookup<A: Arch>(pool: &[Table], pool_physical: usize, at: usize) -> Option<u64> {
    let mut table = 0;
    for depth in 0..4 {
        let entry = pool[table].0[index(at, depth)];
        if entry == 0 {
            return None;
        }
        if depth == 3 || A::is_block(entry) {
            return Some(entry);
        }
        // A table outside the pool (the window's) is not walked.
        table = A::table_address(entry).checked_sub(pool_physical)? / size_of::<Table>();
        pool.get(table)?;
    }
    None
}
