//! AArch64 page table bits, and turning the MMU on.

use core::arch::asm;

use crate::mm::{Kind, Mapper, PAGE, Region, Table};

const VALID: u64 = 1;
/// Set for a table or a page, clear for a block.
const TABLE_OR_PAGE: u64 = 1 << 1;
/// Index into `MAIR_EL1`.
const ATTR_DEVICE: u64 = 1 << 2;
const READ_ONLY: u64 = 1 << 7;
const INNER_SHAREABLE: u64 = 0b11 << 8;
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

/// RAM of the 128 MiB `virt` machine the run script starts.
const RAM: core::ops::Range<usize> = 0x4000_0000..0x4800_0000;
const UART: usize = 0x0900_0000;

static mut TABLES: [Table; 16] = [Table::EMPTY; 16];

unsafe extern "C" {
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
    static __stack_guard: u8;
    static __stack_bottom: u8;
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
    for (start, end, kind) in [
        (UART, UART + PAGE, Kind::Device),
        (RAM.start, text, Kind::Data),
        (text, rodata, Kind::Code),
        (rodata, data, Kind::ReadOnly),
        (data, guard, Kind::Data),
        // The guard page between them stays unmapped.
        (stack, RAM.end, Kind::Data),
    ] {
        mapper.map(Region { start, end, kind });
    }

    // Normal write-back memory at index 0, device (nGnRnE) at index 1.
    let mair: u64 = 0x00ff;
    // 48-bit addresses through TTBR0 only, 4 KiB pages, cacheable table walks.
    let tcr: u64 = 16 | (1 << 8) | (1 << 10) | (0b11 << 12) | (1 << 23);
    // SAFETY: the tables identity map the code, stack and devices in use.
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
            root = in(reg) mapper.root(),
            // MMU, data and instruction caches, and write-implies-no-execute.
            set = in(reg) (1u64 << 0) | (1 << 2) | (1 << 12) | (1 << 19),
            tmp = out(reg) _,
            options(nostack),
        );
    }
}
