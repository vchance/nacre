//! x86-64 page table bits, and switching to our own tables.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use crate::mm::{Kind, Mapper, PAGE, Region, Table};
use nacre_core::shootdown::KernelUnmaps;
use crate::raw_cell::RawCell;

use super::{DIRECT, efi, exception, screen, smp};

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const WRITE_THROUGH: u64 = 1 << 3;
const CACHE_DISABLE: u64 = 1 << 4;
const HUGE: u64 = 1 << 7;
const GLOBAL: u64 = 1 << 8;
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
        Kind::DeviceReadOnly => NO_EXECUTE | WRITE_THROUGH | CACHE_DISABLE,
    };
    let mut entry = address as u64 | PRESENT | form | permissions;
    // The screen is write-combining (PAT entry 1, `set_pat`), not uncached:
    // text that scrolls writes much of it. The same for every view, the
    // kernel's and a program's: one memory, one type. Whole pages of the
    // screen only (a block is given only for a region that is all screen).
    if matches!(kind, Kind::Device | Kind::DeviceReadOnly) && is_screen(address) {
        entry &= !CACHE_DISABLE;
    }
    entry
}

pub fn user_table_entry(address: usize) -> u64 {
    table_entry(address) | USER
}

pub fn user_leaf_entry(address: usize, kind: Kind) -> u64 {
    leaf_entry(address, kind, false) | USER
}

/// The whole pages of the screen: none that holds anything else.
fn screen_pages() -> Option<(usize, usize)> {
    let (start, size) = screen::extent()?;
    let (from, to) = (start.next_multiple_of(PAGE), (start + size) / PAGE * PAGE);
    (from < to).then_some((from, to))
}

fn is_screen(address: usize) -> bool {
    screen_pages().is_some_and(|(from, to)| (from..to).contains(&address))
}

/// The frame behind a page a program can read, if `entry` maps one.
pub fn user_frame(entry: u64) -> Option<usize> {
    // Not device memory, which the kernel must not read for a program.
    (entry & (PRESENT | USER | CACHE_DISABLE | WRITE_THROUGH) == PRESENT | USER)
        .then(|| table_address(entry))
}

/// The entry for a window page: kernel data, and global, so `invlpg` forgets it
/// whichever PCID is current.
pub fn window_entry(physical: usize) -> u64 {
    leaf_entry(physical, Kind::Data, false) | GLOBAL
}

/// The entry for a window page of device registers.
pub fn window_device_entry(physical: usize) -> u64 {
    leaf_entry(physical, Kind::Device, false) | GLOBAL
}

/// After writing page-table entries of a program's space: nothing, as x86-64
/// walkers see writes in the order they were made.
pub fn publish_tables() {}

/// After writing a window entry: nothing, as a core's walks see its own writes.
pub fn window_published() {}

/// After clearing a window entry: forgets, on this core only, translations of
/// the page at `at`.
pub fn window_flush(at: usize) {
    // SAFETY: invalidates one page's translations on this core.
    unsafe { asm!("invlpg [{}]", in(reg) at, options(nostack)) };
}

/// After writing the entry that maps a frame in the kernel's half
/// (`crate::linear`): nothing, as a walk of a not-present entry caches nothing.
pub fn kernel_mapped() {}

/// The entry that maps a frame the kernel took from sandbox memory at its
/// linear address (`crate::linear`): kernel data, and global, so that the
/// `invlpg` of the core that unmaps it forgets it whichever PCID is current.
pub fn grown_entry(physical: usize) -> u64 {
    leaf_entry(physical, Kind::Data, false) | GLOBAL
}

/// Frames unmapped from the kernel's half, which the other cores have still to
/// forget: x86-64 has no invalidation that reaches them.
static KERNEL_UNMAPS: KernelUnmaps = KernelUnmaps::new();

