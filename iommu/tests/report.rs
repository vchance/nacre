//! The hardware report, against a made-up PC: an NVMe drive behind a root
//! port, and a USB controller with reserved memory under the only unit.

use std::collections::HashMap;

use iommu::dmar::{Dmar, UNITS};
use iommu::report::{Input, write};
use iommu::vtd::Caps;
use pci::{Address, ConfigRead, Ecam};

struct Fake(HashMap<(Address, u16), u32>);

impl ConfigRead for Fake {
    fn read(&self, at: Address, offset: u16) -> u32 {
        assert!(offset < 4096 && offset.is_multiple_of(4));
        let present = self.0.contains_key(&(at, 0));
        self.0.get(&(at, offset)).copied().unwrap_or(if present { 0 } else { u32::MAX })
    }
}

fn at(bus: u8, device: u8, function: u8) -> Address {
    Address::new(0, bus, device, function).unwrap()
}

fn laptop() -> Fake {
    let mut r = HashMap::new();
    let mut set = |a: Address, offset: u16, value: u32| {
        r.insert((a, offset), value);
    };
    // Host bridge.
    set(at(0, 0, 0), 0x00, 0x9a36_8086);
    set(at(0, 0, 0), 0x08, 0x0600_0000);
    // Root port 00:06.0, to bus 1, with PCI Express and ACS capabilities.
    let port = at(0, 6, 0);
    set(port, 0x00, 0x9a09_8086);
    set(port, 0x04, 0x0010_0007);
    set(port, 0x08, 0x0604_0001);
    set(port, 0x0c, 0x0001_0000);
    set(port, 0x18, 0x0001_0100);
    set(port, 0x34, 0x40);
    set(port, 0x40, 0x0042_0010);
    set(port, 0x100, 0x0001_000d);
    set(port, 0x104, 0x001d_001f);
    // The drive, with MSI-X and a 64-bit BAR0.
    let nvme = at(1, 0, 0);
    set(nvme, 0x00, 0xa80a_144d);
    set(nvme, 0x04, 0x0010_0006);
    set(nvme, 0x08, 0x0108_0200);
    set(nvme, 0x10, 0x6a00_0004);
    set(nvme, 0x34, 0x40);
    set(nvme, 0x40, 0x0007_0011);
    set(nvme, 0x44, 0x2000);
    set(nvme, 0x48, 0x3000);
    // USB.
    set(at(0, 0x14, 0), 0x00, 0xa0ed_8086);
    set(at(0, 0x14, 0), 0x08, 0x0c03_3000);
    Fake(r)
}

/// A `DMAR` table with one unit for everything, and a region for 00:14.0.
fn dmar(reserved: bool) -> Dmar {
    let mut t = b"DMAR".to_vec();
    t.extend([0; 32]);
    t.extend([38, 1]);
    t.extend([0; 10]);
    // DRHD: INCLUDE_PCI_ALL, segment 0.
    t.extend([0, 0, 16, 0, 1, 0, 0, 0]);
    t.extend(0xfed9_0000u64.to_le_bytes());
    if reserved {
        t.extend([1, 0, 32, 0, 0, 0, 0, 0]);
        t.extend(0x6000_0000u64.to_le_bytes());
        t.extend(0x600f_ffffu64.to_le_bytes());
        t.extend([1, 8, 0, 0, 0, 0, 0x14, 0]);
    }
    let length = t.len() as u32;
    t[4..8].copy_from_slice(&length.to_le_bytes());
    let sum = t.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
    t[9] = sum.wrapping_neg();
    Dmar::parse(&t).unwrap()
}

/// Three levels, both drains, 65536 domains, a queue and interrupt remapping.
const CAPS: Caps = Caps { version: 0x10, capability: 3 << 54 | 2 << 8 | 6, extended: 2 | 8 };

fn report(dmar: Result<&Dmar, bool>) -> String {
    report_of(&laptop(), dmar)
}

fn report_of(machine: &Fake, dmar: Result<&Dmar, bool>) -> String {
    let ecam = Ecam::new(0xe000_0000, 0, 0, 255).unwrap();
    let mut units = [None; UNITS];
    units[0] = Some(CAPS);
    let mut out = String::new();
    let input = Input {
        config: machine,
        ecam: Some(&ecam),
        dmar,
        units,
        spaces: 32,
        functions_kept: 64,
        bridges_kept: 32,
    };
    write(&mut out, &input).unwrap();
    out
}

fn has(text: &str, lines: &[&str]) {
    for line in lines {
        assert!(text.contains(line), "missing {line:?} in\n{text}");
    }
}

#[test]
fn a_drive_behind_a_root_port_under_a_unit_with_a_reserved_region() {
    let text = report(Ok(&dmar(true)));
    has(&text, &[
        "VT-d: DMAR with 1 units, 0 of which the kernel would drive; 1 reserved regions",
        "VMD/RST: no such function seen",
        "NVMe: 01:00.0 144d:a80a",
        "behind 00:06.0 8086:9a09 Some(RootPort)",
        "port ACS: capability SV TB RR CR UF; control SV RR CR UF",
        "other functions on its bus: 0; functions of the port's device: 1",
        "unit 0: NOT driven: firmware reserved memory for a device under it (RMRR)",
        "BAR0 at 0x6a000000, below 4 GiB",
        "today: not handed out (NotDriven)",
        "region 0: 0x60000000 to 0x600fffff",
        "for Endpoint id 0 bus 00 path 14.0 = 00:14.0",
        "under unit 0",
        "MSI-X: 8 vectors, table BAR0 + 0x2000",
        "report: end",
    ]);
}

#[test]
fn without_the_region_the_unit_would_be_driven() {
    let text = report(Ok(&dmar(false)));
    has(&text, &[
        "1 of which the kernel would drive; 0 reserved regions",
        "unit 0: the kernel would drive it",
        "may be handed out: confined by unit 0",
    ]);
}

#[test]
fn no_table() {
    has(&report(Err(false)), &["VT-d: no readable DMAR table", "VT-d is off in firmware"]);
}

#[test]
fn functions_that_share_a_group_are_listed_with_what_the_rule_says() {
    // The USB controller says it has others, and RAM answers beside it.
    let mut machine = laptop();
    machine.0.insert((at(0, 0x14, 0), 0x0c), 0x0080_0000);
    machine.0.insert((at(0, 0x14, 2), 0x00), 0xa0ef_8086);
    machine.0.insert((at(0, 0x14, 2), 0x08), 0x0500_0000);
    let text = report_of(&machine, Ok(&dmar(false)));
    has(&text, &[
        "== groups ==",
        "functions 00:14.0 and others share a group",
        "  00:14.0 class 0c0330, command 0x0000: may be handed out alone, the others held off (unit 0)",
        "  00:14.2 class 050000, command 0x0000: not handed out: another function of it was claimed, or this one is only ever switched off",
    ]);
    // No group, no section.
    assert!(!report(Ok(&dmar(false))).contains("== groups =="));
}
