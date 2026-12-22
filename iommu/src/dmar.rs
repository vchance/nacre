//! The ACPI `DMAR` table (specification chapter 8): the remapping units, the
//! devices each covers, and the memory firmware reserved for devices.
//!
//! Nothing is allocated: the table is copied into fixed arrays, and a table
//! with more units, regions or scope entries than they hold is refused whole
//! ([`Error::TooMany`]). A kernel that read only part of it could miss a unit
//! or a reserved region and hand out what it must not.

use pci::Address;

/// The most remapping units.
pub const UNITS: usize = 8;
/// The most reserved memory regions.
pub const REGIONS: usize = 16;
/// The most device scope entries in the whole table.
pub const SCOPES: usize = 128;
/// The most steps in a scope entry's path.
pub const PATH: usize = 8;

/// The ACPI header (36 bytes), the host address width, flags, 10 reserved.
const HEADER: usize = 48;

/// Why a table was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Too short for a header, or not signed `DMAR`.
    NotDmar,
    /// Its length is more than the bytes given, or its checksum is wrong.
    Checksum,
    /// A structure or scope entry has a length that cannot be right, or a
    /// field that makes no sense.
    Malformed,
    /// More units, regions, scope entries or path steps than are kept.
    TooMany,
}

/// What a scope entry names (8.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScopeKind {
    /// One PCI function.
    Endpoint,
    /// A bridge and everything behind it.
    Bridge,
    /// An I/O APIC; `Scope::id` is its APIC ID.
    IoApic,
    /// An HPET block that can send message interrupts.
    Hpet,
    /// A device ACPI names (not on PCI).
    Named,
    Other(u8),
}

/// A device scope entry: a start bus and a path of (device, function) steps,
/// each but the last through a bridge to its secondary bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub kind: ScopeKind,
    /// The enumeration ID: an I/O APIC's ID, an HPET's number.
    pub id: u8,
    pub bus: u8,
    path: [(u8, u8); PATH],
    depth: u8,
}

impl Scope {
    const NONE: Scope = Scope {
        kind: ScopeKind::Other(0),
        id: 0,
        bus: 0,
        path: [(0, 0); PATH],
        depth: 0,
    };

    /// The steps, at least one.
    pub fn path(&self) -> &[(u8, u8)] {
        &self.path[..usize::from(self.depth)]
    }

    /// The function the path ends at, in `segment`. `bridge` gives the
    /// secondary bus of the bridge at an address, as firmware left it; `None`
    /// if a step that must be a bridge is not one, or a step is not a
    /// device and function number.
    pub fn target(
        &self,
        segment: u16,
        bridge: &impl Fn(Address) -> Option<(u8, u8)>,
    ) -> Option<Address> {
        let mut bus = self.bus;
        let (&(device, function), above) = self.path().split_last()?;
        for &(device, function) in above {
            bus = bridge(Address::new(segment, bus, device, function)?)?.0;
        }
        Address::new(segment, bus, device, function)
    }

    /// Whether the entry covers `function`: it is the path's end, or the end
    /// is a bridge it is behind (for a `Bridge` entry).
    pub fn covers(
        &self,
        function: Address,
        bridge: &impl Fn(Address) -> Option<(u8, u8)>,
    ) -> bool {
        let Some(target) = self.target(function.segment(), bridge) else {
            return false;
        };
        match self.kind {
            ScopeKind::Endpoint => target == function,
            ScopeKind::Bridge => {
                target == function
                    || bridge(target).is_some_and(|(secondary, subordinate)| {
                        (secondary..=subordinate).contains(&function.bus())
                    })
            }
            _ => false,
        }
    }

    /// The source ID an entry with a one-step path names: how an I/O APIC or
    /// HPET signs its interrupt requests (8.3.1.1).
    pub fn source(&self) -> Option<u16> {
        match self.path() {
            &[(device, function)] if device < 32 && function < 8 => {
                Some(u16::from(self.bus) << 8 | u16::from(device) << 3 | u16::from(function))
            }
            _ => None,
        }
    }
}

/// A remapping unit (8.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unit {
    pub segment: u16,
    /// The physical address of its registers.
    pub base: u64,
    /// `INCLUDE_PCI_ALL`: it covers every function of its segment that no
    /// other unit's scope names.
    pub all: bool,
    /// How many bytes of registers it has.
    pub size: u64,
    scopes: (u16, u16),
}