/// After clearing that entry: forgets the translation of `at` on this core
/// (the entry is global, so under every PCID), and counts the unmap, which
/// every other core catches up with before it next runs a program and when it
/// next comes from one or from sleep (`forget_kernel_unmaps`).
pub fn kernel_unmapped(at: usize) {
    window_flush(at);
    KERNEL_UNMAPS.unmapped();
}

/// How many frames have been unmapped from the kernel's half: for the boot
/// check.
pub fn kernel_unmaps() -> u64 {
    KERNEL_UNMAPS.count()
}

/// Forgets, on this core, the translation of every frame another core has
/// unmapped from the kernel's half since `seen`, the count this core last
/// caught up with: all of this core's translations go, the global ones too,
/// under every PCID (changing CR4.PGE does that). One load when no frame was
/// unmapped, which is nearly always: only kernel frames taken from sandbox
/// memory are ever unmapped. Whether it flushed.
pub fn forget_kernel_unmaps(seen: &mut u64) -> bool {
    KERNEL_UNMAPS.catch_up(seen, || {
        // SAFETY: turns global pages off and on again, which forgets every
        // cached translation; the tables are untouched, so everything is
        // walked again as it was. Interrupts are masked in the kernel.
        unsafe {
            asm!(
                "mov {t}, cr4",
                "mov {u}, {t}",
                "and {u}, {mask}",
                "mov cr4, {u}",
                "mov cr4, {t}",
                t = out(reg) _,
                u = out(reg) _,
                mask = in(reg) !(1u64 << 7),
                options(nostack),
            );
        }
    })
}

/// Clears the interrupt flag; returns what to give `restore_interrupts`.
pub fn mask_interrupts() -> usize {
    let flags: usize;
    // SAFETY: reads RFLAGS and clears IF; the stack use is balanced.
    unsafe { asm!("pushfq", "pop {}", "cli", out(reg) flags, options(preserves_flags)) };
    flags
}

pub fn restore_interrupts(saved: usize) {
    if saved & 1 << 9 != 0 {
        // SAFETY: IF was set when `mask_interrupts` ran.
        unsafe { asm!("sti", options(nomem, nostack)) };
    }
}

/// The entry the kernel's tables hold for the address `at`, if it is mapped:
/// for the boot self-test. Only after `init`, which was the last to write them.
pub fn kernel_entry(at: usize) -> Option<u64> {
    // SAFETY: the tables are complete and nothing writes them now.
    let tables = unsafe { &*TABLES.get() };
    nacre_core::mm::lookup::<crate::machine::Hw>(tables, TABLES.get() as usize - DIRECT, at)
}

/// A real machine's memory map has many holes, each of which may need a table
/// of its own.
static TABLES: RawCell<[Table; 256]> = RawCell::new([Table::EMPTY; 256]);

unsafe extern "C" {
    /// Provided by the linker: the start of the loaded PE image.
    static __ImageBase: u8;
}

/// The kernel's root table, which also serves while a core runs no program.
static KERNEL_ROOT: AtomicUsize = AtomicUsize::new(0);

/// The physical address of the kernel's root table.
pub fn kernel_root() -> usize {
    KERNEL_ROOT.load(Relaxed)
}

/// A program's new root table gets the kernel's entries: on x86-64 one root
/// covers both, and the kernel's pages are not user accessible.
pub fn prepare_user_root(root: &mut [u64; 512]) {
    // SAFETY: the kernel's root, the first table of `TABLES` in our image, is
    // complete and only read.
    let kernel = unsafe { &*TABLES.get().cast::<[u64; 512]>() };
    root.copy_from_slice(kernel);
}

/// Whether translations are cached per address space (PCID), so a switch
/// need not flush them.
static TAGGED: AtomicBool = AtomicBool::new(false);
const NO_FLUSH: usize = 1 << 63;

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

