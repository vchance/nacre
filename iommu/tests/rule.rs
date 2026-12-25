//! The hand-out rule for endpoints behind a root port (docs/design-nvme.md K1,
//! K2), on configuration spaces made up here: the owner's laptop as its
//! hardware report shows it (`HWREPORT-b17d50e.TXT`), and trees the rule must
//! refuse.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use iommu::config::Config;
use iommu::dmar::{Dmar, UNITS};
use iommu::report::{self, Input};
use iommu::rule::{self, ACS_ISOLATE, Machine, Port, Reason, Tree, Unprepared, Verdict, verdict};
use iommu::vtd::Caps;
use pci::{Address, ConfigRead, ConfigWrite, Ecam, Function};

fn at(bus: u8, device: u8, function: u8) -> Address {
    Address::new(0, bus, device, function).unwrap()
}

/// Configuration space: registers, and which of their bits take a write.
#[derive(Default)]
struct Space {
    registers: RefCell<HashMap<(Address, u16), u32>>,
    writable: HashMap<(Address, u16), u32>,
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
        let mask = self.writable.get(&(at, offset)).copied().unwrap_or(0);
        let mut registers = self.registers.borrow_mut();
        if let Some(old) = registers.get_mut(&(at, offset)) {
            *old = *old & !mask | value & mask;
        }
    }
}

/// ACS capability bits as the report names them.
const SV: u16 = 1;
const TB: u16 = 2;
const RR: u16 = 4;
const CR: u16 = 8;
const UF: u16 = 16;
const ACS_ALL: u16 = SV | TB | RR | CR | UF;

/// PCI Express port types.
const ROOT_PORT: u32 = 4;
const UPSTREAM: u32 = 5;
const DOWNSTREAM: u32 = 6;
const PCIE_TO_PCI: u32 = 7;

impl Space {
    fn set(&mut self, at: Address, offset: u16, value: u32) {
        self.registers.get_mut().insert((at, offset), value);
    }

    fn function(&mut self, at: Address, ids: (u16, u16), class: u32, header: u32, multi: bool) {
        self.set(at, 0x00, u32::from(ids.1) << 16 | u32::from(ids.0));
        self.set(at, 0x08, class << 8);
        self.set(at, 0x0c, (header | if multi { 0x80 } else { 0 }) << 16);
        self.writable.insert((at, 0x04), 0x0000_0407);
    }

    fn endpoint(&mut self, at: Address, ids: (u16, u16), class: u32, multi: bool) {
        self.function(at, ids, class, 0, multi);
    }

