//! AArch64 page table bits, and turning the MMU on.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::frames;
use crate::mm::{Kind, Mapper, PAGE, Region, Table};

use super::{fdt, gic, smp};

const VALID: u64 = 1;
/// Set for a table or a page, clear for a block.
const TABLE_OR_PAGE: u64 = 1 << 1;
/// Index into `MAIR_EL1`.
const ATTR_DEVICE: u64 = 1 << 2;
const READ_ONLY: u64 = 1 << 7;
const INNER_SHAREABLE: u64 = 0b11 << 8;
const USER: u64 = 1 << 6;
const ACCESSED: u64 = 1 << 10;
/// Cached under the address space's tag (ASID), not for every one.
const NOT_GLOBAL: u64 = 1 << 11;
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
        | NOT_GLOBAL
        | PRIVILEGED_NO_EXECUTE
        | permissions
}

/// The frame behind a page a program can read, if `entry` maps one.
pub fn user_frame(entry: u64) -> Option<usize> {
    let wanted = VALID | TABLE_OR_PAGE | USER;
    (entry & wanted == wanted).then(|| table_address(entry))
}

/// A root table with nothing in it, for TTBR0 while a core runs no program.
static EMPTY: Table = Table::EMPTY;

/// Makes `root`, a program's tables, the lower half of this core's address
/// space. Its translations are cached under `tag` (1 to 255, the ASID), so
/// switching costs no flush; `flush` first forgets those cached under `tag`.
pub fn activate(root: usize, tag: usize, flush: bool) {
    debug_assert!((1..256).contains(&tag));
    let asid = (tag as u64) << 48;
    // SAFETY: the lower half holds program memory only; the kernel lives in
    // the upper half, through TTBR1, which this does not touch.
    unsafe {
        asm!("dsb ish", "msr ttbr0_el1, {}", "isb", in(reg) root as u64 | asid, options(nostack));
        if flush {
            asm!("tlbi aside1, {}", "dsb nsh", "isb", in(reg) asid, options(nostack));
        }
    }
}

/// Leaves this core with no program tables, so a program's may be freed.
pub fn deactivate() {
    // SAFETY: as for `activate`; tag 0 caches nothing, as the table is empty.
    unsafe {
        asm!(
            "dsb ish",
            "msr ttbr0_el1, {}",
            "isb",
            in(reg) physical(&raw const EMPTY as usize),
            options(nostack),
        );
    }
}

/// A program's new root table: on AArch64 it maps nothing of the kernel, which
/// is reached through TTBR1.
pub fn prepare_user_root(_root: &mut [u64; 512]) {}

const OFFSET: usize = super::DIRECT;

fn physical(virt: usize) -> usize {
    virt - OFFSET
}

/// Where `virt` puts RAM, and, for an ELF kernel, its device tree.
const RAM_START: usize = 0x4000_0000;
pub const UART: usize = 0x0900_0000;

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
    unsafe { core::slice::from_raw_parts((OFFSET + RAM_START) as *const u8, 0x20_0000) }
}

fn ram_end() -> usize {
    let (start, size) = fdt::memory(device_tree()).expect("no memory size in the device tree");
    assert_eq!(start, RAM_START);
    (start + size).min(frames::LIMIT)
}

/// Passes each range of unused RAM, by physical address, to `add`. Everything
/// below the top of the kernel's stack holds the device tree or the kernel.
pub fn free_memory(add: fn(usize, usize)) {
    add(physical((&raw const __stack_top) as usize), ram_end());
}

/// Builds the kernel's tables and installs them. Call once, on core 0, with
/// the boot tables from `boot.s` in use.
///
/// The kernel sees physical memory at `DIRECT` plus its address: RAM, its own
/// image (linked there) and the devices it uses. Nothing is mapped in the
/// lower half, which belongs to programs.
pub fn init() -> &'static str {
    let text = physical((&raw const __text_start) as usize);
    let rodata = physical((&raw const __rodata_start) as usize);
    let data = physical((&raw const __data_start) as usize);
    let guard = physical((&raw const __stack_guard) as usize);
    let stack = physical((&raw const __stack_bottom) as usize);
    assert_eq!(stack - guard, PAGE);

    // SAFETY: called once on one core, so this is the only reference.
    let mut mapper = Mapper::new(
        unsafe { &mut *(&raw mut TABLES) },
        physical(&raw const TABLES as usize),
    );
    gic::detect(fdt::gic(device_tree()).expect("no interrupt controller in the device tree"));
    let [distributor, second] = gic::regions();
    for (start, end, kind) in [
        (UART, UART + PAGE, Kind::Device),
        (distributor.0, distributor.1, Kind::Device),
        (second.0, second.1, Kind::Device),
        (RAM_START, text, Kind::Data),
        (text, rodata, Kind::Code),
        (rodata, data, Kind::ReadOnly),
    ] {
        mapper.map(Region { start, end, kind });
    }
    // The kernel's data, minus the guard pages below the other cores' stacks,
    // which stay unmapped (as does the one below core 0's stack, further on).
    let mut start = data;
    for hole in smp::guard_pages().map(physical) {
        mapper.map(Region {
            start,
            end: hole,
            kind: Kind::Data,
        });
        start = hole + PAGE;
    }
    for (start, end) in [(start, guard), (stack, ram_end())] {
        mapper.map(Region {
            start,
            end,
            kind: Kind::Data,
        });
    }

    ROOT.store(mapper.root(), Relaxed);
    install()
}

static ROOT: AtomicUsize = AtomicUsize::new(0);

/// Replaces this core's boot tables with the kernel's, leaves the lower half
/// empty, and turns on the protections the boot tables could not have:
/// write-implies-no-execute, and, where the CPU has it, privileged access never
/// (PAN), which stops the kernel touching program memory by mistake.
pub fn install() -> &'static str {
    let root = ROOT.load(Relaxed);
    // SAFETY: the kernel's tables map everything the kernel uses at the
    // addresses it is linked and running at.
    unsafe {
        asm!(
            "msr ttbr1_el1, {root}",
            "msr ttbr0_el1, {empty}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            "mrs {tmp}, sctlr_el1",
            // Write-implies-no-execute; SPAN clear, so PAN is set on every
            // exception into the kernel.
            "orr {tmp}, {tmp}, {wxn}",
            "bic {tmp}, {tmp}, {span}",
            "msr sctlr_el1, {tmp}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            root = in(reg) root,
            empty = in(reg) physical(&raw const EMPTY as usize),
            wxn = in(reg) 1u64 << 19,
            span = in(reg) 1u64 << 23,
            tmp = out(reg) _,
            options(nostack),
        );
        let features: u64;
        asm!("mrs {}, id_aa64mmfr1_el1", out(reg) features, options(nomem, nostack));
        if (features >> 20) & 0xf != 0 {
            // PSTATE.PAN, written by its encoding: assemblers want +pan.
            asm!(".inst 0xd500419f", options(nomem, nostack));
            "kernel in the upper half, programs' tables hold only program memory, ASIDs, PAN on"
        } else {
            "kernel in the upper half, programs' tables hold only program memory, ASIDs, no PAN on this CPU"
        }
    }
}
