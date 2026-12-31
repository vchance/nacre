use std::collections::HashMap;

use pci::*;

/// Made-up configuration space. A register takes writes only in the bits its
/// write mask allows, as a BAR does.
#[derive(Default)]
struct Fake {
    registers: HashMap<(Address, u16), u32>,
    masks: HashMap<(Address, u16), u32>,
    present: Vec<Address>,
    writes: Vec<(Address, u16, u32)>,
}

impl ConfigRead for Fake {
    fn read(&self, at: Address, offset: u16) -> u32 {
        assert!(offset < 4096 && offset.is_multiple_of(4));
        if !self.present.contains(&at) {
            return u32::MAX;
        }
        self.registers.get(&(at, offset)).copied().unwrap_or(0)
    }
}

impl ConfigWrite for Fake {
    fn write(&mut self, at: Address, offset: u16, value: u32) {
        self.writes.push((at, offset, value));
        let mask = self.masks.get(&(at, offset)).copied().unwrap_or(0);
        let old = self.read(at, offset);
        self.registers
            .insert((at, offset), old & !mask | value & mask);
    }
}

fn at(bus: u8, device: u8, function: u8) -> Address {
    Address::new(0, bus, device, function).unwrap()
}

impl Fake {
    fn set(&mut self, at: Address, offset: u16, value: u32) {
        self.registers.insert((at, offset), value);
    }

    fn endpoint(&mut self, at: Address) {
        self.present.push(at);
        self.set(at, 0, 0x1041_1af4);
        self.set(at, 8, 0x0200_0001);
    }

    fn bridge(&mut self, at: Address, secondary: u8, subordinate: u8) {
        self.present.push(at);
        self.set(at, 0, 0x000c_1b36);
        self.set(at, 8, 0x0604_0000);
        self.set(at, 0xc, 1 << 16);
        let buses = u32::from(subordinate) << 16 | u32::from(secondary) << 8;
        self.set(at, 0x18, buses | u32::from(at.bus()));
    }

    /// Makes `at` multifunction.
    fn multi(&mut self, at: Address) {
        let header = self.read(at, 0xc);
        self.set(at, 0xc, header | 0x80 << 16);
    }

    fn bar(&mut self, at: Address, index: u16, value: u32, mask: u32) {
        self.set(at, 0x10 + 4 * index, value);
        self.masks.insert((at, 0x10 + 4 * index), mask);
    }

    /// A capability list: (offset, id) in order.
    fn list(&mut self, at: Address, caps: &[(u8, u8)]) {
        let command = self.read(at, 4);
        self.set(at, 4, command | 0x10 << 16);
        self.set(at, 0x34, u32::from(caps[0].0));
        for (i, &(offset, id)) in caps.iter().enumerate() {
            let next = caps.get(i + 1).map_or(0, |c| c.0);
            self.set(at, offset.into(), u32::from(next) << 8 | u32::from(id));
        }
    }

    fn or(&mut self, at: Address, offset: u16, value: u32) {
        let old = self.read(at, offset);
        self.set(at, offset, old | value);
    }
}

fn window() -> Ecam {
    Ecam::new(0x4000_0000, 0, 0, 255).unwrap()
}

fn scan(fake: &Fake) -> Vec<Function> {
    let mut found = Vec::new();
    enumerate(fake, &window(), |f| found.push(f));
    found
}

fn one(fake: &Fake, address: Address) -> Function {
    scan(fake)
        .into_iter()
        .find(|f| f.address == address)
        .unwrap()
}

#[test]
fn ecam_offsets() {
    let ecam = Ecam::new(0x1000_0000, 2, 4, 7).unwrap();
    assert_eq!(ecam.size(), 4 << 20);
    let a = Address::new(2, 5, 3, 1).unwrap();
    assert_eq!(
        ecam.offset(a, 0x10),
        Some(1 << 20 | 3 << 15 | 1 << 12 | 0x10)
    );
    assert_eq!(ecam.offset(a, 0x11), None);
    assert_eq!(ecam.offset(a, 4096), None);
    assert_eq!(ecam.offset(at(5, 0, 0), 0), None, "other segment");
    assert_eq!(ecam.offset(Address::new(2, 8, 0, 0).unwrap(), 0), None);
    assert_eq!(Ecam::new(0, 0, 2, 1), None);
    assert_eq!(Ecam::new(u64::MAX - 0xfff, 0, 0, 0), None);
    assert_eq!(Ecam::new(0x10, 0, 0, 0), None);
    assert_eq!(Address::new(0, 0, 32, 0), None);
    assert_eq!(Address::new(0, 0, 0, 8), None);
    assert_eq!(at(3, 2, 1).requester_id(), 0x0311);
}

