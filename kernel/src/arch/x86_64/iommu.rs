//! PCI functions and Intel VT-d on this machine (`docs/iommu.md` sections 11
//! and 12): what `nacre_core::dma::DmaHost` asks of it.
//!
//! The parsing, the rule for handing a function out and the remapping unit's
//! sequences are the `iommu` crate's, which has no unsafe code and is tested
//! on the host against a model of a unit. Here are only the accesses that
//! crate cannot make: a unit's registers, the frames of its tables, PCI
//! configuration space, and the interrupt for faults.
//!
//! # At boot (`init`, core 0, interrupts off, every interrupt line masked)
//!
//! 1. The boot options (`options`).
//! 2. The PCI functions of segment 0, through the `MCFG` table's window if
//!    it is below 4 GiB, read only: no register is written until a function
//!    is handed out.
//! 3. The `DMAR` table. For each unit that can be driven (`Caps::usable`,
//!    registers below 4 GiB, **no device under it that firmware reserved
//!    memory for**): a root table whose context tables are empty, so that
//!    every device under the unit is blocked, then translation on. Bus 0 has
//!    one, and so does each bus behind a root port whose endpoint the rule
//!    may hand out under that unit (`rule::context_buses`); the others have
//!    no root entry.
//!    A unit with a reserved-memory device under it is left exactly as
//!    firmware set it: blocking such a device can take the screen or the
//!    keyboard away (section 12).
//! 4. Interrupt remapping, if every I/O APIC is under a driven unit that has
//!    it: on at each such unit, compatibility-format requests blocked, and
//!    the I/O APICs' entries rewritten to name table entries that check the
//!    I/O APIC's own source ID.
//!
//! # Locks
//!
//! `STATE` is a leaf: nothing is taken, logged or allocated under it. The
//! host calls come with the world lock held; the fault interrupt only notes
//! itself (`ioapic::interrupt`) and the run loop calls `fault_event` holding
//! nothing.

use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::Ordering::Relaxed;
use core::sync::atomic::{AtomicBool, AtomicU8};

use iommu::config::Config;
use iommu::dmar::{Cover, Dmar, UNITS};
use iommu::rule::{self, Machine, Port, Tree, Verdict};
use iommu::vtd::{self, CONTEXTS, Caps, Contexts, Interrupt, Memory, Registers};
use nacre_core::arch::Arch;
use nacre_core::dma::{Counts, DmaHost, Function, SPACES, quality};
use nacre_core::sync::SpinLock;
use pci::{Address, ConfigRead, ConfigWrite, Ecam, Header};

use crate::machine::Hw;
use crate::raw_cell::RawCell;

use super::{Console, DIRECT, acpi, ioapic, options, screen, timer};

/// The functions kept: more are counted and not handed out.
pub(super) const FUNCTIONS: usize = 64;
/// The interrupt line the units' fault events arrive as: the last one that
/// has a vector, which no I/O APIC of the machine may have a pin for.
pub const FAULT_LINE: u32 = ioapic::LINES as u32 - 1;
/// After this many refused requests of one function, its faults are no
/// longer recorded (`Unit::quiet`).
const STORM: u64 = 1024;
/// After this many refused requests in all, the fault interrupt is masked
/// for good, and faults are read only when someone asks.
const FLOOD: u64 = 8192;
const FOUR_GIB: u64 = 1 << 32;

/// How many levels the units' tables have, and whether a unit needs tables
/// flushed from the processor's caches to see them.
static LEVELS: AtomicU8 = AtomicU8::new(3);
static FLUSH: AtomicBool = AtomicBool::new(false);

/// A unit's registers, at their address in the kernel's map.
struct Mmio(usize);

impl Registers for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        assert!(offset < 4096 && offset % 4 == 0);
        // SAFETY: a register of a remapping unit: its page is below 4 GiB
        // and is not RAM, so the kernel maps it (`paging::init`); the
        // offset is in the page and aligned.
        unsafe { ((self.0 + offset) as *const u32).read_volatile() }
    }
    fn write32(&self, offset: usize, value: u32) {
        assert!(offset < 4096 && offset % 4 == 0);
        // SAFETY: as in `read32`; `STATE` keeps a unit's sequences apart.
        unsafe { ((self.0 + offset) as *mut u32).write_volatile(value) }
    }
    fn read64(&self, offset: usize) -> u64 {
        assert!(offset < 4096 && offset % 8 == 0);
        // SAFETY: as in `read32`.
        unsafe { ((self.0 + offset) as *const u64).read_volatile() }
    }
    fn write64(&self, offset: usize, value: u64) {
        assert!(offset < 4096 && offset % 8 == 0);
        // SAFETY: as in `write32`.
        unsafe { ((self.0 + offset) as *mut u64).write_volatile(value) }
    }
}

/// Makes the frame at `frame` visible to a unit that does not see the
/// processor's caches.
fn flush_frame(frame: usize) {
    let at = Hw::kernel_virt(frame);
    for line in (0..4096).step_by(64) {
        // SAFETY: `clflush` of an address inside a frame the kernel has
        // mapped; it changes no register and no memory.
        unsafe { asm!("clflush [{at}]", at = in(reg) at + line, options(nostack, preserves_flags)) };
    }
}

/// The frames of a unit's tables: kernel frames taken at boot, or a DMA
/// space's, by physical address.
struct Frames;

impl Memory for Frames {
    fn read(&self, frame: u64, index: usize) -> u64 {
        assert!(index < 512);
        // SAFETY: a kernel frame that holds a table of a unit (taken in
        // `init` and never freed, or a space's, which outlives the calls
        // made for it), mapped at `kernel_virt`; the word is inside it. The
        // unit may read it meanwhile, which is not a Rust reference.
        unsafe { (Hw::kernel_virt(frame as usize) as *const u64).add(index).read_volatile() }
    }
    fn write(&self, frame: u64, index: usize, value: u64) {
        assert!(index < 512);
        // SAFETY: as in `read`; one aligned word is written whole.
        unsafe { (Hw::kernel_virt(frame as usize) as *mut u64).add(index).write_volatile(value) }
    }
    fn flush(&self, frame: u64) {
        flush_frame(frame as usize);
    }
}

/// Configuration space through the `MCFG` window.
#[derive(Clone, Copy)]
struct Space(Ecam);

