//! Faults that real devices have, each in a set written by hand after the
//! kind of device that has it: what is tolerated, what costs one setting, and
//! what still refuses.

mod sets;

use nacre_usb::Speed;
use nacre_usb::bind::{Kind, Named, Outcome, PortPath, Why, bind, function};
use nacre_usb::descriptor::{Cdc, Configuration, Error, Note};
use sets::hex;

const KEYBOARD: &str = "090400000103010100 0705810308000a";
const DISK: &str = "090400000208065000";

/// A configuration that says `interfaces`, of these descriptors.
fn config(interfaces: u8, parts: &str) -> Vec<u8> {
    let mut bytes = vec![9, 2, 0, 0, interfaces, 1, 0, 0x80, 50];
    bytes.extend(hex(parts));
    let total = bytes.len() as u16;
    bytes[2..4].copy_from_slice(&total.to_le_bytes());
    bytes
}

/// Interface numbers and what each is served as.
type Served = Vec<(u8, Option<Kind>)>;
/// The parse, the notes, and what is served.
type Read = (Configuration, Vec<Note>, Served);

/// Reads a configuration.
fn read(bytes: &[u8], speed: Speed) -> Read {
    let parsed = Configuration::parse(bytes, speed).unwrap();
    let device = sets::stick_high().device();
    let served = parsed
        .numbers()
        .iter()
        .map(|&n| (n, function(&device, &parsed, n).map(|g| g.kind())))
        .collect();
    (parsed, parsed.notes().collect(), served)
}

#[test]
fn interface_numbers_with_gaps_and_a_false_count() {
    // Interfaces 0 and 2, as a lighting controller has them.
    let two = format!("{KEYBOARD} 090402000103000000 0705820308000a");
    let (_, notes, served) = read(&config(2, &two), Speed::Full);
    assert_eq!(notes, []);
    assert_eq!(served, [(0, Some(Kind::Keyboard)), (2, None)]);
    // Numbers from 1, in any order, and far out.
    let parts = "0904ff000103010100 0705820308000a 090401000103010100 0705810308000a";
    let (parsed, notes, served) = read(&config(2, parts), Speed::Full);
    assert_eq!((parsed.numbers(), &notes[..]), (&[1, 255][..], &[][..]));
    assert_eq!(served[0].0, 1);
    // Bound by the lowest number, and answered by number.
    let port = PortPath::root(1).unwrap();
    let named = Named {
        keyboard: Some(port),
        net: None,
        mouse: None,
    };
    let device = sets::stick_high().device();
    let out = bind(&device, &parsed, port, &named);
    assert!(matches!(out.get(1), Some(Outcome::Bound(g)) if g.interface() == 1));
    assert_eq!(out.get(255), Some(Outcome::Listed(Why::Second)));
    assert_eq!((out.get(0), out.get(2)), (None, None));
    // The count says more, fewer, none, or far too many.
    for said in [0, 2, 9, 255] {
        let (parsed, notes, _) = read(&config(said, KEYBOARD), Speed::Full);
        assert_eq!(
            (parsed.interfaces, &notes[..]),
            (1, &[Note::InterfaceCount][..])
        );
    }
}

#[test]
fn a_bad_endpoint_costs_its_setting_only() {
    // A card reader with a second interface whose packets are too large.
    let parts = format!("{DISK} 07058102000200 07050202000200 090401000103000000 07058303010800");
    let (parsed, _, served) = read(&config(2, &parts), Speed::High);
    assert_eq!(served, [(0, Some(Kind::Storage)), (1, None)]);
    let bad = parsed.settings_of(1).next().unwrap();
    assert_eq!(bad.fault(), Some(Error::PacketSize));
    assert!(parsed.endpoints(bad).is_empty());
    // A full-speed keyboard with interval 0 is not one.
    let (parsed, _, served) = read(&config(1, "090400000103010100 07058103080000"), Speed::Full);
    assert_eq!(served, [(0, None)]);
    assert_eq!(parsed.settings()[0].fault(), Some(Error::Interval));
    // One bad endpoint of two: neither is used.
    let parts = format!("{DISK} 07058102000200 07050202000100");
    let (_, _, served) = read(&config(1, &parts), Speed::High);
    assert_eq!(served, [(0, None)]);
    // The other setting of the same interface still is.
    let parts = "090400000208065000 07058102400100 07050202000200
                 090400010208065000 07058102000200 07050202000200";
    let device = sets::stick_high().device();
    let (parsed, ..) = read(&config(1, parts), Speed::High);
    assert_eq!(function(&device, &parsed, 0).unwrap().alternate(), 1);
}

