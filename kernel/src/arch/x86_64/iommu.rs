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
//!    Unless `shared-groups=off`, the other functions of each endpoint's
//!    isolation group are read too (`share::read`, `docs/iommu.md` 11.10).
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
use iommu::ports::{self, Device};
use iommu::rule::{self, Machine, Port, Tree, Unprepared, Verdict};
use iommu::ports::Decision;
use iommu::share::{self, Answer, Refusal, Stage, Unread};
use iommu::vtd::{self, CONTEXTS, Caps, Contexts, Interrupt, Memory, Registers};
use nacre_core::arch::Arch;
use nacre_core::dma::{Counts, DmaHost, Function, SPACES, quality};
use nacre_core::sync::SpinLock;
use pci::{Address, ConfigRead, ConfigWrite, Ecam, Header};

use crate::machine::Hw;
use crate::raw_cell::RawCell;

use core::arch::x86_64::__cpuid;

use super::{Console, DIRECT, acpi, ioapic, options, screen, timer};
use crate::window;

/// The functions kept: more are counted and not handed out.
pub(super) const FUNCTIONS: usize = 64;
/// The shared groups kept: each has two of the functions at least.
const GROUPS: usize = FUNCTIONS / 2;
/// What is said when a group did not stay as its claim needs it.
const GROUP_REFUSED: &str = "its group changed since boot, or a function did not stay switched off";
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

/// A unit's registers, at their address in the kernel's map, and how many
/// bytes of them the unit has.
struct Mmio(usize, usize);

impl Registers for Mmio {
    fn read32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.1 && offset % 4 == 0);
        // SAFETY: a register of a remapping unit: its page is below 4 GiB
        // and is not RAM, so the kernel maps it (`paging::init`); the
        // offset is in the page and aligned.
        unsafe { ((self.0 + offset) as *const u32).read_volatile() }
    }
    fn write32(&self, offset: usize, value: u32) {
        assert!(offset + 4 <= self.1 && offset % 4 == 0);
        // SAFETY: as in `read32`; `STATE` keeps a unit's sequences apart.
        unsafe { ((self.0 + offset) as *mut u32).write_volatile(value) }
    }
    fn read64(&self, offset: usize) -> u64 {
        assert!(offset + 8 <= self.1 && offset % 8 == 0);
        // SAFETY: as in `read32`.
        unsafe { ((self.0 + offset) as *const u64).read_volatile() }
    }
    fn write64(&self, offset: usize, value: u64) {
        assert!(offset + 8 <= self.1 && offset % 8 == 0);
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
            // taken back, the root port above one being handed out, and the
            // functions of its shared group that are switched off for it are
            // written (`claimed`, `set_command`, `prepare`, `share::claim`).
            unsafe { (register as *mut u32).write_volatile(value) };
        }
    }
}

/// A function found at boot.
#[derive(Clone, Copy)]
struct Found {
    function: pci::Function,
    /// What the rule read of it at boot (`rule::port`), and, for a bridge,
    /// whether `prepare` set it up or it refused.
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
    /// Its shared group, in `State::groups`.
    group: Option<u8>,
    /// Handed out as one function of a shared group, and then the base and
    /// bytes of each of its memory BARs, on which no window may lie.
    shared: bool,
    shadow: [(u64, u64); 6],
    /// A BAR of it was refused (`State::vet_bars`): it keeps no BAR, does not
    /// decode, and is not attached, for the boot.
    barred: bool,
    /// Claimed behind a root port that shares its device (`iommu::ports`).
    ported: bool,
    /// Said to be cut off, its port device having changed (`pci_cut`).
    cut: bool,
    faults: u64,
    /// Its faults are no longer recorded.
    quiet: bool,
}

/// A function's address as `PCI_INFO` gives it, written as lines name it.
struct Bdf(u32);

impl core::fmt::Display for Bdf {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        let a = self.0;
        write!(f, "{:04x}:{:02x}:{:02x}.{}", a >> 16, (a >> 8) & 0xff, (a >> 3) & 0x1f, a & 7)
    }
}

/// An isolation group of more than one function, which its members share.
#[derive(Clone, Copy)]
struct Grouped {
    group: share::Group,
    state: share::State,
    /// The functions a claim switched off, a bit for each function number:
    /// they stay off whatever the group is marked later.
    off: u64,
    /// The claimed function to cut off, and what was found (`pci_cut`).
    cut: Option<(u32, &'static str)>,
}

/// A unit the kernel drives.
struct Driven {
    registers: usize,
    /// The bytes of registers it has (at least a page).
    size: usize,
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
    groups: [Option<Grouped>; GROUPS],
    /// The devices of root ports that share one, each with an endpoint behind
    /// one of its ports: the only one to write these ports.
    ports: [Option<Device>; ports::DEVICES],
    /// The function whose BAR holds the screen: never switched off.
    screen: Option<Address>,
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
    groups: [None; GROUPS],
    ports: [None; ports::DEVICES],
    screen: None,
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

    /// The units the kernel drives and that have not failed.
    fn driven(&self) -> [bool; UNITS] {
        let mut driven = [false; UNITS];
        for (flag, unit) in driven.iter_mut().zip(&self.units) {
            *flag = unit.as_ref().is_some_and(|unit| !unit.unit.failed());
        }
        driven
    }

    /// The machine's IOMMU as the rules take it, `driven` being
    /// [`State::driven`].
    fn machine<'a>(&'a self, driven: &'a [bool; UNITS]) -> Machine<'a> {
        match &self.dmar {
            Some(dmar) => Machine::Units {
                dmar,
                driven: &driven[..dmar.units().len()],
                remapping: self.remapping,
            },
            None if self.unreadable => Machine::Unreadable,
            None => Machine::None,
        }
    }

    /// The port device of the root port above `function`, if it has one.
    fn device_of(&self, function: &pci::Function) -> Option<usize> {
        let port = function.parent?;
        self.ports.iter().position(|device| device.is_some_and(|device| device.holds(port)))
    }

