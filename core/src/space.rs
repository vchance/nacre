//! A program's address space: the kernel's mappings, which the program cannot
//! touch, plus its page tables. The tables are its own, counted and charged to
//! its owner's budget, and freed in bounded steps (`free_step`) or when it is
//! dropped; the pages mapped are not.

use core::marker::PhantomData;
use core::sync::atomic::AtomicU8;
use core::sync::atomic::Ordering::Relaxed;

use crate::arch::Arch;
use crate::frames::{Frame, release_kernel};
use crate::mm::{Kind, PAGE, index};

/// Root entry for program memory. The kernel maps nothing there.
const USER_ENTRY: usize = 128;
/// Program memory: one root entry, 512 GiB.
pub const USER_BASE: usize = USER_ENTRY << 39;
pub const USER_END: usize = USER_BASE + (1 << 39);

/// How much of program memory one last-level table maps: 2 MiB.
const LEAF_SPAN: usize = 512 * PAGE;
/// How much one table of the level above maps: 1 GiB.
const MIDDLE_SPAN: usize = 512 * LEAF_SPAN;

/// Why a page could not be mapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    /// Something is mapped there already.
    Taken,
    /// A table was needed and the space may hold no more frames, or memory
    /// ran out.
    NoMemory,
}

/// One hold of REGION_UNMAP (docs/pager.md section 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionUnmap {
    /// First unprocessed address, equal to the exclusive end when done.
    pub next: usize,
    /// Present pages cleared in this hold.
    pub pages: usize,
}

impl RegionUnmap {
    /// The caller owes one shootdown if any translation was removed.
    pub fn needs_shootdown(&self) -> bool {
        self.pages != 0
    }
}

/// A program's page tables. It owns its tables and nothing else: the pages
/// mapped are memory objects', which outlive it or not as their references
/// say. The tables are **counted, not listed** (`docs/limits.md` 4.3): how many
/// there can be follows from what the owner's budget pays, and they are found
/// again, to be freed, by walking them (`free_step`).
pub struct AddressSpace<A: Arch> {
    /// The root table; 0 once `free_step` has freed everything.
    root: usize,
    /// How many page tables it holds, the root among them: kernel frames.
    tables: usize,
    /// How many tables it may hold; the owner raises it to what its budget
    /// allows before any change that may need more.
    limit: usize,
    /// Where `free_step` goes on from: an address of program memory, a
    /// multiple of `LEAF_SPAN`. Every table below it is freed already.
    cursor: usize,
    machine: PhantomData<A>,
}

/// # Safety
/// `address` must be the physical address of a frame used as a page table,
/// from the kernel pool, with no other live mutable reference to it.
unsafe fn table<'a, A: Arch>(address: usize) -> &'a mut [u64; 512] {
    // SAFETY: the caller's promise; the kernel pool is mapped, page aligned.
    unsafe { &mut *(A::kernel_virt(address) as *mut [u64; 512]) }
}

impl<A: Arch> AddressSpace<A> {
    /// Call while the kernel's own tables are active. `None` if out of memory.
    pub fn new() -> Option<Self> {
        let mut space = AddressSpace {
            root: 0,
            tables: 0,
            limit: usize::MAX,
            cursor: USER_BASE,
            machine: PhantomData,
        };
        space.root = space.allocate_table()?;
        // SAFETY: `root` is our new frame.
        let root = unsafe { table::<A>(space.root) };
        A::prepare_user_root(root);
        assert!(root[USER_ENTRY] == 0);
        Some(space)
    }

    /// How many page tables it holds, frames of the kernel's: all it owns.
    pub fn table_count(&self) -> usize {
        self.tables
    }

    /// Lets it hold at most `limit` tables from now on.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    /// A page table frame, the kernel's, zeroed.
    fn allocate_table(&mut self) -> Option<usize> {
        if self.tables >= self.limit {
            return None;
        }
        let frame = A::kernel_frames().allocate::<A>()?;
        let address = frame.address();
        // Kept by its address in the table above it (the root, by `root`),
        // and freed by `free_step`, which finds it there.
        core::mem::forget(frame);
        self.tables += 1;
        Some(address)
    }