impl Space {
    fn register(&self, at: Address, offset: u16) -> Option<usize> {
        let within = self.0.offset(at, offset)?;
        Some(DIRECT + self.0.base() as usize + within as usize)
    }
}

impl ConfigRead for Space {
    fn read(&self, at: Address, offset: u16) -> u32 {
        match self.register(at, offset) {
            // SAFETY: a register inside the window the `MCFG` table gives,
            // which `init` checked is below 4 GiB, where the kernel maps
            // what is not RAM; aligned, since `Ecam::offset` takes only
            // multiples of 4.
            Some(register) => unsafe { (register as *const u32).read_volatile() },
            None => u32::MAX,
        }
    }
}

impl ConfigWrite for Space {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        if let Some(register) = self.register(at, offset) {
            // SAFETY: as in `read`. Only a function being handed out or
            // taken back, and the root port above one being handed out, are
            // written (`claimed`, `set_command`, `prepare_port`).
            unsafe { (register as *mut u32).write_volatile(value) };
        }
    }
}

/// A function found at boot.
#[derive(Clone, Copy)]
struct Found {
    function: pci::Function,
    /// What the rule read of it at boot (`rule::port`), and, for a bridge,
    /// whether `prepare_port` set it up or it refused.
    port: Port,
    /// Memory BARs: physical base and pages, measured when it is handed out.
    bars: [(u64, u64); 6],
    /// The same measurement, taken before the claim so a virtio region can
    /// be refused without spending the function. `bars` stays zero until
    /// the claim, which is what `PCI_INFO` with `which` zero reports.
    probed: bool,
    probe: [(u64, u64); 6],
    claimed: bool,
    spent: bool,
    faults: u64,
    /// Its faults are no longer recorded.
    quiet: bool,
}

/// A unit the kernel drives.
struct Driven {
    registers: usize,
    unit: vtd::Unit,
    segment: u16,
    /// The context tables: bus 0's, and those of the buses behind root
    /// ports whose endpoints may be handed out under this unit.
    contexts: Contexts,
    /// The interrupt table, or 0 if interrupts are not remapped here.
    table: u64,
}

/// An I/O APIC whose entries name interrupt table entries.
#[derive(Clone, Copy)]
struct Remapped {
    first: u32,
    count: u32,
    unit: usize,
    source: u16,
    /// Which of its lines are level-triggered, a bit each from `first`.
    level: u64,
}

struct State {
    functions: [Option<Found>; FUNCTIONS],
    /// Functions found beyond `FUNCTIONS`.
    more: usize,
    ecam: Option<Space>,
    config: Config,
    dmar: Option<Dmar>,
    /// Firmware lists a `DMAR` table the kernel could not read.
    unreadable: bool,
    units: [Option<Driven>; UNITS],
    /// Interrupts are remapped at every driven unit.
    remapping: bool,
    apics: [Option<Remapped>; 4],
    /// Per domain number: the unit its function is under.
    domains: [Option<u8>; SPACES + 1],
    /// Refused requests of sources that are no function found.
    unattributed: u64,
    flooded: bool,
    /// Message interrupts handed out: lines 128 through 190.
    messages: [Option<ArmedMessage>; MESSAGE_LINES],
    /// What the last `arm_message` programmed, for the boot log.
    trace: Option<MessageTrace>,
}

struct MessageTrace {
    offset: u32,
    base: u64,
}

/// One message a function was given. The line is also its interrupt-table index.
#[derive(Clone, Copy)]
struct ArmedMessage {
    line: u32,
    address: u32,
    source: u16,
    unit: usize,
    /// Where the MSI-X vector-control word is. `base` 0 is an MSI capability.
    msix_base: u64,
    msix_offset: u32,
}

/// Lines that have an IDT stub and are above every I/O APIC this kernel
/// routes, and below the IOMMU fault line.
const MESSAGE_FIRST: u32 = 128;
const MESSAGE_LINES: usize = 63;

static STATE: SpinLock<State> = SpinLock::new(State {
    functions: [None; FUNCTIONS],
    more: 0,
    ecam: None,
    config: Config::NONE,
    dmar: None,
    unreadable: false,
    units: [const { None }; UNITS],
    remapping: false,
    apics: [None; 4],
    domains: [None; SPACES + 1],
    unattributed: 0,
    flooded: false,
    messages: [None; MESSAGE_LINES],
    trace: None,
});

fn encode(at: Address) -> u32 {
    u32::from(at.segment()) << 16 | u32::from(at.requester_id())
}

/// The secondary and subordinate bus of the bridge at `at`, as firmware set
/// them.
fn bridge_of(functions: &[Option<Found>; FUNCTIONS], at: Address) -> Option<(u8, u8)> {
    functions.iter().flatten().find_map(|found| match found.function.header {
        Header::Bridge { secondary, subordinate } if found.function.address == at => {
            Some((secondary, subordinate))
        }
        _ => None,
    })
}

impl Tree for State {
    fn functions(&self) -> impl Iterator<Item = pci::Function> + '_ {
        self.functions.iter().flatten().map(|found| found.function)
    }
    fn complete(&self) -> bool {
        self.more == 0
    }
    fn port(&self, at: Address) -> Port {
        self.functions
            .iter()
            .flatten()
            .find(|found| found.function.address == at)
            .map_or(Port::default(), |found| found.port)
    }
}

impl State {
    fn index(&self, address: u32) -> Option<usize> {
        self.functions
            .iter()
            .position(|found| found.is_some_and(|f| encode(f.function.address) == address))
    }

    fn verdict(&self, found: &Found) -> Verdict {
        let mut driven = [false; UNITS];
        for (flag, unit) in driven.iter_mut().zip(&self.units) {
            *flag = unit.as_ref().is_some_and(|unit| !unit.unit.failed());
        }
        let machine = match &self.dmar {
            Some(dmar) => Machine::Units {
                dmar,
                driven: &driven[..dmar.units().len()],
                remapping: self.remapping,
            },
            None if self.unreadable => Machine::Unreadable,
            None => Machine::None,
        };
        match rule::verdict(&found.function, machine, &self.config, self) {
            // A bus with no context table at the unit: its requests are
            // refused whatever is attached, so it is not handed out.
            Verdict::Confined { unit, .. }
                if self.units[unit]
                    .as_ref()
                    .is_none_or(|driven| driven.contexts.of(found.function.address.bus()).is_none()) =>
            {
                Verdict::Refused(rule::Reason::NotDriven)
            }
            verdict => verdict,
        }
    }