    /// A bridge with a PCI Express capability of type `kind` (none if 0),
    /// and an ACS capability with `acs` if it is not 0.
    fn bridge(&mut self, at: Address, ids: (u16, u16), buses: (u8, u8), kind: u32, acs: u16, multi: bool) {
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

    fn root_port(&mut self, at: Address, bus: u8, acs: u16, multi: bool) {
        self.bridge(at, (0x8086, 0x43b0), (bus, bus), ROOT_PORT, acs, multi);
    }

    /// Gives the bridge at `at`, which has a PCI Express capability, a slot,
    /// Hot-Plug Capable if `hot_plug`.
    fn slot(&mut self, at: Address, hot_plug: bool) {
        let registers = self.registers.get_mut();
        *registers.get_mut(&(at, 0x40)).unwrap() |= 1 << 24;
        registers.insert((at, 0x54), if hot_plug { 1 << 6 } else { 0 });
    }
}

/// The functions a walk of `space` finds, as the kernel keeps them.
struct Found {
    functions: Vec<Function>,
    ports: HashMap<Address, Port>,
    complete: bool,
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

fn walk(space: &Space, last_bus: u8) -> Found {
    let ecam = Ecam::new(0xc000_0000, 0, 0, last_bus).unwrap();
    let mut functions = Vec::new();
    pci::enumerate(space, &ecam, |f| functions.push(f));
    let ports = functions.iter().map(|f| (f.address, rule::port(space, f))).collect();
    Found { functions, ports, complete: true }
}

// The DMAR table, built as in tests/dmar.rs.

fn scope(kind: u8, id: u8, bus: u8, path: &[(u8, u8)]) -> Vec<u8> {
    let mut bytes = vec![kind, 6 + 2 * path.len() as u8, 0, 0, id, bus];
    for &(device, function) in path {
        bytes.extend([device, function]);
    }
    bytes
}

fn structure(kind: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = kind.to_le_bytes().to_vec();
    bytes.extend((4 + body.len() as u16).to_le_bytes());
    bytes.extend(body);
    bytes
}

fn unit(all: bool, base: u64, scopes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![u8::from(all), 0, 0, 0];
    body.extend(base.to_le_bytes());
    body.extend(scopes.concat());
    structure(0, &body)
}

fn region(base: u64, limit: u64, scopes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![0, 0, 0, 0];
    body.extend(base.to_le_bytes());
    body.extend(limit.to_le_bytes());
    body.extend(scopes.concat());
    structure(1, &body)
}

fn table(structures: &[Vec<u8>]) -> Dmar {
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

const ENDPOINT: u8 = 1;
const BRIDGE: u8 = 2;

/// One `INCLUDE_PCI_ALL` unit, and reserved memory for `reserved` if given.
fn catch_all(reserved: Option<(u8, Address)>) -> Dmar {
    let mut structures = vec![unit(true, 0xfed9_1000, &[])];
    if let Some((kind, at)) = reserved {
        structures.push(region(0x9c00_0000, 0xa07f_ffff, &[scope(kind, 0, at.bus(), &[(at.device(), at.function())])]));
    }
    table(&structures)
}

/// The units the kernel would drive: those with no reserved-memory device.
fn driven(dmar: &Dmar, tree: &Found) -> Vec<bool> {
    let bridge = |at| rule::bridge(tree, at);
    let reserved = dmar.reserving_units(&bridge);
    (0..dmar.units().len()).map(|n| !reserved[n]).collect()
}

fn rule_of(tree: &Found, dmar: &Dmar, function: Address) -> Verdict {
    let driven = driven(dmar, tree);
    let machine = Machine::Units { dmar, driven: &driven, remapping: true };
    let f = tree.functions.iter().find(|f| f.address == function).expect("found");
    verdict(f, machine, &Config::NONE, tree)
}

fn buses(tree: &Found, dmar: &Dmar, unit: usize) -> Vec<u8> {
    let mut buses = Vec::new();
    rule::context_buses(dmar, &Config::NONE, tree, unit, |bus| buses.push(bus));
    buses
}

const CONFINED: Verdict = Verdict::Confined { unit: 0, weaker: false };

// ---- The laptop -------------------------------------------------------------

/// Lenovo 21A9 (Tiger Lake-H), as its hardware report of revision b17d50e
/// lists it: 23 functions, five root ports.
fn laptop() -> Space {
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
fn laptop_dmar() -> Dmar {
    table(&[
        unit(false, 0xfed9_0000, &[scope(ENDPOINT, 0, 0, &[(2, 0)])]),
        unit(false, 0xfed8_4000, &[scope(BRIDGE, 0, 0, &[(7, 0)])]),
        unit(true, 0xfed9_1000, &[scope(3, 2, 0, &[(0x1e, 7)]), scope(4, 0, 0, &[(0x1e, 6)])]),
        region(0x9c00_0000, 0xa07f_ffff, &[scope(ENDPOINT, 0, 0, &[(2, 0)])]),
    ])
}

#[test]
fn the_laptop_hands_out_its_drive_confined_by_unit_2() {
    let space = laptop();
    let tree = walk(&space, 0x49);
    assert_eq!(tree.functions.len(), 23);
    let dmar = laptop_dmar();
    assert_eq!(driven(&dmar, &tree), [false, true, true]);
    let rule = |bus, device, function| rule_of(&tree, &dmar, at(bus, device, function));
    let unit_2 = Verdict::Confined { unit: 2, weaker: false };

    // The drive.
    assert_eq!(rule(5, 0, 0), unit_2);
    // The discrete GPU behind 00:01.0 is in the same shape as the drive: a
    // root port alone in its device, with ACS, one bus, one function on it.
    // The rule as designed hands it out too.
    assert_eq!(rule(1, 0, 0), unit_2);
    // The card reader: its port 00:1c.7 is a function of the device of
    // 00:1c.0, which has no ACS.
    assert_eq!(rule(0x0a, 0, 0), Verdict::Refused(Reason::SharedPort));
    // Ports are never handed out.
    for port in [(0, 1, 0), (0, 7, 0), (0, 0x1c, 0), (0, 0x1c, 7), (0, 0x1d, 0)] {
        assert_eq!(rule(port.0, port.1, port.2), Verdict::Refused(Reason::NotEndpoint), "{port:?}");
    }
    // The root bus as before.
    assert_eq!(rule(0, 0, 0), Verdict::Refused(Reason::HostBridge));
    assert_eq!(rule(0, 2, 0), Verdict::Refused(Reason::Reserved));
    assert_eq!(rule(0, 4, 0), unit_2);
    for (device, function) in [(0x0d, 0), (0x0d, 2), (0x14, 0), (0x14, 2), (0x14, 3), (0x16, 0), (0x16, 3), (0x1f, 0), (0x1f, 3), (0x1f, 4), (0x1f, 5), (0x1f, 6)] {
        assert_eq!(rule(0, device, function), Verdict::Refused(Reason::MultiFunction), "00:{device:02x}.{function}");
    }

    // Whether 00:04.0 is alone its report does not say: it was listed before
    // functions 1 to 7 were asked. Were one there, it alone is held back.
    for function in 1..8 {
        let mut other = laptop();
        other.endpoint(at(0, 4, function), (0x8086, 1), 0x11_8000, false);
        let tree = walk(&other, 0x49);
        assert_eq!(tree.functions.len(), 23);
        assert_eq!(rule_of(&tree, &dmar, at(0, 4, 0)), Verdict::Refused(Reason::MultiFunction));
        assert_eq!(rule_of(&tree, &dmar, at(5, 0, 0)), unit_2);
        assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), unit_2);
    }

    // K2: unit 2 needs context tables for buses 1 and 5, the others none.
    assert_eq!(buses(&tree, &dmar, 2), [1, 5]);
    assert_eq!(buses(&tree, &dmar, 0), [0u8; 0]);
    assert_eq!(buses(&tree, &dmar, 1), [0u8; 0]);

    // The drive's port takes the isolation; the drive is then still handed
    // out, and the port refusing it would hold the drive back.
    let mut space = space;
    let port = tree.functions.iter().find(|f| f.address == at(0, 0x1d, 0)).copied().unwrap();
    let drive = tree.functions.iter().find(|f| f.address == at(5, 0, 0)).copied().unwrap();
    let mut facts = tree.port(port.address);
    assert!(rule::isolate(&mut space, &port, &drive, &mut facts));
    assert!(rule::unchanged(&space, &port, &drive, &facts));
    assert_eq!(space.read(at(0, 0x1d, 0), 0x104) >> 16, u32::from(ACS_ALL));
    let mut refused = walk(&space, 0x49);
    refused.ports.get_mut(&at(0, 0x1d, 0)).unwrap().refused = true;
    assert_eq!(rule_of(&refused, &dmar, at(5, 0, 0)), Verdict::Refused(Reason::PortRefused));
    // Someone turns the redirects off after the claim: the attach sees it.
    space.set(at(0, 0x1d, 0), 0x104, u32::from(SV) << 16 | u32::from(ACS_ALL));
    assert!(!rule::unchanged(&space, &port, &drive, &facts));
    assert_eq!(rule_of(&refused, &dmar, at(5, 0, 0)), Verdict::Refused(Reason::PortRefused));
    // Unit 2 not driven: nothing behind it, and no context table is needed
    // where nothing is handed out.
    let machine = Machine::Units { dmar: &dmar, driven: &[false, true, false], remapping: true };
    assert_eq!(verdict(&drive, machine, &Config::NONE, &tree), Verdict::Refused(Reason::NotDriven));
}

#[test]
fn the_laptops_thunderbolt_port_is_refused_for_its_slot() {
    // Firmware reserves buses 20 to 49 below 00:07.0, which alone refuses
    // what is behind it. Were the range one bus with a device there, the
    // hot-plug slot refuses it, unless the boot options name the port.
    let mut space = laptop();
    space.set(at(0, 7, 0), 0x18, 0x0020_2000);
    space.endpoint(at(0x20, 0, 0), (0x8086, 0x1234), 0x0c_0330, false);
    let tree = walk(&space, 0x49);
    let dmar = laptop_dmar();
    assert!(tree.port(at(0, 7, 0)).hot_plug && !tree.port(at(0, 0x1d, 0)).hot_plug);
    assert_eq!(rule_of(&tree, &dmar, at(0x20, 0, 0)), Verdict::Refused(Reason::HotPlug));
    assert_eq!(rule_of(&tree, &dmar, at(5, 0, 0)), Verdict::Confined { unit: 2, weaker: false });
    let driven = driven(&dmar, &tree);
    let machine = Machine::Units { dmar: &dmar, driven: &driven, remapping: true };
    let device = tree.functions.iter().find(|f| f.address == at(0x20, 0, 0)).unwrap();
    let named = Config::parse(b"hot-plug-ports=00:07.0");
    assert_eq!(verdict(device, machine, &named, &tree), Verdict::Confined { unit: 1, weaker: false });
    // A slot that is not Hot-Plug Capable is no reason; Slot Capabilities
    // that read as all ones are.
    space.slot(at(0, 7, 0), false);
    let tree = walk(&space, 0x49);
    assert_eq!(rule_of(&tree, &dmar, at(0x20, 0, 0)), Verdict::Confined { unit: 1, weaker: false });
    space.set(at(0, 7, 0), 0x54, u32::MAX);
    let tree = walk(&space, 0x49);
    assert_eq!(rule_of(&tree, &dmar, at(0x20, 0, 0)), Verdict::Refused(Reason::HotPlug));
}

#[test]
fn a_tree_changed_after_the_walk_is_neither_isolated_nor_attached() {
    let dmar = catch_all(None);
    let port_at = at(0, 0x1d, 0);
    let changes: &[(&str, fn(&mut Space))] = &[
        ("the subordinate bus widened to 9", |s| s.set(at(0, 0x1d, 0), 0x18, 0x0009_0100)),
        ("the secondary bus moved", |s| s.set(at(0, 0x1d, 0), 0x18, 0x0002_0200)),
        ("the primary bus moved", |s| s.set(at(0, 0x1d, 0), 0x18, 0x0001_0101)),
        ("a bridge header at 01:00.0", |s| s.set(at(1, 0, 0), 0x0c, 1 << 16)),
        ("a bridge at 01:00.0", |s| s.bridge(at(1, 0, 0), (0x10b5, 2), (2, 9), DOWNSTREAM, 0, false)),
        ("01:00.1 added", |s| s.endpoint(at(1, 0, 1), (0x1234, 0x11e8), 0x00_ff00, false)),
        ("the endpoint replaced", |s| s.endpoint(at(1, 0, 0), (0x1234, 0x11e8), 0x01_0802, false)),
        ("the endpoint's class", |s| s.set(at(1, 0, 0), 0x08, 0x02_0000 << 8)),
        ("the endpoint gone", |s| {
            s.registers.get_mut().retain(|&(a, _), _| a != at(1, 0, 0));
        }),
        ("the port replaced", |s| s.set(at(0, 0x1d, 0), 0x00, 0x43b1_8086)),
        ("ARI forwarding on and 01:04.2 there", |s| {
            s.set(at(0, 0x1d, 0), 0x40 + 0x28, 1 << 5);
            s.endpoint(at(1, 4, 2), (0x1234, 0x11e8), 0x00_ff00, false);
        }),
        ("00:1d.3 answers", |s| s.endpoint(at(0, 0x1d, 3), (0x8086, 2), 0x08_8000, false)),
        ("the slot became hot-plug", |s| s.slot(at(0, 0x1d, 0), true)),
        ("the ACS control turned on egress", |s| s.set(at(0, 0x1d, 0), 0x104, u32::from(SV | EC) << 16 | u32::from(ACS_ALL))),
        ("the ACS capability gone", |s| s.set(at(0, 0x1d, 0), 0x100, 0)),
    ];
    for (what, change) in changes {
        let mut space = one_port(ACS_ALL);
        let tree = walk(&space, 255);
        let (port, endpoint) = (tree.functions[1], tree.functions[2]);
        let mut facts = tree.port(port_at);
        change(&mut space);
        // The rule judges the boot walk, which still says confined.
        assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), CONFINED, "{what}");
        assert!(!rule::unchanged(&space, &port, &endpoint, &facts), "{what}");
        // Nothing is written to a port that changed.
        let before = (space.read(port_at, 0x104), space.read(port_at, 4));
        assert!(!rule::isolate(&mut space, &port, &endpoint, &mut facts), "{what}");
        assert_eq!((space.read(port_at, 0x104), space.read(port_at, 4)), before, "{what}");
        assert!(!facts.isolated, "{what}");

