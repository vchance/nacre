//! The hardware report (`docs/design-nvme.md` section 7): the PCI tree, the
//! `DMAR` table, the reserved regions and ACS, and what the kernel's rule would
//! say of each function, as text.
//!
//! It takes configuration space as [`ConfigRead`] alone, so nothing here can
//! write a register or size a BAR. The units' capability registers are read by
//! the caller.

use core::fmt::{self, Write};

use pci::{
    Address, Below, BarKind, ConfigRead, Ecam, Function, Header, PortType, capabilities, express,
    extended_capabilities, msi, msix, read_bars,
};

use crate::config::Config;
use crate::dmar::{Cover, Dmar, Scope, ScopeKind, UNITS};
use crate::ports::{self, Decision, Device};
use crate::rule::{self, Layout, Machine, Port, Tree, Verdict};
use crate::share::{self, Answer};
use crate::vtd::{Caps, Refusal};

/// The most functions listed.
const FUNCTIONS: usize = 256;
/// Capability IDs: MSI, PCI Express, MSI-X; and the extended ACS.
const MSI: u8 = 0x05;
const PCIE: u8 = 0x10;
const MSIX: u8 = 0x11;
const ACS: u16 = 0x0d;
/// Intel's Volume Management Device on Tiger Lake.
const VMD: (u16, u16) = (0x8086, 0x9a0b);
const NVM_EXPRESS: u32 = 0x01_0802;

/// What the caller read of the machine.
pub struct Input<'a, C> {
    /// Configuration space of `ecam`.
    pub config: &'a C,
    pub ecam: Option<&'a Ecam>,
    /// The table; `Err(true)` if the firmware lists one that cannot be read.
    pub dmar: Result<&'a Dmar, bool>,
    /// The capability registers of each unit of the table, where they could
    /// be read.
    pub units: [Option<Caps>; UNITS],
    /// The kernel's DMA spaces, functions and bridges, which bound what it
    /// drives and keeps.
    pub spaces: u32,
    pub functions_kept: usize,
    pub bridges_kept: usize,
}

#[derive(Clone, Copy)]
struct Found {
    function: Function,
}

/// The functions found, as the rule sees them: the kernel's view, with its
/// limit on the functions it keeps.
struct Seen<'a, C> {
    found: &'a [Option<Found>],
    config: &'a C,
    complete: bool,
}

impl<C: ConfigRead> Tree for Seen<'_, C> {
    fn functions(&self) -> impl Iterator<Item = Function> + '_ {
        self.found.iter().flatten().map(|f| f.function)
    }
    fn complete(&self) -> bool {
        self.complete
    }
    fn port(&self, at: Address) -> Port {
        self.found
            .iter()
            .flatten()
            .find(|f| f.function.address == at)
            .map_or(Port::default(), |f| rule::port(self.config, &f.function))
    }
}

/// Why the kernel would not drive a unit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    Registers,
    Reserved,
    Refused(Refusal),
    Depth,
}

impl fmt::Display for Left {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Left::Registers => f.write_str("its registers were not read (above 4 GiB)"),
            Left::Reserved => f.write_str("firmware reserved memory for a device under it (RMRR)"),
            Left::Refused(why) => write!(f, "{why:?}"),
            Left::Depth => f.write_str("its tables have another depth than the first unit's"),
        }
    }
}

struct At(Address);

impl fmt::Display for At {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.0.bus(), self.0.device(), self.0.function())
    }
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// ACS capability and control, if the function has them, where the kernel
/// would read them ([`rule::port`]). `Err` with the two words at 4 and 8 if
/// they do not look as a port of its IDs has them.
fn acs(config: &impl ConfigRead, function: &Function) -> Option<Result<(u16, u16), (u32, u32)>> {
    let cap = extended_capabilities(config, function).find(|cap| cap.id == ACS)?;
    let at = function.address;
    let layout = match port(config, function) {
        Some(PortType::RootPort) if rule::intel_pch(function.vendor, function.device) => Layout::IntelPch,
        _ => Layout::Standard,
    };
    let word = rule::acs_word(config, at, cap.offset, layout);
    Some(if word == u32::MAX && cap.offset <= 0xff4 {
        Err((config.read(at, cap.offset + 4), config.read(at, cap.offset + 8)))
    } else {
        Ok((word as u16, (word >> 16) as u16))
    })
}

