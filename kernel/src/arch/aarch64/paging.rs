//! AArch64 page table bits, and turning the MMU on.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::frames;
use crate::mm::{Kind, Mapper, PAGE, Region, Table};

use super::{fdt, gic};

const VALID: u64 = 1;
/// Set for a table or a page, clear for a block.
const TABLE_OR_PAGE: u64 = 1 << 1;
/// Index into `MAIR_EL1`.
const ATTR_DEVICE: u64 = 1 << 2;
const READ_ONLY: u64 = 1 << 7;
const INNER_SHAREABLE: u64 = 0b11 << 8;
const USER: u64 = 1 << 6;
const ACCESSED: u64 = 1 << 10;
const PRIVILEGED_NO_EXECUTE: u64 = 1 << 53;
const USER_NO_EXECUTE: u64 = 1 << 54;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;

pub fn table_entry(address: usize) -> u64 {
    address as u64 | VALID | TABLE_OR_PAGE
}

pub fn table_address(entry: u64) -> usize {
    (entry & ADDRESS) as usize
}

pub fn is_block(entry: u64) -> bool {
    entry & (VALID | TABLE_OR_PAGE) == VALID
}

pub fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64 {
    let form = if block { 0 } else { TABLE_OR_PAGE };
    let permissions = match kind {
        Kind::Code => READ_ONLY | USER_NO_EXECUTE,
        Kind::ReadOnly => READ_ONLY | USER_NO_EXECUTE | PRIVILEGED_NO_EXECUTE,
        Kind::Data => USER_NO_EXECUTE | PRIVILEGED_NO_EXECUTE,
        Kind::Device => ATTR_DEVICE | USER_NO_EXECUTE | PRIVILEGED_NO_EXECUTE,
    };
    address as u64 | VALID | form | ACCESSED | INNER_SHAREABLE | permissions
}

pub fn user_table_entry(address: usize) -> u64 {
    table_entry(address)
}

/// A page the program can reach and the kernel can never execute.
pub fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
    let permissions = match kind {
        Kind::Code => USER | READ_ONLY,
        Kind::ReadOnly => USER | READ_ONLY | USER_NO_EXECUTE,
        Kind::Data => USER | USER_NO_EXECUTE,
        Kind::Device => panic!("programs get no devices"),
    };
    address as u64
        | VALID
        | TABLE_OR_PAGE
        | ACCESSED
        | INNER_SHAREABLE
        | PRIVILEGED_NO_EXECUTE
        | permissions
}

/// The frame behind a page a program can read, if `entry` maps one.
pub fn user_frame(entry: u64) -> Option<usize> {
    let wanted = VALID | TABLE_OR_PAGE | USER;
    (entry & wanted == wanted).then(|| table_address(entry))
}

pub fn active_root() -> usize {
    let root: u64;
    // SAFETY: reading a register.
    unsafe { asm!("mrs {}, ttbr0_el1", out(reg) root, options(nomem, nostack)) };
    table_address(root)
}

/// `root` must map the kernel as the kernel's own tables do.
pub fn switch(root: usize) {
    // SAFETY: the kernel's mappings are the same in every address space.
    unsafe {
        asm!(
            "dsb ish",
            "msr ttbr0_el1, {}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            in(reg) root,
            options(nostack),
        );
    }
}

/// Where `virt` puts RAM, and, for an ELF kernel, its device tree.
const RAM_START: usize = 0x4000_0000;
const UART: usize = 0x0900_0000;

static mut TABLES: [Table; 16] = [Table::EMPTY; 16];

unsafe extern "C" {
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
    static __stack_guard: u8;
    static __stack_bottom: u8;
    static __stack_top: u8;
}

fn device_tree() -> &'static [u8] {
    // SAFETY: the machine has far more than 2 MiB at `RAM_START`, all of it
    // below the kernel image, and nothing writes there.
    unsafe { core::slice::from_raw_parts(RAM_START as *const u8, 0x20_0000) }
}

fn ram_end() -> usize {
    let (start, size) = fdt::memory(device_tree()).expect("no memory size in the device tree");
    assert_eq!(start, RAM_START);
    (start + size).min(frames::LIMIT)
}

/// Passes each range of unused RAM to `add`. Everything below the top of the
/// kernel's stack holds the device tree or the kernel itself.
pub fn free_memory(add: fn(usize, usize)) {
    add((&raw const __stack_top) as usize, ram_end());
}

/// Call once, on one core, with the MMU off.
pub fn init() {
    let text = (&raw const __text_start) as usize;
    let rodata = (&raw const __rodata_start) as usize;
    let data = (&raw const __data_start) as usize;
    let guard = (&raw const __stack_guard) as usize;
    let stack = (&raw const __stack_bottom) as usize;
    assert_eq!(stack - guard, PAGE);

    // SAFETY: called once on one core, so this is the only reference.
    let mut mapper = Mapper::new(unsafe { &mut *(&raw mut TABLES) });
    gic::detect(fdt::gic(device_tree()).expect("no interrupt controller in the device tree"));
    let [distributor, second] = gic::regions();
    for (start, end, kind) in [
        (UART, UART + PAGE, Kind::Device),
        (distributor.0, distributor.1, Kind::Device),
        (second.0, second.1, Kind::Device),
        (RAM_START, text, Kind::Data),
        (text, rodata, Kind::Code),
        (rodata, data, Kind::ReadOnly),
        (data, guard, Kind::Data),
        // The guard page between them stays unmapped.
        (stack, ram_end(), Kind::Data),
    ] {
        mapper.map(Region { start, end, kind });
    }

    ROOT.store(mapper.root(), Relaxed);
    enable(mapper.root());
}

static ROOT: AtomicUsize = AtomicUsize::new(0);

/// The kernel's tables, once `init` has built them.
pub fn kernel_root() -> usize {
    ROOT.load(Relaxed)
}

/// Turns this core's MMU on with the kernel's tables at `root`.
pub fn enable(root: usize) {
    // Normal write-back memory at index 0, device (nGnRnE) at index 1.
    let mair: u64 = 0x00ff;
    // 48-bit addresses through TTBR0 only, 4 KiB pages, cacheable table walks.
    let tcr: u64 = 16 | (1 << 8) | (1 << 10) | (0b11 << 12) | (1 << 23);
    // SAFETY: the tables identity map the code, stacks and devices in use.
    unsafe {
        let features: u64;
        asm!("mrs {}, id_aa64mmfr0_el1", out(reg) features, options(nomem, nostack));
        let physical_size = (features & 0xf).min(5);
        asm!(
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {root}",
            "dsb sy",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            "mrs {tmp}, sctlr_el1",
            "orr {tmp}, {tmp}, {set}",
            "msr sctlr_el1, {tmp}",
            "isb",
            mair = in(reg) mair,
            tcr = in(reg) tcr | (physical_size << 32),
            root = in(reg) root,
            // MMU, data and instruction caches, and write-implies-no-execute.
            set = in(reg) (1u64 << 0) | (1 << 2) | (1 << 12) | (1 << 19),
            tmp = out(reg) _,
            options(nostack),
        );
    }
}