        // The same change after the isolation: the attach sees it.
        let mut space = one_port(ACS_ALL);
        let mut facts = tree.port(port_at);
        assert!(rule::isolate(&mut space, &port, &endpoint, &mut facts), "{what}");
        assert!(facts.isolated && rule::unchanged(&space, &port, &endpoint, &facts), "{what}");
        // Isolating again (a second claim) checks against what was written.
        assert!(rule::isolate(&mut space, &port, &endpoint, &mut facts), "{what}");
        change(&mut space);
        assert!(!rule::unchanged(&space, &port, &endpoint, &facts), "{what}");
    }
    // Forwarding turned off after the isolation.
    let mut space = one_port(ACS_ALL);
    let tree = walk(&space, 255);
    let (port, endpoint) = (tree.functions[1], tree.functions[2]);
    let mut facts = tree.port(port_at);
    assert!(rule::unchanged(&space, &port, &endpoint, &facts));
    assert!(rule::isolate(&mut space, &port, &endpoint, &mut facts));
    space.set(port_at, 0x04, 0x0010_0003);
    assert!(!rule::unchanged(&space, &port, &endpoint, &facts));
    // The boot snapshot of another port is not this one's.
    let other = Port { acs: None, ..facts };
    assert!(!rule::unchanged(&space, &port, &endpoint, &other));
}