/// The names of the ACS bits set.
struct Bits(u16);

impl fmt::Display for Bits {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (bit, name) in ["SV", "TB", "RR", "CR", "UF", "EC", "DT"].iter().enumerate() {
            if self.0 & 1 << bit != 0 {
                write!(f, " {name}")?;
            }
        }
        if self.0 & 0x7f == 0 {
            f.write_str(" none")?;
        }
        Ok(())
    }
}

fn port(config: &impl ConfigRead, function: &Function) -> Option<PortType> {
    capabilities(config, function)
        .filter(|cap| cap.id == PCIE)
        .find_map(|cap| express(config, function, cap))
        .map(|e| e.port)
}

/// Writes the report.
pub fn write<C: ConfigRead>(out: &mut impl Write, input: &Input<C>) -> fmt::Result {
    let mut found: [Option<Found>; FUNCTIONS] = [None; FUNCTIONS];
    let (mut count, mut more) = (0, 0);
    if let Some(ecam) = input.ecam {
        pci::enumerate(input.config, ecam, |function| {
            if count < FUNCTIONS {
                found[count] = Some(Found { function });
                count += 1;
            } else {
                more += 1;
            }
        });
    }
    let bridge = |at: Address| {
        found.iter().flatten().find_map(|f| match f.function.header {
            Header::Bridge { secondary, subordinate } if f.function.address == at => {
                Some((secondary, subordinate))
            }
            _ => None,
        })
    };

    // Which units the kernel would drive, by its own conditions.
    let mut left: [Option<Left>; UNITS] = [None; UNITS];
    let mut driven = [false; UNITS];
    let mut remapping = false;
    if let Ok(dmar) = input.dmar {
        let reserved = dmar.reserving_units(&bridge);
        let mut depth = None;
        for (n, unit) in dmar.units().iter().enumerate() {
            let caps = input.units[n];
            left[n] = match caps {
                _ if unit.base.checked_add(4096).is_none_or(|end| end > 1 << 32) => Some(Left::Registers),
                _ if reserved[n] => Some(Left::Reserved),
                None => Some(Left::Registers),
                Some(caps) => match (caps.usable(input.spaces), caps.levels()) {
                    (Err(why), _) => Some(Left::Refused(why)),
                    (Ok(()), levels) if depth.is_some() && depth != Some(levels) => Some(Left::Depth),
                    (Ok(()), levels) => {
                        depth = Some(levels);
                        None
                    }
                },
            };
            driven[n] = left[n].is_none();
        }
        remapping = dmar.flags & 1 != 0
            && driven.iter().any(|&d| d)
            && (0..dmar.units().len())
                .filter(|&n| driven[n])
                .all(|n| input.units[n].is_some_and(|c| c.remaps_interrupts() && c.queued()));
    }
    let machine = || match input.dmar {
        Ok(dmar) => Machine::Units { dmar, driven: &driven[..dmar.units().len()], remapping },
        Err(true) => Machine::Unreadable,
        Err(false) => Machine::None,
    };
    let seen = Seen {
        found: &found[..],
        config: input.config,
        complete: count + more <= input.functions_kept,
    };
    let verdict = |f: &Found| verdict(input.config, &seen, machine(), &f.function);

    summary(out, input, &found, &driven, &left, &verdict, &bridge)?;

    writeln!(out, "\n== MCFG ==")?;
    match input.ecam {
        Some(ecam) => writeln!(
            out,
            "segment {} at {:#x}, buses {:02x} to {:02x}",
            ecam.segment(),
            ecam.base(),
            ecam.first_bus(),
            ecam.last_bus()
        )?,
        None => writeln!(out, "no window for segment 0 below 4 GiB: no function is listed")?,
    }

    writeln!(out, "\n== DMAR ==")?;
    match input.dmar {
        Err(false) => writeln!(out, "no DMAR table: VT-d is off in firmware, or there is none")?,
        Err(true) => writeln!(out, "a DMAR table is listed and could not be read")?,
        Ok(dmar) => {
            writeln!(
                out,
                "host address width {} bits, flags {:#04x} (interrupt remapping {}, x2APIC opt out {})",
                u32::from(dmar.width),
                dmar.flags,
                yes(dmar.flags & 1 != 0),
                yes(dmar.flags & 2 != 0)
            )?;
            for (n, unit) in dmar.units().iter().enumerate() {
                writeln!(
                    out,
                    "unit {n}: segment {}, registers {:#x}{}",
                    unit.segment,
                    unit.base,
                    if unit.all { ", INCLUDE_PCI_ALL" } else { "" }
                )?;
                if let Some(c) = input.units[n] {
                    writeln!(out, "  version {}.{} cap {:#018x} ecap {:#018x}", c.major(), c.version & 0xf, c.capability, c.extended)?;
                    writeln!(
                        out,
                        "  DRD {} DWD {} QI {} IR {} EIM {} coherent {} levels {:?} domains {}",
                        yes(c.capability >> 55 & 1 != 0),
                        yes(c.capability >> 54 & 1 != 0),
                        yes(c.queued()),
                        yes(c.remaps_interrupts()),
                        yes(c.extended_interrupts()),
                        yes(c.coherent()),
                        c.levels(),
                        c.domains()
                    )?;
                }
                match left[n] {
                    None => writeln!(out, "  the kernel would drive it")?,
                    Some(why) => writeln!(out, "  the kernel would NOT drive it: {why}")?,
                }
                for scope in dmar.unit_scopes(n) {
                    entry(out, "  scope", unit.segment, scope, &bridge)?;
                }
            }
            writeln!(out, "reserved regions (RMRR): {}", dmar.regions().len())?;
            for (n, region) in dmar.regions().iter().enumerate() {
                writeln!(out, "region {n}: {:#x} to {:#x}", region.base, region.limit)?;
                for scope in dmar.region_scopes(n) {
                    entry(out, "  for", region.segment, scope, &bridge)?;
                    if let Some(at) = scope.target(region.segment, &bridge) {
                        match dmar.cover(at, &bridge) {
                            Cover::Unit(u) => writeln!(out, "    under unit {u}")?,
                            other => writeln!(out, "    under: {other:?}")?,
                        }
                    }
                }
            }
        }
    }

    writeln!(out, "\n== PCI functions: {} ==", count + more)?;
    let bridges = found.iter().flatten().filter(|f| matches!(f.function.header, Header::Bridge { .. })).count();
    writeln!(
        out,
        "the kernel keeps {} functions and {} bridges; found {} and {bridges}",
        input.functions_kept,
        input.bridges_kept,
        count + more
    )?;
    for (i, f) in found.iter().flatten().enumerate() {
        let function = &f.function;
        let at = function.address;
        write!(
            out,
            "{} {:04x}:{:04x} class {:06x} rev {:02x}",
            At(at),
            function.vendor,
            function.device,
            function.class,
            function.revision
        )?;
        match function.header {
            Header::Endpoint { subsystem_vendor, subsystem } => {
                write!(out, " endpoint, subsystem {subsystem_vendor:04x}:{subsystem:04x}")?
            }
            Header::Bridge { secondary, subordinate } => {
                write!(out, " bridge to {secondary:02x}..{subordinate:02x}")?;
                if function.below != Below::Scanned {
                    write!(out, " ({:?})", function.below)?;
                }
            }
            Header::Other(kind) => write!(out, " header type {kind}")?,
        }
        match function.parent {
            Some(parent) => writeln!(out, ", behind {}", At(parent))?,
            None => writeln!(out, ", on a root bus")?,
        }
        let command = input.config.read(at, 4) & 0xffff;
        write!(
            out,
            "    command {command:04x} (memory {}, bus master {})",
            yes(command & 2 != 0),
            yes(command & 4 != 0)
        )?;
        if let Some(port) = port(input.config, function) {
            write!(out, "; PCIe {port:?}")?;
        }
        writeln!(out)?;
        for cap in capabilities(input.config, function) {
            if cap.id == MSI && let Some(m) = msi(input.config, function, cap) {
                writeln!(out, "    MSI: {} vectors", m.vectors)?;
            }
            if cap.id == MSIX && let Some(m) = msix(input.config, function, cap) {
                writeln!(out, "    MSI-X: {} vectors, table BAR{} + {:#x}", m.vectors, m.table.0, m.table.1)?;
            }
        }
        match acs(input.config, function) {
            Some(Ok((capability, control))) => {
                writeln!(out, "    ACS: capability{}; control{}", Bits(capability), Bits(control))?
            }
            Some(Err((four, eight))) => writeln!(out, "    ACS: not as expected: {four:#010x} {eight:#010x}")?,
            None => {}
        }
        for (n, bar) in read_bars(input.config, function).iter().enumerate() {
            let Some(bar) = bar else { continue };
            let kind = match bar.kind {
                BarKind::Io => "I/O ports",
                BarKind::Memory32 { .. } => "32-bit memory",
                BarKind::Memory64 { .. } => "64-bit memory",
            };
            writeln!(out, "    BAR{n}: {kind} at {:#x}", bar.address)?;
        }
        if rule::unlisted(&seen, at) {
            writeln!(out, "    another function of its device answers and is not listed")?;
        }
        write!(out, "    ")?;
        if i >= input.functions_kept {
            write!(out, "past the functions the kernel keeps; else ")?;
        }
        match verdict(f) {
            Verdict::Confined { unit, weaker } => writeln!(
                out,
                "may be handed out: confined by unit {unit}{}",
                if weaker { ", WEAKER (no interrupt remapping)" } else { "" }
            )?,
            Verdict::Trusted => writeln!(out, "trusted")?,
            Verdict::Refused(why) => writeln!(out, "not handed out: {why:?}")?,
        }
    }
    groups(out, input, &found, &machine, &seen)?;
    port_devices(out, input, &found, &machine, &seen)?;
    writeln!(out, "report: end")
}

