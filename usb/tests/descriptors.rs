//! The parsers against real sets, every truncation of each, false lengths and
//! the limits at and one past the edge.

mod sets;

use nacre_usb::descriptor::{
    Configuration, Device, Error, Name, Transfer, packet_size0, total_length,
};
use nacre_usb::{ENDPOINTS_MAX, INTERFACES_MAX, SETTINGS_MAX, Speed};
use sets::hex;

/// What holds of anything that was accepted.
fn check(config: &Configuration) {
    assert!(config.value != 0);
    assert!((1..=INTERFACES_MAX).contains(&usize::from(config.interfaces)));
    assert!(config.settings().len() <= SETTINGS_MAX);
    let mut endpoints = 0;
    for s in config.settings() {
        assert!(s.number < config.interfaces);
        for e in config.endpoints(s) {
            assert!(e.address & 0x70 == 0 && e.address & 0x0f != 0);
            assert!(e.packet_size <= 1024);
            assert!(e.max_burst <= 15);
        }
        endpoints += config.endpoints(s).len();
    }
    assert!(endpoints <= ENDPOINTS_MAX);
    for n in 0..config.interfaces {
        assert_eq!(config.settings_of(n).next().unwrap().alternate, 0);
    }
}

#[test]
fn the_real_sets_parse() {
    for set in sets::all() {
        assert_eq!(set.device.len(), 18, "{}", set.name);
        let device = set.device();
        assert!(device.configurations >= 1);
        assert_eq!(
            usize::from(total_length(&set.config).unwrap()),
            set.config.len(),
            "{}",
            set.name
        );
        check(&set.configuration());
    }
}

#[test]
fn what_is_in_them() {
    let stick = sets::stick_super().configuration();
    let s = &stick.settings()[0];
    assert_eq!(s.triple(), (8, 6, 0x50));
    let e = stick.endpoints(s);
    assert_eq!(
        (e[0].address, e[0].packet_size, e[0].max_burst),
        (0x81, 1024, 15)
    );
    assert_eq!((e[1].address, e[1].transfer), (0x02, Transfer::Bulk));
    assert_eq!(sets::stick_super().device().packet_size0, 512);

    let kbd = sets::keyboard().configuration();
    let e = kbd.endpoints(&kbd.settings()[0])[0];
    assert_eq!(
        (e.transfer, e.packet_size, e.interval),
        (Transfer::Interrupt, 8, 7)
    );

    let ecm = sets::net_ecm().configuration();
    assert_eq!(ecm.value, 1);
    assert_eq!(ecm.settings().len(), 3);
    assert_eq!(ecm.settings()[0].cdc.union, Some((0, 1)));
    assert_eq!(ecm.settings()[0].cdc.ethernet, Some((3, 1514)));
    assert!(!ecm.settings()[0].cdc.broken);

    let audio = sets::audio().configuration();
    assert_eq!(audio.settings().len(), 5);
    assert_eq!(audio.settings_of(1).count(), 4);

    let device = sets::hub().device();
    assert_eq!(
        (device.class, device.vendor, device.product),
        (9, 0x0409, 0x55aa)
    );
}

#[test]
fn every_truncation() {
    for set in sets::all() {
        for n in 0..set.config.len() {
            let cut = &set.config[..n];
            assert!(
                Configuration::parse(cut, set.speed).is_err(),
                "{}: {n}",
                set.name
            );
            // With a total length that says the same: it must be refused or
            // be whole, and never panic.
            if n >= 9 {
                let mut cut = cut.to_vec();
                cut[2..4].copy_from_slice(&(n as u16).to_le_bytes());
                if let Ok(config) = Configuration::parse(&cut, set.speed) {
                    check(&config);
                    // Whole settings at the end can be lost, never an
                    // endpoint a setting counts on.
                    let whole = set.configuration();
                    assert_eq!(
                        config.settings(),
                        &whole.settings()[..config.settings().len()]
                    );
                }
            }
        }
        let first = set.device[..8].try_into().unwrap();
        for n in 0..18 {
            assert_eq!(
                Device::parse(&set.device[..n], &first, set.speed),
                Err(Error::Short)
            );
        }
        for n in 0..8 {
            assert_eq!(packet_size0(&set.device[..n], set.speed), Err(Error::Short));
        }
        for n in 0..9 {
            assert_eq!(total_length(&set.config[..n]), Err(Error::Short));
        }
    }
}

