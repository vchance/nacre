//! The `DMAR` parser, the boot options and the hand-out rule.

use iommu::config::Config;
use iommu::dmar::{Cover, Dmar, Error, PATH, REGIONS, SCOPES, ScopeKind, UNITS};
use iommu::rule::{Machine, Port, Reason, Tree, Verdict, verdict};
use pci::{Address, Below, Function, Header};
use proptest::prelude::*;

/// A scope entry: kind, enumeration ID, start bus, path.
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

fn unit(all: bool, segment: u16, base: u64, scopes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![u8::from(all), 0];
    body.extend(segment.to_le_bytes());
    body.extend(base.to_le_bytes());
    body.extend(scopes.concat());
    structure(0, &body)
}

fn region(segment: u16, base: u64, limit: u64, scopes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![0, 0];
    body.extend(segment.to_le_bytes());
    body.extend(base.to_le_bytes());
    body.extend(limit.to_le_bytes());
    body.extend(scopes.concat());
    structure(1, &body)
}

/// A table with a good length and checksum.
fn table(width: u8, flags: u8, structures: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = b"DMAR".to_vec();
    bytes.extend([0; 32]);
    bytes.extend([width - 1, flags]);
    bytes.extend([0; 10]);
    bytes.extend(structures.concat());
    let length = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&length.to_le_bytes());
    let sum = bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b));
    bytes[9] = sum.wrapping_neg();
    bytes
}

fn at(bus: u8, device: u8, function: u8) -> Address {
    Address::new(0, bus, device, function).unwrap()
}

fn no_bridges(_: Address) -> Option<(u8, u8)> {
    None
}

/// What QEMU's q35 builds with `-device intel-iommu` and `-device edu`
/// (`build_dmar_q35`): one unit that names the I/O APIC and each function of
/// the root bus, and no `INCLUDE_PCI_ALL`.
fn qemu() -> Vec<u8> {
    let scopes = [
        scope(3, 0, 0xff, &[(0, 0)]),
        scope(1, 0, 0, &[(0, 0)]),
        scope(1, 0, 0, &[(1, 0)]),
        scope(1, 0, 0, &[(2, 0)]),
        scope(1, 0, 0, &[(0x1f, 0)]),
        scope(1, 0, 0, &[(0x1f, 2)]),
        scope(1, 0, 0, &[(0x1f, 3)]),
    ];
    table(39, 1, &[unit(false, 0, 0xfed9_0000, &scopes)])
}

#[test]
fn the_table_qemu_builds() {
    let dmar = Dmar::parse(&qemu()).unwrap();
    assert_eq!((dmar.width, dmar.flags, dmar.ats, dmar.skipped), (39, 1, 0, 0));
    assert_eq!(dmar.units().len(), 1);
    assert_eq!(dmar.units()[0].base, 0xfed9_0000);
    assert!(!dmar.units()[0].all);
    assert_eq!(dmar.unit_scopes(0).len(), 7);
    assert_eq!(dmar.io_apic(0), Some((0, 0xff00)));
    assert_eq!(dmar.io_apic(1), None);
    assert_eq!(dmar.cover(at(0, 2, 0), &no_bridges), Cover::Unit(0));
    assert_eq!(dmar.cover(at(0, 0x1f, 2), &no_bridges), Cover::Unit(0));
    // Not listed, and nothing covers the rest.
    assert_eq!(dmar.cover(at(0, 3, 0), &no_bridges), Cover::None);
    assert!(!dmar.reserved(at(0, 2, 0), &no_bridges));
}

