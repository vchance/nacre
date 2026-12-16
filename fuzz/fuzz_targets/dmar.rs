//! Arbitrary bytes as an ACPI `DMAR` table, as the kernel's boot options, and
//! as the registers of a remapping unit (docs/iommu.md section 11). Nothing
//! may panic or run long; what the parser accepts keeps its own bounds; and a
//! unit whose registers answer anything cannot make the driver's sequences
//! go on for ever.
#![no_main]

use std::cell::Cell;

use iommu::config::{Config, TRUSTED};
use iommu::dmar::{Dmar, PATH, REGIONS, SCOPES, UNITS};
use iommu::vtd::{Caps, Memory, Registers, Unit};
use libfuzzer_sys::fuzz_target;
use pci::Address;

/// Registers and memory that answer with the input's bytes, round and round.
struct Bytes<'a> {
    bytes: &'a [u8],
    at: Cell<usize>,
    reads: Cell<usize>,
}

impl Bytes<'_> {
    fn next(&self) -> u64 {
        self.reads.set(self.reads.get() + 1);
        let mut word = [0; 8];
        for byte in &mut word {
            let at = self.at.get();
            *byte = self.bytes.get(at).copied().unwrap_or(0);
            self.at.set(if at + 1 >= self.bytes.len() { 0 } else { at + 1 });
        }
        u64::from_le_bytes(word)
    }
}

impl Registers for Bytes<'_> {
    fn read32(&self, _: usize) -> u32 {
        self.next() as u32
    }
    fn write32(&self, _: usize, _: u32) {}
    fn read64(&self, _: usize) -> u64 {
        self.next()
    }
    fn write64(&self, _: usize, _: u64) {}
}

impl Memory for Bytes<'_> {
    fn read(&self, _: u64, index: usize) -> u64 {
        assert!(index < 512);
        self.next()
    }
    fn write(&self, _: u64, index: usize, _: u64) {
        assert!(index < 512);
    }
}

fuzz_target!(|data: &[u8]| {
    // The driver's waits are long next to the parsers, so an input is one or
    // the other: a first byte of 0xfe makes the rest a unit's registers.
    if let Some((&0xfe, registers)) = data.split_first() {
        unit(registers);
        return;
    }
    // As given, and with a good signature, length and checksum put on, so
    // that the fuzzer gets past them.
    let mut sealed = data.to_vec();
    if sealed.len() >= 48 {
        sealed[..4].copy_from_slice(b"DMAR");
        let length = sealed.len() as u32;
        sealed[4..8].copy_from_slice(&length.to_le_bytes());
        sealed[9] = 0;
        sealed[9] = sealed.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)).wrapping_neg();
    }
    for table in [data, &sealed[..]] {
        let Ok(dmar) = Dmar::parse(table) else {
            continue;
        };
        assert!(dmar.units().len() <= UNITS && dmar.regions().len() <= REGIONS);
        let mut scopes = 0;
        let bridge = |a: Address| Some((a.bus().wrapping_add(a.device()), a.function().wrapping_mul(40)));
        for unit in 0..dmar.units().len() {
            assert!(dmar.units()[unit].base != 0 && dmar.units()[unit].base % 4096 == 0);
            for scope in dmar.unit_scopes(unit) {
                assert!((1..=PATH).contains(&scope.path().len()));
                let _ = (scope.source(), scope.target(0, &bridge));
                scopes += 1;
            }
        }
        for region in 0..dmar.regions().len() {
            assert!(dmar.regions()[region].base <= dmar.regions()[region].limit);
            scopes += dmar.region_scopes(region).len();
        }
        assert!(scopes <= SCOPES);
        for &byte in data.iter().take(16) {
            let Some(function) = Address::new(u16::from(byte & 1), byte, byte >> 3, byte & 7) else {
                continue;
            };
            let _ = dmar.cover(function, &bridge);
            let _ = dmar.reserved(function, &bridge);
            let _ = dmar.io_apic(byte);
        }
    }

    let config = Config::parse(data);
    assert!(config.trusted().count() <= TRUSTED);
});

/// A unit that says whatever `data` says.
fn unit(data: &[u8]) {
    let unit = Bytes {
        bytes: data,
        at: Cell::new(0),
        reads: Cell::new(0),
    };
    let caps = Caps::read(&unit);
    let _ = caps.usable(8);
    let mut driver = Unit::new(caps);
    let queue = (data.first().copied().unwrap_or(0) & 1 != 0).then_some((0x2000, 0x3000));
    let _ = driver.start(&unit, &unit, 0x1000, queue);
    let _ = driver.attach(&unit, &unit, 0x4000, 0x18, 1, 0x5000, caps.levels().unwrap_or(3));
    let _ = driver.mapped(&unit, &unit, 1, 0x1000, 3);
    let _ = driver.unmapped(&unit, &unit, 1, 0x1000, 512);
    let mut seen = 0;
    let (count, _) = driver.faults(&unit, |_| seen += 1);
    assert!(count == seen && count <= 256);
    let _ = driver.quiet(&unit, &unit, 0x4000, 0x18);
    let _ = driver.remap_interrupts(&unit, &unit, 0x6000, false);
    let _ = driver.interrupt(&unit, &unit, 0x6000, usize::from(data.len() as u16), None);
    let _ = driver.detach(&unit, &unit, 0x4000, 0x18, 1);
    // Each wait reads a bounded number of times, and there are a bounded
    // number of waits in the sequences above.
    assert!(unit.reads.get() < 64 * iommu::vtd::POLLS);
}