    /// Frees one table, which nothing links to any more.
    fn free_table(&mut self, address: usize) {
        release_kernel::<A>(address);
        self.tables -= 1;
    }

    /// Frees the tables, a bounded number of them: looks at up to `look`
    /// entries of the tables above the last level from where the last step
    /// stopped, and frees each last-level table found, and each table above
    /// once all it covers is done; at the very end the root. It stops once
    /// it has freed `most` tables, too. So one step reads at most `look`
    /// entries and frees at most `most + 3` frames (the last-level table that
    /// reached `most`, then the two tables above it and the root, if that
    /// was all). Returns how many frames it freed, and whether the space is
    /// now empty (it holds nothing, and is of no use but to be dropped).
    ///
    /// No core may have these tables active, and none may again: what the
    /// pages mapped were is the caller's to have dealt with (their entries
    /// are dropped with the tables, unread).
    pub fn free_step(&mut self, mut look: usize, most: usize) -> (usize, bool) {
        let before = self.tables;
        if self.root == 0 {
            return (0, true);
        }
        loop {
            // SAFETY: the root of this space, borrowed only here.
            let top = unsafe { table::<A>(self.root)[USER_ENTRY] };
            if top == 0 || self.cursor >= USER_END {
                if top != 0 {
                    self.free_table(A::table_address(top));
                }
                let root = core::mem::replace(&mut self.root, 0);
                self.free_table(root);
                debug_assert_eq!(self.tables, 0, "a table was lost or counted twice");
                return (before - self.tables, true);
            }
            if look == 0 || before - self.tables >= most {
                return (before - self.tables, false);
            }
            let upper = A::table_address(top);
            let slot = index(self.cursor, 1);
            // SAFETY: a table of this space.
            let entry = unsafe { table::<A>(upper)[slot] };
            if entry == 0 {
                self.cursor = (self.cursor & !(MIDDLE_SPAN - 1)) + MIDDLE_SPAN;
                look -= 1;
                continue;
            }
            let middle = A::table_address(entry);
            let mut at = index(self.cursor, 2);
            while at < 512 && look > 0 && before - self.tables < most {
                // SAFETY: a table of this space.
                let leaf = unsafe { core::mem::take(&mut table::<A>(middle)[at]) };
                if leaf != 0 {
                    self.free_table(A::table_address(leaf));
                }
                at += 1;
                self.cursor += LEAF_SPAN;
                look -= 1;
            }
            if at == 512 {
                // SAFETY: a table of this space.
                unsafe { table::<A>(upper)[slot] = 0 };
                self.free_table(middle);
            }
        }
    }

