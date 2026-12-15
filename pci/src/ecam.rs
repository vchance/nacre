//! The Enhanced Configuration Access Mechanism: each function has 4 KiB of
//! memory-mapped configuration space, and ACPI's `MCFG` table says where.

use crate::Address;

/// One ECAM window: the buses of one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ecam {
    /// The physical address of `first_bus`, device 0, function 0.
    base: u64,
    segment: u16,
    first_bus: u8,
    last_bus: u8,
}

/// Bytes of window per bus.
const BUS: u64 = 1 << 20;

impl Ecam {
    /// `base` is where the configuration space of `first_bus` starts. `None`
    /// if it is not aligned to 4 KiB, the buses are backwards, or the window
    /// does not fit in the address space.
    pub fn new(base: u64, segment: u16, first_bus: u8, last_bus: u8) -> Option<Ecam> {
        let buses = u64::from(last_bus.checked_sub(first_bus)?) + 1;
        base.checked_add(buses * BUS)?;
        base.is_multiple_of(4096).then_some(Ecam {
            base,
            segment,
            first_bus,
            last_bus,
        })
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    /// How many bytes to map from [`Ecam::base`].
    pub fn size(&self) -> u64 {
        (u64::from(self.last_bus - self.first_bus) + 1) * BUS
    }

    pub fn segment(&self) -> u16 {
        self.segment
    }

    pub fn first_bus(&self) -> u8 {
        self.first_bus
    }

    pub fn last_bus(&self) -> u8 {
        self.last_bus
    }

    /// The offset from [`Ecam::base`] of a register, or `None` if it is not in
    /// this window or `offset` is not a dword of configuration space.
    pub fn offset(&self, at: Address, offset: u16) -> Option<u64> {
        let inside = at.segment() == self.segment
            && (self.first_bus..=self.last_bus).contains(&at.bus())
            && offset < 4096
            && offset.is_multiple_of(4);
        inside.then(|| {
            u64::from(at.bus() - self.first_bus) << 20
                | u64::from(at.device()) << 15
                | u64::from(at.function()) << 12
                | u64::from(offset)
        })
    }
}

/// The ACPI table header, then eight reserved bytes.
const ENTRIES: usize = 44;
const ENTRY: usize = 16;

/// The windows an ACPI `MCFG` table lists. `table` starts at the table's
/// signature and holds at least its length. `None` if it is not an `MCFG`
/// with a good checksum. Entries that make no sense are left out.
///
/// A table's base address is that of bus 0, even when its first bus is
/// higher; the [`Ecam`] returned starts at its first bus.
pub fn mcfg(table: &[u8]) -> Option<impl Iterator<Item = Ecam> + '_> {
    let length = u32::from_le_bytes(*table.get(4..)?.first_chunk()?) as usize;
    let table = table.get(..length)?;
    let sum = table.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
    if length < ENTRIES || &table[..4] != b"MCFG" || sum != 0 {
        return None;
    }
    let (entries, _) = table[ENTRIES..].as_chunks::<ENTRY>();
    Some(entries.iter().filter_map(|entry| {
        let base = u64::from_le_bytes(*entry.first_chunk()?);
        let segment = u16::from_le_bytes([entry[8], entry[9]]);
        let (first, last) = (entry[10], entry[11]);
        let base = base.checked_add(u64::from(first) * BUS)?;
        Ecam::new(base, segment, first, last)
    }))
}