    /// What the rules say of `found`: which of them it is under, and its
    /// answer (`ports::decide`).
    fn answer(&self, found: &Found) -> Decision {
        let driven = self.driven();
        let grouped = found.group.and_then(|group| self.groups[usize::from(group)].as_ref());
        let decision = ports::decide(
            &found.function,
            self.machine(&driven),
            &self.config,
            self,
            grouped.map(|grouped| &grouped.group),
            grouped.map_or(share::State::Free, |grouped| grouped.state),
            self.device_of(&found.function).and_then(|at| self.ports[at].as_ref()),
        );
        // A bus with no context table at the unit: its requests are refused
        // whatever is attached, so it is not handed out, and no port is
        // written for it.
        let tableless = |unit: usize| {
            self.units[unit]
                .as_ref()
                .is_none_or(|driven| driven.contexts.of(found.function.address.bus()).is_none())
        };
        let not_driven = Refusal::Rule(rule::Reason::NotDriven);
        match decision {
            Decision::Group(Answer::Alone(Verdict::Confined { unit, .. })) if tableless(unit) => {
                Decision::Group(Answer::Alone(Verdict::Refused(rule::Reason::NotDriven)))
            }
            Decision::Group(Answer::Shared { unit }) if tableless(unit) => {
                Decision::Group(Answer::Refused(not_driven))
            }
            Decision::Port(ports::Answer::Out { unit, .. }) if tableless(unit) => {
                Decision::Port(ports::Answer::Refused(ports::Refusal::Rule(rule::Reason::NotDriven)))
            }
            decision => decision,
        }
    }

    /// Claims `functions[index]`, which [`State::answer`] puts out behind a
    /// port that shares its device: the other ports are made safe and its own
    /// set up, and all of it read back (`ports::claim`).
    fn claim_port(&mut self, index: usize) -> Result<(), ports::Refusal> {
        const UNKNOWN: ports::Refusal = ports::Refusal::Changed;
        let found = self.functions[index].ok_or(UNKNOWN)?;
        let at = self.device_of(&found.function).ok_or(UNKNOWN)?;
        let mut device = self.ports[at].ok_or(UNKNOWN)?;
        let mut space = self.ecam.ok_or(UNKNOWN)?;
        let driven = self.driven();
        let result = ports::claim(
            &mut space,
            &found.function,
            self.machine(&driven),
            &self.config,
            &*self,
            &mut device,
        );
        self.ports[at] = Some(device);
        result
    }

    /// Before `function`, claimed behind a port that shares its device, is
    /// attached: the ports are as the claim left them, and it and its port as
    /// at boot (`ports::attach`).
    fn port_attach(&mut self, function: &pci::Function) -> bool {
        let (Some(space), Some(at)) = (self.ecam, self.device_of(function)) else {
            return false;
        };
        let Some(mut device) = self.ports[at] else {
            return false;
        };
        let result = ports::attach(&space, function, &*self, &mut device);
        self.ports[at] = Some(device);
        result.is_ok()
    }

    /// Runs `f` on the claim of `functions[index]`, a member of a group:
    /// `share::claim` or `share::attach`. What they learn of the root port and
    /// of the group is kept, and a group that turns out changed after a claim
    /// has its claimed function marked to be cut off.
    fn with_claim(
        &mut self,
        index: usize,
        f: impl FnOnce(&mut Space, share::Claim, &mut share::State, &dyn Fn(Address) -> bool) -> Result<(), Refusal>,
    ) -> Result<(), Refusal> {
        const UNKNOWN: Refusal = Refusal::Changed;
        let found = self.functions[index].ok_or(UNKNOWN)?;
        let group = usize::from(found.group.ok_or(UNKNOWN)?);
        let mut grouped = self.groups[group].ok_or(UNKNOWN)?;
        let mut space = self.ecam.ok_or(UNKNOWN)?;
        let mut port = match found.function.parent {
            Some(parent) => {
                let at = self.index(encode(parent)).ok_or(UNKNOWN)?;
                let port = self.functions[at].ok_or(UNKNOWN)?;
                Some((at, port.function, port.port))
            }
            None => None,
        };
        let before = grouped.state;
        let screen = self.screen;
        let claim = share::Claim {
            function: &found.function,
            port: port.as_mut().map(|(_, function, facts)| (&*function, facts)),
            group: &grouped.group,
        };
        let result = f(&mut space, claim, &mut grouped.state, &|at| Some(at) == screen);
        if let Some((at, _, facts)) = port
            && let Some(port) = self.functions[at].as_mut()
        {
            port.port = facts;
        }
        // Switched off by a claim that took, or by one that did not and still
        // left them off.
        let owner = match (before, grouped.state) {
            (_, share::State::Claimed(owner)) => Some(owner),
            (share::State::Free, share::State::Marked)
                if share::held(&space, &share::plan(&grouped.group, found.function.address)) =>
            {
                Some(found.function.address)
            }
            _ => None,
        };
        if let Some(owner) = owner {
            grouped.off = grouped
                .group
                .members()
                .filter(|member| member.at != owner)
                .fold(0, |mask, member| mask | 1 << member.at.function());
        }
        if let share::State::Claimed(owner) = before
            && grouped.state == share::State::Marked
        {
            let held = share::held(&space, &share::plan(&grouped.group, owner));
            let why = if held {
                "its group is no longer as it was at boot"
            } else {
                "a function held off was found switched on again"
            };
            grouped.cut = Some((encode(owner), why));
        }
        self.groups[group] = Some(grouped);
        result
    }

    /// What the registers of the xHCI at `at` say of the firmware
    /// (`share::usb_check`), with its command register and its first BAR for
    /// the line that says so. They are read where it decodes them, as the
    /// firmware left it; where they cannot be read, it has not let go.
    /// Nothing is written.
    fn usb_check(&self, at: Address, interface: u8) -> (share::Usb, u16, u64) {
        let Some(space) = self.ecam else {
            return (share::Usb::unread(Unread::NoBar), 0, 0);
        };
        let command = space.read(at, 4) as u16;
        let low = space.read(at, 0x10);
        // A memory BAR, of 32 or 64 bits.
        let wide = low & 6 == 4;
        let high = if wide { space.read(at, 0x14) } else { 0 };
        let bar = u64::from(high) << 32 | u64::from(low);
        let base = bar & !0xf;
        // The registers are whole pages, inside what the processor can
        // address: an entry past that would fault. The first page here, the
        // others where they are judged.
        let width = __cpuid(0x8000_0008).eax & 0xff;
        let past = base.saturating_add(4096) > 1 << width.min(52);
        let why = if command & 2 == 0 {
            Some(Unread::NotDecoding)
        } else if low & 1 != 0 || base == 0 || base % 4096 != 0 {
            Some(Unread::NoBar)
        } else if past {
            Some(Unread::TooHigh)
        } else {
            None
        };
        if let Some(why) = why {
            return (share::Usb::unread(why), command, bar);
        }
        // Its size is not known before the claim, since measuring writes, and
        // another controller's registers may begin 16 KiB further on. So what
        // is judged is the range from its base to the end of the page that is
        // read, just before, and not all that might be: with the base in it, a
        // neighbour that begins in between is met too. The value read above is
        // the one judged and the one used.
        let refused = core::cell::Cell::new(false);
        // Bytes from the base that were judged good.
        let good = core::cell::Cell::new(0);
        let read = share::usb_check(interface, |offset| {
            assert!(offset + 4 <= share::USB_REGISTERS && offset % 4 == 0);
            let place = base as usize + offset;
            let page = place & !4095;
            let bytes = page + 4096 - base as usize;
            if refused.get() || bytes > good.get() && self.judge_span(at, (base, bytes as u64), &[]).is_err() {
                refused.set(true);
                return u32::MAX;
            }
            good.set(good.get().max(bytes));
            window::with_registers(0, page, |page| {
                // SAFETY: a memory BAR that its function decodes: device
                // registers, mapped uncached for this read, and the offset is
                // in the page. Only read.
                unsafe { page.add(place & 4095).cast::<u32>().read_volatile() }
            })
        });
        if refused.get() {
            return (share::Usb::unread(Unread::OnMemory), command, bar);
        }
        (read, command, bar)
    }