    /// Before `endpoint`, behind the root port at `port`, is handed out: the
    /// port and the endpoint checked against what the boot walk read, then
    /// ACS isolation and forwarding on in the port (`rule::isolate`), at
    /// every claim. A port that changed or does not take the settings is
    /// marked, and nothing behind it is handed out this boot.
    fn prepare_port(&mut self, port: Address, endpoint: &pci::Function) -> bool {
        self.check_port(port, |space, found, facts| rule::isolate(space, &found.function, endpoint, facts))
    }

    /// Before `endpoint`, behind the root port at `port`, is attached: the
    /// port was set up (`prepare_port`), and it and the endpoint still read
    /// as then (`rule::unchanged`). Else the port is marked as in
    /// `prepare_port`.
    fn port_unchanged(&mut self, port: Address, endpoint: &pci::Function) -> bool {
        self.check_port(port, |space, found, facts| {
            facts.isolated && rule::unchanged(space, &found.function, endpoint, facts)
        })
    }

    /// Before the function at `index`, on a root bus, is handed out: no
    /// other function of its device answers now either
    /// (`rule::still_alone`). Else it is marked, and not handed out this boot.
    /// Not asked at the attach, where a refusal stops the kernel.
    fn still_alone(&mut self, index: usize) -> bool {
        let (Some(space), Some(found)) = (self.ecam, self.functions[index].as_mut()) else {
            return false;
        };
        rule::still_alone(&space, &found.function, &mut found.port)
    }

    /// Runs `check` on the port at `port` and what is known of it, unless it
    /// is marked refused; marks it refused if `check` says `false`.
    fn check_port(&mut self, port: Address, check: impl FnOnce(&mut Space, &Found, &mut Port) -> bool) -> bool {
        let Some(index) = self.functions.iter().position(|f| f.is_some_and(|f| f.function.address == port)) else {
            return false;
        };
        let found = self.functions[index].expect("found");
        if found.port.refused {
            return false;
        }
        let Some(mut space) = self.ecam else {
            return false;
        };
        let mut facts = found.port;
        let took = check(&mut space, &found, &mut facts);
        facts.refused = !took;
        if let Some(found) = self.functions[index].as_mut() {
            found.port = facts;
        }
        took
    }

    /// The `quality` bits of a function, with why it is not handed out.
    fn mark(&self, found: &Found) -> u64 {
        let rule = match self.verdict(found) {
            Verdict::Confined { weaker, .. } => {
                quality::CONFINED | if weaker { quality::WEAKER } else { 0 }
            }
            Verdict::Trusted => quality::TRUSTED,
            Verdict::Refused(reason) => (reason as u64) << quality::REASON_SHIFT,
        };
        rule | if found.spent { quality::SPENT } else { 0 }
            | if found.quiet { quality::FAULTS_OFF } else { 0 }
    }

    /// Sets and clears bits of a function's command register.
    fn set_command(&mut self, at: Address, set: u32, clear: u32) {
        if let Some(mut space) = self.ecam {
            // The high half is the status register, whose bits are cleared
            // by writing ones: zeros leave it alone.
            let command = space.read(at, 4) & 0xffff;
            if command != 0xffff {
                space.write(at, 4, (command | set) & !clear);
            }
        }
    }

    /// Reads the units' fault records: counts each against the function
    /// that asked, and stops the recording of one that asks without end.
    fn collect(&mut self) {
        let State { units, functions, unattributed, flooded, .. } = self;
        for driven in units.iter_mut().flatten() {
            let registers = Mmio(driven.registers);
            let segment = driven.segment;
            let mut storming = [None; 4];
            driven.unit.faults(&registers, |fault| {
                let found = functions.iter_mut().flatten().find(|found| {
                    let at = found.function.address;
                    at.segment() == segment && at.requester_id() == fault.source
                });
                match found {
                    Some(found) => {
                        found.faults += 1;
                        if found.faults >= STORM && !found.quiet {
                            found.quiet = true;
                            if let Some(free) = storming.iter_mut().find(|s| s.is_none()) {
                                *free = Some(fault.source);
                            }
                        }
                    }
                    None => *unattributed += 1,
                }
            });
            for source in storming.into_iter().flatten() {
                // If the unit does not take it, or the bus has no context
                // table, the flood brake below still ends the interrupts.
                if let Some(context) = driven.contexts.of((source >> 8) as u8) {
                    let _ = driven.unit.quiet(&registers, &Frames, context, source as u8);
                }
            }
        }
        let total = *unattributed + functions.iter().flatten().map(|found| found.faults).sum::<u64>();
        if total >= FLOOD && !*flooded {
            *flooded = true;
            for driven in units.iter().flatten() {
                // The interrupt mask bit of the fault event control register.
                Mmio(driven.registers).write32(0x38, 1 << 31);
            }
        }
    }
}

/// A zeroed kernel frame that is never given back.
fn frame() -> Option<u64> {
    let frame = Hw::kernel_frames().allocate::<Hw>()?;
    let address = frame.address();
    core::mem::forget(frame);
    Some(address as u64)
}

/// Why a unit is not driven.
enum Left {
    Address,
    Refused(vtd::Refusal),
    Levels,
    Reserved,
    Memory,
    Failed(vtd::Failure),
}

