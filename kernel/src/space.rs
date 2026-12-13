//! A program's address space: the kernel's mappings, which the program cannot
//! touch, plus its own pages. Every frame it uses is freed when it is dropped.

use crate::arch::paging;
use crate::frames::{self, Frame};
use crate::mm::{Kind, PAGE, index};

/// Root entry for program memory. The kernel maps nothing there.
const USER_ENTRY: usize = 128;
/// Program memory: one root entry, 512 GiB.
pub const USER_BASE: usize = USER_ENTRY << 39;
pub const USER_END: usize = USER_BASE + (1 << 39);

const MAX_FRAMES: usize = 128;

pub struct AddressSpace {
    root: usize,
    frames: [Option<Frame>; MAX_FRAMES],
    /// How many frames it may hold; the owner raises it to what its budget
    /// allows before any change that may need more.
    limit: usize,
}

/// # Safety
/// `address` must be a frame used as a page table, with no other live mutable
/// reference to it.
unsafe fn table<'a>(address: usize) -> &'a mut [u64; 512] {
    // SAFETY: the caller's promise; frames are identity mapped and page aligned.
    unsafe { &mut *(address as *mut [u64; 512]) }
}

impl AddressSpace {
    /// Call while the kernel's own tables are active. `None` if out of memory.
    pub fn new() -> Option<Self> {
        let mut space = AddressSpace {
            root: 0,
            frames: [const { None }; MAX_FRAMES],
            limit: MAX_FRAMES,
        };
        space.root = space.allocate()?;
        // SAFETY: `root` is our new frame, and the kernel's root is only read.
        let (root, kernel) = unsafe { (table(space.root), table(paging::active_root())) };
        assert!(kernel[USER_ENTRY] == 0);
        root.copy_from_slice(kernel);
        Some(space)
    }

    /// How many frames it holds: its tables and its own pages.
    pub fn frame_count(&self) -> usize {
        self.frames.iter().flatten().count()
    }

    /// Lets it hold at most `limit` frames from now on.
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    fn allocate(&mut self) -> Option<usize> {
        if self.frame_count() >= self.limit {
            return None;
        }
        let slot = self.frames.iter_mut().find(|f| f.is_none())?;
        let frame = frames::allocate()?;
        let address = frame.address();
        *slot = Some(frame);
        Some(address)
    }

    /// The page table and index of the entry for `address`, creating tables
    /// on the way. `None` if out of memory or if `address` is already mapped.
    fn leaf(&mut self, address: usize) -> Option<(usize, usize)> {
        assert!((USER_BASE..USER_END).contains(&address) && address % PAGE == 0);
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table belonging to this space, borrowed only here.
            let entry = unsafe { table(current)[index(address, depth)] };
            current = if entry == 0 {
                let next = self.allocate()?;
                // SAFETY: as above.
                unsafe { table(current)[index(address, depth)] = paging::user_table_entry(next) };
                next
            } else {
                paging::table_address(entry)
            };
        }
        let slot = index(address, 3);
        // SAFETY: as above.
        (unsafe { table(current)[slot] } == 0).then_some((current, slot))
    }

    /// Maps a new zeroed page at `address`, lets `fill` write its first
    /// contents, and returns where the kernel sees it. `None` if out of memory
    /// or if `address` is already mapped.
    pub fn map(
        &mut self,
        address: usize,
        kind: Kind,
        fill: impl FnOnce(&mut [u8]),
    ) -> Option<usize> {
        let (leaf, slot) = self.leaf(address)?;
        let page = self.allocate()?;
        // SAFETY: `page` is a fresh, zeroed frame that only this space owns.
        fill(unsafe { core::slice::from_raw_parts_mut(page as *mut u8, PAGE) });
        // SAFETY: a table of this space.
        unsafe { table(leaf)[slot] = paging::user_leaf_entry(page, kind) };
        Some(page)
    }

    /// Maps `frame`, which this space does not own, at `address`. `None` if out
    /// of memory or if `address` is already mapped.
    pub fn map_shared(&mut self, address: usize, frame: usize, kind: Kind) -> Option<()> {
        let (leaf, slot) = self.leaf(address)?;
        // SAFETY: a table of this space.
        unsafe { table(leaf)[slot] = paging::user_leaf_entry(frame, kind) };
        Some(())
    }

    /// Removes a page put there by `map_shared`. A core switching to this
    /// space flushes its TLB; a core running it must be interrupted first.
    pub fn unmap(&mut self, address: usize) {
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table of this space.
            let entry = unsafe { table(current)[index(address, depth)] };
            if entry == 0 {
                return;
            }
            current = paging::table_address(entry);
        }
        // SAFETY: as above.
        unsafe { table(current)[index(address, 3)] = 0 };
    }

    /// The frame behind the program page at `address`, if the program can read it.
    fn lookup(&self, address: usize) -> Option<usize> {
        if !(USER_BASE..USER_END).contains(&address) {
            return None;
        }
        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: tables of this space, read only.
            let entry = unsafe { table(current)[index(address, depth)] };
            if entry == 0 {
                return None;
            }
            current = paging::table_address(entry);
        }
        // SAFETY: as above.
        paging::user_frame(unsafe { table(current)[index(address, 3)] })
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
            // SAFETY: `frame` is one of this space's frames, identity mapped, and
            // `offset + length` stays inside it.
            let source =
                unsafe { core::slice::from_raw_parts((frame + offset) as *const u8, length) };
            out[done..done + length].copy_from_slice(source);
            done += length;
        }
        true
    }

    pub fn root(&self) -> usize {
        self.root
    }
}

/// The space must not be active.
impl Drop for AddressSpace {
    fn drop(&mut self) {
        for frame in self.frames.iter_mut().filter_map(Option::take) {
            frames::free(frame);
        }
    }
}