    /// The page table and index of the entry for `address`, creating tables
    /// on the way. Fails if out of memory or if `address` is already mapped.
    fn leaf(&mut self, address: usize) -> Result<(usize, usize), MapError> {
        assert!((USER_BASE..USER_END).contains(&address) && address % PAGE == 0);
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table belonging to this space, borrowed only here.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            current = if entry == 0 {
                let next = self.allocate_table().ok_or(MapError::NoMemory)?;
                // A walker that finds the link must find the table zeroed.
                A::publish_tables();
                // SAFETY: as above.
                unsafe { table::<A>(current)[index(address, depth)] = A::user_table_entry(next) };
                next
            } else {
                A::table_address(entry)
            };
        }
        let slot = index(address, 3);
        // SAFETY: as above.
        let free = unsafe { table::<A>(current)[slot] } == 0;
        free.then_some((current, slot)).ok_or(MapError::Taken)
    }

    /// Takes a new zeroed page of sandbox memory, lets `fill` write its first
    /// contents (through the core's window), and maps it at `address`; a code
    /// page is made runnable once `fill` returns. The page is the caller's: the
    /// space owns only its tables. `None`, with nothing taken, if out of
    /// memory or if `address` is already mapped. For the boot checks and the
    /// tests; programs' pages are memory objects'.
    pub fn map_fresh(
        &mut self,
        address: usize,
        kind: Kind,
        fill: impl FnOnce(&mut [u8]),
    ) -> Option<Frame> {
        let (leaf, slot) = self.leaf(address).ok()?;
        let frame = A::frames().allocate::<A>()?;
        let page = frame.address();
        A::with_window(0, page, |bytes| {
            // SAFETY: `page` is a fresh, zeroed frame that only the caller
            // will own, mapped by the window at `bytes` for `PAGE` bytes.
            fill(unsafe { core::slice::from_raw_parts_mut(bytes, PAGE) });
            if matches!(kind, Kind::Code) {
                A::sync_code(bytes as usize, PAGE);
            }
        });
        // SAFETY: a table of this space.
        unsafe { table::<A>(leaf)[slot] = A::user_leaf_entry(page, kind) };
        A::publish_tables();
        Some(frame)
    }

    /// Maps `frame`, which this space does not own, at `address`. Fails if out
    /// of memory or if `address` is already mapped, and says which.
    pub fn map_shared(&mut self, address: usize, frame: usize, kind: Kind) -> Result<(), MapError> {
        self.write_shared(address, frame, kind)?;
        A::publish_tables();
        Ok(())
    }

    /// `map_shared`, without the barrier that lets other cores' walks see the
    /// entry: for a range of pages, followed by one `publish`. (A new table is
    /// published before it is linked, as always.)
    pub fn write_shared(&mut self, address: usize, frame: usize, kind: Kind) -> Result<(), MapError> {
        let (leaf, slot) = self.leaf(address)?;
        // SAFETY: a table of this space.
        unsafe { table::<A>(leaf)[slot] = A::user_leaf_entry(frame, kind) };
        Ok(())
    }

    /// Orders the entries written and cleared before this ahead of what comes.
    pub fn publish(&self) {
        A::publish_tables();
    }

    /// Removes a page put there by `map_shared`. A core switching to this
    /// space flushes its TLB; a core running it must be interrupted first.
    pub fn unmap(&mut self, address: usize) {
        self.clear(address);
        // Before any core is told to forget the translation.
        A::publish_tables();
    }

    /// `unmap` of `pages` pages from `address`, with one barrier for them all:
    /// a barrier a page is most of the time it takes.
    pub fn unmap_range(&mut self, address: usize, pages: usize) {
        for page in 0..pages {
            self.clear(address + page * PAGE);
        }
        A::publish_tables();
    }

    fn clear(&mut self, address: usize) {
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table of this space.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            if entry == 0 {
                return;
            }
            current = A::table_address(entry);
        }
        // SAFETY: as above.
        unsafe { table::<A>(current)[index(address, 3)] = 0 };
    }

    /// Map a run of pages. Stage at most three table links and inspect
    /// both leaf spans before publishing any link. No rollback can race
    /// a hardware walker because the staged tables are still private.
    pub(crate) fn map_region(
        &mut self,
        start: usize,
        count: usize,
        kind: Kind,
        frame: impl Fn(usize) -> usize,
        shootdown: impl FnOnce(),
    ) -> Result<usize, crate::pager::Refusal> {
        use crate::pager::Refusal;
        if !(1..=512).contains(&count) || start < USER_BASE || start % PAGE != 0
            || start > USER_END - count * PAGE {
            return Err(Refusal::Invalid);
        }
        let mut links = [(0usize, 0usize, 0usize); 3];
        let mut used = 0;
        let mut leaves = [(0usize, 0usize, 0usize); 2];
        let mut replaced = 0;
        // Compare only the architecture's access bits. Hardware may
        // update accessed and dirty flags independently of this lock.
        let ro = A::user_leaf_entry(0, Kind::ReadOnly);
        let rw = A::user_leaf_entry(0, Kind::Data);
        let rx = A::user_leaf_entry(0, Kind::Code);
        let access_bits = (ro ^ rw) | (ro ^ rx);
        let wanted = A::user_leaf_entry(0, kind);
        let prepare = (|| {
            let mut remaining = count;
            for leaf in &mut leaves {
                if remaining == 0 {
                    break;
                }
                let address = start + (count - remaining) * PAGE;
                let mut current = self.root;
                for depth in 0..3 {
                    let slot = index(address, depth);
                    // SAFETY: current belongs to this space or was just
                    // allocated for it. No borrow spans an allocation.
                    let entry = unsafe { table::<A>(current)[slot] };
                    if entry != 0 {
                        current = A::table_address(entry);
                    } else if let Some(&(_, _, next)) = links[..used].iter()
                        .find(|&&(parent, at, _)| parent == current && at == slot) {
                        current = next;
                    } else {
                        if used == links.len() {
                            return Err(Refusal::SplitAt(count - remaining));
                        }
                        let next = self.allocate_table().ok_or(Refusal::NoMemory)?;
                        links[used] = (current, slot, next);
                        used += 1;
                        current = next;
                    }
                }
                let slot = index(address, 3);
                let take = remaining.min(512 - slot);
                // SAFETY: the walk reached an existing or staged leaf.
                let entries = unsafe { table::<A>(current) };
                for &entry in &entries[slot..slot + take] {
                    if entry == 0 {
                        continue;
                    }
                    if A::user_frame(entry).is_none()
                        || (kind != Kind::ReadOnly && ((entry ^ wanted) & access_bits != 0 || access_bits == 0))
                    {
                        return Err(Refusal::NotPermitted);
                    }
                    replaced += 1;
                }
                *leaf = (current, slot, take);
                remaining -= take;
            }
            Ok(())
        })();
        if let Err(error) = prepare {
            for &(_, _, address) in &links[..used] {
                self.free_table(address);
            }
            return Err(error);
        }
        // Break before make on both architectures. A failed preflight
        // above never clears a translation or charges a table.
        if replaced != 0 {
            for (leaf, slot, take) in leaves {
                if take != 0 {
                    // SAFETY: the validated leaf run is exclusive under the mapping lock.
                    unsafe { table::<A>(leaf)[slot..slot + take].fill(0) };
                }
            }
            self.publish();
            shootdown();
        }
        let mut page = 0;
        for (leaf, slot, take) in leaves {
            for i in slot..slot + take {
                let physical = frame(page);
                if kind == Kind::Code {
                    A::with_window(0, physical, |p| A::sync_code(p as usize, PAGE));
                }
                // SAFETY: these slots were empty or cleared above and
                // the caller holds the domain's mapping lock.
                unsafe { table::<A>(leaf)[i] = A::user_leaf_entry(physical, kind) };
                page += 1;
            }
        }
        // Child before parent, including for a path shared by both leaves.
        for &(parent, slot, child) in links[..used].iter().rev() {
            A::publish_tables();
            // SAFETY: the staged link still names a vacant parent slot.
            unsafe { table::<A>(parent)[slot] = A::user_table_entry(child) };
        }
        self.publish();
        Ok(count - replaced)
    }

    /// Clear part of [start, end) under the address-space lock. Resume at
    /// `next` with the same end. Retain empty tables and publish all clears
    /// before returning. Invalid ranges leave the space untouched.
    #[must_use]
    pub fn region_unmap_step(&mut self, start: usize, end: usize) -> Option<RegionUnmap> {
        if start < USER_BASE || start >= end || end > USER_END || (start | end) % PAGE != 0 {
            return None;
        }
        let mut left = 2048;
        let mut next = start;
        let mut pages = 0;
        'walk: while next < end && pages < 512 && left > 0 {
            let mut current = self.root;
            for depth in 0..3 {
                let span = PAGE << (9 * (3 - depth));
                // Scan adjacent holes without rereading their parents.
                loop {
                    left -= 1;
                    // SAFETY: the root and each linked table belong to this space.
                    let entry = unsafe { table::<A>(current)[index(next, depth)] };
                    if entry != 0 {
                        if left == 0 {
                            break 'walk;
                        }
                        current = A::table_address(entry);
                        break;
                    }
                    next = end.min((next | (span - 1)) + 1);
                    if next == end || left == 0 || index(next, depth) == 0 {
                        continue 'walk;
                    }
                }
            }
            // SAFETY: the last link names our leaf table, borrowed only here.
            let leaf = unsafe { table::<A>(current) };
            for entry in &mut leaf[index(next, 3)..] {
                if next == end || pages == 512 || left == 0 {
                    break 'walk;
                }
                left -= 1;
                if *entry != 0 {
                    *entry = 0;
                    pages += 1;
                }
                next += PAGE;
            }
        }
        if pages != 0 {
            self.publish();
        }
        Some(RegionUnmap { next, pages })
    }

    /// Check a proposed pager region under the address-space lock. Skip
    /// absent subtrees. Even an empty leaf table can cost 512 reads, so
    /// exhaust the read allowance before doing any more table accesses.
    pub fn region_empty(&self, start: usize, end: usize) -> Option<bool> {
        if start < USER_BASE || start >= end || end > USER_END || (start | end) % PAGE != 0 {
            return None;
        }
        let mut left = 2048usize;
        let mut at = start;
        while at < end {
            let mut current = self.root;
            for depth in 0..4 {
                left = left.checked_sub(1)?;
                // SAFETY: the root belongs to this space, and each nonzero
                // intermediate entry points at one of its lower tables.
                let entry = unsafe { table::<A>(current)[index(at, depth)] };
                if entry == 0 {
                    let span = PAGE << (9 * (3 - depth));
                    at = (at | (span - 1)) + 1;
                    break;
                }
                if depth == 3 {
                    return Some(false);
                }
                current = A::table_address(entry);
            }
        }
        Some(true)
    }

    /// The frame behind the program page at `address`, if the program can read it.
    fn lookup(&self, address: usize) -> Option<usize> {
        if !(USER_BASE..USER_END).contains(&address) {
            return None;
        }
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: tables of this space, read only.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            if entry == 0 {
                return None;
            }
            current = A::table_address(entry);
        }
        // SAFETY: as above.
        A::user_frame(unsafe { table::<A>(current)[index(address, 3)] })
    }

    /// The entry mapping the program page at `address`, if there is one: for
    /// tests to see how it was mapped.
    #[cfg(any(test, feature = "fake"))]
    pub fn entry(&self, address: usize) -> Option<u64> {
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: tables of this space, read only.
            let entry = unsafe { table::<A>(current)[index(address, depth)] };
            if entry == 0 {
                return None;
            }
            current = A::table_address(entry);
        }
        // SAFETY: as above.
        let entry = unsafe { table::<A>(current)[index(address, 3)] };
        (entry != 0).then_some(entry)
    }

    /// Copies program memory at `address` into `out`. False, with `out` partly
    /// written, if any of it is not readable by the program.
    pub fn read(&self, address: usize, out: &mut [u8]) -> bool {
        let mut done = 0;
        while done < out.len() {
            let Some(at) = address.checked_add(done) else {
                return false;
            };
            let Some(frame) = self.lookup(at - at % PAGE) else {
                return false;
            };
            let offset = at % PAGE;
            let length = (PAGE - offset).min(out.len() - done);
            // The frame may be a shared memory object that a program on another
            // core writes while we read, so no reference to it may exist: a
            // `&[u8]` over memory that changes underneath is undefined
            // behaviour. Read it one relaxed atomic byte at a time: a plain or
            // volatile read racing a write is a data race, and so undefined
            // behaviour too, whereas an atomic read of memory another core
            // writes is defined, and compiles to the same plain load. We may see
            // a mix of old and new bytes, which is the program's own doing;
            // nothing here relies on them.
            A::with_window(0, frame, |page| {
                for (k, byte) in out[done..done + length].iter_mut().enumerate() {
                    // SAFETY: the window maps all of `frame`, and `offset + k`
                    // is below `offset + length`, which stays inside it; a byte
                    // is always aligned for `AtomicU8`, and every access to
                    // the frame from the kernel is atomic like this one, or
                    // made while no program can reach it.
                    let cell = unsafe { AtomicU8::from_ptr(page.add(offset + k)) };
                    *byte = cell.load(Relaxed);
                }
            });
            done += length;
        }
        true
    }

    pub fn root(&self) -> usize {
        self.root
    }
}