#[test]
fn scopes_are_followed_through_bridges_and_reserved_regions_found() {
    // 00:1c.0 is a bridge to buses 2 to 4; 02:00.0 is a bridge to bus 3.
    let bridges = |a: Address| match (a.bus(), a.device(), a.function()) {
        (0, 0x1c, 0) => Some((2, 4)),
        (2, 0, 0) => Some((3, 3)),
        _ => None,
    };
    let dmar = Dmar::parse(&table(
        46,
        5,
        &[
            unit(false, 0, 0xfed9_0000, &[scope(1, 0, 0, &[(2, 0)])]),
            unit(false, 0, 0xfed9_2000, &[scope(2, 0, 0, &[(0x1c, 0)])]),
            unit(true, 0, 0xfed9_1000, &[scope(3, 2, 0xf0, &[(0x1f, 7)]), scope(4, 0, 0, &[(0x1e, 6)])]),
            unit(true, 1, 0xfed9_3000, &[]),
            region(0, 0x7a00_0000, 0x7a0f_ffff, &[scope(1, 0, 0, &[(0x14, 0)]), scope(1, 0, 0, &[(0x1c, 0), (0, 0), (5, 0)])]),
            structure(2, &[1, 0, 0, 0]),
            structure(3, &[0; 16]),
            structure(0x7777, &[]),
        ],
    ))
    .unwrap();
    assert_eq!((dmar.units().len(), dmar.regions().len(), dmar.ats, dmar.skipped), (4, 1, 1, 2));
    assert_eq!(dmar.cover(at(0, 2, 0), &bridges), Cover::Unit(0));
    // The bridge itself, and what is behind it at any depth.
    assert_eq!(dmar.cover(at(0, 0x1c, 0), &bridges), Cover::Unit(1));
    assert_eq!(dmar.cover(at(2, 0, 0), &bridges), Cover::Unit(1));
    assert_eq!(dmar.cover(at(3, 5, 0), &bridges), Cover::Unit(1));
    assert_eq!(dmar.cover(at(4, 0, 1), &bridges), Cover::Unit(1));
    // Everything else of segment 0, and all of segment 1.
    assert_eq!(dmar.cover(at(0, 0x1f, 3), &bridges), Cover::Unit(2));
    assert_eq!(dmar.cover(at(5, 0, 0), &bridges), Cover::Unit(2));
    assert_eq!(dmar.cover(Address::new(1, 0, 0, 0).unwrap(), &bridges), Cover::Unit(3));
    assert_eq!(dmar.cover(Address::new(2, 0, 0, 0).unwrap(), &bridges), Cover::None);
    assert_eq!(dmar.io_apic(2), Some((2, 0xf0ff)));
    assert_eq!(dmar.unit_scopes(2)[1].kind, ScopeKind::Hpet);
    // The reserved region's devices: one on the root bus, one two bridges down.
    assert!(dmar.reserved(at(0, 0x14, 0), &bridges));
    assert!(dmar.reserved(at(3, 5, 0), &bridges));
    assert!(!dmar.reserved(at(3, 6, 0), &bridges));
    assert!(!dmar.reserved(at(0, 0x1c, 0), &bridges));
    assert_eq!(dmar.regions()[0].limit, 0x7a0f_ffff);
    // A path through something that is not a bridge leads nowhere.
    assert!(!dmar.reserved(at(3, 5, 0), &no_bridges));
}

#[test]
fn two_units_that_claim_one_function_contradict_each_other() {
    let named = scope(1, 0, 0, &[(3, 0)]);
    let both = table(39, 0, &[unit(false, 0, 0x1000, &[named.clone()]), unit(false, 0, 0x2000, &[named])]);
    assert_eq!(Dmar::parse(&both).unwrap().cover(at(0, 3, 0), &no_bridges), Cover::Conflict);
    let all = table(39, 0, &[unit(true, 0, 0x1000, &[]), unit(true, 0, 0x2000, &[])]);
    assert_eq!(Dmar::parse(&all).unwrap().cover(at(0, 3, 0), &no_bridges), Cover::Conflict);
}

/// Sets the table's length field and checksum again after a change.
fn seal(mut bytes: Vec<u8>) -> Vec<u8> {
    let length = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&length.to_le_bytes());
    bytes[9] = 0;
    bytes[9] = bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)).wrapping_neg();
    bytes
}

