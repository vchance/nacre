//! The UEFI entry point: find the screen, leave boot services, switch to our
//! own stack and tables, then enter the portable kernel.

use core::arch::asm;
use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::raw_cell::RawCell;

use super::{acpi, exception, paging, screen, serial};

pub(super) type Status = usize;

#[repr(C)]
pub(super) struct TableHeader {
    signature: u64,
    revision: u32,
    header_size: u32,
    crc32: u32,
    reserved: u32,
}

#[repr(C)]
struct SystemTable {
    header: TableHeader,
    firmware_vendor: *const u16,
    firmware_revision: u32,
    console_in_handle: *mut c_void,
    con_in: *mut c_void,
    console_out_handle: *mut c_void,
    con_out: *mut c_void,
    standard_error_handle: *mut c_void,
    std_err: *mut c_void,
    runtime_services: *mut c_void,
    boot_services: *mut BootServices,
    table_count: usize,
    tables: *const ConfigurationTable,
}

#[repr(C)]
struct ConfigurationTable {
    guid: Guid,
    table: usize,
}

const ACPI_2: Guid = Guid(
    0x8868_e871,
    0xe4f1,
    0x11d3,
    [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81],
);
const ACPI_1: Guid = Guid(
    0xeb9d_2d30,
    0x2d88,
    0x11d3,
    [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
);

/// The ACPI root pointer from the firmware's configuration tables, or 0.
static RSDP: AtomicUsize = AtomicUsize::new(0);

pub fn rsdp() -> usize {
    RSDP.load(Relaxed)
}

/// # Safety
/// `table` must be the firmware's system table, before boot services end.
unsafe fn find_rsdp(table: *const SystemTable) {
    // SAFETY: the firmware's array of `table_count` entries.
    unsafe {
        let (count, tables) = ((*table).table_count, (*table).tables);
        if tables.is_null() || count > 4096 {
            return;
        }
        let mut found = 0;
        for i in 0..count {
            let entry = &*tables.add(i);
            if entry.guid == ACPI_2 {
                found = entry.table;
                break;
            }
            if entry.guid == ACPI_1 && found == 0 {
                found = entry.table;
            }
        }
        RSDP.store(found, Relaxed);
    }
}

/// The services used here, with the unused ones between them as padding.
#[repr(C)]
pub(super) struct BootServices {
    header: TableHeader,
    unused0: [usize; 4],
    get_memory_map:
        unsafe extern "efiapi" fn(*mut usize, *mut u64, *mut usize, *mut usize, *mut u32) -> Status,
    unused1: [usize; 11],
    pub(super) handle_protocol:
        unsafe extern "efiapi" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Status,
    unused1b: [usize; 9],
    exit_boot_services: unsafe extern "efiapi" fn(*mut c_void, usize) -> Status,
    unused2: [usize; 1],
    /// (microseconds).
    pub(super) stall: unsafe extern "efiapi" fn(usize) -> Status,
    set_watchdog_timer: unsafe extern "efiapi" fn(usize, u64, usize, *const u16) -> Status,
    unused3: [usize; 7],
    pub(super) locate_protocol:
        unsafe extern "efiapi" fn(*const Guid, *mut c_void, *mut *mut c_void) -> Status,
}

#[repr(C)]
#[derive(PartialEq)]
pub(super) struct Guid(pub(super) u32, pub(super) u16, pub(super) u16, pub(super) [u8; 8]);

const GRAPHICS_OUTPUT: Guid = Guid(
    0x9042_a9de,
    0x23dc,
    0x4a38,
    [0x96, 0xfb, 0x7a, 0xde, 0xd0, 0x80, 0x51, 0x6a],
);

#[repr(C)]
struct GraphicsOutput {
    unused: [usize; 3],
    mode: *const GraphicsMode,
}

#[repr(C)]
struct GraphicsMode {
    max_mode: u32,
    mode: u32,
    info: *const ModeInfo,
    info_size: usize,
    framebuffer: u64,
    framebuffer_size: usize,
}

#[repr(C)]
struct ModeInfo {
    version: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    pixel_masks: [u32; 4],
    pixels_per_line: u32,
}

/// Formats 0 to 2 are 32 bits per pixel in a linear framebuffer.
const PIXEL_BLT_ONLY: u32 = 3;

/// Measured by painting the stacks and running the test matrix: at most 36 KiB
/// deep in a debug build, which passes a program's saved registers by value
/// through the scheduler's calls, and 21 KiB in a release one. A change that
/// builds something large by value shows up as a fault on the guard page.
const STACK_SIZE: usize = 64 * 1024;

/// The guard page is left unmapped, so overflowing the stack faults.
#[repr(C, align(4096))]
struct Stack {
    guard: [u8; 4096],
    memory: [u8; STACK_SIZE],
}

static STACK: RawCell<Stack> = RawCell::new(Stack {
    guard: [0; 4096],
    memory: [0; STACK_SIZE],
});
static MEMORY_MAP: RawCell<[u64; 8192]> = RawCell::new([0; 8192]);
/// Bytes used in `MEMORY_MAP`, and bytes per entry.
static MAP_SIZE: AtomicUsize = AtomicUsize::new(0);
static ENTRY_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Two free pages below 1 MiB, for starting the other cores; `free_memory`
/// leaves them out. 0 if there are none.
static LOW_PAGE: AtomicUsize = AtomicUsize::new(0);

const CONVENTIONAL: u32 = 7;

fn map_entries() -> impl Iterator<Item = &'static [u64]> {
    let entry_words = ENTRY_SIZE.load(Relaxed) / 8;
    let words = MAP_SIZE.load(Relaxed) / 8;
    // SAFETY: written only before boot services were left.
    let map = unsafe { &*MEMORY_MAP.get() };
    map[..words].chunks_exact(entry_words)
}