#[test]
fn every_byte_changed_to_everything() {
    for set in sets::all() {
        for at in 0..set.config.len() {
            let mut bytes = set.config.clone();
            for value in 0..=255 {
                bytes[at] = value;
                for speed in [Speed::Low, Speed::Full, Speed::High, Speed::Super] {
                    if let Ok(config) = Configuration::parse(&bytes, speed) {
                        check(&config);
                    }
                }
            }
        }
    }
}

/// Where each descriptor of a set begins.
fn starts(config: &[u8]) -> Vec<usize> {
    let mut at = 0;
    let mut out = Vec::new();
    while at < config.len() {
        out.push(at);
        at += usize::from(config[at]);
    }
    out
}

#[test]
fn false_lengths() {
    for set in sets::all() {
        for at in starts(&set.config) {
            for length in [0u8, 1] {
                let mut bytes = set.config.clone();
                bytes[at] = length;
                assert_eq!(
                    Configuration::parse(&bytes, set.speed),
                    Err(Error::Length),
                    "{}: {at}",
                    set.name
                );
            }
            // One under what the type needs.
            let least = match set.config[at + 1] {
                2 | 4 => 9,
                5 => 7,
                0x30 if set.speed == Speed::Super => 6,
                _ => continue,
            };
            let mut bytes = set.config.clone();
            bytes[at] = least - 1;
            assert!(
                Configuration::parse(&bytes, set.speed).is_err(),
                "{}: {at}",
                set.name
            );
        }
        // The last one reaches past the total.
        let last = *starts(&set.config).last().unwrap();
        let mut bytes = set.config.clone();
        bytes[last] += 1;
        bytes.push(0);
        assert_eq!(Configuration::parse(&bytes, set.speed), Err(Error::Length));
        // What follows the total length is not looked at.
        let mut bytes = set.config.clone();
        bytes.extend_from_slice(&[0, 0, 0xff]);
        assert_eq!(
            Configuration::parse(&bytes, set.speed),
            Ok(set.configuration())
        );
    }
}

#[test]
fn a_longer_descriptor_than_known_is_taken() {
    // USB2 9.5: extra bytes are ignored, the next is found by the length.
    let config = build(
        1,
        &["0a04000001ff000000 aa", "080581020002 00 ee", "0399aa"],
    );
    assert_eq!(config.parse_high().unwrap().settings().len(), 1);
}

struct Built(Vec<u8>);

impl Built {
    fn parse_high(&self) -> Result<Configuration, Error> {
        Configuration::parse(&self.0, Speed::High)
    }
}

/// A configuration of these descriptors, with the total made to fit.
fn build<S: AsRef<str>>(interfaces: u8, parts: &[S]) -> Built {
    let mut bytes = vec![9, 2, 0, 0, interfaces, 1, 0, 0x80, 50];
    for part in parts {
        bytes.extend(hex(part.as_ref()));
    }
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    Built(bytes)
}

fn interface(number: u8, alternate: u8, endpoints: u8) -> String {
    format!("0904{number:02x}{alternate:02x}{endpoints:02x}ff000000")
}

fn bulk(address: u8) -> String {
    format!("0705{address:02x}02000200")
}