/// Maps each section of our own image, at `offset` plus where it lies, with the
/// permissions its header asks for, leaving the stack's guard page out.
/// Returns the image's physical extent.
fn map_image(mapper: &mut Mapper, offset: usize) -> (usize, usize) {
    const EXECUTE: u32 = 0x2000_0000;
    const WRITE: u32 = 0x8000_0000;

    let base = (&raw const __ImageBase) as usize;
    // Every stack's guard page, in address order; the image has some 40.
    let mut guards = [0usize; 48];
    let mut count = 0;
    for page in core::iter::once(efi::guard_page())
        .chain(exception::guard_pages())
    {
        guards[count] = page;
        count += 1;
    }
    let guards = &mut guards[..count];
    guards.sort_unstable();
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
            // Map the section around any guard pages in it.
            let mut from = start;
            for &guard in guards.iter().filter(|g| (start..end).contains(g)) {
                if from < guard {
                    mapper.map_at(
                        Region {
                            start: from,
                            end: guard,
                            kind,
                        },
                        offset + from,
                    );
                }
                from = guard + PAGE;
            }
            if from < end {
                mapper.map_at(
                    Region {
                        start: from,
                        end,
                        kind,
                    },
                    offset + from,
                );
            }
        }
        (base, (base + image_size).next_multiple_of(PAGE))
    }
}

/// Adds `delta` to every absolute address in our own image, as its base
/// relocation table lists them: the firmware loaded it with code and data at
/// the addresses it chose, and the kernel moves up by `delta`.
///
/// # Safety
/// Only before anything uses the image's pointers at their new values, with
/// write protection off.
unsafe fn relocate(delta: usize) {
    const DIR64: u16 = 10;
    let base = (&raw const __ImageBase) as usize;
    // SAFETY: the firmware loaded the whole image at `base`, headers and
    // relocation table included; the caller's promise covers the writes.
    unsafe {
        let pe = base + read::<u32>(base + 0x3c) as usize;
        // PE32+ optional header, data directory 5: base relocations.
        let directory = pe + 24 + 112 + 5 * 8;
        let (start, size) = (
            read::<u32>(directory) as usize,
            read::<u32>(directory + 4) as usize,
        );
        let mut block = base + start;
        while block < base + start + size {
            let page = base + read::<u32>(block) as usize;
            let length = read::<u32>(block + 4) as usize;
            for k in (8..length).step_by(2) {
                let entry = read::<u16>(block + k);
                if entry >> 12 == DIR64 {
                    let at = (page + usize::from(entry & 0xfff)) as *mut usize;
                    at.write_unaligned(at.read_unaligned() + delta);
                }
            }
            block += length.max(8);
        }
    }
}

