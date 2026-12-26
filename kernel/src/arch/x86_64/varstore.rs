//! The firmware's variables, for the sticks that carry a report from one boot
//! to the next (`laptop::store` for the measuring build, `nvmereport` for the
//! NVMe report): `SetVariable` and `GetVariable` by their physical addresses
//! after boot services have ended, in chunks, under a name of the caller's.
//!
//! The runtime services are used by their physical addresses, under tables
//! that map, beside the kernel's upper half, the low 4 GiB and whatever holds
//! the buffers they are handed, which on a machine with more memory than that
//! is above it. `SetVirtualAddressMap` is never called.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use super::efi::{self, Guid, Status, TableHeader};
use super::{DIRECT, paging};
use crate::arch::halt;
use crate::raw_cell::RawCell;

/// The firmware's runtime services table, physical.
static RUNTIME: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct Runtime {
    header: TableHeader,
    unused: [usize; 6],
    get_variable: unsafe extern "efiapi" fn(
        *const u16,
        *const Guid,
        *mut u32,
        *mut usize,
        *mut u8,
    ) -> Status,
    get_next_variable_name: usize,
    set_variable:
        unsafe extern "efiapi" fn(*const u16, *const Guid, u32, usize, *const u8) -> Status,
    get_next_high_monotonic_count: usize,
    reset_system: unsafe extern "efiapi" fn(u32, Status, usize, *const u8) -> !,
    update_capsule: usize,
    query_capsule_capabilities: usize,
    query_variable_info: unsafe extern "efiapi" fn(u32, *mut u64, *mut u64, *mut u64) -> Status,
}

/// Non-volatile, and reachable with and without boot services.
const ATTRIBUTES: u32 = 0b111;
const VENDOR: Guid = Guid(0x6a1c_2e5b, 0x3f0d, 0x4b8e, [0x9c, 0x57, 0x1d, 0x2a, 0x7e, 0x4f, 0x90, 0xb3]);
pub const CHUNK: usize = 1024;
/// Kept free in the variable store beyond twice the report: a store filled up
/// has stopped some machines from booting.
pub const SPARE: u64 = 64 * 1024;

/// What the firmware is given: in the image, so that it has a physical
/// address.
struct Scratch {
    name: [u16; 16],
    vendor: Guid,
    size: usize,
    attributes: u32,
    info: [u64; 3],
    chunk: [u8; CHUNK],
}

static SCRATCH: RawCell<Scratch> = RawCell::new(Scratch {
    name: [0; 16],
    vendor: VENDOR,
    size: 0,
    attributes: 0,
    info: [0; 3],
    chunk: [0; CHUNK],
});
#[repr(C, align(4096))]
struct Table([u64; 512]);

/// A root, a level below it, and 2 MiB pages for the low 4 GiB, then for the
/// one or two gigabytes `SCRATCH` is in.
static IDENTITY: RawCell<[Table; 8]> = RawCell::new([const { Table([0; 512]) }; 8]);

/// The physical address of something in the image, before or after the kernel
/// has moved up.
fn physical<T>(at: *const T) -> usize {
    let at = at as usize;
    if at >= DIRECT { at - DIRECT } else { at }
}

/// A call into the firmware is under way, past the kernel's move.
static IN_FIRMWARE: AtomicBool = AtomicBool::new(false);

/// Whether one is: a panic then is the firmware's, and it is not called again.
#[cfg(feature = "usb-report")]
pub fn in_firmware() -> bool {
    IN_FIRMWARE.load(Relaxed)
}