#[test]
fn an_adapter_with_a_bad_control_setting_is_not_served() {
    let mut set = sets::net_ecm();
    // The notification endpoint's packets are too large for full speed.
    let at = set
        .config
        .windows(5)
        .position(|w| w == hex("0705810310"))
        .unwrap();
    set.config[at + 4] = 65;
    let parsed = set.configuration();
    assert_eq!(function(&set.device(), &parsed, 0), None);
}

#[test]
fn addresses_and_lengths_still_refuse_the_configuration() {
    let shared = format!("{DISK} 07058102000200 07050202000200 0904010001ff000000 07058103010800");
    assert_eq!(
        Configuration::parse(&config(2, &shared), Speed::High),
        Err(Error::EndpointAddress)
    );
    let short = format!("{DISK} 0605810200 02 07050202000200");
    assert_eq!(
        Configuration::parse(&config(1, &short), Speed::High),
        Err(Error::Length)
    );
}

#[test]
fn intervals_and_bulk_sizes_at_high_speed() {
    for (said, used) in [(0u8, 7u8), (1, 1), (16, 16), (17, 7), (32, 7), (255, 7)] {
        let parts = format!("090400000103010100 070581030800{said:02x}");
        let (parsed, notes, served) = read(&config(1, &parts), Speed::High);
        assert_eq!(parsed.endpoints(&parsed.settings()[0])[0].interval, used);
        assert_eq!(notes.is_empty(), said == used);
        assert!(notes.iter().all(|note| *note == Note::Interval));
        assert_eq!(served, [(0, Some(Kind::Keyboard))]);
    }
    let parts = format!("{DISK} 07058102400000 07050202400000");
    let (parsed, notes, served) = read(&config(1, &parts), Speed::High);
    assert_eq!(notes, [Note::BulkPacketSize]);
    assert_eq!(served, [(0, Some(Kind::Storage))]);
    let sizes: Vec<_> = parsed
        .endpoints(&parsed.settings()[0])
        .iter()
        .map(|e| e.packet_size)
        .collect();
    assert_eq!(sizes, [512, 512]);
}

#[test]
fn an_adapter_before_a_lower_interface() {
    // ECM at 5 and 6, then interface 0: the union stays with its own.
    let parts = "090405000102060005 0524060506 0d240f0300000000ea05000000 07058103100020 \
                 09040600000a000000 09040601020a000004 07058202400000 07050202400000 \
                 090400000003000000";
    let (parsed, _, _) = read(&config(3, parts), Speed::Full);
    let grant = function(&sets::net_ecm().device(), &parsed, 5).unwrap();
    assert_eq!(parsed.numbers(), [0, 5, 6]);
    assert_eq!((grant.data(), grant.mac_string()), (Some((6, 1)), 3));
    assert_eq!(parsed.cdc(0), Cdc::default());
}

#[test]
fn what_follows_the_last_descriptor() {
    let parts = format!("{DISK} 07058102000200 07050202000200");
    for tail in ["00", "000000", "07", "0000000000000000000000"] {
        let (_, notes, served) = read(&config(1, &format!("{parts} {tail}")), Speed::High);
        assert_eq!(notes, [Note::TrailingBytes], "{tail}");
        assert_eq!(served, [(0, Some(Kind::Storage))]);
    }
    // Not zeros, and not one byte.
    for tail in ["0007", "000001", "0100", "090400"] {
        let bytes = config(1, &format!("{parts} {tail}"));
        assert_eq!(
            Configuration::parse(&bytes, Speed::High),
            Err(Error::Length),
            "{tail}"
        );
    }
    // While an endpoint is owed, zeros are not the end.
    let owed = format!("{DISK} 07058102000200 000000");
    assert_eq!(
        Configuration::parse(&config(1, &owed), Speed::High),
        Err(Error::Length)
    );
}

