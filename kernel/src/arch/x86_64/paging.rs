//! x86-64 page table bits, and switching to our own tables.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use crate::mm::{Kind, Mapper, PAGE, Region, Table};

use super::{efi, screen, smp};

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const WRITE_THROUGH: u64 = 1 << 3;
const CACHE_DISABLE: u64 = 1 << 4;
const HUGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
const FOUR_GIB: usize = 1 << 32;

pub fn table_entry(address: usize) -> u64 {
    address as u64 | PRESENT | WRITABLE
}

pub fn table_address(entry: u64) -> usize {
    (entry & ADDRESS) as usize
}

pub fn is_block(entry: u64) -> bool {
    entry & HUGE != 0
}

pub fn leaf_entry(address: usize, kind: Kind, block: bool) -> u64 {
    let form = if block { HUGE } else { 0 };
    let permissions = match kind {
        Kind::Code => 0,
        Kind::ReadOnly => NO_EXECUTE,
        Kind::Data => WRITABLE | NO_EXECUTE,
        Kind::Device => WRITABLE | NO_EXECUTE | WRITE_THROUGH | CACHE_DISABLE,
    };
    address as u64 | PRESENT | form | permissions
}

pub fn user_table_entry(address: usize) -> u64 {
    table_entry(address) | USER
}

pub fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
    assert!(!matches!(kind, Kind::Device), "programs get no devices");
    leaf_entry(address, kind, false) | USER
}

/// The frame behind a page a program can read, if `entry` maps one.
pub fn user_frame(entry: u64) -> Option<usize> {
    (entry & (PRESENT | USER) == PRESENT | USER).then(|| table_address(entry))
}

static mut TABLES: [Table; 32] = [Table::EMPTY; 32];

unsafe extern "C" {
    /// Provided by the linker: the start of the loaded PE image.
    static __ImageBase: u8;
}

/// The kernel's root table, which also serves while a core runs no program.
static KERNEL_ROOT: AtomicUsize = AtomicUsize::new(0);

/// A program's new root table gets the kernel's entries: on x86-64 one root
/// covers both, and the kernel's pages are not user accessible.
pub fn prepare_user_root(root: &mut [u64; 512]) {
    // SAFETY: the kernel's root is complete and only read.
    let kernel = unsafe { &*(crate::mm::virt(KERNEL_ROOT.load(Relaxed)) as *const [u64; 512]) };
    root.copy_from_slice(kernel);
}

/// Whether translations are cached per address space (PCID), so a switch
/// need not flush them.
static TAGGED: AtomicBool = AtomicBool::new(false);
const NO_FLUSH: usize = 1 << 63;

pub fn tagged() -> bool {
    TAGGED.load(Relaxed)
}

/// Turns on PCIDs on this core, if the CPU has them. Call with tag 0 loaded.
pub fn enable_tags() {
    // SAFETY: CPUID, then CR4.PCIDE, allowed while CR3's tag is 0.
    unsafe {
        let ecx = core::arch::x86_64::__cpuid(1).ecx;
        if ecx & 1 << 17 != 0 {
            asm!("mov {t}, cr4", "or {t}, {pcide}", "mov cr4, {t}", t = out(reg) _, pcide = in(reg) 1u64 << 17, options(nostack));
            TAGGED.store(true, Relaxed);
        }
    }
}

/// Makes `root`, a program's tables, this core's. Its translations are cached
/// under `tag` (1 to 4095, the PCID), so switching costs no flush; `flush`
/// first forgets those cached under `tag`. Without PCIDs every switch flushes.
pub fn activate(root: usize, tag: usize, flush: bool) {
    if TAGGED.load(Relaxed) {
        load(root | tag | if flush { 0 } else { NO_FLUSH });
    } else {
        load(root);
    }
}

/// Leaves this core on the kernel's own tables, tag 0, so a program's may be
/// freed.
pub fn deactivate() {
    let root = KERNEL_ROOT.load(Relaxed);
    load(if TAGGED.load(Relaxed) {
        root | NO_FLUSH
    } else {
        root
    });
}

fn load(root: usize) {
    // SAFETY: every root maps the kernel as the kernel's own does.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack)) };
}

/// # Safety
/// `address` must be readable and hold a `T`.
unsafe fn read<T: Copy>(address: usize) -> T {
    // SAFETY: the caller's promise.
    unsafe { (address as *const T).read_unaligned() }
}