fn table(entries: &[(u64, u16, u8, u8)]) -> Vec<u8> {
    let mut t = vec![0; 44];
    t[..4].copy_from_slice(b"MCFG");
    for &(base, segment, first, last) in entries {
        t.extend(base.to_le_bytes());
        t.extend(segment.to_le_bytes());
        t.extend([first, last, 0, 0, 0, 0]);
    }
    let length = t.len() as u32;
    t[4..8].copy_from_slice(&length.to_le_bytes());
    let sum = t.iter().fold(0u8, |s, &b| s.wrapping_add(b));
    t[9] = 0u8.wrapping_sub(sum);
    t
}

#[test]
fn mcfg_table() {
    let mut t = table(&[
        (0xb000_0000, 0, 0, 255),
        (0xc000_0000, 1, 0x20, 0x3f),
        (0xd000_0000, 2, 5, 4),
        (u64::MAX - 0xfffff, 3, 0, 255),
    ]);
    let found: Vec<_> = mcfg(&t).unwrap().collect();
    assert_eq!(
        found,
        [
            Ecam::new(0xb000_0000, 0, 0, 255).unwrap(),
            // The table's base is bus 0's.
            Ecam::new(0xc200_0000, 1, 0x20, 0x3f).unwrap(),
        ]
    );
    // Bytes after the table are not part of it.
    t.push(1);
    assert!(mcfg(&t).is_some());
    t[50] ^= 1;
    assert!(mcfg(&t).is_none(), "checksum");
    assert!(mcfg(&t[..40]).is_none());
    assert!(mcfg(b"MCFG\xff\xff\xff\xff").is_none());
    assert!(mcfg(&[]).is_none());
}

#[test]
fn functions_and_bridges() {
    let mut f = Fake::default();
    f.endpoint(at(0, 0, 0));
    // Function 0 without the multifunction bit hides function 1.
    f.endpoint(at(0, 0, 1));
    f.endpoint(at(0, 1, 0));
    f.multi(at(0, 1, 0));
    f.endpoint(at(0, 1, 5));
    // Function 3 with no function 0 is not looked for.
    f.endpoint(at(0, 2, 3));
    f.bridge(at(0, 3, 0), 1, 3);
    f.bridge(at(1, 0, 0), 2, 2);
    f.endpoint(at(2, 4, 0));
    f.bridge(at(0, 4, 0), 0, 0);
    let found = scan(&f);
    let addresses: Vec<_> = found.iter().map(|f| f.address).collect();
    assert_eq!(
        addresses,
        [
            at(0, 0, 0),
            at(0, 1, 0),
            at(0, 1, 5),
            at(0, 3, 0),
            at(0, 4, 0),
            at(1, 0, 0),
            at(2, 4, 0),
        ]
    );
    assert_eq!(found[0].vendor, 0x1af4);
    assert_eq!(found[0].device, 0x1041);
    assert_eq!(found[0].class, 0x020000);
    assert_eq!(found[0].revision, 1);
    assert_eq!(found[3].below, Below::Scanned);
    assert_eq!(found[4].below, Below::Unnumbered);
    assert_eq!(found[6].parent, Some(at(1, 0, 0)));
    assert_eq!(found[5].parent, Some(at(0, 3, 0)));
}