#[test]
fn a_read_shorter_than_the_total() {
    let parts = format!("{DISK} 07058102000200 07050202000200 090401000103000000");
    let mut bytes = config(2, &parts);
    bytes[2] += 20;
    let (_, notes, served) = read(&bytes, Speed::High);
    assert_eq!(notes, [Note::ShortRead]);
    assert_eq!(served, [(0, Some(Kind::Storage)), (1, None)]);
    // Cut inside the second endpoint of the disk: its setting is not used.
    let cut = &bytes[..9 + 9 + 7 + 3];
    let (parsed, notes, served) = read(cut, Speed::High);
    assert_eq!(notes, [Note::InterfaceCount, Note::ShortRead]);
    assert_eq!(served, [(0, None)]);
    assert_eq!(parsed.settings()[0].fault(), Some(Error::EndpointCount));
    // Nothing of an interface came.
    assert_eq!(
        Configuration::parse(&bytes[..12], Speed::High),
        Err(Error::Interfaces)
    );
}

#[test]
fn superspeed_without_companions() {
    let parts = format!("{DISK} 07058102000400 07050202000400");
    let (_, notes, served) = read(&config(1, &parts), Speed::Super);
    assert_eq!(notes, [Note::NoCompanion]);
    assert_eq!(served, [(0, Some(Kind::Storage))]);
}

#[test]
fn endpoints_past_the_count() {
    let parts = format!("{DISK} 07058102000200 07050202000200 07058302000200");
    let (parsed, notes, served) = read(&config(1, &parts), Speed::High);
    assert_eq!(notes, [Note::ExtraEndpoint]);
    assert_eq!(served, [(0, Some(Kind::Storage))]);
    assert_eq!(parsed.endpoints(&parsed.settings()[0]).len(), 2);
    let device = sets::stick_high().device();
    let grant = function(&device, &parsed, 0).unwrap();
    assert!(!grant.endpoints_in(0, 0).any(|e| e.address == 0x83));
    // An extra one is not looked at, whatever it says, at SuperSpeed too.
    let parts = format!(
        "{DISK} 07058102000400 06300f000000 07050202000400 06300f000000
                         07050002000400 063020000000"
    );
    let (parsed, notes, served) = read(&config(1, &parts), Speed::Super);
    assert_eq!(notes, [Note::ExtraEndpoint]);
    assert_eq!(served, [(0, Some(Kind::Storage))]);
    assert_eq!(parsed.settings()[0].fault(), None);
}

#[test]
fn the_endpoints_of_another_configuration_are_none() {
    let disk = sets::stick_high().configuration();
    let adapter = sets::net_ecm().configuration();
    assert!(!disk.endpoints(&disk.settings()[0]).is_empty());
    assert!(adapter.endpoints(&disk.settings()[0]).is_empty());
    // And a copy is not the configuration's own.
    let copy = disk.settings()[0];
    assert!(disk.endpoints(&copy).is_empty());
}

#[test]
fn many_settings_fit() {
    // A USB audio chip: 26 descriptors of interfaces and 23 of endpoints.
    let mut parts = String::from("090400000208065000 07058102000200 07050202000200 ");
    for alternate in 0..25u8 {
        if alternate < 21 {
            parts += &format!("090401{alternate:02x}010e020000 0705830500040{}", 1);
        } else {
            parts += &format!("090401{alternate:02x}000e020000");
        }
    }
    let (parsed, _, served) = read(&config(2, &parts), Speed::High);
    assert_eq!(parsed.settings().len(), 26);
    assert_eq!(served[0], (0, Some(Kind::Storage)));
    assert!(size_of::<Configuration>() <= 1024);
}