#[test]
fn the_laptops_report_says_so() {
    let space = laptop();
    let ecam = Ecam::new(0xc000_0000, 0, 0, 0x49).unwrap();
    let dmar = laptop_dmar();
    let mut units = [None; UNITS];
    units[0] = Some(Caps { version: 0x40, capability: 0x01c0_000c_4066_0462, extended: 0x0000_029a_00f0_505e });
    units[1] = Some(Caps { version: 0x10, capability: 0x00d2_008c_4066_0462, extended: 0x0000_0000_00f0_50da });
    units[2] = units[1];
    let mut out = String::new();
    let input = Input { config: &space, ecam: Some(&ecam), dmar: Ok(&dmar), units, spaces: 8, functions_kept: 64, bridges_kept: 32 };
    report::write(&mut out, &input).unwrap();
    for line in [
        "VT-d: DMAR with 3 units, 2 of which the kernel would drive; 1 reserved regions",
        "NVMe: 05:00.0 1179:011a",
        "  behind 00:1d.0 8086:43b0 Some(RootPort)",
        "  port ACS: capability SV TB RR CR UF; control none",
        "  other functions on its bus: 0; functions of the port's device: 1",
        "  functions 1 to 7 of the port's device, asked whatever function 0 says: none answers",
        "  port slot Hot-Plug Capable: no",
        "  unit 2: the kernel would drive it",
        "  BAR0 at 0xb0000000, below 4 GiB",
        "  today: Confined { unit: 2, weaker: false }",
    ] {
        assert!(out.contains(line), "missing {line:?} in\n{out}");
    }
    // The last indented line of the function's entry.
    let verdict_of = |name: &str| {
        let lines: Vec<&str> = out.lines().collect();
        let start = lines.iter().position(|l| l.starts_with(&format!("{name} "))).expect(name);
        let entry = lines[start + 1..].iter().take_while(|l| l.starts_with("    "));
        entry.last().unwrap().trim().to_string()
    };
    assert_eq!(verdict_of("05:00.0"), "may be handed out: confined by unit 2");
    assert_eq!(verdict_of("01:00.0"), "may be handed out: confined by unit 2");
    assert_eq!(verdict_of("0a:00.0"), "not handed out: SharedPort");
    assert_eq!(verdict_of("00:1d.0"), "not handed out: NotEndpoint");
    assert_eq!(verdict_of("00:02.0"), "not handed out: Reserved");
}

// ---- What must stay refused ------------------------------------------------

/// One root port 00:1d.0, alone, to bus 1, with `acs`, and an endpoint 01:00.0.
fn one_port(acs: u16) -> Space {
    let mut s = Space::default();
    s.endpoint(at(0, 0, 0), (0x8086, 1), 0x06_0000, false);
    s.root_port(at(0, 0x1d, 0), 1, acs, false);
    s.endpoint(at(1, 0, 0), (0x1b36, 0x0010), 0x01_0802, false);
    s
}

#[test]
fn a_root_port_with_or_without_acs_alone_in_its_device_hands_out_its_endpoint() {
    let dmar = catch_all(None);
    for acs in [ACS_ALL, 0, SV | RR | CR] {
        let mut space = one_port(acs);
        let tree = walk(&space, 255);
        assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), CONFINED, "ACS {acs:#x}");
        assert_eq!(buses(&tree, &dmar, 0), [1]);
        // Isolation: the ACS bits the port has, and forwarding.
        let (port, endpoint) = (tree.functions[1], tree.functions[2]);
        assert!(rule::isolate(&mut space, &port, &endpoint, &mut tree.port(port.address)));
        let control = (space.read(port.address, 0x104) >> 16) as u16;
        assert_eq!(control, acs & ACS_ISOLATE, "ACS {acs:#x}");
        assert_eq!(space.read(port.address, 4) & 0xffff, 0x0007);
        // The status register is not written.
        assert_eq!(space.read(port.address, 4) >> 16, 0x0010);
    }
}

/// ACS capability and control bits beyond those the kernel turns on.
const EC: u16 = 1 << 5;
const DT: u16 = 1 << 6;

