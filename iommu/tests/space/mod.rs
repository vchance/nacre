//! Configuration spaces and `DMAR` tables made up for the tests of the
//! hand-out rule: the owner's laptop among them.
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashMap;

use iommu::config::Config;
use iommu::dmar::Dmar;
use iommu::rule::{self, Machine, Port, Tree, Verdict, verdict};
use pci::{Address, ConfigRead, ConfigWrite, Ecam, Function};

pub fn at(bus: u8, device: u8, function: u8) -> Address {
    Address::new(0, bus, device, function).unwrap()
}

/// Configuration space: registers, and which of their bits take a write.
#[derive(Default)]
pub struct Space {
    /// Every write made, in order.
    pub writes: Vec<(Address, u16, u32)>,
    pub registers: RefCell<HashMap<(Address, u16), u32>>,
    pub writable: HashMap<(Address, u16), u32>,
}

impl ConfigRead for Space {
    fn read(&self, at: Address, offset: u16) -> u32 {
        assert!(offset < 4096 && offset.is_multiple_of(4));
        let registers = self.registers.borrow();
        let present = registers.contains_key(&(at, 0));
        registers.get(&(at, offset)).copied().unwrap_or(if present { 0 } else { u32::MAX })
    }
}

impl ConfigWrite for Space {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        self.writes.push((at, offset, value));
        let mask = self.writable.get(&(at, offset)).copied().unwrap_or(0);
        let mut registers = self.registers.borrow_mut();
        if let Some(old) = registers.get_mut(&(at, offset)) {
            *old = *old & !mask | value & mask;
        }
    }
}

/// ACS capability bits as the report names them.
pub const SV: u16 = 1;
pub const TB: u16 = 2;
pub const RR: u16 = 4;
pub const CR: u16 = 8;
pub const UF: u16 = 16;
pub const ACS_ALL: u16 = SV | TB | RR | CR | UF;

/// PCI Express port types.
pub const ROOT_PORT: u32 = 4;
pub const UPSTREAM: u32 = 5;
pub const DOWNSTREAM: u32 = 6;
pub const PCIE_TO_PCI: u32 = 7;

impl Space {
    pub fn set(&mut self, at: Address, offset: u16, value: u32) {
        self.registers.get_mut().insert((at, offset), value);
    }

    pub fn function(&mut self, at: Address, ids: (u16, u16), class: u32, header: u32, multi: bool) {
        self.set(at, 0x00, u32::from(ids.1) << 16 | u32::from(ids.0));
        self.set(at, 0x08, class << 8);
        self.set(at, 0x0c, (header | if multi { 0x80 } else { 0 }) << 16);
        self.writable.insert((at, 0x04), 0x0000_0407);
    }

    pub fn endpoint(&mut self, at: Address, ids: (u16, u16), class: u32, multi: bool) {
        self.function(at, ids, class, 0, multi);
    }

    /// A bridge with a PCI Express capability of type `kind` (none if 0),
    /// and an ACS capability with `acs` if it is not 0.
    pub fn bridge(&mut self, at: Address, ids: (u16, u16), buses: (u8, u8), kind: u32, acs: u16, multi: bool) {
        self.function(at, ids, 0x06_0400, 1, multi);
        self.set(at, 0x04, 0x0010_0003);
        self.set(at, 0x18, u32::from(buses.1) << 16 | u32::from(buses.0) << 8 | u32::from(at.bus()));
        if kind != 0 {
            self.set(at, 0x34, 0x40);
            self.set(at, 0x40, (kind << 4 | 2) << 16 | 0x10);
        }
        if acs != 0 {
            self.set(at, 0x100, 0x0001_000d);
            self.set(at, 0x104, u32::from(acs));
            self.writable.insert((at, 0x104), u32::from(acs) << 16);
        }
    }

    pub fn root_port(&mut self, at: Address, bus: u8, acs: u16, multi: bool) {
        self.bridge(at, (0x8086, 0x43b0), (bus, bus), ROOT_PORT, acs, multi);
    }

    /// A root port of `device` that lays ACS out as Intel's 100 series does:
    /// capability `acs` at 0x104, control `control` at 0x108.
    pub fn pch_port(&mut self, at: Address, device: u16, bus: u8, acs: u16, control: u16, multi: bool) {
        self.bridge(at, (0x8086, device), (bus, bus), ROOT_PORT, 0, multi);
        self.set(at, 0x100, 0x0001_000d);
        self.set(at, 0x104, u32::from(acs));
        self.set(at, 0x108, u32::from(control));
        self.writable.insert((at, 0x108), u32::from(acs));
    }