/// Takes unit `n` of `dmar` over, with every device under it blocked. Bus 0
/// and the buses in `buses` get a context table.
fn start_unit(dmar: &Dmar, n: usize, reserved: bool, first: bool, buses: &[u8]) -> Result<Driven, Left> {
    let described = dmar.units()[n];
    if described.base.checked_add(4096).is_none_or(|end| end > FOUR_GIB) {
        return Err(Left::Address);
    }
    if reserved {
        return Err(Left::Reserved);
    }
    let registers = DIRECT + described.base as usize;
    let caps = Caps::read(&Mmio(registers));
    caps.usable(SPACES as u32).map_err(Left::Refused)?;
    let levels = caps.levels().ok_or(Left::Levels)?;
    // One depth of tables for every space, whichever unit its device is
    // under: the first driven unit's.
    if first {
        LEVELS.store(levels, Relaxed);
    } else if LEVELS.load(Relaxed) != levels {
        return Err(Left::Levels);
    }
    let mut unit = vtd::Unit::new(caps);
    let root = frame().ok_or(Left::Memory)?;
    let mut contexts = Contexts::new();
    for &bus in [0].iter().chain(buses) {
        if contexts.of(bus).is_some() {
            continue;
        }
        if contexts.full() {
            // That bus stays without a root entry, and its endpoint is
            // refused (`State::verdict`).
            let _ = writeln!(Console, "iommu: unit {n}: no room for a context table for bus {bus:#04x}");
            continue;
        }
        let context = frame().ok_or(Left::Memory)?;
        contexts.add(&Frames, root, bus, context);
        Frames.flush(context);
    }
    let queue = if caps.queued() {
        Some((frame().ok_or(Left::Memory)?, frame().ok_or(Left::Memory)?))
    } else {
        None
    };
    // The context tables have no entry present, and the other buses have no
    // root entry. Either way a request is refused (9.1, 9.3).
    Frames.flush(root);
    if !caps.coherent() {
        FLUSH.store(true, Relaxed);
    }
    unit.start(&Mmio(registers), &Frames, root, queue).map_err(Left::Failed)?;
    // Faults interrupt core 0, as a message in the compatibility format,
    // which a unit's own messages keep whatever is remapped (5.1.6).
    let core = timer::apic_id_of(0) & 0xff;
    unit.fault_interrupt(
        &Mmio(registers),
        0xfee0_0000 | core << 12,
        0,
        ioapic::VECTOR as u32 + FAULT_LINE,
    );
    Ok(Driven {
        registers,
        unit,
        segment: described.segment,
        contexts,
        table: 0,
    })
}

/// Where `init` copies a firmware table to: too large for the boot stack
/// beside everything else `init` builds.
static TABLE: RawCell<[u8; 8192]> = RawCell::new([0; 8192]);

/// The bridges remembered while the `DMAR` table's paths are followed.
pub(super) const BRIDGES: usize = 32;