#[test]
fn isolation_sets_the_acs_control_to_exactly_the_bits_wanted() {
    // Firmware left P2P Egress Control and Direct Translated P2P on, and
    // Translation Blocking off.
    let mut space = one_port(ACS_ALL | EC | DT);
    let at_port = at(0, 0x1d, 0);
    space.set(at_port, 0x104, u32::from(SV | EC | DT) << 16 | u32::from(ACS_ALL | EC | DT));
    let tree = walk(&space, 255);
    let (port, endpoint) = (tree.functions[1], tree.functions[2]);
    assert!(rule::isolate(&mut space, &port, &endpoint, &mut tree.port(port.address)));
    assert_eq!(space.read(at_port, 0x104), u32::from(ACS_ALL) << 16 | u32::from(ACS_ALL | EC | DT));
    assert_eq!(ACS_ISOLATE, ACS_ALL);
    // A bit that does not clear: the port did not take the settings.
    let mut stuck = one_port(ACS_ALL | EC);
    stuck.set(at_port, 0x104, u32::from(EC) << 16 | u32::from(ACS_ALL | EC));
    stuck.writable.insert((at_port, 0x104), u32::from(ACS_ALL) << 16);
    let tree = walk(&stuck, 255);
    assert!(!rule::isolate(&mut stuck, &port, &endpoint, &mut tree.port(port.address)));
}

#[test]
fn a_port_that_does_not_take_the_settings_refuses_the_claim() {
    // ACS control is read-only.
    let mut deaf = one_port(ACS_ALL);
    deaf.writable.insert((at(0, 0x1d, 0), 0x104), 0);
    let tree = walk(&deaf, 255);
    let (port, endpoint) = (tree.functions[1], tree.functions[2]);
    let mut facts = tree.port(port.address);
    assert!(!rule::isolate(&mut deaf, &port, &endpoint, &mut facts));
    assert!(!facts.isolated);
    // Bus mastering does not stick.
    let mut stuck = one_port(ACS_ALL);
    stuck.writable.insert((at(0, 0x1d, 0), 0x04), 0x0000_0003);
    assert!(!rule::isolate(&mut stuck, &port, &endpoint, &mut tree.port(port.address)));
    // The port is gone.
    let mut gone = Space::default();
    assert!(!rule::isolate(&mut gone, &port, &endpoint, &mut tree.port(port.address)));
}

#[test]
fn a_device_behind_a_switch_is_refused() {
    let mut s = Space::default();
    s.root_port(at(0, 0x1d, 0), 1, ACS_ALL, false);
    s.registers.get_mut().insert((at(0, 0x1d, 0), 0x18), 0x0003_0100);
    s.bridge(at(1, 0, 0), (0x10b5, 1), (2, 3), UPSTREAM, ACS_ALL, false);
    s.bridge(at(2, 0, 0), (0x10b5, 2), (3, 3), DOWNSTREAM, ACS_ALL, false);
    s.endpoint(at(3, 0, 0), (0x1b36, 0x0010), 0x01_0802, false);
    let tree = walk(&s, 255);
    assert_eq!(tree.functions.len(), 4);
    let dmar = catch_all(None);
    assert_eq!(rule_of(&tree, &dmar, at(3, 0, 0)), Verdict::Refused(Reason::BehindBridge));
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::NotEndpoint));
    assert!(buses(&tree, &dmar, 0).is_empty());
}

#[test]
fn a_device_behind_a_port_with_other_functions_is_refused() {
    let dmar = catch_all(None);
    // A port without ACS with a sibling, and one with ACS whose sibling has
    // none: what is behind either shares a group with the other.
    for acs in [(0, ACS_ALL), (ACS_ALL, 0), (0, 0), (ACS_ALL, ACS_ALL)] {
        let mut s = Space::default();
        s.root_port(at(0, 0x1c, 0), 1, acs.0, true);
        s.root_port(at(0, 0x1c, 1), 2, acs.1, false);
        s.endpoint(at(1, 0, 0), (0x1b36, 0x0010), 0x01_0802, false);
        s.endpoint(at(2, 0, 0), (0x1234, 0x11e8), 0x00_ff00, false);
        let tree = walk(&s, 255);
        assert_eq!(tree.functions.len(), 4);
        for endpoint in [at(1, 0, 0), at(2, 0, 0)] {
            assert_eq!(rule_of(&tree, &dmar, endpoint), Verdict::Refused(Reason::SharedPort), "{acs:?}");
        }
        assert!(buses(&tree, &dmar, 0).is_empty());
    }
}

#[test]
fn a_second_endpoint_in_the_group_refuses_both() {
    let dmar = catch_all(None);
    // Two functions of one device behind the port.
    let mut s = one_port(ACS_ALL);
    s.endpoint(at(1, 0, 0), (0x1b36, 0x0010), 0x01_0802, true);
    s.endpoint(at(1, 0, 1), (0x1234, 0x11e8), 0x00_ff00, false);
    let tree = walk(&s, 255);
    for endpoint in [at(1, 0, 0), at(1, 0, 1)] {
        assert_eq!(rule_of(&tree, &dmar, endpoint), Verdict::Refused(Reason::SharedGroup));
    }
    // A second function that function 0 does not admit to.
    let mut s = one_port(ACS_ALL);
    s.endpoint(at(1, 0, 3), (0x1234, 0x11e8), 0x00_ff00, false);
    let tree = walk(&s, 255);
    assert_eq!(tree.functions.len(), 3);
    assert!(tree.port(at(0, 0x1d, 0)).hidden);
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::SharedGroup));
    // With ARI forwarding on, a function 8 or above (device 1 and up) is
    // looked for; without it, device 1 may be an alias and is not.
    let mut s = one_port(ACS_ALL);
    s.endpoint(at(1, 4, 2), (0x1234, 0x11e8), 0x00_ff00, false);
    let tree = walk(&s, 255);
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), CONFINED);
    s.set(at(0, 0x1d, 0), 0x40 + 0x28, 1 << 5);
    let tree = walk(&s, 255);
    assert!(tree.port(at(0, 0x1d, 0)).hidden);
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::SharedGroup));
    // More functions on the machine than the kernel keeps: one of them may
    // be behind the port.
    let mut tree = walk(&one_port(ACS_ALL), 255);
    tree.complete = false;
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::SharedGroup));
    assert!(buses(&tree, &dmar, 0).is_empty());
}