#[test]
fn malformed_tables_are_refused_whole() {
    let good = qemu();
    assert_eq!(Dmar::parse(&good[..40]), Err(Error::NotDmar));
    assert_eq!(Dmar::parse(b"APIC"), Err(Error::NotDmar));
    let mut signed = good.clone();
    signed[0] = b'X';
    assert_eq!(Dmar::parse(&signed), Err(Error::NotDmar));
    let mut summed = good.clone();
    summed[20] ^= 1;
    assert_eq!(Dmar::parse(&summed), Err(Error::Checksum));
    // A length beyond the bytes there are, or short of the header.
    assert_eq!(Dmar::parse(&good[..good.len() - 1]), Err(Error::Checksum));
    let mut short = good.clone();
    short[4..8].copy_from_slice(&40u32.to_le_bytes());
    assert_eq!(Dmar::parse(&short), Err(Error::Checksum));
    // Bytes after the table's length are not read.
    let mut longer = good.clone();
    longer.extend([0xff; 9]);
    assert_eq!(Dmar::parse(&longer), Dmar::parse(&good));

    let bad = |structures: &[Vec<u8>]| Dmar::parse(&table(39, 0, structures));
    // A structure of no length, of less than its header, or past the end.
    assert_eq!(bad(&[vec![0, 0, 0, 0]]), Err(Error::Malformed));
    assert_eq!(bad(&[vec![9, 0, 3, 0]]), Err(Error::Malformed));
    assert_eq!(bad(&[vec![0, 0, 0xff, 0xff]]), Err(Error::Malformed));
    assert_eq!(bad(&[vec![0, 0]]), Err(Error::Malformed));
    // A unit too short for its base, with no base, or with one not aligned.
    assert_eq!(bad(&[structure(0, &[0; 8])]), Err(Error::Malformed));
    assert_eq!(bad(&[unit(false, 0, 0, &[])]), Err(Error::Malformed));
    assert_eq!(bad(&[unit(false, 0, 0xfed9_0010, &[])]), Err(Error::Malformed));
    // A region too short, or that ends before it begins.
    assert_eq!(bad(&[structure(1, &[0; 12])]), Err(Error::Malformed));
    assert_eq!(bad(&[region(0, 0x2000, 0x1fff, &[])]), Err(Error::Malformed));
    // Scope entries: no path, an odd length, a length past the structure, a
    // tail too short to be an entry.
    for broken in [
        vec![1, 6, 0, 0, 0, 0],
        vec![1, 9, 0, 0, 0, 0, 1, 0, 0],
        vec![1, 10, 0, 0, 0, 0, 1, 0],
        vec![1, 0, 0, 0, 0, 0, 1, 0],
        vec![1, 8, 0],
    ] {
        assert_eq!(bad(&[unit(false, 0, 0x1000, &[broken.clone()])]), Err(Error::Malformed), "{broken:?}");
        assert_eq!(bad(&[region(0, 0x1000, 0x1fff, &[broken])]), Err(Error::Malformed));
    }
}

#[test]
fn a_table_with_more_than_is_kept_is_refused_whole() {
    let one = |n: usize| unit(false, 0, 0x1000 * (n as u64 + 1), &[]);
    let units: Vec<_> = (0..UNITS).map(one).collect();
    assert_eq!(Dmar::parse(&table(39, 0, &units)).unwrap().units().len(), UNITS);
    let units: Vec<_> = (0..UNITS + 1).map(one).collect();
    assert_eq!(Dmar::parse(&table(39, 0, &units)), Err(Error::TooMany));
    let regions: Vec<_> = (0..REGIONS + 1).map(|_| region(0, 0, 0xfff, &[])).collect();
    assert_eq!(Dmar::parse(&table(39, 0, &regions[1..])).unwrap().regions().len(), REGIONS);
    assert_eq!(Dmar::parse(&table(39, 0, &regions)), Err(Error::TooMany));
    let scopes: Vec<_> = (0..SCOPES + 1).map(|n| scope(1, 0, 0, &[((n % 32) as u8, 0)])).collect();
    let (first, second) = scopes[1..].split_at(SCOPES / 2);
    let fits = [unit(false, 0, 0x1000, first), unit(false, 0, 0x2000, second)];
    assert_eq!(Dmar::parse(&table(39, 0, &fits)).unwrap().unit_scopes(1).len(), SCOPES / 2);
    let (first, second) = scopes.split_at(SCOPES / 2);
    let over = [unit(false, 0, 0x1000, first), unit(false, 0, 0x2000, second)];
    assert_eq!(Dmar::parse(&table(39, 0, &over)), Err(Error::TooMany));
    let deep = scope(1, 0, 0, &[(0, 0); PATH + 1]);
    assert_eq!(Dmar::parse(&table(39, 0, &[unit(false, 0, 0x1000, &[deep])])), Err(Error::TooMany));
    let deep = scope(1, 0, 0, &[(0, 0); PATH]);
    assert!(Dmar::parse(&table(39, 0, &[unit(false, 0, 0x1000, &[deep])])).is_ok());
}