/// Picks and reserves the two low pages, from memory nothing else uses.
pub fn reserve_low_page() -> Option<usize> {
    for entry in map_entries() {
        // Type, physical start, virtual start, page count, attributes.
        let (start, end) = (
            entry[1] as usize,
            entry[1] as usize + entry[3] as usize * 4096,
        );
        let page = start.max(4096);
        if entry[0] as u32 == CONVENTIONAL && page + 2 * 4096 <= end.min(1 << 20) {
            LOW_PAGE.store(page, Relaxed);
            return Some(page);
        }
    }
    None
}

const BOOT_SERVICES_CODE: u32 = 3;
const BOOT_SERVICES_DATA: u32 = 4;

/// Passes each range of RAM the kernel may use, by physical address, to `f`.
pub fn free_ram(mut f: impl FnMut(usize, usize)) {
    for entry in map_entries() {
        if matches!(
            entry[0] as u32,
            BOOT_SERVICES_CODE | BOOT_SERVICES_DATA | CONVENTIONAL
        ) {
            f(
                entry[1] as usize,
                entry[1] as usize + entry[3] as usize * 4096,
            );
        }
    }
}

/// Every range the firmware's memory map calls RAM of any kind, as base and
/// bytes (`pci::ram_like`). With `cached_reserved`, a reserved range that can
/// be cached write-back counts too: for a function's BARs, which a device
/// names. What the firmware's own tables name (an I/O APIC, an IOMMU unit, the
/// configuration window) is judged without it, as a window that is listed as
/// reserved is where firmware puts such registers.
pub fn ram_spans(cached_reserved: bool) -> impl Iterator<Item = (u64, u64)> {
    map_entries()
        .filter(move |entry| pci::ram_like(entry[0] as u32, if cached_reserved { entry[4] } else { 0 }))
        .map(|entry| (entry[1], entry[3].saturating_mul(4096)))
}

/// Registers or a window that firmware's tables name (`base`, `bytes`): why
/// it cannot be, if it lies on RAM (as `ram_spans(false)` has it) or on the
/// interrupt window (`0xfee0_0000` up to 1 MiB). Whoever is refused counts the
/// device as not there.
pub fn firmware_window(base: u64, bytes: u64) -> Result<(), pci::Refusal> {
    pci::judge((base, bytes), ram_spans(false), [(0xfee0_0000, 0x10_0000)], [])
}

/// Calls `f` with the kind, base, bytes and attributes of each range the map
/// calls reserved (0) or memory-mapped I/O (11, 12): where a device's window
/// may be listed. For the boot log, so that a refusal is plain to read.
pub fn windows(mut f: impl FnMut(u32, u64, u64, u64)) {
    for entry in map_entries().filter(|entry| matches!(entry[0] as u32, 0 | 11 | 12)) {
        f(entry[0] as u32, entry[1], entry[3].saturating_mul(4096), entry[4]);
    }
}

/// Whether the range is clear of RAM of every kind the map lists (and only
/// that): for an address the processor itself names.
pub fn not_ram(base: u64, bytes: u64) -> bool {
    pci::judge((base, bytes), ram_spans(false), [], []).is_ok()
}

/// Whether every range the firmware's runtime services use lies below `limit`.
#[cfg(any(feature = "bench", feature = "nvme-report", feature = "storage-bench", feature = "usb-report"))]
pub fn runtime_below(limit: u64) -> bool {
    const RUNTIME: u64 = 1 << 63;
    map_entries()
        .filter(|entry| entry[4] & RUNTIME != 0)
        .all(|entry| entry[1].saturating_add(entry[3].saturating_mul(4096)) <= limit)
}

/// Passes free RAM to `add`, leaving out the kernel pool and bitmaps and the
/// low pages kept for starting other cores.
pub fn free_memory(add: fn(usize, usize)) {
    let low = LOW_PAGE.load(Relaxed);
    let taken = crate::frames::reservation();
    free_ram(|start, end| {
        if low != 0 && (start..end).contains(&low) {
            taken.without(start, low, add);
            taken.without(low + 2 * 4096, end, add);
        } else if start < end {
            taken.without(start, end, add);
        }
    });
}