/// Builds the kernel's tables, moves the kernel to `DIRECT` plus where the
/// firmware loaded it, and goes on at `then`, at its new address, on the same
/// stack at its new address. Call once, on core 0, with interrupts off, on the
/// firmware's tables, and before anything stores a pointer into the image.
///
/// The kernel's linear layout puts physical memory at `DIRECT` plus its address,
/// and maps only: its own image, each section with its own permissions; the
/// kernel pool and the allocators' bitmaps; whatever below 4 GiB is not free RAM (devices, ACPI tables);
/// the screen; and the window's table. The image is also mapped where it is, until `then`
/// drops the lower half with `finish_move`.
pub fn init(then: extern "sysv64" fn() -> !) -> ! {
    let pool = TABLES.get() as usize;
    // SAFETY: called once on one core, so this is the only reference; the
    // firmware identity maps memory, so the pool is at its own address.
    let mut mapper = Mapper::new(unsafe { &mut *TABLES.get() }, pool);
    let (image_start, image_end) = map_image(&mut mapper, DIRECT);
    map_image(&mut mapper, 0);

    let low = efi::reserve_low_page();
    if let Some(page) = low {
        // The start-up routine for other cores runs from the first page, at
        // its own address; the second holds a copy of the root table.
        mapper.map_at(
            Region {
                start: page,
                end: page + PAGE,
                kind: Kind::Code,
            },
            page,
        );
    }
    // The window's table is in our image, which the firmware identity maps.
    mapper.link(
        crate::window::BASE,
        (&raw const crate::window::TABLE) as usize,
    );
    let reserved = crate::frames::reserve(super::acpi::processor_count(), |see| efi::free_ram(see));

    // Below 4 GiB: everything but free RAM and our image, which is mapped
    // above. That leaves the devices, ACPI tables and the other memory the
    // firmware owns; the firmware's memory type registers keep devices
    // uncached. Free RAM is the allocator's: kernel pool or sandbox.
    let mut holes = [(0usize, 0usize); 256];
    let mut count = 0;
    holes[0] = (image_start, image_end);
    count += 1;
    efi::free_ram(|start, end| {
        let (start, end) = (start.max(PAGE), end.min(FOUR_GIB));
        if start < end {
            // Adjacent ranges, as firmware lists in pieces, are one.
            if count > 1 && holes[count - 1].1 == start {
                holes[count - 1].1 = end;
                return;
            }
            assert!(count < holes.len(), "too many memory map entries");
            holes[count] = (start, end);
            count += 1;
        }
    });
    // The screen is mapped apart, as what it is (below).
    if let Some((from, to)) = screen_pages()
        && from < FOUR_GIB
    {
        assert!(count < holes.len(), "too many memory map entries");
        holes[count] = (from, to.min(FOUR_GIB));
        count += 1;
    }
    let holes = &mut holes[..count];
    holes.sort_unstable();
    let mut start = PAGE;
    for &(hole_start, hole_end) in holes.iter().chain(&[(FOUR_GIB, FOUR_GIB)]) {
        if start < hole_start {
            mapper.map(Region {
                start,
                end: hole_start,
                kind: Kind::Data,
            });
        }
        start = start.max(hole_end);
    }
    // The kernel pool and the allocators' bitmaps: the only free RAM the
    // kernel maps.
    mapper.map(Region {
        start: reserved.pool_start,
        end: reserved.end,
        kind: Kind::Data,
    });
    // The screen, below 4 GiB or above: its whole pages write-combining
    // (`leaf_entry`), and above 4 GiB, where nothing else maps them, what is
    // left of a page at either end uncached.
    if let Some((start, size)) = screen::extent() {
        let (first, past) = (start / PAGE * PAGE, (start + size).next_multiple_of(PAGE));
        let (from, to) = screen_pages().unwrap_or((past, past));
        let pieces = [(first, from, start >= FOUR_GIB), (from, to, true), (to, past, start >= FOUR_GIB)];
        for (start, end, map) in pieces {
            if map && start < end {
                mapper.map(Region {
                    start,
                    end,
                    kind: Kind::Device,
                });
            }
        }
    }
    // Before a table with the screen in it is loaded: entry 1 of the page
    // attribute table is what such an entry names.
    set_pat();

    let root = mapper.root();
    if let Some(page) = low {
        let entry = smp::entry_address() + DIRECT;
        // SAFETY: the pages are reserved, below 1 MiB, mapped in the new tables
        // as described above, and still writable through the firmware's.
        unsafe { smp::prepare(page, root, entry) };
    }
    KERNEL_ROOT.store(root, Relaxed);

    // SAFETY: the new tables map the code and stack both where they are and at
    // DIRECT plus that, and the kernel continues up there before using any
    // pointer the relocation changed.
    unsafe {
        let mut cr4: u64;
        asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
        // Control-flow enforcement, should firmware have turned it on, would
        // forbid clearing CR0.WP below and fault the jumps that follow.
        if cr4 & (1 << 23) != 0 {
            cr4 &= !(1 << 23);
            asm!("mov cr4, {}", in(reg) cr4, options(nostack));
        }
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
        // The firmware may have made code read-only: relocate with write
        // protection off, then have the kernel obey read-only pages (CR0.WP).
        asm!("mov {tmp}, cr0", "and {tmp}, {clear}", "mov cr0, {tmp}", tmp = out(reg) _, clear = in(reg) !(1u64 << 16), options(nostack));
        relocate(DIRECT);
        asm!("mov {tmp}, cr0", "or {tmp}, 1 << 16", "mov cr0, {tmp}", tmp = out(reg) _, options(nostack));
        // Clearing CR4.PGE also flushes the firmware's global TLB entries.
        asm!(
            "mov cr4, {without_global}",
            "mov cr3, {root}",
            "mov cr4, {cr4}",
            "add rsp, {direct}",
            "add {then}, {direct}",
            "jmp {then}",
            without_global = in(reg) cr4 & !(1 << 7),
            root = in(reg) root,
            cr4 = in(reg) cr4,
            direct = in(reg) DIRECT,
            then = in(reg) then,
            options(noreturn),
        );
    }
}

