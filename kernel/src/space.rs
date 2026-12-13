//! A program's address space: the kernel's mappings, which the program cannot
//! touch, plus its own pages. Every frame it uses is freed when it is dropped.

use crate::arch::paging;
use crate::frames::{self, Frame};
use crate::mm::{Kind, PAGE, index};

/// Root entry for program memory. The kernel maps nothing there.
const USER_ENTRY: usize = 128;
/// Where program memory starts.
pub const USER_BASE: usize = USER_ENTRY << 39;

const MAX_FRAMES: usize = 16;

pub struct AddressSpace {
    root: usize,
    frames: [Option<Frame>; MAX_FRAMES],
}

/// # Safety
/// `address` must be a frame used as a page table, with no other live reference.
unsafe fn table<'a>(address: usize) -> &'a mut [u64; 512] {
    // SAFETY: the caller's promise; frames are identity mapped and page aligned.
    unsafe { &mut *(address as *mut [u64; 512]) }
}

impl AddressSpace {
    /// Call while the kernel's own tables are active.
    pub fn new() -> Self {
        let mut space = AddressSpace { root: 0, frames: [const { None }; MAX_FRAMES] };
        space.root = space.allocate();
        // SAFETY: `root` is our new frame, and the kernel's root is only read.
        let (root, kernel) = unsafe { (table(space.root), table(paging::active_root())) };
        assert!(kernel[USER_ENTRY] == 0);
        root.copy_from_slice(kernel);
        space
    }

    fn allocate(&mut self) -> usize {
        let frame = frames::allocate().expect("out of memory");
        let address = frame.address();
        let slot = self.frames.iter_mut().find(|f| f.is_none());
        *slot.expect("address space too large") = Some(frame);
        address
    }

    /// Maps a new zeroed page at `address`, starting with `contents`, and
    /// returns where the kernel sees it.
    pub fn map(&mut self, address: usize, kind: Kind, contents: &[u8]) -> usize {
        assert!(address >= USER_BASE && address >> 39 == USER_ENTRY);
        assert!(address % PAGE == 0 && contents.len() <= PAGE);

        let mut current = self.root;
        for depth in 0..3 {
            // SAFETY: a table belonging to this space, borrowed only here.
            let entry = unsafe { table(current)[index(address, depth)] };
            current = if entry == 0 {
                let next = self.allocate();
                // SAFETY: as above.
                unsafe { table(current)[index(address, depth)] = paging::user_table_entry(next) };
                next
            } else {
                paging::table_address(entry)
            };
        }

        let page = self.allocate();
        // SAFETY: `page` is a fresh frame and `contents` fits in it.
        unsafe { core::ptr::copy_nonoverlapping(contents.as_ptr(), page as *mut u8, contents.len()) };
        // SAFETY: as for the tables above.
        let slot = unsafe { &mut table(current)[index(address, 3)] };
        assert!(*slot == 0, "page mapped twice");
        *slot = paging::user_leaf_entry(page, kind);
        page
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