#[test]
fn a_port_that_is_not_a_root_port_with_one_bus_is_refused() {
    let dmar = catch_all(None);
    let refused = |s: &Space| rule_of(&walk(s, 255), &dmar, at(1, 0, 0));
    // A PCI Express to PCI bridge: its devices share requester IDs.
    let mut s = one_port(0);
    s.bridge(at(0, 0x1d, 0), (0x8086, 1), (1, 1), PCIE_TO_PCI, 0, false);
    assert_eq!(refused(&s), Verdict::Refused(Reason::BehindBridge));
    // A bridge with no PCI Express capability.
    let mut s = one_port(0);
    s.bridge(at(0, 0x1d, 0), (0x8086, 1), (1, 1), 0, 0, false);
    s.registers.get_mut().remove(&(at(0, 0x1d, 0), 0x34));
    s.registers.get_mut().remove(&(at(0, 0x1d, 0), 0x40));
    assert_eq!(refused(&s), Verdict::Refused(Reason::BehindBridge));
    // Buses reserved below its own, as for hot plug.
    let mut s = one_port(ACS_ALL);
    s.set(at(0, 0x1d, 0), 0x18, 0x0004_0100);
    assert_eq!(refused(&s), Verdict::Refused(Reason::BehindBridge));
    // A port the walk did not follow is not in the tree's view of the endpoint.
    let tree = walk(&one_port(ACS_ALL), 255);
    let mut unfollowed = Found { functions: tree.functions.clone(), ports: tree.ports.clone(), complete: true };
    unfollowed.functions[1].below = pci::Below::Refused;
    assert_eq!(rule_of(&unfollowed, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::BehindBridge));
    // An endpoint whose port is not among the functions kept.
    let mut lost = Found { functions: tree.functions.clone(), ports: tree.ports.clone(), complete: true };
    lost.functions.remove(1);
    assert_eq!(rule_of(&lost, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::BehindBridge));
}

#[test]
fn reserved_memory_or_an_undriven_unit_holds_it_back() {
    let tree = walk(&one_port(ACS_ALL), 255);
    // Reserved memory for the endpoint, or for the port (and so for what is
    // behind it): the unit is not driven.
    for reserved in [(ENDPOINT, at(1, 0, 0)), (BRIDGE, at(0, 0x1d, 0)), (ENDPOINT, at(0, 0, 0))] {
        let dmar = catch_all(Some(reserved));
        assert_eq!(driven(&dmar, &tree), [false]);
        let named = reserved.1 != at(0, 0, 0);
        let why = if named { Reason::Reserved } else { Reason::NotDriven };
        assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(why), "{reserved:?}");
        // Were the unit driven anyway, the regions still refuse it.
        let machine = Machine::Units { dmar: &dmar, driven: &[true], remapping: true };
        let endpoint = &tree.functions[2];
        let expected = if named { Verdict::Refused(Reason::Reserved) } else { CONFINED };
        assert_eq!(verdict(endpoint, machine, &Config::NONE, &tree), expected, "{reserved:?}");
    }
    // A unit for the port and another for everything: the table contradicts
    // itself about the endpoint's path.
    let dmar = table(&[
        unit(false, 0xfed9_0000, &[scope(ENDPOINT, 0, 0, &[(0x1d, 0)])]),
        unit(true, 0xfed9_1000, &[]),
    ]);
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::Conflict));
    // A unit that names the port as a bridge covers both.
    let dmar = table(&[
        unit(false, 0xfed9_0000, &[scope(BRIDGE, 0, 0, &[(0x1d, 0)])]),
        unit(true, 0xfed9_1000, &[]),
    ]);
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), CONFINED);
    assert_eq!(buses(&tree, &dmar, 0), [1]);
    assert!(buses(&tree, &dmar, 1).is_empty());
    // No IOMMU: only if the boot option names it, and then trusted.
    let endpoint = &tree.functions[2];
    assert_eq!(verdict(endpoint, Machine::None, &Config::NONE, &tree), Verdict::Refused(Reason::NotTrusted));
    let named = Config::parse(b"trusted-dma=01:00.0");
    assert_eq!(verdict(endpoint, Machine::None, &named, &tree), Verdict::Trusted);
    assert_eq!(verdict(endpoint, Machine::Unreadable, &named, &tree), Verdict::Refused(Reason::NotDriven));
}