#[test]
fn interfaces_at_the_limit_and_past_it() {
    let parts: Vec<_> = (0..8).map(|n| interface(n, 0, 0)).collect();
    assert_eq!(build(8, &parts).parse_high().unwrap().interfaces, 8);
    let parts: Vec<_> = (0..9).map(|n| interface(n, 0, 0)).collect();
    assert_eq!(build(9, &parts).parse_high(), Err(Error::TooManyInterfaces));
    assert_eq!(build::<&str>(0, &[]).parse_high(), Err(Error::Interfaces));

    let parts: Vec<_> = (0..16).map(|a| interface(0, a, 0)).collect();
    assert_eq!(build(1, &parts).parse_high().unwrap().settings().len(), 16);
    let parts: Vec<_> = (0..17).map(|a| interface(0, a, 0)).collect();
    assert_eq!(build(1, &parts).parse_high(), Err(Error::TooManyInterfaces));
}

#[test]
fn endpoints_at_the_limit_and_past_it() {
    // Across settings: fifteen numbers one way, and one the other.
    let addresses: Vec<u8> = (1..=15).chain([0x81, 0x82]).collect();
    for (count, expect) in [(16, None), (17, Some(Error::TooManyEndpoints))] {
        let mut parts = vec![interface(0, 0, count)];
        parts.extend(addresses[..usize::from(count)].iter().map(|&a| bulk(a)));
        assert_eq!(build(1, &parts).parse_high().err(), expect);
    }
    // The same through alternate settings.
    let mut parts = vec![interface(0, 0, 8)];
    parts.extend((1..=8).map(bulk));
    parts.push(interface(0, 1, 9));
    parts.extend((1..=9).map(bulk));
    assert_eq!(build(1, &parts).parse_high(), Err(Error::TooManyEndpoints));
}

#[test]
fn total_length_at_the_limit_and_past_it() {
    let filled = |total: usize| {
        let mut bytes = vec![9, 2, 0, 0, 1, 1, 0, 0x80, 50];
        bytes.extend(hex(&interface(0, 0, 0)));
        while total - bytes.len() > 255 + 2 {
            bytes.extend([255, 0xfe]);
            bytes.extend([0; 253]);
        }
        let rest = total - bytes.len();
        let (a, b) = (rest / 2, rest - rest / 2);
        for n in [a, b] {
            bytes.extend([n as u8, 0xfe]);
            bytes.extend(vec![0; n - 2]);
        }
        bytes[2..4].copy_from_slice(&(total as u16).to_le_bytes());
        bytes
    };
    assert!(Configuration::parse(&filled(4096), Speed::High).is_ok());
    assert_eq!(
        Configuration::parse(&filled(4097), Speed::High),
        Err(Error::TooLong)
    );
    assert_eq!(
        total_length(&hex("0902ffff01010080 32")),
        Err(Error::TooLong)
    );
    assert_eq!(
        total_length(&hex("0902080001010080 32")),
        Err(Error::Length)
    );
    assert_eq!(total_length(&hex("0902090001010080 32")), Ok(9));
    assert_eq!(
        total_length(&hex("0802090001010080 32")),
        Err(Error::Length)
    );
    assert_eq!(total_length(&hex("0907090001010080 32")), Err(Error::Type));
}