/// Core 0, once, with interrupts off and after `ioapic::init`.
pub fn init() {
    options::report();
    let config = Config::parse(options::bytes());
    // SAFETY: `init` runs once, on core 0, before any other core or any
    // interrupt handler runs kernel code that could reach this module, and
    // nothing else names `TABLE`: the reference is the only one.
    let table = unsafe { &mut *TABLE.get() };

    // The functions of segment 0, read straight into the state: nothing is
    // logged or allocated while its lock is held.
    let ecam = acpi::copy_table(b"MCFG", table)
        .ok()
        .and_then(|length| {
            pci::mcfg(&table[..length])?
                .find(|ecam| ecam.segment() == 0 && ecam.base() + ecam.size() <= FOUR_GIB)
        })
        .map(Space);
    let (mut count, mut more) = (0, 0);
    let mut bridges = [None; BRIDGES];
    {
        let mut state = STATE.lock();
        state.ecam = ecam;
        state.config = config;
        if let Some(space) = ecam {
            pci::enumerate(&space, &space.0, |function| {
                if count < FUNCTIONS {
                    let port = rule::port(&space, &function);
                    state.functions[count] = Some(Found {
                        function,
                        port,
                        bars: [(0, 0); 6],
                        probed: false,
                        probe: [(0, 0); 6],
                        claimed: false,
                        spent: false,
                        faults: 0,
                        quiet: false,
                    });
                    count += 1;
                } else {
                    more += 1;
                }
            });
        }
        state.more = more;
        let found = state.functions.iter().flatten().filter_map(|found| match found.function.header {
            Header::Bridge { secondary, subordinate } => {
                Some((found.function.address, secondary, subordinate))
            }
            _ => None,
        });
        for (slot, bridge) in bridges.iter_mut().zip(found) {
            *slot = Some(bridge);
        }
    }
    // Only `reserving_units` follows these. A bridge that is not remembered
    // (past `BRIDGES`) leads nowhere, which is not on the side of handing
    // out less: a reserved region whose path runs through it names no
    // device, and every unit of the segment is left alone, but a unit whose
    // scope names it as a bridge then covers nothing behind it, so a device
    // there with reserved memory counts under the `INCLUDE_PCI_ALL` unit
    // instead. That unit is left alone and the one that translates the
    // device may be driven, which blocks the DMA firmware reserved the memory
    // for. The hand-out rule does not use this list: it follows the bridges
    // the state keeps (`rule::bridge`), and refuses what is behind a bridge
    // when the state did not keep every function. The laptop has 5 bridges.
    let bridge = |at: Address| {
        bridges
            .iter()
            .flatten()
            .find(|(bridge, ..)| *bridge == at)
            .map(|&(_, secondary, subordinate)| (secondary, subordinate))
    };

    // The remapping units.
    let (dmar, unreadable) = match acpi::copy_table(b"DMAR", table) {
        Ok(length) => match Dmar::parse(&table[..length]) {
            Ok(dmar) => (Some(dmar), false),
            Err(_) => (None, true),
        },
        Err(unreadable) => (None, unreadable),
    };
    let mut units = [const { None }; UNITS];
    let mut apics = [None; 4];
    let mut remapping = false;
    if let Some(dmar) = &dmar {
        // The units with a device under them that firmware reserved memory
        // for are left alone.
        let reserved = dmar.reserving_units(&bridge);
        // The buses behind root ports each unit needs a context table for.
        let mut buses = [([0u8; CONTEXTS], 0usize); UNITS];
        {
            let state = STATE.lock();
            for (n, (list, used)) in buses.iter_mut().enumerate().take(dmar.units().len()) {
                rule::context_buses(dmar, &config, &*state, n, |bus| {
                    if let Some(slot) = list.get_mut(*used) {
                        *slot = bus;
                    }
                    // Counted past the room, so that `start_unit` says so.
                    *used += 1;
                });
            }
        }
        let mut first = true;
        for n in 0..dmar.units().len() {
            let (list, used) = &buses[n];
            if *used >= CONTEXTS {
                let _ = writeln!(
                    Console,
                    "iommu: unit {n}: {used} buses behind root ports, context tables for {}",
                    CONTEXTS - 1
                );
            }
            match start_unit(dmar, n, reserved[n], first, &list[..(*used).min(CONTEXTS)]) {
                Ok(driven) => {
                    first = false;
                    let caps = driven.unit.caps;
                    let _ = writeln!(
                        Console,
                        "iommu: unit {n} at {:#x} driven: version {}.{}, {} levels, {} invalidation",
                        dmar.units()[n].base,
                        caps.major(),
                        caps.version & 0xf,
                        LEVELS.load(Relaxed),
                        if caps.queued() { "queued" } else { "register" },
                    );
                    units[n] = Some(driven);
                }
                Err(left) => {
                    let why: &dyn core::fmt::Debug = match &left {
                        Left::Address => &"its registers are above 4 GiB",
                        Left::Refused(refusal) => refusal,
                        Left::Levels => &"its tables have another depth than the first unit's",
                        Left::Reserved => &"firmware reserved memory for a device under it (RMRR)",
                        Left::Memory => &"no memory for its tables",
                        Left::Failed(failure) => failure,
                    };
                    let _ = writeln!(
                        Console,
                        "iommu: unit {n} at {:#x} NOT driven ({why:?}): the devices under it are not handed out",
                        dmar.units()[n].base
                    );
                }
            }
        }

        // Interrupt remapping: only if no I/O APIC would be cut off by it.
        let wide = timer::x2apic();
        let can = |unit: &Driven| {
            let caps = unit.unit.caps;
            caps.remaps_interrupts() && caps.queued() && (!wide || caps.extended_interrupts())
        };
        let mut every = dmar.flags & 1 != 0 && units.iter().flatten().count() != 0;
        for i in 0..apics.len() {
            if let Some((id, ..)) = ioapic::controller(i) {
                every &= dmar
                    .io_apic(id)
                    .is_some_and(|(unit, _)| units[unit].as_ref().is_some_and(can));
            }
        }
        if every {
            remapping = true;
            for (n, unit) in units.iter_mut().enumerate() {
                let Some(driven) = unit else { continue };
                let on = can(driven)
                    && frame().is_some_and(|table| {
                        let registers = Mmio(driven.registers);
                        let on = driven.unit.remap_interrupts(&registers, &Frames, table, wide).is_ok();
                        if on {
                            driven.table = table;
                        }
                        on
                    });
                if !on {
                    remapping = false;
                    let _ = writeln!(Console, "iommu: unit {n} does not remap interrupts");
                }
            }
            for i in 0..apics.len() {
                let Some((id, first, count)) = ioapic::controller(i) else {
                    continue;
                };
                let Some((unit, source)) = dmar.io_apic(id) else {
                    continue;
                };
                let Some(driven) = units[unit].as_mut().filter(|driven| driven.table != 0) else {
                    continue;
                };
                let registers = Mmio(driven.registers);
                let core = timer::apic_id_of(0);
                let mut levels = 0u64;
                ioapic::remap(i, |line, vector, level| {
                    let entry = Interrupt {
                        vector,
                        destination: core,
                        level,
                        source: Some(source),
                    };
                    if level && line - first < 64 {
                        levels |= 1 << (line - first);
                    }
                    driven
                        .unit
                        .interrupt(&registers, &Frames, driven.table, line as usize, Some(entry))
                        .is_ok()
                });
                apics[i] = Some(Remapped {
                    first,
                    count,
                    unit,
                    source,
                    level: levels,
                });
            }
        }
        let driven = units.iter().flatten().count();
        let _ = writeln!(
            Console,
            "iommu: {driven} of {} units driven; interrupt remapping {}",
            dmar.units().len(),
            if remapping {
                "on"
            } else {
                "OFF: devices are handed out marked WEAKER"
            }
        );
    } else if unreadable {
        let _ = writeln!(
            Console,
            "iommu: the DMAR table cannot be read: no device is handed out"
        );
    } else {
        let _ = writeln!(
            Console,
            "iommu: none (no DMAR table): only devices named trusted-dma are handed out"
        );
    }
    if config.ignored != 0 {
        let _ = writeln!(Console, "options: {} words not understood", config.ignored);
    }

    let mut state = STATE.lock();
    state.dmar = dmar;
    state.unreadable = unreadable;
    state.units = units;
    state.remapping = remapping;
    state.apics = apics;
    // What the rule says of each function, for the log, without the lock.
    let mut marks = [(0u32, 0u64, false); FUNCTIONS];
    let mut unlisted = [None; FUNCTIONS];
    for (slot, found) in unlisted.iter_mut().zip(state.functions.iter().flatten()) {
        *slot = rule::unlisted(&*state, found.function.address).then_some(encode(found.function.address));
    }
    for (mark, found) in marks.iter_mut().zip(state.functions.iter().flatten()) {
        let endpoint = matches!(found.function.header, Header::Endpoint { .. });
        *mark = (encode(found.function.address), state.mark(found), endpoint && found.function.parent.is_some());
    }
    drop(state);
    let handed = |mark: u64| mark & (quality::CONFINED | quality::TRUSTED) != 0;
    let _ = writeln!(
        Console,
        "pci: {count} functions, {} may be handed out{}",
        marks[..count].iter().filter(|(_, mark, _)| handed(*mark)).count(),
        if more != 0 { " (more were found than are kept)" } else { "" }
    );
    // What becomes of each endpoint behind a bridge (docs/design-nvme.md K1).
    for &(address, mark, _) in marks[..count].iter().filter(|(_, _, behind)| *behind) {
        let _ = write!(
            Console,
            "pci {:04x}:{:02x}:{:02x}.{}: behind a bridge: ",
            address >> 16,
            address >> 8 & 0xff,
            address >> 3 & 0x1f,
            address & 7
        );
        let _ = if handed(mark) {
            writeln!(Console, "may be handed out")
        } else {
            writeln!(Console, "not handed out (reason {})", mark >> quality::REASON_SHIFT)
        };
    }
    // A function the list above shows alone in its device, and that is not.
    for address in unlisted.into_iter().flatten() {
        let _ = writeln!(
            Console,
            "pci {:04x}:{:02x}:{:02x}.{}: another function of its device answers and is not listed",
            address >> 16,
            address >> 8 & 0xff,
            address >> 3 & 0x1f,
            address & 7
        );
    }
    for &(address, ..) in marks[..count].iter().filter(|(_, mark, _)| mark & quality::TRUSTED != 0) {
        let _ = writeln!(
            Console,
            "pci {:04x}:{:02x}:{:02x}.{}: TRUSTED by the boot option: no IOMMU confines it",
            address >> 16,
            address >> 8 & 0xff,
            address >> 3 & 0x1f,
            address & 7
        );
    }
}