#[test]
fn broken_bridges_neither_loop_nor_repeat() {
    let mut f = Fake::default();
    f.bridge(at(0, 0, 0), 1, 5);
    // Same bus again.
    f.bridge(at(0, 1, 0), 1, 5);
    // Backwards, to itself, outside its parent, subordinate below secondary.
    f.bridge(at(1, 0, 0), 1, 5);
    f.bridge(at(1, 1, 0), 6, 9);
    f.bridge(at(1, 2, 0), 3, 2);
    f.bridge(at(1, 3, 0), 2, 255);
    // Clamped to the parent's range.
    f.bridge(at(2, 0, 0), 6, 6);
    let found = scan(&f);
    assert_eq!(found.len(), 7);
    let below = |a| found.iter().find(|f| f.address == a).unwrap().below;
    assert_eq!(below(at(0, 0, 0)), Below::Scanned);
    for a in [
        at(0, 1, 0),
        at(1, 0, 0),
        at(1, 1, 0),
        at(1, 2, 0),
        at(2, 0, 0),
    ] {
        assert_eq!(below(a), Below::Refused, "{a:?}");
    }
}

#[test]
fn longest_chain_of_bridges() {
    let mut f = Fake::default();
    for bus in 0..255 {
        f.bridge(at(bus, 0, 0), bus + 1, 255);
    }
    f.endpoint(at(255, 0, 0));
    assert_eq!(scan(&f).len(), 256);
}

#[test]
fn every_bus_finds_other_roots() {
    let mut f = Fake::default();
    f.endpoint(at(0, 0, 0));
    f.endpoint(at(0x80, 0, 0));
    assert_eq!(scan(&f).len(), 1);
    let mut found = 0;
    enumerate_every_bus(&f, &window(), |_| found += 1);
    assert_eq!(found, 2);
}

#[test]
fn only_device_0_below_a_root_port() {
    let mut f = Fake::default();
    f.bridge(at(0, 0, 0), 1, 1);
    f.list(at(0, 0, 0), &[(0x40, 0x10)]);
    f.or(at(0, 0, 0), 0x40, 0x0042_0000);
    f.endpoint(at(1, 0, 0));
    f.endpoint(at(1, 1, 0));
    assert_eq!(scan(&f).len(), 2);
}

#[test]
fn bar_sizes_and_restore() {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.endpoint(a);
    f.set(a, 4, 0xffff_0007);
    f.masks.insert((a, 4), 0x0000_ffff);
    f.bar(a, 0, 0x0000_c001, 0x0000_ffe0); // 16-bit I/O, 32 bytes
    f.bar(a, 1, 0xfebf_0000, 0xffff_f000);
    f.bar(a, 2, 0x0000_000c, 0x0000_0000); // 64-bit, 8 GiB
    f.bar(a, 3, 0x0000_0008, 0xffff_fffe);
    f.bar(a, 5, 0xfe00_0000, 0xff0f_0000); // holes: broken
    let before = f.registers.clone();
    let function = one(&f, a);
    let bars = size_bars(&mut f, &function);
    let sizes = bars.map(|b| b.map(|b| (b.kind, b.address, b.size.unwrap())));
    assert_eq!(sizes[0], Some((BarKind::Io, 0xc000, 32)));
    assert_eq!(
        sizes[1],
        Some((
            BarKind::Memory32 {
                prefetchable: false
            },
            0xfebf_0000,
            0x1000
        ))
    );
    assert_eq!(
        sizes[2],
        Some((
            BarKind::Memory64 { prefetchable: true },
            0x8_0000_0000,
            8 << 30
        ))
    );
    assert_eq!(&sizes[3..], [None, None, None]);
    // Everything but the status half of the command register is as it was.
    let mut after = f.registers.clone();
    after.insert((a, 4), before[&(a, 4)]);
    // Registers nothing is behind were put back to zero.
    after.retain(|key, value| before.contains_key(key) || *value != 0);
    assert_eq!(after, before);
    // Decoding was off first and on again last, without writing status.
    assert_eq!(f.writes.first(), Some(&(a, 4, 4)));
    assert_eq!(f.writes.last(), Some(&(a, 4, 7)));

    f.writes.clear();
    let bars = read_bars(&f, &function);
    assert_eq!(bars[0].unwrap().address, 0xc000);
    assert_eq!(bars[2].unwrap().address, 0x8_0000_0000);
    assert_eq!(bars[2].unwrap().size, None);
    assert_eq!((bars[3], bars[4]), (None, None));
    assert!(f.writes.is_empty());
}