/// Memory firmware reserved for devices that use it without the system's
/// leave (8.4), `base..=limit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub segment: u16,
    pub base: u64,
    pub limit: u64,
    scopes: (u16, u16),
}

/// Which unit a function is under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cover {
    /// No unit's scope has it and its segment has no unit for the rest.
    None,
    /// The unit with this number (`Dmar::units`).
    Unit(usize),
    /// More than one unit claims it: the table contradicts itself.
    Conflict,
}

/// A `DMAR` table, taken apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dmar {
    /// The width of physical addresses on the machine, in bits.
    pub width: u8,
    /// Bit 0: interrupt remapping is supported. Bit 1: firmware asks that
    /// x2APIC not be enabled. Bit 2: firmware kept DMA from devices out of
    /// all but the reserved regions until now.
    pub flags: u8,
    /// Root-port ATS structures seen (8.5). ATS is not used.
    pub ats: usize,
    /// Structures of other types, skipped.
    pub skipped: usize,
    units: [Unit; UNITS],
    unit_count: usize,
    regions: [Region; REGIONS],
    region_count: usize,
    scopes: [Scope; SCOPES],
    scope_count: usize,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

impl Dmar {
    /// Reads `table`, which starts at the table's signature and holds at
    /// least its length.
    pub fn parse(table: &[u8]) -> Result<Dmar, Error> {
        if table.len() < HEADER || &table[..4] != b"DMAR" {
            return Err(Error::NotDmar);
        }
        let length = u32::from_le_bytes([table[4], table[5], table[6], table[7]]) as usize;
        let table = table.get(..length).ok_or(Error::Checksum)?;
        if length < HEADER || table.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)) != 0 {
            return Err(Error::Checksum);
        }
        let mut dmar = Dmar {
            width: table[36].saturating_add(1),
            flags: table[37],
            ats: 0,
            skipped: 0,
            units: [Unit {
                segment: 0,
                base: 0,
                all: false,
                size: 0,
                scopes: (0, 0),
            }; UNITS],
            unit_count: 0,
            regions: [Region {
                segment: 0,
                base: 0,
                limit: 0,
                scopes: (0, 0),
            }; REGIONS],
            region_count: 0,
            scopes: [Scope::NONE; SCOPES],
            scope_count: 0,
        };
        let mut rest = &table[HEADER..];
        // Each turn takes at least four bytes off `rest`.
        while !rest.is_empty() {
            let malformed = Error::Malformed;
            let kind = u16_at(rest, 0).ok_or(malformed)?;
            let length = usize::from(u16_at(rest, 2).ok_or(malformed)?);
            if length < 4 {
                return Err(malformed);
            }
            let body = rest.get(..length).ok_or(malformed)?;
            rest = &rest[length..];
            match kind {
                0 => {
                    let base = u64_at(body, 8).ok_or(malformed)?;
                    if base == 0 || base % 4096 != 0 {
                        return Err(malformed);
                    }
                    let scopes = dmar.scopes_of(&body[16..])?;
                    let unit = dmar.units.get_mut(dmar.unit_count).ok_or(Error::TooMany)?;
                    *unit = Unit {
                        segment: u16_at(body, 6).ok_or(malformed)?,
                        base,
                        all: body[4] & 1 != 0,
                        // 2^(N + 12) bytes; a field of 4 bits.
                        size: 4096 << (body[5] & 0xf),
                        scopes,
                    };
                    dmar.unit_count += 1;
                }
                1 => {
                    let base = u64_at(body, 8).ok_or(malformed)?;
                    let limit = u64_at(body, 16).ok_or(malformed)?;
                    if limit < base {
                        return Err(malformed);
                    }
                    let scopes = dmar.scopes_of(&body[24..])?;
                    let region = dmar.regions.get_mut(dmar.region_count).ok_or(Error::TooMany)?;
                    *region = Region {
                        segment: u16_at(body, 6).ok_or(malformed)?,
                        base,
                        limit,
                        scopes,
                    };
                    dmar.region_count += 1;
                }
                2 => dmar.ats += 1,
                _ => dmar.skipped += 1,
            }
        }
        Ok(dmar)
    }

    /// Takes the scope entries in `bytes`, all of them, and says where they
    /// were put.
    fn scopes_of(&mut self, mut bytes: &[u8]) -> Result<(u16, u16), Error> {
        let first = self.scope_count;
        // Each turn takes at least eight bytes off `bytes`.
        while !bytes.is_empty() {
            let &[kind, length, _, _, id, bus, ..] = bytes else {
                return Err(Error::Malformed);
            };
            let length = usize::from(length);
            // The six bytes above, then at least one two-byte step.
            if length < 8 || length % 2 != 0 {
                return Err(Error::Malformed);
            }
            let entry = bytes.get(..length).ok_or(Error::Malformed)?;
            bytes = &bytes[length..];
            let (steps, _) = entry[6..].as_chunks::<2>();
            if steps.len() > PATH {
                return Err(Error::TooMany);
            }
            let scope = self.scopes.get_mut(self.scope_count).ok_or(Error::TooMany)?;
            *scope = Scope {
                kind: match kind {
                    1 => ScopeKind::Endpoint,
                    2 => ScopeKind::Bridge,
                    3 => ScopeKind::IoApic,
                    4 => ScopeKind::Hpet,
                    5 => ScopeKind::Named,
                    other => ScopeKind::Other(other),
                },
                id,
                bus,
                path: [(0, 0); PATH],
                depth: steps.len() as u8,
            };
            for (step, &[device, function]) in scope.path.iter_mut().zip(steps) {
                *step = (device, function);
            }
            self.scope_count += 1;
        }
        Ok((first as u16, (self.scope_count - first) as u16))
    }

    pub fn units(&self) -> &[Unit] {
        &self.units[..self.unit_count]
    }

    pub fn regions(&self) -> &[Region] {
        &self.regions[..self.region_count]
    }

    fn scopes(&self, (first, count): (u16, u16)) -> &[Scope] {
        &self.scopes[usize::from(first)..usize::from(first) + usize::from(count)]
    }

    /// The scope entries of unit `unit`.
    pub fn unit_scopes(&self, unit: usize) -> &[Scope] {
        self.scopes(self.units()[unit].scopes)
    }

    /// The scope entries of region `region`.
    pub fn region_scopes(&self, region: usize) -> &[Scope] {
        self.scopes(self.regions()[region].scopes)
    }

    /// Which unit `function` is under: the one whose scope names it or a
    /// bridge above it, else its segment's `INCLUDE_PCI_ALL` unit.
    pub fn cover(&self, function: Address, bridge: &impl Fn(Address) -> Option<(u8, u8)>) -> Cover {
        let mut found = Cover::None;
        let mut rest = Cover::None;
        for (number, unit) in self.units().iter().enumerate() {
            if unit.segment != function.segment() {
                continue;
            }
            let named = self.unit_scopes(number).iter().any(|s| s.covers(function, bridge));
            let which = if named { &mut found } else { &mut rest };
            if named || unit.all {
                *which = match *which {
                    Cover::None => Cover::Unit(number),
                    _ => Cover::Conflict,
                };
            }
        }
        if found == Cover::None { rest } else { found }
    }

    /// The units with a device under them that firmware reserved memory for,
    /// which the kernel leaves alone. A region whose device cannot be told
    /// reserves every unit of its segment.
    pub fn reserving_units(&self, bridge: &impl Fn(Address) -> Option<(u8, u8)>) -> [bool; UNITS] {
        let mut reserved = [false; UNITS];
        for region in 0..self.regions().len() {
            let segment = self.regions()[region].segment;
            for scope in self.region_scopes(region) {
                match scope.target(segment, bridge).map(|at| self.cover(at, bridge)) {
                    Some(Cover::Unit(n)) => reserved[n] = true,
                    Some(Cover::None) => {}
                    Some(Cover::Conflict) | None => {
                        for (n, unit) in self.units().iter().enumerate() {
                            reserved[n] |= unit.segment == segment;
                        }
                    }
                }
            }
        }
        reserved
    }

    /// Whether a reserved memory region names `function` or a bridge above
    /// it.
    pub fn reserved(&self, function: Address, bridge: &impl Fn(Address) -> Option<(u8, u8)>) -> bool {
        self.regions().iter().enumerate().any(|(number, region)| {
            region.segment == function.segment()
                && self.region_scopes(number).iter().any(|s| s.covers(function, bridge))
        })
    }

    /// The unit that remaps the interrupts of the I/O APIC with ID `id`, and
    /// the source ID its requests carry.
    pub fn io_apic(&self, id: u8) -> Option<(usize, u16)> {
        (0..self.unit_count).find_map(|unit| {
            self.unit_scopes(unit)
                .iter()
                .find(|s| s.kind == ScopeKind::IoApic && s.id == id)
                .and_then(Scope::source)
                .map(|source| (unit, source))
        })
    }
}