proptest! {
    /// No bytes make the parser panic or run on, with or without a good
    /// header and checksum over them.
    #[test]
    fn no_table_panics(bytes in prop::collection::vec(any::<u8>(), 0..600), sealed in any::<bool>()) {
        let bytes = if sealed && bytes.len() >= 48 {
            let mut bytes = bytes;
            bytes[..4].copy_from_slice(b"DMAR");
            seal(bytes)
        } else {
            bytes
        };
        if let Ok(dmar) = Dmar::parse(&bytes) {
            for unit in 0..dmar.units().len() {
                for scope in dmar.unit_scopes(unit) {
                    prop_assert!((1..=PATH).contains(&scope.path().len()));
                    let _ = scope.source();
                }
            }
            let _ = dmar.cover(at(0, 3, 0), &|a: Address| Some((a.bus().wrapping_add(1), 255)));
            let _ = dmar.reserved(at(1, 3, 0), &|a: Address| Some((a.bus(), a.bus())));
            let _ = dmar.io_apic(0);
        }
    }

    /// A table damaged in one byte, sealed again, is parsed or refused, and
    /// never read past its length.
    #[test]
    fn a_damaged_table_is_taken_or_refused(at_byte in 36usize..120, value in any::<u8>()) {
        let mut bytes = qemu();
        let at_byte = at_byte % bytes.len();
        bytes[at_byte] = value;
        let _ = Dmar::parse(&seal(bytes));
    }

    /// What is put in a table comes out of it.
    #[test]
    fn what_is_built_is_what_is_read(
        units in prop::collection::vec((any::<bool>(), any::<u16>(), 1u64..1 << 40, prop::collection::vec((1u8..6, any::<u8>(), any::<u8>(), prop::collection::vec((any::<u8>(), any::<u8>()), 1..4)), 0..5)), 0..6),
    ) {
        let built: Vec<_> = units
            .iter()
            .map(|(all, segment, base, scopes)| {
                let scopes: Vec<_> = scopes.iter().map(|(k, id, bus, path)| scope(*k, *id, *bus, path)).collect();
                unit(*all, *segment, base << 12, &scopes)
            })
            .collect();
        let dmar = Dmar::parse(&table(48, 0, &built)).unwrap();
        prop_assert_eq!(dmar.units().len(), units.len());
        for (n, (all, segment, base, scopes)) in units.iter().enumerate() {
            let unit = dmar.units()[n];
            prop_assert_eq!((unit.all, unit.segment, unit.base), (*all, *segment, base << 12));
            let read = dmar.unit_scopes(n);
            prop_assert_eq!(read.len(), scopes.len());
            for (read, (_, id, bus, path)) in read.iter().zip(scopes) {
                prop_assert_eq!((read.id, read.bus, read.path()), (*id, *bus, &path[..]));
            }
        }
    }
}