#[test]
fn bar_edges() {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.bridge(a, 0, 0);
    // A 64-bit BAR in a bridge's last register has no upper half: it must
    // not be taken from the bus numbers.
    f.bar(a, 1, 0x4, 0xffff_0000);
    let function = one(&f, a);
    assert_eq!(size_bars(&mut f, &function), [None; 6]);
    assert!(f.writes.iter().all(|&(_, offset, _)| offset != 0x18));

    // A host bridge keeps decoding.
    f.set(a, 8, 0x0600_0000);
    f.set(a, 0xc, 0);
    f.set(a, 4, 7);
    f.bar(a, 0, 0, 0xffff_0000);
    let function = one(&f, a);
    f.writes.clear();
    assert!(size_bars(&mut f, &function)[0].is_some());
    assert!(f.writes.iter().all(|&(_, offset, _)| offset != 4));

    // Gone since it was found: nothing is written.
    f.present.clear();
    f.writes.clear();
    assert_eq!(size_bars(&mut f, &function), [None; 6]);
    assert!(f.writes.is_empty());
}

#[test]
fn capability_lists_end() {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.endpoint(a);
    let function = one(&f, a);
    assert_eq!(capabilities(&f, &function).count(), 0, "status bit clear");
    f.list(a, &[(0x40, 1), (0x50, 5), (0x60, 9)]);
    assert_eq!(capabilities(&f, &function).count(), 3);
    // A loop back.
    f.set(a, 0x60, 0x4009);
    assert_eq!(capabilities(&f, &function).count(), 3);
    // Into the header.
    f.set(a, 0x60, 0x1009);
    assert_eq!(capabilities(&f, &function).count(), 3);
    // To itself.
    f.set(a, 0x40, 0x4001);
    assert_eq!(capabilities(&f, &function).count(), 1);

    assert_eq!(extended_capabilities(&f, &function).count(), 0);
    f.set(a, 0x100, 0x1401_000d);
    f.set(a, 0x140, 0x1001_000f);
    let ids: Vec<_> = extended_capabilities(&f, &function).map(|c| c.id).collect();
    assert_eq!(ids, [0x0d, 0x0f], "0x100 is not repeated");
}

#[test]
fn msi_msix_express() {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.endpoint(a);
    f.list(a, &[(0x40, 5), (0x50, 0x11), (0x60, 0x10)]);
    f.or(a, 0x40, (1 << 8 | 1 << 7 | 3 << 1) << 16);
    f.or(a, 0x50, 0x8007 << 16);
    f.set(a, 0x54, 0x2001);
    f.set(a, 0x58, 0x3004);
    f.or(a, 0x60, 0x0002 << 16);
    f.set(a, 0x64, 1 << 28);
    let function = one(&f, a);
    let cap = |id| find_capability(&f, &function, id).unwrap();
    let m = msi(&f, &function, cap(5)).unwrap();
    assert_eq!((m.vectors, m.address_64, m.masking), (8, true, true));
    let x = msix(&f, &function, cap(0x11)).unwrap();
    assert_eq!(
        (x.vectors, x.table, x.pending),
        (8, (1, 0x2000), (4, 0x3000))
    );
    let e = express(&f, &function, cap(0x10)).unwrap();
    assert_eq!(
        (e.version, e.port, e.function_reset),
        (2, PortType::Endpoint, true)
    );
    // Each only reads its own.
    assert_eq!(msi(&f, &function, cap(0x11)), None);
    assert_eq!(msix(&f, &function, cap(5)), None);
    assert_eq!(express(&f, &function, cap(5)), None);
    f.set(a, 0x54, 6);
    assert_eq!(msix(&f, &function, cap_at(0x11, 0x50)), None, "BAR 6");
}

fn cap_at(id: u8, offset: u8) -> Capability {
    Capability { id, offset }
}

