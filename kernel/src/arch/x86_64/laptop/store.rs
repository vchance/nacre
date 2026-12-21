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
//! The firmware's variables are `varstore`'s.

use core::ffi::c_void;
use core::fmt::Write;

use crate::arch::x86_64::efi::BootServices;
use crate::arch::x86_64::{screen, usbfile, varstore};
use crate::arch::Console;
use crate::raw_cell::RawCell;

use super::{LENGTH, MAGIC, RECORDS, REVISION, SIZE, report};

pub use varstore::restart;

const PREFIX: &[u8] = b"NacreBench";
const CHUNKS: usize = (SIZE * 4).div_ceil(varstore::CHUNK);

/// A report read back from the variables.
static LOADED: RawCell<[u32; SIZE]> = RawCell::new([0; SIZE]);

fn bytes(words: &[u32]) -> &[u8] {
    // SAFETY: the same memory, as bytes.
    unsafe { core::slice::from_raw_parts(words.as_ptr().cast(), words.len() * 4) }
}

fn bytes_mut(words: &mut [u32]) -> &mut [u8] {
    // SAFETY: the same memory, as bytes; any bytes are words.
    unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), words.len() * 4) }
}

/// Removes every variable of this module's, the head first.
fn forget() {
    varstore::forget(PREFIX, CHUNKS);
}

/// The report the variables hold, if a whole one.
fn load() -> Option<&'static [u32]> {
    // SAFETY: one core; no other reference is kept.
    let loaded = unsafe { &mut *LOADED.get() };
    let length = varstore::load(PREFIX, MAGIC, bytes_mut(loaded), RECORDS * 4)?;
    if length % 4 != 0 {
        return None;
    }
    let words = &loaded[..length / 4];
    (words[0] == MAGIC && words[LENGTH] as usize == words.len()).then_some(words)
}

/// Puts `report` in the variables, and reads it back.
pub fn save(report: &[u32]) -> Result<(), &'static str> {
    // SAFETY: one core; no other reference is kept.
    let loaded = unsafe { &mut *LOADED.get() };
    varstore::save(PREFIX, MAGIC, bytes(report), CHUNKS, bytes_mut(loaded))
}

/// The file's text.
static FILE: RawCell<[u8; 48 * 1024]> = RawCell::new([0; 48 * 1024]);

/// From the entry point, before boot services end: if the last boot left a
/// report, writes it to the stick and stops here. Otherwise returns, and the
/// kernel goes on to measure.
///
/// # Safety
/// `image`, `services` and `table` must be the firmware's, with boot services
/// live.
pub(in crate::arch::x86_64) unsafe fn at_boot<T>(image: *mut c_void, services: *mut BootServices, table: *mut T) {
    varstore::use_runtime(table as usize);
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
    let written = unsafe { usbfile::write_file(image, services, b"BENCH-", revision, &file[..length], &mut path) };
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
