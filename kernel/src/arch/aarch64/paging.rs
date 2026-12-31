//! AArch64 page table bits, and turning the MMU on.

use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::frames;
use crate::mm::{Kind, Mapper, PAGE, Region, Table};
use crate::raw_cell::RawCell;

use super::{gic, smp};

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
        Kind::DeviceReadOnly => {
            ATTR_DEVICE | READ_ONLY | USER_NO_EXECUTE | PRIVILEGED_NO_EXECUTE
        }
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
        Kind::Device => ATTR_DEVICE | USER | USER_NO_EXECUTE,
        Kind::DeviceReadOnly => ATTR_DEVICE | USER | READ_ONLY | USER_NO_EXECUTE,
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
    // Not device registers, which the kernel must not read for a program.
    (entry & wanted == wanted && entry & ATTR_DEVICE == 0).then(|| table_address(entry))
}

/// The entry for a window page: kernel data, global, so one local invalidation
/// by address forgets it whatever ASID is running.
pub fn window_entry(physical: usize) -> u64 {
    leaf_entry(physical, Kind::Data, false)
}

/// After writing page-table entries of a program's space: every core's table
/// walks see them, in order with what follows.
pub fn publish_tables() {
    // SAFETY: a barrier only.
    unsafe { asm!("dsb ishst", options(nostack)) };
}

/// After writing a window entry: the table walk of this core sees it.
pub fn window_published() {
    // SAFETY: barriers only.
    unsafe { asm!("dsb nsh", "isb", options(nostack)) };
}

/// The operand of a TLB invalidation by address, for the page at `at`: bits
/// 55:12 of the address in bits 43:0, and nothing above. Bits 47:44 are a hint
/// at the table level where the core has FEAT_TTL, and with a wrong hint it
/// need not forget anything; the ones at the top of a kernel address, left
/// there by a plain shift, are such a hint. Zero says "no hint".
const fn tlbi_page(at: usize) -> usize {
    (at >> 12) & ((1 << 44) - 1)
}
const _: () = assert!(tlbi_page(0xffff_8000_0000_1000) == 0xff8_0000_0001);

/// After clearing a window entry: forgets, on this core only, any translation
/// of the page at `at`, for every ASID.
pub fn window_flush(at: usize) {
    // SAFETY: a TLB invalidation by address, local to this core (no `is`).
    unsafe {
        asm!("dsb nsh", "tlbi vaae1, {}", "dsb nsh", "isb", in(reg) tlbi_page(at), options(nostack));
    }
}

/// After writing the entry that maps a frame in the kernel's half
/// (`crate::linear`): every core's table walks see it, and this core's next
/// instruction can use it.
pub fn kernel_mapped() {
    // SAFETY: barriers only.
    unsafe { asm!("dsb ish", "isb", options(nostack)) };
}

/// After clearing that entry: forgets the translation of `at` on every core,
/// for every ASID (a broadcast invalidation by address), so that when this
/// returns no core can reach the frame through the kernel's half.
pub fn kernel_unmapped(at: usize) {
    // SAFETY: a TLB invalidation by address, broadcast (`is`), with the
    // barriers that order it after the entry's clearing and complete it.
    unsafe {
        asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb", in(reg) tlbi_page(at), options(nostack));
    }
}

/// The entry that maps a frame the kernel took from sandbox memory at its
/// linear address (`crate::linear`): kernel data. Entries of the kernel's half
/// are global here as they are.
pub fn grown_entry(physical: usize) -> u64 {
    leaf_entry(physical, Kind::Data, false)
}

/// How many unmaps of the kernel's half other cores have still to hear of:
/// none ever, as `kernel_unmapped` reaches every core.
pub fn kernel_unmaps() -> u64 {
    0
}

/// Nothing to forget: the core that unmapped a frame invalidated it here too.
pub fn forget_kernel_unmaps(_seen: &mut u64) -> bool {
    false
}

/// Masks every interrupt on this core; returns what to give `restore_interrupts`.
pub fn mask_interrupts() -> usize {
    let saved: u64;
    // SAFETY: reads DAIF and masks D, A, I and F; no memory.
    unsafe { asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) saved, options(nomem, nostack)) };
    saved as usize
}

pub fn restore_interrupts(saved: usize) {
    // SAFETY: puts back the mask `mask_interrupts` read.
    unsafe { asm!("msr daif, {}", in(reg) saved as u64, options(nomem, nostack)) };
}