/// Whether `at` is in core 0's stack.
#[cfg(feature = "usb-report")]
pub fn on_boot_stack(at: usize) -> bool {
    // SAFETY: only the address is taken.
    let memory = unsafe { (&raw const (*STACK.get()).memory) as usize };
    (memory..=memory + STACK_SIZE).contains(&at)
}

pub fn guard_page() -> usize {
    // SAFETY: only the address is taken.
    unsafe { (&raw const (*STACK.get()).guard) as usize }
}

/// # Safety
/// `services` must be the firmware's live boot services table.
unsafe fn find_screen(services: *mut BootServices) {
    let mut protocol: *mut c_void = core::ptr::null_mut();
    // SAFETY: the caller's table is valid and the arguments match the service.
    unsafe {
        let status =
            ((*services).locate_protocol)(&GRAPHICS_OUTPUT, core::ptr::null_mut(), &mut protocol);
        if status != 0 || protocol.is_null() {
            return;
        }
        let mode = &*(*protocol.cast::<GraphicsOutput>()).mode;
        let info = &*mode.info;
        if info.pixel_format < PIXEL_BLT_ONLY {
            // Red first, blue first, or whatever the masks say.
            let layout = match info.pixel_format {
                0 => font::Layout::Rgb,
                1 => font::Layout::Bgr,
                _ => match info.pixel_masks {
                    [0xff, 0xff00, 0x00ff_0000, _] => font::Layout::Rgb,
                    [0x00ff_0000, 0xff00, 0xff, _] => font::Layout::Bgr,
                    _ => font::Layout::Mono,
                },
            };
            screen::init(
                mode.framebuffer as *mut u32,
                info.width as usize,
                info.height as usize,
                info.pixels_per_line as usize,
                layout,
            );
        }
    }
}

/// # Safety
/// `image` and `services` must be the ones the firmware passed in.
unsafe fn exit_boot_services(image: *mut c_void, services: *mut BootServices) {
    // The map can change between reading it and exiting, so try more than once.
    for _ in 0..4 {
        let mut size = size_of::<[u64; 8192]>();
        let (mut key, mut entry_size, mut version) = (0, 0, 0);
        // SAFETY: the buffer is ours, `size` bytes long, and only one core runs.
        unsafe {
            let status = ((*services).get_memory_map)(
                &mut size,
                MEMORY_MAP.get().cast(),
                &mut key,
                &mut entry_size,
                &mut version,
            );
            if status == 0 && ((*services).exit_boot_services)(image, key) == 0 {
                MAP_SIZE.store(size, Relaxed);
                ENTRY_SIZE.store(entry_size, Relaxed);
                return;
            }
        }
    }
    panic!("could not leave UEFI boot services");
}

#[unsafe(no_mangle)]
#[cfg_attr(feature = "hw-report", allow(unreachable_code))]
extern "efiapi" fn efi_main(image: *mut c_void, table: *mut SystemTable) -> Status {
    serial::init();
    // SAFETY: the firmware passes a valid image handle and system table.
    unsafe {
        let services = (*table).boot_services;
        ((*services).set_watchdog_timer)(0, 0, 0, core::ptr::null());
        find_rsdp(table);
        find_screen(services);
        // The hardware report build does this and nothing else: the firmware
        // keeps the machine (docs/design-nvme.md section 7).
        #[cfg(feature = "hw-report")]
        super::hwreport::run(image, services);
        // Random bytes and the time, which only boot services give
        // (docs/entropy-and-time.md).
        super::firmware::collect(services, (*table).runtime_services.cast());
        // The boot options: a file only the firmware's file system gives, which
        // is left alone if the firmware checks signatures.
        let state = super::firmware::secure_boot((*table).runtime_services.cast());
        super::options::collect(image, services, state);
        // A report the last boot left for this one to put on the stick.
        #[cfg(feature = "bench")]
        super::laptop::at_boot(image, services, (*table).runtime_services);
        // The same for the NVMe report; and it does not run at all from a
        // disk that is not a USB stick.
        #[cfg(any(feature = "nvme-report", feature = "usb-report"))]
        super::nvmereport::at_boot(image, services, (*table).runtime_services);
        // The storage bench: a report the last run left is put on the stick.
        #[cfg(feature = "storage-bench")]
        super::benchreport::at_boot(image, services, (*table).runtime_services);
        exit_boot_services(image, services);
    }
    // SAFETY: the firmware no longer runs the machine. Interrupts stay off, and
    // the new stack is unused and 16-byte aligned before the call.
    unsafe {
        asm!(
            "cli",
            "mov rsp, {top}",
            "call {start}",
            top = in(reg) STACK.get().add(1),
            start = sym start,
            options(noreturn),
        );
    }
}

extern "sysv64" fn start() -> ! {
    exception::init(0);
    screen::keep_off_ram();
    screen::clear();
    paging::init(moved)
}

/// Where `start` goes on once the kernel has moved up.
extern "sysv64" fn moved() -> ! {
    acpi::moved();
    exception::init(0);
    screen::move_up(super::DIRECT);
    paging::finish_move();
    crate::kmain::kmain()
}