#[test]
fn virtio_capabilities() {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.endpoint(a);
    f.list(a, &[(0x40, 9), (0x60, 9)]);
    f.or(a, 0x40, 0x0214_0000); // notify, 20 bytes
    f.set(a, 0x44, 4);
    f.set(a, 0x48, 0x3000);
    f.set(a, 0x4c, 0x1000);
    f.set(a, 0x50, 4);
    f.or(a, 0x60, 0x0818_0000); // shared memory, 24 bytes
    f.set(a, 0x64, 0x0102);
    f.set(a, 0x70, 1);
    f.set(a, 0x74, 2);
    let function = one(&f, a);
    let all: Vec<_> = capabilities(&f, &function)
        .filter_map(|c| virtio(&f, &function, c))
        .collect();
    assert_eq!(
        all,
        [
            VirtioCapability {
                kind: VirtioKind::Notify { multiplier: 4 },
                bar: 4,
                id: 0,
                offset: 0x3000,
                length: 0x1000,
            },
            VirtioCapability {
                kind: VirtioKind::SharedMemory,
                bar: 2,
                id: 1,
                offset: 1 << 32,
                length: 2 << 32,
            },
        ]
    );
    // Too short, a reserved BAR, past the end of the space, another vendor.
    f.set(a, 0x40, 0x0210_6009);
    assert_eq!(virtio(&f, &function, cap_at(9, 0x40)), None);
    f.set(a, 0x64, 6);
    assert_eq!(virtio(&f, &function, cap_at(9, 0x60)), None);
    f.set(a, 0xf8, 0x0110_0009);
    assert_eq!(virtio(&f, &function, cap_at(9, 0xf8)), None);
    let mut other = function;
    other.vendor = 0x8086;
    f.set(a, 0x64, 0);
    assert_eq!(virtio(&f, &other, cap_at(9, 0x60)), None);
}

#[test]
fn virtio_of_reports_the_first_region_and_stops_when_it_does_not_fit() {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.endpoint(a);
    f.list(a, &[(0x40, 9), (0x60, 9)]);
    f.or(a, 0x40, 0x0214_0000);
    f.set(a, 0x44, 4);
    f.set(a, 0x48, 0x3000);
    f.set(a, 0x4c, 0x1000);
    f.set(a, 0x50, 4);
    f.or(a, 0x60, 0x0110_0000);
    f.set(a, 0x64, 0);
    f.set(a, 0x68, 0x20);
    f.set(a, 0x6c, 0x38);
    let function = one(&f, a);
    let bars = [0x1000, 0, 0, 0, 0x4000, 0];
    let notify = virtio_of(&f, &function, bars, 2).unwrap();
    assert_eq!(
        (notify.bar, notify.offset, notify.length),
        (4, 0x3000, 0x1000)
    );
    assert!(matches!(notify.kind, VirtioKind::Notify { multiplier: 4 }));
    let common = virtio_of(&f, &function, bars, 1).unwrap();
    assert_eq!((common.bar, common.offset, common.length), (0, 0x20, 0x38));
    assert!(virtio_of(&f, &function, bars, 3).is_none());
    // The first notify no longer fits. The common region is not offered
    // in its place, and a second notify is not consulted.
    assert!(virtio_of(&f, &function, [0; 6], 2).is_none());
}

/// A flattened device tree from a list of nodes.
#[derive(Default)]
struct Tree {
    structure: Vec<u8>,
    strings: Vec<u8>,
}

impl Tree {
    fn word(&mut self, w: u32) {
        self.structure.extend(w.to_be_bytes());
    }
    fn pad(&mut self) {
        while !self.structure.len().is_multiple_of(4) {
            self.structure.push(0);
        }
    }
    fn begin(&mut self, name: &str) {
        self.word(1);
        self.structure.extend(name.bytes().chain([0]));
        self.pad();
    }
    fn end(&mut self) {
        self.word(2);
    }
    fn bytes(&mut self, name: &str, value: &[u8]) {
        let at = self.strings.len() as u32;
        self.strings.extend(name.bytes().chain([0]));
        self.word(3);
        self.word(value.len() as u32);
        self.word(at);
        self.structure.extend(value);
        self.pad();
    }
    fn cells(&mut self, name: &str, value: &[u32]) {
        let bytes: Vec<u8> = value.iter().flat_map(|w| w.to_be_bytes()).collect();
        self.bytes(name, &bytes);
    }
    fn blob(mut self) -> Vec<u8> {
        self.word(9);
        let size = 40 + self.structure.len() + self.strings.len();
        let header = [
            0xd00d_feed,
            size as u32,
            40,
            40 + self.structure.len() as u32,
            40,
            17,
            16,
            0,
            0,
            0,
        ];
        let mut blob: Vec<u8> = header.iter().flat_map(|w: &u32| w.to_be_bytes()).collect();
        blob.extend(self.structure);
        blob.extend(self.strings);
        blob
    }
}