/// Runs `f` with the runtime services table, where the firmware's code and
/// data are at their own addresses. One caller at a time.
fn runtime<R>(f: impl FnOnce(*const Runtime) -> R) -> R {
    let table = RUNTIME.load(Relaxed) as *const Runtime;
    let here: usize;
    // SAFETY: reads an address of this code.
    unsafe { asm!("lea {}, [rip]", out(reg) here, options(nomem, nostack)) };
    // Before the kernel has moved, the firmware's own tables are loaded.
    if here < DIRECT {
        return f(table);
    }
    // SAFETY: one caller at a time, and they are not loaded here.
    let tables = unsafe { &mut *IDENTITY.get() };
    let at: [usize; 8] = core::array::from_fn(|n| physical(&tables[n]));
    // SAFETY: the kernel's root, a page the linear layout maps.
    let kernel = unsafe { &*((DIRECT + paging::kernel_root()) as *const [u64; 512]) };
    tables[0].0[256..].copy_from_slice(&kernel[256..]);
    tables[0].0[0] = at[1] as u64 | 0b11;
    // Everything the firmware is given a pointer to is in `SCRATCH`, and the
    // image may have been loaded anywhere.
    let scratch = physical(SCRATCH.get());
    let ends = [scratch, scratch + size_of::<Scratch>() - 1].map(|at| at >> 30);
    for (n, gib) in (0..4).chain(ends).enumerate() {
        // One level below the root reaches 512 GiB.
        assert!(gib < 512, "the image is above 512 GiB");
        tables[1].0[gib] = at[2 + n] as u64 | 0b11;
        for (m, entry) in tables[2 + n].0.iter_mut().enumerate() {
            // Present, writable, 2 MiB; the memory type registers keep
            // devices and flash uncached. A gigabyte named twice gets the
            // same pages from either table.
            *entry = ((gib << 30) + (m << 21)) as u64 | 0x83;
        }
    }
    let old: usize;
    let flags: usize;
    // SAFETY: the flags, and interrupts off while the firmware's tables are in.
    unsafe { asm!("pushfq", "pop {}", "cli", out(reg) flags) };
    // SAFETY: the new root maps the kernel as the old one does. The firmware's
    // code may use SIMD registers, which hold nothing wanted: they are made
    // usable and put in their reset state.
    unsafe {
        static MXCSR: u32 = 0x1f80;
        asm!("mov {}, cr3", out(reg) old, options(nomem, nostack));
        asm!("mov cr3, {}", in(reg) at[0], options(nostack));
        asm!("clts", "fninit", "ldmxcsr [{}]", in(reg) &MXCSR, options(nostack));
    }
    IN_FIRMWARE.store(true, Relaxed);
    let result = f(table);
    IN_FIRMWARE.store(false, Relaxed);
    // SAFETY: as before.
    unsafe { asm!("mov cr3, {}", in(reg) old, options(nostack)) };
    // SAFETY: the flags as they were: the firmware may have changed IF or DF.
    unsafe { asm!("push {}", "popfq", in(reg) flags) };
    // The firmware may have used the floating-point registers, which hold a
    // program's state between its runs.
    #[cfg(feature = "usb-report")]
    super::user::forget_fpu();
    result
}


/// Writes `<prefix><n>` (`n` as a letter), or `<prefix>` for the head, to `name`.
fn name(name: &mut [u16; 16], prefix: &[u8], n: Option<usize>) {
    *name = [0; 16];
    let mut at = 0;
    for byte in prefix {
        name[at] = u16::from(*byte);
        at += 1;
    }
    if let Some(n) = n {
        name[at] = u16::from(b'A') + n as u16;
    }
}

/// `SetVariable`: `data` empty deletes.
fn set(prefix: &[u8], n: Option<usize>, data: &[u8]) -> Status {
    // SAFETY: one core; `SCRATCH` is this module's.
    let scratch = unsafe { &mut *SCRATCH.get() };
    name(&mut scratch.name, prefix, n);
    let length = data.len().min(CHUNK);
    scratch.chunk[..length].copy_from_slice(&data[..length]);
    runtime(|table| {
        // SAFETY: the firmware's table, and pointers into the image that hold
        // what the lengths say.
        unsafe {
            ((*table).set_variable)(
                physical(&scratch.name) as *const u16,
                physical(&scratch.vendor) as *const Guid,
                if length == 0 { 0 } else { ATTRIBUTES },
                length,
                physical(&scratch.chunk) as *const u8,
            )
        }
    })
}

/// `GetVariable` into `into`: how many bytes there were, if they fit.
pub fn get(prefix: &[u8], n: Option<usize>, into: &mut [u8]) -> Option<usize> {
    // SAFETY: as in `set`.
    let scratch = unsafe { &mut *SCRATCH.get() };
    name(&mut scratch.name, prefix, n);
    scratch.size = CHUNK;
    let status = runtime(|table| {
        // SAFETY: as in `set`; the buffer holds `size` bytes.
        unsafe {
            ((*table).get_variable)(
                physical(&scratch.name) as *const u16,
                physical(&scratch.vendor) as *const Guid,
                physical(&scratch.attributes) as *mut u32,
                physical(&scratch.size) as *mut usize,
                physical(&scratch.chunk) as *mut u8,
            )
        }
    });
    // SAFETY: the firmware wrote it through another address.
    let size = unsafe { core::ptr::read_volatile(&scratch.size) };
    if status != 0 || size > into.len().min(CHUNK) {
        return None;
    }
    into[..size].copy_from_slice(&scratch.chunk[..size]);
    Some(size)
}