#[test]
fn a_port_whose_device_hides_another_function_is_refused() {
    // 00:1d.0 does not say it has other functions, but 00:1d.1, a second
    // root port with an endpoint of its own, answers. The walk finds three
    // functions and misses the second port and what is behind it.
    let dmar = catch_all(None);
    let mut s = one_port(ACS_ALL);
    s.root_port(at(0, 0x1d, 1), 2, ACS_ALL, false);
    s.endpoint(at(2, 0, 0), (0x1234, 0x11e8), 0x00_ff00, false);
    let tree = walk(&s, 255);
    assert_eq!(tree.functions.len(), 3);
    assert!(tree.port(at(0, 0x1d, 0)).siblings);
    assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::SharedPort));
    assert!(buses(&tree, &dmar, 0).is_empty());
    // Any of functions 1 to 7, whatever it is.
    for function in 1..8 {
        let mut s = one_port(ACS_ALL);
        s.endpoint(at(0, 0x1d, function), (0x8086, 2), 0x08_8000, false);
        let tree = walk(&s, 255);
        assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(Reason::SharedPort), "00:1d.{function}");
    }
    // Alone, it is not.
    assert!(!walk(&one_port(ACS_ALL), 255).port(at(0, 0x1d, 0)).siblings);
}

/// What a function there may answer to a read of its ID: two that are
/// devices, then invalid, "not ready yet", and each half of "absent".
const ANSWERS: [u32; 6] = [0x11e8_1234, 0x43b1_8086, 0, 0xffff_0001, 0x1234_ffff, 0xffff_1234];

/// An endpoint 00:10.0 on the root bus.
fn on_the_root_bus(multi: bool) -> Space {
    let mut s = one_port(ACS_ALL);
    s.endpoint(at(0, 0x10, 0), (0x1234, 0x11e8), 0x00_ff00, multi);
    s
}

#[test]
fn a_function_whose_device_has_an_unannounced_one_is_refused() {
    let dmar = catch_all(None);
    let edu = at(0, 0x10, 0);
    let named = Config::parse(b"trusted-dma=00:10.0");
    let trusted = |tree: &Found| {
        let f = tree.functions.iter().find(|f| f.address == edu).unwrap();
        verdict(f, Machine::None, &named, tree)
    };
    // Alone, it is handed out: whatever function 0 says, none answers.
    for multi in [false, true] {
        let tree = walk(&on_the_root_bus(multi), 255);
        assert!(rule::alone(&tree, edu) && !rule::unlisted(&tree, edu));
        assert_eq!(rule_of(&tree, &dmar, edu), CONFINED);
        assert_eq!(trusted(&tree), Verdict::Trusted);
    }
    for function in 1..8 {
        for id in ANSWERS {
            let mut s = on_the_root_bus(false);
            let bare = walk(&s, 255).functions;
            s.set(at(0, 0x10, function), 0, id);
            let tree = walk(&s, 255);
            let what = format!("00:10.{function} answers {id:#010x}");
            // The walk lists what it did without it.
            assert_eq!(tree.functions, bare, "{what}");
            assert_eq!(rule_of(&tree, &dmar, edu), Verdict::Refused(Reason::MultiFunction), "{what}");
            assert_eq!(trusted(&tree), Verdict::Refused(Reason::MultiFunction), "{what}");
            assert!(rule::unlisted(&tree, edu), "{what}");
            // Another device is not held back by it.
            assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), CONFINED, "{what}");
        }
    }
    // Function 0 says there are others, and the walk does not list the one
    // that is not ready yet.
    let mut s = on_the_root_bus(true);
    s.set(at(0, 0x10, 2), 0, 0xffff_0001);
    assert_eq!(rule_of(&walk(&s, 255), &dmar, edu), Verdict::Refused(Reason::MultiFunction));
    // Function 0 is not there: nothing of the device is listed, so there is
    // nothing to hand out.
    let mut s = one_port(ACS_ALL);
    s.endpoint(at(0, 0x10, 1), (0x1234, 0x11e8), 0x00_ff00, false);
    assert!(walk(&s, 255).functions.iter().all(|f| f.address.device() != 0x10));
}

#[test]
fn behind_a_root_port_any_answer_is_a_function() {
    let dmar = catch_all(None);
    for function in 1..8 {
        for id in ANSWERS {
            for (other, why) in [(at(1, 0, function), Reason::SharedGroup), (at(0, 0x1d, function), Reason::SharedPort)] {
                let mut s = one_port(ACS_ALL);
                let alone = walk(&s, 255);
                s.set(other, 0, id);
                let tree = walk(&s, 255);
                assert_eq!(rule_of(&tree, &dmar, at(1, 0, 0)), Verdict::Refused(why), "{other:?} {id:#010x}");
                // Come after the walk, it is found at the claim.
                let (port, endpoint) = (alone.functions[1], alone.functions[2]);
                assert!(!rule::isolate(&mut s, &port, &endpoint, &mut alone.port(port.address)), "{other:?} {id:#010x}");
            }
        }
    }
}

/// A claim of `function` as the kernel prepares it, `holder` its root port or
/// itself.
fn claim(s: &mut Space, tree: &mut Found, holder: Address, function: Address) -> Result<(), Unprepared> {
    let of = |at| *tree.functions.iter().find(|f| f.address == at).expect("found");
    let (holder, function) = (of(holder), of(function));
    rule::prepare(s, &holder, &function, tree.ports.get_mut(&holder.address).unwrap())
}