#[test]
fn the_boot_option_names_trusted_devices() {
    let none = Config::parse(b"");
    assert_eq!(none, Config::NONE);
    assert_eq!(none.trusted().count(), 0);
    let config = Config::parse(b"# for the Pi\n  trusted-dma=0000:00:03.0,1:2.7,00a0:ff:1f.0 # three\r\n");
    let named: Vec<_> = config.trusted().collect();
    assert_eq!(
        named,
        [at(0, 3, 0), at(1, 2, 7), Address::new(0xa0, 0xff, 0x1f, 0).unwrap()]
    );
    assert!(config.trusts(at(1, 2, 7)) && !config.trusts(at(1, 2, 6)));
    assert_eq!(config.ignored, 0);
    // The later list stands; a name twice counts once; other words are counted.
    let config = Config::parse(b"trusted-dma=00:03.0 quiet trusted-dma=00:04.0,00:04.0\0");
    assert_eq!(config.trusted().collect::<Vec<_>>(), [at(0, 4, 0)]);
    assert_eq!(config.ignored, 1);
    // A list with anything wrong in it names nothing.
    for wrong in [
        "trusted-dma=",
        "trusted-dma=00:03.0,",
        "trusted-dma=00:20.0",
        "trusted-dma=00:03.8",
        "trusted-dma=00:03",
        "trusted-dma=0:0:0:3.0",
        "trusted-dma=00:03.0;00:04.0",
        "trusted-dma=10000:00:03.0",
        "trusted-dma=00:03.0,zz:03.0",
        "trusted-dma=00:+3.0",
        "trusted-dma=0:1.0,0:2.0,0:3.0,0:4.0,0:5.0,0:6.0,0:7.0,0:8.0,0:9.0",
        "TRUSTED-DMA=00:03.0",
        "trusted-dma",
    ] {
        let config = Config::parse(wrong.as_bytes());
        assert_eq!(config.trusted().count(), 0, "{wrong}");
        assert_eq!(config.ignored, 1, "{wrong}");
    }
    // Eight are kept.
    let config = Config::parse(b"trusted-dma=0:1.0,0:2.0,0:3.0,0:4.0,0:5.0,0:6.0,0:7.0,0:8.0");
    assert_eq!(config.trusted().count(), 8);
}

#[test]
fn the_boot_option_names_hot_plug_ports() {
    assert!(!Config::NONE.allows_hot_plug(at(0, 0x1d, 0)));
    let config = Config::parse(b"trusted-dma=00:03.0 hot-plug-ports=00:1d.0,00:07.0\n");
    assert!(config.allows_hot_plug(at(0, 0x1d, 0)) && config.allows_hot_plug(at(0, 7, 0)));
    assert!(!config.allows_hot_plug(at(0, 0x1c, 0)) && !config.trusts(at(0, 0x1d, 0)));
    assert!(config.trusts(at(0, 3, 0)));
    assert_eq!(config.ignored, 0);
    // A list with anything wrong in it names nothing; the names are not the
    // trusted list's.
    for wrong in ["hot-plug-ports=", "hot-plug-ports=00:1d.0,", "hot-plug-ports=00:1d", "hot-plug-port=00:1d.0"] {
        let config = Config::parse(wrong.as_bytes());
        assert!(!config.allows_hot_plug(at(0, 0x1d, 0)), "{wrong}");
        assert_eq!(config.ignored, 1, "{wrong}");
    }
}

proptest! {
    #[test]
    fn no_option_text_panics(text in prop::collection::vec(any::<u8>(), 0..200), prefixed in any::<bool>()) {
        let mut bytes = if prefixed { b"trusted-dma=".to_vec() } else { Vec::new() };
        bytes.extend(text);
        let config = Config::parse(&bytes);
        prop_assert!(config.trusted().count() <= 8);
    }
}

fn function(address: Address, class: u32, header: Header, parent: Option<Address>) -> Function {
    Function {
        address,
        vendor: 0x1234,
        device: 0x11e8,
        class,
        revision: 0,
        header,
        parent,
        below: Below::Nothing,
    }
}

const ENDPOINT: Header = Header::Endpoint {
    subsystem_vendor: 0,
    subsystem: 0,
};

/// The function alone, or with a second function of its device.
struct Alone(Function, bool);

impl Tree for Alone {
    fn functions(&self) -> impl Iterator<Item = Function> + '_ {
        let mut other = self.0;
        other.address = Address::new(0, other.address.bus(), other.address.device(), 7).unwrap();
        std::iter::once(self.0).chain((!self.1).then_some(other))
    }
    fn complete(&self) -> bool {
        true
    }
    fn port(&self, _: Address) -> Port {
        Port::default()
    }
}