/// What the kernel's rules say of `function` with no options
/// (`ports::decide`), as a verdict: behind a root port that shares its device
/// the ports are asked. Shared groups are told apart in [`groups`].
fn verdict<C: ConfigRead>(config: &C, seen: &Seen<C>, machine: Machine, function: &Function) -> Verdict {
    let device = ports::shared_port(function, seen).and_then(|port| Device::read(config, seen, port));
    let free = share::State::Free;
    match ports::decide(function, machine, &Config::NONE, seen, None, free, device.as_ref()) {
        Decision::Port(ports::Answer::Out { unit, weaker }) => Verdict::Confined { unit, weaker },
        Decision::Port(ports::Answer::Refused(ports::Refusal::Rule(why))) => Verdict::Refused(why),
        _ => rule::verdict(function, machine, &Config::NONE, seen),
    }
}

/// Each device of root ports with an endpoint behind it
/// (`docs/design-shared-ports.md`): what the rule makes of the ports, what each
/// function of the device holds, and what the rule says of each endpoint.
fn port_devices<'a, C: ConfigRead>(
    out: &mut impl Write,
    input: &Input<C>,
    found: &[Option<Found>],
    machine: &impl Fn() -> Machine<'a>,
    seen: &Seen<C>,
) -> fmt::Result {
    let device_of = |at: Address| (at.bus(), at.device());
    let shared = || {
        found.iter().flatten().filter_map(|f| Some((f.function, ports::shared_port(&f.function, seen)?)))
    };
    let mut any = false;
    for (n, (_, port)) in shared().enumerate() {
        // Once for each device: at the first endpoint behind it.
        if shared().take(n).any(|(_, other)| device_of(other) == device_of(port)) {
            continue;
        }
        let Some(device) = Device::read(input.config, seen, port) else {
            continue;
        };
        if !any {
            writeln!(out, "\n== root ports of one device ==")?;
            any = true;
        }
        writeln!(out, "{:02x}:{:02x}: {device}", port.bus(), port.device())?;
        for number in 0..8 {
            let Some(at) = Address::new(port.segment(), port.bus(), port.device(), number) else {
                continue;
            };
            if input.config.read(at, 0) == u32::MAX {
                continue;
            }
            writeln!(
                out,
                "  {} id {:#010x}, command {:#06x}, buses {:#08x}, BARs {:#010x} {:#010x}, ROM {:#010x}",
                At(at),
                input.config.read(at, 0),
                input.config.read(at, 4) & 0xffff,
                input.config.read(at, 0x18) & 0x00ff_ffff,
                input.config.read(at, 0x10),
                input.config.read(at, 0x14),
                input.config.read(at, 0x38),
            )?;
            let Some(listed) = found.iter().flatten().find(|f| f.function.address == at) else {
                writeln!(out, "    not listed")?;
                continue;
            };
            let function = &listed.function;
            writeln!(out, "    slot Hot-Plug Capable: {}", yes(rule::port(input.config, function).hot_plug))?;
            match extended_capabilities(input.config, function).find(|cap| cap.id == ACS) {
                Some(cap) if cap.offset <= 0xff4 => writeln!(
                    out,
                    "    ACS at {:#05x}: words {:#010x} {:#010x}",
                    cap.offset,
                    input.config.read(at, cap.offset + 4),
                    input.config.read(at, cap.offset + 8),
                )?,
                _ => writeln!(out, "    ACS: none")?,
            }
        }
        for (function, _) in shared().filter(|(_, other)| device_of(*other) == device_of(port)) {
            match verdict(input.config, seen, machine(), &function) {
                Verdict::Refused(why) => writeln!(out, "  {}: not handed out: {why:?}", At(function.address))?,
                _ => writeln!(out, "  {}: may be handed out", At(function.address))?,
            }
        }
    }
    Ok(())
}