/// The entry the kernel's tables hold for the address `at`, if it is mapped:
/// for the boot self-test. Only after `init`, which was the last to write them.
pub fn kernel_entry(at: usize) -> Option<u64> {
    // SAFETY: the tables are complete and nothing writes them now.
    let tables = unsafe { &*TABLES.get() };
    nacre_core::mm::lookup::<crate::machine::Hw>(tables, physical(TABLES.get() as usize), at)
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

/// The device tree the boot loader passed in x0, by physical address; 0 if it
/// passed none.
static DEVICE_TREE: AtomicUsize = AtomicUsize::new(0);

const TABLE_COUNT: usize = 32;
static TABLES: RawCell<[Table; TABLE_COUNT]> = RawCell::new([Table::EMPTY; TABLE_COUNT]);

unsafe extern "C" {
    static __image_start: u8;
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
    static __stack_guard: u8;
    static __stack_bottom: u8;
    static __image_end: u8;
}

/// Records where the device tree is. The boot tables map it, so it can be
/// read at once, and the kernel's tables map it, as it is in RAM.
pub fn set_device_tree(address: usize) {
    DEVICE_TREE.store(address, Relaxed);
}

/// Lets `edit` change the device tree in place: to remove a seed the kernel
/// has taken (`services::early`). `None` if there is no tree.
///
/// # Safety
/// Only at boot, on core 0, before any other core runs, and with no
/// reference to the tree (`device_tree`) alive across the call.
pub unsafe fn edit_device_tree<T>(edit: impl FnOnce(&mut [u8]) -> T) -> Option<T> {
    let address = DEVICE_TREE.load(Relaxed);
    let size = device_tree().len();
    if address == 0 || size == 0 {
        return None;
    }
    // SAFETY: the tree is `size` bytes of RAM that the boot tables map
    // writable at this address and nothing else uses; the caller holds no
    // other reference to it, and no other core runs yet.
    let tree = unsafe { core::slice::from_raw_parts_mut((OFFSET + address) as *mut u8, size) };
    Some(edit(tree))
}

/// The device tree, or nothing if the boot loader passed none or a bad one.
pub fn device_tree() -> &'static [u8] {
    let address = DEVICE_TREE.load(Relaxed);
    if address == 0 {
        return &[];
    }
    // SAFETY: the boot tables and then the kernel's map the RAM the loader
    // put the tree in, and nothing writes there.
    unsafe {
        let start = (OFFSET + address) as *const u8;
        // Only the header until it says there is a tree and how long.
        match fdt::size(core::slice::from_raw_parts(start, fdt::HEADER)) {
            Some(size) => core::slice::from_raw_parts(start, size),
            None => &[],
        }
    }
}

/// The ranges of the kernel's own image, by physical address: everything from
/// its start to the top of its stack.
fn image() -> (usize, usize) {
    (
        physical((&raw const __image_start) as usize),
        physical((&raw const __image_end) as usize),
    )
}

/// The most ranges `Ranges` holds: far more than any tree lists, however many
/// holes its reservations cut.
const MAX_RANGES: usize = 128;

/// A set of ranges of physical memory, so memory can be taken away from them.
/// One too many is a panic, never a range quietly dropped: what `unused` loses
/// here, `init` would map.
struct Ranges {
    list: [(usize, usize); MAX_RANGES],
    len: usize,
}

impl Ranges {
    fn new() -> Self {
        Ranges {
            list: [(0, 0); MAX_RANGES],
            len: 0,
        }
    }

    /// Adds `start..end`, rounded inwards to whole pages.
    fn add(&mut self, start: usize, end: usize) {
        let Some(mut start) = start.checked_next_multiple_of(PAGE) else { return };
        let mut end = end & !(PAGE - 1);
        if start >= end {
            return;
        }
        // Firmware can describe one bank both in a rewritten memory
        // node and in a separate node. Give each frame to the allocator
        // exactly once, including when a new bank bridges two old ones.
        let mut i = 0;
        while i < self.len {
            let (from, to) = self.list[i];
            if to < start || end < from {
                i += 1;
            } else {
                start = start.min(from);
                end = end.max(to);
                self.len -= 1;
                self.list[i] = self.list[self.len];
            }
        }
        self.push((start, end));
    }

    fn push(&mut self, range: (usize, usize)) {
        assert!(self.len < MAX_RANGES, "too many ranges of memory");
        self.list[self.len] = range;
        self.len += 1;
    }