#[test]
fn a_sibling_that_comes_after_the_walk_is_found_at_the_claim() {
    let dmar = catch_all(None);
    let edu = at(0, 0x10, 0);
    let refused = Verdict::Refused(Reason::MultiFunction);
    for function in 1..8 {
        let mut s = on_the_root_bus(false);
        let mut tree = walk(&s, 255);
        assert_eq!(claim(&mut s, &mut tree, edu, edu), Ok(()));
        assert_eq!(rule_of(&tree, &dmar, edu), CONFINED);
        s.endpoint(at(0, 0x10, function), (0x1234, 0x11e8), 0x00_ff00, false);
        // The rule judges the boot walk, until the device is asked again.
        assert_eq!(rule_of(&tree, &dmar, edu), CONFINED);
        assert_eq!(claim(&mut s, &mut tree, edu, edu), Err(Unprepared::Sibling), "00:10.{function}");
        assert_eq!(rule_of(&tree, &dmar, edu), refused);
        // It stays so when the sibling hides again, and when nothing of the
        // device answers.
        for mut s in [on_the_root_bus(false), one_port(ACS_ALL)] {
            assert_eq!(claim(&mut s, &mut tree, edu, edu), Err(Unprepared::Sibling), "00:10.{function}");
            assert_eq!(rule_of(&tree, &dmar, edu), refused);
        }
        // A sibling answers while the function itself does not.
        let mut tree = walk(&on_the_root_bus(false), 255);
        let mut s = one_port(ACS_ALL);
        s.endpoint(at(0, 0x10, function), (0x1234, 0x11e8), 0x00_ff00, false);
        assert_eq!(claim(&mut s, &mut tree, edu, edu), Err(Unprepared::Sibling), "00:10.{function}");
        assert_eq!(rule_of(&tree, &dmar, edu), refused);
    }
}

#[test]
fn a_function_silent_at_the_claim_is_asked_again_at_the_next() {
    let dmar = catch_all(None);
    let edu = at(0, 0x10, 0);
    let mut s = on_the_root_bus(false);
    let mut tree = walk(&s, 255);
    for _ in 0..2 {
        // Nothing of the device answers.
        assert_eq!(claim(&mut one_port(ACS_ALL), &mut tree, edu, edu), Err(Unprepared::Silent));
        assert_eq!(rule_of(&tree, &dmar, edu), CONFINED);
        assert_eq!(claim(&mut s, &mut tree, edu, edu), Ok(()));
    }
}

#[test]
fn behind_a_root_port_the_claim_isolates_the_port() {
    let dmar = catch_all(None);
    let (port, endpoint, edu) = (at(0, 0x1d, 0), at(1, 0, 0), at(0, 0x10, 0));
    let isolated = |s: &Space| s.read(port, 0x104) >> 16 == u32::from(ACS_ALL) && s.read(port, 4) & 6 == 6;
    let mut s = on_the_root_bus(false);
    let mut tree = walk(&s, 255);
    // A claim on the root bus leaves the port alone.
    assert_eq!(claim(&mut s, &mut tree, edu, edu), Ok(()));
    assert!(!isolated(&s));
    // Rested on anything but its own port, a claim is refused; so is one on
    // the root bus that is rested on a port. Nothing is written or marked.
    for (holder, function) in [(endpoint, endpoint), (edu, endpoint), (port, edu)] {
        assert_eq!(claim(&mut s, &mut tree, holder, function), Err(Unprepared::Port));
    }
    assert!(!isolated(&s) && tree.ports.values().all(|facts| !facts.refused));
    assert_eq!(rule_of(&tree, &dmar, endpoint), CONFINED);
    for _ in 0..2 {
        assert_eq!(claim(&mut s, &mut tree, port, endpoint), Ok(()));
        assert!(isolated(&s) && tree.port(port).isolated);
    }
    // The endpoint is silent, or another function answers: refused for the
    // boot, also when all is as before.
    for change in [
        (|s| s.registers.get_mut().retain(|&(a, _), _| a != at(1, 0, 0))) as fn(&mut Space),
        |s| s.set(at(1, 0, 3), 0, 0),
    ] {
        let mut s = one_port(ACS_ALL);
        let mut tree = walk(&s, 255);
        change(&mut s);
        for mut s in [s, one_port(ACS_ALL)] {
            assert_eq!(claim(&mut s, &mut tree, port, endpoint), Err(Unprepared::Port));
            assert!(!isolated(&s));
            assert_eq!(rule_of(&tree, &dmar, endpoint), Verdict::Refused(Reason::PortRefused));
        }
    }
}

/// A configuration space that goes silent after some reads.
struct Fading(Space, Cell<usize>);

impl ConfigRead for Fading {
    fn read(&self, at: Address, offset: u16) -> u32 {
        let left = self.1.get();
        self.1.set(left.saturating_sub(1));
        if left == 0 { u32::MAX } else { self.0.read(at, offset) }
    }
}

#[test]
fn the_function_itself_is_asked_last() {
    // Seven reads find the others silent, and the eighth that the function
    // still answers. Had it gone silent at any read before, the others may
    // have been silent for the same reason.
    let tree = walk(&on_the_root_bus(false), 255);
    let f = tree.functions.iter().find(|f| f.address == at(0, 0x10, 0)).unwrap();
    for reads in 0..=8 {
        let space = Fading(on_the_root_bus(false), Cell::new(reads));
        assert_eq!(rule::siblings(&space, f), reads < 8, "silent after {reads} reads");
    }
}

#[test]
fn the_report_names_a_function_that_only_looks_alone() {
    let mut s = on_the_root_bus(false);
    let ecam = Ecam::new(0xc000_0000, 0, 0, 0xff).unwrap();
    let dmar = catch_all(None);
    let line = "another function of its device answers and is not listed";
    let report = |s: &Space| {
        let mut out = String::new();
        let input = Input { config: s, ecam: Some(&ecam), dmar: Ok(&dmar), units: [None; UNITS], spaces: 8, functions_kept: 64, bridges_kept: 32 };
        report::write(&mut out, &input).unwrap();
        out
    };
    assert!(!report(&s).contains(line));
    s.endpoint(at(0, 0x10, 5), (0x1234, 0x11e8), 0x00_ff00, false);
    let out = report(&s);
    let entry = &out[out.find("00:10.0 1234:11e8").expect("listed")..];
    assert!(entry.contains(&format!("    {line}\n    not handed out: MultiFunction\n")), "{out}");
    assert_eq!(out.matches(line).count(), 1);
}