/// One variable of `prefix`, the `n`-th, set to `data` (empty: removed).
/// Whether the firmware took it.
#[cfg(feature = "usb-report")]
pub fn put(prefix: &[u8], n: usize, data: &[u8]) -> bool {
    set(prefix, Some(n), data) == 0
}

pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |mut crc, &byte| {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = crc >> 1 ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
        crc
    })
}

/// Tells this module where the firmware's runtime services table is.
pub fn use_runtime(table: usize) {
    RUNTIME.store(table, Relaxed);
}

/// Removes every variable of `prefix`, the head first.
pub fn forget(prefix: &[u8], chunks: usize) {
    set(prefix, None, &[]);
    for n in 0..chunks {
        set(prefix, Some(n), &[]);
    }
}

/// The report `prefix` holds, if a whole one that starts with `magic` and is
/// between `least` and `into.len()` bytes: read into `into`, and how long.
pub fn load(prefix: &[u8], magic: u32, into: &mut [u8], least: usize) -> Option<usize> {
    let mut head = [0u8; 16];
    if get(prefix, None, &mut head)? != 16 {
        return None;
    }
    let word = |n: usize| u32::from_le_bytes([head[n], head[n + 1], head[n + 2], head[n + 3]]);
    let (length, crc) = (word(4) as usize, word(8));
    if word(0) != magic || length > into.len() || length < least {
        return None;
    }
    let into = &mut into[..length];
    for (n, chunk) in into.chunks_mut(CHUNK).enumerate() {
        if get(prefix, Some(n), chunk)? != chunk.len() {
            return None;
        }
    }
    (crc32(into) == crc).then_some(length)
}