/// Masks or unmasks the message on `line`. A line that is not a message is
/// unchanged. The vector stays masked until `INTERRUPT_ACK`, or the device
/// sends it again the moment the processor accepts it.
pub fn mask_message(line: u32, mask: bool) {
    let state = STATE.lock();
    let Some(armed) = state.messages.iter().flatten().find(|armed| armed.line == line).copied() else {
        return;
    };
    drop(state);
    if armed.msix_base == 0 {
        return;
    }
    let at = DIRECT + armed.msix_base as usize + armed.msix_offset as usize + 12;
    // SAFETY: `msix_base` is the MSI-X BAR programmed for this message, below
    // 4 GiB, mapped at `DIRECT`. The word is vector 0's control: bit 0 masks it.
    unsafe { (at as *mut u32).write_volatile(u32::from(mask)) };
}

/// The message on `line` goes to the processor with APIC ID `apic`. A line
/// that is not a message is unchanged.
pub fn route_message(line: u32, apic: u32) {
    let mut state = STATE.lock();
    let Some(armed) = state.messages.iter().flatten().find(|armed| armed.line == line).copied() else {
        return;
    };
    let vector = (ioapic::VECTOR as u32 + line) as u8;
    let entry = Interrupt {
        vector,
        destination: apic,
        level: false,
        source: Some(armed.source),
    };
    let Some(driven) = state.units[armed.unit].as_mut() else {
        return;
    };
    let _ = driven.unit.interrupt(
        &Mmio(driven.registers),
        &Frames,
        driven.table,
        line as usize,
        Some(entry),
    );
}

impl State {
    /// One message for the claimed function `address`. The line it raises.
    fn arm_message(&mut self, address: u32) -> Option<u32> {
        if !self.remapping {
            return None;
        }
        let index = self.index(address)?;
        let found = self.functions[index]?;
        if !found.claimed {
            return None;
        }
        let dmar = self.dmar.as_ref()?;
        let at = found.function.address;
        let cover = dmar.cover(at, &|bridge| bridge_of(&self.functions, bridge));
        let Cover::Unit(unit) = cover else {
            return None;
        };
        let slot = (0..MESSAGE_LINES).find(|&slot| {
            self.messages[slot].is_none() && !ioapic::exists(MESSAGE_FIRST + slot as u32)
        })?;
        let line = MESSAGE_FIRST + slot as u32;
        let source = at.requester_id();
        let vector = (ioapic::VECTOR as u32 + line) as u8;
        let entry = Interrupt {
            vector,
            destination: timer::apic_id_of(0),
            level: false,
            source: Some(source),
        };
        let table = self.units[unit].as_ref()?.table;
        if table == 0 {
            return None;
        }
        let registers = self.units[unit].as_ref()?.registers;
        if self.units[unit].as_mut()?.unit.interrupt(
            &Mmio(registers),
            &Frames,
            table,
            line as usize,
            Some(entry),
        ).is_err() {
            return None;
        }
        if !program_message(self, index, line) {
            let _ = self.units[unit].as_mut()?.unit.interrupt(
                &Mmio(registers),
                &Frames,
                table,
                line as usize,
                None,
            );
            return None;
        }
        let (msix_base, msix_offset) = self.trace.as_ref().map(|trace| (trace.base, trace.offset)).unwrap_or((0, 0));
        self.messages[slot] = Some(ArmedMessage {
            line,
            address,
            source,
            unit,
            msix_base,
            msix_offset,
        });
        Some(line)
    }

    fn drop_line(&mut self, line: u32) {
        let Some(slot) = self.messages.iter().position(|armed| armed.is_some_and(|armed| armed.line == line)) else {
            return;
        };
        let armed = self.messages[slot].take().expect("present");
        self.clear_message(armed);
    }

    fn drop_address(&mut self, address: u32) {
        let Some(slot) = self.messages.iter().position(|armed| armed.is_some_and(|armed| armed.address == address)) else {
            return;
        };
        let armed = self.messages[slot].take().expect("present");
        self.clear_message(armed);
    }

    fn clear_message(&mut self, armed: ArmedMessage) {
        if let Some(space) = self.ecam.as_mut()
            && let Some(found) = self.functions.iter().flatten().find(|found| encode(found.function.address) == armed.address)
        {
            pci::disarm_messages(space, &found.function);
        }
        if let Some(driven) = self.units[armed.unit].as_mut() {
            let _ = driven.unit.interrupt(
                &Mmio(driven.registers),
                &Frames,
                driven.table,
                armed.line as usize,
                None,
            );
        }
    }
}

/// Writes the message address into the function's MSI or MSI-X capability.
fn program_message(state: &mut State, index: usize, line: u32) -> bool {
    let Some(found) = state.functions[index] else {
        return false;
    };
    let programmed = vtd::message_address(line as u16);
    let Some(space) = state.ecam.as_mut() else {
        return false;
    };
    let place = pci::arm_message(space, &found.function, programmed, 0);
    let (trace, enabled) = match place {
        Some(pci::MessagePlace::Config) => (Some(MessageTrace { offset: 0, base: 0 }), true),
        Some(pci::MessagePlace::Table { bar, offset }) => {
            let Some(&(base, pages)) = found.bars.get(usize::from(bar)) else {
                return false;
            };
            let (readback, _) = write_msix(base, pages, offset, programmed);
            let enabled = readback == programmed && pci::enable_msix(space, &found.function);
            (Some(MessageTrace { offset, base }), enabled)
        }
        None => (None, false),
    };
    state.trace = trace;
    enabled
}

/// Vector 0 of an MSI-X table in a memory BAR below 4 GiB.
fn write_msix(base: u64, pages: u64, offset: u32, address: u32) -> (u32, u32) {
    let bytes = pages.saturating_mul(4096);
    if pages == 0 || u64::from(offset).saturating_add(16) > bytes || base >= 1 << 32 || offset % 4 != 0 {
        return (0, 0);
    }
    let at = DIRECT + base as usize + offset as usize;
    // SAFETY: `base` is a memory BAR of a claimed function, below 4 GiB, and
    // the kernel maps that window at `DIRECT`. These 16 bytes are MSI-X
    // vector 0: the address, a zero high half, zero data, and an unmasked
    // control word. The reads say whether the writes reached the device.
    unsafe {
        (at as *mut u32).write_volatile(address);
        ((at + 4) as *mut u32).write_volatile(0);
        ((at + 8) as *mut u32).write_volatile(0);
        ((at + 12) as *mut u32).write_volatile(0);
        ((at as *const u32).read_volatile(), ((at + 12) as *const u32).read_volatile())
    }
}

