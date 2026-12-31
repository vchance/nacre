//! The I/O APICs, which turn device interrupt lines into vectors on a core's
//! local APIC. A line is a global system interrupt, and its vector is `VECTOR`
//! plus it. Each starts masked, with the trigger and polarity of an ISA line
//! or of a PCI one, as ACPI's overrides say. Lines are masked at the I/O APIC
//! while their driver deals with them.
//!
//! An edge that arrives while a line is masked is lost, which is why
//! `INTERRUPT_ACK` asks a driver to look at its device once more afterwards
//! (`docs/devices.md`).

use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};

use nacre_core::sync::SpinLock;

use core::fmt::Write;

use super::{Console, DIRECT, acpi, timer};

pub const VECTOR: u64 = 0x30;
/// Lines that have a vector.
pub const LINES: usize = 192;
const APICS: usize = 4;
const OVERRIDES: usize = 16;

/// Each I/O APIC's registers, as the kernel sees them (0: none), its first
/// line and how many it has.
static BASE: [AtomicUsize; APICS] = [const { AtomicUsize::new(0) }; APICS];
static FIRST: [AtomicU32; APICS] = [const { AtomicU32::new(0) }; APICS];
static COUNT: [AtomicU32; APICS] = [const { AtomicU32::new(0) }; APICS];
/// Each one's ID, and whether its entries are in the remappable format: the
/// vector and the core of a line are then in the IOMMU's interrupt table
/// (`iommu::route`), at the index the line's number.
static ID: [AtomicU32; APICS] = [const { AtomicU32::new(0) }; APICS];
static REMAPPED: [AtomicBool; APICS] = [const { AtomicBool::new(false) }; APICS];
/// Per ISA interrupt request: the line it arrives as, plus one.
static ISA: [AtomicU32; OVERRIDES] = [const { AtomicU32::new(0) }; OVERRIDES];

/// The registers are read and written through an index and a data window, so
/// one core at a time. A leaf lock, taken only with interrupts masked.
static REGISTERS: SpinLock<()> = SpinLock::new(());

const MASKED: u32 = 1 << 16;
const ACTIVE_LOW: u32 = 1 << 13;
const LEVEL: u32 = 1 << 15;

fn access(base: usize, register: u32, value: Option<u32>) -> u32 {
    let select = base as *mut u32;
    let window = (base + 0x10) as *mut u32;
    // SAFETY: an I/O APIC's two registers, which the kernel maps below 4 GiB;
    // `REGISTERS` keeps the pair of accesses together.
    unsafe {
        select.write_volatile(register);
        match value {
            Some(value) => {
                window.write_volatile(value);
                value
            }
            None => window.read_volatile(),
        }
    }
}

/// The I/O APIC and pin of `line`.
fn pin(line: u32) -> Option<(usize, u32)> {
    controller_of(line).map(|(_, base, pin)| (base, pin))
}

/// The number of the I/O APIC of `line`, its registers, and the pin.
fn controller_of(line: u32) -> Option<(usize, usize, u32)> {
    if line as usize >= LINES {
        return None;
    }
    (0..APICS).find_map(|i| {
        let base = BASE[i].load(Relaxed);
        let pin = line.checked_sub(FIRST[i].load(Relaxed))?;
        (base != 0 && pin < COUNT[i].load(Relaxed)).then_some((i, base, pin))
    })
}

/// I/O APIC number `i`, if there is one: its ID, its first line and how
/// many lines it has.
pub fn controller(i: usize) -> Option<(u8, u32, u32)> {
    (i < APICS && BASE[i].load(Relaxed) != 0).then(|| {
        (ID[i].load(Relaxed) as u8, FIRST[i].load(Relaxed), COUNT[i].load(Relaxed))
    })
}

/// The physical address of I/O APIC `i`'s registers.
pub fn registers(i: usize) -> Option<u64> {
    (i < APICS && BASE[i].load(Relaxed) != 0).then(|| (BASE[i].load(Relaxed) - DIRECT) as u64)
}

/// Core 0, once, with interrupts off and every line masked (`init`): puts
/// the entries of I/O APIC `i` in the remappable format (the VT-d
/// specification, 5.1.5.1), each pointing at the interrupt table entry whose
/// index is its line. `entry` is given the line, its vector and whether it is
/// level-triggered, writes that table entry, and says whether it could; a
/// line it could not keeps the old format.
pub fn remap(i: usize, mut entry: impl FnMut(u32, u8, bool) -> bool) {
    let Some((_, first, count)) = controller(i) else {
        return;
    };
    let base = BASE[i].load(Relaxed);
    for pin in 0..count {
        let line = first + pin;
        let low = {
            let _registers = REGISTERS.lock();
            access(base, 0x10 + 2 * pin, None)
        };
        if line as usize >= LINES || !entry(line, low as u8, low & LEVEL != 0) {
            continue;
        }
        let _registers = REGISTERS.lock();
        // Bits 63:49 are the index, bit 48 says the format; the low half
        // keeps the vector (for the end of a level interrupt), the trigger,
        // the polarity and the mask, with bits 11:8 zero.
        access(base, 0x10 + 2 * pin + 1, Some(line << 17 | 1 << 16));
    }
    REMAPPED[i].store(true, Relaxed);
}

/// Whether `line` is wired to an I/O APIC.
pub fn exists(line: u32) -> bool {
    pin(line).is_some()
}

