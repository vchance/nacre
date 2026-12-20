//! Getting the report off a machine with no serial port and no USB storage
//! driver.
//!
//! When the measurements end, the report is put in the firmware's variables
//! with the runtime service `SetVariable`, in chunks, and the machine is
//! restarted. At the next boot of this kernel, while boot services still run,
//! the firmware's own file system writes it to a file, and the variables are
//! deleted.
//!
//! **Which disk.** The only file system asked for is that of the device the
//! firmware says this image was loaded from (`EFI_LOADED_IMAGE_PROTOCOL`), and
//! it is written only if that device's path goes through USB. No other handle
//! is looked up, so an internal disk is never written, even by a copy of this
//! kernel put on one.
//!
//! The runtime services are used by their physical addresses, under tables
//! that map, beside the kernel's upper half, the low 4 GiB and whatever holds
//! the buffers they are handed, which on a machine with more memory than that
//! is above it. `SetVirtualAddressMap` is never called.

use core::arch::asm;
use core::ffi::c_void;
use core::fmt::Write;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use crate::arch::x86_64::efi::{self, BootServices, Guid, Status, TableHeader};
use crate::arch::x86_64::{DIRECT, paging, screen};
use crate::arch::{Console, halt};
use crate::raw_cell::RawCell;

use super::{LENGTH, MAGIC, RECORDS, REVISION, SIZE, report};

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
const CHUNK: usize = 1024;
const CHUNKS: usize = (SIZE * 4).div_ceil(CHUNK);
/// Kept free in the variable store beyond twice the report: a store filled up
/// has stopped some machines from booting.
const SPARE: u64 = 64 * 1024;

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
/// A report read back from the variables.
static LOADED: RawCell<[u32; SIZE]> = RawCell::new([0; SIZE]);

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

/// Runs `f` with the runtime services table, where the firmware's code and
/// data are at their own addresses.
fn runtime<R>(f: impl FnOnce(*const Runtime) -> R) -> R {
    let table = RUNTIME.load(Relaxed) as *const Runtime;
    let here: usize;
    // SAFETY: reads an address of this code.
    unsafe { asm!("lea {}, [rip]", out(reg) here, options(nomem, nostack)) };
    // Before the kernel has moved, the firmware's own tables are loaded.
    if here < DIRECT {
        return f(table);
    }
    // SAFETY: one core uses these (`finish`), and they are not loaded here.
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
    // SAFETY: the new root maps the kernel as the old one does. The firmware's
    // code may use SIMD registers, which hold nothing wanted: they are made
    // usable and put in their reset state.
    unsafe {
        static MXCSR: u32 = 0x1f80;
        asm!("mov {}, cr3", out(reg) old, options(nomem, nostack));
        asm!("mov cr3, {}", in(reg) at[0], options(nostack));
        asm!("clts", "fninit", "ldmxcsr [{}]", in(reg) &MXCSR, options(nostack));
    }
    let result = f(table);
    // SAFETY: as before.
    unsafe { asm!("mov cr3, {}", in(reg) old, options(nostack)) };
    result
}

/// Writes `NacreBench<n>`, or `NacreBench` for the head, to `name`.
fn name(name: &mut [u16; 16], n: Option<usize>) {
    *name = [0; 16];
    let mut at = 0;
    for byte in b"NacreBench" {
        name[at] = u16::from(*byte);
        at += 1;
    }
    if let Some(n) = n {
        name[at] = u16::from(b'A') + n as u16;
    }
}

/// `SetVariable`: `data` empty deletes.
fn set(n: Option<usize>, data: &[u8]) -> Status {
    // SAFETY: one core; `SCRATCH` is this module's.
    let scratch = unsafe { &mut *SCRATCH.get() };
    name(&mut scratch.name, n);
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
fn get(n: Option<usize>, into: &mut [u8]) -> Option<usize> {
    // SAFETY: as in `set`.
    let scratch = unsafe { &mut *SCRATCH.get() };
    name(&mut scratch.name, n);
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

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |mut crc, &byte| {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = crc >> 1 ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
        crc
    })
}

fn bytes(words: &[u32]) -> &[u8] {
    // SAFETY: the same memory, as bytes.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), words.len() * 4) }
}

/// Removes every variable of this module's, the head first.
fn forget() {
    set(None, &[]);
    for n in 0..CHUNKS {
        set(Some(n), &[]);
    }
}

/// The report the variables hold, if a whole one.
fn load() -> Option<&'static [u32]> {
    let mut head = [0u8; 16];
    if get(None, &mut head)? != 16 {
        return None;
    }
    let word = |n: usize| u32::from_le_bytes([head[n], head[n + 1], head[n + 2], head[n + 3]]);
    let (length, crc) = (word(4) as usize, word(8));
    if word(0) != MAGIC || length > SIZE * 4 || length < RECORDS * 4 || length % 4 != 0 {
        return None;
    }
    // SAFETY: one core; no other reference is kept.
    let loaded = unsafe { &mut *LOADED.get() };
    // SAFETY: the words as bytes.
    let into = unsafe { core::slice::from_raw_parts_mut(loaded.as_mut_ptr().cast::<u8>(), length) };
    for (n, chunk) in into.chunks_mut(CHUNK).enumerate() {
        if get(Some(n), chunk)? != chunk.len() {
            return None;
        }
    }
    let words = &loaded[..length / 4];
    (crc32(bytes(words)) == crc && words[0] == MAGIC && words[LENGTH] as usize == words.len())
        .then_some(words)
}