    /// Gives the bridge at `at`, which has a PCI Express capability, a slot,
    /// Hot-Plug Capable if `hot_plug`.
    pub fn slot(&mut self, at: Address, hot_plug: bool) {
        let registers = self.registers.get_mut();
        *registers.get_mut(&(at, 0x40)).unwrap() |= 1 << 24;
        registers.insert((at, 0x54), if hot_plug { 1 << 6 } else { 0 });
    }
}

/// The functions a walk of `space` finds, as the kernel keeps them.
pub struct Found {
    pub functions: Vec<Function>,
    pub ports: HashMap<Address, Port>,
    pub complete: bool,
}

impl Tree for Found {
    fn functions(&self) -> impl Iterator<Item = Function> + '_ {
        self.functions.iter().copied()
    }
    fn complete(&self) -> bool {
        self.complete
    }
    fn port(&self, at: Address) -> Port {
        self.ports.get(&at).copied().unwrap_or_default()
    }
}

pub fn walk(space: &Space, last_bus: u8) -> Found {
    let ecam = Ecam::new(0xc000_0000, 0, 0, last_bus).unwrap();
    let mut functions = Vec::new();
    pci::enumerate(space, &ecam, |f| functions.push(f));
    let ports = functions.iter().map(|f| (f.address, rule::port(space, f))).collect();
    Found { functions, ports, complete: true }
}

// The DMAR table, built as in tests/dmar.rs.

pub fn scope(kind: u8, id: u8, bus: u8, path: &[(u8, u8)]) -> Vec<u8> {
    let mut bytes = vec![kind, 6 + 2 * path.len() as u8, 0, 0, id, bus];
    for &(device, function) in path {
        bytes.extend([device, function]);
    }
    bytes
}

pub fn structure(kind: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = kind.to_le_bytes().to_vec();
    bytes.extend((4 + body.len() as u16).to_le_bytes());
    bytes.extend(body);
    bytes
}

pub fn unit(all: bool, base: u64, scopes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![u8::from(all), 0, 0, 0];
    body.extend(base.to_le_bytes());
    body.extend(scopes.concat());
    structure(0, &body)
}

pub fn region(base: u64, limit: u64, scopes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![0, 0, 0, 0];
    body.extend(base.to_le_bytes());
    body.extend(limit.to_le_bytes());
    body.extend(scopes.concat());
    structure(1, &body)
}

pub fn table(structures: &[Vec<u8>]) -> Dmar {
    let mut bytes = b"DMAR".to_vec();
    bytes.extend([0; 32]);
    bytes.extend([38, 5]);
    bytes.extend([0; 10]);
    bytes.extend(structures.concat());
    let length = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&length.to_le_bytes());
    let sum = bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
    bytes[9] = sum.wrapping_neg();
    Dmar::parse(&bytes).unwrap()
}

pub const ENDPOINT: u8 = 1;
pub const BRIDGE: u8 = 2;

/// One `INCLUDE_PCI_ALL` unit, and reserved memory for `reserved` if given.
pub fn catch_all(reserved: Option<(u8, Address)>) -> Dmar {
    let mut structures = vec![unit(true, 0xfed9_1000, &[])];
    if let Some((kind, at)) = reserved {
        structures.push(region(0x9c00_0000, 0xa07f_ffff, &[scope(kind, 0, at.bus(), &[(at.device(), at.function())])]));
    }
    table(&structures)
}

/// The units the kernel would drive: those with no reserved-memory device.
pub fn driven(dmar: &Dmar, tree: &Found) -> Vec<bool> {
    let bridge = |at| rule::bridge(tree, at);
    let reserved = dmar.reserving_units(&bridge);
    (0..dmar.units().len()).map(|n| !reserved[n]).collect()
}

pub fn rule_of(tree: &Found, dmar: &Dmar, function: Address) -> Verdict {
    let driven = driven(dmar, tree);
    let machine = Machine::Units { dmar, driven: &driven, remapping: true };
    let f = tree.functions.iter().find(|f| f.address == function).expect("found");
    verdict(f, machine, &Config::NONE, tree)
}