    /// Reads the group of `functions[index]` again, once a member of it has
    /// been claimed (`share::attach`).
    fn look(&mut self, index: usize) -> Result<(), Refusal> {
        self.with_claim(index, |space, claim, state, used| share::attach(&*space, claim, state, used))
    }

    /// Before `function` is handed out: what the claim rests on, the root port
    /// above it or on a root bus the function itself, is checked and set up
    /// (`rule::prepare`), and marked if that refuses it for the boot.
    fn prepare(&mut self, function: &pci::Function) -> Result<(), Unprepared> {
        let holder = function.parent.unwrap_or(function.address);
        let found = self.functions.iter_mut().flatten().find(|found| found.function.address == holder);
        let (Some(mut space), Some(found)) = (self.ecam, found) else {
            return Err(Unprepared::Port);
        };
        rule::prepare(&mut space, &found.function, function, &mut found.port)
    }

    /// Before `endpoint`, behind the root port at `port`, is attached: the
    /// port was set up (`prepare`), and it and the endpoint still read as then
    /// (`rule::unchanged`). Else the port is marked, and nothing behind it is
    /// handed out this boot.
    fn port_unchanged(&mut self, port: Address, endpoint: &pci::Function) -> bool {
        let found = self.functions.iter_mut().flatten().find(|found| found.function.address == port);
        let (Some(space), Some(found)) = (self.ecam, found) else {
            return false;
        };
        let facts = &mut found.port;
        facts.refused |= !facts.isolated || !rule::unchanged(&space, &found.function, endpoint, facts);
        !facts.refused
    }