    /// Takes `start..end`, rounded outwards to whole pages, out of every range.
    fn remove(&mut self, start: usize, end: usize) {
        let (start, end) = (start & !(PAGE - 1), end.next_multiple_of(PAGE));
        for i in 0..self.len {
            let (from, to) = self.list[i];
            if end <= from || to <= start {
                continue;
            }
            if start > from && end < to {
                // The hole splits it in two.
                self.list[i] = (from, start);
                self.push((end, to));
            } else if start > from {
                self.list[i] = (from, start);
            } else if end < to {
                self.list[i] = (end, to);
            } else {
                self.list[i] = (0, 0);
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.list[..self.len].iter().copied().filter(|r| r.0 < r.1)
    }
}

/// The RAM the device tree lists, as far as page tables reach.
fn ram() -> Ranges {
    let mut ranges = Ranges::new();
    fdt::memory(device_tree(), |start, size| {
        let end = start.saturating_add(size);
        ranges.add(start, end.min(super::PHYSICAL_LIMIT));
    });
    assert!(ranges.len > 0, "no memory in the device tree");
    ranges
}

/// The RAM nobody uses yet: RAM less the kernel, the device tree, whatever
/// the tree reserves, and the pages the other cores wait in.
fn unused() -> Ranges {
    let mut ranges = ram();
    let (start, end) = image();
    ranges.remove(start, end);
    let tree = device_tree();
    let address = DEVICE_TREE.load(Relaxed);
    ranges.remove(address, address + tree.len());
    fdt::reserved(tree, |start, size| ranges.remove(start, start + size));
    smp::spin_tables(|release| ranges.remove(release, release + 8));
    ranges
}

/// Passes each range of unused RAM, by physical address, to `f`.
pub fn free_ram(mut f: impl FnMut(usize, usize)) {
    for (start, end) in unused().iter() {
        f(start, end);
    }
}

/// Passes each range of unused RAM, by physical address, to `add`, less the
/// kernel pool and the allocators' bitmaps, which `init` chose.
pub fn free_memory(add: fn(usize, usize)) {
    let taken = frames::reservation();
    free_ram(|start, end| taken.without(start, end, add));
}

/// Builds the kernel's tables and installs them. Call once, on core 0, with
/// the boot tables from `boot.s` in use.
///
/// The kernel's linear layout puts physical memory at `DIRECT` plus its
/// address, and maps only its own image (linked there), the kernel pool, the
/// allocators' bitmaps, the RAM
/// the device tree reserves or holds, the devices it uses, and the window's
/// table. Nothing is mapped in the lower half, which belongs to programs.
pub fn init() -> &'static str {
    let text = physical((&raw const __text_start) as usize);
    let image_end = image().1;
    let rodata = physical((&raw const __rodata_start) as usize);
    let data = physical((&raw const __data_start) as usize);
    let guard = physical((&raw const __stack_guard) as usize);
    let stack = physical((&raw const __stack_bottom) as usize);
    assert_eq!(stack - guard, PAGE);

    // SAFETY: called once on one core, so this is the only reference.
    let mut mapper = Mapper::new(
        unsafe { &mut *TABLES.get() },
        physical(TABLES.get() as usize),
    );
    gic::detect(fdt::gic(device_tree()).expect("no interrupt controller in the device tree"));
    let uart = fdt::uart(device_tree());
    // The kernel pool and the allocators' bitmaps, from the RAM nobody uses.
    let unused = unused();
    let reserved = frames::reserve(smp::core_count(), |see| {
        for (start, end) in unused.iter() {
            see(start, end);
        }
    });
    // The RAM the kernel itself uses, but for its image, which is mapped
    // section by section below: the device tree, what the tree reserves, the
    // spin tables. Every other frame of RAM is the allocator's, and unmapped,
    // but for the kernel pool and the bitmaps.
    let mut memory = ram();
    memory.remove(text, image_end);
    for (start, end) in unused.iter() {
        memory.remove(start, end);
    }
    let kernels = (reserved.pool_start, reserved.end);
    for (start, end) in memory.iter().chain([kernels]) {
        mapper.map(Region {
            start,
            end,
            kind: Kind::Data,
        });
    }
    gic::regions(|start, end| {
        mapper.map(Region {
            start,
            end,
            kind: Kind::Device,
        });
    });
    for (start, end, kind) in [(text, rodata, Kind::Code), (rodata, data, Kind::ReadOnly)] {
        mapper.map(Region { start, end, kind });
    }
    // The console, which may be above the 4 GiB the boot tables map.
    if let Some(uart) = uart {
        let page = uart & !(PAGE - 1);
        mapper.map(Region {
            start: page,
            end: page + PAGE,
            kind: Kind::Device,
        });
        super::set_console(uart);
    }
    // The kernel's data, minus the guard page below core 0's stack, which
    // stays unmapped. The other cores' stacks are made at boot (`percore`).
    for (start, end) in [(data, guard), (stack, image_end)] {
        mapper.map(Region {
            start,
            end,
            kind: Kind::Data,
        });
    }

    mapper.link(
        crate::window::BASE,
        physical(&raw const crate::window::TABLE as usize),
    );

    ROOT.store(mapper.root(), Relaxed);
    install()
}

/// The kernel's root table, which `smp.s` reads for each new core.
pub(super) static ROOT: AtomicUsize = AtomicUsize::new(0);

/// The physical address of the kernel's root table.
pub fn kernel_root() -> usize {
    ROOT.load(Relaxed)
}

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
            // exception into the kernel. TSCXT: a program's access to
            // SCXTNUM_EL0, which the kernel does not save, traps (the bit is
            // reserved and set where the CPU has no such register). EnTP2 clear:
            // so does TPIDR2_EL0. UMA clear: so does PSTATE.DAIF, with which a
            // program would mask its own preemption.
            "orr {tmp}, {tmp}, {wxn}",
            "orr {tmp}, {tmp}, {tscxt}",
            "bic {tmp}, {tmp}, {span}",
            "bic {tmp}, {tmp}, {entp2}",
            "bic {tmp}, {tmp}, {uma}",
            "msr sctlr_el1, {tmp}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            root = in(reg) root,
            empty = in(reg) physical(&raw const EMPTY as usize),
            wxn = in(reg) 1u64 << 19,
            tscxt = in(reg) 1u64 << 20,
            span = in(reg) 1u64 << 23,
            entp2 = in(reg) 1u64 << 60,
            uma = in(reg) 1u64 << 9,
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