/// Maps each section of our own image with the permissions its header asks for,
/// leaving the stack's guard page out. Returns the image's extent.
fn map_image(mapper: &mut Mapper) -> (usize, usize) {
    const EXECUTE: u32 = 0x2000_0000;
    const WRITE: u32 = 0x8000_0000;

    let base = (&raw const __ImageBase) as usize;
    let guard = efi::guard_page();
    // SAFETY: the firmware loaded the whole image, headers included, at `base`.
    unsafe {
        let pe = base + read::<u32>(base + 0x3c) as usize;
        let sections = usize::from(read::<u16>(pe + 6));
        let optional_size = usize::from(read::<u16>(pe + 20));
        let image_size = read::<u32>(pe + 24 + 56) as usize;
        for i in 0..sections {
            let header = pe + 24 + optional_size + i * 40;
            let size = read::<u32>(header + 8) as usize;
            let start = base + read::<u32>(header + 12) as usize;
            let flags = read::<u32>(header + 36);
            let end = (start + size).next_multiple_of(PAGE);
            let kind = if flags & EXECUTE != 0 {
                Kind::Code
            } else if flags & WRITE != 0 {
                Kind::Data
            } else {
                Kind::ReadOnly
            };
            if (start..end).contains(&guard) {
                mapper.map(Region {
                    start,
                    end: guard,
                    kind,
                });
                mapper.map(Region {
                    start: guard + PAGE,
                    end,
                    kind,
                });
            } else {
                mapper.map(Region { start, end, kind });
            }
        }
        (base, (base + image_size).next_multiple_of(PAGE))
    }
}

/// Call once, on one core, with interrupts off.
pub fn init() {
    // SAFETY: called once on one core, so this is the only reference.
    let mut mapper = Mapper::new(unsafe { &mut *(&raw mut TABLES) });
    let (image_start, image_end) = map_image(&mut mapper);

    // The rest of the first 4 GiB holds RAM and devices; the firmware's memory
    // type registers keep the devices uncached. Page 0 stays unmapped. The
    // image may lie anywhere, above 4 GiB too on machines with much RAM.
    let low = efi::reserve_low_page();
    let mut holes = [(image_start, image_end), (0, 0)];
    if let Some(page) = low {
        // The start-up routine for other cores runs from the first page; the
        // second holds a copy of the root table, which must be below 4 GiB.
        mapper.map(Region {
            start: page,
            end: page + PAGE,
            kind: Kind::Code,
        });
        mapper.map(Region {
            start: page + PAGE,
            end: page + 2 * PAGE,
            kind: Kind::Data,
        });
        holes[1] = (page, page + 2 * PAGE);
    }
    holes.sort_unstable();
    let mut start = PAGE;
    for (hole_start, hole_end) in holes.into_iter().chain([(FOUR_GIB, FOUR_GIB)]) {
        let end = hole_start.min(FOUR_GIB);
        if start < end {
            mapper.map(Region {
                start,
                end,
                kind: Kind::Data,
            });
        }
        start = start.max(hole_end);
    }
    if let Some((start, size)) = screen::extent() {
        if start >= FOUR_GIB {
            let end = (start + size).next_multiple_of(PAGE);
            mapper.map(Region {
                start,
                end,
                kind: Kind::Device,
            });
        }
    }

    if let Some(page) = low {
        // SAFETY: the pages are reserved, below 1 MiB, mapped in the new tables
        // as described above, and still writable through the firmware's.
        unsafe { smp::prepare(page, mapper.root()) };
    }
    KERNEL_ROOT.store(mapper.root(), Relaxed);
    enable_tags();
    {}

    // SAFETY: the new tables identity map the code, stack, tables and screen.
    unsafe {
        let cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
        assert!(cr4 & (1 << 12) == 0, "firmware uses five-level paging");
        // Turn on no-execute (EFER.NXE) before loading tables that use it.
        asm!(
            "rdmsr",
            "or eax, 1 << 11",
            "wrmsr",
            in("ecx") 0xc000_0080_u32,
            out("eax") _,
            out("edx") _,
            options(nostack),
        );
        // Make the kernel obey read-only pages too (CR0.WP).
        asm!(
            "mov {tmp}, cr0",
            "or {tmp}, 1 << 16",
            "mov cr0, {tmp}",
            tmp = out(reg) _,
            options(nostack),
        );
        // Clearing CR4.PGE also flushes the firmware's global TLB entries.
        asm!(
            "mov cr4, {without_global}",
            "mov cr3, {root}",
            "mov cr4, {cr4}",
            without_global = in(reg) cr4 & !(1 << 7),
            root = in(reg) mapper.root(),
            cr4 = in(reg) cr4,
            options(nostack),
        );
    }
}