/// The host node of QEMU's `virt`.
fn host_node(t: &mut Tree, status: &str) {
    t.begin("pcie@10000000");
    t.bytes("compatible", b"pci-host-ecam-generic\0");
    t.bytes("status", status.as_bytes());
    t.cells("#address-cells", &[3]);
    t.cells("#size-cells", &[2]);
    t.cells("reg", &[0x40, 0x1000_0000, 0, 0x1000_0000]);
    t.cells("bus-range", &[0, 255]);
    t.cells(
        "ranges",
        &[
            0x0100_0000,
            0,
            0,
            0,
            0x3eff_0000,
            0,
            0x1_0000, //
            0x0200_0000,
            0,
            0x1000_0000,
            0,
            0x1000_0000,
            0,
            0x2eff_0000, //
            0x4300_0000,
            0x80,
            0,
            0x80,
            0,
            0x80,
            0,
        ],
    );
    t.end();
}

fn hosts(blob: &[u8]) -> Vec<Host> {
    let mut found = Vec::new();
    device_tree_hosts(blob, |h| found.push(h));
    found
}

#[test]
fn device_tree_host() {
    let mut t = Tree::default();
    t.begin("");
    t.cells("#address-cells", &[2]);
    t.cells("#size-cells", &[2]);
    host_node(&mut t, "okay\0");
    host_node(&mut t, "disabled\0");
    t.end();
    let blob = t.blob();
    let found = hosts(&blob);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].ecam, Ecam::new(0x40_1000_0000, 0, 0, 255).unwrap());
    let w = found[0].windows;
    assert_eq!(
        w[0],
        Some(Window {
            space: Space::Io,
            prefetchable: false,
            pci: 0,
            cpu: 0x3eff_0000,
            size: 0x1_0000
        })
    );
    assert_eq!(w[1].unwrap().space, Space::Memory32);
    assert_eq!(
        w[2],
        Some(Window {
            space: Space::Memory64,
            prefetchable: true,
            pci: 0x80_0000_0000,
            cpu: 0x80_0000_0000,
            size: 0x80_0000_0000
        })
    );
    assert_eq!(w[3], None);
    for cut in 0..blob.len() {
        hosts(&blob[..cut]);
    }
}

#[test]
fn device_tree_host_behind_a_bus() {
    let mut t = Tree::default();
    t.begin("");
    t.begin("soc");
    t.cells("#address-cells", &[1]);
    t.cells("#size-cells", &[1]);
    t.cells("ranges", &[0, 4, 0, 0x8000_0000]);
    t.begin("pci@100000");
    t.bytes("compatible", b"pci-host-ecam-generic\0");
    t.cells("reg", &[0x10_0000, 0x20_0000]);
    t.cells("bus-range", &[0x10, 0xff]);
    t.cells("linux,pci-domain", &[3]);
    t.end();
    t.end();
    t.end();
    let found = hosts(&t.blob());
    // Two megabytes: two buses, starting at the first of `bus-range`.
    assert_eq!(
        found[0].ecam,
        Ecam::new(0x4_0010_0000, 3, 0x10, 0x11).unwrap()
    );
}

#[test]
fn not_a_device_tree() {
    assert!(hosts(&[]).is_empty());
    assert!(hosts(&[0xff; 64]).is_empty());
}