/// The I/O APIC line `line` goes to the processor with APIC ID `apic` from
/// now on: its interrupt table entry says so.
pub fn route(line: u32, apic: u32) {
    let mut state = STATE.lock();
    let State { apics, units, .. } = &mut *state;
    let Some(remapped) = apics
        .iter()
        .flatten()
        .find(|r| line >= r.first && line - r.first < r.count)
    else {
        return;
    };
    let Some(driven) = units[remapped.unit].as_mut() else {
        return;
    };
    let entry = Interrupt {
        vector: (ioapic::VECTOR as u32 + line) as u8,
        destination: apic,
        level: line - remapped.first < 64 && remapped.level & 1 << (line - remapped.first) != 0,
        source: Some(remapped.source),
    };
    // A unit that does not take it keeps the old entry: the line still
    // arrives, at the core it went to before.
    let _ = driven
        .unit
        .interrupt(&Mmio(driven.registers), &Frames, driven.table, line as usize, Some(entry));
}

/// The fault interrupt was taken: reads what the units recorded. Called by
/// the run loop, holding nothing.
pub fn fault_event() {
    STATE.lock().collect();
}

/// Whether `bytes` bytes at physical `base` are exactly a memory BAR of a
/// function a program holds.
pub fn bar_allowed(base: usize, bytes: usize) -> bool {
    let state = STATE.lock();
    state.functions.iter().flatten().any(|found| {
        found.claimed
            && found
                .bars
                .iter()
                .any(|&(at, pages)| pages != 0 && at == base as u64 && pages * 4096 == bytes as u64)
    })
}

/// What was handed out and what faulted, when the last program has ended.
pub fn report(counts: Counts) {
    let mut faults = [(0u32, 0u64, false); FUNCTIONS];
    let unattributed = {
        let mut state = STATE.lock();
        state.collect();
        for (slot, found) in faults.iter_mut().zip(state.functions.iter().flatten()) {
            *slot = (encode(found.function.address), found.faults, found.quiet);
        }
        state.unattributed
    };
    let handed = counts.confined + counts.weaker + counts.trusted;
    let refused: u64 = faults.iter().map(|f| f.1).sum::<u64>() + unattributed;
    if handed == 0 && refused == 0 {
        return;
    }
    let _ = writeln!(
        Console,
        "dma: functions handed out: {} confined, {} confined but WEAKER, {} TRUSTED; windows: {} mapped ({} pages), {} unmapped ({} pages); attached {}, detached {}",
        counts.confined,
        counts.weaker,
        counts.trusted,
        counts.mapped,
        counts.pages_mapped,
        counts.unmapped,
        counts.pages_unmapped,
        counts.attached,
        counts.detached
    );
    for &(address, count, quiet) in faults.iter().filter(|f| f.1 != 0) {
        let _ = writeln!(
            Console,
            "dma: {:04x}:{:02x}:{:02x}.{}: {count} requests refused by the IOMMU{}",
            address >> 16,
            address >> 8 & 0xff,
            address >> 3 & 0x1f,
            address & 7,
            if quiet { " (and no longer recorded)" } else { "" }
        );
    }
    if unattributed != 0 {
        let _ = writeln!(
            Console,
            "dma: {unattributed} requests of other sources refused by the IOMMU"
        );
    }
}

/// Memory BARs as `(base, pages)`. The screen's are left unmeasured: sizing
/// writes the BAR registers (`pci::size_bars`).
fn measure_bars(state: &mut State, found: &Found) -> [(u64, u64); 6] {
    let mut bars = [(0, 0); 6];
    let Some(mut space) = state.ecam else {
        return bars;
    };
    let shown = screen::extent().map(|(start, _)| start as u64);
    let unmeasured = pci::read_bars(&space, &found.function);
    let screen = unmeasured.iter().flatten().any(|bar| {
        shown.is_some_and(|shown| shown >= bar.address && shown - bar.address < 1 << 28)
    });
    let measured = if screen {
        unmeasured
    } else {
        pci::size_bars(&mut space, &found.function)
    };
    for (slot, bar) in bars.iter_mut().zip(measured) {
        let Some(bar) = bar else { continue };
        let memory = !matches!(bar.kind, pci::BarKind::Io);
        let size = bar.size.unwrap_or(0);
        if memory && bar.address != 0 && bar.address % 4096 == 0 && size % 4096 == 0 {
            *slot = (bar.address, size / 4096);
        }
    }
    bars
}

impl DmaHost for Hw {
    fn pci_function(index: usize) -> Option<Function> {
        let state = STATE.lock();
        let found = state.functions.iter().flatten().nth(index)?;
        let function = &found.function;
        Some(Function {
            address: encode(function.address),
            ids: u64::from(function.vendor)
                | u64::from(function.device) << 16
                | u64::from(function.class & 0xff_ffff) << 32
                | u64::from(function.revision) << 56,
            state: state.mark(found),
            bars: found.bars,
        })
    }

    fn pci_virtio(address: u32, which: u64) -> Option<(u64, u64, u64, u64)> {
        let which = u8::try_from(which).ok()?;
        let mut state = STATE.lock();
        let index = state.index(address)?;
        let found = state.functions[index]?;
        let bars = if found.claimed {
            found.bars
        } else if found.probed {
            found.probe
        } else {
            let bars = measure_bars(&mut state, &found);
            if let Some(slot) = state.functions[index].as_mut() {
                slot.probed = true;
                slot.probe = bars;
            }
            bars
        };
        let found = state.functions[index]?;
        let space = state.ecam?;
        let mut bytes = [0; 6];
        for (slot, (_, pages)) in bytes.iter_mut().zip(bars) {
            *slot = pages.saturating_mul(4096);
        }
        let region = pci::virtio_of(&space, &found.function, bytes, which)?;
        let multiplier = match region.kind {
            pci::VirtioKind::Notify { multiplier } => u64::from(multiplier),
            _ => 0,
        };
        Some((u64::from(region.bar), region.offset, region.length, multiplier))
    }