/// After `init`, at the kernel's new address: drops the lower half of the
/// kernel's tables, which still maps the image where the firmware put it, and
/// turns on what protects the kernel from programs.
pub fn finish_move() {
    let root = KERNEL_ROOT.load(Relaxed);
    // SAFETY: the kernel's root, the first table of `TABLES` in our image; the
    // lower half is no longer used, and this core alone runs.
    unsafe {
        let table = &mut *TABLES.get().cast::<[u64; 512]>();
        table[..256].fill(0);
        asm!("mov cr3, {}", in(reg) root, options(nostack));
    }
    enable_core_protections();
    super::fpu::enable();
}

/// Per core: PCIDs, and SMEP and SMAP where the CPU has them, so the kernel can
/// neither run nor touch program memory. Call with tag 0 loaded.
pub fn enable_core_protections() {
    enable_tags();
    // SAFETY: CPUID, then CR4 bits the CPU reports.
    unsafe {
        let ebx = core::arch::x86_64::__cpuid_count(7, 0).ebx;
        // Global pages, which the window's entries are.
        let mut bits = 1u64 << 7;
        if ebx & 1 << 7 != 0 {
            bits |= 1 << 20;
            SMEP.store(true, Relaxed);
        }
        if ebx & 1 << 20 != 0 {
            bits |= 1 << 21;
            SMAP.store(true, Relaxed);
        }
        asm!("mov {t}, cr4", "or {t}, {bits}", "mov cr4, {t}", t = out(reg) _, bits = in(reg) bits, options(nostack));
    }
}

/// Makes entry 1 of this core's page attribute table write-combining, in place
/// of write-through, which nothing uses: the kernel's device mappings are
/// entry 3, uncached.
pub(super) fn set_pat() {
    const PAT: u32 = 0x277;
    const WRITE_COMBINING: u32 = 1;
    // SAFETY: every x86-64 CPU has the PAT MSR; no live mapping uses the entry
    // changed, and reloading CR3 forgets the translations made before.
    unsafe {
        let (low, high): (u32, u32);
        asm!("rdmsr", in("ecx") PAT, out("eax") low, out("edx") high, options(nomem, nostack));
        let low = low & !(0xff << 8) | WRITE_COMBINING << 8;
        asm!("wrmsr", in("ecx") PAT, in("eax") low, in("edx") high, options(nostack));
        asm!("mov {t}, cr3", "mov cr3, {t}", t = out(reg) _, options(nostack));
    }
}

static SMEP: AtomicBool = AtomicBool::new(false);
static SMAP: AtomicBool = AtomicBool::new(false);

/// What protects the kernel, for the boot message.
pub fn summary() -> &'static str {
    match (TAGGED.load(Relaxed), SMEP.load(Relaxed), SMAP.load(Relaxed)) {
        (true, true, true) => "kernel in the upper half, PCIDs, SMEP and SMAP on",
        (false, true, true) => "kernel in the upper half, SMEP and SMAP on, no PCIDs on this CPU",
        (true, _, _) => "kernel in the upper half, PCIDs, no SMEP or SMAP on this CPU",
        (false, _, _) => "kernel in the upper half, no PCIDs, SMEP or SMAP on this CPU",
    }
}