    /// The `quality` bits of a function, with why it is not handed out.
    fn mark(&self, found: &Found) -> u64 {
        let refused = |code: u64| code << quality::REASON_SHIFT;
        let confined = |weaker| quality::CONFINED | if weaker { quality::WEAKER } else { 0 };
        let rule = match self.answer(found) {
            Decision::Group(Answer::Alone(Verdict::Confined { weaker, .. })) => confined(weaker),
            Decision::Port(ports::Answer::Out { weaker, .. }) => confined(weaker),
            // A shared group is refused without interrupt remapping.
            Decision::Group(Answer::Shared { .. }) => quality::CONFINED | quality::SHARED,
            Decision::Group(Answer::Alone(Verdict::Trusted)) => quality::TRUSTED,
            Decision::Group(Answer::Alone(Verdict::Refused(reason))) => refused(reason as u64),
            Decision::Group(Answer::Refused(refusal)) => refused(refusal.code()),
            Decision::Port(ports::Answer::Refused(refusal)) => refused(refusal.code()),
            // `decide` never gives it: today's answers are the group's.
            Decision::Port(ports::Answer::Alone(_)) => refused(rule::Reason::SharedPort as u64),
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
            let registers = Mmio(driven.registers, driven.size);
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
                Mmio(driven.registers, driven.size).write32(0x38, 1 << 31);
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
    /// Its registers lie on RAM or on the interrupt window.
    Window(&'static str),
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
    // The table's size: a page at least, and no more than the 32 KiB that a
    // unit's registers can lie in, the fault records and the IOTLB included.
    let size = (described.size as usize).clamp(4096, 0x8000);
    if described.base.checked_add(size as u64).is_none_or(|end| end > FOUR_GIB) {
        return Err(Left::Address);
    }
    // Registers the firmware's table names must not be memory.
    super::efi::firmware_window(described.base, described.size.max(4096)).map_err(|why| Left::Window(why.why()))?;
    if reserved {
        return Err(Left::Reserved);
    }
    let registers = DIRECT + described.base as usize;
    let caps = Caps::read(&Mmio(registers, size));
    caps.usable(SPACES as u32).map_err(Left::Refused)?;
    caps.within(size).map_err(Left::Refused)?;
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
            // refused (`State::answer`).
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
    unit.start(&Mmio(registers, size), &Frames, root, queue).map_err(Left::Failed)?;
    // Faults interrupt core 0, as a message in the compatibility format,
    // which a unit's own messages keep whatever is remapped (5.1.6).
    // An ID past 8 bits, which only x2APIC mode has, takes its bits 31:8 in
    // the Fault Event Upper Address register (044h), and the address register
    // the low 8: Intel VT-d specification rev. 4.0 (D51397-015), 5.1.6.2 and
    // 11.4.7.5. Below 256 the upper register is written 0.
    let core = timer::apic_id_of(0);
    unit.fault_interrupt(
        &Mmio(registers, size),
        0xfee0_0000 | (core & 0xff) << 12,
        core & !0xff,
        ioapic::VECTOR as u32 + FAULT_LINE,
    );
    Ok(Driven {
        registers,
        size,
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
    let mut config = Config::parse(options::bytes());
    // `off` compiled in stands whatever a file says: it only narrows. So
    // does a file that was cut, or opened and not read.
    if options::cut() || !Config::parse(options::built_in()).shared_groups() {
        config.no_sharing();
    }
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
        .filter(|ecam| match super::efi::firmware_window(ecam.base(), ecam.size()) {
            Ok(()) => true,
            Err(why) => {
                // No configuration space, no functions: nothing is handed out.
                let _ = writeln!(Console, "pci: configuration window at {:#x} left alone: {}", ecam.base(), why.why());
                false
            }
        })
        .map(Space);
    if let Some(Space(window)) = ecam {
        // The firmware's word for how many buses there are: a BAR that lies in
        // it is refused as on registers the kernel uses, whether or not the
        // chipset decodes that many.
        let _ = writeln!(
            Console,
            "pci: configuration window at {:#x} for {:#x}, buses {}..={} (BARs on it are refused)",
            window.base(),
            window.size(),
            window.first_bus(),
            window.last_bus()
        );
    }
    if ecam.is_some() {
        // What a BAR may lie in is not told apart by kind alone: the ranges
        // firmware lists as reserved or as I/O are in the log, so that a
        // refusal that was wrong is plain to read beside them.
        let mut said = 0;
        super::efi::windows(|kind, base, bytes, attributes| {
            said += 1;
            if said <= 24 {
                let name = match kind {
                    0 => "reserved",
                    11 => "memory-mapped I/O",
                    _ => "I/O port space",
                };
                let _ = writeln!(Console, "pci: firmware lists {name} at {base:#x} for {bytes:#x} (attributes {attributes:#x})");
            }
        });
        if said > 24 {
            let _ = writeln!(Console, "pci: ... and {} more such ranges", said - 24);
        }
    }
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
                        ported: false,
                        cut: false,
                        group: None,
                        shared: false,
                        shadow: [(0, 0); 6],
                        barred: false,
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
        if let Some(space) = ecam {
            state.screen = screen_function(&space, &state.functions);
            if state.config.shared_groups() {
                read_groups(&space, &mut state);
                #[cfg(feature = "qemu-port-bars-test")]
                drop_qemu_port_bars(&space, &state);
                read_ports(&space, &mut state);
            }
        }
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
                let group = |function: &pci::Function| {
                    let found = &state.functions[state.index(encode(function.address))?]?;
                    state.groups[usize::from(found.group?)].as_ref().map(|grouped| &grouped.group)
                };
                let device = |function: &pci::Function| state.ports[state.device_of(function)?].as_ref();
                // Today's buses, then the shared cards', then those behind
                // ports that share a device.
                ports::context_buses(dmar, &config, &*state, group, device, n, |bus| {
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
                        Left::Window(why) => why,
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
                        let registers = Mmio(driven.registers, driven.size);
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
                let registers = Mmio(driven.registers, driven.size);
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
    let usb = cfg!(any(feature = "usb", feature = "full"));
    let ignored = config.ignored + if usb { 0 } else { config.usb_words };
    if ignored != 0 {
        let _ = writeln!(Console, "options: {ignored} words not understood");
    }

    let mut state = STATE.lock();
    state.dmar = dmar;
    state.unreadable = unreadable;
    state.units = units;
    state.remapping = remapping;
    state.apics = apics;
    // A group of which the rule says nothing of its own, behind a bridge
    // that is not a root port alone in its device, is forgotten.
    for n in 0..GROUPS {
        let says = state.functions.iter().flatten().any(|found| {
            found.group == Some(n as u8)
                && matches!(state.answer(found), Decision::Group(Answer::Shared { .. } | Answer::Refused(_)))
        });
        if !says {
            state.groups[n] = None;
            for found in state.functions.iter_mut().flatten() {
                if found.group == Some(n as u8) {
                    found.group = None;
                }
            }
        }
    }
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
    if !config.shared_groups() {
        let _ = writeln!(
            Console,
            "pci: shared groups are off (shared-groups=off): a function that shares its device or root port is not handed out"
        );
    }
    // One group at a time: all of them would be too much for the boot stack.
    for n in 0..GROUPS {
        let said = {
            let state = STATE.lock();
            state.groups[n].and_then(|grouped| {
                // Of a member that could be the one claimed, if there is one.
                let members = || state.functions.iter().flatten().filter(|found| found.group == Some(n as u8));
                let member = members()
                    .find(|found| share::may_hand_out(found.function.class))
                    .or_else(|| members().next());
                member.map(|found| match state.answer(found) {
                    Decision::Group(answer) => (grouped.group, answer),
                    // A group behind such a port was forgotten above.
                    Decision::Port(_) => (grouped.group, Answer::Alone(Verdict::Refused(rule::Reason::SharedPort))),
                })
            })
        };
        if let Some((group, answer)) = said {
            report_group(&group, answer);
        }
    }
    report_ports();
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

/// The function whose BAR holds the screen: of the memory BARs that begin at
/// or below it, and near, the one that begins last. No register is written.
fn screen_function(space: &Space, functions: &[Option<Found>; FUNCTIONS]) -> Option<Address> {
    let shown = screen::extent()?.0 as u64;
    functions
        .iter()
        .flatten()
        .flat_map(|found| {
            let at = found.function.address;
            pci::read_bars(space, &found.function)
                .into_iter()
                .flatten()
                .filter(|bar| !matches!(bar.kind, pci::BarKind::Io))
                .map(move |bar| (bar.address, at))
        })
        .filter(|&(base, _)| base <= shown && shown - base < 1 << 28)
        .max_by_key(|&(base, _)| base)
        .map(|(_, at)| at)
}

/// Reads the isolation group of each endpoint found, and keeps those of more
/// than one function, once each. No register is written.
fn read_groups(space: &Space, state: &mut State) {
    let mut count = 0;
    let screen = state.screen;
    for index in 0..FUNCTIONS {
        let Some(found) = state.functions[index] else { continue };
        let function = found.function;
        if found.group.is_some() || !matches!(function.header, Header::Endpoint { .. }) {
            continue;
        }
        let port = match function.parent {
            Some(parent) => {
                let Some(port) = state.index(encode(parent)).and_then(|at| state.functions[at]) else {
                    continue;
                };
                Some(port.function)
            }
            None => None,
        };
        let Some(group) = share::read(space, &function, port.as_ref(), |at| Some(at) == screen) else {
            continue;
        };
        if group.members().count() < 2 || count == GROUPS {
            // With no room a group is as if not known: the old rule, which
            // hands out none of a shared one.
            continue;
        }
        for other in state.functions.iter_mut().flatten() {
            if other.function.parent == group.port && group.member(other.function.address).is_some() {
                other.group = Some(count as u8);
            }
        }
        state.groups[count] = Some(Grouped { group, state: share::State::Free, off: 0, cut: None });
        count += 1;
    }
}

/// A test build's only: QEMU's root ports have a BAR, for their own message
/// interrupts, which the rule of ports that share a device refuses and no
/// option of QEMU takes away. It is cleared, so that the rest of the rule can
/// be run there. Only QEMU's port is written (`1b36:000c`).
#[cfg(feature = "qemu-port-bars-test")]
fn drop_qemu_port_bars(space: &Space, state: &State) {
    let mut space = *space;
    for found in state.functions.iter().flatten() {
        if (found.function.vendor, found.function.device) == (0x1b36, 0x000c) {
            space.write(found.function.address, 0x10, 0);
        }
    }
    let _ = writeln!(Console, "pci: PORTS TEST: the BARs of QEMU's root ports are cleared");
}

/// Reads the device of each root port that shares one and has an endpoint
/// behind it (`Device::read`). No register is written.
fn read_ports(space: &Space, state: &mut State) {
    let mut count = 0;
    for index in 0..FUNCTIONS {
        let Some(found) = state.functions[index] else { continue };
        let Some(port) = ports::shared_port(&found.function, &*state) else { continue };
        if count == ports::DEVICES || state.ports.iter().flatten().any(|device| device.holds(port)) {
            continue;
        }
        if let Some(device) = Device::read(space, &*state, port) {
            state.ports[count] = Some(device);
            count += 1;
        }
    }
}

/// One line for each device of root ports with an endpoint behind it, and one
/// for each endpoint behind a lone root port without ACS
/// (docs/design-shared-ports.md 6.4). The lock is not held while printing.
fn report_ports() {
    for n in 0..ports::DEVICES {
        let said = {
            let state = STATE.lock();
            state.ports[n].map(|device| {
                let out = state.functions.iter().flatten().any(|found| {
                    matches!(state.answer(found), Decision::Port(ports::Answer::Out { .. }))
                        && state.device_of(&found.function) == Some(n)
                });
                (device, out)
            })
        };
        let Some((device, out)) = said else { continue };
        let Some(at) = device.address() else { continue };
        let _ = writeln!(
            Console,
            "pci {:04x}:{:02x}:{:02x}: {}{device}",
            at.segment(),
            at.bus(),
            at.device(),
            if out { "" } else { "not separated, nothing behind them is handed out: " }
        );
    }
    for index in 0..FUNCTIONS {
        let said = {
            let state = STATE.lock();
            state.functions[index].and_then(|found| {
                let port = found.function.parent?;
                let facts = state.port(port);
                (matches!(found.function.header, Header::Endpoint { .. })
                    && rule::alone(&*state, port)
                    && facts.root
                    && facts.acs.is_none())
                .then_some((port, found.function.address))
            })
        };
        if let Some((port, function)) = said {
            let _ = writeln!(
                Console,
                "pci {}: no ACS: nothing shows that {:02x}:{:02x}.{} cannot reach devices behind other root ports",
                Bdf(encode(port)),
                function.bus(),
                function.device(),
                function.function()
            );
        }
    }
}

/// One line for a group of more than one function: what may be claimed of it
/// and what is then switched off, or why it is not shared.
fn report_group(group: &share::Group, answer: Answer) {
    let Some(first) = group.members().next().map(|member| member.at) else {
        return;
    };
    let _ = write!(
        Console,
        "pci {:04x}:{:02x}:{:02x}.{}: ",
        first.segment(),
        first.bus(),
        first.device(),
        first.function()
    );
    match answer {
        Answer::Shared { unit } => {
            let _ = write!(
                Console,
                "SHARED GROUP: confined by unit {unit}, but functions of one device may reach each other; one of them may be claimed, the others are then held off:"
            );
            for (n, member) in group.members().enumerate() {
                let (vendor, device) = member.ids();
                let _ = write!(
                    Console,
                    "{} {:02x}:{:02x}.{} {vendor:04x}:{device:04x} class {:06x}{}",
                    if n == 0 { "" } else { "," },
                    member.at.bus(),
                    member.at.device(),
                    member.at.function(),
                    member.class(),
                    if share::may_hand_out(member.class()) { "" } else { " (held off only)" },
                );
            }
            let _ = writeln!(Console);
        }
        Answer::Refused(Refusal::HeldOff) => {
            let _ = writeln!(
                Console,
                "group not shared: none of its functions is of a kind that may be handed out (reason {})",
                Refusal::HeldOff.code()
            );
        }
        Answer::Refused(refusal) => {
            let _ = writeln!(Console, "group not shared: {refusal} (reason {})", refusal.code());
        }
        Answer::Alone(_) => {
            let _ = writeln!(Console, "group not shared: today's rule");
        }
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
        &Mmio(driven.registers, driven.size),
        &Frames,
        driven.table,
        line as usize,
        Some(entry),
    );
}

impl State {
    /// One message for the claimed function `address`. The line it raises.
    fn arm_message(&mut self, address: u32, msi: bool) -> Option<u32> {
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
        let (registers, size) = {
            let driven = self.units[unit].as_ref()?;
            (driven.registers, driven.size)
        };
        if self.units[unit].as_mut()?.unit.interrupt(
            &Mmio(registers, size),
            &Frames,
            table,
            line as usize,
            Some(entry),
        ).is_err() {
            return None;
        }
        if !program_message(self, index, line, msi) {
            let _ = self.units[unit].as_mut()?.unit.interrupt(
                &Mmio(registers, size),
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
                &Mmio(driven.registers, driven.size),
                &Frames,
                driven.table,
                armed.line as usize,
                None,
            );
        }
    }
}

/// Writes the message address into the function's MSI or MSI-X capability.
fn program_message(state: &mut State, index: usize, line: u32, msi: bool) -> bool {
    let Some(found) = state.functions[index] else {
        return false;
    };
    let programmed = vtd::message_address(line as u16);
    let Some(space) = state.ecam.as_mut() else {
        return false;
    };
    let place = pci::arm_message(
        space,
        &found.function,
        programmed,
        0,
        if msi { pci::MessageKind::Msi } else { pci::MessageKind::MsixFirst },
    );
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
        .interrupt(&Mmio(driven.registers, driven.size), &Frames, driven.table, line as usize, Some(entry));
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
            && !found.barred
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
    if counts.shared != 0 {
        let _ = writeln!(
            Console,
            "dma: {} of them SHARED: the other functions of their groups were held off",
            counts.shared
        );
    }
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

/// Memory BARs as `(base, pages)`, those that whole pages make, and as
/// `(base, bytes)`, all of them. The screen's are left unmeasured: sizing
/// writes the BAR registers (`pci::size_bars`).
///
/// The third is a bit for each memory BAR whose size is not known (the
/// screen's): `all` has a page for it, and `State::vet_bars` refuses it.
#[allow(clippy::type_complexity)]
fn measure_bars(state: &mut State, found: &Found) -> ([(u64, u64); 6], [(u64, u64); 6], u8) {
    let mut bars = [(0, 0); 6];
    let mut all = [(0, 0); 6];
    let mut unknown = 0u8;
    let Some(mut space) = state.ecam else {
        return (bars, all, unknown);
    };
    let unmeasured = pci::read_bars(&space, &found.function);
    let screen = state.screen == Some(found.function.address);
    let measured = if screen {
        unmeasured
    } else {
        pci::size_bars(&mut space, &found.function)
    };
    for (n, ((slot, whole), bar)) in bars.iter_mut().zip(&mut all).zip(measured).enumerate() {
        let Some(bar) = bar else {
            // A memory BAR that is set and was not sized (a mask with holes,
            // or none) is not given out: it counts as of no known size.
            if let Some(set) = unmeasured[n]
                .filter(|set| !matches!(set.kind, pci::BarKind::Io) && set.address != 0)
            {
                *whole = (set.address, pci::at_most(set.address));
                unknown |= 1 << n;
            }
            continue;
        };
        let memory = !matches!(bar.kind, pci::BarKind::Io);
        let size = bar.size.unwrap_or(0);
        if memory && bar.address != 0 {
            // A size not known is taken as a page at most (`pci::at_most`).
            // Its true size: `pci::judge` rounds to pages, and a BAR of 128
            // bytes does not reach into the next page.
            *whole = (bar.address, if size == 0 { pci::at_most(bar.address) } else { size });
            if size == 0 {
                unknown |= 1 << n;
            }
        }
        if memory && bar.address != 0 && bar.address % 4096 == 0 && size % 4096 == 0 {
            *slot = (bar.address, size / 4096);
        }
    }
    (bars, all, unknown)
}

/// The memory BARs `function` has as they stand in its registers now, as base
/// and bytes (a page at most, its size being unmeasured): what other
/// functions' ranges are taken to be when they have not been measured.
fn programmed(space: &Space, function: &pci::Function) -> [pci::Span; 6] {
    let mut spans = [(0, 0); 6];
    // A function that does not decode memory holds nothing: each is judged at
    // its own claim.
    if space.read(function.address, 4) & 2 == 0 {
        return spans;
    }
    for (span, bar) in spans.iter_mut().zip(pci::read_bars(space, function)) {
        if let Some(bar) = bar.filter(|bar| !matches!(bar.kind, pci::BarKind::Io) && bar.address != 0) {
            *span = (bar.address, bar.size.unwrap_or_else(|| pci::at_most(bar.address)));
        }
    }
    spans
}

/// " (on {base}..{end})" for the log, or nothing.
struct MetRange(Option<pci::Span>);

impl core::fmt::Display for MetRange {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.0 {
            Some((base, bytes)) => write!(f, " (on {base:#x} for {bytes:#x})"),
            None => Ok(()),
        }
    }
}

impl State {
    /// Registers the kernel itself uses, which no BAR may lie on: the interrupt
    /// window, the I/O APICs, the remapping units, the configuration window
    /// and the HPET. Unused places are empty.
    fn machine_spans(&self) -> [pci::Span; 24] {
        let mut spans = [(0, 0); 24];
        let mut used = 0;
        let mut add = |span: pci::Span| {
            if let Some(slot) = spans.get_mut(used) {
                *slot = span;
                used += 1;
            }
        };
        add((0xfee0_0000, 0x10_0000));
        // The screen's frame buffer, whose strip the kernel draws in.
        if let Some((base, bytes)) = screen::extent() {
            add((base as u64, bytes as u64));
        }
        for i in 0..4 {
            if let Some(base) = ioapic::registers(i) {
                add((base, 4096));
            }
        }
        for unit in self.dmar.iter().flat_map(|dmar| dmar.units()) {
            add((unit.base, unit.size.max(4096)));
        }
        if let Some(space) = self.ecam {
            add((space.0.base(), space.0.size()));
        }
        // The HPET's address is in its table's address structure.
        let mut hpet = [0u8; 56];
        if acpi::copy_table(b"HPET", &mut hpet).is_ok() && hpet[44] == 0 {
            let base = u64::from_le_bytes(hpet[48..56].try_into().expect("eight bytes"));
            add((base, 4096));
        }
        spans
    }

    /// Whether the range `span`, as the function at `at` has it, may be used:
    /// not RAM of any kind, not the kernel's own registers, not another
    /// function's BAR. `own` are the other BARs of the same function. The one
    /// place that decides (`pci::judge`).
    fn judge_span(
        &self,
        at: Address,
        span: pci::Span,
        own: &[pci::Span],
    ) -> Result<(), (pci::Refusal, Option<pci::Span>)> {
        let machine = self.machine_spans();
        let others = self.functions.iter().flatten().filter(|found| found.function.address != at);
        let others = others.flat_map(|found| {
            if found.shadow.iter().any(|&(_, bytes)| bytes != 0) {
                found.shadow
            } else if let Some(space) = &self.ecam {
                // Read and not measured: beside a BAR of less than a page it
                // counts by where it begins (`pci::unmeasured_beside`).
                programmed(space, &found.function).map(|other| pci::unmeasured_beside(span, other))
            } else {
                [(0, 0); 6]
            }
        });
        // Nor past what the processor can address: an entry for it would set
        // reserved bits.
        let width = __cpuid(0x8000_0008).eax & 0xff;
        if u128::from(span.0) + u128::from(span.1) > 1u128 << width.clamp(32, 52) {
            return Err((pci::Refusal::Wraps, None));
        }
        pci::judge_met(span, super::efi::ram_spans(true), machine, others.chain(own.iter().copied()))
    }

    /// Decides, once, which of the function `index`'s measured BARs are given
    /// out (`pci::judge`): a refused one is taken off `bars`, as if the function
    /// had none there. The first refusal, as the BAR's number and why; the
    /// function is then `barred`, and so is any other claimed function whose
    /// BAR the refused one lies on, and neither is given out.
    fn vet_bars(
        &mut self,
        index: usize,
        bars: &mut [(u64, u64); 6],
        all: &[(u64, u64); 6],
        unknown: u8,
    ) -> Option<(usize, pci::Refusal, pci::Span, Option<pci::Span>)> {
        let at = self.functions[index]?.function.address;
        if let Some(found) = self.functions[index].as_mut() {
            found.barred = false;
        }
        let mut first = None;
        for n in 0..6 {
            if all[n].1 == 0 {
                continue;
            }
            let own: [pci::Span; 6] = core::array::from_fn(|m| if m == n { (0, 0) } else { all[m] });
            let span = if unknown & 1 << n != 0 { (all[n].0, 0) } else { all[n] };
            let Err((why, met)) = self.judge_span(at, span, &own) else {
                continue;
            };
            bars[n] = (0, 0);
            first.get_or_insert((n, why, all[n], met));
            if why == pci::Refusal::Neighbour {
                // The other one is not given out either.
                let clashing = |found: &Found| {
                    let theirs = if found.shadow.iter().any(|&(_, bytes)| bytes != 0) {
                        found.shadow
                    } else {
                        [(0, 0); 6]
                    };
                    pci::judge(all[n], [], [], theirs).is_err()
                };
                for found in self.functions.iter_mut().flatten() {
                    if found.function.address != at && found.claimed && clashing(found) {
                        found.barred = true;
                        found.bars = [(0, 0); 6];
                    }
                }
            }
        }
        if first.is_some() {
            if let Some(found) = self.functions[index].as_mut() {
                found.barred = true;
            }
        }
        first
    }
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
            // Measuring turns a function's decoding off and writes its BARs,
            // and drivers may be running behind a port: only a virtio
            // endpoint that may be handed out is measured.
            if !matches!(found.function.header, Header::Endpoint { .. })
                || found.function.vendor != 0x1af4
                || state.mark(&found) & (quality::CONFINED | quality::TRUSTED) == 0
            {
                return None;
            }
            // A member of a shared group is not measured before it is
            // claimed: the claim comes first.
            // Nor is one measured while another member is claimed.
            let taken = found
                .group
                .and_then(|group| state.groups[usize::from(group)])
                .is_some_and(|grouped| grouped.state != share::State::Free);
            // Nor a USB controller, ever: measuring writes it, and nothing
            // may before its firmware's switches were read (`pci_prepare`).
            if found.function.class >> 8 == 0x0c03 {
                return None;
            }
            if taken || found.group.is_some() && !matches!(state.answer(&found), Decision::Group(Answer::Alone(_))) {
                return None;
            }
            let (bars, ..) = measure_bars(&mut state, &found);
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
        let mut state = STATE.lock();
        let index = state.index(address).ok_or(abi::status::INVALID)?;
        // A claim of another function of a claimed group is where a function
        // found switched on again is seen: it is read again.
        let claimed = state.functions[index]
            .and_then(|found| state.groups[usize::from(found.group?)])
            .is_some_and(|grouped| {
                matches!(grouped.state, share::State::Claimed(owner) if encode(owner) != address)
            });
        if claimed {
            let _ = state.look(index);
        }
        let found = state.functions[index].expect("found");
        let mark = state.mark(&found);
        if found.spent || mark & (quality::CONFINED | quality::TRUSTED) == 0 {
            return Err(abi::status::NOT_PERMITTED);
        }
        Ok(mark & (quality::CONFINED | quality::WEAKER | quality::TRUSTED | quality::SHARED))
    }

    fn pci_prepare(address: u32, log: &dyn Fn(core::fmt::Arguments)) -> Result<(), &'static str> {
        const CHANGED: &str = "it is no longer handed out";
        // Before anything is written, to the function, its port or its
        // neighbours: what the firmware says of every USB controller a claim
        // writes.
        let mut asked = [None; share::MEMBERS + 1];
        {
            let state = STATE.lock();
            let index = state.index(address).ok_or(CHANGED)?;
            let found = state.functions[index].expect("found");
            if found.spent || state.mark(&found) & (quality::CONFINED | quality::TRUSTED) == 0 {
                return Err(CHANGED);
            }
            let grouped = found.group.and_then(|group| state.groups[usize::from(group)].as_ref());
            let shared = matches!(state.answer(&found), Decision::Group(Answer::Shared { .. }));
            let ask = share::usb_to_ask(
                &found.function,
                grouped.filter(|_| shared).map(|grouped| &grouped.group),
                grouped.map_or(share::State::Free, |grouped| grouped.state),
            );
            for (slot, function) in asked.iter_mut().zip(ask) {
                *slot = Some(function);
            }
        }
        // The lock is not held while a line is logged. Each line is out before
        // the stage it names, so that the last one says where a machine
        // stopped. A report looks for the lines that begin `pci usb-switches `,
        // and stores a record at the last line before the writes.
        const FIRMWARES: &str = "a USB controller it would write to may still be the firmware's (docs/iommu.md 11.10)";
        let claim = Bdf(address);
        let refused = |at: Address, (read, command, bar): (share::Usb, u16, u64), when: &str| {
            let of = Bdf(encode(at));
            log(format_args!("pci usb-switches REFUSED {of}: {read}{when}"));
            match read.operational {
                Some(registers) => log(format_args!(
                    "pci usb-switches REFUSED {of}: {registers}; command {command:#06x}, BAR {bar:#018x}"
                )),
                None => log(format_args!("pci usb-switches REFUSED {of}: command {command:#06x}, BAR {bar:#018x}")),
            }
        };
        let say = |stage: Stage<(share::Usb, u16, u64)>| match stage {
            Stage::Reading(at) => {
                log(format_args!("pci usb-switches {}: reading, for the claim of {claim}", Bdf(encode(at))));
            }
            Stage::Read(at, (read, command, bar)) if !read.let_go => refused(at, (read, command, bar), ""),
            Stage::Read(at, (read, ..)) => {
                let of = Bdf(encode(at));
                // USBCMD and USBSTS, if they were read.
                match read.operational {
                    Some(registers) => log(format_args!("pci usb-switches {of}: {read}; {registers}")),
                    None => log(format_args!("pci usb-switches {of}: {read}")),
                }
            }
            Stage::Writing => {
                let kind = {
                    let state = STATE.lock();
                    let found = state.index(address).and_then(|index| state.functions[index]);
                    found.map(|found| state.answer(&found))
                };
                match kind {
                    Some(Decision::Group(Answer::Shared { .. })) => {
                        log(format_args!("pci {claim}: switching off the other functions of its group"));
                    }
                    kind => {
                        if matches!(kind, Some(Decision::Port(_))) {
                            log(format_args!("pci {claim}: setting the root ports of its port's device"));
                        }
                        // The report's record is stored at this line, so it
                        // is the last where a controller was read.
                        if asked.iter().any(Option::is_some) {
                            log(format_args!("pci {claim}: setting up its path"));
                        }
                    }
                }
            }
            Stage::Changed(at, found) => refused(at, found, "; it changed since it was first read"),
        };
        // The writes, under the one hold the second reading was made under.
        // Behind ports of one device, the device as the claim left it comes
        // back, to be said once the hold is over.
        let write = |state: &mut State| {
            let index = state.index(address).ok_or(CHANGED)?;
            let found = state.functions[index].expect("found");
            if found.spent || state.mark(&found) & (quality::CONFINED | quality::TRUSTED) == 0 {
                return Err(CHANGED);
            }
            match state.answer(&found) {
                // One function of a shared group: its siblings are switched off
                // and its port set up, and all of it read back (`share::claim`).
                Decision::Group(Answer::Shared { .. }) => {
                    return state
                        .with_claim(index, |space, claim, group, used| share::claim(space, claim, group, used))
                        .map_err(|_| GROUP_REFUSED)
                        .map(|()| None);
                }
                // Behind a port that shares its device: the verdict, the other
                // ports, its own, all read back.
                Decision::Port(_) => {
                    state.claim_port(index).map_err(|refusal| match refusal {
                        ports::Refusal::Changed => "a root port of its port's device changed since they were set",
                        ports::Refusal::Rule(_) => {
                            "a root port of its port's device changed or did not take its settings"
                        }
                    })?;
                    return Ok(state.device_of(&found.function).and_then(|at| state.ports[at]));
                }
                Decision::Group(_) => {}
            }
            // `rule::prepare` is never run for a port of such a device.
            state.prepare(&found.function).map(|()| None).map_err(|why| match why {
                Unprepared::Sibling => "another function of its device answers now",
                Unprepared::Silent => "it does not answer",
                Unprepared::Port => "its root port changed or did not take its settings",
            })
        };
        let closed = share::after_reading(
            &asked,
            || STATE.lock(),
            |state, at, interface| state.usb_check(at, interface),
            |(read, ..)| read.let_go,
            say,
            |state| write(state),
        )
        .unwrap_or(Err(FIRMWARES))?;
        if let Some(device) = closed {
            log(format_args!("pci {claim}: root ports set; closed upwards: {}", device.closed()));
        }
        Ok(())
    }

    fn pci_unchanged(address: u32) -> bool {
        let mut state = STATE.lock();
        let Some(found) = state.index(address).and_then(|index| state.functions[index]) else {
            return true;
        };
        // A BAR of it was refused at the claim: it is not attached.
        if found.barred {
            return false;
        }
        // Behind a port that shares its device: every port of it.
        if found.ported {
            return state.port_attach(&found.function);
        }
        // Behind a lone root port: the port and the function are still as the
        // rule judged them, and the port as the claim set it up.
        found.function.parent.is_none_or(|port| state.port_unchanged(port, &found.function))
    }

    fn pci_claimed(address: u32, log: &dyn Fn(core::fmt::Arguments)) {
        // Said before the BARs are written, for the functions whose claim has
        // stages of its own.
        let said = {
            let state = STATE.lock();
            let found = state.index(address).and_then(|index| state.functions[index]);
            found.is_some_and(|found| {
                found.function.class == share::XHCI
                    || matches!(state.answer(&found), Decision::Group(Answer::Shared { .. }) | Decision::Port(_))
            })
        };
        if said {
            log(format_args!("pci {}: measuring its registers", Bdf(address)));
        }
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return;
        };
        let found = state.functions[index].expect("found");
        let at = found.function.address;
        let answer = state.answer(&found);
        let trusted = answer == Decision::Group(Answer::Alone(Verdict::Trusted));
        // A confined function masters the bus only once it is attached.
        state.set_command(at, 0, 4);
        let (mut bars, all, unknown) = measure_bars(&mut state, &found);
        // Which of them are given out is decided here, once.
        let refused = state.vet_bars(index, &mut bars, &all, unknown);
        // Its registers answer from here on; a trusted function may master
        // the bus at once, since nothing would stop it anyway. A function with
        // a BAR refused decodes nothing and masters nothing.
        // A function with a BAR refused is switched off (`pci::command_after`),
        // whatever firmware left on, the screen's function apart.
        let screen = state.screen == Some(at);
        let (set, clear) = pci::command_after(refused.is_some(), screen, trusted);
        state.set_command(at, set, clear);
        if let Some(found) = state.functions[index].as_mut() {
            found.claimed = true;
            found.bars = bars;
            found.shared = matches!(answer, Decision::Group(Answer::Shared { .. }));
            found.ported = matches!(answer, Decision::Port(_));
            found.shadow = all;
        }
        drop(state);
        if let Some((n, why, (base, bytes), met)) = refused {
            // The range it met, so that a refusal that was wrong is plain to
            // read beside the lines that list the firmware's ranges.
            log(format_args!(
                "pci {}: BAR {n} at {base:#x} for {bytes:#x} refused: {}{}; the function is {} and not attached this boot",
                Bdf(address),
                why.why(),
                MetRange(met),
                if screen { "left decoding, as it holds the screen" } else { "switched off" }
            ));
        }
    }

    fn pci_group(address: u32) -> Option<[u64; 4]> {
        let state = STATE.lock();
        let number = state.functions[state.index(address)?]?.group?;
        let grouped = state.groups[usize::from(number)]?;
        let bit = |at: Address| 1u64 << at.function();
        let all = grouped.group.members().fold(0, |mask, member| mask | bit(member.at));
        let claimed = state
            .functions
            .iter()
            .flatten()
            .filter(|found| found.group == Some(number) && found.claimed)
            .fold(0, |mask, found| mask | bit(found.function.address));
        Some([u64::from(number), u64::from(all.count_ones()), grouped.off, claimed])
    }

    fn pci_group_intact(address: u32) -> bool {
        let mut state = STATE.lock();
        let Some(index) = state.index(address) else {
            return true;
        };
        !state.functions[index].is_some_and(|found| found.shared) || state.look(index).is_ok()
    }

    fn pci_cut() -> Option<(u32, &'static str)> {
        let mut state = STATE.lock();
        if let Some(cut) = state.groups.iter_mut().flatten().find_map(|grouped| grouped.cut.take()) {
            return Some(cut);
        }
        // Every function claimed behind a port of a device marked, each once.
        let State { functions, ports, .. } = &mut *state;
        let marked = |function: &pci::Function| {
            function.parent.is_some_and(|port| {
                ports
                    .iter()
                    .flatten()
                    .any(|device| device.holds(port) && device.state() == ports::State::Marked)
            })
        };
        let found = functions
            .iter_mut()
            .flatten()
            .find(|found| found.claimed && found.ported && !found.cut && marked(&found.function))?;
        found.cut = true;
        Some((encode(found.function.address), "a root port of its port's device changed"))
    }

    fn dma_shadowed(function: u32, address: u64, pages: usize) -> bool {
        let state = STATE.lock();
        let end = address.saturating_add(pages as u64 * 4096);
        state.index(function).and_then(|index| state.functions[index]).is_some_and(|found| {
            found.shared
                && found
                    .shadow
                    .iter()
                    .any(|&(base, bytes)| bytes != 0 && address < base.saturating_add(bytes) && base < end)
        })
    }

    fn pci_message(address: u32, msi: bool) -> Option<u32> {
        let mut state = STATE.lock();
        state.arm_message(address, msi)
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
        let found = state.functions[index].expect("found");
        // A function of a shared group decodes no longer either: what it
        // shares its group with is off, and so is it.
        state.set_command(found.function.address, 0, if found.shared { 2 | 4 } else { 4 });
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
        let (Decision::Group(Answer::Alone(Verdict::Confined { unit, .. }) | Answer::Shared { unit })
        | Decision::Port(ports::Answer::Out { unit, .. })) = state.answer(&found)
        else {
            return false;
        };
        if usize::from(domain) > SPACES {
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
            .attach(&Mmio(driven.registers, driven.size), &Frames, context, function, domain, tables as u64, levels)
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
            .detach(&Mmio(driven.registers, driven.size), &Frames, context, function, domain)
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
                .mapped(&Mmio(driven.registers, driven.size), &Frames, domain, at, pages as u64)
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
                .unmapped(&Mmio(driven.registers, driven.size), &Frames, domain, at, pages as u64)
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