    fn pci_quality(address: u32) -> Result<u64, u64> {
        let state = STATE.lock();
        let index = state.index(address).ok_or(abi::status::INVALID)?;
        let found = state.functions[index].expect("found");
        let mark = state.mark(&found);
        if found.spent || mark & (quality::CONFINED | quality::TRUSTED) == 0 {
            return Err(abi::status::NOT_PERMITTED);
        }
        Ok(mark & (quality::CONFINED | quality::WEAKER | quality::TRUSTED))
    }

    fn pci_prepare(address: u32) -> bool {
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return false;
        };
        let found = state.functions[index].expect("found");
        if found.spent || state.mark(&found) & (quality::CONFINED | quality::TRUSTED) == 0 {
            return false;
        }
        // The rule let it out from behind a root port: the port isolates it
        // and forwards for it before it is handed out, or it is not. On a
        // root bus, its device is asked again.
        match found.function.parent {
            Some(port) => state.prepare_port(port, &found.function),
            None => state.still_alone(index),
        }
    }

    fn pci_claimed(address: u32) {
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return;
        };
        let found = state.functions[index].expect("found");
        let at = found.function.address;
        let trusted = matches!(state.verdict(&found), Verdict::Trusted);
        // A confined function masters the bus only once it is attached.
        state.set_command(at, 0, 4);
        let bars = measure_bars(&mut state, &found);
        // Its registers answer from here on; a trusted function may master
        // the bus at once, since nothing would stop it anyway.
        state.set_command(at, if trusted { 2 | 4 } else { 2 }, 0);
        if let Some(found) = state.functions[index].as_mut() {
            found.claimed = true;
            found.bars = bars;
        }
    }

    fn pci_message(address: u32) -> Option<u32> {
        let mut state = STATE.lock();
        state.arm_message(address)
    }

    fn pci_message_drop(line: u32) {
        STATE.lock().drop_line(line);
    }

    fn pci_quiesce(address: u32) {
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return;
        };
        let at = state.functions[index].expect("found").function.address;
        state.set_command(at, 0, 4);
    }

    fn pci_released(address: u32) {
        let mut state = STATE.lock();
        state.drop_address(address);
        let Some(index) = state.index(address) else {
            return;
        };
        let at = state.functions[index].expect("found").function.address;
        state.set_command(at, 0, 4);
        if let Some(found) = state.functions[index].as_mut() {
            found.claimed = false;
            // Nothing resets it, so what its last holder left in it stays.
            found.spent = true;
        }
    }

    fn dma_levels() -> usize {
        usize::from(LEVELS.load(Relaxed))
    }

    fn dma_entry(frame: usize, write: bool) -> u64 {
        vtd::entry(frame as u64, write)
    }

    fn dma_table_entry(table: usize) -> u64 {
        vtd::table_entry(table as u64)
    }

    fn dma_entry_address(entry: u64) -> usize {
        vtd::entry_address(entry) as usize
    }

    fn dma_sync(table: usize) {
        if FLUSH.load(Relaxed) {
            flush_frame(table);
        }
    }

    fn dma_attach(address: u32, domain: u16, tables: usize) -> bool {
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return false;
        };
        let found = state.functions[index].expect("found");
        let at = found.function.address;
        let Verdict::Confined { unit, .. } = state.verdict(&found) else {
            return false;
        };
        if usize::from(domain) > SPACES {
            return false;
        }
        // Behind a root port: the port and the function are still as the
        // rule judged them, and the port as the claim set it up.
        if let Some(port) = found.function.parent
            && !state.port_unchanged(port, &found.function)
        {
            return false;
        }
        let levels = LEVELS.load(Relaxed);
        let Some(driven) = state.units[unit].as_mut() else {
            return false;
        };
        // Its bus's context table; `verdict` refuses a function with none.
        let Some(context) = driven.contexts.of(at.bus()) else {
            return false;
        };
        let function = at.requester_id() as u8;
        let attached = driven
            .unit
            .attach(&Mmio(driven.registers), &Frames, context, function, domain, tables as u64, levels)
            .is_ok();
        if attached {
            state.domains[usize::from(domain)] = Some(unit as u8);
            // Only now, when it reaches its windows and nothing else.
            state.set_command(at, 4, 0);
        }
        attached
    }

    fn dma_detach(address: u32, domain: u16) -> bool {
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return false;
        };
        let at = state.functions[index].expect("found").function.address;
        // First it stops asking; then what it asked is waited for.
        state.set_command(at, 0, 4);
        let Some(unit) = state.domains.get(usize::from(domain)).copied().flatten() else {
            return false;
        };
        let Some(driven) = state.units[usize::from(unit)].as_mut() else {
            return false;
        };
        let Some(context) = driven.contexts.of(at.bus()) else {
            return false;
        };
        let function = at.requester_id() as u8;
        let detached = driven
            .unit
            .detach(&Mmio(driven.registers), &Frames, context, function, domain)
            .is_ok();
        if detached {
            state.domains[usize::from(domain)] = None;
        }
        detached
    }

    fn dma_mapped(domain: u16, at: u64, pages: usize) -> bool {
        let mut state = STATE.lock();
        let Some(unit) = state.domains.get(usize::from(domain)).copied().flatten() else {
            return false;
        };
        state.units[usize::from(unit)].as_mut().is_some_and(|driven| {
            driven
                .unit
                .mapped(&Mmio(driven.registers), &Frames, domain, at, pages as u64)
                .is_ok()
        })
    }

    fn dma_unmapped(domain: u16, at: u64, pages: usize) -> bool {
        let mut state = STATE.lock();
        let Some(unit) = state.domains.get(usize::from(domain)).copied().flatten() else {
            return false;
        };
        state.units[usize::from(unit)].as_mut().is_some_and(|driven| {
            driven
                .unit
                .unmapped(&Mmio(driven.registers), &Frames, domain, at, pages as u64)
                .is_ok()
        })
    }

    fn dma_faults(address: u32) -> (u64, bool) {
        let mut state = STATE.lock();
        // Whether or not the interrupt has come, or still comes.
        state.collect();
        state
            .index(address)
            .and_then(|index| state.functions[index])
            .map_or((0, false), |found| (found.faults, found.quiet))
    }
}