/// The space must not be active. Frees what `free_step` has not, in one go:
/// the paths that must stay bounded have called it to the end before.
impl<A: Arch> Drop for AddressSpace<A> {
    fn drop(&mut self) {
        while !self.free_step(usize::MAX, usize::MAX).1 {}
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::fake::{Fake, World};

    #[test]
    fn region_unmap_present_limit_and_edges() {
        let _world = World::new(64);
        let mut space = AddressSpace::<Fake>::new().unwrap();
        for n in 0..515 {
            space
                .map_shared(USER_BASE + n * PAGE, PAGE, Kind::Data)
                .unwrap();
        }
        let start = USER_BASE + PAGE;
        let end = start + 513 * PAGE;
        for (a, b) in [
            (start, start),
            (start + 1, end),
            (start, USER_END + PAGE),
            (0, end),
        ] {
            assert_eq!(space.region_unmap_step(a, b), None);
        }
        let first = space.region_unmap_step(start, end).unwrap();
        assert_eq!(first.pages, 512);
        assert!(first.needs_shootdown());
        assert_eq!(first.next, end - PAGE);
        assert_eq!(space.lookup(first.next - PAGE), None);
        assert!(space.lookup(first.next).is_some());
        let last = space.region_unmap_step(first.next, end).unwrap();
        assert_eq!(
            last,
            RegionUnmap {
                next: end,
                pages: 1
            }
        );
        assert!(space.lookup(USER_BASE).is_some());
        assert!(space.lookup(end).is_some());
    }

    #[test]
    fn region_unmap_read_limit_counts_links() {
        let _world = World::new(64);
        let mut space = AddressSpace::<Fake>::new().unwrap();
        // Four descents cost twelve reads. The next entry must survive.
        let stop = USER_BASE + (2048 - 12) * PAGE;
        for n in 0..3 {
            let at = USER_BASE + n * LEAF_SPAN;
            space.map_shared(at, PAGE, Kind::Data).unwrap();
            space.unmap(at);
        }
        space.map_shared(stop, PAGE, Kind::Data).unwrap();
        let tables = space.table_count();
        let end = stop + PAGE;
        let first = space.region_unmap_step(USER_BASE, end).unwrap();
        assert_eq!(first.next, stop);
        assert!(!first.needs_shootdown());
        assert!(space.lookup(stop).is_some());
        assert!(
            space
                .region_unmap_step(stop, end)
                .unwrap()
                .needs_shootdown()
        );
        assert_eq!(space.lookup(stop), None);
        assert_eq!(space.table_count(), tables);
    }

    #[test]
    fn region_unmap_skips_sparse_holes() {
        let _world = World::new(64);
        let mut space = AddressSpace::<Fake>::new().unwrap();
        let start = USER_BASE + PAGE;
        let end = USER_END - PAGE;
        let empty = RegionUnmap {
            next: end,
            pages: 0,
        };
        assert_eq!(space.region_unmap_step(start, end), Some(empty));
        space.map_shared(end - PAGE, PAGE, Kind::Data).unwrap();
        let step = space.region_unmap_step(start, end).unwrap();
        assert_eq!(
            step,
            RegionUnmap {
                next: end,
                pages: 1
            }
        );
        assert_eq!(space.region_unmap_step(start, end), Some(empty));
    }
}