/// Puts `data` in the variables of `prefix`, in as many as `chunks` allows,
/// and reads it back through `scratch`, which must hold as much.
pub fn save(prefix: &[u8], magic: u32, data: &[u8], chunks: usize, scratch: &mut [u8]) -> Result<(), &'static str> {
    if RUNTIME.load(Relaxed) == 0 || !efi::runtime_below(1 << 32) {
        return Err("no runtime services below 4 GiB");
    }
    if data.len().div_ceil(CHUNK) > chunks || data.len() > scratch.len() {
        return Err("the report does not fit the variables it may use");
    }
    forget(prefix, chunks);
    let Some((remaining, largest)) = space() else {
        return Err("the firmware does not say how much variable storage is free");
    };
    if remaining < data.len() as u64 * 2 + SPARE || largest < CHUNK as u64 {
        return Err("too little free variable storage");
    }
    for (n, chunk) in data.chunks(CHUNK).enumerate() {
        if set(prefix, Some(n), chunk) != 0 {
            forget(prefix, chunks);
            return Err("SetVariable failed");
        }
    }
    let mut head = [0u8; 16];
    for (n, word) in [magic, data.len() as u32, crc32(data), 0].into_iter().enumerate() {
        head[n * 4..n * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    if set(prefix, None, &head) != 0 || load(prefix, magic, scratch, 0).map(|n| &scratch[..n]) != Some(data) {
        forget(prefix, chunks);
        return Err("the variables did not read back");
    }
    Ok(())
}

/// The variable storage's free bytes and the largest variable there is room
/// for, as the firmware says; `None` if it does not.
pub fn space() -> Option<(u64, u64)> {
    if RUNTIME.load(Relaxed) == 0 || !efi::runtime_below(1 << 32) {
        return None;
    }
    // SAFETY: as in `set`.
    let scratch_info = unsafe { &mut *SCRATCH.get() };
    let status = runtime(|table| {
        // SAFETY: the firmware's table and three words of the image.
        unsafe {
            let info = physical(&scratch_info.info) as *mut u64;
            ((*table).query_variable_info)(ATTRIBUTES, info, info.wrapping_add(1), info.wrapping_add(2))
        }
    });
    // SAFETY: the firmware wrote it through another address.
    let [_, remaining, largest] = unsafe { core::ptr::read_volatile(&scratch_info.info) };
    (status == 0).then_some((remaining, largest))
}

/// A cold reset through the firmware.
pub fn restart() -> ! {
    if RUNTIME.load(Relaxed) != 0 {
        runtime(|table| {
            // SAFETY: the firmware's table; nothing runs that is to be kept.
            unsafe { ((*table).reset_system)(0, 0, 0, core::ptr::null()) }
        });
    }
    halt()
}

/// The firmware's own variables: `BootCurrent`, `BootNext` and the `Boot####`
/// options (`EFI_GLOBAL_VARIABLE`).
#[cfg(feature = "storage-bench")]
const GLOBAL: Guid = Guid(0x8be4_df61, 0x93ca, 0x11d2, [0xaa, 0x0d, 0x00, 0xe0, 0x98, 0x03, 0x2b, 0x8c]);
#[cfg(feature = "storage-bench")]
const BUFFER_TOO_SMALL: Status = 1 << 63 | 5;
#[cfg(feature = "storage-bench")]
const NOT_FOUND: Status = 1 << 63 | 14;

/// `GetVariable` of a variable of the firmware's, by name: the status, and
/// the bytes read into `into` if they fit.
#[cfg(feature = "storage-bench")]
fn global_get(variable: &str, into: &mut [u8]) -> (Status, usize) {
    // SAFETY: as in `set`.
    let scratch = unsafe { &mut *SCRATCH.get() };
    scratch.name = [0; 16];
    for (to, from) in scratch.name.iter_mut().zip(variable.bytes().take(15)) {
        *to = u16::from(from);
    }
    scratch.vendor = GLOBAL;
    scratch.size = CHUNK;
    let status = runtime(|table| {
        // SAFETY: as in `get`.
        unsafe {
            ((*table).get_variable)(
                physical(&scratch.name) as *const u16,
                physical(&scratch.vendor) as *const Guid,
                physical(&scratch.attributes) as *mut u32,
                physical(&scratch.size) as *mut usize,
                physical(&scratch.chunk) as *mut u8,
            )
        }
    });
    scratch.vendor = VENDOR;
    // SAFETY: the firmware wrote it through another address.
    let size = unsafe { core::ptr::read_volatile(&scratch.size) };
    if status == 0 && size <= into.len().min(CHUNK) {
        into[..size].copy_from_slice(&scratch.chunk[..size]);
    }
    (status, size)
}

/// `SetVariable` of a variable of the firmware's: `data` empty deletes it.
#[cfg(feature = "storage-bench")]
fn global_set(variable: &str, data: &[u8]) -> Status {
    // SAFETY: as in `set`.
    let scratch = unsafe { &mut *SCRATCH.get() };
    scratch.name = [0; 16];
    for (to, from) in scratch.name.iter_mut().zip(variable.bytes().take(15)) {
        *to = u16::from(from);
    }
    scratch.vendor = GLOBAL;
    let length = data.len().min(CHUNK);
    scratch.chunk[..length].copy_from_slice(&data[..length]);
    let status = runtime(|table| {
        // SAFETY: as in `set`.
        unsafe {
            ((*table).set_variable)(
                physical(&scratch.name) as *const u16,
                physical(&scratch.vendor) as *const Guid,
                if length == 0 { 0 } else { ATTRIBUTES },
                length,
                physical(&scratch.chunk) as *const u8,
            )
        }
    });
    scratch.vendor = VENDOR;
    status
}

/// Whether the firmware has a `BootNext`.
#[cfg(feature = "storage-bench")]
pub fn boot_next_present() -> bool {
    global_get("BootNext", &mut [0; 2]).0 != NOT_FOUND
}

/// Removes `BootNext`.
#[cfg(feature = "storage-bench")]
pub fn clear_boot_next() {
    global_set("BootNext", &[]);
}

/// Makes the next boot the one that is running now (`BootNext` set to
/// `BootCurrent`), so that a restart starts this stick again and not whatever
/// `BootOrder` names first. The firmware uses `BootNext` once. Fails, and sets
/// nothing, unless `BootCurrent` is there, its `Boot####` option exists and
/// `BootNext` reads back as it was set.
#[cfg(feature = "storage-bench")]
pub fn boot_next_is_current() -> Result<(), &'static str> {
    let mut current = [0u8; 2];
    let (status, size) = global_get("BootCurrent", &mut current);
    if status != 0 || size != 2 {
        return Err("the firmware does not say which boot option started this");
    }
    let number = u16::from_le_bytes(current);
    let mut option = *b"Boot0000";
    for (n, digit) in option[4..].iter_mut().enumerate() {
        *digit = b"0123456789ABCDEF"[usize::from(number >> (12 - 4 * n) & 15)];
    }
    let option = core::str::from_utf8(&option).unwrap_or("Boot0000");
    let (status, _) = global_get(option, &mut []);
    if status != 0 && status != BUFFER_TOO_SMALL {
        return Err("the boot option this was started from is not in the firmware's list");
    }
    if global_set("BootNext", &current) != 0 {
        return Err("BootNext cannot be set");
    }
    let mut back = [0u8; 2];
    if global_get("BootNext", &mut back) != (0, 2) || back != current {
        clear_boot_next();
        return Err("BootNext did not read back");
    }
    Ok(())
}