#[test]
fn the_rule_for_handing_out_a_function() {
    let edu = function(at(0, 3, 0), 0x00ff00, ENDPOINT, None);
    let named = Config::parse(b"trusted-dma=00:03.0");
    let unnamed = Config::NONE;
    let rule = |f: &Function, alone, machine, config: &Config| verdict(f, machine, config, &Alone(*f, alone));

    // No IOMMU: only what the boot option names, trusted.
    assert_eq!(rule(&edu, true, Machine::None, &unnamed), Verdict::Refused(Reason::NotTrusted));
    assert_eq!(rule(&edu, true, Machine::None, &named), Verdict::Trusted);
    // One the kernel could not read: nothing, named or not.
    assert_eq!(rule(&edu, true, Machine::Unreadable, &named), Verdict::Refused(Reason::NotDriven));

    // Whatever the machine: not bridges, host bridges, functions behind a
    // bridge, or one of several functions.
    let bridge = function(at(0, 3, 0), 0x060400, Header::Bridge { secondary: 1, subordinate: 1 }, None);
    let host = function(at(0, 3, 0), 0x060000, ENDPOINT, None);
    let behind = function(at(1, 0, 0), 0x010802, ENDPOINT, Some(at(0, 3, 0)));
    let second = function(at(0, 3, 1), 0x020000, ENDPOINT, None);
    for machine in [Machine::None, Machine::Unreadable] {
        assert_eq!(rule(&bridge, true, machine, &named), Verdict::Refused(Reason::NotEndpoint));
        assert_eq!(rule(&host, true, machine, &named), Verdict::Refused(Reason::HostBridge));
        assert_eq!(rule(&behind, true, machine, &named), Verdict::Refused(Reason::BehindBridge));
        assert_eq!(rule(&edu, false, machine, &named), Verdict::Refused(Reason::MultiFunction));
        assert_eq!(rule(&second, true, machine, &named), Verdict::Refused(Reason::MultiFunction));
    }

    // Behind a unit: confined if the kernel drives it, weaker without
    // interrupt remapping, and the boot option changes nothing.
    let listed = scope(1, 0, 0, &[(3, 0)]);
    let dmar = Dmar::parse(&table(39, 1, &[unit(false, 0, 0xfed9_0000, &[listed.clone()])])).unwrap();
    let units = |driven: &'static [bool], remapping| Machine::Units {
        dmar: &dmar,
        driven,
        remapping,
    };
    for config in [&named, &unnamed] {
        assert_eq!(
            rule(&edu, true, units(&[true], true), config),
            Verdict::Confined { unit: 0, weaker: false }
        );
        assert_eq!(
            rule(&edu, true, units(&[true], false), config),
            Verdict::Confined { unit: 0, weaker: true }
        );
        assert_eq!(rule(&edu, true, units(&[false], true), config), Verdict::Refused(Reason::NotDriven));
        assert_eq!(rule(&edu, true, units(&[], true), config), Verdict::Refused(Reason::NotDriven));
    }
    // A machine with a unit that does not cover the function: per device,
    // only if named (owner decision 12e.2).
    let elsewhere = function(at(0, 4, 0), 0x00ff00, ENDPOINT, None);
    let named_4 = Config::parse(b"trusted-dma=00:04.0");
    assert_eq!(rule(&elsewhere, true, units(&[true], true), &named), Verdict::Refused(Reason::NotTrusted));
    assert_eq!(rule(&elsewhere, true, units(&[true], true), &named_4), Verdict::Trusted);

    // Firmware reserved memory for it: not handed out, driven or named.
    let reserved = Dmar::parse(&table(
        39,
        1,
        &[unit(true, 0, 0xfed9_0000, &[]), region(0, 0x1000, 0x1fff, &[listed.clone()])],
    ))
    .unwrap();
    let machine = Machine::Units {
        dmar: &reserved,
        driven: &[true],
        remapping: true,
    };
    assert_eq!(rule(&edu, true, machine, &named), Verdict::Refused(Reason::Reserved));
    assert_eq!(rule(&elsewhere, true, machine, &named), Verdict::Confined { unit: 0, weaker: false });

    // Two units claim it.
    let twice = Dmar::parse(&table(
        39,
        1,
        &[unit(false, 0, 0x1000, &[listed.clone()]), unit(false, 0, 0x2000, &[listed])],
    ))
    .unwrap();
    let machine = Machine::Units {
        dmar: &twice,
        driven: &[true, true],
        remapping: true,
    };
    assert_eq!(rule(&edu, true, machine, &named), Verdict::Refused(Reason::Conflict));
}