/// Each isolation group of more than one function
/// (`docs/design-shared-groups.md`): what each member says of itself and has
/// switched on, and what a kernel without options would say of it now. The
/// screen's function is not known here.
fn groups<'a, C: ConfigRead>(
    out: &mut impl Write,
    input: &Input<C>,
    found: &[Option<Found>],
    machine: &impl Fn() -> Machine<'a>,
    seen: &Seen<C>,
) -> fmt::Result {
    let port_of = |f: &Function| {
        f.parent.and_then(|at| found.iter().flatten().find(|p| p.function.address == at))
    };
    let mut any = false;
    for f in found.iter().flatten() {
        let port = port_of(&f.function).map(|p| &p.function);
        let Some(group) = share::read(input.config, &f.function, port, |_| false) else {
            continue;
        };
        // Once for each group: at its lowest member.
        if group.members().count() < 2 || group.members().next().map(|m| m.at) != Some(f.function.address) {
            continue;
        }
        if !any {
            writeln!(out, "\n== groups ==")?;
            any = true;
        }
        writeln!(out, "functions {} and others share a group", At(f.function.address))?;
        for member in group.members() {
            write!(
                out,
                "  {} class {:06x}, command {:#06x}: ",
                At(member.at),
                member.class(),
                input.config.read(member.at, 4) & 0xffff,
            )?;
            let Some(own) = found.iter().flatten().find(|o| o.function.address == member.at) else {
                writeln!(out, "not listed")?;
                continue;
            };
            let state = share::State::Free;
            match share::verdict(&own.function, machine(), &Config::NONE, seen, Some(&group), state) {
                Answer::Shared { unit } => writeln!(out, "may be handed out alone, the others held off (unit {unit})")?,
                Answer::Alone(Verdict::Refused(why)) => writeln!(out, "not handed out: {why:?}")?,
                Answer::Alone(other) => writeln!(out, "{other:?}")?,
                Answer::Refused(why) => writeln!(out, "not handed out: {why}")?,
            }
        }
    }
    Ok(())
}