#[test]
fn numbers_and_settings() {
    let refuse = |interfaces, parts: &[String], error| {
        assert_eq!(
            build(interfaces, parts).parse_high(),
            Err(error),
            "{parts:?}"
        );
    };
    // Twice.
    refuse(
        1,
        &[interface(0, 0, 0), interface(0, 0, 0)],
        Error::Interfaces,
    );
    refuse(
        1,
        &[interface(0, 0, 0), interface(0, 1, 0), interface(0, 1, 0)],
        Error::Interfaces,
    );
    // A first setting that is not 0.
    refuse(1, &[interface(0, 1, 0)], Error::Interfaces);
    refuse(
        1,
        &[interface(0, 1, 0), interface(0, 0, 0)],
        Error::Interfaces,
    );
    // A number past the count, one missing, and far out.
    refuse(1, &[interface(1, 0, 0)], Error::Interfaces);
    refuse(2, &[interface(0, 0, 0)], Error::Interfaces);
    refuse(1, &[interface(200, 0, 0)], Error::Interfaces);
    // In any order is fine.
    assert!(
        build(
            2,
            &[interface(1, 0, 0), interface(0, 0, 0), interface(1, 1, 0)]
        )
        .parse_high()
        .is_ok()
    );
    // Endpoint counts.
    refuse(1, &[interface(0, 0, 1)], Error::EndpointCount);
    refuse(1, &[interface(0, 0, 0), bulk(1)], Error::EndpointCount);
    refuse(1, &[interface(0, 0, 2), bulk(1)], Error::EndpointCount);
    refuse(
        1,
        &[interface(0, 0, 1), interface(0, 1, 0)],
        Error::EndpointCount,
    );
    // A second configuration descriptor, an endpoint before any interface.
    refuse(
        1,
        &[interface(0, 0, 0), "090209000101008032".into()],
        Error::Type,
    );
    refuse(1, &[bulk(1), interface(0, 0, 0)], Error::EndpointAddress);
    // An interface descriptor of 8 bytes, the walk after it still in step.
    refuse(1, &["0804000000ff0000".into()], Error::Length);
    refuse(
        1,
        &[interface(0, 0, 1), "060581020002".into()],
        Error::Length,
    );
    let mut zero = build(1, &[interface(0, 0, 0)]);
    zero.0[5] = 0;
    assert_eq!(zero.parse_high(), Err(Error::ConfigurationValue));
}

#[test]
fn endpoint_addresses() {
    let refuse = |interfaces, parts: &[String]| {
        assert_eq!(
            build(interfaces, parts).parse_high(),
            Err(Error::EndpointAddress),
            "{parts:?}"
        );
    };
    for address in [0x00, 0x80, 0x11, 0x41, 0x21] {
        refuse(1, &[interface(0, 0, 1), bulk(address)]);
    }
    // Twice in a setting, and in two interfaces.
    refuse(1, &[interface(0, 0, 2), bulk(0x81), bulk(0x81)]);
    refuse(
        2,
        &[
            interface(0, 0, 1),
            bulk(0x81),
            interface(1, 0, 1),
            bulk(0x81),
        ],
    );
    // In two interfaces, one of them only in an alternate setting, between.
    refuse(
        2,
        &[
            interface(0, 0, 0),
            interface(1, 0, 1),
            bulk(0x02),
            interface(0, 1, 1),
            bulk(0x02),
        ],
    );
    // Two settings of one interface may share; the two directions are two.
    let parts = [
        interface(0, 0, 2),
        bulk(0x81),
        bulk(0x01),
        interface(0, 1, 1),
        bulk(0x81),
    ];
    assert!(build(1, &parts).parse_high().is_ok());
}