pub fn buses(tree: &Found, dmar: &Dmar, unit: usize) -> Vec<u8> {
    let mut buses = Vec::new();
    rule::context_buses(dmar, &Config::NONE, tree, unit, |bus| buses.push(bus));
    buses
}

pub const CONFINED: Verdict = Verdict::Confined { unit: 0, weaker: false };

// ---- The laptop -------------------------------------------------------------

/// Lenovo 21A9 (Tiger Lake-H), as its hardware report of revision b17d50e
/// lists it: 23 functions, five root ports.
pub fn laptop() -> Space {
    let mut s = Space::default();
    let intel = |device| (0x8086, device);
    s.endpoint(at(0, 0, 0), intel(0x9a36), 0x06_0000, false);
    s.root_port(at(0, 1, 0), 0x01, ACS_ALL, false);
    s.registers.get_mut().insert((at(0, 1, 0), 0x00), 0x9a01_8086);
    s.endpoint(at(0, 2, 0), intel(0x9a60), 0x03_0000, false);
    s.endpoint(at(0, 4, 0), intel(0x9a03), 0x11_8000, false);
    s.bridge(at(0, 7, 0), intel(0x9a2b), (0x20, 0x49), ROOT_PORT, ACS_ALL, false);
    // Thunderbolt: a hot-plug slot (the report does not say; assumed).
    s.slot(at(0, 7, 0), true);
    s.endpoint(at(0, 0x0d, 0), intel(0x9a17), 0x0c_0330, true);
    s.endpoint(at(0, 0x0d, 2), intel(0x9a1f), 0x0c_0340, false);
    s.endpoint(at(0, 0x14, 0), intel(0x43ed), 0x0c_0330, true);
    s.endpoint(at(0, 0x14, 2), intel(0x43ef), 0x05_0000, false);
    s.endpoint(at(0, 0x14, 3), intel(0x43f0), 0x02_8000, false);
    s.endpoint(at(0, 0x16, 0), intel(0x43e0), 0x07_8000, true);
    s.endpoint(at(0, 0x16, 3), intel(0x43e3), 0x07_0002, false);
    // 00:1c.0 has no ACS; 00:1c.7, a function of the same device, has.
    s.bridge(at(0, 0x1c, 0), intel(0x43b8), (0x1c, 0x1c), ROOT_PORT, 0, true);
    s.bridge(at(0, 0x1c, 7), intel(0x43bf), (0x0a, 0x0a), ROOT_PORT, ACS_ALL, false);
    s.root_port(at(0, 0x1d, 0), 0x05, ACS_ALL, false);
    s.set(at(0, 0x1d, 0), 0x04, 0x0010_0007);
    s.endpoint(at(0, 0x1f, 0), intel(0x4389), 0x06_0100, true);
    s.endpoint(at(0, 0x1f, 3), intel(0x43c8), 0x04_0100, false);
    s.endpoint(at(0, 0x1f, 4), intel(0x43a3), 0x0c_0500, false);
    s.endpoint(at(0, 0x1f, 5), intel(0x43a4), 0x0c_8000, false);
    s.endpoint(at(0, 0x1f, 6), intel(0x15f9), 0x02_0000, false);
    // The discrete GPU, the NVMe drive and the card reader.
    s.endpoint(at(1, 0, 0), (0x10de, 0x25b8), 0x03_0200, false);
    s.endpoint(at(5, 0, 0), (0x1179, 0x011a), 0x01_0802, false);
    s.set(at(5, 0, 0), 0x10, 0xb000_0004);
    s.endpoint(at(0x0a, 0, 0), (0x17a0, 0x9755), 0x08_0501, false);
    s
}

/// Its `DMAR`: unit 0 for the integrated graphics, which has reserved memory;
/// unit 1 for the Thunderbolt port 00:07.0; unit 2 for everything else.
pub fn laptop_dmar() -> Dmar {
    table(&[
        unit(false, 0xfed9_0000, &[scope(ENDPOINT, 0, 0, &[(2, 0)])]),
        unit(false, 0xfed8_4000, &[scope(BRIDGE, 0, 0, &[(7, 0)])]),
        unit(true, 0xfed9_1000, &[scope(3, 2, 0, &[(0x1e, 7)]), scope(4, 0, 0, &[(0x1e, 6)])]),
        region(0x9c00_0000, 0xa07f_ffff, &[scope(ENDPOINT, 0, 0, &[(2, 0)])]),
    ])
}