/// The line ISA interrupt request `irq` arrives as.
pub fn isa_line(irq: u8) -> u32 {
    ISA.get(usize::from(irq))
        .map(|line| line.load(Relaxed))
        .filter(|&line| line != 0)
        .map_or(u32::from(irq), |line| line - 1)
}

/// Core 0, once, with interrupts off: finds the I/O APICs and masks every
/// line, set up for how it signals.
pub fn init() {
    let mut found = 0;
    let mut flags = [None::<(u32, u16)>; OVERRIDES];
    acpi::interrupt_controllers(
        |apic| {
            if found < APICS && apic.address != 0 && apic.address < 1 << 32 {
                if let Err(why) = super::efi::firmware_window(apic.address as u64, 4096) {
                    // Its lines are not there: nothing is routed to it.
                    let _ = writeln!(Console, "ioapic: at {:#x} left alone: {}", apic.address, why.why());
                    return;
                }
                // Its first line is the firmware's word: lines have vectors only
                // below `LINES`.
                if apic.base >= LINES as u32 {
                    let _ = writeln!(Console, "ioapic: at {:#x} left alone: its first line is {}", apic.address, apic.base);
                    return;
                }
                BASE[found].store(DIRECT + apic.address, Relaxed);
                ID[found].store(u32::from(apic.id), Relaxed);
                FIRST[found].store(apic.base, Relaxed);
                found += 1;
            }
        },
        |source| {
            let irq = usize::from(source.irq);
            if irq < OVERRIDES {
                ISA[irq].store(source.line.saturating_add(1), Relaxed);
                flags[irq] = Some((source.line, source.flags));
            }
        },
    );
    let _registers = REGISTERS.lock();
    for i in 0..found {
        let base = BASE[i].load(Relaxed);
        // The count is the unit's own word: no more lines than have vectors,
        // and none on the line of the DMA fault (`iommu::FAULT_LINE`).
        let first = FIRST[i].load(Relaxed);
        // The count is the unit's word, up to 256, and the register index
        // has 8 bits: past pin 120 it would wrap onto the first registers.
        let real = ((access(base, 1, None) >> 16 & 0xff) + 1).min(120);
        let count = real.min((LINES as u32 - 1).saturating_sub(first));
        COUNT[i].store(count, Relaxed);
        for pin in 0..count {
            let line = first + pin;
            // ISA lines are edge-triggered and active high, others (PCI)
            // level-triggered and active low, unless an override says.
            let overridden = flags.iter().flatten().find(|(l, _)| *l == line);
            let isa = line < 16 || overridden.is_some();
            let mut low = !isa;
            let mut level = !isa;
            if let Some(&(_, flags)) = overridden {
                low = flags & 3 == 3;
                level = flags >> 2 & 3 == 3;
            }
            let entry = MASKED
                | (VECTOR as u32 + line.min(LINES as u32 - 1))
                | if low { ACTIVE_LOW } else { 0 }
                | if level { LEVEL } else { 0 };
            access(base, 0x10 + 2 * pin + 1, Some(0));
            access(base, 0x10 + 2 * pin, Some(entry));
        }
        // The pins the clamp left out keep what firmware put there, which may
        // be unmasked: only the mask is written to them.
        for pin in count..real {
            let entry = access(base, 0x10 + 2 * pin, None) | MASKED;
            access(base, 0x10 + 2 * pin, Some(entry));
        }
    }
}

fn set_masked(line: u32, masked: bool) {
    let Some((base, pin)) = pin(line) else {
        return;
    };
    let _registers = REGISTERS.lock();
    let entry = access(base, 0x10 + 2 * pin, None) & !MASKED;
    let mask = if masked { MASKED } else { 0 };
    access(base, 0x10 + 2 * pin, Some(entry | mask));
}

pub fn mask(line: u32) {
    set_masked(line, true);
}

pub fn unmask(line: u32) {
    set_masked(line, false);
}

/// Sends `line` to `core`, by its APIC ID. The entry has 8 bits for it: a core
/// past that gets none, and core 0 takes the line. A boot processor with an ID
/// of 256 or more has the same limit: without remapping its entry gets the low
/// 8 bits, which are another core's.
pub fn route(line: u32, core: usize) {
    let Some((i, base, pin)) = controller_of(line) else {
        return;
    };
    if REMAPPED[i].load(Relaxed) {
        // The core is in the interrupt table, not here.
        super::iommu::route(line, timer::apic_id_of(core));
        return;
    }
    let id = Some(timer::apic_id_of(core))
        .filter(|&id| id < 0xff)
        .unwrap_or_else(|| timer::apic_id_of(0));
    let _registers = REGISTERS.lock();
    access(base, 0x10 + 2 * pin + 1, Some(id << 24));
}

/// The line of interrupt vector `vector`, if it is a device's.
pub fn line_of(vector: u64) -> Option<u32> {
    (VECTOR..VECTOR + LINES as u64)
        .contains(&vector)
        .then(|| (vector - VECTOR) as u32)
}

/// A device interrupt: masks the line, so that it cannot come again until its
/// driver says so, acknowledges it, and notes it for the run loop.
pub fn interrupt(line: u32) {
    mask(line);
    timer::end_of_interrupt();
    crate::irq::fired(super::core_id(), line);
}