#[test]
fn packet_sizes_and_intervals() {
    use Speed::{Full, High, Low, Super};
    let one = |speed, attributes: u8, size: u16, interval: u8| {
        let [a, b] = size.to_le_bytes();
        let mut parts = vec![
            interface(0, 0, 1),
            format!("070581{attributes:02x}{a:02x}{b:02x}{interval:02x}"),
        ];
        if speed == Super {
            parts.push("063000000000".into());
        }
        Configuration::parse(&build(1, &parts).0, speed).err()
    };
    const CONTROL: u8 = 0;
    const ISO: u8 = 1;
    const BULK: u8 = 2;
    const INT: u8 = 3;
    let size = Some(Error::PacketSize);
    let good: &[(Speed, u8, u16)] = &[
        (Low, INT, 1),
        (Low, INT, 8),
        (Low, CONTROL, 8),
        (Full, BULK, 8),
        (Full, BULK, 64),
        (Full, INT, 64),
        (Full, ISO, 0),
        (Full, ISO, 1023),
        (Full, CONTROL, 32),
        (High, BULK, 512),
        (High, INT, 1024),
        (High, ISO, 1024),
        (High, ISO, 0),
        (High, CONTROL, 64),
        (Super, BULK, 1024),
        (Super, INT, 1),
        (Super, INT, 1024),
        (Super, CONTROL, 512),
        // Table 9-14: additional transactions.
        (High, INT, 1 << 11 | 513),
        (High, INT, 1 << 11 | 1024),
        (High, INT, 2 << 11 | 683),
        (High, ISO, 2 << 11 | 1024),
    ];
    for &(speed, kind, bytes) in good {
        assert_eq!(one(speed, kind, bytes, 1), None, "{speed:?} {kind} {bytes}");
    }
    let bad: &[(Speed, u8, u16)] = &[
        (Low, INT, 0),
        (Low, INT, 9),
        (Low, BULK, 8),
        (Low, ISO, 8),
        (Low, CONTROL, 16),
        (Full, BULK, 0),
        (Full, BULK, 63),
        (Full, BULK, 512),
        (Full, INT, 0),
        (Full, INT, 65),
        (Full, ISO, 1024),
        (Full, CONTROL, 0),
        (High, BULK, 0),
        (High, BULK, 64),
        (High, BULK, 1024),
        (High, INT, 0),
        (High, INT, 1025),
        (High, ISO, 1025),
        (High, CONTROL, 8),
        (Super, BULK, 512),
        (Super, INT, 0),
        (Super, INT, 1025),
        (Super, CONTROL, 64),
        (High, INT, 1 << 11 | 512),
        (High, INT, 2 << 11 | 682),
        (High, INT, 3 << 11 | 1024),
        (High, BULK, 1 << 11 | 512),
        (Full, INT, 1 << 11 | 64),
        (Super, INT, 1 << 11 | 1024),
        // Reserved bits.
        (High, BULK, 1 << 13 | 512),
        (High, BULK, 1 << 15 | 512),
    ];
    for &(speed, kind, bytes) in bad {
        assert_eq!(one(speed, kind, bytes, 1), size, "{speed:?} {kind} {bytes}");
    }
    for (speed, interval, ok) in [
        (Low, 0, false),
        (Full, 255, true),
        (High, 0, false),
        (High, 16, true),
        (High, 17, false),
        (Super, 16, true),
        (Super, 17, false),
    ] {
        let expect = (!ok).then_some(Error::Interval);
        assert_eq!(one(speed, INT, 8, interval), expect, "{speed:?} {interval}");
    }
}

#[test]
fn companions() {
    let parse = |parts: &[&str]| {
        let mut all = vec![interface(0, 0, 1)];
        all.extend(parts.iter().map(|p| p.to_string()));
        Configuration::parse(&build(1, &all).0, Speed::Super)
    };
    let bulk = "07058102000400";
    let int = "07058103000401";
    let short_int = "07058103400001";
    assert!(parse(&[bulk, "06300f000000"]).is_ok());
    assert_eq!(parse(&[bulk]), Err(Error::Companion));
    assert_eq!(
        parse(&[bulk, "04240100", "06300f000000"]),
        Err(Error::Companion)
    );
    assert_eq!(parse(&[bulk, "063010000000"]), Err(Error::Companion));
    assert_eq!(parse(&[bulk, "05300f0000"]), Err(Error::Length));
    let c = parse(&[int, "063001000008"]).unwrap();
    let e = c.endpoints(&c.settings()[0])[0];
    assert_eq!((e.max_burst, e.bytes_per_interval), (1, 2048));
    assert!(parse(&[short_int, "063000004000"]).is_ok());
    assert_eq!(parse(&[short_int, "063001004000"]), Err(Error::Companion));
    assert_eq!(
        parse(&["07058100000200", "063001000000"]),
        Err(Error::Companion)
    );
    // Below SuperSpeed a companion is a type not known.
    let mut all = vec![interface(0, 0, 1)];
    all.extend([bulk.replace("0004", "0002"), "0530ff0000".into()]);
    assert!(build(1, &all).parse_high().is_ok());
}

