//! The real machine, as the portable code in `nacre-core` sees it: each of its
//! needs answered by the architecture the kernel is built for.

use nacre_core::arch::Arch;
use nacre_core::frames::FrameAllocator;
use nacre_core::mm::Kind;

use crate::arch::{self, paging};

pub struct Hw;

/// The portable types, fixed to the machine they run on.
pub type Object = nacre_core::object::Object<Hw>;

impl Arch for Hw {
    const ELF_MACHINE: u16 = arch::ELF_MACHINE;

    fn linear(physical: usize) -> usize {
        physical + arch::DIRECT
    }

    fn with_window<R>(slot: usize, physical: usize, f: impl FnOnce(*mut u8) -> R) -> R {
        crate::window::with(slot, physical, f)
    }

    fn kernel_virt(physical: usize) -> usize {
        debug_assert!(
            crate::frames::KERNEL.contains(physical) || crate::linear::is_mapped(physical),
            "kernel_virt of a frame the kernel does not have mapped: {physical:#x}"
        );
        physical + arch::DIRECT
    }

    fn kernel_map(physical: usize) {
        crate::linear::map(physical)
    }

    fn kernel_unmap(physical: usize) {
        crate::linear::unmap(physical)
    }

    fn core() -> usize {
        crate::arch::core_id()
    }

    fn frames() -> &'static FrameAllocator {
        &crate::frames::ALLOCATOR
    }

    fn kernel_frames() -> &'static FrameAllocator {
        &crate::frames::KERNEL
    }

    fn publish_tables() {
        paging::publish_tables()
    }

    fn clean_code(address: usize, length: usize) {
        arch::clean_code(address, length)
    }

    fn invalidate_code() {
        arch::invalidate_code()
    }

    fn table_entry(address: usize) -> u64 {
        paging::table_entry(address)
    }

    fn table_address(entry: u64) -> usize {
        paging::table_address(entry)
    }

    fn is_block(entry: u64) -> bool {
        paging::is_block(entry)
    }

    fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64 {
        paging::leaf_entry(address, kind, block)
    }

    fn user_table_entry(address: usize) -> u64 {
        paging::user_table_entry(address)
    }

    fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
        paging::user_leaf_entry(address, kind)
    }

    fn user_frame(entry: u64) -> Option<usize> {
        paging::user_frame(entry)
    }

    fn prepare_user_root(root: &mut [u64; 512]) {
        paging::prepare_user_root(root)
    }
}