fn entry(
    out: &mut impl Write,
    label: &str,
    segment: u16,
    scope: &Scope,
    bridge: &impl Fn(Address) -> Option<(u8, u8)>,
) -> fmt::Result {
    write!(out, "{label} {:?} id {} bus {:02x} path", scope.kind, scope.id, scope.bus)?;
    for &(device, function) in scope.path() {
        write!(out, " {device:02x}.{function}")?;
    }
    match scope.target(segment, bridge) {
        Some(at) if matches!(scope.kind, ScopeKind::Endpoint | ScopeKind::Bridge) => {
            writeln!(out, " = {}", At(at))
        }
        _ => writeln!(out),
    }
}

/// What decides the next step, first, so that it is on the first screen.
fn summary<C: ConfigRead>(
    out: &mut impl Write,
    input: &Input<C>,
    found: &[Option<Found>],
    driven: &[bool; UNITS],
    left: &[Option<Left>; UNITS],
    verdict: &impl Fn(&Found) -> Verdict,
    bridge: &impl Fn(Address) -> Option<(u8, u8)>,
) -> fmt::Result {
    writeln!(out, "== summary ==")?;
    match input.dmar {
        Ok(dmar) => writeln!(
            out,
            "VT-d: DMAR with {} units, {} of which the kernel would drive; {} reserved regions",
            dmar.units().len(),
            driven.iter().filter(|&&d| d).count(),
            dmar.regions().len()
        )?,
        Err(_) => writeln!(out, "VT-d: no readable DMAR table")?,
    }
    let mut vmd = false;
    for f in found.iter().flatten() {
        let function = &f.function;
        // Intel RAID-class functions are how a VMD or RST setup shows.
        if (function.vendor, function.device) == VMD || (function.vendor == VMD.0 && function.class >> 8 == 0x0104) {
            vmd = true;
            writeln!(out, "VMD/RST: {} {:04x}:{:04x} class {:06x}", At(function.address), function.vendor, function.device, function.class)?;
        }
    }
    if !vmd {
        writeln!(out, "VMD/RST: no such function seen")?;
    }
    let mut nvme = 0;
    for f in found.iter().flatten().filter(|f| f.function.class == NVM_EXPRESS) {
        nvme += 1;
        let function = &f.function;
        writeln!(out, "NVMe: {} {:04x}:{:04x}", At(function.address), function.vendor, function.device)?;
        match function.parent.and_then(|at| found.iter().flatten().find(|p| p.function.address == at)) {
            None => writeln!(out, "  on a root bus")?,
            Some(parent) => {
                let p = &parent.function;
                let kind = port(input.config, p);
                writeln!(out, "  behind {} {:04x}:{:04x} {kind:?}", At(p.address), p.vendor, p.device)?;
                if p.parent.is_some() {
                    writeln!(out, "  which is itself behind a bridge: deeper than a root port")?;
                }
                match acs(input.config, p) {
                    Some(Ok((capability, control))) => {
                        writeln!(out, "  port ACS: capability{}; control{}", Bits(capability), Bits(control))?
                    }
                    Some(Err((four, eight))) => {
                        writeln!(out, "  port ACS: not as expected: {four:#010x} {eight:#010x}")?
                    }
                    None => writeln!(out, "  port ACS: none")?,
                }
                let siblings = found
                    .iter()
                    .flatten()
                    .filter(|o| o.function.parent == Some(p.address) && o.function.address != function.address)
                    .count();
                let port_functions = found
                    .iter()
                    .flatten()
                    .filter(|o| {
                        let o = o.function.address;
                        (o.bus(), o.device()) == (p.address.bus(), p.address.device())
                    })
                    .count();
                writeln!(out, "  other functions on its bus: {siblings}; functions of the port's device: {port_functions}")?;
                let answer = if rule::siblings(input.config, p) { "some answer" } else { "none answers" };
                writeln!(out, "  functions 1 to 7 of the port's device, asked whatever function 0 says: {answer}")?;
                let hot_plug = if rule::port(input.config, p).hot_plug { "yes: refused unless named in hot-plug-ports" } else { "no" };
                writeln!(out, "  port slot Hot-Plug Capable: {hot_plug}")?;
            }
        }
        if let Ok(dmar) = input.dmar {
            match dmar.cover(function.address, bridge) {
                Cover::Unit(n) => match left[n] {
                    None => writeln!(out, "  unit {n}: the kernel would drive it")?,
                    Some(why) => writeln!(out, "  unit {n}: NOT driven: {why}")?,
                },
                other => writeln!(out, "  unit: {other:?}")?,
            }
        }
        match read_bars(input.config, function)[0] {
            Some(bar) => writeln!(out, "  BAR0 at {:#x}, {} 4 GiB", bar.address, if bar.address < 1 << 32 { "below" } else { "ABOVE" })?,
            None => writeln!(out, "  no BAR0")?,
        }
        match verdict(f) {
            Verdict::Refused(why) => writeln!(out, "  today: not handed out ({why:?})")?,
            other => writeln!(out, "  today: {other:?}")?,
        }
    }
    if nvme == 0 {
        writeln!(out, "NVMe: no function of class 010802 seen")?;
    }
    Ok(())
}