/// Puts `report` in the variables, and reads it back.
pub fn save(report: &[u32]) -> Result<(), &'static str> {
    if RUNTIME.load(Relaxed) == 0 || !efi::runtime_below(1 << 32) {
        return Err("no runtime services below 4 GiB");
    }
    forget();
    let data = bytes(report);
    // SAFETY: as in `set`.
    let scratch = unsafe { &mut *SCRATCH.get() };
    let status = runtime(|table| {
        // SAFETY: the firmware's table and three words of the image.
        unsafe {
            let info = physical(&scratch.info) as *mut u64;
            ((*table).query_variable_info)(ATTRIBUTES, info, info.wrapping_add(1), info.wrapping_add(2))
        }
    });
    // SAFETY: the firmware wrote it through another address.
    let [_, remaining, largest] = unsafe { core::ptr::read_volatile(&scratch.info) };
    if status != 0 {
        return Err("the firmware does not say how much variable storage is free");
    }
    if remaining < data.len() as u64 * 2 + SPARE || largest < CHUNK as u64 {
        return Err("too little free variable storage");
    }
    for (n, chunk) in data.chunks(CHUNK).enumerate() {
        if set(Some(n), chunk) != 0 {
            forget();
            return Err("SetVariable failed");
        }
    }
    let mut head = [0u8; 16];
    for (n, word) in [MAGIC, data.len() as u32, crc32(data), 0].into_iter().enumerate() {
        head[n * 4..n * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    if set(None, &head) != 0 || load() != Some(report) {
        forget();
        return Err("the variables did not read back");
    }
    Ok(())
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

const LOADED_IMAGE: Guid = Guid(0x5b1b_31a1, 0x9562, 0x11d2, [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
const DEVICE_PATH: Guid = Guid(0x0957_6e91, 0x6d3f, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);
const SIMPLE_FILE_SYSTEM: Guid = Guid(0x964e_5b22, 0x6459, 0x11d2, [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b]);

#[repr(C)]
struct LoadedImage {
    revision: u32,
    parent: *mut c_void,
    system_table: *mut c_void,
    device: *mut c_void,
}

#[repr(C)]
struct FileSystem {
    revision: u64,
    open_volume: unsafe extern "efiapi" fn(*mut FileSystem, *mut *mut File) -> Status,
}

#[repr(C)]
struct File {
    revision: u64,
    open: unsafe extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    close: unsafe extern "efiapi" fn(*mut File) -> Status,
    delete: usize,
    read: unsafe extern "efiapi" fn(*mut File, *mut usize, *mut u8) -> Status,
    write: unsafe extern "efiapi" fn(*mut File, *mut usize, *const u8) -> Status,
    get_position: usize,
    set_position: usize,
    get_info: usize,
    set_info: usize,
    flush: unsafe extern "efiapi" fn(*mut File) -> Status,
}

const NOT_FOUND: Status = 1 << 63 | 14;
const READ: u64 = 1;
const CREATE: u64 = 1 << 63 | 0b11;

/// The file's text.
static FILE: RawCell<[u8; 48 * 1024]> = RawCell::new([0; 48 * 1024]);
static BACK: RawCell<[u8; 48 * 1024]> = RawCell::new([0; 48 * 1024]);

/// Whether the device path of `device` has a USB node.
///
/// # Safety
/// `services` must be live and `device` a handle of the firmware's.
unsafe fn over_usb(services: *mut BootServices, device: *mut c_void) -> bool {
    // SAFETY: a device path is a list of nodes, each giving its length, ended
    // by one of type 0x7f (UEFI, "Device Path Protocol").
    unsafe {
        let mut path: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(device, &DEVICE_PATH, &mut path) != 0 || path.is_null() {
            return false;
        }
        let mut node = path.cast::<u8>().cast_const();
        for _ in 0..64 {
            let (kind, sub) = (node.read(), node.add(1).read());
            let length = usize::from(node.add(2).read()) | usize::from(node.add(3).read()) << 8;
            if kind == 0x7f || length < 4 {
                break;
            }
            // Messaging, USB.
            if kind == 3 && sub == 5 {
                return true;
            }
            node = node.add(length);
        }
        false
    }
}

/// Writes `text` to a new file `BENCH-<rev>.TXT` (or `-2`, `-3`, ...) in the
/// root of the volume the image was loaded from, and reads it back. Returns
/// the name's number.
///
/// # Safety
/// `image` and `services` must be the firmware's, with boot services live.
unsafe fn write_file(
    image: *mut c_void,
    services: *mut BootServices,
    revision: &str,
    text: &[u8],
    path: &mut [u16; 40],
) -> Result<(), &'static str> {
    // SAFETY: each call is made as the UEFI specification gives it, and each
    // pointer is used only after its call succeeded and gave one.
    unsafe {
        let mut loaded: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(image, &LOADED_IMAGE, &mut loaded) != 0 || loaded.is_null() {
            return Err("the firmware does not say where this was loaded from");
        }
        let device = (*loaded.cast::<LoadedImage>()).device;
        if device.is_null() || !over_usb(services, device) {
            return Err("this was not loaded from a USB device, and nothing else is written");
        }
        let mut system: *mut c_void = core::ptr::null_mut();
        if ((*services).handle_protocol)(device, &SIMPLE_FILE_SYSTEM, &mut system) != 0 || system.is_null() {
            return Err("no file system on the stick");
        }
        let system = system.cast::<FileSystem>();
        let mut root: *mut File = core::ptr::null_mut();
        if ((*system).open_volume)(system, &mut root) != 0 || root.is_null() {
            return Err("the stick's volume does not open");
        }
        for number in 1..=9u8 {
            *path = [0; 40];
            let suffix = [b'-', b'0' + number];
            let parts: [&[u8]; 4] = [
                b"BENCH-",
                revision.as_bytes(),
                if number == 1 { b"" } else { &suffix },
                b".TXT",
            ];
            for (to, from) in path.iter_mut().zip(parts.iter().copied().flatten()).take(39) {
                *to = u16::from(*from);
            }
            let mut file: *mut File = core::ptr::null_mut();
            let found = ((*root).open)(root, &mut file, path.as_ptr(), READ, 0);
            if found == 0 {
                ((*file).close)(file);
                continue;
            }
            if found != NOT_FOUND {
                return Err("the stick cannot be read");
            }
            if ((*root).open)(root, &mut file, path.as_ptr(), CREATE, 0) != 0 {
                return Err("the file cannot be made: is the stick write-protected or full?");
            }
            let mut size = text.len();
            let written = ((*file).write)(file, &mut size, text.as_ptr()) == 0 && size == text.len();
            let flushed = ((*file).flush)(file) == 0;
            ((*file).close)(file);
            if !written || !flushed {
                return Err("writing the file failed");
            }
            let back = &mut *BACK.get();
            let mut size = back.len();
            if ((*root).open)(root, &mut file, path.as_ptr(), READ, 0) != 0 {
                return Err("the file written does not open");
            }
            let read = ((*file).read)(file, &mut size, back.as_mut_ptr()) == 0;
            ((*file).close)(file);
            ((*root).close)(root);
            return if read && &back[..size] == text {
                Ok(())
            } else {
                Err("the file written does not read back")
            };
        }
        Err("there are nine files of this revision already")
    }
}

/// From the entry point, before boot services end: if the last boot left a
/// report, writes it to the stick and stops here. Otherwise returns, and the
/// kernel goes on to measure.
///
/// # Safety
/// `image`, `services` and `table` must be the firmware's, with boot services
/// live.
pub(in crate::arch::x86_64) unsafe fn at_boot<T>(image: *mut c_void, services: *mut BootServices, table: *mut T) {
    RUNTIME.store(table as usize, Relaxed);
    let Some(words) = load() else {
        return;
    };
    let mut revision = [0u8; 16];
    let revision = report::text(&words[REVISION..super::M4], &mut revision);
    let mut lines = report::Lines::new(true);
    report::write(&mut lines, words);
    // SAFETY: one core, and only here.
    let file = unsafe { &mut *FILE.get() };
    let mut length = 0;
    for byte in lines
        .lines()
        .flat_map(|line| line.iter().copied().chain([b'\r', b'\n']))
    {
        if length < file.len() {
            file[length] = byte;
            length += 1;
        }
    }
    screen::clear();
    let _ = writeln!(Console, "results of revision {revision} are waiting: writing them to this stick");
    let mut path = [0u16; 40];
    // SAFETY: the caller's promise.
    let written = unsafe { write_file(image, services, revision, &file[..length], &mut path) };
    match written {
        Ok(()) => {
            forget();
            let _ = write!(Console, "written: ");
            for &unit in path.iter().take_while(|&&u| u != 0) {
                let _ = Console.write_char(unit as u8 as char);
            }
            let _ = writeln!(
                Console,
                " ({length} bytes), and removed from firmware memory.\n\
                 Hold the power button, then take the stick out. Booting it again measures again."
            );
            loop {
                // SAFETY: boot services are live.
                unsafe { ((*services).stall)(1_000_000) };
            }
        }
        Err(why) => {
            let _ = writeln!(
                Console,
                "NOT written: {why}.\nMeasuring again in 30 s; photograph the pages at the end."
            );
            // SAFETY: as above.
            unsafe { ((*services).stall)(30_000_000) };
        }
    }
}
