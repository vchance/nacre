//! The hardware report build (`docs/design-nvme.md` section 7,
//! `docs/laptop-measurements.md`): what a PC's PCI tree and `DMAR` table hold,
//! written to a file on the USB stick.
//!
//! It runs at the entry point with the firmware still in charge, and does not
//! return: boot services are not left, no IOMMU is taken over, no program is
//! started. It reads ACPI tables, configuration space and the remapping units'
//! capability registers. **It writes no configuration or device register**
//! (configuration space is reached through `ConfigRead` alone, so no BAR can be
//! sized), sends nothing to any storage device, and the one thing it writes is
//! a file on the stick (`usbfile`).

use core::ffi::c_void;
use core::fmt::{self, Write};

use iommu::dmar::{Dmar, UNITS};
use iommu::report::Input;
use iommu::vtd::Caps;
use nacre_core::dma::SPACES;
use pci::{Address, ConfigRead, Ecam};

use super::efi::BootServices;
use super::{acpi, screen, usbfile};
use crate::arch::Console;
use crate::raw_cell::RawCell;

#[cfg(any(feature = "shell", feature = "scale", feature = "block", feature = "net", feature = "net-service", feature = "usb-write"))]
compile_error!("hw-report is a build of its own: it starts no program");

const REV: &str = match option_env!("NACRE_REPORT_REV") {
    Some(rev) => rev,
    None => "unknown",
};

const FOUR_GIB: u64 = 1 << 32;

/// Configuration space, read only, where the firmware has it mapped.
struct Space(Ecam);

impl ConfigRead for Space {
    fn read(&self, at: Address, offset: u16) -> u32 {
        match self.0.offset(at, offset) {
            // SAFETY: inside the window `MCFG` names, which was checked to lie
            // below 4 GiB, where the firmware maps addresses to themselves;
            // dword aligned. A read of configuration space changes nothing.
            Some(o) => unsafe { ((self.0.base() + o) as usize as *const u32).read_volatile() },
            None => u32::MAX,
        }
    }
}

/// The capability registers of the unit at `base`.
fn caps(base: u64) -> Option<Caps> {
    base.checked_add(4096).filter(|&end| base != 0 && end <= FOUR_GIB)?;
    let base = base as usize;
    // SAFETY: the registers of a unit the firmware's table names, below
    // 4 GiB and mapped by the firmware to themselves: the version and the two
    // capability registers, which are only read.
    unsafe {
        Some(Caps {
            version: (base as *const u32).read_volatile(),
            capability: ((base + 8) as *const u64).read_volatile(),
            extended: ((base + 16) as *const u64).read_volatile(),
        })
    }
}

/// The text, with the line ends a Windows editor expects.
struct Text<'a> {
    bytes: &'a mut [u8],
    length: usize,
    cut: bool,
}

impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            let pair = [b'\r', b];
            let part = if b == b'\n' { &pair[..] } else { &pair[1..] };
            match self.bytes.get_mut(self.length..self.length + part.len()) {
                Some(to) if !self.cut => {
                    to.copy_from_slice(part);
                    self.length += part.len();
                }
                _ => self.cut = true,
            }
        }
        Ok(())
    }
}

static TEXT: RawCell<[u8; usbfile::MOST]> = RawCell::new([0; usbfile::MOST]);
static TABLE: RawCell<[u8; 8192]> = RawCell::new([0; 8192]);

fn compose(out: &mut Text<'_>) -> fmt::Result {
    writeln!(out, "nacre hardware report, revision {REV}")?;
    writeln!(out, "read with the firmware running: no device claimed, no register written, no command sent to a disk\n")?;
    // SAFETY: one core, boot services running, and only here.
    let table = unsafe { &mut *TABLE.get() };
    let ecam = acpi::copy_table(b"MCFG", table)
        .ok()
        .and_then(|length| {
            pci::mcfg(&table[..length])?.find(|e| {
                e.segment() == 0 && e.base().checked_add(e.size()).is_some_and(|end| end <= FOUR_GIB)
            })
        });
    let dmar = match acpi::copy_table(b"DMAR", table) {
        Ok(length) => Dmar::parse(&table[..length]).map_err(|_| true),
        Err(unreadable) => Err(unreadable),
    };
    let mut units = [None; UNITS];
    if let Ok(dmar) = &dmar {
        for (slot, unit) in units.iter_mut().zip(dmar.units()) {
            *slot = caps(unit.base);
        }
    }
    if let Some(e) = &ecam {
        // Said first, so that a machine that stops here shows where.
        let _ = writeln!(Console, "reading configuration space at {:#x}", e.base());
    }
    // The window is needed to read through, so a missing one is all ones.
    let space = Space(ecam.unwrap_or_else(|| Ecam::new(0, 0, 0, 0).expect("an empty window")));
    let input = Input {
        config: &space,
        ecam: ecam.as_ref(),
        dmar: dmar.as_ref().map_err(|&unreadable| unreadable),
        units,
        spaces: SPACES as u32,
        functions_kept: super::iommu::FUNCTIONS,
        bridges_kept: super::iommu::BRIDGES,
    };
    iommu::report::write(out, &input)
}

/// Lines on a screen before the next ones replace them, and how long they stay.
const PAGE_US: usize = 20_000_000;

/// Shows `text` a screenful at a time.
fn show(services: *mut BootServices, text: &str) {
    let (_, rows) = screen::cells();
    let each = rows.saturating_sub(4).max(10);
    let mut lines = text.lines().peekable();
    while lines.peek().is_some() {
        screen::clear();
        for line in lines.by_ref().take(each) {
            let _ = writeln!(Console, "{line}");
        }
        if lines.peek().is_some() {
            // SAFETY: the caller's services are live.
            unsafe { ((*services).stall)(PAGE_US) };
        }
    }
}

/// Writes the report to the stick and shows the summary; never returns.
///
/// # Safety
/// `image` and `services` must be the firmware's, with boot services live.
pub(super) unsafe fn run(image: *mut c_void, services: *mut BootServices) -> ! {
    // SAFETY: one core, and only here.
    let mut out = Text { bytes: unsafe { &mut *TEXT.get() }, length: 0, cut: false };
    screen::clear();
    let _ = writeln!(Console, "nacre hardware report {REV}: reading");
    let _ = compose(&mut out);
    let Text { bytes, length, cut } = out;
    let file = &bytes[..length];
    let mut path = [0u16; 40];
    // SAFETY: the caller's promise.
    let written = unsafe { usbfile::write_file(image, services, b"HWREPORT-", REV, file, &mut path) };
    let text = core::str::from_utf8(file).unwrap_or("?");
    let summary = text.split("== MCFG ==").next().unwrap_or(text);
    loop {
        match written {
            Ok(()) => {
                show(services, summary);
                let _ = write!(Console, "written: ");
                for &unit in path.iter().take_while(|&&u| u != 0) {
                    let _ = Console.write_char(unit as u8 as char);
                }
                let _ = writeln!(
                    Console,
                    " ({length} bytes{}). Hold the power button, then take the stick out.",
                    if cut { ", CUT SHORT" } else { "" }
                );
                loop {
                    // SAFETY: boot services are live.
                    unsafe { ((*services).stall)(1_000_000) };
                }
            }
            // Nothing else is written. All of it on the screen, again and
            // again, to photograph.
            Err(why) => {
                show(services, text);
                let _ = writeln!(Console, "NOT written: {why}. Photograph every page; they repeat.");
                // SAFETY: as above.
                unsafe { ((*services).stall)(PAGE_US) };
            }
        }
    }
}