#[test]
fn class_descriptors_of_cdc() {
    let cdc = |parts: &[&str]| {
        let mut all = vec!["090400000002060000".to_string()];
        all.extend(parts.iter().map(|p| p.to_string()));
        build(1, &all).parse_high().unwrap().settings()[0].cdc
    };
    let union = "0524060001";
    let ether = "0d240f0300000000ea05000000";
    let whole = cdc(&[union, ether]);
    assert_eq!(
        (whole.union, whole.ethernet, whole.broken),
        (Some((0, 1)), Some((3, 1514)), false)
    );
    for broken in [
        &[union, union][..],
        &[ether, ether],
        &["04240600"],
        &["062406000102"],
        &["0c240f0300000000ea050000"],
    ] {
        assert!(cdc(broken).broken, "{broken:?}");
    }
    assert!(!cdc(&["02 24", "03240f0300"][..1]).broken);
    // In another class the type 0x24 means something else.
    let audio = build(1, &["090400000001010000", union])
        .parse_high()
        .unwrap();
    assert_eq!(audio.settings()[0].cdc.union, None);
}

#[test]
fn device_descriptors() {
    let set = sets::stick_high();
    let first: [u8; 8] = set.device[..8].try_into().unwrap();
    for at in 0..8 {
        let mut other = set.device.clone();
        other[at] ^= 1;
        assert_eq!(
            Device::parse(&other, &first, Speed::High),
            Err(Error::Changed)
        );
    }
    for (configurations, ok) in [(0, false), (1, true), (8, true), (9, false), (255, false)] {
        let mut other = set.device.clone();
        other[17] = configurations;
        assert_eq!(Device::parse(&other, &first, Speed::High).is_ok(), ok);
    }
    let size = |speed, bytes| {
        let mut first = first;
        first[7] = bytes;
        packet_size0(&first, speed)
    };
    assert_eq!(size(Speed::Low, 8), Ok(8));
    assert_eq!(size(Speed::Full, 8), Ok(8));
    assert_eq!(size(Speed::Full, 64), Ok(64));
    assert_eq!(size(Speed::High, 64), Ok(64));
    assert_eq!(size(Speed::Super, 9), Ok(512));
    for (speed, bytes) in [
        (Speed::Low, 64),
        (Speed::Full, 0),
        (Speed::Full, 9),
        (Speed::High, 8),
        (Speed::Super, 64),
        (Speed::Super, 8),
    ] {
        assert_eq!(
            size(speed, bytes),
            Err(Error::PacketSize0),
            "{speed:?} {bytes}"
        );
    }
    for (at, value, error) in [
        (0, 17, Error::Length),
        (0, 19, Error::Length),
        (1, 2, Error::Type),
    ] {
        let mut other = first;
        other[at] = value;
        assert_eq!(packet_size0(&other, Speed::High), Err(error));
    }
}

#[test]
fn strings_decide_nothing_and_print() {
    let name = |bytes: &str| Name::parse(&hex(bytes)).map(|n| n.as_str().to_string());
    assert_eq!(name("0803 4100 4200 4300"), Ok("ABC".into()));
    // Control characters, DEL, and what is not ASCII.
    assert_eq!(
        name("0e03 1b00 0a00 7f00 0000 4101 7e00"),
        Ok("?????~".into())
    );
    assert_eq!(name("0203"), Ok("".into()));
    let mut long = vec![254u8, 3];
    long.extend([b'x', 0].repeat(126));
    assert_eq!(Name::parse(&long).unwrap().as_str(), "x".repeat(32));
    assert_eq!(name(""), Err(Error::Short));
    assert_eq!(name("0003"), Err(Error::Length));
    assert_eq!(name("0103"), Err(Error::Length));
    assert_eq!(name("0303 4100"), Err(Error::Length));
    assert_eq!(name("0603 4100"), Err(Error::Short));
    assert_eq!(name("0402 4100"), Err(Error::Type));
}