/// A function with the capabilities in `caps` (offset, id), MSI at 0x40 and
/// MSI-X at 0x50 when present, as a test needs them.
fn message_function(msi_cap: bool, msix_cap: bool) -> (Fake, Address, Function) {
    let mut f = Fake::default();
    let a = at(0, 0, 0);
    f.endpoint(a);
    let mut caps = vec![];
    if msi_cap {
        caps.push((0x40, 5));
    }
    if msix_cap {
        caps.push((0x50, 0x11));
    }
    if !caps.is_empty() {
        f.list(a, &caps);
    }
    // writable: the MSI control word's enable bit and the whole message
    for offset in [0x40u16, 0x50] {
        f.masks.insert((a, offset), 0x8001_0000);
    }
    for offset in [0x44u16, 0x48, 0x4c] {
        f.masks.insert((a, offset), u32::MAX);
    }
    if msi_cap {
        f.or(a, 0x40, 1 << 23); // 64-bit address
    }
    if msix_cap {
        f.or(a, 0x50, 0x0003 << 16); // 4 vectors
        f.set(a, 0x54, 1); // table in BAR 1, offset 0
        f.set(a, 0x58, 0x1000 | 1);
    }
    let function = one(&f, a);
    (f, a, function)
}

fn enabled(f: &Fake, a: Address) -> (bool, bool) {
    (f.read(a, 0x40) >> 16 & 1 == 1, f.read(a, 0x50) >> 31 & 1 == 1)
}

#[test]
fn message_default_prefers_msix() {
    let (mut f, a, function) = message_function(true, true);
    let place = arm_message(&mut f, &function, 0xfee0_0000, 7, MessageKind::MsixFirst);
    assert!(matches!(place, Some(MessagePlace::Table { .. })));
    assert_eq!(f.read(a, 0x44), 0, "MSI was not programmed");
    assert_eq!(enabled(&f, a), (false, false), "enabled once the table entry is written");
}

#[test]
fn message_msi_on_a_function_with_both() {
    let (mut f, a, function) = message_function(true, true);
    // MSI-X was on from before: the MSI request turns it off
    f.or(a, 0x50, 1 << 31);
    let place = arm_message(&mut f, &function, 0xfee0_1000, 9, MessageKind::Msi);
    assert_eq!(place, Some(MessagePlace::Config));
    assert_eq!(f.read(a, 0x44), 0xfee0_1000);
    assert_eq!(f.read(a, 0x4c) & 0xffff, 9);
    assert_eq!(enabled(&f, a), (true, false), "MSI on, MSI-X off");
    disarm_messages(&mut f, &function);
    assert_eq!(enabled(&f, a), (false, false), "both are cleared");
}

#[test]
fn message_msi_only_and_msix_only() {
    let (mut f, a, function) = message_function(true, false);
    assert_eq!(arm_message(&mut f, &function, 0xfee0_0000, 1, MessageKind::MsixFirst), Some(MessagePlace::Config));
    assert_eq!(enabled(&f, a).0, true);
    let (mut f, a, function) = message_function(true, false);
    assert_eq!(arm_message(&mut f, &function, 0xfee0_0000, 1, MessageKind::Msi), Some(MessagePlace::Config));
    assert_eq!(enabled(&f, a).0, true);

    // MSI-X only: the default uses it, MSI is refused and nothing changes
    let (mut f, a, function) = message_function(false, true);
    assert!(matches!(
        arm_message(&mut f, &function, 0xfee0_0000, 1, MessageKind::MsixFirst),
        Some(MessagePlace::Table { .. })
    ));
    let (mut f, a2, function) = message_function(false, true);
    f.or(a2, 0x50, 1 << 31); // MSI-X on from before
    let writes = f.writes.len();
    assert_eq!(arm_message(&mut f, &function, 0xfee0_0000, 1, MessageKind::Msi), None);
    assert_eq!(f.writes.len(), writes, "nothing was written");
    assert_eq!(enabled(&f, a2), (false, true), "and MSI-X was not touched, nor used in its place");
    let _ = a;
}

#[test]
fn message_without_either() {
    let (mut f, a, function) = message_function(false, false);
    for kind in [MessageKind::MsixFirst, MessageKind::Msi] {
        assert_eq!(arm_message(&mut f, &function, 0xfee0_0000, 1, kind), None);
    }
    assert!(f.writes.is_empty());
    let _ = a;
}
